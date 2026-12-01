//! 세션 생성 장부(레지스트리 `creations`)와 세션 WAL 첫 기록. 원본 `question-state.ts` 1744-2150·2170-2232·2831-2875.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::errors::Failure;
use crate::journal::now_iso;
use crate::public::{canonical_json, sha256_hex};
use crate::state::StatePaths;
use crate::wal::*;

fn is_hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn verifier_ok(verifier: &Value) -> bool {
    str_of(verifier, "key_id").is_some_and(is_hex64) && str_of(verifier, "public_key").is_some_and(|k| !k.is_empty())
}

pub fn deterministic_outbox_id(session_id: &str, revision: i64, kind: &str, entity: &str, entity_id: &str, incarnation: Option<&str>) -> String {
    let full = format!("txn:{session_id}:{revision}:{kind}:{entity}:{entity_id}{}", incarnation.filter(|i| !i.is_empty()).map(|i| format!(":inc:{i}")).unwrap_or_default());
    if full.len() <= 512 { full } else { format!("txn:{}", sha256_hex(&full)) }
}

/// 원본 `claimCreationRequest`.
pub fn claim_creation_request(paths: &StatePaths, key_digest: &str, request_digest: &str, tool: &str, verifier: &Value) -> Result<Value, Failure> {
    with_namespace_registry(paths, |registry| {
        if let Some(existing) = registry["creations"].get(key_digest) {
            if str_of(existing, "request_digest") != Some(request_digest) || str_of(existing, "tool") != Some(tool) {
                return Err(Failure::message("idempotency_conflict"));
            }
            if !existing.get("sidecar_verifier").is_some_and(|v| str_of(v, "key_id").is_some_and(is_hex64)) {
                return Err(Failure::message("state_corrupt"));
            }
            return Ok(existing.clone());
        }
        if !verifier_ok(verifier) {
            return Err(Failure::message("state_corrupt"));
        }
        let now = now_iso();
        let request = json!({
            "key_digest": key_digest,
            "request_digest": request_digest,
            "tool": tool,
            "phase": "claimed",
            "canonical_create_intent": null,
            "remote_create_key": format!("remote_{key_digest}"),
            "session_id": null,
            "endpoint_incarnation": null,
            "sidecar_verifier": verifier,
            "created_at": now,
            "updated_at": now,
        });
        map_mut(registry, "creations").insert(key_digest.to_string(), request.clone());
        Ok(request)
    })
}

/// 원본 `rotateClaimedCreationVerifier`.
pub fn rotate_claimed_creation_verifier(paths: &StatePaths, key_digest: &str, expected_key_id: &str, verifier: &Value) -> Result<Value, Failure> {
    with_namespace_registry(paths, |registry| {
        let Some(request) = registry["creations"].get_mut(key_digest) else { return Err(Failure::message("state_corrupt")) };
        if str_of(request, "phase") == Some("claimed") && str_of(&request["sidecar_verifier"], "key_id") == Some(expected_key_id) {
            if !verifier_ok(verifier) {
                return Err(Failure::message("state_corrupt"));
            }
            request["sidecar_verifier"] = verifier.clone();
            request["updated_at"] = json!(now_iso());
        }
        Ok(request.clone())
    })
}

/// 원본 `startCreationRemote`.
pub fn start_creation_remote(paths: &StatePaths, key_digest: &str, expected: &Value) -> Result<Value, Failure> {
    with_namespace_registry(paths, |registry| {
        let Some(request) = registry["creations"].get_mut(key_digest) else { return Err(Failure::message("state_corrupt")) };
        if !request.get("sidecar_verifier").is_some_and(Value::is_object) {
            return Err(Failure::message("state_corrupt"));
        }
        let phase = str_of(request, "phase").unwrap_or("").to_string();
        if phase == "claimed" && (request["sidecar_verifier"].get("key_id") != expected.get("key_id") || request["sidecar_verifier"].get("public_key") != expected.get("public_key")) {
            return Err(Failure::message("state_corrupt"));
        }
        if phase == "claimed" {
            request["phase"] = json!("remote_started");
        }
        if str_of(request, "phase") != Some("remote_started") {
            return Err(Failure::message("terminal_uncertain"));
        }
        request["updated_at"] = json!(now_iso());
        Ok(request.clone())
    })
}

/// 원본 `reconcileCreationRemoteVerifier`.
pub fn reconcile_creation_remote_verifier(paths: &StatePaths, key_digest: &str, candidate: &Value, used_key_id: &str) -> Result<Value, Failure> {
    with_namespace_registry(paths, |registry| {
        let Some(request) = registry["creations"].get_mut(key_digest) else { return Err(Failure::message("terminal_uncertain")) };
        if !request.get("sidecar_verifier").is_some_and(Value::is_object) || str_of(request, "phase") != Some("remote_started") || !is_hex64(used_key_id) {
            return Err(Failure::message("terminal_uncertain"));
        }
        if str_of(candidate, "key_id") == Some(used_key_id) {
            request["sidecar_verifier"] = candidate.clone();
        } else if str_of(&request["sidecar_verifier"], "key_id") != Some(used_key_id) {
            return Err(Failure::message("terminal_uncertain"));
        }
        request["updated_at"] = json!(now_iso());
        Ok(request.clone())
    })
}

/// 원본 `creationIntentDigest`: 관찰 시각을 뺀 의미 입력의 canonical JSON sha256.
pub fn creation_intent_digest(intent: &Value) -> String {
    let mut copy = intent.clone();
    if let Some(session) = copy.get_mut("session").and_then(Value::as_object_mut) {
        session.shift_remove("created_at");
        session.shift_remove("updated_at");
    }
    if let Some(events) = copy.get_mut("initial_events").and_then(Value::as_array_mut) {
        for event in events {
            if let Some(map) = event.as_object_mut() {
                map.shift_remove("created_at");
            }
        }
    }
    sha256_hex(&canonical_json(Some(&copy)))
}

/// 원본 `bindCreationRequest`.
pub fn bind_creation_request(paths: &StatePaths, key_digest: &str, intent: &Value) -> Result<Value, Failure> {
    with_namespace_registry(paths, |registry| {
        let session = &intent["session"];
        let broker = &session["broker"];
        let verifier_id = str_of(&broker["sidecar_verifier"], "key_id").unwrap_or("").to_string();
        let deletions = registry["deletions"].clone();
        let Some(request) = registry["creations"].get_mut(key_digest) else { return Err(Failure::message("state_corrupt")) };
        let bound_session = str_of(request, "session_id").map(String::from);
        if let Some(bound) = &bound_session
            && (Some(bound.as_str()) != str_of(session, "session_id") || request.get("endpoint_incarnation") != broker.get("endpoint_incarnation") || str_of(&request["sidecar_verifier"], "key_id") != Some(verifier_id.as_str()))
        {
            return Err(Failure::message("state_corrupt"));
        }
        let phase = str_of(request, "phase").unwrap_or("").to_string();
        if bound_session.is_none() && phase != "claimed" && str_of(&request["sidecar_verifier"], "key_id") != Some(verifier_id.as_str()) {
            return Err(Failure::message("terminal_uncertain"));
        }
        if bound_session.is_none() && phase == "claimed" {
            request["sidecar_verifier"] = broker["sidecar_verifier"].clone();
        }
        if deletions.as_object().is_some_and(|d| d.values().any(|e| str_of(e, "session_id") == str_of(session, "session_id") && e.get("endpoint_incarnation") == broker.get("endpoint_incarnation"))) {
            return Err(Failure::message("session_closing"));
        }
        if request.get("canonical_create_intent").is_some_and(|i| !i.is_null()) && creation_intent_digest(&request["canonical_create_intent"]) != creation_intent_digest(intent) {
            return Err(Failure::message("idempotency_conflict"));
        }
        if request.get("canonical_create_intent").is_none_or(Value::is_null) {
            request["canonical_create_intent"] = intent.clone();
        }
        request["session_id"] = session["session_id"].clone();
        request["endpoint_incarnation"] = broker["endpoint_incarnation"].clone();
        if str_of(request, "phase") == Some("claimed") {
            request["phase"] = json!("remote_started");
        }
        request["updated_at"] = json!(now_iso());
        Ok(request.clone())
    })
}

/// 원본 `initialCreationOutbox`.
fn initial_creation_outbox(intent: &Value, revision: i64) -> Value {
    let session_id = str_of(&intent["session"], "session_id").unwrap_or("");
    let incarnation = str_of(&intent["session"]["broker"], "endpoint_incarnation");
    let mut outbox = Map::new();
    for initial in intent["initial_events"].as_array().into_iter().flatten() {
        let Some(kind) = str_of(initial, "kind").filter(|k| !k.is_empty()) else { continue };
        let entity = str_of(initial, "entity").filter(|e| matches!(*e, "turn" | "question" | "report" | "deletion")).unwrap_or("session");
        let entity_id = str_of(initial, "entity_id").filter(|e| !e.is_empty()).unwrap_or(session_id);
        let id = deterministic_outbox_id(session_id, revision, kind, entity, entity_id, incarnation);
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!(session_id));
        for (key, value) in initial.as_object().into_iter().flatten() {
            if !matches!(key.as_str(), "kind" | "entity" | "entity_id") {
                payload.insert(key.clone(), value.clone());
            }
        }
        outbox.insert(
            id.clone(),
            json!({
                "id": id, "transaction_revision": revision, "kind": kind, "entity": entity, "entity_id": entity_id,
                "payload": payload, "emitted": false, "public_event_id": id,
                "public_delivery": {"public_event_id": id, "state": "pending", "claim_fence": null, "claim_expires_at": null, "journal_seq": null, "acknowledged_at": null},
            }),
        );
    }
    Value::Object(outbox)
}

fn roster_for(transaction: &Value, now: &str) -> Value {
    json!({
        "session_id": transaction["session_id"],
        "revision": transaction["revision"],
        "digest": digest_of(&transaction["canonical"]["queue"]),
        "active": !transaction["canonical"]["queue"]["active_turn_id"].is_null(),
        "dirty": true,
        "updated_at": now,
    })
}

/// 원본 `commitCreationWal`.
pub fn commit_creation_wal(paths: &StatePaths, key_digest: &str, intent: &Value) -> Result<Value, Failure> {
    let intent_digest = creation_intent_digest(intent);
    let session = &intent["session"];
    let session_id = str_of(session, "session_id").unwrap_or("").to_string();
    let namespace = str_of(session, "namespace_id").unwrap_or("").to_string();
    let incarnation = session["broker"]["endpoint_incarnation"].clone();
    if let Some(pre) = read_transaction_json(&transaction_path(paths, &session_id)?)? {
        assert_transaction(&pre, &namespace, &session_id)?;
        if pre["canonical"]["session"]["broker"]["endpoint_incarnation"] == incarnation && str_of(&pre, "creation_intent_digest") != Some(intent_digest.as_str()) {
            return Err(Failure::message("idempotency_conflict"));
        }
    }
    bind_creation_request(paths, key_digest, intent)?;
    with_namespace_registry(paths, |registry| {
        let lock = transaction_lock_path(paths, &session_id)?;
        gjc_sdk_state::durability::ensure_dir(lock.parent().expect("parent")).map_err(failure)?;
        gjc_sdk_state::file_lock::with_file_lock(&lock, &gjc_sdk_state::file_lock::FileLockOptions::default(), || -> Result<Value, Failure> {
            let request = registry["creations"].get(key_digest).cloned();
            let Some(request) = request.filter(|r| r.get("canonical_create_intent").is_some_and(|i| !i.is_null())) else { return Err(Failure::message("state_corrupt")) };
            let file = transaction_path(paths, &session_id)?;
            let mut existing = read_transaction_json(&file)?;
            if let Some(found) = &existing {
                assert_transaction(found, &namespace, &session_id)?;
                if found["canonical"]["session"]["broker"]["endpoint_incarnation"] != incarnation {
                    let prior_deleted = registry["deletions"].as_object().is_some_and(|d| {
                        d.values().any(|e| str_of(e, "session_id") == Some(session_id.as_str()) && e.get("endpoint_incarnation") == found["canonical"]["session"]["broker"].get("endpoint_incarnation") && str_of(e, "phase") == Some("completed"))
                    });
                    if !prior_deleted {
                        return Err(Failure::message("session_closing"));
                    }
                    existing = None;
                } else if str_of(found, "creation_intent_digest") != Some(intent_digest.as_str()) {
                    return Err(Failure::message("idempotency_conflict"));
                }
                if let Some(found) = &existing {
                    let entry = &mut registry["creations"][key_digest];
                    entry["phase"] = json!("wal_committed");
                    entry["wal_revision"] = found["revision"].clone();
                    entry["wal_digest"] = json!(digest_of(found));
                    entry["updated_at"] = json!(now_iso());
                    return Ok(found.clone());
                }
            }
            let now = now_iso();
            let mut recovery = json!({"prompt_watermark_at": null, "last_repaired_at": null});
            if str_of(intent, "kind") == Some("delegate") {
                recovery["initial_delegate_request"] = json!({"key_digest": key_digest, "request_digest": request["request_digest"]});
            }
            let transaction = json!({
                "schema_version": 1,
                "creation_intent_digest": intent_digest,
                "namespace_id": session["namespace_id"],
                "session_id": session["session_id"],
                "revision": 1,
                "endpoint": {"incarnation": incarnation, "observed_at": now},
                "canonical": {
                    "session": session,
                    "turns": {},
                    "queue": {"ordered_turn_ids": [], "active_turn_id": null, "selected_promotion": null},
                    "desired_session_state": intent["initial_state"],
                    "reports": {},
                    "gate_authorities": {},
                    "questions": {},
                },
                "requests": {"prompts": {}, "answers": {}, "operations": {}},
                "outbox": initial_creation_outbox(intent, 1),
                "projection": {
                    "applied_turns_revision": 0, "applied_reports_revision": 0, "applied_session_revision": 0, "applied_active_revision": 0, "applied_events_revision": 0,
                    "scheduler_pending_revision": 1, "scheduler_applied_revision": 0,
                    "scheduler_digest": digest_of(&json!({"session_id": session["session_id"], "revision": 1})),
                },
                "recovery": recovery,
            });
            assert_transaction(&transaction, &namespace, &session_id)?;
            write_json(&file, &transaction)?;
            let entry = &mut registry["creations"][key_digest];
            entry["phase"] = json!("wal_committed");
            entry["wal_revision"] = transaction["revision"].clone();
            entry["wal_digest"] = json!(digest_of(&transaction));
            entry["updated_at"] = json!(now);
            let current = registry["scheduler_revision"].as_i64().unwrap_or(0);
            registry["scheduler_revision"] = json!(current.max(1));
            let roster = roster_for(&transaction, &now);
            map_mut(registry, "roster").insert(session_id.clone(), roster);
            Ok(transaction)
        })
        .map_err(failure)?
    })
}

/// 원본 `advanceCreationReceipt`(퇴역 증명 없는 경로: projected·completed·uncertain).
pub fn advance_creation_receipt(paths: &StatePaths, key_digest: &str, phase: &str, safe_response: Option<&Value>) -> Result<(), Failure> {
    with_namespace_registry(paths, |registry| {
        let Some(request) = registry["creations"].get_mut(key_digest) else { return Err(Failure::message("state_corrupt")) };
        let current = str_of(request, "phase").unwrap_or("").to_string();
        if current == phase {
            return Ok(());
        }
        if phase != "uncertain" && phase != "retired" && current != "wal_committed" && current != "projected" {
            return Err(Failure::message("state_corrupt"));
        }
        request["phase"] = json!(phase);
        match safe_response {
            Some(response) => request["safe_response"] = response.clone(),
            None => {
                request.as_object_mut().expect("object").shift_remove("safe_response");
            }
        }
        request["updated_at"] = json!(now_iso());
        Ok(())
    })
}

/// 원본 `digest(...)`: 문자열 sha256 hex.
pub fn digest_text(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    gjc_sdk_state::host_identity::hex(&hasher.finalize())
}
