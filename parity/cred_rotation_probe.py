#!/usr/bin/env python3
"""사용 한도(429·할당량) 뒤 저장 자격 행 회전 대조(원본 `#markFailedCredential`, `agent-session.ts` 29226).

모의 openai-completions 서버가 요청의 Authorization 키를 적어 두고, 장면마다 정한 순서로 429를 돌려준다.
자격 행은 `agent.db`에 넣고 `--provider-session-id`로 세션 해시 시작 행을 고정한다.
비교: 종료 코드, 요청 키 순서, 정규화한 json 이벤트(자동 재시도·메시지 끝 오류), 텍스트 모드 stderr.

  python3 -B parity/cred_rotation_probe.py [--only a,b] [-v]
"""
import json, os, re, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.environ.get("ORIG_BIN", f"{ROOT}/.orig/gjc-0.20.0")
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
PORT = 19441
STATE = {"plan": [], "keys": []}
LOCK = threading.Lock()

OK = (
    'data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"c","choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":null}]}\n\n'
    'data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"c","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11}}\n\n'
    "data: [DONE]\n\n"
).encode()
BODIES = {
    "429": (429, {"error": {"message": "Rate limit reached for requests", "type": "requests", "code": "rate_limit_exceeded"}}, {}),
    "429ra": (429, {"error": {"message": "Rate limit reached for requests", "type": "requests", "code": "rate_limit_exceeded"}}, {"retry-after": "30"}),
    "quota": (429, {"error": {"message": "You exceeded your current quota", "type": "insufficient_quota", "code": "insufficient_quota"}}, {}),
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
        auth = self.headers.get("authorization", "")
        with LOCK:
            STATE["keys"].append(auth.removeprefix("Bearer "))
            step = STATE["plan"].pop(0) if STATE["plan"] else "ok"
        if step == "ok":
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(OK)))
            self.end_headers()
            self.wfile.write(OK)
            return
        status, payload, headers = BODIES[step]
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  cp:
    baseUrl: http://127.0.0.1:{port}/v1
    api: openai-completions
    auth: apiKey
{key_line}    models:
    - id: c
      name: cp-c
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 100000
      maxTokens: 4000
"""

SCHEMA = (
    "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
    "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
)


def api_rows(n):
    return [("api_key", {"type": "api_key", "key": f"sk-row{i}"}) for i in range(1, n + 1)]


def oauth_rows(n):
    exp = int((time.time() + 86400) * 1000)
    return [("oauth", {"type": "oauth", "access": f"tok-{c}", "refresh": "r", "expires": exp, "email": f"{c}@b.c"}) for c in "abc"[:n]]


# 이름 → (자격 행, 응답 차례, 추가 인수, config.yml `retry:` 아래 줄, models.yml 키 줄)
SCENES = {
    "rot429": (api_rows(2), ["429"], [], "", ""),
    "rot429ra": (api_rows(2), ["429ra"], [], "", ""),
    "rotquota": (api_rows(2), ["quota"], [], "", ""),
    "rot3": (api_rows(3), ["429", "429"], [], "", ""),
    "all429": (api_rows(2), ["429", "429", "429"], [], "", ""),
    "allquota": (api_rows(2), ["quota", "quota", "quota"], [], "", ""),
    "single": (api_rows(1), ["429", "429"], [], "", ""),
    "literal": (api_rows(2), ["429", "429"], [], "", "    apiKey: sk-literal\n"),
    "envkey": (api_rows(2), ["429", "429"], [], "", "    apiKeyEnv: CP_PROBE_KEY\n"),
    "apikeyflag": (api_rows(2), ["429", "429"], ["--api-key", "sk-flag"], "", ""),
    "pinned": (api_rows(2), ["429", "429"], ["--credential", "cp/id:1"], "", ""),
    "retryoff": (api_rows(2), ["429", "429"], [], "  enabled: false\n", ""),
    "legacy": (api_rows(2), ["429", "429", "429", "429"], [], "  maxRetries: 2\n  baseDelayMs: 10\n  maxDelayMs: 20\n", ""),
    "oauth2": (oauth_rows(2), ["429"], [], "", ""),
    "oauthall": (oauth_rows(2), ["429", "429", "429"], [], "", ""),
}

ISO = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z")


def norm_event(ev):
    t = ev.get("type")
    if t in ("auto_retry_start", "auto_retry_end"):
        ev = dict(ev)
        return ev
    if t == "message_end" and ev.get("message", {}).get("role") == "assistant":
        m = ev["message"]
        return {"type": t, "stopReason": m.get("stopReason"), "errorMessage": m.get("errorMessage"), "text": [c.get("text") for c in m.get("content", []) if c.get("type") == "text"]}
    if t == "agent_end":
        return {"type": t, "stopReason": ev.get("stopReason"), "n": len(ev.get("messages", [])), "err": [m.get("errorMessage") for m in ev.get("messages", []) if m.get("role") == "assistant"]}
    if t == "notice":
        return ev
    return None


def mask(text):
    return ISO.sub("<ISO>", text) if isinstance(text, str) else text


def run(binary, label, name, mode):
    rows, plan, extra, cfg, key_line = SCENES[name]
    base = f"/tmp/credrot-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT, key_line=key_line or "    apiKeyEnv: CP_KEY_UNSET\n"))
    # SDK 요청 재시도(기본 5회, 0.5~8초)는 끈다: 세션 재시도와 자격 회전만 본다.
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  requestMaxRetries: 0\n" + cfg)
    sql = SCHEMA + "".join(
        "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('cp','{}','{}');".format(k, json.dumps(d).replace("'", "''")) for k, d in rows
    )
    subprocess.run(["sqlite3", f"{agent}/agent.db", sql], check=True)
    with LOCK:
        STATE["plan"] = list(plan)
        STATE["keys"] = []
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", "CP_PROBE_KEY": "sk-env"}
    cmd = [binary, "-p", "--mode", mode, "--no-session", "--provider-session-id", "probe-session-1", "--model", "cp/c", *extra, "hi"]
    p = subprocess.run(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    out = {"exit": p.returncode, "keys": list(STATE["keys"])}
    if mode == "json":
        evs = []
        for line in p.stdout.decode(errors="replace").splitlines():
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            n = norm_event(ev)
            # 설정한 재시도 간격은 지터(0~기준값)라 값을 가린다. 자격을 옮긴 재시도의 0은 그대로 본다.
            if n is not None and n.get("type") == "auto_retry_start" and "baseDelayMs" in cfg and n.get("attempt", 0) > 1:
                n["delayMs"] = "<지터>"
            if n is not None:
                evs.append(json.loads(mask(json.dumps(n, ensure_ascii=False))))
        out["events"] = evs
    else:
        out["stdout"] = mask(p.stdout.decode(errors="replace"))
        out["stderr"] = mask(p.stderr.decode(errors="replace"))
    return out


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    ok = total = 0
    for name in SCENES:
        if only and name not in only:
            continue
        for mode in ("json", "text"):
            a, b = run(ORIG, "orig", name, mode), run(RUST, "rust", name, mode)
            same = a == b
            total += 1
            ok += same
            print(f"{name}/{mode}: {'같음' if same else '다름'}", flush=True)
            if not same or verbose:
                print("   orig", json.dumps(a, ensure_ascii=False))
                print("   rust", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
