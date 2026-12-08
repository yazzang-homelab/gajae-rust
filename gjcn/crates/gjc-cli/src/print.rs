//! print 모드와 `--list-models`. 계약: appclone/recon/01-cli.md §3.7~§5.3.
//!
//! 원본과 다른 점:
//! - 종결 판정은 마지막 프롬프트의 실행이 낸 메시지로 한다. 원본은 프롬프트를 넣기 전의 이력 길이를 적어 두고 끝난 뒤의
//!   이력을 그 자리부터 본다(`modes/print-mode.ts:322`, `:335`). 그 사이에 압축이 이력을 줄이면 볼 메시지가 없어져, 답이
//!   나온 실행을 `empty_response` 실패(종료 코드 1)로 알린다(실측, `appclone/bugs.md` U-03). 여기서는 성공으로 알린다.

use crate::{args::Args, output::Out};
use gjc_core::sanitize_text;
use base64::Engine;
use crate::runtime::{Port, Runtime, Selection};
use gjc_core::{
    AgentEvent, AssistantContent, AssistantMessage, Cancel, Effort, ImageContent, Message, Model, StopReason, UserContent, UserContentBlock, UserMessage, now_ms,
};
use gjc_session::{ModelRegistry, Paths, SessionManager, Settings};
use serde_json::json;
use std::{io::Read, path::{Path, PathBuf}, time::Duration};

const CONTEXT_OVERFLOW_EXIT_CODE: u8 = 78;
const SILENT_ABORT_MARKER: &str = "__gjc.silent_abort__";
const MAX_CLI_TEXT_BYTES: u64 = 5 * 1024 * 1024;
const MAX_CLI_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

/// 도구 스키마에 주입되는 의도 필드 이름(원본 `INTENT_FIELD`).
pub(crate) const INTENT_FIELD: &str = "_i";
/// 인벤토리 표시 라벨(원본 각 도구의 `label`, 실측 시스템 프롬프트 기준).
pub(crate) const TOOL_LABELS: [(&str, &str); 29] = [
    ("read", "Read"),
    ("bash", "Bash"),
    ("edit", "Edit"),
    ("ast_grep", "AST Grep"),
    ("ast_edit", "AST Edit"),
    ("find", "Find"),
    ("search", "Search"),
    ("search_tool_bm25", "SearchTools"),
    ("skill_discovery", "SkillDiscovery"),
    ("write", "Write"),
    ("ask", "Ask"),
    ("todo_write", "Todo Write"),
    ("job", "Job"),
    ("monitor", "Monitor"),
    ("cron", "Cron"),
    ("skill", "Skill"),
    ("goal", "Goal"),
    ("move_session", "Move Session"),
    ("resolve", "Resolve"),
    ("debug", "Debug"),
    ("bisect", "Bisect"),
    ("eval", "Eval"),
    ("python", "Python"),
    ("ssh", "SSH"),
    ("lsp", "LSP"),
    ("recipe", "Run"),
    ("telegram_send", "TelegramSend"),
    ("web_search", "Web Search"),
    ("browser", "Browser"),
];

/// 원본 등록 순서(실측 요청 도구 목록): `read, bash, edit, find, search, search_tool_bm25, skill_discovery, write, skill, goal,
/// move_session, resolve`. 목록에 없는 도구(숨은 도구를 활성화한 것)는 뒤에 붙는다.
pub(crate) const TOOL_ORDER: [&str; 12] =
    ["read", "bash", "edit", "find", "search", "search_tool_bm25", "skill_discovery", "write", "skill", "goal", "move_session", "resolve"];
/// 휘발 컨텍스트에 워크스페이스 트리를 다시 싣기까지의 간격(원본 `VOLATILE_TREE_TTL_MS`).
pub(crate) const VOLATILE_TREE_TTL: Duration = Duration::from_secs(30);

/// GPU 캐시 파일. 에이전트 디렉터리를 바꿨으면 그 안, 아니면 설정 루트(후자는 원본 `rootSubdir(…, "cache")`의 추정).
pub(crate) fn gpu_cache_path(paths: &Paths) -> PathBuf {
    let default_agent = paths.home().join(paths.config_dir_name()).join("agent");
    if paths.agent_dir() != default_agent { paths.agent_dir().join("gpu_cache.json") } else { paths.config_root().join("gpu_cache.json") }
}

/// 파이프된 stdin을 읽는다. 내용이 공백뿐이면 `None`, 아니면 원문 그대로.
/// 프롬프트·@file이 이미 있으면 닫히지 않는 파이프에 매달리지 않도록 잠깐만 기다린다
/// (원본 `readPipedInputIfReady`의 "준비된 것만 읽기"에 대응).
pub fn read_piped_input(has_prepared_args: bool) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let buf = if has_prepared_args { rx.recv_timeout(Duration::from_millis(50)).ok()? } else { rx.recv().ok()? };
    let text = String::from_utf8_lossy(&buf).into_owned();
    if text.trim().is_empty() { None } else { Some(text) }
}

fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n}B") } else { format!("{v:.1}{}", UNITS.get(u).copied().unwrap_or("GB")) }
}

pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

fn resolve_file_arg(arg: &str, cwd: &Path, home: &Path) -> PathBuf {
    let expanded = if arg == "~" {
        home.to_path_buf()
    } else if let Some(rest) = arg.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(arg)
    };
    if expanded.is_absolute() { expanded } else { cwd.join(expanded) }
}

/// `@file` 인자를 `<file name="...">` 텍스트와 이미지 첨부로 바꾼다. (계약 §3.8)
/// `auto_resize`는 설정 `images.autoResize`(원본 `processFileArguments`의 `autoResizeImages`, 기본 true)다.
pub(crate) fn process_file_args(files: &[String], cwd: &Path, home: &Path, auto_resize: bool) -> Result<(Option<String>, Vec<ImageContent>), String> {
    let mut text = String::new();
    let mut images = Vec::new();
    for arg in files {
        let path = resolve_file_arg(arg, cwd, home);
        let shown = path.display();
        let meta = std::fs::metadata(&path).map_err(|_| format!("Error: File not found: {shown}"))?;
        let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("Error: File not found: {shown}"),
            _ => format!("Error: Could not read file {shown}: {e}"),
        })?;
        let mime = image_mime(&bytes);
        let limit = if mime.is_some() { MAX_CLI_IMAGE_BYTES } else { MAX_CLI_TEXT_BYTES };
        if meta.len() > limit {
            let size = format_bytes(meta.len());
            eprintln!("Warning: Skipping file contents (too large: {size}): {shown}");
            text.push_str(&format!("<file name=\"{shown}\">(skipped: too large, {size})</file>\n"));
            continue;
        }
        if bytes.is_empty() {
            continue;
        }
        match mime {
            Some(mime) => {
                // 줄이면 크기가 바뀐 그림에 좌표 안내를 `<file>` 안에 적는다.
                let (bytes, mime, note) = if auto_resize {
                    let fitted = gjc_tools::image_resize::fit(bytes, mime);
                    let note = fitted.resized.and_then(|(ow, oh, w, h)| gjc_tools::image_resize::dimension_note((ow, oh), (w, h)));
                    (fitted.bytes, fitted.mime, note)
                } else {
                    (bytes, mime, None)
                };
                images.push(ImageContent { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime_type: mime.into() });
                text.push_str(&format!("<file name=\"{shown}\">{}</file>\n", note.unwrap_or_default()));
            }
            None => text.push_str(&format!("<file name=\"{shown}\">\n{}\n</file>\n", String::from_utf8_lossy(&bytes))),
        }
    }
    Ok((if files.is_empty() { None } else { Some(text) }, images))
}

pub(crate) fn user_message(text: String, images: Vec<ImageContent>) -> Message {
    // 원본은 프롬프트를 항상 블록 배열로 만든다(실측: `content: [{type:"text",…}]`).
    let mut blocks = vec![UserContentBlock::text(text)];
    blocks.extend(images.into_iter().map(UserContentBlock::Image));
    let content = UserContent::Blocks(blocks);
    Message::User(UserMessage { provider_payload: None, content, synthetic: None, custom: None, attribution: Some("user".into()), timestamp: now_ms() })
}

/// 원본 `main.ts` `createSessionManager`: 선택자가 경로 꼴(`/`·`\\`를 담거나 `.jsonl`로 끝남)인가.
fn is_session_path(sel: &str) -> bool {
    sel.contains('/') || sel.contains('\\') || sel.ends_with(".jsonl")
}

/// 원본 `promptForkSession`: 터미널이 아니면 거절, 터미널이면 `[y/N]`을 묻는다.
fn prompt_fork_session(cwd: &str) -> bool {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("Session found in different project: {cwd}. Fork into current directory? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// 원본 `normalizePathForComparison`에 해당하는 비교용 경로(끝의 구분자를 뗀다).
fn comparable_path(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.into() }
}

/// 브로커가 띄운 호스트가 새 세션 헤더 id로 받아 써야 하는 선할당 id(원본 `lifecyclePreallocatedSessionId`, `session-manager.ts` 3016).
/// `GJC_LIFECYCLE_REQUEST_ID`가 있을 때만 적용된다. 일반 실행에는 닿지 않는다.
fn lifecycle_preallocated_id() -> Option<String> {
    std::env::var("GJC_LIFECYCLE_REQUEST_ID").ok().filter(|v| !v.is_empty())?;
    let id = std::env::var("GJC_SESSION_ID").ok()?.trim().to_string();
    gjc_session::session::is_valid_preallocated_session_id(&id).then_some(id)
}

fn fork_session(source: &SessionManager, dir: Option<&Path>, paths: &Paths, cwd: &Path, sel: &str) -> Result<SessionManager, String> {
    let forked = match (dir, lifecycle_preallocated_id()) {
        (Some(d), _) => SessionManager::fork_in(d, cwd, source),
        (None, Some(id)) => SessionManager::fork_from_with_id(paths, cwd, source, &id),
        (None, None) => SessionManager::fork_from(paths, cwd, source),
    };
    forked.map_err(|e| format!("cannot fork session {sel}: {e}"))
}

pub(crate) fn open_session(args: &Args, paths: &Paths, cwd: &Path) -> Result<Option<SessionManager>, String> {
    let dir = args.session_dir.as_ref().map(PathBuf::from);
    // 원본은 `--fork`를 `--no-session`보다 먼저 본다(`main.ts` 1394).
    if let Some(sel) = &args.fork {
        if args.no_session {
            return Err("--fork requires session persistence".into());
        }
        // 경로 꼴은 파일을 그대로 연다(없으면 원본은 `statSync` ENOENT로 죽는다). 아니면 현재 폴더 → 전역 순으로 id를 찾는다(폴더가 달라도 묻지 않는다).
        let file = if is_session_path(sel) {
            PathBuf::from(sel)
        } else {
            gjc_session::session::resolve_resumable(paths, cwd, dir.as_deref(), sel).ok_or_else(|| format!("Session \"{sel}\" not found."))?.0.path
        };
        if !file.exists() {
            return Err(format!("ENOENT: no such file or directory, stat '{sel}'"));
        }
        let source = SessionManager::open_read_only_snapshot(&file).map_err(|e| format!("cannot open session {sel}: {e}"))?;
        return fork_session(&source, dir.as_deref(), paths, cwd, sel).map(Some);
    }
    // 원본 `--no-session`은 세션이 없는 것이 아니라 메모리 세션(`SessionManager.inMemory()`, `main.ts` 1427)이다: 압축·전환 같은 세션 관리는 그대로 돈다.
    if args.no_session {
        return SessionManager::in_memory_with_id(paths, cwd, None).map(Some).map_err(|e| format!("cannot create session: {e}"));
    }
    if let Some(sel) = &args.resume {
        if is_session_path(sel) {
            // 없는 파일이면 그 경로에 새 세션을 만든다(원본 `SessionManager.open`). 파일은 첫 엔트리를 쓸 때 생긴다.
            let file = PathBuf::from(sel);
            if !file.exists() {
                return Ok(Some(SessionManager::create_at(&file, cwd)));
            }
            return SessionManager::open(&file).map(Some).map_err(|e| format!("cannot open session {sel}: {e}"));
        }
        let (info, global) = gjc_session::session::resolve_resumable(paths, cwd, dir.as_deref(), sel).ok_or_else(|| format!("Session \"{sel}\" not found."))?;
        if global {
            let here = comparable_path(&cwd.to_string_lossy());
            let there = comparable_path(info.cwd.as_deref().filter(|c| !c.is_empty()).unwrap_or(&here));
            if here != there {
                if !prompt_fork_session(&there) {
                    return Err(format!("Session \"{sel}\" is in another project ({there}). Re-run from that directory, or accept the fork when prompted."));
                }
                let source = SessionManager::open(&info.path).map_err(|e| format!("cannot open session {sel}: {e}"))?;
                return fork_session(&source, dir.as_deref(), paths, cwd, sel).map(Some);
            }
        }
        return SessionManager::open(&info.path).map(Some).map_err(|e| format!("cannot open session {sel}: {e}"));
    }
    if args.continue_recent {
        let found = match &dir {
            Some(d) => SessionManager::continue_recent_in(d),
            None => SessionManager::continue_recent(paths, cwd),
        };
        if let Some(s) = found {
            return Ok(Some(s));
        }
    }
    // 임시 세션(브로커 요청의 `ephemeral`): 기록을 메모리에만 둔다(원본 `SessionManager.inMemory`, `commands/sdk.ts` 494-510).
    if args.host_broker && crate::host::host_lifecycle::requested_ephemeral() {
        let id = lifecycle_preallocated_id();
        return SessionManager::in_memory_with_id(paths, cwd, id.as_deref()).map(Some).map_err(|e| format!("cannot create session: {e}"));
    }
    Ok(Some(match (&dir, lifecycle_preallocated_id()) {
        (Some(d), _) => SessionManager::create_in(d, cwd),
        (None, Some(id)) => SessionManager::create_with_id(paths, cwd, &id).map_err(|e| format!("cannot create session {id}: {e}"))?,
        (None, None) => SessionManager::create(paths, cwd),
    }))
}

/// 이어받은 세션에 적혀 있던 선택(원본 `sdk/session.ts`의 `existingSession`).
#[derive(Default)]
pub(crate) struct Saved {
    /// 되살릴 기본 모델 후보. 앞에서부터 레지스트리에 있는 첫 모델을 쓴다.
    pub(crate) models: Vec<String>,
    /// 마지막 `thinking_level_change` 값. `inherit`은 평소의 결정 순서로 돌아가라는 뜻이다.
    pub(crate) thinking: Option<String>,
}

/// 모델과 thinking 수준을 고른다. 순서(원본 `sdk/session.ts` 2312–2520): 명시한 `--model` → 이어받은 세션의 기본 모델
/// (`session.resumeModelBehavior`가 `useCurrentDefault`면 건너뜀) → 설정의 `modelRoles.default`.
/// thinking은 명시한 `--thinking` → 세션에 적힌 수준(`inherit` 제외) → selector 접미사 → 모델 기본값 → 설정.
///
/// 원본과 다른 점: 원본은 저장된 체인을 자격 증명까지 따져 고르고(`resolveModelChainWithAuth`), 모두 못 쓰면 기본 프리셋으로
/// 되살리는 길(`resolveMissingSessionModelRecovery`)이 있다. 여기서는 레지스트리에 있는 첫 후보를 쓰고, 없으면 설정으로 간다.
/// `--models`·`enabledModels`가 푼 범위(원본 `main.ts` 2450 `resolveModelScope`). 맞는 모델이 없다는 경고는 원본도 로그에만 남긴다.
fn scoped_models(args: &Args, registry: &ModelRegistry, settings: &Settings) -> Vec<gjc_session::ScopedModel> {
    let patterns: Vec<String> = match &args.models {
        Some(m) => m.clone(),
        None => settings.get("enabledModels").and_then(serde_json::Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
    };
    if patterns.is_empty() { Vec::new() } else { registry.resolve_scope(&patterns, &mut Vec::new()) }
}

/// 세션이 시작 때 적는 사고 단계(원본 `buildSessionOptions` 1676 `options.thinkingLevel`): `--thinking`, 없으면 범위 첫 항목이 명시한 단계(이어받는 세션 제외).
/// `Some(None)`은 `off`다.
pub(crate) fn startup_thinking(args: &Args, registry: &ModelRegistry, settings: &Settings) -> Option<Option<Effort>> {
    let continuing = args.continue_recent || args.resume.is_some() || args.resume_picker;
    args.thinking.or_else(|| scoped_models(args, registry, settings).first().filter(|s| s.explicit && !continuing).map(|s| s.thinking))
}

/// 원본 `resolveMissingSessionModelRecovery`(`model-profile-activation.ts:1032`): `--model` 없이 이어받은 세션의 저장 체인이
/// 모두 카탈로그(자격 없는 모델 포함)에 없고, 설정에 `modelProfile.default`가 있으면 그 프리셋의 기본 체인으로 되살린다.
/// 되살린 세션은 시작 때 그 프리셋을 런타임 바인딩만 깔고(`runtimeBindingsOnly`) 활성화 엔트리를 적지 않는다.
/// 프리셋을 쓸 수 없으면 `None`이고, 평소 길(같은 공급자 대체·시작 프로필 오류)로 간다.
pub(crate) fn durable_recovery(args: &Args, registry: &ModelRegistry, settings: &Settings, saved: &Saved) -> Option<crate::host_profiles::Ready> {
    if args.model.is_some() || saved.models.is_empty() || settings.get_str("session.resumeModelBehavior") == Some("useCurrentDefault") {
        return None;
    }
    let name = settings.get_str("modelProfile.default").filter(|n| !n.is_empty())?;
    if saved.models.iter().any(|m| registry.resolve(m).is_ok() || registry.resolve_cli_all(None, m, &[]).is_ok()) {
        return None;
    }
    crate::startup_profile::pick_or_failure(registry, name).ok()
}

#[cfg(test)]
pub(crate) fn select_model(args: &Args, registry: &ModelRegistry, settings: &Settings, models_yml: &Path, saved: &Saved) -> Result<(Model, Option<Effort>), String> {
    select_model_detailed(args, registry, settings, models_yml, saved).map(|(model, effort, _)| (model, effort))
}

/// [`select_model`]에 더해, 쓸 수 있는 첫 모델로 자동 선택했을 때(`model_fallback`)의 세션 thinking 수준을 돌려준다. 원본은 그 모델이 정해지기 전에
/// 수준을 풀어 두므로(`sdk/session.ts` 2512·2535: 모델 없이 `--thinking` 또는 `defaultThinkingLevel`이 그대로 남고 이후 재해석이 없다)
/// 세션은 모델에 맞추지 않은 수준으로 시작한다. 시작 직후 프로필 활성화·`--thinking`이 모델에 맞춘 수준을 정하면 둘이 달라 `thinking_level_change`가 적힌다.
/// 고른 모델, 요청에 실을 사고 단계, 세션 시작 사고 단계(`Some(None)`은 `off`).
pub(crate) type SelectedModel = (Model, Option<Effort>, Option<Option<Effort>>);

pub(crate) fn select_model_detailed(args: &Args, registry: &ModelRegistry, settings: &Settings, models_yml: &Path, saved: &Saved) -> Result<SelectedModel, String> {
    let mut fallback = false;
    let mut restored = match &args.model {
        None if settings.get_str("session.resumeModelBehavior") != Some("useCurrentDefault") => saved.models.iter().find_map(|m| registry.resolve(m).ok()),
        _ => None,
    };
    // 저장된 체인을 하나도 못 되살렸고 설정에 기본 모델도 없으면 원본은 같은 공급자의 쓸 수 있는 모델로 대신한다
    // (`sdk/session.ts` 4777–4816: 빌링 종류가 바뀌지 않게 저장된 머리의 공급자로 제한). 없으면 되살리지 못했다는 오류로 끝난다.
    let unrestored = args.model.is_none() && restored.is_none() && !saved.models.is_empty() && settings.get_str("session.resumeModelBehavior") != Some("useCurrentDefault");
    // 저장된 모델이 카탈로그에서 사라졌고 설정에 기본 프리셋이 있으면 그 프리셋의 기본 모델로 되살린다(원본 `resolveMissingSessionModelRecovery`).
    if unrestored && let Some(ready) = durable_recovery(args, registry, settings, saved) {
        restored = Some((ready.model, None));
    }
    if unrestored && restored.is_none() && settings.default_model().is_none() {
        let head = saved.models[0].split_once('/').map(|(p, _)| p.to_lowercase());
        let message = format!("Could not restore model {}", saved.models.join(" -> "));
        let Some(provider) = head else {
            return Err(format!("{message}. Run /model to choose a model\n\nAdvanced manual config remains available at {}", models_yml.display()));
        };
        let Ok(found) = crate::model_fallback::first_available(args, registry, settings, Some(&provider)) else {
            return Err(format!("{message}. No other {} model is available; run /model to choose one\n\nAdvanced manual config remains available at {}", saved.models[0].split_once('/').map_or("", |(p, _)| p), models_yml.display()));
        };
        restored = Some((found, None));
    }
    let scoped = scoped_models(args, registry, settings);
    let continuing = args.continue_recent || args.resume.is_some() || args.resume_picker;
    // 범위가 있고 이어받는 세션이 아니면 기억된 기본 모델(범위 안에 있을 때), 아니면 범위의 첫 모델(`buildSessionOptions` 1639).
    let scoped_pick = (args.model.is_none() && !scoped.is_empty() && !continuing).then(|| {
        let remembered = settings.default_model().and_then(|r| {
            let narrowed = registry.with_models(scoped.iter().map(|s| s.model.clone()).collect());
            match narrowed.resolve(r) {
                Ok((m, effort)) => scoped.iter().find(|s| s.model.provider == m.provider && s.model.id == m.id).map(|s| (s.model.clone(), effort)),
                Err(_) => {
                    let head = r.split(',').next().unwrap_or(r).trim().to_lowercase();
                    scoped.iter().find(|s| s.model.id.to_lowercase() == head).map(|s| (s.model.clone(), None))
                }
            }
        });
        remembered.unwrap_or_else(|| (scoped[0].model.clone(), None))
    });
    let (model, suffix) = match (scoped_pick.or(restored), args.model.as_deref().or_else(|| settings.default_model())) {
        (Some(found), _) => found,
        (None, Some(p)) => match args.model {
            // 명시한 `--model`은 원본 `resolveCliModel`처럼 자격과 무관한 전체 목록에서 고른다(자격은 시작 단계가 따로 확인한다).
            // 공급자도 `:`도 없는 `--model`이 풀리지 않거나 이미지 전용이면 원본은 확장 등록 뒤로 늦춰 이미지 검사 없이 다시 푼다(`main.ts:1620`).
            // 공급자·`:`가 있으면 이미지 전용은 오류로 끝난다.
            Some(_) => {
                let usage = registry.usage_order();
                let deferred = args.provider.is_none() && !p.contains(':');
                let first = match registry.resolve_cli_pick(args.provider.as_deref(), p, &usage, false) {
                    Ok(pick) if !pick.image_only => Ok(pick),
                    _ if deferred => registry.resolve_cli_pick(None, p, &usage, true),
                    Ok(_) => Err(gjc_session::cli_resolve::IMAGE_ONLY_CHAT_MESSAGE.to_string()),
                    Err(e) => Err(e),
                };
                match first {
                    Ok(pick) => match pick.model.model.clone() {
                        Some(model) => Ok((model, pick.effort())),
                        None => return Err(unrunnable_model(args, registry, &pick.model)),
                    },
                    Err(e) => Err(e),
                }
            }
            None => registry.resolve_cli(args.provider.as_deref(), p),
        }
        .map_err(|e| {
            // 원본 `buildSessionOptions` 1620: 공급자도 `:`도 없는 `--model`은 확장이 늦게 등록할 모델일 수 있어 SDK로 미루고,
            // 그 실측 문구는 `Model "<pattern>" not found` + models.yml 안내다. 그 밖에는 해석기의 오류가 그대로 나간다.
            if args.model.is_none() {
                // 설정의 기본 역할이 해석되지 않을 때: `Model <패턴들을 " -> "로 이은 것> not found`(원본 `sdk/session.ts` 2313, 따옴표 없음).
                let chain = match settings.get("modelRoles").and_then(|r| r.get("default")) {
                    Some(serde_json::Value::Array(items)) => items.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>().join(" -> "),
                    _ => p.to_string(),
                };
                format!("Model {chain} not found\n\nAdvanced manual config remains available at {}", models_yml.display())
            } else if args.provider.is_some() || p.contains(':') {
                e
            } else {
                format!("Model \"{p}\" not found\n\nAdvanced manual config remains available at {}", models_yml.display())
            }
        })?,
        // 설정에 기본 모델이 없고 `--model`도 없으면 쓸 수 있는 첫 모델(공급자 기본 모델 우선, `sdk/session.ts` 4755).
        (None, None) => {
            let found = crate::model_fallback::first_available(args, registry, settings, None).map_err(|e| format!("{e}\n\nAdvanced manual config remains available at {}", models_yml.display()))?;
            fallback = true;
            (found, None)
        }
    };
    let saved_level = saved.thinking.as_deref().filter(|level| *level != "inherit");
    // 범위의 첫 항목이 thinking 접미사를 명시했으면 `--thinking`이 없을 때 그 단계를 쓴다(`buildSessionOptions` 1676, 이어받는 세션 제외).
    let explicit_thinking = startup_thinking(args, registry, settings);
    let effort = match (explicit_thinking, saved_level) {
        (Some(explicit), _) => explicit,
        (None, _) if !model.reasoning => None,
        (None, Some(level)) => Effort::parse(level),
        (None, None) => suffix.or_else(|| {
            let from_model = model.thinking.as_ref().and_then(|t| t.default_level.as_deref()).and_then(Effort::parse);
            from_model.or_else(|| Effort::parse(settings.default_thinking_level()))
        }),
    };
    // 자동 선택한 모델: 세션 수준은 명시한 `--thinking` 아니면 `defaultThinkingLevel` 그대로이고, 추론 모델의 요청도 그 수준을 쓴다(모델별 기본 수준 없음).
    let session_level = fallback.then(|| explicit_thinking.unwrap_or_else(|| Effort::parse(settings.default_thinking_level())));
    let effort = match session_level {
        Some(raw) if explicit_thinking.is_none() => if model.reasoning { raw } else { None },
        _ => effort,
    };
    Ok((model, effort, session_level))
}

/// 전체 목록에서 고른 모델을 이 빌드가 돌릴 수 없을 때(전송 API가 3종 밖)의 오류. 자격이 없으면 원본의 시작 단계처럼 키 오류가 먼저다.
fn unrunnable_model(args: &Args, registry: &ModelRegistry, listed: &gjc_session::ListedModel) -> String {
    if args.api_key.is_none() && !registry.provider_authenticated(&listed.provider) {
        return crate::red(&format!("Error: No API key for {}/{}", listed.provider, listed.id));
    }
    format!("Model {}/{} is not supported by this build", listed.provider, listed.id)
}

/// json 이벤트에 붙는 `scope`(실측): 실행마다 attemptId 하나, 턴마다 generation이 1씩 늘고 두 번째 턴부터 새 attemptId.
/// `agent_start`/`agent_end`는 실행의 첫 턴의 scope를 쓴다. `lineage`는 항상 `"main"`(서브에이전트 미구현).
///
/// 자동 압축이 끼면(실측 `parity/out/compaction`): 원본은 루프의 반복마다 scope를 새로 잡은 뒤 유지보수를 하고, 압축이
/// 이력을 고치면 새 실행으로 넘어가 scope를 한 번 더 잡는다. 그래서 압축 뒤 첫 `turn_start`의 generation은 앞 턴보다 2 크고,
/// 그 scope가 새 실행의 것이 되어 `agent_end`에 붙는다. 압축이 실패해 나오는 오류 메시지는 반복의 scope(앞 턴 + 1)를 쓴다.
struct Scope {
    /// 실행의 첫 턴: (attemptId, generation).
    first: (String, u64),
    current: String,
    generation: u64,
    /// 유지보수가 시작되며 반복의 scope를 이미 잡았다. 다음 `turn_start`는 그것을 쓴다.
    iteration_advanced: bool,
    /// 압축이 이력을 고쳤다. 다음 `turn_start`는 새 실행의 첫 턴이다.
    new_run: bool,
    /// 턴이 끝나고 다음 `turn_start`가 오기 전이다.
    between_turns: bool,
    /// TTSR이 스트림을 끊었다: 끊긴 응답의 도구 호출 꼬리(`tool_execution_*`·도구 결과 메시지)는 scope 없이 나간다(원본 실측). 다음 `agent_start`까지.
    /// 도구 호출 전 훅(AST 조건)이 끊은 경우는 응답이 이미 끝난 뒤라 해당하지 않는다: 그 꼬리는 `emitToolResult`가 내 scope가 붙는다(원본 실측).
    abort_tail: bool,
    /// assistant 메시지가 시작됐고 아직 끝나지 않았다(스트림 도중).
    assistant_open: bool,
}

impl Scope {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self { first: (id.clone(), 1), current: id, generation: 0, iteration_advanced: false, new_run: false, between_turns: false, abort_tail: false, assistant_open: false }
    }
    fn advance(&mut self) {
        self.generation += 1;
        if self.generation > 1 {
            self.current = uuid::Uuid::new_v4().to_string();
        }
    }
    fn observe(&mut self, event: &AgentEvent) {
        match event {
            // generation은 프롬프트를 넘어 이어진다(실측: 둘째 프롬프트의 `agent_start`는 앞 실행의 마지막 턴 + 1).
            AgentEvent::TtsrTriggered { interrupted: true, .. } => self.abort_tail = self.assistant_open,
            AgentEvent::MessageStart { message: Message::Assistant(_) } => self.assistant_open = true,
            AgentEvent::MessageEnd { message: Message::Assistant(_) } => self.assistant_open = false,
            AgentEvent::AgentStart => {
                self.abort_tail = false;
                self.advance();
                self.first = (self.current.clone(), self.generation);
                self.iteration_advanced = true;
                self.new_run = false;
                self.between_turns = false;
            }
            AgentEvent::TurnEnd { .. } => self.between_turns = true,
            // 턴 사이에 들어온 스티어링·후속 메시지는 다음 반복의 시도에 속한다: 원본은 이 메시지를 새 시도 트랜잭션 안에서
            // 기록해 `turn_start`보다 먼저 내보내지만 scope는 그 시도의 것이다(실측: 세션 호스트, 도는 중에 넣은 프롬프트).
            AgentEvent::MessageStart { message: Message::User(_) } | AgentEvent::MessageEnd { message: Message::User(_) }
                if self.between_turns && !self.iteration_advanced && !self.new_run =>
            {
                self.advance();
                self.iteration_advanced = true;
            }
            // 오버플로 복구는 턴이 끝난 뒤(실행 끝)에 일어나 반복의 scope를 잡지 않는다(실측: 다시 시도하는 실행의 generation은
            // 실패한 턴 + 1).
            AgentEvent::AutoCompactionStart { reason, .. } if reason == "overflow" => {}
            AgentEvent::AutoCompactionStart { .. } => {
                self.advance();
                self.iteration_advanced = true;
            }
            AgentEvent::AutoCompactionEnd { result: Some(_), .. } => self.new_run = true,
            // 가지치기가 이력을 고쳤다: 앞 실행이 끝나고 이어가기가 새 실행이다(실측 `prunemid`: `turn_end` 19 → `turn_start` 21).
            // 압축은 `AutoCompactionEnd`가 이미 `new_run`을 잡았으니 덧붙이지 않는다.
            AgentEvent::MaintenanceRewritten if !self.new_run => {
                self.advance();
                self.new_run = true;
            }
            AgentEvent::TurnStart => {
                if self.new_run {
                    self.advance();
                    self.first = (self.current.clone(), self.generation);
                } else if !self.iteration_advanced {
                    self.advance();
                }
                self.iteration_advanced = false;
                self.new_run = false;
                self.between_turns = false;
            }
            _ => {}
        }
    }
    fn stamp(&self, mut value: serde_json::Value, event: &AgentEvent) -> serde_json::Value {
        let scope = match event {
            // 세션이 내는 이벤트에는 scope가 없다(실측).
            AgentEvent::AutoCompactionStart { .. } | AgentEvent::AutoCompactionEnd { .. } | AgentEvent::Notice { .. } | AgentEvent::GoalUpdated { .. } | AgentEvent::TodoReminder { .. } | AgentEvent::TtsrTriggered { .. } => return value,
            AgentEvent::ToolExecutionStart { .. } | AgentEvent::ToolExecutionUpdate { .. } | AgentEvent::ToolExecutionEnd { .. } | AgentEvent::MessageStart { message: Message::ToolResult(_) } | AgentEvent::MessageEnd { message: Message::ToolResult(_) }
                if self.abort_tail =>
            {
                return value;
            }
            AgentEvent::AgentStart | AgentEvent::AgentEnd { .. } => json!({"attemptId": self.first.0, "generation": self.first.1, "lineage": "main"}),
            _ => self.stamp_current(),
        };
        if let Some(obj) = value.as_object_mut() {
            obj.insert("scope".into(), scope);
        }
        value
    }
    fn stamp_current(&self) -> serde_json::Value {
        json!({"attemptId": self.current, "generation": self.generation.max(1), "lineage": "main"})
    }
}

/// `custom` 표지를 단 사용자 메시지를 원본의 `role: "custom"` 모양(`role, customType, content, display, details, attribution,
/// timestamp`)으로 바꿔 쓴다. 모델에는 사용자 메시지로 가지만 이벤트에서는 custom 메시지다(원본 `convertToLlm`).
pub(crate) fn custom_view(message: &mut serde_json::Value) {
    let Some(obj) = message.as_object_mut() else { return };
    if obj.get("role").and_then(serde_json::Value::as_str) != Some("user") {
        return;
    }
    let Some(meta) = obj.remove("custom") else { return };
    // fileMention 표지는 원본 `role:"fileMention"` 메시지로 나간다(본문은 details에 실린다).
    if meta.get("customType").and_then(serde_json::Value::as_str) == Some("fileMention")
        && let Some(details) = meta.get("details").cloned()
    {
        *message = details;
        return;
    }
    let mut out = serde_json::Map::new();
    out.insert("role".into(), json!("custom"));
    out.insert("customType".into(), meta.get("customType").cloned().unwrap_or_default());
    out.insert("content".into(), obj.remove("content").unwrap_or_default());
    out.insert("display".into(), meta.get("display").cloned().unwrap_or(json!(false)));
    if let Some(details) = meta.get("details") {
        out.insert("details".into(), details.clone());
    }
    if let Some(a) = obj.remove("attribution") {
        out.insert("attribution".into(), a);
    }
    if let Some(t) = obj.remove("timestamp") {
        out.insert("timestamp".into(), t);
    }
    *message = serde_json::Value::Object(out);
}

fn custom_view_in_event(event: &mut serde_json::Value) {
    if let Some(m) = event.get_mut("message") {
        custom_view(m);
    }
    if let Some(list) = event.get_mut("messages").and_then(serde_json::Value::as_array_mut) {
        list.iter_mut().for_each(custom_view);
    }
}


/// 원본 assistant 메시지 객체의 키 차례(실측 `parity/print_json_probe.py`): 만들 때 `timestamp`, 스트림이 `responseId`·오류 칸을 채우고
/// 끝에 `duration`·`ttft`·`promptPrefix`가 붙는다. 나열에 없는 칸은 원래 차례대로 뒤에 남는다.
const ASSISTANT_KEY_ORDER: [&str; 17] = [
    "role", "content", "api", "provider", "model", "usage", "stopReason", "timestamp", "responseId", "errorStatus", "providerDiagnostic", "transportFailure", "errorMessage", "errorCode", "duration", "ttft", "promptPrefix",
];

fn reorder_keys(obj: &mut serde_json::Map<String, serde_json::Value>, order: &[&str]) {
    let mut taken = serde_json::Map::new();
    for key in order {
        if let Some(v) = obj.remove(*key) {
            taken.insert((*key).to_string(), v);
        }
    }
    taken.append(obj);
    *obj = taken;
}

/// 스트리밍 중인 assistant 부분 메시지의 일시 칸(원본 Anthropic 공급자: 열린 블록에만 `index`, 도구 호출 블록에는 `partialJson`도 있고
/// 블록이 끝나면 지운다. `anthropic.ts` 2683-2745·2841). 끝난 블록과 다른 공급자의 메시지에는 붙이지 않는다.
#[derive(Default)]
struct LivePartial {
    ended: std::collections::HashSet<usize>,
    raw_args: std::collections::HashMap<usize, String>,
}

impl LivePartial {
    fn decorate(&self, message: &mut serde_json::Value) {
        if message.get("api").and_then(serde_json::Value::as_str) != Some("anthropic-messages") {
            return;
        }
        let Some(blocks) = message.get_mut("content").and_then(serde_json::Value::as_array_mut) else { return };
        for (i, block) in blocks.iter_mut().enumerate() {
            let Some(obj) = block.as_object_mut() else { continue };
            if self.ended.contains(&i) {
                continue;
            }
            if obj.get("type").and_then(serde_json::Value::as_str) == Some("toolCall") {
                obj.insert("partialJson".into(), json!(self.raw_args.get(&i).cloned().unwrap_or_default()));
            }
            obj.insert("index".into(), json!(i));
        }
    }

    /// 이벤트 하나의 메시지 칸(`message`, `assistantMessageEvent.partial`)을 원본 모양으로 고친다.
    fn shape(&mut self, event: &mut serde_json::Value) {
        let kind = event.get("type").and_then(serde_json::Value::as_str).map(str::to_string);
        let is_assistant = |m: Option<&serde_json::Value>| m.and_then(|m| m.get("role")).and_then(serde_json::Value::as_str) == Some("assistant");
        match kind.as_deref() {
            Some("message_start") if is_assistant(event.get("message")) => {
                *self = Self::default();
                if let Some(m) = event.get_mut("message") {
                    self.decorate(m);
                    if let Some(o) = m.as_object_mut() {
                        reorder_keys(o, &ASSISTANT_KEY_ORDER);
                    }
                }
            }
            Some("message_update") => {
                let inner = event.get("assistantMessageEvent").cloned().unwrap_or_default();
                let sub = inner.get("type").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
                let index = inner.get("contentIndex").and_then(serde_json::Value::as_u64).map(|i| i as usize);
                if let Some(i) = index {
                    if sub == "toolcall_delta" {
                        self.raw_args.entry(i).or_default().push_str(inner.get("delta").and_then(serde_json::Value::as_str).unwrap_or(""));
                    }
                    if sub.ends_with("_end") {
                        self.ended.insert(i);
                    }
                }
                if let Some(m) = event.get_mut("message") {
                    self.decorate(m);
                    if let Some(o) = m.as_object_mut() {
                        reorder_keys(o, &ASSISTANT_KEY_ORDER);
                    }
                }
                // 원본 `message_update`는 `assistantMessageEvent`가 `message`보다 앞이다(아래 키 정렬).
                if let Some(p) = event.get_mut("assistantMessageEvent").and_then(|inner| inner.get_mut("partial")) {
                    self.decorate(p);
                    if let Some(o) = p.as_object_mut() {
                        reorder_keys(o, &ASSISTANT_KEY_ORDER);
                    }
                }
                if let Some(o) = event.as_object_mut() {
                    reorder_keys(o, &["type", "assistantMessageEvent", "message"]);
                }
            }
            Some("message_end") if is_assistant(event.get("message")) => {
                if let Some(o) = event.get_mut("message").and_then(serde_json::Value::as_object_mut) {
                    reorder_keys(o, &ASSISTANT_KEY_ORDER);
                }
            }
            Some("turn_end") => {
                if let Some(o) = event.get_mut("message").and_then(serde_json::Value::as_object_mut) {
                    reorder_keys(o, &ASSISTANT_KEY_ORDER);
                }
            }
            Some("agent_end") => {
                if let Some(list) = event.get_mut("messages").and_then(serde_json::Value::as_array_mut) {
                    for m in list.iter_mut().filter(|m| m.get("role").and_then(serde_json::Value::as_str) == Some("assistant")) {
                        if let Some(o) = m.as_object_mut() {
                            reorder_keys(o, &ASSISTANT_KEY_ORDER);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// json 모드의 이벤트 출력 상태.
pub(crate) struct JsonSink {
    enabled: bool,
    scope: Scope,
    /// 이 실행에 새로 싣는 컨텍스트 메시지(`role: "custom"`: 있으면 `goal-mode-context`, 그다음 휘발 컨텍스트). 첫 `turn_start` 뒤에
    /// 한 번 내고 `agent_end.messages` 앞에 같은 차례로 끼운다(실측: `parity/out/host/goal-orig.txt`).
    injected: Vec<serde_json::Value>,
    volatile_emitted: bool,
    /// 이 실행에서 압축이 이력을 고쳤다. 그 뒤의 `agent_end.messages`는 새 실행의 것이라 휘발 컨텍스트가 없다(실측).
    rewritten: bool,
    /// 기본 모델 체인이 둘 이상이라 원본이 관리형 폴백으로 도는가. 이때 첫 턴의 `turn_start`는 시도(`ManagedAttemptTransaction`)에 갇혀
    /// 첫 어시스턴트 이벤트에서야 풀려, 프롬프트 메시지(휘발 컨텍스트·사용자)가 먼저 나간다(원본 `agent-loop.ts` 1186·1240: `attemptStream.push(turn_start)`).
    managed: bool,
    /// 이 실행의 첫 `turn_start`를 아직 못 봤다.
    first_turn_pending: bool,
    /// 갇힌 `turn_start`(scope가 붙은 값).
    held: Vec<serde_json::Value>,
    /// 곧 나갈 `agent_end`에 붙는 실행 집계(`telemetry`·`coverage`, 원본 `buildAgentEndEvent`).
    summary: Option<gjc_agent::RunTelemetry>,
    /// 스트리밍 중인 assistant 부분 메시지의 일시 칸 상태.
    live: LivePartial,
}

impl JsonSink {
    pub(crate) fn begin_run(&mut self, injected: Vec<serde_json::Value>) {
        self.first_turn_pending = true;
        self.injected = injected;
        self.volatile_emitted = false;
        self.rewritten = false;
    }

    /// 실행 밖(프롬프트 앞, 실행 끝)에서 세션이 내는 이벤트. scope가 없고 턴의 scope 진행에도 끼지 않는다.
    fn emit_unscoped(&mut self, event: &AgentEvent, out: &mut Out) {
        if !self.enabled {
            return;
        }
        match serde_json::to_string(event) {
            Ok(line) => out.line(&line),
            Err(e) => eprintln!("Warning: failed to serialize event: {e}"),
        }
    }

    fn emit(&mut self, event: &AgentEvent, out: &mut Out) {
        if !self.enabled {
            return;
        }
        // 갇힌 `turn_start`는 프롬프트 메시지가 아닌 첫 이벤트 앞에서 풀린다.
        if !self.held.is_empty() && !matches!(event, AgentEvent::MessageStart { message: Message::User(_) } | AgentEvent::MessageEnd { message: Message::User(_) }) {
            for value in std::mem::take(&mut self.held) {
                out.line(&value.to_string());
            }
        }
        for value in self.render(event) {
            out.line(&value.to_string());
        }
    }

    /// 이벤트 하나가 json 모드에서 내는 줄들(scope가 붙은 값). 첫 `turn_start` 뒤에는 휘발 컨텍스트 메시지 둘이 따라온다.
    pub(crate) fn render(&mut self, event: &AgentEvent) -> Vec<serde_json::Value> {
        self.scope.observe(event);
        self.rewritten |= matches!(event, AgentEvent::AutoCompactionEnd { result: Some(_), .. } | AgentEvent::MaintenanceRewritten);
        // 루프 안의 표시일 뿐 밖으로 내는 이벤트가 아니다.
        if matches!(event, AgentEvent::SteeringTaken { .. } | AgentEvent::FollowUpTaken { .. } | AgentEvent::MaintenanceRewritten) {
            return Vec::new();
        }
        let mut value = match serde_json::to_value(event) {
            Ok(value) => value,
            Err(e) => {
                eprintln!("Warning: failed to serialize event: {e}");
                return Vec::new();
            }
        };
        custom_view_in_event(&mut value);
        self.live.shape(&mut value);
        if matches!(event, AgentEvent::AgentEnd { .. })
            && !self.rewritten
            && let Some(list) = value.get_mut("messages").and_then(serde_json::Value::as_array_mut)
        {
            for v in self.injected.iter().rev() {
                list.insert(0, v.clone());
            }
        }
        let mut stamped = self.scope.stamp(value, event);
        // 원본 `agent_end`의 키 순서: type, messages, stopReason, scope, telemetry, coverage.
        if matches!(event, AgentEvent::AgentEnd { .. })
            && let Some(summary) = self.summary.take()
            && let Some(obj) = stamped.as_object_mut()
        {
            obj.insert("telemetry".into(), summary.telemetry);
            obj.insert("coverage".into(), summary.coverage);
        }
        let mut lines = vec![stamped];
        let hold = matches!(event, AgentEvent::TurnStart) && std::mem::take(&mut self.first_turn_pending) && self.managed;
        if hold {
            self.held.push(lines.remove(0));
        }
        // 관리형 폴백의 첫 시도는 turn_start가 트랜잭션에 갇혀 나중에(버려지면 아예) 나온다:
        // 프롬프트 접두(휘발 컨텍스트·사용자 메시지)는 트랜잭션 밖이라 `agent_start` 직후에 커밋된다(실측 `fb-exhaust`).
        if self.managed && matches!(event, AgentEvent::AgentStart) && !self.volatile_emitted && !self.injected.is_empty() {
            self.volatile_emitted = true;
            for v in &self.injected {
                for kind in ["message_start", "message_end"] {
                    let mut line = json!({"type": kind, "message": v});
                    if let Some(obj) = line.as_object_mut() {
                        obj.insert("scope".into(), self.scope.stamp_current());
                    }
                    lines.push(line);
                }
            }
        }
        if matches!(event, AgentEvent::TurnStart) && !self.volatile_emitted && !self.injected.is_empty() {
            self.volatile_emitted = true;
            for v in &self.injected {
                for kind in ["message_start", "message_end"] {
                    let mut line = json!({"type": kind, "message": v});
                    if let Some(obj) = line.as_object_mut() {
                        obj.insert("scope".into(), self.scope.stamp_current());
                    }
                    lines.push(line);
                }
            }
        }
        lines
    }

    /// json 이벤트를 내는 새 싱크.
    pub(crate) fn enabled() -> Self {
        JsonSink { enabled: true, scope: Scope::new(), injected: Vec::new(), volatile_emitted: false, rewritten: false, managed: false, first_turn_pending: false, held: Vec::new(), summary: None, live: LivePartial::default() }
    }
}

/// 실행기의 이벤트를 print 모드의 출력으로 잇는다.
struct PrintPort<'a> {
    sink: &'a mut JsonSink,
    out: &'a mut Out,
    /// 실패가 이벤트로 이미 나갔는가(종결 판정이 `agent_failed`를 또 내지 않게 한다).
    failure_observed: &'a mut bool,
}

impl Port for PrintPort<'_> {
    fn begin_run(&mut self, injected: Vec<serde_json::Value>) {
        self.sink.begin_run(injected);
    }
    fn emit(&mut self, event: &AgentEvent) {
        if let AgentEvent::MessageEnd { message: Message::Assistant(a) } = event {
            *self.failure_observed |= failed(a);
        }
        *self.failure_observed |= matches!(event, AgentEvent::AgentFailed { .. });
        self.sink.emit(event, self.out);
    }
    fn emit_unscoped(&mut self, event: &AgentEvent) {
        if let AgentEvent::MessageEnd { message: Message::Assistant(a) } = event {
            *self.failure_observed |= failed(a);
        }
        self.sink.emit_unscoped(event, self.out);
    }
    fn run_summary(&mut self, summary: gjc_agent::RunTelemetry) {
        self.sink.summary = Some(summary);
    }
}

pub(crate) fn last_assistant(messages: &[Message]) -> Option<&AssistantMessage> {
    messages.iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None })
}

pub(crate) fn failed(a: &AssistantMessage) -> bool {
    matches!(a.stop_reason, StopReason::Error | StopReason::Aborted)
}

fn error_text(a: &AssistantMessage) -> String {
    let reason = if a.stop_reason == StopReason::Aborted { "aborted" } else { "error" };
    sanitize_text(a.error_message.as_deref().filter(|m| !m.is_empty()).unwrap_or(&format!("Request {reason}")))
}

/// 원본 `resolvePromptSkillInvocation`: 이미지가 없고 `/skill:`로 시작하며 호출이 정확히 하나면 `skill-prompt` 메시지,
/// 아니면(사슬·모르는 이름) 파일 명령·템플릿을 펼친 사용자 메시지.
fn prompt_message(text: String, images: Vec<ImageContent>, skills: &[crate::interactive::skill_cmd::SkillCommand], files: &crate::file_commands::FileCommands) -> Result<Message, String> {
    if images.is_empty() && text.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("/skill:")) {
        let invocations = crate::interactive::skill_cmd::parse(&text, skills);
        if let [invocation] = invocations.as_slice() {
            let prompt = gjc_tools::skill::invocation_prompt(invocation.skill, &invocation.args).map_err(|e| e.to_string())?;
            return Ok(crate::runtime::skill_prompt_message(prompt, gjc_core::now_ms()));
        }
    }
    Ok(user_message(files.expand(&text), images))
}

/// 원본 `submitInput`이 나누는 입력: `/`로 시작해 localHeadless로 승인된 내장 명령은
/// 모델로 가지 않고 바로 소비된다(`executeLocalHeadlessBuiltinSlashCommand`).
enum PendingInput {
    /// `localHeadless: true`인 내장 명령(`/import-session`·`/aside`). `name`은 정규 이름.
    Local { name: &'static str, text: String, args: String },
    /// `command`는 확장 명령 후보(`/`로 시작하고 스킬 호출·이미지가 아닌 글). 확장은 런타임이 뜬 뒤에야 알므로 보낼 때 가린다.
    Prompt { message: Box<Message>, command: Option<String> },
}

fn pending_input(text: String, images: Vec<ImageContent>, skills: &[crate::interactive::skill_cmd::SkillCommand], files: &crate::file_commands::FileCommands) -> Result<PendingInput, String> {
    if let Some((name, args)) = crate::interactive::slash::parse(&text)
        && let Some(name @ ("import-session" | "aside")) = crate::interactive::slash::builtin_name(&name)
    {
        return Ok(PendingInput::Local { name, text, args });
    }
    let is_skill = images.is_empty() && text.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("/skill:")) && crate::interactive::skill_cmd::parse(&text, skills).len() == 1;
    let command = (text.starts_with('/') && images.is_empty() && !is_skill).then(|| text.clone());
    Ok(PendingInput::Prompt { message: Box::new(prompt_message(text, images, skills, files)?), command })
}

/// CLI refusal message for a session held by another live process (upstream `main.ts:1027-1033`).
fn session_held_cli_message(err: &gjc_session::ownership::SessionHeldError, print: bool, args: &Args, cwd: &Path) -> String {
    let holder = gjc_session::ownership::session_owner_holder_phrase(err.holder.as_ref());
    let source = args
        .resume
        .as_deref()
        .filter(|s| is_session_path(s))
        .map(|s| cwd.join(s).to_string_lossy().into_owned());
    let session_dir = args.session_dir.as_deref().map(|d| cwd.join(d).to_string_lossy().into_owned());
    let opts = gjc_session::ownership::ForkCommandOptions {
        print,
        source: source.as_deref(),
        session_dir: session_dir.as_deref(),
    };
    match gjc_session::ownership::session_held_fork_command(&err.session_id, opts) {
        Some(command) => {
            let short_id = err.session_id.get(..8).unwrap_or(&err.session_id);
            format!(
                "error: session {short_id} is open for writing in {holder}.\nOnly one process can write a session at a time. Close it there, or continue in a copy:\n  {command}"
            )
        }
        None => format!(
            "error: this session is open for writing in {holder}.\nOnly one process can write a session at a time. Close it there, or fork it to continue in a copy."
        ),
    }
}

pub async fn run_print_mode(args: Args, paths: Paths, cwd: PathBuf, piped: Option<String>, out: &mut Out) -> Result<u8, String> {
    let json_mode = args.mode.as_deref() == Some("json");
    gjc_session::ownership::set_session_owner_surface(gjc_session::ownership::SessionOwnerBaseSurface::Print);
    gjc_session::ownership::set_session_owner_gjc_version(crate::VERSION);
    let mut selection = Selection::resolve(&args, &paths, &cwd)?;
    if let Some(session) = selection.session.as_mut()
        && !session.is_memory()
    {
        let ownership = gjc_session::claim_set::resolve_session_ownership(
            gjc_session::claim_set::SessionOwnershipDecision::Claim {
                surface: gjc_session::ownership::SessionOwnerBaseSurface::Print.into(),
                mode: None,
            },
        );
        session.set_ownership(ownership);
        let sid = session.session_id().to_string();
        session.claim_set().bind(&sid);
        match session.claim_set().claim(&sid).await {
            Ok(_) => {}
            Err(gjc_session::claim_set::ClaimRefusalError::Held(err)) => {
                if args.continue_recent && args.resume.is_none() && args.fork.is_none() {
                    let holder = gjc_session::ownership::session_owner_holder_phrase(err.holder.as_ref());
                    eprintln!("Your most recent session is open in {holder}, so a new session was started. Run gjc --resume to pick a session.");
                    let mut fresh = match args.session_dir.as_deref() {
                        Some(d) => SessionManager::create_in(Path::new(d), &cwd),
                        None => SessionManager::create(&paths, &cwd),
                    };
                    fresh.set_ownership(ownership);
                    let fresh_id = fresh.session_id().to_string();
                    fresh.claim_set().bind(&fresh_id);
                    if let Err(refusal) = fresh.claim_set().claim(&fresh_id).await {
                        return Err(match refusal {
                            gjc_session::claim_set::ClaimRefusalError::Held(e) => session_held_cli_message(&e, true, &args, &cwd),
                            gjc_session::claim_set::ClaimRefusalError::Ownership(e) => e.operator_message,
                        });
                    }
                    *session = fresh;
                } else {
                    return Err(session_held_cli_message(&err, true, &args, &cwd));
                }
            }
            Err(gjc_session::claim_set::ClaimRefusalError::Ownership(err)) => {
                return Err(err.operator_message);
            }
        }
    }

    // 초기 메시지 (계약 §3.8 buildInitialMessage).
    let (file_text, file_images) = process_file_args(&args.file_args, &cwd, paths.home(), selection.settings.get_bool("images.autoResize").unwrap_or(true))?;
    let mut messages: std::collections::VecDeque<String> = args.messages.iter().cloned().collect();
    let mut prompts: Vec<PendingInput> = Vec::new();
    // 원본 print-mode `setSlashCommands(loadSlashCommands(...))`와 세션 생성 때 읽는 프롬프트 템플릿: `/init`·`commands/*.md`를 펼친다.
    let file_commands = crate::file_commands::FileCommands::load(&paths, &cwd, &selection.settings);
    // 원본 `session.prompt` → `resolvePromptSkillInvocation`: `/skill:이름 인자` 하나면 스킬 프롬프트로 보낸다(`skills.enableSkillCommands`와 무관).
    let skill_commands = crate::interactive::skill_cmd::resolve(crate::host::discover_skills(&paths, &cwd), true);
    if piped.is_some() || file_text.is_some() || !file_images.is_empty() {
        let mut body = file_text.unwrap_or_default();
        if let Some(first) = messages.pop_front() {
            body.push_str(&first);
        }
        let initial = match piped {
            Some(stdin) if body.is_empty() => stdin,
            Some(stdin) => format!("{stdin}\n{body}"),
            None => body,
        };
        prompts.push(pending_input(initial, file_images, &skill_commands, &file_commands)?);
    }
    for m in messages {
        prompts.push(pending_input(m, Vec::new(), &skill_commands, &file_commands)?);
    }

    // 원본 `main.ts` 2709~2717: 세션을 만든 뒤 모델 발견을 배경으로 돌린다(`refreshInBackground("online-if-uncached")`). 인쇄 모드는
    // 결과를 쓰지 않고 캐시 행만 남긴다. 기다리지 않는 따로 스레드라 끝나면 프로세스 종료와 함께 멈춘다(원본도 기다리지 않는다).
    if let Some(registry) = &selection.registry {
        let job = registry.local_discovery();
        std::thread::spawn(move || drop(job()));
    }
    let mut rt = Runtime::start(selection, &args, &paths, &cwd, json_mode);
    // 원본은 사이드카 쓰기를 큐에 줄 세워(`#queueCoordinatorRuntimeStatePersist`) Bun 작업 스레드에서 fsync한다. 같은 스레드에서 쓰면
    // 턴마다 fsync 16회가 다음 요청 앞을 막는다(2026-11-23 strace: 도구 왕복 57ms 중 44ms). 끝의 `rt.flush()`가 큐를 비운다.
    rt.sidecar_in_background();
    // 도구가 장부에 올린 메시지(monitor 알림·cron 발화·끝난 작업)는 에이전트가 멈추려 할 때 follow-up으로 전해진다.
    if let Some(scope) = rt.cfg.scope.clone() {
        rt.cfg.follow_up = Some(crate::notices::follow_up_from(scope.jobs().clone(), rt.cfg.artifacts_dir.clone()));
    }

    // 원본 print 모드: `new Set(session.configWarnings)`를 헤더보다 먼저 stderr에 낸다.
    let mut seen_warnings = std::collections::HashSet::new();
    for warning in rt.config_warnings.iter().filter(|w| seen_warnings.insert(w.as_str())) {
        eprintln!("Warning: {warning}");
    }
    if json_mode
        && let Some(header) = rt.session.as_ref().map(|s| s.header()).or(rt.anonymous_header.as_ref()) {
            out.line(&header.to_string());
        }

    // Ctrl-C는 진행 중인 요청과 도구를 취소한다.
    let cancel = Cancel::new();
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.cancel();
        }
    });
    // SIGTERM·SIGHUP도 Ctrl-C처럼 진행 중인 요청을 끊어 받은 데까지(`aborted`) 세션에 남기고 128+신호 번호로 끝난다.
    // 원본 0.20.0 print는 이때 세션 파일도 출력도 없이 0으로 끝난다(2026-11-23 실측) — 일을 잃고 성공으로 보이므로 따르지 않는다.
    let signal_exit = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    for (kind, code) in [(tokio::signal::unix::SignalKind::terminate(), 143u8), (tokio::signal::unix::SignalKind::hangup(), 129u8)] {
        if let Ok(mut sig) = tokio::signal::unix::signal(kind) {
            let (cancel, exit) = (cancel.clone(), signal_exit.clone());
            tokio::spawn(async move {
                if sig.recv().await.is_some() {
                    exit.store(code, std::sync::atomic::Ordering::Relaxed);
                    cancel.cancel();
                }
            });
        }
    }

    // 확장 `session_start`(원본 `initializeExtensions`: print는 화면이 없다).
    rt.start_extensions(false).await;
    let mut json_failure_observed = false;
    let mut sink = JsonSink { enabled: json_mode, scope: Scope::new(), injected: Vec::new(), volatile_emitted: false, rewritten: false, managed: rt.fallback.is_some(), first_turn_pending: false, held: Vec::new(), summary: None, live: LivePartial::default() };
    let mut turn_messages: Vec<Message> = Vec::new();
    // 마지막 실행이 끝났을 때의 마지막 assistant 메시지. 실행 뒤의 압축이 이력을 고쳐도 답은 이것으로 낸다.
    let mut answer: Option<AssistantMessage> = None;
    let mut submitted = false;
    // 소비된 명령의 종료 코드(원본 `command.exitCode` → `process.exitCode`).
    let mut command_exit: Option<u8> = None;
    // 원본 `lastPromptMessageStart`: 프롬프트를 넣는 시점의 메시지 수. 종결 판정은 끝난 뒤의 이력을 이 위치부터 자른다.
    // 압축이 이력을 이 위치보다 짧게 줄이면(프롬프트 앞 압축) 자른 조각이 비어 빈 응답 실패가 된다.
    let mut turn_start: Option<usize> = None;
    for pending in prompts {
        match pending {
            PendingInput::Local { name, text, args } => {
                // 원본 `submitInput`: 명령이 소비되면 프롬프트는 넣지 않고 결과를 출력한다.
                let (output, code) = if name == "aside" {
                    let (home, cwd) = (paths.home().to_path_buf(), cwd.clone());
                    tokio::task::spawn_blocking(move || crate::aside::handle(&args, &cwd, &home)).await.unwrap_or_else(|e| (format!("Aside CLI failed: {e}"), None))
                } else {
                    match crate::session_import::run_session_import_command(&args, &paths, &cwd) {
                        crate::session_import::ImportOutcome::Imported(result) => {
                            (crate::session_import::format_import_summary(&result), None)
                        }
                        crate::session_import::ImportOutcome::Error(message) => (message, Some(1u8)),
                    }
                };
                if json_mode {
                    let command = text.split_whitespace().next().unwrap_or("");
                    out.line(&json!({"type":"local_command_output","command":command,"output":output}).to_string());
                } else {
                    out.line(&output);
                }
                if let Some(code) = code {
                    command_exit = Some(code);
                }
            }
            PendingInput::Prompt { message: prompt, command } => {
                // 원본 `prompt()`: 스킬 호출 다음, 파일 명령을 펼치기 전에 확장 명령을 먼저 실행하고 실행은 열지 않는다.
                let extensions = rt.extensions.clone();
                // 명령도 보낸 프롬프트다: 마지막 프롬프트가 명령이면 그 뒤 메시지가 없어 원본처럼 "Turn completed without assistant text."(종료 1)이다.
                if let Some((name, args)) = command.as_deref().and_then(|text| extensions.match_command(text)) {
                    submitted = true;
                    turn_start = Some(rt.history().len());
                    // 명령 ctx의 `getContextUsage`는 지금 값이고, 명령이 맡긴 세션 조작(`ctx.compact`)은 명령이 도는 동안 여기서 실행한다.
                    extensions.set_context_usage(rt.context_usage());
                    let (op_tx, mut op_rx) = tokio::sync::mpsc::unbounded_channel();
                    extensions.set_op_sink(Some(std::sync::Arc::new(move |op| {
                        let _ = op_tx.send(op);
                    })));
                    let command = extensions.run_command(&name, args);
                    tokio::pin!(command);
                    loop {
                        tokio::select! {
                            _ = &mut command => break,
                            Some(op) = op_rx.recv() => {
                                let outcome = rt.serve_extension_op(&op, &cancel).await;
                                extensions.reply_op(op.id, outcome);
                            }
                        }
                    }
                    extensions.set_op_sink(None);
                    continue;
                }
                let mut port = PrintPort { sink: &mut sink, out: &mut *out, failure_observed: &mut json_failure_observed };
                submitted = true;
                turn_start = Some(rt.history().len());
                let Some(mut done) = rt.prompt(*prompt, &cancel, &mut port).await else { break };
                // 확장이 실행 중 `nextTurn`+`triggerTurn`으로 맡긴 메시지가 있으면 실행이 끝난 뒤 그것들로 새 턴을 연다(원본 `#queueHiddenNextTurnMessage`).
                while !cancel.is_cancelled()
                    && let Some(next) = rt.extensions.take_next_turn_trigger()
                {
                    let Some(next_done) = rt.prompt(next, &cancel, &mut port).await else { break };
                    done = next_done;
                }
                answer = done.answer;
                turn_messages = done.new_messages;
                if cancel.is_cancelled() {
                    break;
                }
            }
        }
    }
    // 활성 목표가 남았으면 이어간다(원본 `#checkGoalCompletion`). 실측: print는 첫 `prompt()`가 끝나면 이어가기를 한 번만 기다리고,
    // 그다음 이어가기는 `agent_start`·`turn_start`만 내고 모델 요청 없이 dispose로 잘린다. 시작 때 목표를 되살리지 않으므로
    // (이어받은 세션에서도 `goal get`은 `No active goal.`) 이 세션에서 만든 목표만 이어간다.
    if submitted {
        let mut port = PrintPort { sink: &mut sink, out: &mut *out, failure_observed: &mut json_failure_observed };
        let reminder = rt.goal_after_run(cancel.is_cancelled(), false);
        rt.flush_goal_effects(&mut port);
        // 압축이 건 이어 가기를 이미 돌았으면 그것이 기다린 이어 가기다: 다음 이어 가기는 시작 이벤트만 낸다(실측 wfultragoal).
        if rt.auto_continued() {
            if reminder.is_some() {
                port.emit(&AgentEvent::AgentStart);
                port.emit(&AgentEvent::TurnStart);
            }
        } else if let Some(reminder) = reminder
            && let Some(done) = rt.continue_goal(reminder, &cancel, &mut port).await
        {
            answer = done.answer;
            turn_messages = done.new_messages;
            let again = rt.goal_after_run(cancel.is_cancelled(), false);
            rt.flush_goal_effects(&mut port);
            if again.is_some() {
                port.emit(&AgentEvent::AgentStart);
                port.emit(&AgentEvent::TurnStart);
            }
        }
    }
    rt.flush();
    // 원본 dispose의 `session_shutdown`: 처리기가 끝날 때까지 기다린 뒤 호스트를 닫는다.
    rt.shutdown_extensions().await;
    if let Some(s) = rt.session.as_mut() {
        s.claim_set().release_all();
    }
    gjc_session::ownership::persist_session_ownership_counters(true, crate::VERSION);

    // 종결 판정 (계약 §4.2-7).
    let mut exit: u8 = command_exit.unwrap_or(0);
    if let Some(start) = turn_start {
        turn_messages = rt.history().get(start..).unwrap_or_default().to_vec();
    }
    let last = last_assistant(&turn_messages);
    let failure: Option<(&str, String)> = if !submitted {
        None
    } else {
        match last {
            None => Some(("empty_response", "Turn completed without assistant text.".into())),
            Some(a) if failed(a) && a.error_message.as_deref() != Some(SILENT_ABORT_MARKER) => Some(("assistant_error", error_text(a))),
            Some(a) if failed(a) => None,
            Some(a) if a.text().trim().is_empty() => Some(("empty_response", "Turn completed without assistant text.".into())),
            Some(_) => None,
        }
    };
    if let Some((code, message)) = &failure {
        exit = 1;
        if json_mode && !json_failure_observed {
            out.line(&json!({"type":"agent_failed","error":{"code":code,"message":message}}).to_string());
        } else if !json_mode && *code == "empty_response" {
            eprintln!("Turn completed without assistant text.");
        }
    }

    if !json_mode
        && let Some(a) = answer.as_ref() {
            let silent = a.error_message.as_deref() == Some(SILENT_ABORT_MARKER);
            if failed(a) && !silent {
                if a.stop_reason == StopReason::Error && gjc_ai::is_context_overflow(a, rt.cfg.model.context_window) {
                    let provider = a.error_message.as_deref().map(|m| format!(" (provider error: {})", sanitize_text(m))).unwrap_or_default();
                    // 원본 `formatContextOverflowError`: 안내는 `session.autoCompactionEnabled`(설정만 본다: 세션 파일이 없어도 참)로 가른다.
                    let compaction = gjc_session::compaction::CompactionSettings::from_settings(rt.settings());
                    let guidance = if compaction.enabled && compaction.strategy != gjc_session::compaction::Strategy::Off {
                        "Context window exhausted: automatic compaction ran but could not reduce the request below the model's context limit. Reduce the input size (smaller file reads / tool output), raise the compaction threshold, or switch to a larger-context model."
                    } else {
                        "Context window exhausted and automatic compaction is disabled. Enable it (compaction.enabled=true with a non-off compaction.strategy) so GJC can compact and continue, reduce the input size, or switch to a larger-context model."
                    };
                    eprintln!("{guidance}{provider}");
                    exit = CONTEXT_OVERFLOW_EXIT_CODE;
                } else {
                    eprintln!("{}", error_text(a));
                    exit = 1;
                }
            } else if !failed(a) {
                if let Some(m) = a.error_message.as_deref() {
                    eprintln!("{}", sanitize_text(m));
                }
                for block in &a.content {
                    if let AssistantContent::Text(t) = block {
                        out.write(&sanitize_text(&t.text));
                        out.write("\n");
                    }
                }
            }
        }
    out.flush();
    match signal_exit.load(std::sync::atomic::Ordering::Relaxed) {
        0 => Ok(exit),
        code => Ok(code),
    }
}

/// 원본 `formatNumber`(`utils/src/format.ts:35`): 1000 미만은 그대로, 위로는 K/M/B. 1만 미만은 소수 1자리(`.0` 제거), 그 위는 반올림하되 다음 단위로 넘지 않는다.
fn format_number(n: u64) -> String {
    // JS `toFixed(1)`: 정확히 중간인 값(.25·.75)은 올림. Rust `{:.1}`은 짝수 쪽이라 따로 처리한다.
    let trim1 = |x: f64| {
        let quarters = x * 4.0;
        let s = if quarters.fract() == 0.0 && (quarters as u64) % 2 == 1 { format!("{:.1}", ((x * 10.0).floor() + 1.0) / 10.0) } else { format!("{x:.1}") };
        s.strip_suffix(".0").map_or(s.clone(), str::to_string)
    };
    let round_below = |x: f64, next_unit: f64| x.round().min(next_unit - 1.0) as u64;
    let f = n as f64;
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{}K", trim1(f / 1e3)),
        10_000..=999_999 => format!("{}K", round_below(f / 1e3, 1_000.0)),
        1_000_000..=9_999_999 => format!("{}M", trim1(f / 1e6)),
        10_000_000..=999_999_999 => format!("{}M", round_below(f / 1e6, 1_000.0)),
        1_000_000_000..=9_999_999_999 => format!("{}B", trim1(f / 1e9)),
        _ => format!("{}B", (f / 1e9).round() as u64),
    }
}

/// 원본 `fuzzyFilter`(`tui/src/fuzzy.ts`)의 통과 여부. 공백으로 나눈 토큰이 모두 부분 수열로 맞아야 한다.
/// 직접 맞지 않으면 문자·숫자가 붙은 자리를 맞바꾼 질의도 시도한다. 점수 순서는 뒤에서 표가 다시 정렬하므로 쓰지 않는다.
fn fuzzy_matches(query: &str, text: &str) -> bool {
    let text = text.to_lowercase();
    query.split_whitespace().all(|token| {
        let q: Vec<char> = token.to_lowercase().chars().collect();
        if is_subsequence(&q, &text) {
            return true;
        }
        (0..q.len().saturating_sub(1)).any(|i| {
            let swap = (q[i].is_ascii_lowercase() && q[i + 1].is_ascii_digit()) || (q[i].is_ascii_digit() && q[i + 1].is_ascii_lowercase());
            if !swap {
                return false;
            }
            let mut v = q.clone();
            v.swap(i, i + 1);
            is_subsequence(&v, &text)
        })
    })
}

fn is_subsequence(needle: &[char], hay: &str) -> bool {
    let mut it = hay.chars();
    needle.iter().all(|c| it.any(|h| h == *c))
}

fn render_table<const N: usize>(header: [&str; N], rows: &[[String; N]], out: &mut Out) {
    let widths: Vec<usize> = (0..N).map(|c| rows.iter().map(|r| r[c].chars().count()).chain([header[c].len()]).max().unwrap_or(0)).collect();
    let render = |cells: &[&str; N]| cells.iter().zip(&widths).map(|(s, w)| format!("{s:<w$}", w = *w)).collect::<Vec<_>>().join("  ");
    out.write(&render(&header));
    out.write("\n");
    for r in rows {
        out.write(&render(&r.each_ref().map(String::as_str)));
        out.write("\n");
    }
}

/// `--list-models`: "Canonical models"·"Provider models" 표. 원본 `cli/list-models.ts`.
pub fn list_models(registry: &ModelRegistry, pattern: Option<&str>, out: &mut Out) {
    let listing = registry.listing();
    if listing.is_empty() {
        out.write("No models available. Set API keys in environment variables.\n");
        return;
    }
    let mut models: Vec<&gjc_session::ListedModel> = listing.iter().collect();
    if let Some(p) = pattern.filter(|p| !p.trim().is_empty()) {
        models.retain(|m| fuzzy_matches(p, &format!("{} {}", m.provider, m.id)));
    }
    let catalog_order = registry.catalog_order();
    let canonical: Vec<[String; 5]> = gjc_session::canonical_rows(&models, &|p| registry.provider_rank(p), &|sel| catalog_order.get(sel).copied().unwrap_or(usize::MAX), &gjc_session::canonical_labels(&registry.host_listing()))
        .into_iter()
        .map(|r| [r.canonical, r.selected, r.variants.to_string(), format_number(r.context), format_number(r.max_out)])
        .collect();
    if models.is_empty() && canonical.is_empty() {
        out.write(&format!("No models matching \"{}\"\n", pattern.unwrap_or("")));
        return;
    }
    models.sort_by(|a, b| gjc_session::locale_compare(&a.provider, &b.provider).then_with(|| gjc_session::locale_compare(&a.id, &b.id)));
    let rows: Vec<[String; 6]> = models
        .iter()
        .map(|m| {
            let thinking = if !m.thinking_levels.is_empty() {
                m.thinking_levels.join(",")
            } else if m.reasoning {
                "yes".into()
            } else {
                "-".into()
            };
            [m.provider.clone(), m.id.clone(), format_number(m.context_window), format_number(m.max_tokens), thinking, if m.images { "yes" } else { "no" }.into()]
        })
        .collect();
    if !canonical.is_empty() {
        out.write("Canonical models\n");
        render_table(["canonical", "selected", "variants", "context", "max-out"], &canonical, out);
        if !rows.is_empty() {
            out.write("\n");
        }
    }
    if !rows.is_empty() {
        out.write("Provider models\n");
        render_table(["provider", "model", "context", "max-out", "thinking", "images"], &rows, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 턴_사이에_들어온_사용자_메시지는_다음_시도의_scope를_받는다() {
        let user = Message::User(UserMessage { provider_payload: None, content: UserContent::Text("u".into()), synthetic: None, custom: None, attribution: None, timestamp: 0 });
        // `turn_end`의 메시지 종류는 scope 판단에 쓰지 않는다.
        let assistant = user.clone();
        let mut s = Scope::new();
        let mut seen = Vec::new();
        for e in [
            AgentEvent::AgentStart,
            AgentEvent::TurnStart,
            AgentEvent::MessageEnd { message: user.clone() },
            AgentEvent::TurnEnd { message: assistant.clone(), tool_results: vec![] },
            AgentEvent::MessageStart { message: user.clone() },
            AgentEvent::MessageEnd { message: user.clone() },
            AgentEvent::TurnStart,
            AgentEvent::TurnEnd { message: assistant, tool_results: vec![] },
            AgentEvent::TurnStart,
        ] {
            s.observe(&e);
            seen.push(s.stamp_current()["generation"].as_u64().unwrap());
        }
        // 첫 프롬프트의 사용자 메시지는 첫 시도, 턴 사이 메시지는 다음 시도. 그 뒤 `turn_start`는 다시 올리지 않는다.
        assert_eq!(seen, [1, 1, 1, 1, 2, 2, 2, 2, 3]);
    }

    #[test]
    fn number_formatting_boundaries() {
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1000), "1K");
        assert_eq!(format_number(1500), "1.5K");
        assert_eq!(format_number(128_000), "128K");
        assert_eq!(format_number(272_000), "272K");
        // 반올림: 32768 → 33K, 65536 → 66K, 1_100_000 → 1.1M, 999_999 → 999K(다음 단위로 넘지 않는다).
        assert_eq!(format_number(32_768), "33K");
        assert_eq!(format_number(65_536), "66K");
        assert_eq!(format_number(1_100_000), "1.1M");
        assert_eq!(format_number(999_999), "999K");
        assert_eq!(format_number(1_250), "1.3K");
        assert_eq!(format_number(4_096), "4.1K");
        assert_eq!(format_number(222_222), "222K");
        assert_eq!(format_number(8_888), "8.9K");
        assert_eq!(format_number(12_500_000_000), "13B");
        assert_eq!(format_number(1_048_576), "1M");
    }

    #[test]
    fn file_args_wrap_text_detect_images_and_report_missing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hello").unwrap();
        std::fs::write(d.path().join("p.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::fs::write(d.path().join("empty.txt"), "").unwrap();
        let (text, images) = process_file_args(&["a.txt".into(), "p.png".into(), "empty.txt".into()], d.path(), d.path(), true).unwrap();
        let a = d.path().join("a.txt");
        let p = d.path().join("p.png");
        assert_eq!(text.unwrap(), format!("<file name=\"{}\">\nhello\n</file>\n<file name=\"{}\"></file>\n", a.display(), p.display()));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        let err = process_file_args(&["nope.txt".into()], d.path(), d.path(), true).unwrap_err();
        assert_eq!(err, format!("Error: File not found: {}", d.path().join("nope.txt").display()));
    }

    fn 시험_레지스트리() -> ModelRegistry {
        let yaml = "providers:\n  p:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models:\n      - {id: plain}\n      - {id: think, reasoning: true}\n";
        ModelRegistry::from_yaml(yaml, gjc_session::CredentialEnv::from_map(Default::default())).unwrap()
    }

    #[test]
    fn 이어받은_세션의_모델은_명시한_모델보다_뒤이고_설정보다_앞이다() {
        let registry = 시험_레지스트리();
        let yml = Path::new("/x/models.yml");
        let settings = Settings::from_layers(json!({"modelRoles": {"default": "p/plain"}}), json!({}), Vec::new());
        let saved = Saved { models: vec!["gone/model".into(), "p/think".into()], thinking: Some("inherit".into()) };
        let pick = |args: &Args, settings: &Settings, saved: &Saved| select_model(args, &registry, settings, yml, saved).map(|(m, e)| (m.id, e));

        let (id, _) = pick(&Args::default(), &settings, &saved).unwrap();
        assert_eq!(id, "think", "레지스트리에 없는 후보는 건너뛰고 세션에 적힌 다음 후보를 써야 한다");
        let (id, _) = pick(&Args { model: Some("p/plain".into()), ..Args::default() }, &settings, &saved).unwrap();
        assert_eq!(id, "plain", "명시한 --model이 세션보다 앞서야 한다");
        let (id, _) = pick(&Args::default(), &settings, &Saved::default()).unwrap();
        assert_eq!(id, "plain", "세션에 적힌 모델이 없으면 설정의 기본 모델이어야 한다");
        let current = Settings::from_layers(json!({"modelRoles": {"default": "p/plain"}, "session": {"resumeModelBehavior": "useCurrentDefault"}}), json!({}), Vec::new());
        let (id, _) = pick(&Args::default(), &current, &saved).unwrap();
        assert_eq!(id, "plain", "useCurrentDefault면 세션의 모델을 되살리지 않아야 한다");
        let none = Settings::from_layers(json!({}), json!({}), Vec::new());
        let (id, _) = pick(&Args::default(), &none, &Saved::default()).unwrap();
        assert_eq!(id, "plain", "설정에 기본 모델이 없으면 쓸 수 있는 첫 모델이어야 한다");
        let empty = ModelRegistry::from_yaml("", gjc_session::CredentialEnv::from_map(Default::default())).unwrap();
        let err = select_model(&Args::default(), &empty, &none, yml, &Saved::default()).unwrap_err();
        assert!(err.starts_with("No models available. Model selection only shows configured providers."), "쓸 수 있는 모델이 없을 때의 문구가 달라졌다: {err}");
    }

    #[test]
    fn 기본_모델이_없으면_공급자_기본_모델표_순서로_첫_모델을_고른다() {
        let model = |id: &str| format!("      - {{id: {id}}}\n");
        let provider = |name: &str, ids: &[&str]| format!("  {name}:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models:\n{}", ids.iter().map(|i| model(i)).collect::<String>());
        // 공급자 우선순위는 카탈로그 첫 등장 순서(`automaticProviderOrder`)라서 zzz·openai·anthropic 순이다. 표에 있는 공급자의 기본 모델만 앞세운다.
        let yaml = format!("providers:\n{}{}{}", provider("zzz", &["z1"]), provider("openai", &["gpt-4", "gpt-5.4"]), provider("anthropic", &["claude-old", "claude-sonnet-5"]));
        let registry = ModelRegistry::from_yaml(&yaml, gjc_session::CredentialEnv::from_map(Default::default())).unwrap();
        let none = Settings::from_layers(json!({}), json!({}), Vec::new());
        let (m, _) = select_model(&Args::default(), &registry, &none, Path::new("/x/models.yml"), &Saved::default()).unwrap();
        assert_eq!((m.provider.as_str(), m.id.as_str()), ("openai", "gpt-5.4"), "기본 모델이 있는 공급자가 카탈로그 앞쪽 공급자(zzz)보다 먼저다");
        let no_openai = registry.with_models(registry.all().iter().filter(|m| m.provider != "openai").cloned().collect());
        let (m, _) = select_model(&Args::default(), &no_openai, &none, Path::new("/x/models.yml"), &Saved::default()).unwrap();
        assert_eq!((m.provider.as_str(), m.id.as_str()), ("anthropic", "claude-sonnet-5"), "claude-old가 앞에 있어도 공급자 기본 모델이 먼저다");
        let unknown = registry.with_models(registry.all().iter().filter(|m| m.provider == "zzz").cloned().collect());
        let (m, _) = select_model(&Args::default(), &unknown, &none, Path::new("/x/models.yml"), &Saved::default()).unwrap();
        assert_eq!(m.id, "z1", "표에 없는 공급자뿐이면 카탈로그 순서의 첫 모델이다");
    }

    #[test]
    fn 명시한_model은_자격과_무관한_전체_목록에서_고른다() {
        // 자격이 하나도 없는 레지스트리에서도 번들 모델이 뽑힌다(키 확인은 시작 단계의 일). 원본 실측: `No API key for anthropic/claude-sonnet-4-5`.
        let registry = ModelRegistry::from_yaml("", gjc_session::CredentialEnv::from_map(Default::default())).unwrap();
        let none = Settings::from_layers(json!({}), json!({}), Vec::new());
        let yml = Path::new("/x/models.yml");
        let pick = |model: &str, provider: Option<&str>| {
            let args = Args { model: Some(model.to_string()), provider: provider.map(str::to_string), ..Args::default() };
            select_model(&args, &registry, &none, yml, &Saved::default()).map(|(m, e)| (format!("{}/{}", m.provider, m.id), e))
        };
        assert_eq!(pick("anthropic/claude-sonnet-4-5", None).unwrap().0, "anthropic/claude-sonnet-4-5");
        assert_eq!(pick("claude-sonnet:high", None).unwrap(), ("kilo/~anthropic/claude-sonnet-latest".to_string(), Some(Effort::High)));
        assert_eq!(pick("claude-sonnet-4-5", Some("anthropic")).unwrap().0, "anthropic/claude-sonnet-4-5");
        // 공급자·`:`가 없는 못 찾은 모델은 확장이 늦게 등록할 수 있어 늦춘 해석 문구로, 있으면 해석기 문구 그대로 끝난다.
        assert_eq!(pick("nope/x", None).unwrap_err(), "Model \"nope/x\" not found\n\nAdvanced manual config remains available at /x/models.yml");
        assert_eq!(pick("nope:high", None).unwrap_err(), "Model \"nope:high\" not found. Use --list-models to see available models.");
        assert_eq!(pick("x", Some("nope")).unwrap_err(), "Unknown provider \"nope\". Use --list-models to see available providers/models.");
        // 이미지 전용 모델: 공급자를 주면 안내로 끝나고, 아니면 늦춘 해석이 그대로 쓴다.
        assert_eq!(pick("gpt-image-2", Some("openai")).unwrap_err(), gjc_session::cli_resolve::IMAGE_ONLY_CHAT_MESSAGE);
        assert_eq!(pick("openai/gpt-image-2", None).unwrap().0, "openai/gpt-image-2");
    }

    #[test]
    fn 저장된_체인을_못_살리면_같은_공급자의_모델로_대신하거나_원본_문구로_실패한다() {
        let registry = 시험_레지스트리();
        let yml = Path::new("/x/models.yml");
        let none = Settings::from_layers(json!({}), json!({}), Vec::new());
        let pick = |models: &[&str], settings: &Settings| {
            let saved = Saved { models: models.iter().map(|m| m.to_string()).collect(), thinking: None };
            select_model(&Args::default(), &registry, settings, yml, &saved).map(|(m, _)| format!("{}/{}", m.provider, m.id))
        };
        assert!(pick(&["p/zzz"], &none).unwrap().starts_with("p/"), "머리와 같은 공급자의 모델로 대신한다");
        let err = pick(&["ghost/x", "ghost/y"], &none).unwrap_err();
        assert!(err.starts_with("Could not restore model ghost/x -> ghost/y. No other ghost model is available; run /model to choose one"), "{err}");
        let configured = Settings::from_layers(json!({"modelRoles": {"default": "p/plain"}}), json!({}), Vec::new());
        assert_eq!(pick(&["ghost/x"], &configured).unwrap(), "p/plain", "설정에 기본 모델이 있으면 그것으로 간다");
    }

    #[test]
    fn 이어받은_세션의_thinking은_명시값_다음이고_inherit은_평소_순서로_간다() {
        let registry = 시험_레지스트리();
        let yml = Path::new("/x/models.yml");
        let settings = Settings::from_layers(json!({"defaultThinkingLevel": "low"}), json!({}), Vec::new());
        let effort = |args: Args, thinking: Option<&str>| {
            let saved = Saved { models: vec!["p/think".into()], thinking: thinking.map(str::to_string) };
            select_model(&args, &registry, &settings, yml, &saved).unwrap().1
        };
        assert_eq!(effort(Args::default(), Some("high")), Effort::parse("high"), "세션에 적힌 수준을 되살려야 한다");
        assert_eq!(effort(Args::default(), Some("off")), None, "세션에 off가 적혀 있으면 꺼야 한다");
        assert_eq!(effort(Args::default(), Some("inherit")), Effort::parse("low"), "inherit이면 설정의 기본 수준으로 가야 한다");
        assert_eq!(effort(Args::default(), None), Effort::parse("low"), "thinking 엔트리가 없으면 설정의 기본 수준이어야 한다");
        assert_eq!(effort(Args { thinking: Some(Effort::parse("medium")), ..Args::default() }, Some("high")), Effort::parse("medium"), "명시한 --thinking이 세션보다 앞서야 한다");
        let plain = Saved { models: vec!["p/plain".into()], thinking: Some("high".into()) };
        assert_eq!(select_model(&Args::default(), &registry, &settings, yml, &plain).unwrap().1, None, "추론을 지원하지 않는 모델에는 수준을 주지 않아야 한다");
    }
}
