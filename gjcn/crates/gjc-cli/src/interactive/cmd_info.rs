//! 정보를 보이는 슬래시 명령(원본 `command-controller.ts`와 `slash-commands/builtin-registry.ts`): `/changelog`·`/jobs`·`/tools`·`/dump`.
//!
//! 이식하지 않은 것(이유): `/dump`의 `bashExecution`·`pythonExecution`·`fileMention`·`branchSummary` 메시지(이 실행기의 이력에는 그런 역할이 없고
//! `!`·`!!` 결과는 이력에 남기지 않는다), 캐시 경제 경고줄(`buildCacheEconomicsWarning`: 큰 입력이 캐시에 안 걸린 응답에만 붙고 이 구현에 그 계산이 없다),
//! `/changelog`는 원본 `CHANGELOG.md` 전체를 바이너리에 담는다(`changelog_full.md`). `/jobs`의 `type`(이 구현의 작업은 bash뿐이다).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::message::{AssistantContent, Message, UserContent, UserContentBlock};
use gjc_tui::component::ComponentRef;
use gjc_tui::components::{Markdown, Spacer, Text};
use gjc_tui::utils::visible_width;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::theme_tui::get_markdown_theme;
use serde_json::Value;

use super::cmd_session::copy_to_clipboard;
use super::driver::App;
use super::panels::show_markdown_panel;
use crate::runtime::Runtime;

fn push(app: &App, c: ComponentRef) {
    app.shared.chat.borrow_mut().add(c);
}

fn text(app: &App, s: String, px: usize, py: usize) {
    push(app, Rc::new(RefCell::new(Text::new(s, px, py, None))));
}

fn spacer(app: &App) {
    push(app, Rc::new(RefCell::new(Spacer::new(1))));
}

/// 원본 `parseChangelogContent`: `## ` 줄마다 버전 항목을 끊는다(버전을 못 읽는 `## ` 절은 버린다). 새 것부터 적힌 차례 그대로.
fn parse_changelog(content: &str) -> Vec<String> {
    let version = regex::Regex::new(r"##\s+\[?(\d+)\.(\d+)\.(\d+)\]?").expect("정규식");
    let mut entries: Vec<String> = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in content.split('\n') {
        if line.starts_with("## ") {
            if let Some(lines) = current.take().filter(|l| !l.is_empty()) {
                entries.push(lines.join("\n").trim().to_string());
            }
            current = version.is_match(line).then(|| vec![line]);
        } else if let Some(lines) = current.as_mut() {
            lines.push(line);
        }
    }
    if let Some(lines) = current.filter(|l| !l.is_empty()) {
        entries.push(lines.join("\n").trim().to_string());
    }
    entries
}

/// `/changelog [full|--full]`(원본 `handleChangelogCommand`).
pub fn changelog(app: &mut App, args: &str) {
    let full = match args.trim().to_lowercase().as_str() {
        "" => false,
        "full" | "--full" => true,
        _ => {
            app.shared.chat.borrow_mut().show_error("Usage: /changelog [full|--full]");
            return;
        }
    };
    let all = parse_changelog(include_str!("changelog_full.md"));
    let shown: Vec<&String> = if full { all.iter().collect() } else { all.iter().take(3).collect() };
    let markdown = if shown.is_empty() { "No changelog entries found.".to_string() } else { shown.iter().rev().map(|e| e.as_str()).collect::<Vec<_>>().join("\n\n") };
    let title = if full { "Full Changelog" } else { "Recent Changes" };
    let t = theme();
    let hint = if full { String::new() } else { format!("\n\n{} {} {}", t.fg(ThemeColor::Dim, "Use"), t.bold("/changelog --full"), t.fg(ThemeColor::Dim, "to view the complete changelog.")) };
    spacer(app);
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    text(app, t.bold(&t.fg(ThemeColor::Accent, title)), 1, 0);
    spacer(app);
    push(app, Rc::new(RefCell::new(Markdown::new(&format!("{markdown}{hint}"), 1, 1, get_markdown_theme(), None, 2))));
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    app.dirty.set(true);
}

fn truncate_job_label(label: &str, max_width: usize) -> String {
    if visible_width(label) <= max_width {
        return label.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    for c in label.chars() {
        let next = format!("{out}{c}");
        if visible_width(&format!("{next}…")) > max_width {
            break;
        }
        out = next;
    }
    format!("{out}…")
}

fn job_line(job: &Value, now_ms: f64) -> String {
    let t = theme();
    let start = job["startTime"].as_f64().unwrap_or(0.0);
    let end = job.get("endTime").and_then(Value::as_f64).unwrap_or(now_ms);
    let duration = gjc_ui::js::format_duration((end - start).max(0.0));
    let status = match job["status"].as_str().unwrap_or("") {
        "running" => t.fg(ThemeColor::Warning, "running"),
        "completed" => t.fg(ThemeColor::Success, "completed"),
        "cancelled" => t.fg(ThemeColor::Dim, "cancelled"),
        _ => t.fg(ThemeColor::Error, "failed"),
    };
    format!("{} {} {status} {}", t.fg(ThemeColor::Dim, job["id"].as_str().unwrap_or("")), t.fg(ThemeColor::Dim, &format!("[{}]", job["type"].as_str().unwrap_or("bash"))), t.fg(ThemeColor::Dim, &format!("({duration})")))
}

/// `/jobs`(원본 `handleJobsCommand`).
pub fn jobs(app: &mut App, rt: &Runtime) {
    let Some(snapshot) = rt.job_snapshot() else {
        app.shared.chat.borrow_mut().show_warning("Async background jobs are unavailable in this session.");
        return;
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
    let line_width = gjc_tui::terminal::Terminal::columns(&app.term.clone()).saturating_sub(24).max(24);
    let t = theme();
    let (running, recent) = (snapshot["running"].as_array().cloned().unwrap_or_default(), snapshot["recent"].as_array().cloned().unwrap_or_default());
    let mut info = format!("{}\n\n", t.bold("Background Jobs"));
    info.push_str(&format!("{} {}\n", t.fg(ThemeColor::Dim, "Running:"), running.len()));
    if running.is_empty() && recent.is_empty() {
        info.push_str(&format!("\n{}\n", t.fg(ThemeColor::Dim, "No async jobs yet.")));
        spacer(app);
        text(app, info, 1, 0);
        app.dirty.set(true);
        return;
    }
    for (title, jobs) in [("Running Jobs", &running), ("Recent Jobs", &recent)] {
        if jobs.is_empty() {
            continue;
        }
        info.push_str(&format!("\n{}\n", t.bold(title)));
        for job in jobs {
            info.push_str(&format!("{}\n", job_line(job, now)));
            info.push_str(&format!("  {}\n", t.fg(ThemeColor::Dim, &truncate_job_label(job["label"].as_str().unwrap_or(""), line_width))));
        }
    }
    spacer(app);
    text(app, info.trim_end().to_string(), 1, 0);
    app.dirty.set(true);
}

fn neutralize_cell(value: &str) -> String {
    let flat = regex::Regex::new(r"\r?\n+").expect("정규식").replace_all(value, " ").replace('\r', " ");
    gjc_core::sanitize::sanitize_text(&flat)
}

/// 원본 `buildToolsMarkdown`.
fn tools_markdown(tools: &[std::sync::Arc<dyn gjc_core::tool::AgentTool>]) -> String {
    if tools.is_empty() {
        return "No tools are currently visible to the agent.".to_string();
    }
    let mut lines = vec!["| Tool | Description |".to_string(), "|------|-------------|".to_string()];
    for tool in tools {
        let description = neutralize_cell(tool.description()).replace('|', "\\|");
        let description = description.trim();
        lines.push(format!("| `{}` | {} |", neutralize_cell(tool.name()), if description.is_empty() { "No description provided." } else { description }));
    }
    lines.join("\n")
}

/// `/tools`(원본 `handleToolsCommand`).
pub fn tools(app: &mut App, rt: &Runtime) {
    show_markdown_panel(&mut app.shared.chat.borrow_mut(), "Available Tools", &tools_markdown(&rt.active_tools()));
    app.dirty.set(true);
}

fn escape_xml_attribute(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

fn escape_xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// 원본 `decodeCodePoint`/`decodeUnicodeEscapeText`: 글에 남은 `\uXXXX` 이스케이프를 글자로 되돌린다(제어·대리 영역은 그대로 둔다).
fn decode_unicode_escapes(input: &str) -> String {
    let re = regex::Regex::new(r"\\{1,2}u([0-9a-fA-F]{4})").expect("정규식");
    re.replace_all(input, |c: &regex::Captures| {
        let hex = &c[1];
        let cp = u32::from_str_radix(hex, 16).unwrap_or(0);
        if cp < 0x20 || (0x7f..=0x9f).contains(&cp) || (0xd800..=0xdfff).contains(&cp) {
            format!("\\u{hex}")
        } else {
            char::from_u32(cp).map(String::from).unwrap_or_default()
        }
    })
    .into_owned()
}

/// 자바스크립트 `JSON.stringify(value, null, "\t")`.
fn json_tab(value: &Value) -> String {
    // JSON 문자열 안의 줄바꿈은 `\n`으로 이스케이프되므로, 줄 머리의 공백 두 칸이 곧 들여쓰기 한 단계다.
    let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
    pretty
        .split('\n')
        .map(|line| {
            let indent = line.len() - line.trim_start_matches(' ').len();
            format!("{}{}", "\t".repeat(indent / 2), &line[indent..])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 원본 `formatArgsAsXml`.
fn format_args_as_xml(args: &Value) -> String {
    let Some(obj) = args.as_object() else { return String::new() };
    let mut parts = Vec::new();
    for (key, value) in obj {
        if key == "_i" {
            continue;
        }
        let raw = if let Value::String(s) = value { s.clone() } else { json_tab(value) };
        let text = escape_xml_text(&decode_unicode_escapes(&raw));
        let key = escape_xml_attribute(key);
        if text.contains('\n') {
            let indented = text.split('\n').map(|l| format!("\t\t{l}")).collect::<Vec<_>>().join("\n");
            parts.push(format!("\t<parameter name=\"{key}\">\n{indented}\n\t</parameter>"));
        } else {
            parts.push(format!("\t<parameter name=\"{key}\">{text}</parameter>"));
        }
    }
    parts.join("\n")
}

fn content_lines(lines: &mut Vec<String>, content: &UserContent, image: &str) {
    match content {
        UserContent::Text(t) => lines.push(t.clone()),
        UserContent::Blocks(blocks) => {
            for b in blocks {
                match b {
                    UserContentBlock::Text(t) => lines.push(t.text.clone()),
                    UserContentBlock::Image(_) => lines.push(image.to_string()),
                }
            }
        }
    }
}

/// 원본 `formatSessionDumpText`(이 실행기의 이력이 가질 수 있는 역할만).
pub fn format_session_dump_text(messages: &[Message], system_prompt: &[String], model: &str, thinking_level: &str, tools: &[std::sync::Arc<dyn gjc_core::tool::AgentTool>]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let prompts: Vec<&String> = system_prompt.iter().filter(|p| !p.is_empty()).collect();
    if !prompts.is_empty() {
        lines.push("## System Prompt\n".into());
        for (i, p) in prompts.iter().enumerate() {
            if prompts.len() > 1 {
                lines.push(format!("### System Prompt {}\n", i + 1));
            }
            lines.push((*p).clone());
            lines.push("\n".into());
        }
    }
    lines.push("## Configuration\n".into());
    lines.push(format!("Model: {model}"));
    lines.push(format!("Thinking Level: {thinking_level}"));
    lines.push("\n".into());
    if !tools.is_empty() {
        lines.push("## Available Tools\n".into());
        for tool in tools {
            lines.push(format!("<tool name=\"{}\">", tool.name()));
            lines.push(tool.description().to_string());
            lines.push(format!("\nParameters:\n{}", format_args_as_xml(&tool.parameters())));
            lines.push("</tool>\n".into());
        }
        lines.push("\n".into());
    }
    for msg in messages {
        match msg {
            Message::User(u) => {
                if let Some(custom) = &u.custom {
                    lines.push(format!("## {}\n", custom.custom_type));
                    content_lines(&mut lines, &u.content, "[Image]");
                } else {
                    lines.push("## User\n".into());
                    content_lines(&mut lines, &u.content, "[Image]");
                }
                lines.push("\n".into());
            }
            Message::Developer(d) => {
                lines.push("## Developer\n".into());
                content_lines(&mut lines, &d.content, "[Image]");
                lines.push("\n".into());
            }
            Message::Assistant(a) => {
                lines.push("## Assistant\n".into());
                for c in &a.content {
                    match c {
                        AssistantContent::Text(t) => lines.push(t.text.clone()),
                        AssistantContent::Thinking(th) => {
                            if th.thinking.trim().is_empty() {
                                continue;
                            }
                            lines.push("<thinking>".into());
                            lines.push(th.thinking.clone());
                            lines.push("</thinking>\n".into());
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                        AssistantContent::ToolCall(call) => {
                            lines.push(format!("<invoke name=\"{}\">", call.name));
                            if call.arguments.is_object() {
                                lines.push(format_args_as_xml(&call.arguments));
                            }
                            lines.push("</invoke>\n".into());
                        }
                    }
                }
                lines.push(String::new());
            }
            Message::ToolResult(r) => {
                lines.push(format!("### Tool Result: {}", r.tool_name));
                if r.is_error {
                    lines.push("(error)".into());
                }
                for b in &r.content {
                    match b {
                        UserContentBlock::Text(t) => {
                            lines.push("```".into());
                            lines.push(t.text.clone());
                            lines.push("```".into());
                        }
                        UserContentBlock::Image(_) => lines.push("[Image output]".into()),
                    }
                }
                lines.push(String::new());
            }
        }
    }
    lines.join("\n").trim().to_string()
}

/// `/dump`(원본 `handleDumpCommand`): 대화 전체를 글로 클립보드에 복사한다.
pub fn dump(app: &mut App, rt: &Runtime) {
    let model = format!("{}/{}", rt.cfg.model.provider, rt.cfg.model.id);
    let formatted = format_session_dump_text(&rt.dump_messages(), &rt.active_system_prompt(), &model, if rt.cfg.model.reasoning { &app.thinking_level } else { "" }, &rt.active_tools());
    // 원본은 시스템 프롬프트·설정 절이 늘 있어 빈 결과가 나오지 않지만, 이력이 비어도 같은 글을 복사한다.
    if formatted.is_empty() {
        app.shared.chat.borrow_mut().show_error("No messages to dump yet.");
        return;
    }
    match copy_to_clipboard(app, &formatted) {
        Ok(_) => app.shared.chat.borrow_mut().show_status("Session copied to clipboard"),
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Failed to copy session: {e}")),
    }
}

/// `/retry`(원본 `session.retry()`): 다시 돌 꼬리(실패·중단된 응답, 풀리지 않은 도구 호출, 응답을 못 받은 사용자 메시지)가 없으면 알린다.
pub fn retry(app: &mut App, rt: &Runtime) {
    if rt.retry_target() {
        app.retry_requested = true;
    } else {
        app.shared.chat.borrow_mut().show_status("Nothing to retry");
    }
}

/// `/progress`(원본 `builtin-registry.ts` 1746 `handleTui`): 목표·할 일·워크플로 상태에서 만든 `session.progress` 스냅숏을 테마 색으로 풀어
/// 위아래 테두리 사이에 보인다. 에이전트·검증 쪽은 스냅숏 계산(`progress.rs`)이 읽는 만큼만 채워진다.
pub fn progress(app: &mut App, rt: &Runtime) {
    use crate::acp::progress_render::{Style, render_styled};
    use crate::progress::{GoalIn, TodoIn, View, snapshot};
    let goal = rt.goal.state().map(|mode| GoalIn { objective: mode.goal.objective.clone(), status: mode.goal.status.as_str().to_string(), time_used_seconds: mode.goal.time_used_seconds });
    let todos: Vec<TodoIn> = rt
        .todo
        .phases_value()
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|phase| phase["tasks"].as_array().cloned().unwrap_or_default())
        .map(|task| TodoIn { content: task["content"].as_str().unwrap_or("").to_string(), status: task["status"].as_str().unwrap_or("pending").to_string() })
        .collect();
    let session_id = rt.session.as_ref().map(|s| s.session_id().to_string()).unwrap_or_default();
    let snap = snapshot(&View { cwd: &app.cwd, session_id: &session_id, goal, todos });
    let t = theme();
    let color = |name: &str| match name {
        "accent" => ThemeColor::Accent,
        "success" => ThemeColor::Success,
        "warning" => ThemeColor::Warning,
        "error" => ThemeColor::Error,
        "muted" => ThemeColor::Muted,
        _ => ThemeColor::Dim,
    };
    let bold: &dyn Fn(&str) -> String = &|s| t.bold(s);
    let fg: &dyn Fn(&str, &str) -> String = &|c, s| t.fg(color(c), s);
    // 원본 `clipProgressText`: 제어열·탭을 씻고 앞뒤 공백을 뗀 뒤 열 폭으로 자른다.
    let clip = |s: &str, max: usize| {
        let clean = gjc_tui::autocomplete::sanitize_display_line(&gjc_tui::utils::replace_tabs(s));
        gjc_tui::utils::truncate_to_width(clean.trim(), max, gjc_tui::text::Ellipsis::Unicode, false)
    };
    let lines = render_styled(&snap, &Style { bold, fg, clip: &clip });
    spacer(app);
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    text(app, lines.join("\n"), 1, 0);
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    app.dirty.set(true);
}
