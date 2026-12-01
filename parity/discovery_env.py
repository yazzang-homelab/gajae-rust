#!/usr/bin/env python3
"""환경 키 표준 공급자(groq) 발견·캐시 대조: 생성자 캐시 적재, 시작 모델 공급자 새로 고침, 발견 증거 주소 거르기, 주소 재정의의 thinking.

`GROQ_API_KEY`·`GROQ_BASE_URL`(모의 서버)만 준 격리 HOME에서 원본과 gjcn을 차례로 돌린다. 모의 `/models`는 번들 모델 하나와
번들에 없는 `zz-only`를 돌려주고, 둘째 단계부터는 503을 낸다.
- list: 발견 모델의 baseUrl(번들 주소)이 공급자 발견 주소(모의)와 달라 발견 모델은 버려지고, 번들 모델은 사설 주소라 thinking이 빠진다.
- p-zz: 캐시 행(환경 키 증거)을 생성자가 바로 실어 `groq/zz-only`를 고르고, 배경 GET 하나 뒤 POST.
- list2: 새로 고침이 실패해도 생성자가 실은 캐시 모델(zz-only 포함)이 남는다.
실행: tmux-sandbox 안에서 `python3 parity/discovery_env.py` → `parity/out/discovery-env/{orig,rust}.txt`, 차이 줄 수 출력.
"""
import difflib, http.server, json, os, re, shutil, sqlite3, subprocess, sys, threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
OUT = f"{ROOT}/parity/out/discovery-env"
SEEN = []
MODE = {"fail": False}
SSE = (
    'data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"pong"},"finish_reason":null}]}\n\n'
    'data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}\n\n'
    "data: [DONE]\n\n"
)


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        SEEN.append(("GET", self.path))
        if MODE["fail"]:
            self.send_response(503)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        body = json.dumps({"object": "list", "data": [{"id": "llama-3.3-70b-versatile", "object": "model", "context_window": 131072}, {"id": "zz-only", "object": "model", "context_window": 64000}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length") or 0))
        SEEN.append(("POST", self.path))
        body = SSE.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(kind, port):
    MODE["fail"] = False
    home = f"/tmp/discovery-env-{kind}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc/agent")
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/.gjc/agent", "GROQ_API_KEY": "gk-test", "GROQ_BASE_URL": f"http://127.0.0.1:{port}/openai/v1", "TERM": "dumb"}
    exe = ORIG if kind == "orig" else RUST
    lines = []
    for label, args in [("list", ["--list-models", "groq"]), ("p-zz", ["-p", "--no-session", "--model", "groq/zz-only", "ping"]), ("list2", ["--list-models", "groq"])]:
        start = len(SEEN)
        r = subprocess.run([exe, *args], env=env, cwd=home, capture_output=True, text=True, timeout=120)
        db = sqlite3.connect(f"{home}/.gjc/agent/models.db")
        row = db.execute("select authoritative, dynamic_model_ids, dynamic_model_provenance from model_cache where provider_id='groq'").fetchone()
        db.close()
        lines.append(f"## {label} rc={r.returncode} requests={SEEN[start:]} cache={row and (row[0], row[1], row[2][:16])}\n")
        lines.append(r.stdout)
        lines.append("".join(l + "\n" for l in r.stderr.splitlines()[:1]))
        MODE["fail"] = True
    shutil.rmtree(home, ignore_errors=True)
    return [re.sub(r"\d{13}", "", l) for l in "".join(lines).splitlines(keepends=True)]


def main():
    http.server.ThreadingHTTPServer.allow_reuse_address = True
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    os.makedirs(OUT, exist_ok=True)
    result = {kind: run(kind, port) for kind in ["orig", "rust"]}
    for kind, text in result.items():
        with open(f"{OUT}/{kind}.txt", "w") as f:
            f.writelines(text)
    diff = list(difflib.unified_diff(result["orig"], result["rust"], "orig", "rust", n=0))
    sys.stdout.writelines(diff[:40])
    print(f"차이 {max(0, len(diff) - 2) if diff else 0}")
    srv.shutdown()


if __name__ == "__main__":
    main()
