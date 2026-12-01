#!/usr/bin/env python3
"""`--master` 시작 대조: 격리 HOME에서 원본(.orig/gjc-0.20.0)·재구현(gjcn)을 pty TUI로 띄워
색인 등록의 `masterRole`·`master_capability_verify`·첫 요청의 피어 스냅숏·마스터 bash env·
프로세스 내 `gjc sdk spawn`을 견준다.

사용법: python3 parity/master_probe.py orig|gjcn|compare
격리: HOME·GJC_CODING_AGENT_DIR·repo를 /tmp/m287/probe/<tag> 아래로 둔다. 모의 모델은 이 파일 안의
openai-completions 서버(127.0.0.1:19201·19202)가 맡고 요청 본문을 requests.jsonl로 남긴다.
산출물: /tmp/m287/probe/out-<tag>.txt(정규화 요약) — compare는 둘을 견준다.
"""
import asyncio, base64, difflib, fcntl, json, os, pty, re, select, shutil, signal, socket, struct, subprocess, sys, termios, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = f"{ROOT}/gjcn/target/debug/gjcn"
BASE = "/tmp/m287/probe"
PORTS = {"orig": 19201, "gjcn": 19202}


# ───────── 모의 openai-completions 서버 ─────────

USAGE = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}


def chunk(delta, finish=None, usage=None):
    body = {"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    if usage:
        body["usage"] = usage
    return "data: " + json.dumps(body, ensure_ascii=False) + "\n\n"


def text_of(m):
    c = m.get("content")
    return c if isinstance(c, str) else " ".join(p.get("text", "") for p in (c or []) if isinstance(p, dict))


def make_mock(port, log_path):
    async def handle(r, w):
        try:
            while True:
                line = await r.readline()
                if not line:
                    return
                if not line.startswith(b"POST"):
                    continue
                length = None
                chunked = False
                while True:
                    h = await r.readline()
                    if h in (b"\r\n", b""):
                        break
                    name, _, val = h.partition(b":")
                    if name.strip().lower() == b"content-length":
                        length = int(val.strip())
                    if name.strip().lower() == b"transfer-encoding" and b"chunked" in val:
                        chunked = True
                if chunked:
                    body = b""
                    while True:
                        size = await r.readline()
                        if not size.strip():
                            break
                        n = int(size.strip(), 16)
                        if n == 0:
                            await r.readline()
                            break
                        body += await r.readexactly(n)
                        await r.readline()
                else:
                    body = await r.readexactly(length or 0)
                req = json.loads(body)
                msgs = req.get("messages", [])
                tools = [t.get("function", {}).get("name") for t in req.get("tools", [])]
                system = " ".join(text_of(m) for m in msgs if m.get("role") in ("system", "developer"))
                with open(log_path, "a") as f:
                    f.write(json.dumps({
                        "system": system,
                        "messages": [{"role": m.get("role"), "text": text_of(m)[:2000]} for m in msgs],
                        "tools": tools,
                    }, ensure_ascii=False) + "\n")
                # 마지막 user 메시지가 과업 문장이고, 그 뒤에 온 tool 결과 개수로 이번 턴의 단계를 가른다.
                last_user_idx = max((i for i, m in enumerate(msgs) if m.get("role") == "user"), default=-1)
                said = text_of(msgs[last_user_idx]) if last_user_idx >= 0 else ""
                n_tool = sum(1 for m in msgs[last_user_idx + 1:] if m.get("role") == "tool") if last_user_idx >= 0 else 0
                if "set_title" in tools:
                    args = json.dumps({"title": "Mock Session Title"})
                    parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": "call_t", "type": "function", "function": {"name": "set_title", "arguments": ""}}]}), chunk({"tool_calls": [{"index": 0, "function": {"arguments": args}}]}), chunk({}, "tool_calls", USAGE)]
                elif "도구:" in said and n_tool == 0:
                    cmd = said.split("도구:", 1)[1].strip().splitlines()[0]
                    args = json.dumps({"command": cmd, "timeout": 120}, ensure_ascii=False)
                    parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": ""}}]}), chunk({"tool_calls": [{"index": 0, "function": {"arguments": args}}]}), chunk({}, "tool_calls", USAGE)]
                elif "도구:" in said:
                    parts = [chunk({"role": "assistant", "content": ""}), chunk({"content": "도구 실행을 마쳤습니다."}), chunk({}, "stop", USAGE)]
                else:
                    parts = [chunk({"role": "assistant", "content": ""}), chunk({"content": "모의 모델의 답입니다."}), chunk({}, "stop", USAGE)]
                w.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                for p in parts + ["data: [DONE]\n\n"]:
                    b = p.encode()
                    w.write(b"%x\r\n" % len(b) + b + b"\r\n")
                    await w.drain()
                w.write(b"0\r\n\r\n")
                await w.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            try:
                w.close()
            except Exception:
                pass

    def run():
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        loop.run_until_complete(asyncio.start_server(handle, "127.0.0.1", port))
        loop.run_forever()

    t = threading.Thread(target=run, daemon=True)
    t.start()
    return t


# ───────── WS 헬퍼(broker_probe 방식) ─────────

def ws_connect(port, token):
    s = socket.create_connection(("127.0.0.1", port), timeout=15)
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((f"GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
    head = b""
    while b"\r\n\r\n" not in head:
        chunk_b = s.recv(1)
        if not chunk_b:
            return None, head.decode(errors="replace")
        head += chunk_b
    return s, head.decode(errors="replace")


def _masked(data, mask):
    return bytes(b ^ mask[i & 3] for i, b in enumerate(data))


def ws_send(s, text):
    data = text.encode()
    mask = os.urandom(4)
    n = len(data)
    head = bytes([0x81]) + (bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + struct.pack(">H", n) if n < 65536 else bytes([0x80 | 127]) + struct.pack(">Q", n))
    s.sendall(head + mask + _masked(data, mask))


def recv_exact(s, n):
    buf = b""
    while len(buf) < n:
        chunk_b = s.recv(n - len(buf))
        if not chunk_b:
            raise EOFError
        buf += chunk_b
    return buf


def ws_recv(s, timeout=60):
    s.settimeout(timeout)
    while True:
        try:
            b0, b1 = recv_exact(s, 2)
        except (EOFError, ConnectionError, socket.timeout):
            return "closed", None
        op, n = b0 & 15, b1 & 127
        if n == 126:
            n = struct.unpack(">H", recv_exact(s, 2))[0]
        elif n == 127:
            n = struct.unpack(">Q", recv_exact(s, 8))[0]
        payload = recv_exact(s, n)
        if op == 8:
            return "closed", None
        if op == 1:
            return "text", payload.decode()


# ───────── 실행 ─────────

def setup(tag):
    home = f"{BASE}/{tag}/h"
    shutil.rmtree(f"{BASE}/{tag}", ignore_errors=True)
    agent = f"{home}/agent"
    repo = f"{home}/repo"
    bindir = f"{home}/bin"
    os.makedirs(agent)
    os.makedirs(repo)
    os.makedirs(bindir)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    port = PORTS[tag]
    open(f"{agent}/models.yml", "w").write(f"""providers:
  mock:
    baseUrl: http://127.0.0.1:{port}/v1
    apiKey: sk-mock
    api: openai-completions
    auth: apiKey
    models:
    - id: m
      name: mock
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
""")
    open(f"{agent}/config.yml", "w").write("configSchemaVersion: 2\nlastChangelogVersion: 0.20.0\nmodelRoles:\n  default: mock/m\nui:\n  language: en\n")
    os.makedirs(f"{agent}/onboarding", exist_ok=True)
    open(f"{agent}/onboarding/frictionless.json", "w").write('{"version":1,"decision":"skipped"}')
    open(f"{agent}/.env", "w").write("LLAMA_CPP_BASE_URL=http://127.0.0.1:1\nOMLX_BASE_URL=http://127.0.0.1:1/v1\nOLLAMA_BASE_URL=http://127.0.0.1:1\nLM_STUDIO_BASE_URL=http://127.0.0.1:1/v1\n")
    g = {"GIT_AUTHOR_NAME": "n", "GIT_AUTHOR_EMAIL": "n@e", "GIT_COMMITTER_NAME": "n", "GIT_COMMITTER_EMAIL": "n@e", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null", "PATH": os.environ["PATH"]}
    subprocess.run(["git", "init", "-q", "-b", "main", "."], cwd=repo, env=g)
    open(f"{repo}/a.txt", "w").write("hi\n")
    subprocess.run(["git", "add", "-A"], cwd=repo, env=g)
    subprocess.run(["git", "commit", "-qm", "c"], cwd=repo, env=g)
    binary = ORIG if tag == "orig" else GJCN
    os.symlink(binary, f"{bindir}/gjc")
    return home, agent, repo, bindir


def spawn_tui(binary, env, cwd):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    p = subprocess.Popen([binary, "--master", "--model", "mock/m"], env=env, cwd=cwd,
                         stdin=slave, stdout=slave, stderr=subprocess.STDOUT, close_fds=True, start_new_session=True)
    os.close(slave)
    return p, master


def endpoint_file(repo):
    d = f"{repo}/.gjc/state/sdk"
    names = [n for n in os.listdir(d) if n.endswith(".json") and not n.startswith(".")] if os.path.isdir(d) else []
    return f"{d}/{names[0]}" if names else None


def index_rows(agent):
    path = f"{agent}/sdk/sessions/index.jsonl"
    if not os.path.exists(path):
        return []
    return [json.loads(l) for l in open(path) if l.strip()]


def wait_for(fn, timeout=30, step=0.15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        v = fn()
        if v:
            return v
        time.sleep(step)
    return fn()


def session_files(agent):
    out = []
    for root, _, files in os.walk(f"{agent}/sessions"):
        for f in files:
            if f.endswith(".jsonl"):
                out.append(os.path.join(root, f))
    return out


def send_prompt(ep, text, client_ref, timeout=90):
    port = int(ep["url"].rsplit(":", 1)[1].strip("/"))
    s, head = ws_connect(port, ep["token"])
    assert s, head
    ws_recv(s)
    ws_send(s, json.dumps({"type": "hello", "protocolVersion": 3, "capabilities": []}))
    ws_send(s, json.dumps({"type": "control_request", "id": client_ref, "operation": "turn.prompt", "input": {"text": text, "clientRef": client_ref}}))
    events = []
    deadline = time.time() + timeout
    while time.time() < deadline:
        kind, frame = ws_recv(s, timeout=max(1, deadline - time.time()))
        if kind != "text":
            break
        events.append(frame)
        try:
            f = json.loads(frame)
        except ValueError:
            continue
        if f.get("kind") == "agent_end" or f.get("name") == "agent_end" or (f.get("type") == "agent_end"):
            break
    s.close()
    return events


def verify_frame(ep, frame, timeout=10):
    port = int(ep["url"].rsplit(":", 1)[1].strip("/"))
    s, head = ws_connect(port, ep["token"])
    if not s:
        return {"connect_error": head}
    ws_recv(s)
    ws_send(s, json.dumps({"type": "hello", "protocolVersion": 3, "capabilities": []}))
    ws_send(s, json.dumps(frame))
    out = None
    deadline = time.time() + timeout
    while time.time() < deadline:
        kind, text = ws_recv(s, timeout=max(1, deadline - time.time()))
        if kind != "text":
            out = {"closed": True}
            break
        f = json.loads(text)
        if f.get("type") == "master_capability_verify_result":
            out = f
            break
    s.close()
    return out


def norm_row(row):
    out = {}
    for k, v in sorted(row.items()):
        if k in ("masterRole", "spawnedBy") and isinstance(v, dict):
            out[k] = {kk: ("<epoch>" if kk == "attestationEpoch" else "<sid>" if kk in ("ownerSessionId", "masterSessionId") else "<pid>" if kk == "launchPid" else vv) for kk, vv in sorted(v.items())}
        elif k in ("sessionId", "id", "ownerSessionId"):
            out[k] = "<sid>"
        elif k in ("pid", "launchPid"):
            out[k] = "<pid>"
        elif k in ("processIncarnation", "hostIncarnation", "launchProcessIncarnation"):
            out[k] = "<inc>"
        elif k in ("endpointGeneration", "indexSeq", "registeredAt", "lastSeenAt", "heartbeatedAt", "ts", "endpointMtimeMs"):
            out[k] = "<n>"
        elif k in ("endpoint", "locator", "endpointToken", "checksum", "endpointFileId", "abortCapability", "lifecycleRequestId"):
            out[k] = "<uri>"
        elif k == "stateRoot":
            out[k] = "<root>"
        elif k == "activity" and isinstance(v, dict):
            out[k] = {"at": "<n>", "state": v.get("state")}
        else:
            out[k] = v
    return out


def row_lines(rows):
    """정규화한 행을 모양별로 접어 xN으로 센다(하트비트 수 차이는 잡음으로 흡수)."""
    counts = {}
    for r in rows:
        key = json.dumps(norm_row(r), ensure_ascii=False, sort_keys=True)
        counts[key] = counts.get(key, 0) + 1
    return [k + ("  x2+" if n > 1 else "") for k, n in sorted(counts.items())]


def run(tag):
    home, agent, repo, bindir = setup(tag)
    binary = ORIG if tag == "orig" else GJCN
    log_path = f"{home}/requests.jsonl"
    make_mock(PORTS[tag], log_path)
    time.sleep(0.4)
    env = {"PATH": f"{bindir}:{os.environ['PATH']}", "HOME": home, "GJC_CODING_AGENT_DIR": agent,
           "GJC_NOTIFY": "off", "TERM": "xterm-256color", "LANG": "C.UTF-8", "CI": "1",
           # 원본 spawn은 tmux 기판으로 자식을 띄운다: 사용자 tmux 서버를 건드리지 않게 소켓을 격리한다.
           "TMUX_TMPDIR": f"{home}/tmux"}
    os.makedirs(f"{home}/child", exist_ok=True)
    os.makedirs(f"{home}/tmux", mode=0o700, exist_ok=True)
    proc, master_fd = spawn_tui(binary, env, repo)
    out = []
    try:
        epf = wait_for(lambda: endpoint_file(repo), 40)
        out.append(f"endpoint_file={os.path.basename(epf) if epf else 'MISSING'}")
        rows = wait_for(lambda: index_rows(agent), 10)
        out.append("== index rows at boot ==")
        out += row_lines(rows)
        if not epf:
            out.append("NO ENDPOINT — aborting run")
            return out
        ep = json.load(open(epf))
        sid = os.path.basename(epf)[:-len(".json")]

        # 1) 마스터 env를 자식 bash env에서 거둔다.
        # 0) 첫 프롬프트는 평문: 첫 요청이 피어 스냅숏(마지막 메시지)과 함께 나가고 `custom_message`로 적히게 한다.
        ev0 = send_prompt(ep, "안녕", "p0")
        out.append(f"prompt0_events={len(ev0)}")
        ev = send_prompt(ep, f"도구: env > {home}/env.txt", "p1")
        out.append(f"prompt1_events={len(ev)}")
        envtxt = open(f"{home}/env.txt").read() if os.path.exists(f"{home}/env.txt") else ""
        master_env = {k: v for k, v in (l.split("=", 1) for l in envtxt.splitlines() if l.startswith("GJC_MASTER_"))}
        out.append("master_env_names=" + ",".join(sorted(master_env)))
        owner = master_env.get("GJC_MASTER_OWNER_SESSION_ID", "")
        cap = master_env.get("GJC_MASTER_CAPABILITY", "")
        out.append(f"owner_is_sid={owner == sid}")
        # epoch는 색인의 masterRole에서 읽는다.
        epochs = [r.get("masterRole", {}).get("attestationEpoch") for r in index_rows(agent) if r.get("masterRole")]
        epoch = epochs[0] if epochs else ""

        # 2) master_capability_verify: 틀린 권한 → 참 → 같은 nonce 재생 → 틀린 에폭.
        out.append("== verify ==")
        out.append("bad_cap=" + json.dumps(verify_frame(ep, {"type": "master_capability_verify", "id": "v1", "nonce": "np1", "capability": "bogus", "attestationEpoch": epoch}), ensure_ascii=False, sort_keys=True))
        out.append("good=" + json.dumps(verify_frame(ep, {"type": "master_capability_verify", "id": "v2", "nonce": "np2", "capability": cap, "attestationEpoch": epoch}), ensure_ascii=False, sort_keys=True))
        out.append("replay=" + json.dumps(verify_frame(ep, {"type": "master_capability_verify", "id": "v3", "nonce": "np2", "capability": cap, "attestationEpoch": epoch}), ensure_ascii=False, sort_keys=True))
        out.append("bad_epoch=" + json.dumps(verify_frame(ep, {"type": "master_capability_verify", "id": "v4", "nonce": "np4", "capability": cap, "attestationEpoch": "wrongepoch"}), ensure_ascii=False, sort_keys=True))
        out.append("bad_shape=" + json.dumps(verify_frame(ep, {"type": "master_capability_verify", "id": "v5", "nonce": "has space!", "capability": cap, "attestationEpoch": epoch}), ensure_ascii=False, sort_keys=True))

        # 3) strict `gjc sdk spawn`: 프로세스 내 실행(도구 결과에 표 텍스트).
        ev2 = send_prompt(ep, "도구: gjc sdk spawn --cwd " + home + "/child --prompt seedtask-287 --idempotency-key m287k", "p2", timeout=120)
        out.append(f"prompt2_events={len(ev2)}")
        time.sleep(3.0)
        # 4) strict가 아닌 spawn 감싸기: 권한이 안 심겨야 한다.
        ev3 = send_prompt(ep, "도구: echo x | gjc sdk spawn --cwd /tmp --prompt wrapped", "p3", timeout=90)
        out.append(f"prompt3_events={len(ev3)}")
        time.sleep(1.0)

        out.append("== index rows after spawn ==")
        out += row_lines(index_rows(agent))

        out.append("== session entries (master session) ==")
        sf = session_files(agent)
        sf.sort(key=lambda f: "master-peer-snapshot" not in open(f).read())
        for f in sf:
            entries = [json.loads(l) for l in open(f) if l.strip()]
            out.append(f"file={os.path.basename(f)} entries={len(entries)}")
            for e in entries:
                t = e.get("type")
                if t == "custom_message":
                    out.append(f"  custom_message customType={e.get('customType')} display={e.get('display')} attribution={e.get('attribution')} content_head={str(e.get('content'))[:80]!r}")
                else:
                    out.append(f"  {t}")
    finally:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            pass
        time.sleep(1.5)
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        # 이 홈의 자식 프로세스 정리
        for pid in os.listdir("/proc"):
            if pid.isdigit() and int(pid) != os.getpid():
                try:
                    if f"HOME={home}\0".encode() in open(f"/proc/{pid}/environ", "rb").read():
                        os.kill(int(pid), signal.SIGKILL)
                except OSError:
                    pass

    # 요청 분석
    out.append("== requests ==")
    reqs = [json.loads(l) for l in open(log_path) if l.strip()] if os.path.exists(log_path) else []
    for i, r in enumerate(reqs):
        sys_has_master = "# Master Mode" in r["system"]
        snapshot_at = None
        for j, m in enumerate(r["messages"]):
            if "<gjc-master-peer-snapshot>" in m["text"]:
                snapshot_at = j
        last = r["messages"][-1] if r["messages"] else {}
        tool_texts = [m["text"][:400] for m in r["messages"] if m["role"] == "tool"]
        tool_spawn = [t for t in tool_texts if "Result:" in t or "spawn" in t.lower() or "Child session" in t]
        out.append(f"req: sys_master={sys_has_master} msgs={len(r['messages'])} snapshot_at={snapshot_at} last_role={last.get('role')} last_head={last.get('text', '')[:60]!r}")
        for t in tool_spawn:
            out.append(f"  tool_result: {t!r}")
    # 차순 불안정한 요청 줄은 정렬해 다중집합으로 견준다.
    req_start = out.index("== requests ==") + 1
    out[req_start:] = sorted(out[req_start:])
    open(f"{BASE}/out-{tag}.txt", "w").write("\n".join(out) + "\n")
    return out


def _norm_text(text):
    """산출 줄 안의 경로·식별자·불안정 값을 자리표시자로 접는다."""
    text = re.sub(r"/tmp/m287/probe/(orig|gjcn)", "<home>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", text)
    text = re.sub(r"(Claim: )\S+", r"\1<claim>", text)
    text = re.sub(r'"attestationEpoch": "[^"]+"', '"attestationEpoch": "<epoch>"', text)
    text = re.sub(r"linux:\d+", "<inc>", text)
    text = re.sub(r"\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d+Z", "<ts>", text)
    return text


def compare():
    a = [_norm_text(l) for l in open(f"{BASE}/out-orig.txt").read().splitlines()]
    b = [_norm_text(l) for l in open(f"{BASE}/out-gjcn.txt").read().splitlines()]
    diff = list(difflib.unified_diff(a, b, "orig", "gjcn", lineterm=""))
    if diff:
        print("\n".join(diff))
        print(f"DIFF {len(diff)} lines")
        return 1
    print("IDENTICAL")
    return 0


def main():
    os.makedirs(BASE, exist_ok=True)
    which = sys.argv[1] if len(sys.argv) > 1 else "compare"
    if which in ("orig", "gjcn"):
        for l in run(which):
            print(l)
        return 0
    for l in run("orig"):
        print(l)
    print("----- gjcn -----")
    for l in run("gjcn"):
        print(l)
    print("----- diff -----")
    return compare()


if __name__ == "__main__":
    sys.exit(main())
