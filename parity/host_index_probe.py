#!/usr/bin/env python3
"""호스트 색인 등록 수용 시험(계획 4.5절 S2): 격리 agent 디렉터리에서 재구현 호스트(`gjcn --mode host`)가 세션 색인에 올라
원본·Rust 브로커와 원본 클라이언트에서 보이는지, SIGTERM 해제·재시작 세대·잠금 지연을 본다.

사용법: python3 parity/host_index_probe.py [gjcn 실행 파일]   (기본 gjcn/target/debug/gjcn; 디버그 빌드만 쓴다)
사전: `cargo build -p gjc-cli`, `cargo build -p gjc-sdk-state --examples`. 씨앗은 SDKC_SEED(기본 /tmp/s2-seed: /tmp/tbfollow 사본 + agent/.env로 로컬 공급자 끔).
운영 `/root/.gjc`에는 쓰지 않는다(HOME·GJC_CODING_AGENT_DIR을 /tmp/s2p-* 로 격리). 시작·끝에 운영 broker.json의 pid·startedAt이 같은지 적는다.
"""
import json, os, re, shutil, signal, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ORIG, OPERATIONAL, ROOT, ws_connect, ws_recv, ws_send  # noqa: E402

RUST = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "gjcn", "target", "debug", "gjcn")
PROBE = os.path.join(ROOT, "gjcn", "target", "debug", "examples", "sdk_state_probe")
SEED = os.environ.get("SDKC_SEED", "/tmp/s2-seed")
H, W, PORT = "/tmp/s2p-h", "/tmp/s2p-w", 19577
AGENT = f"{H}/agent"
ENV = {**os.environ, "HOME": H, "GJC_CODING_AGENT_DIR": AGENT, "GJC_NOTIFY": "off"}
RESULTS = []
procs = []


def check(name, ok, detail=""):
    ok = bool(ok)
    RESULTS.append(ok)
    print(("PASS " if ok else "FAIL ") + name + (f" — {detail}" if detail and not ok else ""), flush=True)


def info(name, value):
    print(f"INFO {name} {value}", flush=True)


def operational():
    try:
        d = json.load(open(OPERATIONAL))
        return d.get("pid"), d.get("startedAt")
    except (OSError, ValueError):
        return None


def sh(args, **k):
    return subprocess.run(args, env=ENV, cwd=W, capture_output=True, text=True, timeout=120, **k)


def spawn(args, log, **k):
    p = subprocess.Popen(args, env=ENV, cwd=k.pop("cwd", W), stdin=subprocess.DEVNULL, stdout=open(log, "w"), stderr=subprocess.STDOUT, start_new_session=True, **k)
    procs.append(p)
    return p


def kill_all():
    # 셸을 거치지 않는다(셸의 명령줄이 패턴과 같아 자기 자신을 죽인다).
    subprocess.run(["pkill", "-TERM", "-f", H])
    subprocess.run(["pkill", "-TERM", "-f", f"discord_ask_mock.py {PORT}"])


def setup():
    kill_all()
    time.sleep(0.3)
    shutil.rmtree(H, ignore_errors=True)
    shutil.copytree(SEED, H, symlinks=True)
    shutil.rmtree(f"{AGENT}/sessions", ignore_errors=True)
    shutil.rmtree(f"{AGENT}/sdk", ignore_errors=True)
    shutil.rmtree(W, ignore_errors=True)
    os.makedirs(W)
    os.makedirs(f"{H}/.gjc", exist_ok=True)
    if not os.path.exists(f"{H}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{H}/.gjc/natives")
    models = open(f"{AGENT}/models.yml").read()
    open(f"{AGENT}/models.yml", "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", models))
    open(f"{AGENT}/config.yml", "a").write("\nmodelRoles:\n  default: mock/m\n")
    spawn(["python3", f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{H}/mock.jsonl"], f"{H}/mock.log", cwd=H)
    time.sleep(0.6)


def start_broker(kind):
    args = [ORIG, "sdk", "broker-internal", "--agent-dir", AGENT] if kind == "orig" else [RUST, "sdk", "broker", "run", "--agent-dir", AGENT]
    p = spawn(args, f"{H}/broker-{kind}.log")
    deadline = time.time() + 30
    while time.time() < deadline and not os.path.exists(f"{AGENT}/sdk/broker.json"):
        time.sleep(0.1)
    time.sleep(0.5)
    return p


def stop_broker():
    subprocess.run(["pkill", "-TERM", "-f", "--", f"--agent-dir {AGENT}"])
    deadline = time.time() + 15
    while time.time() < deadline and os.path.exists(f"{AGENT}/sdk/broker.json"):
        time.sleep(0.2)
    time.sleep(0.5)


def endpoint_file():
    d = f"{W}/.gjc/state/sdk"
    names = [n for n in os.listdir(d) if n.endswith(".json") and not n.startswith(".")] if os.path.isdir(d) else []
    return f"{d}/{names[0]}" if names else None


def start_host(resume=None, log="host.log"):
    args = [RUST, "--mode", "host", "--model", "mock/m"] + (["--resume", resume] if resume else [])
    p = spawn(args, f"{H}/{log}")
    deadline = time.time() + 40
    while time.time() < deadline and not endpoint_file():
        time.sleep(0.1)
    return p


def stop_host(p):
    p.send_signal(signal.SIGTERM)
    t = time.time()
    try:
        p.wait(timeout=20)
    except subprocess.TimeoutExpired:
        p.kill()
    return time.time() - t


def rows(binary):
    out = sh([binary, "sdk", "session", "list", "--scope", "all", "--json"])
    try:
        return json.loads(out.stdout)
    except ValueError:
        return {"raw": out.stdout, "err": out.stderr}


def find_rows(listing, sid):
    found = []

    def walk(v):
        if isinstance(v, dict):
            if v.get("sessionId") == sid and "live" in v:
                found.append(v)
            for x in v.values():
                walk(x)
        elif isinstance(v, list):
            for x in v:
                walk(x)

    walk(listing)
    return found


def wait_live(binary, sid, want, timeout=20):
    deadline = time.time() + timeout
    row = []
    while time.time() < deadline:
        row = find_rows(rows(binary), sid)
        if row and row[0].get("live") is want:
            return row[0], True
        time.sleep(0.3)
    return (row[0] if row else None), False


def session_id():
    return os.path.basename(endpoint_file())[: -len(".json")]


def acp_attach(sid):
    """원본 `gjc --mode acp`의 `session/load`가 live 호스트에 conflict 없이 붙는지."""
    p = subprocess.Popen([ORIG, "--mode=acp"], env=ENV, cwd=W, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{H}/acp.err", "w"), text=True)
    def rpc(i, method, params):
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
        p.stdin.flush()
    rpc(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
    rpc(2, "session/load", {"sessionId": sid, "cwd": W, "mcpServers": []})
    result = None
    deadline = time.time() + 40
    import select
    while time.time() < deadline and result is None:
        ready, _, _ = select.select([p.stdout], [], [], 1.0)
        if not ready:
            continue
        line = p.stdout.readline()
        if not line:
            break
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if msg.get("id") == 2:
            result = msg
    p.kill()
    return result


def prompt_latency(sid_file):
    ep = json.load(open(sid_file))
    port = int(ep["url"].rsplit(":", 1)[1].strip("/"))
    s, head = ws_connect(port, ep["token"])
    assert s, head
    ws_recv(s)  # hello
    ws_send(s, json.dumps({"type": "hello", "protocolVersion": 3, "capabilities": []}))
    t0 = time.time()
    ws_send(s, json.dumps({"type": "control_request", "id": "lat-1", "operation": "turn.prompt", "input": {"text": "안녕", "clientRef": "lat"}}))
    latency = None
    ended = None
    deadline = time.time() + 25
    while time.time() < deadline:
        kind, text = ws_recv(s)
        if kind != "text":
            break
        frame = json.loads(text)
        if frame.get("type") == "control_response" and frame.get("id") == "lat-1" and latency is None:
            latency = (time.time() - t0) * 1000
        if frame.get("kind") == "agent_end" or frame.get("name") == "agent_end":
            ended = (time.time() - t0) * 1000
            break
    s.close()
    return latency, ended


def query_latency(sid_file):
    """잠금과 상관없이 응답해야 하는 조회(session.metadata)의 응답 지연 ms."""
    ep = json.load(open(sid_file))
    port = int(ep["url"].rsplit(":", 1)[1].strip("/"))
    s, head = ws_connect(port, ep["token"])
    assert s, head
    ws_recv(s)
    ws_send(s, json.dumps({"type": "hello", "protocolVersion": 3, "capabilities": []}))
    t0 = time.time()
    ws_send(s, json.dumps({"type": "query_request", "id": "ql-1", "query": "session.metadata", "input": {}}))
    latency = None
    while latency is None and time.time() - t0 < 10:
        kind, text = ws_recv(s)
        if kind != "text":
            break
        frame = json.loads(text)
        if frame.get("id") == "ql-1":
            latency = (time.time() - t0) * 1000
    s.close()
    return latency


def series(n):
    out = []
    for _ in range(n):
        latency, _ended = prompt_latency(endpoint_file())
        out.append(round(latency, 1) if latency is not None else None)
        time.sleep(0.5)
    return out


def median(values):
    values = sorted(v for v in values if v is not None)
    return values[len(values) // 2] if values else None


def main():
    before = operational()
    info("운영 broker.json 전", before)
    setup()

    # ── 1. 원본 브로커 + 재구현 호스트 ─────────────────────────────────────────────
    start_broker("orig")
    host = start_host()
    sid = session_id()
    row, ok = wait_live(ORIG, sid, True)
    check("원본 `sdk session list --json`에 Rust 세션이 live로 나온다", ok, json.dumps(row))
    if row:
        loc = row.get("locator", {})
        check("행의 locator가 cwd·worktreeRoot·stateRoot를 가진다", loc.get("cwd") == os.path.realpath(W) and "worktreeRoot" in loc and loc.get("stateRoot") == f"{os.path.realpath(W)}/.gjc/state" or loc.get("stateRoot") == f"{W}/.gjc/state", json.dumps(loc))
        check("endpointGeneration이 양수 정수이고 endpoint mtime·host incarnation이 있다", isinstance(row.get("endpointGeneration"), int) and row["endpointGeneration"] > 0 and isinstance(row.get("endpointMtimeMs"), float) and str(row.get("hostIncarnation", "")).startswith("linux:"), json.dumps(row))
        info("1세대", row.get("endpointGeneration"))
    q = sh([ORIG, "sdk", "session", "raw", "query", sid, "--query", "session.metadata"])
    check("원본 `sdk session raw query <id> session.metadata`가 동작한다(앱 경로)", q.returncode == 0 and '"ok":true' in q.stdout.replace(" ", ""), q.stdout + q.stderr)
    loaded = acp_attach(sid)
    check("원본 `--mode acp`의 session/load가 conflict 없이 붙는다", bool(loaded) and "error" not in loaded, json.dumps(loaded) + open(f"{H}/acp.err").read()[-400:])
    gc = sh([ORIG, "gc", "--json"])
    try:
        gcj = json.loads(gc.stdout)
    except ValueError:
        gcj = {"raw": gc.stdout, "err": gc.stderr}
    text = json.dumps(gcj)
    info("원본 gc --json(요약)", text[:600])
    check("원본 `gc --json`이 색인을 건강하다고 본다(rejected 0, quarantine 0)", gc.returncode == 0 and not re.search(r'"rejected[^"]*":\s*[1-9]', text) and not re.search(r'"quarantine[^"]*":\s*(\[[^\]]|[1-9])', text), text[:600])

    # ── 2. 잠금 지연: 다른 프로세스가 색인 잠금을 30초 쥐어도 turn.prompt 응답은 빠르다 ─────────────
    free = series(5)
    hold = subprocess.Popen([PROBE, "hold", AGENT, "30000"], env=ENV, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    time.sleep(1.0)
    locked = series(5)
    queries = [round(query_latency(endpoint_file()), 1) for _ in range(5)]
    info("잠금 없음 turn.prompt 응답 지연 ms(5회)", free)
    info("잠금 30초 보유 중 turn.prompt 응답 지연 ms(5회)", locked)
    info("잠금 30초 보유 중 session.metadata 조회 지연 ms(5회)", queries)
    check("잠금 보유 중 조회(session.metadata) 응답 지연이 100ms 미만이다", all(q < 100 for q in queries), str(queries))
    check("잠금 보유 중 turn.prompt 응답 지연이 잠금 없을 때보다 20ms 넘게 늘지 않는다(중앙값)", None not in locked and median(locked) <= median(free) + 20, f"{median(locked)} vs {median(free)}")
    # 절대값 100ms는 잠금과 무관한 기준 지연(디버그 빌드에서 턴을 여는 시간, 등록을 끈 호스트도 125~145ms)이 이미 넘는다. 그래서 값만 적는다.
    info("잠금 보유 중 turn.prompt 응답 지연 중앙값 ms", median(locked))
    hold.wait(timeout=60)

    # ── 3. SIGTERM 해제, 빠른 재시작 두 번의 세대 증가 ─────────────────────────────────
    took = stop_host(host)
    info("SIGTERM 종료까지 초", round(took, 2))
    row, ok = wait_live(ORIG, sid, False, timeout=5)
    check("SIGTERM 직후 list에서 live:false", ok and row is not None, json.dumps(row))
    log = open(f"{AGENT}/sdk/sessions/index.jsonl").read()
    check("색인에 이 세션의 host_unregistered 행이 있다", any(json.loads(l).get("type") == "host_unregistered" and json.loads(l).get("sessionId") == sid for l in log.splitlines() if l.strip()), "")
    generations = [row.get("endpointGeneration")] if False else []
    first = find_rows(rows(ORIG), sid)
    gen0 = None
    for i in range(2):
        host = start_host(resume=sid, log=f"host-r{i}.log")
        row, ok = wait_live(ORIG, sid, True)
        generations.append(row.get("endpointGeneration") if row else None)
        check(f"재시작 {i + 1}번 뒤 같은 세션이 live로 나온다", ok, json.dumps(row))
        stop_host(host)
    info("재시작 세대", generations)
    check("빠른 재시작 두 번에 세대가 증가한다", all(isinstance(g, int) for g in generations) and generations[0] < generations[1], str(generations))
    stop_broker()

    # ── 4. Rust 브로커 + 재구현 호스트 ───────────────────────────────────────────────
    start_broker("rust")
    host = start_host(resume=sid, log="host-rb.log")
    row, ok = wait_live(RUST, sid, True)
    check("`gjcn sdk session list --json`에 Rust 세션이 live로 나온다(Rust 브로커)", ok, json.dumps(row))
    q = sh([RUST, "sdk", "session", "raw", "query", sid, "--query", "session.metadata"])
    check("`gjcn sdk session raw query`가 동작한다(Rust 브로커)", q.returncode == 0 and '"ok":true' in q.stdout.replace(" ", ""), q.stdout + q.stderr)
    stop_host(host)
    row, ok = wait_live(RUST, sid, False, timeout=5)
    check("SIGTERM 직후 Rust 브로커 list에서도 live:false", ok, json.dumps(row))
    stop_broker()

    # ── 5. 색인 점검, 운영 보호 ────────────────────────────────────────────────────
    gc = sh([ORIG, "gc", "--json"])
    text = gc.stdout
    info("원본 gc --json(최종, 요약)", text[:600])
    check("마지막 `gc --json`도 건강하다", gc.returncode == 0 and not re.search(r'"rejected[^"]*":\s*[1-9]', text), text[:600])
    after = operational()
    info("운영 broker.json 후", after)
    check("운영 broker.json의 pid·startedAt이 전후 같다", before == after, f"{before} -> {after}")
    prod_hits = subprocess.run(["grep", "-c", sid, "/root/.gjc/agent/sdk/sessions/index.jsonl"], capture_output=True, text=True).stdout.strip()
    check("운영 index.jsonl에 시험 sessionId가 없다", prod_hits == "0", prod_hits)
    print(f"SUMMARY pass={sum(RESULTS)} fail={len(RESULTS) - sum(RESULTS)}")
    return 0 if all(RESULTS) else 1


if __name__ == "__main__":
    try:
        code = main()
    finally:
        kill_all()
    sys.exit(code)
