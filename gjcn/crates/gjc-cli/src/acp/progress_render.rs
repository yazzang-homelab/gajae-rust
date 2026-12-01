//! `/progress` 글 보기(원본 `progress/render-progress.ts` `renderProgressSnapshot`, 꾸밈 없는 `PLAIN_STYLE`).
//! `session.progress` 스냅숏(`gjc.project_progress.v1`)을 줄들로 풀어, ACP가 `agent_message_chunk` 하나로 낸다.

use serde_json::Value;

use crate::progress::bound_text;

/// `PROGRESS_HEADLINE_LABELS`.
fn headline(state: &str) -> &str {
    match state {
        "complete" => "Complete",
        "awaiting-completion" => "Tracked work done, awaiting completion",
        "blocked" => "Blocked",
        "in-progress" => "In progress",
        "not-started" => "Not started",
        "paused" => "Paused",
        "dropped" => "Dropped",
        "no-tracked-work" => "No tracked work",
        other => other,
    }
}

/// `BASIS_UNIT_LABELS`.
fn unit(basis: &str) -> &str {
    match basis {
        "ultragoal-stories" => "ultragoal stories complete",
        "todos" => "todo items completed",
        _ => "session goal complete",
    }
}

fn plural(count: u64, singular: &str, plural_form: Option<&str>) -> String {
    let word = if count == 1 { singular.to_string() } else { plural_form.map_or_else(|| format!("{singular}s"), str::to_string) };
    format!("{count} {word}")
}

fn num(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// `formatElapsed`.
fn elapsed(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes < 1 {
        return "<1m".into();
    }
    let hours = minutes / 60;
    if hours > 0 { format!("{hours}h {}m", minutes % 60) } else { format!("{minutes}m") }
}

/// `label`: 열네 칸으로 채운다(`padEnd(14)`, UTF-16 단위).
fn label(name: &str) -> String {
    let width: usize = name.chars().map(char::len_utf16).sum();
    format!("{name}{}", " ".repeat(14usize.saturating_sub(width)))
}

/// `verificationLines`.
fn verification_lines(verification: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(receipts) = verification.get("storyReceipts").filter(|r| r.is_object()) {
        lines.push(format!("{} of {} carry a recorded quality-gate receipt", num(&receipts["withReceipt"]), plural(num(&receipts["complete"]), "complete story", Some("complete stories"))));
    }
    for item in verification["reviewVerdicts"].as_array().into_iter().flatten() {
        lines.push(format!("{} review verdict: {}", text(&item["skill"]), text(&item["verdict"])));
    }
    lines
}

fn joined(parts: &[String]) -> String {
    parts.join(" · ")
}

/// 꾸밈 손잡이(원본 `ProgressRenderStyle`·`options.clip`): ACP·글 모드는 꾸밈 없음, TUI는 테마 색과 열 폭 기준 자르기를 쓴다.
pub struct Style<'a> {
    pub bold: &'a dyn Fn(&str) -> String,
    pub fg: &'a dyn Fn(&str, &str) -> String,
    /// 믿을 수 없는 글을 한 줄에 `max`열로 묶는다.
    pub clip: &'a dyn Fn(&str, usize) -> String,
}

/// 원본 `PLAIN_STYLE`.
const PLAIN: Style<'static> = Style { bold: &|t| t.to_string(), fg: &|_, t| t.to_string(), clip: &|t, max| bound_text(t, max) };

/// `headlineColor`.
fn headline_color(state: &str) -> &'static str {
    match state {
        "complete" => "success",
        "blocked" => "error",
        "awaiting-completion" | "paused" => "warning",
        "dropped" | "no-tracked-work" => "muted",
        _ => "accent",
    }
}

/// 스냅숏을 줄들로(끝 개행 없음).
pub fn render(snapshot: &Value) -> Vec<String> {
    render_styled(snapshot, &PLAIN)
}

/// 꾸밈을 입힌 `renderProgressSnapshot`(`render-progress.ts` 120–209).
pub fn render_styled(snapshot: &Value, style: &Style) -> Vec<String> {
    let width = 24usize;
    let fg = |color: &str, t: &str| (style.fg)(color, t);
    let clip = |t: &str, max: usize| (style.clip)(t, max);
    let label = |name: &str| fg("dim", &label(name));
    let mut lines = Vec::new();
    let color = headline_color(text(&snapshot["state"]));
    lines.push(format!("{}  {}", (style.bold)("Project progress"), fg(color, headline(text(&snapshot["state"])))));
    let completion = &snapshot["completion"];
    let basis = text(&completion["basis"]);
    match completion["percent"].as_u64() {
        Some(percent) if basis != "none" => {
            let filled = ((percent as f64 / 100.0) * width as f64).round() as usize;
            let bar = format!("{}{}", fg(color, &"█".repeat(filled)), fg("dim", &"░".repeat(width - filled)));
            lines.push(format!("[{bar}] ~{percent}%  {}", fg("muted", &format!("{} of {} {}", num(&completion["done"]), num(&completion["total"]), unit(basis)))));
        }
        _ => lines.push(format!("{} unknown", fg("dim", &format!("[{}]", "·".repeat(width))))),
    }
    lines.push(fg("dim", &format!("Basis: {}", text(&completion["explanation"]))));
    lines.push(String::new());

    let execution = &snapshot["execution"];
    let active = &snapshot["activeWork"];
    if let Some(goal) = execution["goal"].as_object().map(|_| &execution["goal"]) {
        lines.push(format!("{}{} · {} · {}", label("Goal"), text(&goal["status"]), elapsed(num(&goal["timeUsedSeconds"])), clip(text(&goal["objective"]), 100)));
    }
    if execution["ultragoal"].is_object() {
        let c = &execution["ultragoal"]["counts"];
        let mut parts = vec![format!("{}/{} complete", num(&c["complete"]), num(&c["total"]))];
        for (key, name) in [("active", "active"), ("pending", "pending"), ("blocked", "blocked"), ("superseded", "superseded")] {
            if num(&c[key]) > 0 {
                let part = format!("{} {name}", num(&c[key]));
                parts.push(if key == "blocked" { fg("error", &part) } else { part });
            }
        }
        lines.push(format!("{}{}", label("Ultragoal"), joined(&parts)));
        if active["story"].is_object() {
            lines.push(format!("{}next: {} {}", label(""), clip(text(&active["story"]["id"]), 24), clip(text(&active["story"]["title"]), 90)));
        }
    }
    if execution["todos"].is_object() {
        let t = &execution["todos"]["counts"];
        let mut parts = vec![format!("{}/{} completed", num(&t["completed"]), num(&t["total"]))];
        for (key, name) in [("inProgress", "in progress"), ("pending", "pending"), ("abandoned", "abandoned")] {
            if num(&t[key]) > 0 {
                parts.push(format!("{} {name}", num(&t[key])));
            }
        }
        lines.push(format!("{}{}", label("Todos"), joined(&parts)));
        if let Some(now) = active["todo"].as_str() {
            lines.push(format!("{}now: {}", label(""), clip(now, 90)));
        }
    }
    let workflows = active["workflows"].as_array().cloned().unwrap_or_default();
    let in_sources = |key: &str| snapshot["sources"][key].as_array().is_some_and(|a| a.iter().any(|s| s == "workflow-state"));
    let omitted = num(&active["omittedWorkflows"]);
    if workflows.is_empty() && in_sources("unreadable") {
        lines.push(format!("{}{}", label("Workflows"), fg("warning", "unknown: workflow state could not be read")));
    } else if workflows.is_empty() && in_sources("unresolved") {
        lines.push(format!("{}{}", label("Workflows"), fg("warning", "unknown: workflow state could not be reconciled")));
    } else if workflows.is_empty() && omitted == 0 {
        lines.push(format!("{}{}", label("Workflows"), fg("dim", "none active")));
    } else {
        for (index, workflow) in workflows.iter().enumerate() {
            let chips: Vec<String> = workflow["chips"].as_array().into_iter().flatten().filter(|c| c["value"].as_str().is_some_and(|v| !v.is_empty())).take(4).map(|c| format!("{} {}", text(&c["label"]), clip(text(&c["value"]), 40))).collect();
            let mut detail = vec![text(&workflow["phase"]).to_string()];
            detail.extend(chips);
            lines.push(format!("{}{}: {}", label(if index == 0 { "Workflows" } else { "" }), clip(text(&workflow["skill"]), 24), clip(&joined(&detail), 110)));
            if let Some(summary) = workflow["summary"].as_str().filter(|s| !s.is_empty()) {
                lines.push(format!("{}{}", label(""), fg("muted", &clip(summary, 100))));
            }
        }
        if omitted > 0 {
            lines.push(format!("{}{}", label(if workflows.is_empty() { "Workflows" } else { "" }), fg("dim", &format!("… {} not shown", plural(omitted, "more active workflow", None)))));
        }
    }
    let agents = &active["agents"];
    if num(&agents["total"]) == 0 {
        lines.push(format!("{}{}", label("Agents"), fg("dim", "no subagents this session")));
    } else {
        let mut parts = Vec::new();
        for (key, name) in [("running", "running"), ("waiting", "queued/paused"), ("completed", "completed"), ("failed", "failed"), ("cancelled", "cancelled")] {
            if num(&agents[key]) > 0 {
                let part = format!("{} {name}", num(&agents[key]));
                parts.push(if key == "failed" { fg("error", &part) } else { part });
            }
        }
        lines.push(format!("{}{}", label("Agents"), joined(&parts)));
    }
    let verification = verification_lines(&snapshot["verification"]);
    if verification.is_empty() {
        lines.push(format!("{}{}", label("Verification"), fg("dim", "no durable verification evidence recorded")));
    } else {
        for (index, line) in verification.iter().enumerate() {
            lines.push(format!("{}{}", label(if index == 0 { "Verification" } else { "" }), clip(line, 110)));
        }
    }
    let attention = snapshot["attention"].as_array().cloned().unwrap_or_default();
    let omitted_attention = num(&snapshot["omittedAttention"]);
    if !attention.is_empty() || omitted_attention > 0 {
        lines.push(String::new());
        lines.push((style.bold)("Attention"));
        for item in &attention {
            let marker = match text(&item["kind"]) {
                "blocker" => fg("error", "✖"),
                "pending" => fg("warning", "…"),
                _ => fg("dim", "·"),
            };
            lines.push(format!("  {marker} {}", clip(text(&item["text"]), 140)));
        }
        if omitted_attention > 0 {
            lines.push(format!("  {}", fg("dim", &format!("… {} not shown", plural(omitted_attention, "more attention item", None)))));
        }
    }
    lines
}

/// 원본 `acpProgressReportText`: 첫 항목이 스냅숏이 아니면 `None`.
pub fn report_text(query: &Value) -> Option<String> {
    let snapshot = query.get("page")?.get("items")?.as_array()?.first()?;
    (snapshot["schema"] == "gjc.project_progress.v1").then(|| render(snapshot).join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn empty() -> Value {
        json!({"schema": "gjc.project_progress.v1", "state": "no-tracked-work",
            "completion": {"basis": "none", "done": 0, "total": 0, "percent": null, "explanation": "설명"},
            "execution": {"goal": null, "ultragoal": null, "todos": null},
            "activeWork": {"story": null, "todo": null, "workflows": [], "omittedWorkflows": 0, "agents": {"total": 0, "running": 0, "waiting": 0, "completed": 0, "failed": 0, "cancelled": 0}},
            "verification": {"storyReceipts": null, "reviewVerdicts": []}, "attention": [], "omittedAttention": 0,
            "sources": {"sessionStateRead": true, "unreadable": [], "recovered": [], "discarded": [], "unresolved": []}})
    }

    #[test]
    fn 빈_스냅숏은_알_수_없음_막대와_없음_줄들이다() {
        let lines = render(&empty());
        assert_eq!(lines[0], "Project progress  No tracked work");
        assert_eq!(lines[1], format!("[{}] unknown", "·".repeat(24)));
        assert_eq!(lines[2], "Basis: 설명");
        assert_eq!(lines[3], "");
        assert_eq!(lines[4], "Workflows     none active");
        assert_eq!(lines[5], "Agents        no subagents this session");
        assert_eq!(lines[6], "Verification  no durable verification evidence recorded");
        assert_eq!(lines.len(), 7);
    }

    #[test]
    fn 진행률_막대와_이야기_할_일_주의_줄을_낸다() {
        let mut s = empty();
        s["state"] = json!("blocked");
        s["completion"] = json!({"basis": "ultragoal-stories", "done": 1, "total": 3, "percent": 33, "explanation": "e"});
        s["execution"]["ultragoal"] = json!({"counts": {"complete": 1, "total": 3, "active": 0, "pending": 1, "blocked": 1, "superseded": 0}});
        s["activeWork"]["story"] = json!({"id": "G003", "title": "셋"});
        s["execution"]["todos"] = json!({"counts": {"completed": 0, "total": 2, "inProgress": 1, "pending": 1, "abandoned": 0}});
        s["activeWork"]["todo"] = json!("해야 할 일");
        s["verification"]["storyReceipts"] = json!({"complete": 1, "withReceipt": 1, "withoutReceipt": 0});
        s["attention"] = json!([{"kind": "blocker", "source": "ultragoal", "ref": "G002", "text": "Story G002 is blocked: 둘"}]);
        let lines = render(&s);
        assert_eq!(lines[1], format!("[{}{}] ~33%  1 of 3 ultragoal stories complete", "█".repeat(8), "░".repeat(16)));
        assert!(lines.contains(&"Ultragoal     1/3 complete · 1 pending · 1 blocked".to_string()));
        assert!(lines.contains(&"              next: G003 셋".to_string()));
        assert!(lines.contains(&"Todos         0/2 completed · 1 in progress · 1 pending".to_string()));
        assert!(lines.contains(&"              now: 해야 할 일".to_string()));
        assert!(lines.contains(&"Verification  1 of 1 complete story carry a recorded quality-gate receipt".to_string()));
        assert_eq!(&lines[lines.len() - 2..], ["Attention".to_string(), "  ✖ Story G002 is blocked: 둘".to_string()].as_slice());
    }

    #[test]
    fn 글은_스냅숏이_아니면_만들지_않는다() {
        assert!(report_text(&json!({"page": {"items": [{"schema": "x"}]}})).is_none());
        assert!(report_text(&json!({"page": {"items": [empty()]}})).is_some());
    }
}
