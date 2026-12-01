#!/usr/bin/env python3
"""공유 SDK 상태층(gjc-sdk-state)을 원본(gjc-0.20.0)과 맞대 본다. 운영 /root/.gjc에는 쓰지 않는다(읽기 복사만).

    sdk_state_probe.py golden    (a) 운영 색인 사본: 원본 브로커 `sdk session list` 와 Rust list_sessions 비교
    sdk_state_probe.py cross     (b) 동시 쓰기: Rust 스레드 append + 원본 --mode host 여럿이 같은 색인에 쓴다
    sdk_state_probe.py lock      (c) 상호 배제: Rust가 잠금을 쥔 동안 원본 호스트의 기록이 기다린다
    sdk_state_probe.py all

격리: HOME=/tmp/s1-<이름>, GJC_CODING_AGENT_DIR=<HOME>/agent. 정리는 격리 경로를 담은 pkill로만 한다.
"""
import json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
PROBE = f"{ROOT}/gjcn/target/debug/examples/sdk_state_probe"
GJCN = f"{ROOT}/gjcn/target/debug/gjcn"
SEED = "/tmp/tbfollow"
PROD_BROKER = "/root/.gjc/agent/sdk/broker.json"


def prod_broker():
    b = json.load(open(PROD_BROKER))
    return {"pid": b["pid"], "startedAt": b["startedAt"]}


def env_for(home):
    return dict(os.environ, HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", GJC_NOTIFY="off")


def isolate(home):
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc")
    os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")


def kill_isolated(home):
    # 격리 경로를 담은 패턴만 쓴다(운영 브로커 보호).
    subprocess.run(["pkill", "-TERM", "-f", f"broker-internal --agent-dir {home}"], check=False)
    subprocess.run(["tmux", "kill-server"], check=False, env=dict(os.environ, TMUX_TMPDIR=f"{home}/tmux")) if os.path.isdir(f"{home}/tmux") else None


def probe(*args, **kw):
    return subprocess.run([PROBE, *map(str, args)], capture_output=True, text=True, **kw)


def rust_list(agent):
    r = probe("list", agent)
    assert r.returncode == 0, r.stderr
    return json.loads(r.stdout)


def orig_list(home):
    r = subprocess.run([ORIG, "sdk", "session", "list", "--scope", "all", "--json"], env=env_for(home), cwd="/tmp", capture_output=True, text=True, timeout=180)
    assert r.returncode == 0, r.stdout[:500] + r.stderr[:500]
    return json.loads(r.stdout)["result"]


def compare(orig, rust, label):
    O = {s["sessionId"]: s for s in orig["sessions"]}
    R = {s["sessionId"]: s for s in rust["sessions"]}
    out = [f"[{label}] 세션 수 원본 {len(O)} / Rust {len(R)}  같은 id 집합={set(O) == set(R)}  indexSeq 원본 {orig['indexSeq']} / Rust {int(rust['indexSeq'])}"]
    common = [k for k in O if k in R]
    fields = {
        "sessionId": lambda o, r: True,
        "live": lambda o, r: o.get("live") == r["live"],
        "ambiguous": lambda o, r: bool(o.get("ambiguous")) == r["ambiguous"],
        "endpointGeneration": lambda o, r: o.get("endpointGeneration") == r["endpointGeneration"],
        "indexSeq": lambda o, r: o.get("indexSeq") == r["indexSeq"],
        "pid": lambda o, r: o.get("pid") == r["pid"],
    }
    for name, fn in fields.items():
        n = len(common) if name == "sessionId" else sum(1 for k in common if fn(O[k], R[k]))
        if name == "sessionId":
            n = len(set(O) & set(R))
        out.append(f"  {name:20s} {n}/{len(O)}")
    out.append(f"  Rust terminal={sum(1 for s in rust['sessions'] if s['terminal'])} live={sum(1 for s in rust['sessions'] if s['live'])} ambiguous={sum(1 for s in rust['sessions'] if s['ambiguous'])}  원본 live={sum(1 for s in orig['sessions'] if s['live'])} ambiguous={sum(1 for s in orig['sessions'] if s.get('ambiguous'))}")
    out.append("  (원본 행에는 terminal 필드가 없다: 종료된 세션도 live:false 로만 나온다)")
    return "\n".join(out), O, R


def golden():
    home = "/tmp/s1-gold"
    kill_isolated(home)
    isolate(home)
    os.makedirs(f"{home}/agent/sdk/sessions")
    for n in ("index.jsonl", "index.snapshot.json"):
        shutil.copy2(f"/root/.gjc/agent/sdk/sessions/{n}", f"{home}/agent/sdk/sessions/{n}")
    try:
        orig = orig_list(home)
        rust = rust_list(f"{home}/agent")
        text, _, _ = compare(orig, rust, "골든: 운영 색인 사본")
        print(text)
    finally:
        kill_isolated(home)


# ───────────── 원본 호스트 ─────────────
def start_mock(home, port):
    models = f"{home}/agent/models.yml"
    text = re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{port}", open(models).read())
    open(models, "w").write(text)
    return subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(port), f"{home}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def seed_home(home):
    isolate(home)
    shutil.rmtree(home)
    shutil.copytree(SEED, home, symlinks=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if not os.path.lexists(f"{home}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    secret = f"{home}/agent/sdk/machine-identity.secret"
    keep = open(secret).read() if os.path.exists(secret) else None
    shutil.rmtree(f"{home}/agent/sdk", ignore_errors=True)
    shutil.rmtree(f"{home}/agent/sessions", ignore_errors=True)
    os.makedirs(f"{home}/agent/sdk", mode=0o700)
    if keep:
        fd = os.open(secret, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.write(fd, keep.encode())
        os.close(fd)


def start_orig(home, tag):
    """원본 직접 세션(-p): 시작할 때 host_registered, 끝날 때 host_unregistered를 색인 잠금 아래에서 쓴다(main.ts registerDirectSession)."""
    work = f"{home}/work-{tag}"
    os.makedirs(work, exist_ok=True)
    return subprocess.Popen([ORIG, "-p", "실행: sleep 2", "--model", "mock/m"], env=env_for(home), cwd=work, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def log_rows(agent):
    path = f"{agent}/sdk/sessions/index.jsonl"
    rows = []
    for fname in (f"{agent}/sdk/sessions/index.snapshot.json",):
        if os.path.exists(fname):
            rows += json.load(open(fname))["events"]
    if os.path.exists(path):
        rows += [json.loads(l) for l in open(path) if l.strip()]
    return rows


def cross():
    import threading
    home = "/tmp/s1-cross"
    port = 18870
    kill_isolated(home)
    seed_home(home)
    agent = f"{home}/agent"
    mock = start_mock(home, port)
    time.sleep(0.5)
    stop = threading.Event()
    procs = []

    def origs():
        n = 0
        while not stop.is_set():
            wave = [start_orig(home, f"{n}-{i}") for i in range(4)]
            procs.extend(wave)
            n += 1
            for p in wave:
                p.wait()

    thread = threading.Thread(target=origs)
    try:
        thread.start()
        total, rounds, t0 = 0, 0, time.time()
        while total < 1000 or rounds < 2:
            r = probe("append", agent, f"s1x-r{rounds}", 500, 4)
            assert r.returncode == 0, r.stderr[-800:]
            total += json.loads(r.stdout)["appended"]
            rounds += 1
        stop.set()
        thread.join()
        elapsed = time.time() - t0
        rows = log_rows(agent)
        mine = [e for e in rows if str(e.get("sessionId", "")).startswith("s1x-")]
        theirs = [e for e in rows if not str(e.get("sessionId", "")).startswith("s1x-")]
        seqs = [e["indexSeq"] for e in rows]
        lo, hi = (min(e["indexSeq"] for e in mine), max(e["indexSeq"] for e in mine)) if mine else (0, 0)
        inside = [e for e in theirs if lo < e["indexSeq"] < hi]
        print(f"[동시 쓰기] {elapsed:.0f}초 동안 Rust가 쓴 줄 {len(mine)}/{total} (스레드 4, {rounds}회), 원본 프로세스 {len(procs)}개가 쓴 줄 {len(theirs)}")
        print(f"  indexSeq 연속={seqs == list(range(seqs[0], seqs[0] + len(seqs)))} 유일={len(set(seqs)) == len(seqs)} 총 {len(rows)}줄  Rust 줄 구간 [{lo},{hi}] 안에 낀 원본 줄 {len(inside)}개")
        kinds = {}
        for e in theirs:
            kinds[e["type"]] = kinds.get(e["type"], 0) + 1
        print(f"  원본이 쓴 줄 종류 {kinds}  원본 종료코드 {sorted({p.returncode for p in procs})}")
        print(f"  Rust 진단 {probe('diagnose', agent).stdout.strip()}")
        gc = subprocess.run([ORIG, "gc", "--json"], env=env_for(home), cwd="/tmp", capture_output=True, text=True, timeout=120)
        print(f"  원본 gc --json session_index = {json.loads(gc.stdout).get('session_index')}")
        gc = subprocess.run([GJCN, "gc", "--json"], env=env_for(home), cwd="/tmp", capture_output=True, text=True, timeout=120)
        print(f"  gjcn gc --json session_index = {json.loads(gc.stdout).get('session_index')}")
        orig = orig_list(home)
        rust = rust_list(agent)
        text, O, R = compare(orig, rust, "동시 쓰기 뒤 원본 브로커 vs Rust")
        print(text)
        print(f"  Rust 행이 원본 목록에 보이는 수 {sum(1 for i in O if i.startswith('s1x-'))}/{len({e['sessionId'] for e in mine})}, 원본 세션 행 {sum(1 for i in O if not i.startswith('s1x-'))}개")
    finally:
        stop.set()
        mock.terminate()
        time.sleep(1)
        kill_isolated(home)


def lock():
    home = "/tmp/s1-lock"
    port = 18871
    kill_isolated(home)
    seed_home(home)
    agent = f"{home}/agent"
    os.makedirs(f"{agent}/sdk/sessions", mode=0o700, exist_ok=True)
    mock = start_mock(home, port)
    time.sleep(0.5)
    try:
        # 대조군: 잠금 없이 원본 프로세스가 등록 줄을 쓰기까지.
        t = time.time() * 1000
        start_orig(home, "ctl").wait()
        reg = wait_orig_row(agent, 30)
        control = reg["ts"] - t
        print(f"[잠금] 대조군: 원본 시작→등록 줄 {control:.0f}ms")
        hold_ms = 15000
        holder = subprocess.Popen([PROBE, "hold", agent, str(hold_ms)], stdout=subprocess.PIPE, text=True)
        held = json.loads(holder.stdout.readline())
        start_at = time.time() * 1000
        p = start_orig(home, "held")
        time.sleep(1)
        lock_seen = os.path.isfile(f"{agent}/sdk/sessions/index.jsonl.lock/info")
        lines = holder.stdout.read().strip().splitlines()
        released = json.loads(lines[-1])
        p.wait(timeout=120)
        rows = [e for e in log_rows(agent) if e.get("type") == "host_registered"]
        reg2 = rows[-1]
        print(f"  Rust가 잠금을 쥔 시각 {held['at']} ~ 놓은 시각 {released['at']} ({released['at'] - held['at']}ms)")
        print(f"  원본 시작 {start_at:.0f} (잠금 쥔 뒤 {start_at - held['at']:.0f}ms), 시작 시 잠금 디렉터리 존재={lock_seen}")
        print(f"  원본 등록 줄 ts {reg2['ts']}: 시작 뒤 {reg2['ts'] - start_at:.0f}ms, Rust가 놓은 뒤 {reg2['ts'] - released['at']:+.0f}ms  (indexSeq {reg2['indexSeq']})")
        print(f"  원본 쓰기가 Rust 해제 뒤에 일어남={reg2['ts'] >= released['at']}  대조군 {control:.0f}ms 대비 지연 {reg2['ts'] - start_at - control:.0f}ms")
        print(f"  Rust 진단 {probe('diagnose', agent).stdout.strip()}")
        # 반대 방향: 원본이 쥔 동안 Rust가 기다리는지는 원본 잠금 점유 시점을 고정할 수 없어 시험하지 않았다.
    finally:
        mock.terminate()
        time.sleep(1)
        kill_isolated(home)


def live():
    """살아 있는 호스트 행: 실제 프로세스(sleep)를 Rust가 등록하고, 원본 브로커와 Rust가 live 판정이 같은지 본다."""
    home = "/tmp/s1-live"
    kill_isolated(home)
    seed_home(home)
    agent = f"{home}/agent"
    sleeper = subprocess.Popen(["sleep", "300"])
    try:
        stat = open(f"/proc/{sleeper.pid}/stat").read()
        inc = "linux:" + stat[stat.rindex(")") + 2:].split()[19]
        r = probe("register", agent, "s1x-live-alive", sleeper.pid, inc)
        assert r.returncode == 0, r.stderr
        probe("register", agent, "s1x-live-wrong-incarnation", sleeper.pid, "linux:1")
        probe("register", agent, "s1x-live-dead", 4000000, "linux:1")
        rust = rust_list(agent)
        orig = orig_list(home)
        text, O, R = compare(orig, rust, "live 판정: 살아 있는 pid·틀린 incarnation·죽은 pid")
        print(text)
        for i in sorted(O):
            print(f"  {i}: 원본 live={O[i]['live']} / Rust live={R[i]['live']}")
    finally:
        sleeper.kill()
        kill_isolated(home)


def wait_orig_row(agent, timeout):
    end = time.time() + timeout
    while time.time() < end:
        for e in log_rows(agent):
            if e.get("type") == "host_registered" and not str(e.get("sessionId", "")).startswith("s1x-"):
                return e
        time.sleep(0.2)
    raise SystemExit("원본 호스트 등록 줄이 시간 안에 나타나지 않았다")


if __name__ == "__main__":
    before = prod_broker()
    cmd = sys.argv[1] if len(sys.argv) > 1 else "all"
    for name, fn in (("golden", golden), ("live", live), ("cross", cross), ("lock", lock)):
        if cmd in (name, "all"):
            fn()
    after = prod_broker()
    print(f"운영 broker.json 전 {before} / 후 {after} 같음={before == after}")
