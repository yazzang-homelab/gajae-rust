//! 공개 전달(outbox → 저널). 원본 `question-state.ts` 2262-2495와 `server.ts` `exportRetainedDeliveries`(3547-3615).

use serde_json::{Value, json};

use crate::errors::Failure;
use crate::journal::{EventInput, append_event};
use crate::state::StatePaths;
use crate::txn::{prune_retained_if_empty, with_session_transaction};
use crate::wal::*;

const CLAIM_LEASE_MS: i64 = 30_000;

fn delivery_order_key(session_id: &str, event: &Value) -> String {
    format!("{session_id}\0{:0>20}\0{}", event["transaction_revision"].as_i64().unwrap_or(0), str_of(event, "public_event_id").unwrap_or(""))
}

fn claim_expired(delivery: &Value, now: i64) -> bool {
    delivery["state"] == "claimed" && delivery["claim_expires_at"].as_str().is_some_and(|t| parse_iso_ms(t).is_some_and(|ms| ms <= now))
}

pub struct Claim {
    pub session_id: String,
    pub event: Value,
    pub claim_fence: i64,
    pub endpoint_incarnation: Option<String>,
}

/// 원본 `claimPublicDelivery`.
pub fn claim_public_delivery(paths: &StatePaths, session_id: &str, limit: usize, after_order_key: Option<&str>) -> Result<Vec<(Value, i64)>, Failure> {
    let limit = limit.clamp(1, 128);
    let now = now_ms();
    let claims = with_session_transaction(paths, session_id, |transaction| {
        normalize_outbox(transaction);
        let mut keys: Vec<(i64, String, String)> = transaction["outbox"]
            .as_object()
            .map(|o| o.iter().map(|(k, e)| (e["transaction_revision"].as_i64().unwrap_or(0), str_of(e, "public_event_id").unwrap_or("").to_string(), k.clone())).collect())
            .unwrap_or_default();
        keys.sort();
        let revision = transaction["revision"].as_i64().unwrap_or(0);
        let mut claimed: Vec<(Value, i64)> = Vec::new();
        for (_, _, key) in keys {
            let event = transaction["outbox"][&key].clone();
            let delivery = &event["public_delivery"];
            if delivery["state"] == "acknowledged" {
                continue;
            }
            if after_order_key.is_some_and(|k| !k.is_empty() && delivery_order_key(session_id, &event).as_str() <= k) {
                continue;
            }
            if delivery["state"] == "claimed" && !claim_expired(delivery, now) {
                continue;
            }
            let fence = revision + claimed.len() as i64 + 1;
            let target = &mut transaction["outbox"][&key]["public_delivery"];
            target["state"] = json!("claimed");
            target["claim_fence"] = json!(fence);
            target["claim_expires_at"] = json!(iso_of_ms(now + CLAIM_LEASE_MS));
            claimed.push((transaction["outbox"][&key].clone(), fence));
            if claimed.len() >= limit {
                break;
            }
        }
        Ok(claimed)
    })?;
    prune_retained_if_empty(paths, session_id)?;
    Ok(claims)
}

/// 원본 `acknowledgePublicDelivery`.
pub fn acknowledge_public_delivery(paths: &StatePaths, session_id: &str, public_event_id: &str, claim_fence: i64, journal_seq: i64) -> Result<(), Failure> {
    with_session_transaction(paths, session_id, |transaction| {
        let key = transaction["outbox"].as_object().and_then(|o| o.iter().find(|(_, e)| str_of(e, "public_event_id") == Some(public_event_id)).map(|(k, _)| k.clone()));
        let Some(key) = key else { return Err(Failure::message("resource_gone")) };
        let delivery = &mut transaction["outbox"][&key]["public_delivery"];
        if delivery["state"] == "acknowledged" {
            return if delivery["journal_seq"].as_i64() == Some(journal_seq) { Ok(()) } else { Err(Failure::message("terminal_uncertain")) };
        }
        if delivery["state"] != "claimed" || delivery["claim_fence"].as_i64() != Some(claim_fence) {
            return Err(Failure::message("terminal_uncertain"));
        }
        delivery["state"] = json!("acknowledged");
        delivery["journal_seq"] = json!(journal_seq);
        delivery["claim_expires_at"] = Value::Null;
        delivery["acknowledged_at"] = json!(crate::journal::now_iso());
        Ok(())
    })?;
    prune_retained_if_empty(paths, session_id)
}

/// 원본 `recoverExpiredPublicDelivery`: 시한이 지난 점유를 대기로 되돌리고 되돌린 수를 낸다.
pub fn recover_expired_public_delivery(paths: &StatePaths, session_id: &str) -> Result<usize, Failure> {
    let recovered = with_session_transaction(paths, session_id, |transaction| {
        let now = now_ms();
        let mut recovered = 0;
        if let Some(outbox) = transaction["outbox"].as_object_mut() {
            for event in outbox.values_mut() {
                if !claim_expired(&event["public_delivery"], now) {
                    continue;
                }
                let delivery = &mut event["public_delivery"];
                delivery["state"] = json!("pending");
                delivery["claim_fence"] = Value::Null;
                delivery["claim_expires_at"] = Value::Null;
                recovered += 1;
            }
        }
        Ok(recovered)
    })?;
    prune_retained_if_empty(paths, session_id)?;
    Ok(recovered)
}

/// 원본 `releasePublicDeliveryClaim`.
pub fn release_public_delivery_claim(paths: &StatePaths, session_id: &str, public_event_id: &str, claim_fence: i64) -> Result<(), Failure> {
    with_session_transaction(paths, session_id, |transaction| {
        let key = transaction["outbox"].as_object().and_then(|o| o.iter().find(|(_, e)| str_of(e, "public_event_id") == Some(public_event_id)).map(|(k, _)| k.clone()));
        let Some(key) = key else { return Ok(()) };
        let delivery = &mut transaction["outbox"][&key]["public_delivery"];
        if delivery["state"] != "claimed" || delivery["claim_fence"].as_i64() != Some(claim_fence) {
            return Ok(());
        }
        delivery["state"] = json!("pending");
        delivery["claim_fence"] = Value::Null;
        delivery["claim_expires_at"] = Value::Null;
        Ok(())
    })
}

/// 원본 `enumeratePublicDeliveries`. 반환은 `(claims, next_cursor)`.
pub fn enumerate_public_deliveries(paths: &StatePaths, cursor: &str, limit: usize) -> Result<(Vec<Claim>, Option<String>), Failure> {
    let bounded = limit.clamp(1, 128);
    let mut sessions: Vec<String> = read_registry_locked(paths, |registry| {
        let mut names: Vec<String> = Vec::new();
        for table in ["roster", "retained_sessions"] {
            for key in registry[table].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
                if !names.contains(&key) {
                    names.push(key);
                }
            }
        }
        names
    })?;
    sessions.retain(|name| crate::util::valid_session_id(name));
    sessions.sort();
    let round_robin = cursor.starts_with("@session:");
    let round_robin_session = if round_robin { &cursor["@session:".len()..] } else { "" };
    let cursor_session = cursor.split('\0').next().unwrap_or("");
    let ordered: Vec<String> = if round_robin {
        match sessions.iter().position(|s| s == round_robin_session) {
            Some(start) => sessions[start + 1..].iter().chain(sessions[..=start].iter()).cloned().collect(),
            None => sessions.clone(),
        }
    } else {
        sessions.clone()
    };
    let visit: Vec<String> = ordered.into_iter().take((bounded * 2).max(1)).collect();
    let mut claims: Vec<Claim> = Vec::new();
    let mut last_visited: Option<String> = None;
    let outcome = (|| -> Result<(), Failure> {
        for session_id in &visit {
            last_visited = Some(session_id.clone());
            if !round_robin && !cursor_session.is_empty() && session_id.as_str() < cursor_session {
                continue;
            }
            let after = (!round_robin && session_id == cursor_session).then_some(cursor);
            if bounded.saturating_sub(claims.len()) == 0 {
                break;
            }
            let remaining = bounded - claims.len();
            let batch = match claim_public_delivery(paths, session_id, remaining, after) {
                Ok(batch) => batch,
                Err(Failure::Message(m)) if m == "resource_gone" || m == "state_corrupt" => Vec::new(),
                Err(other) => return Err(other),
            };
            let incarnation = match crate::txn::read_session_transaction(paths, session_id) {
                Ok(t) => t.and_then(|t| t["canonical"]["session"]["broker"]["endpoint_incarnation"].as_str().map(String::from)),
                Err(Failure::Message(m)) if m == "state_corrupt" => None,
                Err(other) => return Err(other),
            };
            for (event, fence) in batch {
                claims.push(Claim { session_id: session_id.clone(), event, claim_fence: fence, endpoint_incarnation: incarnation.clone() });
            }
            if claims.len() >= bounded {
                break;
            }
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        for claim in &claims {
            let _ = release_public_delivery_claim(paths, &claim.session_id, str_of(&claim.event, "public_event_id").unwrap_or(""), claim.claim_fence);
        }
        return Err(error);
    }
    if !round_robin {
        claims.retain(|c| delivery_order_key(&c.session_id, &c.event).as_str() > cursor);
    }
    claims.truncate(bounded);
    let next = if round_robin {
        Some(match &last_visited {
            Some(session) => format!("@session:{session}"),
            None => cursor.to_string(),
        })
    } else {
        claims.last().map(|last| delivery_order_key(&last.session_id, &last.event))
    };
    Ok((claims, next))
}

/// 원본 `exportRetainedDeliveries(32)`: outbox 의도를 저널로 내보내고 확인 응답한다.
pub fn export_retained_deliveries(paths: &StatePaths) -> Result<(), Failure> {
    let stored = read_registry_locked(paths, |r| r["delivery_discovery_cursor"].as_str().unwrap_or("").to_string())?;
    let cursor = if stored.starts_with("@session:") { stored } else { "@session:".to_string() };
    let (claims, next) = enumerate_public_deliveries(paths, &cursor, 32)?;
    let mut index = 0;
    while index < claims.len() {
        let claim = &claims[index];
        let payload = &claim.event["payload"];
        let event_id = str_of(&claim.event, "public_event_id").unwrap_or("").to_string();
        let attempt = (|| -> Result<(), Failure> {
            let text = |key: &str| payload.get(key).and_then(Value::as_str).map(String::from);
            let input = EventInput {
                stable_id: Some(event_id.clone()),
                kind: str_of(&claim.event, "kind").unwrap_or("").to_string(),
                summary: "Coordinator event recorded.".to_string(),
                session_id: Some(text("session_id").unwrap_or_else(|| claim.session_id.clone())),
                turn_id: text("turn_id"),
                question_id: text("question_id"),
                report_id: text("report_id"),
                payload_ref: None,
                metadata: claim.endpoint_incarnation.as_ref().map(|i| json!({"endpoint_incarnation": i})),
            };
            let event = append_event(&paths.projections, &input)?;
            acknowledge_public_delivery(paths, &claim.session_id, &event_id, claim.claim_fence, event["seq"].as_i64().unwrap_or(0))
        })();
        if let Err(error) = attempt {
            let _ = release_public_delivery_claim(paths, &claim.session_id, &event_id, claim.claim_fence);
            for pending in &claims[index + 1..] {
                let _ = release_public_delivery_claim(paths, &pending.session_id, str_of(&pending.event, "public_event_id").unwrap_or(""), pending.claim_fence);
            }
            return Err(error);
        }
        index += 1;
    }
    if let Some(next) = next {
        advance_delivery_cursor(paths, &next)?;
    }
    Ok(())
}
