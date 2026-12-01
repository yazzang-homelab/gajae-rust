"""공급자별 컨텍스트 초과 판정·문구 대조(원본 gjc 0.20.0 ↔ gjcn, print 모드).

원본 `classifyContextOverflow`(ai/src/utils/overflow.ts)는 전송 사실(상태·공급자 코드)과 오류 문구로 초과를 가른다. 초과면 print가 78로 끝난다.
공급자 API 넷(Chat Completions·Responses·Anthropic·Google) × 공급자별 초과 응답(HTTP 오류 본문·스트림 안 실패)과 초과가 아닌 응답을 견준다.
실행: `python3 -B parity/overflow_wording_probe.py [--only 이름,…]`(gjcn-work.slice 안에서).
"""
import json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19261
STATE = {"case": None, "requests": 0}

J = "application/json"
S = "text/event-stream"
OAI_CTX = "Your input exceeds the context window of this model. Please adjust your input and try again."


def js(v):
    return json.dumps(v).encode()


def sse(*events):
    out = b""
    for name, data in events:
        if name:
            out += f"event: {name}\n".encode()
        out += b"data: " + js(data) + b"\n\n"
    return out


# 이름: (API, 상태, content-type, 본문)
CASES = {
    "comp-code": ("comp", 400, J, js({"error": {"message": "This model's maximum context length is 200000 tokens. However, your messages resulted in 250000 tokens.", "type": "invalid_request_error", "code": "context_length_exceeded"}})),
    "comp-prose-envelope": ("comp", 400, J, js({"error": {"message": OAI_CTX, "type": "invalid_request_error"}})),
    "comp-prose": ("comp", 400, J, js({"error": {"message": OAI_CTX}})),
    "comp-nobody400": ("comp", 400, J, b""),
    "comp-nobody413": ("comp", 413, J, b""),
    "comp-413text": ("comp", 413, "text/plain", b"Request Entity Too Large"),
    "comp-429tokens": ("comp", 429, J, js({"error": {"message": "too many tokens", "type": "rate_limit_exceeded"}})),
    "comp-401tokens": ("comp", 401, J, js({"error": {"message": "token limit exceeded", "code": "invalid_api_key"}})),
    "comp-llamacpp": ("comp", 400, J, js({"error": {"code": 400, "message": "the request exceeds the available context size, try increasing it", "type": "exceed_context_size_error", "n_prompt_tokens": 300000, "n_ctx": 8192}})),
    "comp-openrouter": ("comp", 400, J, js({"error": {"message": "This endpoint's maximum context length is 8192 tokens. However, you requested about 300000 tokens.", "code": 400}})),
    "comp-grok": ("comp", 400, J, js({"code": "Client specified an invalid argument", "error": "This model's maximum prompt length is 131072 but the request contains 300000 tokens."})),
    "comp-finish": ("comp", 200, S, b'data: {"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":"model_context_window_exceeded"}]}\n\ndata: [DONE]\n\n'),
    "comp-empty-usage": ("comp", 200, S, b'data: {"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}\n\ndata: [DONE]\n\n'),
    "resp-code": ("resp", 400, J, js({"error": {"message": OAI_CTX, "type": "invalid_request_error", "param": "input", "code": "context_length_exceeded"}})),
    "resp-failed": ("resp", 200, S, sse(("response.failed", {"type": "response.failed", "sequence_number": 1, "response": {"id": "r", "object": "response", "status": "failed", "error": {"code": "context_length_exceeded", "message": OAI_CTX}, "output": []}}))),
    "resp-error-event": ("resp", 200, S, sse(("error", {"type": "error", "sequence_number": 1, "code": "context_length_exceeded", "message": OAI_CTX, "param": None}))),
    "resp-incomplete": ("resp", 200, S, sse(("response.incomplete", {"type": "response.incomplete", "sequence_number": 1, "response": {"id": "r", "object": "response", "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": []}}))),
    "anth-measured": ("anth", 400, J, js({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 250000 tokens > 200000 maximum"}})),
    "anth-unverified": ("anth", 400, J, js({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 100 tokens > 200000 maximum"}})),
    "anth-413": ("anth", 413, J, js({"type": "error", "error": {"type": "request_too_large", "message": "Request exceeds the maximum size"}})),
    "anth-sse-error": ("anth", 200, S, sse(("error", {"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 250000 tokens > 200000 maximum"}}))),
    "anth-overloaded": ("anth", 529, J, js({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})),
    "goog-400": ("goog", 400, J, js({"error": {"code": 400, "message": "The input token count (300000) exceeds the maximum number of tokens allowed (200000).", "status": "INVALID_ARGUMENT"}})),
    "goog-429": ("goog", 429, J, js({"error": {"code": 429, "message": "Resource has been exhausted (e.g. check quota).", "status": "RESOURCE_EXHAUSTED"}})),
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
        self.send_header("content-type", J)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", "0")))
        STATE["requests"] += 1
        _, status, ctype, data = CASES[STATE["case"]]
        self.send_response(status)
        self.send_header("content-type", ctype)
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
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, label, case):
    prov, api = APIS[CASES[case][0]]
    base = f"/tmp/ovfp-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    path = "" if api in ("anthropic-messages", "google-generative-ai") else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, api=api, path=path))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE["case"] = case
    STATE["requests"] = 0
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--no-session", "--model", f"{prov}/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    err = "\n".join(l for l in p.stderr.decode(errors="replace").splitlines() if "hot reload" not in l)
    # 400 요청 덤프 파일 경로는 실행마다 다르다(시각-난수).
    err = re.sub(r"http-400-requests/\d+-[0-9a-z]+\.json", "http-400-requests/<id>.json", err.replace(base, "<base>"))
    return {"exit": p.returncode, "stderr": err.strip(), "stdout": p.stdout.decode(errors="replace").strip(), "requests": STATE["requests"]}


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
        print(f"{case}: {'같음' if same else '다름'} (원본 종료 {a['exit']})", flush=True)
        if not same:
            print("   orig", a)
            print("   rust", b)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
