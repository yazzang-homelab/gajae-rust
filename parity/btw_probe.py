#!/usr/bin/env python3
"""곁질문(`btw.ask`)의 실제 결과 모양을 본다.

사용법: btw_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 한가할 때·턴 도중·겹쳐 보냈을 때·잘못된 입력의
`btw.ask` 응답과, 그 요청이 모델에 어떤 모양으로 갔는지(메시지 역할·도구 수), 세션 기록이 그대로인지를 적는다.
"""
import json, os, shutil, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/btw-probe", "/tmp/btw-probe-work", "btw-probe", 18799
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


def probe(*args, quiet=False):
    began = time.time()
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
    raw = (got.stdout + got.stderr).strip()
    line = f"{' '.join(args)}\n  → ({time.time() - began:.1f}초) {raw[:1500]}"
    if not quiet:
        notes.append(line)
    return line


def requests():
    try:
        return [json.loads(line) for line in open(f"{HOME}/mock.jsonl")]
    except FileNotFoundError:
        return []


def ask(payload):
    return json.dumps(payload, ensure_ascii=False)


try:
    time.sleep(8)
    notes.append("== 한가할 때(턴을 돌리기 전)")
    probe("control", "btw.ask", ask({"question": "곁질문 하나"}))
    probe("control", "turn.prompt", ask({"text": "안녕하세요", "clientRef": "first-1"}))
    time.sleep(6)
    notes.append("== 턴 하나 뒤")
    before = len(requests())
    probe("control", "btw.ask", ask({"question": "방금 무슨 말을 했나요"}))
    for seen in requests()[before:]:
        notes.append(f"  모델에 간 요청: 마지막 역할 {seen.get('last_role')}, 도구 {len(seen.get('tools') or [])}개, 사람 글 끝 {seen.get('said')!r}")
    probe("control", "btw.ask", ask({"question": "이어서 묻기", "exchanges": [{"question": "앞 질문", "reply": "앞 답"}]}))
    probe("query", "session.last_assistant")
    notes.append("== 잘못된 입력")
    probe("control", "btw.ask", ask({"question": "  "}))
    probe("control", "btw.ask", ask({"question": "x", "text": "y"}))
    probe("control", "btw.ask", ask({"question": "x", "exchanges": [{"question": "q"}]}))
    notes.append("== 턴 도중(도구가 도는 동안)")
    probe("control", "turn.prompt", ask({"text": "말하고실행: sleep 8", "clientRef": "busy-1"}))
    time.sleep(3)
    probe("control", "btw.ask", ask({"question": "지금 무엇을 하고 있나요"}))
    probe("query", "session.last_assistant")
    time.sleep(8)
    notes.append("== 턴이 끝난 뒤: 곁질문이 기록에 남았는지")
    probe("query", "session.last_assistant")
    probe("query", "session.stats")
    notes.append("== 겹쳐 보내기(둘을 동시에)")
    lines = [None, None]

    def run(i):
        lines[i] = probe("control", "btw.ask", ask({"question": f"겹친 질문 {i}"}), quiet=True)

    threads = [threading.Thread(target=run, args=(i,)) for i in range(2)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    notes.extend(line for line in lines if line)
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
