#!/usr/bin/env python3
"""SDK 브로커 조회·제어 연산 정합 시험(plan §4.5 S4): 격리 디렉터리에 원본 TUI 세션 둘을 띄워 색인에 올리고, 원본 브로커를 내린 같은 agent 디렉터리(같은 색인)에서 띄운 Rust 브로커에
원본 브로커와 같은 요청(session.list 쪽·커서, get_endpoint, session.control 멱등, model.resolve, 오류들)을 보내 정규화한 응답을 견준다.
이어서 원본 `gjc sdk session …`와 `gjcn sdk session …`를 같은 격리 디렉터리(원본 브로커에 붙는다)에서 돌려 출력·종료 코드를 견준다.

운영 `/root/.gjc`에는 쓰지 않는다(HOME·GJC_CODING_AGENT_DIR을 /tmp/bqp-* 로 격리). 원본 클라이언트는 세대가 다른 Rust 브로커를 은퇴시키므로
CLI 견주기는 원본 브로커 하나만 두고 하며, `gjcn`은 운영 디렉터리가 아니므로 붙기만 한다. 사용: broker_query_probe.py [rust 바이너리]
"""
import json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ORIG, OPERATIONAL, RUST, ROOT, ws_connect, ws_recv, ws_send  # noqa: E402

TAG = "bqp"
H = f"/tmp/{TAG}-h"          # 원본 브로커·TUI 홈
H2 = f"/tmp/{TAG}-rust"      # Rust 브로커 로그 접두
PORT = 19434
W = [f"/tmp/{TAG}-w1", f"/tmp/{TAG}-w2"]
MOCK = os.path.join(ROOT, "bench", "discord_ask_mock.py")
SEED = "/tmp/tbfollow"       # 읽기 전용 씨앗(복사해서 쓴다)


def sh(cmd, **k):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, **k)


def operational():
    try:
        d = json.load(open(OPERATIONAL))
        return d.get("pid"), d.get("startedAt")
    except (OSError, ValueError):
        return None


def teardown():
    sh(f'pkill -TERM -f "/tmp/{TAG}-h"; pkill -TERM -f "/tmp/{TAG}-rust-h"; pkill -TERM -f "discord_ask_mock.py {PORT}"')
    for n in "ab":
        sh(f"tmux kill-session -t ={TAG}-{n}")


def setup_original():
    teardown()
    time.sleep(0.5)
    for d in (H, H2, *W):
        shutil.rmtree(d, ignore_errors=True)
    shutil.copytree(SEED, H, symlinks=True)
    for d in W:
        os.makedirs(d)
    os.makedirs(f"{H}/.gjc", exist_ok=True)
    if not os.path.exists(f"{H}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{H}/.gjc/natives")
    for sub in ("sessions", "sdk"):
        shutil.rmtree(f"{H}/agent/{sub}", ignore_errors=True)
    models = f"{H}/agent/models.yml"
    open(models, "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", open(models).read()))
    subprocess.Popen(["python3", MOCK, str(PORT), f"{H}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=ROOT)
    time.sleep(0.5)
    for n, d in zip("ab", W):
        sh(f'tmux new-session -d -s {TAG}-{n} -x 160 -y 50 -c {d} "env HOME={H} GJC_CODING_AGENT_DIR={H}/agent GJC_NOTIFY=off {ORIG} --model mock/m 2>{H}/host-{n}.stderr"')
        time.sleep(2)
    deadline = time.time() + 40
    while time.time() < deadline:
        if os.path.exists(f"{H}/agent/sdk/broker.json") and all(sh(f"ls {d}/.gjc/state/sdk/*.json").returncode == 0 for d in W):
            break
        time.sleep(0.5)
    time.sleep(3)
    ids = []
    for d in W:
        files = sorted(os.listdir(f"{d}/.gjc/state/sdk"))
        ids.append(next(f[:-5] for f in files if f.endswith(".json") and not f.endswith(".lifecycle.json")))
    return ids


def start_rust():
    """원본 브로커를 내린 같은 agent 디렉터리에서 Rust 브로커를 띄운다(색인의 직접 세션 GC 울타리 행이 agent 디렉터리 경로를 가리키므로 복사본으로는 모호 판정이 달라진다)."""
    env = {**os.environ, "HOME": H, "GJC_CODING_AGENT_DIR": f"{H}/agent"}
    log = open(f"{H2}-broker.log", "wb")
    proc = subprocess.Popen([RUST, "sdk", "broker", "run", "--agent-dir", f"{H}/agent"], cwd=H, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    path = f"{H}/agent/sdk/broker.json"
    deadline = time.time() + 40
    while time.time() < deadline and proc.poll() is None:
        try:
            disc = json.load(open(path))
            if disc.get("packageGeneration", "").startswith("gjcn-"):
                return proc, disc
        except (OSError, ValueError):
            pass
        time.sleep(0.1)
    raise SystemExit("Rust 브로커 broker.json이 나타나지 않았다: " + open(f"{H2}-broker.log", errors="replace").read()[-500:])


class Conn:
    def __init__(self, disc):
        self.s, _ = ws_connect(disc["port"], disc["token"])
        ws_recv(self.s)
        self.n = 0

    def call(self, op, inp=None, key=None):
        self.n += 1
        frame = {"type": "broker_request", "id": f"r{self.n}", "operation": op, "input": {} if inp is None else inp}
        if key is not None:
            frame["idempotencyKey"] = key
        ws_send(self.s, json.dumps(frame))
        kind, text = ws_recv(self.s)
        return json.loads(text) if kind == "text" else {"closed": text}


def norm(value, ctx):
    if isinstance(value, dict):
        return {k: ("<ms>" if k in ("lastHeartbeatAt", "endpointMtimeMs", "at", "issuedAt", "expiresAt") and isinstance(v, (int, float)) else norm(v, ctx)) for k, v in value.items()}
    if isinstance(value, list):
        return [norm(v, ctx) for v in value]
    if isinstance(value, str):
        for key, placeholder in ctx.items():
            if key and key in value:
                value = value.replace(key, placeholder)
        return value
    if isinstance(value, float) and value >= 10**12:
        return "<ms>"
    return value


def scenario(conn, ids, ctx):
    """같은 요청 열. 쪽 커서는 값이 아니라 존재 여부로, 이어 읽기는 실제 커서를 따라간다."""
    s1, s2 = ids
    out = {}
    call = lambda name, op, inp=None, key=None: out.__setitem__(name, norm(conn.call(op, inp, key), ctx))
    call("list.all", "session.list")
    call("list.cwd_w1", "session.list", {"cwd": W[0]})
    call("list.resolve_hit", "session.list", {"resolveSessionId": s1})
    call("list.resolve_miss", "session.list", {"resolveSessionId": "nope"})
    call("list.scope_bogus", "session.list", {"scope": "bogus"})
    call("list.scope_cwd_no_cwd", "session.list", {"scope": "cwd"})
    call("list.scope_worktree", "session.list", {"scope": "worktree", "cwd": W[0]})
    call("list.limit0", "session.list", {"limit": 0})
    call("list.limit101", "session.list", {"limit": 101})
    call("list.cursor_bad", "session.list", {"cursor": "bad"})
    call("list.cursor_not_string", "session.list", {"cursor": 5})
    call("list.migration", "session.list", {"directoryMigration": True})
    first = conn.call("session.list", {"limit": 1})
    out["list.page1"] = norm(first, {**ctx, first.get("result", {}).get("continuationCursor") or "\0": "<cursor>"})
    cursor = first.get("result", {}).get("continuationCursor")
    if cursor:
        second = conn.call("session.list", {"limit": 1, "cursor": cursor})
        out["list.page2"] = norm(second, {**ctx, second.get("result", {}).get("continuationCursor") or "\0": "<cursor2>"})
        out["list.cursor_limit_mismatch"] = norm(conn.call("session.list", {"limit": 2, "cursor": cursor}), ctx)
        out["list.cursor_cwd_mismatch"] = norm(conn.call("session.list", {"limit": 1, "cursor": cursor, "cwd": W[1]}), ctx)
    call("endpoint.live", "session.get_endpoint", {"sessionId": s1})
    call("endpoint.missing", "session.get_endpoint", {"sessionId": "nope"})
    call("endpoint.no_session", "session.get_endpoint", {})
    call("endpoint.generation_only", "session.get_endpoint", {"sessionId": s1, "endpointGeneration": 1})
    call("endpoint.stale_authority", "session.get_endpoint", {"sessionId": s1, "endpointGeneration": 1, "endpointIncarnation": "a" * 64})
    call("endpoint.bad_hash", "session.get_endpoint", {"sessionId": s1, "endpointGeneration": 1, "endpointIncarnation": "ABC"})
    call("control.abort_k1", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": {}}, "k1")
    call("control.abort_k1_again", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": {}}, "k1")
    call("control.abort_k2", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": {}}, "k2")
    call("control.same_key_other_session", "session.control", {"sessionId": s2, "operation": "turn.abort", "input": {}}, "k1")
    call("control.no_key", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": {}})
    call("control.missing_session", "session.control", {"sessionId": "nope", "operation": "turn.abort", "input": {}}, "k3")
    call("control.bad_operation", "session.control", {"sessionId": s1, "operation": "nope.op", "input": {}}, "k4")
    call("control.bad_input", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": []}, "k5")
    call("control.long_key", "session.control", {"sessionId": s1, "operation": "turn.abort", "input": {}}, "x" * 129)
    call("model.known", "model.resolve", {"model": "mock/m"})
    call("model.unknown", "model.resolve", {"model": "nope/x"})
    call("model.none", "model.resolve", {})
    call("model.not_string", "model.resolve", {"model": 5})
    return out


def flat(obj, prefix=""):
    if isinstance(obj, dict):
        for k, v in obj.items():
            yield from flat(v, f"{prefix}{k}.")
    elif isinstance(obj, list):
        for i, v in enumerate(obj):
            yield from flat(v, f"{prefix}{i}.")
    else:
        yield f"{prefix[:-1]} = {json.dumps(obj, ensure_ascii=False)}"


def cli(binary, cwd, args, stdin=None):
    env = {**os.environ, "HOME": H, "GJC_CODING_AGENT_DIR": f"{H}/agent", "GJC_NOTIFY": "off"}
    p = subprocess.run([binary, *args], cwd=cwd, env=env, capture_output=True, text=True, input=stdin, timeout=90)
    return p.returncode, p.stdout, p.stderr


def cli_norm(text, ids):
    text = re.sub(r'"id":"(?:[0-9a-f-]{36}|(?:ctl|qry|sdk)-\d+)"', '"id":"<id>"', text)
    text = re.sub(r'"continuationCursor":"[^"]*"', '"continuationCursor":"<cursor>"', text)
    text = re.sub(r"\b1[0-9]{12}(?:\.[0-9]+)?\b", "<ms>", text)
    text = re.sub(r'"indexSeq":\d+', '"indexSeq":<n>', text)
    return text


def main():
    before = operational()
    ids = setup_original()
    print("세션:", ids)
    disc_orig = json.load(open(f"{H}/agent/sdk/broker.json"))
    ctx = {ids[0]: "<s1>", ids[1]: "<s2>", disc_orig["token"]: "<token>", str(disc_orig["port"]): "<port>"}
    # 1) 원본 브로커: 요청 열
    conn = Conn(disc_orig)
    results = {"orig": scenario(conn, ids, ctx)}
    conn.s.close()
    # 2) CLI 견주기: 원본 브로커 하나에 원본 CLI와 gjcn이 차례로 붙는다(gjcn은 붙기만 하고 은퇴시키지 않는다).
    s1, s2 = ids
    cases = [
        ["list", "--scope", "all", "--json"], ["list", "--scope", "cwd", "--repo", W[0]], ["list", "--scope", "repo"], ["list", "--scope", "bogus"],
        ["inspect", s1], ["inspect", "nope", "--json"], ["status", s1, "abc123"], ["status", "nope", "abc", "--json"], ["status", s1],
        ["raw", "query", s1, "--query", "session.metadata"], ["raw", "query", s1, "--query", "nope.q"], ["raw", "query", "nope", "--query", "session.metadata", "--json"],
        ["raw", "query", s1, "--query", "turn.prompt_status", "--json-input", '{"kind":"prompt","clientRef":"zz"}'],
        ["raw", "control", s1, "--op", "turn.abort"], ["raw", "control", s1, "--op", "bash.execute"], ["raw", "control", s1, "--op", "turn.steer", "--json-input", '{"text":""}'],
        ["raw", "control", s1, "--op", "turn.abort", "--json-input", '{"operator":true,"mode":"terminal"}'],
        ["raw", "control", s1, "--op", "turn.abort", "--json-input", '{"operator":true,"mode":"terminal"}', "--confirm", "--idempotency-key", "kq"],
        ["raw", "global", "--op", "session.list", "--page", "--limit", "1"], ["raw", "global", "--op", "session.list", "--limit", "1"], ["raw", "global", "--op", "session.get_endpoint"],
        ["raw", "global", "--op", "session.spawn"], ["raw", "global", "--op", "session.close"], ["raw", "global", "--op", "broker.status"],
        ["send", s1, "--text", " "], ["send", "nope", "--text", "hi", "--op-ref", "r1", "--json"], ["send", s1, "--text", "x", "--json-input", '{"text":"y"}'],
        ["tail", "nope", "--json"], ["tail", s1, "--cursor", "c"], ["list", "--bogus"],
    ]
    mismatched = 0
    for args in cases:
        ro, oo, eo = cli(ORIG, W[0], ["sdk", "session", *args])
        rn, on, en = cli(RUST, W[0], ["sdk", "session", *args])
        same = ro == rn and cli_norm(oo, ids) == cli_norm(on, ids) and cli_norm(eo, ids) == cli_norm(en, ids)
        if not same:
            mismatched += 1
            print(f"CLI DIFF {' '.join(args)}: rc {ro}/{rn}")
            print("  O:", cli_norm(oo, ids)[:300].replace("\n", "⏎"), "|", cli_norm(eo, ids)[:200].replace("\n", "⏎"))
            print("  N:", cli_norm(on, ids)[:300].replace("\n", "⏎"), "|", cli_norm(en, ids)[:200].replace("\n", "⏎"))
    print(f"CLI {len(cases)}건 중 다른 것 {mismatched}건")
    # 3) 원본 브로커를 내리고 같은 디렉터리에서 Rust 브로커를 띄워 같은 요청 열
    conn = Conn(disc_orig)
    conn.call("broker.shutdown")
    conn.s.close()
    deadline = time.time() + 20
    while time.time() < deadline and os.path.exists(f"{H}/agent/sdk/broker.json"):
        time.sleep(0.05)
    proc, disc_rust = start_rust()
    ctx[disc_rust["token"]] = "<token>"
    ctx[str(disc_rust["port"])] = "<port>"
    conn = Conn(disc_rust)
    results["rust"] = scenario(conn, ids, ctx)
    conn.call("broker.shutdown")
    conn.s.close()
    proc.wait(timeout=20)
    a, b = results["orig"], results["rust"]
    diffs = 0
    for key in a:
        la, lb = sorted(flat(a[key])), sorted(flat(b.get(key)))
        if la != lb:
            diffs += 1
            print(f"DIFF {key}")
            for x in la:
                if x not in lb:
                    print("  ORIG만:", x[:260])
            for x in lb:
                if x not in la:
                    print("  RUST만:", x[:260])
    print(f"브로커 요청 {len(a)}개 중 다른 것 {diffs}개")
    teardown()
    print("운영 broker.json pid·startedAt 전후:", before, operational())
    sys.exit(0 if before == operational() else 1)


if __name__ == "__main__":
    main()
