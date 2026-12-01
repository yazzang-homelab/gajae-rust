//! ultragoal 영속 완료 검증(원본 `ultragoal-guard.ts`의 `verifyUltragoalDurableCompletionState`·`validateCompletionReceipt`,
//! `ultragoal-receipt-freshness.ts`, `ultragoal-runtime.ts`의 계획 정규화·해시). Stop을 풀어도 되는 상태만 `releases_stop`이 참이다.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// 원본 `UltragoalGuardState`.
pub type State = &'static str;

const VERIFIED: State = "active_verified_complete";
const STALE: State = "active_stale_receipt";
const MISSING_FINAL: State = "active_missing_final_receipt";
const MISSING: State = "active_missing_receipt";
const DIRTY: State = "active_dirty_quality_gate";
const UNREADABLE: State = "unreadable_fail_closed";
const TERMINAL_CRITIC_CEILING: usize = 5;

/// Stop을 풀어 주는 상태(`ultragoalDurableCompletionReleasesStop`).
pub fn releases_stop(state: State) -> bool {
    state == "inactive" || state == VERIFIED
}

// ───────────────────────────── 해시 ─────────────────────────────

/// `stableStructuredValue`: 객체 키를 정렬한다(`undefined`는 값을 만들 때 키를 빼서 이미 없다).
fn stable(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(stable).collect()),
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            Value::Object(keys.into_iter().map(|k| (k.clone(), stable(&m[k]))).collect())
        }
        other => other.clone(),
    }
}

pub(super) fn hash(v: &Value) -> String {
    let text = serde_json::to_string(&stable(v)).unwrap_or_default();
    Sha256::digest(text.as_bytes()).iter().fold(String::new(), |mut acc, b| {
        acc.push_str(&format!("{b:02x}"));
        acc
    })
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn non_empty(v: &Value, key: &str) -> Option<String> {
    str_of(v, key).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

// ───────────────────────────── 계획 읽기 ─────────────────────────────

/// 정규화한 계획(`UltragoalPlan`). `revision`은 저장된 `state_revision`(유한한 수일 때만).
pub(super) struct Plan {
    pub(super) brief: String,
    pub(super) mode: String,
    pub(super) objective: String,
    pub(super) aliases: Option<Value>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) goals: Vec<Value>,
    pub(super) binding: Option<Map<String, Value>>,
    pub(super) revision: Option<f64>,
}

pub(super) fn validation_batch_hash(batch: &Value) -> String {
    hash(&json!({"schemaVersion": batch.get("schemaVersion"), "batchId": batch.get("batchId"), "memberIds": batch.get("memberIds"), "finalGoalId": batch.get("finalGoalId"), "mode": batch.get("mode")}))
}

/// `normalizeSavedValidationBatch`: 어긋나면 오류(계획을 못 읽는 것으로 본다).
fn normalize_batch(value: Option<&Value>, id: &str) -> Result<Option<Value>, String> {
    let Some(v) = value.filter(|v| v.is_object()) else { return Ok(None) };
    if v.get("schemaVersion") != Some(&json!(1)) {
        return Err(format!("Goal {id} validation batch schemaVersion must be 1"));
    }
    let batch_id = non_empty(v, "batchId").ok_or_else(|| format!("Goal {id} validation batch batchId is required"))?;
    let members: Vec<String> = match v.get("memberIds").and_then(Value::as_array) {
        Some(a) if a.iter().all(Value::is_string) => a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).collect(),
        _ => return Err(format!("Goal {id} validation batch memberIds must be non-empty")),
    };
    if members.is_empty() {
        return Err(format!("Goal {id} validation batch memberIds must be non-empty"));
    }
    let unique: std::collections::BTreeSet<&String> = members.iter().collect();
    if unique.len() != members.len() || members.iter().any(String::is_empty) {
        return Err(format!("Goal {id} validation batch memberIds must be unique non-empty strings"));
    }
    if !members.iter().any(|m| m == id) {
        return Err(format!("Goal {id} validation batch must include its goal id"));
    }
    let final_id = non_empty(v, "finalGoalId").filter(|f| members.contains(f)).ok_or_else(|| format!("Goal {id} validation batch finalGoalId must be a member"))?;
    if str_of(v, "mode") != Some("aggregate-only") {
        return Err(format!("Goal {id} validation batch mode must be aggregate-only"));
    }
    let meta = non_empty(v, "metadataHash").ok_or_else(|| format!("Goal {id} validation batch metadataHash is required"))?;
    let basis = json!({"schemaVersion": 1, "batchId": batch_id, "memberIds": members, "finalGoalId": final_id, "mode": "aggregate-only"});
    if meta != validation_batch_hash(&basis) {
        return Err(format!("Goal {id} has stale validation batch metadata hash"));
    }
    let mut out = basis.as_object().cloned().unwrap_or_default();
    out.insert("metadataHash".into(), json!(meta));
    Ok(Some(Value::Object(out)))
}

fn normalize_status(v: Option<&Value>) -> &'static str {
    match v.and_then(Value::as_str) {
        Some("active") => "active",
        Some("complete") => "complete",
        Some("failed") => "failed",
        Some("blocked") => "blocked",
        Some("review_blocked") => "review_blocked",
        Some("superseded") => "superseded",
        _ => "pending",
    }
}

/// `normalizePlan`.
pub(super) fn normalize_plan(raw: &Value) -> Result<Plan, String> {
    if !raw.is_object() {
        return Err("Invalid ultragoal plan: expected object".into());
    }
    let created_at = non_empty(raw, "createdAt").unwrap_or_else(super::now_iso);
    let mode = if str_of(raw, "gjcGoalMode") == Some("per-story") { "per-story" } else { "aggregate" }.to_string();
    let objective = non_empty(raw, "gjcObjective").unwrap_or_else(|| super::DEFAULT_ULTRAGOAL_OBJECTIVE.to_string());
    let mut goals = Vec::new();
    for (index, item) in raw.get("goals").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let empty = Value::Object(Map::new());
        let rec = if item.is_object() { item } else { &empty };
        let id = non_empty(rec, "id").unwrap_or_else(|| format!("G{:03}", index + 1));
        let title = non_empty(rec, "title").unwrap_or_else(|| id.clone());
        let goal_created = non_empty(rec, "createdAt").unwrap_or_else(|| created_at.clone());
        let mut g = rec.as_object().cloned().unwrap_or_default();
        g.insert("id".into(), json!(id));
        g.insert("title".into(), json!(title));
        g.insert("objective".into(), json!(non_empty(rec, "objective").unwrap_or_else(|| title.clone())));
        g.insert("status".into(), json!(normalize_status(rec.get("status"))));
        g.insert("createdAt".into(), json!(goal_created));
        g.insert("updatedAt".into(), json!(non_empty(rec, "updatedAt").unwrap_or_else(|| goal_created.clone())));
        for key in ["startedAt", "completedAt", "evidence"] {
            match non_empty(rec, key) {
                Some(s) => g.insert(key.into(), json!(s)),
                None => g.shift_remove(key),
            };
        }
        for key in ["steering", "completionVerification"] {
            if !rec.get(key).is_some_and(Value::is_object) {
                g.shift_remove(key);
            }
        }
        match normalize_batch(rec.get("validationBatch"), &id)? {
            Some(b) => g.insert("validationBatch".into(), b),
            None => g.shift_remove("validationBatch"),
        };
        goals.push(Value::Object(g));
    }
    let aliases = raw.get("gjcObjectiveAliases").and_then(Value::as_array).map(|a| Value::Array(a.iter().filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())).cloned().collect()));
    let binding = match raw.get("repositoryBinding") {
        Some(b) => Some(super::ralplan::parse_binding(b)?),
        None => None,
    };
    let updated_at = non_empty(raw, "updatedAt").unwrap_or_else(|| created_at.clone());
    let revision = raw.get("state_revision").and_then(Value::as_f64).filter(|f| f.is_finite());
    Ok(Plan { brief: non_empty(raw, "brief").unwrap_or_default(), mode, objective, aliases, created_at, updated_at, goals, binding, revision })
}

fn read_ledger(path: &Path) -> Result<Vec<Value>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| serde_json::from_str(l).map_err(|e| e.to_string())).collect()
}

// ───────────────────────────── 영수증 신선도 ─────────────────────────────

fn gid(g: &Value) -> &str {
    str_of(g, "id").unwrap_or("")
}
fn status(g: &Value) -> &str {
    str_of(g, "status").unwrap_or("pending")
}
pub(super) fn required(plan: &Plan) -> Vec<&Value> {
    plan.goals.iter().filter(|g| status(g) != "superseded").collect()
}
fn receipt_of(g: &Value) -> Option<&Value> {
    g.get("completionVerification")
}
fn batch_role(receipt: &Value) -> Option<&str> {
    receipt.pointer("/validationBatch/role").and_then(Value::as_str)
}

/// 이 장부 사건은 목표 행을 바꾸지 않는 기록이다(`isReceiptFreshnessBookkeepingEvent`).
fn bookkeeping(event: &Value) -> bool {
    matches!(str_of(event, "event"), Some("nudge" | "critic_verdict"))
}

fn latest_relevant_event(ledger: &[Value], relevant: &[String], exclude: Option<&str>) -> Value {
    for event in ledger.iter().rev() {
        let id = str_of(event, "eventId").map(str::trim).filter(|s| !s.is_empty());
        if id.is_some() && id == exclude {
            continue;
        }
        if bookkeeping(event) {
            continue;
        }
        let goal = str_of(event, "goalId").map_or("", str::trim);
        if !goal.is_empty() && relevant.iter().any(|r| r == goal) {
            return id.map_or(Value::Null, |i| json!(i));
        }
    }
    Value::Null
}

/// `receiptRelevantGoals`: 검증 묶음의 마지막 목표면 묶음 전체, 아니면 종류에 따라 필수 목표 전체 또는 자기 하나. 없는 목표를 가리키면 오류.
fn relevant_goals<'a>(plan: &'a Plan, goal: &'a Value, kind: &str) -> Result<Vec<&'a Value>, String> {
    if goal.pointer("/validationBatch/finalGoalId").and_then(Value::as_str) == Some(gid(goal)) {
        let members = goal.pointer("/validationBatch/memberIds").and_then(Value::as_array).cloned().unwrap_or_default();
        return members.iter().map(|m| plan.goals.iter().find(|g| Some(gid(g)) == m.as_str()).ok_or_else(|| "validation batch references missing goal".to_string())).collect();
    }
    Ok(if kind == "final-aggregate" { required(plan) } else { vec![goal] })
}

fn with_fields(goal: &Value, edits: &[(&str, Option<Value>)]) -> Value {
    let mut m = goal.as_object().cloned().unwrap_or_default();
    for (k, v) in edits {
        match v {
            Some(v) => m.insert((*k).into(), v.clone()),
            None => m.shift_remove(*k),
        };
    }
    Value::Object(m)
}

fn plan_snapshot(plan: &Plan, goal: &Value, before: Option<&Value>, target_updated: &str, kind: &str) -> Value {
    let target = |g: &Value| with_fields(g, &[("status", before.cloned()), ("updatedAt", Some(json!(target_updated))), ("evidence", None), ("completedAt", None), ("completionVerification", None)]);
    let goals: Vec<Value> = if kind == "final-aggregate" {
        plan.goals.iter().map(|g| if gid(g) == gid(goal) { target(g) } else { with_fields(g, &[("completionVerification", None)]) }).collect()
    } else {
        vec![target(goal)]
    };
    let mut m = Map::new();
    m.insert("version".into(), json!(1));
    m.insert("brief".into(), json!(plan.brief));
    m.insert("gjcGoalMode".into(), json!(plan.mode));
    m.insert("gjcObjective".into(), json!(plan.objective));
    if let Some(a) = &plan.aliases {
        m.insert("gjcObjectiveAliases".into(), a.clone());
    }
    m.insert("createdAt".into(), json!(plan.created_at));
    m.insert("goals".into(), Value::Array(goals));
    Value::Object(m)
}

/// `computeUltragoalPlanGeneration`의 `planGeneration`.
fn plan_generation(plan: &Plan, ledger: &[Value], goal: &Value, kind: &str, before: Option<&Value>, exclude: Option<&str>) -> Result<String, String> {
    plan_generation_basis(plan, ledger, goal, kind, before, None, exclude).map(|(g, _)| g)
}

/// `computeUltragoalPlanGeneration`: `(planGeneration, basis)`. `target_updated`가 없으면 목표의 `updatedAt`.
pub(super) fn plan_generation_basis(plan: &Plan, ledger: &[Value], goal: &Value, kind: &str, before: Option<&Value>, target_updated: Option<&str>, exclude: Option<&str>) -> Result<(String, Value), String> {
    let relevant = relevant_goals(plan, goal, kind)?;
    let ids: Vec<String> = relevant.iter().map(|g| gid(g).to_string()).collect();
    let target_updated = target_updated.unwrap_or_else(|| str_of(goal, "updatedAt").unwrap_or(""));
    let plan_hash = hash(&plan_snapshot(plan, goal, before, target_updated, kind));
    let set: Vec<Value> = relevant
        .iter()
        .map(|g| {
            let mut m = Map::new();
            m.insert("id".into(), json!(gid(g)));
            let own = gid(g) == gid(goal);
            if let Some(s) = if own { before.cloned() } else { g.get("status").cloned() } {
                m.insert("status".into(), s);
            }
            m.insert("updatedAt".into(), json!(if own { target_updated } else { str_of(g, "updatedAt").unwrap_or("") }));
            Value::Object(m)
        })
        .collect();
    let basis = json!({
        "planHashBeforeCheckpoint": plan_hash,
        "latestRelevantLedgerEventIdBeforeCheckpoint": latest_relevant_event(ledger, &ids, exclude),
        "goalUpdatedAtBeforeCheckpoint": target_updated,
        "relevantGoalIdsBeforeCheckpoint": ids,
        "requiredGoalSetHashBeforeCheckpoint": hash(&Value::Array(set)),
    });
    Ok((hash(&basis), basis))
}

pub(super) fn find_receipt_event<'a>(ledger: &'a [Value], receipt: &Value) -> Option<&'a Value> {
    ledger.iter().find(|e| {
        if e.get("eventId") != receipt.get("checkpointLedgerEventId") || str_of(e, "event") != Some("goal_checkpointed") || e.get("goalId") != receipt.get("goalId") {
            return false;
        }
        let er = e.get("completionVerification");
        str_of(e, "status") == Some("complete")
            && er.and_then(|r| r.get("receiptId")) == receipt.get("receiptId")
            && er.and_then(|r| r.get("receiptKind")) == receipt.get("receiptKind")
            && er.and_then(|r| r.get("planGeneration")) == receipt.get("planGeneration")
    })
}

fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(|v| v.as_str().is_none_or(|s| !s.is_empty()) && !v.is_null() && v.as_bool() != Some(false))
}

/// `validateReceiptFreshBase`: 어긋나면 상태.
fn fresh_base(plan: &Plan, ledger: &[Value], goal: &Value, receipt: &Value, kind: &str) -> Option<State> {
    fresh_base_diag(plan, ledger, goal, receipt, kind).map(|(s, _)| s)
}

/// `validateReceiptFreshBase`: 어긋나면 `(상태, 원본 메시지)`.
pub(super) fn fresh_base_diag(plan: &Plan, ledger: &[Value], goal: &Value, receipt: &Value, kind: &str) -> Option<(State, String)> {
    let id = gid(goal);
    let stale = |what: &str| Some((STALE, format!("Ultragoal {id} {what}")));
    if receipt.get("schemaVersion") != Some(&json!(1)) || str_of(receipt, "goalId") != Some(id) || str_of(receipt, "receiptKind") != Some(kind) || !truthy(receipt.get("planGeneration")) || !truthy(receipt.get("checkpointLedgerEventId")) {
        return stale("receipt is malformed or stale.");
    }
    let Some(event) = find_receipt_event(ledger, receipt) else { return stale("receipt ledger event is missing.") };
    if event.get("completionVerification").is_none_or(|er| hash(er) != hash(receipt)) {
        return stale("receipt does not match its ledger event receipt.");
    }
    let current = plan_generation(plan, ledger, goal, kind, receipt.get("goalStatusBeforeCheckpoint"), str_of(receipt, "checkpointLedgerEventId"));
    if current.ok().as_deref() != str_of(receipt, "planGeneration") {
        return stale("receipt generation is stale.");
    }
    if event.get("qualityGateJson").map(hash).as_deref() != str_of(receipt, "qualityGateHash") {
        return Some((DIRTY, format!("Ultragoal {id} receipt quality-gate hash does not match ledger.")));
    }
    if str_of(goal, "updatedAt") != str_of(receipt, "verifiedAt") {
        return stale("receipt target changed after verification.");
    }
    None
}

/// 원본 `requireDeferredMemberReceiptFresh`(`requireClose: false`): 신선한 지연 멤버 영수증을 돌려준다.
pub(super) fn require_deferred_member_fresh<'a>(plan: &Plan, ledger: &[Value], member: &'a Value, field: &str) -> Result<&'a Value, String> {
    let id = gid(member);
    let receipt = receipt_of(member).filter(|r| batch_role(r) == Some("deferred-member")).ok_or_else(|| format!("{field} requires fresh deferred receipt for {id}"))?;
    let batch = &receipt["validationBatch"];
    if member.pointer("/validationBatch/metadataHash").is_none() || member.pointer("/validationBatch/metadataHash") != batch.get("metadataHash") || member.pointer("/validationBatch/batchId") != batch.get("batchId") {
        return Err(format!("{field}.{id} Ultragoal {id} deferred receipt is malformed or stale."));
    }
    if let Some((_, message)) = fresh_base_diag(plan, ledger, member, receipt, "per-goal") {
        return Err(format!("{field}.{id} {message}"));
    }
    Ok(receipt)
}

/// `validateLedgerAnchoredHistoricalReceipt`: 계획이 자라 신선하지 않아도 장부에 묶인 과거 증거로 선다.
fn historical(ledger: &[Value], goal: &Value, receipt: &Value) -> Option<State> {
    if receipt.get("schemaVersion") != Some(&json!(1)) || str_of(receipt, "goalId") != Some(gid(goal)) || !truthy(receipt.get("planGeneration")) || !truthy(receipt.get("checkpointLedgerEventId")) || receipt.get("basis").map(hash).as_deref() != str_of(receipt, "planGeneration") {
        return Some(STALE);
    }
    let Some(event) = find_receipt_event(ledger, receipt) else { return Some(STALE) };
    if event.get("completionVerification").is_none_or(|er| hash(er) != hash(receipt)) {
        return Some(STALE);
    }
    if event.get("qualityGateJson").map(hash).as_deref() != str_of(receipt, "qualityGateHash") {
        return Some(DIRTY);
    }
    (str_of(goal, "updatedAt") != str_of(receipt, "verifiedAt")).then_some(STALE)
}

fn find_goal<'a>(plan: &'a Plan, id: Option<&str>) -> Option<&'a Value> {
    plan.goals.iter().find(|g| Some(gid(g)) == id)
}

/// `findFreshBatchCloseReceipt`: 지연 멤버의 묶음을 닫은 최종 목표의 영수증.
fn fresh_batch_close<'a>(plan: &'a Plan, ledger: &[Value], deferred_receipt: &Value, deferred_id: &str) -> Option<&'a Value> {
    let batch = deferred_receipt.get("validationBatch").filter(|_| batch_role(deferred_receipt) == Some("deferred-member"))?;
    let final_goal = find_goal(plan, str_of(batch, "finalGoalId"))?;
    let final_receipt = receipt_of(final_goal).filter(|r| batch_role(r) == Some("batch-close"))?;
    let close = final_receipt.get("validationBatch")?;
    if close.get("batchId") != batch.get("batchId") || close.pointer(&format!("/memberReceiptIds/{deferred_id}")) != deferred_receipt.get("receiptId") {
        return None;
    }
    let kind = str_of(final_receipt, "receiptKind").unwrap_or("");
    match fresh_base(plan, ledger, final_goal, final_receipt, kind) {
        None => Some(final_receipt),
        Some(_) => historical(ledger, final_goal, final_receipt).is_none().then_some(final_receipt),
    }
}

/// `validateDeferredMemberReceiptFresh`.
fn deferred_member(plan: &Plan, ledger: &[Value], goal: &Value, receipt: &Value, kind: &str, require_close: bool) -> State {
    let batch = receipt.get("validationBatch").filter(|_| batch_role(receipt) == Some("deferred-member"));
    let Some(batch) = batch else { return STALE };
    if goal.pointer("/validationBatch/metadataHash") != batch.get("metadataHash") || goal.pointer("/validationBatch/batchId") != batch.get("batchId") {
        return STALE;
    }
    if let Some(s) = fresh_base(plan, ledger, goal, receipt, kind) {
        return s;
    }
    if require_close && fresh_batch_close(plan, ledger, receipt, gid(goal)).is_none() {
        return MISSING_FINAL;
    }
    VERIFIED
}

/// 원본 `freshDeferredValidationBatchBlocker`: 신선한 지연 영수증이 있는데 묶음이 아직 닫히지 않은 멤버(조향이 묶음을 지우면 안 된다).
pub(super) fn fresh_deferred_batch_blocker(plan: &Plan, ledger: &[Value], metadata: &Value) -> Option<String> {
    let members = metadata.get("memberIds").and_then(Value::as_array)?;
    for id in members.iter().filter_map(Value::as_str) {
        let Some(member) = find_goal(plan, Some(id)) else { continue };
        let Some(own) = member.get("validationBatch").filter(|_| status(member) == "complete") else { continue };
        let Some(receipt) = receipt_of(member).filter(|r| batch_role(r) == Some("deferred-member")) else { continue };
        if deferred_member(plan, ledger, member, receipt, "per-goal", false) != VERIFIED {
            continue;
        }
        // 원본 `findFreshValidationBatchClose`(멤버 자신의 묶음 메타데이터로 잰다).
        let closed = fresh_batch_close(plan, ledger, receipt, id).and_then(|r| r.get("validationBatch")).is_some_and(|close| {
            find_goal(plan, str_of(own, "finalGoalId")).is_some()
                && str_of(close, "role") == Some("batch-close")
                && close.get("batchId") == own.get("batchId")
                && close.get("finalGoalId") == own.get("finalGoalId")
                && close.get("memberIds") == own.get("memberIds")
                && close.pointer(&format!("/memberMetadataHashes/{id}")) == own.get("metadataHash")
        });
        if !closed {
            return Some(id.to_string());
        }
    }
    None
}

pub(super) fn critic_ceiling_reached(ledger: &[Value]) -> bool {
    ledger.iter().filter(|e| str_of(e, "event") == Some("critic_verdict") && str_of(e, "verdict") != Some("OKAY")).count() >= TERMINAL_CRITIC_CEILING || ledger.iter().any(|e| str_of(e, "event") == Some("critic_gate_hard_stop"))
}

pub(super) fn critic_overridden(ledger: &[Value]) -> bool {
    let mut after = false;
    for e in ledger.iter().rev() {
        match str_of(e, "event") {
            Some("critic_gate_override") => after = true,
            Some("critic_gate_hard_stop") => return after,
            _ => {}
        }
    }
    false
}

/// 검토자 대체 목표가 지워진 묶음 최종을 대신할 수 있는지(`hasFreshReviewedBatchFinalReplacement`).
fn fresh_final_replacement(plan: &Plan, ledger: &[Value], deferred: &Value) -> bool {
    let Some(final_goal) = find_goal(plan, deferred.pointer("/completionVerification/validationBatch/finalGoalId").and_then(Value::as_str)) else { return false };
    if status(final_goal) != "superseded" {
        return false;
    }
    let reps: Vec<&Value> = plan.goals.iter().filter(|g| status(g) == "complete" && g.pointer("/steering/kind").and_then(Value::as_str) == Some("review_blocker") && g.pointer("/steering/blockedGoalId").and_then(Value::as_str) == Some(gid(final_goal))).collect();
    let [rep] = reps.as_slice() else { return false };
    receipt_of(rep).is_some_and(|r| str_of(r, "receiptKind") == Some("per-goal")) && validate_receipt(plan, ledger, rep, "per-goal") == VERIFIED
}

/// `validateCompletionReceipt`.
fn validate_receipt(plan: &Plan, ledger: &[Value], goal: &Value, kind: &str) -> State {
    let Some(receipt) = receipt_of(goal) else { return if kind == "final-aggregate" { MISSING_FINAL } else { MISSING } };
    if kind == "final-aggregate"
        && let Some(event) = find_receipt_event(ledger, receipt)
        && event.pointer("/qualityGateJson/criticReview/verdict").and_then(Value::as_str) != Some("OKAY")
    {
        return "active_missing_critic_verdict";
    }
    if batch_role(receipt) == Some("deferred-member") {
        return deferred_member(plan, ledger, goal, receipt, kind, true);
    }
    if let Some(s) = fresh_base(plan, ledger, goal, receipt, kind) {
        return s;
    }
    if kind == "final-aggregate" && critic_ceiling_reached(ledger) && !critic_overridden(ledger) {
        return STALE;
    }
    if batch_role(receipt) == Some("batch-close") {
        let batch = &receipt["validationBatch"];
        let final_id = str_of(batch, "finalGoalId");
        for member_id in batch.get("memberIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            let member = find_goal(plan, Some(member_id));
            let meta = member.and_then(|m| m.pointer("/validationBatch/metadataHash"));
            if meta.is_none() || meta != batch.pointer(&format!("/memberMetadataHashes/{member_id}")) {
                return STALE;
            }
            if Some(member_id) == final_id {
                continue;
            }
            let Some(member_receipt) = member.and_then(receipt_of).filter(|r| batch_role(r) == Some("deferred-member")) else { return MISSING_FINAL };
            let s = deferred_member(plan, ledger, member.unwrap_or(&Value::Null), member_receipt, "per-goal", false);
            if s != VERIFIED {
                return s;
            }
            if batch.pointer(&format!("/memberReceiptIds/{member_id}")) != member_receipt.get("receiptId") || batch.pointer(&format!("/memberChangeSetHashes/{member_id}")) != member_receipt.pointer("/validationBatch/changeSetHash") {
                return STALE;
            }
        }
    }
    if kind == "final-aggregate" {
        if required(plan).iter().any(|g| status(g) != "complete") {
            return MISSING_FINAL;
        }
        for prior in required(plan) {
            if gid(prior) == gid(goal) {
                continue;
            }
            let Some(prior_receipt) = receipt_of(prior) else { return MISSING };
            if batch_role(prior_receipt) != Some("deferred-member") && str_of(prior_receipt, "receiptKind") == Some("final-aggregate") {
                // 이전 최종 영수증은 계획이 자라 낡은 경우의 과거 증거다.
                if let Some(s) = historical(ledger, prior, prior_receipt) {
                    return s;
                }
                continue;
            }
            let s = if batch_role(prior_receipt) == Some("deferred-member") { deferred_member(plan, ledger, prior, prior_receipt, "per-goal", !fresh_final_replacement(plan, ledger, prior)) } else { validate_receipt(plan, ledger, prior, "per-goal") };
            if s != VERIFIED {
                return s;
            }
        }
    }
    VERIFIED
}

/// 가장 최근의 신선한 최종 집계 영수증을 가진 목표, 없으면 마지막 보유자(`findFinalAggregateReceiptGoal`).
fn final_aggregate_goal<'a>(plan: &'a Plan, ledger: &[Value]) -> Option<&'a Value> {
    let cands: Vec<&Value> = required(plan).into_iter().rev().filter(|g| receipt_of(g).and_then(|r| str_of(r, "receiptKind")) == Some("final-aggregate")).collect();
    cands.iter().copied().find(|g| validate_receipt(plan, ledger, g, "final-aggregate") == VERIFIED).or_else(|| cands.first().copied())
}

// ───────────────────────────── 진입점 ─────────────────────────────

/// 집계 방식의 질문 차단 진단을 상태로 옮긴 것(`isUltragoalAskBlocked` + `verify…`의 매핑).
fn aggregate_state(plan: &Plan, ledger: &[Value]) -> State {
    if plan.goals.iter().any(|g| status(g) == "review_blocked") {
        return "active_review_blocked_recorded";
    }
    let Some(final_goal) = final_aggregate_goal(plan, ledger) else { return MISSING_FINAL };
    if validate_receipt(plan, ledger, final_goal, "final-aggregate") == VERIFIED { VERIFIED } else { MISSING_FINAL }
}

/// 이야기 한 줄: `(id, title, status, 검증 영수증 유무)`.
pub type StoryRow = (String, String, String, bool);

/// 진행 개요가 읽는 계획의 이야기들(원본 `collect-project-progress.ts` `readUltragoal`): 파일이 없으면 `Ok(None)`,
/// 읽거나 풀 수 없으면 `Err`. 이야기가 하나도 없으면 계획이 없는 것으로 본다. 각 이야기는 `(id, title, status, 검증 영수증 유무)`.
pub fn read_stories(session_root: &Path) -> Result<Option<(String, Vec<StoryRow>)>, String> {
    let text = match fs::read_to_string(session_root.join("ultragoal").join("goals.json")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let plan = normalize_plan(&serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?)?;
    if plan.goals.is_empty() {
        return Ok(None);
    }
    let stories = plan
        .goals
        .iter()
        .map(|g| {
            let receipt = g.get("completionVerification").and_then(|c| c.get("receiptId")).is_some_and(Value::is_string);
            (gid(g).to_string(), str_of(g, "title").unwrap_or("").to_string(), status(g).to_string(), receipt)
        })
        .collect();
    Ok(Some((plan.objective, stories)))
}

/// `verifyUltragoalDurableCompletionState`: 세션 폴더의 `ultragoal/goals.json`·`ledger.jsonl`을 읽어 완료 상태를 가린다.
pub fn verify(session_root: &Path) -> State {
    let dir = session_root.join("ultragoal");
    match fs::metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "inactive",
        Err(_) => return UNREADABLE,
    }
    let plan_text = match fs::read_to_string(dir.join("goals.json")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "inactive",
        Err(_) => return UNREADABLE,
    };
    let plan = match serde_json::from_str::<Value>(&plan_text).map_err(|e| e.to_string()).and_then(|v| normalize_plan(&v)) {
        Ok(p) => p,
        Err(_) => return UNREADABLE,
    };
    let Ok(ledger) = read_ledger(&dir.join("ledger.jsonl")) else { return UNREADABLE };
    if plan.goals.iter().any(|g| status(g) == "review_blocked") {
        return "active_review_blocked_recorded";
    }
    let incomplete: Vec<&Value> = required(&plan).into_iter().filter(|g| !matches!(status(g), "complete" | "superseded")).collect();
    if incomplete.iter().any(|g| matches!(status(g), "blocked" | "failed")) {
        return DIRTY;
    }
    if plan.mode == "per-story" {
        if required(&plan).iter().any(|g| status(g) != "complete") {
            return MISSING;
        }
        for goal in required(&plan) {
            let s = validate_receipt(&plan, &ledger, goal, "per-goal");
            if s != VERIFIED {
                return s;
            }
        }
        return VERIFIED;
    }
    if !incomplete.is_empty() {
        return MISSING_FINAL;
    }
    aggregate_state(&plan, &ledger)
}


/// `validateCompletionReceipt`의 `(상태, 메시지)` — 네이티브 훅 차단 문구에 들어가는 원본 문구를 맞춘다.
fn validate_receipt_diag(plan: &Plan, ledger: &[Value], goal: &Value, kind: &str) -> (State, String) {
    let id = gid(goal);
    let Some(receipt) = receipt_of(goal) else {
        let state = if kind == "final-aggregate" { MISSING_FINAL } else { MISSING };
        return (state, format!("Ultragoal {id} has no {kind} completion verification receipt."));
    };
    if kind == "final-aggregate"
        && let Some(event) = find_receipt_event(ledger, receipt)
        && event.pointer("/qualityGateJson/criticReview/verdict").and_then(Value::as_str) != Some("OKAY")
    {
        return ("active_missing_critic_verdict", format!("Ultragoal {id} final aggregate receipt checkpoint requires criticReview with verdict OKAY."));
    }
    if batch_role(receipt) != Some("deferred-member") {
        if let Some((state, message)) = fresh_base_diag(plan, ledger, goal, receipt, kind) {
            return (state, message);
        }
        if kind == "final-aggregate" && critic_ceiling_reached(ledger) && !critic_overridden(ledger) {
            return (STALE, format!("Ultragoal {id} final aggregate receipt is stale because the terminal-critic ceiling is currently reached."));
        }
    }
    if kind == "final-aggregate" {
        let incomplete: Vec<&Value> = required(plan).into_iter().filter(|g| status(g) != "complete").collect();
        if !incomplete.is_empty() {
            let ids = incomplete.iter().map(|g| gid(g).to_string()).collect::<Vec<_>>().join(", ");
            return (MISSING_FINAL, format!("Ultragoal final receipt is not valid while required goals remain incomplete: {ids}."));
        }
        for prior in required(plan) {
            if gid(prior) == gid(goal) {
                continue;
            }
            if receipt_of(prior).is_none() {
                return (MISSING, format!("Ultragoal final receipt is missing per-goal evidence for: {}.", gid(prior)));
            }
        }
    }
    (VERIFIED, format!("Ultragoal {id} has a fresh {kind} receipt."))
}

/// `verifyUltragoalDurableCompletionState`의 `(state, message)` 쌍. 네이티브 훅(`buildActiveUltragoalPromptContext`·`buildSkillStopOutput`)의
/// 차단 문구는 원본 메시지를 그대로 싣는다. 상태는 `verify`와 같은 규칙, 메시지는 흔한 경로(미완료·차단·검토 차단기록·영수증 없음)를 원문대로 둔다.
pub fn diagnose(session_root: &Path) -> (State, String) {
    let state = verify(session_root);
    if releases_stop(state) {
        return (state, String::new());
    }
    let dir = session_root.join("ultragoal");
    let read = || -> Result<(Plan, Vec<Value>), ()> {
        let text = fs::read_to_string(dir.join("goals.json")).map_err(|_| ())?;
        let plan = normalize_plan(&serde_json::from_str::<Value>(&text).map_err(|_| ())?).map_err(|_| ())?;
        let ledger = read_ledger(&dir.join("ledger.jsonl")).map_err(|_| ())?;
        Ok((plan, ledger))
    };
    let Ok((plan, ledger)) = read() else {
        return (state, format!("Unable to read durable Ultragoal state: cannot parse {}", dir.join("goals.json").display()));
    };
    match state {
        "active_review_blocked_recorded" => (state, "Ultragoal has recorded review blockers; complete blocker work and rerun verification.".to_string()),
        DIRTY => (state, "Ultragoal has blocked or failed goals; record blockers or rerun verification.".to_string()),
        MISSING => {
            if plan.mode == "per-story" {
                let incomplete: Vec<&Value> = required(&plan).into_iter().filter(|g| status(g) != "complete").collect();
                if !incomplete.is_empty() {
                    let ids = incomplete.iter().map(|g| gid(g).to_string()).collect::<Vec<_>>().join(", ");
                    return (state, format!("Ultragoal per-story completion requires all required stories to be complete; incomplete: {ids}."));
                }
                for goal in required(&plan) {
                    let (s, message) = validate_receipt_diag(&plan, &ledger, goal, "per-goal");
                    if s != VERIFIED {
                        return (s, message);
                    }
                }
            }
            (state, "Ultragoal aggregate completion is missing a final aggregate receipt.".to_string())
        }
        MISSING_FINAL => {
            let incomplete: Vec<&Value> = required(&plan).into_iter().filter(|g| !matches!(status(g), "complete" | "superseded")).collect();
            if !incomplete.is_empty() {
                let ids = incomplete.iter().map(|g| gid(g).to_string()).collect::<Vec<_>>().join(", ");
                return (state, format!("Ultragoal has incomplete required goals: {ids}."));
            }
            let Some(final_goal) = final_aggregate_goal(&plan, &ledger) else {
                return (state, "Ultragoal aggregate completion is missing a final aggregate receipt.".to_string());
            };
            let (_, message) = validate_receipt_diag(&plan, &ledger, final_goal, "final-aggregate");
            (state, message)
        }
        _ => {
            // 영수증 신선도 계열(per-story 검증 실패): 처음으로 어긋나는 목표의 진단 문구.
            for goal in required(&plan) {
                let (s, message) = validate_receipt_diag(&plan, &ledger, goal, "per-goal");
                if s != VERIFIED {
                    return (state, message);
                }
            }
            (state, "Ultragoal verification is incomplete.".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 목표 하나짜리 집계 계획과, 그 목표의 최종 집계 영수증이 붙은 장부를 세션 폴더에 만든다.
    fn fixture(dir: &Path, critic: &str) -> (Value, Value) {
        let mut goal = json!({"id": "G001", "title": "t", "objective": "t", "status": "complete", "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"});
        let plan_json = |g: &Value| json!({"version": 1, "brief": "b", "gjcGoalMode": "aggregate", "gjcObjective": super::super::DEFAULT_ULTRAGOAL_OBJECTIVE, "goals": [g], "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"});
        let gate = json!({"criticReview": {"verdict": critic}});
        let plan = normalize_plan(&plan_json(&goal)).unwrap();
        let generation = plan_generation(&plan, &[], &plan.goals[0], "final-aggregate", Some(&json!("active")), Some("ev-1")).unwrap();
        let receipt = json!({"schemaVersion": 1, "goalId": "G001", "receiptKind": "final-aggregate", "receiptId": "r-1", "planGeneration": generation, "checkpointLedgerEventId": "ev-1", "goalStatusBeforeCheckpoint": "active", "qualityGateHash": hash(&gate), "verifiedAt": "2026-01-01T00:05:00.000Z"});
        goal["completionVerification"] = receipt.clone();
        let event = json!({"eventId": "ev-1", "event": "goal_checkpointed", "goalId": "G001", "status": "complete", "completionVerification": receipt, "qualityGateJson": gate});
        fs::create_dir_all(dir.join("ultragoal")).unwrap();
        fs::write(dir.join("ultragoal/goals.json"), plan_json(&goal).to_string()).unwrap();
        fs::write(dir.join("ultragoal/ledger.jsonl"), format!("{event}\n")).unwrap();
        (plan_json(&goal), event)
    }

    fn write_plan(dir: &Path, plan: &Value) {
        fs::write(dir.join("ultragoal/goals.json"), plan.to_string()).unwrap();
    }

    #[test]
    fn 폴더가_없거나_계획이_없으면_풀린다() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(verify(t.path()), "inactive");
        fs::create_dir_all(t.path().join("ultragoal")).unwrap();
        assert_eq!(verify(t.path()), "inactive");
        assert!(releases_stop("inactive"));
    }

    #[test]
    fn 읽을_수_없는_계획은_막힌다() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("ultragoal")).unwrap();
        fs::write(t.path().join("ultragoal/goals.json"), "{bad").unwrap();
        assert_eq!(verify(t.path()), "unreadable_fail_closed");
        fs::write(t.path().join("ultragoal/goals.json"), "").unwrap();
        assert_eq!(verify(t.path()), "unreadable_fail_closed");
    }

    #[test]
    fn 신선한_최종_집계_영수증이면_완료다() {
        let t = tempfile::tempdir().unwrap();
        fixture(t.path(), "OKAY");
        assert_eq!(verify(t.path()), "active_verified_complete");
    }

    #[test]
    fn 영수증이_낡거나_장부와_다르면_막힌다() {
        let t = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture(t.path(), "OKAY");
        plan["goals"][0]["updatedAt"] = json!("2026-01-02T00:00:00.000Z");
        write_plan(t.path(), &plan);
        assert_eq!(verify(t.path()), "active_missing_final_receipt", "집계 방식은 모든 비통과를 최종 영수증 부재로 낸다");
        // 장부가 비면 영수증의 장부 사건이 없다.
        let (plan, _) = fixture(t.path(), "OKAY");
        write_plan(t.path(), &plan);
        fs::write(t.path().join("ultragoal/ledger.jsonl"), "").unwrap();
        assert_eq!(verify(t.path()), "active_missing_final_receipt");
    }

    #[test]
    fn 영수증_검증기는_상태를_구분한다() {
        let t = tempfile::tempdir().unwrap();
        let (plan_json, _) = fixture(t.path(), "OKAY");
        let plan = normalize_plan(&plan_json).unwrap();
        let ledger = read_ledger(&t.path().join("ultragoal/ledger.jsonl")).unwrap();
        assert_eq!(validate_receipt(&plan, &ledger, &plan.goals[0], "final-aggregate"), VERIFIED);
        assert_eq!(validate_receipt(&plan, &[], &plan.goals[0], "final-aggregate"), STALE);
        let mut tampered = plan.goals[0].clone();
        tampered["updatedAt"] = json!("2026-02-01T00:00:00.000Z");
        assert_eq!(validate_receipt(&plan, &ledger, &tampered, "final-aggregate"), STALE);
        let mut dirty = ledger.clone();
        dirty[0]["qualityGateJson"]["criticReview"]["note"] = json!("x");
        dirty[0]["completionVerification"]["qualityGateHash"] = json!("0");
        assert_eq!(validate_receipt(&plan, &dirty, &plan.goals[0], "final-aggregate"), STALE, "장부 영수증이 목표 영수증과 다르면 낡음");
        let mut no_receipt = plan.goals[0].clone();
        no_receipt.as_object_mut().unwrap().shift_remove("completionVerification");
        assert_eq!(validate_receipt(&plan, &ledger, &no_receipt, "final-aggregate"), MISSING_FINAL);
        assert_eq!(validate_receipt(&plan, &ledger, &no_receipt, "per-goal"), MISSING);
    }

    #[test]
    fn 최종_영수증은_검토자_승인이_있어야_한다() {
        let t = tempfile::tempdir().unwrap();
        fixture(t.path(), "ITERATE");
        let plan = normalize_plan(&serde_json::from_str(&fs::read_to_string(t.path().join("ultragoal/goals.json")).unwrap()).unwrap()).unwrap();
        let ledger = read_ledger(&t.path().join("ultragoal/ledger.jsonl")).unwrap();
        assert_eq!(validate_receipt(&plan, &ledger, &plan.goals[0], "final-aggregate"), "active_missing_critic_verdict");
        assert_eq!(verify(t.path()), "active_missing_final_receipt");
    }

    #[test]
    fn 검토_차단과_실패_목표와_미완료_목표를_구분한다() {
        let t = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture(t.path(), "OKAY");
        for (status, expect) in [("review_blocked", "active_review_blocked_recorded"), ("blocked", DIRTY), ("failed", DIRTY), ("pending", MISSING_FINAL), ("active", MISSING_FINAL)] {
            plan["goals"][0]["status"] = json!(status);
            write_plan(t.path(), &plan);
            assert_eq!(verify(t.path()), expect, "{status}");
        }
        plan["goals"][0]["status"] = json!("superseded");
        write_plan(t.path(), &plan);
        assert_eq!(verify(t.path()), MISSING_FINAL, "필수 목표가 없으면 최종 영수증이 없다");
    }

    #[test]
    fn 이야기별_방식은_모든_목표의_개별_영수증을_본다() {
        let t = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture(t.path(), "OKAY");
        plan["gjcGoalMode"] = json!("per-story");
        write_plan(t.path(), &plan);
        // 영수증 종류가 최종 집계라 개별 검증은 종류 불일치로 낡음.
        assert_eq!(verify(t.path()), STALE);
        plan["goals"][0]["status"] = json!("pending");
        write_plan(t.path(), &plan);
        assert_eq!(verify(t.path()), MISSING);
    }

    #[test]
    fn 검증_묶음_메타데이터가_어긋나면_계획을_못_읽는다() {
        let t = tempfile::tempdir().unwrap();
        let (mut plan, _) = fixture(t.path(), "OKAY");
        plan["goals"][0]["validationBatch"] = json!({"schemaVersion": 1, "batchId": "b", "memberIds": ["G001"], "finalGoalId": "G001", "mode": "aggregate-only", "metadataHash": "0"});
        write_plan(t.path(), &plan);
        assert_eq!(verify(t.path()), UNREADABLE);
    }

    #[test]
    fn 해시는_키_순서와_무관하다() {
        assert_eq!(hash(&json!({"b": 1, "a": [{"d": 1, "c": 2}]})), hash(&json!({"a": [{"c": 2, "d": 1}], "b": 1})));
        assert_ne!(hash(&json!({"a": 1})), hash(&json!({"a": 2})));
    }
}
