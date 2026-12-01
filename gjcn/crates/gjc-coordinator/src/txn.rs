//! 세션 WAL 트랜잭션: 읽기·변경·압축·이력 보관·폐쇄 승인·삭제. 원본 `question-state.ts` 1500-1743, 2496-2616, 2887-2953.

use std::path::Path;

use gjc_sdk_state::durability::ensure_dir;
use gjc_sdk_state::file_lock::{FileLockOptions, with_file_lock};
use serde_json::{Map, Value, json};

use crate::errors::Failure;
use crate::journal::now_iso;
use crate::state::StatePaths;
use crate::wal::*;

fn lock<T>(file: &Path, operation: impl FnOnce() -> Result<T, Failure>) -> Result<T, Failure> {
    with_file_lock(file, &FileLockOptions::default(), operation).map_err(failure)?
}

/// 원본 `readSessionTransaction`: 잠금 없이 읽고 검증한다(메모리 정규화만, 쓰지 않는다).
pub fn read_session_transaction(paths: &StatePaths, session_id: &str) -> Result<Option<Value>, Failure> {
    let Some(mut transaction) = read_transaction_json(&transaction_path(paths, session_id)?)? else { return Ok(None) };
    assert_transaction(&transaction, &namespace_id(paths), session_id)?;
    normalize_outbox(&mut transaction);
    Ok(Some(transaction))
}

fn scheduler_digest(transaction: &Value, revision: i64) -> String {
    let queue_active = !transaction["canonical"]["queue"]["active_turn_id"].is_null();
    digest_of(&json!({
        "session_id": transaction["session_id"],
        "revision": revision,
        "active": queue_active,
        "state": transaction["canonical"]["desired_session_state"],
    }))
}

/// 원본 `withSessionTransaction`.
pub fn with_session_transaction<T>(paths: &StatePaths, session_id: &str, operation: impl FnOnce(&mut Value) -> Result<T, Failure>) -> Result<T, Failure> {
    with_session_transaction_final(paths, session_id, operation).map(|(result, _)| result)
}

/// `with_session_transaction`에 쓰기까지 마친 뒤의 거래 상(원본은 같은 객체를 계속 들고 있어 커밋 뒤 revision을 본다)을 함께 돌려준다.
fn with_session_transaction_final<T>(paths: &StatePaths, session_id: &str, operation: impl FnOnce(&mut Value) -> Result<T, Failure>) -> Result<(T, Value), Failure> {
    let file = transaction_path(paths, session_id)?;
    ensure_dir(file.parent().expect("parent")).map_err(failure)?;
    let namespace = namespace_id(paths);
    lock(&transaction_lock_path(paths, session_id)?, || {
        let Some(mut transaction) = read_transaction_json(&file)? else { return Err(Failure::message("resource_gone")) };
        assert_transaction(&transaction, &namespace, session_id)?;
        let before_digest = digest_of(&transaction);
        normalize_outbox(&mut transaction);
        let result = operation(&mut transaction)?;
        normalize_outbox(&mut transaction);
        let before_compaction = transaction.clone();
        compact_transaction(&mut transaction, now_ms())?;
        archive_compacted_history(paths, &before_compaction, &transaction)?;
        if digest_of(&transaction) == before_digest {
            return Ok((result, transaction));
        }
        let next = transaction["revision"].as_i64().unwrap_or(0) + 1;
        let scheduler = scheduler_digest(&transaction, next);
        transaction["projection"]["scheduler_pending_revision"] = json!(next);
        transaction["projection"]["scheduler_digest"] = json!(scheduler);
        transaction["revision"] = json!(next);
        assert_transaction(&transaction, &namespace, session_id)?;
        write_json(&file, &transaction)?;
        Ok((result, transaction))
    })
}

// ───────── 이력 보관 ─────────

const GROUPS: [(&str, &str); 8] = [("canonical", "turns"), ("canonical", "questions"), ("canonical", "gate_authorities"), ("canonical", "reports"), ("requests", "prompts"), ("requests", "answers"), ("requests", "operations"), ("", "outbox")];

fn group<'a>(transaction: &'a Value, parent: &str, name: &str) -> Option<&'a Map<String, Value>> {
    (if parent.is_empty() { transaction.get(name) } else { transaction.get(parent)?.get(name) })?.as_object()
}

fn history_path(paths: &StatePaths, session_id: &str, incarnation: Option<&str>) -> Result<std::path::PathBuf, Failure> {
    let partition = match incarnation {
        Some(i) if !i.is_empty() => i.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect::<String>(),
        _ => "legacy".to_string(),
    };
    Ok(transaction_path(paths, session_id)?.parent().expect("parent").join(format!("history.{partition}.v1.json")))
}

fn empty_history(transaction: &Value) -> Value {
    json!({
        "schema_version": 1,
        "session_id": transaction["session_id"],
        "endpoint_incarnation": transaction["endpoint"].get("incarnation").cloned().unwrap_or(Value::Null),
        "turns": {}, "questions": {}, "gate_authorities": {}, "reports": {}, "prompts": {}, "answers": {}, "operations": {}, "outbox": {},
    })
}

fn archive_compacted_history(paths: &StatePaths, before: &Value, after: &Value) -> Result<(), Failure> {
    let mut history = empty_history(before);
    let mut any = false;
    for (parent, name) in GROUPS {
        let (Some(b), a) = (group(before, parent, name), group(after, parent, name)) else { continue };
        for (id, value) in b {
            if a.is_none_or(|a| !a.contains_key(id)) {
                history[name].as_object_mut().expect("object").entry(id.clone()).or_insert_with(|| value.clone());
                any = true;
            }
        }
    }
    if !any {
        return Ok(());
    }
    let session_id = str_of(before, "session_id").unwrap_or("");
    let incarnation = before["endpoint"].get("incarnation").and_then(Value::as_str);
    let file = history_path(paths, session_id, incarnation)?;
    let legacy_file = file.parent().expect("parent").join("history.v1.json");
    let partitioned = read_json_strict(&file)?;
    let legacy = if partitioned.is_none() { read_json_strict(&legacy_file)? } else { None };
    let existing = partitioned.or_else(|| legacy.filter(|l| l.get("endpoint_incarnation").and_then(Value::as_str) == incarnation));
    if let Some(existing) = &existing
        && (existing.get("schema_version") != Some(&json!(1)) || str_of(existing, "session_id") != Some(session_id))
    {
        return Err(Failure::message("state_corrupt"));
    }
    let mut archive = existing.unwrap_or_else(|| empty_history(before));
    for (_, name) in GROUPS {
        let source = history[name].as_object().cloned().unwrap_or_default();
        let target = map_mut(&mut archive, name);
        for (id, value) in source {
            target.entry(id).or_insert(value);
        }
    }
    write_json(&file, &archive)
}

// ───────── 압축 ─────────

fn byte_len(transaction: &Value) -> usize {
    stringify(transaction).len()
}

/// 원본 `compactTransaction`.
pub fn compact_transaction(transaction: &mut Value, now: i64) -> Result<(), Failure> {
    normalize_outbox(transaction);
    let old = |time: &str| parse_iso_ms(time).is_some_and(|t| t + RETENTION_MS < now);
    let prompts_snapshot: Vec<(String, Value)> = transaction["requests"]["prompts"].as_object().map(|p| p.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    let pinned_prompt_ids: Vec<&String> = prompts_snapshot.iter().filter(|(_, r)| r["delegate_response_pending"] == true).map(|(k, _)| k).collect();
    let pinned_turns: Vec<Option<String>> = prompts_snapshot.iter().filter(|(_, r)| r["delegate_response_pending"] == true).map(|(_, r)| str_of(r, "coordinator_turn_id").map(String::from)).collect();
    let receipt_bearing: Vec<String> = prompts_snapshot
        .iter()
        .filter(|(_, request)| {
            let Some(turn) = str_of(request, "coordinator_turn_id").and_then(|id| transaction["canonical"]["turns"].get(id)) else { return false };
            if !str_of(turn, "status").is_some_and(|s| ACTIVE_TURN_STATUSES.contains(&s)) {
                return false;
            }
            let delivery = &turn["delivery"];
            if delivery["prompt_acknowledged"] != true {
                return false;
            }
            matches!(str_of(request, "phase"), Some("accepted" | "linked" | "terminal" | "completed"))
                && request["runtime_receipt"]["accepted"] == true
                && request["runtime_receipt"].get("command_id") == delivery.get("runtime_command_id")
                && request["runtime_receipt"].get("turn_id") == delivery.get("runtime_turn_id")
        })
        .map(|(id, _)| id.clone())
        .collect();
    let revision = transaction["revision"].as_i64().unwrap_or(0);
    let stale_events: Vec<String> = transaction["outbox"]
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, e)| {
                    e["emitted"] == true
                        && e["public_delivery"]["state"] == "acknowledged"
                        && e["transaction_revision"].as_i64().unwrap_or(0) < revision
                        && old(&match &e["payload"]["created_at"] {
                            Value::Null => String::new(),
                            Value::String(s) => s.clone(),
                            other => crate::util::js_to_string(other),
                        })
                })
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    for id in stale_events {
        map_mut(transaction, "outbox").shift_remove(&id);
    }
    let canonical_text = stringify(&transaction["canonical"]);
    for name in ["prompts", "answers", "operations"] {
        let removable: Vec<String> = transaction["requests"][name]
            .as_object()
            .map(|g| {
                g.iter()
                    .filter(|(id, request)| {
                        str_of(request, "phase") == Some("completed")
                            && !(name == "prompts" && pinned_prompt_ids.contains(id))
                            && !receipt_bearing.contains(id)
                            && str_of(request, "updated_at").is_some_and(old)
                            && !canonical_text.contains(id.as_str())
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for id in removable {
            map_mut(&mut transaction["requests"], name).shift_remove(&id);
        }
    }
    if byte_len(transaction) > MAX_NORMAL_BYTES {
        let mut tombstones: Vec<(String, String)> = transaction["requests"]["prompts"]
            .as_object()
            .map(|g| {
                g.iter()
                    .filter(|(id, r)| {
                        str_of(r, "phase") == Some("completed") && r.get("steer_disposition").is_some() && r.get("coordinator_turn_id").is_none() && !pinned_prompt_ids.contains(id) && !receipt_bearing.contains(id)
                    })
                    .map(|(id, r)| (id.clone(), str_of(r, "updated_at").unwrap_or("").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        tombstones.sort_by(|a, b| a.1.cmp(&b.1));
        for (id, _) in tombstones {
            map_mut(&mut transaction["requests"], "prompts").shift_remove(&id);
            if byte_len(transaction) <= MAX_NORMAL_BYTES {
                break;
            }
        }
    }
    if byte_len(transaction) > MAX_NORMAL_BYTES {
        let mut terminal: Vec<(String, String)> = transaction["canonical"]["turns"]
            .as_object()
            .map(|t| t.values().filter(|turn| str_of(turn, "status").is_some_and(|s| TERMINAL_TURN_STATUSES.contains(&s))).map(|t| (str_of(t, "updated_at").unwrap_or("").to_string(), str_of(t, "turn_id").unwrap_or("").to_string())).collect())
            .unwrap_or_default();
        terminal.sort();
        for (_, turn_id) in terminal {
            if pinned_turns.iter().any(|p| p.as_deref() == Some(turn_id.as_str())) {
                continue;
            }
            let promotion = &transaction["canonical"]["queue"]["selected_promotion"];
            if str_of(promotion, "from_turn_id") == Some(turn_id.as_str()) || str_of(promotion, "to_turn_id") == Some(turn_id.as_str()) {
                continue;
            }
            let blocked = transaction["requests"]["operations"].as_object().is_some_and(|ops| {
                ops.values().any(|r| str_of(&r["intent"], "turn_id") == Some(turn_id.as_str()) && (str_of(r, "phase") != Some("completed") || (r.get("safe_response").is_some() && !str_of(r, "updated_at").is_some_and(old))))
            });
            if blocked {
                continue;
            }
            let Some(turn) = transaction["canonical"]["turns"].get(&turn_id).cloned() else { continue };
            map_mut(&mut transaction["canonical"], "turns").shift_remove(&turn_id);
            for question in turn["question_ids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                map_mut(&mut transaction["canonical"], "questions").shift_remove(question);
            }
            let drop_ids = |group: &Value, matches: &dyn Fn(&Value) -> bool| -> Vec<String> { group.as_object().map(|g| g.iter().filter(|(_, v)| matches(v)).map(|(k, _)| k.clone()).collect()).unwrap_or_default() };
            for id in drop_ids(&transaction["canonical"]["gate_authorities"], &|a| str_of(&a["outcome"], "turn_id") == Some(turn_id.as_str())) {
                map_mut(&mut transaction["canonical"], "gate_authorities").shift_remove(&id);
            }
            for id in drop_ids(&transaction["requests"]["prompts"], &|r| str_of(r, "coordinator_turn_id") == Some(turn_id.as_str())) {
                map_mut(&mut transaction["requests"], "prompts").shift_remove(&id);
            }
            for id in drop_ids(&transaction["requests"]["answers"], &|r| str_of(r, "turn_id") == Some(turn_id.as_str())) {
                map_mut(&mut transaction["requests"], "answers").shift_remove(&id);
            }
            for id in drop_ids(&transaction["requests"]["operations"], &|r| str_of(&r["intent"], "turn_id") == Some(turn_id.as_str())) {
                map_mut(&mut transaction["requests"], "operations").shift_remove(&id);
            }
            for id in drop_ids(&transaction["canonical"]["reports"], &|r| str_of(r, "turn_id") == Some(turn_id.as_str())) {
                map_mut(&mut transaction["canonical"], "reports").shift_remove(&id);
            }
            if byte_len(transaction) <= MAX_NORMAL_BYTES {
                break;
            }
        }
    }
    if byte_len(transaction) > MAX_NORMAL_BYTES + EMERGENCY_BYTES {
        return Err(Failure::message("query_unavailable"));
    }
    Ok(())
}

pub fn has_emergency_capacity(transaction: &Value, incoming: usize, essential: bool) -> bool {
    let current = byte_len(transaction);
    current + incoming <= MAX_NORMAL_BYTES || (essential && current + incoming <= MAX_NORMAL_BYTES + EMERGENCY_BYTES)
}

// ───────── 폐쇄 승인 ─────────

/// 원본 `assertCloseAdmission`.
pub fn assert_close_admission(registry: &Value, transaction: &Value) -> Result<(), Failure> {
    let incarnation = transaction["endpoint"].get("incarnation").and_then(Value::as_str);
    let closing = registry["deletions"].as_object().is_some_and(|d| d.values().any(|e| str_of(e, "session_id") == str_of(transaction, "session_id") && e.get("endpoint_incarnation").and_then(Value::as_str) == incarnation));
    let stopping = transaction["requests"]["operations"].as_object().is_some_and(|o| o.values().any(|r| matches!(str_of(&r["intent"], "kind"), Some("stop" | "reap")) && str_of(r, "phase") == Some("remote_started")));
    if closing || stopping { Err(Failure::message("session_closing")) } else { Ok(()) }
}

fn retained_hint(registry: &mut Value, session_id: &str, transaction: &Value) {
    let unacked = transaction["outbox"].as_object().is_some_and(|o| o.values().any(|e| e["public_delivery"]["state"] != "acknowledged"));
    if unacked {
        let entry = json!({"session_id": session_id, "updated_at": now_iso()});
        map_mut(registry, "retained_sessions").insert(session_id.to_string(), entry);
    } else {
        map_mut(registry, "retained_sessions").shift_remove(session_id);
    }
}

/// 원본 `withAdmittedSessionTransaction`: 폐쇄 승인과 직렬화하고 로스터·보존 힌트를 갱신한다.
pub fn with_admitted_session_transaction<T>(paths: &StatePaths, session_id: &str, operation: impl FnOnce(&mut Value) -> Result<T, Failure>) -> Result<T, Failure> {
    with_namespace_registry(paths, |registry| {
        let mut reached = false;
        let (result, committed) = with_session_transaction_final(paths, session_id, |transaction| {
            assert_close_admission(registry, transaction)?;
            let value = operation(transaction)?;
            reached = true;
            Ok(value)
        })?;
        if let Some(latest) = reached.then_some(committed) {
            let revision = latest["revision"].as_i64().unwrap_or(0);
            let current = registry["scheduler_revision"].as_i64().unwrap_or(0);
            registry["scheduler_revision"] = json!(current.max(revision));
            let entry = json!({
                "session_id": session_id,
                "revision": revision,
                "digest": digest_of(&latest["canonical"]["queue"]),
                "active": !latest["canonical"]["queue"]["active_turn_id"].is_null() || latest["canonical"]["turns"].as_object().is_some_and(|t| t.values().any(|turn| str_of(turn, "status").is_some_and(|s| LIVE_OR_QUEUED.contains(&s)))) || latest["canonical"]["desired_session_state"] == "needs_user_input",
                "dirty": true,
                "updated_at": now_iso(),
            });
            map_mut(registry, "roster").insert(session_id.to_string(), entry);
            retained_hint(registry, session_id, &latest);
        }
        Ok(result)
    })
}

/// 원본 `pruneRetainedSessionIfEmpty`.
pub fn prune_retained_if_empty(paths: &StatePaths, session_id: &str) -> Result<(), Failure> {
    with_namespace_registry(paths, |registry| {
        lock(&transaction_lock_path(paths, session_id)?, || {
            let transaction = read_transaction_json(&transaction_path(paths, session_id)?)?.map(|mut t| {
                normalize_outbox(&mut t);
                t
            });
            let unacked = transaction.as_ref().is_some_and(|t| t["outbox"].as_object().is_some_and(|o| o.values().any(|e| e["public_delivery"]["state"] != "acknowledged")));
            if !unacked {
                map_mut(registry, "retained_sessions").shift_remove(session_id);
            }
            Ok(())
        })
    })
}

/// 원본 `admitSessionClose`.
pub fn admit_session_close(paths: &StatePaths, entry: &Value, idle_before_ms: Option<i64>) -> Result<Value, Failure> {
    let session_id = str_of(entry, "session_id").unwrap_or("").to_string();
    with_namespace_registry(paths, |registry| {
        lock(&transaction_lock_path(paths, &session_id)?, || {
            let Some(transaction) = read_transaction_json(&transaction_path(paths, &session_id)?)? else { return Err(Failure::message("resource_gone")) };
            assert_transaction(&transaction, &namespace_id(paths), &session_id)?;
            let deletion_id = str_of(entry, "deletion_id").unwrap_or("");
            let existing = registry["deletions"].get(deletion_id).cloned();
            if let Some(existing) = &existing
                && (existing.get("key_digest") != entry.get("key_digest") || existing.get("request_digest") != entry.get("request_digest"))
            {
                return Err(Failure::message("idempotency_conflict"));
            }
            let active = transaction["canonical"]["turns"].as_object().is_some_and(|t| t.values().any(|turn| str_of(turn, "status").is_some_and(|s| ACTIVE_TURN_STATUSES.contains(&s))));
            let reserved = transaction["requests"]["prompts"].as_object().is_some_and(|p| p.values().any(|r| str_of(r, "operation") != Some("turn.follow_up") && matches!(str_of(r, "phase"), Some("claimed" | "remote_started" | "accepted"))));
            if active || !transaction["canonical"]["queue"]["active_turn_id"].is_null() || reserved {
                return Err(Failure::message("active_turn_exists"));
            }
            if let Some(idle_before) = idle_before_ms {
                let activity = transaction["recovery"]["prompt_watermark_at"].as_str().or_else(|| str_of(&transaction["canonical"]["session"], "updated_at")).unwrap_or("");
                match parse_iso_ms(activity) {
                    Some(ms) if ms <= idle_before => {}
                    _ => return Err(Failure::message("session_not_idle")),
                }
            }
            map_mut(registry, "deletions").insert(deletion_id.to_string(), existing.unwrap_or_else(|| entry.clone()));
            Ok(transaction)
        })
    })
}

/// 원본 `recordDeletionIntent`.
pub fn record_deletion_intent(paths: &StatePaths, entry: &Value) -> Result<(), Failure> {
    with_namespace_registry(paths, |registry| {
        let deletion_id = str_of(entry, "deletion_id").unwrap_or("");
        let existing = registry["deletions"].get(deletion_id).cloned();
        if let Some(existing) = &existing
            && (existing.get("key_digest") != entry.get("key_digest") || existing.get("request_digest") != entry.get("request_digest"))
        {
            return Err(Failure::message("idempotency_conflict"));
        }
        map_mut(registry, "deletions").insert(deletion_id.to_string(), existing.unwrap_or_else(|| entry.clone()));
        Ok(())
    })
}

/// 원본 `advanceDeletion`.
pub fn advance_deletion(paths: &StatePaths, deletion_id: &str, phase: &str, cleanup: Option<Value>, safe_response: Option<&Value>) -> Result<(), Failure> {
    with_namespace_registry(paths, |registry| {
        let Some(entry) = registry["deletions"].get_mut(deletion_id) else { return Err(Failure::message("resource_gone")) };
        entry["phase"] = json!(phase);
        if let Some(Value::Object(patch)) = cleanup {
            let target = map_mut(entry, "cleanup");
            for (k, v) in patch {
                target.insert(k, v);
            }
        }
        entry["updated_at"] = json!(now_iso());
        if let Some(response) = safe_response {
            entry["safe_response"] = response.clone();
        }
        Ok(())
    })
}

/// 원본 `removeSessionTransaction`: 브로커 종료가 증명된 뒤에만 한 incarnation의 WAL을 지운다. 지웠으면 true.
pub fn remove_session_transaction(paths: &StatePaths, session_id: &str, endpoint_incarnation: &str) -> Result<bool, Failure> {
    with_namespace_registry(paths, |registry| {
        lock(&transaction_lock_path(paths, session_id)?, || {
            let file = transaction_path(paths, session_id)?;
            let Some(mut transaction) = read_transaction_json(&file)? else {
                map_mut(registry, "roster").shift_remove(session_id);
                map_mut(registry, "retained_sessions").shift_remove(session_id);
                return Ok(false);
            };
            assert_transaction(&transaction, &namespace_id(paths), session_id)?;
            normalize_outbox(&mut transaction);
            if transaction["endpoint"].get("incarnation").and_then(Value::as_str) != Some(endpoint_incarnation) {
                return Err(Failure::message("endpoint_stale"));
            }
            if transaction["outbox"].as_object().is_some_and(|o| o.values().any(|e| e["public_delivery"]["state"] != "acknowledged")) {
                return Ok(false);
            }
            remove_file(&file)?;
            map_mut(registry, "roster").shift_remove(session_id);
            map_mut(registry, "retained_sessions").shift_remove(session_id);
            Ok(true)
        })
    })
}

/// 원본 `removeCoordinatorStateFile`(없어도 부모 디렉터리를 동기화한다).
pub fn remove_file(file: &Path) -> Result<(), Failure> {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(failure(e)),
    }
    if let Some(parent) = file.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}
