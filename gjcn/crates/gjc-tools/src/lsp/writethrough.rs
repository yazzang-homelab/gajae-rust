//! write 도구의 LSP 쓰기 통과(원본 `lsp/index.ts`의 `createLspWritethrough`·`runLspWritethrough`·`getDiagnosticsForFile`).
//!
//! 내용을 서버에 알리고(필요하면 서식을 맞추고) 디스크에 쓴 뒤 didSave를 보내 새 진단을 기다린다. 전체가 5초를 넘으면
//! 진단을 버리고 내용만 쓴다. 서버가 없으면 그냥 원자적으로 쓴다.
//!
//! # 미구현
//! - 한 어시스턴트 메시지 안의 여러 write·edit를 묶어 마지막에 한 번 진단하는 배치(`LspWritethroughBatchRequest`): 도구 호출 형제 정보가 `ToolContext`에 없다.
//! - 5초를 넘긴 뒤 뒤늦게 도착하는 진단 알림(`onDeferredDiagnostics`): write 도구는 이 핸들을 넘기지 않는다(원본도 `getDeferred` 없이 부른다).
//! - 사용자 정의 린터(biome·swiftlint) 서식·검사: [`super::config`] 참고.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gjc_core::{Cancel, SessionScope, ToolError};
use serde_json::{Value, json};

use super::client::{self, send_request};
use super::config::{LspConfig, ServerConfig, get_servers_for_file, load_config};
use super::diag::{WaitOptions, wait_for_diagnostics};
use super::edits::{TextEdit, apply_text_edits_to_string};
use super::sig::{LspErr, R, Sig, check};
use super::utils::{dedupe_diagnostics, file_to_uri, format_diagnostic, format_diagnostics_summary, sort_diagnostics};
use super::{docs, is_project_aware};
use crate::path::format_path_relative_to_cwd;

const DIAGNOSTIC_MESSAGE_LIMIT: usize = 50;
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);

/// 원본 `FileDiagnosticsResult`. `formatter`는 서식이 파일을 바꿨는가(`FORMATTED`)를 `Some(true)`로 나타낸다.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileDiagnostics {
    pub server: Option<String>,
    pub messages: Vec<String>,
    pub summary: String,
    pub errored: bool,
    pub formatter: Option<bool>,
}

struct Hook {
    agent_dir: PathBuf,
    home: PathBuf,
    enable_format: bool,
    enable_diagnostics: bool,
    configs: Mutex<HashMap<PathBuf, Arc<LspConfig>>>,
}

const EXTENSION_KEY: &str = "lsp.writethrough";

/// 세션 설정(`lsp.formatOnWrite`·`lsp.diagnosticsOnWrite`)대로 이 세션의 쓰기 통과를 켠다. 둘 다 꺼져 있으면 건 것을 치운다(원본 `writethroughNoop`).
pub fn install(scope: &SessionScope, agent_dir: PathBuf, home: PathBuf, enable_format: bool, enable_diagnostics: bool) {
    let hook = Arc::new(Hook { agent_dir, home, enable_format, enable_diagnostics, configs: Mutex::default() });
    scope.set_extension(EXTENSION_KEY, hook);
}

fn hook(scope: Option<&SessionScope>) -> Option<Arc<Hook>> {
    let hook = scope?.extension(EXTENSION_KEY)?.downcast::<Hook>().ok()?;
    (hook.enable_format || hook.enable_diagnostics).then_some(hook)
}

impl Hook {
    fn config(&self, cwd: &Path) -> Arc<LspConfig> {
        let mut cache = self.configs.lock().expect("락");
        cache
            .entry(cwd.to_path_buf())
            .or_insert_with(|| {
                let c = load_config(cwd, &self.agent_dir, &self.home);
                client::set_idle_timeout(c.idle_timeout_ms);
                Arc::new(c)
            })
            .clone()
    }
}

/// 내용을 `dest`에 쓴다. LSP 쓰기 통과가 켜져 있고 이 파일을 맡는 서버가 있으면 서버와 동기화하고 진단을 돌려준다.
pub async fn write_file(scope: Option<&SessionScope>, dest: &Path, content: &str, cwd: &Path, cancel: &Cancel) -> Result<Option<FileDiagnostics>, ToolError> {
    let Some(hook) = hook(scope) else { return plain_write(dest, content).await.map(|()| None) };
    let servers = get_servers_for_file(&hook.config(cwd), dest);
    if servers.is_empty() {
        return plain_write(dest, content).await.map(|()| None);
    }
    let lsp_servers: Vec<(String, ServerConfig)> = servers.iter().filter(|(_, c)| !c.custom_linter).cloned().collect();

    // 원본: 오래된 진단을 가려내려고 동기화 전에 서버별 진단 버전을 적어 둔다.
    let min_versions = if hook.enable_diagnostics { capture_diagnostic_versions(cwd, &servers).await } else { HashMap::new() };
    let mut st = State { final_content: content.to_string(), written: false, formatter: None, diagnostics: None };
    let sig = Sig::new(cancel.clone(), Instant::now() + OPERATION_TIMEOUT);
    let outcome = steps(&mut st, &hook, dest, content, cwd, &servers, &lsp_servers, &min_versions, &sig).await;
    if let Err(e) = outcome {
        if let LspErr::Tool(t) = e {
            return Err(ToolError::new(t));
        }
        if Instant::now() >= sig.deadline {
            st.formatter = None;
            st.diagnostics = None;
        }
    }
    if !st.written {
        plain_write(dest, &st.final_content).await?;
    }
    if let Some(formatted) = st.formatter {
        let d = st.diagnostics.get_or_insert_with(|| FileDiagnostics {
            server: Some(servers.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")),
            messages: Vec::new(),
            summary: "OK".into(),
            errored: false,
            formatter: None,
        });
        d.formatter = Some(formatted);
    }
    Ok(st.diagnostics)
}

struct State {
    final_content: String,
    written: bool,
    formatter: Option<bool>,
    diagnostics: Option<FileDiagnostics>,
}

async fn plain_write(dest: &Path, content: &str) -> Result<(), ToolError> {
    let dest = dest.to_path_buf();
    let data = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || crate::write::atomic_write(&dest, &data)).await.map_err(|e| ToolError::new(format!("write task failed: {e}")))?
}

#[allow(clippy::too_many_arguments)]
async fn steps(
    st: &mut State,
    hook: &Hook,
    dest: &Path,
    content: &str,
    cwd: &Path,
    servers: &[(String, ServerConfig)],
    lsp_servers: &[(String, ServerConfig)],
    min_versions: &HashMap<String, u64>,
    sig: &Sig,
) -> R<()> {
    // 1. 원래 내용을 서버에 알린다.
    sync_all(dest, content, cwd, lsp_servers, sig).await?;
    // 2. 서버에서 메모리 서식.
    if hook.enable_format {
        st.final_content = format_content(dest, content, lsp_servers, cwd, sig).await;
        st.formatter = Some(st.final_content != content);
    }
    // 3. 서식이 바꿨으면 바뀐 내용을 다시 알린다.
    if st.final_content != content {
        let formatted = st.final_content.clone();
        sync_all(dest, &formatted, cwd, lsp_servers, sig).await?;
    }
    // 4. 디스크에 쓴다.
    plain_write(dest, &st.final_content).await.map_err(|e| LspErr::Tool(e.to_string()))?;
    st.written = true;
    let mut expected: HashMap<String, i64> = HashMap::new();
    if hook.enable_diagnostics {
        let uri = file_to_uri(dest);
        for (name, cfg) in lsp_servers {
            if let Ok(c) = client::get_or_create_client(cfg, cwd, None).await
                && let Some(f) = c.open_files.lock().expect("락").get(&uri)
            {
                expected.insert(name.clone(), f.version);
            }
        }
    }
    // 5. 저장했음을 알린다.
    for (_, cfg) in lsp_servers {
        check(Some(sig))?;
        if let Ok(c) = client::get_or_create_client(cfg, cwd, None).await {
            check(Some(sig))?;
            let _ = docs::notify_saved(&c, dest, Some(sig)).await;
        }
    }
    // 6. 모든 서버에서 새 진단을 받는다.
    if hook.enable_diagnostics {
        st.diagnostics = diagnostics_for_file(dest, cwd, servers, sig, min_versions, &expected).await?;
    }
    Ok(())
}

async fn capture_diagnostic_versions(cwd: &Path, servers: &[(String, ServerConfig)]) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    for (name, cfg) in servers {
        if cfg.custom_linter {
            continue;
        }
        if let Ok(c) = client::get_or_create_client(cfg, cwd, None).await {
            out.insert(name.clone(), c.diagnostics_version.load(Ordering::SeqCst));
        }
    }
    out
}

async fn sync_all(dest: &Path, content: &str, cwd: &Path, servers: &[(String, ServerConfig)], sig: &Sig) -> R<()> {
    check(Some(sig))?;
    for (_, cfg) in servers {
        check(Some(sig))?;
        if let Ok(c) = client::get_or_create_client(cfg, cwd, None).await {
            check(Some(sig))?;
            // 원본 `Promise.allSettled`: 서버 하나의 실패는 무시한다(중단은 위 `check`가 잡는다).
            let _ = docs::sync_content(&c, dest, content, Some(sig)).await;
        }
    }
    Ok(())
}

/// 원본 `formatContent`: 서식을 지원하는 첫 서버의 `textDocument/formatting` 결과를 메모리에 적용한다.
async fn format_content(dest: &Path, content: &str, servers: &[(String, ServerConfig)], cwd: &Path, sig: &Sig) -> String {
    let uri = file_to_uri(dest);
    for (_, cfg) in servers {
        let attempt = async {
            check(Some(sig))?;
            let c = client::get_or_create_client(cfg, cwd, None).await?;
            check(Some(sig))?;
            let supported = c.server_capabilities.lock().expect("락").as_ref().and_then(|v| v.get("documentFormattingProvider")).is_some_and(super::utils::js_truthy);
            if !supported {
                return Ok::<Option<String>, LspErr>(None);
            }
            let options = json!({"tabSize": 3, "insertSpaces": true, "trimTrailingWhitespace": true, "insertFinalNewline": true, "trimFinalNewlines": true});
            let res = send_request(&c, "textDocument/formatting", json!({"textDocument": {"uri": uri}, "options": options}), Some(sig), None).await?;
            let edits: Vec<TextEdit> = res.as_array().map(|a| a.iter().filter_map(TextEdit::from_value).collect()).unwrap_or_default();
            if edits.is_empty() {
                return Ok(Some(content.to_string()));
            }
            Ok(apply_text_edits_to_string(content, &edits).ok())
        };
        if let Ok(Some(s)) = attempt.await { return s }
    }
    content.to_string()
}

/// 원본 `getDiagnosticsForFile`(쓰기 통과용: 버전 없는 진단은 받지 않는다).
async fn diagnostics_for_file(
    dest: &Path,
    cwd: &Path,
    servers: &[(String, ServerConfig)],
    sig: &Sig,
    min_versions: &HashMap<String, u64>,
    expected: &HashMap<String, i64>,
) -> R<Option<FileDiagnostics>> {
    if servers.is_empty() {
        return Ok(None);
    }
    let uri = file_to_uri(dest);
    let rel = format_path_relative_to_cwd(cwd, &dest.to_string_lossy(), false);
    let mut all = Vec::new();
    let mut names = Vec::new();
    for (name, cfg) in servers {
        check(Some(sig))?;
        let attempt = async {
            if cfg.custom_linter {
                return Ok::<_, LspErr>(Vec::new());
            }
            let c = client::get_or_create_client(cfg, cwd, None).await?;
            check(Some(sig))?;
            if is_project_aware(cfg) {
                client::wait_for_project_loaded(&c, Some(sig)).await;
                check(Some(sig))?;
            }
            wait_for_diagnostics(
                &c,
                &uri,
                WaitOptions { timeout_ms: 3000, sig: Some(sig), min_version: min_versions.get(name).copied(), expected_document_version: expected.get(name).copied(), allow_unversioned: false },
            )
            .await
        };
        match attempt.await {
            Ok(d) => {
                names.push(name.clone());
                all.extend(d);
            }
            Err(LspErr::Abort) => return Err(LspErr::Abort),
            Err(_) => {}
        }
    }
    if names.is_empty() {
        return Ok(None);
    }
    let server = Some(names.join(", "));
    if all.is_empty() {
        return Ok(Some(FileDiagnostics { server, messages: Vec::new(), summary: "OK".into(), errored: false, formatter: None }));
    }
    let mut unique = dedupe_diagnostics(all);
    sort_diagnostics(&mut unique);
    let formatted: Vec<String> = unique.iter().map(|d| format_diagnostic(d, &rel)).collect();
    let messages = formatted.into_iter().take(DIAGNOSTIC_MESSAGE_LIMIT).collect();
    Ok(Some(FileDiagnostics { server, messages, summary: format_diagnostics_summary(&unique), errored: unique.iter().any(|d| d.severity == Some(1)), formatter: None }))
}

impl FileDiagnostics {
    /// 원본 `details.diagnostics`(JS 객체 필드 순서).
    pub fn to_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        if let Some(s) = &self.server {
            m.insert("server".into(), json!(s));
        }
        m.insert("messages".into(), json!(self.messages));
        m.insert("summary".into(), json!(self.summary));
        m.insert("errored".into(), json!(self.errored));
        if let Some(f) = self.formatter {
            m.insert("formatter".into(), json!(if f { "formatted" } else { "unchanged" }));
        }
        Value::Object(m)
    }
}
