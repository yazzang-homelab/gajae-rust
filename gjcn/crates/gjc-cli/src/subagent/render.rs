//! 하위 에이전트 결과 글의 모양: `<task-summary>`(원본 `task/receipt.ts`·`task/index.ts`)와 `subagent` 도구의
//! 스냅샷 글(원본 `tools/subagent.ts`).

use super::{Record, Status, now_ms};
use gjc_session::{prompt::wrap_untrusted_content, template};
use gjc_tui::{
    text::Ellipsis,
    utils::{replace_tabs, truncate_to_width},
};
use gjc_ui::{js::format_duration, tool_render::render_utils::format_bytes};
use serde_json::{Value, json};

const TASK_SUMMARY: &str = include_str!("../../prompts/task-summary.md");
const RECEIPT_PREVIEW_WIDTH: usize = 280;
const PREVIEW_WIDTH: usize = 2_000;
const FULL_PREVIEW_WIDTH: usize = 12_000;
const RECEIPT_PREVIEW_BYTES: usize = 1_024;
const PREVIEW_BYTES: usize = 8_192;
const FULL_PREVIEW_BYTES: usize = 49_152;

/// 끝난 자식 하나의 영수증 재료.
pub struct Outcome {
    pub id: String,
    pub agent: String,
    /// `completed`·`failed`·`aborted`.
    pub status: &'static str,
    /// 산출물 파일의 줄 수·바이트(없으면 `None`).
    pub output: Option<(usize, usize)>,
    pub error: bool,
    pub aborted: bool,
    /// 첫 모델 요청 전의 설정 실패 요약(있으면 시놉시스가 그것을 싣는다).
    pub setup_failure: Option<String>,
    /// 자동 재시도 실패: (시도 횟수, 선택적 failureClass, `#7798`).
    pub retry_failure: Option<(u32, Option<String>)>,
    /// 자동 라우팅 증거: (티어, 실제로 돈 모델, 비고). 없으면 `<routing/>`을 내지 않는다.
    pub routing: Option<(String, String, String)>,
}

/// 원본 `modelFallbackLabel` (`task/provider-retry-status.ts`, `#7798`):
/// `no_credentials` 또는 `/^[a-z][a-z_]{0,39}$/` 형식의 안전한 사유 토큰만 표시하고 자유 텍스트는 버린다.
pub fn model_fallback_label(reason: Option<&str>) -> String {
    let Some(r) = reason else { return "fell back".into() };
    if r == "no_credentials" {
        return "fell back — no credentials".into();
    }
    let bytes = r.as_bytes();
    if !bytes.is_empty()
        && bytes.len() <= 40
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|b| b.is_ascii_lowercase() || *b == b'_')
    {
        return format!("fell back — {}", r.replace('_', " "));
    }
    "fell back".into()
}

/// 원본 `createSetupFailureSummary`의 정리·상한(280자·1024바이트, 넘으면 `…`). 비밀·경로 가리기는 이 재구현의 설정 실패 글(모델 선택자 문구)에
/// 해당하지 않아 따르지 않는다.
pub fn setup_failure_summary(error: &str) -> String {
    let text: String = error.chars().filter(|c| !matches!(*c as u32, 0x200B..=0x200D | 0x2060 | 0xFEFF | 0..=8 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F..=0x9F)).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return "Subagent setup failed.".into();
    }
    let ellipsis = "…";
    let (mut out, mut bytes) = (String::new(), 0usize);
    for (i, c) in text.chars().enumerate() {
        let n = c.len_utf8();
        if i + 1 > 280 || bytes + n > 1_024 {
            while !out.is_empty() && (out.chars().count() + 1 > 280 || bytes + ellipsis.len() > 1_024) {
                let removed = out.pop().map_or(0, char::len_utf8);
                bytes -= removed;
            }
            return format!("{out}{ellipsis}");
        }
        out.push(c);
        bytes += n;
    }
    out
}

/// 원본 `buildSafeSynopsis`(이 재구현이 만드는 경우만: 중단·오류·산출물).
pub fn synopsis(o: &Outcome) -> String {
    let status = o.status;
    if let Some(summary) = &o.setup_failure {
        // 시놉시스 틀은 `<`를 이스케이프하지 않으므로 먼저 바꾼다(원본 `escapeSynopsisText`).
        return format!("Task {status} during setup: {}", summary.replace('<', "&lt;"));
    }
    if let Some((attempt, failure_class)) = &o.retry_failure {
        return match failure_class.as_deref().filter(|c| !c.is_empty()) {
            Some(cls) => format!("Task {status}; retry stopped after attempt {attempt} ({cls})."),
            None => format!("Task {status}; retry stopped after attempt {attempt}."),
        };
    }
    if o.aborted {
        return format!("Task {status}; abort reason recorded.");
    }
    if o.error {
        return format!("Task {status}; error recorded.");
    }
    match o.output {
        Some((lines, bytes)) => format!("Task {status}; output stored in agent://{} ({lines} lines, {bytes} bytes).", o.id),
        None => format!("Task {status}; output artifact unavailable."),
    }
}

/// 원본 `task-summary.md` 렌더.
pub fn task_summary(outcomes: &[Outcome], duration_ms: u64) -> String {
    let success = outcomes.iter().filter(|o| o.status == "completed").count();
    let cancelled = outcomes.iter().filter(|o| o.status == "aborted").count();
    let summaries: Vec<Value> = outcomes
        .iter()
        .map(|o| {
            let mut s = json!({"agent": o.agent, "status": o.status, "id": o.id, "synopsis": synopsis(o)});
            if let Some((tier, model, note)) = &o.routing {
                s["routing"] = json!({"tier": tier, "effectiveModel": model, "note": note});
            }
            if let Some((lines, bytes)) = o.output {
                s["outputUri"] = json!(format!("agent://{}", o.id));
                s["meta"] = json!({"lineCount": lines, "charSize": format_bytes(bytes as f64)});
            }
            s
        })
        .collect();
    let data = json!({
        "successCount": success, "totalCount": outcomes.len(), "cancelledCount": cancelled,
        "hasCancelledNote": cancelled > 0 && outcomes.iter().any(|o| o.aborted),
        "duration": format_duration(duration_ms as f64), "summaries": summaries, "mergeSummary": "",
    });
    template::render(TASK_SUMMARY, &data).unwrap_or_default()
}

/// 원본 `capCodePointsAndBytes`.
pub fn cap_code_points_and_bytes(text: &str, max_code_points: usize, max_bytes: usize) -> String {
    let ellipsis = "…";
    let mut collapsed = text.to_string();
    if collapsed.ends_with("……") {
        collapsed = format!("{}{ellipsis}", collapsed.trim_end_matches('…'));
    }
    if collapsed.chars().count() <= max_code_points && collapsed.len() <= max_bytes {
        return collapsed;
    }
    let source = collapsed.strip_suffix(ellipsis).unwrap_or(&collapsed);
    let mut preview = String::new();
    let (mut bytes, mut points) = (0usize, 0usize);
    for c in source.chars() {
        let n = c.len_utf8();
        if points + 2 > max_code_points || bytes + n + ellipsis.len() > max_bytes {
            break;
        }
        preview.push(c);
        bytes += n;
        points += 1;
    }
    format!("{preview}{ellipsis}")
}

fn byte_cap(width: usize) -> usize {
    match width {
        FULL_PREVIEW_WIDTH => FULL_PREVIEW_BYTES,
        PREVIEW_WIDTH => PREVIEW_BYTES,
        _ => RECEIPT_PREVIEW_BYTES,
    }
}

/// 원본 `sanitizeText`.
pub fn sanitize_text(text: &str, width: usize) -> String {
    cap_code_points_and_bytes(&truncate_to_width(&replace_tabs(text), width, Ellipsis::Unicode, false), width, byte_cap(width))
}

fn width_of(verbosity: &str) -> usize {
    match verbosity {
        "full" => FULL_PREVIEW_WIDTH,
        "preview" => PREVIEW_WIDTH,
        _ => RECEIPT_PREVIEW_WIDTH,
    }
}

/// `subagent` 도구가 한 자식에 대해 내는 스냅샷(원본 `SubagentSnapshot`).
pub struct Snapshot {
    pub id: String,
    pub status: String,
    pub agent: String,
    pub description: Option<String>,
    pub assignment: Option<String>,
    pub duration_ms: u64,
    pub result_preview: Option<String>,
    pub error: bool,
    pub truncated: bool,
    pub guidance: Option<String>,
    pub effective_model: Option<String>,
    pub requested_model: Option<String>,
    pub model_fell_back: bool,
    pub model_fallback_reason: Option<String>,
    pub setup_failure: Option<String>,
    pub label: String,
}

const TIMEOUT_GUIDANCE: &str = "Still running after the await timeout; timeout only bounds this wait and is not a failure. Inspect progress, continue independent work, and never cancel just because an await timed out; cancel only if the subagent has actually failed, gone off-track, or become unrecoverably wrong.";

impl Snapshot {
    pub fn missing(id: &str) -> Snapshot {
        Snapshot {
            id: id.into(),
            status: "not_found".into(),
            agent: "unknown".into(),
            description: None,
            assignment: None,
            duration_ms: 0,
            result_preview: None,
            error: false,
            truncated: false,
            guidance: Some("No visible detached subagent matches this id.".into()),
            effective_model: None,
            requested_model: None,
            model_fell_back: false,
            model_fallback_reason: None,
            setup_failure: None,
            label: "missing".into(),
        }
    }

    pub fn of(r: &Record, verbosity: &str, timed_out: bool, _live: bool) -> Snapshot {
        let width = width_of(verbosity);
        let source = r.result_text.as_deref().filter(|t| !t.is_empty());
        let preview = source.map(|text| {
            let normalized = replace_tabs(text);
            let preview = cap_code_points_and_bytes(&truncate_to_width(&normalized, width, Ellipsis::Unicode, false), width, byte_cap(width));
            let truncated = preview != normalized;
            (preview, truncated)
        });
        let duration_ms = r.end_ms.unwrap_or_else(now_ms).saturating_sub(r.start_ms);
        Snapshot {
            id: r.id.clone(),
            status: r.status.as_str().into(),
            agent: r.agent.clone(),
            description: Some(sanitize_text(&r.description, RECEIPT_PREVIEW_WIDTH)).filter(|d| !d.is_empty()),
            assignment: (verbosity == "full").then(|| sanitize_text(&r.assignment, FULL_PREVIEW_WIDTH)).filter(|a| !a.is_empty()),
            duration_ms,
            error: r.status == Status::Failed && preview.is_some(),
            truncated: preview.as_ref().is_some_and(|(_, t)| *t),
            result_preview: preview.map(|(p, _)| p),
            guidance: (timed_out && r.status == Status::Running).then(|| TIMEOUT_GUIDANCE.to_string()),
            effective_model: Some(r.effective_model.clone()).filter(|m| !m.is_empty()),
            requested_model: r.requested_model.clone(),
            model_fell_back: r.model_fell_back,
            model_fallback_reason: r.model_fallback_reason.clone(),
            setup_failure: r.setup_failure.as_deref().map(|f| sanitize_text(f, RECEIPT_PREVIEW_WIDTH)).filter(|f| !f.is_empty()),
            label: sanitize_text(&r.description, RECEIPT_PREVIEW_WIDTH),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("jobId".into(), json!(self.id));
        o.insert("status".into(), json!(self.status));
        o.insert("label".into(), json!(self.label));
        o.insert("agent".into(), json!(self.agent));
        o.insert("agentSource".into(), json!("bundled"));
        o.insert("durationMs".into(), json!(self.duration_ms));
        if let Some(d) = &self.description {
            o.insert("description".into(), json!(d));
        }
        if let Some(a) = &self.assignment {
            o.insert("assignment".into(), json!(a));
        }
        if let Some(p) = &self.result_preview {
            o.insert(if self.error { "errorText" } else { "resultText" }.into(), json!(p));
            o.insert("resultPreview".into(), json!(p));
            o.insert("truncated".into(), json!(self.truncated));
        }
        if let Some(g) = &self.guidance {
            o.insert("guidance".into(), json!(g));
        }
        if let Some(m) = &self.effective_model {
            o.insert("effectiveModel".into(), json!(m));
            if let Some(from) = &self.requested_model {
                o.insert("requestedModel".into(), json!(from));
            }
            if self.model_fell_back {
                o.insert("modelFellBack".into(), json!(true));
                if let Some(reason) = &self.model_fallback_reason {
                    o.insert("modelFallbackReason".into(), json!(reason));
                }
            }
        }
        if let Some(f) = &self.setup_failure {
            o.insert("setupFailureSummary".into(), json!(f));
        }
        Value::Object(o)
    }
}

/// 원본 `#buildSnapshotResult`의 글.
pub fn snapshot_text(snapshots: &[Snapshot], title: &str) -> String {
    let mut lines = vec![format!("## {title} ({})", snapshots.len()), String::new()];
    for s in snapshots {
        lines.push(format!("### {} — {}", s.id, s.status));
        lines.push(format!("Agent: {} (bundled)", s.agent));
        if let Some(m) = &s.effective_model {
            lines.push(match s.requested_model.as_ref().filter(|_| s.model_fell_back) {
                Some(from) => format!("Model: {m} (requested {from}, {})", model_fallback_label(s.model_fallback_reason.as_deref())),
                None => format!("Model: {m}"),
            });
        }
        if let Some(d) = &s.description {
            lines.push(format!("Description: {d}"));
        }
        if let Some(f) = &s.setup_failure {
            lines.push(wrap_untrusted_content(&format!("Setup failure: {f}")));
        }
        if let Some(a) = &s.assignment {
            lines.push(wrap_untrusted_content(&format!("Assignment:\n{a}")));
        }
        if let Some(p) = &s.result_preview {
            let label = if s.error { "Error preview:" } else { "Result preview:" };
            lines.push(wrap_untrusted_content(&format!("{label}\n{p}")));
            if s.truncated {
                lines.push("Preview truncated; use the output ref or explicit ids with `verbosity=full` for more.".into());
            }
        }
        if let Some(g) = &s.guidance {
            lines.push(format!("Guidance: {g}"));
        }
        lines.push(String::new());
    }
    lines.join("\n").trim_end().to_string()
}

/// 원본 `awaitProgressSummary`: 기다리는 `(id, 흐른 ms)` 목록의 한 줄.
pub fn await_progress(waiting: &[(String, u64)]) -> String {
    if waiting.is_empty() {
        return String::new();
    }
    let longest = waiting.iter().map(|(_, ms)| *ms).max().unwrap_or(0);
    format!("Awaiting {} subagent(s) for {}: {}", waiting.len(), format_duration(longest as f64), waiting.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 요약은_원본_모양이다() {
        let o = Outcome { id: "0-Probe".into(), agent: "executor".into(), status: "completed", output: Some((3, 94)), error: false, aborted: false, setup_failure: None, retry_failure: None, routing: None };
        let text = task_summary(&[o], 1100);
        assert!(text.starts_with("<task-summary>\n<header>1/1 succeeded [1.1s]</header>\n\n<agent id=\"0-Probe\" agent=\"executor\">\n<status>completed</status>\n<meta lines=\"3\" size=\"94B\" />\n\n<synopsis ref=\"agent://0-Probe\">\nTask completed; output stored in agent://0-Probe (3 lines, 94 bytes).\n</synopsis>"), "{text}");
    }

    #[test]
    fn 설정_실패_요약은_정리하고_상한을_두며_시놉시스에_꺾쇠를_이스케이프한다() {
        assert_eq!(setup_failure_summary("a \t b\n<c>\u{200B}"), "a b <c>");
        assert_eq!(setup_failure_summary(""), "Subagent setup failed.");
        let capped = setup_failure_summary(&"가".repeat(400));
        assert_eq!(capped.chars().count(), 280);
        assert!(capped.ends_with('…'));
        let o = Outcome { id: "0-P".into(), agent: "executor".into(), status: "failed", output: None, error: true, aborted: false, setup_failure: Some("x <y>".into()), retry_failure: None, routing: None };
        assert_eq!(synopsis(&o), "Task failed during setup: x &lt;y>");
    }

    #[test]
    fn model_fallback_label_and_retry_failure_class_synopsis() {
        assert_eq!(model_fallback_label(Some("no_credentials")), "fell back — no credentials");
        assert_eq!(model_fallback_label(Some("rate_limit")), "fell back — rate limit");
        assert_eq!(model_fallback_label(Some("server")), "fell back — server");
        assert_eq!(model_fallback_label(Some("free text with spaces")), "fell back");
        assert_eq!(model_fallback_label(Some("UPPER")), "fell back");
        assert_eq!(model_fallback_label(None), "fell back");

        let o_cls = Outcome {
            id: "0-R".into(),
            agent: "executor".into(),
            status: "failed",
            output: None,
            error: true,
            aborted: false,
            setup_failure: None,
            retry_failure: Some((3, Some("rate_limit".into()))),
            routing: None,
        };
        assert_eq!(synopsis(&o_cls), "Task failed; retry stopped after attempt 3 (rate_limit).");
        let o_plain = Outcome { retry_failure: Some((2, None)), ..o_cls };
        assert_eq!(synopsis(&o_plain), "Task failed; retry stopped after attempt 2.");
    }

    #[test]
    fn 코드포인트_상한은_줄임표를_붙인다() {
        assert_eq!(cap_code_points_and_bytes("abcdef", 4, 100), "abc…");
        assert_eq!(cap_code_points_and_bytes("abc", 4, 100), "abc");
    }
}
