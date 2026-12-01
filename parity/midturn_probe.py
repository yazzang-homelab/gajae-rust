#!/usr/bin/env python3
"""턴이 도는 동안(도구가 실행 중일 때) 세션 파일에 무엇이 적혀 있는지 본다.

사용법: midturn_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 글을 쓴 뒤 bash를 부르는 턴을 넣는다.
도구가 도는 동안과 끝난 뒤에 세션 파일의 마지막 항목들(종류, 역할, 내용 블록의 종류와 도구 이름·인자)을 적는다.
진행 카드에 "지금 도는 도구"를 보일 수 있는지 판단하는 근거다.
"""
import glob, json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images  # noqa: E402

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, PORT, TMUX = "/tmp/midturn-probe", 18493, "gjc-midturn-probe"
WORK = f"{HOME}/work"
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
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
    notes.append(f"{' '.join(args)}\n  → {(got.stdout + got.stderr).strip()[:400]}")


def shape(entry):
    """세션 항목 하나를 한 줄로: 종류, 역할, 내용 블록."""
    message = entry.get("message") or {}
    blocks = []
    content = message.get("content")
    for block in content if isinstance(content, list) else []:
        kind = block.get("type")
        if kind == "text":
            blocks.append(f"text({len(block.get('text') or '')}자)")
        elif kind == "toolCall":
            blocks.append(f"toolCall(name={block.get('name')}, arguments={json.dumps(block.get('arguments'), ensure_ascii=False)[:120]}, 그 밖의 키={sorted(set(block) - {'type', 'name', 'arguments'})})")
        else:
            blocks.append(str(kind))
    if isinstance(content, str):
        blocks.append(f"글({len(content)}자)")
    more = {k: message.get(k) for k in ("toolName", "toolCallId", "stopReason", "isError") if k in message}
    return f"type={entry.get('type')} role={message.get('role')} {' '.join(blocks)} {more if more else ''}".rstrip()


def tail(label, n=6):
    files = sorted(glob.glob(f"{HOME}/agent/sessions/**/*.jsonl", recursive=True), key=os.path.getmtime)
    notes.append(f"-- {label}: 세션 파일 {len(files)}개")
    if not files:
        return
    rows = [json.loads(line) for line in open(files[-1]) if line.strip()]
    notes.append(f"  항목 {len(rows)}개, 마지막 {min(n, len(rows))}개:")
    for row in rows[-n:]:
        notes.append(f"    {shape(row)}")


try:
    time.sleep(8)
    notes.append("== 글을 쓰고 bash(sleep 6)를 부르는 턴")
    probe("control", "turn.prompt", json.dumps({"text": "말하고실행: sleep 6", "clientRef": "mid-1"}, ensure_ascii=False))
    time.sleep(3)
    tail("도구가 도는 동안(3초 뒤)")
    probe("query", "session.last_assistant")
    # 도는 도구를 조회로도 알 수 있는지 본다.
    probe("query", "session.progress")
    probe("query", "transcript.list")
    probe("lookup", "transcript.list", "{}")
    time.sleep(7)
    tail("턴이 끝난 뒤(10초 뒤)")
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
