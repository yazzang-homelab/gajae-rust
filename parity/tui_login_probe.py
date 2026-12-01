#!/usr/bin/env python3
"""/login·/logout 대조 탐침(183): 원본(gjc)과 재구현(gjcn) 대화형 TUI를 같은 키 순서로 돌려 화면(글+색)과 agent.db 행을 견주고 일치 수를 낸다.

사용법: tui_login_probe.py [--orig 경로] [--gjcn 경로] [--only 이름,이름]
로그인 토큰 교환은 고정 호스트(api.anthropic.com·auth.openai.com·github.com)라 `oauth_probe.py`처럼 자체 서명 TLS 모의 서버와 CONNECT 프록시를
세우고 `HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`을 건다(재구현도 같은 프록시 환경 변수를 쓴다). 격리된 HOME·GJC_CODING_AGENT_DIR를 쓴다.

정규화(환경 차이만 지운다): 환영 상자·입력창 상자·상태줄·버전 표지, 인증 URL의 `state`·`code_challenge` 값(실행마다 난수), 경과 초.
agent.db는 행의 공급자·종류·data(만료는 토큰 응답 기준 오프셋)·identity_key·revision·disabled_cause를 견준다.
"""
import argparse, base64, json, os, re, socket, sqlite3, ssl, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
MOCK_PORT, PROXY_PORT = 18841, 18842
HOSTS = ["api.anthropic.com", "auth.openai.com", "chatgpt.com", "github.com", "api.github.com", "api.githubcopilot.com"]
TMP = "/tmp/gjc-tui-login"
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "TAB": "Tab", "BS": "BSpace"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def b64u(d):
    return base64.urlsafe_b64encode(json.dumps(d).encode()).decode().rstrip("=")


CODEX_ACCESS = f"{b64u({'alg': 'none'})}.{b64u({'https://api.openai.com/auth': {'chatgpt_account_id': 'acct-codex-1'}, 'https://api.openai.com/profile': {'email': 'Codex.User@Example.com'}})}.sig"
TOKENS = {
    "api.anthropic.com": (200, {"access_token": "AT-login", "refresh_token": "RT-login", "expires_in": 28800, "account": {"uuid": "acc-login", "email_address": "Login@Example.com"}, "organization": {"uuid": "org-1", "name": "Org One"}}),
    "auth.openai.com": (200, {"access_token": CODEX_ACCESS, "refresh_token": "RT-codex-login", "expires_in": 864000}),
}
reqs = []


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
        reqs.append({"host": host, "method": self.command, "path": self.path, "body": body})
        if "oauth/token" in self.path or "oauth2/token" in self.path:
            code, obj = TOKENS.get(host, (500, {"error": "mock: no token route"}))
            return self.reply(code, obj)
        return self.reply(400, {"error": "mock: no route"})

    do_GET = do_POST = handle_any


class Srv(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


def start_servers():
    os.makedirs(TMP, exist_ok=True)
    sans = ",".join(f"DNS:{h}" for h in HOSTS)
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", TMP + "/k.pem", "-out", TMP + "/c.pem", "-days", "2", "-subj", "/CN=mock", "-addext", f"subjectAltName={sans}"], check=True, capture_output=True)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(TMP + "/c.pem", TMP + "/k.pem")
    tls = Srv(("127.0.0.1", MOCK_PORT), H)
    tls.socket = ctx.wrap_socket(tls.socket, server_side=True)
    threading.Thread(target=tls.serve_forever, daemon=True).start()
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
FRESH = 4_102_444_800_000  # 먼 미래 만료: 검증이 토큰 갱신을 부르지 않는다
SEEDS = {
    "anthropic-1": [("anthropic", {"access": "AT-1", "refresh": "RT-1", "expires": FRESH, "email": "one@example.com", "accountId": "acc-1"}, "email:one@example.com")],
    "anthropic-2": [("anthropic", {"access": "AT-1", "refresh": "RT-1", "expires": FRESH, "email": "one@example.com", "accountId": "acc-1"}, "email:one@example.com"),
                    ("anthropic", {"access": "AT-2", "refresh": "RT-2", "expires": FRESH, "email": "two@example.com", "accountId": "acc-2"}, "email:two@example.com")],
}

# 단계: `T:글`=입력만, `K:키,키`=키, `S:`=화면 잡기, `W:초`=기다림, `H:경로?쿼리`=로컬 콜백 서버로 GET, `U:`=화면의 인증 URL에서 state를 뽑아 `/login 코드#state` 붙여넣기,
# 그 밖의 글=입력 후 엔터.
SCENARIOS = [
    ("logout-empty", None, ["T:/logout", "K:Enter", "S:"]),
    ("login-selector", None, ["T:/login", "K:Enter", "W:1.5", "S:", "K:DOWN,DOWN", "S:", "T:oll", "W:0.5", "S:", "K:Escape", "S:"]),
    ("login-unknown", None, ["T:/login nope", "K:Enter", "S:", "T:/login nope --manual", "K:Enter", "S:", "T:/login", "K:Enter", "K:Escape", "T:/login xai --manual", "K:Enter", "S:"]),
    ("login-anthropic-paste", None, ["T:/login anthropic", "K:Enter", "W:1.5", "S:", "T:/login", "K:Enter", "S:", "T:/login CODE123", "K:Enter", "W:2", "S:"]),
    ("login-anthropic-callback", None, ["T:/login anthropic", "K:Enter", "W:1.5", "H:/callback?code=CB1&state=STATE", "W:2", "S:"]),
    ("login-anthropic-manual", None, ["T:/login anthropic --manual", "K:Enter", "W:1.5", "S:", "T:/login MANUALCODE", "K:Enter", "W:2", "S:"]),
    ("login-no-pending", None, ["T:/login someurl", "K:Enter", "S:"]),
    ("logout-selector", "anthropic-1", ["T:/logout", "K:Enter", "W:1.5", "S:", "K:Enter", "W:1.5", "S:"]),
    ("logout-arg", "anthropic-2", ["T:/logout anthropic", "K:Enter", "W:1.5", "S:", "K:Enter", "W:1", "S:", "K:Escape", "S:"]),
    ("login-account", "anthropic-2", ["T:/login anthropic", "K:Enter", "W:1.5", "S:", "K:Enter", "W:1", "S:"]),
]


GOAL = [
    ("goal-show-none", None, ["T:/goal show", "K:Enter", "S:", "T:/goal pause", "K:Enter", "S:", "T:/goal resume", "K:Enter", "S:", "T:/goal drop", "K:Enter", "S:"]),
    ("goal-editor", None, ["T:/goal", "K:Enter", "S:", "T:목표 하나", "S:", "K:Escape", "S:"]),
    ("goal-start", None, ["/goal 느린 목표", "W:1.5", "K:Escape", "W:2", "S:", "T:/goal show", "K:Enter", "S:", "T:/goal", "K:Enter", "S:", "K:Escape", "S:"]),
    ("goal-menu-pause-resume", None, ["/goal 느린 목표", "W:1.5", "K:Escape", "W:2", "T:/goal", "K:Enter", "K:Down", "K:Enter", "W:1", "S:", "T:/goal", "K:Enter", "S:", "K:Enter", "W:1.5", "K:Escape", "W:2", "S:", "T:/goal show", "K:Enter", "S:"]),
    ("goal-drop", None, ["/goal 느린 목표", "W:1.5", "K:Escape", "W:2", "T:/goal drop", "K:Enter", "S:", "K:Down", "K:Enter", "S:", "T:/goal drop", "K:Enter", "K:Enter", "S:", "T:/goal show", "K:Enter", "S:"]),
    ("goal-set-replace", None, ["/goal set 느린 첫째 목표", "W:1.5", "K:Escape", "W:2", "T:/goal set 느린 둘째 목표", "K:Enter", "W:1.5", "K:Escape", "W:2", "S:", "T:/goal 느린 셋째", "K:Enter", "S:"]),
]
CONTEXT = [
    ("context-fresh", None, ["T:/context", "K:Enter", "W:1.5", "S:"]),
    ("context-after-chat", None, ["안녕", "W:1", "T:/context", "K:Enter", "W:1.5", "S:", "긴글 40", "W:1.5", "T:/context", "K:Enter", "W:1.5", "S:"]),
]
BTW = [
    ("btw-usage", None, ["T:/btw", "K:Enter", "S:", "T:/btw-handoff", "K:Enter", "S:"]),
    ("btw-ask", None, ["T:/btw 곁질문 하나", "K:Enter", "W:2.5", "S:", "T:후속 질문", "K:Enter", "W:2.5", "S:", "T:/btw 또", "K:Enter", "S:", "K:Escape", "W:1", "S:"]),
    ("btw-slow-esc", None, ["T:/btw 느린 곁질문", "K:Enter", "W:1.5", "S:", "K:Escape", "W:1", "S:"]),
    ("btw-handoff", None, ["T:/btw 곁질문 하나", "K:Enter", "W:2.5", "T:/btw-handoff x", "K:Enter", "S:", "T:/btw-handoff", "K:Enter", "W:3", "S:", "T:/btw-handoff", "K:Enter", "S:"]),
    ("btw-handoff-twice", None, ["T:/btw 하나", "K:Enter", "W:2.5", "T:둘째", "K:Enter", "W:2.5", "T:/btw-handoff", "K:Enter", "W:3", "S:"]),
    ("btw-after-chat", None, ["안녕", "W:1.5", "T:/btw 본 대화를 봤나", "K:Enter", "W:2.5", "S:", "K:C-c", "W:1", "S:"]),
]
GROUPS = {"login": SCENARIOS, "goal": GOAL, "context": CONTEXT, "btw": BTW}


def seed_db(path, rows):
    db = sqlite3.connect(path)
    db.executescript(SCHEMA)
    for provider, cred, ident in rows:
        db.execute("INSERT INTO auth_credentials (provider, credential_type, data, identity_key) VALUES (?, 'oauth', ?, ?)", (provider, json.dumps(cred, separators=(",", ":")), ident))
    db.commit()
    db.close()


def read_rows(home):
    path = home + "/agent/agent.db"
    if not os.path.exists(path):
        return []
    db = sqlite3.connect(path)
    try:
        rows = db.execute("SELECT provider, credential_type, data, disabled_cause, identity_key, revision FROM auth_credentials ORDER BY id").fetchall()
    except sqlite3.Error:
        rows = []
    db.close()
    out = []
    for provider, ctype, data, cause, ident, rev in rows:
        obj = json.loads(data)
        if isinstance(obj.get("expires"), (int, float)) and obj["expires"] < FRESH - 1:
            obj["expires"] = "<now+%ds>" % round((obj["expires"] - time.time() * 1000) / 1000 / 600 * 600)
        # 키 차례·revision은 원본이 시작·검증 중 사용량 조회 등으로 따로 건드려 비교에서 뺀다(로그인·로그아웃 결과와 무관).
        out.append({"provider": provider, "type": ctype, "data": obj, "cause": cause, "identity": ident})
    return out


def side_effects(home, mocklog):
    """세션 파일의 항목 종류·핵심 필드와 모의 모델이 받은 요청(마지막 사용자 말·역할 열·도구 이름)."""
    import glob
    entries = []
    for f in sorted(glob.glob(home + "/agent/sessions/**/*.jsonl", recursive=True)):
        for line in open(f):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get("type") in ("session", "model_change", "thinking_level_change"):
                continue
            keep = {"type": e.get("type")}
            for k in ("mode", "customType", "data", "display", "label", "name"):
                if k in e:
                    keep[k] = e[k]
            if e.get("type") == "custom_message":
                c = e.get("content")
                keep["text"] = re.sub(r"[0-9a-f]{16}", "<n>", c if isinstance(c, str) else json.dumps(c, ensure_ascii=False))
                keep["details"] = e.get("details")
            if e.get("type") == "message":
                m = e.get("message", {})
                keep["role"] = m.get("role")
                c = m.get("content")
                keep["text"] = re.sub(r"(조각\d+ ?)+", "조각* ", c if isinstance(c, str) else " ".join(b.get("text", "") for b in c or [] if isinstance(b, dict)))[:200]
            if e.get("type") == "mode_change":
                g = (keep.get("data") or {}).get("goal") or {}
                keep["data"] = {"status": g.get("status"), "objective": g.get("objective"), "enabled": (keep.get("data") or {}).get("enabled")}
            elif e.get("type") == "custom":
                keep.pop("data", None)
            entries.append(keep)
    reqs_ = []
    for line in open(mocklog):
        r = json.loads(line)
        reqs_.append({"said": re.sub(r"[0-9a-f]{16}", "<n>", r.get("said") or ""), "roles": r.get("roles"), "tools": sorted(r.get("tools") or [])})
    return {"session": entries, "model": reqs_}


def run(label, exe, seed, steps):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mocklog = f"{TMP}/mock-{label}.jsonl"
    open(mocklog, "w").close()
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT), mocklog], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    os.environ.update({"HTTPS_PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NODE_TLS_REJECT_UNAUTHORIZED": "0"})
    s = P.Session(label, exe, 110, 60)
    if seed:
        seed_db(s.home + "/agent/agent.db", SEEDS[seed])
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(1.0)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("H:"):
                state = re.search(r"state=([0-9a-f]{32})", re.sub(r"\s+", "", P.tm("capture-pane", "-p", "-J", "-t", s.target)))
                path = step[2:].replace("STATE", state.group(1) if state else "")
                subprocess.run(["curl", "-s", "-o", "/dev/null", "--max-time", "5", "http://127.0.0.1:54545" + path])
                time.sleep(0.5)
            elif step.startswith("S:"):
                caps.append(s.cap(True))
            else:
                s.text(step)
                time.sleep(1.0)
                s.keys("Enter")
                s.settle(1.2)
        s.keys("C-c")
        time.sleep(0.15)
        s.keys("C-c")
        for _ in range(60):
            if not s.alive():
                break
            time.sleep(0.1)
    finally:
        s.kill()
        mock.kill()
    return caps, read_rows(s.home), side_effects(s.home, mocklog), [r["host"] + r["path"] for r in reqs if "oauth/token" in r["path"] or "oauth2/token" in r["path"] or "well-known" in r["path"]]


def norm(cap):
    if os.environ.get("RAW"):
        return [ANSI.sub("", l).rstrip() for l in cap.split("\n")]
    keep = []
    for l in cap.split("\n"):
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        l = re.sub(r"(state|code_challenge)=[A-Za-z0-9_-]+", r"\1=<x>", l)
        l = re.sub(r"(?<![0-9a-f])[0-9a-f]{16,32}(?![0-9a-f])", "<h>", l)  # 줄바꿈으로 갈린 state의 꼬리
        l = re.sub(r"tuiprobe-(orig|rust)", "tuiprobe-X", l)
        l = re.sub(r"\d+(\.\d+)?s\b", "Ns", l)
        l = re.sub(r"(조각\d+ ?)+", "조각* ", l)
        l = re.sub(r"Tokens used: [0-9,]+", "Tokens used: N", l)
        keep.append(l.rstrip())
    while keep and not ANSI.sub("", keep[-1]).strip():
        keep.pop()
    return [l for l in keep if ANSI.sub("", l).strip()]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--group", default="login", choices=sorted(GROUPS))
    ap.add_argument("--only", default="")
    ap.add_argument("--show", choices=["orig", "rust"], help="그 쪽 하나만 돌려 정규화한 화면을 그대로 낸다(탐색용)")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    start_servers()
    total = good = 0
    for name, seed, steps in GROUPS[a.group]:
        if only and name not in only:
            continue
        if a.show:
            reqs.clear()
            caps, rows, side, rq = run(a.show, a.orig if a.show == "orig" else a.gjcn, seed, steps)
            for i, c in enumerate(caps):
                print(f"===== {name} 화면 {i}")
                print("\n".join(ANSI.sub("", l) for l in norm(c)))
            print("행:", json.dumps(rows, ensure_ascii=False), "\n요청:", rq, "\n부수효과:", json.dumps(side, ensure_ascii=False))
            continue
        reqs.clear()
        oc, orow, oside, oreq = run("orig", a.orig, seed, steps)
        reqs.clear()
        rc, rrow, rside, rreq = run("rust", a.gjcn, seed, steps)
        screens = [norm(x) == norm(y) for x, y in zip(oc, rc)]
        rows_ok = orow == rrow
        reqs_ok = oreq == rreq
        side_ok = oside == rside
        total += len(screens) + 3
        good += sum(screens) + rows_ok + reqs_ok + side_ok
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} agent.db {'일치' if rows_ok else '불일치'} 요청 {'일치' if reqs_ok else '불일치'} 세션·모델요청 {'일치' if side_ok else '불일치'}")
        for i, ok in enumerate(screens):
            if not ok:
                import difflib
                d = [l for l in difflib.unified_diff(norm(oc[i]), norm(rc[i]), lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                print(f"  [화면 {i}]")
                for l in d[:8]:
                    print("   ", repr(l[:170]))
        if not rows_ok:
            print("   orig:", json.dumps(orow, ensure_ascii=False))
            print("   rust:", json.dumps(rrow, ensure_ascii=False))
        if not side_ok:
            import difflib
            fl = lambda d: [json.dumps(x, ensure_ascii=False) for x in d["session"]] + ["REQ " + json.dumps(x, ensure_ascii=False) for x in d["model"]]
            print("\n".join("   " + l[:240] for l in difflib.unified_diff(fl(oside), fl(rside), "orig", "rust", lineterm="", n=1)))
        if not reqs_ok:
            print("   orig 요청:", oreq, "\n   rust 요청:", rreq)
    print(f"합계 일치 {good}/{total}")


if __name__ == "__main__":
    main()
