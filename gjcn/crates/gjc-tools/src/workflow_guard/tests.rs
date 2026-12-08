//! 원본 시험(`upstream/packages/coding-agent/test/workflow-mutation-guard.test.ts`·
//! `workflow-mutation-hardlink.test.ts`·`monitor-plan-guard.test.ts`)의 사례를 tempfile에 상태 파일을 심어 옮겼다.
//! 각 사례의 출처 줄 번호를 주석에 남긴다.
//! bash 명령 추출은 `bash_targets.rs`(다른 작업 소유)에 달려 있어 `bash`·`monitor`·`recipe` 인자를 쓰는 사례는 넣지 않고,
//! 결정 함수가 받은 `ExtractedTargets` 이후의 갈래(경로 판정·허용 목록·하드링크)를 직접 시험한다.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::decision::{
    self, DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE, GuardInput, RALPLAN_MUTATION_BLOCK_MESSAGE, ULTRAGOAL_GOAL_PLANNING_MUTATION_BLOCK_MESSAGE,
    assert_monitor_mutation_allowed, assert_raw_paths_allowed, assert_workflow_mutation_allowed, is_workflow_mutation_tool, workflow_mutation_decision,
};
use super::paths;
use super::state;

const SID: &str = "session-a";
const NOW: &str = "2026-11-20T00:00:00.000Z";

fn state_dir(cwd: &Path, sid: &str) -> PathBuf {
    cwd.join(".gjc").join(format!("_session-{sid}")).join("state")
}

fn write_json(path: &Path, v: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("{}\n", serde_json::to_string_pretty(v).unwrap())).unwrap();
}

fn write_snapshot(cwd: &Path, sid: &str, v: &Value) {
    write_json(&state_dir(cwd, sid).join("skill-active-state.json"), v);
}

fn write_mode(cwd: &Path, sid: &str, skill: &str, v: &Value) {
    write_json(&state_dir(cwd, sid).join(format!("{skill}-state.json")), v);
}

/// 원본 `writeActiveSkill`(test.ts:84): 스냅숏 + 모드 상태(서명 없음).
fn write_active_skill(cwd: &Path, skill: &str, phase: &str) {
    write_active_skill_at(cwd, skill, phase, SID, NOW);
}

fn write_active_skill_at(cwd: &Path, skill: &str, phase: &str, sid: &str, updated_at: &str) {
    write_snapshot(
        cwd,
        sid,
        &json!({
            "version": 1,
            "active": true,
            "skill": skill,
            "phase": phase,
            "updated_at": updated_at,
            "active_skills": [{"skill": skill, "phase": phase, "active": true, "updated_at": updated_at, "session_id": sid}],
        }),
    );
    write_mode(cwd, sid, skill, &json!({"active": true, "current_phase": phase, "session_id": sid}));
}

/// 원본 `runNativeStateCommand`가 찍는 서명 있는 봉투(`receipt.content_sha256`)를 재현한다.
/// 시험용으로 필요한 최소 필드만 쓴다(검증은 `content_sha256.value`만 본다).
fn write_stamped_mode(cwd: &Path, sid: &str, skill: &str, doc: &Value) {
    let path = state_dir(cwd, sid).join(format!("{skill}-state.json"));
    let mut stamped = doc.clone();
    let mut receipt = stamped.get("receipt").and_then(Value::as_object).cloned().unwrap_or_default();
    receipt.insert(
        "content_sha256".into(),
        json!({"algorithm": "sha256", "value": Value::Null, "covered_path": path.to_string_lossy(), "computed_at": NOW}),
    );
    stamped["receipt"] = Value::Object(receipt);
    let digest = state::envelope_content_sha256(&stamped);
    stamped["receipt"]["content_sha256"]["value"] = json!(digest);
    write_json(&path, &stamped);
}

fn decide(cwd: &Path, tool: &str, args: Value) -> decision::Decision {
    decide_full(cwd, SID, tool, None, None, args)
}

fn decide_full(cwd: &Path, sid: &str, tool: &str, edit_mode: Option<&str>, custom_wire: Option<&str>, args: Value) -> decision::Decision {
    workflow_mutation_decision(&GuardInput {
        cwd,
        scope: None,
        session_id: Some(sid),
        thread_id: None,
        tool_name: tool,
        custom_wire_name: custom_wire,
        edit_mode,
        args: &args,
        force_override: false,
        enforce_workflow_state: true,
    })
    .unwrap()
}

fn assert_err(cwd: &Path, sid: &str, tool: &str, args: Value) -> String {
    assert_workflow_mutation_allowed(&GuardInput {
        cwd,
        scope: None,
        session_id: Some(sid),
        thread_id: None,
        tool_name: tool,
        custom_wire_name: None,
        edit_mode: None,
        args: &args,
        force_override: false,
        enforce_workflow_state: true,
    })
    .unwrap_err()
}

#[test]
fn 도구_이름_목록() {
    // 원본 `WORKFLOW_MUTATION_TOOL_NAMES`·`isWorkflowMutationTool`(src:53~60).
    assert_eq!(decision::WORKFLOW_MUTATION_TOOL_NAMES, ["edit", "write", "ast_edit", "bash", "github", "eval", "python"]);
    assert!(is_workflow_mutation_tool("edit") && !is_workflow_mutation_tool("read") && !is_workflow_mutation_tool("monitor"));
}

#[test]
fn 깊은_면접_단계에서_제품_대상을_막는다() {
    // 원본 test.ts:231 — write/edit(apply_patch)/edit/ast_edit 전부 phase-boundary로 막힌다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");

    let cases: [(String, Value, Option<&str>, Option<&str>); 4] = [
        ("write".into(), json!({"path": "packages/coding-agent/src/foo.ts", "content": "x"}), None, None),
        ("edit".into(), json!({"path": "src/foo.ts", "edits": [{"old_text": "a", "new_text": "b"}]}), None, None),
        ("edit".into(), json!({"input": "*** Begin Patch\n*** Update File: src/foo.ts\n@@\n-a\n+b\n*** End Patch\n"}), Some("apply_patch"), Some("apply_patch")),
        ("ast_edit".into(), json!({"paths": ["packages/**"], "ops": [{"pat": "foo", "out": "bar"}]}), None, None),
    ];
    for (name, args, mode, wire) in cases {
        let d = decide_full(cwd, SID, &name, mode, wire, args);
        assert!(d.blocked, "{name}");
        assert_eq!(d.reason.as_deref(), Some("phase-boundary"), "{name}");
        assert_eq!(d.message.as_deref(), Some(DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE));
        assert!(d.message.as_deref().unwrap().contains("handoff/spec before code edits"));
    }
}

#[test]
fn gjc_경로와_워크플로_상태_대상을_막는다() {
    // 원본 test.ts:258 — `.gjc/specs|plans`는 gjc-target, 상태 파일은 workflow-state-target.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");

    for raw in [".gjc/specs/deep-interview-x.md", ".gjc/plans/plan.md"] {
        let d = decide(cwd, "write", json!({"path": raw, "content": "x"}));
        assert!(d.blocked, "{raw}");
        assert_eq!(d.reason.as_deref(), Some("gjc-target"), "{raw}");
        assert!(d.message.unwrap().contains("runtime-owned"), "{raw}");
    }

    let mut blocked_cases: Vec<(&str, Option<&str>, Option<&str>, Value)> = vec![
        ("write", None, None, json!({"path": ".gjc/state/skill-active-state.json", "content": "{}"})),
        ("write", None, None, json!({"path": ".gjc/state/sessions/session-a/skill-active-state.json", "content": "{}"})),
        ("write", None, None, json!({"path": ".gjc/_session-session-a/state/skill-active-state.json", "content": "{}"})),
    ];
    for skill in ["deep-interview", "ralplan", "ultragoal", "autoresearch"] {
        blocked_cases.push(("write", None, None, json!({"path": format!(".gjc/state/sessions/session-a/{skill}-state.json"), "content": "{}"})));
        blocked_cases.push(("write", None, None, json!({"path": format!(".gjc/_session-session-a/state/{skill}-state.json"), "content": "{}"})));
    }
    blocked_cases.push((
        "edit",
        Some("apply_patch"),
        Some("apply_patch"),
        json!({"input": "*** Begin Patch\n*** Update File: .gjc/state/autoresearch-state.json\n@@\n-a\n+b\n*** End Patch\n"}),
    ));
    blocked_cases.push(("edit", Some("vim"), None, json!({"file": "src/foo.ts", "steps": [{"kbd": [":edit .gjc/state/sessions/session-a/ralplan-state.json<CR>"]}]})));
    blocked_cases.push(("ast_edit", None, None, json!({"paths": [".gjc/state/**/autoresearch-state.json"], "ops": [{"pat": "foo", "out": "bar"}]})));

    for (name, mode, wire, args) in blocked_cases {
        let label = format!("{name} {args}");
        let d = decide_full(cwd, SID, name, mode, wire, args);
        assert!(d.blocked, "{label}");
        match d.reason.as_deref() {
            Some("workflow-state-target") | Some("gjc-target") => assert!(d.message.unwrap().contains("runtime-owned"), "{label}"),
            _ => assert_eq!(d.message.as_deref(), Some(DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE), "{label}"),
        }
    }
}

#[test]
fn 중립_임시는_허용하고_프로젝트·비임시는_막는다() {
    // 원본 test.ts:337.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");

    for raw in [std::env::temp_dir().join("deep-interview-scratch.md").to_string_lossy().into_owned(), "/tmp/deep-interview-scratch.md".to_string()] {
        let d = decide(cwd, "write", json!({"path": raw, "content": "x"}));
        assert!(!d.blocked, "{raw}");
    }
    for raw in ["agent://123", "product/archive.zip:product.ts", "data.sqlite:rows:1", "src/product.ts"] {
        let d = decide(cwd, "write", json!({"path": raw, "content": "x"}));
        assert!(d.blocked, "{raw}");
        assert_eq!(d.message.as_deref(), Some(DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE), "{raw}");
    }
    for raw in [".gjc/specs-evil/plan.md", ".gjc/stateful/data.json"] {
        let d = decide(cwd, "write", json!({"path": raw, "content": "x"}));
        assert!(d.blocked, "{raw}");
        assert!(d.message.unwrap().contains("runtime-owned"), "{raw}");
    }
    let mixed = decide(cwd, "ast_edit", json!({"paths": [".gjc/state/deep-interview-state.json", "packages/**"], "ops": [{"pat": "foo", "out": "bar"}]}));
    assert!(mixed.blocked);
}

#[test]
fn vim_파일_전환으로_gjc에_쓰면_막는다() {
    // 원본 test.ts:741.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    let d = decide_full(cwd, SID, "edit", Some("vim"), None, json!({"file": "packages/coding-agent/src/product.ts", "steps": [{"kbd": [":edit .gjc/specs/deep-interview-x.md<CR>", "iunsafe"]}]}));
    assert!(d.blocked);
    assert!(d.message.unwrap().contains("runtime-owned"));
}

#[test]
fn 종결_단계면_막지_않는다() {
    // 원본 test.ts:759.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "complete");
    let d = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
    assert!(!d.blocked);
}

#[test]
fn 깨진_모드_상태는_열린다() {
    // 원본 test.ts:806·829 — 형이 어긋난 상태·깨진 JSON은 막히지 않고 warn한다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    write_mode(cwd, SID, "deep-interview", &json!({"active": "yes", "current_phase": "interviewing", "session_id": SID}));
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);

    fs::write(state_dir(cwd, SID).join("deep-interview-state.json"), "{").unwrap();
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 지연_날경로_가드와_force_override() {
    // 원본 test.ts:849 — 날 경로도 막히고 force_override는 제품 경로를 푼다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");

    for raw_paths in [vec!["src/product.ts".to_string()], vec![".gjc/specs/deep-interview-x.md".to_string()], vec![]] {
        assert!(assert_raw_paths_allowed(cwd, None, Some(SID), None, &raw_paths, false).is_err(), "{raw_paths:?}");
    }
    assert!(assert_raw_paths_allowed(cwd, None, Some(SID), None, &["src/product.ts".to_string()], true).is_ok());
}

#[test]
fn ralplan_단계에서_막고_임시는_허용한다() {
    // 원본 test.ts:872.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "ralplan", "planner");

    let blocked = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
    assert!(blocked.blocked);
    assert_eq!(blocked.reason.as_deref(), Some("phase-boundary"));
    assert_eq!(blocked.message.as_deref(), Some(RALPLAN_MUTATION_BLOCK_MESSAGE));

    assert!(!decide(cwd, "write", json!({"path": "/tmp/ralplan-scratch.md", "content": "x"})).blocked);
}

#[test]
fn 서명_없는_더_엄한_단계는_남는다() {
    // 원본 test.ts:903 — 활성 항목이 계획을 지났어도 서명 없는 모드 상태의 더 막는 단계는 유효하다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "ultragoal", "active");
    write_mode(cwd, SID, "ultragoal", &json!({"active": true, "current_phase": "goal-planning", "session_id": SID}));
    let args = json!({"path": "src/product.ts", "edits": [{"old_text": "a", "new_text": "b"}]});
    assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty());
    let d = decide(cwd, "edit", args);
    assert!(d.blocked);
    assert_eq!(d.reason.as_deref(), Some("phase-boundary"));
}

#[test]
fn ultragoal은_목표_계획_단계에만_막는다() {
    // 원본 test.ts:923.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "ultragoal", "goal-planning");
    let d = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
    assert!(d.blocked);
    assert_eq!(d.reason.as_deref(), Some("phase-boundary"));
    assert_eq!(d.message.as_deref(), Some(ULTRAGOAL_GOAL_PLANNING_MUTATION_BLOCK_MESSAGE));

    write_active_skill(cwd, "ultragoal", "active");
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn autoresearch는_제품은_막고_하니스만_연다() {
    // 원본 test.ts:947·964·996 — research 단계에서 제품은 어디서나 막히고 루트 `autoresearch.sh`만 쓸 수 있다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "autoresearch", "research");
    let d = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
    assert!(d.blocked);
    assert!(d.message.unwrap().contains("research-only"));

    let harness = decide(cwd, "write", json!({"path": "autoresearch.sh", "content": "#!/usr/bin/env bash\n"}));
    assert!(!harness.blocked);
}

#[test]
fn autoresearch_종결_단계는_연다() {
    // 원본 test.ts:1009.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for phase in ["complete", "cancelled"] {
        write_active_skill(cwd, "autoresearch", phase);
        assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked, "{phase}");
    }
}

#[test]
fn ralplan의_승인_전_종결은_계속_막는다() {
    // 원본 test.ts:1023.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for phase in ["final", "handoff"] {
        write_active_skill(cwd, "ralplan", phase);
        let d = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
        assert!(d.blocked, "{phase}");
        assert_eq!(d.message.as_deref(), Some(RALPLAN_MUTATION_BLOCK_MESSAGE), "{phase}");
    }
}

#[test]
fn deep_interview의_핸드오프는_막고_complete는_연다() {
    // 원본 test.ts:1038.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "handoff");
    assert!(decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
    write_active_skill(cwd, "deep-interview", "complete");
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 스킬_복귀는_다시_막는다() {
    // 원본 test.ts:1059.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "ultragoal", "complete");
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
    write_active_skill(cwd, "ralplan", "planner");
    let d = decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"}));
    assert!(d.blocked);
    assert_eq!(d.message.as_deref(), Some(RALPLAN_MUTATION_BLOCK_MESSAGE));
}

#[test]
fn 핸드오프로_내려간_계획_스킬은_실행기를_막지_않는다() {
    // 원본 test.ts:1083.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(state_dir(cwd, SID)).unwrap();
    write_snapshot(
        cwd,
        SID,
        &json!({
            "version": 1,
            "active": true,
            "skill": "ultragoal",
            "phase": "active",
            "updated_at": NOW,
            "active_skills": [
                {"skill": "ultragoal", "phase": "active", "active": true, "updated_at": NOW, "session_id": SID},
                {"skill": "deep-interview", "phase": "handoff", "active": false, "updated_at": NOW, "session_id": SID, "handoff_to": "ultragoal"},
            ],
        }),
    );
    write_mode(cwd, SID, "ultragoal", &json!({"active": true, "current_phase": "active", "session_id": SID}));
    write_mode(cwd, SID, "deep-interview", &json!({"active": false, "current_phase": "handoff", "session_id": SID}));
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 여럿이_활성이면_가장_최근_갱신을_고른다() {
    // 원본 test.ts:1187 — 낡은 ralplan final보다 새 ultragoal 실행기가 이긴다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let older = "2026-11-19T23:59:00.000Z";
    fs::create_dir_all(state_dir(cwd, SID)).unwrap();
    write_snapshot(
        cwd,
        SID,
        &json!({
            "version": 1,
            "active": true,
            "skill": "ralplan",
            "phase": "final",
            "updated_at": older,
            "active_skills": [
                {"skill": "ralplan", "phase": "final", "active": true, "updated_at": older, "session_id": SID},
                {"skill": "ultragoal", "phase": "active", "active": true, "updated_at": NOW, "session_id": SID},
            ],
        }),
    );
    write_mode(cwd, SID, "ralplan", &json!({"active": true, "current_phase": "final", "session_id": SID}));
    write_mode(cwd, SID, "ultragoal", &json!({"active": true, "current_phase": "active", "session_id": SID}));
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 저장소_안을_가리키는_임시_심링크는_막는다() {
    // 원본 test.ts:1232 — realpath 재검사가 임시 철자 뒤의 실 대상을 잡는다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    fs::create_dir_all(cwd.join("src")).unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let link = link_dir.path().join("into-repo");
    std::os::unix::fs::symlink(cwd.join("src"), &link).unwrap();
    let d = decide(cwd, "write", json!({"path": link.join("product.ts").to_string_lossy(), "content": "x"}));
    assert!(d.blocked);
}

#[test]
fn 날_경로의_gjc는_계획이_없어도_force여도_막는다() {
    // 원본 test.ts:1344.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    assert!(assert_raw_paths_allowed(cwd, None, None, None, &[".gjc/specs/x.md".to_string()], false).is_err());
    assert!(assert_raw_paths_allowed(cwd, None, None, None, &[".gjc/state/ralplan-state.json".to_string()], true).is_err());
}

#[test]
fn 위조된_모드_상태는_계획_차단을_유지한다() {
    // 원본 test.ts:1389 — 서명이 어긋나거나 서명 없는 해제는 항목의 단계를 이기지 못한다.
    for (skill, phase) in [("ralplan", "planner"), ("deep-interview", "interviewing")] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write_active_skill(cwd, skill, phase);
        write_stamped_mode(cwd, SID, skill, &json!({"active": true, "current_phase": phase, "session_id": SID}));
        let args = json!({"path": "src/product.ts", "edits": [{"old_text": "a", "new_text": "b"}]});
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill}");

        let mode_path = state_dir(cwd, SID).join(format!("{skill}-state.json"));
        let stamped: Value = serde_json::from_str(&fs::read_to_string(&mode_path).unwrap()).unwrap();

        // 서명이 맞는 파일을 밖에서 고치면 서명이 어긋난다 → 항목 단계로 계속 막힌다.
        let mut forged = stamped.clone();
        forged["current_phase"] = json!("complete");
        write_json(&mode_path, &forged);
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} forged phase");
        let d = decide(cwd, "edit", args.clone());
        assert_eq!((d.blocked, d.reason.as_deref()), (true, Some("phase-boundary")), "{skill}");

        let mut forged = stamped.clone();
        forged["active"] = json!(false);
        forged["current_phase"] = json!("complete");
        write_json(&mode_path, &forged);
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} forged active");

        // 서명 없는 해제·다른 세션 소유 주장도 못 연다.
        write_mode(cwd, SID, skill, &json!({"active": true, "current_phase": "complete", "session_id": SID}));
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} unsigned complete");
        write_mode(cwd, SID, skill, &json!({"active": true, "current_phase": phase, "session_id": "session-b"}));
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} foreign session");
        write_mode(cwd, SID, skill, &json!({"active": true, "current_phase": "complete", "session_id": "session-b"}));
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} foreign complete");

        // 정상 서명으로 되돌리면 다시 막히고, 서명 있는 해제(clear)는 연다.
        write_stamped_mode(cwd, SID, skill, &json!({"active": true, "current_phase": phase, "session_id": SID}));
        assert!(!assert_err(cwd, SID, "edit", args.clone()).is_empty(), "{skill} restored");
        write_stamped_mode(cwd, SID, skill, &json!({"active": false, "current_phase": "complete", "session_id": SID}));
        assert!(assert_workflow_mutation_allowed(&GuardInput {
            cwd,
            scope: None,
            session_id: Some(SID),
            thread_id: None,
            tool_name: "edit",
            custom_wire_name: None,
            edit_mode: None,
            args: &args,
            force_override: false,
            enforce_workflow_state: true,
        })
        .is_ok(), "{skill} cleared");
        assert!(!decide(cwd, "edit", args).blocked, "{skill} cleared decision");
    }
}

// ──── 하드링크·심링크 대상(workflow-mutation-hardlink.test.ts) ────

fn hardlink_fixture(cwd: &Path, scratch: &Path, skill: &str) -> PathBuf {
    fs::create_dir_all(scratch).unwrap();
    write_snapshot(
        cwd,
        SID,
        &json!({
            "version": 1,
            "active": true,
            "skill": skill,
            "phase": "interviewing",
            "updated_at": NOW,
            "active_skills": [{"skill": skill, "phase": "interviewing", "active": true, "updated_at": NOW, "session_id": SID}],
        }),
    );
    write_mode(cwd, SID, skill, &json!({"active": true, "current_phase": "interviewing", "session_id": SID}));
    let product = cwd.join("src/product.ts");
    fs::create_dir_all(product.parent().unwrap()).unwrap();
    fs::write(&product, "ORIGINAL").unwrap();
    product
}

#[test]
fn 중립_스크래치의_하드링크_별칭은_모든_도구에서_막는다() {
    // 원본 hardlink.test.ts "blocks neutral scratch aliases through each mutation tool and deferred raw paths".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    let product = hardlink_fixture(cwd, &scratch, "deep-interview");
    let target = scratch.join("alias.ts");
    fs::hard_link(&product, &target).unwrap();

    let cases: Vec<(&str, Value)> = vec![
        ("write", json!({"path": target.to_string_lossy(), "content": "CHANGED"})),
        ("edit", json!({"path": target.to_string_lossy(), "edits": []})),
        ("ast_edit", json!({"paths": [target.to_string_lossy()]})),
    ];
    for (name, args) in cases {
        assert!(decide(cwd, name, args).blocked, "{name}");
    }
    assert!(assert_raw_paths_allowed(cwd, None, Some(SID), None, &[target.to_string_lossy().into_owned()], false).is_err());
    assert_eq!(fs::read_to_string(&product).unwrap(), "ORIGINAL");
}

#[test]
fn 한_링크·새_스크래치는_허용한다() {
    // 원본 hardlink.test.ts "still allows single-link scratch"·"still allows new … scratch".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    hardlink_fixture(cwd, &scratch, "deep-interview");

    let target = scratch.join("note.ts");
    fs::write(&target, "scratch").unwrap();
    for (name, args) in [
        ("write", json!({"path": target.to_string_lossy(), "content": "CHANGED"})),
        ("edit", json!({"path": target.to_string_lossy(), "edits": []})),
        ("ast_edit", json!({"paths": [target.to_string_lossy()]})),
    ] {
        assert!(!decide(cwd, name, args).blocked, "{name}");
    }
    assert!(assert_raw_paths_allowed(cwd, None, Some(SID), None, &[target.to_string_lossy().into_owned()], false).is_ok());
    // 새 파일(ENOENT)은 쓸 수 있다.
    let new_target = scratch.join("nested/new.ts");
    assert!(!decide(cwd, "write", json!({"path": new_target.to_string_lossy(), "content": "x"})).blocked);
}

#[test]
fn 하니스_하드링크는_쓰기_도구로도_막는다() {
    // 원본 hardlink.test.ts "blocks a multiply linked autoresearch harness through the write tool".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    let product = hardlink_fixture(cwd, &scratch, "autoresearch");
    fs::hard_link(&product, cwd.join("autoresearch.sh")).unwrap();
    let d = decide(cwd, "write", json!({"path": "autoresearch.sh", "content": "CHANGED"}));
    assert!(d.blocked);
    assert_eq!(fs::read_to_string(&product).unwrap(), "ORIGINAL");
}

#[test]
fn 하니스_새파일·한_링크는_열고_심링크는_닫는다() {
    // 원본 hardlink.test.ts "still allows new and single-link autoresearch harness writes"와 harness.ts의 링크 거부.
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    hardlink_fixture(cwd, &scratch, "autoresearch");

    let created = decide(cwd, "write", json!({"path": "autoresearch.sh", "content": "CHANGED"}));
    assert!(!created.blocked);
    fs::write(cwd.join("autoresearch.sh"), "scratch").unwrap();
    let edited = decide(cwd, "edit", json!({"path": "autoresearch.sh", "edits": []}));
    assert!(!edited.blocked);
    // 심링크된 하니스는 승인된 연구 경로가 아니다(`lstatSync(...).isSymbolicLink()`).
    fs::remove_file(cwd.join("autoresearch.sh")).unwrap();
    std::os::unix::fs::symlink(scratch.join("elsewhere.sh"), cwd.join("autoresearch.sh")).unwrap();
    let linked = decide(cwd, "write", json!({"path": "autoresearch.sh", "content": "CHANGED"}));
    assert!(linked.blocked);
}

#[test]
fn 제품을_가리키는_심링크와_링크_고리는_막는다() {
    // 원본 hardlink.test.ts "still blocks a temp symlink that points at product code"와
    // "blocks symlinks to multiply linked scratch files and unresolved symlink loops".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    let product = hardlink_fixture(cwd, &scratch, "deep-interview");

    let link = scratch.join("symlink");
    std::os::unix::fs::symlink(&product, &link).unwrap();
    assert!(decide(cwd, "write", json!({"path": link.to_string_lossy(), "content": "x"})).blocked);
    assert_eq!(fs::read_to_string(&product).unwrap(), "ORIGINAL");

    let alias = scratch.join("alias");
    let link2 = scratch.join("symlink2");
    fs::hard_link(&product, &alias).unwrap();
    std::os::unix::fs::symlink(&alias, &link2).unwrap();
    assert!(decide(cwd, "write", json!({"path": link2.to_string_lossy(), "content": "x"})).blocked);

    let loop_link = scratch.join("loop");
    std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();
    assert!(decide(cwd, "write", json!({"path": loop_link.to_string_lossy(), "content": "x"})).blocked);
}

#[test]
fn 한_링크_심링크와_정본_철자는_연다() {
    // 원본 hardlink.test.ts "still allows single-link symlinks, canonical temp spellings, and new nested scratch".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    hardlink_fixture(cwd, &scratch, "deep-interview");

    let target = scratch.join("single");
    fs::write(&target, "scratch").unwrap();
    let link = scratch.join("symlink");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!decide(cwd, "write", json!({"path": link.to_string_lossy(), "content": "x"})).blocked);
    assert!(!decide(cwd, "write", json!({"path": fs::canonicalize(&target).unwrap().to_string_lossy(), "content": "x"})).blocked);
    assert!(!decide(cwd, "write", json!({"path": scratch.join("nested/new").to_string_lossy(), "content": "x"})).blocked);
}

#[test]
fn 강제_덮기와_계획_비활성은_하드링크를_통과시킨다() {
    // 원본 hardlink.test.ts "still preserves force override and inactive planning behavior for hardlinks".
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    let product = hardlink_fixture(cwd, &scratch, "deep-interview");
    let target = scratch.join("alias");
    fs::hard_link(&product, &target).unwrap();
    let args = json!({"path": target.to_string_lossy(), "content": "x"});
    let forced = workflow_mutation_decision(&GuardInput {
        cwd,
        scope: None,
        session_id: Some(SID),
        thread_id: None,
        tool_name: "write",
        custom_wire_name: None,
        edit_mode: None,
        args: &args,
        force_override: true,
        enforce_workflow_state: true,
    })
    .unwrap();
    assert!(!forced.blocked);
    fs::remove_file(state_dir(cwd, SID).join("deep-interview-state.json")).unwrap();
    assert!(!decide(cwd, "write", args).blocked);
}

// ──── 허용 목록·세션 묶음(planningBlockedTargets 갈래) ────

#[test]
fn 세션_묶음_스펙·계획만_계획_중에_쓸_수_있다() {
    // 원본 test.ts:578·609의 경로 판정(`isAllowlistedPath`·`planningBlockedTargets`).
    // bash 추출 없이 날 대상 목록으로 같은 갈래를 시험한다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    let targets = |paths: &[&str]| super::ExtractedTargets { paths: paths.iter().map(|s| s.to_string()).collect(), ..Default::default() };

    // 다른 세션·접두 다른 `_session-*`는 막힌다.
    for p in [".gjc/_session-session-b/specs/x.md", ".gjc/_session-session-b/plans/plan.md", ".gjc/_session-session-a-extra/specs/x.md", ".gjc/state/foo.json"] {
        let blocked = paths::planning_blocked_targets(cwd, None, &targets(&[p]), Some(SID));
        assert_eq!(blocked, vec![p.to_string()], "{p}");
    }
    // 인코딩된 세션 이름도 다른 세션이다(`a.b` 세션의 `%2E`).
    let blocked = paths::planning_blocked_targets(cwd, None, &targets(&[".gjc/_session-a%2Eb/specs/x.md"]), Some(SID));
    assert_eq!(blocked, vec![".gjc/_session-a%2Eb/specs/x.md".to_string()]);
    // 이 세션의 specs·plans와 범위 없는 specs·plans는 열린다.
    for p in [".gjc/_session-session-a/specs/x.md", ".gjc/_session-session-a/plans/plan.md", ".gjc/specs/x.md", ".gjc/plans/plan.md"] {
        assert!(paths::planning_blocked_targets(cwd, None, &targets(&[p]), Some(SID)).is_empty(), "{p}");
    }
    // 세션 id가 없으면 `_session-*`는 어느 세션 것도 아니어서 막힌다.
    let blocked = paths::planning_blocked_targets(cwd, None, &targets(&[".gjc/_session-session-a/specs/x.md"]), None);
    assert_eq!(blocked.len(), 1);
}

#[test]
fn 허용된_계획_심링크는_한_링크_대상을_따른다() {
    // 원본 hardlink.test.ts "still allows an allowlisted plan symlink to a single-link product file":
    // 허용 목록 안의 심링크는 대상의 실제 파일 링크 수를 본다.
    let root = tempfile::tempdir().unwrap();
    let cwd = &root.path().join("repo");
    let scratch = root.path().join("scratch");
    fs::create_dir_all(cwd).unwrap();
    let product = hardlink_fixture(cwd, &scratch, "deep-interview");
    let link = cwd.join(".gjc/plans/link");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&product, &link).unwrap();
    let targets = super::ExtractedTargets { paths: vec![".gjc/plans/link".to_string()], ..Default::default() };
    assert!(paths::planning_blocked_targets(cwd, None, &targets, Some(SID)).is_empty());
}

// ──── 프로젝트 dotenv TMPDIR(test.ts:1250~1331) ────

#[test]
fn 프로젝트_dotenv가_선언한_tmpdir는_중립_뿌리가_아니다() {
    // 원본 test.ts:1250 — `.env`의 TMPDIR 선언은 그 뿌리를 중립에서 뺀다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let project_tmp = tempfile::tempdir_in(std::env::var("CARGO_TARGET_TMPDIR").unwrap_or_else(|_| "/root/tmp".into())).unwrap();
    fs::write(cwd.join(".env"), format!("TMPDIR={}\n", project_tmp.path().display())).unwrap();
    let snapshot = paths::project_env_snapshot(cwd, 64 * 1024);
    assert_eq!(snapshot.values.get("TMPDIR").map(String::as_str), Some(project_tmp.path().to_string_lossy().as_ref()));
    assert!(paths::project_declares_temp_path(std::slice::from_ref(&snapshot), &project_tmp.path().to_string_lossy()));
}

#[test]
fn 커진_dotenv는_닫힌_판정이다() {
    // 원본 test.ts:1305 — 읽기 상한을 넘는 dotenv는 incomplete라 임시 후보를 믿지 못한다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let project_tmp = tempfile::tempdir_in(std::env::var("CARGO_TARGET_TMPDIR").unwrap_or_else(|_| "/root/tmp".into())).unwrap();
    fs::write(cwd.join(".env"), format!("TMPDIR={}\n{}\n", project_tmp.path().display(), "#".repeat(128 * 1024))).unwrap();
    let snapshot = paths::project_env_snapshot(cwd, 64 * 1024);
    assert!(snapshot.incomplete);
    assert!(paths::project_declares_temp_path(std::slice::from_ref(&snapshot), &project_tmp.path().to_string_lossy()));
    // 고정 POSIX 뿌리는 incomplete여도 플랫폼 임시로 인정되어 선언으로 번지지 않는다.
    assert!(!paths::project_declares_temp_path(std::slice::from_ref(&snapshot), "/tmp"));
}

#[test]
fn 동적·따옴표_dotenv_선언도_비교를_거부한다() {
    // 원본 env-file.ts의 dynamic 규칙: `$` 확장과 해석이 다른 따옴표 값은 선언 비교에서 제외된다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let project_tmp = tempfile::tempdir_in(std::env::var("CARGO_TARGET_TMPDIR").unwrap_or_else(|_| "/root/tmp".into())).unwrap();
    fs::write(cwd.join(".env"), format!("TMPDIR=$HOME/tmp\nOTHER={}\n", project_tmp.path().display())).unwrap();
    let snapshot = paths::project_env_snapshot(cwd, 64 * 1024);
    assert!(snapshot.dynamic.contains("TMPDIR"), "{:?}", snapshot.dynamic);
    // 동적 선언은 실제값이 플랫폼 임시가 아니면 선언으로 본다(비교 불가 → fail-closed).
    assert!(paths::project_declares_temp_path(std::slice::from_ref(&snapshot), &project_tmp.path().to_string_lossy()));
    assert!(!paths::project_declares_temp_path(std::slice::from_ref(&snapshot), "/tmp"));
}

// ──── monitor·debug 연결 ────

#[test]
fn 모니터_가드는_읽기를_통과시킨다() {
    // 원본 monitor-plan-guard.test.ts: assertMonitorMutationAllowed에 읽기 전용 명령은 허용.
    // (막히는 경우는 bash 추출 구현 뒤에 검증한다 — 지금 추출기는 `unknown`만 돌려주는 골격이다.)
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "ralplan", "planning");
    let scope = gjc_core::SessionScope::new(SID);
    assert!(assert_monitor_mutation_allowed(cwd, Some(&scope), "tail -f README.md").is_ok());
}

#[test]
fn debug의_실행_대상은_불투명_변경이다() {
    // 원본 `assertDebugExecutionMutationAllowed`(agent-session.ts:2414): launch·attach는 계획 단계에 닫힌다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    let scope = gjc_core::SessionScope::new(SID);
    assert!(decision::assert_debug_execution_mutation_allowed(cwd, Some(&scope), &json!({"action": "launch", "program": "src/tool"})).is_err());
    // `.gjc` 프로그램은 계획이 없어도 막힌다.
    assert!(decision::assert_debug_execution_mutation_allowed(cwd, Some(&scope), &json!({"action": "attach", "program": ".gjc/state/tool"})).unwrap_err().contains("runtime-owned"));
    // 점검 동작은 통과한다.
    assert!(decision::assert_debug_execution_mutation_allowed(cwd, Some(&scope), &json!({"action": "threads"})).is_ok());
    // 계획 상태가 없으면 launch도 통과다.
    let dir2 = tempfile::tempdir().unwrap();
    assert!(decision::assert_debug_execution_mutation_allowed(dir2.path(), Some(&scope), &json!({"action": "launch", "program": "src/tool"})).is_ok());
}

// ──── 상태 읽기 세부 ────

#[test]
fn 세션_id가_없으면_활동_표지로_최신_세션을_고른다() {
    // 원본 `detectLatestSession`·`resolveBoundarySessionId`: 활동 표지가 가장 최근인 세션을 쓴다.
    unsafe { std::env::remove_var("GJC_SESSION_ID") };
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    for (sid, stamp) in [("sess-old", "2026-11-01T00:00:00.000Z"), ("sess-new", "2026-11-23T00:00:00.000Z")] {
        write_active_skill_at(cwd, "ralplan", "planner", sid, NOW);
        write_json(&cwd.join(format!(".gjc/_session-{sid}/.session-activity.json")), &json!({"session_id": sid, "updated_at": stamp, "writer": "state-runtime"}));
    }
    assert_eq!(state::resolve_boundary_session_id(cwd, None).as_deref(), Some("sess-new"));
    let d = workflow_mutation_decision(&GuardInput { cwd, scope: None, session_id: None, thread_id: None, tool_name: "write", custom_wire_name: None, edit_mode: None, args: &json!({"path": "src/x.ts", "content": "y"}), force_override: false, enforce_workflow_state: true }).unwrap();
    assert!(d.blocked);
}

#[test]
fn 활동_표지가_없거나_동률이면_세션을_고르지_못해_열린다() {
    // 원본 `resolveGjcSessionForRead`의 no_session·ambiguous는 가드에서 null(열림)이다.
    unsafe { std::env::remove_var("GJC_SESSION_ID") };
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    // 표지 없는 세션 디렉터리는 후보가 아니다.
    fs::create_dir_all(cwd.join(".gjc/_session-ghost/state")).unwrap();
    assert_eq!(state::resolve_boundary_session_id(cwd, None), None);
    // 같은 시각 표지 둘은 동률(1초 창) → ambiguous → 열림.
    for sid in ["sess-1", "sess-2"] {
        write_json(&cwd.join(format!(".gjc/_session-{sid}/.session-activity.json")), &json!({"session_id": sid, "updated_at": NOW, "writer": "state-runtime"}));
    }
    assert_eq!(state::resolve_boundary_session_id(cwd, None), None);
    // 동률로 세션을 못 고르면 가드는 열린다(명시 id가 없을 때).
    let d = workflow_mutation_decision(&GuardInput { cwd, scope: None, session_id: None, thread_id: None, tool_name: "write", custom_wire_name: None, edit_mode: None, args: &json!({"path": "src/x.ts", "content": "y"}), force_override: false, enforce_workflow_state: true }).unwrap();
    assert!(!d.blocked);
}

#[test]
fn 세션_불일치_항목은_보이지_않는다() {
    // 원본 `entryMatchesContext`: 다른 세션의 활성 항목은 이 세션을 막지 않는다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(state_dir(cwd, SID)).unwrap();
    write_snapshot(
        cwd,
        SID,
        &json!({
            "version": 1,
            "active": true,
            "skill": "deep-interview",
            "phase": "interviewing",
            "active_skills": [{"skill": "deep-interview", "phase": "interviewing", "active": true, "updated_at": NOW, "session_id": "other-session"}],
        }),
    );
    write_mode(cwd, SID, "deep-interview", &json!({"active": true, "current_phase": "interviewing", "session_id": SID}));
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 스킬별_항목_파일이_낡은_스냅숏을_이긴다() {
    // 원본 `mergeVisibleEntries`: `active/<skill>.json`이 스냅숏보다 권위다(같은 키면 파일이 이긴다).
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(state_dir(cwd, SID)).unwrap();
    write_snapshot(
        cwd,
        SID,
        &json!({
            "version": 1,
            "active": true,
            "skill": "deep-interview",
            "phase": "interviewing",
            "active_skills": [{"skill": "deep-interview", "phase": "interviewing", "active": true, "updated_at": NOW, "session_id": SID}],
        }),
    );
    // 내려간 ultragoal과 살아있는 ralplan만 파일로 남으면 스냅숏의 deep-interview는 합쳐진 뒤 dedupe된다.
    // 단, 단순 스냅숏 행은 남아 deep-interview가 후보가 된다 — 이 사례는 항목 파일이 스냅숏 행을 덮는 갈래다.
    write_json(&state_dir(cwd, SID).join("active/deep-interview.json"), &json!({"skill": "deep-interview", "phase": "handoff", "active": false, "updated_at": "2026-11-24T00:00:00.000Z", "session_id": SID, "handoff_to": "ultragoal"}));
    write_json(&state_dir(cwd, SID).join("active/ultragoal.json"), &json!({"skill": "ultragoal", "phase": "active", "active": true, "updated_at": "2026-11-24T00:00:00.000Z", "session_id": SID}));
    write_mode(cwd, SID, "deep-interview", &json!({"active": false, "current_phase": "handoff", "session_id": SID}));
    write_mode(cwd, SID, "ultragoal", &json!({"active": true, "current_phase": "active", "session_id": SID}));
    // 스냅숏 행(active:true, 낡음) 대비 항목 파일(handoff, active:false, 더 새로움)이 이겨 deep-interview가 걸러지고 ultragoal이 남는다.
    assert!(!decide(cwd, "write", json!({"path": "src/product.ts", "content": "x"})).blocked);
}

#[test]
fn 컨텍스트_재사용은_같은_결정을_낸다() {
    // 원본 test.ts:211 — 읽은 컨텍스트를 넘기면 같은 결정이 재사용된다.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    write_active_skill(cwd, "deep-interview", "interviewing");
    let ctx = state::read_workflow_guard_context(cwd, Some(SID), None).unwrap();
    assert_eq!(ctx.mode_states.get("deep-interview").and_then(|m| m.as_ref()).and_then(|m| m.get("current_phase")).and_then(Value::as_str), Some("interviewing"));
    for p in ["src/one.ts", "src/two.ts"] {
        let planning = state::get_active_planning_skill(cwd, Some(SID), None, Some(&ctx)).unwrap();
        assert!(planning.is_some(), "{p}");
        let d = decide(cwd, "write", json!({"path": p, "content": "x"}));
        assert!(d.blocked, "{p}");
    }
}

#[test]
fn 보조_판정() {
    // 원본 `resolveCurrentWorkflowEntry`의 최신·동률 규칙과 `iso_ms`(`Date.parse` 부분 집합).
    let older = json!({"skill": "ralplan", "updated_at": "2026-11-01T00:00:00.000Z"});
    let newer = json!({"skill": "ultragoal", "updated_at": "2026-11-23T00:00:00.000Z"});
    let entries = vec![older.clone(), newer.clone()];
    assert_eq!(state::resolve_current_workflow_entry(&entries, ""), Some(&newer));
    let tied = vec![json!({"skill": "ralplan", "updated_at": NOW}), json!({"skill": "ultragoal", "updated_at": NOW})];
    // 동률이면 최상위 skill을 우대한다.
    assert_eq!(state::resolve_current_workflow_entry(&tied, "ultragoal"), Some(&tied[1]));
    // 타임스탬프가 없으면 최신으로 이기지 못한다(-1).
    let stale = vec![json!({"skill": "ralplan"}), json!({"skill": "ultragoal", "updated_at": NOW})];
    assert_eq!(state::resolve_current_workflow_entry(&stale, ""), Some(&stale[1]));

    assert_eq!(state::iso_ms("2026-11-20T00:00:00.000Z"), Some(1_795_132_800_000));
    assert!(state::iso_ms("not a date").is_none());
}

#[test]
fn gjc_skills_하위는_허용하되_루트·이탈_심링크·하드링크는_차단한다() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir_all(cwd.join(".gjc/skills/my-skill")).unwrap();
    fs::create_dir_all(cwd.join(".gjc/state")).unwrap();
    fs::write(cwd.join(".gjc/state/secret.json"), "{}").unwrap();

    // 정상 프로젝트 스킬 경로는 계획 중이 아닐 때 쓰기 허용.
    let ok = decide(cwd, "write", json!({"path": ".gjc/skills/my-skill/SKILL.md", "content": "---\ndescription: x\n---\n"}));
    assert!(!ok.blocked, "{ok:?}");
    assert!(assert_raw_paths_allowed(cwd, None, None, None, &[".gjc/skills/my-skill/SKILL.md".into()], false).is_ok());

    // `.gjc/skills` 자체와 `..` 우회는 차단.
    assert!(decide(cwd, "write", json!({"path": ".gjc/skills", "content": "x"})).blocked);
    assert!(decide(cwd, "write", json!({"path": ".gjc/skills/../state/secret.json", "content": "x"})).blocked);

    // 심링크로 `.gjc/state`로 빠져나가는 스킬 경로는 차단.
    std::os::unix::fs::symlink(cwd.join(".gjc/state"), cwd.join(".gjc/skills/escape")).unwrap();
    assert!(decide(cwd, "write", json!({"path": ".gjc/skills/escape/secret.json", "content": "x"})).blocked);

    // 하드링크로 상태 파일과 공유된 스킬 파일은 차단.
    fs::hard_link(cwd.join(".gjc/state/secret.json"), cwd.join(".gjc/skills/my-skill/linked.md")).unwrap();
    assert!(decide(cwd, "write", json!({"path": ".gjc/skills/my-skill/linked.md", "content": "x"})).blocked);
}

#[test]
fn node_preload_플래그와_따옴표_글롭_리터럴을_구분한다() {
    // `--import`, `--loader`, `--preload`, 따옴표로 쪼갠 `--im'port'=x`, 모델링되지 않은 옵션 뒤 `--` 이후 `-r` 모두 차단.
    for cmd in [
        "node --import ./hook.mjs -e '1+1'",
        "node --im'port'=./hook.mjs -e '1+1'",
        "bun --preload ./hook.ts -e '1+1'",
        "node --loader ./hook.mjs app.js",
        "node -r./hook.js app.js",
        "node --conditions -- -r ./hook.js",
        "node [a-z]* -- -r ./hook.js",
    ] {
        let t = super::extract_bash_targets(&json!({"command": cmd}));
        assert!(t.explicit_mutation && t.unknown, "must fail closed: {cmd} -> {t:?}");
    }

    // 따옴표 안의 글롭 문자는 리터럴이므로(#7859) `--` 뒤의 프로그램 인자 `--require="[a-z]"`를 프리로드로 오탐하지 않는다.
    let quoted_literal = super::extract_bash_targets(&json!({"command": "node \"[a-z]\" -- --require=\"[a-z]\""}));
    assert!(!quoted_literal.explicit_mutation && !quoted_literal.unknown, "{quoted_literal:?}");
}
