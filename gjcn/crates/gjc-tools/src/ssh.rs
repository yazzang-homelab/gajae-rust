//! `ssh` 도구: 설정한 원격 호스트에서 명령 하나를 돌린다(원본 `tools/ssh.ts`, `ssh/ssh-executor.ts`).
//!
//! 호스트는 `ssh.json`에서 처음 쓸 때 읽는다([`crate::ssh_config`]). 호스트가 없으면 원본처럼 `Tool "ssh" failed to load`로 실패한다.
//! 원격 출력은 `<untrusted-content>`로 감싸 모델에 준다. 감싼 글이 `tools.maxInlineResultBytes`(12 KiB)를 넘으면 전체를
//! 산출물로 저장하고 머리·꼬리(가운데 생략)만 인라인으로 준다.
//!
//! # 미구현
//! - 출력 싱크의 머리 창(`tools.artifactHeadBytes`): 이 재구현의 싱크는 꼬리 창만 두므로, 싱크 창(50 KiB)을 넘는 원격 출력의
//!   인라인 모양이 원본(머리+꼬리)과 다르다. 그보다 작은 출력은 원본과 같다.
//! - sshfs 마운트(`sshfs-mount.ts`): 이 장비에 `sshfs`가 없어 원본도 건너뛰는 경로다. 구현하지 않았다.
//! - 세션이 쥔 산출물 발행기(`captureArtifactPublication`)와 TUI 렌더러(`sshToolRenderer`).
//! - 설정 해석: `tools.maxInlineResultBytes`·`tools.artifactHeadBytes`·`tools.artifactTailLines`는 원본 기본값으로 고정이다.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt as _;

use crate::meta::{Direction, ResultBuilder, TruncationOptions, format_artifact_reference, truncation_meta_from_result};
use crate::prompt_text::{escape_prompt_metadata, wrap_untrusted_content};
use crate::sink::{OutputSink, OutputSummary};
use crate::ssh_config::{SshHost, load_hosts};
use crate::ssh_conn::{HostInfo, Os, Shell, SshConn};
use crate::trunc::{MiddleBudget, TruncationResult, WindowKind, truncate_middle, truncate_middle_windows, truncate_tail};

const DESCRIPTION: &str = include_str!("../prompts/ssh.md");
const SINK_TAIL_BYTES: usize = 50 * 1024;
const MAX_COLUMNS: usize = 768;
const INLINE_CAP: usize = 12 * 1024;
const ARTIFACT_HEAD_BYTES: usize = 20 * 1024;
const ARTIFACT_TAIL_LINES: usize = 500;
const FENCE_OVERHEAD: usize = "<untrusted-content>\n".len() + "\n</untrusted-content>".len();
const INLINE_MARKER_RESERVE: usize = 256;
const CLOSER_RAW_BYTES: usize = "</untrusted-content>".len();
const CLOSER_ESCAPED_BYTES: usize = "&lt;/untrusted-content&gt;".len();
const KILL_GRACE: Duration = Duration::from_secs(2);

struct Loaded {
    names: Vec<String>,
    hosts: BTreeMap<String, SshHost>,
}

/// `ssh` 도구.
pub struct SshTool {
    agent_dir: PathBuf,
    home: PathBuf,
    conn: SshConn,
    loaded: OnceLock<Loaded>,
    description: OnceLock<String>,
}

impl SshTool {
    /// `config_root`는 `~/.gjc`, `agent_dir`는 `~/.gjc/agent`에 해당한다.
    pub fn new(config_root: PathBuf, agent_dir: PathBuf, home: PathBuf) -> Self {
        Self { conn: SshConn::new(&config_root), agent_dir, home, loaded: OnceLock::new(), description: OnceLock::new() }
    }

    /// 열어 둔 ControlMaster 연결을 모두 닫는다(원본 `closeAllConnections`).
    pub async fn close_all(&self) {
        self.conn.close_all().await;
    }

    fn load(&self, cwd: &std::path::Path) -> Result<&Loaded, ToolError> {
        if let Some(l) = self.loaded.get() {
            return Ok(l);
        }
        let (names, hosts) = load_hosts(cwd, &self.agent_dir, &self.home);
        if names.is_empty() {
            return Err(ToolError::new("Tool \"ssh\" failed to load"));
        }
        let description = format_description(&self.conn, &names, &hosts);
        let _ = self.description.set(description);
        Ok(self.loaded.get_or_init(|| Loaded { names, hosts }))
    }
}

fn format_host_entry(conn: &SshConn, host: &SshHost) -> String {
    let shell = match conn.get_host_info_for_host(host) {
        None => "detecting...".to_string(),
        Some(info) => match info.os {
            Os::Windows if info.compat_enabled => format!("windows/{}", info.compat_shell.unwrap_or("bash")),
            Os::Windows if info.shell == Shell::Powershell => "windows/powershell".to_string(),
            Os::Windows => "windows/cmd".to_string(),
            Os::Linux => format!("linux/{}", info.shell.as_str()),
            Os::Macos => format!("macos/{}", info.shell.as_str()),
            Os::Unknown => format!("unknown/{}", info.shell.as_str()),
        },
    };
    format!("- {} ({}) | {shell}", escape_prompt_metadata(&host.name, false), escape_prompt_metadata(&host.host, false))
}

fn format_description(conn: &SshConn, names: &[String], hosts: &BTreeMap<String, SshHost>) -> String {
    let list = names.iter().filter_map(|n| hosts.get(n)).map(|h| format_host_entry(conn, h)).collect::<Vec<_>>().join("\n");
    format!("{DESCRIPTION}\n\nAvailable hosts:\n{}", wrap_untrusted_content(&list))
}

fn quote_remote_path(value: &str) -> String {
    if value.is_empty() { "''".to_string() } else { format!("'{}'", value.replace('\'', "'\\''")) }
}

fn quote_powershell_path(value: &str) -> String {
    if value.is_empty() { "''".to_string() } else { format!("'{}'", value.replace('\'', "''")) }
}

fn quote_cmd_path(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// 원본 `buildRemoteCommand`(`tools/ssh.ts`).
fn build_remote_command(command: &str, cwd: Option<&str>, info: &HostInfo) -> String {
    let Some(cwd) = cwd.filter(|c| !c.is_empty()) else { return command.to_string() };
    if info.os == Os::Windows && !info.compat_enabled {
        if info.shell == Shell::Powershell {
            return format!("Set-Location -Path {}; {command}", quote_powershell_path(cwd));
        }
        return format!("cd /d {} && {command}", quote_cmd_path(cwd));
    }
    format!("cd -- {} && {command}", quote_remote_path(cwd))
}

/// 모델에 줄 원격 출력의 틀.
struct RemoteFrame {
    text: String,
    truncation: Option<TruncationResult>,
    direction: Option<Direction>,
    shrunk: bool,
    visible_lines: usize,
    visible_bytes: usize,
}

fn exceeds_inline_cap(output: &str) -> bool {
    wrap_untrusted_content(output).len() > INLINE_CAP
}

fn frame_full(output: &str) -> RemoteFrame {
    RemoteFrame { text: wrap_untrusted_content(output), truncation: None, direction: None, shrunk: false, visible_lines: 0, visible_bytes: 0 }
}

/// 원본 `frameShrunkRemoteOutput`: 인라인 창으로 자른 뒤 그 발췌를 감싼다. 전체가 이미 저장된 뒤에만 부른다.
fn frame_shrunk(output: &str) -> RemoteFrame {
    let cap = INLINE_CAP;
    let escaped_room = cap.saturating_sub(FENCE_OVERHEAD).saturating_sub(INLINE_MARKER_RESERVE).max(1);
    let mut budget = (escaped_room * CLOSER_RAW_BYTES / CLOSER_ESCAPED_BYTES).max(1);
    let head_bytes = ARTIFACT_HEAD_BYTES;
    let tail_lines = ARTIFACT_TAIL_LINES;
    let head_budget = (head_bytes.min(escaped_room / 2) * CLOSER_RAW_BYTES / CLOSER_ESCAPED_BYTES).max(1);
    let cut = |max_bytes: usize| -> (TruncationResult, crate::trunc::ReadWindow) {
        if head_bytes > 0 {
            let b = MiddleBudget { max_bytes, max_lines: tail_lines * 2, max_head_bytes: Some(head_budget.min(max_bytes / 2)), max_head_lines: Some(tail_lines) };
            return (truncate_middle(output, b), truncate_middle_windows(output, b));
        }
        let b = MiddleBudget { max_bytes, max_lines: tail_lines, max_head_bytes: Some(0), max_head_lines: Some(0) };
        (truncate_tail(output, tail_lines, max_bytes), truncate_middle_windows(output, b))
    };
    let (mut truncation, mut windows) = cut(budget);
    let excerpt_of = |t: &TruncationResult| if t.is_truncated() { t.content.clone() } else { output.to_string() };
    let mut text = wrap_untrusted_content(&excerpt_of(&truncation));
    while text.len() > cap && budget > 1 {
        let scaled = budget * cap / text.len();
        budget = (budget - 1).min(scaled).max(1);
        (truncation, windows) = cut(budget);
        text = wrap_untrusted_content(&excerpt_of(&truncation));
    }
    if text == wrap_untrusted_content(output) || windows.kind == WindowKind::Full {
        return frame_full(output);
    }
    let direction = match windows.kind {
        WindowKind::Middle => Direction::Middle,
        WindowKind::HeadOnly => Direction::Head,
        _ => Direction::Tail,
    };
    RemoteFrame {
        text,
        truncation: Some(truncation),
        direction: Some(direction),
        shrunk: true,
        visible_lines: windows.head.as_ref().map_or(0, |s| s.lines) + windows.tail.as_ref().map_or(0, |s| s.lines),
        visible_bytes: windows.head.as_ref().map_or(0, |s| s.bytes) + windows.tail.as_ref().map_or(0, |s| s.bytes),
    }
}

fn has_complete_output(s: &OutputSummary) -> bool {
    !s.truncated && s.output_bytes == s.total_bytes && s.output.len() == s.output_bytes
}

fn incomplete_notice(s: &OutputSummary, stored: Option<&str>) -> Option<String> {
    if !(s.truncated || s.output_bytes < s.total_bytes) {
        return None;
    }
    let artifact_incomplete = s.artifact_truncated_bytes.unwrap_or(0) > 0 || s.artifact_failure_diagnostic.is_some();
    if stored.is_some() && !artifact_incomplete {
        return None;
    }
    let mut notes = vec![format!("SSH output is incomplete: retained {} of {} bytes", s.output_bytes, s.total_bytes), "no complete output artifact is available".to_string()];
    if let Some(n) = s.artifact_truncated_bytes.filter(|n| *n > 0) {
        notes.push(format!("artifact storage omitted at least {n} bytes"));
    }
    if let Some(d) = &s.artifact_failure_diagnostic {
        notes.push(format!("Artifact storage failed: {d}"));
    }
    Some(notes.join("; "))
}

/// 원본 `executeSSH`의 끝 상태.
enum End {
    Exited(Option<i32>),
    TimedOut,
    Aborted,
}

fn compat_command(shell: &str, command: &str) -> String {
    let quoted = if command.is_empty() { "''".to_string() } else { format!("'{}'", command.replace('\'', "'\\''")) };
    format!("{shell} -c {quoted}")
}

/// 원본 `executeSSH`: 연결을 확인하고 ssh를 돌려 출력을 싱크에 모은다.
async fn execute_ssh(conn: &SshConn, host: &SshHost, command: &str, compat: bool, timeout: Duration, ctx: &ToolContext) -> Result<(End, OutputSummary), ToolError> {
    conn.ensure_connection(host).await.map_err(ToolError::new)?;
    let mut resolved = command.to_string();
    if compat {
        let info = conn.ensure_host_info(host).await.map_err(ToolError::new)?;
        if let Some(shell) = info.compat_shell {
            resolved = compat_command(shell, command);
        }
    }
    let args = conn.build_remote_command(host, &resolved).await.map_err(ToolError::new)?;
    let (rd, wr) = std::io::pipe().map_err(|e| ToolError::new(format!("Failed to create pipe: {e}")))?;
    let wr2 = wr.try_clone().map_err(|e| ToolError::new(format!("Failed to create pipe: {e}")))?;
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(&args).stdin(Stdio::null()).stdout(wr).stderr(wr2).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| ToolError::new(format!("Failed to spawn ssh: {e}")))?;
    drop(cmd);
    let mut reader = tokio::net::unix::pipe::Receiver::from_owned_fd(std::os::fd::OwnedFd::from(rd)).map_err(|e| ToolError::new(format!("Failed to read command output: {e}")))?;
    let mut sink = OutputSink::new(SINK_TAIL_BYTES, MAX_COLUMNS, ctx.artifacts_dir.clone(), "ssh").publish_at_end();
    let mut buf = vec![0u8; 16 * 1024];
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut eof = false;
    let end = loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break End::Aborted,
            _ = deadline.as_mut() => break End::TimedOut,
            r = reader.read(&mut buf), if !eof => match r {
                Ok(0) | Err(_) => eof = true,
                Ok(n) => {
                    sink.push(buf.get(..n).unwrap_or_default());
                    if let Some(cb) = &ctx.on_update {
                        cb(ToolResult::text(sink.preview().to_string()).with_details(json!({})));
                    }
                }
            },
            st = child.wait(), if eof => {
                break End::Exited(st.ok().and_then(|s| s.code().or_else(|| std::os::unix::process::ExitStatusExt::signal(&s).map(|sig| 128 + sig))));
            }
        }
    };
    if !matches!(end, End::Exited(_)) {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(KILL_GRACE, child.wait()).await;
    }
    let notice = match &end {
        End::TimedOut => Some(format!("SSH: Operation cancelled: Timed out after {}s", timeout.as_secs_f64().round() as u64)),
        End::Aborted => Some("Command aborted: Operation cancelled: This operation was aborted".to_string()),
        End::Exited(_) => None,
    };
    Ok((end, sink.dump(notice.as_deref())))
}

/// 원본 `storeFullRemoteOutput`(세션 발행기 경로 제외).
fn store_full(ctx: &ToolContext, output: &str) -> Option<String> {
    let dir = ctx.artifacts_dir.as_deref()?;
    // 원본은 세션 관리자가 경로 없이 번호만 내주므로(`allocatePath`, 저장소 있음) 쓸 수 있는 경로가 없어 이 번호는 쓰이지 않고,
    // 세션 발행기(`saveArtifact`)가 번호를 하나 더 잡아 파일을 쓴다.
    let _ = crate::artifact::reserve(dir);
    crate::artifact::save(dir, output, "ssh").ok()
}

fn join_parts(parts: Vec<Option<String>>) -> String {
    parts.into_iter().flatten().collect::<Vec<_>>().join("\n\n")
}

impl AgentTool for SshTool {
    fn name(&self) -> &str {
        "ssh"
    }

    fn description(&self) -> &str {
        self.description.get().map_or(DESCRIPTION, String::as_str)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": { "type": "string" },
                "host": { "type": "string", "description": "ssh host" },
                "command": { "type": "string", "description": "remote command" },
                "cwd": { "type": "string", "description": "remote working directory" },
                "timeout": { "default": 60, "description": "timeout in seconds", "type": "number" }
            },
            "required": ["host", "command"],
            "additionalProperties": false
        })
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let loaded = self.load(&ctx.cwd)?;
            let host = crate::req_str(&args, "host")?;
            let command = crate::req_str(&args, "command")?;
            let cwd = args.get("cwd").and_then(Value::as_str);
            let raw_timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(60.0);
            let Some(host_config) = loaded.hosts.get(host).filter(|_| loaded.names.iter().any(|n| n == host)) else {
                let listed = loaded.names.iter().map(|n| escape_prompt_metadata(n, false)).collect::<Vec<_>>().join(", ");
                return Err(ToolError::new(format!("Unknown SSH host: {}. Available hosts: {listed}", escape_prompt_metadata(host, false))));
            };
            let info = self.conn.ensure_host_info(host_config).await.map_err(ToolError::new)?;
            let remote_command = build_remote_command(command, cwd, &info);
            // 원본은 호출마다 산출물 번호를 하나 예약한다(`allocateOutputArtifact("ssh")`, 쓰이지 않아도 소비된다).
            if let Some(dir) = ctx.artifacts_dir.as_deref() {
                let _ = crate::artifact::reserve(dir);
            }
            let timeout_sec = raw_timeout.clamp(1.0, 3600.0);
            let (end, summary) = execute_ssh(&self.conn, host_config, &remote_command, info.compat_enabled, Duration::from_secs_f64(timeout_sec), &ctx).await?;

            let remote = summary.output.as_str();
            let mut stored_id = summary.artifact_id.clone();
            let framed: Option<RemoteFrame> = if remote.is_empty() {
                None
            } else if !exceeds_inline_cap(remote) {
                Some(frame_full(remote))
            } else {
                if stored_id.is_none() && has_complete_output(&summary) {
                    stored_id = store_full(&ctx, remote);
                }
                Some(if stored_id.is_some() { frame_shrunk(remote) } else { frame_full(remote) })
            };
            let model_text = framed.as_ref().map(|f| f.text.clone());
            let shrunk = framed.as_ref().is_some_and(|f| f.shrunk);
            let stored_note = match &stored_id {
                Some(id) if shrunk || summary.truncated => format!("\n\n{}", format_artifact_reference(id, summary.artifact_truncated_bytes)),
                _ => String::new(),
            };
            let incomplete = incomplete_notice(&summary, stored_id.as_deref());
            let artifact_failure = summary.artifact_failure_diagnostic.as_ref().filter(|_| incomplete.is_none()).map(|d| format!("SSH streaming artifact storage failed: {d}"));
            let stored_trim = (!stored_note.trim().is_empty()).then(|| stored_note.trim().to_string());

            if !matches!(end, End::Exited(_)) {
                let first = model_text.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| "Command aborted".to_string());
                return Err(ToolError::new(join_parts(vec![Some(first), stored_trim, incomplete, artifact_failure])));
            }
            let End::Exited(exit_code) = end else { unreachable!() };

            let output_text = model_text.unwrap_or_else(|| "(no output)".to_string());
            let mut builder = ResultBuilder::new(Map::new()).text(output_text.clone());
            let shrunk_meta = match (&framed, &stored_id) {
                (Some(f), Some(id)) if f.shrunk => f.truncation.as_ref().and_then(|t| {
                    let opts = TruncationOptions { artifact_id: Some(id.clone()), ..Default::default() };
                    truncation_meta_from_result(t, f.direction.unwrap_or(Direction::Tail), &opts).map(|mut meta| {
                        // 잘린 창은 앞 발췌의 일부다. 스트림 전체 크기는 지키고, 그 창의 좌표를 원본 범위처럼 내놓지 않는다.
                        meta.total_lines = summary.total_lines;
                        meta.total_bytes = summary.total_bytes;
                        meta.output_lines = f.visible_lines;
                        meta.output_bytes = f.visible_bytes;
                        meta.artifact_id = Some(id.clone());
                        meta.artifact_truncated_bytes = summary.artifact_truncated_bytes;
                        meta.artifact_failure_diagnostic = summary.artifact_failure_diagnostic.clone();
                        meta.shown_range = None;
                        meta.head_range = None;
                        meta.tail_range = None;
                        meta.next_offset = None;
                        if f.direction == Some(Direction::Middle) {
                            meta.elided_lines = Some(summary.total_lines.saturating_sub(f.visible_lines));
                            meta.elided_bytes = Some(summary.total_bytes.saturating_sub(f.visible_bytes));
                        }
                        meta
                    })
                }),
                _ => None,
            };
            builder = match shrunk_meta {
                Some(meta) => builder.truncation_meta(Some(meta)),
                None => builder.truncation_from_summary(&summary, false),
            };

            if let Some(code) = exit_code.filter(|c| *c != 0) {
                return Err(ToolError::new(join_parts(vec![Some(output_text), stored_trim, incomplete, artifact_failure, Some(format!("Command exited with code {code}"))])));
            }
            Ok(builder.done())
        })
    }
}

/// 도구를 공유 포인터로.
impl SshTool {
    pub fn shared(config_root: PathBuf, agent_dir: PathBuf, home: PathBuf) -> Arc<dyn AgentTool> {
        Arc::new(Self::new(config_root, agent_dir, home))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(os: Os, shell: Shell, compat: bool) -> HostInfo {
        HostInfo { version: 2, os, shell, compat_shell: compat.then_some("bash"), compat_enabled: compat }
    }

    #[test]
    fn 원격_명령은_셸에_맞게_작업_폴더를_감싼다() {
        assert_eq!(build_remote_command("ls", None, &info(Os::Linux, Shell::Bash, false)), "ls");
        assert_eq!(build_remote_command("ls", Some("/a b/it's"), &info(Os::Linux, Shell::Bash, false)), "cd -- '/a b/it'\\''s' && ls");
        assert_eq!(build_remote_command("dir", Some("C:\\x\"y"), &info(Os::Windows, Shell::Cmd, false)), "cd /d \"C:\\x\"\"y\" && dir");
        assert_eq!(build_remote_command("ls", Some("C:\\it's"), &info(Os::Windows, Shell::Powershell, false)), "Set-Location -Path 'C:\\it''s'; ls");
        assert_eq!(build_remote_command("ls", Some("/x"), &info(Os::Windows, Shell::Bash, true)), "cd -- '/x' && ls");
    }

    #[test]
    fn 긴_출력은_감싼_글이_인라인_상한_안으로_줄어든다() {
        let text: String = (1..=4000).map(|i| format!("{i}\n")).collect();
        assert!(exceeds_inline_cap(&text));
        let f = frame_shrunk(&text);
        assert!(f.shrunk && f.direction == Some(Direction::Middle));
        assert!(f.text.len() <= INLINE_CAP && f.text.starts_with("<untrusted-content>\n1\n") && f.text.ends_with("\n</untrusted-content>"));
        assert!(!frame_shrunk("짧다").shrunk);
    }

    #[test]
    fn 호스트가_없으면_불러오지_못했다고_실패한다() {
        let d = tempfile::tempdir().unwrap();
        let tool = SshTool::new(d.path().join(".gjc"), d.path().join("agent"), d.path().to_path_buf());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(tool.execute("t", json!({"host": "x", "command": "true"}), ToolContext::new(d.path()))).unwrap_err();
        assert_eq!(err.0, "Tool \"ssh\" failed to load");
    }
}
