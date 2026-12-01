"""추론 요약 이벤트 대조(원본 gjc 0.20.0 ↔ gjcn, print json 모드).

원본은 Anthropic `display: "summarized"` 사고와 OpenAI Responses 추론 요약을 `reasoning_summary_start/delta/end`
스트림 이벤트로 내고(`anthropic.ts` 2711·2781·2850, `openai-responses-shared.ts` 708~), 사고 블록에 `provenance`·`summaryText`를 단다.
`message_update`의 assistantMessageEvent 순서(종류·contentIndex·delta·content)와 마지막 assistant 메시지 내용을 견준다.
실행: `python3 -B parity/reasoning_summary_probe.py [--only 이름,…]`(gjcn-work.slice 안에서).
"""
import json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19281
STATE = {"case": None, "requests": 0, "bodies": []}


def sse(*events):
    out = b""
    for name, data in events:
        if name:
            out += f"event: {name}\n".encode()
        out += b"data: " + json.dumps(data).encode() + b"\n\n"
    return out


def anth(blocks):
    """blocks: [(kind, [delta…])] — kind는 thinking·text·redacted."""
    evs = [("message_start", {"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 10, "output_tokens": 1}}})]
    for i, (kind, deltas) in enumerate(blocks):
        if kind == "thinking":
            evs.append(("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}))
            for d in deltas:
                evs.append(("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "thinking_delta", "thinking": d}}))
            evs.append(("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "signature_delta", "signature": "sig" + str(i)}}))
        elif kind == "redacted":
            evs.append(("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "redacted_thinking", "data": "xyz"}}))
        else:
            evs.append(("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}))
            for d in deltas:
                evs.append(("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": d}}))
        evs.append(("content_block_stop", {"type": "content_block_stop", "index": i}))
    evs.append(("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 20}}))
    evs.append(("message_stop", {"type": "message_stop"}))
    return sse(*evs)


def resp(reasoning_events, summary, text="ok"):
    """reasoning_events: Responses 추론 항목 사이에 낼 이벤트 목록(item_id rs_1, output_index 0)."""
    seq = [0]

    def ev(t, **kw):
        seq[0] += 1
        return (t, {"type": t, "sequence_number": seq[0], **kw})

    rs_item = {"type": "reasoning", "id": "rs_1", "summary": summary, "encrypted_content": "enc"}
    msg = {"type": "message", "id": "msg_1", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": text, "annotations": []}]}
    evs = [ev("response.created", response={"id": "r", "object": "response", "status": "in_progress", "output": []}),
           ev("response.output_item.added", output_index=0, item={"type": "reasoning", "id": "rs_1", "summary": []})]
    for t, kw in reasoning_events:
        evs.append(ev(t, item_id="rs_1", output_index=0, **kw))
    evs += [ev("response.output_item.done", output_index=0, item=rs_item),
            ev("response.output_item.added", output_index=1, item={**msg, "status": "in_progress", "content": []}),
            ev("response.content_part.added", item_id="msg_1", output_index=1, content_index=0, part={"type": "output_text", "text": "", "annotations": []}),
            ev("response.output_text.delta", item_id="msg_1", output_index=1, content_index=0, delta=text),
            ev("response.output_item.done", output_index=1, item=msg),
            ev("response.completed", response={"id": "r", "object": "response", "status": "completed", "output": [rs_item, msg], "usage": {"input_tokens": 10, "output_tokens": 20, "total_tokens": 30}})]
    return sse(*evs)


PART = {"type": "summary_text", "text": ""}
CASES = {
    "anth-summarized": ("anth", "high", anth([("thinking", ["계획", " 세움"]), ("text", ["답"])])),
    "anth-two-thinking": ("anth", "high", anth([("thinking", ["하나"]), ("text", ["중간"]), ("thinking", ["둘", "셋"]), ("text", ["끝"])])),
    "anth-empty-thinking": ("anth", "high", anth([("thinking", []), ("text", ["답"])])),
    "anth-redacted": ("anth", "high", anth([("redacted", []), ("thinking", ["가"]), ("text", ["답"])])),
    "anth-off": ("anth", "off", anth([("thinking", ["사고 꺼짐"]), ("text", ["답"])])),
    "resp-summary": ("resp", "high", resp([
        ("response.reasoning_summary_part.added", {"summary_index": 0, "part": PART}),
        ("response.reasoning_summary_text.delta", {"summary_index": 0, "delta": "요약"}),
        ("response.reasoning_summary_text.delta", {"summary_index": 0, "delta": " 하나"}),
        ("response.reasoning_summary_part.done", {"summary_index": 0, "part": {"type": "summary_text", "text": "요약 하나"}}),
        ("response.reasoning_summary_part.added", {"summary_index": 1, "part": PART}),
        ("response.reasoning_summary_text.delta", {"summary_index": 1, "delta": "둘"}),
        ("response.reasoning_summary_part.done", {"summary_index": 1, "part": {"type": "summary_text", "text": "둘"}}),
    ], [{"type": "summary_text", "text": "요약 하나"}, {"type": "summary_text", "text": "둘"}])),
    "resp-raw": ("resp", "high", resp([
        ("response.reasoning_text.delta", {"content_index": 0, "delta": "원문"}),
    ], [])),
    "resp-done-only": ("resp", "high", resp([], [{"type": "summary_text", "text": "끝에만"}])),
    "resp-mixed": ("resp", "high", resp([
        ("response.reasoning_text.delta", {"content_index": 0, "delta": "원문"}),
        ("response.reasoning_summary_part.added", {"summary_index": 0, "part": PART}),
        ("response.reasoning_summary_text.delta", {"summary_index": 0, "delta": "요약"}),
        ("response.reasoning_summary_part.done", {"summary_index": 0, "part": {"type": "summary_text", "text": "요약"}}),
    ], [{"type": "summary_text", "text": "요약"}])),
}

APIS = {"anth": ("anth", "anthropic-messages"), "resp": ("mock", "openai-responses")}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"object":"list","data":[]}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        STATE["requests"] += 1
        try:
            STATE["bodies"].append(json.loads(body))
        except ValueError:
            STATE["bodies"].append(None)
        data = CASES[STATE["case"]][2]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  {prov}:
    baseUrl: http://127.0.0.1:{port}{path}
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: m
      name: m
      reasoning: true
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
"""


def run(binary, label, case):
    kind, level, _ = CASES[case]
    prov, api = APIS[kind]
    base = f"/tmp/rsump-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    path = "" if api == "anthropic-messages" else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, api=api, path=path))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, requests=0, bodies=[])
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", f"{prov}/m", "--thinking", level, "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    events, final = [], None
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "message_update":
            a = ev.get("assistantMessageEvent") or {}
            events.append([a.get("type"), a.get("contentIndex"), a.get("delta"), a.get("content")])
        if ev.get("type") == "message_end" and ev.get("message", {}).get("role") == "assistant":
            m = ev["message"]
            final = {"content": m.get("content"), "stopReason": m.get("stopReason")}
    thinking = None
    if STATE["bodies"] and STATE["bodies"][0]:
        b = STATE["bodies"][0]
        thinking = b.get("thinking") or b.get("reasoning")
    return {"exit": p.returncode, "events": events, "final": final, "requests": STATE["requests"], "thinking": thinking}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    for case in CASES:
        if only and case not in only:
            continue
        a, b = run(ORIG, "orig", case), run(RUST, "rust", case)
        same = a == b
        total += 1
        ok += same
        print(f"{case}: {'같음' if same else '다름'}", flush=True)
        if not same or "-v" in sys.argv:
            print("   orig", json.dumps(a, ensure_ascii=False))
            print("   rust", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
