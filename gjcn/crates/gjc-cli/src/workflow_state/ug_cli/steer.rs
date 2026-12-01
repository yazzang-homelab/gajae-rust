//! `gjcn ultragoal steer`·`record-review-blockers`·`classify-blocker`·`record-critic-verdict`·`record-critic-gate-override`
//! (원본 `ultragoal-runtime.ts`의 `executeUltragoalSteeringCommand`와 기록 함수들).

use serde_json::{Map, Value, json};

use super::{NO_PLAN, Paths, Res, append_ledger, checkpoint, display, event, flag_value, gid, gstatus, read_ledger, read_plan, read_structured, receipt_line, str_of, write_plan};
use crate::workflow_state::Store;
use crate::workflow_state::ultragoal::{self, Plan};

const KINDS: [&str; 6] = ["add_subgoal", "split_subgoal", "reorder_pending", "revise_pending_wording", "annotate_ledger", "mark_blocked_superseded"];
const MAX_REVIEW_BLOCKER_DESCENTS: usize = 3;
const TERMINAL_CRITIC_CEILING: usize = 5;
const DEFAULT_REVIEW_BLOCKER_TITLE: &str = "Resolve final code-review blockers";

fn is_resolved(status: &str) -> bool {
    status == "complete" || status == "superseded"
}

fn steering_kind(g: &Value) -> Option<&str> {
    g.pointer("/steering/kind").and_then(Value::as_str)
}

// ───────────────────────────── steer ─────────────────────────────

fn require_text(value: &str, label: &str, kind: &str) -> Res<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("steer --{label} is required for {kind}"));
    }
    Ok(trimmed.to_string())
}

/// 원본 `requireSteeringEvidence`.
fn require_evidence(kind: &str, evidence: &str, rationale: &str) -> Res<(String, String)> {
    Ok((require_text(evidence, "evidence", kind)?, require_text(rationale, "rationale", kind)?))
}

/// 원본 `findGoalOrThrow`.
fn find_goal(plan: &Plan, goal_id: &str, kind: &str) -> Res<usize> {
    let id = goal_id.trim();
    if id.is_empty() {
        return Err(format!("steer --goal-id is required for {kind}"));
    }
    plan.goals.iter().position(|g| gid(g) == id).ok_or_else(|| format!("No ultragoal goal found for {id}."))
}

/// 원본 `requireGoalStatus`.
fn require_status(goal: &Value, allowed: &[&str], kind: &str) -> Res<()> {
    if allowed.contains(&gstatus(goal)) {
        return Ok(());
    }
    Err(format!("steer {kind} requires goal {} status {}; found {}", gid(goal), allowed.join(" or "), gstatus(goal)))
}

/// 원본 `parseJsonFlag`.
fn parse_json_flag(value: &str, label: &str, kind: &str) -> Res<Value> {
    let trimmed = require_text(value, label, kind)?;
    serde_json::from_str(&trimmed).map_err(|_| format!("steer --{label} must be valid JSON for {kind}: {}", super::js_parse_error(&trimmed)))
}

/// 원본 `parseReplacementSpecs`.
fn parse_replacements(value: &str, kind: &str) -> Res<Vec<(String, String)>> {
    let raw = parse_json_flag(value, "replacements-json", kind)?;
    let Some(items) = raw.as_array().filter(|a| a.len() >= 2) else {
        return Err("steer --replacements-json must be an array with at least two replacements".into());
    };
    let mut seen: Vec<(String, String)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(format!("steer --replacements-json[{index}] must be an object"));
        }
        let field = |k: &str| item.get(k).and_then(Value::as_str).map_or("", str::trim).to_string();
        let (title, objective) = (field("title"), field("objective"));
        if title.is_empty() || objective.is_empty() {
            return Err(format!("steer --replacements-json[{index}] requires non-empty title and objective"));
        }
        let spec = (title, objective);
        if seen.contains(&spec) {
            return Err(format!("steer --replacements-json[{index}] duplicates an earlier replacement"));
        }
        seen.push(spec);
    }
    Ok(seen)
}

/// 원본 `parsePendingOrder`.
fn parse_order(value: &str, kind: &str) -> Res<Vec<String>> {
    let raw = parse_json_flag(value, "order-json", kind)?;
    let Some(items) = raw.as_array().filter(|a| !a.is_empty()) else {
        return Err("steer --order-json must be a non-empty array of goal ids".into());
    };
    let mut ids: Vec<String> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("steer --order-json[{index}] must be a non-empty goal id string"));
        };
        if ids.iter().any(|x| x == id) {
            return Err(format!("steer --order-json contains duplicate goal id {id}"));
        }
        ids.push(id.to_string());
    }
    Ok(ids)
}

/// 원본 `requireValidationBatchSteeringAllowed`.
fn require_batch_steering_allowed(paths: &Paths, plan: &Plan, goal: &Value, kind: &str) -> Res<()> {
    let ledger = read_ledger(paths)?;
    let Some(metadata) = goal.get("validationBatch") else { return Ok(()) };
    match ultragoal::fresh_deferred_batch_blocker(plan, &ledger, metadata) {
        Some(blocker) => Err(format!("steer {kind} cannot invalidate validation batch {} while member {blocker} has a fresh deferred receipt", str_of(metadata, "batchId").unwrap_or(""))),
        None => Ok(()),
    }
}

/// 원본 `clearValidationBatchForBatch`.
fn clear_batch(plan: &mut Plan, metadata: Option<&Value>) {
    let Some(batch_id) = metadata.and_then(|m| m.get("batchId")).cloned() else { return };
    for g in &mut plan.goals {
        if g.pointer("/validationBatch/batchId") == Some(&batch_id)
            && let Some(o) = g.as_object_mut()
        {
            o.shift_remove("validationBatch");
        }
    }
}

/// 원본 `nextUltragoalGoalId`.
pub(super) fn next_goal_id(plan: &Plan, offset: usize) -> String {
    format!("G{:03}", plan.goals.len() + offset)
}

fn new_goal(id: &str, title: &str, objective: &str, now: &str, steering: Value) -> Value {
    json!({"id": id, "title": title, "objective": objective, "status": "pending", "createdAt": now, "updatedAt": now, "steering": steering})
}

fn set(goal: &mut Value, pairs: Vec<(&str, Value)>) {
    if let Some(o) = goal.as_object_mut() {
        for (k, v) in pairs {
            o.insert(k.to_string(), v);
        }
    }
}

/// 한 조향 종류를 적용하고 (안내 글, 영수증)을 돌려준다.
fn apply(store: &Store, paths: &Paths, plan: &mut Plan, kind: &str, args: &[String], evidence: &str, rationale: &str) -> Res<(String, Value)> {
    let goals_path = display(&paths.goals);
    let flag = |f: &str| flag_value(args, f).unwrap_or("").to_string();
    let accepted = format!("Accepted {kind} steering.\n");
    match kind {
        "add_subgoal" => {
            let title = require_text(&flag("--title"), "title", kind)?;
            let objective = require_text(&flag("--objective"), "objective", kind)?;
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            let now = super::now_iso();
            let id = next_goal_id(plan, 1);
            plan.goals.push(new_goal(&id, &title, &objective, &now, json!({"kind": kind, "evidence": evidence, "rationale": rationale})));
            plan.updated_at = now;
            write_plan(store, paths, plan)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("goalId", json!(id)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "goal_id": id, "goals_path": goals_path})))
        }
        "split_subgoal" => {
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            let i = find_goal(plan, &flag("--goal-id"), kind)?;
            require_status(&plan.goals[i], &["pending"], kind)?;
            require_batch_steering_allowed(paths, plan, &plan.goals[i], kind)?;
            let replacements = parse_replacements(&flag("--replacements-json"), kind)?;
            let now = super::now_iso();
            let ids: Vec<String> = (1..=replacements.len()).map(|n| next_goal_id(plan, n)).collect();
            let target = gid(&plan.goals[i]).to_string();
            let metadata = plan.goals[i].get("validationBatch").cloned();
            set(&mut plan.goals[i], vec![("status", json!("superseded")), ("evidence", json!(evidence)), ("updatedAt", json!(now)), ("steering", json!({"kind": kind, "evidence": evidence, "rationale": rationale, "replacementGoalIds": ids}))]);
            clear_batch(plan, metadata.as_ref());
            let new_goals: Vec<Value> = replacements
                .iter()
                .zip(&ids)
                .map(|((title, objective), id)| new_goal(id, title, objective, &now, json!({"kind": "split_replacement", "sourceGoalId": target, "evidence": evidence, "rationale": rationale})))
                .collect();
            plan.goals.splice(i + 1..i + 1, new_goals);
            plan.updated_at = now;
            write_plan(store, paths, plan)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("goalId", json!(target)), ("replacementGoalIds", json!(ids)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "goal_id": target, "replacement_goal_ids": ids, "goals_path": goals_path})))
        }
        "reorder_pending" => {
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            let pending: Vec<String> = plan.goals.iter().filter(|g| gstatus(g) == "pending").map(|g| gid(g).to_string()).collect();
            let order = parse_order(&flag("--order-json"), kind)?;
            for id in &order {
                let Some(goal) = plan.goals.iter().find(|g| gid(g) == id) else { return Err(format!("steer --order-json references unknown goal id {id}")) };
                if gstatus(goal) != "pending" {
                    return Err(format!("steer --order-json references non-pending goal id {id}"));
                }
            }
            let missing: Vec<&str> = pending.iter().filter(|id| !order.contains(id)).map(String::as_str).collect();
            if !missing.is_empty() {
                return Err(format!("steer --order-json missing pending goal id(s): {}", missing.join(", ")));
            }
            if order.len() != pending.len() {
                return Err("steer --order-json must include every pending goal exactly once".into());
            }
            let by_id: Vec<(String, Value)> = plan.goals.iter().map(|g| (gid(g).to_string(), g.clone())).collect();
            let mut remaining = order.iter();
            for g in &mut plan.goals {
                if gstatus(g) == "pending"
                    && let Some(next) = remaining.next().and_then(|id| by_id.iter().find(|(k, _)| k == id))
                {
                    *g = next.1.clone();
                }
            }
            plan.updated_at = super::now_iso();
            write_plan(store, paths, plan)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("previousPendingGoalIds", json!(pending)), ("pendingGoalIds", json!(order)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "pending_goal_ids": order, "goals_path": goals_path})))
        }
        "revise_pending_wording" => {
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            let i = find_goal(plan, &flag("--goal-id"), kind)?;
            require_status(&plan.goals[i], &["pending"], kind)?;
            require_batch_steering_allowed(paths, plan, &plan.goals[i], kind)?;
            let title = flag_value(args, "--title").map(str::trim);
            let objective = flag_value(args, "--objective").map(str::trim);
            if title == Some("") {
                return Err("steer --title must be non-empty for revise_pending_wording".into());
            }
            if objective == Some("") {
                return Err("steer --objective must be non-empty for revise_pending_wording".into());
            }
            if title.is_none() && objective.is_none() {
                return Err("revise_pending_wording requires --title and/or --objective".into());
            }
            let mut changed: Vec<&str> = Vec::new();
            let mut edits: Vec<(&str, Value)> = Vec::new();
            if let Some(t) = title {
                edits.push(("title", json!(t)));
                changed.push("title");
            }
            if let Some(o) = objective {
                edits.push(("objective", json!(o)));
                changed.push("objective");
            }
            let now = super::now_iso();
            edits.push(("updatedAt", json!(now)));
            edits.push(("steering", json!({"kind": kind, "evidence": evidence, "rationale": rationale, "changedFields": changed})));
            let metadata = plan.goals[i].get("validationBatch").cloned();
            set(&mut plan.goals[i], edits);
            clear_batch(plan, metadata.as_ref());
            plan.updated_at = now;
            let id = gid(&plan.goals[i]).to_string();
            write_plan(store, paths, plan)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("goalId", json!(id)), ("changedFields", json!(changed)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "goal_id": id, "changed_fields": changed, "goals_path": goals_path})))
        }
        "annotate_ledger" => {
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "ledger_path": display(&paths.ledger)})))
        }
        _ => {
            // mark_blocked_superseded
            let (evidence, rationale) = require_evidence(kind, evidence, rationale)?;
            let i = find_goal(plan, &flag("--goal-id"), kind)?;
            require_status(&plan.goals[i], &["blocked", "review_blocked"], kind)?;
            require_batch_steering_allowed(paths, plan, &plan.goals[i], kind)?;
            let id = gid(&plan.goals[i]).to_string();
            if !plan.goals.iter().any(|g| gstatus(g) != "superseded" && gid(g) != id) {
                return Err(format!("steer {kind} cannot supersede {id} because it is the only remaining required goal"));
            }
            let now = super::now_iso();
            let metadata = plan.goals[i].get("validationBatch").cloned();
            set(&mut plan.goals[i], vec![("status", json!("superseded")), ("evidence", json!(evidence)), ("updatedAt", json!(now)), ("steering", json!({"kind": kind, "evidence": evidence, "rationale": rationale, "noReplacementRequired": true}))]);
            clear_batch(plan, metadata.as_ref());
            plan.updated_at = now;
            write_plan(store, paths, plan)?;
            append_ledger(store, paths, event(vec![("event", json!("steering_accepted")), ("kind", json!(kind)), ("goalId", json!(id)), ("noReplacementRequired", json!(true)), ("evidence", json!(evidence)), ("rationale", json!(rationale))]))?;
            Ok((accepted, json!({"ok": true, "kind": kind, "goal_id": id, "no_replacement_required": true, "goals_path": goals_path})))
        }
    }
}

/// 원본 `executeUltragoalSteeringCommand`: 거절되면 `steering_rejected`를 장부에 남기고 오류를 그대로 낸다.
pub(super) fn steer(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<String> {
    let kind = flag_value(args, "--kind").filter(|k| KINDS.contains(k)).ok_or_else(|| format!("native steering currently supports --kind {}", KINDS.join(", ")))?;
    let mut plan = read_plan(paths)?.ok_or(NO_PLAN)?;
    let evidence = flag_value(args, "--evidence").unwrap_or("");
    let rationale = flag_value(args, "--rationale").unwrap_or("");
    match apply(store, paths, &mut plan, kind, args, evidence, rationale) {
        Ok((message, receipt)) => Ok(if json_out { receipt_line(receipt) } else { message }),
        Err(reason) => {
            let mut e = event(vec![("event", json!("steering_rejected")), ("kind", json!(kind))]);
            if let Some(g) = flag_value(args, "--goal-id").map(str::trim).filter(|g| !g.is_empty()) {
                e.insert("goalId".into(), json!(g));
            }
            e.insert("reason".into(), json!(reason));
            for (key, value) in [("evidence", evidence), ("rationale", rationale)] {
                if !value.trim().is_empty() {
                    e.insert(key.into(), json!(value.trim()));
                }
            }
            let payload: Map<String, Value> = [("goalId", "--goal-id"), ("title", "--title"), ("objective", "--objective"), ("replacementsJson", "--replacements-json"), ("orderJson", "--order-json")]
                .into_iter()
                .filter_map(|(k, f)| flag_value(args, f).map(|v| (k.to_string(), json!(v))))
                .collect();
            e.insert("payload".into(), Value::Object(payload));
            append_ledger(store, paths, e)?;
            Err(reason)
        }
    }
}

// ───────────────────────────── 검토 막힘 ─────────────────────────────

/// 원본 `recordUltragoalReviewBlockers`: 막힌 목표를 `review_blocked`로 바꾸고 막힘 해소 목표를 붙인다.
pub(super) fn record_review_blockers(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<String> {
    let goal_id = flag_value(args, "--goal-id").unwrap_or("");
    let objective = flag_value(args, "--objective").unwrap_or("").trim().to_string();
    if objective.is_empty() {
        return Err("record-review-blockers --objective is required".into());
    }
    let pre = read_plan(paths)?.ok_or(NO_PLAN)?;
    let done = |id: &str| -> String {
        if json_out { receipt_line(json!({"ok": true, "goal_id": id, "goals_path": display(&paths.goals)})) } else { "Recorded review blockers.\n".into() }
    };
    // 원본 `findOpenReviewBlockerGoal`: 같은 목적의 열린 막힘 해소 목표 중 첫째.
    let existing = pre.goals.iter().find(|g| steering_kind(g) == Some("review_blocker") && str_of(g, "objective").unwrap_or("").trim() == objective && !is_resolved(gstatus(g)));
    if let Some(e) = existing.filter(|e| e.pointer("/steering/blockedGoalId").and_then(Value::as_str) == Some(goal_id)) {
        return Ok(done(gid(e)));
    }
    let descents = pre.goals.iter().filter(|g| steering_kind(g) == Some("review_blocker") && g.pointer("/steering/blockedGoalId").and_then(Value::as_str) == Some(goal_id) && !is_resolved(gstatus(g))).count();
    if descents >= MAX_REVIEW_BLOCKER_DESCENTS {
        return Err(format!(
            "review_blocker_recursion_cap: goal {goal_id} already has {descents} unresolved review_blocker descents (cap={MAX_REVIEW_BLOCKER_DESCENTS}). Record a human pause/escalation or resolve existing blockers before recording more. Unresolved technical findings are never auto-completed."
        ));
    }
    let mut plan = checkpoint(store, paths, goal_id, "review_blocked", flag_value(args, "--evidence").unwrap_or(""), None)?;
    let now = super::now_iso();
    let id = next_goal_id(&plan, 1);
    let title = flag_value(args, "--title").unwrap_or(DEFAULT_REVIEW_BLOCKER_TITLE).trim();
    let title = if title.is_empty() { DEFAULT_REVIEW_BLOCKER_TITLE } else { title };
    plan.goals.push(new_goal(&id, title, &objective, &now, json!({"kind": "review_blocker", "blockedGoalId": goal_id})));
    plan.updated_at = now;
    write_plan(store, paths, &mut plan)?;
    append_ledger(store, paths, event(vec![("event", json!("review_blockers_recorded")), ("goalId", json!(goal_id)), ("blockerGoalId", json!(id))]))?;
    Ok(done(&id))
}

// ───────────────────────────── 분류·비평 ─────────────────────────────

/// 원본 `recordUltragoalBlockerClassification`.
pub(super) fn classify_blocker(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<String> {
    let evidence = flag_value(args, "--evidence").unwrap_or("").trim().to_string();
    if evidence.is_empty() {
        return Err("classify-blocker --evidence is required".into());
    }
    let classification = flag_value(args, "--classification").unwrap_or("");
    if classification != "human_blocked" && classification != "resolvable" {
        return Err("classify-blocker --classification must be \"human_blocked\" or \"resolvable\"".into());
    }
    let mut e = event(vec![("event", json!("blocker_classified")), ("classification", json!(classification))]);
    if let Some(g) = flag_value(args, "--goal-id").map(str::trim).filter(|g| !g.is_empty()) {
        e.insert("goalId".into(), json!(g));
    }
    e.insert("evidence".into(), json!(evidence));
    let entry = append_ledger(store, paths, e)?;
    let id = entry.get("eventId").and_then(Value::as_str).unwrap_or("");
    Ok(if json_out {
        receipt_line(json!({"ok": true, "event": "blocker_classified", "classification": classification, "event_id": id}))
    } else {
        format!("Recorded blocker classification: {classification} event-id={id}.\n")
    })
}

/// 원본 `stringArray`: 모두 글이면 다듬은 목록.
fn string_array(v: &Value) -> Option<Vec<String>> {
    v.as_array()?.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect()
}

/// 원본 `computeCriticVerdictPlanGeneration`.
fn plan_generation(plan: &Plan) -> String {
    let rows: Vec<Value> = plan.goals.iter().filter(|g| gstatus(g) != "superseded").map(|g| json!({"id": gid(g), "status": gstatus(g), "updatedAt": g.get("updatedAt").cloned().unwrap_or(Value::Null)})).collect();
    ultragoal::hash(&Value::Array(rows))
}

/// 원본 `recordUltragoalCriticVerdict`(+ 종단 비평 상한에 닿으면 `critic_gate_hard_stop`).
pub(super) fn record_critic_verdict(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<String> {
    let blockers = match flag_value(args, "--blockers-json") {
        Some(raw) => Some(string_array(&read_structured(&store.cwd, raw)?).ok_or("record-critic-verdict --blockers-json must be a JSON string array")?),
        None => None,
    };
    let evidence = flag_value(args, "--evidence").unwrap_or("").trim().to_string();
    if evidence.is_empty() {
        return Err("record-critic-verdict --evidence is required".into());
    }
    let terminus = flag_value(args, "--terminus").unwrap_or("");
    if terminus != "completion" && terminus != "pause" {
        return Err("record-critic-verdict --terminus must be \"completion\" or \"pause\"".into());
    }
    let verdict = flag_value(args, "--verdict").unwrap_or("");
    if !matches!(verdict, "OKAY" | "ITERATE" | "REJECT") {
        return Err("record-critic-verdict --verdict must be OKAY, ITERATE, or REJECT".into());
    }
    let blockers = blockers.unwrap_or_default();
    if terminus == "completion" && verdict == "OKAY" && !blockers.is_empty() {
        return Err("OKAY critic verdict must have empty blockers".into());
    }
    let classification = flag_value(args, "--classification-event-id").map(str::trim).filter(|c| !c.is_empty());
    if terminus == "pause" && classification.is_none() {
        return Err("record-critic-verdict --classification-event-id is required for pause verdicts".into());
    }
    let _lock = super::super::state_lock::hold(&paths.ledger)?;
    let plan = read_plan(paths)?.ok_or("record-critic-verdict requires an active ultragoal plan")?;
    let ledger = read_ledger(paths)?;
    if terminus == "pause" {
        let latest = ledger.iter().rev().find(|e| str_of(e, "event") == Some("blocker_classified"));
        if !latest.is_some_and(|l| str_of(l, "classification") == Some("human_blocked") && str_of(l, "eventId") == classification) {
            return Err("record-critic-verdict pause requires --classification-event-id to name the latest human_blocked classification".into());
        }
        if verdict == "OKAY" && !blockers.is_empty() {
            return Err("OKAY critic verdict must have empty blockers".into());
        }
    }
    let generation = plan_generation(&plan);
    let mut e = event(vec![("event", json!("critic_verdict")), ("terminus", json!(terminus)), ("verdict", json!(verdict)), ("evidence", json!(evidence)), ("blockers", json!(blockers)), ("planGeneration", json!(generation))]);
    if let Some(c) = classification {
        e.insert("classificationEventId".into(), json!(c));
    }
    if let Some(g) = flag_value(args, "--goal-id").map(str::trim).filter(|g| !g.is_empty()) {
        e.insert("goalId".into(), json!(g));
    }
    append_ledger(store, paths, e)?;
    let non_okay = ledger.iter().filter(|e| str_of(e, "event") == Some("critic_verdict") && str_of(e, "verdict") != Some("OKAY")).count() + usize::from(verdict != "OKAY");
    let hard_stop = ledger.iter().any(|e| str_of(e, "event") == Some("critic_gate_hard_stop"));
    if non_okay >= TERMINAL_CRITIC_CEILING && !hard_stop {
        append_ledger(store, paths, event(vec![("event", json!("critic_gate_hard_stop")), ("planGeneration", json!(generation)), ("reason", json!("Terminal critic verdict ceiling reached.")), ("count", json!(non_okay))]))?;
    }
    Ok(if json_out {
        receipt_line(json!({"ok": true, "event": "critic_verdict", "terminus": terminus, "verdict": verdict}))
    } else {
        format!("Recorded critic verdict: {verdict} ({terminus}).\n")
    })
}

/// 원본 `recordUltragoalCriticGateOverride`.
pub(super) fn record_critic_gate_override(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Res<String> {
    let evidence = flag_value(args, "--evidence").unwrap_or("").trim().to_string();
    if evidence.is_empty() {
        return Err("record-critic-gate-override --evidence is required".into());
    }
    let _lock = super::super::state_lock::hold(&paths.ledger)?;
    let ledger = read_ledger(paths)?;
    if !ledger.iter().any(|e| str_of(e, "event") == Some("critic_gate_hard_stop")) {
        return Err("record-critic-gate-override requires a durably recorded terminal critic hard stop".into());
    }
    let entry = append_ledger(store, paths, event(vec![("event", json!("critic_gate_override")), ("evidence", json!(evidence))]))?;
    let id = entry.get("eventId").and_then(Value::as_str).unwrap_or("");
    Ok(if json_out { receipt_line(json!({"ok": true, "event": "critic_gate_override", "event_id": id})) } else { format!("Recorded terminal critic gate override event-id={id}.\n") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 대체_목록은_두_개_이상이고_중복이_없어야_한다() {
        assert!(parse_replacements("[{\"title\":\"a\",\"objective\":\"b\"}]", "split_subgoal").unwrap_err().contains("at least two"));
        let dup = parse_replacements("[{\"title\":\"a\",\"objective\":\"b\"},{\"title\":\" a \",\"objective\":\"b\"}]", "split_subgoal").unwrap_err();
        assert_eq!(dup, "steer --replacements-json[1] duplicates an earlier replacement");
        assert!(parse_replacements("{bad", "split_subgoal").unwrap_err().starts_with("steer --replacements-json must be valid JSON for split_subgoal: JSON Parse error"));
        assert_eq!(parse_replacements("  ", "split_subgoal").unwrap_err(), "steer --replacements-json is required for split_subgoal");
    }

    #[test]
    fn 순서_목록은_빈_값과_중복을_거절한다() {
        assert_eq!(parse_order("[\" G1 \",\"G2\"]", "reorder_pending").unwrap(), vec!["G1", "G2"]);
        assert_eq!(parse_order("[\"G1\",\"G1\"]", "reorder_pending").unwrap_err(), "steer --order-json contains duplicate goal id G1");
        assert_eq!(parse_order("[1]", "reorder_pending").unwrap_err(), "steer --order-json[0] must be a non-empty goal id string");
        assert_eq!(parse_order("[]", "reorder_pending").unwrap_err(), "steer --order-json must be a non-empty array of goal ids");
    }

    #[test]
    fn 비평_세대는_대체된_목표를_뺀다() {
        let plan = |goals: Vec<Value>| Plan { brief: String::new(), mode: "aggregate".into(), objective: String::new(), aliases: None, created_at: String::new(), updated_at: String::new(), goals, binding: None, revision: None };
        let a = json!({"id": "G001", "status": "pending", "updatedAt": "t"});
        let gone = json!({"id": "G002", "status": "superseded", "updatedAt": "t"});
        assert_eq!(plan_generation(&plan(vec![a.clone(), gone])), plan_generation(&plan(vec![a])));
    }
}
