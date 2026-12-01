#!/usr/bin/env python3
"""사용량 공급자 대조(kimi-code·google-gemini-cli·google-antigravity·zai·github-copilot·grok-build).

원본 기본 사용량 공급자 8개 중 anthropic·openai-codex를 뺀 6개를 모의 끝점(127.0.0.1:19461)으로 비교한다.
공급자마다 models.yml에서 `baseUrl`을 모의 서버로 돌리고(grok-build는 허용 주소 밖 재정의를 무시하므로 실제 주소로 가다
죽은 프록시에서 막힌다), `agent.db`에 자격 행을 넣어 대화형으로 띄운다. 비교: 요청 기록(경로·토큰·주요 머리·본문),
`usage_cache:` 보고서(시각 필드 가림), 건강 캐시, `/usage check`·`/usage` 화면.

  TUI_PROBE_SOCK=upprobe usage_providers_probe.py [--only a,b] [--orig-only] [-v]
"""
import json, os, re, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import usage_rank_probe as U

SOCK = os.environ.get("TUI_PROBE_SOCK", "upprobe")
PORT = 19461
STATE = {"spec": {}, "log": []}
LOCK = threading.Lock()


def iso(offset_s):
    return U.iso(offset_s)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, status, data, ctype="application/json"):
        if isinstance(data, (dict, list)):
            data = json.dumps(data).encode()
        elif isinstance(data, str):
            data = data.encode()
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def answer(self, method):
        body = self.rfile.read(int(self.headers.get("content-length", "0") or 0)).decode(errors="replace")
        path = self.path
        auth = self.headers.get("authorization", "")
        tok = auth.removeprefix("Bearer ")
        if path.startswith("/v1/messages"):
            with LOCK:
                STATE["log"].append(f"POST /v1/messages {self.headers.get('x-api-key', '')}")
            return self.send(200, U.OK, "text/event-stream")
        if path.startswith("/models") or path.startswith("/v1/models"):
            return self.send(200, {"object": "list", "data": []})
        shown = re.sub(r"(startTime|endTime)=[^&]*", r"\1=T", path)
        heads = {k: self.headers.get(k) for k in ("user-agent", "x-github-api-version", "client-metadata", "x-xai-token-auth", "accept") if self.headers.get(k)}
        if "kimi" in tok or path.endswith("/usages"):
            heads = {k: v for k, v in heads.items() if k != "user-agent"}
            heads["kimi-headers"] = sorted(k.lower() for k in self.headers.keys() if k.lower().startswith("x-msh"))
        entry = f"{method} {shown} auth={auth}" + (f" body={body}" if body else "") + f" {json.dumps(heads, sort_keys=True)}"
        with LOCK:
            STATE["log"].append(entry)
            spec = STATE["spec"].get((path.split("?")[0], tok))
            if spec is None:
                spec = STATE["spec"].get((path.split("?")[0], None))
        if spec is None:
            return self.send(404, {"error": "not mocked"})
        if isinstance(spec, int):
            return self.send(spec, {"error": "x"})
        if isinstance(spec, tuple):
            return self.send(spec[0], spec[1])
        return self.send(200, spec)

    def do_GET(self):
        self.answer("GET")

    def do_POST(self):
        self.answer("POST")


B = f"http://127.0.0.1:{PORT}"
EXP = lambda: int((time.time() + 86400) * 1000)


def oauth(access, **extra):
    return {"type": "oauth", "access": access, "refresh": f"r-{access}", "expires": EXP(), **extra}


def kimi_body():
    return {"usage": {"limit": 100, "used": 30, "reset_in": 3600},
            "limits": [{"window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"}, "detail": {"limit": 50, "remaining": 10, "resetTime": iso(7200)}},
                       {"name": "Weekly", "window": {"duration": 7, "timeUnit": "TIME_UNIT_DAY"}, "detail": {"used": 3}}]}


def gemini_quota():
    return {"buckets": [{"modelId": "gemini-2.5-pro", "remainingFraction": 0.25, "resetTime": iso(3600 * 20)},
                        {"modelId": "gemini-3-flash", "remainingFraction": 1, "resetTime": iso(3600 * 20)},
                        {"modelId": "custom-x"}]}


def ag_models(summary_fallback=False):
    q = lambda f, h: {"remainingFraction": f, "resetTime": iso(3600 * h)}
    return {"models": {
        "claude-sonnet-4-5": {"quotaInfo": q(0.4, 3)},
        "gpt-oss-120b": {"quotaInfo": q(0.4, 3)},
        "gemini-3-pro-high": {"quotaInfo": q(0.75, 100)},
        "gemini-3-flash": {"quotaInfo": {"resetTime": iso(3600 * 2)}},
        "gemini-3.1-pro-argon": {"quotaInfo": q(0.75, 100)},
        "tab_flash_lite": {"quotaInfo": q(0.1, 1)},
        "internal-x": {"isInternal": True, "quotaInfo": q(0.5, 1)},
        "custom-tiered": {"quotaInfoByTier": {"free": {"remainingFraction": 0.05, "resetTime": iso(3600), "windowId": "Daily"}}},
    }}


def ag_summary():
    return {"groups": [
        {"displayName": "Claude and GPT", "buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.5, "resetTime": iso(3600 * 4)},
                                                       {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.9, "resetTime": iso(86400 * 5)}]},
        {"displayName": "Gemini", "buckets": [{"bucketId": "gemini-weekly", "remainingFraction": 0.2, "resetTime": iso(86400 * 3)}]},
    ]}


def zai_quota():
    return {"success": True, "data": {"limits": [
        {"type": "TOKENS_LIMIT", "usage": 1000000, "currentValue": 950000, "remaining": 50000, "percentage": 95, "nextResetTime": int(time.time() + 86400 * 2)},
        {"type": "TIME_LIMIT", "usage": 4000, "currentValue": 100, "nextResetTime": int(time.time() * 1000) + 3600_000},
        {"type": "OTHER"}]}}


def copilot_user():
    return {"copilot_plan": "individual", "quota_reset_date": time.strftime("%Y-%m-%d", time.gmtime(time.time() + 86400 * 10)),
            "quota_snapshots": {"premium_interactions": {"entitlement": 300, "remaining": 30, "percent_remaining": 10, "unlimited": False, "overage_count": 2},
                                "chat": {"entitlement": 0, "remaining": 0, "percent_remaining": 100, "unlimited": True},
                                "completions": {"entitlement": 2000, "remaining": 2000, "percent_remaining": 100, "unlimited": False}}}


def copilot_billing():
    return {"timePeriod": {"year": 2026, "month": 11}, "user": "octo",
            "usageItems": [{"sku": "Copilot Premium Request", "model": "gpt-5", "grossQuantity": 12, "limit": 300},
                           {"sku": "Copilot Premium Request", "model": "claude", "grossQuantity": 0, "limit": 0}]}


MODELS_YML = f"""providers:
  anthropic:
    baseUrl: {B}
    apiKey: sk-mock
  kimi-code:
    baseUrl: {B}/coding/v1
  google-gemini-cli:
    baseUrl: {B}
  google-antigravity:
    baseUrl: {B}
  zai:
    baseUrl: {B}/api/coding/paas/v4
  github-copilot:
    baseUrl: {B}
"""

# 장면 → (자격 행 [(공급자, 종류, 자료)], 모의 응답 {(경로, 토큰|None): 본문|상태|(상태, 본문)}, 추가 환경)
SCENES = {
    "kimi": ([("kimi-code", "oauth", oauth("kimi-a", accountId="acct-k"))],
             {("/coding/v1/usages", "kimi-a"): kimi_body()}, {}),
    "kimifail": ([("kimi-code", "oauth", oauth("kimi-a")), ("kimi-code", "oauth", oauth("kimi-b"))],
                 {("/coding/v1/usages", "kimi-a"): 500, ("/coding/v1/usages", "kimi-b"): {"usage": {"name": "x"}}}, {}),
    "gemini": ([("google-gemini-cli", "oauth", oauth("gm-a", projectId="proj-a", email="g@a.b")), ("google-gemini-cli", "oauth", oauth("gm-b"))],
               {("/v1internal:loadCodeAssist", "gm-a"): {"currentTier": {"id": "standard-tier", "name": "Standard"}},
                ("/v1internal:loadCodeAssist", "gm-b"): {"cloudaicompanionProject": {"id": "proj-b"}},
                ("/v1internal:retrieveUserQuota", "gm-a"): gemini_quota(),
                ("/v1internal:retrieveUserQuota", "gm-b"): 403}, {}),
    "geminibad": ([("google-gemini-cli", "oauth", oauth("gm-a", projectId="proj-a"))],
                  {("/v1internal:loadCodeAssist", "gm-a"): 500, ("/v1internal:retrieveUserQuota", "gm-a"): (200, "not json")}, {}),
    "antigravity": ([("google-antigravity", "oauth", oauth("ag-a", projectId="proj-ag", email="ag@a.b"))],
                    {("/v1internal:fetchAvailableModels", "ag-a"): ag_models(), ("/v1internal:retrieveUserQuotaSummary", "ag-a"): ag_summary()}, {}),
    "agnosummary": ([("google-antigravity", "oauth", oauth("ag-a", projectId="proj-ag"))],
                    {("/v1internal:fetchAvailableModels", "ag-a"): ag_models(), ("/v1internal:retrieveUserQuotaSummary", "ag-a"): 500}, {}),
    "agnoproject": ([("google-antigravity", "oauth", oauth("ag-a")), ("google-antigravity", "api_key", {"type": "api_key", "key": "ag-key"})], {}, {}),
    "zai": ([("zai", "api_key", {"type": "api_key", "key": "zai-key"})],
            {("/api/monitor/usage/quota/limit", None): zai_quota(), ("/api/monitor/usage/model-usage", None): {"data": {"total": 5}}}, {}),
    "zaienv": ([], {("/api/monitor/usage/quota/limit", None): {"success": False, "code": 1001, "msg": "bad"}}, {"ZAI_API_KEY": "zai-env"}),
    "copilot": ([("github-copilot", "oauth", oauth("gh-a"))],
                {("/copilot_internal/user", "r-gh-a"): copilot_user(), ("/user", "r-gh-a"): {"login": "octo"}}, {}),
    "copilotkey": ([("github-copilot", "api_key", {"type": "api_key", "key": "ghp-key"})],
                   {("/user", "ghp-key"): {"login": "octo"}, ("/users/octo/settings/billing/premium_request/usage", "ghp-key"): copilot_billing()}, {}),
    "copilotkeyfall": ([("github-copilot", "api_key", {"type": "api_key", "key": "ghp-key"})],
                       {("/user", "ghp-key"): {"login": "octo"}, ("/users/octo/settings/billing/premium_request/usage", "ghp-key"): 404,
                        ("/copilot_internal/user", "ghp-key"): copilot_user()}, {}),
    "grok": ([("grok-build", "oauth", oauth("grok-a"))], {}, {}),
}

TIME_KEYS = {"fetchedAt", "resetsAt", "checkedAt", "retainUntil", "expiresAt"}


def mask(v):
    if isinstance(v, dict):
        return {k: ("T" if k in TIME_KEYS and isinstance(v[k], (int, float)) else mask(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [mask(x) for x in v]
    if isinstance(v, str):
        return re.sub(r"resets in \d+h", "resets in Nh", v)
    return v


def dump_cache(agent):
    out = subprocess.run(["sqlite3", "-readonly", "-json", f"{agent}/agent.db", "SELECT key, value FROM cache WHERE key LIKE 'usage_cache:%' OR key LIKE 'account_health:%' ORDER BY key"], capture_output=True, text=True).stdout
    rows = json.loads(out) if out.strip() else []
    res = {}
    for r in rows:
        try:
            v = json.loads(r["value"])
        except ValueError:
            v = r["value"]
        key = re.sub(r"^usage_cache:reports:[0-9a-f]+$", "usage_cache:reports:H", r["key"])
        res[key] = mask(v)
    return res


def tidy(text, work):
    text = text.replace(work, "<work>").replace("release build · GJC Forge ─────────", "dev build · GJC Forge ─────────────")
    text = re.sub(r"upprobe-(orig|rust)", "upprobe-X", text)
    text = re.sub(r"\(\d{1,2}:\d{2} [AP]M\)", "(HH:MM)", text)
    lines = [re.sub(r" +", " ", re.sub(r"\d+(?:\.\d+)?(?=[smhd])", "N", l.rstrip())) for l in text.split("\n")]
    while lines and not lines[-1]:
        lines.pop()
    return lines


def tm(*a):
    return subprocess.run(["tmux", "-L", SOCK, *a], capture_output=True, text=True).stdout


def run(binary, label, name):
    rows, spec, extra_env = SCENES[name]
    base = f"/tmp/upprobe-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS_YML)
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\n  skipLogoAnimation: true\nretry:\n  requestMaxRetries: 0\n")
    sql = U.SCHEMA + "".join(
        "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('{}','{}','{}');".format(p, k, json.dumps(d).replace("'", "''")) for p, k, d in rows
    )
    subprocess.run(["sqlite3", f"{agent}/agent.db", sql], check=True)
    with LOCK:
        STATE["spec"] = spec
        STATE["log"] = []
    env = f"env -i PATH=/usr/bin:/bin HOME={base}/home GJC_CODING_AGENT_DIR={agent} GJC_NOTIFY=off HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 http_proxy=http://127.0.0.1:9 NO_PROXY=127.0.0.1 no_proxy=127.0.0.1 CI=1 TERM=xterm-256color LANG=C.UTF-8"
    env += "".join(f" {k}={v}" for k, v in extra_env.items())
    target = label
    tm("kill-session", "-t", target)
    tm("new-session", "-d", "-s", target, "-x", "110", "-y", "50", "-c", work, f"{env} {binary} --provider-session-id probe-session-1 --model anthropic/claude-sonnet-4-5")
    cap = lambda: tm("capture-pane", "-p", "-t", target)
    end = time.time() + 40
    while time.time() < end and "anthropic" not in cap():
        time.sleep(0.2)
    time.sleep(6)
    start_log = list(STATE["log"])
    shots = {}
    for cmd in ("/usage check", "/usage"):
        before = len(STATE["log"])
        tm("send-keys", "-t", target, "-l", cmd)
        tm("send-keys", "-t", target, "Enter")
        time.sleep(0.5)
        if f"> {cmd}" in cap():
            tm("send-keys", "-t", target, "Enter")
        t0 = time.time()
        time.sleep(2)
        while time.time() - t0 < 60 and f"> {cmd}" in cap():
            time.sleep(0.5)
        time.sleep(3)
        shots[cmd] = tidy(cap(), work)
        shots[cmd + " log"] = sorted(STATE["log"][before:])
    tm("kill-session", "-t", target)
    time.sleep(0.5)
    # 같은 홈에서 `--list-models google`: 구글 특수 공급자 발견 모델(google-antigravity·google-gemini-cli)이 목록에 오르는지.
    before = len(STATE["log"])
    lm_env = dict(x.split("=", 1) for x in env.split()[2:])
    lm = subprocess.run([binary, "--list-models", "google"], cwd=work, env=lm_env, capture_output=True, text=True, timeout=120)
    shots["list-models"] = [l.rstrip() for l in lm.stdout.split("\n")]
    shots["list-models log"] = sorted(STATE["log"][before:])
    return {"startup": sorted(start_log), **shots, "cache": dump_cache(agent)}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    bins = [("orig", U.ORIG)] if "--orig-only" in sys.argv else [("orig", U.ORIG), ("rust", U.RUST)]
    ok = total = 0
    try:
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
    finally:
        subprocess.run(["tmux", "-L", SOCK, "kill-server"], capture_output=True)
        srv.shutdown()
    if total:
        print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
