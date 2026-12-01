#!/usr/bin/env python3
"""OAuth 사용량 기반 자격 순위 대조(원본 `AuthStorage.#rankOAuthSelections`·`#tryOAuthCredential`, `auth-storage.ts` 6134·6847).

모의 Anthropic 서버(`providers.anthropic.baseUrl` 덮어쓰기)가 `/api/oauth/usage`·`/api/oauth/profile`·`/v1/messages` 요청을
토큰과 함께 적어 두고, 장면마다 토큰별 사용량 응답을 돌려준다. 자격 행은 `agent.db`에 OAuth로 넣는다.
비교: 종료 코드, 요청 기록(경로·토큰), 정규화한 json 이벤트.

  python3 -B parity/usage_rank_probe.py [--only a,b] [-v]
"""
import calendar, json, os, re, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.environ.get("ORIG_BIN", f"{ROOT}/.orig/gjc-0.20.0")
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19451
STATE = {"usage": {}, "log": [], "plan": []}
LOCK = threading.Lock()


def ev(kind, body):
    return f"event: {kind}\ndata: {json.dumps(body, ensure_ascii=False)}\n\n"


OK = "".join(
    [
        ev("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 5, "output_tokens": 0}}}),
        ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        ev("message_stop", {"type": "message_stop"}),
    ]
).encode()
RATE = json.dumps({"type": "error", "error": {"type": "rate_limit_error", "message": "Rate limited"}}).encode()


def iso(offset_s):
    return time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(time.time() + offset_s))


def bucket(util, reset_s=3600):
    return {"utilization": util, "resets_at": iso(reset_s)}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, status, data, ctype="application/json", headers=None):
        self.send_response(status)
        self.send_header("content-type", ctype)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def token(self):
        return self.headers.get("authorization", "").removeprefix("Bearer ") or self.headers.get("x-api-key", "")

    def do_GET(self):
        tok = self.token()
        path = self.path.split("?")[0]
        with LOCK:
            acct = self.headers.get("chatgpt-account-id")
            STATE["log"].append(f"GET {path} {tok}" + (f" acct={acct}" if acct else ""))
            spec = STATE["usage"].get(tok)
        if path.endswith("/wham/usage"):
            # openai-codex 사용량(`tui_usage_probe`의 codex 장면).
            if isinstance(spec, int):
                return self.send(spec, b'{"error":"x"}')
            return self.send(200, json.dumps(spec or {}).encode())
        if path.endswith("/api/oauth/usage"):
            if isinstance(spec, int):
                return self.send(spec, b'{"error":"x"}')
            return self.send(200, json.dumps(spec or {}).encode(), headers={"anthropic-organization-id": f"org-{tok[-1]}"})
        if path.endswith("/api/oauth/profile"):
            return self.send(200, json.dumps({"account": {"uuid": f"uuid-{tok[-1]}", "email": f"{tok[-1]}@p.q"}}).encode())
        return self.send(200, b'{"object":"list","data":[]}')

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", "0")))
        tok = self.token()
        with LOCK:
            STATE["log"].append(f"POST {self.path.split('?')[0]} {tok}")
            step = STATE["plan"].pop(0) if STATE["plan"] else "ok"
        if step == "429":
            return self.send(429, RATE, headers={"retry-after": "0"})
        return self.send(200, OK, "text/event-stream")


MODELS = """providers:
  anthropic:
    baseUrl: http://127.0.0.1:{port}
"""

SCHEMA = (
    "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
    "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);"
    "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
)


def rows(names, email=True):
    exp = int((time.time() + 86400) * 1000)
    out = []
    for c in names:
        d = {"type": "oauth", "access": f"sk-ant-oat01-{c}", "refresh": f"r-{c}", "expires": exp}
        if email:
            d["email"] = f"{c}@b.c"
            d["accountId"] = f"acc-{c}"
        out.append(d)
    return out


def usage(five=None, seven=None, five_reset=3600, seven_reset=86400 * 3, opus=None, sonnet=None):
    body = {}
    if five is not None:
        body["five_hour"] = bucket(five, five_reset)
    if seven is not None:
        body["seven_day"] = bucket(seven, seven_reset)
    if opus is not None:
        body["seven_day_opus"] = bucket(opus, seven_reset)
    if sonnet is not None:
        body["seven_day_sonnet"] = bucket(sonnet, seven_reset)
    return body


def limit(lid, label, wid, wlabel, dur, b, tier=None, shared=None):
    used = min(max(b["utilization"], 0), 100)
    frac = used / 100
    scope = {"provider": "anthropic", "windowId": wid}
    if tier:
        scope["tier"] = tier
    if shared:
        scope["shared"] = True
    reset = calendar.timegm(time.strptime(b["resets_at"], "%Y-%m-%dT%H:%M:%S.000Z")) * 1000
    return {
        "id": lid, "label": label, "scope": scope,
        "window": {"id": wid, "label": wlabel, "durationMs": dur, "resetsAt": reset},
        "amount": {"used": used, "limit": 100, "remaining": max(0, 100 - used), "usedFraction": frac, "remainingFraction": max(0, 1 - frac), "unit": "percent"},
        "status": "exhausted" if frac >= 1 else "warning" if frac >= 0.9 else "ok",
    }


H5, D7 = 5 * 3600 * 1000, 7 * 86400 * 1000


def report(body):
    out = []
    if "five_hour" in body:
        out.append(limit("anthropic:5h", "Claude 5 Hour", "5h", "5 Hour", H5, body["five_hour"], shared=True))
    if "seven_day" in body:
        out.append(limit("anthropic:7d", "Claude 7 Day", "7d", "7 Day", D7, body["seven_day"], shared=True))
    if "seven_day_opus" in body:
        out.append(limit("anthropic:7d:opus", "Claude 7 Day (Opus)", "7d", "7 Day", D7, body["seven_day_opus"], tier="opus"))
    if "seven_day_sonnet" in body:
        out.append(limit("anthropic:7d:sonnet", "Claude 7 Day (Sonnet)", "7d", "7 Day", D7, body["seven_day_sonnet"], tier="sonnet"))
    return {"provider": "anthropic", "fetchedAt": int(time.time() * 1000) - 1000, "limits": out, "metadata": {"endpoint": "x"}}


SECRET = {"a": "5794708f85de3bcf", "b": "bfa3d5c15ba55ebb"}


def cache_rows(names, spec, ident):
    now = int(time.time() * 1000)
    sql = ""
    for c in names:
        v = spec.get(c)
        if v is None or isinstance(v, int):
            continue
        identity = f"oauth|account:acc-{c}|email:{c}@b.c" if ident else f"oauth|secret:{SECRET[c]}"
        key = f"usage_cache:report:anthropic:http://127.0.0.1:{PORT}:{identity}"
        if v == "null":
            payload, exp = None, now + 600_000
        elif isinstance(v, tuple) and v[0] == "stale":
            payload, exp = report(v[1]), now - 1000
        else:
            payload, exp = report(v), now + 300_000
        val = json.dumps({"value": payload, "expiresAt": exp})
        sql += "INSERT INTO cache(key, value, expires_at) VALUES ('{}','{}',{});".format(key, val.replace("'", "''"), (now + 86400_000) // 1000)
    return sql


T = "sk-ant-oat01-"
SID = ["--provider-session-id", "probe-session-1"]
# 이름 → (행 이름, 토큰 끝 글자 → 사용량(dict) 또는 상태 코드, 추가 인수, 응답 차례, 행에 신원 넣기)
SCENES = {
    "rank2": ("ab", {"a": usage(80, 50), "b": usage(10, 10)}, SID, [], True),
    "rank2nosid": ("ab", {"a": usage(80, 50), "b": usage(10, 10)}, [], [], True),
    "rank3": ("abc", {"a": usage(40, 70), "b": usage(5, 20), "c": usage(90, 10)}, SID, [], True),
    "exhausted": ("ab", {"a": usage(0, 0), "b": usage(100, 30)}, SID, [], True),
    "exhausted2": ("ab", {"a": usage(100, 30), "b": usage(90, 90)}, SID, [], True),
    "allexhausted": ("ab", {"a": usage(100, 30, 7200), "b": usage(100, 30, 3600)}, SID, [], True),
    "nocache": ("ab", {"a": 500, "b": usage(30, 30)}, SID, [], True),
    "equal": ("ab", {"a": usage(20, 20), "b": usage(20, 20)}, SID, [], True),
    "empty": ("ab", {"a": {}, "b": usage(50, 50)}, SID, [], True),
    "noident": ("ab", {"a": usage(70, 70), "b": usage(10, 10)}, SID, [], False),
    "single": ("a", {"a": usage(100, 100)}, SID, [], True),
    "pinned": ("ab", {"a": usage(100, 40), "b": usage(10, 10)}, SID + ["--credential", "anthropic/id:1"], [], True),
    "prefer": ("ab", {"a": usage(80, 80), "b": usage(10, 10)}, SID + ["--prefer-credential", "anthropic/id:1"], [], True),
    "preferexh": ("ab", {"a": usage(100, 80), "b": usage(10, 10)}, SID + ["--prefer-credential", "anthropic/id:1"], [], True),
    "pinexh": ("ab", {"a": usage(10, 10), "b": usage(100, 10)}, SID + ["--credential", "anthropic/id:2"], [], True),
    "opusonly": ("ab", {"a": usage(10, 10, opus=100), "b": usage(50, 50)}, SID, [], True),
    "sonnetexh": ("ab", {"a": usage(10, 10, sonnet=100), "b": usage(50, 50)}, SID, [], True),
    "nullcache": ("ab", {"a": "null", "b": usage(50, 50)}, SID, [], True),
    "stale": ("ab", {"a": ("stale", usage(0, 0)), "b": usage(50, 50)}, SID, [], True),
    "earliest": ("ab", {"a": usage(10, 10, 7200, 86400 * 5), "b": usage(60, 60, 600, 86400)}, SID, [], True, "auth:\n  credentialRankingMode: earliest-reset\n"),
    "drain": ("ab", {"a": usage(30, 30, 60, 86400 * 6), "b": usage(30, 30, 4 * 3600, 3600)}, SID, [], True),
    "rotate429": ("ab", {"a": usage(10, 10), "b": usage(50, 50)}, SID, ["429"], True),
}


def norm_event(e):
    t = e.get("type")
    if t in ("auto_retry_start", "auto_retry_end", "notice"):
        return e
    if t == "message_end" and e.get("message", {}).get("role") == "assistant":
        m = e["message"]
        return {"type": t, "stopReason": m.get("stopReason"), "errorMessage": m.get("errorMessage")}
    if t == "agent_end":
        return {"type": t, "n": len(e.get("messages", []))}
    return None


ISO = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z")


def run(binary, label, name):
    names, spec, extra, plan, ident, *more = SCENES[name]
    cfg = more[0] if more else ""
    base = f"/tmp/usagerank-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  requestMaxRetries: 0\n" + cfg)
    sql = SCHEMA + "".join(
        "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('anthropic','oauth','{}');".format(json.dumps(d).replace("'", "''")) for d in rows(names, ident)
    )
    sql += cache_rows(names, spec, ident)
    subprocess.run(["sqlite3", f"{agent}/agent.db", sql], check=True)
    with LOCK:
        STATE["usage"] = {T + k: v for k, v in spec.items()}
        STATE["log"] = []
        STATE["plan"] = list(plan)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    cmd = [binary, "-p", "--mode", "json", "--no-session", "--no-tools", "--model", "anthropic/claude-sonnet-4-5", *extra, "hi"]
    p = subprocess.run(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    # 백그라운드 모델 목록 새로 고침(`GET /models`)은 끝나기 전에 나갈 수도 있어 뺀다.
    log = [l.replace(T, "") for l in STATE["log"] if not l.startswith("GET /models")]
    out = {"exit": p.returncode, "log": log}
    evs = []
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        n = norm_event(e)
        if n is not None:
            evs.append(json.loads(ISO.sub("<ISO>", json.dumps(n, ensure_ascii=False))))
    out["events"] = evs
    if p.returncode:
        out["stderr"] = ISO.sub("<ISO>", p.stderr.decode(errors="replace"))[-600:]
    try:
        cache = subprocess.run(["sqlite3", "-readonly", f"{agent}/agent.db", "SELECT key FROM cache WHERE key LIKE 'usage_cache:%' ORDER BY key"], capture_output=True, text=True).stdout
    except Exception:
        cache = ""
    out["cache"] = cache.replace(T, "").splitlines()
    return out


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    bins = [("orig", ORIG)] if "--orig-only" in sys.argv else [("orig", ORIG), ("rust", RUST)]
    ok = total = 0
    for name in SCENES:
        if only and name not in only:
            continue
        res = [run(b, l, name) for l, b in bins]
        if len(res) == 1:
            print(name, json.dumps(res[0], ensure_ascii=False), flush=True)
            continue
        a, b = res
        same = a == b
        total += 1
        ok += same
        print(f"{name}: {'같음' if same else '다름'}", flush=True)
        if not same or verbose:
            print("   orig", json.dumps(a, ensure_ascii=False))
            print("   rust", json.dumps(b, ensure_ascii=False))
    if total:
        print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
