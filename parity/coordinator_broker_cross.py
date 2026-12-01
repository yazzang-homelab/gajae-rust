#!/usr/bin/env python3
"""B-coord 교차: 원본 coordinator(`gjc-0.20.0 mcp-serve coordinator`)를 원본 브로커 또는 gjcn 브로커에 붙여 start_session → 읽기 → send_prompt를 돌린다.
gjcn 호스트가 쓴 서명 사이드카를 원본 coordinator verifier가 받아들이는지 보는 것이 목적이다. gjcn 브로커는 디버그 빌드 환경 변수
GJC_BROKER_TEST_PACKAGE_GENERATION=0.20.0으로 원본 클라이언트가 붙는 세대를 게시한다.
사용: python3 parity/coordinator_broker_cross.py [orig|rust ...]   (격리 HOME /tmp/bco-cross-*, 운영 /root/.gjc는 쓰지 않는다)
"""
import json, os, re, subprocess, sys, time
modes = [a for a in sys.argv[1:] if a in ("orig", "rust")] or ["orig", "rust"]
sys.argv = ["x", "--tag", "bcox"]
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import coordinator_mcp_probe as P
P.PREFIX = "/tmp/bco-cross-"
EXTRA = {"GJC_COORDINATOR_MCP_MUTATIONS": "all", "GJC_SDK_BROKER_AUTOSTART": "0"}


def text_of(raw):
    try:
        return json.loads(json.loads(raw)["result"]["content"][0]["text"])
    except Exception:
        return {"raw": raw[:200]}


def shape(v):
    """값 대신 모양만(키 집합과 형)."""
    if isinstance(v, dict):
        return {k: shape(x) for k, x in v.items()}
    if isinstance(v, list):
        return [shape(x) for x in v[:2]]
    return type(v).__name__


def run(mode):
    ctx = P.setup(mode, 0)
    home, work = ctx["home"], ctx["work"]
    agent = f"{home}/agent"
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/bench/discord_ask_mock.py", str(P.PORT), f"{home}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    state = f"{home}/coord-state/x"
    env = P.env_of(ctx, state, EXTRA)
    if mode == "rust":
        env["GJC_BROKER_TEST_PACKAGE_GENERATION"] = "0.20.0"
    log = open(f"{home}/broker.log", "ab")
    bp = subprocess.Popen([P.ORIG if mode == "orig" else P.GJCN, "sdk", "broker", "run", "--agent-dir", agent], cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    for _ in range(150):
        if os.path.exists(f"{agent}/sdk/broker.json"):
            break
        time.sleep(0.2)
    time.sleep(0.5)
    out = {}
    try:
        res, rc, err, _ = P.run_stdio("orig", ctx, [P.call(1, P.tool("start_session"), {"cwd": work, "prompt": "안녕", "model": "mock/m", "allow_mutation": True, "idempotency_key": "ik-1"})], state, extra_env=EXTRA)
        start = text_of(res[0][1])
        out["start"] = shape(start)
        sid = (start.get("session") or {}).get("session_id")
        ctx["sid"] = sid
        time.sleep(10)
        script = [P.call(1, P.tool("list_sessions"), {}), P.call(2, P.tool("read_status"), {"session_id": "{SID}"}), P.call(3, P.tool("read_tail"), {"session_id": "{SID}"}),
                  P.call(4, P.tool("send_prompt"), {"session_id": "{SID}", "prompt": "또", "allow_mutation": True, "idempotency_key": "ik-2"}), "@@sleep 4",
                  P.call(5, P.tool("read_status"), {"session_id": "{SID}"}), P.call(6, P.tool("stop_session"), {"session_id": "{SID}", "allow_mutation": True, "idempotency_key": "ik-3"})]
        res, rc, err, _ = P.run_stdio("orig", ctx, script, state, extra_env=EXTRA)
        for i, name in enumerate(("list_sessions", "read_status", "read_tail", "send_prompt", "read_status2", "stop_session")):
            r = text_of(res[i][1]) if i < 4 else text_of(res[i - 0][1]) if i < len(res) else {}
            out[name] = shape(r) if isinstance(r, dict) else r
            if name in ("list_sessions", "read_status", "read_status2", "send_prompt", "stop_session"):
                out[name + ".ok"] = (r or {}).get("ok")
                out[name + ".err"] = ((r or {}).get("error") or {}).get("code")
        out["stderr"] = err[:200]
        out["stop_raw"] = res[-1][1][:400]
        out["status_values"] = {k: (text_of(res[1][1]).get("status") or {}).get(k) for k in ("state", "live", "ready_for_input", "current_turn_id", "last_turn_id")}
        out["session_state_values"] = {k: (text_of(res[1][1]).get("session_state") or {}).get(k) for k in ("state", "live", "sidecar_key_id")}
        sf = [os.path.join(d, f) for d, _, fs in os.walk(state) for f in fs if "session-states" in d and f.endswith(".json")]
        out["sidecar_files"] = len(sf)
    finally:
        bp.terminate(); mock.terminate()
        subprocess.run(["pkill", "-TERM", "-f", home], stderr=subprocess.DEVNULL)
    return out


results = {m: run(m) for m in modes}
for m in modes:
    print(m, json.dumps({k: v for k, v in results[m].items() if k.endswith((".ok", ".err")) or k in ("sidecar_files", "stderr", "status_values", "session_state_values", "stop_raw")}, ensure_ascii=False))
if len(modes) == 2:
    a, b = results["orig"], results["rust"]
    diff = [k for k in a if a[k] != b.get(k)]
    print("차이 키:", diff)
    for k in diff:
        print(" ", k, "\n    orig:", json.dumps(a[k], ensure_ascii=False)[:500], "\n    rust:", json.dumps(b.get(k), ensure_ascii=False)[:500])
