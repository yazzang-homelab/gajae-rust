#!/usr/bin/env python3
"""심화 면접 라운드 기록 대조(원본 `appendOrMergeDeepInterviewRound` ↔ gjcn `workflow_state::di_record`).

세션 호스트를 띄워(`host_probe.py`의 질문 대본 장치를 그대로 쓴다) 모델이 다음을 차례로 부르게 한다:
skill(deep-interview) → bash(`gjc deep-interview write`로 면접 단계) → 도구 찾기(ask 켜기) → ask 여러 번.
ask마다 `ask.answer`로 답한 뒤, 작업 폴더의 `.gjc/state` JSON(심화 면접 상태·진행 항목·스냅숏·활동 표지)과
도구 결과 글을 정규화해 원본과 견준다. 라운드의 질문·답 해시는 결정적이라 그대로 견준다.

    python3 -B parity/di_record_probe.py [<원본 실행 파일> <gjcn 실행 파일>]
    (tmux를 쓰므로 `gjcn/tools/slice/tmux-sandbox` 안에서, `HOST_PROBE_RAW=<raw 예제>`를 주어 돌린다.)
"""
import base64, glob, json, os, re, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import host_probe as hp  # noqa: E402

ROOT = hp.ROOT
ORIG = sys.argv[1] if len(sys.argv) > 2 else f"{ROOT}/.orig/gjc-0.20.0"
GJCN = sys.argv[2] if len(sys.argv) > 2 else f"{ROOT}/gjcn/target/debug/gjcn"
OUT = "/tmp/di-record-probe" + ("-" + os.environ["DI_RECORD_PLAN"] if os.environ.get("DI_RECORD_PLAN", "rounds") != "rounds" else "")
# 모델의 bash가 부르는 `gjc`: 돌릴 때마다 견주는 실행 파일을 가리키게 바꾼다.
LINK = f"{OUT}/gjc"
SEED = os.environ.get("DI_RECORD_SEED", "/tmp/hc-seed")

INTERVIEWING = {"active": True, "current_phase": "interviewing", "state": {"interview_id": "iv-1", "rounds": [], "established_facts": [{"id": "f1", "round": 1, "statement": "CLI다"}], "current_ambiguity": 0.04}}
ITEMS = [{"id": "artifact:cli", "category": "artifact", "statement": " CLI를 만든다 "}, {"id": "surface:web", "category": "surface", "statement": "웹 화면"}]


def q(qid, text, labels, meta):
    return {"questions": [{"id": qid, "question": text, "options": [{"label": l} for l in labels], "deepInterview": meta}]}


CONTRACT = q("q0", "이 범위가 맞나요?", ["맞다", "아니다"], {"round": 0, "component": "review-topology", "dimension": "topology", "ambiguity": 1,
                                                       "intent_contract": {"items": ITEMS, "confirmation_options": ["맞다"]}})
ROUND1 = q("q1", "누가 쓰나요?", ["개발자", "운영자"], {"round": 1, "component": "core", "dimension": "goal", "ambiguity": 0.6})
ROUND2 = q("q2", "무엇이 가장 중요한가요?", ["속도", "안정"], {"round": 2, "round_id": "r-2", "component": "core", "dimension": "constraints", "ambiguity": 0.5})
REVIEW = q("q3", "바뀐 범위를 승인하나요?", ["승인", "보류"], {"round": 3, "component": "core", "dimension": "criteria", "ambiguity": 0.4,
                                                       "intent_review": {"observed_items": [ITEMS[0], {"id": "integration:api", "category": "integration", "statement": "API"}],
                                                                         "supporting_substitutions": [{"removed_id": "surface:web", "replacement_ids": ["integration:api"], "rationale": " 웹 대신 API "}],
                                                                         "approval_options": ["승인"]}})
CHAIN = [["skill", {"name": "deep-interview"}],
         ["bash", {"command": f"{LINK} deep-interview write --input '{json.dumps(INTERVIEWING, ensure_ascii=False)}'", "timeout": 60}],
         ["search_tool_bm25", {"query": "ask user a question"}],
         ["ask", CONTRACT], ["ask", ROUND1], ["ask", ROUND1], ["ask", ROUND1], ["ask", ROUND2], ["ask", REVIEW]]


# 실행 승인 계획(DI_RECORD_PLAN=approve): 의도 계약이 잠긴 상태에 최종 명세를 게시하고, 실행 승인 게이트에서 ultragoal 실행을 고른 뒤
# 승인을 소비하고(`deep-interview approve-execution`) ultragoal로 넘긴다. 앞서 다른 답을 골라 거두는 갈래도 지난다.
INTENT = {"version": 1, "items": [{"id": "artifact:report", "category": "artifact", "statement": "write the report"}, {"id": "constraint:no-net", "category": "constraint", "statement": "no network"}],
          "digest": "b16ea04756da91f1bd43978c2faf31612e207445fb57605b0da0014e33922198", "confirmation_round": 0, "confirmation_answer_hash": "a" * 64, "confirmation_evidence": "answer_hash:" + "a" * 64}
SEEDED = {"active": True, "current_phase": "interviewing", "skill": "deep-interview", "version": 2, "state": {"intent_contract": INTENT}}
SEED_CMD = ("python3 -c 'import json,os,sys; d=\".gjc/_session-\"+os.environ[\"GJC_SESSION_ID\"]+\"/state\"; os.makedirs(d,exist_ok=True); "
            "open(d+\"/deep-interview-state.json\",\"w\").write(sys.argv[1])' " + "'" + json.dumps(SEEDED) + "'"
            f" && {LINK} deep-interview --write --spec '# 명세 artifact:report constraint:no-net' --slug s --json")
GATE = {"questions": [{"id": "exec", "question": "다음으로 무엇을 할까요?", "options": [{"label": "Approve execution via ultragoal"}, {"label": "Refine further"}],
                       "workflowGate": {"stage": "deep-interview", "kind": "execution"}}]}
# 스킬을 켠 직후의 첫 bash는 원본에서 상태 기록과 경합해 쓰기가 통과하기도 하므로(가드 계획 실측) 의도 계약은 질문으로 잠근다.
APPROVE_CHAIN = [["skill", {"name": "deep-interview"}],
                 ["bash", {"command": f"{LINK} deep-interview write --input '{json.dumps(INTERVIEWING, ensure_ascii=False)}'", "timeout": 60}],
                 ["search_tool_bm25", {"query": "ask user a question"}],
                 ["ask", CONTRACT],
                 ["bash", {"command": f"{LINK} deep-interview --write --spec '# 명세 artifact:cli surface:web' --slug s --json", "timeout": 60}],
                 ["ask", GATE],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["ask", GATE],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["bash", {"command": f"{LINK} state deep-interview handoff --to ultragoal", "timeout": 60}]]
# 결정화 계획(DI_RECORD_PLAN=crystal): 살아 있는 대화로 결정을 게시하고(`--crystallize`), 실행 승인 게이트에서 거둠 → 승인 →
# 소비 → 재소비 거절 → ultragoal 핸드오프를 지난다. 결정의 두 문장은 첫 사용자 메시지(프롬프트 머리)에 있다.
# 연쇄 지시는 의문사로 시작하는 절이라 결정화가 요구 절로 세지 않는다(`requirementBearingClauses`).
CRY_PROMPT = "Build a CLI tool in Rust. The CLI must support JSON output. What "
CRY_INPUT = f"{OUT}/cry-input.json"
CRYSTAL_CHAIN = [["skill", {"name": "deep-interview"}],
                 ["bash", {"command": f"{LINK} deep-interview write --input '{json.dumps(INTERVIEWING, ensure_ascii=False)}'", "timeout": 60}],
                 ["search_tool_bm25", {"query": "ask user a question"}],
                 ["bash", {"command": f"python3 -B {ROOT}/parity/di_cry_live.py {CRY_INPUT} {hp.HOME} && {LINK} deep-interview --crystallize --input @{CRY_INPUT} --slug s --json", "timeout": 60}],
                 ["ask", GATE],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["ask", GATE],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["bash", {"command": f"{LINK} deep-interview approve-execution --json", "timeout": 60}],
                 ["bash", {"command": f"{LINK} state deep-interview handoff --to ultragoal", "timeout": 60}]]
# ralplan 계획(DI_RECORD_PLAN=ralplan): 단계 산출물 쓰기 → final(승인 대기) → 승인 게이트에서 거둠 → handoff 단계 쓰기·
# ultragoal 스킬 부르기(SKILL.md 9단계) 거절 → 승인 → 같은 두 단계(skill 도구가 핸드오프하며 승인 소비) → 재핸드오프 거절.
RGATE = {"questions": [{"id": "approve", "question": "이 계획으로 실행할까요?", "options": [{"label": "Approve execution via ultragoal"}, {"label": "Refine further"}],
                        "workflowGate": {"stage": "ralplan", "kind": "approval"}}]}
RALPLAN_CHAIN = [["skill", {"name": "ralplan"}],
                 ["bash", {"command": "true", "timeout": 60}],
                 ["bash", {"command": f"{LINK} ralplan --write --stage planner --stage_n 1 --artifact 'plan one' --json", "timeout": 60}],
                 ["bash", {"command": f"{LINK} ralplan --write --stage final --stage_n 1 --artifact '# final' --json", "timeout": 60}],
                 ["search_tool_bm25", {"query": "ask user a question"}],
                 ["ask", RGATE],
                 ["bash", {"command": f"{LINK} state ralplan write --input '{{\"current_phase\":\"handoff\"}}' --json", "timeout": 60}],
                 ["skill", {"name": "ultragoal"}],
                 ["ask", RGATE],
                 ["bash", {"command": f"{LINK} state ralplan write --input '{{\"current_phase\":\"handoff\"}}' --json", "timeout": 60}],
                 ["skill", {"name": "ultragoal"}],
                 ["bash", {"command": f"{LINK} state ralplan handoff --to ultragoal --json", "timeout": 60}]]
# 가드 비교 계획(DI_RECORD_PLAN=guard): 스킬을 켠 직후 bash 쓰기 몇 가지가 막히는지 본다.
# 원본은 skill 도구가 보낸 skill-prompt 조향 메시지의 message_start 처리기에서 활성 상태를 심는데, 에이전트 고리가 이 처리를
# 기다리지 않는다. 모의 서버가 곧바로 답하면 바로 다음 도구 호출이 상태 기록보다 먼저 돌아 가드를 지나간다(실측: 첫 `echo`만
# 통과, 같은 명령을 뒤에 다시 부르면 막힘). 이 경합을 비교하지 않도록 쓰기 없는 호출 하나를 먼저 둔다.
GUARD_CHAIN = [["skill", {"name": "deep-interview"}],
               ["bash", {"command": "true", "timeout": 60}],
               ["bash", {"command": "echo hi > g1.txt", "timeout": 60}],
               ["bash", {"command": "python3 -c 'open(\"g2.txt\",\"w\").write(\"1\")'", "timeout": 60}],
               ["bash", {"command": "python3 -c 'import os; d=\"g\"+os.environ[\"HOME\"][:0]; open(d+\"3.txt\",\"w\").write(\"1\")'", "timeout": 60}],
               ["bash", {"command": "python3 -c 'import os; os.makedirs(\"g4\",exist_ok=True)'", "timeout": 60}],
               ["bash", {"command": "python3 -c 'import sys; open(\"g5.txt\",\"w\").write(sys.argv[1])' '{\"a\": 1}'", "timeout": 60}],
               ["bash", {"command": SEED_CMD, "timeout": 60}],
               ["bash", {"command": "echo hi > g6.txt", "timeout": 60}]]
PLAN = os.environ.get("DI_RECORD_PLAN", "rounds")


def script():
    if PLAN in ("approve", "crystal", "ralplan"):
        return approve_script()
    if PLAN == "guard":
        return "\n".join(["# 연쇄", json.dumps({"type": "control_request", "id": "a1", "operation": "turn.prompt", "input": {"text": "연쇄: " + json.dumps(GUARD_CHAIN, ensure_ascii=False), "clientRef": "a1"}}, ensure_ascii=False), "wait 15000"]) + "\n"
    return rounds_script()


def approve_script():
    def frame(tag, op, **inp):
        return json.dumps({"type": "control_request", "id": tag, "operation": op, "input": inp}, ensure_ascii=False)

    def listing(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "ask.requests.list", "input": {}}), "wait 500"]

    def answer(tag, text, wait=4000):
        return [frame(tag, "ask.answer", id="@req", answer={"kind": "value", "value": text}), f"wait {wait}"]

    crystal = PLAN == "crystal"
    prompt = CRY_PROMPT + "연쇄64: " + base64.b64encode(json.dumps(CRYSTAL_CHAIN, ensure_ascii=False).encode()).decode() if crystal else "연쇄: " + json.dumps(RALPLAN_CHAIN if PLAN == "ralplan" else APPROVE_CHAIN, ensure_ascii=False)
    out = ["# 연쇄", frame("a1", "turn.prompt", text=prompt, clientRef="a1"), "wait 9000"]
    # 계약을 확인하고(결정화 계획은 계약 질문이 없다), 처음은 다듬기를 골라 거둔 뒤 다시 묻고, 두 번째에 ultragoal 실행을 고른다.
    if PLAN == "approve":
        out += listing("l0") + answer("b0", "1. 맞다")
    out += listing("l1") + answer("b1", "Refine further")
    out += listing("l2") + answer("b2", "Approve execution via ultragoal", 12000)
    out += listing("l3")
    return "\n".join(out) + "\n"


def rounds_script():
    def frame(tag, op, **inp):
        return json.dumps({"type": "control_request", "id": tag, "operation": op, "input": inp}, ensure_ascii=False)

    def listing(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "ask.requests.list", "input": {}}), "wait 500"]

    def answer(tag, text, wait=2500):
        return [frame(tag, "ask.answer", id="@req", answer={"kind": "value", "value": text}), f"wait {wait}"]

    out = ["# 연쇄", frame("a1", "turn.prompt", text="연쇄: " + json.dumps(CHAIN, ensure_ascii=False), clientRef="a1"), "wait 9000"]
    # 계약 확인 → 라운드 1(가) → 같은 답(그대로) → 다른 답(바꿈) → 라운드 2는 직접 입력 → 의도 검토 승인.
    out += listing("l1") + answer("b1", "1. 맞다")
    out += listing("l2") + answer("b2", "1. 개발자")
    out += listing("l3") + answer("b3", "1. 개발자")
    out += listing("l4") + answer("b4", "2. 운영자")
    out += listing("l5") + answer("b5", "3. Other (type your own)", 1500) + listing("l5b") + answer("b6", "직접 쓴 답")
    out += listing("l6") + answer("b7", "1. 승인", 4000)
    out += listing("l7")
    return "\n".join(out) + "\n"


ISO = re.compile(r"\d{4}-\d\d-\d\dT\d\d[:-]\d\d[:-]\d\d([.-]\d+)?Z")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


MASKED = {"transcript_sha256", "byte_length", "leaf_id", "approval_tool_call_id", "ordinary_approval_sha256"}
# 결정화 계획의 결정·명세 해시는 세션 id·시각이 든 대화 글을 덮으므로 실행마다 다르다. 가린 메시지 본문은 따로 같은지 비교된다.
if PLAN == "crystal":
    MASKED |= {"digest", "crystal_digest", "crystal_source_digest", "spec_sha256"}


def norm(v, sid, key=None):
    if isinstance(v, dict):
        out = {}
        for k, x in v.items():
            if k == "value" and isinstance(x, str) and re.fullmatch(r"[0-9a-f]{64}", x) and "covered_path" in v:
                out[k] = "<내용 해시>"
            elif k in MASKED:
                out[k] = "<가림>"
            elif k == "mutation_id" and isinstance(x, str) and "ordinary-execution-approval" in x:
                out[k] = re.sub(r"[0-9a-f]{64}$", "<해시>", x)
            elif k in ("pid", "elapsed_ms"):
                out[k] = "<pid>"
            else:
                out[k] = norm(x, sid, k)
        return out
    if isinstance(v, list):
        return [norm(x, sid) for x in v]
    if isinstance(v, str):
        v = v.replace(hp.WORK, "<work>").replace(hp.HOME, "<home>")
        if sid:
            v = v.replace(sid, "<sid>")
        # 출력에 실린 상태 내용 해시는 시각이 든 상태에서 나오므로 가린다.
        v = re.sub(r'"value":"[0-9a-f]{64}"', '"value":"<내용 해시>"', v)
        if PLAN == "crystal":
            v = re.sub(r"\b[0-9a-f]{64}\b", "<해시>", v)
        return UUID.sub("<uuid>", ISO.sub("<시각>", v))
    return v


def collect(tag):
    files = sorted(glob.glob(f"{hp.WORK}/.gjc/**/*.json", recursive=True) + glob.glob(f"{hp.WORK}/.gjc/**/.*.json", recursive=True))
    # 끝점 파일은 프로그램이 끝나면 지워지므로, 상태 폴더가 있는 세션 폴더 이름으로도 찾는다.
    sids = [os.path.basename(p)[:-5] for p in glob.glob(f"{hp.WORK}/.gjc/state/sdk/*.json")] + \
        [os.path.basename(os.path.dirname(p))[len("_session-"):] for p in glob.glob(f"{hp.WORK}/.gjc/_session-*/state")]
    sid = next((m.group(1) for p in files for m in [re.search(r"/sessions/([^/]+)/", p)] if m), sids[0] if sids else None)
    state = {}
    for p in files:
        rel = p[len(hp.WORK) + 1:]
        if "/sdk/" in rel or rel.endswith("-draft.json"):
            continue
        try:
            state[norm(rel, sid)] = norm(json.load(open(p)), sid)
        except (OSError, ValueError) as e:
            state[norm(rel, sid)] = f"<읽기 실패 {e}>"
    results = []
    for f in sorted(glob.glob(f"{hp.HOME}/agent/sessions/**/*.jsonl", recursive=True)):
        for line in open(f):
            e = json.loads(line)
            m = e.get("message") or {}
            if e.get("type") == "message" and m.get("role") == "toolResult":
                text = "".join(c.get("text", "") for c in m.get("content") or [] if c.get("type") == "text")
                results.append({"tool": m.get("toolName"), "isError": m.get("isError", False), "text": norm(text[:400], sid)})
    audit = []
    for f in sorted(glob.glob(f"{hp.WORK}/.gjc/**/audit.jsonl", recursive=True)):
        for line in open(f):
            row = json.loads(line)
            if row.get("verb") == "approve-execution" or any("execution-approval" in p or "approval-audit" in p for p in row.get("paths") or []):
                audit.append(norm(row, sid))
    data = {"state": state, "results": results, "audit": audit}
    json.dump(data, open(f"{OUT}/{tag}.json", "w"), ensure_ascii=False, indent=1, sort_keys=True)
    return data


def run(binary, tag, command):
    if os.path.lexists(LINK):
        os.remove(LINK)
    os.symlink(binary, LINK)
    hp.ASK_SCRIPT = script()
    hp.launch(f"{OUT}/{tag}-host.txt", SEED, command, "ask")
    return collect(tag)


def main():
    os.makedirs(OUT, exist_ok=True)
    a = run(ORIG, "orig", [ORIG, "--model", "mock/m"])
    # 원본은 TUI(호스트를 함께 띄운다)로 돈다. gjcn은 기본도 TUI이고, DI_RECORD_HEADLESS=1이면 헤드리스 호스트(`--mode host`)로 돈다.
    headless = ["--mode", "host"] if os.environ.get("DI_RECORD_HEADLESS") == "1" else []
    b = run(GJCN, "gjcn", [GJCN, *headless, "--model", "mock/m"])
    diffs = list(hp.deep_diff(a, b))
    for where, x, y in diffs:
        print(f"다름 {where}\n   원본 {x[:300]}\n   gjcn {y[:300]}")
    print(f"상태 파일 원본 {len(a['state'])}개·gjcn {len(b['state'])}개, 도구 결과 {len(a['results'])}·{len(b['results'])}, 승인 감사 {len(a['audit'])}·{len(b['audit'])}, 차이 {len(diffs)}")


if __name__ == "__main__":
    main()
