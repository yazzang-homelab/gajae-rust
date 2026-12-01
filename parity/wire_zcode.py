#!/usr/bin/env python3
"""glm-zcode 전송 대조: 런타임 요청(`POST /v1/messages`)과 모델 디스커버리(`GET /v1/models`)의 주소·헤더.

원본은 glm-zcode 주소를 `ZCODE_PLAN_ANTHROPIC_BASE_URL`(https만)로만 바꿀 수 있으므로, 자체 서명 인증서의 HTTPS 모의 서버를 띄우고
`NODE_TLS_REJECT_UNAUTHORIZED=0`으로 양쪽(Bun·gjcn)이 받아들이게 한다. 격리 HOME·agent dir에 가짜 glm-zcode OAuth 행을 넣는다.
실행: tmux-sandbox 안에서 `python3 parity/wire_zcode.py` → `parity/out/wire/zcode-{orig,rust}.json`.
"""
import http.server, json, os, shutil, sqlite3, ssl, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
OUT = f"{ROOT}/parity/out/wire"
SEEN = []

SSE = "".join(
    f"event: {e}\ndata: {json.dumps(d)}\n\n"
    for e, d in [
        ("message_start", {"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant", "model": "glm-5.2", "content": [], "stop_reason": None, "usage": {"input_tokens": 3, "output_tokens": 0}}}),
        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "pong"}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        ("message_stop", {"type": "message_stop"}),
    ]
)


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _record(self):
        SEEN.append({"method": self.command, "path": self.path, "headers": [[k, v] for k, v in self.headers.items()]})

    def do_GET(self):
        self._record()
        body = json.dumps({"data": [{"id": "glm-5.2", "name": "GLM 5.2"}, {"id": "glm-4.6", "name": "GLM 4.6"}, {"id": "glm-zz-new"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(n)
        self._record()
        body = SSE.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def seed(home):
    agent = f"{home}/.gjc/agent"
    os.makedirs(agent, exist_ok=True)
    db = sqlite3.connect(f"{agent}/agent.db")
    db.execute(
        "CREATE TABLE IF NOT EXISTS auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, "
        "disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0)"
    )
    cred = {"access": "zkey-access", "refresh": "zkey-refresh", "expires": int(time.time() * 1000) + 86_400_000, "accountId": "acct-1", "email": "z@example.com"}
    db.execute("INSERT INTO auth_credentials(provider,credential_type,data,identity_key) VALUES('glm-zcode','oauth',?,?)", (json.dumps(cred), "account:acct-1"))
    db.commit()
    db.close()
    return agent


def run(kind, port):
    home = tempfile.mkdtemp(prefix=f"wz-{kind}-")
    agent = seed(home)
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "GJC_CODING_AGENT_DIR": agent,
        "ZCODE_PLAN_ANTHROPIC_BASE_URL": f"https://127.0.0.1:{port}/api/anthropic",
        "NODE_TLS_REJECT_UNAUTHORIZED": "0",
        "TERM": "dumb",
    }
    exe = ORIG if kind == "orig" else RUST
    out = {}
    # 마지막 단계는 앞 단계가 캐시에 쓴 디스커버리 전용 모델(번들 glm-zcode에 없는 glm-4.6)을 시작 때 고를 수 있는지 본다.
    steps = [
        ("list", ["--list-models", "glm-zcode"]),
        ("print", ["-p", "--no-session", "--model", "glm-zcode/glm-5.2", "ping"]),
        ("print-discovered", ["-p", "--no-session", "--model", "glm-zcode/glm-4.6", "ping"]),
    ]
    for label, args in steps:
        start = len(SEEN)
        r = subprocess.run([exe, *args], env=env, cwd=home, capture_output=True, text=True, timeout=120)
        out[label] = {"code": r.returncode, "stdout": r.stdout[-2000:], "stderr": r.stderr[-1000:], "requests": SEEN[start:]}
    db = sqlite3.connect(f"{agent}/models.db") if os.path.exists(f"{agent}/models.db") else None
    if db:
        out["cache"] = [list(r) for r in db.execute("select provider_id, authoritative, dynamic_model_ids, substr(dynamic_model_provenance,1,24), length(models) from model_cache")]
    shutil.rmtree(home, ignore_errors=True)
    return out


VOLATILE = {"content-length", "host", "connection", "accept-encoding", "x-stainless-retry-count", "x-stainless-timeout"}


def summarize(reqs):
    rows = []
    for q in reqs:
        if q["path"].startswith("/api/anthropic"):
            hs = {k.lower(): v for k, v in q["headers"] if k.lower() not in VOLATILE and not k.lower().startswith("x-stainless")}
            rows.append({"method": q["method"], "path": q["path"], "headers": hs})
    return rows


def main():
    tmp = tempfile.mkdtemp(prefix="wz-cert-")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{tmp}/k.pem", "-out", f"{tmp}/c.pem", "-days", "1", "-subj", "/CN=127.0.0.1"], check=True, capture_output=True)
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(f"{tmp}/c.pem", f"{tmp}/k.pem")
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    os.makedirs(OUT, exist_ok=True)
    result = {}
    for kind in ["orig", "rust"]:
        result[kind] = run(kind, port)
        with open(f"{OUT}/zcode-{kind}.json", "w") as f:
            json.dump(result[kind], f, ensure_ascii=False, indent=1)
    diffs = 0
    for label in ["list", "print", "print-discovered"]:
        o, r = summarize(result["orig"][label]["requests"]), summarize(result["rust"][label]["requests"])
        print(f"== {label}: 원본 요청 {len(o)}개, gjcn {len(r)}개, 종료 {result['orig'][label]['code']}/{result['rust'][label]['code']}")
        for i in range(max(len(o), len(r))):
            a = o[i] if i < len(o) else None
            b = r[i] if i < len(r) else None
            if not a or not b or (a["method"], a["path"]) != (b["method"], b["path"]):
                diffs += 1
                print(f"  요청 {i} 다름: {a and (a['method'], a['path'])} / {b and (b['method'], b['path'])}")
                continue
            for k in sorted(set(a["headers"]) | set(b["headers"])):
                if a["headers"].get(k) != b["headers"].get(k):
                    diffs += 1
                    print(f"  {a['method']} {a['path']} {k}: 원본={a['headers'].get(k)!r} gjcn={b['headers'].get(k)!r}")
    print(f"차이 {diffs}")
    srv.shutdown()
    shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
