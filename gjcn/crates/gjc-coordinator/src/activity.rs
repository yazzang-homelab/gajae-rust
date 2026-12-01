//! 런타임 사이드카가 상태 파일에 싣는 도구 활동 스냅샷의 읽기·정리·공개 투영.
//! 원본 `gjc-runtime/session-state-sidecar.ts`의 `classifyRuntimeToolActivity`(380)·`publicRuntimeToolActivity`(491)·
//! `terminallySettledRuntimeToolActivity`(624)와 `activityMatchesLifecycle`(472). 쓰기(`nextRuntimeToolActivity`)는 런타임 몫이다.

use serde_json::{Map, Value, json};

use crate::wal::parse_iso_ms;

const LABELS: [&str; 43] = [
    "custom", "read", "bash", "edit", "ast_grep", "ast_edit", "render_mermaid", "ask", "debug", "bisect", "eval", "python", "calc", "ssh", "github", "find", "search", "lsp", "browser", "computer", "checkpoint", "rewind",
    "task", "subagent", "job", "monitor", "cron", "recipe", "irc", "todo_write", "web_search", "search_tool_bm25", "skill_discovery", "telegram_send", "write", "skill", "goal", "move_session", "report_issue",
    "yield", "report_finding", "report_metric", "resolve",
];
const MAX_ACTIVE: usize = 8;

pub enum Readout {
    Absent,
    Malformed,
    /// 검증을 통과한 스냅샷(비공개 `in_flight` 포함, 공개 칸은 그 표에서 다시 만든 것).
    Valid(Value),
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|k| object.contains_key(*k))
}

fn safe_label(value: &Value) -> bool {
    value.as_str().is_some_and(|v| LABELS.contains(&v))
}

/// 원본 `isCanonicalIsoTimestamp`: `toISOString()`이 만든 모양 그대로.
fn canonical_iso(value: &Value) -> bool {
    value.as_str().is_some_and(|t| parse_iso_ms(t).is_some_and(|ms| crate::wal::iso_of_ms(ms) == t))
}

fn safe_integer(value: &Value) -> Option<i64> {
    let f = value.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0).then_some(f as i64)
}

fn valid_in_flight(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        exact_keys(o, &["digest", "tool", "started_at"])
            && o["digest"].as_str().is_some_and(|d| d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            && safe_label(&o["tool"])
            && canonical_iso(&o["started_at"])
    })
}

fn valid_public_tool(value: &Value) -> bool {
    value.as_object().is_some_and(|o| exact_keys(o, &["tool", "started_at"]) && safe_label(&o["tool"]) && canonical_iso(&o["started_at"]))
}

/// 원본 `projectedActiveTools`: 개수와 상한 있는 공개 목록은 늘 비공개 표에서 함께 만든다.
fn projected(in_flight: &[Value]) -> (usize, Vec<Value>) {
    let tail = in_flight.len().saturating_sub(MAX_ACTIVE);
    (in_flight.len(), in_flight[tail..].iter().map(|e| json!({"tool": e["tool"], "started_at": e["started_at"]})).collect())
}

/// 원본 `classifyRuntimeToolActivity`. `None`은 `undefined`(키 없음)다.
pub fn classify(value: Option<&Value>) -> Readout {
    let Some(value) = value else { return Readout::Absent };
    let Some(object) = value.as_object() else { return Readout::Malformed };
    if !exact_keys(object, &["seq", "last_activity_at", "tool", "phase", "outcome", "elapsed_ms", "active_tool_count", "active_tools", "in_flight"]) {
        return Readout::Malformed;
    }
    if !safe_integer(&object["seq"]).is_some_and(|s| s >= 1) || !canonical_iso(&object["last_activity_at"]) || !safe_label(&object["tool"]) {
        return Readout::Malformed;
    }
    let outcome = object["outcome"].as_str();
    match object["phase"].as_str() {
        Some("started") => {
            if !object["outcome"].is_null() || !object["elapsed_ms"].is_null() {
                return Readout::Malformed;
            }
        }
        Some("finished") => {
            if !matches!(outcome, Some("success" | "failure" | "cancelled")) {
                return Readout::Malformed;
            }
            if !object["elapsed_ms"].is_null() && (outcome == Some("cancelled") || !safe_integer(&object["elapsed_ms"]).is_some_and(|e| e >= 0)) {
                return Readout::Malformed;
            }
        }
        _ => return Readout::Malformed,
    }
    let (Some(in_flight), Some(active)) = (object["in_flight"].as_array(), object["active_tools"].as_array()) else { return Readout::Malformed };
    if !in_flight.iter().all(valid_in_flight) || !active.iter().all(valid_public_tool) {
        return Readout::Malformed;
    }
    let mut digests: Vec<&str> = in_flight.iter().filter_map(|e| e["digest"].as_str()).collect();
    digests.sort_unstable();
    digests.dedup();
    if digests.len() != in_flight.len() || (outcome == Some("cancelled") && !in_flight.is_empty()) {
        return Readout::Malformed;
    }
    let (count, expected) = projected(in_flight);
    if safe_integer(&object["active_tool_count"]) != Some(count as i64) || *active != expected {
        return Readout::Malformed;
    }
    Readout::Valid(value.clone())
}

/// 원본 `terminallySettledRuntimeToolActivity`: 끝난 세션이 도구를 돌리고 있다고 주장하지 않도록 남은 호출을 취소로 정리한다.
pub fn settle_terminal(value: Option<&Value>, observed_at: &str) -> Readout {
    let readout = classify(value);
    let Readout::Valid(previous) = &readout else { return readout };
    if previous["in_flight"].as_array().is_some_and(Vec::is_empty) && previous["phase"] != "started" {
        return readout;
    }
    let previous_ms = previous["last_activity_at"].as_str().and_then(parse_iso_ms);
    let observed_ms = parse_iso_ms(observed_at);
    let last = if canonical_iso(&json!(observed_at)) && previous_ms.is_none_or(|p| observed_ms.is_some_and(|o| o >= p)) { json!(observed_at) } else { previous["last_activity_at"].clone() };
    let seq = safe_integer(&previous["seq"]).unwrap_or(0);
    let next = if seq < 9_007_199_254_740_991 { seq + 1 } else { seq };
    Readout::Valid(json!({
        "seq": next, "last_activity_at": last, "tool": previous["tool"], "phase": "finished", "outcome": "cancelled", "elapsed_ms": null,
        "active_tool_count": 0, "active_tools": [], "in_flight": [],
    }))
}

/// 원본 `publicRuntimeToolActivity`: 비공개 상관 값을 떼고, 생명주기와 모순되는 스냅샷은 통째로 숨긴다.
pub fn public_activity(value: Option<&Value>, lifecycle_state: Option<&str>) -> Option<Value> {
    let Readout::Valid(activity) = classify(value) else { return None };
    let consistent = if matches!(lifecycle_state, Some("completed" | "errored")) {
        activity["phase"] != "started" && activity["in_flight"].as_array().is_some_and(Vec::is_empty) && activity["active_tool_count"] == 0
    } else {
        activity["outcome"] != "cancelled"
    };
    consistent.then(|| {
        let mut out = Map::new();
        for key in ["seq", "last_activity_at", "tool", "phase", "outcome", "elapsed_ms", "active_tool_count", "active_tools"] {
            out.insert(key.into(), activity[key].clone());
        }
        Value::Object(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> Value {
        json!({"seq": 3, "last_activity_at": "2026-01-01T00:00:00.000Z", "tool": "ask", "phase": "started", "outcome": null, "elapsed_ms": null,
               "active_tool_count": 1, "active_tools": [{"tool": "ask", "started_at": "2026-01-01T00:00:00.000Z"}],
               "in_flight": [{"digest": "a".repeat(64), "tool": "ask", "started_at": "2026-01-01T00:00:00.000Z"}]})
    }

    #[test]
    fn 공개_투영은_비공개_표를_떼고_모순되면_숨긴다() {
        let value = started();
        let public = public_activity(Some(&value), Some("running")).unwrap();
        assert!(public.get("in_flight").is_none());
        assert_eq!(public["active_tool_count"], 1);
        assert!(public_activity(Some(&value), Some("completed")).is_none());
        let mut extra = value.clone();
        extra["args"] = json!("x");
        assert!(public_activity(Some(&extra), Some("running")).is_none());
        assert!(public_activity(None, Some("running")).is_none());
    }

    #[test]
    fn 끝난_상태는_남은_호출을_취소로_정리한다() {
        let Readout::Valid(settled) = settle_terminal(Some(&started()), "2026-01-01T00:00:05.000Z") else { panic!() };
        assert_eq!((settled["seq"].as_i64(), settled["outcome"].as_str(), settled["in_flight"].as_array().map(Vec::len)), (Some(4), Some("cancelled"), Some(0)));
        assert!(public_activity(Some(&settled), Some("completed")).is_some());
        assert!(matches!(settle_terminal(None, "2026-01-01T00:00:05.000Z"), Readout::Absent));
    }
}
