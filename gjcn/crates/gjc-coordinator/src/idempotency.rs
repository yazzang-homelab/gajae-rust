//! 도구 멱등 장부. 원본 `server.ts` `withToolIdempotency`(5480-5640)·`idempotencyFile`·`idempotencyLockFile`(5388-5395)·
//! `readCoordinatorIdempotencyFile`·`writeCoordinatorIdempotencyFile`(1380-1397).
//! 장부 파일은 `<네임스페이스>/projections/idempotency/<키 sha256>.json`, 잠금은 `idempotency-locks/<키 sha256>.json.lock`이다.
//! 위임 도구(`gjc_delegate_*`)의 응답 핀과 코덱스 처리는 S3·S4에서 들어온다. 이 모듈은 핀이 없는 도구만 다룬다.

use std::path::Path;

use gjc_sdk_state::durability::write_atomic;
use gjc_sdk_state::js::js_json;
use gjc_sdk_state::state_lock::with_state_lock;
use serde_json::{Value, json};

use crate::errors::{Failure, public_error};
use crate::journal::now_iso;
use crate::public::{bounded_public_response, sha256_hex};

fn ledger_error(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

enum Ledger {
    Missing,
    Corrupt,
    Record(Value),
}

fn read_ledger(file: &Path) -> Ledger {
    match std::fs::read(file) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => Ledger::Record(value),
            _ => Ledger::Corrupt,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ledger::Missing,
        Err(_) => Ledger::Corrupt,
    }
}

fn write_ledger(file: &Path, record: &Value) -> Result<(), Failure> {
    write_atomic(file, &format!("{}\n", js_json(record, None))).map_err(Failure::message)
}

/// 원본 `isRouterRequestAmbiguous`: 결과가 불확실하다고만 말하는 응답은 봉인하지 않는다.
fn ambiguous(response: &Value) -> bool {
    response.get("ok") == Some(&json!(false)) && response.pointer("/error/code") == Some(&json!("ambiguous"))
}

/// 키 하나에 대한 변경을 한 번만 실행하고 응답을 봉인한다. `canonical_args`는 `canonicalJson(args)`가 만든 글자다.
/// `operation`의 실패는 공개 오류 응답으로 바뀌어 같은 방식으로 봉인된다(원본 `.catch(sdkError)`).
pub fn with_tool_idempotency(projections: &Path, host_id: &str, tool: &str, key: &str, canonical_args: &str, operation: impl FnOnce() -> Result<Value, Failure>) -> Result<Value, Failure> {
    with_tool_idempotency_nonterminal(projections, host_id, tool, key, canonical_args, &ambiguous, operation)
}

/// [`with_tool_idempotency`]에 "봉인하지 않을 응답" 판정(원본 `isNonterminal`)을 얹은 형태. 생성 도구는 원격 호출이 시작된 뒤의 응답을 봉인하지 않는다(생성 영수증이 재생을 맡는다).
pub fn with_tool_idempotency_nonterminal(
    projections: &Path,
    host_id: &str,
    tool: &str,
    key: &str,
    canonical_args: &str,
    nonterminal: &dyn Fn(&Value) -> bool,
    operation: impl FnOnce() -> Result<Value, Failure>,
) -> Result<Value, Failure> {
    let key_digest = sha256_hex(key);
    let request_digest = sha256_hex(&format!("{{\"args\":{canonical_args},\"tool\":{}}}", js_json(&json!(tool), None)));
    let file = projections.join("idempotency").join(format!("{key_digest}.json"));
    let lock = projections.join("idempotency-locks").join(format!("{key_digest}.json"));
    let execute = || -> Result<Value, Failure> {
        let existing = match read_ledger(&file) {
            Ledger::Corrupt => return Ok(ledger_error("terminal_uncertain", "coordinator idempotency ledger is corrupt; mutation outcome is uncertain")),
            Ledger::Missing => None,
            Ledger::Record(value) => Some(value),
        };
        let run = |operation: Box<dyn FnOnce() -> Result<Value, Failure> + '_>| -> Value {
            operation().unwrap_or_else(|failure| public_error(&failure))
        };
        if let Some(existing) = existing {
            if existing.get("schema_version") != Some(&json!(1)) || existing.get("key_digest") != Some(&json!(key_digest)) || existing.get("tool") != Some(&json!(tool)) || existing.get("request_digest") != Some(&json!(request_digest)) {
                return Ok(ledger_error("idempotency_conflict", "idempotency key was used with a different request"));
            }
            return match existing.get("state").and_then(Value::as_str) {
                Some("completed") => Ok(match existing.get("response").filter(|r| r.is_object()) {
                    Some(replay) => bounded_public_response(replay),
                    None => ledger_error("terminal_uncertain", "completed coordinator idempotency record is corrupt; mutation outcome is uncertain"),
                }),
                // 호출부(report_status)는 항상 `recoverInProgress=true`다. 끝나지 않은 장부는 저장된 응답을 봉인하거나 작업을 다시 돌린다.
                Some("in_progress") => {
                    let persisted = existing.get("response").filter(|r| r.is_object()).cloned();
                    let raw = match persisted {
                        Some(response) if !nonterminal(&response) => response,
                        _ => {
                            let raw = run(Box::new(operation));
                            if nonterminal(&raw) {
                                return Ok(bounded_public_response(&raw));
                            }
                            raw
                        }
                    };
                    let response = bounded_public_response(&raw);
                    let mut sealed = existing.clone();
                    sealed["state"] = json!("completed");
                    sealed["response"] = response.clone();
                    sealed["completed_at"] = json!(now_iso());
                    write_ledger(&file, &sealed)?;
                    Ok(response)
                }
                _ => Ok(ledger_error("terminal_uncertain", "coordinator idempotency record is corrupt; mutation outcome is uncertain")),
            };
        }
        let started = json!({"schema_version": 1, "tool": tool, "key_digest": key_digest, "request_digest": request_digest, "state": "in_progress", "created_at": now_iso()});
        write_ledger(&file, &started)?;
        let raw = run(Box::new(operation));
        let response = bounded_public_response(&raw);
        if nonterminal(&raw) {
            return Ok(response);
        }
        let mut sealed = started;
        sealed["state"] = json!("completed");
        sealed["response"] = response.clone();
        sealed["completed_at"] = json!(now_iso());
        write_ledger(&file, &sealed)?;
        Ok(response)
    };
    with_state_lock(&lock, host_id, || Ok(execute())).map_err(|_| Failure::message("coordinator_state_unreadable"))?
}
