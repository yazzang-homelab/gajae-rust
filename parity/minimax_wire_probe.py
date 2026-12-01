#!/usr/bin/env python3
"""MiniMax 직통 추론 스위치(`getMiniMaxThinkingMode`)와 Anthropic 세대별 사고·온도 규칙의 요청 본문 대조.

MiniMax 판정은 주소가 정확히 `https://api.minimax.io/...`(cn은 `api.minimaxi.com`)여야 켜진다. 그래서 wire_bedrock.py처럼
자체 서명 TLS 모의 서버와 모든 CONNECT를 그리로 돌리는 프록시를 세우고 `HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`으로
두 실행 파일을 붙인다. 첫 요청 본문에서 추론 관련 키(`thinking`·`reasoning_effort`·`temperature` 등)만 뽑아 견준다.

사용: minimax_wire_probe.py [--only a,b] [-v]
포트: 19351(TLS 모의), 19352(프록시).
"""
import json, os, shutil, socket, ssl, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
MOCK_PORT, PROXY_PORT = 19351, 19352
HOSTS = ["api.minimax.io", "api.minimaxi.com"]
KEYS = ["thinking", "reasoning_effort", "reasoning", "enable_thinking", "chat_template_kwargs", "temperature", "output_config", "max_tokens", "max_completion_tokens"]

# (공급자, api, baseUrl, 모델 id, reasoning, --thinking 값 또는 None, 모델 줄 추가)
CASES = {
    "comp-m3-high": ("minimax-code", "openai-completions", "https://api.minimax.io/v1", "MiniMax-M3", True, "high", ""),
    "comp-m3-low": ("minimax-code", "openai-completions", "https://api.minimax.io/v1", "MiniMax-M3", True, "low", ""),
    "comp-m3-off": ("minimax-code", "openai-completions", "https://api.minimax.io/v1", "MiniMax-M3", True, "off", ""),
    "comp-m3-default": ("minimax-code", "openai-completions", "https://api.minimax.io/v1", "MiniMax-M3", True, None, ""),
    "comp-m3-cn": ("minimax-code-cn", "openai-completions", "https://api.minimaxi.com/v1/", "MiniMax-M3", True, "high", ""),
    "comp-m3-badpath": ("minimax-code", "openai-completions", "https://api.minimax.io/v2", "MiniMax-M3", True, "high", ""),
    "comp-m3-explicit-effort": ("minimax-code", "openai-completions", "https://api.minimax.io/v2", "MiniMax-M3", True, "high", "      compat: {supportsReasoningEffort: true}\n"),
    "comp-m27-high": ("minimax-code", "openai-completions", "https://api.minimax.io/v1", "MiniMax-M2.7", True, "high", ""),
    "comp-zai-unaudited-off": ("zz", "openai-completions", "https://llm.example.com/v1", "glm-5", True, "off", "      compat: {thinkingFormat: zai}\n"),
    "comp-zai-audited-off": ("zz", "openai-completions", "https://api.z.ai/api/paas/v4", "glm-5", True, "off", ""),
    "comp-zai-audited-high": ("zz", "openai-completions", "https://api.z.ai/api/paas/v4", "glm-5", True, "high", ""),
    "comp-grok-code-direct": ("xai", "openai-completions", "https://api.x.ai/v1", "grok-4.5", True, "high", ""),
    "comp-grok-old-direct": ("xai", "openai-completions", "https://api.x.ai/v1", "grok-4", True, "high", ""),
    "anth-m3-high": ("minimax", "anthropic-messages", "https://api.minimax.io/anthropic", "MiniMax-M3", True, "high", ""),
    "anth-m3-off": ("minimax", "anthropic-messages", "https://api.minimax.io/anthropic/v1", "MiniMax-M3", True, "off", ""),
    "anth-m3-default": ("minimax", "anthropic-messages", "https://api.minimax.io/anthropic", "MiniMax-M3", True, None, ""),
    "anth-m27-high": ("minimax", "anthropic-messages", "https://api.minimax.io/anthropic", "MiniMax-M2.7", True, "high", ""),
    "anth-m3-wrong-provider": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "MiniMax-M3", True, "high", ""),
    "anth-haiku5-off": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "claude-haiku-5", True, "off", "      thinking: {mode: anthropic-adaptive, minLevel: low, maxLevel: high}\n"),
    "anth-haiku5-high": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "claude-haiku-5", True, "high", "      thinking: {mode: anthropic-adaptive, minLevel: low, maxLevel: high}\n"),
    "anth-haiku45-off": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "claude-haiku-4-5", True, "off", ""),
    "anth-haiku5-bad-thinking": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "claude-haiku-5", True, "off", "      thinking: {mode: anthropic-adaptive, levels: [low, high]}\n"),
    "anth-opus5-high": ("anth", "anthropic-messages", "https://api.minimax.io/anthropic", "claude-opus-5", True, "high", "      thinking: {mode: anthropic-adaptive, minLevel: low, maxLevel: high}\n"),
}

STATE = {"bodies": [], "paths": []}

COMP_DONE = (
    'data: {"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}\n\n'
    'data: {"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}\n\n'
    "data: [DONE]\n\n"
).encode()


def anth_done():
    ev = [
        ("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 5, "output_tokens": 0}}}),
        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        ("message_stop", {"type": "message_stop"}),
    ]
    return "".join(f"event: {k}\ndata: {json.dumps(v)}\n\n" for k, v in ev).encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(n)
        try:
            STATE["bodies"].append(json.loads(raw))
        except ValueError:
            STATE["bodies"].append(None)
        STATE["paths"].append(self.path)
        data = anth_done() if "/messages" in self.path else COMP_DONE
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def serve_proxy():
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", PROXY_PORT))
    srv.listen(64)

    def pipe(a, b):
        try:
            while d := a.recv(65536):
                b.sendall(d)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def handle(c):
        buf = b""
        while b"\r\n\r\n" not in buf:
            d = c.recv(4096)
            if not d:
                return
            buf += d
        up = socket.create_connection(("127.0.0.1", MOCK_PORT))
        c.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        threading.Thread(target=pipe, args=(c, up), daemon=True).start()
        pipe(up, c)

    def loop():
        while True:
            c, _ = srv.accept()
            threading.Thread(target=handle, args=(c,), daemon=True).start()

    threading.Thread(target=loop, daemon=True).start()


MODELS = """providers:
  {prov}:
    baseUrl: {base}
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: {mid}
      name: {mid}
      reasoning: {reasoning}
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
{extra}"""


def run(binary, label, case):
    prov, api, base_url, mid, reasoning, level, extra = CASES[case]
    base = f"/tmp/mmwire-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, base=base_url, api=api, mid=mid, reasoning="true" if reasoning else "false", extra=extra))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(bodies=[], paths=[])
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "HTTPS_PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NODE_TLS_REJECT_UNAUTHORIZED": "0"}
    args = [binary, "-p", "--no-session", "--model", f"{prov}/{mid}"]
    if level:
        args += ["--thinking", level]
    p = subprocess.run(args + ["hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    first = STATE["bodies"][0] if STATE["bodies"] else None
    picked = {k: first[k] for k in KEYS if isinstance(first, dict) and k in first}
    err = [line.replace(base, "<base>") for line in p.stderr.decode(errors="replace").strip().splitlines()[:1]] if p.returncode else []
    return {"exit": p.returncode, "requests": len(STATE["bodies"]), "paths": STATE["paths"][:1], "body": picked, "err": err}


def main():
    tmp = "/tmp/gjc-parity-minimax-wire"
    os.makedirs(tmp, exist_ok=True)
    san = ",".join(f"DNS:{h}" for h in HOSTS)
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", tmp + "/k.pem", "-out", tmp + "/c.pem", "-days", "2", "-subj", f"/CN={HOSTS[0]}", "-addext", f"subjectAltName={san}"], check=True, capture_output=True)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(tmp + "/c.pem", tmp + "/k.pem")

    class Srv(ThreadingHTTPServer):
        def handle_error(self, request, client_address):
            pass

    srv = Srv(("127.0.0.1", MOCK_PORT), H)
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    serve_proxy()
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


if __name__ == "__main__":
    main()
