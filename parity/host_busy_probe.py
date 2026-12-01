#!/usr/bin/env python3
"""도구가 도는 동안 세션 호스트가 SDK 요청에 얼마나 빨리 답하는지 잰다.

사용법: host_busy_probe.py <gjc 실행 파일> <씨앗 HOME> [결과 JSON]
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 모델이 bash 도구를 돌리게 한 뒤
그 도중에 조회(Q14, Q10)와 제어(model.set, thinking.set, turn.prompt)를 동시에 보내 각각 걸린 시간을 적는다.
"""
import json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GJC, SEED = sys.argv[1], sys.argv[2]
OUT = sys.argv[3] if len(sys.argv) > 3 else None
HOME, WORK, TMUX, PORT = "/tmp/hb-probe", "/tmp/hb-probe-work", "hb-probe", 18790
PROBE = f"{ROOT}/gjcn/target/release/examples/probe"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")
procs = []


def probe(*args, wait=True):
    p = subprocess.Popen([PROBE, WORK, *args], env=ENV, stdout=subprocess.PIPE, text=True)
    return p.communicate()[0].strip() if wait else p


def parse(line):
    m = re.match(r"(\S+) (\d+)ms (ok|err) (.*)", line, re.S)
    return {"at": m.group(1), "ms": int(m.group(2)), "ok": m.group(3) == "ok", "detail": m.group(4)[:120]} if m else {"raw": line}


def setup():
    subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
    shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
    shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
    shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
    models = f"{HOME}/agent/models.yml"
    content = open(models).read()
    open(models, "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", content))
    procs.append(subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"]))
    time.sleep(0.5)
    launch = f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"
    subprocess.run(["tmux", "new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", WORK, launch], check=True)
    deadline = time.time() + 45
    while time.time() < deadline:
        d = f"{WORK}/.gjc/state/sdk"
        if os.path.isdir(d) and any(f.endswith(".json") for f in os.listdir(d)):
            time.sleep(2)
            return
        time.sleep(0.3)
    raise SystemExit("세션이 뜨지 않았습니다")


def during(label, command, settle):
    """`command`를 bash 도구로 돌리게 하고 `settle`초 뒤(도구가 도는 중)에 요청들을 동시에 보낸다."""
    start = parse(probe("control", "turn.prompt", json.dumps({"text": f"실행: {command}"}, ensure_ascii=False)))
    time.sleep(settle)
    t0 = time.time()
    running = {
        # 직렬화되지 않는 것부터 보낸다: 뒤의 제어가 줄을 막아도 영향이 없어야 한다.
        "turn.steer": probe("control", "turn.steer", json.dumps({"text": f"{label} 도중의 스티어"}, ensure_ascii=False), wait=False),
        "Q14 조회": probe("query", "Q14", wait=False),
        "Q10 조회": probe("query", "Q10", wait=False),
        "model.set": probe("control", "model.set", '{"id":"mock/m"}', wait=False),
        "thinking.set": probe("control", "thinking.set", '{"level":"off"}', wait=False),
        "turn.prompt": probe("control", "turn.prompt", json.dumps({"text": f"{label} 도중에 보낸 글"}, ensure_ascii=False), wait=False),
    }
    rows = {name: parse(p.communicate()[0].strip()) for name, p in running.items()}
    print(f"[{label}] 시작 요청 {start.get('ms')}ms, 도구 실행 중 보낸 요청(동시에 보냄, 전체 {time.time() - t0:.1f}초):")
    for name, row in rows.items():
        print(f"  {name:13} {row.get('ms', '?'):>6}ms {'ok ' if row.get('ok') else 'err'} {row.get('detail', row.get('raw', ''))[:90]}")
    return {"command": command, "rows": rows}


def idle(label):
    rows = {"Q14 조회": parse(probe("query", "Q14")), "Q10 조회": parse(probe("query", "Q10")), "model.set": parse(probe("control", "model.set", '{"id":"mock/m"}'))}
    print(f"[{label}] " + ", ".join(f"{k} {v.get('ms')}ms" for k, v in rows.items()))
    return rows


def wait_idle(limit):
    """턴이 끝날 때까지 기다린다(화면의 입력 안내에 busy 표시가 없을 때)."""
    deadline = time.time() + limit
    while time.time() < deadline:
        screen = subprocess.run(["tmux", "capture-pane", "-pt", TMUX], capture_output=True, text=True).stdout
        if "Type your message" in screen and "(busy)" not in screen and "Steer" not in screen:
            return True
        time.sleep(1)
    return False


def ask_deadlock():
    """질문이 떠 있는 동안 model.set을 먼저 보내면, 그 뒤의 ask.answer가 줄에 막히는지 본다."""
    probe("control", "turn.prompt", json.dumps({"text": "질문 해 줘"}, ensure_ascii=False))
    ask = None
    for _ in range(40):
        line = probe("query", "ask.requests.list"); last = line
        m = re.search(r'"id":"([^"]+)"', line)
        if " 1개 " in line and m:
            ask = m.group(1)
            break
        time.sleep(0.5)
    if not ask:
        print(open(f"{HOME}/mock.jsonl").read()[-900:]); raise SystemExit(f"질문이 뜨지 않았습니다: {last}")
    print(f"[교착] 질문 {ask} 대기 중. model.set을 보낸 뒤 1초 있다가 ask.answer를 보낸다")
    first = probe("control", "model.set", '{"id":"mock/m"}', wait=False)
    time.sleep(1)
    answer = parse(probe("control", "ask.answer", json.dumps({"id": ask, "answer": {"kind": "selected", "values": ["빠르게"], "indexes": [0]}})))
    print(f"  ask.answer   {answer.get('ms')}ms {'ok' if answer.get('ok') else 'err'} {answer.get('detail', '')[:100]}")
    still = probe("query", "ask.requests.list")
    print(f"  그 뒤 대기 질문: {still[:60]}")
    abort = parse(probe("control", "turn.abort", "{}"))
    print(f"  turn.abort   {abort.get('ms')}ms {'ok' if abort.get('ok') else 'err'} {abort.get('detail', '')[:80]}")
    row = parse(first.communicate()[0].strip())
    print(f"  model.set    {row.get('ms')}ms {'ok' if row.get('ok') else 'err'} {row.get('detail', '')[:80]}")
    return {"ask.answer": answer, "turn.abort": abort, "model.set": row}


def main():
    setup()
    if os.environ.get("SCEN") == "deadlock":
        result = {"gjc": GJC, "ask_deadlock": ask_deadlock()}
        if OUT:
            json.dump(result, open(OUT, "w"), ensure_ascii=False, indent=1)
        return
    result = {"gjc": GJC, "idle_before": idle("대기 중")}
    result["sleep"] = during("sleep 20", "sleep 20", 3)
    print("  턴 끝남:", wait_idle(90))
    if os.environ.get("QUICK"):
        result["idle_after"] = idle("끝난 뒤")
        print(open(f"{HOME}/mock.jsonl").read()[-1500:])
        return
    heavy = f"strings -n 6 {GJC} | grep -o -E '.{{0,200}}model\\.set.{{0,300}}' | grep -i -E 'persist|default|session' | head -6"
    result["strings"] = during("strings|grep", heavy, 3)
    print("  턴 끝남:", wait_idle(400))
    result["idle_after"] = idle("끝난 뒤")
    if OUT:
        json.dump(result, open(OUT, "w"), ensure_ascii=False, indent=1)


try:
    main()
finally:
    subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
    for p in procs:
        p.terminate()
