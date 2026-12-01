#!/usr/bin/env python3
"""B-coord 대조: 조정자 모양 session.create(서명 키·stateDir·ephemeral·deferred·worktree·검증 오류)를 원본 브로커와 gjcn 브로커에 같은 대본으로 보내
응답·색인 행·호스트 env·요청 JSON·사이드카 파일(Ed25519 서명 검증)을 견준다. 격리 HOME /tmp/bco-<tag>-*, 운영 /root/.gjc는 쓰지 않는다.
사용: python3 parity/broker_coord_probe.py [--tag bco]   (모의 프로바이더는 bench/discord_ask_mock.py를 자체 포트로 띄운다)
"""
import base64, hashlib, json, os, re, shutil, subprocess, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ws_connect, ws_send, ws_recv
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives import serialization as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
TAG = sys.argv[sys.argv.index("--tag") + 1] if "--tag" in sys.argv else "bco"
PORT = 35690 + (sum(map(ord, TAG)) % 50)
SEED = "/tmp/tbfollow"


def setup(name):
    home = f"/tmp/{TAG}-{name}-h"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if os.path.isdir("/root/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    agent = f"{home}/agent"
    shutil.copytree(f"{SEED}/agent", agent, ignore=shutil.ignore_patterns("sdk", "*.db-wal", "*.db-shm"))
    models = open(f"{agent}/models.yml").read().replace("35665", str(PORT))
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


def host_ws(ep):
    s, _ = ws_connect(ep["port"] if "port" in ep else int(ep["url"].rsplit(":", 1)[1].strip("/")), ep["token"])
    ws_recv(s)
    return s


def canonical(v):
    if isinstance(v, list):
        return [canonical(x) for x in v]
    if isinstance(v, dict):
        return {k: canonical(v[k]) for k in sorted(v)}
    return v


def mask(o):
    t = json.dumps(o, ensure_ascii=False)
    t = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", t)
    t = re.sub(r"lc-[0-9a-f]{32}", "<lc>", t)
    t = re.sub(r'("(?:pid|endpointGeneration|endpointMtimeMs|port|at|lastHeartbeatAt|indexSeq|startedAt)": )[0-9.]+', r"\1N", t)
    t = re.sub(r'("(?:endpointIncarnation|token|processIncarnation|hostIncarnation|endpointFileId)": )"[^"]*"', r'\1"X"', t)
    t = re.sub(r'"endpoint": \{[^{}]*\}', '"endpoint": <endpoint>', t)  # endpoint 모양(host/port/startedAt 칸)은 기존 차이라 이 시험 범위 밖
    t = re.sub(r'stderr=\\"[^"]*?\\"', 'stderr=<stderr>', t)
    t = re.sub(r"/tmp/[a-z]+-[a-z]+-h", "/H", t)
    t = re.sub(r"\b[0-9a-f]{64}\b", "<h64>", t)
    t = re.sub(r"\b[0-9a-f]{40,}\b", "<hex>", t)
    t = re.sub(r"\d{13}", "<ms>", t)
    t = re.sub(r"pid=\d+", "pid=N", t)
    return t


def scenario(cmd, name, mock_dir):
    out = []
    home, agent, env = setup(name)
    p, d = start(cmd, home, agent, env)
    c = Conn(d)
    work = f"{home}/work"
    os.makedirs(work, exist_ok=True)
    k = Ed25519PrivateKey.generate()
    der = k.private_bytes(S.Encoding.DER, S.PrivateFormat.PKCS8, S.NoEncryption())
    pub = k.public_key().public_bytes(S.Encoding.DER, S.PublicFormat.SubjectPublicKeyInfo)
    keyid = hashlib.sha256(base64.b64encode(pub)).hexdigest()
    sk = base64.b64encode(der).decode()
    nsdir = f"{home}/ns"
    os.makedirs(nsdir)
    seq = [0]

    def rec(label, v):
        out.append(f"{label}: {mask(v)}")

    def create(label, extra, op="session.create", base=True):
        seq[0] += 1
        inp = {"cwd": work, "modelId": "mock/m"} if base else {}
        inp.update(extra)
        r = c.call(op, inp, idempotencyKey=f"k{seq[0]}")
        rec(label, r)
        return r

    def signed(extra=None):
        i = {"coordinatorStateDir": nsdir, "coordinatorSidecarSigningKey": sk, "coordinatorSidecarKeyId": keyid}
        i.update(extra or {})
        return i

    def prompt(ep, text, ref):
        s = host_ws(ep)
        ws_send(s, json.dumps({"type": "control_request", "id": ref, "operation": "turn.prompt", "input": {"text": text, "clientRef": ref}}))
        t = time.time() + 20
        while time.time() < t:
            kind, txt = ws_recv(s)
            if kind == "text" and '"turn_end"' in txt or (kind == "text" and "agent_end" in txt):
                break
        time.sleep(1.2)
        s.close()

    # 1) 서명 만들기와 호스트 env·요청 JSON
    r = create("signed-create", signed())
    sid = r["result"]["sessionId"]
    pid = r["result"]["pid"]
    envs = [e.decode() for e in open(f"/proc/{pid}/environ", "rb").read().split(b"\0") if e.startswith(b"GJC_COORDINATOR")]
    rec("host-env", sorted(re.sub(r"(SIGNING_KEY=).*", r"\1<key:%s>" % ("match" if sk in e else "MISMATCH"), e) for e in envs))
    req = [e.decode() for e in open(f"/proc/{pid}/environ", "rb").read().split(b"\0") if e.startswith(b"GJC_SDK_LIFECYCLE_REQUEST=")][0].split("=", 1)[1]
    rj = json.loads(req)
    rec("request-keys", [kk for kk in rj])
    rec("request-coordinator", {kk: rj[kk] for kk in rj if kk.startswith("coordinator")})
    rec("request-leaks-key", sk in req)
    rec("state-dir-after-create", sorted(os.listdir(nsdir)))
    # 2) 턴 하나: 서명된 사이드카 파일
    prompt(r["result"]["endpoint"], "안녕", "t1")
    sf = f"{nsdir}/session-states/{sid}.json"
    ok = os.path.exists(sf)
    rec("sidecar-exists", ok)
    if ok:
        doc = json.load(open(sf))
        sig = doc.pop("sidecar_signature", None)
        try:
            k.public_key().verify(base64.b64decode(sig), json.dumps(canonical(doc), separators=(",", ":"), ensure_ascii=False).encode())
            verified = True
        except Exception as e:
            verified = repr(e)
        rec("sidecar-verified", verified)
        rec("sidecar-keys", sorted(doc))
        rec("sidecar-key-id", doc.get("sidecar_key_id") == keyid)
        rec("sidecar-fields", {kk: doc.get(kk) for kk in ("state", "source", "event", "live", "session_id")} | {"session_id": doc.get("session_id") == sid})
        # 3) 변조한 표지는 덮지 않는다
        raw = open(sf).read()
        tampered = json.loads(raw)
        tampered["updated_at"] = "TAMPERED"
        open(sf, "w").write(json.dumps(tampered) + "\n")
        before = open(sf).read()
        prompt(r["result"]["endpoint"], "다시", "t2")
        after = json.load(open(sf))
        rec("tampered-kept", {"same-bytes": open(sf).read() == before, "updated_at": after.get("updated_at"), "signature-still-bad": after.get("sidecar_signature") == tampered.get("sidecar_signature")})
        rec("tampered-sidecar-files", sorted(os.listdir(f"{nsdir}/session-states")))
    # 4) 색인 행
    rows = c.call("session.list", {})["result"]["sessions"]
    rec("index-row-keys", sorted(rows[0]) if rows else None)
    c.call("session.close", {"sessionId": sid}, idempotencyKey="close1")
    time.sleep(1)
    # 5) 입력 검증 행렬
    create("ephemeral-string", {"ephemeral": "yes"})
    create("ephemeral-fork", {"ephemeral": True, "sessionId": sid}, op="session.fork")
    create("ephemeral-resume", {"ephemeral": True, "sessionId": sid}, op="session.resume")
    create("ephemeral-false", {"ephemeral": False, "cwd": work + "/e0"} if False else {"ephemeral": False})
    create("readiness-bad", {"readiness": "later"})
    create("readiness-immediate", {"readiness": "immediate"})
    create("readiness-deferred-resume", {"readiness": "deferred", "sessionId": sid}, op="session.resume")
    create("state-only", {"coordinatorStateDir": nsdir})
    create("key-only", {"coordinatorSidecarSigningKey": sk})
    create("keyid-only", {"coordinatorSidecarKeyId": keyid})
    create("bad-keyid", signed({"coordinatorSidecarKeyId": "XYZ"}))
    create("empty-key", signed({"coordinatorSidecarSigningKey": ""}))
    create("empty-statedir", signed({"coordinatorStateDir": ""}))
    create("statedir-number", signed({"coordinatorStateDir": 5}))
    create("bad-coord-session-id", {"coordinatorSessionId": "bad id!"})
    create("long-branch", {"coordinatorSessionBranch": "b" * 513})
    # 6) 임시 세션
    rec("capabilities", c.call("broker.status")["result"].get("capabilities"))
    r = create("ephemeral-create", {"ephemeral": True})
    if r.get("ok"):
        esid = r["result"]["sessionId"]
        time.sleep(0.5)
        prompt(r["result"]["endpoint"], "안녕", "e1")
        rows = [x for x in c.call("session.list", {})["result"]["sessions"] if x["sessionId"] == esid]
        rec("ephemeral-row", {kk: rows[0].get(kk) for kk in ("ephemeral", "live", "terminal")} if rows else None)
        found = subprocess.run(["find", f"{agent}/sessions", work, "-name", f"*{esid}*"], capture_output=True, text=True).stdout.split()
        rec("ephemeral-files", sorted(mask(re.sub(r"^.*/", "", f)) for f in found if ".sdk-reconciliation" not in f))
        reg = [json.loads(l) for l in open(f"{agent}/sdk/sessions/index.jsonl")] if os.path.exists(f"{agent}/sdk/sessions/index.jsonl") else []
        rec("ephemeral-registered", [[kk for kk in e if kk not in ("indexSeq", "ts")] for e in reg if e.get("sessionId") == esid and e.get("type") == "host_registered"])
        c.call("session.close", {"sessionId": esid}, idempotencyKey="close2")
        time.sleep(1)
    # 7) 대기 준비·워크트리
    create("deferred", {"readiness": "deferred"})
    r = create("worktree-target", {"worktree": {"enabled": True}})
    create("worktree-bad", {"worktree": "x"})
    c.call("broker.shutdown")
    p.wait(15)
    return out


def main():
    os.makedirs("/tmp/bco-mock", exist_ok=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"/tmp/{TAG}-mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.6)
    def ident():
        try:
            d = json.load(open("/root/.gjc/agent/sdk/broker.json"))
            return (d.get("pid"), d.get("startedAt"))
        except Exception:
            return None
    before = ident()
    try:
        res = {}
        for name, cmd in (("orig", [ORIG]), ("rust", [RUST])):
            res[name] = scenario(cmd, name, None)
    finally:
        mock.terminate()
    after = ident()
    diffs = 0
    for a, b in zip(res["orig"], res["rust"]):
        if a != b:
            diffs += 1
            print("DIFF\n  orig:", a[:700], "\n  rust:", b[:700])
    if len(res["orig"]) != len(res["rust"]):
        diffs += 1
        print("LEN", len(res["orig"]), len(res["rust"]))
    os.makedirs(f"{ROOT}/parity/out", exist_ok=True)
    for n in res:
        open(f"{ROOT}/parity/out/coord-{TAG}-{n}.txt", "w").write("\n".join(res[n]) + "\n")
    print(f"사례 {len(res['orig'])}개, 차이 {diffs}, 운영 broker pid/startedAt {before} {'동일' if before == after else '변경됨!'}")


main()
