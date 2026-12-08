//! `gjcn ultragoal succession <offer|adopt|status>`: 원본 `gjc-runtime/ultragoal-succession.ts`.
//!
//! 저장소를 건너는 계승. 원천 실행은 고른 미완료 목표를 제안서(`succession/offer-<작업>.json`)와
//! 울타리(`succession/outgoing-fence.json`)로 넘기고, 대상 저장소는 그 제안서를 입양해(`adoption.json`,
//! 저장소 전체 점유 `.gjc/ultragoal/succession/claims/<작업>.json`) 새 계획을 만든다.
//!
//! - 원천의 `brief.md`·`goals.json`·`ledger.jsonl`은 쓰지 않는다(그래서 `succession`은 상태 다시 맞추기에서 빠진다).
//! - 울타리 안 목표는 원천에서 시작·체크포인트할 수 없다(`assert_not_fenced`). 발행이 끝나지 않은 입양은
//!   어떤 목표도 갖지 않는다(`assert_adoption_published`).
//! - 계획 소유 잠금은 재구현에 없다(다른 울트라골 동사와 같다).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{PLACEHOLDER_CORRECTION, Paths, Res, Stop, audit, compact, display, flag_value, gid, gstatus, has_flag, is_placeholder, read_ledger, read_plan, receipt_line, str_of, touch_activity, write_plan};
use crate::workflow_state::ultragoal::Plan;
use crate::workflow_state::{DEFAULT_ULTRAGOAL_OBJECTIVE, Store, canonical, encode_session, now_iso, ralplan, write_json};

const OPERATION_SCHEMA: &str = "gjc.ultragoal_succession_operation.v1";
const OFFER_SCHEMA: &str = "gjc.ultragoal_succession_offer.v1";
const FENCE_SCHEMA: &str = "gjc.ultragoal_succession_fence.v1";
const ADOPTION_SCHEMA: &str = "gjc.ultragoal_succession_adoption.v1";
const CLAIM_SCHEMA: &str = "gjc.ultragoal_succession_claim.v1";
const ADOPTED_EVENT: &str = "succession_adopted";
const BINDING_SCHEMA: &str = "gjc.repository_binding.v1";

/// 원본 `ADOPTABLE_SOURCE_STATUSES`(차례 그대로 문구에 들어간다).
const ADOPTABLE: [&str; 4] = ["pending", "failed", "blocked", "review_blocked"];

const PROVENANCE_NOTICE: &str = "Source statuses, completion receipts, quality gates, reviews and approvals recorded here are provenance only. They are never target completion receipts and never authorize action in the target repository.";

/// 원본 `UltragoalSuccessionError`: 명령 출력은 `[code] message`.
fn err(code: &str, message: impl AsRef<str>) -> String {
    format!("[{code}] {}", message.as_ref())
}

// ───────────────────────────── 경로 ─────────────────────────────

fn succession_dir(paths: &Paths) -> PathBuf {
    paths.dir.join("succession")
}

fn fence_path(paths: &Paths) -> PathBuf {
    succession_dir(paths).join("outgoing-fence.json")
}

fn adoption_path(paths: &Paths) -> PathBuf {
    succession_dir(paths).join("adoption.json")
}

fn offer_path(paths: &Paths, operation_id: &str) -> PathBuf {
    succession_dir(paths).join(format!("offer-{operation_id}.json"))
}

/// 원본 `ultragoalSuccessionClaimPath`: 세션이 아니라 저장소 전체에 하나.
fn claim_path(cwd: &Path, operation_id: &str) -> PathBuf {
    ralplan::normalize(cwd).join(".gjc").join("ultragoal").join("succession").join("claims").join(format!("{operation_id}.json"))
}

/// 다른 저장소·세션의 울트라골 경로(원본 `getUltragoalPaths(root, sessionId)`).
fn paths_at(root: &Path, session_id: &str) -> (Store, Paths) {
    let store = Store::new(root, session_id);
    let paths = Paths::new(&store);
    (store, paths)
}

// ───────────────────────────── 작은 도움 ─────────────────────────────

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `nonEmpty`: 공백만이 아닌 글(다듬지 않고 돌려준다).
fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// 템플릿 문자열 안의 JS 값.
fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => other.to_string(),
    }
}

/// Bun `fs.readFile`의 오류 문구.
fn read_error(e: &std::io::Error, path: &Path) -> String {
    match e.raw_os_error() {
        Some(libc::ENOENT) => format!("ENOENT: no such file or directory, open '{}'", display(path)),
        Some(libc::EISDIR) => "EISDIR: illegal operation on a directory, read".into(),
        Some(libc::EACCES) => format!("EACCES: permission denied, open '{}'", display(path)),
        _ => e.to_string(),
    }
}

/// 원본 `readBytesOrNull`: 없으면 `None`, 다른 읽기 오류는 그대로.
fn read_bytes(path: &Path) -> Res<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(read_error(&e, path)),
    }
}

/// `JSON.parse(new TextDecoder().decode(bytes))`: 해석하지 못하면 `None`.
fn parse_bytes(bytes: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

/// 원본 `readJsonOrNull`.
fn read_json_or_null(path: &Path) -> Res<Option<Value>> {
    Ok(read_bytes(path)?.and_then(|b| parse_bytes(&b)))
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}

/// 원본 `createJsonNoClobber`: 새로 만들었으면 `true`, 이미 있으면 `false`.
fn create_no_clobber(store: &Store, path: &Path, value: &Value, category: Option<&str>) -> Res<bool> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    file.write_all(pretty(value).as_bytes()).map_err(|e| e.to_string())?;
    if let Some(category) = category {
        audit(store, category, "write", path);
    }
    Ok(true)
}

fn binding_str<'a>(b: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    b.get(key).and_then(Value::as_str)
}

fn resolve_str(p: &str) -> String {
    display(&ralplan::normalize(Path::new(p)))
}

/// 원본 `publicRepositoryBinding`.
fn public_binding(b: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("schema".into(), json!(BINDING_SCHEMA));
    m.insert("worktreeRoot".into(), json!(resolve_str(binding_str(b, "worktreeRoot").unwrap_or(""))));
    m.insert("commonDir".into(), binding_str(b, "commonDir").map_or(Value::Null, |c| json!(resolve_str(c))));
    for key in ["relativeSubdir", "displayPath", "head", "branch"] {
        if let Some(v) = binding_str(b, key).filter(|s| !s.is_empty()) {
            m.insert(key.into(), json!(v));
        }
    }
    m
}

/// 원본 `repositoryIdentity`: 권한을 가진 필드만(작업 지문에 들어간다).
fn identity(b: &Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("worktreeRoot".into(), json!(resolve_str(binding_str(b, "worktreeRoot").unwrap_or(""))));
    m.insert("commonDir".into(), binding_str(b, "commonDir").map_or(Value::Null, |c| json!(resolve_str(c))));
    if let Some(r) = binding_str(b, "relativeSubdir").filter(|s| !s.is_empty()) {
        m.insert("relativeSubdir".into(), json!(r));
    }
    Value::Object(m)
}

/// 원본 `canonicalWorktreeRoot`: 물리 경로로 풀지 못하면 거절.
fn canonical_root(b: &Map<String, Value>, side: &str) -> Res<PathBuf> {
    let root = binding_str(b, "worktreeRoot").unwrap_or("");
    fs::canonicalize(root).map_err(|_| err("unsafe_target", format!("Cannot resolve the {side} worktree root physically ({root}); refusing succession.")))
}

/// 원본 `successionOperationId`.
fn operation_id(source: &Map<String, Value>, session_id: &str, snapshot_sha: &str, target: &Map<String, Value>, goal_ids: &[String]) -> String {
    let mut sorted = goal_ids.to_vec();
    sorted.sort();
    let doc = json!({
        "schema": OPERATION_SCHEMA,
        "source": {"repository": identity(source), "sessionId": session_id, "selectionSnapshot": snapshot_sha},
        "target": {"repository": identity(target)},
        "selection": {"goalIds": sorted},
    });
    sha256(canonical(&doc).as_bytes())
}

/// 원본 `readSourceArtifactDigests`: 셋 중 하나라도 없으면 `None`.
fn artifact_digests(paths: &Paths) -> Res<Option<Value>> {
    let (Some(brief), Some(goals), Some(ledger)) = (read_bytes(&paths.brief)?, read_bytes(&paths.goals)?, read_bytes(&paths.ledger)?) else {
        return Ok(None);
    };
    Ok(Some(json!({"briefSha256": sha256(&brief), "goalsSha256": sha256(&goals), "ledgerSha256": sha256(&ledger)})))
}

// ───────────────────────────── 울타리·입양 읽기 ─────────────────────────────

/// 원본 `parseFence`가 받아들인 울타리.
struct Fence {
    operation_id: String,
    selected: Vec<String>,
    target_root: String,
    offer_path: String,
    offer_sha: String,
}

fn parse_fence(value: Option<Value>) -> Option<Fence> {
    let v = value?;
    if str_of(&v, "schema") != Some(FENCE_SCHEMA) {
        return None;
    }
    let operation_id = non_empty(v.get("operationId"))?.to_string();
    non_empty(v.get("sourceSessionId"))?;
    let offer_path = non_empty(v.get("offerPath"))?.to_string();
    let offer_sha = non_empty(v.get("offerSha256"))?.to_string();
    let ids = v.get("selectedGoalIds")?.as_array()?;
    if !ids.iter().all(|i| non_empty(Some(i)).is_some()) {
        return None;
    }
    if !v.get("sourceArtifacts").is_some_and(Value::is_object) {
        return None;
    }
    ralplan::parse_binding(v.get("sourceRepository").unwrap_or(&Value::Null)).ok()?;
    let target = ralplan::parse_binding(v.get("targetRepository").unwrap_or(&Value::Null)).ok()?;
    Some(Fence {
        operation_id,
        selected: ids.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        target_root: binding_str(&target, "worktreeRoot").unwrap_or("").to_string(),
        offer_path,
        offer_sha,
    })
}

fn read_fence(paths: &Paths) -> Res<Option<Fence>> {
    Ok(parse_fence(read_json_or_null(&fence_path(paths))?))
}

/// 원본 `readUltragoalSuccessionFence`에서 넘긴 목표 id 목록.
pub(super) fn read_fence_goal_ids(paths: &Paths) -> Res<Vec<String>> {
    Ok(read_fence(paths)?.map_or_else(Vec::new, |f| f.selected))
}

/// 원본 `readUltragoalSuccessionAdoption`: 스키마가 맞으면 그대로.
fn read_adoption(paths: &Paths) -> Res<Option<Value>> {
    Ok(read_json_or_null(&adoption_path(paths))?.filter(|v| v.is_object() && str_of(v, "schema") == Some(ADOPTION_SCHEMA)))
}

/// 원본 `assertUltragoalGoalNotFenced`: 넘긴 목표는 원천이 시작·체크포인트할 수 없다.
pub(super) fn assert_not_fenced(paths: &Paths, goal_id: &str) -> Res<()> {
    let Some(fence) = read_fence(paths)? else { return Ok(()) };
    if !fence.selected.iter().any(|g| g == goal_id) {
        return Ok(());
    }
    Err(format!(
        "Goal {goal_id} was handed off to a successor run in {} by succession {}; this source run no longer owns it. The outgoing ownership fence is at {}. Run `gjc ultragoal succession status` for the recorded operation.",
        fence.target_root,
        fence.operation_id,
        display(&fence_path(paths))
    ))
}

/// 원본 `assertUltragoalAdoptionPublished`: 발행이 끝나지 않은 입양은 아무 목표도 갖지 않는다.
pub(super) fn assert_adoption_published(paths: &Paths) -> Res<()> {
    let Some(adoption) = read_adoption(paths)? else { return Ok(()) };
    if str_of(&adoption, "status") == Some("published") {
        return Ok(());
    }
    Err(format!(
        "This run was adopted from {} by succession {}, but its adoption is still pending publication, so it does not yet own any goal. A visible goals.json is not admission evidence; the adoption record at {} is. Re-run `gjc ultragoal succession adopt` with the same offer to reconcile the recorded operation.",
        js_str(adoption.pointer("/source/repository/worktreeRoot")),
        js_str(adoption.get("operationId")),
        display(&adoption_path(paths))
    ))
}

// ───────────────────────────── 선택 ─────────────────────────────

/// 원본 `dependencyGroupsFor`.
fn dependency_groups(goal: &Value) -> Vec<Value> {
    let mut groups = Vec::new();
    if let Some(batch) = goal.get("validationBatch").filter(|b| b.is_object()) {
        let mut g = Map::new();
        g.insert("kind".into(), json!("validation-batch"));
        if let Some(id) = batch.get("batchId") {
            g.insert("groupId".into(), id.clone());
        }
        g.insert("memberSourceGoalIds".into(), batch.get("memberIds").cloned().unwrap_or(json!([])));
        if let Some(f) = batch.get("finalGoalId") {
            g.insert("finalSourceGoalId".into(), f.clone());
        }
        groups.push(Value::Object(g));
    }
    if let Some(blocked) = blocked_goal_id(goal) {
        groups.push(json!({"kind": "review-blocker", "groupId": format!("{}->{blocked}", gid(goal)), "memberSourceGoalIds": [gid(goal), blocked]}));
    }
    groups
}

fn blocked_goal_id(goal: &Value) -> Option<&str> {
    let steering = goal.get("steering").filter(|s| s.is_object())?;
    if str_of(steering, "kind") != Some("review_blocker") {
        return None;
    }
    non_empty(steering.get("blockedGoalId"))
}

/// 원본 `requireAdoptableSelection`: 계획 차례로 고른 목표.
fn adoptable_selection<'a>(plan: &'a Plan, goal_ids: &[String]) -> Res<Vec<&'a Value>> {
    if goal_ids.is_empty() {
        return Err(err("invalid_selection", "Cross-repository succession requires at least one explicit --goal-id; there is no implicit or wildcard selection."));
    }
    let mut seen: Vec<String> = Vec::new();
    for goal_id in goal_ids {
        let trimmed = goal_id.trim();
        if trimmed.is_empty() {
            return Err(err("invalid_selection", "--goal-id must be a non-empty durable goal id"));
        }
        if seen.iter().any(|s| s == trimmed) {
            return Err(err("invalid_selection", format!("--goal-id {trimmed} was selected more than once")));
        }
        seen.push(trimmed.to_string());
        let goal = plan.goals.iter().find(|g| gid(g) == trimmed).ok_or_else(|| err("invalid_selection", format!("No ultragoal goal found for {trimmed} in the source plan.")))?;
        let status = gstatus(goal);
        if !ADOPTABLE.contains(&status) {
            return Err(err(
                "invalid_selection",
                format!("Goal {trimmed} has source status {status} and cannot be adopted; only unfinished goals ({}) may be handed to a successor run.", ADOPTABLE.join(", ")),
            ));
        }
    }
    let ordered: Vec<&Value> = plan.goals.iter().filter(|g| seen.iter().any(|s| s == gid(g))).collect();
    complete_dependency_groups(plan, &ordered, &seen)?;
    Ok(ordered)
}

/// 원본 `requireCompleteDependencyGroups`: 함께 검증된 묶음을 쪼개지 않는다.
fn complete_dependency_groups(plan: &Plan, selected: &[&Value], seen: &[String]) -> Res<()> {
    for goal in selected {
        if let Some(batch) = goal.get("validationBatch").filter(|b| b.is_object()) {
            let members: Vec<String> = batch.get("memberIds").and_then(Value::as_array).map(|a| a.iter().map(|m| js_str(Some(m))).collect()).unwrap_or_default();
            let missing: Vec<&String> = members.iter().filter(|m| !seen.contains(m)).collect();
            if !missing.is_empty() {
                return Err(err(
                    "invalid_selection",
                    format!(
                        "Goal {} belongs to validation batch {}, whose members [{}] were validated as one unit. The selection omits [{}], which would drop that obligation. Select the whole batch or none of it.",
                        gid(goal),
                        js_str(batch.get("batchId")),
                        members.join(", "),
                        missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                ));
            }
        }
        if let Some(blocked_id) = blocked_goal_id(goal)
            && !seen.iter().any(|s| s == blocked_id)
            && let Some(blocked) = plan.goals.iter().find(|g| gid(g) == blocked_id)
            && !["complete", "superseded"].contains(&gstatus(blocked))
        {
            return Err(err(
                "invalid_selection",
                format!(
                    "Goal {} is a review blocker for {blocked_id}, which is still {} and is not selected. Select both so the unresolved blocker relationship travels with the work, or neither.",
                    gid(goal),
                    gstatus(blocked)
                ),
            ));
        }
    }
    Ok(())
}

/// 원본 `requireQuiescentSource`.
fn require_quiescent(plan: &Plan) -> Res<()> {
    let active: Vec<&str> = plan.goals.iter().filter(|g| gstatus(g) == "active").map(gid).collect();
    if active.is_empty() {
        return Ok(());
    }
    Err(err(
        "source_not_quiescent",
        format!(
            "The source run is still live: {} {} active. Check the live goal to a durable non-active status before handing any goal to a successor run.",
            active.join(", "),
            if active.len() == 1 { "is" } else { "are" }
        ),
    ))
}

/// 원본 `unresolvedObligationsFor`: 지켜지지 않은 요구를 차례대로, 겹침 없이.
fn obligations(goal: &Value, ledger: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |value: String| {
        let trimmed = value.trim().to_string();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    };
    if let Some(evidence) = non_empty(goal.get("evidence")) {
        push(format!("[source status {}] {evidence}", gstatus(goal)));
    }
    for e in ledger {
        if str_of(e, "goalId") != Some(gid(goal)) {
            continue;
        }
        if str_of(e, "event") == Some("blocker_classified") {
            let classification = non_empty(e.get("classification")).unwrap_or("unclassified");
            if let Some(detail) = non_empty(e.get("evidence")) {
                push(format!("[blocker {classification}] {detail}"));
            }
        }
        if str_of(e, "event") == Some("critic_verdict")
            && let Some(blockers) = e.get("blockers").and_then(Value::as_array)
        {
            for b in blockers.iter().filter_map(Value::as_str) {
                push(format!("[critic blocker] {b}"));
            }
        }
    }
    out
}

/// 원본 `buildSelectionSnapshot`: 제안한 일만 해시한다(고르지 않은 목표의 진행은 들어가지 않는다).
fn selection_snapshot(brief: &str, selected: &[&Value], ledger: &[Value]) -> Value {
    let goals: Vec<Value> = selected
        .iter()
        .map(|goal| {
            let mut record = Map::new();
            for key in ["id", "title", "objective"] {
                if let Some(v) = goal.get(key) {
                    record.insert(key.into(), v.clone());
                }
            }
            record.insert("status".into(), json!(gstatus(goal)));
            record.insert("dependencyGroups".into(), Value::Array(dependency_groups(goal)));
            let obligations_json = serde_json::to_string(&obligations(goal, ledger)).unwrap_or_default();
            json!({"sourceGoalId": gid(goal), "recordSha256": sha256(canonical(&Value::Object(record)).as_bytes()), "obligationsSha256": sha256(obligations_json.as_bytes())})
        })
        .collect();
    let brief_sha = sha256(brief.as_bytes());
    let snapshot_sha = sha256(canonical(&json!({"briefSha256": brief_sha, "goals": goals})).as_bytes());
    json!({"briefSha256": brief_sha, "goals": goals, "snapshotSha256": snapshot_sha})
}

/// 원본 `resolveTargetRepositoryBinding`.
fn resolve_target(cwd: &Path, raw_path: &str, source: &Map<String, Value>) -> Res<Map<String, Value>> {
    let raw = raw_path.trim();
    if raw.is_empty() {
        return Err(err("unsafe_target", "--target-repo is required and must be a real directory path"));
    }
    let resolved = fs::canonicalize(ralplan::normalize(&cwd.join(raw))).map_err(|_| err("unsafe_target", format!("--target-repo does not resolve to an existing directory: {raw}")))?;
    if !resolved.is_dir() {
        return Err(err("unsafe_target", format!("--target-repo is not a directory: {raw}")));
    }
    let target = public_binding(&ralplan::capture_binding(&resolved, Some(&resolved)));
    let target_root = canonical_root(&target, "target")?;
    let source_root = canonical_root(source, "source")?;
    if target_root == source_root {
        return Err(err(
            "unsafe_target",
            format!(
                "--target-repo resolves to the source repository itself ({}). Succession requires a distinct worktree or repository; it is not a rebind of the original run.",
                binding_str(&target, "worktreeRoot").unwrap_or("")
            ),
        ));
    }
    Ok(target)
}

// ───────────────────────────── offer ─────────────────────────────

/// 제안 결과: 작업 id, 제안서·울타리 경로, 기록된 제안서, 이전 작업을 다시 맞췄는지.
struct Offered {
    operation_id: String,
    offer_path: PathBuf,
    fence_path: PathBuf,
    offer: Value,
    reconciled: bool,
}

/// 원본 `offerUltragoalSuccession`: 원천의 개요·목표·장부는 쓰지 않는다.
fn offer(store: &Store, paths: &Paths, target_repo: &str, goal_ids: &[String], statement: &str, authorized_by: &str) -> Res<Offered> {
    if is_placeholder(statement) || is_placeholder(authorized_by) {
        return Err(err(
            "authorization_required",
            format!("Cross-repository succession requires an explicit --authorize statement and --authorized-by identity; {PLACEHOLDER_CORRECTION}."),
        ));
    }
    let plan = read_plan(paths)?.ok_or_else(|| err("source_plan_missing", "No ultragoal plan found in this repository/session; there is nothing to hand to a successor run."))?;
    let Some(plan_binding) = &plan.binding else {
        return Err(err("source_plan_missing", "The source ultragoal plan has no repositoryBinding, so its repository identity cannot be recorded as provenance."));
    };
    require_quiescent(&plan)?;
    let selected = adoptable_selection(&plan, goal_ids)?;
    let source = public_binding(plan_binding);
    let target = resolve_target(&store.cwd, target_repo, &source)?;
    let artifacts = artifact_digests(paths)?.ok_or_else(|| err("source_plan_missing", "The source brief, goals and ledger must all exist before their digests can be recorded as provenance."))?;
    let ledger = read_ledger(paths)?;
    let snapshot = selection_snapshot(&plan.brief, &selected, &ledger);
    let ids: Vec<String> = selected.iter().map(|g| gid(g).to_string()).collect();
    let op = operation_id(&source, &store.session_id, str_of(&snapshot, "snapshotSha256").unwrap_or(""), &target, &ids);
    let fence_file = fence_path(paths);

    if let Some(existing) = read_fence(paths)? {
        if existing.operation_id != op {
            return Err(err(
                "divergent_operation",
                format!(
                    "This session already fenced goals [{}] for succession {} to {}. The requested operation {op} differs, so it is refused rather than resumed. Inspect {}.",
                    existing.selected.join(", "),
                    existing.operation_id,
                    existing.target_root,
                    display(&fence_file)
                ),
            ));
        }
        let recorded = read_bytes(Path::new(&existing.offer_path))?;
        let Some(bytes) = recorded.filter(|b| sha256(b) == existing.offer_sha) else {
            return Err(err("fence_mismatch", format!("The recorded offer for succession {op} is missing or no longer matches the digest in {}.", display(&fence_file))));
        };
        let offer = serde_json::from_slice(&bytes).map_err(|_| gjc_ai::jsc_parse_error(&String::from_utf8_lossy(&bytes)).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".into()))?;
        return Ok(Offered { operation_id: op, offer_path: PathBuf::from(existing.offer_path), fence_path: fence_file, offer, reconciled: true });
    }

    let carried: Vec<Value> = selected
        .iter()
        .map(|goal| {
            let mut c = Map::new();
            c.insert("sourceGoalId".into(), json!(gid(goal)));
            for key in ["title", "objective"] {
                if let Some(v) = goal.get(key) {
                    c.insert(key.into(), v.clone());
                }
            }
            c.insert("sourceStatusAtOffer".into(), json!(gstatus(goal)));
            c.insert("unresolvedObligations".into(), json!(obligations(goal, &ledger)));
            c.insert("dependencyGroups".into(), Value::Array(dependency_groups(goal)));
            Value::Object(c)
        })
        .collect();
    let offer_doc = json!({
        "schema": OFFER_SCHEMA,
        "operationId": op,
        "createdAt": now_iso(),
        "source": {"sessionId": store.session_id, "repository": source, "artifacts": artifacts, "selectionSnapshot": snapshot, "gjcGoalMode": plan.mode},
        "target": {"repository": target},
        "selection": {"goalIds": ids},
        "carryover": {"brief": plan.brief, "goals": carried},
        "authorization": {"statement": statement.trim(), "authorizedBy": authorized_by.trim()},
        "provenanceNotice": PROVENANCE_NOTICE,
    });
    let offer_file = offer_path(paths, &op);
    // 같은 작업의 제안서가 이미 있으면(울타리 전에 멈춘 이전 시도) 기록된 바이트를 그대로 쓴다.
    create_no_clobber(store, &offer_file, &offer_doc, Some("artifact"))?;
    let bytes = read_bytes(&offer_file)?.ok_or_else(|| err("offer_untrusted", format!("Failed to persist the succession offer at {}.", display(&offer_file))))?;
    let fence = json!({
        "schema": FENCE_SCHEMA,
        "operationId": op,
        "createdAt": now_iso(),
        "sourceSessionId": store.session_id,
        "sourceRepository": source,
        "targetRepository": target,
        "selectedGoalIds": ids,
        "sourceArtifacts": artifacts,
        "offerPath": display(&offer_file),
        "offerSha256": sha256(&bytes),
    });
    if !create_no_clobber(store, &fence_file, &fence, Some("state"))? {
        let raced = read_fence(paths)?;
        if raced.is_none_or(|f| f.operation_id != op) {
            return Err(err("divergent_operation", format!("A concurrent succession offer fenced this session for a different operation; {op} is refused.")));
        }
    }
    touch_activity(store, "ultragoal-succession", &fence_file)?;
    let offer = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(Offered { operation_id: op, offer_path: offer_file, fence_path: fence_file, offer, reconciled: false })
}

// ───────────────────────────── adopt ─────────────────────────────

/// 원본 `parseOfferDocument`.
fn parse_offer(bytes: &[u8], path: &str) -> Res<Value> {
    let Some(value) = parse_bytes(bytes) else { return Err(err("offer_untrusted", format!("Succession offer is not valid JSON: {path}"))) };
    if !value.is_object() || str_of(&value, "schema") != Some(OFFER_SCHEMA) {
        return Err(err("offer_untrusted", format!("Succession offer must declare schema {OFFER_SCHEMA}: {path}")));
    }
    let obj = |k: &str| value.get(k).filter(|v| v.is_object());
    let complete = non_empty(value.get("operationId")).is_some()
        && obj("source").is_some()
        && obj("target").is_some()
        && obj("selection").is_some()
        && obj("carryover").is_some()
        && obj("authorization").is_some()
        && non_empty(value.pointer("/source/sessionId")).is_some()
        && value.pointer("/carryover/brief").is_some_and(Value::is_string)
        && value.pointer("/selection/goalIds").is_some_and(Value::is_array)
        && value.pointer("/carryover/goals").is_some_and(Value::is_array)
        && value.pointer("/source/artifacts").is_some_and(Value::is_object);
    if !complete {
        return Err(err("offer_untrusted", format!("Succession offer is structurally incomplete: {path}")));
    }
    let goals = value.pointer("/carryover/goals").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let selected = value.pointer("/selection/goalIds").and_then(Value::as_array).map_or(0, Vec::len);
    if goals.len() != selected || goals.is_empty() {
        return Err(err("offer_untrusted", format!("Succession offer carryover does not cover its own selection: {path}")));
    }
    for goal in goals {
        if !goal.is_object() || non_empty(goal.get("sourceGoalId")).is_none() || non_empty(goal.get("title")).is_none() || non_empty(goal.get("objective")).is_none() {
            return Err(err("offer_untrusted", format!("Succession offer carries a goal without an id, title or objective: {path}")));
        }
        if !goal.get("unresolvedObligations").is_some_and(Value::is_array) {
            return Err(err("offer_untrusted", format!("Succession offer carries a goal without an unresolvedObligations list: {path}")));
        }
    }
    if ralplan::parse_binding(value.pointer("/source/repository").unwrap_or(&Value::Null)).is_err() || ralplan::parse_binding(value.pointer("/target/repository").unwrap_or(&Value::Null)).is_err() {
        return Err(err("offer_untrusted", format!("Succession offer carries an invalid repository binding: {path}")));
    }
    Ok(value)
}

/// 원본 `assertPathUnderRepositoryBinding`: 실제 경로가 묶인 뿌리 아래인지.
fn path_under_root(binding: &Map<String, Value>, target: &Path) -> Result<PathBuf, String> {
    let realpath_or_resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| ralplan::normalize(p));
    let root = realpath_or_resolve(Path::new(binding_str(binding, "worktreeRoot").unwrap_or("")));
    let resolved = realpath_or_resolve(&ralplan::normalize(target));
    let inside = match resolved.strip_prefix(&root) {
        Ok(rel) => !rel.to_string_lossy().starts_with(".."),
        Err(_) => false,
    };
    if inside { Ok(resolved) } else { Err(format!("Path escapes bound repository root: {} (root={})", display(target), display(&root))) }
}

/// 원본 `successorPlanContentDigest`: 판 번호·영수증을 뺀 계획 내용.
fn plan_digest(plan: &Plan) -> String {
    let mut content = super::plan_json(plan);
    for key in ["state_revision", "source_state_revision", "receipt"] {
        content.remove(key);
    }
    sha256(canonical(&Value::Object(content)).as_bytes())
}

fn map_line(goal_map: &[Value]) -> String {
    goal_map.iter().map(|row| format!("{} -> {}", js_str(row.get("sourceGoalId")), js_str(row.get("targetGoalId")))).collect::<Vec<_>>().join(", ")
}

/// 원본 `composeSuccessorObjective`.
fn successor_objective(offer: &Value, carried: &Value, goal_map: &[Value]) -> String {
    let mut lines = vec![
        js_str(carried.get("objective")),
        String::new(),
        format!(
            "## Carried from {} session {} goal {}",
            js_str(offer.pointer("/source/repository/worktreeRoot")),
            js_str(offer.pointer("/source/sessionId")),
            js_str(carried.get("sourceGoalId"))
        ),
        format!("Succession {}.", js_str(offer.get("operationId"))),
        format!("Source status at handoff: {}. {PROVENANCE_NOTICE}", js_str(carried.get("sourceStatusAtOffer"))),
    ];
    let obligations = carried.get("unresolvedObligations").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if !obligations.is_empty() {
        lines.push(String::new());
        lines.push("Unresolved obligations carried forward — these are requirements, not history:".into());
        for o in obligations {
            lines.push(format!("- {}", js_str(Some(o))));
        }
    }
    for group in carried.get("dependencyGroups").and_then(Value::as_array).map_or(&[][..], Vec::as_slice) {
        let mapped = group
            .get("memberSourceGoalIds")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|member| match goal_map.iter().find(|row| row.get("sourceGoalId") == Some(member)) {
                Some(row) => format!("{} -> {}", js_str(Some(member)), js_str(row.get("targetGoalId"))),
                None => format!("{} -> (not adopted)", js_str(Some(member))),
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(String::new());
        lines.push(if str_of(group, "kind") == Some("validation-batch") {
            let closed = group.get("finalSourceGoalId").filter(|f| !matches!(f, Value::Null | Value::Bool(false)) && f.as_str() != Some("")).map_or(String::new(), |f| format!(" The source closed the group on {}.", js_str(Some(f))));
            format!(
                "Validation group {} carried from the source: these goals were validated as one unit and must be re-validated together here. Members {mapped}.{closed}",
                js_str(group.get("groupId"))
            )
        } else {
            format!("Unresolved review-blocker relationship carried from the source: {mapped}. Resolving one without the other leaves the original obligation open.")
        });
        lines.push("The source's own batch metadata and receipts are not carried; this run must establish its own validation.".into());
    }
    lines.join("\n")
}

/// 원본 `composeSuccessorBrief`.
fn successor_brief(offer: &Value, goal_map: &[Value]) -> String {
    let art = |k: &str| js_str(offer.pointer(&format!("/source/artifacts/{k}")));
    [
        format!("# Successor run adopted from {}", js_str(offer.pointer("/source/repository/worktreeRoot"))),
        String::new(),
        format!("Succession: {}", js_str(offer.get("operationId"))),
        format!("Source session: {}", js_str(offer.pointer("/source/sessionId"))),
        format!("Adopted goals: {}", map_line(goal_map)),
        format!("Source digests: goals.json sha256:{}, ledger.jsonl sha256:{}, brief.md sha256:{}", art("goalsSha256"), art("ledgerSha256"), art("briefSha256")),
        format!("Authorized by {}: {}", js_str(offer.pointer("/authorization/authorizedBy")), js_str(offer.pointer("/authorization/statement"))),
        String::new(),
        PROVENANCE_NOTICE.into(),
        "This run starts fresh validation under this repository's own binding.".into(),
        String::new(),
        format!("## Source brief (verbatim, sha256:{})", art("briefSha256")),
        String::new(),
        js_str(offer.pointer("/carryover/brief")),
    ]
    .join("\n")
}

/// 입양 결과.
struct Adopted {
    operation_id: String,
    adoption_path: PathBuf,
    goals_count: usize,
    goal_map: Vec<Value>,
    reconciled: bool,
}

/// 원본 `adoptUltragoalSuccession`: 위조·낡은 제안서, 바뀐 원천, 없는 울타리, 다른 대상, 차 있는 대상,
/// 겹치는 입양을 모두 거절한다. 재시도는 기록된 같은 작업만 다시 맞춘다.
fn adopt(store: &Store, paths: &Paths, offer_arg: &str, mode: Option<&str>) -> Res<Adopted> {
    let declared = ralplan::normalize(&store.cwd.join(offer_arg.trim()));
    let declared_s = display(&declared);
    let initial = read_bytes(&declared)?.ok_or_else(|| err("offer_untrusted", format!("No succession offer found at {declared_s}")))?;
    let declared_offer = parse_offer(&initial, &declared_s)?;
    let source = ralplan::parse_binding(declared_offer.pointer("/source/repository").unwrap_or(&Value::Null))?;
    let resolved = path_under_root(&source, &declared).map_err(|e| {
        err(
            "offer_path_escape",
            format!("The succession offer at {declared_s} resolves outside the source repository it names ({}): {e}", binding_str(&source, "worktreeRoot").unwrap_or("")),
        )
    })?;
    let resolved_s = display(&resolved);
    let bytes = read_bytes(&resolved)?.ok_or_else(|| err("offer_untrusted", format!("No succession offer found at {resolved_s}")))?;
    let offer = parse_offer(&bytes, &resolved_s)?;
    let offer_sha = sha256(&bytes);
    let op = js_str(offer.get("operationId"));
    let source_session = js_str(offer.pointer("/source/sessionId"));
    let goal_ids: Vec<String> = offer.pointer("/selection/goalIds").and_then(Value::as_array).map(|a| a.iter().map(|v| js_str(Some(v))).collect()).unwrap_or_default();

    // 구조 봉인: 기록된 지문이 제안서 자신의 내용에서 나와야 한다.
    let target_declared = ralplan::parse_binding(offer.pointer("/target/repository").unwrap_or(&Value::Null))?;
    let recomputed = operation_id(&source, &source_session, &js_str(offer.pointer("/source/selectionSnapshot/snapshotSha256")), &target_declared, &goal_ids);
    if recomputed != op {
        return Err(err("offer_untrusted", format!("Succession offer {resolved_s} declares operation {op} but its own contents derive {recomputed}.")));
    }

    let source_root = PathBuf::from(binding_str(&source, "worktreeRoot").unwrap_or(""));
    let (_, source_paths) = paths_at(&source_root, &source_session);
    let fence_file = fence_path(&source_paths);
    let Some(fence) = read_fence(&source_paths)? else {
        return Err(err(
            "fence_missing",
            format!(
                "The source run has no outgoing ownership fence at {}. An offer document alone never authorizes adoption: without the fence the source may still own the selected goals.",
                display(&fence_file)
            ),
        ));
    };
    if fence.operation_id != op {
        return Err(err("fence_mismatch", format!("The source fence records succession {}, not {op}.", fence.operation_id)));
    }
    if fence.offer_sha != offer_sha {
        return Err(err(
            "offer_untrusted",
            format!("Succession offer bytes at {resolved_s} do not match the digest recorded in the source fence ({}). The offer has been altered since it was recorded.", fence.offer_sha),
        ));
    }

    // 무결성 증거는 제안한 일에만: 고른 목표의 기록·요구와 개요.
    let current = artifact_digests(&source_paths)?;
    let source_plan = read_plan(&source_paths)?;
    let (Some(current), Some(source_plan)) = (current, source_plan) else {
        return Err(err("source_changed", format!("The source brief, goals or ledger is no longer readable under {}.", display(&source_root))));
    };
    let still: Vec<Option<&Value>> = goal_ids.iter().map(|id| source_plan.goals.iter().find(|g| gid(g) == id)).collect();
    if still.iter().any(Option::is_none) {
        return Err(err("source_changed", format!("The source plan no longer contains every offered goal [{}].", goal_ids.join(", "))));
    }
    let still: Vec<&Value> = still.into_iter().flatten().collect();
    let source_ledger = read_ledger(&source_paths)?;
    let snapshot_now = selection_snapshot(&source_plan.brief, &still, &source_ledger);
    if snapshot_now.get("snapshotSha256") != offer.pointer("/source/selectionSnapshot/snapshotSha256") {
        return Err(err(
            "source_changed",
            "The offered work itself changed after the succession offer was recorded (the source brief, or a selected goal's record or unresolved obligations), so the carryover is no longer a truthful account of it. Record a fresh offer from the current source state.",
        ));
    }
    let mut drift = Vec::new();
    if current.get("goalsSha256") != offer.pointer("/source/artifacts/goalsSha256") {
        drift.push("goals.json");
    }
    if current.get("ledgerSha256") != offer.pointer("/source/artifacts/ledgerSha256") {
        drift.push("ledger.jsonl");
    }

    let target_actual = public_binding(&ralplan::capture_binding(&store.cwd, Some(&store.cwd)));
    let actual_root = binding_str(&target_actual, "worktreeRoot").unwrap_or("").to_string();
    let declared_root = binding_str(&target_declared, "worktreeRoot").unwrap_or("").to_string();
    if !ralplan::bindings_match(&target_actual, &target_declared) {
        return Err(err(
            "target_mismatch",
            format!("This repository ({actual_root}) is not the target the succession offer names ({declared_root}). Adopt from the named target repository."),
        ));
    }
    if resolve_str(&actual_root) != resolve_str(&declared_root) {
        return Err(err(
            "target_mismatch",
            format!(
                "This worktree ({actual_root}) shares a repository with the named target ({declared_root}) but is not that worktree. Linked worktrees keep separate .gjc state, so adoption is pinned to the exact worktree the offer named."
            ),
        ));
    }
    if canonical_root(&target_actual, "target")? == canonical_root(&source, "source")? {
        return Err(err("unsafe_target", "Refusing to adopt a succession offer into its own source repository."));
    }

    publish(store, paths, Publication { offer: &offer, op: &op, offer_sha: &offer_sha, offer_path: &resolved_s, fence_path: &fence_file, source: &source, target: &target_actual, current: &current, drift: &drift, mode })
}

/// 원본 `AdoptionPublicationContext`.
struct Publication<'a> {
    offer: &'a Value,
    op: &'a str,
    offer_sha: &'a str,
    offer_path: &'a str,
    fence_path: &'a Path,
    source: &'a Map<String, Value>,
    target: &'a Map<String, Value>,
    current: &'a Value,
    drift: &'a [&'a str],
    mode: Option<&'a str>,
}

/// 원본 `publishAdoptionUnderTargetOwnership`.
fn publish(store: &Store, paths: &Paths, p: Publication) -> Res<Adopted> {
    let adoption_file = adoption_path(paths);
    let claim_file = claim_path(&store.cwd, p.op);
    let own = read_adoption(paths)?;
    if let Some(own) = &own
        && js_str(own.get("operationId")) != p.op
    {
        return Err(err(
            "duplicate_adoption",
            format!(
                "This session already recorded succession {}; adopting {} on top of it is refused rather than resumed. Inspect {}.",
                js_str(own.get("operationId")),
                p.op,
                display(&adoption_file)
            ),
        ));
    }
    let carried = p.offer.pointer("/carryover/goals").and_then(Value::as_array).cloned().unwrap_or_default();
    let goal_map: Vec<Value> = carried.iter().enumerate().map(|(i, c)| json!({"sourceGoalId": c.get("sourceGoalId"), "targetGoalId": format!("G{:03}", i + 1)})).collect();

    // 저장소 전체 배타: 훑어보고 쓰기가 아니라 O_EXCL 하나로.
    let target_root = resolve_str(binding_str(p.target, "worktreeRoot").unwrap_or(""));
    let repository_claim = json!({
        "schema": CLAIM_SCHEMA,
        "operationId": p.op,
        "targetSessionId": store.session_id,
        "targetWorktreeRoot": target_root,
        "targetCommonDir": binding_str(p.target, "commonDir").map_or(Value::Null, |c| json!(resolve_str(c))),
        "claimedAt": now_iso(),
    });
    if !create_no_clobber(store, &claim_file, &repository_claim, Some("state"))? {
        let held = read_json_or_null(&claim_file)?;
        let held_session = held.as_ref().filter(|h| h.is_object() && str_of(h, "schema") == Some(CLAIM_SCHEMA)).and_then(|h| non_empty(h.get("targetSessionId")));
        if held_session != Some(store.session_id.as_str()) {
            return Err(err(
                "duplicate_adoption",
                format!(
                    "Succession {} is already claimed in this repository by session {} ({}). One operation has exactly one execution owner.",
                    p.op,
                    held_session.unwrap_or("(unreadable)"),
                    display(&claim_file)
                ),
            ));
        }
    }

    let now = now_iso();
    let planned_at = own.as_ref().and_then(|o| o.get("plannedAt")).filter(|v| !v.is_null()).map_or_else(|| now.clone(), |v| js_str(Some(v)));
    let mut plan = Plan {
        brief: successor_brief(p.offer, &goal_map),
        mode: p.mode.unwrap_or("aggregate").to_string(),
        objective: DEFAULT_ULTRAGOAL_OBJECTIVE.to_string(),
        aliases: None,
        created_at: planned_at.clone(),
        updated_at: planned_at.clone(),
        goals: carried
            .iter()
            .zip(&goal_map)
            .map(|(c, row)| {
                json!({"id": row["targetGoalId"], "title": c.get("title"), "objective": successor_objective(p.offer, c, &goal_map), "status": "pending", "createdAt": planned_at, "updatedAt": planned_at})
            })
            .collect(),
        binding: Some(p.target.clone()),
        revision: None,
    };
    let expected = plan_digest(&plan);

    if let Some(own) = own.as_ref().filter(|o| str_of(o, "status") == Some("published")) {
        // 발행된 계획이 사라졌으면 다시 만들지 않는다: 일부러 지운 실행을 되살리지 않는다.
        let Some(published) = read_plan(paths)? else {
            return Err(err(
                "published_plan_missing",
                format!(
                    "Succession {} is recorded as published for this session, but its plan at {} is gone. Refusing to reconstruct it: adopt into a fresh session, or restore the plan, so an intentionally cleared run is never resurrected.",
                    p.op,
                    display(&paths.goals)
                ),
            ));
        };
        let goal_map = own.get("goalMap").and_then(Value::as_array).cloned().unwrap_or_default();
        return Ok(Adopted { operation_id: p.op.to_string(), adoption_path: adoption_file, goals_count: published.goals.len(), goal_map, reconciled: true });
    }

    // 같은 작업 id의 대기 기록도 덮어쓸 권한은 아니다: 이 작업이 쓰려던 바로 그 계획만 이어 받는다.
    if let Some(existing) = read_plan(paths)? {
        let Some(own) = &own else {
            return Err(err(
                "target_occupied",
                format!("This repository/session already has an ultragoal plan at {}. Adopt into a fresh session so the successor run cannot overwrite unrelated work.", display(&paths.goals)),
            ));
        };
        let wanted = own.get("expectedPlanDigest").filter(|v| !v.is_null()).map_or_else(|| expected.clone(), |v| js_str(Some(v)));
        if plan_digest(&existing) != wanted {
            return Err(err(
                "publication_conflict",
                format!(
                    "Succession {} has an unpublished claim for this session, but the plan at {} is not the plan this operation was going to write. Refusing to overwrite it: a matching operation id is not authority over unrelated target work.",
                    p.op,
                    display(&paths.goals)
                ),
            ));
        }
    }

    let claimed_at = own.as_ref().and_then(|o| o.get("claimedAt")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(now));
    let mut claim = json!({
        "schema": ADOPTION_SCHEMA,
        "operationId": p.op,
        "status": "pending",
        "claimedAt": claimed_at,
        "targetSessionId": store.session_id,
        "targetRepository": p.target,
        "source": {
            "sessionId": p.offer.pointer("/source/sessionId"),
            "repository": p.source,
            "artifacts": p.offer.pointer("/source/artifacts"),
            "artifactsAtAdoption": p.current,
            "unselectedDrift": p.drift,
            "verifiedAt": now,
        },
        "goalMap": goal_map,
        "expectedPlanDigest": expected,
        "plannedAt": planned_at,
        "offerPath": p.offer_path,
        "offerSha256": p.offer_sha,
        "fencePath": display(p.fence_path),
        "claimPath": display(&claim_file),
        "authorization": p.offer.get("authorization"),
        "provenanceNotice": PROVENANCE_NOTICE,
    });

    // 원본 `beginWorkflowTransactionJournal`: 발행하는 동안만 남는 기록.
    let journal = store.state_dir().join("transactions").join(format!("{}.json", encode_session(p.op)));
    let journal_doc = json!({"version": 1, "mutation_id": p.op, "status": "pending", "created_at": now, "updated_at": now, "callee": "ultragoal", "paths": [display(&adoption_file), display(&paths.goals)], "steps": []});
    create_no_clobber(store, &journal, &journal_doc, None)?;

    if own.is_none() && !create_no_clobber(store, &adoption_file, &claim, Some("state"))? {
        let raced = read_adoption(paths)?;
        if raced.is_none_or(|r| js_str(r.get("operationId")) != p.op) {
            return Err(err("duplicate_adoption", format!("A concurrent adoption claimed this session for a different operation; {} is refused.", p.op)));
        }
    }

    write_plan(store, paths, &mut plan)?;
    append_adopted_event(store, paths, &p, &goal_map, &now)?;

    if let Some(m) = claim.as_object_mut() {
        m.insert("status".into(), json!("published"));
        m.insert("publishedAt".into(), json!(now_iso()));
    }
    write_json(&adoption_file, &claim).map_err(|e| e.to_string())?;
    audit(store, "state", "write", &adoption_file);
    let _ = fs::remove_file(&journal);

    Ok(Adopted { operation_id: p.op.to_string(), adoption_path: adoption_file, goals_count: plan.goals.len(), goal_map, reconciled: own.is_some() })
}

/// 원본 `appendJsonlIdempotent`(열쇠: 같은 작업의 `succession_adopted`).
fn append_adopted_event(store: &Store, paths: &Paths, p: &Publication, goal_map: &[Value], now: &str) -> Res<()> {
    let existing = match fs::read_to_string(&paths.ledger) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let duplicate = existing.lines().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok()).any(|e| str_of(&e, "event") == Some(ADOPTED_EVENT) && js_str(e.get("operationId")) == p.op);
    if duplicate {
        return Ok(());
    }
    let entry = json!({
        "eventId": format!("succession-{}", p.op),
        "event": ADOPTED_EVENT,
        "operationId": p.op,
        "sourceRepository": binding_str(p.source, "worktreeRoot"),
        "sourceSessionId": p.offer.pointer("/source/sessionId"),
        "sourceArtifacts": p.offer.pointer("/source/artifacts"),
        "goalMap": goal_map,
        "authorizedBy": p.offer.pointer("/authorization/authorizedBy"),
        "timestamp": now,
    });
    fs::create_dir_all(&paths.dir).map_err(|e| e.to_string())?;
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&paths.ledger).map_err(|e| e.to_string())?;
    writeln!(f, "{}", compact(&entry)).map_err(|e| e.to_string())?;
    audit(store, "ledger", "append", &paths.ledger);
    Ok(())
}

// ───────────────────────────── status·CLI ─────────────────────────────

/// 원본 `renderSuccessionStatus`.
fn status(store: &Store, paths: &Paths, json_out: bool) -> Res<String> {
    let fence = read_fence(paths)?;
    let adoption = read_adoption(paths)?;
    if json_out {
        let mut m = Map::new();
        m.insert("session_id".into(), json!(store.session_id));
        m.insert("fenced".into(), json!(fence.is_some()));
        let op = fence.as_ref().map(|f| json!(f.operation_id)).or_else(|| adoption.as_ref().and_then(|a| a.get("operationId")).cloned());
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        };
        put("operation_id", op);
        put("selected_goal_ids", fence.as_ref().map(|f| json!(f.selected)));
        put("target_repository", fence.as_ref().map(|f| json!(f.target_root)));
        put("fence_path", fence.as_ref().map(|_| json!(display(&fence_path(paths)))));
        put("offer_path", fence.as_ref().map(|f| json!(f.offer_path)));
        put("adopted", Some(json!(adoption.is_some())));
        put("adoption_status", adoption.as_ref().and_then(|a| a.get("status")).cloned());
        put("adoption_source_repository", adoption.as_ref().and_then(|a| a.pointer("/source/repository/worktreeRoot")).cloned());
        put("adoption_goal_map", adoption.as_ref().and_then(|a| a.get("goalMap")).cloned());
        return Ok(pretty(&Value::Object(m)));
    }
    let first = match &fence {
        Some(f) => format!("Outgoing fence: succession {} handed [{}] to {}.", f.operation_id, f.selected.join(", "), f.target_root),
        None => "Outgoing fence: none. This session owns every goal in its plan.".into(),
    };
    let second = match &adoption {
        Some(a) => format!(
            "Adoption: {} succession {} from {} session {}.",
            js_str(a.get("status")),
            js_str(a.get("operationId")),
            js_str(a.pointer("/source/repository/worktreeRoot")),
            js_str(a.pointer("/source/sessionId"))
        ),
        None => "Adoption: none. This session's plan was not adopted from another repository.".into(),
    };
    Ok(format!("{first}\n{second}\n"))
}

/// 원본 `flagValues`: `-`로 시작하는 값은 건너뛴다.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag
            && let Some(v) = args.get(i + 1).filter(|v| !v.starts_with('-'))
        {
            out.push(v.clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// 원본 `runUltragoalSuccessionCommand`.
pub(super) fn run(store: &Store, paths: &Paths, args: &[String]) -> Result<String, Stop> {
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let json_out = has_flag(args, "--json");
    match positional.get(1).map(|s| s.as_str()) {
        Some("status") => Ok(status(store, paths, json_out)?),
        Some("offer") => {
            let _lock = super::super::state_lock::hold(&paths.goals)?;
            let r = offer(store, paths, flag_value(args, "--target-repo").unwrap_or(""), &flag_values(args, "--goal-id"), flag_value(args, "--authorize").unwrap_or(""), flag_value(args, "--authorized-by").unwrap_or(""))?;
            let ids: Vec<String> = r.offer.pointer("/selection/goalIds").and_then(Value::as_array).map(|a| a.iter().map(|v| js_str(Some(v))).collect()).unwrap_or_default();
            let target = r.offer.pointer("/target/repository/worktreeRoot").cloned().unwrap_or(Value::Null);
            Ok(if json_out {
                receipt_line(json!({"ok": true, "operation_id": r.operation_id, "offer_path": display(&r.offer_path), "fence_path": display(&r.fence_path), "selected_goal_ids": r.offer.pointer("/selection/goalIds"), "target_repository": target, "reconciled": r.reconciled}))
            } else {
                format!(
                    "{} succession {}: [{}] fenced for {}.\nOffer: {}\nFence: {}\n",
                    if r.reconciled { "Reconciled existing" } else { "Recorded" },
                    r.operation_id,
                    ids.join(", "),
                    js_str(Some(&target)),
                    display(&r.offer_path),
                    display(&r.fence_path)
                )
            })
        }
        Some("adopt") => {
            let _lock = super::super::state_lock::hold(&paths.goals)?;
            let mode = flag_value(args, "--gjc-goal-mode").filter(|m| *m == "per-story" || *m == "aggregate");
            let r = adopt(store, paths, flag_value(args, "--offer").unwrap_or(""), mode)?;
            Ok(if json_out {
                receipt_line(json!({"ok": true, "operation_id": r.operation_id, "adoption_path": display(&r.adoption_path), "goal_map": r.goal_map, "goals_count": r.goals_count, "reconciled": r.reconciled}))
            } else {
                format!(
                    "{} succession {} with {} goal{}: {}.\nAdoption record: {}\n",
                    if r.reconciled { "Reconciled" } else { "Adopted" },
                    r.operation_id,
                    r.goals_count,
                    if r.goals_count == 1 { "" } else { "s" },
                    map_line(&r.goal_map),
                    display(&r.adoption_path)
                )
            })
        }
        other => Err(Stop::Fail(format!("Unknown gjc ultragoal succession subcommand: {}; supported: offer, adopt, status", other.unwrap_or("(missing)")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 값_플래그는_대시로_시작하는_값을_건너뛴다() {
        let a: Vec<String> = ["--goal-id", "G1", "--goal-id", "--json", "--goal-id", "G2"].iter().map(|s| s.to_string()).collect();
        assert_eq!(flag_values(&a, "--goal-id"), vec!["G1", "G2"]);
    }

    #[test]
    fn 남은_요구는_다듬고_겹침을_뺀다() {
        let goal = json!({"id": "G1", "status": "failed", "evidence": " broke "});
        let ledger = vec![
            json!({"event": "blocker_classified", "goalId": "G1", "evidence": "needs db"}),
            json!({"event": "critic_verdict", "goalId": "G1", "blockers": ["x", 3, "x"]}),
            json!({"event": "blocker_classified", "goalId": "G2", "evidence": "other"}),
        ];
        assert_eq!(obligations(&goal, &ledger), vec!["[source status failed]  broke", "[blocker unclassified] needs db", "[critic blocker] x"]);
    }

    #[test]
    fn 검토_막힘은_두_목표_묶음으로_넘어간다() {
        let goal = json!({"id": "G2", "steering": {"kind": "review_blocker", "blockedGoalId": "G1"}, "validationBatch": {"batchId": "b", "memberIds": ["G2"]}});
        let groups = dependency_groups(&goal);
        assert_eq!(groups[0], json!({"kind": "validation-batch", "groupId": "b", "memberSourceGoalIds": ["G2"]}));
        assert_eq!(groups[1], json!({"kind": "review-blocker", "groupId": "G2->G1", "memberSourceGoalIds": ["G2", "G1"]}));
    }
}
