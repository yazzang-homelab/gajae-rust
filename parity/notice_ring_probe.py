#!/usr/bin/env python3
"""알림 글(`<system-notice>`)로 이어 붙은 턴에서 끝 이벤트가 언제 오는지 본다.

사용법: notice_ring_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄운다. `sleep 8`을 도는 턴에 글을 넣어 명령을 뒤로 넘기고,
명령이 끝난 뒤 호스트가 알림 글로 모델을 한 번 더 부를 때 그 호출을 6초 늦춘다(`MOCK_NOTICE_DELAY`).
앞 턴의 `agent_end`가 그 호출이 끝나기 전에 오는지, 뒤에 끝 이벤트가 더 오는지, 그동안 `isStreaming`이 무엇인지를 적는다.
"""
import json, os, shutil, subprocess, sys, time

ROOT = "/root/tmp/gjc-native"
sys.path.insert(0, ROOT + "/parity")
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/notice-probe", "/tmp/notice-probe-work", "notice-probe", 18798
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")

subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
models = f"{HOME}/agent/models.yml"
content = open(models).read()
open(models, "w").write(e2e_images.set_models(content, PORT))
mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"], env=dict(os.environ, MOCK_NOTICE_DELAY="6"))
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


def goal(op, **more):
    probe("control", "mode.goal.operate", js(dict(op=op, **more)))


try:
    time.sleep(8)
    follow = subprocess.Popen([f"{EX}/follow", WORK, "120"], env=dict(ENV, FOLLOW_CAPS=os.environ.get("FOLLOW_CAPS", "")), stdout=follow_log, stderr=subprocess.STDOUT)
    time.sleep(2)
    t0 = time.time()
    stamp = lambda: f"+{time.time() - t0:.1f}초"
    notes.append(f"== {stamp()} 턴을 넣고 3초 뒤 글을 넣는다(명령이 뒤로 넘어간다)")
    probe("control", "turn.prompt", js({"text": "실행: sleep 8"}))
    time.sleep(3)
    probe("control", "turn.steer", js({"text": "끼어든 글"}))
    seen, asked = 0, 0
    for _ in range(50):
        time.sleep(0.5)
        rows = frames()
        for row in rows[seen:]:
            notes.append(f"  {stamp()} " + " ".join(row[2:])[:300])
        seen = len(rows)
        got = requests()
        for r in got[asked:]:
            notes.append(f"  {stamp()} 모델 요청 도착: 마지막 역할 {r['last_role']}, 사람 글 끝 {r['said'][-40:]!r}")
        asked = len(got)
        if _ % 4 == 3:
            state = subprocess.run([f"{EX}/probe", WORK, "query", "Q03"], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True).stdout
            flag = "true" if '"isStreaming":true' in state else "false" if '"isStreaming":false' in state else "?"
            notes.append(f"  {stamp()} isStreaming={flag}")
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    if follow:
        follow.terminate()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
