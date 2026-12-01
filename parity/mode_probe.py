#!/usr/bin/env python3
"""목표(`mode.goal.operate`)와 계획 모드(`mode.plan.set`)의 실제 결과 모양을 본다.

사용법: mode_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 목표를 만들고·보고·멈추고·잇고·버릴 때와
계획 모드를 켜고 끌 때의 응답, 그때 `goal.get` 조회와 세션 기록이 어떻게 달라지는지를 적는다.
"""
import json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/mode-probe", "/tmp/mode-probe-work", "mode-probe", 18798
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


def probe(*args):
    began = time.time()
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
    raw = (got.stdout + got.stderr).strip()
    notes.append(f"{' '.join(args)}\n  → ({time.time() - began:.1f}초) {raw[:2500]}")


def requests():
    try:
        return [json.loads(line) for line in open(f"{HOME}/mock.jsonl")]
    except FileNotFoundError:
        return []


def screen():
    got = subprocess.run(["tmux", "capture-pane", "-p", "-t", f"={TMUX}"], capture_output=True, text=True).stdout
    tail = [line.rstrip() for line in got.splitlines() if line.strip()][-6:]
    notes.append("  화면 끝:\n" + "\n".join("    " + line[:150] for line in tail))


def js(payload):
    return json.dumps(payload, ensure_ascii=False)


def goal(op, **more):
    probe("control", "mode.goal.operate", js(dict(op=op, **more)))


try:
    time.sleep(8)
    notes.append("== 목표가 없을 때")
    before = len(requests())
    probe("control", "turn.prompt", js({"text": "처음 인사", "clientRef": "plain-1"}))
    time.sleep(6)
    for seen in requests()[before:][:2]:
        tools = seen.get("tools") or []
        notes.append(f"  목표 없는 턴: 도구 {len(tools)}개(goal 도구 {'있음' if 'goal' in tools else '없음'})")
    probe("query", "goal.get")
    goal("get")
    goal("pause")
    goal("drop")
    notes.append("== 잘못된 입력")
    goal("set", objective="x")
    goal("create")
    goal("create", objective="   ")
    probe("control", "mode.goal.operate", js({"objective": "op 없음"}))
    notes.append("== 목표를 만든다")
    before = len(requests())
    goal("create", objective="README에 한 줄 더하기")
    time.sleep(6)
    notes.append(f"  만든 뒤 6초 동안 모델에 간 요청 {len(requests()) - before}개")
    for seen in requests()[before:][:3]:
        notes.append(f"    마지막 역할 {seen.get('last_role')}, 사람 글 끝 {seen.get('said')!r}")
    probe("query", "goal.get")
    probe("query", "session.last_assistant")
    screen()
    notes.append("== 목표가 있는 채로 턴을 돌린다")
    before = len(requests())
    probe("control", "turn.prompt", js({"text": "안녕하세요", "clientRef": "goal-turn-1"}))
    time.sleep(12)
    after = requests()[before:]
    notes.append(f"  12초 동안 모델에 간 요청 {len(after)}개")
    for seen in after[:6]:
        tools = seen.get("tools") or []
        notes.append(f"    마지막 역할 {seen.get('last_role')}, 도구 {len(tools)}개(goal 도구 {'있음' if 'goal' in tools else '없음'}), 사람 글 끝 {(seen.get('said') or '')[-60:]!r}, 끝 메시지들 {seen.get('tail')}")
    goal("get")
    probe("query", "session.last_assistant")
    notes.append("== 목표가 있는데 또 만든다")
    goal("create", objective="다른 목표")
    notes.append("== 멈춘다 / 본다 / 잇는다")
    goal("pause")
    probe("query", "goal.get")
    goal("pause")
    before = len(requests())
    goal("resume")
    time.sleep(5)
    notes.append(f"  이은 뒤 5초 동안 모델에 간 요청 {len(requests()) - before}개")
    probe("query", "goal.get")
    notes.append("== 버린다")
    goal("drop")
    probe("query", "goal.get")
    goal("resume")
    notes.append("== 끝냄(complete): 목표가 없을 때")
    goal("complete")
    notes.append("== 계획 모드")
    probe("control", "mode.plan.set", js({"on": True}))
    time.sleep(1)
    screen()
    probe("control", "mode.plan.set", js({"on": True}))
    probe("control", "mode.plan.set", js({"on": False}))
    time.sleep(1)
    screen()
    probe("control", "mode.plan.set", js({"on": "yes"}))
    probe("control", "mode.plan.set", js({}))
    notes.append("== 턴 도중(도구가 도는 동안)의 목표 조작")
    probe("control", "turn.prompt", js({"text": "말하고실행: sleep 8", "clientRef": "busy-goal-1"}))
    time.sleep(3)
    goal("get")
    goal("create", objective="턴 도중에 정한 목표")
    goal("pause")
    goal("resume")
    goal("pause")
    time.sleep(9)
    notes.append("  (턴이 끝난 뒤)")
    before = len(requests())
    time.sleep(4)
    notes.append(f"  멈춘 목표로 4초 동안 모델에 간 요청 {len(requests()) - before}개")
    goal("get")
    goal("drop")
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
