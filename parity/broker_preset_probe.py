#!/usr/bin/env python3
"""브로커 modelPreset 검증 대조: session.create·fork·resume의 modelPreset을 원본 브로커와 gjcn 브로커에 같은 대본으로 보내 응답을 비교한다.

사용: python3 parity/broker_preset_probe.py [--tag bpp] [--rust 경로]
시드 4가지(레지스트리 없음·수락된 레지스트리·손상 레지스트리·깨진 models.yml)에서 같은 요청을 보낸다.
모의 프로바이더는 bench/discord_ask_mock.py를 자체 포트로 띄운다. HOME·agent-dir은 /tmp 아래로 격리한다.
"""
import json, os, re, shutil, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ws_connect, ws_send, ws_recv

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = sys.argv[sys.argv.index("--rust") + 1] if "--rust" in sys.argv else f"{ROOT}/gjcn/target/debug/gjcn"
TAG = sys.argv[sys.argv.index("--tag") + 1] if "--tag" in sys.argv else "bpp"
PORT = 35740 + (sum(map(ord, TAG)) % 50)
SEEDS = {"plain": "/tmp/tbfollow", "reg": "/tmp/tbreg", "regbad": "/tmp/tbregbad", "badyml": "/tmp/tbfollow"}
PROFILE_YML = """profiles:
  mockp:
    display_name: Mock profile
    required_providers: [mock]
    model_mapping:
      default: mock/m
"""


def setup(name, seed):
    home = f"/tmp/{TAG}-{name}-h"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if os.path.isdir("/root/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    agent = f"{home}/agent"
    shutil.copytree(f"{SEEDS[seed]}/agent", agent, ignore=shutil.ignore_patterns("sdk", "*.db-wal", "*.db-shm"))
    models = open(f"{agent}/models.yml").read().replace("35665", str(PORT))
    if seed == "badyml":
        models += "profiles: [this is: not a map\n"
    else:
        models += PROFILE_YML
    open(f"{agent}/models.yml", "w").write(models)
    return home, agent, {**os.environ, "HOME": home, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off"}


def start(cmd, home, agent, env):
    log = open(f"{home}/broker.log", "ab")
    p = subprocess.Popen(cmd + ["sdk", "broker", "run", "--agent-dir", agent], cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    t = time.time() + 40
    while time.time() < t and p.poll() is None:
        try:
            d = json.load(open(f"{agent}/sdk/broker.json"))
            if d.get("pid"):
                return p, d
        except Exception:
            pass
        time.sleep(0.1)
    raise SystemExit("no broker: " + open(f"{home}/broker.log", errors="replace").read()[-500:])


class Conn:
    def __init__(self, d):
        self.s, _ = ws_connect(d["port"], d["token"])
        ws_recv(self.s)
        self.n = 0

    def call(self, op, inp=None, **k):
        self.n += 1
        ws_send(self.s, json.dumps({"type": "broker_request", "id": f"i{self.n}", "operation": op, "input": inp or {}, **k}))
        kind, text = ws_recv(self.s)
        return json.loads(text) if kind == "text" else {"closed": text}


def mask(o):
    t = json.dumps(o, ensure_ascii=False, sort_keys=True)
    t = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", t)
    t = re.sub(r"lc-[0-9a-f]{32}", "<lc>", t)
    t = re.sub(r'("(?:pid|endpointGeneration|endpointMtimeMs|port|at|lastHeartbeatAt|indexSeq|startedAt)": )[0-9.]+', r"\1N", t)
    t = re.sub(r'("(?:endpointIncarnation|token|processIncarnation|hostIncarnation|endpointFileId)": )"[^"]*"', r'\1"X"', t)
    t = re.sub(r'"endpoint": \{[^{}]*\}', '"endpoint": <endpoint>', t)
    t = re.sub(r"/tmp/[a-z]+-[a-z]+-h", "/H", t)
    t = re.sub(r"\b[0-9a-f]{40,}\b", "<hex>", t)
    t = re.sub(r"\d{13}", "<ms>", t)
    return t


def child_request(pid):
    """살아 있는 호스트 자식이 받은 생명주기 요청의 모델 관련 칸."""
    try:
        env = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
        argv = [a.decode() for a in open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0") if a]
    except OSError:
        return "gone"
    req = [e.decode().split("=", 1)[1] for e in env if e.startswith(b"GJC_SDK_LIFECYCLE_REQUEST=")]
    rj = json.loads(req[0]) if req else {}
    flags = [argv[i + 1] for i, a in enumerate(argv[:-1]) if a == "--mpreset"]
    return {"request": {k: rj.get(k) for k in ("modelPreset", "modelId") if k in rj}, "mpresetArg": flags}


def scenario(cmd, seed):
    out = []
    home, agent, env = setup(seed, seed)
    p, d = start(cmd, home, agent, env)
    c = Conn(d)
    work = f"{home}/work"
    os.makedirs(work, exist_ok=True)
    seq = [0]

    def create(label, extra, op="session.create", model=True):
        seq[0] += 1
        inp = {"cwd": work, **({"modelId": "mock/m"} if model else {})}
        inp.update(extra)
        r = c.call(op, inp, idempotencyKey=f"k{seq[0]}")
        out.append(f"{seed}/{label}: {mask(r)}")
        return r

    create("unknown", {"modelPreset": "nope"})
    create("unknown-no-model", {"modelPreset": "nope"}, model=False)
    create("control-chars", {"modelPreset": "zz\u0007\u200bＡ"})
    create("long", {"modelPreset": "x" * 300})
    create("empty", {"modelPreset": ""})
    create("number", {"modelPreset": 5})
    create("unknown-bad-model", {"modelPreset": "nope", "modelId": ""})
    create("case", {"modelPreset": "MOCKP"})
    r = create("user-profile", {"modelPreset": "mockp"}, model=False)
    sid = None
    if r.get("ok"):
        sid = r["result"]["sessionId"]
        out.append(f"{seed}/user-profile-child: {json.dumps(child_request(r['result'].get('pid')), sort_keys=True)}")
        c.call("session.close", {"sessionId": sid}, idempotencyKey="close-a")
        time.sleep(1)
    r = create("legacy-alias-with-model", {"modelPreset": "codex-standard"})
    # 같은 멱등 키로 다시 보내면 장부에 남은 실패 응답(영수증 포함)을 그대로 돌려준다.
    again = c.call("session.create", {"cwd": work, "modelId": "mock/m", "modelPreset": "codex-standard"}, idempotencyKey=f"k{seq[0]}")
    strip = lambda v: {k: x for k, x in v.items() if k != "id"} if isinstance(v, dict) else v
    out.append(f"{seed}/legacy-alias-replay: same={mask(strip(again)) == mask(strip(r))} {mask(strip(again))[:300]}")
    if r.get("ok"):
        out.append(f"{seed}/legacy-alias-child: {json.dumps(child_request(r['result'].get('pid')), sort_keys=True)}")
        c.call("session.close", {"sessionId": r["result"]["sessionId"]}, idempotencyKey="close-b")
        time.sleep(1)
    if sid:
        create("fork-unknown", {"modelPreset": "nope", "sessionId": sid}, op="session.fork")
        create("resume-unknown", {"modelPreset": "nope", "sessionId": sid}, op="session.resume")
    c.call("broker.shutdown")
    try:
        p.wait(15)
    except subprocess.TimeoutExpired:
        p.kill()
    return out


def main():
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"/tmp/{TAG}-mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    res = {"orig": [], "rust": []}
    try:
        time.sleep(0.5)
        for seed in SEEDS:
            res["orig"] += scenario([ORIG], seed)
            res["rust"] += scenario([RUST], seed)
    finally:
        mock.terminate()
    diffs = 0
    for a, b in zip(res["orig"], res["rust"]):
        if a == b:
            print("같음", a[:160])
        else:
            diffs += 1
            print("DIFF\n  orig:", a[:900], "\n  rust:", b[:900])
    if len(res["orig"]) != len(res["rust"]):
        diffs += 1
        print("LEN", len(res["orig"]), len(res["rust"]))
    os.makedirs(f"{ROOT}/parity/out", exist_ok=True)
    for n in res:
        open(f"{ROOT}/parity/out/preset-{TAG}-{n}.txt", "w").write("\n".join(res[n]) + "\n")
    print(f"사례 {len(res['orig'])}개, 차이 {diffs}")


if __name__ == "__main__":
    main()
