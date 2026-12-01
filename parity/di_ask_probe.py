"""심화 면접 ask 단계 대조(원본 gjc 0.20.0 ↔ gjcn, print json 모드, 모의 Anthropic).

모의 서버가 장면마다 정한 응답(글 또는 도구 호출)을 차례로 돌려주고, 요청마다 `ask` 도구 선언(input_schema)을 남긴다.
세션 파일의 도구 결과(content·isError)와 함께 원본과 재구현을 견준다.
실행: `python3 -B parity/di_ask_probe.py [--only a,b] [-v]`(gjcn-work.slice 안에서).
"""
import glob, hashlib, json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = f"{ROOT}/gjcn/target/debug/gjcn"
PORT = 19411
STATE = {"case": None, "n": 0, "reqs": []}

DI = {"name": "deep-interview"}
INTERVIEWING = {"active": True, "current_phase": "interviewing", "state": {"rounds": []}}
CASES = {
    # 스킬을 부른 뒤 다음 요청의 ask 선언이 바뀌는가.
    "activate": [("tool", "skill", DI), ("text", "끝")],
    # 면접 단계로 상태를 쓰면 다음 요청부터 위상(topology) 단계 ask 선언이 나간다.
    "stage-topology": [("tool", "skill", DI), ("tool", "bash", {"command": "gjc deep-interview write --input " + json.dumps(json.dumps(INTERVIEWING))}), ("text", "끝")],
}

# 원시 인자 계약(원본 `recoverRoundZeroIntentContract`) 장면들.
WRITE = ("tool", "bash", {"command": "gjc deep-interview write --input " + json.dumps(json.dumps(INTERVIEWING))})
CONTRACT = {"items": [{"id": "artifact:cli", "category": "artifact", "statement": "CLI를 만든다"}], "confirmation_options": ["맞다"]}
REVIEW = {"observed_items": CONTRACT["items"], "supporting_substitutions": [], "approval_options": ["승인"]}
TOPO = {"round": 0, "component": "review-topology", "dimension": "topology"}


def ask(*questions):
    return ("tool", "ask", {"questions": list(questions)})


def q(text, labels=("예", "아니오"), **extra):
    return {"id": "q1", "question": text, "options": [{"label": l} for l in labels], **extra}


CASES.update({
    "plain-ask": [ask(q("무엇을 만드나요?")), ("text", "끝")],
    "blank-question": [ask(q("   ")), ("text", "끝")],
    "legacy-placeholder": [ask(q("Round 2 | Targeting: x | Ambiguity: 30%\n n/a ")), ("text", "끝")],
    "stage-multi": [("tool", "skill", DI), WRITE, ask(q("하나"), {**q("둘"), "id": "q2"}), ("text", "끝")],
    "stage-no-meta": [("tool", "skill", DI), WRITE, ask(q("무엇을 만드나요?")), ("text", "끝")],
    "stage-placeholder": [("tool", "skill", DI), WRITE, ask(q("TODO", deepInterview={**TOPO, "ambiguity": 1, "intent_contract": CONTRACT})), ("text", "끝")],
    "stage-partial-r0": [("tool", "skill", DI), WRITE, ask(q("범위가 맞나요?", deepInterview=TOPO)), ("text", "끝")],
    "stage-pair-bad-label": [("tool", "skill", DI), WRITE, ask(q("범위가 맞나요?", ("맞다",), deepInterview={**TOPO, "ambiguity": 1, "intent_contract": CONTRACT, "intent_review": REVIEW})), ("text", "끝")],
    "stage-empty-authority": [("tool", "skill", DI), WRITE, ask(q("범위가 맞나요?", ("맞다", "승인"), deepInterview={**TOPO, "ambiguity": 1, "intent_contract": {**CONTRACT, "items": []}, "intent_review": REVIEW})), ("text", "끝")],
    "review-round-zero": [ask(q("검토", deepInterview={"round": 0, "component": "c", "dimension": "d", "ambiguity": 0.5, "intent_review": REVIEW})), ("text", "끝")],
    "wrong-gate": [ask(q("검토", workflowGate={"stage": "ralplan", "kind": "question"}, deepInterview={"round": 1, "component": "c", "dimension": "d", "ambiguity": 0.5, "intent_review": REVIEW})), ("text", "끝")],
})


def ev(name, data):
    return f"event: {name}\ndata: {json.dumps(data, ensure_ascii=False)}\n\n"


def reply(i, step):
    out = [ev("message_start", {"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "content": [], "stop_reason": None, "usage": {"input_tokens": 1, "output_tokens": 1}}})]
    if step is None or step[0] == "text":
        text = step[1] if step else "끝"
        out += [ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
                ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}})]
    else:
        _, name, args = step
        out += [ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{i}", "name": name, "input": {}}}),
                ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(args, ensure_ascii=False)}}),
                ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}})]
    out.append(ev("message_stop", {"type": "message_stop"}))
    return "".join(out).encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        steps = CASES[STATE["case"]]
        i = STATE["n"]
        STATE["n"] += 1
        ask = next((t for t in body.get("tools") or [] if t.get("name") == "ask"), None)
        STATE["reqs"].append(ask)
        data = reply(i, steps[i] if i < len(steps) else None)
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  anth:
    baseUrl: http://127.0.0.1:{port}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - id: claude-sonnet-4-5
      name: claude-sonnet-4-5
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, case, tag):
    base = f"/tmp/di-ask-probe/{tag}-{case}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work); os.makedirs(f"{base}/bin")
    # 모델의 bash가 부르는 `gjc`는 견주는 실행 파일이다.
    os.symlink(binary, f"{base}/bin/gjc")
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, n=0, reqs=[])
    env = {"PATH": f"{base}/bin:" + os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    # 인쇄 모드의 ask는 답할 화면이 없어 원본도 끝없이 기다린다: 시간 초과를 결과로 남긴다.
    try:
        rc = subprocess.run([binary, "-p", "--mode", "json", "--model", "anth/claude-sonnet-4-5", "--tools", "ask,skill,bash", "hi"],
                            cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=40).returncode
    except subprocess.TimeoutExpired:
        rc = "timeout"
    results = []
    for f in glob.glob(f"{agent}/sessions/*/*.jsonl"):
        for line in open(f):
            e = json.loads(line)
            m = e.get("message") or {}
            if e.get("type") == "message" and m.get("role") == "toolResult":
                text = "".join(c.get("text", "") for c in m.get("content") or [] if c.get("type") == "text")
                text = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", text.replace(base, "<base>"))
                results.append({"tool": m.get("toolName"), "text": text[:600], "isError": m.get("isError", False)})
    schemas = [json.dumps(s, sort_keys=True, ensure_ascii=False) if s else None for s in STATE["reqs"]]
    os.makedirs(f"/tmp/di-ask-probe/schemas", exist_ok=True)
    for k, s in enumerate(schemas):
        if s:
            open(f"/tmp/di-ask-probe/schemas/{tag}-{case}-{k}.json", "w").write(s)
    return {"rc": rc, "requests": len(schemas),
            "schemas": [hashlib.sha256(s.encode()).hexdigest()[:12] if s else None for s in schemas], "results": results}


def main():
    args = sys.argv[1:]
    verbose = "-v" in args
    only = None
    if "--only" in args:
        only = set(args[args.index("--only") + 1].split(","))
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    same = 0
    names = [c for c in CASES if not only or c in only]
    for case in names:
        a, b = run(ORIG, case, "orig"), run(GJCN, case, "gjcn")
        ok = a == b
        same += ok
        print(f"{case}: {'같음' if ok else '다름'}")
        if not ok or verbose:
            print("   원본", json.dumps(a, ensure_ascii=False))
            print("   gjcn", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {same}/{len(names)}")


if __name__ == "__main__":
    main()
