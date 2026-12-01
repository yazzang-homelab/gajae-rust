//! `gjcn ultragoal checkpoint --status complete`와 `quality-gate validate`
//! (원본 `ultragoal-runtime.ts`의 `checkpointUltragoalGoalForSession`·`checkpointAndContinueUltragoalGoal`·
//! `validateCompletionQualityGate`·`validateUltragoalQualityGateReadOnly`와 지연·묶음 닫기 게이트).
//!
//! 원본과 다른 점: 계승(succession) 울타리·입양 검사와 계획 소유 잠금은 없다.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::qg_evidence::{self as ev, Obj, PASSED, exact_nes, is_one, nes, nes_array, obj, require_empty_blockers, require_non_empty_string, string_array};
use super::qgate::latest_cohort_source_hash;
use super::{NO_PLAN, Paths, Res, Stop, append_ledger, completion, display, event, gid, gstatus, read_ledger, read_plan, read_structured, receipt_line, start_next, str_of, write_plan};
use crate::workflow_state::ug_change_set::{self, ApplicabilityInput, ChangeSet};
use crate::workflow_state::ultragoal::{self, Plan};
use crate::workflow_state::{Store, now_iso};

// ───────────────────────────── 진단 ─────────────────────────────

/// 원본 `UltragoalQualityGateDiagnostic`.
pub(super) struct Diag {
    path: String,
    code: String,
    message: String,
}

/// 원본 `QualityGateDiagnostics`: 서로 무관한 결함을 한 번에 모은다.
#[derive(Default)]
struct Found(Vec<Diag>);

impl Found {
    fn add(&mut self, path: &str, code: &str, message: impl Into<String>) {
        self.0.push(Diag { path: path.into(), code: code.into(), message: message.into() });
    }
    fn check(&mut self, path: &str, code: &str, r: Res<()>) -> bool {
        match r {
            Ok(()) => true,
            Err(e) => {
                self.add(path, code, e);
                false
            }
        }
    }
    fn finish(self) -> Result<(), GateErr> {
        if self.0.is_empty() { Ok(()) } else { Err(GateErr::Diags(self.0)) }
    }
}

/// 검증 실패: 모은 진단(`UltragoalQualityGateError`) 또는 그 밖의 오류.
enum GateErr {
    Diags(Vec<Diag>),
    Plain(String),
}

impl GateErr {
    fn message(&self) -> String {
        match self {
            GateErr::Diags(d) => d.iter().map(|x| x.message.as_str()).collect::<Vec<_>>().join("\n"),
            GateErr::Plain(m) => m.clone(),
        }
    }
}

impl From<String> for GateErr {
    fn from(s: String) -> Self {
        GateErr::Plain(s)
    }
}

// ───────────────────────────── 작은 도우미 ─────────────────────────────

/// JS `String(v ?? "")`.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|x| js_string(Some(x))).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

fn find<'a>(plan: &'a Plan, id: &str) -> Option<&'a Value> {
    plan.goals.iter().find(|g| gid(g) == id)
}

fn batch_of(goal: &Value) -> Option<&Value> {
    goal.get("validationBatch").filter(|b| b.is_object())
}

fn member_ids(meta: &Value) -> Vec<String> {
    string_array(meta.get("memberIds")).unwrap_or_default()
}

fn unsupported(record: &Obj, allowed: &[&str]) -> Vec<String> {
    record.keys().filter(|k| !allowed.contains(&k.as_str())).cloned().collect()
}

/// 원본 `requireAllowedRecordKeys`.
fn require_allowed(record: &Obj, allowed: &[&str], field: &str) -> Res<()> {
    let bad = unsupported(record, allowed);
    if bad.is_empty() { Ok(()) } else { Err(format!("{field} contains unsupported keys: {}", bad.join(", "))) }
}

/// 원본 `requireExactRecordKeys`.
fn require_exact_keys(record: &Obj, expected: &[String], field: &str) -> Res<()> {
    let mut actual: Vec<&String> = record.keys().collect();
    actual.sort();
    let mut want: Vec<&String> = expected.iter().collect();
    want.sort();
    if actual != want {
        return Err(format!("{field} keys must exactly match durable validationBatch memberIds"));
    }
    Ok(())
}

// ───────────────────────────── 변경 집합 행 ─────────────────────────────

type Row = (String, String, Option<String>);

fn strip_dot(p: &str) -> String {
    p.strip_prefix("./").unwrap_or(p).to_string()
}

fn row_json(path: &str, status: &str, old: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("path".into(), json!(path));
    m.insert("status".into(), json!(status));
    if let Some(o) = old {
        m.insert("oldPath".into(), json!(o));
    }
    Value::Object(m)
}

fn computed_rows(cs: Option<&ChangeSet>) -> Vec<Value> {
    cs.map(|c| c.paths.iter().map(|r| row_json(&r.path, r.status, r.old_path.as_deref())).collect()).unwrap_or_default()
}

/// 원본 `canonicalChangeSetRows`.
fn canonical_rows(v: Option<&Value>, field: &str) -> Res<Vec<Row>> {
    let Some(a) = v.and_then(Value::as_array) else { return Err(format!("{field} must be an array")) };
    a.iter()
        .enumerate()
        .map(|(i, row)| {
            let Some(record) = row.as_object() else { return Err(format!("{field}[{i}] must be an object")) };
            require_allowed(record, &["path", "status", "oldPath"], &format!("{field}[{i}]"))?;
            let path = exact_nes(record.get("path")).ok_or_else(|| format!("{field}[{i}].path is required"))?;
            let status = nes(record.get("status")).ok_or_else(|| format!("{field}[{i}].status is required"))?;
            Ok((strip_dot(&path), status, exact_nes(record.get("oldPath")).map(|o| strip_dot(&o))))
        })
        .collect()
}

fn rows_value(rows: &[Row]) -> Value {
    Value::Array(rows.iter().map(|(p, s, o)| row_json(p, s, o.as_deref())).collect())
}

/// 원본 `changeSetHashForPaths`.
fn rows_hash(rows: &[Row]) -> String {
    ultragoal::hash(&rows_value(rows))
}

/// 원본 `requireChangeSetCoverage`.
fn require_coverage(expected: Option<&ChangeSet>, declared: &[Row], field: &str) -> Res<()> {
    let Some(expected) = expected else { return Err(format!("{field} requires an authoritative computed checkpoint change set")) };
    if expected.capture_incomplete {
        return Err(format!("{field} requires a complete authoritative checkpoint change set"));
    }
    let key = |p: &str, s: &str, o: Option<&str>| format!("{}\u{0}{p}\u{0}{s}", o.unwrap_or(""));
    let want: Vec<String> = expected.paths.iter().map(|r| key(&r.path, r.status, r.old_path.as_deref())).collect();
    let have: Vec<String> = declared.iter().map(|(p, s, o)| key(p, s, o.as_deref())).collect();
    for (i, row) in expected.paths.iter().enumerate() {
        if !have.contains(&want[i]) {
            return Err(format!("{field} does not cover computed checkpoint change-set path {}", row.path));
        }
    }
    if have != want {
        return Err(format!("{field} must exactly match the computed checkpoint change set"));
    }
    Ok(())
}

// ───────────────────────────── 영수증 종류·만들기 ─────────────────────────────

/// 원본 `chooseReceiptKind`(완료 상태).
fn choose_receipt_kind(plan: &Plan, ledger: &[Value], goal: &Value) -> &'static str {
    if plan.mode == "per-story" {
        return "per-goal";
    }
    if batch_of(goal).is_some_and(|b| str_of(b, "finalGoalId") != Some(gid(goal))) {
        return "per-goal";
    }
    let required = ultragoal::required(plan);
    let fresh_final = required.iter().any(|g| {
        gid(g) != gid(goal) && g.get("completionVerification").is_some_and(|r| str_of(r, "receiptKind") == Some("final-aggregate") && ultragoal::fresh_base_diag(plan, ledger, g, r, "final-aggregate").is_none())
    });
    if fresh_final {
        return "per-goal";
    }
    let unfinished = required.iter().any(|g| gid(g) != gid(goal) && !matches!(gstatus(g), "complete" | "superseded"));
    if unfinished { "per-goal" } else { "final-aggregate" }
}

struct ReceiptInput<'a> {
    plan: &'a Plan,
    ledger: &'a [Value],
    goal: &'a Value,
    kind: &'static str,
    before: &'a str,
    gate: &'a Value,
    now: &'a str,
    event_id: &'a str,
}

/// 원본 `buildCompletionReceipt`.
fn build_receipt(i: &ReceiptInput) -> Res<Value> {
    let (generation, basis) = ultragoal::plan_generation_basis(i.plan, i.ledger, i.goal, i.kind, Some(&json!(i.before)), Some(i.now), Some(i.event_id))?;
    let mut validation_batch = None;
    if let Some(meta) = batch_of(i.goal) {
        let mut b = Map::new();
        b.insert("schemaVersion".into(), json!(1));
        if str_of(meta, "finalGoalId") != Some(gid(i.goal)) {
            b.insert("role".into(), json!("deferred-member"));
            b.insert("batchId".into(), meta["batchId"].clone());
            b.insert("memberIds".into(), meta["memberIds"].clone());
            b.insert("finalGoalId".into(), meta["finalGoalId"].clone());
            b.insert("metadataHash".into(), meta["metadataHash"].clone());
            b.insert("changeSetHash".into(), json!(js_string(i.gate.pointer("/deferredToBatch/changeSet/changeSetHash").filter(|_| obj(i.gate.pointer("/deferredToBatch/changeSet")).is_some()))));
        } else {
            let close = obj(i.gate.get("validationBatchClose"));
            let union = close.and_then(|c| obj(c.get("unionChangeSet")));
            let (mut receipt_ids, mut event_ids) = (Map::new(), Map::new());
            for row in close.and_then(|c| c.get("memberReceipts")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
                if let Some(id) = nes(row.get("goalId")) {
                    receipt_ids.insert(id.clone(), json!(js_string(row.get("receiptId"))));
                    event_ids.insert(id, json!(js_string(row.get("checkpointLedgerEventId"))));
                }
            }
            let spread = |v: Option<&Value>| Value::Object(obj(v).cloned().unwrap_or_default());
            b.insert("role".into(), json!("batch-close"));
            b.insert("batchId".into(), meta["batchId"].clone());
            b.insert("memberIds".into(), meta["memberIds"].clone());
            b.insert("finalGoalId".into(), meta["finalGoalId"].clone());
            b.insert("memberMetadataHashes".into(), spread(close.and_then(|c| c.get("memberMetadataHashes"))));
            b.insert("memberReceiptIds".into(), Value::Object(receipt_ids));
            b.insert("memberCheckpointLedgerEventIds".into(), Value::Object(event_ids));
            b.insert("memberChangeSetHashes".into(), spread(union.and_then(|u| u.get("memberChangeSetHashes"))));
            b.insert("unionHash".into(), json!(js_string(union.and_then(|u| u.get("unionHash")))));
        }
        validation_batch = Some(Value::Object(b));
    }
    let mut r = Map::new();
    r.insert("schemaVersion".into(), json!(1));
    r.insert("receiptId".into(), json!(uuid::Uuid::new_v4().to_string()));
    r.insert("verifiedAt".into(), json!(i.now));
    r.insert("goalId".into(), json!(gid(i.goal)));
    r.insert("receiptKind".into(), json!(i.kind));
    r.insert("goalStatusBeforeCheckpoint".into(), json!(i.before));
    r.insert("gjcGoalMode".into(), json!(i.plan.mode));
    r.insert("gjcObjective".into(), json!(i.plan.objective));
    r.insert("qualityGateHash".into(), json!(ultragoal::hash(i.gate)));
    r.insert("planGeneration".into(), json!(generation));
    r.insert("basis".into(), basis);
    r.insert("checkpointLedgerEventId".into(), json!(i.event_id));
    if let Some(b) = validation_batch {
        r.insert("validationBatch".into(), b);
    }
    Ok(Value::Object(r))
}

// ───────────────────────────── 게이트 채우기 ─────────────────────────────

/// 원본 `hydrateDeferredGateDefaults`.
fn hydrate_deferred(gate: Obj, goal: &Value, cs: Option<&ChangeSet>) -> Obj {
    let Some(deferred) = obj(gate.get("deferredToBatch")) else { return gate };
    let meta = batch_of(goal);
    if meta.is_some_and(|m| str_of(m, "finalGoalId") == Some(gid(goal))) {
        return gate;
    }
    let mut h = deferred.clone();
    h.entry("kind").or_insert_with(|| json!("validation-batch-deferred"));
    if let Some(m) = meta {
        for key in ["schemaVersion", "batchId", "memberIds", "finalGoalId", "metadataHash"] {
            h.entry(key).or_insert_with(|| m[key].clone());
        }
    }
    h.entry("deferredLanes").or_insert_with(|| json!(["architectReview", "executorQa"]));
    let computed = computed_rows(cs);
    if h.get("changeSet").is_some_and(|c| !c.is_object()) {
        let mut out = gate;
        out.insert("deferredToBatch".into(), Value::Object(h));
        return out;
    }
    let mut record = obj(h.get("changeSet")).cloned().unwrap_or_default();
    record.entry("memberGoalId").or_insert_with(|| json!(gid(goal)));
    record.entry("cumulativeFromBase").or_insert(json!(true));
    match record.get("paths") {
        None => {
            record.insert("paths".into(), Value::Array(computed));
        }
        Some(Value::Array(rows)) => {
            let rows: Vec<Value> = rows
                .iter()
                .map(|row| {
                    let rec = match row {
                        Value::String(s) => Some(json!({ "path": s }).as_object().cloned().unwrap_or_default()),
                        Value::Object(o) => Some(o.clone()),
                        _ => None,
                    };
                    let Some(mut rec) = rec else { return row.clone() };
                    let Some(path) = exact_nes(rec.get("path")) else { return Value::Object(rec) };
                    if nes(rec.get("status")).is_some() {
                        return Value::Object(rec);
                    }
                    let hit = computed.iter().find(|c| str_of(c, "path") == Some(strip_dot(&path).as_str()));
                    rec.insert("status".into(), hit.and_then(|c| c.get("status")).cloned().unwrap_or(json!("unknown")));
                    if let Some(old) = hit.and_then(|c| c.get("oldPath"))
                        && rec.get("oldPath").is_none()
                    {
                        rec.insert("oldPath".into(), old.clone());
                    }
                    Value::Object(rec)
                })
                .collect();
            record.insert("paths".into(), Value::Array(rows));
        }
        Some(_) => {}
    }
    if record.get("changeSetHash").is_none()
        && let Ok(rows) = canonical_rows(record.get("paths"), "deferredToBatch.changeSet.paths")
    {
        record.insert("changeSetHash".into(), json!(rows_hash(&rows)));
    }
    h.insert("changeSet".into(), Value::Object(record));
    let mut out = gate;
    out.insert("deferredToBatch".into(), Value::Object(h));
    out
}

struct Ctx<'a> {
    plan: &'a Plan,
    ledger: &'a [Value],
    goal: &'a Value,
    cs: Option<&'a ChangeSet>,
}

fn member_receipt_row(id: &str, receipt: &Value) -> Value {
    json!({
        "goalId": id,
        "receiptId": receipt.get("receiptId"),
        "checkpointLedgerEventId": receipt.get("checkpointLedgerEventId"),
        "qualityGateHash": receipt.get("qualityGateHash"),
        "changeSetHash": receipt.pointer("/validationBatch/changeSetHash"),
        "role": "deferred-member",
    })
}

fn union_hash(member_hashes: &Value, rows: &[Row]) -> String {
    ultragoal::hash(&json!({"memberChangeSetHashes": member_hashes, "paths": rows_value(rows)}))
}

/// 원본 `hydrateBatchCloseDefaults`.
fn hydrate_batch_close(gate: Obj, c: &Ctx) -> Obj {
    let Some(meta) = batch_of(c.goal).filter(|m| str_of(m, "finalGoalId") == Some(gid(c.goal))) else { return gate };
    let Some(requested) = obj(gate.get("validationBatchClose")) else { return gate };
    if requested.get("kind").and_then(Value::as_str) == Some("review-blocker-replacement-close") {
        return gate;
    }
    let mut close = requested.clone();
    close.entry("schemaVersion").or_insert(json!(1));
    close.entry("kind").or_insert(json!("validation-batch-close"));
    for key in ["batchId", "finalGoalId", "memberIds"] {
        close.entry(key).or_insert_with(|| meta[key].clone());
    }
    let (mut meta_hashes, mut cs_hashes, mut receipts) = (Map::new(), Map::new(), Vec::new());
    for id in member_ids(meta) {
        let member = find(c.plan, &id);
        if let Some(h) = member.and_then(batch_of).and_then(|b| b.get("metadataHash")) {
            meta_hashes.insert(id.clone(), h.clone());
        }
        let Some(member) = member.filter(|_| id != gid(c.goal)) else { continue };
        if let Ok(receipt) = ultragoal::require_deferred_member_fresh(c.plan, c.ledger, member, "validationBatchClose hydration") {
            cs_hashes.insert(id.clone(), receipt.pointer("/validationBatch/changeSetHash").cloned().unwrap_or(Value::Null));
            receipts.push(member_receipt_row(&id, receipt));
        }
    }
    close.entry("memberMetadataHashes").or_insert(Value::Object(meta_hashes));
    close.entry("memberReceipts").or_insert(Value::Array(receipts));
    let requested_union = obj(close.get("unionChangeSet")).cloned();
    if close.get("unionChangeSet").is_some() && requested_union.is_none() {
        let mut out = gate;
        out.insert("validationBatchClose".into(), Value::Object(close));
        return out;
    }
    let mut union = requested_union.unwrap_or_default();
    union.entry("source").or_insert(json!("validation-batch"));
    union.entry("paths").or_insert_with(|| Value::Array(computed_rows(c.cs)));
    if let Ok(rows) = canonical_rows(union.get("paths"), "validationBatchClose.unionChangeSet.paths") {
        let supplied = obj(union.get("memberChangeSetHashes")).cloned();
        let mut derived = cs_hashes;
        derived.insert(str_of(meta, "finalGoalId").unwrap_or("").to_string(), json!(rows_hash(&rows)));
        let derived = Value::Object(derived);
        union.entry("memberChangeSetHashes").or_insert_with(|| derived.clone());
        if union.get("unionHash").is_none() {
            let basis = supplied.map_or(derived, Value::Object);
            union.insert("unionHash".into(), json!(union_hash(&basis, &rows)));
        }
    }
    close.insert("unionChangeSet".into(), Value::Object(union));
    let mut out = gate;
    out.insert("validationBatchClose".into(), Value::Object(close));
    out
}

/// 원본 `hydrateReviewedBatchReplacementClose`.
fn hydrate_replacement_close(gate: Obj, c: &Ctx, meta: &Value) -> Res<Obj> {
    let Some(requested) = obj(gate.get("validationBatchClose")) else { return Ok(gate) };
    if requested.get("kind").and_then(Value::as_str) != Some("review-blocker-replacement-close") {
        return Ok(gate);
    }
    if !unsupported(requested, &["schemaVersion", "kind", "replacementGoalId", "coverageEvidence"]).is_empty() {
        return Err("review-blocker replacement close contains unsupported fields".into());
    }
    let replacement_id = nes(requested.get("replacementGoalId"));
    let coverage = nes(requested.get("coverageEvidence"));
    let (Some(replacement_id), Some(coverage), true) = (replacement_id, coverage, is_one(requested.get("schemaVersion"))) else {
        return Err("review-blocker replacement close is malformed".into());
    };
    let goal_id = gid(c.goal);
    if gstatus(c.goal) != "active" || str_of(meta, "finalGoalId") != Some(goal_id) {
        return Err("review-blocker replacement close requires the active durable validation-batch final goal".into());
    }
    let Some(cs) = c.cs else { return Err("review-blocker replacement close requires a current cumulative change set".into()) };
    let reps: Vec<&Value> = c.plan.goals.iter().filter(|g| g.pointer("/steering/kind").and_then(Value::as_str) == Some("review_blocker") && g.pointer("/steering/blockedGoalId").and_then(Value::as_str) == Some(goal_id)).collect();
    let [rep] = reps.as_slice() else { return Err("review-blocker replacement close requires exactly the declared replacement".into()) };
    if gid(rep) != replacement_id {
        return Err("review-blocker replacement close requires exactly the declared replacement".into());
    }
    let receipt = rep.get("completionVerification").filter(|r| gstatus(rep) == "complete" && str_of(r, "receiptKind") == Some("per-goal")).ok_or("review-blocker replacement close requires a completed per-goal replacement receipt")?;
    if let Some((_, m)) = ultragoal::fresh_base_diag(c.plan, c.ledger, rep, receipt, "per-goal") {
        return Err(format!("review-blocker replacement close {m}"));
    }
    let pos = |f: &dyn Fn(usize, &Value) -> bool| c.ledger.iter().enumerate().position(|(i, e)| f(i, e));
    let checkpoint_at = pos(&|_, e| e.get("eventId") == receipt.get("checkpointLedgerEventId"));
    let recorded_at = pos(&|_, e| str_of(e, "event") == Some("review_blockers_recorded") && str_of(e, "goalId") == Some(goal_id) && str_of(e, "blockerGoalId") == Some(gid(rep)));
    let cp = checkpoint_at.map_or(-1, |i| i as i64);
    let reactivated = pos(&|i, e| i as i64 > cp && str_of(e, "event") == Some("goal_checkpointed") && str_of(e, "goalId") == Some(goal_id) && str_of(e, "status") == Some("active"));
    if recorded_at.is_none_or(|r| r as i64 >= cp) || reactivated.is_none() {
        return Err("review-blocker replacement close lacks durable supersession and reopening evidence".into());
    }
    let historical: Vec<&str> = c.plan.goals.iter().filter(|g| gid(g) != goal_id && gstatus(g) != "superseded").map(gid).collect();
    let covered = c.plan.goals.iter().any(|g| {
        let Some(r) = g.get("completionVerification").filter(|r| gstatus(g) == "complete" && str_of(r, "receiptKind") == Some("final-aggregate")) else { return false };
        let Some(event) = ultragoal::find_receipt_event(c.ledger, r) else { return false };
        let ids = r.pointer("/basis/relevantGoalIdsBeforeCheckpoint").and_then(Value::as_array);
        event.get("completionVerification").is_some_and(|er| ultragoal::hash(er) == ultragoal::hash(r))
            && event.get("qualityGateJson").map(ultragoal::hash).as_deref() == str_of(r, "qualityGateHash")
            && g.get("updatedAt") == r.get("verifiedAt")
            && ids.is_some_and(|ids| ids.len() == historical.len() && ids.iter().zip(&historical).all(|(a, b)| a.as_str() == Some(b)))
    });
    if !covered {
        return Err("review-blocker replacement close requires a fresh final-aggregate receipt covering required goals".into());
    }
    let (mut meta_hashes, mut cs_hashes, mut receipts) = (Map::new(), Map::new(), Vec::new());
    for id in member_ids(meta) {
        let member = find(c.plan, &id).filter(|m| batch_of(m).is_some()).ok_or_else(|| format!("review-blocker replacement close references missing batch member {id}"))?;
        meta_hashes.insert(id.clone(), member["validationBatch"]["metadataHash"].clone());
        if id == goal_id {
            continue;
        }
        let r = ultragoal::require_deferred_member_fresh(c.plan, c.ledger, member, "review-blocker replacement close")?;
        cs_hashes.insert(id.clone(), r.pointer("/validationBatch/changeSetHash").cloned().unwrap_or(Value::Null));
        receipts.push(member_receipt_row(&id, r));
    }
    let rows: Vec<Row> = cs.paths.iter().map(|r| (r.path.clone(), r.status.to_string(), r.old_path.clone())).collect();
    cs_hashes.insert(goal_id.to_string(), json!(rows_hash(&rows)));
    let member_hashes = Value::Object(cs_hashes);
    let hash = union_hash(&member_hashes, &rows);
    let mut out = gate;
    out.insert(
        "validationBatchClose".into(),
        json!({
            "schemaVersion": 1,
            "kind": "validation-batch-close",
            "batchId": meta["batchId"],
            "finalGoalId": meta["finalGoalId"],
            "memberIds": meta["memberIds"],
            "memberMetadataHashes": meta_hashes,
            "memberReceipts": receipts,
            "unionChangeSet": {"source": "validation-batch", "memberChangeSetHashes": member_hashes, "paths": rows_value(&rows), "unionHash": hash},
            "coverageEvidence": coverage,
        }),
    );
    Ok(out)
}

// ───────────────────────────── 지연 게이트 ─────────────────────────────

/// 원본 `requireValidationBatchTuple`.
fn require_batch_tuple(meta: &Value, record: &Obj, field: &str) -> Res<()> {
    if !is_one(record.get("schemaVersion")) {
        return Err(format!("{field}.schemaVersion must be 1"));
    }
    for key in ["batchId", "finalGoalId", "metadataHash"] {
        if record.get(key) != meta.get(key) {
            return Err(format!("{field}.{key} must match durable validationBatch"));
        }
    }
    if string_array(record.get("memberIds")) != Some(member_ids(meta)) {
        return Err(format!("{field}.memberIds must match durable validationBatch order"));
    }
    Ok(())
}

const DECLARABLE_DEFERRED_LANES: [&str; 3] = ["targetedVerification", "aiSlopCleaner", "iteration"];

/// 원본 `validateDeferredLaneDeclaration`.
fn deferred_lane_declaration(deferred: &Obj, field: &str) -> Res<()> {
    let Some(declared) = string_array(deferred.get("ranLanes")).map(|a| a.into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>()) else { return Ok(()) };
    let mut set: Vec<&String> = Vec::new();
    for lane in &declared {
        if !set.contains(&lane) {
            set.push(lane);
        }
    }
    if set.len() != declared.len() {
        return Err(format!("{field}.ranLanes must not repeat a lane"));
    }
    for lane in &set {
        if lane.as_str() == "architectReview" || lane.as_str() == "executorQa" {
            return Err(format!("{field}.ranLanes cannot declare {lane}: a deferred gate structurally cannot carry review-lane evidence, so it is deferred to the boundary"));
        }
        if !DECLARABLE_DEFERRED_LANES.contains(&lane.as_str()) {
            return Err(format!("{field}.ranLanes contains unknown lane {lane}"));
        }
        if !obj(deferred.get(lane.as_str())).is_some_and(|r| nes(r.get("evidence")).is_some()) {
            return Err(format!("{field}.ranLanes declares {lane} but {field}.{lane}.evidence is missing"));
        }
    }
    if !set.iter().any(|l| l.as_str() == "targetedVerification") {
        return Err(format!("{field}.ranLanes must declare targetedVerification"));
    }
    for lane in DECLARABLE_DEFERRED_LANES {
        if !set.iter().any(|l| l.as_str() == lane) && obj(deferred.get(lane)).is_some() {
            return Err(format!("{field}.{lane} is present but {lane} is not declared in {field}.ranLanes"));
        }
    }
    Ok(())
}

/// 원본 `validateDeferredCompletionQualityGate`.
fn validate_deferred(gate: &Obj, goal: &Value, meta: Option<&Value>, cs: Option<&ChangeSet>) -> Res<()> {
    let bad = unsupported(gate, &["deferredToBatch"]);
    if !bad.is_empty() {
        return Err(format!("deferred qualityGate contains unsupported keys: {}", bad.join(", ")));
    }
    let deferred = obj(gate.get("deferredToBatch")).ok_or("deferred qualityGate requires deferredToBatch object")?;
    require_allowed(deferred, &["schemaVersion", "kind", "batchId", "memberIds", "finalGoalId", "metadataHash", "deferredLanes", "ranLanes", "targetedVerification", "aiSlopCleaner", "iteration", "changeSet"], "deferredToBatch")?;
    if deferred.get("kind").and_then(Value::as_str) != Some("validation-batch-deferred") {
        return Err("deferredToBatch.kind must be validation-batch-deferred".into());
    }
    if let Some(m) = meta {
        require_batch_tuple(m, deferred, "deferredToBatch")?;
        if str_of(m, "finalGoalId") == Some(gid(goal)) {
            return Err("final validation batch goal cannot use deferredToBatch quality gate".into());
        }
    }
    let lanes = string_array(deferred.get("deferredLanes")).map(|a| {
        let mut a: Vec<String> = a.into_iter().filter(|l| !l.is_empty()).collect();
        a.sort();
        a.join(",")
    });
    if lanes.as_deref() != Some("architectReview,executorQa") {
        return Err("deferredToBatch.deferredLanes must be architectReview and executorQa (or omitted; the runtime fills it)".into());
    }
    let targeted = obj(deferred.get("targetedVerification"));
    if !targeted.is_some_and(|t| t.get("status").and_then(Value::as_str) == Some(PASSED) && nes_array(t.get("commands")).is_some()) {
        return Err("deferredToBatch.targetedVerification must pass with non-empty commands".into());
    }
    require_non_empty_string(targeted.and_then(|t| t.get("evidence")), "deferredToBatch.targetedVerification.evidence")?;
    if let Some(cleaner) = obj(deferred.get("aiSlopCleaner")) {
        if cleaner.get("status").and_then(Value::as_str) != Some(PASSED) {
            return Err("deferredToBatch.aiSlopCleaner must pass when present".into());
        }
        require_non_empty_string(cleaner.get("evidence"), "deferredToBatch.aiSlopCleaner.evidence")?;
    }
    if let Some(it) = obj(deferred.get("iteration")) {
        if it.get("status").and_then(Value::as_str) != Some(PASSED) {
            return Err("deferredToBatch.iteration must pass when present".into());
        }
        if nes_array(it.get("rerunCommands")).is_none() {
            return Err("deferredToBatch.iteration.rerunCommands must be non-empty".into());
        }
        require_non_empty_string(it.get("evidence"), "deferredToBatch.iteration.evidence")?;
        require_empty_blockers(it.get("blockers"), "deferredToBatch.iteration.blockers")?;
    }
    deferred_lane_declaration(deferred, "deferredToBatch")?;
    let declared = obj(deferred.get("changeSet")).ok_or("deferredToBatch.changeSet is required")?;
    require_allowed(declared, &["memberGoalId", "cumulativeFromBase", "paths", "changeSetHash"], "deferredToBatch.changeSet")?;
    if declared.get("memberGoalId").and_then(Value::as_str) != Some(gid(goal)) {
        return Err(format!("deferredToBatch.changeSet.memberGoalId must label the checkpointed goal {} (or be omitted; the runtime fills it)", gid(goal)));
    }
    if declared.get("cumulativeFromBase") != Some(&Value::Bool(true)) {
        return Err("deferredToBatch.changeSet.cumulativeFromBase must be true (or omitted; the runtime fills it)".into());
    }
    let rows = canonical_rows(declared.get("paths"), "deferredToBatch.changeSet.paths")?;
    require_coverage(cs, &rows, "deferredToBatch.changeSet.paths")?;
    if declared.get("changeSetHash").and_then(Value::as_str) != Some(rows_hash(&rows).as_str()) {
        return Err("deferredToBatch.changeSet.changeSetHash does not match declared paths; omit changeSetHash and the runtime computes it".into());
    }
    Ok(())
}

// ───────────────────────────── 묶음 닫기 ─────────────────────────────

/// 원본 `validateBatchCloseQualityGate`.
fn validate_batch_close(gate: &Obj, plan: &Plan, meta: &Value, ledger: &[Value], cs: Option<&ChangeSet>) -> Res<()> {
    let close = obj(gate.get("validationBatchClose")).ok_or("validationBatchClose is required")?;
    require_allowed(close, &["schemaVersion", "kind", "batchId", "finalGoalId", "memberIds", "memberMetadataHashes", "memberReceipts", "unionChangeSet", "coverageEvidence"], "validationBatchClose")?;
    if !is_one(close.get("schemaVersion")) || close.get("kind").and_then(Value::as_str) != Some("validation-batch-close") {
        return Err("validationBatchClose.kind must be validation-batch-close".into());
    }
    if close.get("batchId") != meta.get("batchId") || close.get("finalGoalId") != meta.get("finalGoalId") {
        return Err("validationBatchClose tuple must match durable validationBatch".into());
    }
    let members = member_ids(meta);
    if string_array(close.get("memberIds")).as_ref() != Some(&members) {
        return Err("validationBatchClose.memberIds must match durable validationBatch order".into());
    }
    let meta_hashes = obj(close.get("memberMetadataHashes"));
    let cs_hashes = obj(close.get("unionChangeSet")).and_then(|u| obj(u.get("memberChangeSetHashes")));
    let (Some(meta_hashes), Some(cs_hashes)) = (meta_hashes, cs_hashes) else {
        return Err("validationBatchClose member metadata and change-set hashes are required".into());
    };
    let final_id = str_of(meta, "finalGoalId").unwrap_or("");
    let receipt_rows: Vec<Value> = close.get("memberReceipts").and_then(Value::as_array).cloned().unwrap_or_default();
    let non_final: Vec<&String> = members.iter().filter(|m| m.as_str() != final_id).collect();
    for id in &members {
        let member = find(plan, id).filter(|m| batch_of(m).is_some()).ok_or_else(|| format!("validationBatchClose references missing batch member {id}"))?;
        if member.pointer("/validationBatch/metadataHash") != meta_hashes.get(id.as_str()) {
            return Err(format!("validationBatchClose.memberMetadataHashes.{id} does not match durable metadata"));
        }
        if id != final_id && gstatus(member) != "complete" {
            return Err(format!("validationBatchClose cannot close before {id} is complete"));
        }
    }
    require_exact_keys(meta_hashes, &members, "validationBatchClose.memberMetadataHashes")?;
    require_exact_keys(cs_hashes, &members, "validationBatchClose.unionChangeSet.memberChangeSetHashes")?;
    if receipt_rows.len() != non_final.len() {
        return Err("validationBatchClose.memberReceipts must list every non-final member exactly once".into());
    }
    let mut seen: Vec<String> = Vec::new();
    for row in &receipt_rows {
        let record = row.as_object().ok_or("validationBatchClose.memberReceipts rows must be objects")?;
        let id = nes(record.get("goalId")).filter(|id| non_final.contains(&id)).ok_or("validationBatchClose.memberReceipts contains invalid member goalId")?;
        require_allowed(record, &["goalId", "receiptId", "checkpointLedgerEventId", "qualityGateHash", "changeSetHash", "role"], &format!("validationBatchClose.memberReceipts.{id}"))?;
        if seen.contains(&id) {
            return Err(format!("validationBatchClose.memberReceipts contains duplicate member {id}"));
        }
        seen.push(id.clone());
        let member = find(plan, &id).ok_or_else(|| format!("validationBatchClose references missing batch member {id}"))?;
        let receipt = ultragoal::require_deferred_member_fresh(plan, ledger, member, "validationBatchClose.memberReceipts")?;
        let cs_hash = receipt.pointer("/validationBatch/changeSetHash");
        if record.get("role").and_then(Value::as_str) != Some("deferred-member")
            || record.get("receiptId") != receipt.get("receiptId")
            || record.get("qualityGateHash") != receipt.get("qualityGateHash")
            || record.get("changeSetHash") != cs_hash
            || record.get("checkpointLedgerEventId") != receipt.get("checkpointLedgerEventId")
        {
            return Err(format!("validationBatchClose.memberReceipts.{id} does not match deferred receipt"));
        }
        if cs_hashes.get(&id) != cs_hash {
            return Err(format!("validationBatchClose.unionChangeSet.memberChangeSetHashes.{id} does not match deferred receipt"));
        }
    }
    if seen.len() != non_final.len() {
        return Err("validationBatchClose.memberReceipts is missing a non-final member".into());
    }
    let union = obj(close.get("unionChangeSet")).filter(|u| u.get("source").and_then(Value::as_str) == Some("validation-batch")).ok_or("validationBatchClose.unionChangeSet.source must be validation-batch")?;
    require_allowed(union, &["source", "memberChangeSetHashes", "paths", "unionHash"], "validationBatchClose.unionChangeSet")?;
    let rows = canonical_rows(union.get("paths"), "validationBatchClose.unionChangeSet.paths")?;
    require_coverage(cs, &rows, "validationBatchClose.unionChangeSet.paths")?;
    if cs_hashes.get(final_id).and_then(Value::as_str) != Some(rows_hash(&rows).as_str()) {
        return Err("validationBatchClose.unionChangeSet.memberChangeSetHashes final member hash does not match current change set".into());
    }
    if union.get("unionHash").and_then(Value::as_str) != Some(union_hash(&Value::Object(cs_hashes.clone()), &rows).as_str()) {
        return Err("validationBatchClose.unionChangeSet.unionHash does not match declared union".into());
    }
    require_non_empty_string(close.get("coverageEvidence"), "validationBatchClose.coverageEvidence")
}

// ───────────────────────────── 레인 선택·검토 동아리 ─────────────────────────────

/// 선언된 레인 선택 `(riskClass, reasons, omittedLanes)`.
type LaneSelection = (String, Vec<String>, Vec<String>);

/// 원본 `readDeclaredValidationLaneSelection`.
fn read_lane_selection(gate: &Obj) -> Res<Option<LaneSelection>> {
    let Some(d) = obj(gate.get("validationLaneSelection")) else { return Ok(None) };
    let (Some(risk), Some(reasons), Some(omitted)) = (nes(d.get("riskClass")), string_array(d.get("reasons")), string_array(d.get("omittedLanes"))) else {
        return Err("validationLaneSelection must carry riskClass, reasons, and omittedLanes string arrays mirroring the runtime selection".into());
    };
    if risk != "low" && risk != "high" {
        return Err("validationLaneSelection.riskClass must be \"low\" or \"high\"".into());
    }
    if omitted.iter().any(|l| !["cleaner", "architect", "qa", "terminal-critic"].contains(&l.as_str())) {
        return Err("validationLaneSelection.omittedLanes contains an unsupported lane".into());
    }
    Ok(Some((risk, reasons, omitted)))
}

/// 원본 `validateDeclaredValidationLaneSelection`: 낮은 위험으로 줄여도 되면 참.
fn check_lane_selection(declared: &LaneSelection, a: &ug_change_set::Applicability, found: &mut Found) -> bool {
    let (risk, reasons, omitted) = declared;
    if risk != a.risk_class() {
        found.add("validationLaneSelection", "selection_mismatch", "declared validationLaneSelection riskClass does not match the runtime-computed risk class");
        return false;
    }
    if *reasons != a.selection {
        found.add("validationLaneSelection.reasons", "reasons_mismatch", "declared validationLaneSelection reasons must exactly mirror the runtime-computed selection basis");
        return false;
    }
    if omitted.iter().any(|l| l == "qa") {
        found.add("validationLaneSelection", "qa_lane_mandatory", "validationLaneSelection can never omit the qa lane; verification is mandatory at every boundary");
        return false;
    }
    let expected = a.omitted_lanes();
    let mut set: Vec<&String> = omitted.iter().collect();
    set.sort();
    set.dedup();
    if set.len() != expected.len() || expected.iter().any(|l| !omitted.iter().any(|o| o == l)) {
        found.add("validationLaneSelection", "omitted_lanes_mismatch", "declared validationLaneSelection omittedLanes must exactly mirror the runtime-computed inapplicable lanes");
        return false;
    }
    a.risk_class() == "low"
}

const COHORT_LANES: [&str; 3] = ["cleaner", "architect", "qa"];

/// 원본 `validateReviewCohort`.
fn validate_review_cohort(gate: &Obj, iteration: &Obj, low_risk_reduced: bool) -> Res<()> {
    let cohort = obj(iteration.get("reviewCohort")).ok_or("qualityGate iteration.reviewCohort is required at the review boundary")?;
    let generation = cohort.get("reviewGeneration").and_then(Value::as_f64).filter(|g| g.fract() == 0.0 && *g >= 1.0).ok_or("iteration.reviewCohort.reviewGeneration must be an integer >= 1")?;
    let source = nes(cohort.get("sourceHash")).ok_or("iteration.reviewCohort.sourceHash is required")?;
    if cohort.get("joined") != Some(&Value::Bool(true)) {
        return Err("iteration.reviewCohort.joined must be true: all lane findings must join before checkpoint".into());
    }
    let lanes = obj(cohort.get("lanes")).ok_or("iteration.reviewCohort.lanes is required")?;
    let bad = unsupported(lanes, &COHORT_LANES);
    if !bad.is_empty() {
        return Err(format!("iteration.reviewCohort.lanes contains unsupported lanes: {}", bad.join(", ")));
    }
    let required: &[&str] = if low_risk_reduced { &["qa"] } else { &COHORT_LANES };
    for lane in required {
        if lanes.get(*lane).is_some_and(Value::is_array) {
            return Err(format!("iteration.reviewCohort.lanes.{lane} must be one lane per generation, not a list"));
        }
        let record = obj(lanes.get(*lane)).ok_or_else(|| format!("iteration.reviewCohort.lanes.{lane} is required"))?;
        let hash = nes(record.get("sourceHash")).ok_or_else(|| format!("iteration.reviewCohort.lanes.{lane}.sourceHash is required"))?;
        if hash != source {
            return Err(format!("iteration.reviewCohort.lanes.{lane}.sourceHash does not match the frozen cohort sourceHash: every lane must inspect the same immutable source"));
        }
        if !matches!(record.get("status").and_then(Value::as_str), Some("CLEAR" | "passed")) {
            return Err(format!("iteration.reviewCohort.lanes.{lane}.status must be CLEAR or passed"));
        }
        require_non_empty_string(record.get("evidence"), &format!("iteration.reviewCohort.lanes.{lane}.evidence"))?;
        require_empty_blockers(record.get("blockers"), &format!("iteration.reviewCohort.lanes.{lane}.blockers"))?;
    }
    let delta_only = cohort.get("deltaOnly") == Some(&Value::Bool(true));
    if generation > 1.0 {
        if !delta_only {
            return Err("iteration.reviewCohort.deltaOnly must be true for reviewGeneration > 1".into());
        }
        require_non_empty_string(cohort.get("priorGenerationSourceHash"), "iteration.reviewCohort.priorGenerationSourceHash")?;
        if nes(cohort.get("priorGenerationSourceHash")).as_deref() == Some(source.as_str()) {
            return Err("iteration.reviewCohort.priorGenerationSourceHash must differ from sourceHash: a new generation requires a new frozen source".into());
        }
        if string_array(cohort.get("deltaPaths")).is_none_or(|a| a.iter().all(String::is_empty)) {
            return Err("iteration.reviewCohort.deltaPaths must be non-empty for reviewGeneration > 1".into());
        }
        if let Some(x) = obj(cohort.get("scopeExpansion")) {
            for key in ["severity", "novelty", "justification"] {
                require_non_empty_string(x.get(key), &format!("iteration.reviewCohort.scopeExpansion.{key}"))?;
            }
        }
    } else if delta_only {
        return Err("iteration.reviewCohort.deltaOnly cannot be true for the first reviewGeneration".into());
    }
    if let Some(critic) = obj(gate.get("criticReview"))
        && nes(critic.get("sourceHash")).is_some_and(|h| h != source)
    {
        return Err("criticReview.sourceHash must match the final joined cohort sourceHash: the terminal critic runs once on the terminal generation".into());
    }
    Ok(())
}

// ───────────────────────────── 완료 게이트 ─────────────────────────────

fn computer_suite_required(cs: Option<&ChangeSet>) -> bool {
    cs.is_some_and(|c| c.capture_incomplete || c.paths.iter().any(ug_change_set::is_computer_surface))
}

fn str_is(o: &Obj, key: &str, want: &str) -> bool {
    o.get(key).and_then(Value::as_str) == Some(want)
}

/// 원본 `validateCompletionQualityGate`.
fn validate_completion(cwd: &Path, gate: &Obj, cs: Option<&ChangeSet>, plan: Option<&Plan>, goal: Option<&Value>, ledger: Option<&[Value]>) -> Result<(), GateErr> {
    let batch = goal.and_then(batch_of);
    let receipt_kind = match (plan, goal, ledger) {
        (Some(p), Some(g), Some(l)) => Some(choose_receipt_kind(p, l, g)),
        _ => None,
    };
    let final_aggregate = receipt_kind == Some("final-aggregate");
    let mut found = Found::default();
    let batch_final = match (batch, goal) {
        (Some(b), Some(g)) if str_of(b, "finalGoalId") != Some(gid(g)) => {
            found.check("deferredToBatch", "deferred_gate_invalid", validate_deferred(gate, g, Some(b), cs));
            return found.finish();
        }
        (Some(_), Some(_)) => true,
        _ => false,
    };
    if let Some(g) = goal
        && batch.is_none()
        && receipt_kind == Some("per-goal")
        && obj(gate.get("deferredToBatch")).is_some()
    {
        found.check("deferredToBatch", "deferred_gate_invalid", validate_deferred(gate, g, None, cs));
        return found.finish();
    }
    let allowed: &[&str] = if batch.is_some() { &["architectReview", "executorQa", "iteration", "validationBatchClose", "criticReview", "validationLaneSelection"] } else { &["architectReview", "executorQa", "iteration", "criticReview", "validationLaneSelection"] };
    if batch_final {
        let bad = unsupported(gate, allowed);
        if !bad.is_empty() {
            found.add("qualityGate", "unsupported_keys", format!("qualityGate contains unsupported keys: {}", bad.join(", ")));
        }
        if obj(gate.get("validationBatchClose")).is_none() {
            found.add("validationBatchClose", "missing_validation_batch_close", "final validation batch goal requires validationBatchClose");
        }
    }
    if obj(gate.get("codeReview")).is_some() {
        found.add("codeReview", "legacy_code_review_gate", "checkpoint --status complete requires architect review approval through architectReview, executorQa, and iteration quality-gate evidence; legacy codeReview-only gates are not sufficient");
    }
    let bad = unsupported(gate, allowed);
    if !bad.is_empty() {
        found.add("qualityGate", "unsupported_keys", format!("qualityGate contains unsupported keys: {}", bad.join(", ")));
    }
    let gate_hash = obj(gate.get("iteration")).and_then(|i| obj(i.get("reviewCohort"))).and_then(|c| nes(c.get("sourceHash")));
    let authoritative = cs.and_then(ChangeSet::source_hash);
    if let (Some(g), Some(a)) = (&gate_hash, &authoritative)
        && g != a
    {
        found.add("iteration.reviewCohort.sourceHash", "source_hash_mismatch", "iteration.reviewCohort.sourceHash must equal the runtime-computed digest of the authoritative current source basis");
    }
    let open_blockers = plan.is_some_and(|p| p.goals.iter().any(|g| gstatus(g) == "review_blocked"));
    let applicability = ug_change_set::applicability(&ApplicabilityInput {
        change_set: cs,
        required_goals: plan.map(|p| ultragoal::required(p).len()),
        has_open_review_blockers: open_blockers,
        latest_cohort_source_hash: ledger.and_then(latest_cohort_source_hash),
        current_source_hash: gate_hash,
        authoritative_source_hash: authoritative,
    });
    let mut selection = None;
    match read_lane_selection(gate) {
        Ok(s) => selection = s,
        Err(e) => found.add("validationLaneSelection", "selection_invalid", e),
    }
    let low_risk_reduced = selection.as_ref().is_some_and(|s| check_lane_selection(s, &applicability, &mut found));
    let architect = obj(gate.get("architectReview"));
    let qa = obj(gate.get("executorQa"));
    let iteration = obj(gate.get("iteration"));
    let architect_required = !low_risk_reduced || applicability.high_risk;
    let (Some(qa), Some(iteration)) = (qa, iteration) else {
        found.add("qualityGate", "missing_required_sections", if architect_required { "qualityGate requires architectReview, executorQa, and iteration objects" } else { "qualityGate requires executorQa and iteration objects" });
        return found.finish();
    };
    if architect_required && architect.is_none() {
        found.add("qualityGate", "missing_required_sections", "qualityGate requires architectReview, executorQa, and iteration objects");
        return found.finish();
    }
    if final_aggregate {
        if let Some(l) = ledger
            && ultragoal::critic_ceiling_reached(l)
            && !ultragoal::critic_overridden(l)
        {
            found.add("criticReview", "terminal_critic_ceiling", "checkpoint --status complete blocked: terminal-critic ceiling reached; requires human/leader gjc ultragoal record-critic-gate-override before completion");
        }
        let critic = obj(gate.get("criticReview"));
        let proportional = low_risk_reduced && applicability.basis_unchanged && !open_blockers;
        if !critic.is_some_and(|c| str_is(c, "verdict", "OKAY")) && !proportional {
            found.add("criticReview.verdict", "critic_verdict_not_okay", "checkpoint --status complete (final aggregate) requires criticReview with verdict OKAY, non-empty evidence, and empty blockers");
        }
        if let Some(c) = critic {
            found.check("criticReview.evidence", "missing_evidence", require_non_empty_string(c.get("evidence"), "criticReview.evidence"));
            found.check("criticReview.blockers", "non_empty_blockers", require_empty_blockers(c.get("blockers"), "criticReview.blockers"));
        }
    }
    if let Some(a) = architect {
        if !(str_is(a, "architectureStatus", "CLEAR") && str_is(a, "productStatus", "CLEAR") && str_is(a, "codeStatus", "CLEAR") && str_is(a, "recommendation", "APPROVE")) {
            found.add("architectReview", "architect_not_clear", "checkpoint --status complete requires architect review approval: architectReview architecture/product/code must be CLEAR and recommendation must be APPROVE");
        }
        if nes_array(a.get("commands")).is_none() {
            found.add("architectReview.commands", "missing_command_array", "qualityGate architectReview.commands must be a non-empty string array");
        }
        found.check("architectReview.evidence", "missing_evidence", require_non_empty_string(a.get("evidence"), "architectReview.evidence"));
        found.check("architectReview.blockers", "non_empty_blockers", require_empty_blockers(a.get("blockers"), "architectReview.blockers"));
    }
    if !(str_is(qa, "status", PASSED) && str_is(qa, "e2eStatus", PASSED) && str_is(qa, "redTeamStatus", PASSED)) {
        found.add("executorQa", "executor_qa_not_passed", "qualityGate executorQa status, e2eStatus, and redTeamStatus must be passed");
    }
    if nes_array(qa.get("e2eCommands")).is_none() || nes_array(qa.get("redTeamCommands")).is_none() {
        found.add("executorQa.e2eCommands", "missing_command_array", "qualityGate executorQa e2eCommands and redTeamCommands must be non-empty string arrays");
    }
    found.check("executorQa.evidence", "missing_evidence", require_non_empty_string(qa.get("evidence"), "executorQa.evidence"));
    found.check("executorQa.blockers", "non_empty_blockers", require_empty_blockers(qa.get("blockers"), "executorQa.blockers"));
    found.check("executorQa", "executor_qa_evidence_invalid", ev::validate_executor_qa(cwd, qa, computer_suite_required(cs)));
    if !(str_is(iteration, "status", PASSED) && iteration.get("fullRerun") == Some(&Value::Bool(true))) {
        found.add("iteration", "iteration_not_passed", "qualityGate iteration must be passed with fullRerun true");
    }
    if nes_array(iteration.get("rerunCommands")).is_none() {
        found.add("iteration.rerunCommands", "missing_command_array", "qualityGate iteration.rerunCommands must be a non-empty string array");
    }
    found.check("iteration.evidence", "missing_evidence", require_non_empty_string(iteration.get("evidence"), "iteration.evidence"));
    found.check("iteration.blockers", "non_empty_blockers", require_empty_blockers(iteration.get("blockers"), "iteration.blockers"));
    found.check("iteration.reviewCohort", "review_cohort_invalid", validate_review_cohort(gate, iteration, low_risk_reduced));
    if let (Some(b), Some(p), Some(l)) = (batch, plan, ledger) {
        found.check("validationBatchClose", "batch_close_invalid", validate_batch_close(gate, p, b, l, cs));
    }
    found.finish()
}

/// 채우기 세 단계(`hydrateReviewedBatchReplacementClose` → `hydrateDeferredGateDefaults` → `hydrateBatchCloseDefaults`).
fn hydrate(gate: Obj, plan: Option<&Plan>, goal: Option<&Value>, ledger: Option<&[Value]>, cs: Option<&ChangeSet>) -> Res<Obj> {
    let mut gate = gate;
    if let (Some(meta), Some(p), Some(g), Some(l)) = (goal.and_then(batch_of), plan, goal, ledger) {
        gate = hydrate_replacement_close(gate, &Ctx { plan: p, ledger: l, goal: g, cs }, meta)?;
    }
    if let Some(g) = goal {
        gate = hydrate_deferred(gate, g, cs);
    }
    if let (Some(p), Some(g), Some(l)) = (plan, goal, ledger) {
        gate = hydrate_batch_close(gate, &Ctx { plan: p, ledger: l, goal: g, cs });
    }
    Ok(gate)
}

// ───────────────────────────── 체크포인트 ─────────────────────────────

/// 원본 `finalAggregateReceiptMissingCriticOkay`.
fn final_aggregate_missing_critic(ledger: &[Value], receipt: &Value) -> bool {
    if str_of(receipt, "receiptKind") != Some("final-aggregate") {
        return false;
    }
    let Some(event) = ultragoal::find_receipt_event(ledger, receipt) else { return false };
    event.pointer("/qualityGateJson/criticReview").filter(|c| c.is_object()).is_none_or(|c| str_of(c, "verdict") != Some("OKAY"))
}

/// 원본 `requireFreshBatchCloseReceiptBasis`.
fn require_fresh_batch_close_basis(plan: &Plan, ledger: &[Value], goal: &Value, receipt: &Value, event: &Value) -> Res<()> {
    let Some(batch) = receipt.get("validationBatch").filter(|b| str_of(b, "role") == Some("batch-close")) else { return Ok(()) };
    let id = gid(goal);
    let batch_id = js_string(batch.get("batchId"));
    if let Some((_, m)) = ultragoal::fresh_base_diag(plan, ledger, goal, receipt, str_of(receipt, "receiptKind").unwrap_or("")) {
        return Err(m);
    }
    for member_id in member_ids(batch) {
        let member = find(plan, &member_id);
        let ok = member.and_then(batch_of).is_some_and(|b| b.get("batchId") == batch.get("batchId") && b.get("metadataHash") == batch.pointer(&format!("/memberMetadataHashes/{member_id}")));
        if !ok {
            return Err(format!("Goal {id} has stale validation batch close receipt for {batch_id}"));
        }
        if Some(member_id.as_str()) == str_of(batch, "finalGoalId") {
            continue;
        }
        let r = ultragoal::require_deferred_member_fresh(plan, ledger, member.expect("위에서 확인"), &format!("Goal {id} batch-close receipt"))?;
        let at = |k: &str| batch.pointer(&format!("/{k}/{member_id}"));
        if at("memberReceiptIds") != r.get("receiptId") || at("memberCheckpointLedgerEventIds") != r.get("checkpointLedgerEventId") || at("memberChangeSetHashes") != r.pointer("/validationBatch/changeSetHash") {
            return Err(format!("Goal {id} batch-close receipt is stale for deferred member {member_id}"));
        }
    }
    let union = js_string(event.pointer("/qualityGateJson/validationBatchClose/unionChangeSet/unionHash"));
    if batch.get("unionHash").and_then(Value::as_str) != Some(union.as_str()) {
        return Err(format!("Goal {id} validation batch close receipt union hash is stale"));
    }
    Ok(())
}

/// 원본 `validateCompleteCheckpointTargetGoal`.
fn validate_target(goal: &Value) -> Res<()> {
    let id = gid(goal);
    match gstatus(goal) {
        "active" | "failed" => Ok(()),
        "pending" => Err(format!("Cannot checkpoint {id} as complete while its durable goals.json status is pending; start the goal before completing it.")),
        "complete" => Err(format!("Cannot checkpoint {id} as complete with different evidence because its durable goals.json status is already complete.")),
        "superseded" => Err(format!("Cannot checkpoint {id} as complete because its durable goals.json status is superseded.")),
        other => Err(format!("Cannot checkpoint {id} as complete while its durable goals.json status is {other}; only active or retryable failed goals can be completed.")),
    }
}

/// 원본 `readRequiredCompletionQualityGate`.
fn read_required_gate(cwd: &Path, value: Option<&str>, plan: &Plan, goal: &Value, ledger: &[Value], cs: Option<&ChangeSet>) -> Res<Value> {
    let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
        return Err("complete checkpoints require --quality-gate-json with architectReview, executorQa, and iteration evidence".into());
    };
    let raw = read_structured(cwd, value)?;
    let gate = raw.as_object().cloned().ok_or("qualityGate must be a JSON object")?;
    let gate = hydrate(gate, Some(plan), Some(goal), Some(ledger), cs)?;
    validate_completion(cwd, &gate, cs, Some(plan), Some(goal), Some(ledger)).map_err(|e| e.message())?;
    Ok(Value::Object(gate))
}

/// 원본 `checkpointUltragoalGoalForSession`(`--status complete`).
fn checkpoint_complete(store: &Store, paths: &Paths, goal_id: &str, evidence: &str, quality_gate: Option<&str>) -> Res<Plan> {
    let mut plan = read_plan(paths)?.ok_or(NO_PLAN)?;
    let i = plan.goals.iter().position(|g| gid(g) == goal_id).ok_or_else(|| format!("No ultragoal goal found for {goal_id}."))?;
    super::succession::assert_adoption_published(paths)?;
    super::succession::assert_not_fenced(paths, goal_id)?;
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Err("checkpoint evidence is required".into());
    }
    let ledger = read_ledger(paths)?;
    let goal = plan.goals[i].clone();
    let receipt = goal.get("completionVerification").filter(|r| r.is_object());
    let matches: Vec<&Value> = ledger.iter().filter(|e| str_of(e, "event") == Some("goal_checkpointed") && str_of(e, "goalId") == Some(goal_id) && str_of(e, "status") == Some("complete") && str_of(e, "evidence") == Some(evidence)).collect();
    let matching = receipt.and_then(|r| r.get("checkpointLedgerEventId")).and_then(|id| matches.iter().find(|e| e.get("eventId") == Some(id))).or(matches.last()).copied();
    let meta = batch_of(&goal);
    if let (Some(meta), Some(rb)) = (meta, receipt.and_then(|r| r.get("validationBatch"))) {
        let batch_id = js_string(meta.get("batchId"));
        if str_of(rb, "role") == Some("deferred-member") && rb.get("metadataHash") != meta.get("metadataHash") {
            return Err(format!("Goal {goal_id} has stale validation batch completion receipt for {batch_id}"));
        }
        if str_of(rb, "role") == Some("batch-close") && rb.pointer(&format!("/memberMetadataHashes/{goal_id}")) != meta.get("metadataHash") {
            return Err(format!("Goal {goal_id} has stale validation batch close receipt for {batch_id}"));
        }
    }
    if meta.is_none() && receipt.is_some_and(|r| r.get("validationBatch").is_some()) {
        return Err(format!("Goal {goal_id} has stale validation batch completion receipt"));
    }
    let same = gstatus(&goal) == "complete" && str_of(&goal, "evidence") == Some(evidence) && matching.is_some();
    let stale_replay = same
        && receipt.is_none_or(|r| {
            r.get("verifiedAt") == goal.get("updatedAt") && (ultragoal::fresh_base_diag(&plan, &ledger, &goal, r, str_of(r, "receiptKind").unwrap_or("")).is_some() || final_aggregate_missing_critic(&ledger, r))
        });
    if same && !stale_replay {
        let event = matching.expect("same는 일치 사건을 요구한다");
        if let Some(meta) = meta {
            let batch_id = js_string(meta.get("batchId"));
            let Some(r) = receipt.filter(|r| r.get("validationBatch").is_some()) else {
                return Err(format!("Goal {goal_id} has validation batch {batch_id} but no matching completion receipt"));
            };
            let rb = &r["validationBatch"];
            if r.get("checkpointLedgerEventId") != event.get("eventId") {
                return Err(format!("Goal {goal_id} validation batch receipt does not match prior checkpoint event"));
            }
            if event.get("qualityGateJson").map(ultragoal::hash).as_deref() != str_of(r, "qualityGateHash") {
                return Err(format!("Goal {goal_id} validation batch receipt quality gate is stale"));
            }
            if str_of(rb, "role") == Some("deferred-member") && rb.get("metadataHash") != meta.get("metadataHash") {
                return Err(format!("Goal {goal_id} has stale validation batch metadata hash in deferred receipt"));
            }
            if str_of(rb, "role") == Some("batch-close") {
                require_fresh_batch_close_basis(&plan, &ledger, &goal, r, event)?;
                if rb.pointer(&format!("/memberMetadataHashes/{goal_id}")) != meta.get("metadataHash") {
                    return Err(format!("Goal {goal_id} has stale validation batch metadata hash in close receipt"));
                }
            }
        }
        if receipt.is_some_and(|r| r.get("verifiedAt") != goal.get("updatedAt")) {
            return Err(format!("Goal {goal_id} changed after its completion receipt was verified; refusing idempotent replay. Investigate the durable goals.json row before re-checkpointing."));
        }
        return Ok(plan);
    }
    let cs = ug_change_set::compute(&store.cwd)?;
    if !stale_replay {
        validate_target(&goal)?;
    }
    let gate = read_required_gate(&store.cwd, quality_gate, &plan, &goal, &ledger, Some(&cs))?;
    if !stale_replay {
        let again = ug_change_set::compute(&store.cwd)?;
        let (h1, h2) = (cs.source_hash(), again.source_hash());
        if ((h1.is_some() || h2.is_some()) && h1 != h2) || cs.capture_incomplete || again.capture_incomplete {
            return Err("completion source changed or could not be captured consistently during validation; retry the checkpoint against a stable repository state".into());
        }
    }
    let now = now_iso();
    let before = gstatus(&goal).to_string();
    if let Some(blocked_id) = goal.pointer("/steering/kind").and_then(Value::as_str).filter(|k| *k == "review_blocker").and_then(|_| nes(goal.pointer("/steering/blockedGoalId")))
        && let Some(blocked) = plan.goals.iter_mut().find(|g| gid(g) == blocked_id && gstatus(g) == "review_blocked").and_then(Value::as_object_mut)
    {
        blocked.insert("status".into(), json!("superseded"));
        blocked.insert("evidence".into(), json!(format!("Resolved by verification blocker story {goal_id}: {evidence}")));
        blocked.insert("updatedAt".into(), json!(now));
    }
    let kind = choose_receipt_kind(&plan, &ledger, &goal);
    let event_id = uuid::Uuid::new_v4().to_string();
    let receipt = if gate.is_object() { Some(build_receipt(&ReceiptInput { plan: &plan, ledger: &ledger, goal: &goal, kind, before: &before, gate: &gate, now: &now, event_id: &event_id })?) } else { None };
    if let Some(g) = plan.goals[i].as_object_mut() {
        if let Some(r) = &receipt {
            g.insert("completionVerification".into(), r.clone());
        }
        g.insert("status".into(), json!("complete"));
        g.insert("evidence".into(), json!(evidence));
        g.insert("updatedAt".into(), json!(now));
        g.insert("completedAt".into(), json!(now));
    }
    plan.updated_at = now;
    write_plan(store, paths, &mut plan)?;
    let mut e = event(vec![("eventId", json!(event_id)), ("event", json!("goal_checkpointed")), ("goalId", json!(goal_id)), ("status", json!("complete")), ("evidence", json!(evidence)), ("qualityGateJson", gate)]);
    if let Some(v) = plan.goals[i].get("completionVerification") {
        e.insert("completionVerification".into(), v.clone());
    }
    append_ledger(store, paths, e)?;
    Ok(plan)
}

/// 원본 `checkpointAndContinueUltragoalGoal`(완료면 다음 목표를 연다) + `renderCheckpointContinuation`.
pub(super) fn checkpoint_and_continue(store: &Store, paths: &Paths, goal_id: &str, evidence: &str, quality_gate: Option<&str>, json_out: bool) -> Res<String> {
    let mut plan = checkpoint_complete(store, paths, goal_id, evidence, quality_gate)?;
    let checkpointed = plan.goals.iter().find(|g| gid(g) == goal_id).cloned().ok_or_else(|| format!("No ultragoal goal found for {goal_id}."))?;
    let before = completion(&plan, false);
    let mut next = before.next;
    let mut started_next = false;
    if let Some(n) = before.next
        && gstatus(&plan.goals[n]) != "active"
    {
        let started = start_next(store, paths, false)?;
        plan = started.plan;
        next = started.goal;
        started_next = started.goal.is_some();
    }
    Ok(render(&plan, &checkpointed, "complete", next, started_next, json_out, paths))
}

/// 원본 `renderCheckpointContinuation`.
pub(super) fn render(plan: &Plan, goal: &Value, status: &str, next: Option<usize>, started_next: bool, json_out: bool, paths: &Paths) -> String {
    let state = completion(plan, false);
    let goal_id = gid(goal);
    if json_out {
        let mut m = event(vec![("ok", json!(true)), ("goal_id", json!(goal_id)), ("status", json!(status)), ("goals_path", json!(display(&paths.goals)))]);
        if let Some(v) = goal.get("completionVerification") {
            for (key, field) in [("completion_receipt_kind", "receiptKind"), ("quality_gate_hash", "qualityGateHash")] {
                if let Some(x) = v.get(field) {
                    m.insert(key.into(), x.clone());
                }
            }
        }
        m.insert("all_complete".into(), json!(state.all_complete));
        if let Some(n) = next {
            m.insert("next_goal_id".into(), json!(gid(&plan.goals[n])));
            m.insert("next_goal_status".into(), json!(gstatus(&plan.goals[n])));
        }
        m.insert("started_next".into(), json!(started_next));
        m.insert("incomplete_goal_ids".into(), json!(state.incomplete.iter().map(|i| gid(&plan.goals[*i])).collect::<Vec<_>>()));
        return receipt_line(Value::Object(m));
    }
    let mut lines = vec![format!("Checkpointed {goal_id} as {status}.")];
    match status {
        "complete" => {
            if state.all_complete {
                lines.push("All ultragoal goals are complete.".into());
            } else if let Some(n) = next {
                let g = &plan.goals[n];
                lines.push(format!("Next ultragoal goal: {} — {}", gid(g), str_of(g, "title").unwrap_or("")));
                lines.push(format!("Objective: {}", str_of(g, "objective").unwrap_or("")));
                lines.push(format!("GJC objective: {}", plan.objective));
                lines.push(if started_next { "The next ultragoal goal is active; continue the current aggregate GJC goal and checkpoint this story when verified." } else { "Run `gjc ultragoal complete-goals` to activate the next ultragoal story." }.into());
            }
        }
        "failed" => lines.push("Resume failed goals with `gjc ultragoal complete-goals --retry-failed` after the blocker is fixed.".into()),
        "blocked" | "review_blocked" => lines.push("Blocked ultragoal work must be resolved with explicit blocker work or steering before final completion.".into()),
        _ => {}
    }
    lines.push(String::new());
    lines.join("\n")
}

// ───────────────────────────── quality-gate validate ─────────────────────────────

/// 원본 `validateUltragoalQualityGateReadOnly`.
fn validate_read_only(store: &Store, paths: &Paths, quality_gate: &str, goal_id: Option<&str>) -> Res<Vec<Diag>> {
    let plan = read_plan(paths)?;
    let goal = match goal_id {
        Some(id) => plan.as_ref().and_then(|p| find(p, id)),
        None => plan.as_ref().and_then(|p| p.goals.iter().find(|g| matches!(gstatus(g), "pending" | "active" | "failed"))),
    };
    if let (Some(id), None) = (goal_id, goal) {
        return Ok(vec![Diag { path: "goalId".into(), code: "unknown_goal".into(), message: format!("Unknown ultragoal goal {id}") }]);
    }
    let raw = read_structured(&store.cwd, quality_gate)?;
    let Some(gate) = raw.as_object().cloned() else {
        return Ok(vec![Diag { path: "qualityGate".into(), code: "not_an_object".into(), message: "qualityGate must be a JSON object".into() }]);
    };
    let ledger = match &plan {
        Some(_) => Some(read_ledger(paths)?),
        None => None,
    };
    let cs = ug_change_set::compute(&store.cwd)?;
    let result = hydrate(gate, plan.as_ref(), goal, ledger.as_deref(), Some(&cs)).map_err(GateErr::Plain).and_then(|g| validate_completion(&store.cwd, &g, Some(&cs), plan.as_ref(), goal, ledger.as_deref()));
    Ok(match result {
        Ok(()) => Vec::new(),
        Err(GateErr::Diags(d)) => d,
        Err(GateErr::Plain(m)) => vec![Diag { path: "qualityGate".into(), code: "validation_failed".into(), message: m }],
    })
}

/// `quality-gate validate`.
pub(super) fn validate_cli(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Result<String, Stop> {
    let Some(quality_gate) = super::flag_value(args, "--quality-gate-json").filter(|q| !q.trim().is_empty()) else {
        return Err(Stop::Fail("quality-gate validate requires --quality-gate-json".into()));
    };
    let errors = validate_read_only(store, paths, quality_gate, super::flag_value(args, "--goal-id"))?;
    if json_out {
        let list: Vec<Value> = errors.iter().map(|d| json!({"path": d.path, "code": d.code, "message": d.message})).collect();
        let text = format!("{}\n", serde_json::to_string_pretty(&json!({"valid": errors.is_empty(), "errors": list})).unwrap_or_default());
        return if errors.is_empty() { Ok(text) } else { Err(Stop::Exit(1, text)) };
    }
    if errors.is_empty() {
        return Ok("quality gate is valid.\n".into());
    }
    Err(Stop::Fail(format!("{} quality-gate error(s):\n{}", errors.len(), errors.iter().map(|d| format!("  {} [{}]: {}", d.path, d.code, d.message)).collect::<Vec<_>>().join("\n"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 정규_행은_허용_키와_경로를_본다() {
        let rows = canonical_rows(Some(&json!([{"path": "./a.rs", "status": "modified"}])), "f").expect("행");
        assert_eq!(rows, vec![("a.rs".to_string(), "modified".to_string(), None)]);
        assert_eq!(canonical_rows(Some(&json!([{"path": "a", "status": "x", "goalId": "G1"}])), "f").unwrap_err(), "f[0] contains unsupported keys: goalId");
        assert_eq!(canonical_rows(Some(&json!({})), "f").unwrap_err(), "f must be an array");
    }

    #[test]
    fn 지연_레인_선언은_증거와_맞아야_한다() {
        let d = json!({"ranLanes": ["targetedVerification", "iteration"], "targetedVerification": {"evidence": "ok"}});
        assert_eq!(deferred_lane_declaration(d.as_object().expect("객체"), "d").unwrap_err(), "d.ranLanes declares iteration but d.iteration.evidence is missing");
        let d = json!({"ranLanes": ["targetedVerification"], "targetedVerification": {"evidence": "ok"}, "aiSlopCleaner": {}});
        assert_eq!(deferred_lane_declaration(d.as_object().expect("객체"), "d").unwrap_err(), "d.aiSlopCleaner is present but aiSlopCleaner is not declared in d.ranLanes");
    }

    #[test]
    fn 검토_동아리는_세대와_레인을_본다() {
        let gate = Map::new();
        let it = json!({"reviewCohort": {"reviewGeneration": 2, "sourceHash": "s", "joined": true, "lanes": {"qa": {"sourceHash": "s", "status": "passed", "evidence": "e", "blockers": []}}}});
        assert_eq!(validate_review_cohort(&gate, it.as_object().expect("객체"), true).unwrap_err(), "iteration.reviewCohort.deltaOnly must be true for reviewGeneration > 1");
        assert_eq!(validate_review_cohort(&gate, it.as_object().expect("객체"), false).unwrap_err(), "iteration.reviewCohort.lanes.cleaner is required");
    }

    #[test]
    fn js_문자열은_없음을_빈_글로() {
        assert_eq!(js_string(None), "");
        assert_eq!(js_string(Some(&json!(5))), "5");
        assert_eq!(js_string(Some(&json!("x"))), "x");
    }
}
