"""SSE `data:`가 JSON이 아닐 때의 종료 코드·stderr 대조(원본 gjc 0.20.0 ↔ gjcn, print 모드).

원본은 공급자 SDK·`readSseJson` 안에서 `JSON.parse`가 던진 JSC 문구(`JSON Parse error: Expected '}'` 등)를 턴 오류로 낸다.
공급자 API 넷(Chat Completions·Responses·Anthropic·Google) × 깨진 본문 여럿을 견준다.
실행: `python3 -B parity/sse_parse_error_probe.py [--only 이름,…]`(gjcn-work.slice 안에서).
"""
import os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19251
STATE = {"payload": b"", "prefix": b"", "requests": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", "0")))
        STATE["requests"] += 1
        data = STATE["prefix"] + b"data: " + STATE["payload"] + b"\n\n"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


APIS = {
    "comp": ("mock", "openai-completions"),
    "resp": ("mock", "openai-responses"),
    # 원본 Anthropic은 `event:` 이름이 메시지 이벤트일 때만 본문을 파싱한다(이름 없는 이벤트는 버림).
    "anth": ("anth", "anthropic-messages"),
    "anthev": ("anth", "anthropic-messages"),
    "goog": ("goog", "google-generative-ai"),
}
PAYLOADS = {
    "obj": b"{not json",
    "arr": b"[1,",
    "ident": b"tru",
    "str": b'"abc',
    "comma": b'{"a":1,}',
    "esc": b'{"a":"\\x"}',
    "trail": b'{"a":1} x',
    # 원본 `parseJsonWithRepair`가 고쳐서 통과시키는 본문(잘못된 이스케이프·제어 문자).
    "ctrl": b'{"type":"message_start","message":{"id":"a\tb"}}x',
    "fixesc": b'{"a":"\\q"',
    # 본문은 읽히지만 envelope 규칙에 걸리는 것(Anthropic 전용 의미).
    "start": b'{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":1,"output_tokens":1}}}',
    "early": b'{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}',
    "notype": b'{"a":1}',
    "numtype": b'{"type":5}',
    "errtype": b'{"type":"error","error":{"type":"overloaded_error","message":"m"}}',
    "unknown": b'{"type":"zzz"}',
}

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


def run(binary, label, api_key, payload_key):
    prov, api = APIS[api_key]
    base = f"/tmp/ssepe-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    path = "" if api in ("anthropic-messages", "google-generative-ai") else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, api=api, path=path))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE["payload"] = PAYLOADS[payload_key]
    STATE["requests"] = 0
    STATE["prefix"] = b": c\nevent: message_start\n" if api_key == "anthev" else b""
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--no-session", "--model", f"{prov}/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    err = p.stderr.decode(errors="replace")
    # 원본의 비동기 설정 감시 경고는 대조에서 뺀다.
    err = "\n".join(l for l in err.splitlines() if "hot reload" not in l)
    # 요청 수: 원본 Anthropic은 일시적 envelope·파싱 오류를 프로바이더 안에서 다시 보낸다.
    return {"exit": p.returncode, "stderr": err.strip(), "stdout": p.stdout.decode(errors="replace").strip(), "requests": STATE["requests"]}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    for api_key in APIS:
        for payload_key in PAYLOADS:
            name = f"{api_key}-{payload_key}"
            if only and name not in only:
                continue
            a, b = run(ORIG, "orig", api_key, payload_key), run(RUST, "rust", api_key, payload_key)
            same = a == b
            total += 1
            ok += same
            print(f"{name}: {'같음' if same else '다름'}")
            if not same:
                print("   orig", a)
                print("   rust", b)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
