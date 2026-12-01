# 브로커 재시작(P2) 원본 대조: 같은 대본을 원본 브로커와 gjcn 브로커에 돌려 준비·확정·취소·잘못된 순서·승계 시작을 비교한다.
# 사용: python3 parity/broker_restart_probe.py  (격리 HOME /tmp/brr-*, 운영 /root/.gjc는 쓰지 않는다)
import sys, os, json, time, shutil, subprocess
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from broker_probe import ws_connect, ws_send, ws_recv
ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
def setup(tag):
    home = f"/tmp/brr-{tag}-h"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if os.path.isdir("/root/.gjc/natives"): os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    agent = f"{home}/agent"; os.makedirs(agent)
    return home, agent, {**os.environ, "HOME": home, "GJC_CODING_AGENT_DIR": agent}
def start(cmd, home, agent, env, extra_env=None):
    e = dict(env); e.update(extra_env or {})
    log = open(f"{home}/broker.log", "ab")
    p = subprocess.Popen(cmd + ["sdk", "broker", "run", "--agent-dir", agent], cwd=home, env=e, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    path = f"{agent}/sdk/broker.json"
    t = time.time() + 40
    while time.time() < t and p.poll() is None:
        try:
            d = json.load(open(path))
            if d.get("pid"): return p, d
        except Exception: pass
        time.sleep(0.1)
    raise SystemExit("no broker: " + open(f"{home}/broker.log", errors="replace").read()[-500:])
class Conn:
    def __init__(self, d):
        self.s, _ = ws_connect(d["port"], d["token"]); ws_recv(self.s); self.n = 0
    def call(self, op, inp=None, **k):
        self.n += 1
        ws_send(self.s, json.dumps({"type": "broker_request", "id": f"i{self.n}", "operation": op, "input": inp or {}, **k}))
        kind, text = ws_recv(self.s)
        return json.loads(text) if kind == "text" else {"closed": text}

import re
now = lambda: int(time.time()*1000)
def ident(d): return dict(ownerId=d["ownerId"], generation=d["packageGeneration"], pid=d["pid"], incarnation=d["incarnation"])
def mask(o):
    t = json.dumps(o, sort_keys=False)
    for k in ("lease","ownerId","incarnation","id"):
        t = re.sub(r'("%s": )"[^"]*"' % k, r'\1"X"', t)
    t = re.sub(r'("(?:expiresAt|pid|uptimeMs|writtenAt|port|startedAt|heartbeatAt|deadlineAt)": )\d+', r'\1N', t)
    t = re.sub(r'(generation": )"[^"]*"', r'\1"G"', t)
    return t
def scenario(cmd, tag):
    out = []
    home, agent, env = setup(tag); f = f"{agent}/sdk/broker.restart.json"
    def rec(name, v): out.append(f"{name}: {mask(v)}")
    def filestate(): return repr(re.sub(r'"(lease)":"[^"]*"', '"lease":"X"', re.sub(r'"expiresAt":\d+','"expiresAt":N',open(f).read()))) if os.path.exists(f) else "absent"
    p, d = start(cmd, home, agent, env); c = Conn(d); I = ident(d)
    rec("cancel-nothing", c.call("broker.cancel_restart", {"requestId":"a"}))
    rec("commit-nothing", c.call("broker.commit_restart", dict(I, requestId="a", deadlineAt=now()+9000, lease="x", occupancyEpoch=0)))
    rec("prep-bad-owner", c.call("broker.prepare_restart", dict(I, ownerId="zz", requestId="a", deadlineAt=now()+9000)))
    rec("prep-empty-req", c.call("broker.prepare_restart", dict(I, requestId="", deadlineAt=now()+9000)))
    rec("prep-past", c.call("broker.prepare_restart", dict(I, requestId="a", deadlineAt=now()-5)))
    rec("prep-float", c.call("broker.prepare_restart", dict(I, requestId="a", deadlineAt=1.5)))
    rec("prep-badtoken", c.call("broker.prepare_restart", dict(I, requestId="a b", deadlineAt=now()+9000)))
    r = c.call("broker.prepare_restart", dict(I, requestId="req1", deadlineAt=now()+20000)); rec("prepare", r); P = r["result"]
    rec("file-prepared", {"f": filestate(), "mode": oct(os.stat(f).st_mode & 0o777)})
    rec("prepare-again", c.call("broker.prepare_restart", dict(I, requestId="req1", deadlineAt=now()+20000)))
    rec("same-lease", {"v": c.call("broker.prepare_restart", dict(I, requestId="req1", deadlineAt=now()+20000))["result"]["lease"] == P["lease"]})
    rec("prepare-other", c.call("broker.prepare_restart", dict(I, requestId="req2", deadlineAt=now()+20000)))
    rec("list-while-prepared", c.call("session.list", {}))
    rec("status-while-prepared", {"ok": c.call("broker.status")["ok"]})
    rec("cancel-wrong", c.call("broker.cancel_restart", {"requestId":"req2"}))
    rec("commit-badlease", c.call("broker.commit_restart", dict(I, requestId="req1", deadlineAt=P["expiresAt"], lease="nope", occupancyEpoch=P["occupancyEpoch"])))
    rec("commit-badepoch", c.call("broker.commit_restart", dict(I, requestId="req1", deadlineAt=P["expiresAt"], lease=P["lease"], occupancyEpoch=77)))
    rec("cancel-right", c.call("broker.cancel_restart", {"requestId":"req1"})); rec("file-after-cancel", {"f": filestate()})
    rec("list-after-cancel", {"ok": c.call("session.list", {})["ok"]})
    # 살아 있는 호스트가 있으면 준비는 restart_busy로 거절되고 호스트는 산다
    shutil.copy("/tmp/tbfollow/agent/models.yml", f"{agent}/models.yml")
    work = f"{home}/work"; os.makedirs(work, exist_ok=True)
    cr = c.call("session.create", {"cwd": work, "modelId": "mock/m"}, idempotencyKey="rs-1")
    rec("create-live", {"ok": cr.get("ok"), "err": cr.get("error")})
    if cr.get("ok"):
        time.sleep(1.0)
        rec("prepare-busy", c.call("broker.prepare_restart", dict(I, requestId="reqb", deadlineAt=now()+20000))); rec("file-after-busy", {"f": filestate()})
        rec("list-after-busy", {"ok": c.call("session.list", {})["ok"]})
        sid = (cr["result"].get("sessionId") or cr["result"].get("session", {}).get("sessionId"))
        rec("close-live", {"ok": c.call("session.close", {"sessionId": sid}, idempotencyKey="rs-2").get("ok")}); time.sleep(1.0)
    # prepare over existing file
    open(f,"w").write('{"requestId":"old","lease":"l","expiresAt":1,"phase":"prepared"}\n')
    rec("prepare-over-file", c.call("broker.prepare_restart", dict(I, requestId="req3", deadlineAt=now()+20000))); rec("file-untouched", {"f": filestate()})
    os.remove(f)
    # shutdown while prepared
    c.call("broker.prepare_restart", dict(I, requestId="req4", deadlineAt=now()+20000))
    rec("shutdown", c.call("broker.shutdown")); rec("exit", {"code": p.wait(15)}); rec("file-after-shutdown", {"f": filestate()}); os.remove(f)
    # fresh broker: commit
    p, d = start(cmd, home, agent, env); c = Conn(d); I = ident(d)
    R5 = c.call("broker.prepare_restart", dict(I, requestId="req5", deadlineAt=now()+25000)); rec("prep5", R5); print(R5) if "result" not in R5 else None; P = R5["result"]
    rec("commit", c.call("broker.commit_restart", dict(I, requestId="req5", deadlineAt=P["expiresAt"], lease=P["lease"], occupancyEpoch=P["occupancyEpoch"])))
    rec("exit-committed", {"code": p.wait(15)}); rec("file-committed", {"f": filestate()})
    ex = json.load(open(f"{agent}/sdk/broker.exit.json")); rec("exit-record", ex)
    rec("leftovers", sorted(x for x in os.listdir(f"{agent}/sdk") if x.startswith("broker.") and "stale" not in x))
    # ordinary start refused
    q = subprocess.run(cmd+["sdk","broker","run","--agent-dir",agent], cwd=home, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    rec("ordinary-start", {"code": q.returncode})
    # successor
    exp = json.load(open(f))["expiresAt"]
    p2, d2 = start(cmd, home, agent, env, {"GJC_BROKER_RESTART_REQUEST":"req5","GJC_BROKER_RESTART_DEADLINE":str(exp)})
    rec("successor", {"restartRequestId": d2.get("restartRequestId")})
    time.sleep(1.0); rec("file-after-successor", {"f": filestate()})
    c = Conn(d2); L = c.call("session.list", {}); rec("successor-list", {"ok": L["ok"], "ids": len(L["result"]["sessions"]), "live": [x["live"] for x in L["result"]["sessions"]]})
    c.call("broker.shutdown"); p2.wait(15)
    return out
def saved_scenario(cmd, tag):
    """session.list의 savedSession/savedSessionOmission: 있음·없음·누락 사유."""
    out = []
    home, agent, env = setup(tag)
    sid_box = [""]
    def rec(name, v):
        t = mask(v).replace(home, 'HOME').replace(sid_box[0], 'SID') if sid_box[0] else mask(v).replace(home, 'HOME')
        t = re.sub(r'v2-[a-z0-9]+', 'v2-DIR', t)
        t = re.sub(r'\d{4}-\d\d-\d\dT[\d-]+Z', 'TS', t)
        out.append(f"{name}: {t}")
    shutil.copy("/tmp/tbfollow/agent/models.yml", f"{agent}/models.yml")
    work = f"{home}/work"; os.makedirs(work, exist_ok=True)
    p, d = start(cmd, home, agent, env); c = Conn(d)
    cr = c.call("session.create", {"cwd": work, "modelId": "mock/m"}, idempotencyKey="sv-1")
    sid = cr["result"].get("sessionId") or cr["result"].get("session", {}).get("sessionId")
    sid_box[0] = sid
    time.sleep(1.0)
    c.call("session.close", {"sessionId": sid}, idempotencyKey="sv-2"); time.sleep(1.5)
    def view(name, inp):
        r = c.call("session.list", inp)
        res = r.get("result", {})
        keep = {k: v for k, v in res.items() if k in ("savedSession", "savedSessionOmission")}
        if "savedSession" in keep:
            ss = dict(keep["savedSession"]); ss.pop("identity", None) if False else None
            ident = ss.get("identity", {}); ss["identity"] = sorted(ident.keys())
            if "recap" in ss: ss["recap"] = {"keys": sorted(ss["recap"].keys()) if isinstance(ss["recap"], dict) else ss["recap"]}
            keep["savedSession"] = ss
        rec(name, {"ok": r.get("ok"), "err": r.get("error"), **keep})
    view("present", {"resolveSessionId": sid, "cwd": work})
    view("absent", {"resolveSessionId": "nope-id", "cwd": work})
    view("other-cwd", {"resolveSessionId": sid, "cwd": home})
    view("no-cwd", {"resolveSessionId": sid})
    view("no-id", {"cwd": work})
    view("bad-cwd", {"resolveSessionId": sid, "cwd": "/nonexistent-dir-x"})
    view("empty-id", {"resolveSessionId": "", "cwd": work})
    view("alias", {"sessionId": sid, "cwd": work})
    # 같은 id를 가진 파일이 둘이면 모호, 한 파일이 깨졌으면 candidate_invalid
    import glob
    src = glob.glob(f"{agent}/sessions/*/*{sid}.jsonl")[0]
    dup = os.path.join(os.path.dirname(src), f"2026-01-01T00-00-00-000Z_{sid}.jsonl")
    shutil.copy(src, dup)
    view("ambiguous", {"resolveSessionId": sid, "cwd": work})
    open(dup, "w").write("not json\n")
    view("invalid-sibling", {"resolveSessionId": sid, "cwd": work})
    os.remove(dup)
    os.chmod(src, 0o644)
    view("loose-mode", {"resolveSessionId": sid, "cwd": work})
    os.chmod(src, 0o600)
    view("restored", {"resolveSessionId": sid, "cwd": work})
    c.call("broker.shutdown"); p.wait(15)
    return out

def diff(a, b):
    bad = 0
    for x, y in zip(a, b):
        if x != y: bad += 1; print("DIFF\n  O", x, "\n  R", y)
    print(f"{len(a)} cases, diff {bad}")
    return bad

if __name__ == "__main__":
    bad = diff(scenario([ORIG], "d1o"), scenario([RUST], "d1r"))
    bad += diff(saved_scenario([ORIG], "sv-o"), saved_scenario([RUST], "sv-r"))
    sys.exit(1 if bad else 0)
