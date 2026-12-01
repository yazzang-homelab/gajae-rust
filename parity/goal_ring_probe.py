#!/usr/bin/env python3
"""목표가 있을 때 호스트가 턴을 어떻게 이어가는지를 이벤트 줄(ring)로 본다.

사용법: goal_ring_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고 이벤트를 따라가면서
(1) 이어가기 턴에서 목표를 끝내는 모델, (2) 도구 없이 글만 답하는 모델로 목표를 돌린다.
이어가기 턴이 따로 `agent_start`·`agent_end`로 보이는지, 얼마나 자주 도는지, 멈추기·버리기가 그 반복을 끊는지를 적는다.
"""
import json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/goal-ring-probe", "/tmp/goal-ring-probe-work", "goal-ring-probe", 18799
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")

subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
models = f"{HOME}/agent/models.yml"
content = open(models).read()
open(models, "w").write(e2e_images.set_models(content, PORT))
mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"])
time.sleep(0.5)
subprocess.run(["tmux", "new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", WORK,
                f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"], check=True)
notes = []
follow_log = open(f"{HOME}/follow.txt", "w")
follow = None


def probe(*args):
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
    notes.append(f"{' '.join(args)}\n  → {(got.stdout + got.stderr).strip()[:600]}")


def requests():
    try:
        return [json.loads(line) for line in open(f"{HOME}/mock.jsonl")]
    except FileNotFoundError:
        return []


def frames():
    follow_log.flush()
    return [line.split() for line in open(f"{HOME}/follow.txt") if line.startswith("ring ")]


def kinds(rows):
    """이벤트 종류를 차례대로, 같은 것이 이어지면 개수로 줄여서."""
    out = []
    for row in rows:
        kind = row[3] if len(row) > 3 else "?"
        if out and out[-1][0] == kind:
            out[-1][1] += 1
        else:
            out.append([kind, 1])
    return " ".join(kind if n == 1 else f"{kind}×{n}" for kind, n in out)


def js(payload):
    return json.dumps(payload, ensure_ascii=False)


def sample_streaming(seconds):
    """`seconds` 동안 쉬지 않고 `Q03`의 `isStreaming`을 물어 (돈다, 안 돈다, 모름) 횟수를 센다."""
    import re
    counts, until = [0, 0, 0], time.time() + seconds
    while time.time() < until:
        got = subprocess.run([f"{EX}/probe", WORK, "query", "Q03"], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
        found = re.search(r'"isStreaming":\s*(true|false)', got.stdout)
        counts[2 if not found else 0 if found.group(1) == "true" else 1] += 1
    return counts


def goal(op, **more):
    probe("control", "mode.goal.operate", js(dict(op=op, **more)))


try:
    time.sleep(8)
    follow = subprocess.Popen([f"{EX}/follow", WORK, "120"], env=dict(ENV, FOLLOW_CAPS=os.environ.get("FOLLOW_CAPS", "")), stdout=follow_log, stderr=subprocess.STDOUT)
    time.sleep(2)
    notes.append("== (1) 이어가기 턴에서 목표를 끝내는 모델")
    seen, asked = len(frames()), len(requests())
    goal("create", objective="바로끝 목표")
    probe("control", "turn.prompt", js({"text": "바로끝 목표", "clientRef": "goal-1"}))
    time.sleep(10)
    notes.append(f"  10초 동안의 이벤트: {kinds(frames()[seen:])}")
    after = requests()[asked:]
    notes.append(f"  모델에 간 요청 {len(after)}개")
    for one in after[:6]:
        notes.append(f"    마지막 역할 {one.get('last_role')}, 사람 글 앞 {(one.get('text') or '')[:60]!r}, 도구 결과 {(one.get('tool_result') or '')[:200]!r}")
    goal("get")
    probe("query", "session.last_assistant")
    seen = len(frames())
    time.sleep(4)
    notes.append(f"  그 뒤 4초 동안의 이벤트: {kinds(frames()[seen:]) or '(없음)'}")

    notes.append("== (2) 도구 없이 글만 답하는 모델")
    seen, asked = len(frames()), len(requests())
    goal("create", objective="끝나지 않는 목표")
    probe("control", "turn.prompt", js({"text": "끝나지 않는 목표", "clientRef": "goal-2"}))
    if os.environ.get("GOAL_SAMPLE"):
        running, idle, unknown = sample_streaming(10)
        notes.append(f"  이어가는 10초 동안 isStreaming: true {running}번, false {idle}번, 못 읽음 {unknown}번")
    else:
        time.sleep(10)
    rows = frames()[seen:]
    starts = sum(1 for row in rows if len(row) > 3 and row[3] == "agent_start")
    notes.append(f"  10초 동안 agent_start {starts}개, 모델에 간 요청 {len(requests()) - asked}개")
    notes.append(f"  처음 이벤트 40개: {kinds(rows[:40])}")
    notes.append("  -- 멈춘다")
    seen, asked = len(frames()), len(requests())
    goal("pause")
    time.sleep(5)
    rows = frames()[seen:]
    notes.append(f"  멈춘 뒤 5초 동안 agent_start {sum(1 for row in rows if len(row) > 3 and row[3] == 'agent_start')}개, 모델에 간 요청 {len(requests()) - asked}개, 이벤트: {kinds(rows) or '(없음)'}")
    notes.append("  -- 잇는다(글 없이)")
    seen, asked = len(frames()), len(requests())
    goal("resume")
    time.sleep(5)
    rows = frames()[seen:]
    notes.append(f"  이은 뒤 5초 동안 agent_start {sum(1 for row in rows if len(row) > 3 and row[3] == 'agent_start')}개, 모델에 간 요청 {len(requests()) - asked}개")
    notes.append("  -- 버린다")
    goal("drop")
    seen, asked = len(frames()), len(requests())
    time.sleep(5)
    rows = frames()[seen:]
    notes.append(f"  버린 뒤 5초 동안 agent_start {sum(1 for row in rows if len(row) > 3 and row[3] == 'agent_start')}개, 모델에 간 요청 {len(requests()) - asked}개")
    all_kinds = sorted({row[3] for row in frames() if len(row) > 3})
    notes.append(f"== 본 이벤트 종류: {' '.join(all_kinds)}")
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    if follow:
        follow.terminate()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
