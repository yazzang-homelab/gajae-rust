#!/usr/bin/env python3
"""옮겨진 세션(`session.cwd.move`, 터미널 `/move`)을 ACP 클라이언트가 어떻게 보는지 본다.

사용법: move_acp_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
앱 중계(gajae-mobile의 브리지)는 터미널(tmux 창)에서 도는 세션에 `gjc --mode=acp`의 `session/load`로 붙는다.
이때 넘기는 `cwd`는 중계가 기억한 폴더이거나, 중계를 다시 띄운 뒤라면 tmux 창의 현재 폴더(`pane_current_path`)다.
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 옮기기 전, SDK로 옮긴 뒤, 터미널 `/move` 뒤에
띄운 폴더와 옮긴 폴더로 각각 `session/load`와 `session/prompt`를 보내 답·알림·세션을 호스트하는 프로세스 수를 적는다.
ACP 프로세스는 경우마다 새로 띄운다(한 프로세스는 세션마다 폴더 하나만 받는다).

환경 변수(소스 실행 등 다른 곳에서 돌릴 때):
  MOVE_ACP_HOME  씨앗 HOME을 복사하지 않고 이미 차려 둔 HOME을 쓴다(`<씨앗 HOME>` 자리에는 `-`를 적는다. models.yml의 mock 프로바이더 포트는 MOVE_ACP_PORT).
  MOVE_ACP_MOCK  모의 프로바이더 스크립트 경로.
  MOVE_ACP_SDK=0 SDK 클라이언트(`examples/probe`)를 쓰는 단계(SDK로 옮기기)를 건너뛴다. 터미널 `/move`만 본다.
"""
import glob, json, os, queue, re, shutil, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, BASE, TMUX = os.environ.get("MOVE_ACP_HOME", "/tmp/move-acp-probe"), "/tmp/move-acp-probe-work", "move-acp-probe"
PORT = int(os.environ.get("MOVE_ACP_PORT", "18798"))
MOCK = os.environ.get("MOVE_ACP_MOCK", f"{ROOT}/bench/discord_ask_mock.py")
WITH_SDK = os.environ.get("MOVE_ACP_SDK", "1") != "0"
A, B, C = f"{BASE}/a", f"{BASE}/b", f"{BASE}/c"
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent", GJC_NOTIFY="off", PROBE_CAP="100000000", PROBE_ALL="1")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")

subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
if SEED != "-":
    import e2e_images
    shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
    shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
    models = f"{HOME}/agent/models.yml"
    content = open(models).read()
    open(models, "w").write(e2e_images.set_models(content, PORT))
shutil.rmtree(BASE, ignore_errors=True)
for folder in (A, B, C):
    os.makedirs(folder)
mock = subprocess.Popen([sys.executable, MOCK, str(PORT), f"{HOME}/mock.jsonl"])
time.sleep(0.5)
subprocess.run(["tmux", "new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", A,
                f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"], check=True)
notes = []


def plain(text):
    """식별자와 경로를 가린다."""
    return UUID.sub("<uuid>", text).replace(HOME, "<HOME>").replace(BASE, "<BASE>")


def note(text):
    notes.append(plain(text))


def js(payload):
    return json.dumps(payload, ensure_ascii=False)


def call(work, *args, cap=500):
    began = time.time()
    got = subprocess.run([f"{EX}/probe", work, *args], env=ENV, capture_output=True, text=True)
    raw = (got.stdout + got.stderr).strip()
    note(f"[{work}] {' '.join(args)}\n  → ({time.time() - began:.1f}초) {raw[:cap]}")


def settle(work, limit=30.0):
    deadline = time.time() + limit
    while time.time() < deadline:
        got = subprocess.run([f"{EX}/probe", work, "query", "Q03"], env=ENV, capture_output=True, text=True).stdout
        if '"isStreaming":false' in got:
            return True
        time.sleep(0.5)
    return False


def ours(environ, argv):
    """이 HOME으로 도는 gjc 프로세스인지(탐침 자신과 셸·tmux·모의 프로바이더는 뺀다)."""
    if f"HOME={HOME}".encode() not in environ or not argv or not argv[0]:
        return False
    return os.path.basename(argv[0].decode(errors="replace")) not in ("python3", "python", "tmux", "bash", "sh", "env", "sleep", "timeout")


def hosts():
    """이 HOME으로 도는 gjc 프로세스들(브로커 제외)과 살아 있는 endpoint 파일."""
    found = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        try:
            environ = open(f"/proc/{entry}/environ", "rb").read().split(b"\0")
            argv = open(f"/proc/{entry}/cmdline", "rb").read().split(b"\0")
            cwd = os.readlink(f"/proc/{entry}/cwd")
        except OSError:
            continue
        if not ours(environ, argv):
            continue
        rest = " ".join(a.decode(errors="replace") for a in argv[1:] if a)
        if "broker-internal" in rest:
            continue
        # 소스 실행이면 실행기와 진입 파일 경로가 앞에 온다. 그 뒤의 인자만 적는다.
        rest = rest[rest.find(" --") + 1:] if " --" in rest else rest
        found.append(f"pid#{len(found) + 1} 인자=[{rest[:110]}] cwd={cwd}")
    note(f"  gjc 프로세스 {len(found)}개: {found}")
    for folder in (A, B, C):
        live = []
        for path in sorted(glob.glob(f"{folder}/.gjc/state/sdk/*.json")):
            try:
                live.append(f"{os.path.basename(path)} pid 살아 있음={os.path.isdir('/proc/%s' % json.load(open(path)).get('pid'))}")
            except (OSError, ValueError) as e:
                live.append(f"{os.path.basename(path)} 읽지 못함({e})")
        note(f"  {folder}: endpoint {live}")
    for path in sorted(glob.glob(f"{HOME}/agent/sessions/*/*.jsonl")):
        header = json.loads(open(path).readline())
        note(f"  세션 파일 {os.path.basename(os.path.dirname(path))[:10]}…/{os.path.basename(path)[-17:]} 줄 {sum(1 for _ in open(path))} 헤더 cwd={header.get('cwd')}")
    pane = subprocess.run(["tmux", "list-panes", "-t", f"={TMUX}:", "-F", "#{pane_current_path}"], capture_output=True, text=True).stdout.strip()
    note(f"  tmux가 보는 창의 폴더={pane}")


def screen(lines=5):
    got = subprocess.run(["tmux", "capture-pane", "-p", "-t", f"={TMUX}:"], capture_output=True, text=True).stdout
    tail = [line.rstrip() for line in got.splitlines() if line.strip()][-lines:]
    note("  터미널 화면 끝:\n" + "\n".join("    " + line[:150] for line in tail))


class Acp:
    """`gjc --mode=acp`와 표준 입출력으로 JSON-RPC를 주고받는다. 에이전트가 보낸 요청에는 오류로 답한다."""

    def __init__(self, cwd):
        self.proc = subprocess.Popen([GJC, "--mode=acp"], cwd=cwd, env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{HOME}/acp-stderr.txt", "a"))
        self.lines = queue.Queue()
        self.next = 0
        self.updates = {}
        self.texts = []
        self.asked = []
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for raw in self.proc.stdout:
            try:
                self.lines.put(json.loads(raw))
            except ValueError:
                self.lines.put({"잘못된 줄": raw[:200].decode(errors="replace")})
        self.lines.put(None)

    def send(self, message):
        self.proc.stdin.write((json.dumps(message) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params, timeout=90):
        """(걸린 초, 결과나 None, 오류나 None). 답이 없으면 오류에 까닭을 적는다."""
        self.next += 1
        mine, began = self.next, time.time()
        try:
            self.send({"jsonrpc": "2.0", "id": mine, "method": method, "params": params})
        except OSError as e:
            return 0.0, None, {"probe": f"보내지 못함: {e}"}
        while True:
            left = began + timeout - time.time()
            if left <= 0:
                return time.time() - began, None, {"probe": f"{timeout}초 안에 답이 없음"}
            try:
                message = self.lines.get(timeout=left)
            except queue.Empty:
                continue
            if message is None:
                return time.time() - began, None, {"probe": f"ACP 프로세스가 끝남(종료 코드 {self.proc.poll()})"}
            if message.get("id") == mine and "method" not in message:
                return time.time() - began, message.get("result"), message.get("error")
            if "method" in message and "id" in message:
                self.asked.append(message["method"])
                self.send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "probe"}})
            elif message.get("method") == "session/update":
                update = (message.get("params") or {}).get("update") or {}
                kind = update.get("sessionUpdate", "?")
                self.updates[kind] = self.updates.get(kind, 0) + 1
                text = (update.get("content") or {}).get("text") if isinstance(update.get("content"), dict) else None
                if kind == "agent_message_chunk" and text:
                    self.texts.append(text)

    def drain(self, secs):
        """`secs` 동안 더 오는 알림을 센다."""
        self.request("probe/없는-메서드", {}, timeout=secs)

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            self.proc.wait(timeout=10)
        return self.proc.returncode


def shown(result, error):
    if error is not None:
        return f"오류 {js(error)[:400]}"
    if isinstance(result, dict):
        return f"결과 키={sorted(result.keys())}"
    return f"결과 {js(result)[:200]}"


def through_acp(label, session, cwd, word):
    """새 ACP 프로세스로 `cwd`를 넘겨 세션을 불러오고 글을 하나 넣는다."""
    note(f"-- {label}: session/load cwd={cwd}")
    acp = Acp(cwd)
    took, result, error = acp.request("initialize", {"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False}})
    note(f"  initialize ({took:.1f}초) {shown(result, error)}")
    took, result, error = acp.request("session/load", {"sessionId": session, "cwd": cwd, "mcpServers": []})
    note(f"  session/load ({took:.1f}초) {shown(result, error)} · 다시 들려준 알림 {acp.updates}")
    loaded = error is None
    hosts()
    if loaded:
        acp.updates, acp.texts = {}, []
        took, result, error = acp.request("session/prompt", {"sessionId": session, "prompt": [{"type": "text", "text": word}]}, timeout=60)
        acp.drain(2)
        note(f"  session/prompt ({took:.1f}초) {shown(result, error)}{' ' + js(result) if isinstance(result, dict) else ''} · 턴 동안의 알림 {acp.updates} · 답 글 {js(''.join(acp.texts))[:120]}")
        screen()
    if acp.asked:
        note(f"  에이전트가 클라이언트에 보낸 요청: {sorted(set(acp.asked))}")
    note(f"  ACP 프로세스 종료 코드 {acp.close()}")
    time.sleep(2)
    hosts()
    return loaded


try:
    deadline = time.time() + 150
    while time.time() < deadline and not glob.glob(f"{A}/.gjc/state/sdk/*.json"):
        time.sleep(0.5)
    time.sleep(6)
    session = os.path.basename(glob.glob(f"{A}/.gjc/state/sdk/*.json")[0])[:-5]
    if WITH_SDK:
        note("== 턴 하나(터미널에서 띄운 세션, 띄운 폴더 a)")
        call(A, "control", "turn.prompt", js({"text": "첫 글"}))
        settle(A); time.sleep(1)
    hosts()

    note("== 옮기기 전")
    through_acp("옮기기 전, 띄운 폴더", session, A, "옮기기 전 글")

    if WITH_SDK:
        note("== SDK로 b로 옮긴 뒤(session.cwd.move)")
        call(A, "control", "session.cwd.move", js({"path": B}))
        time.sleep(3)
        hosts()
        through_acp("SDK로 옮긴 뒤, 띄운 폴더", session, A, "띄운 폴더로 넣은 글")
        through_acp("SDK로 옮긴 뒤, 옮긴 폴더", session, B, "옮긴 폴더로 넣은 글")

    note("== 터미널에서 /move 로 c로 옮긴 뒤")
    subprocess.run(["tmux", "send-keys", "-t", f"={TMUX}:", "-l", f"/move {C}"])
    time.sleep(0.5)
    subprocess.run(["tmux", "send-keys", "-t", f"={TMUX}:", "Enter"])
    time.sleep(4)
    hosts()
    through_acp("터미널 /move 뒤, 띄운 폴더", session, A, "띄운 폴더로 넣은 글 2")
    through_acp("터미널 /move 뒤, 창의 폴더", session, C, "창의 폴더로 넣은 글")
    screen(12)

finally:
    with open(OUT, "w") as out:
        out.write("\n".join(notes) + "\n")
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
    for entry in os.listdir("/proc"):
        # 불러오다가 띄워진 호스트가 남아 있으면 끝낸다(이 HOME의 것만).
        if not entry.isdigit():
            continue
        try:
            environ = open(f"/proc/{entry}/environ", "rb").read().split(b"\0")
            argv = open(f"/proc/{entry}/cmdline", "rb").read().split(b"\0")
        except OSError:
            continue
        if int(entry) != os.getpid() and ours(environ, argv):
            try:
                os.kill(int(entry), 15)
            except OSError:
                pass
