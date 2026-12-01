#!/usr/bin/env python3
"""채팅 창에 아직 내지 않은 호스트 조회·조작이 TUI 세션에서 어떤 답을 주는지 본다.

사용법: ops_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 턴을 하나 돌린 뒤 문맥·통계·작업·대기 줄 조회와
서비스 등급·내보내기·넘기기·가지 치기 조작을 불러 답의 모양을 적는다.
"""
import glob, json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/ops-probe", "/tmp/ops-probe-work", "ops-probe", 18798
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent", PROBE_CAP="100000000", PROBE_ALL="1")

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


def js(payload):
    return json.dumps(payload, ensure_ascii=False)


def call(*args, cap=1500):
    began = time.time()
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=ENV, capture_output=True, text=True)
    raw = (got.stdout + got.stderr).strip()
    notes.append(f"{' '.join(args)}\n  → ({time.time() - began:.1f}초) {raw[:cap]}")
    at = raw.find(" ok ")
    try:
        return json.loads(raw[at + 4:]) if at >= 0 else None
    except ValueError:
        return None


def quiet(*args):
    return subprocess.run([f"{EX}/probe", WORK, *args], env=ENV, capture_output=True, text=True).stdout


def settle(limit=30.0):
    deadline = time.time() + limit
    while time.time() < deadline:
        if '"isStreaming":false' in quiet("query", "Q03"):
            return True
        time.sleep(0.5)
    return False


def screen(lines=8):
    got = subprocess.run(["tmux", "capture-pane", "-p", "-t", f"={TMUX}:"], capture_output=True, text=True).stdout
    tail = [line.rstrip() for line in got.splitlines() if line.strip()][-lines:]
    notes.append("  화면 끝:\n" + "\n".join("    " + line[:150] for line in tail))


def sessions():
    paths = sorted(glob.glob(f"{HOME}/agent/sessions/**/*.jsonl", recursive=True), key=os.path.getmtime)
    notes.append(f"  세션 파일 {len(paths)}개: " + " ".join(f"{os.path.basename(p)[-14:]}({sum(1 for _ in open(p))}줄)" for p in paths))


def endpoints():
    files = glob.glob(f"{WORK}/.gjc/state/sdk/*.json")
    notes.append(f"  endpoint 파일 {len(files)}개")


try:
    time.sleep(8)
    notes.append("== 턴 하나(명령 실행)")
    call("control", "turn.prompt", js({"text": "실행: echo probe-out"}))
    settle()
    time.sleep(1)

    notes.append("== 읽기만 하는 조회")
    for name in ("context.get", "session.stats", "session.metadata", "runtime.jobs.list", "queue.messages.list",
                 "session.progress", "runtime.capabilities", "transcript.list", "session.branch_candidates"):
        call("query", name, cap=1500)
    call("query", "tools.list", cap=500)

    notes.append("== 도는 턴에 뒤따를 글을 넣는다(turn.follow_up)과 대기 줄")
    call("control", "turn.prompt", js({"text": "느린이어가기"}))
    time.sleep(0.3)
    call("control", "turn.follow_up", js({"text": "뒤따르는 글 하나"}))
    call("control", "turn.steer", js({"text": "끼어드는 글 하나"}))
    listed = call("query", "queue.messages.list")
    first = next((item for item in listed or [] if isinstance(item, dict) and item.get("id")), None)
    if first and first.get("id"):
        call("control", "queue.message.remove", js({"id": first["id"]}))
        call("query", "queue.messages.list")
    call("control", "turn.abort", "{}")
    settle()
    time.sleep(1)
    call("query", "queue.messages.list")
    settle()

    notes.append("== 서비스 등급(service_tier.set)")
    for tier in ("priority", "fast", "default", "none", "flex"):
        call("control", "service_tier.set", js({"tier": tier}), cap=400)
    call("control", "service_tier.set", js({}), cap=400)
    call("query", "Q03", cap=160)

    notes.append("== 자동 요약 켜고 끄기(compaction.auto.set)")
    call("control", "compaction.auto.set", js({"enabled": False}), cap=400)
    call("control", "compaction.auto.set", js({"enabled": True}), cap=400)

    notes.append("== HTML로 내보내기(session.export_html)")
    exported = call("control", "session.export_html", "{}", cap=600)
    for path in glob.glob(f"{WORK}/*.html") + glob.glob(f"{HOME}/**/*.html", recursive=True):
        notes.append(f"  생긴 파일: {path.replace(HOME, '<HOME>').replace(WORK, '<WORK>')} {os.path.getsize(path)}바이트")
    if isinstance(exported, dict):
        for value in exported.values():
            if isinstance(value, str) and os.path.isabs(value):
                notes.append(f"  답의 경로가 있는가: {os.path.exists(value)}, 크기 {os.path.getsize(value) if os.path.exists(value) else '-'}")

    notes.append("== 경로를 주고 내보내기")
    target = f"{HOME}/out/given.html"
    os.makedirs(os.path.dirname(target), exist_ok=True)
    call("control", "session.export_html", js({"path": target}), cap=600)
    notes.append(f"  준 경로에 생겼는가: {os.path.exists(target)}")
    notes.append("  작업 폴더: " + " ".join(sorted(name if not name.endswith(".html") else "gjc-session-<시각>_<세션 id>.html" for name in os.listdir(WORK))))
    exported_again = call("control", "session.export_html", "{}", cap=600)
    notes.append(f"  다시 내보내면 같은 이름인가: {exported == exported_again}")

    notes.append("== 가지 치기(session.fork)")
    sessions(); endpoints()
    call("control", "session.fork", "{}", cap=600)
    time.sleep(2)
    sessions(); endpoints()
    screen(5)

    notes.append("== 넘기기(session.handoff)")
    call("control", "session.handoff", "{}", cap=600)
    time.sleep(6)
    settle()
    sessions(); endpoints()
    call("query", "session.last_assistant", cap=500)
    screen(8)
    seen = [json.loads(line) for line in open(f"{HOME}/mock.jsonl")] if os.path.exists(f"{HOME}/mock.jsonl") else []
    notes.append(f"  모델 요청 {len(seen)}번. 마지막 요청의 끝 글: {(seen[-1].get('tail', [[None, '']])[-1][1][-300:] if seen else '')!r}")

finally:
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
