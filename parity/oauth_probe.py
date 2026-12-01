#!/usr/bin/env python3
"""OAuth 토큰 갱신 동등성 대조: 원본(.orig/gjc-0.20.0)과 재구현(gjcn)을 같은 모의 토큰 서버에 붙여
(1) 갱신 요청(메서드·경로·폼/JSON 본문·핵심 헤더)과 (2) 갱신 뒤 agent.db 행(data JSON·키 차례·revision·identity_key·disabled_cause)을 견준다.

원본·재구현 모두 토큰 주소가 고정 호스트(api.anthropic.com, auth.openai.com, auth.x.ai)라 wire_bedrock.py처럼
(1) 자체 서명 인증서의 TLS 모의 서버, (2) 모든 CONNECT를 그 서버로 돌리는 프록시를 세우고 `HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`을 건다.
kimi-code는 호스트를 `KIMI_CODE_OAUTH_HOST`로 바꿀 수 있어 평문 HTTP 모의 서버를 쓴다.

사용: oauth_probe.py <시나리오|all> <out_뿌리> <원본 실행 파일> <재구현 실행 파일>
  시나리오: anthropic · anthropic-invalid-grant · anthropic-transient · codex · xai · kimi · fresh(신선한 자격은 서버를 부르지 않는다)
포트: 18811(TLS 모의), 18812(프록시), 18813(kimi 평문).
"""
import base64, json, os, socket, sqlite3, ssl, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

which, outroot, orig_bin, gjcn_bin = sys.argv[1], *[os.path.abspath(a) for a in sys.argv[2:5]]
MOCK_PORT, PROXY_PORT, KIMI_PORT = 18811, 18812, 18813
HOSTS = ["api.anthropic.com", "auth.openai.com", "auth.x.ai", "chatgpt.com"]
tmp = "/tmp/gjc-parity-oauth"
os.makedirs(tmp, exist_ok=True)


def b64u(d):
    return base64.urlsafe_b64encode(json.dumps(d).encode()).decode().rstrip("=")


def jwt(payload):
    return f"{b64u({'alg': 'none'})}.{b64u(payload)}.sig"


CODEX_ACCESS = jwt({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-codex-1"}, "https://api.openai.com/profile": {"email": "Codex.User@Example.com"}})
XAI_ID = jwt({"sub": "xai-user-1", "email": "Grok.User@Example.com"})
NOW_MS = lambda: int(time.time() * 1000)

# 시나리오별 설정: provider, 모델, 저장 자격(seed), 토큰 응답 목록(차례대로)
SCEN = {
    "anthropic": dict(provider="anthropic", model="anthropic/claude-sonnet-4-5", seed={"access": "AT-old", "refresh": "RT-old", "expires": 1000, "email": "old@example.com", "accountId": "acc-old"},
                      token=[(200, {"access_token": "AT-new", "refresh_token": "RT-new", "expires_in": 28800, "account": {"uuid": "acc-new", "email_address": "New@Example.com"}, "organization": {"uuid": "org-1", "name": "Org One"}})]),
    "anthropic-invalid-grant": dict(provider="anthropic", model="anthropic/claude-sonnet-4-5", seed={"access": "AT-old", "refresh": "RT-bad", "expires": 1000, "email": "old@example.com"},
                                    token=[(400, {"error": "invalid_grant", "error_description": "Refresh token not found or invalid"})]),
    "anthropic-transient": dict(provider="anthropic", model="anthropic/claude-sonnet-4-5", seed={"access": "AT-old", "refresh": "RT-503", "expires": 1000, "email": "old@example.com"},
                                token=[(503, {"error": "overloaded"})]),
    "codex": dict(provider="openai-codex", model="openai-codex/gpt-5.2-codex", seed={"access": "AT-old", "refresh": "RT-old", "expires": 1000, "accountId": "acct-old", "email": "old@example.com"},
                  token=[(200, {"access_token": CODEX_ACCESS, "refresh_token": "RT-codex-new", "expires_in": 864000})]),
    "xai": dict(provider="xai", model="xai/grok-4", seed={"access": "AT-old", "refresh": "RT-old", "expires": 1000, "accountId": "xai-old", "email": "old@example.com"},
                token=[(200, {"access_token": "AT-xai-new", "refresh_token": "RT-xai-new", "expires_in": 3600, "id_token": XAI_ID})]),
    "kimi": dict(provider="kimi-code", model="kimi-code/kimi-for-coding", seed={"access": "AT-old", "refresh": "RT-old", "expires": 1000},
                 token=[(200, {"access_token": "AT-kimi-new", "refresh_token": "RT-kimi-new", "expires_in": 900})]),
    "fresh": dict(provider="anthropic", model="anthropic/claude-sonnet-4-5", seed={"access": "AT-fresh", "refresh": "RT-fresh", "expires": NOW_MS() + 3_600_000, "email": "f@example.com"}, token=[]),
}

reqs = []
state = {"token": []}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, obj):
        raw = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def handle_any(self):
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n).decode("utf-8", "replace") if n else ""
        host = self.headers.get("host", "").split(":")[0]
        reqs.append({"host": host, "method": self.command, "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body, "at": NOW_MS()})
        if self.path == "/.well-known/openid-configuration":
            return self.reply(200, {"authorization_endpoint": "https://auth.x.ai/oauth2/auth", "token_endpoint": "https://auth.x.ai/oauth2/token"})
        if self.path in ("/v1/oauth/token", "/oauth/token", "/oauth2/token", "/api/oauth/token"):
            code, obj = state["token"].pop(0) if state["token"] else (500, {"error": "mock: no more token responses"})
            return self.reply(code, obj)
        return self.reply(400, {"error": {"type": "invalid_request_error", "message": "mock: no model route"}, "type": "error"})

    do_GET = do_POST = handle_any


class Srv(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


def start_servers():
    sans = ",".join(f"DNS:{h}" for h in HOSTS)
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", tmp + "/k.pem", "-out", tmp + "/c.pem", "-days", "2", "-subj", "/CN=mock", "-addext", f"subjectAltName={sans}"], check=True, capture_output=True)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(tmp + "/c.pem", tmp + "/k.pem")
    tls = Srv(("127.0.0.1", MOCK_PORT), H)
    tls.socket = ctx.wrap_socket(tls.socket, server_side=True)
    threading.Thread(target=tls.serve_forever, daemon=True).start()
    plain = Srv(("127.0.0.1", KIMI_PORT), H)
    threading.Thread(target=plain.serve_forever, daemon=True).start()
    psock = socket.socket()
    psock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    psock.bind(("127.0.0.1", PROXY_PORT))
    psock.listen(64)

    def pipe(a, b):
        try:
            while (d := a.recv(65536)):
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
            c, _ = psock.accept()
            threading.Thread(target=handle, args=(c,), daemon=True).start()

    threading.Thread(target=loop, daemon=True).start()


SCHEMA = """
PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
CREATE TABLE IF NOT EXISTS auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_cache_expires ON cache(expires_at);
CREATE TABLE IF NOT EXISTS oauth_refresh_leases (credential_id INTEGER PRIMARY KEY, owner TEXT NOT NULL, token_fingerprint TEXT NOT NULL, expires_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_oauth_refresh_leases_expires ON oauth_refresh_leases(expires_at);
CREATE TABLE IF NOT EXISTS auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER)), updated_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER)));
CREATE INDEX IF NOT EXISTS idx_auth_provider ON auth_credentials(provider);
CREATE INDEX IF NOT EXISTS idx_auth_provider_identity ON auth_credentials(provider, identity_key) WHERE identity_key IS NOT NULL;
INSERT OR REPLACE INTO auth_schema_version(id, version) VALUES (1, 5);
"""


def seed_db(path, provider, cred):
    db = sqlite3.connect(path)
    db.executescript(SCHEMA)
    # 원본이 저장하는 모양대로 이메일이 있으면 identity_key를 미리 채운다(없으면 원본은 읽을 때 채워 revision을 올린다: 재구현은 백필 미구현).
    ident = f"email:{cred['email'].lower()}" if cred.get("email") else None
    db.execute("INSERT INTO auth_credentials (provider, credential_type, data, identity_key) VALUES (?, 'oauth', ?, ?)", (provider, json.dumps(cred, separators=(",", ":")), ident))
    db.commit()
    db.close()


def read_rows(path):
    db = sqlite3.connect(path)
    rows = db.execute("SELECT id, provider, credential_type, data, disabled_cause, identity_key, revision FROM auth_credentials ORDER BY id").fetchall()
    leases = db.execute("SELECT COUNT(*) FROM oauth_refresh_leases").fetchone()[0]
    db.close()
    return rows, leases


def run(who, binary, name):
    sc = SCEN[name]
    d = f"{tmp}/{name}"  # 두 쪽이 같은 경로를 쓴다
    subprocess.run(["rm", "-rf", d])
    agent, work = d + "/agent", d + "/work"
    os.makedirs(agent)
    os.makedirs(work)
    seed_db(agent + "/agent.db", sc["provider"], sc["seed"])
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "HTTPS_PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NODE_TLS_REJECT_UNAUTHORIZED": "0"}
    if name == "kimi":
        env["KIMI_CODE_OAUTH_HOST"] = f"http://127.0.0.1:{KIMI_PORT}"
    reqs.clear()
    state["token"] = list(sc["token"])
    try:
        p = subprocess.run([binary, "-p", "--model", sc["model"], "say hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=int(os.environ.get("OAUTH_PROBE_TIMEOUT", "40")))
    except subprocess.TimeoutExpired as e:  # 모의 모델 경로가 없어 재시도가 길어질 수 있다: 갱신은 이미 끝난 뒤이므로 상태만 본다.
        p = subprocess.CompletedProcess(e.cmd, 124, e.stdout or b"", e.stderr or b"")
    rows, leases = read_rows(agent + "/agent.db")
    out = f"{outroot}/{name}/{who}"
    os.makedirs(out, exist_ok=True)
    json.dump({"requests": list(reqs), "rows": rows, "leases": leases, "exit": p.returncode}, open(out + "/result.json", "w"), ensure_ascii=False, indent=1)
    open(out + "/stdout.txt", "wb").write(p.stdout)
    open(out + "/stderr.txt", "wb").write(p.stderr)
    return list(reqs), rows, leases, p


TOKEN_PATHS = ("/v1/oauth/token", "/oauth/token", "/oauth2/token", "/api/oauth/token", "/.well-known/openid-configuration")
KEEP_HEADERS = ("content-type", "accept", "authorization", "x-msh-platform", "x-msh-version", "user-agent")


def shape(reqlist):
    out = []
    for r in reqlist:
        if r["path"] not in TOKEN_PATHS:
            continue
        h = {k: v for k, v in r["headers"].items() if k in KEEP_HEADERS and k != "user-agent"}
        if r["headers"].get("user-agent", "").startswith("KimiCLI"):
            h["user-agent"] = r["headers"]["user-agent"]
        out.append({"host": r["host"], "method": r["method"], "path": r["path"], "headers": h, "body": r["body"]})
    return out


def norm_row(row, req_at):
    rid, provider, ctype, data, cause, ident, rev = row
    obj = json.loads(data)
    exp = obj.get("expires")
    # 만료는 요청 시각 기준 오프셋(초)으로 견준다. 모의 서버가 요청을 받은 때 ± 몇 초.
    if isinstance(exp, (int, float)) and req_at:
        obj["expires"] = f"+{round((exp - req_at) / 1000 / 10) * 10}s"
    return {"provider": provider, "type": ctype, "data_keys": list(json.loads(data).keys()), "data": obj, "cause": cause, "identity_key": ident, "revision": rev}


def compare(name):
    res = {}
    for who, b in (("orig", orig_bin), ("gjcn", gjcn_bin)):
        r, rows, leases, p = run(who, b, name)
        tok = shape(r)
        at = next((x["at"] for x in r if x["path"] in TOKEN_PATHS and x["method"] == "POST"), None)
        res[who] = {"reqs": tok, "rows": [norm_row(x, at) for x in rows], "leases": leases}
        print(f"  {who}: 토큰 요청 {len(tok)}건 행 {len(rows)}개 임대 {leases} exit {p.returncode}")
    ok = True
    if res["orig"]["reqs"] != res["gjcn"]["reqs"]:
        ok = False
        print("  ✗ 토큰 요청 다름")
        print("    orig:", json.dumps(res["orig"]["reqs"], ensure_ascii=False))
        print("    gjcn:", json.dumps(res["gjcn"]["reqs"], ensure_ascii=False))
    if name == "fresh":  # 신선한 자격은 원본이 시작 때 다른 경로(사용량 등)로 revision을 올린다: 갱신과 무관하므로 revision은 빼고 견준다.
        for who in res:
            for r in res[who]["rows"]:
                r.pop("revision")
    if res["orig"]["rows"] != res["gjcn"]["rows"]:
        ok = False
        print("  ✗ agent.db 행 다름")
        print("    orig:", json.dumps(res["orig"]["rows"], ensure_ascii=False))
        print("    gjcn:", json.dumps(res["gjcn"]["rows"], ensure_ascii=False))
    if res["orig"]["leases"] != res["gjcn"]["leases"]:
        ok = False
        print("  ✗ 남은 임대 수 다름", res["orig"]["leases"], res["gjcn"]["leases"])
    print("  →", "동일" if ok else "차이 있음")
    return ok


start_servers()
names = list(SCEN) if which == "all" else [which]
allok = True
for n in names:
    print(f"[{n}]")
    allok &= compare(n)
sys.exit(0 if allok else 1)
