"""사용량·비용 계산 대조(원본 gjc 0.20.0 ↔ gjcn, print json 모드).

모의 공급자가 API마다 고유한 사용량 형식(캐시 읽기·쓰기·추론 토큰 포함)을 내고, 모델 비용(백만 토큰당 달러)을 0이 아니게 둔다.
assistant `message_end`의 `usage`(토큰 수·cost 항목)를 견준다.
실행: `python3 -B parity/cost_probe.py [--only 이름,…]`(gjcn-work.slice 안에서).
"""
import json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19271
STATE = {"case": None, "requests": 0}


def sse(*events):
    out = b""
    for name, data in events:
        if name:
            out += f"event: {name}\n".encode()
        out += b"data: " + json.dumps(data).encode() + b"\n\n"
    return out


def comp(usage):
    ch = lambda d, fin=None, u=None: {"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": d, "finish_reason": fin}], **({"usage": u} if u else {})}
    return sse((None, ch({"role": "assistant", "content": "ok"})), (None, ch({}, "stop"))) + sse((None, {"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [], "usage": usage})) + b"data: [DONE]\n\n"


def resp(usage):
    item = {"type": "message", "id": "msg_1", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "ok", "annotations": []}]}
    return sse(
        ("response.created", {"type": "response.created", "sequence_number": 0, "response": {"id": "r", "object": "response", "status": "in_progress", "output": []}}),
        ("response.output_item.added", {"type": "response.output_item.added", "sequence_number": 1, "output_index": 0, "item": {**item, "status": "in_progress", "content": []}}),
        ("response.content_part.added", {"type": "response.content_part.added", "sequence_number": 2, "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
        ("response.output_text.delta", {"type": "response.output_text.delta", "sequence_number": 3, "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "ok"}),
        ("response.output_item.done", {"type": "response.output_item.done", "sequence_number": 4, "output_index": 0, "item": item}),
        ("response.completed", {"type": "response.completed", "sequence_number": 5, "response": {"id": "r", "object": "response", "status": "completed", "output": [item], "usage": usage}}),
    )


def anth(start_usage, delta_usage):
    return sse(
        ("message_start", {"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": start_usage}}),
        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": delta_usage}),
        ("message_stop", {"type": "message_stop"}),
    )


def goog(meta):
    return sse((None, {"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP", "index": 0}], "usageMetadata": meta, "modelVersion": "m"}))


CASES = {
    "comp-basic": ("comp", comp({"prompt_tokens": 1000, "completion_tokens": 200, "total_tokens": 1200})),
    "comp-cached": ("comp", comp({"prompt_tokens": 1000, "completion_tokens": 200, "total_tokens": 1200, "prompt_tokens_details": {"cached_tokens": 300}, "completion_tokens_details": {"reasoning_tokens": 50}})),
    "comp-cachewrite": ("comp", comp({"prompt_tokens": 1000, "completion_tokens": 200, "total_tokens": 1200, "prompt_tokens_details": {"cached_tokens": 300, "cache_write_tokens": 100}})),
    "resp-basic": ("resp", resp({"input_tokens": 1000, "output_tokens": 200, "total_tokens": 1200})),
    "resp-cached": ("resp", resp({"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 300}, "output_tokens": 200, "output_tokens_details": {"reasoning_tokens": 50}, "total_tokens": 1200})),
    "anth-basic": ("anth", anth({"input_tokens": 1000, "output_tokens": 1}, {"output_tokens": 200})),
    "anth-cache": ("anth", anth({"input_tokens": 1000, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 300, "output_tokens": 1}, {"output_tokens": 200})),
    "anth-cache-ttl": ("anth", anth({"input_tokens": 1000, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 300, "cache_creation": {"ephemeral_5m_input_tokens": 40, "ephemeral_1h_input_tokens": 60}, "output_tokens": 1}, {"output_tokens": 200})),
    "anth-delta-input": ("anth", anth({"input_tokens": 1000, "output_tokens": 1}, {"input_tokens": 1200, "cache_read_input_tokens": 50, "output_tokens": 200})),
    "anth-server-tools": ("anth", anth({"input_tokens": 1000, "output_tokens": 1, "server_tool_use": {"web_search_requests": 2, "web_fetch_requests": 0}}, {"output_tokens": 200, "server_tool_use": {"web_search_requests": 3}})),
    "anth-ttl-delta-keep": ("anth", anth({"input_tokens": 1000, "cache_creation_input_tokens": 100, "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 0}, "output_tokens": 1}, {"output_tokens": 200, "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0}})),
    # 모델 정체로 정하는 가격 구간(원본 model-pricing.ts).
    "haiku55-short-1h": ("anth", anth({"input_tokens": 50000, "cache_creation_input_tokens": 1000, "cache_creation": {"ephemeral_5m_input_tokens": 400, "ephemeral_1h_input_tokens": 600}, "output_tokens": 1}, {"output_tokens": 200}), ("anthropic", "claude-haiku-5-5")),
    "haiku55-long-1h": ("anth", anth({"input_tokens": 150000, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": 500, "cache_creation": {"ephemeral_1h_input_tokens": 5000}, "output_tokens": 1}, {"output_tokens": 200}), ("anthropic", "claude-haiku-5-5")),
    "haiku55-other-provider": ("anth", anth({"input_tokens": 150000, "output_tokens": 1}, {"output_tokens": 200}), ("anth", "claude-haiku-5-5")),
    "sonnet55-cacheread": ("anth", anth({"input_tokens": 1000, "cache_read_input_tokens": 3000, "output_tokens": 1}, {"output_tokens": 200}), ("anthropic", "claude-sonnet-5-5")),
    "gpt6sol-short": ("resp", resp({"input_tokens": 272000, "output_tokens": 200, "total_tokens": 272200}), ("openai", "gpt-6-sol")),
    "gpt6sol-long": ("resp", resp({"input_tokens": 272001, "input_tokens_details": {"cached_tokens": 1000}, "output_tokens": 200, "total_tokens": 272201}), ("openai", "gpt-6-sol")),
    "gpt6sol-mock": ("resp", resp({"input_tokens": 300000, "output_tokens": 200, "total_tokens": 300200}), ("mock", "gpt-6-sol")),
    "goog-basic": ("goog", goog({"promptTokenCount": 1000, "candidatesTokenCount": 200, "totalTokenCount": 1200})),
    "goog-cached": ("goog", goog({"promptTokenCount": 1000, "cachedContentTokenCount": 300, "candidatesTokenCount": 200, "thoughtsTokenCount": 50, "totalTokenCount": 1250})),
}

APIS = {
    "comp": ("mock", "openai-completions"),
    "resp": ("mock", "openai-responses"),
    "anth": ("anth", "anthropic-messages"),
    "goog": ("goog", "google-generative-ai"),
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
        self.rfile.read(int(self.headers.get("content-length", "0")))
        STATE["requests"] += 1
        data = CASES[STATE["case"]][1]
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
    - id: {mid}
      name: {mid}
      reasoning: false
      input: [text]
      cost: {{input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, label, case):
    prov, api = APIS[CASES[case][0]]
    mid = "m"
    if len(CASES[case]) > 2:
        prov, mid = CASES[case][2]
    base = f"/tmp/costp-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    path = "" if api in ("anthropic-messages", "google-generative-ai") else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, api=api, path=path, mid=mid))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE["case"] = case
    STATE["requests"] = 0
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", f"{prov}/{mid}", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    usage = None
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "message_end" and ev.get("message", {}).get("role") == "assistant":
            usage = ev["message"].get("usage")
    return {"exit": p.returncode, "usage": usage, "requests": STATE["requests"]}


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
        if not same:
            print("   orig", json.dumps(a, ensure_ascii=False))
            print("   rust", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
