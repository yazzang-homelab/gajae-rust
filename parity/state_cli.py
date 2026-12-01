#!/usr/bin/env python3
"""`gjc state`(원본)와 `gjcn state`(재구현)를 같은 명령 차례로 돌려 출력·종료 코드·상태 파일을 견준다.

    state_cli.py <원본 gjc> <gjcn> [결과 폴더]     (결과 폴더 기본값 parity/out/state)

명령마다 새 작업 폴더에서 `GJC_SESSION_ID`를 고정해 돌린다. 시각·해시·작업 폴더 경로는 가린다.
준비 단계(dict): `files`(파일·나이), `raw`(원문 파일), `tamper`, `append`, `orig`(재구현에 없는 원본 명령으로 증거 만들기).
하위 폴더 명령: `{"at": 폴더, "cmd": [...]}`. 인자 `{GLOB:패턴}`은 작업 폴더 기준으로 처음 맞는 절대 경로가 된다.
작업 폴더 바로 아래 폴더의 `.gjc`도 `폴더/…` 이름으로 견준다.
결과: 구획마다 `같음`/`다름`과 다른 줄, 끝에 요약. 다르면 종료 코드 1.
"""
import ug_qagen
import json, os, re, shutil, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SID = "t-sess-1"
ORIG = ""
DI = lambda *a: ["deep-interview", *a]
RP = lambda *a: ["ralplan", *a]
RPW = lambda stage, n, *a: ["ralplan", "--write", "--stage", stage, "--stage_n", str(n), *a]
JSON_WRITE = lambda skill, phase, extra="": ["state", skill, "write", "--input", json.dumps({"current_phase": phase, **(json.loads(extra) if extra else {})}), "--json"]

def _intent_fixtures():
    import hashlib
    h = lambda x: hashlib.sha256(json.dumps(x, separators=(",", ":"), ensure_ascii=False).encode()).hexdigest()
    items = [{"id": "artifact:report", "category": "artifact", "statement": "write the report"}, {"id": "constraint:no-net", "category": "constraint", "statement": "no network"}]
    contract = {"version": 1, "items": items, "digest": h(items), "confirmation_round": 0, "confirmation_answer_hash": "a" * 64, "confirmation_evidence": "answer_hash:" + "a" * 64}
    full = ["artifact:report", "constraint:no-net", "surface:extra"]
    reduced = ["artifact:report", "surface:extra"]
    pending = {"version": 1, "status": "pending", "locked_digest": h(items), "observed_digest": h(full), "removed_locked_ids": [], "supporting_substitutions": []}
    approved = {"version": 1, "status": "approved", "locked_digest": h(items), "observed_digest": h(reduced), "removed_locked_ids": ["constraint:no-net"], "supporting_substitutions": [{"removed_id": "constraint:no-net", "replacement_ids": ["surface:extra"], "rationale": "sha256:" + "c" * 64}], "approval_round": 1, "answer_hash": "b" * 64, "user_answer_evidence": "answer_hash:" + "b" * 64}
    return contract, pending, approved
INTENT, INTENT_PENDING, INTENT_APPROVED = _intent_fixtures()
DIS = lambda state: {"raw": {"deep-interview-state.json": {"active": True, "current_phase": "interviewing", "skill": "deep-interview", "version": 2, "state": state}}}
DIW = lambda *a: ["deep-interview", "--write", *a]
UG = lambda *a: ["ultragoal", *a]
AR = lambda *a: ["autoresearch", *a]
UGA = lambda at, *a: {"at": at, "cmd": ["ultragoal", *a]}
DI_CRY = lambda *a: ["deep-interview", "--crystallize", "--slug", "demo", *a]
CRY = lambda *a: "python3 " + os.path.join(ROOT, "parity", "di_crygen.py") + " " + " ".join(a)
SU_REPOS = {"sh": ["for d in s t u; do mkdir -p $d && (cd $d && git init -q -b main . && printf '.gjc/\\n' > .gitignore && echo $d > f.txt && git add .gitignore f.txt && GIT_AUTHOR_DATE=2026-01-01T00:00:00Z GIT_COMMITTER_DATE=2026-01-01T00:00:00Z git -c user.name=t -c user.email=t@t commit -q -m c); done; mkdir -p x"]}
SU_OFFER = "{GLOB:s/.gjc/_session-t-sess-1/ultragoal/succession/offer-*.json}"
SU_AUTH = ("--authorize", "move it", "--authorized-by", "me")
SU_SDIR = "s/.gjc/_session-t-sess-1/ultragoal/"
UG_BRIEF = "Ship it\n\n@goal: First story\nDo the first thing\n@goal Second\n\n  body two\n@goalish stays text\n  @goal: indented stays text"
UG_LEDGER = lambda **ev: {"sh": ["echo '" + json.dumps(ev) + "' >> .gjc/_session-t-sess-1/ultragoal/ledger.jsonl"]}
UG_ST = lambda kind, *a: UG("steer", "--kind", kind, *a)
UG_ER = ("--evidence", "ev", "--rationale", "why")
GIT_COMMIT = "GIT_AUTHOR_DATE=2026-01-01T00:00:00Z GIT_COMMITTER_DATE=2026-01-01T00:00:00Z git -c user.name=t -c user.email=t@t commit -q -m c"
UG_PLAN = lambda **kw: {"raw": {"../ultragoal/goals.json": {"version": 1, "brief": "b", "goals": [{"id": "G001", "title": "t", "objective": "o", "status": "pending"}], **kw}}}

# 구획 = (이름, [명령 차례]). 앞 명령이 만든 상태가 뒤 명령에 이어진다.
MK_PY = 'import glob, json, sys\nrows = [json.loads(l) for l in open(glob.glob(".gjc/_session-*/plans/ralplan/*/index.jsonl")[0]) if l.strip()]\nidx = {(r.get("stage"), r.get("stage_n")): r for r in rows if "path" in r}\ndef rec(stage, n=2, sha=None):\n    r = idx[(stage, n)]\n    return {"stage": stage, "stage_n": n, "path": r["path"], "sha256": sha or r["sha256"]}\nKEY = "sk-ant-api03-" + "Q" * 40\ndef doc(**kw):\n    d = {"schema": "ralplan.review_conflicts.v1", "plannerStageN": kw.get("n", 2), "findings": [\n        {"finding_id": "arch-1", "targetId": kw.get("t1", "plan.step-1"), "action": "remove", "severity": "block", "evidence": "중복 단계 " + KEY, "sourceRole": "architect", "sourceReceipt": rec("architect")},\n        {"findingId": "crit-1", "targetId": kw.get("t2", "plan.step-1"), "action": "add", "severity": "watch", "evidence": " 보강 필요 ", "sourceRole": "critic", "sourceReceipt": rec("critic", sha=kw.get("sha")), "proposed_owner": "planner"},\n        {"findingId": "crit-2", "targetId": "plan.step-2", "action": "clarify", "severity": "info", "evidence": "명확히", "sourceRole": "critic", "sourceReceipt": rec("critic", sha=kw.get("sha"))}]}\n    if kw.get("disp", True):\n        d["dispositions"] = [{"conflictId": f"conflict:{kw.get(\'t1\', \'plan.step-1\')}:arch-1:crit-1", "choice": "synthesize", "rationale": "둘 다 반영 " + KEY, "decisionOwner": "planner", "affected_sections": ["## 단계 1"], "dispositionedAt": "2026-01-01"}]\n    if kw.get("conflicts"):\n        d["conflicts"] = kw["conflicts"]\n    return d\nv = sys.argv[1]\nif v == "ok": out = json.dumps(doc(), ensure_ascii=False)\nelif v == "fenced": out = "```json\\n" + json.dumps(doc(), ensure_ascii=False, indent=1) + "\\n```"\nelif v == "sha": out = json.dumps(doc(sha="0" * 64))\nelif v == "open": out = json.dumps(doc(disp=False))\nelif v == "stage": out = json.dumps(doc(n=3))\nelif v == "bogus-conflict": out = json.dumps(doc(conflicts=[{"conflictId": "conflict:x:y:z"}]))\nelif v == "collapse": out = json.dumps(doc(t1="sk-ant-api03-" + "A" * 40, t2="sk-ant-api03-" + "B" * 40, disp=False))\nelif v == "keyid": out = json.dumps(doc(t1=KEY, t2=KEY))\nopen(f"{v}.json", "w").write(out)\n'

SCENARIOS = [
    ("읽기: 상태 없음", [["state", "read", "--json"], ["state", "deep-interview", "read", "--json"], ["state", "deep-interview", "read"], ["state", "read"]]),
    ("쓰기와 읽기", [JSON_WRITE("deep-interview", "interviewing", '{"note":"x"}'), ["state", "deep-interview", "read"], ["state", "read", "--json"], ["state", "deep-interview", "status", "--json"], ["state", "deep-interview", "status"]]),
    ("쓰기: 전이 거절과 force", [JSON_WRITE("ralplan", "architect"), JSON_WRITE("ralplan", "final"), JSON_WRITE("ralplan", "planner"), ["state", "ralplan", "write", "--input", '{"current_phase":"final"}', "--force", "--json"]]),
    ("쓰기: 오류", [["state", "write", "--input", '{"skill":"bogus"}', "--json"], ["state", "write", "--input", "[]", "--mode", "ralplan", "--json"], ["state", "status"], ["state", "clear"], ["state", "migrate", "--json"]]),
    ("핸드오프", [JSON_WRITE("deep-interview", "interviewing"), ["state", "deep-interview", "handoff", "--to", "deep-interview", "--json"], ["state", "deep-interview", "handoff", "--to", "ralplan", "--json"], ["state", "read", "--json"], ["state", "ralplan", "status"]]),
    ("핸드오프: 호출 쪽 없음", [["state", "deep-interview", "handoff", "--to", "ralplan", "--json"], ["state", "ralplan", "approve-execution", "--json"]]),
    ("ralplan→ultragoal", [JSON_WRITE("ralplan", "planner"), ["state", "ralplan", "handoff", "--to", "ultragoal", "--json"]]),
    ("정리", [JSON_WRITE("ralplan", "intent"), ["state", "ralplan", "clear", "--json"], ["state", "ralplan", "clear"], ["state", "deep-interview", "clear", "--json"]]),
    ("계약·그래프·점검", [["state", "ralplan", "contract", "--json"], ["state", "deep-interview", "contract"], ["state", "graph"], ["state", "doctor"], ["state", "gc", "--json"]]),
    ("다른 스킬 쓰기·상태", [JSON_WRITE("autoresearch", "intake"), JSON_WRITE("autoresearch", "research"), JSON_WRITE("ultragoal", "goal-planning"), ["state", "ultragoal", "status", "--json"], ["state", "autoresearch", "read"], ["state", "doctor", "--json"], ["state", "status"], ["state", "autoresearch", "clear", "--json"], ["state", "status", "--json"]]),
    ("세션 id 지정", [["state", "write", "--input", '{"mode":"ralplan","current_phase":"planner"}', "--session-id", "other-1", "--json"], ["state", "read", "--session-id", "other-1", "--json"], ["state", "read", "--json"]]),
    ("prune: 소프트·하드·거절", [JSON_WRITE("ralplan", "planner"), ["state", "ralplan", "prune", "--older-than", "1"], ["state", "ralplan", "prune", "--older-than", "x"], ["state", "ralplan", "prune", "--status", "stale"], ["state", "ralplan", "prune", "--status", "fresh"], ["state", "ralplan", "read", "--json"], ["state", "ralplan", "prune", "--hard"], ["state", "ralplan", "prune", "--hard"], ["state", "prune"]]),
    ("gc: 보존 기간", [JSON_WRITE("autoresearch", "intake"), {"files": {"logs/a.log": 40, "logs/b.jsonl": 10, "reports/r1.md": 40, "force/f1.json": 100, "prune/p1.json": 40, "transactions/t1.json": 10, "agents/a1.json": 40, "artifacts/x.txt": 40, "ledgers/l.jsonl": 40, "misc.log": 40}}, ["state", "gc", "--dry-run"], ["state", "gc", "ralplan", "--dry-run"], ["state", "gc", "--skill", "autoresearch"], ["state", "gc"], ["state", "gc", "bogus"]]),
    ("migrate: 옛 형식·변조", [{"raw": {"deep-interview-state.json": {"skill": "deep-interview", "version": 1, "phase": "planning", "current_phase": "planning", "active": True, "spec_path": "x.md", "state": {"crystal": {"a": 1}, "rounds": []}}}}, ["state", "deep-interview", "migrate"], ["state", "deep-interview", "read", "--json"], ["state", "deep-interview", "migrate"], JSON_WRITE("ralplan", "planner"), {"tamper": "ralplan-state.json"}, ["state", "ralplan", "migrate"], ["state", "ralplan", "migrate", "--force"], ["state", "ralplan", "doctor"], ["state", "doctor", "--json"]]),
    ("doctor: 형식 위반·고아 저널·낡은 항목", [JSON_WRITE("ralplan", "planner"), {"raw": {"ultragoal-state.json": {"skill": "ultragoal", "active": "y"}, "autoresearch-state.json": "{bad", "transactions/t1.json": {"status": "done", "paths": []}}}, {"files": {}}, ["state", "doctor", "--json"], ["state", "doctor"], ["state", "ralplan", "doctor", "--json"], ["state", "doctor", "bogus"]]),
    ("승인·핸드오프 증거", [JSON_WRITE("ralplan", "planner"), {"orig": [["ralplan", "--write", "--stage", "planner", "--stage_n", "1", "--artifact", "plan one"], ["ralplan", "--write", "--stage", "final", "--stage_n", "1", "--artifact", "# final\ntext"]]}, ["state", "ralplan", "handoff", "--to", "ultragoal", "--json"], ["state", "ralplan", "approve-execution", "--json"], {"append": "plans/ralplan/t-sess-1/stage-01-final.md"}, ["state", "ralplan", "handoff", "--to", "ultragoal", "--json"], ["state", "ralplan", "approve-execution", "--json"], {"tamper": "ralplan-state.json"}, ["state", "ralplan", "approve-execution", "--json"], ["state", "deep-interview", "approve-execution", "--json"], ["state", "ultragoal", "approve-execution", "--json"]]),
    ("승인: 심화 면접", [JSON_WRITE("deep-interview", "interviewing"), ["state", "deep-interview", "approve-execution"], ["state", "deep-interview", "handoff", "--to", "ultragoal", "--json"], JSON_WRITE("deep-interview", "handoff"), ["state", "deep-interview", "approve-execution"], ["state", "deep-interview", "handoff", "--to", "ultragoal", "--json"], ["state", "deep-interview", "handoff", "--to", "ralplan", "--json"], ["state", "ralplan", "approve-execution"], ["state", "ralplan", "handoff", "--to", "ultragoal", "--json"]]),
    ("모르는 동사", [["state", "bogusaction", "extra", "--json"]]),
    ("심화 면접 단계: 쓰기·읽기", [DI("read"), DI("read", "--json"), DI("write"), DI("write", "--json", "--input", "[1]"), DI("write", "--input", "{bad"), DI("write", "--input", "{}", "--session-id", ""), DI("write", "--input", "{}", "--session-id", "a/b"), {"env": {"GJC_SESSION_ID": None}}, DI("write", "--input", "{}"), DI("write", "--json", "--input", "{}"), DI("read"), {"env": {"GJC_SESSION_ID": SID}},
        DI("write", "--input", '{"active":true,"current_phase":"interviewing","state":{"rounds":[],"current_phase":"x","intent_contract":{"a":1}}}'), DI("read", "--json"),
        DI("write", "--json", "--input", '{"state":{"rounds":[{"round":1,"round_id":"r1","lifecycle":"scored","ambiguity":0.05}],"established_facts":[{"id":"f1","disputed":true}],"current_ambiguity":0.01}}'),
        DI("write", "--input", '{"top":1,"state":{"established_facts":[{"id":"f2"}],"rounds":[{"round":1,"round_id":"r1","question_text":"q"},{"note":"legacy"}]}}'), DI("read", "--json"),
        DI("write", "--reset", "--input", '{"state":{"note":"n"}}'), DI("read", "--json"),
        DI("write", "--input", '{"state":{"user_response":"' + "x" * 10001 + '"}}'), DI("write", "--json", "--input", '{"initial_idea":5}'),
        {"cwdfile": {"p.json": '{"state":{"from_file":true}}'}}, DI("write", "--input", "@p.json"), DI("write", "--input", "@missing.json"), DI("write", "--input", "@.")]),
    ("심화 면접 단계: stage·check·apply·discard", [DI("stage", "--input", "{}"), DI("stage", "--input", "{}", "--for", "bogus"), DI("stage", "--for", "record-round", "--input", "{}"), DI("check"), DI("apply", "--json"), DI("discard"),
        DI("stage", "--for", "initialize-context", "--input", '{"state":{"initial_idea":"idea"},"current_phase":"x"}'), DI("stage", "--for", "merge-state", "--input", "{}"), DI("read"), DI("check", "--json"), DI("write", "--input", "{}"), DI("apply", "--json"), DI("apply"),
        DI("stage", "--for", "record-round", "--input", '{"state":{"rounds":[{"round":1,"round_id":"r1","lifecycle":"scored","ambiguity":0.3}]}}'), DI("read", "--json"), DI("check"),
        {"bump": "deep-interview-state.json"}, DI("check"), DI("check", "--json"), DI("apply"), DI("discard", "--json"),
        {"raw": {"deep-interview-draft.json": "{bad"}}, DI("check"), DI("read", "--json"), DI("discard"),
        DI("stage", "--for", "update-facts", "--input", '{"state":{"established_facts":[{"id":"f1","disputed":true}]}}'), DI("apply"), DI("read", "--json"),
        DI("clear", "--json"), DI("stage", "--for", "merge-state", "--input", "{}"), DI("approve-execution", "--json"), DI("handoff", "--to", "ralplan", "--json")]),
    ("ralplan 심기", [RP("작업 하나"), RP("--json", "--deliberate", "작업 둘"), ["state", "read", "--json"], RP(), RP("--json"), RP("--bogus", "x"), RP("--architect", "nope", "x"), RP("--critic", " ", "x"),
        RP("--critic", "openai-code", "--architect", "openai-code", "--interactive", "작업", "셋"), RP("--lane-verdict", "a", "x"), RP("--session-id", "a/b", "x"), RP("--session-id", "a..b", "x"), RP("--session-id", "", "x"), RP("--session-id", "s.2", "--json", "다른 세션")]),
    ("ralplan 심기: 세션·바인딩·대상", [{"env": {"GJC_SESSION_ID": None}}, RP("x"), {"env": {"GJC_SESSION_ID": SID}}, JSON_WRITE("deep-interview", "interviewing"), RP("면접 뒤 계획"), ["state", "read", "--json"],
        {"raw": {"ralplan-state.json": {"run_id": "keep-1", "active": True, "handoff_from": "deep-interview", "handoff_at": "2026-01-01T00:00:00.000Z"}}}, RP("--json", "이어 심기"),
        {"raw": {"ralplan-state.json": {"run_id": "keep-2", "repository_binding": {"schema": "gjc.repository_binding.v1", "worktreeRoot": "/nowhere", "commonDir": None}}}}, RP("x"),
        {"raw": {"ralplan-state.json": {"run_id": "keep-3", "repository_binding": {"schema": "bogus"}}}}, RP("x"),
        {"raw": {"ralplan-state.json": {"run_id": "bad/id"}}}, RP("x"), {"raw": {"ralplan-state.json": "{bad"}}, RP("x"), {"raw": {"ralplan-state.json": "[]"}}, RP("x"),
        RP("--worktree-root", "nope", "x"), RP("--worktree-root", ".", "x"), RP("--worktree-root", "--json", "x"), RP("--worktree-root", "a", "--worktree-root", "b", "x")]),
    ("ralplan 심기: git 작업 트리", [{"sh": ["git init -q -b main . && mkdir -p sub && touch sub/.keep"]}, RP("--worktree-root", ".", "빈 저장소"), {"sh": ["GIT_COMMITTER_DATE=2026-01-01T00:00:00Z git -c user.name=t -c user.email=t@t commit -q --allow-empty -m init --date=2026-01-01T00:00:00Z"]},
        RP("--worktree-root", "sub", "x"), RP("--json", "--worktree-root", ".", "저장소 심기"), RP("--json", "다시"), ["state", "read", "--json"]]),
    ("ralplan 심기: .gjc 심링크", [{"sh": ["git init -q -b main . && mkdir sub && ln -s sub .gjc && GIT_COMMITTER_DATE=2026-01-01T00:00:00Z git -c user.name=t -c user.email=t@t commit -q --allow-empty -m init --date=2026-01-01T00:00:00Z"]}, RP("--worktree-root", ".", "x"), RP("링크 아래 심기")]),
    ("ralplan 기록: 단계·중복·거절·상한", [RP("작업"), {"cwdfile": {"p.md": "# 계획\n본문"}},
        RPW("planner", 1, "--artifact", "p.md"), RPW("planner", 1, "--artifact", "p.md", "--json"), RPW("planner", 1, "--artifact", "다른 내용"),
        RPW("architect", 2, "--artifact", "인라인 내용", "--json", "--lane-verdict", "watch"), RPW("architect", 3, "--artifact", "x"),
        RPW("architect", 3, "--artifact", "x", "--json"), ["state", "read", "--json"]]),
    ("ralplan 기록: 인자 오류", [RP("작업"), RPW("planner", 0, "--artifact", "x"), RPW("bogus", 1, "--artifact", "x"), RP("--write", "--stage", "planner", "--artifact", "x"),
        RPW("planner", 1), RPW("planner", 1, "--artifact", ""), RPW("planner", 1, "--artifact-env", "OTHER"), RPW("planner", 1, "--artifact", "x", "--artifact-env", "GJC_RALPLAN_ARTIFACT"),
        RPW("planner", 1, "--artifact", "x", "--architect-id", "a"), RPW("adr", 1, "--artifact", "x", "--fallback-reason", "not_found"),
        RPW("planner", 1, "--artifact", "x", "--planner-id", "-bad"), RPW("planner", 1, "--artifact", "x", "--planner-resumable", "yes"),
        RPW("planner", 1, "--artifact", "x", "--fallback-reason", "nope", "--fallback-attempted-id", "a", "--fallback-stage-n", "1"),
        RPW("planner", 1, "--artifact", "x", "--fallback-reason", "not_found"), RPW("planner", 1, "--artifact", "x", "--lane-verdict", "OKAY"),
        RPW("critic", 1, "--artifact", "x", "--lane-verdict", "CLEAR"), RPW("planner", 1, "--artifact", "x", "--run-id", "../x"),
        RPW("planner", 1, "--artifact", "x", "--planner-id", "pl-1", "--planner-resumable", "true", "--fallback-reason", "resume_failed", "--fallback-attempted-id", "old.1", "--fallback-stage-n", "1", "--json"),
        ["state", "read", "--json"]]),
    ("ralplan 기록: 반복 상한·설정", [{"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    maxIterations: 2\n    maxReviewPassesPerLane: \"2\"\n"}}, RP("작업"),
        RPW("planner", 1, "--artifact", "a"), RPW("architect", 2, "--artifact", "b"), RPW("architect", 3, "--artifact", "c", "--json"), RPW("critic", 4, "--artifact", "d", "--lane-verdict", "iterate"),
        RPW("revision", 5, "--artifact", "e"), RPW("revision", 6, "--artifact", "f"), RPW("revision", 6, "--artifact", "f", "--json"), ["state", "read", "--json"]]),
    ("ralplan 기록: 잘못된 설정·심기 전·새 실행", [{"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    maxReviewPassesPerLane: x\n"}}, RPW("planner", 1, "--artifact", "a"),
        {"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    maxIterations: 0\n"}}, RPW("planner", 1, "--artifact", "a"), {"cwdfile": {".gjc/config.yml": "- 1\n"}}, RPW("planner", 1, "--artifact", "a"),
        {"cwdfile": {".gjc/config.yml": ""}}, RPW("planner", 1, "--artifact", "a"), ["state", "read", "--json"], RPW("critic", 1, "--artifact", "b", "--run-id", "run-2", "--lane-verdict", "okay"),
        RPW("planner", 2, "--artifact", "c", "--run-id", "run-2"), ["state", "read", "--json"]]),
    ("ralplan 기록: 원장 복구·환경 내용", [RP("작업"), RPW("planner", 1, "--artifact", "a"), {"sh": ["rm .gjc/_session-*/plans/ralplan/*/index.jsonl"]},
        RPW("planner", 1, "--artifact", "a", "--json"), RPW("planner", 1, "--artifact", "b"), {"env": {"GJC_RALPLAN_ARTIFACT": "환경 내용 sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"}},
        RPW("critic", 2, "--artifact-env", "GJC_RALPLAN_ARTIFACT"), {"env": {"GJC_RALPLAN_ARTIFACT": None}}, RPW("critic", 3, "--artifact-env", "GJC_RALPLAN_ARTIFACT")]),
    ("ralplan 기록: final·자동 인계", [RP("작업"), RPW("planner", 1, "--artifact", "a"), RPW("final", 2, "--artifact", "최종 계획", "--json"), RPW("final", 2, "--artifact", "최종 계획", "--json"),
        RPW("final", 2, "--artifact", "최종 계획"), RPW("final", 2, "--artifact", "다른 계획"), ["state", "read", "--json"],
        {"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    autoHandoff: ultragoal\n"}}, RPW("final", 3, "--artifact", "셋째 계획", "--json"), ["state", "read", "--json"],
        {"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    autoHandoff: bogus\n"}}, RPW("final", 4, "--artifact", "넷째"), RPW("final", 3, "--artifact", "셋째 계획", "--json")]),
    ("ralplan 기록: final 사본·원장 복구·잠긴 단계", [RP("작업"), RPW("final", 1, "--artifact", "계획"), {"sh": ["echo x > .gjc/_session-*/plans/ralplan/*/pending-approval.md"]},
        RPW("final", 1, "--artifact", "계획"), {"sh": ["rm .gjc/_session-*/plans/ralplan/*/pending-approval.md"]}, RPW("final", 1, "--artifact", "계획", "--json"),
        {"sh": ["rm .gjc/_session-*/plans/ralplan/*/index.jsonl"]}, RPW("final", 1, "--artifact", "계획", "--json"), ["state", "read", "--json"],
        JSON_WRITE("ralplan", "handoff"), RPW("final", 2, "--artifact", "새 계획"), RPW("final", 1, "--artifact", "계획", "--json"), ["state", "read", "--json"]]),
    ("ralplan 기록: 막힌 뒤 final", [{"cwdfile": {".gjc/config.yml": "gjc:\n  ralplan:\n    autoHandoff: autoresearch\n"}}, RP("작업"), RPW("architect", 1, "--artifact", "a"), RPW("architect", 2, "--artifact", "b"),
        RPW("final", 3, "--artifact", "최종", "--json"), ["state", "read", "--json"], RPW("final", 3, "--artifact", "최종", "--json"), RPW("final", 4, "--artifact", "다른 실행", "--run-id", "run-9", "--json"), ["state", "read", "--json"]]),
    ("ralplan 기록: disposition", [RP("작업"), {"cwdfile": {"mk.py": MK_PY}}, RPW("planner", 1, "--artifact", "p"), RPW("architect", 2, "--artifact", "a"), RPW("critic", 2, "--artifact", "c"),
        {"sh": [f"python3 mk.py {v}" for v in ("ok", "fenced", "sha", "open", "stage", "bogus-conflict", "collapse", "keyid")]},
        RPW("disposition", 2, "--artifact", "sha.json"), RPW("disposition", 2, "--artifact", "open.json"), RPW("disposition", 2, "--artifact", "stage.json"),
        RPW("disposition", 2, "--artifact", "bogus-conflict.json"), RPW("disposition", 2, "--artifact", "다듬지 않은 글"),
        RPW("disposition", 2, "--artifact", "{\"schema\": 1}"), RPW("disposition", 3, "--artifact", "keyid.json"),
        RPW("disposition", 2, "--artifact", "ok.json", "--json"), RPW("disposition", 2, "--artifact", "fenced.json", "--json"), RPW("disposition", 2, "--artifact", "collapse.json"),
        RPW("disposition", 2, "--artifact", "keyid.json", "--json"), ["state", "read", "--json"]]),
    ("ralplan doctor", [RP("doctor"), RP("doctor", "--json"), RP("작업"), RPW("planner", 1, "--artifact", "a"), RP("doctor", "--json"), RP("doctor", "bogus"), {"tamper": "ralplan-state.json"}, RP("doctor", "--json"), ["state", "doctor", "--mode", "bogus"], ["state", "doctor", "--skill", "ralplan", "--mode", "bogus"], ["state", "gc", "--mode", "bogus", "--dry-run"], ["state", "doctor", "bogus"]]),
    ("심화 면접 씨앗", [DI("아이디어 하나"), DI("--json", "--quick", "한국어", "아이디어"), ["state", "read", "--json"], DI(), DI("--json"), DI("--bogus", "x"), DI("--quick", "--deep", "x"),
        DI("--threshold", "0", "x"), DI("--threshold", "abc", "x"), DI("--threshold", "1.5", "x"), DI("--threshold", "1", "--json", "x"), DI("--threshold", " 0.3 ", "--threshold-source", " src ", "--json", "x"), DI("--threshold", "0x1", "--json", "x"), DI("--threshold", "1e-1", "x"), DI("--threshold", "", "x"), DI("x", "--threshold"),
        DI("--json", "Please answer in English"), DI("--json", "plain idea"), DI("--session-id", "a/b", "x"), DI("--session-id", "", "x"), DI("--session-id", "a..b", "x"), DI("--session-id", "s.2", "--json", "다른 세션"),
        {"env": {"GJC_SESSION_ID": None}}, DI("x"), {"env": {"GJC_SESSION_ID": SID}}, DI("y" * 50001)]),
    ("심화 면접 씨앗: 설정·기존 상태·추적", [{"cwdfile": {".gjc/config.yml": "gjc:\n  deepInterview:\n    ambiguityThreshold: 0.25\n"}}, DI("--json", "--deep", "x"), DI("--threshold", "0.4", "x"),
        {"cwdfile": {".gjc/config.yml": "gjc:\n  deepInterview:\n    ambiguityThreshold: 2\n"}}, DI("--json", "--deep", "x"), {"cwdfile": {".gjc/config.yml": "gjc: [\n"}}, DI("--json", "x"), {"cwdfile": {".gjc/config.yml": "gjc:\n  deepInterview: 3\n"}}, DI("--json", "x"), {"cwdfile": {".gjc/config.yml": "gjc:\n  deepInterview:\n    ambiguityThreshold: '0.3'\n"}}, DI("--json", "x"),
        JSON_WRITE("deep-interview", "handoff"), DI("다시"), {"raw": {"deep-interview-state.json": {"state": {"crystal": {}}}}}, DI("x"), {"raw": {"deep-interview-state.json": {"version": 3}}}, DI("x"), {"raw": {"deep-interview-state.json": {"version": 1.5}}}, DI("x"), {"raw": {"deep-interview-state.json": "{bad"}}, DI("x"),
        {"cwdfile": {"package.json": '{"name":"demo","workspaces":["a"],"scripts":{"build":"b","test":"t"},"dependencies":{"react":"1","left-pad":"1"},"devDependencies":{"typescript":"5"}}', "src/cli-tool.ts": "x", "src/state/store.rs": "x", "docs/Deep_Interview.md": "x", "src/other.txt": "x", "node_modules/cli/cli.ts": "x", "README.md": "x", "a/b/c/d/e/f/g/cli.ts": "x"}}, DI("--trace", "--json", "The cli tool and the state"), ["state", "deep-interview", "read", "--json"], DI("--trace", "추적")]),
    ("심화 면접 명세 쓰기: 인자·상태", [DIW(), DIW("--spec", ""), DIW("--spec", "x", "--stage", "draft"), DIW("--spec", "x", "--stage", " final ", "--slug", "../a"), DIW("--spec", "x", "--handoff", "ultragoal"), DIW("--spec", "x", "--bogus"), DIW("--spec", "x", "--slug", "a", "--session-id", "a/b"), DIW("--spec", "x", "--slug", "a", "--session-id", "a..b"),
        DIW("--spec", "# spec", "--slug", "one"), ["state", "read", "--json"], {"cwdfile": {"spec.md": "# from file\nbody"}}, DIW("--spec", "spec.md", "--slug", "one", "--json"), DIW("--spec", ".", "--slug", "dir", "--json"), DIW("--spec", "x" * 100001, "--slug", "big"),
        {"raw": {"deep-interview-state.json": "{bad"}}, DIW("--spec", "x", "--slug", "c"), DIW("--spec", "x", "--slug", "c", "--force", "--json"), {"raw": {"deep-interview-state.json": {"version": 3}}}, DIW("--spec", "x", "--slug", "c"), {"raw": {"deep-interview-state.json": {"state": {"crystal": 1}}}}, DIW("--spec", "x", "--slug", "c"),
        {"cwdfile": {".gjc/_session-t-sess-1/specs/deep-interview-index.jsonl": "{bad\n"}}, {"raw": {"deep-interview-state.json": {}}}, DIW("--spec", "x", "--slug", "d"), {"cwdfile": {".gjc/_session-t-sess-1/specs/deep-interview-index.jsonl": '{"slug":"d","stage":"draft"}\n'}}, DIW("--spec", "x", "--slug", "d"),
        {"cwdfile": {".gjc/_session-t-sess-1/specs/deep-interview-index.jsonl": '{"slug":"../d","stage":"final","path":"/x","created_at":"t","sha256":"' + "0" * 64 + '"}\n'}}, DIW("--spec", "x", "--slug", "d"),
        {"cwdfile": {".gjc/_session-t-sess-1/specs/deep-interview-index.jsonl": '{"slug":"d","stage":"final","path":"/elsewhere/d.md","created_at":"t","sha256":"' + "0" * 64 + '"}\n'}}, DIW("--spec", "x", "--slug", "d")]),
    ("심화 면접 명세 쓰기: 의도 계약·인계", [DI("아이디어"), DIW("--spec", "x", "--slug", "s"), DIS({"intent_contract": INTENT}), DIW("--spec", "artifact:report only", "--slug", "s"), DIW("--spec", "artifact:report constraint:no-net surface:extra artifact:report", "--slug", "s", "--json"), ["state", "deep-interview", "read", "--json"],
        DIS({"intent_contract": INTENT, "intent_review": INTENT_PENDING}), DIW("--spec", "artifact:report constraint:no-net surface:extra", "--slug", "s"), DIW("--spec", "artifact:report", "--slug", "s"),
        DIS({"intent_contract": INTENT, "intent_review": INTENT_APPROVED}), DIW("--spec", "artifact:report surface:extra", "--slug", "s"), DIS({"intent_contract": INTENT, "intent_review": INTENT_APPROVED, "rounds": [{"round": 1, "answer_hash": "b" * 64}]}), DIW("--spec", "artifact:report surface:extra", "--slug", "s"),
        DIS({"intent_contract": {**INTENT, "digest": "0" * 64}}), DIW("--spec", "artifact:report constraint:no-net", "--slug", "s"), DIS({}), DIW("--spec", "plan body", "--slug", "h", "--deliberate", "--json"), ["state", "read", "--json"], DIW("--spec", "again", "--slug", "h2", "--handoff", "ralplan")]),
    ("울트라골 기본 흐름", [UG("status"), UG("status", "--json"), UG("create-goals", "--brief", UG_BRIEF), UG("status"), UG("status", "--json"), UG("complete-goals"), UG("complete-goals", "--json"),
        UG("checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", " waiting on review "), UG("checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "waiting on review"),
        UG("complete-goals", "--json"), UG("checkpoint", "--goal-id", "G002", "--status", "failed", "--evidence", "broke", "--json", "--quality-gate-json", '{"note":1}'), UG("complete-goals"), UG("complete-goals", "--json"),
        UG("complete-goals", "--retry-failed", "--json"), UG("checkpoint", "--goal-id", "G001", "--status", "superseded", "--evidence", "dropped"), UG("checkpoint", "--goal-id", "G002", "--status", "review_blocked", "--evidence", "rb"),
        UG("complete-goals"), UG("status"), ["state", "ultragoal", "read", "--json"], UG("checkpoint", "--goal-id", "G002", "--status", "superseded", "--evidence", "gone", "--json"), UG("status"), UG("status", "--json"), UG("complete-goals", "--json")]),
    ("울트라골 인자·오류·도움말", [UG("bogus"), UG("--json"), UG("checkpoint", "--goal-id", "G001", "--status", "done", "--evidence", "x"), UG("checkpoint"), UG("complete-goals"), UG("create-goals"), UG("create-goals", "--brief", "   "),
        UG("create-goals", "--brief", "TBD"), UG("create-goals", "--brief", "@goal\n\n@goal x"), UG("create-goals", "--brief", "@goal: a\nnone"), UG("help"), UG("checkpoint", "--help"), UG("help", "review"), UG("-h", "steer"), UG("quality-gate", "-h"), UG("status", "--help", "succession"),
        {"cwdfile": {"brief.md": "From file\n@goal one\n@goal two\n"}}, UG("create", "--brief-file", "brief.md", "--gjc-goal-mode", "per-story", "--json"), UG("checkpoint", "--goal-id", "G009", "--status", "failed", "--evidence", "x"),
        UG("checkpoint", "--goal-id", "G001", "--status", "failed", "--evidence", "  "), UG("checkpoint", "--goal-id", "G001", "--status", "pending", "--evidence", "p", "--quality-gate-json", "missing.json"),
        {"cwdfile": {"qg.json": '{"a": [1, 2]}'}}, UG("checkpoint", "--goal-id", "G002", "--status", "blocked", "--evidence", "q", "--quality-gate-json", "qg.json"), UG("status", "--json"),
        {"env": {"GJC_SESSION_ID": None}}, UG("status"), UG("help"), {"env": {"GJC_SESSION_ID": SID}}]),
    ("울트라골 계획 파일·설정·검증 묶음", [UG_PLAN(), UG("status", "--json"), UG("complete-goals"), UG_PLAN(repositoryBinding={"schema": "gjc.repository_binding.v1", "worktreeRoot": "/nowhere", "commonDir": None}), UG("complete-goals"),
        {"cwdfile": {".gjc/config.yml": "gjc:\n  ultragoal:\n    nudgeBudget: 3\n"}}, UG("create-goals", "--brief", "a\n@goal one\n@goal two\n@goal three", "--validation-batch-json", '[{"schemaVersion": 1, "batchId": "b1", "memberIds": ["G003", "G001"], "finalGoalId": "G003"}]'), UG("status"), UG("status", "--json"),
        UG("create-goals", "--brief", "x", "--validation-batch-json", "[]", "--gjc-goal-mode", "per-story"), UG("create-goals", "--brief", "x", "--validation-batch-json", '[{"schemaVersion": 1, "batchId": "b", "memberIds": ["G001"], "finalGoalId": "G001"}]', "--gjc-goal-mode", "per-story"),
        UG("create-goals", "--brief", "@goal a\n@goal b", "--validation-batch-json", '[{"schemaVersion": 1, "batchId": "b", "memberIds": ["G001", "G001"], "finalGoalId": "G001"}]'), UG("create-goals", "--brief", "x", "--validation-batch-json", '{"a": 1}'),
        UG("create-goals", "--brief", "@goal a\n@goal b", "--validation-batch-json", '[{"schemaVersion": 1, "batchId": "b", "memberIds": ["G002"], "finalGoalId": "G001"}]'),
        {"cwdfile": {".gjc/config.yml": "gjc:\n  ultragoal:\n    nudgeBudget: -1\n"}}, UG("status"), {"raw": {"../ultragoal/ledger.jsonl": '{"event":"nudge","goalId":"G001"}\n{"event":"nudge","goalId":"G001"}\n'}}, UG("status"), ["state", "ultragoal", "read", "--json"]]),
    ("울트라골 조향", [UG("steer"), UG_ST("add_subgoal"), UG("create-goals", "--brief", "@goal a\n@goal b\n@goal c"), UG("steer"), UG_ST("bogus"), UG_ST("add_subgoal", "--title", " T "), UG_ST("add_subgoal", "--title", "T", "--objective", "O", *UG_ER, "--json"),
        UG_ST("split_subgoal", *UG_ER), UG_ST("split_subgoal", *UG_ER, "--goal-id", "G009"), UG_ST("split_subgoal", "--goal-id", "G002"), UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", "{bad"),
        UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", '[{"title":"s1","objective":"o1"}]'), UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", '[{"title":"s1","objective":"o1"},{"title":" s1 ","objective":"o1"}]'),
        UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", '[{"title":"s1","objective":"o1"},3]'), UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", '[{"title":"s1","objective":"o1"},{"title":"s2","objective":"o2"}]', "--json"),
        UG_ST("split_subgoal", *UG_ER, "--goal-id", "G002", "--replacements-json", "[]"), UG_ST("reorder_pending", *UG_ER, "--order-json", '["G003"]'), UG_ST("reorder_pending", *UG_ER, "--order-json", '["G002"]'), UG_ST("reorder_pending", *UG_ER, "--order-json", '["G009"]'),
        UG_ST("reorder_pending", *UG_ER, "--order-json", '["G001","G001"]'), UG_ST("reorder_pending", *UG_ER, "--order-json", '[1]'), UG_ST("reorder_pending", *UG_ER, "--order-json", '["G006","G005","G004","G003","G001"]'),
        UG_ST("revise_pending_wording", *UG_ER, "--goal-id", "G003"), UG_ST("revise_pending_wording", *UG_ER, "--goal-id", "G003", "--title", " "), UG_ST("revise_pending_wording", *UG_ER, "--goal-id", "G002", "--title", "t"),
        UG_ST("revise_pending_wording", *UG_ER, "--goal-id", "G003", "--objective", " new obj ", "--json"), UG_ST("annotate_ledger", "--evidence", "e"), UG_ST("annotate_ledger", *UG_ER), UG_ST("annotate_ledger", *UG_ER, "--json"),
        UG_ST("mark_blocked_superseded", *UG_ER, "--goal-id", "G001"), UG("checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "stuck"), UG_ST("mark_blocked_superseded", *UG_ER, "--goal-id", "G001", "--json"),
        UG("status"), UG("status", "--json"), ["state", "ultragoal", "read", "--json"], UG("complete-goals", "--json")]),
    ("울트라골 검토 막힘·분류·비평", [UG("create-goals", "--brief", "@goal a\n@goal b"), UG("record-review-blockers"), UG("record-review-blockers", "--goal-id", "G001", "--objective", "fix it"), UG("record-review-blockers", "--goal-id", "G001", "--objective", " fix it ", "--evidence", "ev", "--json"),
        UG("record-review-blockers", "--goal-id", "G001", "--objective", "fix it", "--evidence", "ev2"), UG("record-review-blockers", "--goal-id", "G001", "--objective", "fix two", "--evidence", "ev", "--title", " "), UG("record-review-blockers", "--goal-id", "G001", "--objective", "fix three", "--evidence", "ev", "--title", "Third"),
        UG("record-review-blockers", "--goal-id", "G001", "--objective", "fix four", "--evidence", "ev"), UG("record-review-blockers", "--goal-id", "G009", "--objective", "fix x", "--evidence", "ev"), UG("status"),
        UG("classify-blocker"), UG("classify-blocker", "--evidence", "e", "--classification", "maybe"), UG("classify-blocker", "--evidence", " e ", "--classification", "resolvable", "--goal-id", " G002 ", "--json"), UG("classify-blocker", "--evidence", "e", "--classification", "human_blocked"),
        UG("record-critic-verdict"), UG("record-critic-verdict", "--evidence", "e"), UG("record-critic-verdict", "--evidence", "e", "--terminus", "completion"), UG("record-critic-verdict", "--evidence", "e", "--terminus", "completion", "--verdict", "OKAY", "--blockers-json", '["x"]'),
        UG("record-critic-verdict", "--evidence", "e", "--terminus", "completion", "--verdict", "OKAY", "--blockers-json", "nope"), UG("record-critic-verdict", "--evidence", "e", "--terminus", "pause", "--verdict", "OKAY"),
        UG("record-critic-verdict", "--evidence", "e", "--terminus", "pause", "--verdict", "OKAY", "--classification-event-id", "cls-1"), UG_LEDGER(eventId="cls-1", event="blocker_classified", classification="human_blocked", evidence="x"),
        UG("record-critic-verdict", "--evidence", "e", "--terminus", "pause", "--verdict", "OKAY", "--classification-event-id", "cls-1", "--blockers-json", '[" b "]'), UG("record-critic-verdict", "--evidence", "e", "--terminus", "pause", "--verdict", "OKAY", "--classification-event-id", "cls-1", "--json"),
        UG("record-critic-gate-override", "--evidence", "o"), UG("record-critic-gate-override"),
        *[UG("record-critic-verdict", "--evidence", "e%d" % i, "--terminus", "completion", "--verdict", "ITERATE", "--blockers-json", '[" b "]', "--goal-id", "G002") for i in range(5)], UG("record-critic-verdict", "--evidence", "e", "--terminus", "completion", "--verdict", "REJECT"),
        UG("record-critic-gate-override", "--evidence", " o ", "--json"), UG("record-critic-gate-override", "--evidence", "o2"), UG("status"), ["state", "ultragoal", "read", "--json"]]),
    ("울트라골 품질 게이트 도구", [UG("quality-gate"), UG("quality-gate", "bogus"), UG("quality-gate", "init"), UG("quality-gate", "init", "--out", " "), UG("quality-gate", "--out", "x", "init"),
        UG("quality-gate", "init", "--out", "qg/t.json", "--surface", " CLI ", "--surface", "api", "--surface", "web", "--surface", "CLI", "--surface", "--json", "--surface", "mobile app", "--json"), UG("quality-gate", "init", "--out", "./qg/../d.json"),
        UG("quality-gate", "source-hash"), UG("quality-gate", "source-hash", "--json"), UG("quality-gate", "lane-selection"), UG("quality-gate", "lane-selection", "--json"),
        {"sh": ["git init -q -b main . && echo a > a.txt && git add a.txt && " + GIT_COMMIT]}, UG("quality-gate", "source-hash"), UG("quality-gate", "lane-selection", "--json"),
        {"sh": ["git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT + " && echo c >> a.txt && echo n > new.txt && mkdir -p src/auth && echo z > src/auth/x.rs && git add src/auth/x.rs"]},
        UG("quality-gate", "source-hash"), UG("quality-gate", "source-hash", "--json"), UG("quality-gate", "lane-selection"), UG("quality-gate", "lane-selection", "--json"),
        UG("create-goals", "--brief", "one"), {"sh": ["git rm -q --cached src/auth/x.rs && rm -r src qg d.json"]}, UG("quality-gate", "lane-selection", "--json"), UG("quality-gate", "lane-selection"),
        {"env": {"CI_DEV_CHANGED_PATHS": "docs/x.md\nnew.txt"}}, UG("quality-gate", "source-hash"), UG("quality-gate", "lane-selection", "--json"), {"env": {"CI_DEV_CHANGED_PATHS": None}},
        {"sh": ["git branch -q -m feat trunk && git branch -q dev main"]}, UG("quality-gate", "source-hash", "--json"), UG("checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "q", "--quality-gate-json", "qg2.json"),
        UG("quality-gate", "init", "--out", "qg2.json", "--surface", "tui"), UG("checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "q2", "--quality-gate-json", "qg2.json")]),
    ("울트라골 완료 체크포인트", [{"sh": ["git init -q -b main . && printf '.gjc/\\nartifacts/\\n*.json\\n' > .gitignore && echo a > a.txt && git add .gitignore a.txt && " + GIT_COMMIT + " && git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT]},
        UG("create-goals", "--brief", "@goal first\n@goal second"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e"), UG("complete-goals"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", " ", "--quality-gate-json", "x"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e", "--quality-gate-json", "{bad"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e", "--quality-gate-json", "[]"),
        {"sh": ["python3 $MKGATE g1.json legacy arch-reject no-artifact stale-hash", "python3 $MKGATE g2.json no-iteration", "python3 $MKGATE g3.json gen2 lane-bogus", "python3 $MKGATE g4.json lane-qa", "python3 $MKGATE g5.json deferred", "python3 $MKGATE g6.json lane-low"]},
        *[UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e", "--quality-gate-json", f"g{i}.json") for i in range(1, 7)],
        *[UG("quality-gate", "validate", "--quality-gate-json", f"g{i}.json", *a) for i in range(1, 6) for a in ((), ("--json",))],
        UG("quality-gate", "validate"), UG("quality-gate", "validate", "--quality-gate-json", "g1.json", "--goal-id", "G009", "--json"), UG("quality-gate", "validate", "--quality-gate-json", "[1]", "--json"),
        {"sh": ["python3 $MKGATE ok.json"]}, UG("quality-gate", "validate", "--quality-gate-json", "ok.json"), UG("quality-gate", "validate", "--quality-gate-json", "ok.json", "--json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "e", "--quality-gate-json", "ok.json"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", " done ", "--quality-gate-json", "ok.json", "--json"), UG("status"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "done"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "other", "--quality-gate-json", "ok.json"),
        {"sh": ["python3 $MKGATE nc.json no-critic", "python3 $MKGATE ci.json critic-iterate"]}, UG("quality-gate", "validate", "--quality-gate-json", "nc.json", "--json"), UG("quality-gate", "validate", "--quality-gate-json", "ci.json", "--goal-id", "G002"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "fin", "--quality-gate-json", "nc.json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "fin", "--quality-gate-json", "ok.json"), UG("status", "--json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "fin", "--json"), ["state", "ultragoal", "read", "--json"]]),
    ("울트라골 완료: 최종 집계·재생·막힘 대체", [{"sh": ["git init -q -b main . && printf '.gjc/\\nartifacts/\\n*.json\\n' > .gitignore && echo a > a.txt && git add .gitignore a.txt && " + GIT_COMMIT + " && git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT]},
        UG("create-goals", "--brief", "@goal first\n@goal second"), UG("complete-goals"), {"sh": ["python3 $MKGATE ok.json", "python3 $MKGATE nc.json no-critic"]},
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one", "--quality-gate-json", "nc.json", "--json"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one", "--json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "two", "--quality-gate-json", "nc.json"),
        {"sh": ["python3 $MKGATE --tamper 0 completionVerification.planGeneration x"]}, UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one", "--quality-gate-json", "nc.json", "--json"),
        {"sh": ["python3 $MKGATE --tamper 0 updatedAt 2020-01-01T00:00:00.000Z"]}, UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "one"),
        UG("record-review-blockers", "--goal-id", "G002", "--objective", "fix it", "--evidence", "rb"), UG("complete-goals", "--json"),
        UG("checkpoint", "--goal-id", "G003", "--status", "complete", "--evidence", "fixed", "--quality-gate-json", "ok.json", "--json"), UG("status", "--json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "late", "--quality-gate-json", "ok.json"), UG("checkpoint", "--goal-id", "G009", "--status", "complete", "--evidence", "x"),
        ["state", "ultragoal", "read", "--json"]]),
    ("울트라골 완료: 검증 묶음 지연·닫기", [{"sh": ["git init -q -b main . && printf '.gjc/\\nartifacts/\\n*.json\\n' > .gitignore && echo a > a.txt && git add .gitignore a.txt && " + GIT_COMMIT + " && git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT]},
        UG("create-goals", "--brief", "@goal a\n@goal b\n@goal c", "--validation-batch-json", '[{"schemaVersion": 1, "batchId": "b1", "memberIds": ["G002", "G001"], "finalGoalId": "G002"}]'), UG("complete-goals"),
        {"sh": ["python3 $MKGATE ok.json", "python3 $MKGATE d.json deferred", "python3 $MKGATE dl.json deferred deferred-lanes", "python3 $MKGATE dh.json deferred deferred-hash", "python3 $MKGATE cl.json close", "python3 $MKGATE cb.json close-bad"]},
        *[UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "d1", "--quality-gate-json", g) for g in ("ok.json", "dl.json", "dh.json", "cl.json")],
        UG("quality-gate", "validate", "--quality-gate-json", "d.json", "--json"), UG("quality-gate", "validate", "--quality-gate-json", "dl.json", "--goal-id", "G001"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "d1", "--quality-gate-json", "d.json", "--json"), UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "d1", "--json"),
        UG("quality-gate", "validate", "--quality-gate-json", "ok.json", "--json"), UG("quality-gate", "validate", "--quality-gate-json", "cb.json"), UG("quality-gate", "validate", "--quality-gate-json", "d.json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "c2", "--quality-gate-json", "ok.json"), UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "c2", "--quality-gate-json", "cb.json"),
        UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "c2", "--quality-gate-json", "cl.json", "--json"), UG("checkpoint", "--goal-id", "G002", "--status", "complete", "--evidence", "c2"),
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "d1"), UG("status"),
        UG("checkpoint", "--goal-id", "G003", "--status", "complete", "--evidence", "c3", "--quality-gate-json", "ok.json", "--json"), ["state", "ultragoal", "read", "--json"]]),
    ("울트라골 품질 게이트: executorQa 증거 종류", [{"sh": ["git init -q -b main . && printf '.gjc/\\nartifacts/\\n*.json\\n' > .gitignore && echo a > a.txt && git add .gitignore a.txt && " + GIT_COMMIT + " && git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT]},
        UG("create-goals", "--brief", "@goal a\n@goal b"), UG("complete-goals"), {"sh": ["python3 $QAGEN"]},
        *[UG("quality-gate", "validate", "--quality-gate-json", "qa/%s.json" % n, "--json") for n in ["base", *ug_qagen.CASES]],
        {"sh": ["mkdir -p crates/pi-natives/src/computer && echo 'fn main() {}' > crates/pi-natives/src/computer/x.rs && git add crates"]}, UG("quality-gate", "validate", "--quality-gate-json", "qa/base.json", "--json"), UG("quality-gate", "validate", "--quality-gate-json", "qa/tui-ok.json"),
        {"sh": ["python3 $QAGEN"]}, *[UG("quality-gate", "validate", "--quality-gate-json", "qa/%s.json" % n, "--json") for n in ["base", "tui-ok", "web-ok", "declared-code", *[c for c in ug_qagen.CASES if c.startswith("computer")]]],
        UG("checkpoint", "--goal-id", "G001", "--status", "complete", "--evidence", "e", "--quality-gate-json", "qa/computer-full.json", "--json")]),
    ("울트라골 review", [{"env": {"GH_TOKEN": None, "GITHUB_TOKEN": None}}, UG("review"), UG("review", "--json"), UG("review", "--mode", "review-start", "--json"), UG("status", "--json"),
        {"sh": ["git init -q -b main . && printf '.gjc/\\nartifacts/\\n*.json\\n' > .gitignore && echo a > a.txt && git add .gitignore a.txt && " + GIT_COMMIT + " && git checkout -q -b feat && echo b >> a.txt && git add a.txt && " + GIT_COMMIT]}, UG("review"), UG("review", "--mode", "x"), UG("review", "--mode", "review-only", "--json"), UG("review", "--branch", "main", "--json"), UG("review", "--branch", "nope"), UG("review", "--pr", "5", "--json"),
        UG("review", "--spec", "nope.md"), UG("review", "--spec", "."), {"cwdfile": {"spec.md": "# 계약\n본문\n"}}, UG("review", "--spec", "spec.md", "--json"), UG("review", "--spec", "./x/../spec.md", "--branch", "main", "--json"),
        UG("review", "--executor-qa-json", "[1]"), UG("review", "--executor-qa-json", "{bad"), UG("review", "--executor-qa-json", '{"blockers": [" b1 ", "", 3]}', "--json"),
        {"sh": ["python3 $MKGATE ok.json && python3 -c \"import json; g=json.load(open('ok.json')); json.dump(g['executorQa'], open('qa.json','w')); g['executorQa']['blockers']=['open item']; json.dump(g['executorQa'], open('qab.json','w'))\""]},
        UG("review", "--executor-qa-json", "qa.json", "--json"), UG("review", "--executor-qa", "qa.json", "--spec", "spec.md"), UG("review", "--executor-qa-json", "qab.json", "--spec", "spec.md", "--json"),
        UG("create-goals", "--brief", "@goal a\n@goal b"), UG("review", "--mode", "review-start", "--executor-qa-json", "qab.json", "--json"), UG("review", "--mode", "review-start", "--executor-qa-json", "qab.json", "--json"),
        UG("review", "--mode", "review-start", "--executor-qa-json", "qa.json", "--json"), UG("review", "--mode", "review-start"), UG("status", "--json"),
        {"sh": ["mkdir -p crates/pi-natives/src/computer && echo x > crates/pi-natives/src/computer/x.rs && git mv a.txt b.txt"]}, UG("review", "--executor-qa-json", "qa.json", "--json"), UG("review", "--branch", "main", "--executor-qa-json", "qa.json", "--json"),
        UG("review", "--help"), ["state", "ultragoal", "read", "--json"]]),
    ("오토리서치 기본 흐름", [AR("read"), AR("read", "--json"), AR(), AR("--json"), AR("Optimize", "the", "thing"), AR("goal", "--json"), AR("x", "-v"),
        AR("write", "--goal", " Find X ", "--mode", "web", "--slug", "m1", "--deliverable", "d1", "--deliverable", " d1 ", "--constraint", "c", "--primary-metric", "  lat ", "--metric-unit", "ms", "--metric-direction", "HIGHER", "--json"),
        AR("write", "--goal", "Find Y", "--mode", "data", "--slug", "m1"), AR("write", "--goal", "Find Y", "--mode", "data", "--slug", "m1", "--json"), AR("read", "--json"),
        AR("log-run", "--run-id", "r1", "--status", "keep", "--description", "first", "--metric", "0x10"),
        AR("log-run", "--run-id", "r2", "--status", "discard", "--description", " second ", "--metric", " 1.5 ", "--json"),
        AR("log-run", "--run-id", "r3", "--status", "crash", "--description", "third"),
        AR("log-run", "--run-id", "r4", "--status", "checks_failed", "--description", "fourth", "--slug", " s ", "--metric", "-0"),
        AR("critic", "--status-json", '{"verdict":"ok","n":1.0,"z":[2.50]}', "--evidence", "e", "--evidence", "e", "--caveat", "c", "--evaluator", " crit ", "--slug", "s"),
        AR("verdict", "--status-json", '{"status":"partial"}', "--evidence", "e1", "--evaluator", "ev"),
        AR("verdict", "--status-json", '{"verdict":"pass"}', "--evaluator", "ev", "--json"), AR("read", "--json"),
        AR("clear", "--json"), AR("clear"), AR("read", "--json"), AR("critic", "--status-json", "{}", "--evaluator", "e")]),
    ("오토리서치 실행 기록: 대기 실행·실험 설정", [AR("write", "--goal", "G", "--mode", "mixed", "--slug", "m2"),
        {"raw": {"../autoresearch/runs.jsonl": '{"runId":"p1","runNumber":4,"segment":1,"command":"bench","startedAt":5,"status":null,"metrics":{"a":1.0,"b":"x","__proto__":2},"asi":[1],"extra":true}\n{"runId":"bad","status":"weird"}\n{"runId":"done","runNumber":2,"status":"keep","metric":3,"flagged":true}\n'}},
        AR("log-run", "--run-id", "p1", "--status", "keep", "--description", "reuse", "--metric", "7"), AR("log-run", "--run-id", "done", "--status", "keep", "--description", "fresh"),
        {"raw": {"../autoresearch/experiment.json": {"name": "exp", "currentSegment": 3}}}, AR("log-run", "--run-id", "x", "--status", "discard", "--description", "seg"),
        AR("clear", "--json"), AR("log-run", "--run-id", "y", "--status", "keep", "--description", "no mission"),
        {"raw": {"../autoresearch/experiment.json": {"name": "", "currentSegment": 3}}}, AR("log-run", "--run-id", "y", "--status", "keep", "--description", "bad config"),
        {"raw": {"../autoresearch/experiment.json": {"name": "solo"}}}, AR("log-run", "--run-id", "y", "--status", "keep", "--description", "config only"), AR("read", "--json"), AR("clear"),
        {"raw": {"../autoresearch/experiment.json": "{x"}}, AR("log-run", "--run-id", "y", "--status", "keep", "--description", "corrupt config"),
        {"raw": {"../autoresearch/experiment.json": {"name": "n"}, "../autoresearch/runs.jsonl": "{x\n"}}, AR("log-run", "--run-id", "y", "--status", "keep", "--description", "corrupt runs"),
        {"sh": ["rm -f .gjc/_session-t-sess-1/autoresearch/runs.jsonl && mkdir -p .gjc/_session-t-sess-1/autoresearch/runs/a"]}, AR("write", "--goal", "G", "--mode", "web", "--slug", "m3"), AR("clear", "--json")]),
    ("오토리서치 인자·오류", [AR("--help"), AR("help"), AR("read", "-h"), AR("read", "--bogus"), AR("read", "--json", "--x"), AR("write", "--goal", "g"), AR("write", "--goal", " ", "--mode", "web", "--slug", "s"),
        AR("write", "--goal", "g", "--mode", "web", "--slug", " "), AR("write", "--goal", "g", "--mode", "web", "--slug", "../x"), AR("write", "--goal", "g", "--mode", "web", "--slug", ".hidden"), AR("write", "--goal", "g", "--mode", "Web", "--slug", "s"),
        AR("write", "--goal", "g", "--mode", "web", "--slug", "s", "--metric-direction", " Up "), AR("write", "--goal", "g", "--mode", "web", "--slug", "s", "--deliverable", "--json"), AR("write", "--goal", "g", "--mode", "web", "--slug", "s", "--deliverable", ""),
        AR("write", "--goal", "g", "--mode", "web", "--slug", "s", "--other", "v"), AR("log-run", "--run-id", "r", "--status", "keep", "--description", "d"), AR("log-run", "--run-id", "r", "--status", "keep", "--description", "d", "--metric", "abc"),
        AR("log-run", "--run-id", "r", "--status", "keep", "--description", "d", "--metric", "Infinity"), AR("log-run", "--run-id", "r", "--status", "bad", "--description", "d"), AR("log-run", "--status", "keep"), AR("log-run", "--run-id", "r", "--status", " ", "--description", "d"),
        AR("critic", "--status-json", "[1]", "--evaluator", "e"), AR("critic", "--status-json", "x", "--evaluator", "e"), AR("critic", "--status-json", "null", "--evaluator", "e"), AR("critic", "--status-json", "{}"), AR("verdict", "--evaluator", "e"), AR("verdict", "--status-json", "{}", "--evaluator", "e", "--evidence"),
        AR("report"), AR("handoff", "--to", "x"), AR("intake"), AR("intake", "--spec", "missing.md"), AR("--spec", ""), AR("--spec", "  ", "--json"), {"sh": ["mkdir -p specdir"]}, AR("intake", "--spec", "specdir"), AR("intake", "--spec", "a.md", "--other"),
        {"raw": {"../autoresearch/mission.json": "{bad"}}, AR("read"), AR("write", "--goal", "g", "--mode", "web", "--slug", "s"), AR("clear"),
        {"raw": {"../autoresearch/mission.json": "[1]"}}, AR("read", "--json"), {"raw": {"../autoresearch/mission.json": {"objective": "o", "slug": "s"}}}, AR("read"),
        {"raw": {"../autoresearch/mission.json": {"objective": "o", "slug": "s", "mode": 3}}}, AR("read"), {"raw": {"../autoresearch/mission.json": {"objective": " ", "slug": "s", "mode": "web"}}}, AR("read"),
        {"raw": {"../autoresearch/mission.json": {"objective": "o", "slug": "s", "mode": "web", "deliverables": "x"}}}, AR("read"),
        {"raw": {"../autoresearch/mission.json": {"objective": " o ", "slug": "s", "mode": "web", "deliverables": None, "constraints": [" a", "a", ""], "updatedAt": 5, "intake": "handoff", "specPath": " ", "handedOffAt": "h", "primaryMetric": " p ", "metricDirection": "Higher", "state_revision": 4}}}, AR("read", "--json"),
        AR("write", "--goal", "g", "--mode", "web", "--slug", "s", "--json"), {"raw": {"../autoresearch/ledger.jsonl": "{x\n"}}, AR("read", "--json"), AR("verdict", "--status-json", "{}", "--evaluator", "e"),
        {"env": {"GJC_SESSION_ID": None}}, AR("write", "--goal", "g", "--mode", "web", "--slug", "s"), AR("clear"), AR("critic", "--status-json", "{}", "--evaluator", "e"), AR("log-run", "--run-id", "r", "--status", "keep", "--description", "d"), AR("intake", "--spec", "missing.md"),
        {"env": {"GJC_SESSION_ID": "a/b"}}, AR("read"), {"env": {"GJC_SESSION_ID": "  "}}, AR("clear")]),
    ("오토리서치 명세 들이기", [{"cwdfile": {"docs/spec-one.md": "# Tokenizer throughput\n\n- Interview ID: DI Mission 7!\nautoresearch-mode: Data\n- autoresearch-metric:  tok/s \nautoresearch-metric-unit: tps\nautoresearch-metric-direction: Higher\n\n## Deliverables\n- bench report\n* bench report\n- [ ] table\n\n## Constraints\n- no network\n\n## Other\n- ignored\n", "plan.v2.md": "\n## Plan notes\nautoresearch-mode: mixed\n### Acceptance Criteria\n- [x] first done\n- - [ ] nested item\n", "nomode.md": "# t\n", "baddir.md": "autoresearch-mode: web\nautoresearch-metric-direction: sideways\n", "!!!.md": "autoresearch-mode: web\n"}},
        AR("intake", "--spec", "docs/spec-one.md", "--json"), AR("read", "--json"), AR("--spec", "./docs/../plan.v2.md"), AR("--spec", "plan.v2.md", "--json", "extra"), AR("read", "--json"),
        AR("intake", "--spec", "nomode.md"), AR("intake", "--spec", "baddir.md"), AR("intake", "--spec", "!!!.md"), AR("log-run", "--run-id", "r", "--status", "keep", "--description", "d"), AR("verdict", "--status-json", "{}", "--evaluator", "e"), AR("clear", "--json")]),
    ("오토리서치 최근 세션 읽기", [{"env": {"GJC_SESSION_ID": None}}, AR("read"),
        {"sh": ["mkdir -p .gjc/_session-a .gjc/_session-b .gjc/_session-c%2Ed .gjc/_session-bad%ZZ .gjc/_session-x%2Fy && touch .gjc/_session-x%2Fy/.session-activity.json",
                "echo '{\"updated_at\":\"2026-01-01T00:00:00.000Z\"}' > .gjc/_session-a/.session-activity.json",
                "echo '{\"updated_at\":\"2026-01-01T00:00:00.500Z\"}' > .gjc/_session-b/.session-activity.json"]}, AR("read"),
        {"sh": ["echo '{\"updated_at\":\"2026-01-02T00:00:00.000Z\"}' > .gjc/_session-c%2Ed/.session-activity.json"]}, AR("read"), AR("read", "--json"),
        {"sh": ["echo '{\"updated_at\":\"2099-01-02T00:00:00.000Z\"}' > .gjc/_session-a/.session-activity.json", "echo '{\"updated_at\":5}' > .gjc/_session-b/.session-activity.json"]}, AR("read"),
        {"sh": ["rm -rf .gjc/_session-a .gjc/_session-b .gjc/_session-c%2Ed"]}, AR("read")]),
    ("울트라골 계승: 제안·울타리·입양", [SU_REPOS, UGA("s", "succession", "status"), UGA("s", "succession", "status", "--json"), UGA("s", "succession", "bogus"), UGA("s", "succession"),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G001", *SU_AUTH),
        UGA("s", "create-goals", "--brief", 'Ship\n\n@goal: First\nDo one\n@goal: Second\nDo two\n@goal: Third\nDo three\n@goal: Fourth\nDo four\n@goal: Fifth\nDo five', "--validation-batch-json", '[{"schemaVersion":1,"batchId":"b1","memberIds":["G003","G004"],"finalGoalId":"G004"}]'),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G001", "--authorize", "", "--authorized-by", "me"),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G001", "--authorize", "TODO", "--authorized-by", "me"),
        UGA("s", "succession", "offer", "--target-repo", "../t", *SU_AUTH), UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G009", *SU_AUTH),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", " ", *SU_AUTH), UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G001", "--goal-id", "G001", *SU_AUTH),
        UGA("s", "succession", "offer", "--target-repo", ".", "--goal-id", "G001", *SU_AUTH), UGA("s", "succession", "offer", "--target-repo", "nope", "--goal-id", "G001", *SU_AUTH),
        UGA("s", "succession", "offer", "--target-repo", "f.txt", "--goal-id", "G001", *SU_AUTH), UGA("s", "succession", "offer", "--goal-id", "G001", *SU_AUTH),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G003", *SU_AUTH),
        UGA("s", "complete-goals"), UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G002", *SU_AUTH),
        UGA("s", "checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "waiting on infra"), UGA("s", "checkpoint", "--goal-id", "G005", "--status", "superseded", "--evidence", "dropped"),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G005", *SU_AUTH),
        UGA("s", "checkpoint", "--goal-id", "G002", "--status", "failed", "--evidence", " broke on x "),
        {"sh": ["""cd s && printf '%s\\n' '{"event":"blocker_classified","goalId":"G002","classification":"env","evidence":"needs db"}' '{"event":"critic_verdict","goalId":"G002","blockers":["fix y",3,"fix y"]}' '{"event":"blocker_classified","goalId":"G002","evidence":" "}' >> .gjc/_session-t-sess-1/ultragoal/ledger.jsonl"""]},
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G004", "--goal-id", "G002", "--goal-id", "G003", *SU_AUTH, "--json"),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G003", "--goal-id", "G004", "--goal-id", "G002", *SU_AUTH),
        UGA("s", "succession", "offer", "--target-repo", "../u", "--goal-id", "G001", *SU_AUTH), UGA("s", "succession", "status"), UGA("s", "succession", "status", "--json"),
        UGA("s", "checkpoint", "--goal-id", "G002", "--status", "failed", "--evidence", "again"), UGA("s", "checkpoint", "--goal-id", "G001", "--status", "pending", "--evidence", "unblocked"),
        UGA("s", "complete-goals"), UGA("s", "checkpoint", "--goal-id", "G001", "--status", "failed", "--evidence", "later"), UGA("s", "complete-goals"),
        UGA("s", "checkpoint", "--goal-id", "G003", "--status", "complete", "--evidence", "done"),
        UGA("u", "succession", "adopt", "--offer", SU_OFFER), UGA("t", "succession", "adopt", "--offer", "../s/nope.json"), UGA("t", "succession", "adopt"),
        {"sh": ["cp " + SU_SDIR + "succession/offer-*.json x/copy.json", "echo '{' > s/bad.json", "echo '{\"schema\":\"x\"}' > s/schema.json", "echo '{\"schema\":\"gjc.ultragoal_succession_offer.v1\"}' > s/incomplete.json",
                "python3 -c \"import glob,json; p=glob.glob('" + SU_SDIR + "succession/offer-*.json')[0]; d=json.load(open(p)); d['operationId']='0'*64; json.dump(d,open('s/forged.json','w')); d=json.load(open(p)); d['carryover']['goals']=d['carryover']['goals'][:1]; json.dump(d,open('s/short.json','w')); d=json.load(open(p)); d['carryover']['goals'][0]['unresolvedObligations']=None; json.dump(d,open('s/noobl.json','w')); d=json.load(open(p)); d['target']['repository']={'schema':'x'}; json.dump(d,open('s/badbind.json','w'))\""]},
        UGA("t", "succession", "adopt", "--offer", "../x/copy.json"), UGA("t", "succession", "adopt", "--offer", "../s/bad.json"), UGA("t", "succession", "adopt", "--offer", "../s/schema.json"),
        UGA("t", "succession", "adopt", "--offer", "../s/incomplete.json"), UGA("t", "succession", "adopt", "--offer", "../s/forged.json"), UGA("t", "succession", "adopt", "--offer", "../s/short.json"),
        UGA("t", "succession", "adopt", "--offer", "../s/noobl.json"), UGA("t", "succession", "adopt", "--offer", "../s/badbind.json"),
        {"sh": ["mv " + SU_SDIR + "succession/outgoing-fence.json x/fence.json"]}, UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"sh": ["mv x/fence.json " + SU_SDIR + "succession/outgoing-fence.json", "cp " + SU_SDIR + "succession/offer-*.json x/orig.json && sed -i 's/move it/move them/' " + SU_SDIR + "succession/offer-*.json"]},
        UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"sh": ["for f in " + SU_SDIR + "succession/offer-*.json; do cp x/orig.json $f; done", "cp " + SU_SDIR + "goals.json x/goals.json && sed -i 's/Do two/Do 2/' " + SU_SDIR + "goals.json"]},
        UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"sh": ["cp x/goals.json " + SU_SDIR + "goals.json"]},
        UGA("t", "succession", "adopt", "--offer", SU_OFFER, "--gjc-goal-mode", "per-story", "--json"), UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        UGA("t", "succession", "status"), UGA("t", "succession", "status", "--json"), UGA("t", "status", "--json"), UGA("t", "complete-goals"),
        {"env": {"GJC_SESSION_ID": "t-sess-2"}}, UGA("t", "succession", "adopt", "--offer", SU_OFFER), UGA("t", "succession", "status")]),
    ("울트라골 계승: 차 있는 대상·발행 전 입양·발행된 계획 없음", [SU_REPOS, UGA("s", "create-goals", "--brief", 'Ship\n\n@goal: First\nDo one\n@goal: Second\nDo two\n@goal: Third\nDo three\n@goal: Fourth\nDo four\n@goal: Fifth\nDo five'),
        UGA("s", "succession", "offer", "--target-repo", "../t", "--goal-id", "G002", *SU_AUTH),
        UGA("t", "create-goals", "--brief", "Other\n\n@goal: A\nDo a"), UGA("t", "succession", "adopt", "--offer", SU_OFFER), UGA("t", "succession", "status"),
        {"env": {"GJC_SESSION_ID": "t-sess-3"}}, UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"sh": ["rm -f t/.gjc/ultragoal/succession/claims/*.json"]}, UGA("t", "succession", "adopt", "--offer", SU_OFFER, "--json"),
        {"sh": ["sed -i 's/\"published\"/\"pending\"/' t/.gjc/_session-t-sess-3/ultragoal/succession/adoption.json"]},
        UGA("t", "complete-goals"), UGA("t", "checkpoint", "--goal-id", "G001", "--status", "failed", "--evidence", "x"), UGA("t", "succession", "status"),
        UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"sh": ["rm t/.gjc/_session-t-sess-3/ultragoal/goals.json"]}, UGA("t", "succession", "adopt", "--offer", SU_OFFER),
        {"env": {"GJC_SESSION_ID": "t-sess-1"}}, UGA("s", "succession", "offer", "--target-repo", "../u", "--goal-id", "G002", *SU_AUTH)]),
    ("딥인터뷰 결정화: 게시·재생·다음 판", [DI("--crystallize"), DI_CRY(), DI_CRY("--bogus"), DI_CRY("--input"), DI_CRY("--input", "{bad"), DI_CRY("--input", "[]"), DI_CRY("--input", "@nope.json"),
        DI_CRY("--input", "{}"), {"sh": [CRY("transcript", "t1"), CRY("input", "ok.json", "ready1"), CRY("input", "mis.json", "ready1", "'content=2:Other text.'"), CRY("input", "stale.json", "ready1", "rev=9"), CRY("input", "part.json", "ready1", "start=1")]},
        DI_CRY("--input", "@mis.json"), DI_CRY("--input", "@stale.json"), DI_CRY("--input", "@part.json"), DI_CRY("--input", "@ok.json", "--session-id", "other"),
        DI_CRY("--input", "@ok.json"), DI_CRY("--input", "@ok.json"), DI_CRY("--input", "@ok.json", "--json"), ["deep-interview", "--crystallize", "--slug", "other", "--input", "@ok.json"],
        {"sh": [CRY("append", "user", "'Also add a TUI.'"), CRY("input", "v2.json", "tui", "start=3", "prior=stored"), CRY("input", "bp.json", "tui", "start=3", "prior=bogus"), CRY("input", "old.json", "ready1", "end=2")]},
        DI_CRY("--input", "@bp.json"), DI_CRY("--input", "@old.json"), DI_CRY("--input", "@v2.json", "--json"), DI_CRY("--input", "@v2.json"), ["state", "deep-interview", "read", "--json"]]),
    ("딥인터뷰 결정화: 막힘·근거 없는 확정·세션 기록", [{"sh": [CRY("transcript", "t1"), CRY("input", "mi.json", "missing"), CRY("input", "un.json", "unanchored"), CRY("input", "inf.json", "inferred", "'gaps=Which DB?|Auth?'")]},
        DI_CRY("--input", "@un.json"), DI_CRY("--input", "@mi.json", "--json"), DI_CRY("--input", "@mi.json"), DI_CRY("--input", "@inf.json"),
        {"sh": ["cp .gjc/sessions/t.jsonl t.jsonl"], "env": {"GJC_SESSION_FILE": "t.jsonl"}}, DI_CRY("--input", "@mi.json"), {"env": {"GJC_SESSION_FILE": ".gjc/sessions/t.jsonl"}},
        {"sh": [CRY("append", "assistant", "'Anything else?'"), CRY("input", "un2.json", "unanchored")]}, DI_CRY("--input", "@un2.json"), {"env": {"GJC_SESSION_FILE": None}},
        {"sh": ["rm -r .gjc/sessions"]}, DI_CRY("--input", "@mi.json"), ["state", "deep-interview", "read", "--json"]]),
    ("딥인터뷰 결정화: 질문 남음", [{"sh": [CRY("transcript", "t1"), CRY("input", "q.json", "ready1", "'gaps=Which DB?'")]},
        DI_CRY("--input", "@q.json"), DI_CRY("--input", "@q.json"), ["state", "deep-interview", "read", "--json"],
        {"sh": [CRY("append", "user", "'Also add a TUI.'"), CRY("input", "r.json", "tui", "start=3", "prior=stored")]}, DI_CRY("--input", "@r.json"),
        {"sh": [CRY("append", "user", "'Use Postgres.'"), CRY("input", "p.json", "pg", "start=4", "prior=stored")]}, DI_CRY("--input", "@p.json", "--json")]),
    ("딥인터뷰 결정화: 멈춘 게시 기록", [{"sh": [CRY("transcript", "t1"), CRY("input", "ok.json", "ready1")]}, DI_CRY("--input", "@ok.json"),
        {"sh": [CRY("journal", "badsteps")]}, DI_CRY("--input", "@ok.json"), {"sh": ["rm -r .gjc/_session-t-sess-1/state/transactions", CRY("journal", "badhash")]}, DI_CRY("--input", "@ok.json"),
        {"sh": ["rm -r .gjc/_session-t-sess-1/state/transactions", CRY("journal", "foreign")]}, DI_CRY("--input", "@ok.json"), DI_CRY("--input", "@ok.json"),
        {"sh": [CRY("journal", "corrupt")]}, DI_CRY("--input", "@ok.json"),
        {"sh": ["rm -r .gjc/_session-t-sess-1/state/transactions .gjc/_session-t-sess-1/specs/deep-interview-index.jsonl"]}, DI_CRY("--input", "@ok.json")]),
    ("심화 면접 단계: 옛 판 상태 이주", [{"raw": {"deep-interview-state.json": {'version': 1, 'active': True, 'current_phase': 'planning', 'spec_path': 'x.md', 'spec_slug': 's', 'state': {'crystal': {'a': 1}, 'execution_approval': 'approved', 'initial_idea': 'i'}}}}, DI("stage", "--for", "merge-state", "--input", "{}", "--json"), DI("check", "--json"), DI("apply", "--json"), DI("read", "--json"),
        {"raw": {"deep-interview-state.json": {"version": 0, "phase": "x", "state": {"crystal": 1}}}}, DI("stage", "--for", "merge-state", "--input", "{}"), DI("apply", "--json"), DI("read", "--json"),
        {"raw": {"deep-interview-state.json": {"version": "2", "current_phase": "interviewing"}}}, DI("stage", "--for", "merge-state", "--input", "{}"), DI("apply", "--json"), DI("read", "--json"),
        {"raw": {"deep-interview-state.json": {"version": 3, "current_phase": "interviewing"}}}, DI("stage", "--for", "merge-state", "--input", "{}"), DI("stage", "--for", "merge-state", "--input", "{}", "--json"), DI("check"), DI("apply")]),
    ("울트라골 품질 게이트: 커밋 없는 저장소", [{"sh": ["git init -q -b main . && echo a > a.txt && ln -s a.txt l.txt"]}, UG("quality-gate", "source-hash", "--json"), UG("quality-gate", "lane-selection", "--json"),
        {"sh": ["git add a.txt"]}, UG("quality-gate", "source-hash")]),
]

ISO = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z")
# 은퇴 폴더 이름의 시각(`:`·`.` → `-`)과 실행 기록의 밀리초 시각.
ISO_DASHED = re.compile(r"\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z")
EPOCH_MS = re.compile(r"(?<![\d.])1[78]\d{11}(?![\d.])")
SHA = re.compile(r"\b[0-9a-f]{64}\b")
SHA32 = re.compile(r"\b[0-9a-f]{32}\b")
UUID = re.compile(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")


def norm(text, cwd):
    # 해시·UUID를 먼저 가린다. 숫자 마스크가 해시 안의 13자리 숫자열을 먼저 먹으면 해시가 가려지지 않는다.
    text = SHA32.sub("<sha32>", SHA.sub("<sha>", UUID.sub("<uuid>", ISO.sub("<ts>", text.replace(cwd, "<cwd>")))))
    return EPOCH_MS.sub("<ms>", ISO_DASHED.sub("<ts>", text))


def tree(cwd):
    """상태 폴더의 파일 내용(정규화). 바로 아래 폴더의 `.gjc`는 `폴더/` 앞붙이로."""
    out = {}
    tree_into(out, os.path.join(cwd, ".gjc"), "", cwd)
    for sub in sorted(os.listdir(cwd)):
        if sub != ".gjc" and os.path.isdir(os.path.join(cwd, sub, ".gjc")):
            tree_into(out, os.path.join(cwd, sub, ".gjc"), sub + "/", cwd)
    return out


def tree_into(out, base, prefix, cwd):
    for root, _, files in os.walk(base):
        for f in sorted(files):
            path = os.path.join(root, f)
            rel = os.path.relpath(path, base)
            if f.endswith(".lock") or "runtime" in rel or "locks" in rel:
                continue
            try:
                body = open(path).read()
            except OSError:
                continue
            if f == "audit.jsonl":
                body = "\n".join(sorted(json.dumps({k: v for k, v in json.loads(l).items() if k not in ("ts", "mutation_id")}, sort_keys=True) for l in body.splitlines()))
            body = norm(body, cwd)
            if f.endswith(".json"):  # 키 순서는 견주지 않는다
                try:
                    body = json.dumps(json.loads(body), indent=1, sort_keys=True, ensure_ascii=False)
                except ValueError:
                    pass
            out[prefix + norm(rel, cwd)] = body


def expand(arg, cwd):
    """`{GLOB:패턴}` → 작업 폴더 기준 첫 일치의 절대 경로(없으면 그대로)."""
    import glob
    m = re.fullmatch(r"\{GLOB:(.+)\}", arg)
    if not m:
        return arg
    hits = sorted(glob.glob(os.path.join(cwd, m.group(1))))
    return hits[0] if hits else arg


def run(binary, cmds):
    cwd = tempfile.mkdtemp(prefix="state-cli-")
    home = tempfile.mkdtemp(prefix="state-cli-home-")
    env = dict(os.environ, GJC_SESSION_ID=SID, HOME=home, GJC_BIN=binary, MKGATE=os.path.join(ROOT, "parity", "ug_mkgate.py"), QAGEN=os.path.join(ROOT, "parity", "ug_qagen.py"))
    results = []
    state = os.path.join(cwd, ".gjc", "_session-" + SID, "state")
    for cmd in cmds:
        at = ""
        if isinstance(cmd, dict) and "cmd" in cmd:  # 하위 폴더에서 돌리는 명령
            at, cmd = cmd.get("at", ""), cmd["cmd"]
        if isinstance(cmd, dict):  # 준비 단계: 파일 만들기·나이 주기·변조
            for rel, days in cmd.get("files", {}).items():
                path = os.path.join(state, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                open(path, "w").write("{}")
                old = time.time() - days * 86400
                os.utime(path, (old, old))
            for rel, body in cmd.get("raw", {}).items():
                path = os.path.join(state, rel)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                open(path, "w").write(body if isinstance(body, str) else json.dumps(body))
            for argv in cmd.get("orig", []):  # 재구현에 없는 원본 명령으로 증거를 만든다
                subprocess.run([ORIG] + argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=60)
            if "append" in cmd:
                with open(os.path.join(state, "..", cmd["append"]), "a") as f:
                    f.write("x\n")
            for k, v in cmd.get("env", {}).items():
                if v is None:
                    env.pop(k, None)
                else:
                    env[k] = v
            for line in cmd.get("sh", []):  # 작업 폴더에서 셸 명령(예: git 저장소 만들기)
                subprocess.run(line, shell=True, cwd=cwd, env=env, capture_output=True, timeout=60)
            for rel, body in cmd.get("cwdfile", {}).items():
                os.makedirs(os.path.dirname(os.path.join(cwd, rel)), exist_ok=True)
                open(os.path.join(cwd, rel), "w").write(body)
            if "bump" in cmd and os.path.exists(os.path.join(state, cmd["bump"])):
                path = os.path.join(state, cmd["bump"])
                doc = json.load(open(path))
                doc["state_revision"] = doc.get("state_revision", 0) + 5
                open(path, "w").write(json.dumps(doc, indent=2))
            if "tamper" in cmd:
                path = os.path.join(state, cmd["tamper"])
                doc = json.load(open(path))
                doc["tamper"] = "x"
                open(path, "w").write(json.dumps(doc, indent=2))
            continue
        argv = [expand(a, cwd) for a in cmd]
        p = subprocess.run([binary] + argv, cwd=os.path.join(cwd, at), env=env, capture_output=True, text=True, timeout=60)
        out = norm(p.stdout, cwd)
        try:  # JSON 출력은 키 순서 없이 견준다
            out = json.dumps(json.loads(out), indent=1, sort_keys=True, ensure_ascii=False)
        except ValueError:
            pass
        results.append({"cmd": (at + ": " if at else "") + " ".join(cmd[:3]) + (" ..." if len(cmd) > 3 else ""), "exit": p.returncode, "stdout": out, "stderr": norm(p.stderr, cwd)})
    files = tree(cwd)
    shutil.rmtree(cwd, ignore_errors=True)
    shutil.rmtree(home, ignore_errors=True)
    return results, files


def main():
    global ORIG
    orig, new = sys.argv[1], sys.argv[2]
    ORIG = orig
    outdir = sys.argv[3] if len(sys.argv) > 3 else os.path.join(ROOT, "parity", "out", "state")
    os.makedirs(outdir, exist_ok=True)
    lines, bad = [], 0
    only = os.environ.get("STATE_CLI_ONLY", "")
    for name, cmds in SCENARIOS:
        if only and only not in name:
            continue
        (ro, fo), (rn, fn) = run(orig, cmds), run(new, cmds)
        if os.environ.get("STATE_CLI_DUMP"):
            for tag, r, f in (("orig", ro, fo), ("new", rn, fn)):
                with open(os.path.join(outdir, f"{SCENARIOS.index((name, cmds))}-{tag}.json"), "w") as fh:
                    json.dump({"results": r, "files": f}, fh, indent=1, ensure_ascii=False)
        diffs = []
        for a, b in zip(ro, rn):
            for key in ("exit", "stdout", "stderr"):
                if a[key] != b[key]:
                    diffs.append(f"  [{a['cmd']}] {key}: 원본 {a[key]!r:.300} / 재구현 {b[key]!r:.300}")
        for rel in sorted(set(fo) | set(fn)):
            if fo.get(rel) != fn.get(rel):
                diffs.append(f"  파일 {rel}: 원본 {'(없음)' if rel not in fo else str(len(fo[rel])) + '자'} / 재구현 {'(없음)' if rel not in fn else str(len(fn[rel])) + '자'}")
                if rel in fo and rel in fn:
                    for x, y in zip(fo[rel].splitlines(), fn[rel].splitlines()):
                        if x != y:
                            diffs.append(f"    원본 {x.strip()[:160]} / 재구현 {y.strip()[:160]}")
                            break
        lines.append(f"{'같음' if not diffs else '다름'}  {name}: 명령 {len(ro)}개, 파일 {len(fo)}개")
        lines += diffs
        bad += bool(diffs)
        with open(os.path.join(outdir, f"{len(lines)}.tmp"), "w"):
            pass
        os.remove(os.path.join(outdir, f"{len(lines)}.tmp"))
    lines.append(f"구획 {len(SCENARIOS)}개 중 {len(SCENARIOS) - bad} 같음")
    text = "\n".join(lines) + "\n"
    open(os.path.join(outdir, "compare.txt"), "w").write(text)
    print(text)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
