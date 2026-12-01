#!/usr/bin/env python3
"""대화형(TUI) 사용량 조회 대조: 원본은 대화형·ACP에서 사용량 끝점을 실제로 두드린다(`usageProbeMode: network`).
상태 머리의 백그라운드 새로 고침(`refreshUsageInBackground`, 5분)·자격 선택 순위(`#rankOAuthSelections`)가 `cache` 표에 보고서를 남긴다.

모의 Anthropic 서버(`usage_rank_probe.H`)에 OAuth 행 둘을 두고 대화형으로 한 번 묻는다. 비교: 요청 기록(경로·토큰, 차례 무시 집합과
메시지 요청 토큰), 남은 `usage_cache:` 행(키·값 모양·만료 구간).

  TUI_PROBE_SOCK=tuprobe tui_usage_probe.py [--only a,b] [--orig-only] [-v]
"""
import json, os, re, shutil, subprocess, sys, threading, time
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import usage_rank_probe as U

ROOT = U.ROOT
SOCK = os.environ.get("TUI_PROBE_SOCK", "tuprobe")
PORT = U.PORT


def tm(*a):
    return subprocess.run(["tmux", "-L", SOCK, *a], capture_output=True, text=True).stdout


def cx(p, s, extra=False, plan="plus", reached=False):
    """openai-codex `wham/usage` 본문: 5시간 주 창(남은 초)·7일 보조 창(절대 초기화 시각), 선택적으로 Spark 추가 한도."""
    body = {"plan_type": plan, "rate_limit": {"allowed": not reached, "limit_reached": reached,
            "primary_window": {"used_percent": p, "limit_window_seconds": 18000, "reset_after_seconds": 3000},
            "secondary_window": {"used_percent": s, "limit_window_seconds": 604800, "reset_at": int(time.time()) + 86400 * 2}}}
    if extra:
        body["additional_rate_limits"] = [
            {"limit_name": "GPT-5.3-Codex-Spark", "metered_feature": "codex_bengalfox", "rate_limit": {"allowed": True, "limit_reached": False, "primary_window": {"used_percent": 5, "limit_window_seconds": 18000, "reset_after_seconds": 100}}},
            {"limit_name": None, "metered_feature": "codex-fast_mode", "rate_limit": {"primary_window": {"used_percent": 95}}},
        ]
    return body


# codex 장면의 codex 행(토큰 끝 글자 → `wham/usage` 본문 또는 상태 코드).
CODEX = {
    "codex": {"x": cx(20, 40), "y": cx(60, 92, extra=True, plan="pro")},
    "codex401": {"x": 401, "y": cx(100, 50, reached=True)},
    "codexbad": {"x": 500, "y": {"plan_type": "free"}},
}

SCENES = {
    # 이름 → (행 이름, 토큰 끝 글자 → 사용량 또는 상태 코드, 행에 신원 넣기, 미리 넣을 캐시)
    "fetch2": ("ab", {"a": U.usage(80, 50), "b": U.usage(10, 10)}, True, {}),
    "fail": ("ab", {"a": 500, "b": U.usage(30, 30)}, True, {}),
    "auth401": ("ab", {"a": 401, "b": U.usage(30, 30)}, True, {}),
    "noident": ("ab", {"a": U.usage(70, 70), "b": U.usage(10, 10)}, False, {}),
    "cached": ("ab", {"a": U.usage(5, 5), "b": U.usage(10, 10)}, True, {"a": U.usage(90, 90)}),
    "single": ("a", {"a": U.usage(10, 10)}, True, {}),
    "codex": ("ab", {"a": U.usage(30, 30), "b": U.usage(10, 10)}, True, {}),
    "codex401": ("a", {"a": U.usage(30, 30)}, True, {}),
    "codexbad": ("a", {"a": U.usage(30, 30)}, True, {}),
}


SHOTS = "--shots" in sys.argv


def tidy(text, work):
    """화면 글: 줄 끝 공백·빈 줄 꼬리를 지우고, 시각에 따라 갈리는 남은 시간(`resets in 59m`)은 숫자를 가린다."""
    text = text.replace(work, "<work>").replace("release build · GJC Forge ─────────", "dev build · GJC Forge ─────────────")
    text = re.sub(r"tuiusage-(orig|rust)", "tuiusage-X", text)
    text = re.sub(r"\(\d{1,2}:\d{2} [AP]M\)", "(HH:MM)", text)
    lines = [re.sub(r" +", " ", re.sub(r"\d+(?:\.\d+)?(?=[smhd])", "N", l.rstrip())) for l in text.split("\n")]
    while lines and not lines[-1]:
        lines.pop()
    return lines


def summarize_cache(agent):
    out = subprocess.run(["sqlite3", "-readonly", "-json", f"{agent}/agent.db", "SELECT key, value, expires_at FROM cache WHERE key LIKE 'usage_cache:%' ORDER BY key"], capture_output=True, text=True).stdout
    rows = json.loads(out) if out.strip() else []
    now = time.time() * 1000
    res = []
    for r in rows:
        v = json.loads(r["value"])
        val = v.get("value")
        if isinstance(val, dict):
            shape = {"provider": val.get("provider"), "limits": [l.get("id") for l in val.get("limits", [])], "meta": sorted((val.get("metadata") or {}).keys()), "raw": "raw" in val}
        elif isinstance(val, list):
            shape = f"list{len(val)}"
        else:
            shape = val
        ttl = (v.get("expiresAt", 0) - now) / 1000
        dur = r["expires_at"] - time.time()
        bucket = lambda s: "past" if s < 0 else "<20s" if s < 20 else "<2m" if s < 120 else "<7m" if s < 420 else "<1d" if s < 86400 else "~1d+"
        res.append({"key": r["key"].replace(U.T, ""), "value": shape, "ttl": bucket(ttl), "row": bucket(dur)})
    return res


def run(binary, label, name):
    names, spec, ident, pre = SCENES[name]
    base = f"/tmp/tuiusage-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(U.MODELS.format(port=PORT) + f"  openai-codex:\n    baseUrl: http://127.0.0.1:{PORT}\n")
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\n  skipLogoAnimation: true\nretry:\n  requestMaxRetries: 0\n")
    sql = U.SCHEMA + "".join(
        "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('anthropic','oauth','{}');".format(json.dumps(d).replace("'", "''")) for d in U.rows(names, ident)
    )
    sql += U.cache_rows(names, pre, ident)
    exp = int((time.time() + 86400) * 1000)
    for c in CODEX.get(name, {}):
        d = {"type": "oauth", "access": f"cx-{c}", "refresh": f"rx-{c}", "expires": exp, "accountId": f"acct-{c}", "email": f"{c}@c.d"}
        sql += "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('openai-codex','oauth','{}');".format(json.dumps(d))
    subprocess.run(["sqlite3", f"{agent}/agent.db", sql], check=True)
    with U.LOCK:
        U.STATE["usage"] = {U.T + k: v for k, v in spec.items()} | {f"cx-{c}": v for c, v in CODEX.get(name, {}).items()}
        U.STATE["log"] = []
        U.STATE["plan"] = []
    env = f"env HOME={base}/home GJC_CODING_AGENT_DIR={agent} GJC_NOTIFY=off HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 NO_PROXY=127.0.0.1 no_proxy=127.0.0.1 CI=1 TERM=xterm-256color LANG=C.UTF-8"
    target = label
    tm("kill-session", "-t", target)
    tm("new-session", "-d", "-s", target, "-x", "100", "-y", "30", "-c", work, f"{env} {binary} --provider-session-id probe-session-1 --model anthropic/claude-sonnet-4-5")
    cap = lambda: tm("capture-pane", "-p", "-t", target)
    end = time.time() + 40
    while time.time() < end and "Type your message" not in cap() and "anthropic" not in cap():
        time.sleep(0.2)
    time.sleep(4)
    start_log = list(U.STATE["log"])
    tm("send-keys", "-t", target, "-l", "hi")
    tm("send-keys", "-t", target, "Enter")
    end = time.time() + 40
    while time.time() < end and not any(l.startswith("POST") for l in U.STATE["log"]):
        time.sleep(0.2)
    time.sleep(4)
    screen = cap()
    shots = {}
    if SHOTS:
        before = len(U.STATE["log"])
        for cmd in ("/usage", "/usage check"):
            tm("send-keys", "-t", target, "-l", cmd)
            tm("send-keys", "-t", target, "Enter")
            time.sleep(0.5)
            if f"> {cmd}" in cap():
                # 자동완성 목록이 열려 있으면 첫 Enter는 고르기만 한다.
                tm("send-keys", "-t", target, "Enter")
            t0 = time.time()
            time.sleep(2)
            while time.time() - t0 < 60 and f"> {cmd}" in cap():
                time.sleep(0.5)
            shots[cmd + " secs"] = round(time.time() - t0)
            time.sleep(3)
            shots[cmd] = tidy(cap(), work)
        shots["check_log"] = sorted(l.replace(U.T, "") for l in U.STATE["log"][before:] if not l.startswith("GET /models"))
    tm("kill-session", "-t", target)
    time.sleep(0.5)
    strip = lambda ls: [l.replace(U.T, "") for l in ls if not l.startswith("GET /models")]
    log = strip(U.STATE["log"])
    return {
        "startup": sorted(strip(start_log)),
        "posts": [l for l in log if l.startswith("POST")],
        "gets": sorted(l for l in log if l.startswith("GET")),
        "cache": summarize_cache(agent),
        "answered": "ok" in screen,
        **shots,
    }


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), U.H)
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
