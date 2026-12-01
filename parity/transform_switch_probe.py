"""모델 교체·중단된 턴의 요청 메시지 변환(transformMessages) 대조(원본 gjc 0.20.0 ↔ gjcn).

1) 원본으로 한 턴짜리 세션을 만든다(공급자·응답 모양은 장면마다 다름: Anthropic 사고+글, Responses 추론+글, 도구 호출).
2) 그 세션 JSONL(필요하면 마지막 assistant를 중단·오류로 고침)을 두 바이너리에 같은 자리로 넣고
   `-c -p --model <다른 모델>`로 이어 보낸 첫 요청의 메시지 배열(messages/input)을 견준다.
실행: `python3 -B parity/transform_switch_probe.py [--only 이름,…] [-v]`(gjcn-work.slice 안에서).
"""
import glob, json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19291
BASE = "/tmp/tfsp"
STATE = {"reply": None, "bodies": []}


def sse(*events):
    out = b""
    for name, data in events:
        if name:
            out += f"event: {name}\n".encode()
        out += b"data: " + json.dumps(data).encode() + b"\n\n"
    return out


def anth_reply(blocks, stop="end_turn"):
    evs = [("message_start", {"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 10, "output_tokens": 1}}})]
    for i, b in enumerate(blocks):
        if b[0] == "thinking":
            evs += [("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
                    ("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "thinking_delta", "thinking": b[1]}}),
                    ("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "signature_delta", "signature": "SIG" + str(i)}})]
        elif b[0] == "tool":
            evs += [("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": "toolu_" + str(i), "name": b[1], "input": {}}}),
                    ("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(b[2])}})]
        else:
            evs += [("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}),
                    ("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": b[1]}})]
        evs.append(("content_block_stop", {"type": "content_block_stop", "index": i}))
    evs += [("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 20}}), ("message_stop", {"type": "message_stop"})]
    return sse(*evs)


def resp_reply(summary, text):
    rs = {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": summary}], "encrypted_content": "ENC"}
    msg = {"type": "message", "id": "msg_1", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": text, "annotations": []}]}
    seq = iter(range(1, 100))
    ev = lambda t, **kw: (t, {"type": t, "sequence_number": next(seq), **kw})
    return sse(ev("response.created", response={"id": "r", "object": "response", "status": "in_progress", "output": []}),
               ev("response.output_item.added", output_index=0, item={"type": "reasoning", "id": "rs_1", "summary": []}),
               ev("response.output_item.done", output_index=0, item=rs),
               ev("response.output_item.added", output_index=1, item={**msg, "status": "in_progress", "content": []}),
               ev("response.output_text.delta", item_id="msg_1", output_index=1, content_index=0, delta=text),
               ev("response.output_item.done", output_index=1, item=msg),
               ev("response.completed", response={"id": "r", "object": "response", "status": "completed", "output": [rs, msg], "usage": {"input_tokens": 10, "output_tokens": 20, "total_tokens": 30}}))


def comp_reply(text):
    ch = lambda d, fin=None: {"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": d, "finish_reason": fin}]}
    return sse((None, ch({"role": "assistant", "content": text})), (None, ch({}, "stop"))) + b"data: [DONE]\n\n"


SEEDS = {
    "anth-think": ("anth/a", anth_reply([("thinking", "깊이 생각"), ("text", "첫 답")])),
    "resp-reason": ("resp/r", resp_reply("요약된 추론", "첫 답")),
    "comp-text": ("comp/c", comp_reply("첫 답")),
}

# (씨앗, 이어 보낼 모델, 세션 고치기)
CASES = {
    "anth→resp": ("anth-think", "resp/r", None),
    "anth→comp": ("anth-think", "comp/c", None),
    "anth→anth2": ("anth-think", "anth/b", None),
    "anth→anth-same": ("anth-think", "anth/a", None),
    "resp→anth": ("resp-reason", "anth/a", None),
    "resp→comp": ("resp-reason", "comp/c", None),
    "resp→resp2": ("resp-reason", "resp/r2", None),
    "comp→anth": ("comp-text", "anth/a", None),
    "anth-aborted→same": ("anth-think", "anth/a", "aborted"),
    "anth-error→same": ("anth-think", "anth/a", "error"),
    "anth-aborted→resp": ("anth-think", "resp/r", "aborted"),
    "anth-orphan-tool→same": ("anth-think", "anth/a", "orphan-tool"),
    "anth-orphan-tool→resp": ("anth-think", "resp/r", "orphan-tool"),
    "resp-error→resp": ("resp-reason", "resp/r", "error"),
}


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
        try:
            STATE["bodies"].append(json.loads(body))
        except ValueError:
            STATE["bodies"].append(None)
        data = STATE["reply"]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = f"""providers:
  anth:
    baseUrl: http://127.0.0.1:{PORT}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - {{id: a, name: a, reasoning: true, input: [text], contextWindow: 200000, maxTokens: 32000}}
    - {{id: b, name: b, reasoning: true, input: [text], contextWindow: 200000, maxTokens: 32000}}
  resp:
    baseUrl: http://127.0.0.1:{PORT}/v1
    apiKey: sk-mock
    api: openai-responses
    auth: apiKey
    models:
    - {{id: r, name: r, reasoning: true, input: [text], contextWindow: 200000, maxTokens: 32000}}
    - {{id: r2, name: r2, reasoning: true, input: [text], contextWindow: 200000, maxTokens: 32000}}
  comp:
    baseUrl: http://127.0.0.1:{PORT}/v1
    apiKey: sk-mock
    api: openai-completions
    auth: apiKey
    models:
    - {{id: c, name: c, reasoning: false, input: [text], contextWindow: 200000, maxTokens: 32000}}
"""


def fresh():
    shutil.rmtree(BASE, ignore_errors=True)
    agent, work = f"{BASE}/home/agent", f"{BASE}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS)
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    env = {"PATH": os.environ["PATH"], "HOME": f"{BASE}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    return agent, work, env


def session_files(agent):
    return sorted(glob.glob(f"{agent}/sessions/**/*.jsonl", recursive=True))


def make_seed(name):
    model, reply = SEEDS[name]
    agent, work, env = fresh()
    STATE.update(reply=reply, bodies=[])
    p = subprocess.run([ORIG, "-p", "--model", model, "--thinking", "high", "첫 질문"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    files = session_files(agent)
    assert files, f"씨앗 세션 없음: {p.stderr.decode()[-500:]}"
    rel = os.path.relpath(files[-1], agent)
    return rel, open(files[-1], encoding="utf-8").read(), agent, work, env


def patch(text, how):
    if not how:
        return text
    lines = text.splitlines()
    for i in range(len(lines) - 1, -1, -1):
        e = json.loads(lines[i])
        m = e.get("message") or {}
        if e.get("type") == "message" and m.get("role") == "assistant":
            if how in ("aborted", "error"):
                m["stopReason"] = how
                m["errorMessage"] = "Request was aborted" if how == "aborted" else "boom"
            elif how == "orphan-tool":
                m["content"].append({"type": "toolCall", "id": "toolu_orphan", "name": "read", "arguments": {"path": "x.txt"}})
                m["stopReason"] = "toolUse"
            lines[i] = json.dumps(e, ensure_ascii=False)
            break
    return "\n".join(lines) + "\n"


def run(binary, seed, how, target):
    # 원본 `-c`는 세션 JSONL 말고도 씨앗 실행이 남긴 상태(관리 세션 범위)가 있어야 이어진다. 그래서 매번 같은 자리에서
    # 원본으로 씨앗을 새로 만들고, 그 JSONL만 고친 뒤 대상 바이너리로 잇는다.
    rel, text, agent, work, env = make_seed(seed)
    open(f"{agent}/{rel}", "w", encoding="utf-8").write(patch(text, how))
    prov = target.split("/")[0]
    STATE.update(reply={"anth": anth_reply([("text", "둘째 답")]), "resp": resp_reply("둘", "둘째 답"), "comp": comp_reply("둘째 답")}[prov], bodies=[])
    p = subprocess.run([binary, "-c", "-p", "--model", target, "--thinking", "high", "다음 질문"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    body = STATE["bodies"][0] if STATE["bodies"] else None
    msgs = None
    if body:
        msgs = body.get("messages") if "messages" in body else body.get("input")
    text = json.dumps(msgs, ensure_ascii=False)
    # 시각·임시 id 같은 실행마다 다른 값은 지운다.
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z", "<시각>", text)
    text = re.sub(r"the local time is \d\d:\d\d", "the local time is <시각>", text)
    return {"exit": p.returncode, "requests": len(STATE["bodies"]), "messages": json.loads(text) if msgs is not None else None,
            "stderr": p.stderr.decode(errors="replace")[-300:] if p.returncode else ""}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    for case, (seed, target, how) in CASES.items():
        if only and case not in only:
            continue
        a, b = run(ORIG, seed, how, target), run(RUST, seed, how, target)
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
