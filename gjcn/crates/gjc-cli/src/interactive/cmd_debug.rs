//! `/debug`(원본 `debug/index.ts`의 `DebugSelectorComponent`·`showDebugSelector`와 연결부
//! `selector-controller.ts`의 `showDebugSelector`).
//!
//! 선택기는 `gjc_ui::components::debug_selector`의 원본 배치 그대로다. 항목별 이식:
//! - `Open: artifact folder`·`Export: TUI transcript`·`View: system info`·`View: recent logs`·
//!   `Clear: artifact cache`·`Report: dump session`: 이식.
//! - `Report: performance issue`·`Profile: work scheduling`·`Report: memory issue`·`View: raw SSE stream`:
//!   JS 런타임(Bun CPU/heap 프로파일러·네이티브 work 프로파일·공급자 SSE 디버그 버퍼)에 붙는 기능이라
//!   이 네이티브 빌드에는 상대가 없다. 원본과 같은 경고로 명확히 안내만 한다.
//!
//! 로그 뷰어가 쓰는 SelectorEvent 약속: `Cancel`=Esc(디버그 선택기로), `Preview(msg)`=`onStatus`,
//! `Select("\u{1f}e\u{1f}"+msg)`=`onError`, `Select("\u{1f}c\u{1f}"+본문)`=복사 요청.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::components::{Spacer, Text};
use gjc_tui::terminal::Terminal;
use gjc_tui::utils::replace_tabs;
use gjc_ui::components::debug_log_viewer::{DebugLogEvent, DebugLogViewer, DebugLogViewerOptions};
use gjc_ui::components::debug_selector::debug_selector;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_tools::debug_report as dr;

use super::driver::App;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// `Cmd::Debug`로 넘기는, 실행기(`rt`)나 비동기 대화상자가 필요한 항목.
pub enum DebugCmd {
    /// `Open: artifact folder`(세션 파일이 필요하다).
    OpenArtifacts,
    /// `Report: dump session`(보고 묶음).
    Dump,
    /// `Clear: artifact cache`(`showHookConfirm` 대화상자).
    ClearCache,
}

/// 뷰어 이벤트를 `SelectorEvent::Select`에 싣는 접두(로그 본문이 이 바이트로 시작할 일은 없다).
const VIEW_COPY: &str = "\u{1f}c\u{1f}";
const VIEW_ERROR: &str = "\u{1f}e\u{1f}";

/// JS 런타임 전용 항목 선택 시 대신 보여 주는 안내.
fn unavailable_message(value: &str) -> &'static str {
    match value {
        "performance" => "CPU profiling is not available in this build (JS runtime feature).",
        "work" => "Work scheduling profile is not available in this build (JS runtime feature).",
        "memory" => "Heap snapshot reports are not available in this build (JS runtime feature).",
        "raw-sse" => "Raw SSE stream view is not available in this build (provider SSE debug buffer is a JS runtime feature).",
        _ => "This debug tool is not available in this build.",
    }
}

fn push(app: &mut App, c: ComponentRef) {
    app.shared.chat.borrow_mut().add(c);
}

fn text_line(app: &mut App, content: String, pad_x: usize) {
    push(app, Rc::new(RefCell::new(Text::new(content, pad_x, 0, None))));
}

impl App {
    /// 원본 `showDebugSelector`.
    pub(super) fn show_debug_selector(&mut self) {
        let events = self.selector_events();
        let (e1, e2) = (events.clone(), events);
        let selector = debug_selector(
            Box::new(move |item| e1.borrow_mut().push_back(SelectorEvent::Select(item.value.clone()))),
            Box::new(move || e2.borrow_mut().push_back(SelectorEvent::Cancel)),
        );
        let focus: ComponentRef = selector.select_list.clone();
        self.open_selector(selector.container, focus, Box::new(|app, ev| match ev {
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Select(value) => dispatch(app, &value),
            SelectorEvent::Preview(_) => {}
        }));
    }

    /// `View: recent logs`(원본 `#handleViewLogs`): 오늘 로그 출처를 만들어 뷰어를 입력창 자리에 단다.
    fn open_log_viewer(&mut self) {
        let (dirs, today) = log_paths(&self.paths);
        let source = dr::DebugLogSource::new(&dirs, today, gjc_session::paths::APP_NAME);
        let logs = match source.initial_text() {
            Ok(t) => t,
            Err(e) => {
                self.shared.chat.borrow_mut().show_error(&format!("Failed to read logs: {e}"));
                return;
            }
        };
        if logs.trim().is_empty() && !source.has_older_logs() {
            self.shared.chat.borrow_mut().show_warning("No log entries found for today.");
            return;
        }
        let events = self.selector_events();
        let on_event = {
            let events = events.clone();
            move |ev: DebugLogEvent| {
                let sel = match ev {
                    DebugLogEvent::Exit => SelectorEvent::Cancel,
                    DebugLogEvent::Copy(payload) => SelectorEvent::Select(format!("{VIEW_COPY}{payload}")),
                    DebugLogEvent::Status(message) => SelectorEvent::Preview(message),
                    DebugLogEvent::Error(message) => SelectorEvent::Select(format!("{VIEW_ERROR}{message}")),
                };
                events.borrow_mut().push_back(sel);
            }
        };
        let viewer = Rc::new(RefCell::new(DebugLogViewer::new(DebugLogViewerOptions {
            logs,
            terminal_rows: self.term.rows(),
            process_start_ms: process_start_ms(),
            process_pid: Some(std::process::id() as i64),
            log_source: Some(source),
            on_event: Box::new(on_event),
        })));
        let component: ComponentRef = viewer.clone();
        self.open_selector(component.clone(), component, Box::new(move |app, ev| match ev {
            // 원본 `onExit`: Esc는 뷰어를 닫고 디버그 선택기를 다시 연다.
            SelectorEvent::Cancel => app.show_debug_selector(),
            SelectorEvent::Preview(message) => {
                if !message.is_empty() {
                    app.shared.chat.borrow_mut().show_status(&message);
                }
            }
            SelectorEvent::Select(s) => {
                if let Some(message) = s.strip_prefix(VIEW_ERROR) {
                    app.shared.chat.borrow_mut().show_error(message);
                } else if let Some(payload) = s.strip_prefix(VIEW_COPY) {
                    let count = payload.split('\n').count();
                    match super::cmd_session::copy_to_clipboard(app, payload) {
                        Ok(_) => {
                            let message = format!("Copied {count} log {}", if count == 1 { "entry" } else { "entries" });
                            viewer.borrow_mut().set_status(Some(message.clone()));
                            app.shared.chat.borrow_mut().show_status(&message);
                        }
                        Err(e) => {
                            viewer.borrow_mut().set_status(Some(format!("Copy failed: {e}")));
                            app.shared.chat.borrow_mut().show_error(&format!("Failed to copy logs: {e}"));
                        }
                    }
                }
            }
        }));
    }

    /// `View: system info`(원본 `#handleViewSystemInfo`): Spacer + DynamicBorder + Text + DynamicBorder.
    fn show_system_info(&mut self) {
        let formatted = format_system_info(&collect_system_info(&self.cwd));
        push(self, Rc::new(RefCell::new(Spacer::new(1))));
        push(self, Rc::new(RefCell::new(DynamicBorder::new(None))));
        text_line(self, formatted, 1);
        push(self, Rc::new(RefCell::new(DynamicBorder::new(None))));
    }

    /// `Export: TUI transcript`(원본 `handleDebugTranscriptCommand`): 보이는 대화를 임시 txt로 쓴다.
    fn export_debug_transcript(&mut self) {
        let width = self.term.columns().max(1);
        let rendered_lines = {
            let chat = self.shared.chat.borrow_mut();
            let mut container = chat.container.borrow_mut();
            container.render(width)
        };
        let rendered = rendered_lines
            .iter()
            .map(|line| replace_tabs(&gjc_core::sanitize::strip_ansi(line)))
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string();
        if rendered.is_empty() {
            self.shared.chat.borrow_mut().show_error("No messages to dump yet.");
            return;
        }
        match write_transcript(&rendered) {
            Ok(path) => self.shared.chat.borrow_mut().show_status(&format!("Debug transcript written to:\n{}", path.display())),
            Err(e) => self.shared.chat.borrow_mut().show_error(&format!("Failed to write debug transcript: {e}")),
        }
    }
}

/// 메뉴 선택 처리(원본 `#handleSelection`). 원본은 `onDone()` 뒤에 항목을 돌린다.
fn dispatch(app: &mut App, value: &str) {
    app.close_selector();
    match value {
        "open-artifacts" => app.cmds.push_back(super::commands::Cmd::Debug(DebugCmd::OpenArtifacts)),
        "dump" => app.cmds.push_back(super::commands::Cmd::Debug(DebugCmd::Dump)),
        "clear-cache" => app.cmds.push_back(super::commands::Cmd::Debug(DebugCmd::ClearCache)),
        "logs" => app.open_log_viewer(),
        "system" => app.show_system_info(),
        "transcript" => app.export_debug_transcript(),
        _ => app.shared.chat.borrow_mut().show_warning(unavailable_message(value)),
    }
}

/// `Cmd::Debug`의 실행(비동기 대화상자·파일 작업).
pub async fn exec(app: &mut App, rt: &mut Runtime, cmd: DebugCmd) {
    match cmd {
        DebugCmd::OpenArtifacts => open_artifacts(app, rt),
        DebugCmd::Dump => dump_report(app, rt),
        DebugCmd::ClearCache => clear_cache(app).await,
    }
}

/// 원본 `#handleOpenArtifacts`.
fn open_artifacts(app: &mut App, rt: &Runtime) {
    let Some(session_file) = rt.session.as_ref().filter(|s| !s.is_memory()).map(|s| s.file().to_path_buf()) else {
        app.shared.chat.borrow_mut().show_warning("No active session file.");
        return;
    };
    let artifacts_dir = session_file.with_extension("");
    if !artifacts_dir.is_dir() {
        app.shared.chat.borrow_mut().show_warning("Artifact folder does not exist yet.");
        return;
    }
    open_path(&artifacts_dir);
    app.shared.chat.borrow_mut().show_status(&format!("Opened: {}", artifacts_dir.display()));
}

/// 원본 `openPath`(리눅스는 `xdg-open`, macOS는 `open`). 실패해도 조용히 넘어간다.
fn open_path(path: &Path) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener).arg(path).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

/// 원본 `#handleDumpReport`의 결과 배치(성공 줄 + 파일 하이퍼링크 + `Files: N`).
fn dump_report(app: &mut App, rt: &Runtime) {
    let reports_dir = app.paths.config_root().join("reports");
    let stamp = report_stamp();
    let session_file = rt.session.as_ref().filter(|s| !s.is_memory()).map(|s| s.file().to_path_buf());
    let mut fixed: Vec<(String, String)> = vec![
        ("system.json".to_string(), system_info_json(&collect_system_info(rt.cwd()))),
        ("env.json".to_string(), env_json()),
    ];
    // 원본 `#getResolvedSettings`.
    let settings = serde_json::json!({
        "model": rt.cfg.model.id.as_str(),
        "thinkingLevel": app.thinking_level.as_str(),
        "planModeEnabled": rt.plan.enabled(),
        "toolOutputExpanded": app.shared.chat.borrow().tool_output_expanded,
        "hideThinkingBlock": app.shared.chat.borrow().hide_thinking,
    });
    fixed.push(("config.json".to_string(), serde_json::to_string_pretty(&settings).unwrap_or_default()));
    // 원본 `readTodayLogText(1000)`: canonical 먼저, effective 다음으로 이어 붙이고 합한 뒤 꼬리 1000줄.
    let logs_text = {
        let (dirs, _today) = log_paths(&app.paths);
        let today_name = dr::dated_log_file_name(gjc_session::paths::APP_NAME, &chrono::Utc::now().format("%Y-%m-%d").to_string());
        let mut parts = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for dir in dirs.into_iter().rev() {
            let candidate = dir.join(&today_name);
            if !seen.insert(candidate.clone()) {
                continue;
            }
            let text = dr::read_last_lines(&candidate, 1000, 2 * 1024 * 1024).unwrap_or_default();
            if !text.is_empty() {
                parts.push(text);
            }
        }
        let combined = parts.join("\n");
        let lines: Vec<&str> = combined.split('\n').collect();
        if lines.len() > 1000 { lines[lines.len() - 1000..].join("\n") } else { combined }
    };
    let result = dr::create_report_bundle(
        &reports_dir,
        gjc_session::paths::APP_NAME,
        &stamp,
        &dr::ReportBundleOptions {
            session_file,
            fixed_files: fixed,
            logs_text,
            redact: &crate::export_redact::redact_crash_secrets,
        },
    );
    match result {
        Ok(result) => {
            let t = theme();
            push(app, Rc::new(RefCell::new(Spacer::new(1))));
            text_line(app, t.fg(ThemeColor::Success, &format!("{} Report bundle saved", t.status().success)), 1);
            let path = result.path.display().to_string();
            text_line(app, t.fg(ThemeColor::Dim, &format!("\x1b]8;;file://{path}\x07{path}\x1b]8;;\x07")), 1);
            text_line(app, t.fg(ThemeColor::Dim, &format!("Files: {}", result.files.len())), 1);
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Failed to create report: {e}")),
    }
}

/// 원본 `#handleClearCache`(확인 대화상자 `showHookConfirm` 포함).
async fn clear_cache(app: &mut App) {
    let sessions_root = app.paths.sessions_root().to_path_buf();
    let stats = dr::artifact_cache_stats(&sessions_root);
    if stats.count == 0 {
        app.shared.chat.borrow_mut().show_status("Artifact cache is empty.");
        return;
    }
    let size_str = gjc_core::dirtree::format_bytes(stats.total_size);
    // 원본 `toLocaleDateString()`(en-US): M/D/YYYY.
    let oldest_str = stats
        .oldest_ms
        .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64).map(|d| d.format("%-m/%-d/%Y").to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    let confirmed = app
        .hook_confirm(
            "Clear Artifact Cache",
            &format!("Found {} artifact files ({size_str})\nOldest: {oldest_str}\n\nRemove artifacts older than 30 days?", stats.count),
        )
        .await;
    if !confirmed {
        app.shared.chat.borrow_mut().show_status("Cache clear cancelled.");
        return;
    }
    let removed = dr::clear_artifact_cache(&sessions_root, 30);
    let t = theme();
    push(app, Rc::new(RefCell::new(Spacer::new(1))));
    text_line(app, t.fg(ThemeColor::Success, &format!("{} Cleared {removed} artifact directories", t.status().success)), 1);
}

// ---------------------------------------------------------------------------
// 로그 파일 위치(원본 `logSearchDirs`·`resolveTodayLogPath`)

/// 원본 `resolveCanonicalLogsDir`: 기본 프로필이고 `$XDG_STATE_HOME/gjc`가 있으면 그 아래, 아니면 설정 뿌리 아래.
fn canonical_logs_dir(paths: &gjc_session::Paths) -> PathBuf {
    let is_default = paths.agent_dir() == paths.config_root().join("agent");
    let xdg = std::env::var("XDG_STATE_HOME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| cfg!(unix) && is_default && !v.is_empty())
        .map(|v| Path::new(&v).join(gjc_session::paths::APP_NAME))
        .filter(|root| root.exists());
    xdg.unwrap_or_else(|| paths.config_root().to_path_buf()).join("logs")
}

/// 오늘 로그 파일: 이 프로세스가 쓰는 effective가 있으면 그것, 아니면 canonical, 둘 다 없으면 effective 경로.
/// 검색 디렉터리는 effective 먼저 canonical 다음(중복 제거). 돌려주는 것: (디렉터리 목록, 오늘 파일 경로).
fn log_paths(paths: &gjc_session::Paths) -> (Vec<PathBuf>, PathBuf) {
    let today_name = dr::dated_log_file_name(gjc_session::paths::APP_NAME, &chrono::Utc::now().format("%Y-%m-%d").to_string());
    let effective_dir = paths.logs_dir().to_path_buf();
    let canonical_dir = canonical_logs_dir(paths);
    let effective = effective_dir.join(&today_name);
    let canonical = canonical_dir.join(&today_name);
    let today = if effective.exists() {
        effective.clone()
    } else if canonical.exists() {
        canonical
    } else {
        effective.clone()
    };
    let mut dirs = vec![effective_dir];
    if !dirs.contains(&canonical_dir) {
        dirs.push(canonical_dir);
    }
    (dirs, today)
}

// ---------------------------------------------------------------------------
// 시스템 정보(원본 `collectSystemInfo`·`formatSystemInfo`)

pub struct SystemInfo {
    os: String,
    arch: String,
    cpu: String,
    mem_total: u64,
    mem_free: u64,
    app: String,
    runtime: String,
    cwd: String,
    shell: String,
    terminal: Option<String>,
}

fn uname() -> (String, String) {
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) == 0 {
            let read = |a: &[libc::c_char]| a.iter().take_while(|c| **c != 0).map(|c| *c as u8 as char).collect::<String>();
            (read(&u.sysname), read(&u.release))
        } else {
            ("unknown".to_string(), "unknown".to_string())
        }
    }
}

/// Node `os.arch()` 이름(x64·arm64·…).
fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

fn cpu_model() -> String {
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo")
        && let Some(line) = cpuinfo.lines().find(|l| l.starts_with("model name"))
        && let Some(model) = line.split(':').nth(1)
    {
        return model.trim().to_string();
    }
    "Unknown CPU".to_string()
}

/// (총 메모리, 쓸 수 있는 메모리) 바이트. 원본은 `os.totalmem()`·`os.freemem()`(리눅스에서 MemAvailable과 같다).
fn memory() -> (u64, u64) {
    let mut total = 0u64;
    let mut free = 0u64;
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            if let Some(v) = line.strip_prefix("MemTotal:").and_then(|s| s.trim().strip_suffix("kB")).and_then(|s| s.trim().parse::<u64>().ok()) {
                total = v * 1024;
            } else if let Some(v) = line.strip_prefix("MemAvailable:").and_then(|s| s.trim().strip_suffix("kB")).and_then(|s| s.trim().parse::<u64>().ok()) {
                free = v * 1024;
            }
        }
    }
    if total == 0 {
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGESIZE) as u64;
            total = libc::sysconf(libc::_SC_PHYS_PAGES) as u64 * page;
            free = libc::sysconf(libc::_SC_AVPHYS_PAGES) as u64 * page;
        }
    }
    (total, free)
}

/// 원본 `collectSystemInfo`. JS 런타임 버전 자리(Bun·Node)는 네이티브 런타임 표시 하나로 둔다.
fn collect_system_info(cwd: &Path) -> SystemInfo {
    let (sysname, release) = uname();
    let platform = std::env::consts::OS;
    let os = format!("{sysname} {release} ({platform})");
    let (total, free) = memory();
    SystemInfo {
        os,
        arch: node_arch().to_string(),
        cpu: cpu_model(),
        mem_total: total,
        mem_free: free,
        app: format!("{} {}", crate::APP_NAME, crate::VERSION),
        runtime: "rust-native".to_string(),
        cwd: cwd.display().to_string(),
        shell: std::env::var("SHELL").or_else(|_| std::env::var("ComSpec")).unwrap_or_else(|_| "unknown".to_string()),
        terminal: std::env::var("TERM_PROGRAM").ok().or_else(|| std::env::var("TERM").ok()),
    }
}

/// 원본 `formatSystemInfo`. `Bun`·`Node` 두 줄은 JS 런타임 전용이라 `Runtime` 한 줄로 둔다(나머지 문구·자리는 원본과 같다).
fn format_system_info(info: &SystemInfo) -> String {
    let mut lines = vec![
        "System Information".to_string(),
        "━━━━━━━━━━━━━━━━━━".to_string(),
        format!("OS:      {}", info.os),
        format!("Arch:    {}", info.arch),
        format!("CPU:     {}", info.cpu),
        format!("Memory:  {} ({} free)", gjc_core::dirtree::format_bytes(info.mem_total), gjc_core::dirtree::format_bytes(info.mem_free)),
        format!("Runtime: {}", info.runtime),
        format!("App:     {}", info.app),
        format!("CWD:     {}", info.cwd),
        format!("Shell:   {}", info.shell),
    ];
    if let Some(terminal) = &info.terminal {
        lines.push(format!("Terminal: {terminal}"));
    }
    lines.join("\n")
}

/// `system.json`용 직렬화(원본 `SystemInfo` 필드, JS 런타임은 `runtime` 하나).
fn system_info_json(info: &SystemInfo) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "os": info.os,
        "arch": info.arch,
        "cpu": info.cpu,
        "memory": { "total": info.mem_total, "free": info.mem_free },
        "versions": { "app": info.app, "runtime": info.runtime },
        "cwd": info.cwd,
        "shell": info.shell,
        "terminal": info.terminal,
    }))
    .unwrap_or_default()
}

/// 원본 `sanitizeEnv`: 민감 이름은 통째로 `[REDACTED]`, 나머지는 `redactCrashSecrets`를 거친다.
fn sanitize_env(env: &std::collections::HashMap<String, String>) -> HashMap<String, String> {
    static PATTERNS: &[&str] = &["key", "secret", "token", "pass", "auth", "credential", "api", "private", "cookie", "dsn", "url$"];
    let regexes: Vec<regex::Regex> = PATTERNS.iter().map(|p| regex::Regex::new(&format!("(?i){p}")).unwrap()).collect();
    env.iter()
        .map(|(k, v)| {
            let sensitive = regexes.iter().any(|r| r.is_match(k));
            (k.clone(), if sensitive { "[REDACTED]".to_string() } else { crate::export_redact::redact_crash_secrets(v) })
        })
        .collect()
}

fn env_json() -> String {
    let env: HashMap<String, String> = std::env::vars().collect();
    serde_json::to_string_pretty(&sanitize_env(&env)).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 보고 묶음 이름·프로세스 시작 시각·임시 트랜스크립트

/// 원본 `new Date().toISOString().replace(/[:.]/g, "-")`(`2026-11-25T04-00-00-000Z`).
fn report_stamp() -> String {
    let now = chrono::Utc::now();
    format!("{}-{:03}Z", now.format("%Y-%m-%dT%H-%M-%S"), now.timestamp_subsec_millis())
}

/// 이 프로세스의 시작 시각(epoch ms, `/proc`의 btime+startticks). 알 수 없으면 None(경고 줄을 두지 않는다).
fn process_start_ms() -> Option<i64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // ')' 뒤가 field 3(state)부터: starttime은 field 22 → 인덱스 19.
    let ticks: u64 = stat.rsplit(')').next()?.split_whitespace().nth(19)?.parse().ok()?;
    let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
    if ticks_per_sec == 0 {
        return None;
    }
    let btime = std::fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse::<u64>().ok())?;
    Some((btime * 1000 + ticks * 1000 / ticks_per_sec) as i64)
}

/// 원본 `handleDebugTranscriptCommand`: `mkdtemp`의 `gjc-debug-transcript-*` + `transcript.txt`(둘 다 소유자 전용).
fn write_transcript(rendered: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut dir = std::env::temp_dir();
    dir.push(format!("gjc-debug-transcript-{}", uuid::Uuid::new_v4()));
    fs_create_transcript_dir(&dir)?;
    let path = dir.join("transcript.txt");
    let result = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        f.write_all(format!("{rendered}\n").as_bytes())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(path)
}

fn fs_create_transcript_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}
