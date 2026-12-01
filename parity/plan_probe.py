#!/usr/bin/env python3
"""계획 모드의 승인 단계가 세션 호스트에서 어떻게 보이는지 본다.

사용법: plan_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, `mode.plan.set`으로 계획 모드를 켠 뒤
모델이 계획 파일을 쓰고 `resolve`로 승인을 구하는 턴을 넣는다. 그때 호스트의 질문·게이트·권한 조회와 상태,
이벤트, 터미널 화면에 무엇이 보이는지, 호스트 조작(`workflow.plan_approve` 등)으로 승인할 수 있는지를 적는다.
"""
import json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/plan-probe", "/tmp/plan-probe-work", "plan-probe", 18797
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


def call(*args, cap=1800):
    """probe를 부르고 응답 JSON(없으면 None)을 돌려준다. 부른 것과 답을 적는다."""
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


def mock_requests():
    try:
        return [json.loads(line) for line in open(f"{HOME}/mock.jsonl")]
    except FileNotFoundError:
        return []


def screen(lines=14):
    got = subprocess.run(["tmux", "capture-pane", "-p", "-t", f"={TMUX}:"], capture_output=True, text=True).stdout
    tail = [line.rstrip() for line in got.splitlines() if line.strip()][-lines:]
    notes.append("  화면 끝:\n" + "\n".join("    " + line[:150] for line in tail))


def state():
    got = quiet("query", "Q03")
    flag = "true" if '"isStreaming":true' in got else "false" if '"isStreaming":false' in got else "?"
    notes.append(f"  상태: isStreaming={flag}")
    return flag


def waiting():
    """승인을 기다리는 동안 채팅 쪽이 볼 수 있는 조회들."""
    for name in ("ask.requests.list", "workflow.gates.list", "permission.requests.list"):
        call("lookup", name, "{}", cap=1200)
    state()


def settle(limit=30.0):
    deadline = time.time() + limit
    while time.time() < deadline:
        if '"isStreaming":false' in quiet("query", "Q03"):
            return True
        time.sleep(0.5)
    return False


def models_seen(before):
    for seen in mock_requests()[before:]:
        notes.append(f"  모델 요청: 마지막 역할 {seen.get('last_role')}, 도구 결과 {(seen.get('tool_result') or '')[:400]!r}, 끝 글 {seen.get('tail', [[None, '']])[-1][1][-120:]!r}")


SEEN = [0]


def events():
    """앞서 적은 뒤로 온 링 이벤트를 적는다(종류와, 있으면 끝난 모양)."""
    follow_log.flush()
    lines = [line.rstrip() for line in open(f"{HOME}/follow.txt") if line.startswith("ring ")]
    fresh, SEEN[0] = lines[SEEN[0]:], len(lines)
    shown = []
    for line in fresh:
        parts = line.split(None, 4)
        kind, rest = (parts[3] if len(parts) > 3 else "?"), (parts[4] if len(parts) > 4 else "")
        at = rest.find('"outcome"')
        shown.append(kind + (" " + rest[at:at + 110].split("}")[0] + "}" if at >= 0 else ""))
    notes.append("  이벤트: " + (" → ".join(shown) if shown else "(없음)"))


def session_tail(count=6):
    """세션 파일의 끝 항목들(종류와 도구 이름·세부). 채팅 쪽이 승인 대기를 알아볼 단서가 여기에만 있다."""
    import glob
    paths = sorted(glob.glob(f"{HOME}/agent/sessions/**/*.jsonl", recursive=True), key=os.path.getmtime)
    if not paths:
        notes.append("  세션 파일 없음")
        return
    rows = [json.loads(line) for line in open(paths[-1]) if line.strip()]
    for row in rows[-count:]:
        message = row.get("message") or {}
        if row.get("type") == "message":
            content = message.get("content")
            parts = [f"{p.get('type')}:{p.get('name')}" if p.get("name") else str(p.get("type")) for p in content] if isinstance(content, list) else ["글"]
            extra = {k: message[k] for k in ("toolName", "details", "stopReason", "isError") if k in message}
            notes.append(f"    message {message.get('role')} {parts} {js(extra)[:420]}")
        else:
            notes.append(f"    {row.get('type')} " + js({k: v for k, v in row.items() if k not in ("type", "id", "parentId", "timestamp")})[:200])


def keys(*names):
    subprocess.run(["tmux", "send-keys", "-t", f"={TMUX}:", *names], check=True)


follow_log = open(f"{HOME}/follow.txt", "w")
follow = None
try:
    time.sleep(8)
    follow = subprocess.Popen([f"{EX}/follow", WORK, "200"], env=dict(ENV, FOLLOW_CAPS="", FOLLOW_DUMP="700"), stdout=follow_log, stderr=subprocess.STDOUT)
    time.sleep(1)

    notes.append("== 계획 모드를 켠다")
    call("control", "mode.plan.set", js({"on": True}))
    screen(4)
    events()

    notes.append("== 계획을 쓰고 승인을 구하는 턴")
    before = len(mock_requests())
    call("control", "turn.prompt", js({"text": "계획쓰기: 탐침 계획"}))
    time.sleep(6)
    tools = (mock_requests()[before:] or [{}])[0].get("tools") or []
    notes.append(f"  계획 모드에서 모델이 받은 도구 {len(tools)}개: {' '.join(sorted(t for t in tools if t))}")
    models_seen(before)
    waiting()
    events()
    notes.append("  세션 파일 끝:")
    session_tail()
    screen()
    call("query", "session.last_assistant", cap=600)

    notes.append("== 승인을 기다리는 동안 글을 넣는다(turn.prompt)")
    before = len(mock_requests())
    call("control", "turn.prompt", js({"text": "기다리는 중에 넣은 글"}))
    time.sleep(4)
    models_seen(before)
    state()
    events()
    screen(8)

    notes.append("== 호스트 조작으로 승인해 본다")
    call("control", "workflow.plan_approve", js({"id": "plan", "choice": "Approve and execute"}))
    call("control", "workflow.gate_answer", js({"id": "plan", "answer": "Approve and execute"}))
    call("control", "ask.answer", js({"id": "plan", "answer": {"selected": ["Approve and execute"]}}))
    state()

    notes.append("== 검토 창이 떠 있을 때 승인을 또 구한다")
    before = len(mock_requests())
    call("control", "turn.prompt", js({"text": "계획쓰기: 겹친 계획"}))
    time.sleep(8)
    models_seen(before)
    state()
    events()
    notes.append("  세션 파일 끝:")
    session_tail(3)
    screen(9)

    notes.append("== 터미널에서 Esc로 검토 창을 닫는다(계획 모드는 켜진 채)")
    keys("Escape")
    time.sleep(1.5)
    state()
    events()
    screen(5)

    notes.append("== 검토 창이 없을 때 Esc를 두 번 더 누른다")
    keys("Escape"); time.sleep(0.5); keys("Escape"); time.sleep(1.0)
    state()
    events()
    screen(5)
    call("query", "session.last_assistant", cap=300)

    notes.append("== 닫은 뒤 승인을 또 구한다")
    before = len(mock_requests())
    call("control", "turn.prompt", js({"text": "계획쓰기: 닫은 뒤 계획"}))
    time.sleep(6)
    models_seen(before)
    state()
    events()
    screen(9)

    notes.append("== 이 세션이 도는 tmux 창 찾기")
    panes = subprocess.run(["tmux", "list-panes", "-a", "-F", "#{pane_pid} #{pane_id} #{session_name}"], capture_output=True, text=True).stdout
    for line in panes.splitlines():
        if line.endswith(f" {TMUX}"):
            pane_pid = line.split()[0]
            comm = open(f"/proc/{pane_pid}/comm").read().strip()
            notes.append(f"  창의 첫 프로세스: {comm} (pane_pid), 창 id 모양 {line.split()[1][:1]}N")
            children = subprocess.run(["pgrep", "-P", pane_pid], capture_output=True, text=True).stdout.split()
            notes.append(f"  그 자식 프로세스 {len(children)}개: " + " ".join(open(f"/proc/{c}/comm").read().strip() for c in children if os.path.exists(f"/proc/{c}/comm")))
    import glob
    for path in glob.glob(f"{WORK}/.gjc/state/sdk/*.json"):
        endpoint = json.load(open(path))
        pid = endpoint.get("pid")
        chain = []
        while pid and pid > 1 and len(chain) < 6:
            stat = open(f"/proc/{pid}/stat").read()
            chain.append(f"{open(f'/proc/{pid}/comm').read().strip()}")
            pid = int(stat.rsplit(")", 1)[1].split()[1])
        notes.append(f"  endpoint의 pid에서 위로: {' ← '.join(chain)}; endpoint pid가 창의 첫 프로세스인가: {str(endpoint.get('pid')) == pane_pid}")

    notes.append("== 계획 모드를 호스트로 끈다(승인 창이 떠 있을 때)")
    call("control", "mode.plan.set", js({"on": False}))
    time.sleep(1.5)
    state()
    screen(8)

    events()
    notes.append("  세션 파일 끝:")
    session_tail(3)
    notes.append("== 터미널에서 Esc")
    keys("Escape")
    time.sleep(1.5)
    state()
    events()
    screen(8)

    notes.append("== 다시 켜고 승인을 구한 뒤 터미널에서 승인(Tab으로 선택지로 가서 → 로 '문맥 유지'를 골라 Enter)")
    call("control", "mode.plan.set", js({"on": True}))
    before = len(mock_requests())
    call("control", "turn.prompt", js({"text": "계획쓰기: 둘째 계획"}))
    time.sleep(6)
    state()
    screen()
    events()
    keys("Tab"); time.sleep(0.3); keys("Right"); time.sleep(0.2); keys("Right"); time.sleep(0.3)
    screen(4)
    approved = len(mock_requests())
    keys("Enter")
    time.sleep(5)
    settled = settle(20)
    notes.append(f"  승인 뒤 턴이 끝남: {settled}")
    for seen in mock_requests()[approved:]:
        notes.append(f"  승인 뒤 모델 요청: 도구 {len(seen.get('tools') or [])}개, 받은 글(끝 600자) {seen.get('text', '')[-600:]!r}")
    state()
    events()
    notes.append("  세션 파일 끝:")
    session_tail(5)
    screen(10)
    call("query", "session.last_assistant", cap=600)
    notes.append("  작업 폴더: " + " ".join(sorted(os.listdir(WORK))))

finally:
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
    if follow:
        follow.terminate()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
