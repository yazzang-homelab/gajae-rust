//! 런타임 상태의 `activity`(도구 활동 스냅숏). 원본 `gjc-runtime/session-state-sidecar.ts`의 `RuntimeToolActivity` 계열
//! (`classifyRuntimeToolActivity`·`nextRuntimeToolActivity`·`terminallySettledRuntimeToolActivity`·`toolCallDigest`).
//!
//! 도구 인자·결과·경로는 싣지 않는다. 공개 칸은 닫힌 어휘의 도구 이름, 단계, 시각뿐이다.

use std::collections::HashSet;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// JS `Number.MAX_SAFE_INTEGER` (`2^53 - 1`, 원본 `session-state-sidecar.ts` 시퀀스·경과 상한).
pub const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;

fn next_seq(previous: u64) -> u64 {
    if previous < MAX_SAFE_INTEGER { previous + 1 } else { previous }
}

/// 공개 표시에 허용하는 도구 이름: `custom`과 내장 도구 설명자 이름(원본 `TOOL_CATALOG` 키).
const LABELS: [&str; 42] = [
    "read", "bash", "edit", "ast_grep", "ast_edit", "render_mermaid", "ask", "debug", "bisect", "eval", "python", "calc", "ssh", "github", "find", "search", "lsp", "browser", "computer", "checkpoint", "rewind", "task",
    "subagent", "job", "monitor", "cron", "recipe", "irc", "todo_write", "web_search", "search_tool_bm25", "skill_discovery", "telegram_send", "write", "skill", "goal", "move_session", "report_issue", "yield",
    "report_finding", "report_metric", "resolve",
];
pub const UNPROVEN: &str = "custom";
/// 공개 목록에 싣는 진행 중 호출의 상한(가장 새 것부터, 원본 `MAX_ACTIVE_TOOL_ENTRIES`).
const MAX_ACTIVE: usize = 8;

pub fn is_safe_label(value: &str) -> bool {
    value == UNPROVEN || LABELS.contains(&value)
}

/// 호출을 낸 도구가 내장 도구로 증명되면 그 이름, 아니면 `custom`(원본 `canonicalCoordinatorToolLabel`).
pub fn label_for(tool_name: &str) -> &'static str {
    LABELS.iter().find(|l| **l == tool_name).copied().unwrap_or(UNPROVEN)
}

pub fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_iso() -> String {
    iso(Utc::now())
}

/// 원본 `isCanonicalIsoTimestamp`: `Date.toISOString()`이 만든 모양 그대로.
pub fn is_canonical_iso(text: &str) -> bool {
    DateTime::parse_from_rfc3339(text).is_ok_and(|t| iso(t.with_timezone(&Utc)) == text)
}

fn millis(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text).ok().map(|t| t.timestamp_millis())
}

/// 호출 id의 단방향 상관 값: 세션 id와 호출 id를 각각 UTF-16 길이(u32 BE)와 코드 유닛(u16 BE)으로 먹인 SHA-256.
/// 빈(공백뿐인) id는 상관이 없다.
pub fn call_digest(session_id: &str, call_id: &str) -> Option<String> {
    if call_id.trim().is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for field in [session_id, call_id] {
        let units: Vec<u16> = field.encode_utf16().collect();
        hash.update((units.len() as u32).to_be_bytes());
        for unit in units {
            hash.update(unit.to_be_bytes());
        }
    }
    Some(super::lock::hex(&hash.finalize()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct InFlight {
    pub digest: String,
    pub tool: String,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub seq: u64,
    pub last_activity_at: String,
    pub tool: String,
    pub started: bool,
    /// `success`·`failure`·`cancelled`. 시작 단계에는 없다.
    pub outcome: Option<String>,
    pub elapsed_ms: Option<u64>,
    pub in_flight: Vec<InFlight>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Readout {
    Absent,
    Malformed,
    Valid(Activity),
}

fn exact_keys(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|k| object.contains_key(*k))
}

fn valid_in_flight(value: &Value) -> Option<InFlight> {
    let object = value.as_object()?;
    if !exact_keys(object, &["digest", "tool", "started_at"]) {
        return None;
    }
    let digest = object.get("digest").and_then(Value::as_str)?;
    let tool = object.get("tool").and_then(Value::as_str)?;
    let started_at = object.get("started_at").and_then(Value::as_str)?;
    let hex = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (hex && is_safe_label(tool) && is_canonical_iso(started_at)).then(|| InFlight { digest: digest.into(), tool: tool.into(), started_at: started_at.into() })
}

fn valid_public_tool(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        exact_keys(o, &["tool", "started_at"])
            && o.get("tool").and_then(Value::as_str).is_some_and(is_safe_label)
            && o.get("started_at").and_then(Value::as_str).is_some_and(is_canonical_iso)
    })
}

fn projected_active_tools(in_flight: &[InFlight]) -> Vec<Value> {
    let tail = in_flight.len().saturating_sub(MAX_ACTIVE);
    in_flight
        .get(tail..)
        .unwrap_or(&[])
        .iter()
        .map(|e| json!({"tool": e.tool, "started_at": e.started_at}))
        .collect()
}

/// 디스크에서 읽은 스냅숏을 다시 검증한다. 없음과 망가짐은 다르다: 없으면 1번부터 새로 심고, 망가졌으면 낮은 번호로 덮지 않는다.
pub fn classify(value: Option<&Value>) -> Readout {
    let Some(value) = value else { return Readout::Absent };
    let Some(object) = value.as_object() else { return Readout::Malformed };
    if !exact_keys(object, &["seq", "last_activity_at", "tool", "phase", "outcome", "elapsed_ms", "active_tool_count", "active_tools", "in_flight"]) {
        return Readout::Malformed;
    }
    let Some(seq) = object.get("seq").and_then(Value::as_u64).filter(|s| (1..=MAX_SAFE_INTEGER).contains(s)) else {
        return Readout::Malformed;
    };
    let (Some(at), Some(tool)) = (
        object.get("last_activity_at").and_then(Value::as_str).filter(|t| is_canonical_iso(t)),
        object.get("tool").and_then(Value::as_str).filter(|t| is_safe_label(t)),
    ) else {
        return Readout::Malformed;
    };
    let started = match object.get("phase").and_then(Value::as_str) {
        Some("started") => true,
        Some("finished") => false,
        _ => return Readout::Malformed,
    };
    let Some(outcome_val) = object.get("outcome") else { return Readout::Malformed };
    let Some(elapsed) = object.get("elapsed_ms") else { return Readout::Malformed };
    let outcome = outcome_val.as_str();
    if started {
        if !outcome_val.is_null() || !elapsed.is_null() {
            return Readout::Malformed;
        }
    } else {
        if !matches!(outcome, Some("success" | "failure" | "cancelled")) {
            return Readout::Malformed;
        }
        if !elapsed.is_null() && (outcome == Some("cancelled") || !elapsed.as_u64().is_some_and(|ms| ms <= MAX_SAFE_INTEGER)) {
            return Readout::Malformed;
        }
    }
    let Some(rows) = object.get("in_flight").and_then(Value::as_array) else { return Readout::Malformed };
    let in_flight: Vec<InFlight> = rows.iter().filter_map(valid_in_flight).collect();
    if in_flight.len() != rows.len() {
        return Readout::Malformed;
    }
    let mut seen_digests = HashSet::with_capacity(in_flight.len());
    if !in_flight.iter().all(|entry| seen_digests.insert(entry.digest.as_str())) {
        return Readout::Malformed;
    }
    if outcome == Some("cancelled") && !in_flight.is_empty() {
        return Readout::Malformed;
    }
    let Some(active_rows) = object.get("active_tools").and_then(Value::as_array) else { return Readout::Malformed };
    if !active_rows.iter().all(valid_public_tool) {
        return Readout::Malformed;
    }
    if object.get("active_tool_count").and_then(Value::as_u64) != Some(in_flight.len() as u64) {
        return Readout::Malformed;
    }
    let expected_active = projected_active_tools(&in_flight);
    if active_rows != &expected_active {
        return Readout::Malformed;
    }
    Readout::Valid(Activity { seq, last_activity_at: at.into(), tool: tool.into(), started, outcome: outcome.map(str::to_string), elapsed_ms: elapsed.as_u64(), in_flight })
}

/// 원본 `publicRuntimeToolActivity` + `activityMatchesLifecycle`:
/// 비공개 `in_flight` 상관 다이제스트를 떼어내고, 생애 주기 상태와 모순되는 스냅숏은 공개하지 않는다.
#[allow(dead_code)]
pub fn public_activity(value: Option<&Value>, lifecycle_state: Option<&str>) -> Option<Value> {
    let Readout::Valid(activity) = classify(value) else { return None };
    let matches_lifecycle = if matches!(lifecycle_state, Some("completed" | "errored")) {
        !activity.started && activity.in_flight.is_empty()
    } else {
        activity.outcome.as_deref() != Some("cancelled")
    };
    if !matches_lifecycle {
        return None;
    }
    Some(json!({
        "seq": activity.seq,
        "last_activity_at": activity.last_activity_at,
        "tool": activity.tool,
        "phase": if activity.started { "started" } else { "finished" },
        "outcome": activity.outcome,
        "elapsed_ms": activity.elapsed_ms,
        "active_tool_count": activity.in_flight.len(),
        "active_tools": projected_active_tools(&activity.in_flight),
    }))
}

impl Activity {
    /// 파일에 적는 모양. 공개 칸(`active_tool_count`·`active_tools`)은 진행 중 표에서 매번 다시 만든다.
    pub fn to_value(&self) -> Value {
        let active = projected_active_tools(&self.in_flight);
        let in_flight: Vec<Value> = self.in_flight.iter().map(|e| json!({"digest": e.digest, "tool": e.tool, "started_at": e.started_at})).collect();
        json!({
            "seq": self.seq,
            "last_activity_at": self.last_activity_at,
            "tool": self.tool,
            "phase": if self.started { "started" } else { "finished" },
            "outcome": self.outcome,
            "elapsed_ms": self.elapsed_ms,
            "active_tool_count": self.in_flight.len(),
            "active_tools": active,
            "in_flight": in_flight,
        })
    }
}

/// 한 번의 도구 이벤트 관찰.
pub struct Observation<'a> {
    pub started: bool,
    pub label: &'a str,
    pub digest: Option<String>,
    pub is_error: bool,
    pub observed_at: String,
}

/// 다음 활동(원본 `nextRuntimeToolActivity`). 끝 이벤트는 자기 시작이 증명한 이름을 쓴다.
pub fn next(previous: Option<&Activity>, obs: &Observation) -> Activity {
    let prior: Vec<InFlight> = previous.map(|p| p.in_flight.clone()).unwrap_or_default();
    let matched = (!obs.started).then(|| obs.digest.as_ref().and_then(|d| prior.iter().find(|e| &e.digest == d))).flatten();
    let tool = matched.map_or_else(|| if is_safe_label(obs.label) { obs.label.to_string() } else { UNPROVEN.to_string() }, |m| m.tool.clone());
    let started_ms = matched.and_then(|m| millis(&m.started_at));
    let in_flight = match &obs.digest {
        None => prior,
        Some(digest) if obs.started => {
            let mut rows = prior;
            if !rows.iter().any(|e| &e.digest == digest) {
                rows.push(InFlight { digest: digest.clone(), tool: tool.clone(), started_at: obs.observed_at.clone() });
            }
            rows
        }
        Some(digest) => prior.into_iter().filter(|e| &e.digest != digest).collect(),
    };
    let elapsed_ms = match (started_ms, millis(&obs.observed_at)) {
        (Some(start), Some(end)) if end >= start => u64::try_from(end - start).ok().filter(|ms| *ms <= MAX_SAFE_INTEGER),
        _ => None,
    };
    Activity {
        seq: next_seq(previous.map_or(0, |p| p.seq)),
        last_activity_at: obs.observed_at.clone(),
        tool,
        started: obs.started,
        outcome: (!obs.started).then(|| if obs.is_error { "failure" } else { "success" }.to_string()),
        elapsed_ms,
        in_flight,
    }
}

/// 끝난 세션이 물려받는 활동(원본 `terminallySettledRuntimeToolActivity`): 남은 진행 중 호출과 상관 없는 `started`는 `cancelled`로 정리한다.
pub fn settle_terminal(readout: Readout, observed_at: &str) -> Readout {
    let Readout::Valid(previous) = readout else { return readout };
    if previous.in_flight.is_empty() && !previous.started {
        return Readout::Valid(previous);
    }
    let later = match (millis(observed_at), millis(&previous.last_activity_at)) {
        (Some(now), Some(prior)) => now >= prior,
        (Some(_), None) => true,
        _ => false,
    };
    Readout::Valid(Activity {
        seq: next_seq(previous.seq),
        last_activity_at: if is_canonical_iso(observed_at) && later { observed_at.to_string() } else { previous.last_activity_at.clone() },
        tool: previous.tool,
        started: false,
        outcome: Some("cancelled".into()),
        elapsed_ms: None,
        in_flight: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(started: bool, id: &str, at: &str, error: bool) -> Observation<'static> {
        Observation { started, label: "bash", digest: call_digest("s", id), is_error: error, observed_at: at.into() }
    }

    #[test]
    fn 시작과_끝이_짝을_이루고_경과는_두_관찰_시각의_차이다() {
        let a = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        assert_eq!((a.seq, a.started, a.in_flight.len(), a.outcome.clone(), a.elapsed_ms), (1, true, 1, None, None));
        let b = next(Some(&a), &obs(false, "c1", "2026-01-01T00:00:01.250Z", true));
        assert_eq!((b.seq, b.started, b.in_flight.len(), b.outcome.as_deref(), b.elapsed_ms, b.tool.as_str()), (2, false, 0, Some("failure"), Some(1250), "bash"));
    }

    #[test]
    fn 짝이_없는_끝과_빈_호출_id는_진행_표를_바꾸지_않는다() {
        let a = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        let b = next(Some(&a), &obs(false, "zz", "2026-01-01T00:00:01.000Z", false));
        assert_eq!((b.in_flight.len(), b.elapsed_ms, b.outcome.as_deref()), (1, None, Some("success")));
        let c = next(Some(&b), &Observation { started: true, label: "read", digest: call_digest("s", "  "), is_error: false, observed_at: "2026-01-01T00:00:02.000Z".into() });
        assert_eq!(c.in_flight.len(), 1);
    }

    #[test]
    fn 공개_목록은_가장_새_여덟_개이고_개수는_정확하다() {
        let mut activity: Option<Activity> = None;
        for n in 0..10 {
            activity = Some(next(activity.as_ref(), &obs(true, &format!("c{n}"), "2026-01-01T00:00:00.000Z", false)));
        }
        let value = activity.unwrap().to_value();
        assert_eq!(value["active_tool_count"], 10);
        assert_eq!(value["active_tools"].as_array().unwrap().len(), 8);
        assert_eq!(value["in_flight"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn 쓴_것을_다시_읽으면_같고_키가_다르면_망가진_것이다() {
        let a = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        let value = a.to_value();
        assert_eq!(classify(Some(&value)), Readout::Valid(a));
        let mut extra = value.clone();
        extra["args"] = json!("x");
        assert_eq!(classify(Some(&extra)), Readout::Malformed);
        let mut bad = value;
        bad["tool"] = json!("rm");
        assert_eq!(classify(Some(&bad)), Readout::Malformed);
        assert_eq!(classify(None), Readout::Absent);
    }

    #[test]
    fn 끝난_세션은_남은_호출을_취소로_정리한다() {
        let a = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        let Readout::Valid(settled) = settle_terminal(Readout::Valid(a), "2026-01-01T00:00:05.000Z") else { panic!() };
        assert_eq!((settled.seq, settled.started, settled.outcome.as_deref(), settled.elapsed_ms, settled.in_flight.len()), (2, false, Some("cancelled"), None, 0));
        assert_eq!(settled.last_activity_at, "2026-01-01T00:00:05.000Z");
    }

    #[test]
    fn 호출_digest는_utf16_길이를_앞세운_64자리_16진수다() {
        let digest = call_digest("s", "c").unwrap();
        assert_eq!(digest.len(), 64);
        let mut hash = Sha256::new();
        hash.update([0, 0, 0, 1, 0, b's', 0, 0, 0, 1, 0, b'c']);
        assert_eq!(digest, super::super::lock::hex(&hash.finalize()));
        assert!(call_digest("s", " \t").is_none());
    }

    #[test]
    fn classify_enforces_safe_integer_bounds_uniqueness_and_projection_parity() {
        let a = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        let valid = a.to_value();

        // seq above MAX_SAFE_INTEGER is malformed.
        let mut over_seq = valid.clone();
        over_seq["seq"] = json!(MAX_SAFE_INTEGER + 1);
        assert_eq!(classify(Some(&over_seq)), Readout::Malformed);

        // seq saturates at MAX_SAFE_INTEGER on next() and settle_terminal().
        let mut at_ceiling = a.clone();
        at_ceiling.seq = MAX_SAFE_INTEGER;
        assert_eq!(classify(Some(&at_ceiling.to_value())), Readout::Valid(at_ceiling.clone()));
        let next_at_ceiling = next(Some(&at_ceiling), &obs(false, "c1", "2026-01-01T00:00:01.000Z", false));
        assert_eq!(next_at_ceiling.seq, MAX_SAFE_INTEGER);
        let Readout::Valid(settled_at_ceiling) = settle_terminal(Readout::Valid(at_ceiling), "2026-01-01T00:00:02.000Z") else { panic!() };
        assert_eq!(settled_at_ceiling.seq, MAX_SAFE_INTEGER);

        // Duplicate in_flight digests are rejected.
        let mut dup = valid.clone();
        let entry = dup["in_flight"][0].clone();
        dup["in_flight"] = json!([entry.clone(), entry]);
        dup["active_tool_count"] = json!(2);
        dup["active_tools"] = json!([{"tool": "bash", "started_at": "2026-01-01T00:00:00.000Z"}, {"tool": "bash", "started_at": "2026-01-01T00:00:00.000Z"}]);
        assert_eq!(classify(Some(&dup)), Readout::Malformed);

        // Mismatched active_tool_count or active_tools projection is rejected.
        let mut bad_count = valid.clone();
        bad_count["active_tool_count"] = json!(0);
        assert_eq!(classify(Some(&bad_count)), Readout::Malformed);
        let mut bad_proj = valid.clone();
        bad_proj["active_tools"] = json!([]);
        assert_eq!(classify(Some(&bad_proj)), Readout::Malformed);

        // Cancelled outcome with live in_flight calls is rejected.
        let mut cancelled_live = valid.clone();
        cancelled_live["phase"] = json!("finished");
        cancelled_live["outcome"] = json!("cancelled");
        assert_eq!(classify(Some(&cancelled_live)), Readout::Malformed);

        // elapsed_ms above MAX_SAFE_INTEGER is rejected.
        let mut finished = next(Some(&a), &obs(false, "c1", "2026-01-01T00:00:01.000Z", false)).to_value();
        finished["elapsed_ms"] = json!(MAX_SAFE_INTEGER + 1);
        assert_eq!(classify(Some(&finished)), Readout::Malformed);
    }

    #[test]
    fn public_activity_strips_in_flight_and_checks_lifecycle_consistency() {
        let started = next(None, &obs(true, "c1", "2026-01-01T00:00:00.000Z", false));
        let started_val = started.to_value();
        let pub_running = public_activity(Some(&started_val), Some("running")).unwrap();
        assert!(pub_running.get("in_flight").is_none());
        assert_eq!(pub_running["active_tool_count"], 1);
        // Contradiction: terminal lifecycle with started/in_flight activity is withheld.
        assert!(public_activity(Some(&started_val), Some("completed")).is_none());
        assert!(public_activity(Some(&started_val), Some("errored")).is_none());

        let Readout::Valid(settled) = settle_terminal(Readout::Valid(started), "2026-01-01T00:00:05.000Z") else { panic!() };
        let settled_val = settled.to_value();
        // Contradiction: live lifecycle with cancelled activity is withheld.
        assert!(public_activity(Some(&settled_val), Some("running")).is_none());
        // Terminal lifecycle with cancelled settled activity is publishable.
        let pub_done = public_activity(Some(&settled_val), Some("completed")).unwrap();
        assert_eq!(pub_done["outcome"], "cancelled");
        assert!(pub_done.get("in_flight").is_none());
    }
}
