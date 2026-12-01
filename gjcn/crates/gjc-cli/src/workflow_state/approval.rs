//! 실행 승인·핸드오프 증거 검증(원본 `state-runtime.ts`의 `verifiedRalplanFinalEvidence`·`executionApprovalLineage`·
//! `assertNonCrystalApprovalCurrent`·`hasDurableRalplanPlanningStuck`).
//!
//! 일반 계보의 사용자 승인 기록(`<stage>-ordinary-execution-approval.json`)은 질문 도구가 대화 기록의 경계(transcript boundary)와
//! 함께 남기고(`exec_approval`), 여기서는 그 기록을 소비·확인한다. 결정화 계보의 승인 기록·소비·계보 확인은 `di_approval`이 맡는다.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::maint::{physical, warn_out_of_band};
use super::{Store, di_approval, exec_approval, text};

const MAX_INDEX_BYTES: u64 = 1024 * 1024;
pub(super) const LINEAGE: &str = "execution handoff cannot authenticate Deep Interview approval lineage";

/// 검증된 ralplan 최종 계획 증거(`VerifiedRalplanFinalEvidence`).
pub(super) struct FinalEvidence {
    pub(super) run_id: String,
    pub(super) final_path: PathBuf,
    pub(super) final_sha256: String,
    /// 상태 판 번호(`existingStateRevision`).
    pub(super) state_revision: f64,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn same_identity(recorded: &str, expected: &Path) -> bool {
    !recorded.is_empty() && (Path::new(recorded) == expected || physical(Path::new(recorded)) == physical(expected))
}

fn safe_component(v: &str) -> bool {
    let t = v.trim();
    !t.is_empty() && t != "." && t != ".." && !t.contains(['/', '\\'])
}

fn plans_run_dir(store: &Store, run_id: &str) -> PathBuf {
    store.state_dir().parent().unwrap_or(&store.cwd).join("plans").join("ralplan").join(run_id)
}

/// 크기 상한이 있는 텍스트 읽기: 없으면 `Ok(None)`, 상한을 넘으면 오류.
fn bounded_text(path: &Path) -> Result<Option<String>, ()> {
    match fs::metadata(path) {
        Ok(m) if m.len() > MAX_INDEX_BYTES => Err(()),
        Ok(_) => fs::read_to_string(path).map(Some).map_err(|_| ()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// 계획이 막혔는가(`hasDurableRalplanPlanningStuck`): 상태 표지, 입장 결정, 색인 줄.
pub(super) fn planning_stuck(store: &Store, state: &Value) -> bool {
    if state.get("planning_stuck").is_some_and(Value::is_object) {
        return true;
    }
    let admission = state.get("auto_handoff").filter(|v| v.is_object());
    if admission.and_then(|a| a.get("degradationReason")).and_then(Value::as_str) == Some("planning_stuck") {
        return true;
    }
    let run = state.get("run_id").and_then(Value::as_str).map_or("", str::trim);
    if run.is_empty() {
        return false;
    }
    if !safe_component(run) {
        return true;
    }
    match bounded_text(&plans_run_dir(store, run).join("index.jsonl")) {
        Ok(None) => false,
        Ok(Some(t)) => t.lines().filter(|l| !l.trim().is_empty()).any(|l| match serde_json::from_str::<Value>(l) {
            Ok(row) => row.is_object() && (row.get("planning_stuck") == Some(&Value::Bool(true)) || row.get("event").and_then(Value::as_str) == Some("planning_stuck")),
            Err(_) => true,
        }),
        Err(()) => true,
    }
}

/// `verifiedRalplanFinalEvidence`: 영수증·체크섬·색인·최종 산출물 해시가 모두 맞아야 증거가 선다.
pub(super) fn final_evidence(store: &Store, state: &Value) -> Option<FinalEvidence> {
    if state.get("final_publication_pending").is_some_and(Value::is_object) {
        return None;
    }
    let run_id = state.get("run_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_string();
    if !safe_component(&run_id) {
        return None;
    }
    let admission = state.get("auto_handoff").filter(|v| v.is_object())?;
    if !admission.get("effectiveTarget").is_some_and(Value::is_string) || admission.get("degradationReason").and_then(Value::as_str) == Some("planning_stuck") || !admission.get("source").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
        return None;
    }
    let ralplan_path = store.mode_path("ralplan");
    let receipt = state.get("receipt").filter(|r| r.get("version") == Some(&Value::from(1)) && r.get("skill").and_then(Value::as_str) == Some("ralplan"));
    let checksum = receipt.and_then(|r| r.get("content_sha256")).filter(|c| c.is_object());
    let marker = state.get("final_admission_phase_transition").filter(|v| v.is_object());
    let owner = receipt.and_then(|r| r.get("owner")).and_then(Value::as_str);
    let command = receipt.and_then(|r| r.get("command")).and_then(Value::as_str);
    let phase_transition = marker.is_some() && text(state, "current_phase") == "handoff" && owner == Some("gjc-state-cli") && matches!(command, Some("gjc state ralplan write" | "gjc state ralplan handoff --to ultragoal"));
    let checksum_ok = checksum.is_some_and(|c| {
        c.get("algorithm").and_then(Value::as_str) == Some("sha256")
            && c.get("value").and_then(Value::as_str).is_some_and(is_hex64)
            && c.get("covered_path").and_then(Value::as_str).is_some_and(|p| same_identity(p, &ralplan_path))
            && c.get("computed_at").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
    });
    if (!phase_transition && (owner != Some("gjc-runtime") || command != Some("gjc ralplan final-admission"))) || !checksum_ok {
        return None;
    }
    if warn_out_of_band(store, "ralplan", &ralplan_path, false).is_some() {
        return None;
    }
    let run_dir = plans_run_dir(store, &run_id);
    let index = bounded_text(&run_dir.join("index.jsonl")).ok()??;
    let mut final_row: Option<Value> = None;
    let mut stuck = false;
    for line in index.lines().filter(|l| !l.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).ok()?;
        if !row.is_object() {
            return None;
        }
        if row.get("stage").and_then(Value::as_str) == Some("final") {
            final_row = Some(row.clone());
        }
        if row.get("planning_stuck") == Some(&Value::Bool(true)) || row.get("event").and_then(Value::as_str) == Some("planning_stuck") {
            stuck = true;
        }
    }
    if stuck || state.get("planning_stuck").is_some_and(Value::is_object) {
        return None;
    }
    let row = final_row?;
    let indexed = row.get("auto_handoff").filter(|v| v.is_object())?;
    if ["configuredTarget", "effectiveTarget", "degradationReason", "source"].iter().any(|k| indexed.get(*k) != admission.get(*k)) {
        return None;
    }
    let sha = row.get("sha256").and_then(Value::as_str).filter(|s| is_hex64(s))?.to_string();
    let artifact = PathBuf::from(row.get("path").and_then(Value::as_str)?);
    let artifact = if artifact.is_absolute() { artifact } else { std::env::current_dir().ok()?.join(artifact) };
    if !physical(&artifact).strip_prefix(physical(&run_dir)).is_ok_and(|r| !r.as_os_str().is_empty()) {
        return None;
    }
    if sha256_hex(&fs::read(&artifact).ok()?) != sha {
        return None;
    }
    if let Some(m) = marker {
        let admission_hash = sha256_hex(serde_json::to_string(admission).ok()?.as_bytes());
        if m.get("run_id").and_then(Value::as_str) != Some(run_id.as_str()) || !m.get("final_path").and_then(Value::as_str).is_some_and(|p| same_identity(p, &artifact)) || m.get("final_sha256").and_then(Value::as_str) != Some(sha.as_str()) || m.get("auto_handoff_sha256").and_then(Value::as_str) != Some(admission_hash.as_str()) {
            return None;
        }
    }
    let revision = state.get("state_revision").and_then(Value::as_f64).unwrap_or(0.0);
    (revision >= 0.0 && revision.fract() == 0.0 && revision <= 9_007_199_254_740_991.0).then_some(FinalEvidence { run_id, final_path: artifact, final_sha256: sha, state_revision: revision })
}

/// 자동 승인으로 ultragoal 입장이 허가된 상태인가(`hasSanctionedRalplanFinalAdmissionForHandoff`).
pub(super) fn sanctioned_admission(store: &Store) -> bool {
    let Some(state) = store.read_mode("ralplan") else { return false };
    let admission = state.get("auto_handoff");
    admission.and_then(|a| a.get("effectiveTarget")).and_then(Value::as_str) == Some("ultragoal") && admission.and_then(|a| a.get("degradationReason")).is_some_and(Value::is_null) && final_evidence(store, &state).is_some()
}

#[derive(PartialEq, Eq)]
pub(super) enum Lineage {
    Crystal,
    Ordinary,
}

/// 소비된 일반 승인이 지금 게시물과 대화 기록에 맞는가(`assertNonCrystalApprovalCurrent(..., "consumed")`).
fn assert_non_crystal_current(store: &Store, stage: &str) -> Result<(), String> {
    exec_approval::assert_current(store, stage, exec_approval::Status::Consumed).map(|_| ())
}

/// 심화 면접 → `callee` 핸드오프가 감사 기록에 있는가(`hasAuditedDeepInterviewHandoff`): 색인 파일과 `audit.jsonl`에서 같은 변경 번호의 기록을 찾는다.
pub(super) fn audited_handoff(store: &Store, callee: &str, handoff_at: &str) -> bool {
    let want = format!("deep-interview:handoff:{callee}:{handoff_at}");
    let matches = |v: &Value| v.get("mutation_id").and_then(Value::as_str) == Some(want.as_str()) && v.get("verb").and_then(Value::as_str) == Some("handoff") && v.get("paths").is_some_and(Value::is_array);
    let index = fs::read_to_string(store.state_dir().join(format!("deep-interview-handoff-{callee}-audit.json"))).unwrap_or_default();
    let log = fs::read_to_string(store.state_dir().join("audit.jsonl")).unwrap_or_default();
    serde_json::from_str::<Value>(&index).is_ok_and(|v| matches(&v)) || index.lines().chain(log.lines()).filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|v| matches(&v))
}

/// `hasCurrentDeepInterviewHandoff`.
pub(super) fn current_di_handoff(store: &Store, callee: &str, state: &Value) -> Result<bool, String> {
    let at = state.get("upstream_handoff_at").or_else(|| state.get("handoff_at"));
    if state.get("handoff_from").is_none() && state.get("upstream_handoff_at").is_none() && (at.is_none() || state.get("handoff_to").is_some()) {
        return Ok(false);
    }
    let Some(at) = at.and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else { return Err(LINEAGE.into()) };
    if audited_handoff(store, callee, at) {
        return Ok(true);
    }
    Err(format!("{LINEAGE}: no handoff audit record for deep-interview:handoff:{callee}:{at}"))
}

/// `executionApprovalLineage`.
pub(super) fn approval_lineage(store: &Store, stage: &str) -> Result<Lineage, String> {
    let current = store.read_mode(stage).filter(Value::is_object).ok_or("execution approval requires valid workflow state")?;
    if warn_out_of_band(store, stage, &store.mode_path(stage), false).is_some() {
        return Err("execution approval refuses tampered workflow state".into());
    }
    let mut interview = current.clone();
    if stage == "ralplan" {
        if current.get("handoff_from").is_some_and(|u| !matches!(u.as_str(), Some("") | Some("deep-interview")) || !u.is_string()) {
            return Err("execution approval has unsupported upstream lineage".into());
        }
        if !current_di_handoff(store, "ralplan", &current)? {
            return Ok(Lineage::Ordinary);
        }
        let upstream = store.read_mode("deep-interview").filter(Value::is_object).ok_or("execution approval upstream state is unavailable")?;
        if warn_out_of_band(store, "deep-interview", &store.mode_path("deep-interview"), false).is_some() {
            return Err("execution approval refuses tampered upstream state".into());
        }
        let at = current.get("upstream_handoff_at").or_else(|| current.get("handoff_at"));
        if upstream.get("active") != Some(&Value::Bool(false)) || text(&upstream, "current_phase") != "handoff" || upstream.get("handoff_to").and_then(Value::as_str) != Some(stage) || upstream.get("handoff_at") != at {
            return Err("execution approval cannot authenticate Deep Interview approval lineage".into());
        }
        interview = upstream;
    }
    let crystal = interview.pointer("/state/crystal").is_some() || interview.pointer("/receipt/command").and_then(Value::as_str) == Some("gjc deep-interview crystallize");
    Ok(if crystal { Lineage::Crystal } else { Lineage::Ordinary })
}

/// `gjc state <skill> approve-execution`.
pub(super) fn approve_execution(store: &Store, skill: &str) -> Result<String, String> {
    if !matches!(skill, "deep-interview" | "ralplan") {
        return Err("approve-execution requires --mode deep-interview or ralplan".into());
    }
    if approval_lineage(store, skill)? == Lineage::Ordinary {
        return exec_approval::consume(store, skill);
    }
    if skill != "deep-interview" {
        return Err("approve-execution requires --mode deep-interview".into());
    }
    let envelope = store.read_mode("deep-interview").filter(Value::is_object).ok_or("approve-execution requires valid active deep-interview state")?;
    if envelope.get("version") != Some(&Value::from(2)) {
        return Err("approve-execution requires current deep-interview state version".into());
    }
    let active = envelope.get("active") == Some(&Value::Bool(true));
    let ralplan_approval = envelope.get("active") == Some(&Value::Bool(false)) && envelope.get("handoff_to").and_then(Value::as_str) == Some("ralplan") && envelope.get("handoff_at").and_then(Value::as_str).is_some_and(|at| audited_handoff(store, "ralplan", at));
    if !active && !ralplan_approval {
        return Err("approve-execution requires active or Ralplan-handed-off deep-interview state".into());
    }
    if text(&envelope, "current_phase") != "handoff" {
        return Err("approve-execution requires deep-interview current_phase handoff".into());
    }
    let normalized = super::di_stage::normalize(envelope.as_object().unwrap_or(&serde_json::Map::new()));
    di_approval::approve(store, normalized, ralplan_approval)
}

/// ralplan → ultragoal 핸드오프의 사전 검증(`handleHandoffUnlocked`의 해당 구간).
pub(super) fn ralplan_to_ultragoal(store: &Store, caller: &Value) -> Result<(), String> {
    if planning_stuck(store, caller) {
        return Err("planning-stuck Ralplan is terminal and cannot hand off".into());
    }
    if final_evidence(store, caller).is_none() {
        return Err("Ralplan execution handoff requires non-stuck verified final plan evidence".into());
    }
    let lineage = approval_lineage(store, "ralplan")?;
    if lineage == Lineage::Ordinary && !sanctioned_admission(store) {
        assert_non_crystal_current(store, "ralplan")?;
    }
    di_approval::execution_lineage(store, "ralplan", caller)
}

/// `assertDeepInterviewExecutionLineage`(ralplan 호출자)가 통과하는가(일반 상태 쓰기의 final → handoff 허가).
pub(super) fn ralplan_lineage_clear(store: &Store, caller: &Value) -> bool {
    di_approval::execution_lineage(store, "ralplan", caller).is_ok()
}

/// 심화 면접·ralplan이 아닌 호출자 → ultragoal 핸드오프의 계보 검사(`assertDeepInterviewExecutionLineage`).
pub(super) fn execution_lineage(store: &Store, caller: &str, existing: &Value) -> Result<(), String> {
    di_approval::execution_lineage(store, caller, existing)
}

/// 심화 면접 → ultragoal 핸드오프의 사전 검증.
pub(super) fn deep_interview_to_ultragoal(store: &Store, caller: &Value) -> Result<(), String> {
    let exact_recovery = caller.get("active") == Some(&Value::Bool(false)) && caller.get("handoff_to").and_then(Value::as_str) == Some("ultragoal");
    if (!exact_recovery && caller.get("active") != Some(&Value::Bool(true))) || text(caller, "current_phase") != "handoff" {
        return Err("deep-interview execution handoff requires active handoff phase".into());
    }
    if caller.get("version") != Some(&Value::from(2)) {
        return Err("deep-interview execution handoff requires current deep-interview state version".into());
    }
    let checksum = caller.pointer("/receipt/content_sha256").filter(|c| c.is_object());
    let ok = checksum.is_some_and(|c| c.get("algorithm").and_then(Value::as_str) == Some("sha256") && c.get("value").and_then(Value::as_str).is_some_and(|v| v.len() == 64) && c.get("covered_path").and_then(Value::as_str).is_some_and(|p| same_identity(p, &store.mode_path("deep-interview"))));
    if !ok {
        return Err("deep-interview execution handoff requires checksummed canonical state".into());
    }
    if let Some(w) = warn_out_of_band(store, "deep-interview", &store.mode_path("deep-interview"), false) {
        return Err(format!("{w}; execution handoff refuses tampered mode-state"));
    }
    approval_lineage(store, "deep-interview")?;
    exec_approval::handoff_ready(store, caller, true)
}

// ───────────────────────────── 의도 계약(`assertDeepInterviewIntentManifest`) ─────────────────────────────

const INTENT_CATEGORIES: [&str; 4] = ["artifact", "surface", "integration", "constraint"];

pub(super) fn intent_id_ok(id: &str) -> bool {
    let Some((category, rest)) = id.split_once(':') else { return false };
    let mut chars = rest.chars();
    INTENT_CATEGORIES.contains(&category) && chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) && rest.chars().count() <= 128 && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-'))
}

/// 의도 매니페스트의 무결성: 키 6개, 항목 정규화, 다이제스트, Round 0 확인 증거가 모두 맞아야 한다.
pub(super) fn intent_manifest_valid(value: &Value) -> bool {
    intent_manifest_check(value).is_ok()
}

/// `intent_manifest_valid`의 원본 오류 문구판(`assertDeepInterviewIntentManifest`가 던지는 문구).
/// 항목은 원본 `canonicalIntentItems`처럼 `id`·`category`·`statement`만 남겨 견주므로 다른 키가 더 있어도 된다.
pub(super) fn intent_manifest_check(value: &Value) -> Result<(), String> {
    let invalid = || "invalid intent contract".to_string();
    let obj = value.as_object().ok_or_else(invalid)?;
    let items = obj.get("items").and_then(Value::as_array).ok_or_else(invalid)?;
    if obj.len() != 6 || obj.get("version") != Some(&Value::from(1)) {
        return Err(invalid());
    }
    if items.is_empty() || items.len() > 64 {
        return Err("intent manifest requires bounded items".into());
    }
    let answer = obj.get("confirmation_answer_hash").and_then(Value::as_str).filter(|h| is_hex64(h));
    let Some(answer) = answer.filter(|_| obj.get("confirmation_round") == Some(&Value::from(0))) else {
        return Err("intent confirmation requires Round 0 canonical answer hash".into());
    };
    let mut canonical: Vec<(String, Value, String)> = Vec::new();
    for item in items {
        let m = item.as_object().ok_or("invalid intent item")?;
        let (Some(id), Some(statement)) = (m.get("id").and_then(Value::as_str), m.get("statement").and_then(Value::as_str)) else { return Err("invalid intent item".into()) };
        canonical.push((id.trim().to_string(), m.get("category").cloned().unwrap_or(Value::Null), statement.trim().to_string()));
    }
    canonical.sort_by(|a, b| super::maint::locale_cmp(&a.0, &b.0));
    for (i, (id, category, statement)) in canonical.iter().enumerate() {
        if !intent_id_ok(id) {
            return Err("invalid intent id".into());
        }
        let category = category.as_str().filter(|c| INTENT_CATEGORIES.contains(c));
        if !category.is_some_and(|c| id.starts_with(&format!("{c}:"))) {
            return Err("invalid intent category".into());
        }
        if statement.is_empty() || statement.chars().count() > 1000 {
            return Err(format!("intent item {id} requires a bounded statement"));
        }
        if canonical[..i].iter().any(|p| &p.0 == id) {
            return Err(format!("duplicate intent id: {id}"));
        }
    }
    let items_json: Vec<Value> = canonical.iter().map(|(id, category, statement)| serde_json::json!({"id": id, "category": category, "statement": statement})).collect();
    let digest = sha256_hex(serde_json::to_string(&items_json).unwrap_or_default().as_bytes());
    if obj.get("digest").and_then(Value::as_str) == Some(digest.as_str()) && obj.get("confirmation_evidence").and_then(Value::as_str) == Some(format!("answer_hash:{answer}").as_str()) {
        Ok(())
    } else {
        Err("intent contract integrity mismatch".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::exec_approval::NO_APPROVAL;
    use crate::workflow_state::{ReceiptSpec, now_iso, run_cli};
    use serde_json::json;

    fn cli(dir: &Path, args: &[&str]) -> crate::workflow_state::CliOutcome {
        run_cli(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), dir, "s-1")
    }

    /// 원본 `gjc ralplan --write --stage final`이 남기는 것과 같은 모양의 최종 계획 증거를 만든다.
    fn publish_final(dir: &Path, target: &str) -> Store {
        let store = Store::new(dir, "s-1");
        let run = plans_run_dir(&store, "s-1");
        fs::create_dir_all(&run).unwrap();
        let body = b"# final plan\n";
        fs::write(run.join("stage-01-final.md"), body).unwrap();
        let admission = json!({"configuredTarget": target, "effectiveTarget": target, "degradationReason": null, "source": "default"});
        let row = json!({"stage": "final", "path": run.join("stage-01-final.md"), "sha256": sha256_hex(body), "auto_handoff": admission});
        fs::write(run.join("index.jsonl"), format!("{row}\n")).unwrap();
        let now = now_iso();
        let state = json!({"current_phase": "final", "skill": "ralplan", "version": 2, "active": true, "updated_at": now, "session_id": "s-1", "state_revision": 1, "run_id": "s-1", "auto_handoff": admission});
        let spec = ReceiptSpec { owner: "gjc-runtime", command: "gjc ralplan final-admission", mutation_id: "m", now: &now, forced: None };
        store.write_mode("ralplan", state.as_object().cloned().unwrap(), &spec).unwrap();
        store
    }

    #[test]
    fn 최종_계획_증거는_영수증과_색인과_산출물_해시가_맞아야_선다() {
        let t = tempfile::tempdir().unwrap();
        let store = publish_final(t.path(), "off");
        let state = store.read_mode("ralplan").unwrap();
        assert!(final_evidence(&store, &state).is_some());
        assert!(!sanctioned_admission(&store), "자동 입장 대상이 off면 허가되지 않는다");
        fs::OpenOptions::new().append(true).open(plans_run_dir(&store, "s-1").join("stage-01-final.md")).unwrap().write_all_x();
        assert!(final_evidence(&store, &state).is_none(), "산출물이 바뀌면 증거가 아니다");
    }

    trait AppendX {
        fn write_all_x(self);
    }
    impl AppendX for fs::File {
        fn write_all_x(mut self) {
            use std::io::Write;
            self.write_all(b"x").unwrap();
        }
    }

    #[test]
    fn 자동_입장_대상이_ultragoal이면_허가된다() {
        let t = tempfile::tempdir().unwrap();
        let store = publish_final(t.path(), "ultragoal");
        assert!(sanctioned_admission(&store));
        let mut state = store.read_mode("ralplan").unwrap();
        state["planning_stuck"] = json!({"marker": "m"});
        assert!(final_evidence(&store, &state).is_none());
        assert!(planning_stuck(&store, &state));
    }

    #[test]
    fn 승인_없이는_ralplan_실행_핸드오프와_승인_명령이_원본_오류로_끝난다() {
        let t = tempfile::tempdir().unwrap();
        publish_final(t.path(), "off");
        assert_eq!(cli(t.path(), &["ralplan", "handoff", "--to", "ultragoal"]).stderr, NO_APPROVAL);
        assert_eq!(cli(t.path(), &["ralplan", "approve-execution"]).stderr, NO_APPROVAL);
        assert_eq!(cli(t.path(), &["ultragoal", "approve-execution"]).stderr, "approve-execution requires --mode deep-interview or ralplan");
        assert_eq!(cli(t.path(), &["deep-interview", "approve-execution"]).stderr, "execution approval requires valid workflow state");
        // 모양이 틀린 승인 기록은 소비하지 않는다.
        fs::write(exec_approval::record_path(&Store::new(t.path(), "s-1"), "ralplan"), "{}").unwrap();
        assert_eq!(cli(t.path(), &["ralplan", "approve-execution"]).stderr, "ordinary execution approval record is invalid");
    }

    #[test]
    fn 증거가_없으면_ralplan_실행_핸드오프를_거절하고_막힌_계획은_어디로도_못_넘긴다() {
        let t = tempfile::tempdir().unwrap();
        cli(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"planner"}"#]);
        assert_eq!(cli(t.path(), &["ralplan", "handoff", "--to", "ultragoal"]).stderr, "Ralplan execution handoff requires non-stuck verified final plan evidence");
        cli(t.path(), &["ralplan", "write", "--input", r#"{"planning_stuck":{"marker":"m"}}"#]);
        assert_eq!(cli(t.path(), &["ralplan", "handoff", "--to", "autoresearch"]).stderr, "planning-stuck Ralplan is terminal and cannot hand off");
    }

    #[test]
    fn 심화_면접의_실행_핸드오프는_단계와_버전과_체크섬을_먼저_본다() {
        let t = tempfile::tempdir().unwrap();
        cli(t.path(), &["deep-interview", "write", "--input", r#"{"current_phase":"interviewing"}"#]);
        assert_eq!(cli(t.path(), &["deep-interview", "handoff", "--to", "ultragoal"]).stderr, "deep-interview execution handoff requires active handoff phase");
        cli(t.path(), &["deep-interview", "write", "--input", r#"{"current_phase":"handoff"}"#]);
        assert_eq!(cli(t.path(), &["deep-interview", "handoff", "--to", "ultragoal"]).stderr, NO_APPROVAL);
    }

    #[test]
    fn 의도_계약은_다이제스트와_확인_증거가_맞아야_한다() {
        let h = "a".repeat(64);
        let items = json!([{"id": "artifact:r", "category": "artifact", "statement": " x "}]);
        let digest = sha256_hex(br#"[{"id":"artifact:r","category":"artifact","statement":"x"}]"#);
        let good = json!({"version": 1, "items": items, "digest": digest, "confirmation_round": 0, "confirmation_answer_hash": h, "confirmation_evidence": format!("answer_hash:{h}")});
        assert!(intent_manifest_valid(&good));
        for (key, bad) in [("digest", json!("0")), ("confirmation_round", json!(1)), ("confirmation_evidence", json!("answer_hash:b")), ("items", json!([]))] {
            let mut c = good.clone();
            c[key] = bad;
            assert!(!intent_manifest_valid(&c), "{key}");
        }
        let mut extra = good.clone();
        extra["x"] = json!(1);
        assert!(!intent_manifest_valid(&extra), "키가 6개가 아니면 거절");
    }
}
