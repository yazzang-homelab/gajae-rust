//! 헤드리스 호스트의 워크플로 게이트 저장소(원본 `modes/shared/agent-wire/workflow-gate-broker.ts`의 `WorkflowGateBroker`·`FileGateStore`·
//! `BrokerWorkflowGateEmitter`의 질문 길 부분)와 `workflow.gate_answer`·`workflow.plan_approve`(원본 `sdk/bus/index.ts` 3600–3740의 `answerGate`·`approvePlan`).
//!
//! 브로커가 띄운 헤드리스 호스트에는 선택창이 없어 `ask` 도구가 질문마다 게이트를 열고(`emitGate`) 답을 기다린다. 게이트는 조회 Q12
//! (`getGates` → `listWorkflowGateQueryRecords`)로 보이고 `workflow.gate_answer`로 답한다. 기록은 세션 상태 폴더의 `workflow-gates.json`에
//! 원본과 같은 모양으로 남아(`FileGateStore`), 같은 세션을 이어받는 다른 호스트가 게이트 번호를 이어 쓰고 앞 프로세스의 대기·미완 기록을 격리한다.
//!
//! 원본과 다른 점
//! - 질문 게이트(`stage`가 `deep-interview`·`ralplan`, 종류가 `question`·`approval`·`execution`)의 모양만 만든다. 실행 승인 게시 확인
//!   (`captureExecutionApprovalPresentation`)·딥 인터뷰 라운드 기록·텔레그램 알림 제시(`gatePresentations`)·ACK 정책은 옮기지 않았다(ACK 정책은
//!   늘 `none`).
//! - 원본의 `workflow_gate` 알림 게시(`onGateEmitted`)는 SDK 이벤트 링에 아무것도 싣지 않는 것이 실측이라 이벤트를 내지 않는다.
//! - 기록 파일이 깨져 있으면 원본처럼 `corrupt`로 거절한다(파일을 `.corrupt-<ms>`로 옮겨 둔다). 원본의 v0(버전 없는) 기록 이주는 옮기지 않았다.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use gjc_coordinator::gate_codec::{gate_answer_errors, schema_hash};
use gjc_coordinator::public::{canonical_json, sha256_hex};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

/// 원본 `MAX_ACCEPTED_WORKFLOW_GATE_QUERY_RECORDS`.
const MAX_ACCEPTED_QUERY_RECORDS: usize = 32;
const FILE_VERSION: u64 = 1;

/// 열 게이트(원본 `OpenGateInput`).
pub struct GateInput {
    pub stage: String,
    pub kind: String,
    pub schema: Value,
    pub options: Vec<Value>,
    pub context: Value,
}

/// 오류 코드가 붙은 거절. 제어 응답의 `error`가 된다(원본 `errorResponse`가 코드를 거른 뒤의 모양).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateError {
    pub code: &'static str,
    pub message: String,
}

fn gone(message: &str) -> GateError {
    GateError { code: "resource_gone", message: message.into() }
}

struct State {
    counters: Map<String, Value>,
    gates: Map<String, Value>,
    runtime_instance_id: Option<String>,
    /// 지금 답을 기다리는 게이트의 약속(원본 `#waiters`). 있으면 "살아 있는 이어가기"다.
    waiters: HashMap<String, oneshot::Sender<Value>>,
    /// 이 프로세스가 연 적이 있는 게이트(원본의 제시 보존 `presentations`: 직접 제어가 이미 아는 게이트).
    known: HashSet<String>,
}

pub struct Gates {
    session_id: String,
    instance_id: String,
    file: PathBuf,
    state: Mutex<State>,
    /// 지금 도는 턴 id(원본 `setRuntimeTurnProvider`).
    turn: Mutex<Option<String>>,
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn run_short(session_id: &str) -> String {
    let kept: String = session_id.chars().filter(char::is_ascii_alphanumeric).collect();
    let tail: String = kept.chars().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect();
    if tail.is_empty() { "run".into() } else { tail }
}

fn answer_hash(answer: &Value) -> String {
    sha256_hex(&canonical_json(Some(answer)))
}

fn response_hash(gate_id: &str, answer: &Value) -> String {
    sha256_hex(&canonical_json(Some(&json!({"gate_id": gate_id, "answer": answer}))))
}

fn text<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

impl Gates {
    /// 세션 상태 폴더의 기록을 읽어(없으면 빈 것) 이 프로세스를 새 실행 주인으로 올린다(원본 `beginRuntimeInstance`):
    /// 앞 주인의 대기 게이트와 미완 수락 게이트는 격리한다.
    pub fn open(session_id: &str, file: PathBuf) -> Result<Gates, String> {
        let mut state = State { counters: Map::new(), gates: Map::new(), runtime_instance_id: None, waiters: HashMap::new(), known: HashSet::new() };
        match std::fs::read_to_string(&file) {
            Ok(raw) => {
                let parsed = serde_json::from_str::<Value>(&raw).ok().filter(|v| v.get("version") == Some(&json!(FILE_VERSION)) && v["counters"].is_object() && v["gates"].is_object());
                let Some(parsed) = parsed else {
                    let quarantine = format!("{}.corrupt-{}", file.display(), chrono::Utc::now().timestamp_millis());
                    let _ = std::fs::rename(&file, &quarantine);
                    return Err(format!("corrupt gate store at {} (quarantined to {quarantine}): invalid gate store at {}", file.display(), file.display()));
                };
                state.counters = parsed["counters"].as_object().cloned().unwrap_or_default();
                state.gates = parsed["gates"].as_object().cloned().unwrap_or_default();
                state.runtime_instance_id = parsed.get("runtimeInstanceId").and_then(Value::as_str).map(str::to_string);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("corrupt gate store at {}: {e}", file.display())),
        }
        let gates = Gates { session_id: session_id.to_string(), instance_id: uuid::Uuid::new_v4().to_string(), file, state: Mutex::new(state), turn: Mutex::new(None) };
        gates.begin_runtime_instance()?;
        Ok(gates)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn begin_runtime_instance(&self) -> Result<(), String> {
        let mut state = self.lock();
        if state.runtime_instance_id.as_deref() == Some(self.instance_id.as_str()) {
            return Ok(());
        }
        let prior = state.runtime_instance_id.clone();
        let now = now_iso();
        for record in state.gates.values_mut() {
            if prior.is_none() || text(record, "ownerInstanceId") != prior.as_deref() {
                continue;
            }
            let reason = match (text(record, "status"), record["advanced"].as_bool()) {
                (Some("pending"), _) => "orphaned_after_process_restart",
                (Some("accepted"), Some(false)) => "accepted_unadvanced_after_process_restart",
                _ => continue,
            };
            record["status"] = json!("quarantined");
            record["lifecycle"] = json!({"state": "quarantined", "reason": reason, "quarantinedAt": now});
        }
        state.runtime_instance_id = Some(self.instance_id.clone());
        // 원본은 빈 저장소면 아직 아무것도 쓰지 않는다(첫 변경 때 같이 쓴다).
        if state.gates.is_empty() && state.counters.is_empty() {
            return Ok(());
        }
        self.flush(&state)
    }

    /// 임시 파일에 쓰고 이름을 바꿔 부분 파일이 보이지 않게 한다(원본 `flushState`).
    fn flush(&self, state: &State) -> Result<(), String> {
        let mut file = Map::new();
        file.insert("version".into(), json!(FILE_VERSION));
        file.insert("counters".into(), Value::Object(state.counters.clone()));
        file.insert("gates".into(), Value::Object(state.gates.clone()));
        if let Some(id) = &state.runtime_instance_id {
            file.insert("runtimeInstanceId".into(), json!(id));
        }
        let body = serde_json::to_string_pretty(&Value::Object(file)).map_err(|e| e.to_string())?;
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("gate store write failed: {e}"))?;
        }
        let tmp = PathBuf::from(format!("{}.tmp-{}-{}", self.file.display(), std::process::id(), chrono::Utc::now().timestamp_millis()));
        std::fs::write(&tmp, body).map_err(|e| format!("gate store write failed: {e}"))?;
        std::fs::rename(&tmp, &self.file).map_err(|e| format!("gate store write failed: {e}"))
    }

    /// 지금 도는 턴 id를 바꾼다(실행을 열 때 `commandId:turnId`와 같이).
    pub fn set_turn(&self, turn: Option<String>) {
        *self.turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = turn;
    }

    /// 게이트를 열고(대기 기록을 먼저 남긴다) 답을 받을 약속을 돌려준다(원본 `emitGate`·`openGate`).
    pub fn emit(&self, input: GateInput) -> Result<(String, oneshot::Receiver<Value>), String> {
        let turn = self.turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let mut state = self.lock();
        let next = state.counters.get(&input.stage).and_then(Value::as_u64).unwrap_or(0) + 1;
        state.counters.insert(input.stage.clone(), json!(next));
        let gate_id = format!("wg_{}_{}_{next:06}", run_short(&self.session_id), input.stage);
        let mut gate = Map::new();
        gate.insert("type".into(), json!("workflow_gate"));
        gate.insert("gate_id".into(), json!(gate_id));
        gate.insert("stage".into(), json!(input.stage));
        gate.insert("kind".into(), json!(input.kind));
        let hash = schema_hash(&input.schema);
        gate.insert("schema".into(), input.schema);
        gate.insert("schema_hash".into(), json!(hash));
        gate.insert("options".into(), Value::Array(input.options));
        gate.insert("context".into(), input.context);
        gate.insert("created_at".into(), json!(now_iso()));
        gate.insert("required".into(), json!(true));
        if let Some(turn) = turn.filter(|t| !t.is_empty()) {
            gate.insert("runtime_turn_id".into(), json!(turn));
        }
        let record = json!({"gate": Value::Object(gate), "status": "pending", "ownerInstanceId": self.instance_id, "advanced": false});
        state.gates.insert(gate_id.clone(), record);
        let (tx, rx) = oneshot::channel();
        state.waiters.insert(gate_id.clone(), tx);
        state.known.insert(gate_id.clone());
        self.flush(&state)?;
        Ok((gate_id, rx))
    }

    /// 대기 중인 게이트를 거둔다(원본 `quarantineGate`·`loseContinuation`): 이어가기를 놓고 `continuation_owner_lost`로 격리한다.
    pub fn revoke(&self, gate_id: &str) {
        let mut state = self.lock();
        state.waiters.remove(gate_id);
        let Some(record) = state.gates.get_mut(gate_id) else { return };
        if text(record, "ownerInstanceId") != Some(self.instance_id.as_str()) || text(record, "status") == Some("quarantined") || (text(record, "status") == Some("accepted") && record["advanced"] == json!(true)) {
            return;
        }
        record["status"] = json!("quarantined");
        record["advanced"] = json!(false);
        record["lifecycle"] = json!({"state": "quarantined", "reason": "continuation_owner_lost", "quarantinedAt": now_iso()});
        let _ = self.flush(&state);
    }

    fn live(&self, state: &State, record: &Value) -> bool {
        text(record, "ownerInstanceId") == Some(self.instance_id.as_str()) && record["gate"]["gate_id"].as_str().is_some_and(|id| state.waiters.contains_key(id))
    }

    /// Q12의 항목(원본 `listWorkflowGateQueryRecords`): 대기 → 수락(최근 순, 32개) → 격리 진단.
    pub fn query_records(&self) -> Vec<Value> {
        let state = self.lock();
        let with = |gate: &Value, extra: Value| {
            let mut item = gate.as_object().cloned().unwrap_or_default();
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                item.insert(k, v);
            }
            Value::Object(item)
        };
        let gate_id = |record: &Value| text(&record["gate"], "gate_id").unwrap_or("").to_string();
        let mut pending: Vec<&Value> = state.gates.values().filter(|r| text(r, "status") == Some("pending") && self.live(&state, r)).collect();
        pending.sort_by(|a, b| text(&a["gate"], "created_at").cmp(&text(&b["gate"], "created_at")).then_with(|| gate_id(a).cmp(&gate_id(b))));
        let mut out: Vec<Value> = pending
            .into_iter()
            .map(|r| with(&r["gate"], json!({"id": format!("pending:{}", gate_id(r)), "tag": "pending", "answer_recorded": false})))
            .collect();
        let mut accepted: Vec<&Value> = state.gates.values().filter(|r| text(r, "status") == Some("accepted")).collect();
        let resolved = |r: &Value| text(&r["resolution"], "resolved_at").unwrap_or("").to_string();
        accepted.sort_by(|a, b| resolved(b).cmp(&resolved(a)).then_with(|| gate_id(b).cmp(&gate_id(a))));
        for r in accepted.into_iter().take(MAX_ACCEPTED_QUERY_RECORDS) {
            let resolved_at = text(&r["resolution"], "resolved_at").or_else(|| text(&r["gate"], "created_at")).unwrap_or("").to_string();
            let disposition = if r["advanced"] == json!(true) {
                if text(r, "ownerInstanceId") == Some(self.instance_id.as_str()) { "advanced" } else { "unknown" }
            } else if r["terminalized"] == json!(true) {
                "terminalized"
            } else {
                "accepted"
            };
            out.push(with(&r["gate"], json!({"id": format!("diagnostic:{}", gate_id(r)), "tag": "accepted", "answer_recorded": true, "resolved_at": resolved_at, "post_accept_disposition": disposition})));
        }
        let mut quarantined: Vec<&Value> = state.gates.values().filter(|r| text(r, "status") == Some("quarantined") && r.get("lifecycle").is_some()).collect();
        let at = |r: &Value| text(&r["lifecycle"], "quarantinedAt").unwrap_or("").to_string();
        quarantined.sort_by(|a, b| at(a).cmp(&at(b)).then_with(|| gate_id(a).cmp(&gate_id(b))));
        for r in quarantined {
            out.push(with(&r["gate"], json!({"id": format!("diagnostic:{}", gate_id(r)), "tag": "quarantined", "lifecycle": r["lifecycle"], "answer_recorded": r.get("answer").is_some()})));
        }
        out
    }

    /// 원본 `answerGate`·`approvePlan`. `plan`이면 `workflow.plan_approve`(답은 `choice`, 멱등 키는 게이트 id).
    pub fn answer(&self, plan: bool, id: &str, answer: &Value, expected_session: Option<&Value>, key: Option<&str>) -> Result<Value, GateError> {
        let (subject, uncertain) = if plan { ("Workflow plan", "Workflow plan resolution outcome is uncertain.") } else { ("Workflow gate", "Workflow gate resolution outcome is uncertain.") };
        // 원본은 `expectedSessionId !== undefined && !== getSessionId()`로 거른다(문자열이 아니어도 다르면 거절).
        if expected_session.is_some_and(|e| e.as_str() != Some(self.session_id.as_str())) {
            return Err(gone(&format!("{subject} session does not match this endpoint.")));
        }
        let key = if plan { id } else { key.unwrap_or(id) };
        let mut state = self.lock();
        let hash = response_hash(id, answer);
        if let Some(record) = state.gates.get(id).cloned() {
            // `lookupCompletedResolution`.
            let status = text(&record, "status");
            if matches!(status, Some("accepted" | "quarantined")) && text(&record, "responseHash").is_some() {
                let same_key = text(&record, "idempotencyKey") == Some(key);
                let same_body = text(&record, "responseHash") == Some(hash.as_str());
                if same_key && !same_body {
                    return Err(GateError { code: "idempotency_conflict", message: format!("idempotency_conflict: gate {id} resolved with a different body") });
                }
                if same_key && same_body {
                    // 앞 프로세스의 기록이거나 끝나지 않은 기록이면 증명할 수 없어 불확실이다.
                    if text(&record, "ownerInstanceId") == Some(self.instance_id.as_str()) && record["terminalized"] == json!(true) && record["advanced"] == json!(true) && record["resolution"].is_object() {
                        return Ok(record["resolution"].clone());
                    }
                    return Err(GateError { code: "terminal_uncertain", message: uncertain.into() });
                }
                return Err(GateError { code: "already_resolved", message: format!("already_resolved: gate {id}") });
            }
        }
        // `prepareDirectControl`: 이 프로세스가 모르는 게이트는 더 답할 수 없다.
        if !state.known.contains(id) {
            return Err(gone(&format!("{subject} is no longer answerable.")));
        }
        // `prepareTerminalization`: 대기 중이고 살아 있는 이어가기가 있어야 한다(거둔 게이트는 증명이 없다).
        let live = state.gates.get(id).is_some_and(|r| text(r, "status") == Some("pending") && self.live(&state, r));
        if !live {
            return Err(gone(&format!("{subject} lacks a terminalization proof.")));
        }
        let record = state.gates.get(id).cloned().unwrap_or(Value::Null);
        let errors = gate_answer_errors(&record["gate"]["schema"], answer);
        let digest = answer_hash(answer);
        if !errors.is_empty() {
            // 틀린 답은 게이트를 대기로 둔 채 `rejected`로 돌려준다.
            return Ok(json!({
                "gate_id": id, "status": "rejected", "answer_hash": digest, "resolved_at": now_iso(),
                "error": {"code": "invalid_workflow_gate_answer", "gate_id": id, "schema_hash": record["gate"]["schema_hash"], "errors": errors},
            }));
        }
        let disposition = classify_disposition(&record["gate"], answer);
        let resolution = json!({"gate_id": id, "status": "accepted", "answer_hash": digest, "resolved_at": now_iso()});
        let accepted = json!({
            "gate": record["gate"], "status": "accepted", "ownerInstanceId": self.instance_id, "idempotencyKey": key, "responseHash": hash,
            "answer": answer, "resolution": resolution, "advanced": true, "terminalized": true, "semanticDisposition": disposition,
            "resolutionOrigin": {"kind": "generic", "channel": "sdk"},
            "ackPolicy": {"kind": "none", "reason": if disposition == "commit" { "non_telegram" } else { "semantic_noncommit" }},
            "terminalProof": "not_published",
        });
        state.gates.insert(id.to_string(), accepted);
        let waiter = state.waiters.remove(id);
        self.flush(&state).map_err(|m| GateError { code: "internal", message: m })?;
        if let Some(tx) = waiter {
            let _ = tx.send(answer.clone());
        }
        Ok(resolution)
    }
}

/// 원본 `classifyAskGateDisposition`: 고른 것도 직접 입력도 없으면 질문을 마치지 않는 답이다.
fn classify_disposition(gate: &Value, answer: &Value) -> &'static str {
    if answer.get("action") == Some(&json!("clarify")) {
        return "resolve_without_commit";
    }
    let selected = answer.get("selected").and_then(Value::as_array).is_some_and(|s| !s.is_empty());
    let custom = answer.get("other") == Some(&json!(true)) && answer.get("custom").is_some_and(Value::is_string);
    if gate["context"]["stage_state"]["question_id"].is_string() && !selected && !custom { "resolve_without_commit" } else { "commit" }
}

/// 세션 상태 폴더 안의 기록 파일 경로(원본 `sessionStateDir(cwd, sessionId)/workflow-gates.json`).
pub fn store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("workflow-gates.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_coordinator::gate_codec::build_ask_gate_answer_schema;

    fn open(dir: &Path) -> Gates {
        Gates::open("sess-12345678abcd", store_path(dir)).unwrap()
    }

    fn input() -> GateInput {
        let labels = vec!["a".to_string(), "b".to_string()];
        GateInput {
            stage: "deep-interview".into(),
            kind: "question".into(),
            schema: build_ask_gate_answer_schema(false, false, &labels),
            options: vec![json!({"value": {"selected": ["a"]}, "label": "a"})],
            context: json!({"title": "t", "prompt": "p"}),
        }
    }

    #[test]
    fn 게이트는_대기로_보이고_답하면_수락_진단으로_바뀐다() {
        let dir = tempfile::tempdir().unwrap();
        let gates = open(dir.path());
        let (id, mut rx) = gates.emit(input()).unwrap();
        assert_eq!(id, "wg_5678abcd_deep-interview_000001");
        let items = gates.query_records();
        assert_eq!(items[0]["id"], format!("pending:{id}"));
        assert_eq!(items[0]["tag"], "pending");
        let answer = json!({"selected": ["a"]});
        let done = gates.answer(false, &id, &answer, None, Some("k")).unwrap();
        assert_eq!(done["status"], "accepted");
        assert_eq!(rx.try_recv().unwrap(), answer);
        let items = gates.query_records();
        assert_eq!(items[0]["id"], format!("diagnostic:{id}"));
        assert_eq!(items[0]["post_accept_disposition"], "advanced");
        // 같은 키·같은 본문은 저장된 결과를, 다른 본문은 충돌을, 다른 키는 이미 풀림을 돌려준다.
        assert_eq!(gates.answer(false, &id, &answer, None, Some("k")).unwrap(), done);
        assert_eq!(gates.answer(false, &id, &json!({"selected": ["b"]}), None, Some("k")).unwrap_err().code, "idempotency_conflict");
        assert_eq!(gates.answer(false, &id, &answer, None, Some("other")).unwrap_err().code, "already_resolved");
    }

    #[test]
    fn 틀린_답은_거절되고_게이트는_대기로_남는다() {
        let dir = tempfile::tempdir().unwrap();
        let gates = open(dir.path());
        let (id, _rx) = gates.emit(input()).unwrap();
        let out = gates.answer(false, &id, &json!({"selected": ["zzz"]}), None, None).unwrap();
        assert_eq!(out["status"], "rejected");
        assert_eq!(out["error"]["code"], "invalid_workflow_gate_answer");
        assert_eq!(gates.query_records()[0]["tag"], "pending");
        assert_eq!(gates.answer(false, &id, &json!({}), Some(&json!("other")), None).unwrap_err().code, "resource_gone");
        assert_eq!(gates.answer(false, "wg_none", &json!({}), None, None).unwrap_err().code, "resource_gone");
    }

    #[test]
    fn 거두면_격리_진단이_되고_다음_주인은_번호를_이어_앞_대기를_격리한다() {
        let dir = tempfile::tempdir().unwrap();
        let gates = open(dir.path());
        let (cancelled, _rx) = gates.emit(input()).unwrap();
        gates.revoke(&cancelled);
        let items = gates.query_records();
        assert_eq!(items[0]["tag"], "quarantined");
        assert_eq!(items[0]["lifecycle"]["reason"], "continuation_owner_lost");
        assert_eq!(gates.answer(false, &cancelled, &json!({"selected": ["a"]}), None, None).unwrap_err().code, "resource_gone");
        let (pending, _rx2) = gates.emit(input()).unwrap();
        let next = open(dir.path());
        let reasons: Vec<_> = next.query_records().iter().map(|i| i["lifecycle"]["reason"].clone()).collect();
        assert!(reasons.contains(&json!("orphaned_after_process_restart")));
        let (second, _rx3) = next.emit(input()).unwrap();
        assert!(second.ends_with("000003"), "{second} (앞 주인 {pending})");
    }
}
