#!/usr/bin/env python3
"""SDK 브로커 `session.spawn` 정합 시험: 원본(.orig/gjc-0.20.0) 브로커와 Rust(gjcn) 브로커에 같은 요청 열을 보내 정규화한 응답과 상태 파일
(spawn-authority.jsonl, lifecycle-ledger.jsonl)을 견준다. 원본은 두 번 돌려 흔들림을 가른다(두 번 다르면 그 칸은 비교에서 뺀다).

마스터 권한은 원본 마스터 TUI(`gjc --master`) 메모리에만 있다. 그래서 양쪽 모두 같은 원본 마스터 TUI를 쓴다: 브로커(원본 또는 Rust)를 먼저 띄우고
마스터가 그 브로커에 붙게 한 뒤, 마스터의 Bash 도구가 `gjc sdk spawn …`을 돌리게 모의 모델에 시킨다. 권한이 없는 경로(잘못된 입력·잘못된 권한·한도 초과)는
브로커에 WebSocket으로 직접 보낸다. 양쪽 브로커 모두 기판은 tmux로 맞춘다(원본·Rust 둘 다 PATH에 tmux가 있고, 브로커는 이 탐침 전용 TMUX_TMPDIR, 탐침 자신은 -S 소켓으로 고정한다). 실행: systemd-run --scope --slice=gjcn-work.slice --unit=gjc-probe-spw -- gjcn/tools/slice/tmux-sandbox python3 parity/broker_spawn_probe.py — 스코프 이름이 gjc-*여야 tmux 서버 cgroup이 safe로 증명된다(run-*.scope면 양쪽 다 target_server_unverifiable).

운영 `/root/.gjc`에는 쓰지 않는다(HOME·GJC_CODING_AGENT_DIR을 /tmp/spw-* 로 격리). 사용: broker_spawn_probe.py [rust 바이너리]
"""
import json, os, re, shlex, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ORIG, OPERATIONAL, RUST, ROOT, ws_connect, ws_recv, ws_send  # noqa: E402

TAG = "spw"
H = f"/tmp/{TAG}-h"
PORT = 19203
W = [f"/tmp/{TAG}-w1", f"/tmp/{TAG}-w2", f"/tmp/{TAG}-w3"]
MOCK = os.path.join(ROOT, "bench", "discord_ask_mock.py")
SEED = "/tmp/tbfollow"
BIN = f"/tmp/{TAG}-bin"  # 기본 PATH + tmux(원본 브로커가 tmux 기판을 고르게)
TMXDIR = f"/tmp/{TAG}-tmux"  # 이 탐침 전용 tmux 소켓 폴더 — 사용자 서버(/tmp/tmux-0/default)에는 절대 닿지 않는다.
GENERATION = "0.20.0"
CMD_N = 0
os.makedirs(TMXDIR, mode=0o700, exist_ok=True)
os.environ.pop("TMUX", None)
os.environ["TMUX_TMPDIR"] = TMXDIR
# 탐침 자신의 tmux 명령은 소켓을 -S로 고정한다(브로커가 TMUX_TMPDIR로 고르는 서버와 같은 파일). TMUX_TMPDIR만 믿지 않는다.
SOCK = f"{TMXDIR}/tmux-{os.getuid()}/default"
TMX = f"tmux -S {SOCK}"


def sh(cmd, **k):
    return subprocess.run(cmd, shell=True, capture_output=True, text=True, **k)


def operational():
    try:
        d = json.load(open(OPERATIONAL))
        return d.get("pid"), d.get("startedAt")
    except (OSError, ValueError):
        return None


def op_index_lines():
    """운영 세션 색인의 비-하트비트 줄 수. 사용자 세션이 주기적으로 쓰는 host_heartbeat는 잡음이라 뺀다."""
    try:
        return sum(1 for line in open("/root/.gjc/agent/sdk/sessions/index.jsonl") if '"host_heartbeat"' not in line)
    except OSError:
        return -1


def teardown():
    sh(f'pkill -TERM -f "/tmp/{TAG}-h"; pkill -TERM -f "discord_ask_mock.py {PORT}"; pkill -TERM -f "/tmp/{TAG}-w"')
    if os.path.exists(SOCK):
        sh(f"{TMX} kill-session -t ={TAG}-a")
    time.sleep(0.5)
    # 탐침 전용 서버 통째로 정리한다(관리형 spawn이 남긴 세션까지). 사용자 서버는 다른 소켓이라 영향이 없다.
    if os.path.exists(SOCK):
        sh(f"{TMX} kill-server")
    sh(f'pkill -KILL -f "/tmp/{TAG}-h"')


def fresh_home():
    for d in (H, *W):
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
    text = re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", open(models).read())
    # spawn의 modelPreset 검증 대조용 사용자 프로필.
    text += "profiles:\n  mockp:\n    required_providers: [mock]\n    model_mapping:\n      default: mock/m\n"
    open(models, "w").write(text)


def start_broker(kind):
    log = open(f"{H}/broker.log", "wb")
    if kind == "orig":
        env = {**os.environ, "HOME": H, "GJC_CODING_AGENT_DIR": f"{H}/agent", "PATH": f"{BIN}:/usr/local/bin", "GJC_NOTIFY": "off"}
        cmd = [ORIG, "sdk", "broker", "run", "--agent-dir", f"{H}/agent"]
    else:
        env = {**os.environ, "HOME": H, "GJC_CODING_AGENT_DIR": f"{H}/agent", "GJC_BROKER_TEST_PACKAGE_GENERATION": GENERATION, "GJC_NOTIFY": "off"}
        cmd = [RUST, "sdk", "broker", "run", "--agent-dir", f"{H}/agent"]
    proc = subprocess.Popen(cmd, cwd=H, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
    path = f"{H}/agent/sdk/broker.json"
    deadline = time.time() + 40
    while time.time() < deadline and proc.poll() is None:
        try:
            disc = json.load(open(path))
            if disc.get("pid"):
                return proc, disc
        except (OSError, ValueError):
            pass
        time.sleep(0.1)
    raise SystemExit("브로커 broker.json이 나타나지 않았다: " + open(f"{H}/broker.log", errors="replace").read()[-500:])


def start_master():
    os.makedirs(os.path.dirname(SOCK), mode=0o700, exist_ok=True)
    sh(f'{TMX} new-session -d -s {TAG}-a -x 200 -y 50 -c {W[0]} "env HOME={H} GJC_CODING_AGENT_DIR={H}/agent GJC_NOTIFY=off {ORIG} --master --model mock/m 2>{H}/host-a.stderr"')
    deadline = time.time() + 40
    while time.time() < deadline:
        if sh(f"ls {W[0]}/.gjc/state/sdk/*.json").returncode == 0:
            break
        time.sleep(0.5)
    time.sleep(4)
    settle(5.0, 90)
    files = sorted(os.listdir(f"{W[0]}/.gjc/state/sdk"))
    return next(f[:-5] for f in files if f.endswith(".json") and not f.endswith(".lifecycle.json") and ".lifecycle." not in f)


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


def mock_results():
    """모의 서버가 본 도구 결과 글(spawn 명령의 stdout)."""
    out = []
    try:
        for line in open(f"{H}/mock.jsonl"):
            row = json.loads(line)
            if row.get("tool_result"):
                out.append(row["tool_result"])
    except OSError:
        pass
    return out


def settle(quiet=3.0, limit=60):
    """모의 서버로 가는 요청이 quiet초 동안 없을 때까지 기다린다(마스터가 한가해졌다는 뜻)."""
    last, since = -1, time.time()
    deadline = time.time() + limit
    while time.time() < deadline:
        try:
            n = sum(1 for _ in open(f"{H}/mock.jsonl"))
        except OSError:
            n = 0
        if n != last:
            last, since = n, time.time()
        elif time.time() - since >= quiet:
            return
        time.sleep(0.3)


def master_spawn(args, wait=150):
    """마스터 TUI의 Bash 도구가 `gjc sdk spawn <args> --json` 한 줄을 돌리게 하고 모의 서버가 본 도구 결과(JSON)를 돌려준다.
    마스터는 권한을 '엄격한 직접 spawn 명령'(리다이렉트·`;` 없는 한 줄)에만 준다. 메시지 직후 동료 알림이 끼면 그 턴이 끊겨 도구가 안 돌기도 하므로
    도구 결과가 안 보이면 한가해진 뒤 같은 명령을 다시 보낸다(spawn은 멱등 키로 안전하다)."""
    command = f"gjc sdk spawn {args} --json"

    def answer():
        try:
            rows = [json.loads(line) for line in open(f"{H}/mock.jsonl")]
        except OSError:
            return None
        for row in rows:
            if row.get("tool_result") and row.get("text", "").endswith(command):
                return row["tool_result"]
        return None

    deadline = time.time() + wait
    while time.time() < deadline:
        settle()
        sh(f"{TMX} send-keys -t {TAG}-a -l -- {shlex.quote('실행: ' + command)}")
        time.sleep(0.3)
        sh(f"{TMX} send-keys -t {TAG}-a Enter")
        t0 = time.time()
        while time.time() - t0 < 30:
            got = answer()
            if got:
                return got
            time.sleep(0.5)
    return "<시간 초과> " + sh(f"{TMX} capture-pane -p -J -t {TAG}-a").stdout[-300:]


def read_jsonl(path):
    try:
        return [json.loads(line) for line in open(path) if line.strip()]
    except OSError:
        return []


IDLIKE = re.compile(r"^[A-Za-z0-9_-]{20,}$")


UUIDS = {}
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def norm_value(key, value, ctx):
    if isinstance(value, (int, float)) and not isinstance(value, bool) and value >= 10**9:
        return "<n>"
    if isinstance(value, str):
        value = UUID.sub(lambda m: UUIDS.setdefault(m.group(0), f"<uuid{len(UUIDS)}>"), value)
        for secret, placeholder in ctx.items():
            if secret and secret in value:
                value = value.replace(secret, placeholder)
        if key in ("claimId", "authorityId", "clientRef", "commandId", "turnId", "preSendLease", "epoch", "requestBindingMac", "bindingMac", "integrity", "identity", "requestHash", "providerIdentity", "ownerGeneration", "processIncarnation", "endpointIncarnation", "lifecycleIdentity"):
            return f"<{key}>"
    return value


def norm(obj, ctx, key=""):
    if isinstance(obj, dict):
        return {k: norm(v, ctx, k) for k, v in obj.items()}
    if isinstance(obj, list):
        return [norm(v, ctx, key) for v in obj]
    return norm_value(key, obj, ctx)


def shape(row):
    """저널 한 줄에서 상태·키 모양만: 값은 매번 다르다."""
    claim = row.get("claim", {})
    out = {"keys": sorted(row), "claimKeys": sorted(claim), "state": claim.get("state"), "seedPhase": (claim.get("seed") or {}).get("phase"), "seedKeys": sorted(claim.get("seed") or {}),
           "leaseStatus": (claim.get("preSendLease") or {}).get("status"), "failure": claim.get("failure")}
    if "authority" in row:
        a = row["authority"]
        out["authorityKeys"] = sorted(a)
        out["closeState"] = a.get("closeState")
        out["substrateKind"] = a.get("substrateKind")
        out["stateFileProofKeys"] = sorted(a.get("stateFileProof", {}))
    if "substrateProof" in claim:
        out["proofKeys"] = sorted(claim["substrateProof"])
    return out


def run(kind):
    """한 브로커 종류에 같은 요청 열을 보내 결과를 모은다."""
    teardown()
    fresh_home()
    UUIDS.clear()
    subprocess.Popen(["python3", MOCK, str(PORT), f"{H}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=ROOT, start_new_session=True)
    time.sleep(0.6)
    proc, disc = start_broker(kind)
    master = start_master()
    conn = Conn(json.load(open(f"{H}/agent/sdk/broker.json")))
    ctx = {master: "<master>", disc["token"]: "<token>", H: "<H>", W[0]: "<W1>", W[1]: "<W2>", W[2]: "<W3>"}
    out = {}

    def call(name, op, inp=None, key=None):
        out[name] = norm(conn.call(op, inp, key), ctx)

    base = {"task": "답글: 안녕", "masterCapability": "x" * 20, "ownerSessionId": master, "attestationEpoch": "e1", "cwd": W[1]}
    # 입력 검사: 원본은 권한 검증 앞에서 거절한다.
    call("spawn.no_key", "session.spawn", base)
    call("spawn.key_too_long", "session.spawn", base, "k" * 513)
    call("spawn.extra_field", "session.spawn", {**base, "extra": 1}, "kA")
    call("spawn.no_task", "session.spawn", {k: v for k, v in base.items() if k != "task"}, "kB")
    call("spawn.empty_task", "session.spawn", {**base, "task": ""}, "kC")
    call("spawn.task_prompt_differ", "session.spawn", {**base, "prompt": "다른 글"}, "kD")
    call("spawn.task_too_long", "session.spawn", {**base, "task": "a" * 1_000_001}, "kE")
    call("spawn.capability_empty", "session.spawn", {**base, "masterCapability": ""}, "kF")
    call("spawn.capability_too_long", "session.spawn", {**base, "masterCapability": "c" * 16385}, "kG")
    call("spawn.owner_bad", "session.spawn", {**base, "ownerSessionId": "../x"}, "kH")
    call("spawn.epoch_empty", "session.spawn", {**base, "attestationEpoch": ""}, "kI")
    call("spawn.epoch_too_long", "session.spawn", {**base, "attestationEpoch": "e" * 513}, "kJ")
    call("spawn.cwd_empty", "session.spawn", {**base, "cwd": ""}, "kK")
    call("spawn.model_blank", "session.spawn", {**base, "modelId": "  "}, "kL")
    call("spawn.preset_empty", "session.spawn", {**base, "modelPreset": ""}, "kM")
    # 권한 없음: 올바른 모양이지만 마스터가 모르는 권한/세대.
    call("spawn.denied_capability", "session.spawn", base, "kN")
    call("spawn.denied_owner", "session.spawn", {**base, "ownerSessionId": "no-such-master"}, "kO")
    call("spawn.denied_epoch", "session.spawn", {**base, "attestationEpoch": "e2"}, "kP")
    call("task.dag", "task.dag", {"action": "status"})
    # 마스터를 통한 정상 생성과 멱등 재생. 같은 키에 다른 작업이면 충돌(원본은 진행 중이 아니라 저장된 claim과 비교한다).
    cases = {
        "master.spawn": f"--cwd {W[1]} --prompt hello --idempotency-key spw-k1",
        "master.replay": f"--cwd {W[1]} --prompt hello --idempotency-key spw-k1",
        "master.conflict": f"--cwd {W[2]} --prompt hello --idempotency-key spw-k1",
        "master.unknown_model": f"--cwd {W[2]} --prompt hello --model nope/x --idempotency-key spw-k2",
        "master.unknown_profile": f"--cwd {W[2]} --prompt hello --profile nope --idempotency-key spw-k3",
        "master.profile": f"--cwd {W[2]} --prompt hello --profile mockp --idempotency-key spw-k4",
    }
    for name, args in cases.items():
        text = master_spawn(args)
        try:
            out[name] = norm(json.loads(first_json(text)), ctx)
        except ValueError:
            out[name] = {"raw": norm(text, ctx)}
    child = out["master.spawn"].get("sessionId")
    out["list.spawnedBy"] = None
    listed = conn.call("session.list", {"cwd": W[1]})
    for row in (listed.get("result") or {}).get("sessions", []):
        if row.get("sessionId") == child or (row.get("spawnedBy") and row["spawnedBy"].get("masterSessionId") == master):
            out["list.spawnedBy"] = norm(row.get("spawnedBy"), ctx)
    # 자식 닫기(spawn으로 만든 자식은 권한 장부를 거쳐 닫힌다).
    real_child = None
    try:
        real_child = json.loads(first_json(mock_results()[-3]))
    except Exception:
        pass
    sids = [r["sessionId"] for r in (listed.get("result") or {}).get("sessions", []) if r.get("spawnedBy")]
    out["close.child"] = norm(conn.call("session.close", {"sessionId": sids[0]}, "spw-close-1"), {**ctx, **{s: "<child>" for s in sids}}) if sids else "<자식 없음>"
    out["close.child_again"] = norm(conn.call("session.close", {"sessionId": sids[0]}, "spw-close-2"), {**ctx, **{s: "<child>" for s in sids}}) if sids else "<자식 없음>"
    time.sleep(1)
    journal = [shape(r) for r in read_jsonl(f"{H}/agent/sdk/spawn-authority.jsonl")]
    ledger = [norm({k: v for k, v in r.items()}, ctx) for r in read_jsonl(f"{H}/agent/sdk/lifecycle-ledger.jsonl") if r.get("spawnAnchor")]
    out["state.journal"] = journal
    out["state.ledger"] = ledger
    out["state.child_dir_files"] = sorted(re.sub(r"[0-9a-f-]{36}", "<id>", f) for f in os.listdir(f"{W[1]}/.gjc/state/sdk") if not f.startswith(".gjc-exact")) if os.path.isdir(f"{W[1]}/.gjc/state/sdk") else []
    teardown_broker(proc)
    return out


def first_json(text):
    start = text.find("{")
    if start < 0:
        return json.dumps({"raw": text})
    depth = 0
    for i in range(start, len(text)):
        depth += {"{": 1, "}": -1}.get(text[i], 0)
        if depth == 0:
            return text[start:i + 1]
    return json.dumps({"raw": text})


def teardown_broker(proc):
    try:
        proc.terminate()
        proc.wait(timeout=10)
    except Exception:
        proc.kill()


def flat(obj, prefix=""):
    if isinstance(obj, dict):
        for k, v in obj.items():
            yield from flat(v, f"{prefix}{k}.")
    elif isinstance(obj, list):
        for i, v in enumerate(obj):
            yield from flat(v, f"{prefix}{i}.")
    else:
        yield f"{prefix[:-1]} = {json.dumps(obj, ensure_ascii=False)}"


# 알려진 차이(기록): 이 칸들은 비교에서 뺀다(접두 일치).
# - task.dag.*: 원본은 task.dag를 권한 검사 뒤에서만 열어두고 invalid_input을 돌린다; Rust는 아직 미이식이라 unknown_operation(기존 기록 차이).
# - close.child*·close.child_again*·state.journal.8.*: 기판은 양쪽 같은 규약(의도 생성→감독자 릴레이→판정 대기→마감 거부)으로 닫지만, 원본의
#   자식(`sdk session-host-internal`)은 SIGTERM을 받고 ~30초 뒤에 끝나서 판정 마감(15s)을 넘겨 close_refused가 되고, gjcn 자식은
#   즉시 끝나서 closed가 된다. 자식 바이너리의 종료 시간 차이지 기판 증명 차이가 아니다(2026-11-24 실측: intent는 양쪽 다 생성,
#   원본 자식은 직접 TERM에도 30초 생존).
EXPECTED_PREFIXES = ("task.dag.", "close.child", "state.journal.8.")


def main():
    before = (operational(), op_index_lines())
    results = {}
    for name, kind in (("orig1", "orig"), ("orig2", "orig"), ("rust", "rust")):
        print(f"== {name} 실행", flush=True)
        results[name] = run(kind)
        json.dump(results[name], open(f"/tmp/{TAG}-{name}.json", "w"), ensure_ascii=False, indent=1)
    teardown()
    a, b, r = (dict(flat(results[n])) if False else {line.split(" = ", 1)[0]: line for line in flat(results[n])} for n in ("orig1", "orig2", "rust"))
    flaky = {k for k in set(a) | set(b) if a.get(k) != b.get(k)}
    print(f"원본 두 번 사이에 다른 칸: {len(flaky)}개")
    for k in sorted(flaky):
        print("  흔들림:", a.get(k, k + " <없음>"), "|", b.get(k, "<없음>"))
    all_diffs = [k for k in sorted(set(a) | set(r)) if k not in flaky and a.get(k) != r.get(k)]
    known = [k for k in all_diffs if k.startswith(EXPECTED_PREFIXES)]
    diffs = [k for k in all_diffs if k not in known]
    print(f"비교한 칸 {len(set(a) | set(r)) - len(flaky)}개, 알려진 차이 {len(known)}개({sorted({k.split('.')[0] + '.' + k.split('.')[1] for k in known})}), 다른 칸 {len(diffs)}개")
    for k in diffs:
        print("  원본:", a.get(k, k + " <없음>"))
        print("  Rust:", r.get(k, k + " <없음>"))
    after = (operational(), op_index_lines())
    print("운영 브로커·색인 변화:", "없음" if before == after else f"있음 {before} -> {after}")
    raise SystemExit(1 if diffs or before != after else 0)


if __name__ == "__main__":
    main()
