//! 세션 장부가 있는 보고. 원본 `server.ts` `gjc_coordinator_report_status` 11459-11785 중 `ledgerSessionId`가 있는 길.
//! 질문 게이트가 걸린 턴의 보고 취소 길은 이 조각에 없다.

use serde_json::{Map, Value, json};

use crate::errors::Failure;
use crate::journal::now_iso;
use crate::projection::*;
use crate::public::{RESPONSE_BYTE_CAP, bounded_public_value, sha256_hex};
use crate::turn_commit::{Terminal, project_terminal_transition};
use crate::turns::*;
use crate::txn::{with_admitted_session_transaction};
use crate::wal::*;

pub const TOOL: &str = "gjc_coordinator_report_status";

/// 원본 `asTerminalTurnStatus`.
fn terminal_status(status: Option<&Value>) -> Option<&'static str> {
    let text = match status {
        None | Some(Value::Null) => String::new(),
        Some(other) => crate::util::js_to_string(other),
    };
    match crate::util::js_trim(&text).to_lowercase().as_str() {
        "completed" => Some("completed"),
        "failed" | "blocked" => Some("failed"),
        "cancelled" => Some("cancelled"),
        "superseded" => Some("superseded"),
        _ => None,
    }
}

fn bounded(value: &Value) -> Value {
    let mut remaining = RESPONSE_BYTE_CAP;
    bounded_public_value(value, &mut remaining, 0)
}

fn response_for(ctx: &Ctx, report: &Value, turn: Option<&Value>) -> Result<Value, Failure> {
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    // 원본 보고 객체는 여덟 칸이 모두 키로 있고 `undefined`는 `boundedPublicValue`에서 `null`이 된다.
    let mut shown = Map::new();
    for name in ["session_id", "turn_id", "status", "summary", "blocker", "pr_url", "evidence_paths", "created_at"] {
        shown.insert(name.into(), report.get(name).cloned().unwrap_or(Value::Null));
    }
    out.insert("report".into(), bounded(&Value::Object(shown)));
    if let Some(turn) = turn {
        out.insert("turn".into(), bounded(turn));
        let state = read_session_state(ctx, str_of(turn, "session_id").unwrap_or(""))?;
        out.insert("session_state".into(), public_session_state(ctx, state.as_ref())?);
    }
    Ok(Value::Object(out))
}

/// 입력 값. 호출부(reports.rs)가 이미 검증한 것들.
pub struct Input<'a> {
    pub args: &'a Value,
    pub key: &'a str,
    pub session_id: Option<&'a str>,
    /// `canonicalArgs`(`allow_mutation` 없음)의 `canonicalJson`.
    pub canonical_without_mutation: &'a str,
    /// `canonicalArgs` 객체(작업 장부 `intent`용).
    pub canonical_intent: Value,
    pub evidence: &'a dyn Fn() -> Result<Vec<String>, Failure>,
    pub turn: Option<Value>,
}

fn find_operation(tx: &Value, operation_id: &str, key_digest: &str) -> Option<Value> {
    tx["requests"]["operations"].get(operation_id).cloned().or_else(|| tx["requests"]["operations"].as_object().and_then(|o| o.values().find(|c| str_of(c, "tool") == Some(TOOL) && str_of(c, "key_digest") == Some(key_digest)).cloned()))
}

fn complete_operation(ctx: &Ctx, ledger: &str, operation_id: &str, key_digest: &str, request_digest: &str, response: &Value, local_id: Option<&str>) -> Result<(), Failure> {
    with_admitted_session_transaction(ctx.paths, ledger, |tx| {
        let found = find_operation(tx, operation_id, key_digest);
        let Some(found) = found.filter(|o| str_of(o, "request_digest") == Some(request_digest)) else { return Err(Failure::message("terminal_uncertain")) };
        let id = str_of(&found, "operation_id").unwrap_or(operation_id).to_string();
        let operation = &mut tx["requests"]["operations"][&id];
        operation["phase"] = json!("completed");
        if let Some(local) = local_id {
            operation["local_id"] = json!(local);
        }
        operation["safe_response"] = response.clone();
        operation["updated_at"] = json!(now_iso());
        Ok(())
    })
}

pub fn report_with_ledger(ctx: &Ctx, input: &Input) -> Result<Value, Failure> {
    let args = input.args;
    let turn = input.turn.clone();
    let ledger = input.session_id.map(String::from).or_else(|| turn.as_ref().and_then(|t| str_of(t, "session_id").map(String::from))).ok_or_else(|| Failure::message("resource_gone"))?;
    let key_digest = sha256_hex(input.key);
    let operation_id = format!("report:{key_digest}");
    let public_operation_id = format!("report:{}", input.key);
    let request_digest = sha256_hex(input.canonical_without_mutation);
    let mut report_id = format!("report-{}", sha256_hex(&format!("report\\0{}", input.key)));
    ensure_question_transaction(ctx, &ledger)?;
    // 1단계: 작업 장부 확인·예약.
    let mut recovered: Option<Value> = None;
    let mut completed: Option<Value> = None;
    let mut claimed_id = report_id.clone();
    with_admitted_session_transaction(ctx.paths, &ledger, |tx| {
        let operation = find_operation(tx, &operation_id, &key_digest);
        if operation.as_ref().is_some_and(|o| str_of(o, "request_digest") != Some(request_digest.as_str())) {
            return Err(Failure::message("idempotency_conflict"));
        }
        if let Some(o) = &operation {
            claimed_id = str_of(o, "local_id").unwrap_or("").to_string();
        }
        completed = operation.as_ref().filter(|o| str_of(o, "phase") == Some("completed")).and_then(|o| o.get("safe_response")).filter(|r| r.is_object()).cloned();
        let reports = &tx["canonical"]["reports"];
        let candidate = operation.as_ref().and_then(|o| reports.get(str_of(o, "local_id").unwrap_or(""))).or_else(|| reports.get(&claimed_id)).or_else(|| reports.as_object().and_then(|r| r.values().find(|c| str_of(c, "operation_id") == Some(operation_id.as_str()) || str_of(c, "operation_id") == Some(public_operation_id.as_str())))).cloned();
        let claim = |tx: &mut Value, local: &str| {
            let now = now_iso();
            map_mut(&mut tx["requests"], "operations").insert(operation_id.clone(), json!({"operation_id": operation_id, "tool": TOOL, "key_digest": key_digest, "request_digest": request_digest, "local_id": local, "phase": "claimed", "intent": input.canonical_intent, "created_at": now, "updated_at": now}));
        };
        if let Some(candidate) = candidate {
            claimed_id = str_of(&candidate, "report_id").unwrap_or("").to_string();
            recovered = Some(candidate);
            if operation.is_none() {
                let id = claimed_id.clone();
                claim(tx, &id);
            }
            return Ok(());
        }
        if completed.is_none() && operation.is_none() {
            let id = claimed_id.clone();
            claim(tx, &id);
        }
        Ok(())
    })?;
    report_id = claimed_id;
    if let Some(report) = recovered {
        repair_canonical_projections(ctx, &ledger)?;
        if let Some(done) = completed {
            return Ok(done);
        }
        let turn_id = str_of(&report, "turn_id").filter(|t| !t.is_empty()).map(String::from);
        let repaired_turn = match turn_id {
            Some(id) => read_projection(&turn_file(ctx, &id))?.filter(Value::is_object),
            None => None,
        };
        let mut shown = Map::new();
        shown.insert("session_id".into(), report["session_id"].clone());
        if let Some(turn_id) = report["turn_id"].as_str().filter(|t| !t.is_empty()) {
            shown.insert("turn_id".into(), json!(turn_id));
        }
        for name in ["status", "summary", "blocker", "pr_url"] {
            shown.insert(name.into(), report[name].clone());
        }
        shown.insert("evidence_paths".into(), Value::Array(report["evidence_paths"].as_array().into_iter().flatten().map(|p| json!({"path": p})).collect()));
        shown.insert("created_at".into(), report["created_at"].clone());
        let response = response_for(ctx, &Value::Object(shown), repaired_turn.as_ref())?;
        complete_operation(ctx, &ledger, &operation_id, &key_digest, &request_digest, &response, Some(str_of(&report, "report_id").unwrap_or("")))?;
        return Ok(response);
    }
    if let Some(done) = completed {
        return Ok(done);
    }
    let evidence = (input.evidence)()?;
    let created_at = now_iso();
    let mut report = Map::new();
    report.insert("session_id".into(), input.session_id.map_or(Value::Null, |s| json!(s)));
    if let Some(turn_id) = args.get("turn_id") {
        report.insert("turn_id".into(), turn_id.clone());
    }
    for name in ["status", "summary", "blocker", "pr_url"] {
        if let Some(value) = args.get(name) {
            report.insert(name.into(), value.clone());
        }
    }
    report.insert("evidence_paths".into(), json!(evidence));
    report.insert("created_at".into(), json!(created_at));
    let canonical_report = json!({
        "schema_version": 1, "report_id": report_id, "operation_id": public_operation_id, "session_id": ledger,
        "turn_id": args.get("turn_id").and_then(Value::as_str).unwrap_or(""),
        "status": args.get("status").filter(|v| !v.is_null()).map_or_else(|| "unknown".to_string(), crate::util::js_to_string),
        "summary": args.get("summary").and_then(Value::as_str).unwrap_or(""),
        "blocker": optional_text(args.get("blocker")),
        "pr_url": optional_text(args.get("pr_url")),
        "evidence_paths": evidence,
        "created_at": created_at,
    });
    let mut turn = turn;
    let mut terminal_done = false;
    if let Some(current) = turn.clone() {
        report.insert("session_id".into(), current["session_id"].clone());
        if let Some(status) = terminal_status(args.get("status")) {
            let timestamp = now_iso();
            let mut next = current.clone();
            next["status"] = json!(status);
            next["delivery"]["prompt_acknowledged"] = json!(true);
            next["delivery"]["state"] = json!("acknowledged");
            let text = match (args.get("summary").and_then(Value::as_str), args.get("blocker").and_then(Value::as_str)) {
                (Some(s), _) => json!(s),
                (None, Some(b)) => json!(b),
                _ => Value::Null,
            };
            next["final_response"] = json!({"text": text, "format": "markdown", "source": "report_status", "artifact_path": null, "truncated": false});
            next["evidence"] = json!(evidence.iter().map(|p| json!({"path": p})).collect::<Vec<_>>());
            next["error"] = if status == "failed" {
                let message = args.get("blocker").and_then(Value::as_str).map(String::from).unwrap_or_else(|| args.get("summary").filter(|v| !v.is_null()).map_or_else(|| "failed".to_string(), crate::util::js_to_string));
                json!({"code": "reported_failure", "message": message, "recoverable": true})
            } else {
                Value::Null
            };
            next["updated_at"] = json!(timestamp);
            next["completed_at"] = json!(timestamp);
            project_terminal_transition(ctx, &next, &Terminal { desired_state: if status == "failed" { "errored" } else { "completed" }, reason: if status == "failed" { Some("reported_failure") } else { None }, report: Some(canonical_report.clone()), promote_queued: true })?;
            let id = str_of(&next, "turn_id").unwrap_or("").to_string();
            turn = Some(read_projection(&turn_file(ctx, &id))?.filter(Value::is_object).unwrap_or(next));
            terminal_done = true;
        }
    }
    if !terminal_done {
        with_admitted_session_transaction(ctx.paths, &ledger, |tx| {
            map_mut(&mut tx["canonical"], "reports").insert(report_id.clone(), canonical_report.clone());
            let revision = tx["revision"].as_i64().unwrap_or(0) + 1;
            let payload = json!({"session_id": ledger, "turn_id": args.get("turn_id").and_then(Value::as_str), "report_id": report_id, "status": canonical_report["status"], "created_at": created_at});
            outbox_insert(tx, "report.written", "report", &report_id, revision, payload);
            Ok(())
        })?;
    }
    let report_value = Value::Object(report);
    let response = response_for(ctx, &report_value, turn.as_ref())?;
    complete_operation(ctx, &ledger, &operation_id, &key_digest, &request_digest, &response, None)?;
    write_json_file(&ctx.paths.projections.join("reports").join(format!("{report_id}.json")), &report_value)?;
    crate::delivery::export_retained_deliveries(ctx.paths)?;
    Ok(response)
}
