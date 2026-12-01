#!/usr/bin/env python3
"""`--mode acp` 대조: 같은 JSON-RPC 대본을 원본과 재구현에 넣고 정규화해 비교한다.

사용법: python3 parity/acp_probe.py [--skip-run] [main] [bridge] [ro]  (이름을 주면 그 대본만; main=기본 대본, bridge=fs·폼 청구 위임, ro=읽기만 위임, broker=색인·브로커 경로: 목록·live attach·이중 호스트)
출력: parity/out/acp/{orig,orig2,gjcn}.txt(정규화한 줄), compare.txt(요약과 차이).
원본을 두 번(orig, orig2) 돌려 원본끼리 갈리는 곳(경쟁 순서)을 가린다. 단계마다 받은 프레임을 정렬해 집합으로 비교하고(`집합`),
순서까지 같은지도 따로 센다(`순서`). 시각·세션 id·uuid·임시 경로는 자리표시자로 바꾼다.
"""
import json, os, queue, re, shutil, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.environ.get("ACP_OUT", f"{ROOT}/parity/out/acp")
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = os.environ.get("ACP_GJCN", f"{ROOT}/gjcn/target/release/gjcn")
PORT0 = int(os.environ.get("ACP_PORT", "19104"))
SEED = os.environ.get("ACP_SEED_HOME", "/tmp/tbfollow")
def big_png(width=360, height=300):
    """압축이 안 되는(난수) 화소의 PNG. 프롬프트 프레임이 256 KiB를 넘어 이미지를 올려 보내게 된다."""
    import base64, random, struct, zlib
    rng = random.Random(7)
    raw = b"".join(b"\x00" + bytes(rng.randrange(256) for _ in range(width * 3)) for _ in range(height))
    chunk = lambda tag, body: struct.pack(">I", len(body)) + tag + body + struct.pack(">I", zlib.crc32(tag + body))
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 0)) + chunk(b"IEND", b"")
    return base64.b64encode(png).decode()


IMG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg=="

UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
TS = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z")


def normalize(value, home):
    text = json.dumps(value, ensure_ascii=False, sort_keys=True)
    text = text.replace(home, "<HOME>")
    text = TS.sub("<TS>", text)
    text = UUID.sub("<ID>", text)
    text = re.sub(r"[0-9a-f]{8}\b(?=\")", "<SHORT>", text) if '"messageId"' in text else text
    return text


class Run:
    def __init__(self, label, exe, port):
        self.label, self.exe, self.port = label, exe, port
        self.home = f"{os.environ.get('ACP_HOME_BASE', '/tmp')}/acpprobe-{os.environ.get('ACP_TAG', '')}{label}"
        shutil.rmtree(self.home, ignore_errors=True)
        shutil.copytree(SEED, self.home, symlinks=True)
        shutil.rmtree(f"{self.home}/agent/sessions", ignore_errors=True)
        self.work = f"{self.home}/work"
        shutil.rmtree(self.work, ignore_errors=True); os.makedirs(self.work)
        models = open(f"{self.home}/agent/models.yml").read()
        open(f"{self.home}/agent/models.yml", "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{port}", models))
        open(f"{self.home}/agent/config.yml", "a").write("\nmodelRoles:\n  default: mock/m\n")
        self.mock = subprocess.Popen(["python3", f"{ROOT}/bench/discord_ask_mock.py", str(port), f"{self.home}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.6)
        env = dict(os.environ, HOME=self.home, GJC_CODING_AGENT_DIR=f"{self.home}/agent", GJC_NOTIFY="off")
        self.proc = subprocess.Popen([exe, "--mode=acp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{self.home}/err.log", "w"), env=env, cwd=self.work)
        self.inbox = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.next_id = 0
        self.sid = None
        self.steps = []  # (이름, [정규화한 프레임...])
        # 도구 찾기(search_tool_bm25) 결과는 호스트 도구 목록의 차이라 위임 대조에서는 가린다.
        self.mask_discovery = False

    def _read(self):
        for line in self.proc.stdout:
            try:
                self.inbox.put(json.loads(line))
            except ValueError:
                self.inbox.put({"unparsed": line.decode("utf-8", "replace")})
        self.inbox.put(None)

    def send(self, obj):
        self.proc.stdin.write((json.dumps(obj, ensure_ascii=False) + "\n").encode())
        self.proc.stdin.flush()

    def step(self, name, method, params, timeout=40, on_request=None, settle=0.8, during=None):
        """요청 하나를 보내고 응답까지, 응답 뒤 `settle`초 동안 온 프레임을 모은다."""
        self.next_id += 1
        rid = self.next_id
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        if during:
            threading.Thread(target=during, daemon=True).start()
        frames, deadline, answered = [], time.time() + timeout, None
        while time.time() < deadline:
            try:
                x = self.inbox.get(timeout=0.1)
            except queue.Empty:
                if answered is not None and time.time() - answered > settle:
                    break
                continue
            if x is None:
                frames.append({"EOF": True})
                break
            if "method" in x and "id" in x:
                result = (on_request or (lambda r: {"outcome": {"outcome": "cancelled"}}))(x)
                frames.append({"AGENT_REQUEST": x["method"], "params": x.get("params")})
                reply = {"error": result["__error__"]} if isinstance(result, dict) and "__error__" in result else {"result": result}
                self.send({"jsonrpc": "2.0", "id": x["id"], **reply})
                continue
            frames.append(x)
            if x.get("id") == rid and "method" not in x:
                answered = time.time()
                if method == "session/new" and "result" in x:
                    self.sid = x["result"]["sessionId"]
        else:
            frames.append({"TIMEOUT": method})
        if self.mask_discovery:
            frames = [mask_discovery(f) for f in frames]
        text = [normalize(self.fix(f), self.home) for f in frames]
        self.steps.append((name, text))
        return frames

    def fix(self, frame):
        raw = json.dumps(frame, ensure_ascii=False)
        if self.sid:
            raw = raw.replace(self.sid, "<SID>")
        return json.loads(raw)

    def notify(self, method, params):
        self.send({"jsonrpc": "2.0", "method": method, "params": params})

    def close(self):
        for p in (self.proc, self.mock, *getattr(self, "peers", [])):
            try:
                p.kill()
            except Exception:
                pass
        subprocess.run(["pkill", "-f", f"discord_ask_mock.py {self.port}"], check=False)


def mask_discovery(frame):
    """도구 찾기 결과를 낸 `tool_call_update`의 내용을 가린다(나머지 키는 그대로 견준다)."""
    update = (frame.get("params") or {}).get("update") if isinstance(frame, dict) else None
    if isinstance(update, dict) and update.get("sessionUpdate") == "tool_call_update" and "activated_tools" in json.dumps(update, ensure_ascii=False):
        masked = {k: v for k, v in update.items() if k not in ("content", "rawOutput")}
        return {**frame, "params": {**frame["params"], "update": {**masked, "masked": "도구 찾기 결과"}}}
    return frame


def pick(option):
    return lambda request: {"outcome": {"outcome": "selected", "optionId": option}}


def script(run):
    caps = {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False, "_meta": {"gjc": {"permissionHandling": "prompt"}}}
    run.step("initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "probe", "version": "1"}})
    run.step("authenticate", "authenticate", {"methodId": "agent"})
    run.step("authenticate_bad", "authenticate", {"methodId": "nope"})
    run.step("new_relative_cwd", "session/new", {"cwd": "relative", "mcpServers": []})
    run.step("new_bad_ephemeral", "session/new", {"cwd": run.work, "mcpServers": [], "_meta": {"gjc": {"ephemeral": "yes"}}})
    run.step("new", "session/new", {"cwd": run.work, "mcpServers": []}, settle=1.5)
    sid = run.sid
    prompt = lambda text: [{"type": "text", "text": text}]
    run.step("prompt_ask_option", "session/prompt", {"sessionId": sid, "prompt": prompt("질문")}, on_request=pick("option:1"))
    run.step("prompt_ask_cancelled", "session/prompt", {"sessionId": sid, "prompt": prompt("질문")})
    run.step("prompt_after_ask_cancel", "session/prompt", {"sessionId": sid, "prompt": prompt("바로끝")})
    run.step("prompt_long", "session/prompt", {"sessionId": sid, "prompt": prompt("긴글")})
    run.step("prompt_bash_allow", "session/prompt", {"sessionId": sid, "prompt": prompt("실행: echo hi")}, on_request=pick("allow_once"))
    run.step("prompt_bash_reject", "session/prompt", {"sessionId": sid, "prompt": prompt("실행: echo no")}, on_request=pick("reject_once"))
    run.step("prompt_bash_cancelled_permission", "session/prompt", {"sessionId": sid, "prompt": prompt("실행: echo no2")})
    run.step("prompt_error", "session/prompt", {"sessionId": sid, "prompt": prompt("오류내기")})
    run.step("prompt_cancel", "session/prompt", {"sessionId": sid, "prompt": prompt("실행: sleep 30")}, on_request=pick("allow_once"),
             during=lambda: (time.sleep(2.5), run.notify("session/cancel", {"sessionId": sid})))
    run.step("prompt_image_staged", "session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "큰 그림"}, {"type": "image", "data": big_png(), "mimeType": "image/png"}]}, timeout=60)
    run.step("prompt_image", "session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "본문"}, {"type": "image", "data": IMG, "mimeType": "image/png"}, {"type": "resource_link", "uri": "file:///x", "name": "x"}]})
    run.step("prompt_empty", "session/prompt", {"sessionId": sid, "prompt": []})
    run.step("prompt_unknown_session", "session/prompt", {"sessionId": "nope", "prompt": prompt("x")})
    run.step("set_thinking", "session/set_config_option", {"sessionId": sid, "configId": "thinking", "value": "low"})
    run.step("set_mode_plan", "session/set_mode", {"sessionId": sid, "modeId": "plan"})
    run.step("set_mode_default", "session/set_mode", {"sessionId": sid, "modeId": "default"})
    run.step("set_mode_bad", "session/set_mode", {"sessionId": sid, "modeId": "x"})
    run.step("set_model", "session/set_model", {"sessionId": sid, "modelId": "mock/m"})
    run.step("set_config_unknown", "session/set_config_option", {"sessionId": sid, "configId": "zzz", "value": "a"})
    run.step("sdk_query_metadata", "_gjc/sdk/query", {"sessionId": sid, "query": "session.metadata", "input": {}})
    run.step("sdk_control_prohibited", "_gjc/sdk/control", {"sessionId": sid, "operation": "session.new", "input": {}})
    run.step("sdk_control_permission_mode", "_gjc/sdk/control", {"sessionId": sid, "operation": "permission_mode.set", "input": {"mode": "prompt"}})
    for name in ["runtime.capabilities", "skill.list/state", "session.progress", "models.profiles.list", "extensions.list", "config.list/get", "workflow.gates.list", "goal.list/get", "auth.providers", "providers.list/active"]:
        run.step("query_" + name, "_gjc/sdk/query", {"sessionId": sid, "query": name, "input": {}})
    run.step("query_models.profiles.list_input", "_gjc/sdk/query", {"sessionId": sid, "query": "models.profiles.list", "input": {"x": 1}})
    run.step("query_session.progress_input", "_gjc/sdk/query", {"sessionId": sid, "query": "session.progress", "input": {"x": 1}})
    run.step("prompt_progress", "session/prompt", {"sessionId": sid, "prompt": prompt("/progress")})
    run.step("list", "session/list", {"cwd": run.work})
    run.step("close", "session/close", {"sessionId": sid})
    run.step("load_replay", "session/load", {"sessionId": sid, "cwd": run.work, "mcpServers": []}, settle=2.0)
    run.step("prompt_after_load", "session/prompt", {"sessionId": sid, "prompt": prompt("바로끝")})
    run.step("close2", "session/close", {"sessionId": sid})
    run.step("resume", "session/resume", {"sessionId": sid, "cwd": run.work, "mcpServers": []}, settle=1.5)
    forked = run.step("fork", "session/fork", {"sessionId": sid, "cwd": run.work, "mcpServers": []}, settle=1.5)
    fork_sid = next((f["result"]["sessionId"] for f in forked if isinstance(f.get("result"), dict) and "sessionId" in f["result"]), None)
    run.step("fork_unknown", "session/fork", {"sessionId": "00000000-0000-4000-8000-000000000000", "cwd": run.work, "mcpServers": []})
    run.step("list_after_fork", "session/list", {"cwd": run.work})
    if fork_sid:
        run.step("fork_close", "session/close", {"sessionId": fork_sid})
        run.step("fork_load", "session/load", {"sessionId": fork_sid, "cwd": run.work, "mcpServers": []}, settle=2.0)
        run.step("fork_close2", "session/close", {"sessionId": fork_sid})
    run.step("load_unknown", "session/load", {"sessionId": "00000000-0000-4000-8000-000000000000", "cwd": run.work, "mcpServers": []})
    run.step("delete", "session/delete", {"sessionId": sid})
    run.step("list_after_delete", "session/list", {"cwd": run.work})
    run.step("unknown_method", "session/nothing", {})


def bridge_reply(request):
    """클라이언트 쪽 응답: 파일은 디스크와 다른 글을 주고, 폼 청구는 `ELICIT`가 정한 대로 답하며, 허락은 한 번 허락한다."""
    method, params = request["method"], request.get("params") or {}
    if method == "fs/read_text_file":
        if params.get("path", "").endswith("denied.txt"):
            return {"__error__": {"code": -32603, "message": "접근 거절"}}
        return {"content": "클라이언트 버퍼 첫줄\n둘째줄\n"}
    if method == "fs/write_text_file":
        return {}
    if method == "elicitation/create":
        schema = params.get("requestedSchema", {}).get("properties", {}).get("value", {})
        if "oneOf" not in schema:
            return {"action": "accept", "content": {"value": "자유 입력"}}
        return ELICIT["answer"](schema)
    return {"outcome": {"outcome": "selected", "optionId": "allow_once"}}


ELICIT = {"answer": lambda schema: {"action": "accept", "content": {"value": "option:1"}}}


def script_bridge(run):
    """클라이언트가 fs 읽기·쓰기·터미널·폼 청구를 모두 알린 경우: 도구가 클라이언트로 위임되고 질문은 폼으로 간다."""
    caps = {"fs": {"readTextFile": True, "writeTextFile": True}, "terminal": True, "elicitation": {"form": {}}, "_meta": {"gjc": {"permissionHandling": "auto"}}}
    run.step("initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "probe", "version": "1"}})
    run.step("new", "session/new", {"cwd": run.work, "mcpServers": []}, settle=1.5)
    sid = run.sid
    run.mask_discovery = True
    open(f"{run.work}/disk.txt", "w").write("디스크 글\n")
    prompt = lambda text: [{"type": "text", "text": text}]
    ask = lambda name, text, answer: (ELICIT.update(answer=answer), run.step(name, "session/prompt", {"sessionId": sid, "prompt": prompt(text)}, on_request=bridge_reply, settle=1.5))
    run.step("read_delegated", "session/prompt", {"sessionId": sid, "prompt": prompt(f"그림읽기: {run.work}/disk.txt")}, on_request=bridge_reply, settle=1.5)
    run.step("read_missing_on_disk", "session/prompt", {"sessionId": sid, "prompt": prompt(f"그림읽기: {run.work}/none.txt")}, on_request=bridge_reply, settle=1.5)
    run.step("read_client_error", "session/prompt", {"sessionId": sid, "prompt": prompt(f"그림읽기: {run.work}/denied.txt")}, on_request=bridge_reply, settle=1.5)
    run.step("write_delegated", "session/prompt", {"sessionId": sid, "prompt": prompt(f"파일쓰기: {run.work}/out.txt")}, on_request=bridge_reply, settle=1.5)
    run.step("bash_stays_local", "session/prompt", {"sessionId": sid, "prompt": prompt("실행: echo 로컬")}, on_request=bridge_reply, settle=1.5)
    ask("elicit_option", "질문", lambda schema: {"action": "accept", "content": {"value": "option:1"}})
    ask("elicit_decline", "질문", lambda schema: {"action": "decline"})
    ask("elicit_unknown_value", "질문", lambda schema: {"action": "accept", "content": {"value": "option:99"}})
    ask("elicit_other_text", "질문", lambda schema: {"action": "accept", "content": {"value": "option:2"}})
    ask("elicit_error", "질문", lambda schema: {"__error__": {"code": -32603, "message": "클라이언트 오류"}})
    run.step("written_file", "session/list", {"cwd": run.work})
    run.steps.append(("disk_state", [f"out.txt 있음={os.path.exists(run.work + '/out.txt')}", f"disk.txt={open(run.work + '/disk.txt').read()!r}"]))


def script_readonly(run):
    """클라이언트가 읽기만 알린 경우: 쓰기는 디스크로 간다(알린 방법만 정의로 싣는다)."""
    caps = {"fs": {"readTextFile": True, "writeTextFile": False}, "_meta": {"gjc": {"permissionHandling": "auto"}}}
    run.step("initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "probe", "version": "1"}})
    run.step("new", "session/new", {"cwd": run.work, "mcpServers": []}, settle=1.5)
    sid = run.sid
    prompt = lambda text: [{"type": "text", "text": text}]
    run.step("read_delegated", "session/prompt", {"sessionId": sid, "prompt": prompt(f"그림읽기: {run.work}/none.txt")}, on_request=bridge_reply, settle=1.5)
    run.step("write_local", "session/prompt", {"sessionId": sid, "prompt": prompt(f"파일쓰기: {run.work}/out.txt")}, on_request=bridge_reply, settle=1.5)
    run.steps.append(("disk_state", [f"out.txt={open(run.work + '/out.txt').read()!r}" if os.path.exists(f"{run.work}/out.txt") else "out.txt 없음"]))


def live_hosts(run, settle=1.0):
    """작업 폴더가 cwd인 살아 있는 세션 호스트 프로세스 수(원본은 `sdk session-host-internal`, 재구현은 `--mode host`). 종료·기동이 가라앉기를 기다린다."""
    time.sleep(settle)
    count = 0
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            if os.readlink(f"/proc/{pid}/cwd") != run.work:
                continue
            args = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")
            if b"session-host-internal" in args or (b"host" in args and (b"--mode" in args or b"--mode=host" in args)) or b"--mode=host" in args:
                count += 1
        except OSError:
            continue
    return count


def spawn_peer(run):
    """같은 홈·같은 브로커를 쓰는 두 번째 ACP 연결. 받은 프레임은 같은 단계 목록에 쌓는다."""
    import copy
    peer = copy.copy(run)
    env = dict(os.environ, HOME=run.home, GJC_CODING_AGENT_DIR=f"{run.home}/agent", GJC_NOTIFY="off")
    peer.proc = subprocess.Popen([run.exe, "--mode=acp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{run.home}/err-peer.log", "w"), env=env, cwd=run.work)
    peer.inbox = queue.Queue()
    threading.Thread(target=peer._read, daemon=True).start()
    peer.next_id = 0
    run.peers = [*getattr(run, "peers", []), peer.proc]
    return peer


def script_broker(run):
    """색인·브로커 경로: 목록, 두 번째 연결의 live attach(호스트가 다시 뜨지 않는다), 닫은 뒤 호스트 수, 닫은 세션의 이어받기."""
    caps = {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False, "_meta": {"gjc": {"permissionHandling": "auto"}}}
    run.step("initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "probe", "version": "1"}})
    run.step("new", "session/new", {"cwd": run.work, "mcpServers": []}, settle=1.5)
    sid = run.sid
    prompt = lambda text: [{"type": "text", "text": text}]
    run.step("prompt", "session/prompt", {"sessionId": sid, "prompt": prompt("바로끝")})
    run.step("list_cwd", "session/list", {"cwd": run.work})
    run.step("list_all", "session/list", {})
    run.step("list_relative_cwd", "session/list", {"cwd": "relative"})
    run.step("list_bad_cursor", "session/list", {"cwd": run.work, "cursor": "-1"})
    run.steps.append(("hosts_after_new", [f"live_hosts={live_hosts(run)}"]))
    peer = spawn_peer(run)
    peer.sid = sid
    peer.step("peer_initialize", "initialize", {"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "probe", "version": "1"}})
    peer.step("peer_list", "session/list", {"cwd": run.work})
    peer.step("peer_load_live", "session/load", {"sessionId": sid, "cwd": run.work, "mcpServers": []}, settle=2.0)
    peer.step("peer_load_wrong_cwd", "session/load", {"sessionId": "00000000-0000-4000-8000-000000000000", "cwd": run.work, "mcpServers": []})
    run.steps.append(("hosts_after_peer_load", [f"live_hosts={live_hosts(run)}"]))
    peer.step("peer_prompt", "session/prompt", {"sessionId": sid, "prompt": prompt("바로끝")})
    run.step("close", "session/close", {"sessionId": sid})
    run.steps.append(("hosts_after_close", [f"live_hosts={live_hosts(run, 2.0)}"]))
    run.step("list_after_close", "session/list", {"cwd": run.work})
    run.step("load_closed", "session/load", {"sessionId": sid, "cwd": run.work, "mcpServers": []}, settle=2.0)
    run.steps.append(("hosts_after_reload", [f"live_hosts={live_hosts(run)}"]))
    run.step("close_final", "session/close", {"sessionId": sid})


SCRIPTS = [("", script, 0), ("-bridge", script_bridge, 10), ("-ro", script_readonly, 20), ("-broker", script_broker, 30)]


def execute(label, exe, port, script_fn=script, suffix=""):
    run = Run(label + suffix, exe, port)
    try:
        script_fn(run)
    finally:
        run.close()
    label = label + suffix
    with open(f"{OUT}/{label}.txt", "w") as f:
        for name, frames in run.steps:
            f.write(f"=== {name}\n")
            for frame in frames:
                f.write(frame + "\n")
    return run.steps


def load(label):
    steps, current = [], None
    for line in open(f"{OUT}/{label}.txt"):
        line = line.rstrip("\n")
        if line.startswith("=== "):
            current = (line[4:], [])
            steps.append(current)
        elif current is not None:
            current[1].append(line)
    return steps


def compare(a, b):
    """단계별 (집합 같음, 순서 같음, 차이 줄)."""
    rows = []
    for (name, fa), (_, fb) in zip(a, b):
        same_set = sorted(fa) == sorted(fb)
        same_order = fa == fb
        diff = []
        if not same_set:
            diff += ["  - " + x[:400] for x in fa if x not in fb] + ["  + " + x[:400] for x in fb if x not in fa]
        rows.append((name, same_set, same_order, diff, len(fa), len(fb)))
    return rows


def report(lines, title, orig, orig2, gjcn):
    base, mine = compare(orig, orig2), compare(orig, gjcn)
    flaky = {r[0] for r in base if not r[1]}
    lines.append(f"{title}단계 {len(orig)}개. 원본끼리: 집합 같음 {sum(r[1] for r in base)}/{len(base)}, 순서 같음 {sum(r[2] for r in base)}/{len(base)}")
    lines.append(f"{title}원본 대 재구현: 집합 같음 {sum(r[1] for r in mine)}/{len(mine)}, 순서 같음 {sum(r[2] for r in mine)}/{len(mine)}")
    lines.append(f"{title}원본끼리 갈린 단계(비교에서 참고만): {sorted(flaky)}")
    lines.append("")
    for name, same_set, same_order, diff, na, nb in mine:
        mark = "같음" if same_set and same_order else ("집합만 같음(순서 다름)" if same_set else "다름")
        lines.append(f"[{mark}] {name} (원본 {na}줄 / 재구현 {nb}줄){' [원본끼리도 갈림]' if name in flaky else ''}")
        lines.extend(diff)
    lines.append("")


def main():
    os.makedirs(OUT, exist_ok=True)
    only = [a for a in sys.argv[1:] if not a.startswith("--")]
    scripts = [t for t in SCRIPTS if not only or t[0].lstrip("-") in only or (not t[0] and "main" in only)]
    if "--skip-run" not in sys.argv:
        for suffix, fn, shift in scripts:
            execute("orig", ORIG, PORT0 + shift, fn, suffix)
            execute("orig2", ORIG, PORT0 + shift + 2, fn, suffix)
            execute("gjcn", GJCN, PORT0 + shift + 4, fn, suffix)
    lines = []
    for suffix, fn, shift in scripts:
        report(lines, f"[{suffix.lstrip('-') or 'main'}] ", load("orig" + suffix), load("orig2" + suffix), load("gjcn" + suffix))
    open(f"{OUT}/compare.txt", "w").write("\n".join(lines) + "\n")
    print("\n".join(l for l in lines if l.startswith("[") and "원본" in l and "갈린" not in l and "줄" not in l))


if __name__ == "__main__":
    main()
