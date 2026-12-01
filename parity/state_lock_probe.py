"""워크플로 상태 잠금 대조: 다른 프로세스가 쥔 `<상태 파일>.lock/`을 두 구현이 똑같이 존중하는지 본다.

사용: python3 -B parity/state_lock_probe.py <원본> <gjcn>

사례마다 새 작업 폴더에 살아 있는 소유자(잠자는 자식 프로세스)의 잠금 폴더를 만들고 명령을 돌린다.
- held: 소유자가 살아 있으면 기다리다 실패해야 한다(종료 코드·오류 문구·대상 파일이 그대로인지·걸린 시간대).
- dead: 소유자가 죽었으면 잠금을 거두고 쓴다.
- released: 도중에 소유자가 잠금을 풀면 이어서 쓴다.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

SID = "t-lock-1"

CASES = [
    # (이름, 잠글 파일(세션 state 기준), 명령, 소유자 상태)
    ("state-write-held", "ralplan-state.json", ["state", "ralplan", "write", "--input", '{"current_phase":"planner"}', "--json"], "held"),
    ("state-write-dead", "ralplan-state.json", ["state", "ralplan", "write", "--input", '{"current_phase":"planner"}', "--json"], "dead"),
    ("state-write-released", "ralplan-state.json", ["state", "ralplan", "write", "--input", '{"current_phase":"planner"}', "--json"], "released"),
    ("ralplan-seed-held", "ralplan-state.json", ["ralplan", "--json", "작업"], "held"),
    ("di-seed-held", "deep-interview-state.json", ["deep-interview", "--json", "idea"], "held"),
    ("di-stage-write-held", "deep-interview-state.json", ["deep-interview", "write", "--input", '{"current_phase":"interviewing"}', "--json"], "held"),
    ("handoff-sentinel-held", "handoff", ["state", "handoff", "--mode", "deep-interview", "--to", "ralplan", "--json"], "held"),
    ("ug-create-held", "../ultragoal/goals.json", ["ultragoal", "create-goals", "--brief", "one"], "held"),
    ("di-write-spec-held", "deep-interview-state.json", ["deep-interview", "--write", "--spec", "body", "--slug", "s", "--json"], "held"),
    ("ug-checkpoint-noplan-held", "../ultragoal/goals.json", ["ultragoal", "checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "e"], "held"),
    ("ug-complete-goals-noplan-held", "../ultragoal/goals.json", ["ultragoal", "complete-goals"], "held"),
    ("ug-critic-noplan-held", "../ultragoal/ledger.jsonl", ["ultragoal", "record-critic-verdict", "--goal-id", "G001", "--verdict", "approve", "--evidence", "e"], "held"),
    ("state-clear-held", "ralplan-state.json", ["state", "ralplan", "clear", "--json"], "held"),
    ("approve-held", "ralplan-state.json", ["state", "ralplan", "approve-execution", "--json"], "held"),
    ("ug-checkpoint-held", "../ultragoal/goals.json", ["ultragoal", "checkpoint", "--goal-id", "G001", "--status", "blocked", "--evidence", "e"], "held", [["ultragoal", "create-goals", "--brief", "one"]]),
    ("ug-critic-held", "../ultragoal/ledger.jsonl", ["ultragoal", "record-critic-verdict", "--terminus", "completion", "--verdict", "OKAY", "--evidence", "e"], "held", [["ultragoal", "create-goals", "--brief", "one"]]),
    ("ug-override-held", "../ultragoal/ledger.jsonl", ["ultragoal", "record-critic-gate-override", "--evidence", "e"], "held"),
    ("di-crystallize-held", "deep-interview-state.json", ["deep-interview", "--crystallize", "--slug", "s", "--input", "{}"], "held"),
    ("snapshot-held", "skill-active-state.json", ["state", "ralplan", "write", "--input", '{"current_phase":"planner"}', "--json"], "held"),
]


def norm(text, cwd):
    text = text.replace(cwd, "<cwd>")
    text = re.sub(r"pid \d+", "pid <pid>", text)
    text = re.sub(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b", "<uuid>", text)
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z", "<ts>", text)
    text = re.sub(r"\b[0-9a-f]{64}\b", "<sha>", text)
    return text


def run_case(binary, name, target, cmd, owner, setup=()):
    cwd = tempfile.mkdtemp(prefix="lock-probe-")
    home = tempfile.mkdtemp(prefix="lock-probe-home-")
    env = dict(os.environ, GJC_SESSION_ID=SID, HOME=home)
    env.pop("GJC_SESSION_FILE", None)
    state = os.path.join(cwd, ".gjc", "_session-" + SID, "state")
    os.makedirs(state)
    if name.startswith("handoff"):
        setup = [["deep-interview", "--json", "idea"]]
    for argv in setup:
        subprocess.run([binary] + argv, cwd=cwd, env=env, capture_output=True, timeout=60)
    path = os.path.normpath(os.path.join(state, target))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    before = open(path).read() if os.path.exists(path) else None
    sleeper = subprocess.Popen(["sleep", "60"])
    pid = sleeper.pid
    if owner == "dead":
        sleeper.kill()
        sleeper.wait()
    lock = path + ".lock"
    os.mkdir(lock)
    info = {"pid": pid, "timestamp": int(time.time() * 1000), "owner_token": "11111111-2222-4333-8444-555555555555"}
    open(os.path.join(lock, "info"), "w").write(json.dumps(info))
    if owner == "released":
        threading.Timer(1.5, lambda: shutil.rmtree(lock, ignore_errors=True)).start()
    started = time.time()
    p = subprocess.run([binary] + cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=120)
    elapsed = time.time() - started
    after = open(path).read() if os.path.exists(path) else None
    lock_left = os.path.isdir(lock)
    if sleeper.poll() is None:
        sleeper.kill()
        sleeper.wait()
    shutil.rmtree(cwd, ignore_errors=True)
    shutil.rmtree(home, ignore_errors=True)
    return {
        "exit": p.returncode,
        "stdout": norm(p.stdout, cwd)[:400],
        "stderr": norm(p.stderr, cwd)[:400],
        "target_changed": before != after,
        "lock_left": lock_left,
        "slow": elapsed > 3,
    }


def main():
    orig, new = sys.argv[1], sys.argv[2]
    only = os.environ.get("LOCK_PROBE_ONLY", "")
    same = 0
    cases = [c for c in CASES if not only or only in c[0]]
    for name, target, cmd, owner, *setup in cases:
        a = run_case(orig, name, target, cmd, owner, *setup)
        b = run_case(new, name, target, cmd, owner, *setup)
        keys = ["exit", "stderr", "target_changed", "lock_left", "slow"]
        diff = [k for k in keys if a[k] != b[k]]
        if not diff:
            same += 1
            print(f"같음 {name}: exit={a['exit']} changed={a['target_changed']} lock_left={a['lock_left']} slow={a['slow']}")
        else:
            print(f"다름 {name}")
            for k in diff:
                print(f"  {k}: 원본 {a[k]!r} / 재구현 {b[k]!r}")
    print(f"{len(cases)}사례 중 {same} 같음")
    return 0 if same == len(cases) else 1


if __name__ == "__main__":
    sys.exit(main())
