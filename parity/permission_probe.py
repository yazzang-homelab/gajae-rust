#!/usr/bin/env python3
"""권한 요청(외부 권한 채널)의 실제 모양을 본다.

사용법: permission_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, `permission.channel.set`으로 채널을 켠 뒤
도구를 부르는 턴을 넣어 `permission.requests.list`에 무엇이 뜨는지, `permission.respond`로 허락·거절했을 때
도구와 모델에 무엇이 가는지, 채널을 끄면 어떻게 되는지를 적는다.
"""
import json, os, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/perm-probe", "/tmp/perm-probe-work", "perm-probe", 18799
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


def call(*args):
    """probe를 부르고 (적은 줄, 응답 JSON 또는 None)을 돌려준다."""
    began = time.time()
    got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
    raw = (got.stdout + got.stderr).strip()
    notes.append(f"{' '.join(args)}\n  → ({time.time() - began:.1f}초) {raw[:1800]}")
    at = raw.find(" ok ")
    try:
        return json.loads(raw[at + 4:]) if at >= 0 else None
    except ValueError:
        return None


def pending(limit=8.0, quiet=True):
    """권한 요청이 뜰 때까지 기다려 목록 응답의 요청들을 돌려준다."""
    deadline = time.time() + limit
    while time.time() < deadline:
        got = subprocess.run([f"{EX}/probe", WORK, "lookup", "permission.requests.list", "{}"], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True).stdout
        at = got.find(" ok ")
        try:
            body = json.loads(got[at + 4:]) if at >= 0 else None
        except ValueError:
            body = None
        items = body if isinstance(body, list) else [body]
        found = [r for item in items if isinstance(item, dict) for r in item.get("requests", [])]
        if found:
            return found
        time.sleep(0.4)
    return []


def streaming():
    got = subprocess.run([f"{EX}/probe", WORK, "query", "Q03"], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True).stdout
    flags = {key: (f'"{key}":true' in got, f'"{key}":false' in got) for key in ("isStreaming",)}
    modes = [part.split('"')[2] for part in got.split('"permissionMode"')[1:2] if len(part.split('"')) > 2]
    notes.append(f"  상태: isStreaming={'true' if flags['isStreaming'][0] else 'false' if flags['isStreaming'][1] else '?'}, permissionMode={modes[0] if modes else '(Q03에 없음)'}")


def answer(request, kind, comment=None):
    option = next((o for o in request.get("options", []) if o.get("kind") == kind), None)
    if not option:
        notes.append(f"  ({kind} 선택지가 없음)")
        return
    payload = {"sessionId": request["sessionId"], "id": request["id"], "optionId": option["optionId"]}
    if comment is not None:
        payload["comment"] = comment
    call("control", "permission.respond", js(payload))


def turn(text, wait=6.0):
    before = len(requests())
    call("control", "turn.prompt", js({"text": text}))
    found = pending(wait)
    notes.append(f"  권한 요청 {len(found)}개" + "".join("\n    " + json.dumps(r, ensure_ascii=False)[:900] for r in found))
    return before, found


def settle(before, limit=75.0):
    deadline = time.time() + limit
    while time.time() < deadline:
        got = subprocess.run([f"{EX}/probe", WORK, "query", "Q03"], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True).stdout
        if '"isStreaming":false' in got:
            break
        time.sleep(0.5)
    for seen in requests()[before:]:
        notes.append(f"  모델 요청: 마지막 역할 {seen.get('last_role')}, 도구 결과 {(seen.get('tool_result') or '')[:300]!r}")
    call("query", "session.last_assistant")


follow_log = open(f"{HOME}/follow.txt", "w")
follow = None
try:
    time.sleep(8)
    follow = subprocess.Popen([f"{EX}/follow", WORK, "200"], env=dict(ENV), stdout=follow_log, stderr=subprocess.STDOUT)
    time.sleep(1)
    notes.append("== 채널을 켜기 전")
    call("lookup", "permission.requests.list", "{}")
    streaming()
    before, found = turn("실행: echo 켜기전 > before.txt", 3)
    settle(before)
    notes.append(f"  before.txt {'생김' if os.path.exists(f'{WORK}/before.txt') else '없음'}")
    call("control", "permission.respond", js({"sessionId": "x", "id": "y", "optionId": "z"}))

    notes.append("== 채널을 켠다")
    call("control", "permission.channel.set", js({"enabled": True}))
    call("control", "permission.channel.set", js({"enabled": True}))
    call("lookup", "permission.requests.list", "{}")
    streaming()
    screen()

    notes.append("== 명령(bash): 한 번 허락")
    before, found = turn("실행: echo 허락됨 > allowed.txt")
    streaming()
    screen()
    if found:
        notes.append(f"  만료까지 {found[0].get('expiresAt')} (지금 {time.strftime('%Y-%m-%dT%H:%M:%S', time.gmtime())}Z)")
        answer(found[0], "allow_once")
        call("control", "permission.respond", js({"sessionId": found[0]["sessionId"], "id": found[0]["id"], "optionId": found[0]["options"][0]["optionId"]}))
    settle(before)
    notes.append(f"  allowed.txt {'생김' if os.path.exists(f'{WORK}/allowed.txt') else '없음'}")

    notes.append("== 명령(bash): 거절하며 한마디")
    before, found = turn("실행: echo 거절됨 > rejected.txt")
    if found:
        answer(found[0], "reject_once", "지금은 하지 마세요")
    settle(before)
    notes.append(f"  rejected.txt {'생김' if os.path.exists(f'{WORK}/rejected.txt') else '없음'}")

    notes.append("== 허락하는 선택지에 한마디(거절에만 됨)")
    before, found = turn("실행: echo 한마디")
    if found:
        answer(found[0], "allow_once", "한마디")
        answer(found[0], "allow_once")
    settle(before)

    notes.append("== 읽기(read)도 묻는가")
    open(f"{WORK}/note.txt", "w").write("읽을 글\n")
    before, found = turn("그림읽기: note.txt", 4)
    if found:
        answer(found[0], "allow_once")
    settle(before)

    notes.append("== 파일 쓰기(write)도 묻는가: 한 번 허락")
    before, found = turn("파일쓰기: written.txt", 4)
    if found:
        answer(found[0], "allow_once")
    settle(before)
    notes.append(f"  written.txt {'생김' if os.path.exists(f'{WORK}/written.txt') else '없음'}")
    notes.append("== 파일 쓰기: 거절")
    before, found = turn("파일쓰기: denied.txt", 4)
    if found:
        answer(found[0], "reject_once")
    settle(before)
    notes.append(f"  denied.txt {'생김' if os.path.exists(f'{WORK}/denied.txt') else '없음'}")
    notes.append("== 작업 폴더 밖에 쓰기")
    before, found = turn(f"파일쓰기: {HOME}/outside.txt", 4)
    if found:
        answer(found[0], "reject_once")
    settle(before)
    notes.append(f"  outside.txt {'생김' if os.path.exists(f'{HOME}/outside.txt') else '없음'}")

    notes.append("== 요청이 떠 있을 때 채널을 끈다(명령)")
    before, found = turn("실행: echo 끄는중 > off.txt")
    call("control", "permission.channel.set", js({"enabled": False}))
    settle(before)
    notes.append(f"  off.txt {'생김' if os.path.exists(f'{WORK}/off.txt') else '없음'}")
    call("control", "permission.channel.set", js({"enabled": True}))

    notes.append("== 아무도 답하지 않는다(만료 60초)")
    began = time.time()
    before, found = turn("실행: echo 만료 > expired.txt")
    settle(before, 90)
    notes.append(f"  턴이 끝날 때까지 {time.time() - began:.0f}초, expired.txt {'생김' if os.path.exists(f'{WORK}/expired.txt') else '없음'}")

    notes.append("== 늘 허락(allow_always) 뒤에 같은 도구")
    before, found = turn("실행: echo 늘허락1")
    if found:
        answer(found[0], "allow_always")
    settle(before)
    before, found = turn("실행: echo 늘허락2", 4)
    if found:
        answer(found[0], "allow_once")
    settle(before)

    notes.append("== 요청이 떠 있을 때 채널을 끈다")
    before, found = turn("그림읽기: note.txt", 4) if not found else turn("실행: echo 끄기", 4)
    call("control", "permission.channel.set", js({"enabled": False}))
    call("lookup", "permission.requests.list", "{}")
    streaming()
    settle(before)
    screen()

    notes.append("== 끈 뒤의 명령")
    before, found = turn("실행: echo 끈뒤 > after.txt", 4)
    streaming()
    screen()
    settle(before)
    notes.append(f"  after.txt {'생김' if os.path.exists(f'{WORK}/after.txt') else '없음'}")
    call("control", "permission_mode.set", js({"mode": "allow"}))
    before, found = turn("실행: echo 다시허용 > again.txt", 3)
    settle(before)
    notes.append(f"  again.txt {'생김' if os.path.exists(f'{WORK}/again.txt') else '없음'}")

    follow_log.flush()
    kinds = sorted({line.split()[3] for line in open(f"{HOME}/follow.txt") if line.startswith("ring ") and len(line.split()) > 3})
    notes.append("== 본 이벤트 종류: " + " ".join(kinds))
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
finally:
    if follow:
        follow.terminate()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
