//! 네이티브 워크플로 상태(원본 `gjc-runtime/state-*.ts`·`skill-state/active-state.ts`·`hooks/skill-state.ts`)와 `gjcn state` 명령.
//!
//! 세션 폴더 `<cwd>/.gjc/_session-<id>/state/` 아래에 원본과 같은 경로·형식으로 적는다.
//! - `<skill>-state.json`: 모드 상태(영수증 `receipt`과 내용 해시 `content_sha256`, `state_revision` 포함)
//! - `active/<skill>.json`: 스킬별 진행 항목, `skill-active-state.json`: 그 항목들에서 다시 만든 스냅숏
//! - `audit.jsonl`: 변경 기록, `<skill>-handoff-<callee>-audit.json`: 핸드오프 기록
//!
//! # 모듈
//! - `maint`: `gc`·`prune`·`migrate`·`doctor`(원본 `state-runtime.ts`·`state-migrations.ts`와 실측 대조).
//! - `ultragoal`: ultragoal 영속 완료 검증 `verifyUltragoalDurableCompletionState`(계획 정규화·영수증 신선도·해시).
//! - `approval`: `approve-execution`·핸드오프의 승인 계통·ralplan 최종 계획 증거, 질문 도구 후위상의 의도 계약 다이제스트.
//!
//! # 원본과 다른 점(근거는 `parity/state_cli.py` 머리 주석과 보고서)
//! - 사용자 승인 기록(`*-ordinary-execution-approval.json`)과 결정화(Crystal) 증거는 대화 기록 경계 검증을 옮기지 않았다:
//!   기록이 없을 때의 오류는 원본과 같고, 기록이 있으면 낡은 승인으로 막는다.
//! - `gc` 보존 기간·정렬(`localeCompare`)과 `migrate`의 v1→v2 규칙은 원본 실측 범위 안에서 옮겼다(미관측 입력은 근사).
//! - 심기 직후 스냅숏에는 원본도 `hud`·항목 리비전·`active_subskills`를 붙이지 않는다(실측 4개 스킬). `.session-activity.json`은
//!   `state write`·`clear`·`handoff`가 끝날 때만 갱신한다.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use std::sync::Arc;

use gjc_tools::skill::{NativeStateOutcome, WorkflowHooks};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::toolset::ToolSet;

mod approval;
mod autoresearch;
mod di_crystal;
mod di_crystal_core;
mod di_crystal_text;
pub mod exec_approval;
mod di_approval;
mod di_seed;
mod di_spec;
mod di_stage;
mod maint;
mod ralplan;
mod ralplan_conflicts;
mod ralplan_write;
pub mod di_record;
pub mod goal_request;
pub mod recovery;
mod state_lock;
mod ug_change_set;
mod ug_cli;
mod ug_help;
pub(crate) mod ultragoal;
#[allow(unused_imports)]
pub use di_seed::{DEEP_INTERVIEW_RESERVED_OPTIONS, is_reserved_deep_interview_option};
pub use ultragoal::read_stories as read_ultragoal_stories;

/// 원본 `DEFAULT_ULTRAGOAL_OBJECTIVE`(goal-mode-request.ts).
const DEFAULT_ULTRAGOAL_OBJECTIVE: &str = "Complete the durable ultragoal plan in .gjc/ultragoal/goals.json, including later accepted/appended stories, under the original brief constraints; use .gjc/ultragoal/ledger.jsonl as the audit trail.";

pub const SKILLS: [&str; 4] = ["deep-interview", "ralplan", "ultragoal", "autoresearch"];
const FRESH_MS: i64 = 30 * 60 * 1000;
/// 단계 가드가 늘 지나가게 하는 일반 종결 단계(원본 `TERMINAL_PHASES` 가운데 Stop이 풀리는 것).
const STOP_RELEASING: [&str; 6] = ["complete", "completed", "failed", "cancelled", "canceled", "inactive"];
const VERBS: [&str; 12] = ["read", "write", "clear", "contract", "approve-execution", "handoff", "graph", "prune", "gc", "migrate", "status", "doctor"];
/// 값을 받는 플래그.
const VALUE_FLAGS: [&str; 12] = ["--input", "--mode", "--session-id", "--thread-id", "--turn-id", "--to", "--skill", "--format", "--older-than", "--status", "--fields", "--since"];

// ───────────────────────────── 워크플로 매니페스트 ─────────────────────────────

struct Manifest {
    skill: &'static str,
    label: &'static str,
    initial: &'static str,
    states: &'static [&'static str],
    terminal: &'static [&'static str],
    /// (from, to, 이름)
    transitions: &'static [(&'static str, &'static str, &'static str)],
}

const MANIFESTS: [Manifest; 4] = [
    Manifest {
        skill: "deep-interview",
        label: "Deep Interview",
        initial: "interviewing",
        states: &["interviewing", "handoff", "complete"],
        terminal: &["handoff", "complete"],
        transitions: &[("interviewing", "handoff", "write-spec"), ("interviewing", "handoff", "crystallize"), ("handoff", "complete", "clear"), ("interviewing", "complete", "clear")],
    },
    Manifest {
        skill: "ralplan",
        label: "Ralplan",
        initial: "planner",
        states: &["planner", "intent", "architect", "critic", "disposition", "revision", "post-interview", "adr", "final", "handoff"],
        terminal: &["final", "handoff"],
        transitions: &[
            ("planner", "intent", "write-artifact"),
            ("planner", "architect", "write-artifact"),
            ("intent", "architect", "write-artifact"),
            ("intent", "revision", "write-artifact"),
            ("architect", "critic", "write-artifact"),
            ("critic", "disposition", "write-artifact"),
            ("architect", "disposition", "write-artifact"),
            ("disposition", "revision", "write-artifact"),
            ("critic", "revision", "write-artifact"),
            ("revision", "intent", "write-artifact"),
            ("revision", "post-interview", "write-artifact"),
            ("critic", "post-interview", "write-artifact"),
            ("disposition", "post-interview", "write-artifact"),
            ("post-interview", "revision", "write-artifact"),
            ("post-interview", "adr", "write-artifact"),
            ("revision", "adr", "write-artifact"),
            ("adr", "final", "write-artifact"),
            ("planner", "handoff", "handoff"),
            ("intent", "handoff", "handoff"),
            ("architect", "handoff", "handoff"),
            ("critic", "handoff", "handoff"),
            ("disposition", "handoff", "handoff"),
            ("revision", "handoff", "handoff"),
            ("adr", "handoff", "handoff"),
            ("post-interview", "handoff", "handoff"),
        ],
    },
    Manifest {
        skill: "ultragoal",
        label: "Ultragoal",
        initial: "goal-planning",
        states: &["missing", "goal-planning", "pending", "active", "blocked", "failed", "complete", "handoff"],
        terminal: &["missing", "failed", "complete", "handoff"],
        transitions: &[
            ("goal-planning", "pending", "create-goals"),
            ("pending", "active", "complete-goals"),
            ("active", "blocked", "checkpoint"),
            ("active", "failed", "checkpoint"),
            ("active", "complete", "checkpoint"),
            ("blocked", "active", "checkpoint"),
            ("failed", "active", "complete-goals"),
            ("goal-planning", "handoff", "handoff"),
            ("pending", "handoff", "handoff"),
            ("active", "handoff", "handoff"),
            ("blocked", "handoff", "handoff"),
        ],
    },
    Manifest {
        skill: "autoresearch",
        label: "Autoresearch",
        initial: "intake",
        states: &["intake", "research", "verdict", "complete", "failed", "cancelled", "handoff"],
        terminal: &["complete", "failed", "cancelled", "handoff"],
        transitions: &[
            ("intake", "research", "write"),
            ("research", "verdict", "write"),
            ("verdict", "research", "write"),
            ("research", "failed", "write"),
            ("research", "cancelled", "write"),
            ("verdict", "complete", "clear"),
            ("research", "complete", "clear"),
            ("intake", "complete", "clear"),
            ("intake", "handoff", "handoff"),
            ("research", "handoff", "handoff"),
            ("verdict", "handoff", "handoff"),
        ],
    },
];

fn manifest(skill: &str) -> Option<&'static Manifest> {
    MANIFESTS.iter().find(|m| m.skill == skill)
}

/// 번들 워크플로 스킬의 초기 단계.
pub fn initial_phase(skill: &str) -> Option<&'static str> {
    manifest(skill).map(|m| m.initial)
}

fn graph_text() -> String {
    let mut blocks = Vec::new();
    for m in &MANIFESTS {
        let mut out = format!("{} ({})\nstates:\n", m.skill, m.label);
        for s in m.states {
            let tag = if *s == m.initial {
                " (initial)"
            } else if m.terminal.contains(s) {
                " (terminal)"
            } else {
                ""
            };
            out.push_str(&format!("  - {s}{tag}\n"));
        }
        out.push_str("transitions:\n");
        for (from, to, name) in m.transitions {
            out.push_str(&format!("  - {from} -> {to} [{name}]\n"));
        }
        blocks.push(out);
    }
    blocks.join("\n")
}

fn next_phases(skill: &str, phase: &str) -> Vec<&'static str> {
    manifest(skill).map(|m| m.transitions.iter().filter(|(f, _, _)| *f == phase).map(|(_, t, _)| *t).collect()).unwrap_or_default()
}

// ───────────────────────────── 파일 보조 ─────────────────────────────

/// 지금 시각(`Date.toISOString()` 형식).
pub fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub(crate) fn iso_ms(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts).ok().map(|d| d.timestamp_millis())
}

pub(crate) fn plus_fresh(ts: &str) -> String {
    let ms = iso_ms(ts).unwrap_or_else(|| chrono::Utc::now().timestamp_millis()) + FRESH_MS;
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_else(now_iso)
}

/// `encodeURIComponent`에 `.`→`%2E`(원본 `session-layout.ts`).
pub(crate) fn encode_session(id: &str) -> String {
    let mut out = String::new();
    for b in id.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            b'.' => out.push_str("%2E"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 키를 정렬한 공백 없는 JSON(원본 해시 대상의 정규형).
pub(crate) fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, &Value> = m.iter().collect();
            let parts: Vec<String> = sorted.iter().map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), canonical(v))).collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 모드 상태의 내용 해시: `receipt.content_sha256`을 뺀 정규형의 sha256. `state_revision`은 들어간다.
pub(crate) fn content_hash(state: &Value) -> String {
    let mut copy = state.clone();
    if let Some(receipt) = copy.get_mut("receipt").and_then(Value::as_object_mut) {
        receipt.remove("content_sha256");
    }
    let digest = Sha256::digest(canonical(&copy).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

pub(crate) fn write_json(path: &Path, v: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default()))?;
    fs::rename(&tmp, path)
}

pub(crate) fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn revision(v: &Value) -> u64 {
    v.get("state_revision").and_then(Value::as_u64).unwrap_or(0)
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn is_terminal_phase(skill: &str, phase: &str) -> bool {
    matches!(phase, "complete" | "completed" | "handoff" | "failed" | "cancelled" | "canceled" | "inactive") || manifest(skill).is_some_and(|m| m.terminal.contains(&phase))
}

// ───────────────────────────── 저장소 ─────────────────────────────

/// 감사 기록(`audit.jsonl`) 한 줄의 내용.
struct AuditLine<'a> {
    skill: Option<&'a str>,
    category: &'a str,
    verb: &'a str,
    owner: &'a str,
    mutation_id: &'a str,
    extra: Map<String, Value>,
    forced: bool,
    paths: &'a [PathBuf],
}

impl<'a> AuditLine<'a> {
    /// 상태 명령(`gjc-state-cli`)이 모드 상태를 바꾼 기록.
    fn state(skill: &'a str, verb: &'a str, mutation_id: &'a str, extra: Map<String, Value>, forced: bool, paths: &'a [PathBuf]) -> Self {
        AuditLine { skill: Some(skill), category: "state", verb, owner: "gjc-state-cli", mutation_id, extra, forced, paths }
    }
}

/// 모드 상태에 다는 영수증의 내용.
#[derive(Clone, Copy)]
struct ReceiptSpec<'a> {
    owner: &'a str,
    command: &'a str,
    mutation_id: &'a str,
    now: &'a str,
    forced: Option<bool>,
}

/// 한 세션의 워크플로 상태 저장소.
#[derive(Debug, Clone)]
pub struct Store {
    pub cwd: PathBuf,
    pub session_id: String,
}

/// Stop이 막는 이유(원본 `buildSkillStopOutput`의 `stopReason`)와 이어가기를 부르는 값.
pub const DEEP_INTERVIEW_INTERVIEWING_STOP: &str = "gjc_skill_deep_interview_interviewing";

impl Store {
    pub fn new(cwd: &Path, session_id: &str) -> Store {
        Store { cwd: cwd.to_path_buf(), session_id: session_id.to_string() }
    }

    pub fn state_dir(&self) -> PathBuf {
        self.cwd.join(".gjc").join(format!("_session-{}", encode_session(&self.session_id))).join("state")
    }
    pub fn mode_path(&self, skill: &str) -> PathBuf {
        self.state_dir().join(format!("{skill}-state.json"))
    }
    fn entry_path(&self, skill: &str) -> PathBuf {
        self.state_dir().join("active").join(format!("{skill}.json"))
    }
    pub fn snapshot_path(&self) -> PathBuf {
        self.state_dir().join("skill-active-state.json")
    }
    fn display(path: &Path) -> String {
        path.display().to_string()
    }

    pub fn read_mode(&self, skill: &str) -> Option<Value> {
        read_json(&self.mode_path(skill))
    }

    /// 모드 상태의 `current_phase`(원본 `getActiveSkillPhase`).
    pub fn phase(&self, skill: &str) -> Option<String> {
        self.read_mode(skill)?.get("current_phase").and_then(Value::as_str).map(str::to_string)
    }

    pub fn snapshot(&self) -> Option<Value> {
        read_json(&self.snapshot_path())
    }

    /// 진행 항목 파일들(스킬 이름순).
    fn entries(&self) -> Vec<Value> {
        let mut names: Vec<PathBuf> = fs::read_dir(self.state_dir().join("active")).map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect()).unwrap_or_default();
        names.sort();
        names.iter().filter(|p| p.extension().is_some_and(|e| e == "json")).filter_map(|p| read_json(p)).collect()
    }

    fn audit(&self, skill: Option<&str>, verb: &str, owner: &str, forced: bool, paths: &[PathBuf]) {
        self.audit_line(AuditLine { skill, category: "state", verb, owner, mutation_id: &uuid::Uuid::new_v4().to_string(), extra: Map::new(), forced, paths });
    }

    /// `audit.jsonl`에 한 줄을 붙이고 그 줄을 돌려준다. `extra`는 `forced` 앞에 들어가는 추가 키(`from_phase`·`to_phase`)다.
    fn audit_line(&self, rec: AuditLine) -> Map<String, Value> {
        let mut line = Map::new();
        line.insert("ts".into(), json!(now_iso()));
        if let Some(s) = rec.skill {
            line.insert("skill".into(), json!(s));
        }
        line.insert("category".into(), json!(rec.category));
        line.insert("verb".into(), json!(rec.verb));
        line.insert("owner".into(), json!(rec.owner));
        line.insert("mutation_id".into(), json!(rec.mutation_id));
        for (k, v) in rec.extra {
            line.insert(k, v);
        }
        line.insert("forced".into(), json!(rec.forced));
        line.insert("paths".into(), json!(rec.paths.iter().map(|p| Self::display(p)).collect::<Vec<_>>()));
        self.append_audit(&Value::Object(line.clone()));
        line
    }

    /// 세션 활동 표지 `.session-activity.json`(원본 `touchStateActivityMarker`): 쓰기·지우기·핸드오프 명령이 끝날 때 갱신한다.
    fn touch_activity(&self, state_file: &Path) {
        let rel = state_file.strip_prefix(&self.cwd).unwrap_or(state_file);
        let marker = json!({"session_id": self.session_id, "updated_at": now_iso(), "writer": "state-runtime", "path": rel.to_string_lossy()});
        if let Some(dir) = self.state_dir().parent() {
            let _ = fs::write(dir.join(".session-activity.json"), format!("{}\n", serde_json::to_string_pretty(&marker).unwrap_or_default()));
        }
    }

    /// `audit.jsonl`에 한 줄을 그대로 붙인다.
    fn append_audit(&self, line: &Value) {
        let _ = fs::create_dir_all(self.state_dir());
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(self.state_dir().join("audit.jsonl")) {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    /// 모드 상태의 영수증에서 내용 해시를 뺀 것(진행 항목에 싣는다).
    fn entry_receipt(&self, skill: &str) -> Value {
        let mut receipt = self.read_mode(skill).and_then(|m| m.get("receipt").cloned()).unwrap_or(Value::Null);
        if let Some(r) = receipt.as_object_mut() {
            r.remove("content_sha256");
        }
        receipt
    }

    /// CLI가 쓴 진행 항목의 `hud`(원본 `workflow-hud.ts`): 스킬마다 칩이 다르다.
    fn hud(&self, skill: &str, phase: &str) -> Value {
        let chip = |label: &str, value: String, priority: u32| json!({"label": label, "value": value, "priority": priority});
        let chips = match skill {
            // 원본 `buildHudForMode`: 적힌 상태로 `deriveDeepInterviewHud`를 돌린다(모호성·라운드·대상 칩).
            "deep-interview" => {
                let state = self.read_mode(skill).and_then(|m| m.as_object().cloned()).unwrap_or_default();
                return di_stage::derive_hud(&state, Some(phase));
            }
            // 최종 단계는 실행 승인을 기다린다(`pendingApproval`).
            "ralplan" if phase == "final" => vec![json!({"label": "pending", "value": "approval", "priority": 5, "severity": "warning"}), chip("stage", phase.to_string(), 10)],
            "ralplan" => vec![chip("stage", phase.to_string(), 10)],
            "ultragoal" => vec![chip("goals", "0/0".into(), 10), chip("current", phase.to_string(), 20), chip("status", phase.to_string(), 30)],
            _ => vec![chip("phase", phase.to_string(), 10)],
        };
        json!({"version": 1, "chips": chips, "updated_at": now_iso()})
    }

    fn remove_entry(&self, skill: &str, owner: &str) {
        let path = self.entry_path(skill);
        if path.exists() && fs::remove_file(&path).is_ok() {
            self.audit(None, "remove-active-entry", owner, false, &[path]);
        }
    }

    /// 영수증을 달고 내용 해시를 채워 모드 상태 파일에 적는다. 돌려주는 값은 해시 객체.
    fn write_mode(&self, skill: &str, mut state: Map<String, Value>, spec: &ReceiptSpec) -> Result<Value, String> {
        let ReceiptSpec { owner, command, mutation_id, now, forced } = *spec;
        let path = self.mode_path(skill);
        let mut receipt = Map::new();
        receipt.insert("version".into(), json!(1));
        receipt.insert("skill".into(), json!(skill));
        receipt.insert("owner".into(), json!(owner));
        receipt.insert("command".into(), json!(command));
        receipt.insert("state_path".into(), json!(Self::display(&self.snapshot_path())));
        receipt.insert("storage_path".into(), json!(Self::display(&path)));
        receipt.insert("mutated_at".into(), json!(now));
        receipt.insert("fresh_until".into(), json!(plus_fresh(now)));
        receipt.insert("status".into(), json!("fresh"));
        receipt.insert("mutation_id".into(), json!(mutation_id));
        if let Some(f) = forced {
            receipt.insert("forced".into(), json!(f));
        }
        state.insert("receipt".into(), Value::Object(receipt));
        let mut value = Value::Object(state);
        let sha = json!({"algorithm": "sha256", "value": content_hash(&value), "covered_path": Self::display(&path), "computed_at": now_iso()});
        if let Some(r) = value.get_mut("receipt").and_then(Value::as_object_mut) {
            r.insert("content_sha256".into(), sha.clone());
        }
        // 원본 `writeWorkflowEnvelopeAtomic`: 같은 상태 파일의 다른 쓰기와 줄을 세운다(이미 쥔 잠금이면 그대로).
        let _lock = state_lock::hold(&path)?;
        write_json(&path, &value).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        Ok(sha)
    }

    /// 진행 항목을 만들거나 갱신한다.
    /// 진행 항목을 쓴다. `extra`에 `source_state_revision`이 있으면(상태 CLI) 그 판이 이미 반영된 항목 위에는 쓰지 않고 `Ok(false)`(원본 stale-skip).
    fn upsert_entry(&self, skill: &str, phase: &str, active: bool, now: &str, mut extra: Map<String, Value>) -> Result<bool, String> {
        let path = self.entry_path(skill);
        let _lock = state_lock::hold(&path)?;
        let prior = read_json(&path);
        let prior_source = prior.as_ref().map_or(0, |p| p.get("source_state_revision").and_then(Value::as_u64).unwrap_or_else(|| revision(p)));
        let source = match extra.shift_remove("source_state_revision").and_then(|v| v.as_u64()) {
            Some(src) if prior.is_some() && src <= prior_source => return Ok(false),
            Some(src) => src,
            None => prior_source + 1,
        };
        let mut e = Map::new();
        e.insert("skill".into(), json!(skill));
        e.insert("phase".into(), json!(phase));
        e.insert("active".into(), json!(active));
        e.insert("activated_at".into(), json!(prior.as_ref().filter(|_| active).map(|p| text(p, "activated_at").to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| now.to_string())));
        e.insert("updated_at".into(), json!(now));
        e.insert("session_id".into(), json!(self.session_id));
        for (k, v) in extra {
            e.insert(k, v);
        }
        e.insert("source_state_revision".into(), json!(source));
        e.insert("state_revision".into(), json!(prior.as_ref().map_or(0, revision) + 1));
        write_json(&path, &Value::Object(e)).map_err(|er| format!("failed to write {}: {er}", path.display()))?;
        Ok(true)
    }

    /// 항목 파일들에서 스냅숏을 다시 만든다(원본 `rebuildActiveSnapshot`). 파이프라인 항목은 가장 하류의 활성 하나만 남긴다.
    ///
    /// `seeded`가 참이면 심기 때의 스냅숏이다: 원본은 항목의 리비전 키와 `active_subskills`를 증분 쓰기 때만 붙인다(실측: 네 스킬 모두 심기 직후엔 없다).
    fn rebuild_snapshot(&self, primary: Option<&str>, rich: Option<Map<String, Value>>, seeded: bool) -> Result<(), String> {
        let _lock = state_lock::hold(&self.snapshot_path())?;
        let mut entries = self.entries();
        let rank = |s: &str| ["deep-interview", "ralplan", "ultragoal"].iter().position(|p| *p == s);
        let keep = entries.iter().filter(|e| e.get("active").and_then(Value::as_bool) != Some(false)).filter_map(|e| rank(text(e, "skill")).map(|r| (r, text(e, "skill").to_string()))).max().map(|(_, s)| s);
        entries.retain(|e| {
            let skill = text(e, "skill");
            let active = e.get("active").and_then(Value::as_bool) != Some(false);
            rank(skill).is_none() || !active || Some(skill) == keep.as_deref()
        });
        let active: Vec<&Value> = entries.iter().filter(|e| e.get("active").and_then(Value::as_bool) != Some(false)).collect();
        let top = primary.and_then(|p| active.iter().find(|e| text(e, "skill") == p)).or_else(|| active.first());
        let prior = self.snapshot();
        let rev = prior.as_ref().map_or(0, revision) + 1;
        // 원본 `persistedSourceRevision`: `source_state_revision`, 없으면 `state_revision`.
        let source_of = |v: &Value| v.get("source_state_revision").and_then(Value::as_u64).unwrap_or_else(|| revision(v));
        let source = entries.iter().map(source_of).fold(prior.as_ref().map_or(0, source_of) + 1, u64::max);
        let mut snap = Map::new();
        snap.insert("version".into(), json!(1));
        snap.insert("active".into(), json!(top.is_some()));
        snap.insert("skill".into(), json!(top.map_or("", |e| text(e, "skill"))));
        snap.insert("phase".into(), json!(top.map_or("", |e| text(e, "phase"))));
        snap.insert("updated_at".into(), json!(top.map(|e| text(e, "updated_at").to_string()).unwrap_or_default()));
        if top.is_some() {
            snap.insert("session_id".into(), json!(self.session_id));
        }
        if let Some(r) = rich {
            for (k, v) in r {
                snap.insert(k, v);
            }
        }
        if seeded {
            for e in &mut entries {
                if let Some(m) = e.as_object_mut() {
                    m.shift_remove("source_state_revision");
                    m.shift_remove("state_revision");
                }
            }
        }
        snap.insert("active_skills".into(), Value::Array(entries.clone()));
        if !seeded {
            snap.insert("active_subskills".into(), json!([]));
        }
        snap.insert("source_state_revision".into(), json!(source));
        snap.insert("state_revision".into(), json!(rev));
        write_json(&self.snapshot_path(), &Value::Object(snap)).map_err(|e| format!("failed to write snapshot: {e}"))
    }

    /// 스킬 활성화 때 모드 상태·진행 항목·스냅숏을 심는다(원본 `ensureWorkflowSkillActivationState`).
    #[allow(dead_code)]
    pub fn seed_activation(&self, skill: &str) -> Result<(), String> {
        self.seed_activation_with_args(skill, None, None)
    }

    /// 스킬 호출 인자와 세션 `agent_dir`를 반영해 활성화 상태를 심는다(#8075).
    pub fn seed_activation_with_args(&self, skill: &str, args: Option<&str>, agent_dir: Option<&Path>) -> Result<(), String> {
        let Some(m) = manifest(skill) else { return Ok(()) };
        // 이미 진행 항목이 있으면(핸드오프로 올라온 `handoff_from`·`handoff_at` 계보 포함) 아무것도 적지 않는다(원본 `alreadyActive`).
        if self.active_entries().iter().any(|e| text(e, "skill") == skill && ["", self.session_id.as_str()].contains(&text(e, "session_id"))) {
            return Ok(());
        }
        let first_snapshot = self.snapshot().is_none();
        let prior = self.read_mode(skill);
        let live = prior.as_ref().is_some_and(|p| p.get("active").and_then(Value::as_bool) != Some(false) && !is_terminal_phase(skill, text(p, "current_phase")) && !text(p, "current_phase").is_empty());
        let now = now_iso();
        let phase = if live { text(prior.as_ref().unwrap_or(&Value::Null), "current_phase").to_string() } else { m.initial.to_string() };
        if !live {
            let rev = prior.as_ref().map_or(0, revision) + 1;
            let state = self.fresh_state_with_args(skill, m.initial, &now, rev, args, agent_dir);
            let mutation = format!("{skill}:{now}");
            self.write_mode(skill, state, &ReceiptSpec { owner: "gjc-hook", command: "gjc-skill-invocation", mutation_id: &mutation, now: &now, forced: None })?;
            self.audit(Some(skill), "write", "gjc-hook", false, &[self.mode_path(skill)]);
        }
        self.supersede_upstream(skill);
        self.upsert_entry(skill, &phase, true, &now, Map::new())?;
        self.audit(None, "write-active-entry", "gjc-runtime", false, &[self.entry_path(skill)]);
        self.rebuild_snapshot(Some(skill), None, true)?;
        self.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[self.snapshot_path()]);
        if first_snapshot {
            let rich = obj(json!({"keyword": format!("/skill:{skill}"), "source": "gjc-skill-invocation", "initialized_mode": skill, "initialized_state_path": Self::display(&self.mode_path(skill)), "activated_at": now}));
            self.rebuild_snapshot(Some(skill), Some(rich), true)?;
            self.audit(None, "write", "gjc-hook", false, &[self.snapshot_path()]);
        }
        Ok(())
    }

    /// 새 모드 상태(시드·활성화).
    fn fresh_state_with_args(&self, skill: &str, phase: &str, now: &str, rev: u64, args: Option<&str>, agent_dir: Option<&Path>) -> Map<String, Value> {
        let mut s = Map::new();
        s.insert("active".into(), json!(true));
        s.insert("version".into(), json!(2));
        s.insert("current_phase".into(), json!(phase));
        s.insert("skill".into(), json!(skill));
        s.insert("cwd".into(), json!(Self::display(&self.cwd)));
        s.insert("updated_at".into(), json!(now));
        s.insert("session_id".into(), json!(self.session_id));
        match skill {
            "deep-interview" => {
                let (threshold, source) = di_seed::resolve_skill_activation_ambiguity_threshold(&self.cwd, args, agent_dir);
                s.insert("threshold".into(), ralplan_write::js_value(threshold));
                s.insert("threshold_source".into(), json!(source));
            }
            "ralplan" => {
                let root = Self::display(&self.cwd);
                s.insert("repository_binding".into(), json!({"schema": "gjc.repository_binding.v1", "worktreeRoot": root, "commonDir": null, "displayPath": root}));
            }
            _ => {}
        }
        s.insert("state_revision".into(), json!(rev));
        s
    }

    /// 하류 파이프라인 스킬을 심으면 상류 항목을 지운다(`PLANNING_PIPELINE_RANK`: deep-interview < ralplan < ultragoal).
    fn supersede_upstream(&self, skill: &str) {
        let order = ["deep-interview", "ralplan", "ultragoal"];
        let Some(rank) = order.iter().position(|s| *s == skill) else { return };
        for upstream in &order[..rank] {
            let path = self.entry_path(upstream);
            if path.exists() && fs::remove_file(&path).is_ok() {
                self.audit(None, "remove-superseded-pipeline-entry", "gjc-runtime", false, &[path]);
            }
        }
    }

    /// 진행 중인 워크플로 항목(스냅숏이 아니라 항목 파일이 권위).
    pub fn active_entries(&self) -> Vec<Value> {
        self.entries().into_iter().filter(|e| e.get("active").and_then(Value::as_bool) != Some(false)).collect()
    }

    /// 지금 중심인 워크플로 스킬: 스냅숏의 최상위 `skill`, 없으면 첫 진행 항목.
    pub fn primary_skill(&self) -> Option<String> {
        let top = self.snapshot().map(|s| text(&s, "skill").to_string()).filter(|s| !s.is_empty());
        top.or_else(|| self.active_entries().first().map(|e| text(e, "skill").to_string()).filter(|s| !s.is_empty()))
    }

    /// 심화 면접 질문 단계(원본 `getDeepInterviewAskStage`).
    pub fn deep_interview_ask_stage(&self) -> Option<AskStage> {
        if self.primary_skill().as_deref() != Some("deep-interview") {
            return None;
        }
        let state = self.read_mode("deep-interview")?;
        if state.get("active").and_then(Value::as_bool) == Some(false) || text(&state, "current_phase") != "interviewing" {
            return None;
        }
        match state.pointer("/state/intent_contract") {
            None => Some(AskStage::Topology),
            // 원본 `assertDeepInterviewIntentManifest`: 다이제스트와 Round 0 확인 증거까지 맞아야 한다. 어긋나면 단계가 없다.
            Some(c) if approval::intent_manifest_valid(c) => Some(AskStage::PostTopology),
            Some(_) => None,
        }
    }

    /// Stop을 막는 이유(원본 `buildSkillStopOutput`의 `stopReason`). 막지 않으면 `None`.
    pub fn stop_reason(&self) -> Option<String> {
        for entry in self.active_entries() {
            let skill = text(&entry, "skill").to_string();
            let handoff_required = matches!(skill.as_str(), "deep-interview" | "ralplan");
            let key = skill.replace('-', "_");
            let Some(mode) = self.read_mode(&skill) else {
                if handoff_required {
                    return Some(format!("gjc_skill_{key}_mode_state_recovery"));
                }
                continue;
            };
            let phase = text(&mode, "current_phase").to_string();
            let releases = mode.get("active").and_then(Value::as_bool) == Some(false) || STOP_RELEASING.contains(&phase.as_str()) || (!handoff_required && phase == "handoff");
            if releases {
                continue;
            }
            if skill == "ultragoal" {
                let state = ultragoal::verify(self.state_dir().parent().unwrap_or(&self.cwd));
                if ultragoal::releases_stop(state) {
                    continue;
                }
                return Some(format!("gjc_ultragoal_verification_{state}"));
            }
            let phase = if phase.is_empty() { text(&entry, "phase").to_string() } else { phase };
            let slug: String = phase.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
            return Some(format!("gjc_skill_{key}_{slug}"));
        }
        None
    }
}

/// 심화 면접 질문 스키마 단계.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskStage {
    Topology,
    PostTopology,
}

// ───────────────────────────── `gjcn state` 명령 ─────────────────────────────

/// 명령 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutcome {
    fn ok(out: String) -> Self {
        CliOutcome { code: 0, stdout: out, stderr: String::new() }
    }
    fn fail(msg: impl Into<String>) -> Self {
        Self::fail_with(2, msg)
    }
    fn fail_with(code: i32, msg: impl Into<String>) -> Self {
        CliOutcome { code, stdout: String::new(), stderr: msg.into() }
    }
}

struct Parsed {
    positionals: Vec<String>,
    values: BTreeMap<String, String>,
    flags: Vec<String>,
}

impl Parsed {
    fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

fn parse(args: &[String]) -> Parsed {
    let mut p = Parsed { positionals: Vec::new(), values: BTreeMap::new(), flags: Vec::new() };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some((k, v)) = a.split_once('=').filter(|(k, _)| k.starts_with("--") && VALUE_FLAGS.contains(k) || *k == "--limit") {
            p.values.insert(k.to_string(), v.to_string());
        } else if VALUE_FLAGS.contains(&a.as_str()) || a == "--limit" {
            if let Some(v) = args.get(i + 1) {
                p.values.insert(a.clone(), v.clone());
                i += 1;
            }
        } else if a.starts_with("--") {
            p.flags.push(a.clone());
        } else {
            p.positionals.push(a.clone());
        }
        i += 1;
    }
    p
}

fn is_plain(v: &Value) -> bool {
    v.is_object()
}

fn unknown_mode(mode: &str) -> String {
    format!("unknown --mode: {mode}. Expected one of: {}.", skill_list())
}

fn skill_list() -> String {
    SKILLS.join(", ")
}

/// `gjcn state …`를 돈다. `session_id`는 `GJC_SESSION_ID` 환경변수(없으면 새로 만든 값)이고 `--session-id`가 이긴다.
pub fn run_cli(args: &[String], cwd: &Path, session_id: &str) -> CliOutcome {
    let p = parse(args);
    let sid = p.value("--session-id").unwrap_or(session_id);
    let store = Store::new(cwd, sid);
    let input: Option<Value> = match p.value("--input") {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => Some(v),
            Ok(_) => return CliOutcome::fail("--input must be a JSON object"),
            Err(e) => return CliOutcome::fail(format!("--input must be valid JSON: {e}")),
        },
        None => None,
    };
    let (verb, positional_skill) = match p.positionals.first().map(String::as_str) {
        Some(v) if VERBS.contains(&v) => (v.to_string(), p.positionals.get(1).cloned()),
        Some(s) if SKILLS.contains(&s) => (p.positionals.get(1).cloned().unwrap_or_else(|| "read".into()), Some(s.to_string())),
        Some(other) if p.positionals.get(1).is_some_and(|v| VERBS.contains(&v.as_str())) => (p.positionals[1].clone(), Some(other.to_string())),
        Some(_) => return unknown_verb(&store),
        None => ("read".to_string(), None),
    };
    let json_out = p.flag("--json");
    // 원본: 진단 동사는 `--skill`을 먼저 보므로 `--mode`·위치 인자 검사보다 앞에서 나눈다.
    match verb.as_str() {
        "graph" => return CliOutcome::ok(graph_text()),
        "doctor" => return maint::doctor(&store, &p, positional_skill.as_deref(), json_out),
        "gc" => return maint::gc(&store, &p, positional_skill.as_deref()),
        _ => {}
    }
    let explicit = p.value("--mode").map(str::to_string).or(positional_skill.clone()).or_else(|| input.as_ref().and_then(|i| i.get("skill").or_else(|| i.get("mode")).and_then(Value::as_str).map(str::to_string)));
    if let Some(s) = explicit.as_ref().filter(|s| !SKILLS.contains(&s.as_str())) {
        return CliOutcome::fail(unknown_mode(s));
    }
    let active_skill = || store.primary_skill();
    match verb.as_str() {
        "read" if explicit.is_none() => {
            return match active_skill() {
                Some(skill) => read_cmd(&store, &skill, json_out),
                None => CliOutcome::ok(pretty(&json!({}))),
            };
        }
        _ => {}
    }
    let Some(skill) = explicit.or_else(active_skill) else {
        return CliOutcome::fail(format!("gjc state {verb} requires --mode <skill>, positional <skill>, input.skill, or an active workflow in the current session active state"));
    };
    // 원본: 바꾸는 동사는 그 스킬 상태 파일 잠금 안에서 돈다. handoff는 세션 `handoff` 표지 잠금을 먼저 쥔다.
    let mut locks = Vec::new();
    if matches!(verb.as_str(), "write" | "clear" | "approve-execution" | "migrate" | "handoff") {
        let mut targets = vec![store.mode_path(&skill)];
        if verb == "handoff" {
            targets.insert(0, store.state_dir().join("handoff"));
        }
        for target in targets {
            match state_lock::hold(&target) {
                Ok(held) => locks.push(held),
                Err(e) => return CliOutcome::fail_with(1, e),
            }
        }
    }
    match verb.as_str() {
        "read" => read_cmd(&store, &skill, json_out),
        "write" => match input {
            Some(i) => write_cmd(&store, &skill, i, p.flag("--force")),
            None => CliOutcome::fail("gjc state write requires --input <json>"),
        },
        "clear" => clear_cmd(&store, &skill, p.flag("--force")),
        "status" => status_cmd(&store, &skill, json_out),
        "contract" => contract_cmd(&skill, json_out),
        "handoff" => handoff_cmd(&store, &skill, p.value("--to"), p.flag("--force")),
        "approve-execution" => match approval::approve_execution(&store, &skill) {
            Ok(out) => CliOutcome::ok(out),
            Err(e) => CliOutcome::fail(e),
        },
        "migrate" => maint::migrate(&store, &skill, p.flag("--force")),
        "prune" => maint::prune(&store, &p, &skill),
        _ => unknown_verb(&store),
    }
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}

fn unknown_verb(store: &Store) -> CliOutcome {
    CliOutcome::ok(pretty(&store.snapshot().unwrap_or_else(|| json!({}))))
}

fn contract_cmd(skill: &str, json_out: bool) -> CliOutcome {
    if !json_out {
        return CliOutcome::ok(format!("# {skill} state contract\n\n"));
    }
    let lines = [
        format!("Sanctioned mutation path: gjc state {skill} read|write --input '<json>'"),
        "Canonical active HUD state: .gjc/_session-{sessionid}/state/skill-active-state.json".to_string(),
        format!("Skill mode state: .gjc/_session-{{sessionid}}/state/{skill}-state.json"),
        "Receipts include version, skill, owner, command, state_path, storage_path, mutated_at, fresh_until, status, and mutation_id.".to_string(),
        "Receipts are fresh for 30 minutes; older receipts are stale and render as HUD warnings.".to_string(),
        "Planning artifacts under .gjc/_session-{sessionid}/specs/** and .gjc/_session-{sessionid}/plans/** remain writable outside the state command.".to_string(),
    ];
    CliOutcome::ok(pretty(&json!({"skill": skill, "contract": lines})))
}

fn is_fresh(mode: &Value) -> (bool, String) {
    let until = mode.pointer("/receipt/fresh_until").and_then(Value::as_str).unwrap_or("").to_string();
    let fresh = iso_ms(&until).is_some_and(|ms| ms > chrono::Utc::now().timestamp_millis());
    (fresh, until)
}

fn status_cmd(store: &Store, skill: &str, json_out: bool) -> CliOutcome {
    let mode = store.read_mode(skill);
    let phase = mode.as_ref().map(|m| text(m, "current_phase").to_string());
    let active = mode.as_ref().is_some_and(|m| m.get("active").and_then(Value::as_bool) != Some(false));
    let (fresh, until) = mode.as_ref().map_or((false, String::new()), is_fresh);
    let next = phase.as_deref().map(|p| next_phases(skill, p)).unwrap_or_default();
    let receipt_status = mode.as_ref().and_then(|m| m.pointer("/receipt/status")).and_then(Value::as_str).map(str::to_string);
    if json_out {
        let v = json!({"skill": skill, "phase": phase, "active": active, "fresh": fresh, "fresh_until": until, "next": next, "receipt_status": receipt_status, "storage_path": Store::display(&store.mode_path(skill))});
        return CliOutcome::ok(pretty(&v));
    }
    CliOutcome::ok(format!("{skill}: phase={} {} next={}\n", phase.as_deref().unwrap_or("missing"), if fresh { "fresh" } else { "stale" }, next.join(",")))
}

fn read_cmd(store: &Store, skill: &str, json_out: bool) -> CliOutcome {
    let mode = store.read_mode(skill);
    if json_out {
        return CliOutcome::ok(pretty(&json!({"skill": skill, "state": mode.unwrap_or_else(|| json!({})), "storage_path": Store::display(&store.mode_path(skill))})));
    }
    let initial = initial_phase(skill).unwrap_or("");
    let phase = mode.as_ref().map(|m| text(m, "current_phase").to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| initial.to_string());
    let mut out = format!("# {skill} state\n\n- Current phase: {phase}\n- Valid next transitions: {}\n", next_phases(skill, &phase).join(", "));
    let mut fields = Vec::new();
    if let Some(m) = &mode {
        for key in ["active", "current_phase", "phase", "updated_at", "session_id"] {
            match m.get(key) {
                Some(Value::String(s)) => fields.push(format!("  - {key}: {s}\n")),
                Some(v @ (Value::Bool(_) | Value::Number(_))) => fields.push(format!("  - {key}: {v}\n")),
                _ => {}
            }
        }
    }
    if fields.is_empty() {
        out.push_str("- Key fields: none\n");
    } else {
        out.push_str(&format!("- Key fields:\n{}", fields.concat()));
    }
    match mode.as_ref().and_then(|m| m.get("receipt")) {
        None => out.push_str("- Receipt: missing\n"),
        Some(r) => {
            let (fresh, until) = mode.as_ref().map_or((false, String::new()), is_fresh);
            out.push_str(&format!("- Receipt: {}\n  - mutation_id: {}\n  - fresh_until: {until}\n", if fresh { "fresh" } else { "stale" }, text(r, "mutation_id")));
        }
    }
    if let Some(n) = mode.as_ref().and_then(|m| m.pointer("/state/rounds")).and_then(Value::as_array).map(Vec::len) {
        out.push_str(&format!("- Compact elisions:\n  - rounds: {n} entries (elided)\n"));
    }
    CliOutcome::ok(out)
}

fn transition_error(skill: &str, from: &str, to: &str) -> Option<String> {
    let m = manifest(skill)?;
    if from == to || !m.states.contains(&from) || !m.states.contains(&to) || m.transitions.iter().any(|(f, t, _)| *f == from && *t == to) {
        return None;
    }
    Some(format!("invalid {skill} phase transition from {from} to {to}; use --force to bypass"))
}

fn phase_audit(from: Option<&str>, to: &str) -> Map<String, Value> {
    let mut extra = Map::new();
    if let Some(f) = from {
        extra.insert("from_phase".into(), json!(f));
    }
    extra.insert("to_phase".into(), json!(to));
    extra
}

fn write_cmd(store: &Store, skill: &str, input: Value, force: bool) -> CliOutcome {
    let prior = store.read_mode(skill);
    let input = obj(input);
    let initial = initial_phase(skill).unwrap_or("");
    let requested = input.get("current_phase").or_else(|| input.get("phase")).and_then(Value::as_str).map(str::to_string);
    let from = prior.as_ref().map(|p| text(p, "current_phase").to_string()).filter(|s| !s.is_empty());
    let phase = requested.or_else(|| from.clone()).unwrap_or_else(|| initial.to_string());
    let mut state = prior.as_ref().map(|p| obj(p.clone())).unwrap_or_default();
    state.remove("receipt");
    for (k, v) in input {
        state.insert(k, v);
    }
    // 원본: ralplan 실행 신원은 일반 상태 쓰기로 바꿀 수 없다.
    let prior_run = prior.as_ref().and_then(|p| p.get("run_id")).filter(|r| r.as_str().is_some_and(|r| !r.trim().is_empty()));
    if skill == "ralplan" && prior_run.is_some() && state.get("run_id") != prior_run {
        return CliOutcome::fail("Ralplan run identity cannot change through generic state write");
    }
    // 원본: final → handoff는 계보가 깨끗하면 매니페스트 간선 없이 허용하고, 검증된 최종 계획 증거를 표지로 남긴다.
    let admission_hash = |s: &Map<String, Value>| Sha256::digest(serde_json::to_string(s.get("auto_handoff").unwrap_or(&Value::Null)).unwrap_or_default().as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let prior_marker = prior.as_ref().and_then(|p| p.get("final_admission_phase_transition")).filter(|m| m.is_object()).cloned();
    state.remove("final_admission_phase_transition");
    if let Some(m) = prior_marker
        && state.get("run_id") == m.get("run_id")
        && m.get("auto_handoff_sha256").and_then(Value::as_str) == Some(admission_hash(&state).as_str())
    {
        state.insert("final_admission_phase_transition".into(), m);
    }
    let sanctioned = skill == "ralplan" && from.as_deref() == Some("final") && phase == "handoff" && prior.as_ref().is_some_and(|p| approval::ralplan_lineage_clear(store, p));
    if let (Some(from), false) = (&from, force || sanctioned)
        && let Some(e) = transition_error(skill, from, &phase)
    {
        return CliOutcome::fail(e);
    }
    if let (true, Some(p)) = (sanctioned, &prior) {
        let Some(evidence) = approval::final_evidence(store, p) else { return CliOutcome::fail("Ralplan handoff phase requires verified final plan evidence") };
        let prior_hash = admission_hash(&obj(p.clone()));
        if state.get("run_id").and_then(Value::as_str) != Some(evidence.run_id.as_str()) || admission_hash(&state) != prior_hash {
            return CliOutcome::fail("Ralplan handoff phase cannot change final admission identity");
        }
        state.insert("final_admission_phase_transition".into(), json!({"run_id": evidence.run_id, "final_path": Store::display(&evidence.final_path), "final_sha256": evidence.final_sha256, "auto_handoff_sha256": prior_hash}));
    }
    let now = now_iso();
    state.insert("current_phase".into(), json!(phase));
    state.insert("skill".into(), json!(skill));
    state.insert("version".into(), json!(2));
    let active = state.get("active").and_then(Value::as_bool).unwrap_or(true);
    state.insert("active".into(), json!(active));
    state.insert("updated_at".into(), json!(now));
    state.insert("session_id".into(), json!(store.session_id));
    if skill == "deep-interview" {
        let mut sub = obj(json!({"rounds": [], "established_facts": [], "ambiguity_floor": {"floor": 0, "disputed_fact_count": 0, "unscored_active_component_count": 0, "auto_answer_ratio": 0}}));
        if let Some(Value::Object(old)) = state.get("state") {
            for (k, v) in old {
                sub.insert(k.clone(), v.clone());
            }
        }
        state.insert("state".into(), Value::Object(sub));
    }
    let rev = prior.as_ref().map_or(0, revision) + 1;
    state.insert("state_revision".into(), json!(rev));
    let mutation = format!("{skill}:{now}");
    let sha = match store.write_mode(skill, state, &ReceiptSpec { owner: "gjc-state-cli", command: &format!("gjc state {skill} write"), mutation_id: &mutation, now: &now, forced: None }) {
        Ok(s) => s,
        Err(e) => return CliOutcome::fail(e),
    };
    store.audit_line(AuditLine::state(skill, "write", &mutation, phase_audit(from.as_deref(), &phase), force, &[store.mode_path(skill)]));
    let extra = obj(json!({"hud": store.hud(skill, &phase), "receipt": store.entry_receipt(skill), "source_state_revision": rev}));
    // 원본 `syncWorkflowSkillState`: 진행 항목·스냅숏 동기화는 최선 노력이라 실패해도 명령 결과를 바꾸지 않는다.
    if let Ok(written) = store.upsert_entry(skill, &phase, active, &now, extra) {
        if written {
            store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(skill)]);
        }
        if store.rebuild_snapshot(Some(skill), None, false).is_ok() {
            store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
        }
    }
    store.touch_activity(&store.mode_path(skill));
    CliOutcome::ok(format!("{}\n", json!({"ok": true, "skill": skill, "state_path": Store::display(&store.snapshot_path()), "current_phase": phase, "active": active, "mutation_id": mutation, "status": "fresh", "content_sha256": sha})))
}

fn clear_cmd(store: &Store, skill: &str, force: bool) -> CliOutcome {
    let prior = store.read_mode(skill);
    if let (Some(p), false) = (&prior, force) {
        let phase = text(p, "current_phase");
        if is_terminal_phase(skill, phase) && p.get("active").and_then(Value::as_bool) == Some(false) || phase == "complete" {
            return CliOutcome::fail(format!("existing state for {skill} is stale (mode-state is already terminal ({phase})); use --force to clear"));
        }
    }
    let now = now_iso();
    let from = prior.as_ref().map(|p| text(p, "current_phase").to_string()).filter(|s| !s.is_empty());
    let mut state = prior.as_ref().map(|p| obj(p.clone())).unwrap_or_default();
    state.remove("receipt");
    state.insert("skill".into(), json!(skill));
    state.insert("version".into(), json!(2));
    state.insert("current_phase".into(), json!("complete"));
    state.insert("active".into(), json!(false));
    state.insert("updated_at".into(), json!(now));
    // 앞선 상태가 없으면 세션 id는 적지 않는다(원본 실측).
    if prior.is_some() {
        state.insert("session_id".into(), json!(store.session_id));
    }
    state.insert("state_revision".into(), json!(prior.as_ref().map_or(0, revision) + 1));
    let mutation = format!("{skill}:clear:{now}");
    let sha = match store.write_mode(skill, state, &ReceiptSpec { owner: "gjc-state-cli", command: &format!("gjc state {skill} clear"), mutation_id: &mutation, now: &now, forced: None }) {
        Ok(s) => s,
        Err(e) => return CliOutcome::fail(e),
    };
    store.audit_line(AuditLine::state(skill, "clear", &mutation, phase_audit(from.as_deref(), "complete"), force, &[store.mode_path(skill)]));
    store.remove_entry(skill, "gjc-runtime");
    if store.rebuild_snapshot(None, None, false).is_ok() {
        store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    }
    store.touch_activity(&store.mode_path(skill));
    CliOutcome::ok(format!("{}\n", json!({"ok": true, "skill": skill, "state_path": Store::display(&store.snapshot_path()), "active": false, "current_phase": "complete", "mutation_id": mutation, "status": "fresh", "content_sha256": sha})))
}

fn handoff_cmd(store: &Store, from: &str, to: Option<&str>, force: bool) -> CliOutcome {
    let Some(to) = to else { return CliOutcome::fail("gjc state handoff requires --to <skill>") };
    if to == from {
        return CliOutcome::fail(format!("gjc state handoff: --to must differ from caller (both are \"{from}\")"));
    }
    let prior = store.read_mode(from);
    let Some(prior) = prior else {
        return CliOutcome::fail(format!("gjc state {from} handoff: caller is not active (no mode-state file at {})", store.mode_path(from).display()));
    };
    let from_phase = text(&prior, "current_phase").to_string();
    // 원본: `active !== true`이고 (이미 `to`로 넘긴 핸드오프 단계)도 아니면 거절(`force`면 통과).
    if !force && prior.get("active").and_then(Value::as_bool) != Some(true) && !(from_phase == "handoff" && text(&prior, "handoff_to") == to) {
        return CliOutcome::fail(format!("gjc state {from} handoff: caller is not active"));
    }
    if !SKILLS.contains(&to) {
        return CliOutcome::fail(format!("unknown --to: {to}. Expected one of: {}.", skill_list()));
    }
    let gate = match (from, to) {
        ("deep-interview", "ultragoal") => approval::deep_interview_to_ultragoal(store, &prior),
        ("ralplan", "ultragoal") => approval::ralplan_to_ultragoal(store, &prior),
        ("ralplan", _) if approval::planning_stuck(store, &prior) => Err("planning-stuck Ralplan is terminal and cannot hand off".to_string()),
        (_, "ultragoal") => approval::execution_lineage(store, from, &prior),
        _ => Ok(()),
    };
    if let Err(e) = gate {
        return CliOutcome::fail(e);
    }
    let now = now_iso();
    let mutation = format!("{from}:handoff:{to}:{now}");
    let command = format!("gjc state {from} handoff --to {to}");
    let to_initial = initial_phase(to).unwrap_or("");
    // 도착 쪽: 원본처럼 있던 모드 상태(옛 형식은 올리고, 심화 면접은 봉투 정규화)에 핸드오프 필드를 덮는다.
    let existing_callee = store.read_mode(to);
    let to_rev = existing_callee.as_ref().map_or(0, revision) + 1;
    let callee_phase = existing_callee.as_ref().and_then(|c| c.get("current_phase")).and_then(Value::as_str).map(str::to_string);
    let mut callee = existing_callee.as_ref().and_then(Value::as_object).map(|m| maint::normalize_legacy(m, to)).unwrap_or_default();
    if to == "deep-interview" {
        callee = di_stage::normalize(&callee);
    }
    for (k, v) in [("skill", json!(to)), ("version", json!(2)), ("active", json!(true)), ("current_phase", json!(to_initial)), ("handoff_from", json!(from)), ("handoff_at", json!(now)), ("updated_at", json!(now))] {
        callee.insert(k.into(), v);
    }
    if !callee.get("session_id").is_some_and(Value::is_string) {
        callee.insert("session_id".into(), json!(store.session_id));
    }
    callee.shift_remove("state_revision");
    callee.insert("state_revision".into(), json!(to_rev));
    let to_sha = match store.write_mode(to, callee, &ReceiptSpec { owner: "gjc-state-cli", command: &command, mutation_id: &mutation, now: &now, forced: Some(false) }) {
        Ok(s) => s,
        Err(e) => return CliOutcome::fail(e),
    };
    store.audit_line(AuditLine::state(to, "handoff", &mutation, phase_audit(callee_phase.as_deref(), to_initial), force, &[store.mode_path(to)]));
    // 호출 쪽: 핸드오프 단계로 내린다.
    let mut caller = obj(prior.clone());
    caller.remove("receipt");
    caller.insert("active".into(), json!(false));
    caller.insert("current_phase".into(), json!("handoff"));
    caller.insert("handoff_to".into(), json!(to));
    caller.insert("handoff_at".into(), json!(now));
    caller.insert("updated_at".into(), json!(now));
    caller.insert("state_revision".into(), json!(revision(&prior) + 1));
    let from_sha = match store.write_mode(from, caller, &ReceiptSpec { owner: "gjc-state-cli", command: &command, mutation_id: &mutation, now: &now, forced: Some(false) }) {
        Ok(s) => s,
        Err(e) => return CliOutcome::fail(e),
    };
    store.audit_line(AuditLine::state(from, "handoff", &mutation, phase_audit(Some(&from_phase), "handoff"), force, &[store.mode_path(from)]));
    let entries = store
        .upsert_entry(from, "handoff", false, &now, obj(json!({"handoff_to": to, "handoff_at": now, "hud": store.hud(from, "handoff"), "receipt": store.entry_receipt(from)})))
        .and_then(|_| {
            store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(from)]);
            store.upsert_entry(to, to_initial, true, &now, obj(json!({"handoff_from": from, "handoff_at": now, "hud": store.hud(to, to_initial), "receipt": store.entry_receipt(to)})))
        })
        .and_then(|_| {
            store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(to)]);
            store.rebuild_snapshot(Some(to), None, false)
        });
    if let Err(e) = entries {
        return CliOutcome::fail(e);
    }
    store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    // 핸드오프 기록: 줄 하나를 파일로도 적고, 같은 줄을 감사 기록에 다시 붙인다(원본 그대로).
    let (from_path, to_path, snap) = (Store::display(&store.mode_path(from)), Store::display(&store.mode_path(to)), Store::display(&store.snapshot_path()));
    let mut extra = phase_audit(Some(&from_phase), "handoff");
    let record_paths = [store.mode_path(from), store.mode_path(to), store.snapshot_path()];
    let (from_receipt, to_receipt) = (store.read_mode(from).and_then(|m| m.get("receipt").cloned()).unwrap_or(Value::Null), store.read_mode(to).and_then(|m| m.get("receipt").cloned()).unwrap_or(Value::Null));
    let audit_path = store.state_dir().join(format!("{from}-handoff-{to}-audit.json"));
    let mut record = Map::new();
    record.insert("ts".into(), json!(now));
    record.insert("skill".into(), json!(from));
    record.insert("category".into(), json!("state"));
    record.insert("verb".into(), json!("handoff"));
    record.insert("owner".into(), json!("gjc-state-cli"));
    record.insert("mutation_id".into(), json!(mutation));
    for (k, v) in std::mem::take(&mut extra) {
        record.insert(k, v);
    }
    record.insert("forced".into(), json!(force));
    record.insert("paths".into(), json!(record_paths.iter().map(|p| Store::display(p)).collect::<Vec<_>>()));
    record.insert("handoff_at".into(), json!(now));
    record.insert("caller_path".into(), json!(from_path));
    record.insert("callee_path".into(), json!(to_path));
    record.insert("active_state_path".into(), json!(snap));
    record.insert("caller_state_revision".into(), json!(revision(&prior) + 1));
    record.insert("callee_state_revision".into(), json!(to_rev));
    record.insert("caller_receipt".into(), from_receipt);
    record.insert("callee_receipt".into(), to_receipt);
    // 색인 파일은 심화 면접 호출자만 적는다(원본 `writeHandoffAuditIndex`).
    if from == "deep-interview" {
        let _ = write_json(&audit_path, &Value::Object(record.clone()));
        store.audit_line(AuditLine { skill: Some(from), category: "artifact", verb: "write", owner: "gjc-state-cli", mutation_id: &mutation, extra: Map::new(), forced: false, paths: &[audit_path] });
    }
    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(store.state_dir().join("audit.jsonl")) {
        use std::io::Write;
        let _ = writeln!(f, "{}", Value::Object(record));
    }
    let out = json!({
        "ok": true, "from": from, "to": to, "handoff_at": now,
        "phases": {"from": "handoff", "to": to_initial},
        "receipts": {
            "from": {"mutation_id": mutation, "status": "fresh", "content_sha256": from_sha},
            "to": {"mutation_id": mutation, "status": "fresh", "content_sha256": to_sha},
        },
        "paths": {"from": Store::display(&store.mode_path(from)), "to": Store::display(&store.mode_path(to)), "active_state": Store::display(&store.snapshot_path())},
    });
    store.touch_activity(&store.mode_path(from));
    CliOutcome::ok(format!("{out}\n"))
}


/// `gjcn deep-interview …`(원본 `runNativeDeepInterviewCommand`). 단계 동사·`approve-execution`·명세 쓰기(`--write`)·결정화(`--crystallize`)·
/// 심기(`"<idea>"`)를 다룬다.
/// `approve-execution`·`clear`·`handoff`는 원본처럼 `gjc state … --mode deep-interview`로 넘긴다.
pub fn run_deep_interview_cli(args: &[String], cwd: &Path) -> Option<CliOutcome> {
    let env_session = std::env::var("GJC_SESSION_ID").ok();
    if let Some((first, rest)) = args.split_first() {
        let forward = |verb: &str| {
            let mut argv = vec![verb.to_string(), "--mode".into(), "deep-interview".into()];
            argv.extend(rest.iter().cloned());
            run_cli(&argv, cwd, &new_session_id())
        };
        match first.as_str() {
            "approve-execution" | "clear" | "handoff" => return Some(forward(first)),
            verb if di_stage::VERBS.contains(&verb) => return Some(di_stage::run(verb, rest, cwd, env_session.as_deref())),
            _ => {}
        }
    }
    if args.iter().any(|a| a == "--crystallize") {
        return Some(di_crystal::run(args, cwd, env_session.as_deref()));
    }
    if args.iter().any(|a| a == "--write") {
        return Some(di_spec::run(args, cwd, env_session.as_deref()));
    }
    Some(di_seed::run(args, cwd, env_session.as_deref()))
}

/// `gjcn ralplan …`: 합의 계획 실행 심기(원본 `gjc ralplan`).
pub fn run_ralplan_cli(args: &[String], cwd: &Path) -> CliOutcome {
    ralplan::run(args, cwd, std::env::var("GJC_SESSION_ID").ok().as_deref())
}

/// `gjcn ultragoal …`(원본 `gjc ultragoal`). 아직 없는 동사는 `None`.
pub fn run_ultragoal_cli(args: &[String], cwd: &Path) -> Option<CliOutcome> {
    ug_cli::run(args, cwd, std::env::var("GJC_SESSION_ID").ok().as_deref())
}

/// `gjcn autoresearch …`(원본 `gjc autoresearch`).
pub fn run_autoresearch_cli(args: &[String], cwd: &Path) -> CliOutcome {
    autoresearch::run(args, cwd, std::env::var("GJC_SESSION_ID").ok().as_deref())
}

/// `gjcn state` 진입점용: 세션 ID는 `GJC_SESSION_ID`, 없으면 새 uuid.
pub fn new_session_id() -> String {
    std::env::var("GJC_SESSION_ID").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

// ───────────────────────────── 실행기 연결 ─────────────────────────────

/// 활성화가 반영되기까지의 지연(원본 실측: skill-prompt 시작 뒤 약 250ms에 표지와 상태 파일이 함께 바뀐다).
pub const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// 실행기가 스킬 큐에 다는 워크플로 연결: 활성화 심기, 질문 도구 붙이기, `gjc state` 실행.
pub struct Hooks {
    store: Store,
    toolset: Arc<ToolSet>,
}

impl Hooks {
    pub fn new(store: Store, toolset: Arc<ToolSet>) -> Arc<Hooks> {
        Arc::new(Hooks { store, toolset })
    }

    /// 질문 도구를 요청의 도구 목록에 바로 붙인다. 시스템 프롬프트는 [`WorkflowHooks::activated`]에서 고친다(원본 실측: 도구가 먼저 오르고
    /// 프롬프트는 상태 파일이 바뀔 때 따라온다).
    fn attach_ask(&self) {
        self.toolset.attach_kept("ask");
    }

    /// 이어 연 세션에서 번들 워크플로가 진행 중이면 질문 도구를 되붙인다(원본 `#attachAskToolIfWorkflowActive`).
    pub fn restore(&self) {
        if self.store.active_entries().iter().any(|e| SKILLS.contains(&text(e, "skill"))) {
            self.attach_ask();
            self.toolset.refresh_prompt();
        }
    }
}

impl WorkflowHooks for Hooks {
    fn prompt_started(&self, _skill: &str) {
        self.attach_ask();
    }

    fn activated(&self, skill: &str, args: &str) {
        if let Err(e) = self.store.seed_activation_with_args(skill, Some(args), None) {
            eprintln!("Warning: failed to seed workflow state for {skill}: {e}");
        }
        self.toolset.refresh_prompt();
    }

    fn phase(&self, skill: &str) -> Option<String> {
        self.store.phase(skill)
    }

    fn run_state(&self, args: &[String]) -> NativeStateOutcome {
        let done = run_cli(args, &self.store.cwd, &self.store.session_id);
        NativeStateOutcome { status: done.code, stderr: done.stderr }
    }

    fn has_sanctioned_ralplan_final_admission(&self, _session_id: &str) -> bool {
        approval::sanctioned_admission(&self.store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> CliOutcome {
        run_cli(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), dir, "s-1")
    }

    #[test]
    fn 세션_폴더는_id를_인코딩하고_점을_바꾼다() {
        let store = Store::new(Path::new("/w"), "a.b/c");
        assert_eq!(store.state_dir(), PathBuf::from("/w/.gjc/_session-a%2Eb%2Fc/state"));
    }

    #[test]
    fn 내용_해시는_키_순서와_영수증_해시를_무시하고_개정_번호를_포함한다() {
        let a = json!({"b": 1, "a": {"y": 2, "x": 1}, "receipt": {"content_sha256": {"value": "x"}}, "state_revision": 1});
        let b = json!({"state_revision": 1, "a": {"x": 1, "y": 2}, "b": 1, "receipt": {}});
        assert_eq!(content_hash(&a), content_hash(&b));
        let c = json!({"b": 1, "a": {"y": 2, "x": 1}, "receipt": {}, "state_revision": 2});
        assert_ne!(content_hash(&a), content_hash(&c));
    }

    #[test]
    fn 심으면_모드_상태와_진행_항목과_스냅숏이_생긴다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("deep-interview").unwrap();
        let mode = store.read_mode("deep-interview").unwrap();
        assert_eq!(mode["current_phase"], "interviewing");
        assert_eq!(mode["threshold"], 0.05);
        assert_eq!(mode["receipt"]["owner"], "gjc-hook");
        assert_eq!(mode["state_revision"], 1);
        let sha = mode["receipt"]["content_sha256"]["value"].as_str().unwrap().to_string();
        assert_eq!(sha, content_hash(&mode));
        let snap = store.snapshot().unwrap();
        assert_eq!(snap["skill"], "deep-interview");
        assert_eq!(snap["initialized_mode"], "deep-interview");
        assert_eq!(snap["active_skills"].as_array().unwrap().len(), 1);
        assert_eq!(store.phase("deep-interview").as_deref(), Some("interviewing"));
    }

    #[test]
    fn 하류_스킬을_심으면_상류_항목이_지워진다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("deep-interview").unwrap();
        store.seed_activation("ralplan").unwrap();
        assert!(!store.entry_path("deep-interview").exists());
        assert!(store.read_mode("deep-interview").is_some(), "모드 상태 파일은 남는다");
        let active = store.active_entries();
        assert_eq!(active.len(), 1);
        assert_eq!(text(&active[0], "skill"), "ralplan");
        assert_eq!(store.read_mode("ralplan").unwrap()["repository_binding"]["schema"], "gjc.repository_binding.v1");
    }

    #[test]
    fn 이미_진행_중인_상태는_다시_심어도_덮어쓰지_않는다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("ralplan").unwrap();
        let first = store.read_mode("ralplan").unwrap();
        store.seed_activation("ralplan").unwrap();
        assert_eq!(store.read_mode("ralplan").unwrap(), first);
    }

    #[test]
    fn 핸드오프로_올라온_진행_항목은_스킬을_불러도_그대로_둔다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("ralplan").unwrap();
        let mut lineage = Map::new();
        lineage.insert("handoff_from".into(), json!("ralplan"));
        store.upsert_entry("ultragoal", "goal-planning", true, &now_iso(), lineage).unwrap();
        let (ralplan, ultragoal) = (fs::read(store.entry_path("ralplan")).unwrap(), fs::read(store.entry_path("ultragoal")).unwrap());
        store.seed_activation("ultragoal").unwrap();
        assert_eq!(fs::read(store.entry_path("ultragoal")).unwrap(), ultragoal, "계보가 든 항목을 새로 쓰지 않는다");
        assert_eq!(fs::read(store.entry_path("ralplan")).unwrap(), ralplan, "상류 항목도 지우지 않는다");
        assert!(store.read_mode("ultragoal").is_none(), "모드 상태도 심지 않는다");
    }

    #[test]
    fn 심화_면접이_면접_중이면_stop이_막고_교체되면_풀린다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        assert_eq!(store.stop_reason(), None);
        store.seed_activation("deep-interview").unwrap();
        assert_eq!(store.stop_reason().as_deref(), Some(DEEP_INTERVIEW_INTERVIEWING_STOP));
        store.seed_activation("ralplan").unwrap();
        assert_eq!(store.stop_reason().as_deref(), Some("gjc_skill_ralplan_planner"));
    }

    #[test]
    fn 핸드오프_단계의_심화_면접은_stop을_풀지_않고_다른_스킬은_푼다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("autoresearch").unwrap();
        assert_eq!(store.stop_reason().as_deref(), Some("gjc_skill_autoresearch_intake"));
        assert_eq!(run(t.path(), &["autoresearch", "write", "--input", r#"{"current_phase":"handoff"}"#, "--force"]).code, 0);
        assert_eq!(store.stop_reason(), None);
    }

    #[test]
    fn 질문_단계는_의도_계약이_있어야_사후_위상으로_넘어간다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        assert_eq!(store.deep_interview_ask_stage(), None);
        store.seed_activation("deep-interview").unwrap();
        assert_eq!(store.deep_interview_ask_stage(), Some(AskStage::Topology));
        assert_eq!(run(t.path(), &["deep-interview", "write", "--input", r#"{"state":{"intent_contract":{"x":1}}}"#]).code, 0);
        assert_eq!(store.deep_interview_ask_stage(), None, "무결성을 못 보이는 계약은 단계가 없다");
        let bad = r#"{"state":{"intent_contract":{"version":1,"items":[{"id":"artifact:report","category":"artifact","statement":"write the report"},{"id":"constraint:no-net","category":"constraint","statement":"no network"}],"digest":"0000000000000000000000000000000000000000000000000000000000000000","confirmation_round":0,"confirmation_answer_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","confirmation_evidence":"answer_hash:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#;
        assert_eq!(run(t.path(), &["deep-interview", "write", "--input", bad]).code, 0);
        assert_eq!(store.deep_interview_ask_stage(), None, "다이제스트가 어긋나면 단계가 없다");
        let contract = r#"{"state":{"intent_contract":{"version":1,"items":[{"id":"artifact:report","category":"artifact","statement":"write the report"},{"id":"constraint:no-net","category":"constraint","statement":"no network"}],"digest":"b16ea04756da91f1bd43978c2faf31612e207445fb57605b0da0014e33922198","confirmation_round":0,"confirmation_answer_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","confirmation_evidence":"answer_hash:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#;
        assert_eq!(run(t.path(), &["deep-interview", "write", "--input", contract]).code, 0);
        assert_eq!(store.deep_interview_ask_stage(), Some(AskStage::PostTopology));
    }

    #[test]
    fn 쓰기는_입력을_합치고_영수증과_해시를_채운다() {
        let t = tempfile::tempdir().unwrap();
        let out = run(t.path(), &["deep-interview", "write", "--input", r#"{"current_phase":"interviewing","note":"x"}"#]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["current_phase"], "interviewing");
        let store = Store::new(t.path(), "s-1");
        let mode = store.read_mode("deep-interview").unwrap();
        assert_eq!(mode["note"], "x");
        assert_eq!(mode["state"]["rounds"], json!([]));
        assert_eq!(mode["receipt"]["owner"], "gjc-state-cli");
        assert_eq!(mode["receipt"]["command"], "gjc state deep-interview write");
        assert_eq!(v["content_sha256"]["value"], json!(content_hash(&mode)));
        let second = run(t.path(), &["deep-interview", "write", "--input", r#"{"note":"y"}"#]);
        assert_eq!(second.code, 0);
        assert_eq!(store.read_mode("deep-interview").unwrap()["state_revision"], 2);
    }

    #[test]
    fn 허용되지_않는_단계_전이는_force가_있어야_통과한다() {
        let t = tempfile::tempdir().unwrap();
        run(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"architect"}"#]);
        let bad = run(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"final"}"#]);
        assert_eq!((bad.code, bad.stderr.as_str()), (2, "invalid ralplan phase transition from architect to final; use --force to bypass"));
        assert_eq!(run(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"final"}"#, "--force"]).code, 0);
    }

    #[test]
    fn 오류_문구와_종료_코드() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(run(t.path(), &["write", "--input", r#"{"skill":"bogus"}"#]).stderr, "unknown --mode: bogus. Expected one of: deep-interview, ralplan, ultragoal, autoresearch.");
        assert_eq!(run(t.path(), &["write", "--input", "[]", "--mode", "ralplan"]).stderr, "--input must be a JSON object");
        assert_eq!(run(t.path(), &["status"]).stderr, "gjc state status requires --mode <skill>, positional <skill>, input.skill, or an active workflow in the current session active state");
        assert_eq!(run(t.path(), &["read", "--json"]).stdout, "{}\n");
        assert_eq!(run(t.path(), &["deep-interview", "handoff", "--to", "ralplan"]).stderr, format!("gjc state deep-interview handoff: caller is not active (no mode-state file at {}/.gjc/_session-s-1/state/deep-interview-state.json)", t.path().display()));
        assert_eq!(run(t.path(), &["deep-interview", "handoff", "--to", "deep-interview"]).stderr, "gjc state handoff: --to must differ from caller (both are \"deep-interview\")");
        assert_eq!(run(t.path(), &["ralplan", "approve-execution"]).stderr, "execution approval requires valid workflow state");
    }

    #[test]
    fn 핸드오프는_호출_쪽을_내리고_도착_쪽을_심는다() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::new(t.path(), "s-1");
        store.seed_activation("deep-interview").unwrap();
        let out = run(t.path(), &["deep-interview", "handoff", "--to", "ralplan", "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
        assert_eq!(v["phases"], json!({"from": "handoff", "to": "planner"}));
        let from = store.read_mode("deep-interview").unwrap();
        assert_eq!((from["active"].clone(), from["current_phase"].clone()), (json!(false), json!("handoff")));
        assert_eq!(store.read_mode("ralplan").unwrap()["handoff_from"], "deep-interview");
        assert!(store.state_dir().join("deep-interview-handoff-ralplan-audit.json").exists());
        assert_eq!(store.snapshot().unwrap()["skill"], "ralplan");
    }

    #[test]
    fn ralplan에서_ultragoal로는_최종_계획_증거가_없으면_거절된다() {
        let t = tempfile::tempdir().unwrap();
        Store::new(t.path(), "s-1").seed_activation("ralplan").unwrap();
        let out = run(t.path(), &["ralplan", "handoff", "--to", "ultragoal", "--force"]);
        assert_eq!((out.code, out.stderr.as_str()), (2, "Ralplan execution handoff requires non-stuck verified final plan evidence"));
    }

    #[test]
    fn 정리는_종결_단계로_내리고_이미_끝난_상태는_force가_필요하다() {
        let t = tempfile::tempdir().unwrap();
        run(t.path(), &["ralplan", "write", "--input", r#"{"current_phase":"intent"}"#]);
        let out = run(t.path(), &["ralplan", "clear", "--json"]);
        let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
        assert_eq!((v["active"].clone(), v["current_phase"].clone()), (json!(false), json!("complete")));
        let again = run(t.path(), &["ralplan", "clear"]);
        assert_eq!(again.stderr, "existing state for ralplan is stale (mode-state is already terminal (complete)); use --force to clear");
        assert_eq!(run(t.path(), &["ralplan", "clear", "--force"]).code, 0);
    }

    #[test]
    fn 읽기_상태_계약_그래프() {
        let t = tempfile::tempdir().unwrap();
        Store::new(t.path(), "s-1").seed_activation("ralplan").unwrap();
        let status = run(t.path(), &["status", "--mode", "ralplan"]);
        assert_eq!(status.stdout, "ralplan: phase=planner fresh next=intent,architect,handoff\n");
        let read = run(t.path(), &["ralplan", "read"]);
        assert!(read.stdout.starts_with("# ralplan state\n\n- Current phase: planner\n- Valid next transitions: intent, architect, handoff\n- Key fields:\n  - active: true\n"), "{}", read.stdout);
        assert!(read.stdout.contains("- Receipt: fresh\n  - mutation_id: ralplan:"));
        let by_active = run(t.path(), &["read", "--json"]);
        assert!(by_active.stdout.contains("\"skill\": \"ralplan\""), "활성 워크플로가 대상이 된다");
        assert_eq!(run(t.path(), &["deep-interview", "contract"]).stdout, "# deep-interview state contract\n\n");
        let graph = run(t.path(), &["graph"]).stdout;
        assert!(graph.starts_with("deep-interview (Deep Interview)\nstates:\n  - interviewing (initial)\n  - handoff (terminal)\n  - complete (terminal)\ntransitions:\n"));
        assert!(graph.contains("\n\nultragoal (Ultragoal)\nstates:\n  - missing (terminal)\n"));
    }

    #[test]
    fn deep_interview_활성화_시딩은_플래그와_설정을_반영하고_재호출시_보존한다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let agent = tempfile::tempdir().unwrap();
        let agent_dir = fs::canonicalize(agent.path()).unwrap();
        fs::write(agent_dir.join("config.yml"), "gjc:\n  deepInterview:\n    ambiguityThreshold: 0.25\n").unwrap();

        let store = Store::new(&cwd, "s-di-8075");
        store.seed_activation_with_args("deep-interview", Some("--quick build thing"), Some(&agent_dir)).unwrap();
        let state = store.read_mode("deep-interview").unwrap();
        assert_eq!(state["threshold"], json!(0.25));
        assert_eq!(state["threshold_source"], json!(fs::canonicalize(agent_dir.join("config.yml")).unwrap().display().to_string()));

        // 이미 활성인 상태에서 다른 인자로 재호출해도 기존 기준값을 덮지 않는다.
        store.seed_activation_with_args("deep-interview", Some("--threshold 0.9 another"), Some(&agent_dir)).unwrap();
        assert_eq!(store.read_mode("deep-interview").unwrap()["threshold"], json!(0.25));

        // 명시 --threshold는 설정을 이긴다.
        let store2 = Store::new(&cwd, "s-di-8075-flag");
        store2.seed_activation_with_args("deep-interview", Some("--threshold 0.42 build"), Some(&agent_dir)).unwrap();
        let state2 = store2.read_mode("deep-interview").unwrap();
        assert_eq!(state2["threshold"], json!(0.42));
        assert_eq!(state2["threshold_source"], json!("flag:--threshold"));
    }

    #[test]
    fn deep_interview_조기종료_필드가_저장되고_null로_지워진다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let seed = di_seed::run(&["--quick", "build cli"].into_iter().map(str::to_string).collect::<Vec<_>>(), &cwd, Some("s-di-7868"));
        assert_eq!(seed.code, 0, "{}", seed.stderr);

        let write_out = di_stage::run(
            "write",
            &[
                "--input",
                r#"{"state":{"exit_reason":"user_enough","exit_round":2,"exit_ambiguity":0.42}}"#,
                "--json",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
            &cwd,
            Some("s-di-7868"),
        );
        assert_eq!(write_out.code, 0, "{}", write_out.stderr);
        let store = Store::new(&cwd, "s-di-7868");
        let saved = store.read_mode("deep-interview").unwrap();
        assert_eq!(saved["state"]["exit_reason"], json!("user_enough"));
        assert_eq!(saved["state"]["exit_round"], json!(2));
        assert_eq!(saved["state"]["exit_ambiguity"], json!(0.42));
        assert_eq!(saved["state"]["threshold"], json!(0.6));
        assert_eq!(saved["state"]["current_ambiguity"], json!(1));

        // null로 조기 종료 필드 지우기.
        let clear_out = di_stage::run(
            "write",
            &[
                "--input",
                r#"{"state":{"exit_reason":null,"exit_round":null,"exit_ambiguity":null}}"#,
                "--json",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
            &cwd,
            Some("s-di-7868"),
        );
        assert_eq!(clear_out.code, 0, "{}", clear_out.stderr);
        let cleared = store.read_mode("deep-interview").unwrap();
        assert!(cleared["state"].get("exit_reason").is_none());
        assert!(cleared["state"].get("exit_round").is_none());
        assert!(cleared["state"].get("exit_ambiguity").is_none());
    }
}
