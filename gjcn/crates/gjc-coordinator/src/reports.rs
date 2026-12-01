//! `gjc_coordinator_report_status`. 원본 `server.ts` 11459-11785.
//! S2a는 세션·턴에 묶이지 않은 보고만 다룬다(`session_id`·`turn_id` 모두 없음, 그리고 정식 WAL이 없는 이름공간). 이 경우 원본은
//! 멱등 장부 → 보고 projection(`reports/<id>.json`) → 저널 `report.written` 순으로 쓰고 장부를 봉인한다.
//! 세션 WAL이 있는 길은 S2b에서 들어온다.

use std::path::Path;

use gjc_sdk_state::durability::write_atomic;
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::artifact::assert_artifact_path;
use crate::errors::Failure;
use crate::idempotency::with_tool_idempotency;
use crate::journal::{EventInput, append_event};
use crate::policy::Config;
use crate::public::{bounded_public_value, canonical_object, sha256_hex, RESPONSE_BYTE_CAP};
use crate::util::{js_to_string, js_trim, path_resolve, valid_session_id};

pub const TOOL: &str = "gjc_coordinator_report_status";

pub struct Context<'a> {
    pub config: &'a Config,
    pub projections: &'a Path,
    pub cwd: &'a Path,
    pub host_id: &'a str,
}

/// 원본 `TURN_ID_PATTERN`(대소문자 무시).
pub fn valid_turn_id(id: &str) -> bool {
    let Some(rest) = id.get(..5).filter(|prefix| prefix.eq_ignore_ascii_case("turn-")).map(|_| &id[5..]) else { return false };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 5 && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| p.len() == *n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 원본 `optionalString`.
fn optional_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(js_trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn nullish(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null))
}

/// `turn_id`가 가리키는 턴 projection이 있는가(있으면 S2b 길이다).
pub fn turn_file_exists(projections: &Path, turn_id: &str) -> bool {
    valid_turn_id(turn_id) && projections.join("turns").join(format!("{turn_id}.json")).exists()
}

/// 보고 처리의 결과. `Unported`는 아직 옮기지 않은 길이다(상태를 건드리기 전에 돌려준다).
pub enum Outcome {
    Done(Value),
    Unported(&'static str),
}

pub fn report_status(ctx: &Context, session_ctx: Option<&crate::projection::Ctx>, args: &Value) -> Result<Outcome, Failure> {
    let key = optional_string(args.get("idempotency_key")).ok_or_else(|| Failure::coded("invalid_request", "idempotency_key is required."))?;
    let session_arg = args.get("session_id");
    let session_id = if nullish(session_arg) {
        None
    } else {
        match session_arg {
            Some(Value::String(id)) if valid_session_id(id) => Some(id.clone()),
            _ => return Err(Failure::message("invalid_session_id")),
        }
    };
    let turn_arg = args.get("turn_id");
    // 원본 `canonicalReportEvidencePaths`: 배열이면 문자열 항목만 `path.resolve`한다.
    let evidence_arg = match args.get("evidence_paths") {
        None | Some(Value::Null) => json!([]),
        Some(Value::Array(items)) => Value::Array(items.iter().map(|item| item.as_str().map_or_else(|| item.clone(), |p| json!(path_resolve(p, ctx.cwd).display().to_string()))).collect()),
        Some(other) => other.clone(),
    };
    let session_value = session_id.as_ref().map_or(Value::Null, |id| json!(id));
    let turn_value = if nullish(turn_arg) { Value::Null } else { turn_arg.cloned().unwrap_or(Value::Null) };
    let get = |name: &str| args.get(name);
    let canonical = canonical_object(
        [
            ("session_id", Some(&session_value)),
            ("turn_id", Some(&turn_value)),
            ("status", get("status")),
            ("summary", get("summary")),
            ("blocker", get("blocker")),
            ("pr_url", get("pr_url")),
            ("evidence_paths", Some(&evidence_arg)),
            ("allow_mutation", Some(&json!(true))),
        ]
        .into_iter(),
    );
    let operation = || -> Result<Value, Failure> {
        // 원본: `turn_id`가 있으면 턴 projection을 읽는다(없으면 `unknown_turn`, 세션이 다르면 `turn_session_mismatch`).
        let mut turn: Option<Value> = None;
        if let Some(turn_id) = turn_arg.filter(|v| !v.is_null()) {
            match turn_id.as_str() {
                Some(id) if valid_turn_id(id) => {}
                _ => return Err(Failure::message("invalid_turn_id")),
            }
            let found = match session_ctx {
                Some(session) => crate::turn_read::read_turn_record(session, Some(turn_id))?,
                None => None,
            };
            let Some(found) = found else { return Ok(json!({"ok": false, "reason": "unknown_turn"})) };
            if session_id.as_deref().is_some_and(|s| found["session_id"].as_str() != Some(s)) {
                return Ok(json!({"ok": false, "reason": "turn_session_mismatch"}));
            }
            turn = Some(found);
        }
        // 세션 장부가 있는 길(세션이 지정되었거나 턴이 있다).
        if (session_id.is_some() || turn.is_some()) && let Some(session) = session_ctx {
            let mut intent = Map::new();
            intent.insert("session_id".into(), session_value.clone());
            intent.insert("turn_id".into(), turn_value.clone());
            for name in ["status", "summary", "blocker", "pr_url"] {
                if let Some(value) = get(name) {
                    intent.insert(name.into(), value.clone());
                }
            }
            intent.insert("evidence_paths".into(), evidence_arg.clone());
            let without_mutation = canonical_object(
                [
                    ("session_id", Some(&session_value)),
                    ("turn_id", Some(&turn_value)),
                    ("status", get("status")),
                    ("summary", get("summary")),
                    ("blocker", get("blocker")),
                    ("pr_url", get("pr_url")),
                    ("evidence_paths", Some(&evidence_arg)),
                ]
                .into_iter(),
            );
            let evidence = || validate_evidence(ctx, args.get("evidence_paths"));
            let input = crate::report_turn::Input { args, key: &key, session_id: session_id.as_deref(), canonical_without_mutation: &without_mutation, canonical_intent: Value::Object(intent), evidence: &evidence, turn };
            return crate::report_turn::report_with_ledger(session, &input);
        }
        if session_id.is_some() {
            return Err(Failure::message("resource_gone"));
        }
        let evidence = validate_evidence(ctx, args.get("evidence_paths"))?;
        let report_id = format!("report-{}", sha256_hex(&format!("report\\0{key}")));
        let created_at = crate::journal::now_iso();
        let mut report = Map::new();
        report.insert("session_id".into(), Value::Null);
        if let Some(turn) = turn_arg {
            report.insert("turn_id".into(), turn.clone());
        }
        for name in ["status", "summary", "blocker", "pr_url"] {
            if let Some(value) = get(name) {
                report.insert(name.into(), value.clone());
            }
        }
        report.insert("evidence_paths".into(), json!(evidence));
        report.insert("created_at".into(), json!(created_at));
        // 응답 쪽에서는 `undefined`가 `null`로 바뀐다(`boundedPublicValue`).
        let mut shown = Map::new();
        for name in ["session_id", "turn_id", "status", "summary", "blocker", "pr_url", "evidence_paths", "created_at"] {
            shown.insert(name.into(), report.get(name).cloned().unwrap_or(Value::Null));
        }
        let mut remaining = RESPONSE_BYTE_CAP;
        let response = json!({"ok": true, "report": bounded_public_value(&Value::Object(shown), &mut remaining, 0)});
        let relative = format!("reports/{report_id}.json");
        write_atomic(&ctx.projections.join(&relative), &format!("{}\n", js_json(&Value::Object(report), Some(2)))).map_err(Failure::message)?;
        let status_text = match get("status") {
            None | Some(Value::Null) => "unknown".to_string(),
            Some(other) => js_to_string(other),
        };
        append_event(
            ctx.projections,
            &EventInput {
                stable_id: Some(format!("report-written:{report_id}")),
                kind: "report.written".into(),
                summary: get("summary").and_then(Value::as_str).map_or_else(|| format!("Report {status_text} written"), str::to_string),
                report_id: Some(report_id),
                payload_ref: Some(relative),
                metadata: Some(json!({"status": get("status").and_then(Value::as_str)})),
                ..EventInput::default()
            },
        )?;
        Ok(response)
    };
    with_tool_idempotency(ctx.projections, ctx.host_id, TOOL, &key, &canonical, operation).map(Outcome::Done)
}

/// 원본 `validateEvidencePaths`.
fn validate_evidence(ctx: &Context, value: Option<&Value>) -> Result<Vec<String>, Failure> {
    let items = match value {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(Failure::message("coordinator_evidence_paths_must_be_array")),
    };
    items.iter().map(|item| assert_artifact_path(ctx.config, item.as_str(), ctx.cwd).map(|p| p.display().to_string())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::MutationClass;
    use crate::policy::Namespace;
    use std::collections::HashSet;

    #[test]
    fn report_without_session_is_sealed_and_replayed() {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            allowed_roots: vec![root.path().canonicalize().unwrap()],
            mutation_classes: HashSet::<MutationClass>::new(),
            artifact_byte_cap: 65536,
            namespace: Namespace { profile: None, repo: None, identity: "ns1_t".into() },
            state_root: state.path().to_path_buf(),
            session_command: None,
            managed_worktree_roots: vec![], require_worktree: false, force_stop_enabled: false, session_idle_ttl_ms: 1_800_000, session_sweep_interval_ms: 300_000,
        };
        let ctx = Context { config: &config, projections: state.path(), cwd: Path::new("/"), host_id: "h" };
        let run = |args: Value| match report_status(&ctx, None, &args).unwrap() {
            Outcome::Done(value) => value,
            Outcome::Unported(reason) => panic!("{reason}"),
        };
        let first = run(json!({"status": "done", "summary": "s", "idempotency_key": "k"}));
        assert_eq!(first["report"]["status"], "done");
        assert_eq!(run(json!({"status": "done", "summary": "s", "idempotency_key": "k"})), first);
        assert_eq!(run(json!({"status": "other", "idempotency_key": "k"}))["error"]["code"], "idempotency_conflict");
        assert_eq!(run(json!({"status": 1, "idempotency_key": "j", "evidence_paths": ["/etc/passwd"]}))["reason"], "artifact_outside_allowed_roots");
        assert_eq!(report_status(&ctx, None, &json!({"status": "x"})).err(), Some(Failure::coded("invalid_request", "idempotency_key is required.")));
        let events = crate::journal::read_snapshot(state.path()).unwrap();
        assert_eq!(events.events.len(), 1);
        assert_eq!(std::fs::read_dir(state.path().join("reports")).unwrap().count(), 1);
    }

    #[test]
    fn turn_id_shape() {
        assert!(valid_turn_id("turn-11111111-2222-3333-4444-555555555555") && valid_turn_id("TURN-11111111-2222-3333-4444-55555555555A"));
        assert!(!valid_turn_id("t-1"));
    }
}
