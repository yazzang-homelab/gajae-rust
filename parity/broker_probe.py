#!/usr/bin/env python3
"""SDK 브로커 프로세스 정합 시험: 원본(.orig/gjc-0.20.0)과 Rust(gjcn)의 `sdk broker run`을 각각 격리 디렉터리에서 띄워
같은 요청을 보내고 정규화한 결과를 견준다. 세대·pid·시각·포트·토큰은 자리표시자로 바꾼다.
운영 `/root/.gjc`에는 쓰지 않는다(HOME·GJC_CODING_AGENT_DIR을 /tmp 아래로 격리). 사용: broker_probe.py [rust 바이너리]
"""
import base64, json, os, re, shutil, signal, socket, struct, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
RUST = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "gjcn", "target", "debug", "gjcn")
OPERATIONAL = "/root/.gjc/agent/sdk/broker.json"
MAX = 4 * 1024 * 1024


def ws_connect(port, token):
    s = socket.create_connection(("127.0.0.1", port), timeout=15)
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((f"GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
    head = b""
    while b"\r\n\r\n" not in head:
        chunk = s.recv(1)
        if not chunk:
            return None, head.decode(errors="replace")
        head += chunk
    return s, head.decode(errors="replace")


def recv_exact(s, n):
    buf = b""
    while len(buf) < n:
        chunk = s.recv(n - len(buf))
        if not chunk:
            raise EOFError
        buf += chunk
    return buf


def ws_send(s, text):
    data = text.encode()
    mask = os.urandom(4)
    n = len(data)
    head = bytes([0x81]) + (bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + struct.pack(">H", n) if n < 65536 else bytes([0x80 | 127]) + struct.pack(">Q", n))
    s.sendall(head + mask + bytes(b ^ mask[i & 3] for i, b in enumerate(data)) if n < 65536 else head + mask + masked(data, mask))


def masked(data, mask):
    big = int.from_bytes(data, "big") ^ int.from_bytes((mask * (len(data) // 4 + 1))[: len(data)], "big")
    return big.to_bytes(len(data), "big")


def ws_recv(s):
    """다음 텍스트 프레임. 연결이 끊기면 ("closed", 코드)."""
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
            return "closed", struct.unpack(">H", payload[:2])[0] if len(payload) >= 2 else None
        if op == 1:
            return "text", payload.decode()


def raw_http(port, request):
    s = socket.create_connection(("127.0.0.1", port), timeout=10)
    s.sendall(request.encode())
    out = b""
    try:
        while True:
            chunk = s.recv(4096)
            if not chunk:
                break
            out += chunk
    except socket.timeout:
        pass
    s.close()
    text = out.decode(errors="replace")
    status, _, rest = text.partition("\r\n")
    headers, _, body = rest.partition("\r\n\r\n")
    names = sorted({h.split(":", 1)[0].lower() for h in headers.split("\r\n") if ":" in h} - {"date", "content-length", "connection"})
    return {"status": status, "headers": names, "body": body}


def norm(value, ctx):
    """자리표시자 정규화(문자열은 부분 치환, 숫자는 값이 같을 때 문자열 자리표시자로)."""
    if isinstance(value, dict):
        return {k: norm(v, ctx) for k, v in value.items()}
    if isinstance(value, list):
        return [norm(v, ctx) for v in value]
    if isinstance(value, bool) or value is None:
        return value
    if isinstance(value, int):
        if str(value) in ctx:
            return ctx[str(value)]
        return "<ms>" if 10**12 <= value < 2 * 10**12 else value
    if isinstance(value, str):
        for key, placeholder in ctx.items():
            if key and key in value:
                value = value.replace(key, placeholder)
    return value


def run_target(tag, cmd):
    home = f"/tmp/bpr-{tag}-h"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    natives = "/root/.gjc/natives"
    if os.path.isdir(natives):
        os.symlink(natives, f"{home}/.gjc/natives")
    agent = f"{home}/agent"
    os.makedirs(agent)
    env = {**os.environ, "HOME": home, "GJC_CODING_AGENT_DIR": agent}
    log = open(f"{home}/broker.log", "wb")
    proc = subprocess.Popen(cmd + ["sdk", "broker", "run", "--agent-dir", agent], cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    result = {"tag": tag}
    path = f"{agent}/sdk/broker.json"
    deadline = time.time() + 40
    disc = None
    while time.time() < deadline and proc.poll() is None:
        try:
            disc = json.load(open(path))
            if disc.get("pid"):
                break
        except (OSError, ValueError):
            pass
        time.sleep(0.1)
    if disc is None:
        proc.kill()
        raise SystemExit(f"{tag}: broker.json이 나타나지 않았다: {open(f'{home}/broker.log', errors='replace').read()[-400:]}")
    raw = open(path).read()
    result["discoveryKeys"] = list(disc.keys())
    result["discoveryShape"] = {k: type(v).__name__ for k, v in disc.items()}
    result["discoveryFormat"] = {
        "token": bool(re.fullmatch(r"[0-9a-f]{64}", disc["token"])),
        "url": re.sub(r"\d+", "<port>", disc["url"]),
        "host": disc["host"],
        "heartbeatDigits": len(re.search(r'"heartbeatAt":\s*(\d+)', raw).group(1)),
        "startedAtDigits": len(re.search(r'"startedAt":\s*(\d+)', raw).group(1)),
        "trailingNewline": raw.endswith("\n"),
        "compact": "\n" not in raw.strip(),
        "rootDigestHex": bool(re.fullmatch(r"[0-9a-f]{64}", str(disc.get("rootDigest", "")))),
        "protocolVersion": disc["protocolVersion"],
        "version": disc["version"],
        "pidIsChild": disc["pid"] == proc.pid,
    }
    result["lockFiles"] = sorted(os.listdir(f"{agent}/sdk/broker.lock")) if os.path.isdir(f"{agent}/sdk/broker.lock") else None
    owner = json.load(open(f"{agent}/sdk/broker.lock/owner.json"))
    result["ownerKeys"] = list(owner.keys())
    ctx = {disc["token"]: "<token>", disc["packageGeneration"]: "<generation>", disc["ownerId"]: "<owner>", disc["incarnation"]: "<incarnation>",
           disc["rootDigest"]: "<digest>", str(disc["port"]): "<port>", str(disc["pid"]): "<pid>", agent: "<agent>", disc["diagnosticGeneration"]: "<diaggen>"}
    port, token = disc["port"], disc["token"]
    steps = {}
    steps["http_plain_426"] = raw_http(port, "GET / HTTP/1.1\r\nHost: x\r\n\r\n")
    wsh = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    steps["http_bad_token_401"] = raw_http(port, f"GET /?token=nope HTTP/1.1\r\nHost: x\r\n{wsh}\r\n")
    steps["http_no_token_401"] = raw_http(port, f"GET / HTTP/1.1\r\nHost: x\r\n{wsh}\r\n")
    s, head = ws_connect(port, token)
    steps["ws_handshake_status"] = head.split("\r\n")[0]
    kind, hello = ws_recv(s)
    steps["hello"] = json.loads(hello)

    def call(frame):
        ws_send(s, frame if isinstance(frame, str) else json.dumps(frame))
        kind, text = ws_recv(s)
        return json.loads(text) if kind == "text" else {"closed": text}

    req = lambda i, op, inp=None, **k: {"type": "broker_request", "id": i, "operation": op, "input": {} if inp is None else inp, **k}
    status = call(req("a", "broker.status"))
    steps["broker.status.keys"] = list(status["result"].keys())
    steps["broker.status"] = norm(status, ctx)
    steps["unknown_operation"] = call(req("b", "nope.nothing"))
    steps["not_json"] = call("not json")
    steps["bad_frame_type"] = call('{"type":"x"}')
    steps["no_id"] = call('{"type":"broker_request"}')
    steps["input_not_object"] = call('{"type":"broker_request","id":"c","operation":"broker.status","input":[]}')
    steps["bad_idempotency_key"] = call(req("d", "broker.status", None, idempotencyKey=5))
    pad = MAX - len(json.dumps(req("e", "broker.status", None, pad="")))
    exact = json.dumps(req("e", "broker.status", None, pad="x" * pad))
    assert len(exact) == MAX
    steps["frame_exactly_4MiB"] = {k: v for k, v in call(exact).items() if k in ("type", "id", "ok")}
    steps["frame_4MiB_plus_1"] = call(json.dumps(req("f", "broker.status", None, pad="x" * (pad + 1))))
    steps["after_oversize_same_connection"] = {k: v for k, v in call(req("g", "broker.status")).items() if k in ("type", "id", "ok")}
    diag = call(req("h", "broker.diagnostics"))
    steps["broker.diagnostics.top_keys"] = sorted(diag["result"].keys()) if diag.get("ok") else diag
    steps["broker.diagnostics.protocol"] = diag["result"].get("diagnosticProtocol") if diag.get("ok") else None
    steps["broker.diagnostics.no_token"] = disc["token"] not in json.dumps(diag)
    steps["parallel_requests"] = []
    for i in range(5):
        ws_send(s, json.dumps(req(f"p{i}", "broker.status")))
    got = []
    for _ in range(5):
        kind, text = ws_recv(s)
        got.append(json.loads(text)["id"])
    steps["parallel_requests"] = sorted(got)
    # 8 MiB 초과: Bun/tungstenite 모두 연결을 닫는다.
    try:
        ws_send(s, "x" * (2 * MAX + 1))
    except OSError:
        pass
    steps["frame_over_8MiB"] = "closed" if ws_recv(s)[0] == "closed" else "kept"
    s.close()
    s, _ = ws_connect(port, token)
    ws_recv(s)
    ws_send(s, json.dumps(req("z", "broker.shutdown")))
    steps["shutdown"] = json.loads(ws_recv(s)[1])
    result["steps"] = steps
    try:
        code = proc.wait(timeout=20)
    except subprocess.TimeoutExpired:
        proc.kill()
        code = "timeout"
    result["exitCode"] = code
    result["afterShutdown"] = sorted(n for n in os.listdir(f"{agent}/sdk") if n in ("broker.json", "broker.lock") or n.startswith(".broker.lock") or n.startswith("broker."))
    exit_file = f"{agent}/sdk/broker.exit.json"
    if os.path.exists(exit_file):
        ex = json.load(open(exit_file))
        result["exitRecord"] = {"keys": list(ex.keys()), "mode": ex["mode"], "reason": ex["reason"], "fenceReason": ex.get("fenceReason"), "signal": ex.get("signal")}
    else:
        result["exitRecord"] = None
    result["stderr"] = open(f"{home}/broker.log", errors="replace").read().strip()[-300:]
    result["strayProcess"] = subprocess.run(["pgrep", "-f", f"--agent-dir {agent}"], capture_output=True).stdout.decode().split()
    return result


def lines(obj, prefix=""):
    if isinstance(obj, dict):
        for k, v in obj.items():
            yield from lines(v, f"{prefix}{k}.")
    else:
        yield f"{prefix[:-1]} = {json.dumps(obj, ensure_ascii=False)}"


def main():
    def operational():
        try:
            d = json.load(open(OPERATIONAL))
            return d.get("pid"), d.get("startedAt")  # 하트비트는 운영 브로커가 계속 갱신하므로 pid·startedAt만 본다
        except (OSError, ValueError):
            return None
    before = operational()
    orig = run_target("orig", [ORIG])
    rust = run_target("rust", [RUST])
    # 세대 문자열은 의도적으로 다르다(G1). 그 밖의 모든 필드가 같아야 한다.
    a = sorted(lines({k: v for k, v in orig.items() if k not in ("tag", "stderr")}))
    b = sorted(lines({k: v for k, v in rust.items() if k not in ("tag", "stderr")}))
    only_a = [x for x in a if x not in b]
    only_b = [x for x in b if x not in a]
    print(f"항목 수: orig={len(a)} rust={len(b)} 같음={len(set(a) & set(b))}")
    for x in only_a:
        print("  ORIG만:", x[:300])
    for x in only_b:
        print("  RUST만:", x[:300])
    print("stderr orig:", repr(orig["stderr"]), "| rust:", repr(rust["stderr"]))
    print("운영 broker.json pid·startedAt 전후:", before, operational())
    # 기대한 차이: runtime(바이너리 경로), capabilities.ephemeralSessions(Rust는 아직 false), broker.identity(스폰 앵커 키; 원장·스폰 권한과 함께 이식 예정).
    expected = ("steps.broker.status.result.runtime", "steps.broker.status.result.capabilities.ephemeralSessions", "afterShutdown")
    unexpected = [x for x in only_a + only_b if not x.startswith(expected)]
    print("기대하지 않은 차이:", len(unexpected))
    sys.exit(0 if not unexpected else 1)


if __name__ == "__main__":
    main()
