#!/usr/bin/env python3
"""Amazon Bedrock Converse Stream 동등성 대조: 원본과 재구현을 같은 모의 서버에 붙여 요청과 결과를 견준다.

원본·재구현 둘 다 주소를 `bedrock-runtime.{리전}.amazonaws.com`(HTTPS)로 만들고 `baseUrl`을 쓰지 않는다(`amazon-bedrock.ts:6-7`, Bun의 `HTTPS_PROXY`).
그래서 이 스크립트는 (1) 자체 서명 인증서를 내는 TLS 모의 서버, (2) 모든 CONNECT를 그 서버로 돌리는 프록시를 세우고
`HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`(원본·재구현 공통으로 인증서 검증 끔)으로 두 실행 파일을 붙인다.
모의 서버는 `application/vnd.amazon.eventstream` 바이너리 프레임(`zlib.crc32`)으로 답한다. 프레임은 일부러 프레임 중간에서 끊어 보낸다.

사용: wire_bedrock.py <시나리오> <out_뿌리> <원본 실행 파일> <재구현 실행 파일>
  시나리오: tools        19회 도구 호출(추론 블록 포함 WIRE_THINKING=1). 요청 대조 + 세션 assistant 메시지 대조.
            sigv4        tools와 같되 AWS_BEARER_TOKEN_BEDROCK 없이 SigV4(기본). 서명을 두 쪽 모두 비밀키로 다시 계산해 검증한다.
            bearer       AWS_BEARER_TOKEN_BEDROCK 베어러 인증.
            cache        캐시 지점(Claude 4 id, 짧은/긴 보존: GJC_CACHE_RETENTION=long).
            throttle     첫 두 요청에 429(Retry-After: 0) → 이어서 정상. 재시도 횟수와 최종 결과를 견준다.
            http400      HTTP 400 + JSON 본문(요청 덤프가 붙는 오류 문구).
            http403      HTTP 403 (SigV4 거절).
            overflow     스트림 안 validationException "Input is too long for requested model."
            exception    스트림 안 throttlingException(상태 속성 없음).
            midstream    글 일부를 보낸 뒤 modelStreamErrorException.
  out 뿌리 아래 <시나리오>/{orig,gjcn}에 requests.json·stdout.txt·stderr.txt·exit.txt·agent(세션)를 남기고, 끝에 견준 결과를 낸다.
포트: 18801(TLS 모의), 18802(프록시).
"""
import hashlib, hmac, json, os, re, socket, ssl, struct, subprocess, sys, threading, time, zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

scenario, outroot, orig_bin, gjcn_bin = sys.argv[1:5]
THINK = os.environ.get("WIRE_THINKING") == "1"
MOCK_PORT, PROXY_PORT = 18801, 18802
HOST = "bedrock-runtime.us-east-1.amazonaws.com"
ACCESS, SECRET, TOKEN = "AKIAMOCKMOCKMOCKMOCK", "mock/secret+key/for/wire/parity", "mock-session-token"
MODEL_ID = "anthropic.claude-sonnet-4-20250514-v1:0" if scenario != "cache" else "us.anthropic.claude-opus-4-5-20251101-v1:0"
CALLS = [("read", lambda t: {"path": t}), ("bash", lambda t: {"command": "printf 'a\\nb\\n'; echo err >&2; exit 3"}), ("read", lambda t: {"path": t + ":5-7"}), ("find", lambda t: {"paths": ["*.txt"]}), ("read", lambda t: {"path": "/nonexistent/x"}),
         ("search", lambda t: {"pattern": "line 29\\d", "paths": [t]}), ("edit", lambda t: {"input": "§data.txt\n≔5fr\nLINE FIVE"}), ("edit", lambda t: {"input": "§data.txt\n≔6zz\nx"}), ("read", lambda t: {"path": "data.txt:1-8"}),
         ("write", lambda t: {"path": "sub/new.txt", "content": "hello\n한글\n"}), ("bash", lambda t: {"command": "true"}), ("bash", lambda t: {"command": "echo hi; printf no-newline"}), ("read", lambda t: {"path": "."}), ("read", lambda t: {"path": "sub/new.txt:raw"}),
         ("nope", lambda t: {}), ("read", lambda t: {}), ("bash", lambda t: {"command": "sleep 5", "timeout": 1}), ("search", lambda t: {"pattern": "zzzz-none"}), ("find", lambda t: {"paths": ["**/*.rs"]})]
LISTING_AT = next(i for i, (name, mk) in enumerate(CALLS) if name == "read" and mk("") == {"path": "."})
if scenario not in ("tools", "sigv4", "bearer"):
    CALLS = CALLS[:2]  # 오류·캐시 시나리오는 호출 수를 줄인다.
if scenario in ("cache",):
    CALLS = CALLS[:3]


# ---------- eventstream 프레임 ----------
def header(name, value):
    nb, vb = name.encode(), value.encode()
    return bytes([len(nb)]) + nb + bytes([7]) + struct.pack(">H", len(vb)) + vb


def frame(headers, payload):
    hb = b"".join(header(k, v) for k, v in headers)
    total = 12 + len(hb) + len(payload) + 4
    prelude = struct.pack(">II", total, len(hb))
    head = prelude + struct.pack(">I", zlib.crc32(prelude) & 0xFFFFFFFF) + hb + payload
    return head + struct.pack(">I", zlib.crc32(head) & 0xFFFFFFFF)


def event(kind, body):
    return frame([(":event-type", kind), (":content-type", "application/json"), (":message-type", "event")], json.dumps(body, ensure_ascii=False).encode())


def exception(kind, body):
    return frame([(":exception-type", kind), (":content-type", "application/json"), (":message-type", "exception")], json.dumps(body, ensure_ascii=False).encode())


def halves(text):
    cut = max(1, len(text) // 2)
    return [text[:cut], text[cut:]]


def answer(body):
    n = sum(1 for m in body.get("messages", []) for b in m.get("content", []) if "toolResult" in b)
    ev = [event("messageStart", {"role": "assistant"})]
    idx = 0
    if scenario == "overflow":
        return b"".join(ev) + exception("validationException", {"message": "Input is too long for requested model."})
    if scenario == "exception":
        return exception("throttlingException", {"message": "Too many requests, please wait before trying again."})
    if scenario == "midstream":
        ev.append(event("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": "partial "}}))
        return b"".join(ev) + exception("modelStreamErrorException", {"message": "model stream broke", "originalStatusCode": 500})
    if THINK:
        ev += [event("contentBlockDelta", {"contentBlockIndex": idx, "delta": {"reasoningContent": {"text": f"생각 {n} 앞 "}}}),
               event("contentBlockDelta", {"contentBlockIndex": idx, "delta": {"reasoningContent": {"text": "뒤"}}}),
               event("contentBlockDelta", {"contentBlockIndex": idx, "delta": {"reasoningContent": {"signature": f"sig-{n}"}}}),
               event("contentBlockStop", {"contentBlockIndex": idx})]
        idx += 1
    if n < len(CALLS):
        name, mk = CALLS[n]
        ev.append(event("contentBlockStart", {"contentBlockIndex": idx, "start": {"toolUse": {"toolUseId": f"tooluse_{n:02d}.x|y", "name": name}}}))
        ev += [event("contentBlockDelta", {"contentBlockIndex": idx, "delta": {"toolUse": {"input": part}}}) for part in halves(json.dumps(mk(TARGET), ensure_ascii=False))]
        ev.append(event("contentBlockStop", {"contentBlockIndex": idx}))
        stop = "tool_use"
    else:
        ev += [event("contentBlockDelta", {"contentBlockIndex": idx, "delta": {"text": part}}) for part in ("all ", "done")]
        ev.append(event("contentBlockStop", {"contentBlockIndex": idx}))
        stop = "end_turn"
    ev.append(event("messageStop", {"stopReason": stop}))
    ev.append(event("metadata", {"usage": {"inputTokens": 100, "outputTokens": 20, "totalTokens": 120, "cacheReadInputTokens": 3, "cacheWriteInputTokens": 4}, "metrics": {"latencyMs": 5}}))
    return b"".join(ev)


reqs = []
state = {"posts": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, status, ctype, data, extra=()):
        self.send_response(status); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data)))
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers(); self.wfile.write(data)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"_raw": raw.decode("utf-8", "replace")}
        reqs.append({"method": "POST", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body, "raw_sha256": hashlib.sha256(raw).hexdigest(), "raw_len": len(raw)})
        state["posts"] += 1
        if not self.path.endswith("/converse-stream"):
            return self.reply(404, "application/json", b'{"message":"mock: no such route"}')
        if scenario == "http400":
            return self.reply(400, "application/json", json.dumps({"message": "The provided model identifier is invalid.", "__type": "ValidationException"}).encode(), [("x-amzn-errortype", "ValidationException")])
        if scenario == "http403":
            return self.reply(403, "application/json", json.dumps({"message": "The security token included in the request is invalid."}).encode(), [("x-amzn-errortype", "UnrecognizedClientException")])
        if scenario == "throttle" and state["posts"] <= 2:
            return self.reply(429, "application/json", b'{"message":"Too many requests"}', [("retry-after", "0")])
        data = answer(body)
        n = sum(1 for m in body.get("messages", []) for b in m.get("content", []) if "toolResult" in b)
        if n == LISTING_AT:
            time.sleep(1.2)
        self.send_response(200); self.send_header("content-type", "application/vnd.amazon.eventstream"); self.send_header("content-length", str(len(data))); self.end_headers()
        # 프레임 경계와 맞지 않게 7바이트·나머지로 쪼개 보낸다.
        for i in range(0, len(data), 97):
            self.wfile.write(data[i:i + 97]); self.wfile.flush()
            time.sleep(0.001)


def serve_proxy():
    srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); srv.bind(("127.0.0.1", PROXY_PORT)); srv.listen(64)

    def pipe(a, b):
        try:
            while (d := a.recv(65536)):
                b.sendall(d)
        except OSError:
            pass
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def handle(c):
        buf = b""
        while b"\r\n\r\n" not in buf:
            d = c.recv(4096)
            if not d:
                return
            buf += d
        line = buf.split(b"\r\n", 1)[0].decode()
        connects.append(line)
        up = socket.create_connection(("127.0.0.1", MOCK_PORT))
        c.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        threading.Thread(target=pipe, args=(c, up), daemon=True).start(); pipe(up, c)

    def loop():
        while True:
            c, _ = srv.accept()
            threading.Thread(target=handle, args=(c,), daemon=True).start()

    threading.Thread(target=loop, daemon=True).start()


connects = []
tmp = "/tmp/gjc-parity-wire-bedrock"
os.makedirs(tmp, exist_ok=True)
subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", tmp + "/k.pem", "-out", tmp + "/c.pem", "-days", "2", "-subj", f"/CN={HOST}", "-addext", f"subjectAltName=DNS:{HOST}"], check=True, capture_output=True)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(tmp + "/c.pem", tmp + "/k.pem")
class Srv(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        pass  # 클라이언트가 먼저 끊는 연결(재시도·풀 정리)은 소음이다.


srv = Srv(("127.0.0.1", MOCK_PORT), H); srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
threading.Thread(target=srv.serve_forever, daemon=True).start()
serve_proxy()


def run(who, binary):
    d = f"{tmp}/{scenario}"  # 두 쪽이 같은 작업 경로를 쓴다(도구 결과·인자에 경로가 들어간다)
    subprocess.run(["rm", "-rf", d]); agent, work = d + "/agent", d + "/work"; os.makedirs(agent); os.makedirs(work)
    global TARGET
    TARGET = work + "/data.txt"
    open(TARGET, "w").write("".join(f"line {i} 한글\n" for i in range(1, 301)))
    os.utime(TARGET, (time.time() - 7200, time.time() - 7200))
    open(agent + "/models.yml", "w").write(
        "providers:\n  amazon-bedrock:\n    baseUrl: https://unused.invalid\n    api: bedrock-converse-stream\n    auth: apiKey\n    models:\n"
        f"    - id: {MODEL_ID}\n      name: mock\n      reasoning: {'true' if THINK else 'false'}\n      input: [text]\n"
        "      cost: {input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "HTTPS_PROXY": f"http://127.0.0.1:{PROXY_PORT}", "NODE_TLS_REJECT_UNAUTHORIZED": "0", "AWS_REGION": "us-east-1"}
    if scenario == "bearer":
        env["AWS_BEARER_TOKEN_BEDROCK"] = "mock-bearer-token-value"
    else:
        env.update({"AWS_ACCESS_KEY_ID": ACCESS, "AWS_SECRET_ACCESS_KEY": SECRET, "AWS_SESSION_TOKEN": TOKEN})
    if scenario == "cache":
        env["GJC_CACHE_RETENTION"] = os.environ.get("WIRE_CACHE", "long")
    reqs.clear(); connects.clear(); state["posts"] = 0
    t0 = time.time()
    args = [binary, "-p", "--model", f"amazon-bedrock/{MODEL_ID}"]
    if THINK:
        args += ["--thinking", "high"]
    p = subprocess.run(args + ["do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    out = f"{outroot}/{scenario}/{who}"
    os.makedirs(out, exist_ok=True)
    json.dump({"requests": list(reqs), "connects": list(connects), "secs": time.time() - t0}, open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
    open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
    subprocess.run(["rm", "-rf", out + "/agent"]); subprocess.run(["cp", "-r", agent, out + "/agent"])
    print(who, "exit", p.returncode, "POST", len(reqs), "CONNECT", len(connects), "stdout", len(p.stdout))
    return list(reqs), p


# ---------- 대조 ----------
def sign_check(r):
    """요청 머리의 SigV4 서명을 모의 비밀키로 다시 계산해 맞는지 본다. 베어러면 None."""
    h = r["headers"]
    auth = h.get("authorization", "")
    m = re.match(r"AWS4-HMAC-SHA256 Credential=([^/]+)/(\d{8})/([^/]+)/([^/]+)/aws4_request, SignedHeaders=([^,]+), Signature=([0-9a-f]{64})$", auth)
    if not m:
        return None
    access, day, region, service, signed, sig = m.groups()
    raw_path = r["path"]
    path = "/".join(re.sub(r"%([0-9A-Fa-f]{2})", lambda x: x.group(0), seg) for seg in raw_path.split("/"))
    canon_path = "/".join(re.sub(r"[^A-Za-z0-9\-_.~]", lambda c: "%%%02X" % ord(c.group(0)), seg) for seg in path.split("/"))
    names = signed.split(";")
    hdrs = {"host": h.get("host", HOST)}
    hdrs.update({k: v for k, v in h.items()})
    canon_headers = "".join(f"{n}:{' '.join(str(hdrs.get(n, '')).split())}\n" for n in names)
    payload_hash = hashlib.sha256(json.dumps(r["body"], ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
    canonical = "\n".join(["POST", canon_path, "", canon_headers, signed, h.get("x-amz-content-sha256", payload_hash)])
    scope = f"{day}/{region}/{service}/aws4_request"
    sts = "\n".join(["AWS4-HMAC-SHA256", h["x-amz-date"], scope, hashlib.sha256(canonical.encode()).hexdigest()])
    k = ("AWS4" + SECRET).encode()
    for part in (day, region, service, "aws4_request"):
        k = hmac.new(k, part.encode(), hashlib.sha256).digest()
    return hmac.new(k, sts.encode(), hashlib.sha256).hexdigest() == sig, access == ACCESS


def norm_headers(h):
    out = {}
    for k, v in h.items():
        if k == "authorization":
            v = re.sub(r"Signature=[0-9a-f]{64}", "Signature=<서명>", v)
        elif k == "x-amz-date":
            v = "<시각>"
        elif k == "x-amz-content-sha256":
            continue  # 본문 해시: 아래에서 각 쪽이 자기 본문과 맞는지 따로 본다(도구 설명 차이는 이 스크립트 밖의 문제).
        elif k in ("user-agent", "accept-encoding", "connection", "accept-language", "sec-fetch-mode", "content-length", "host", "connection"):
            continue
        out[k] = v
    return out


def walk(p, q, path, sink):
    if type(p) is not type(q):
        sink.append((path, json.dumps(p, ensure_ascii=False)[:200], json.dumps(q, ensure_ascii=False)[:200]))
    elif isinstance(p, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", json.dumps(q[k], ensure_ascii=False)[:200]))
            elif k not in q:
                sink.append((f"{path}/{k}", json.dumps(p[k], ensure_ascii=False)[:200], "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif isinstance(p, list):
        if len(p) != len(q):
            sink.append((path + " 길이", str(len(p)), str(len(q))))
        for i, (x, y) in enumerate(zip(p, q)):
            walk(x, y, f"{path}[{i}]", sink)
    elif p != q:
        sink.append((path, json.dumps(p, ensure_ascii=False)[:200], json.dumps(q, ensure_ascii=False)[:200]))


HASHLINE = re.compile(r"(?m)^\d+[a-z]{2}\|")


def strip_tools(body):
    """도구 정의의 설명·스키마는 에이전트 도구 계층의 몫이라 견주지 않는다(이름과 도구 선택만 본다)."""
    body = json.loads(json.dumps(body))
    for t in (body.get("toolConfig") or {}).get("tools", []):
        t["toolSpec"] = {"name": t["toolSpec"].get("name")}
    # 도구 결과의 글·상태는 에이전트 도구 계층(편집 모드가 모델 이름에 따라 달라지는 곳 등)의 몫이라 견주지 않는다.
    # toolUseId와 결과 블록의 개수·모양은 그대로 견준다.
    for m in body.get("messages", []):
        for c in m.get("content", []):
            tr = c.get("toolResult")
            if tr:
                tr["content"] = [{k: "<결과>" for k in r} for r in tr.get("content", [])]
                tr["status"] = "<상태>"
    return body


def compare(a, b, pa, pb):
    print(f"POST 요청 수: 원본 {len(a)} / gjcn {len(b)}")
    print("종료 코드:", pa.returncode, pb.returncode, "| stdout 같음:", pa.stdout == pb.stdout)
    if pa.stdout != pb.stdout:
        print("  원본 stdout:", pa.stdout[:300], "\n  gjcn stdout:", pb.stdout[:300])
    print("경로:", sorted({r["path"] for r in a}), sorted({r["path"] for r in b}))
    if a and b:
        ha, hb = norm_headers(a[0]["headers"]), norm_headers(b[0]["headers"])
        diff = [(k, ha.get(k), hb.get(k)) for k in sorted(set(ha) | set(hb)) if ha.get(k) != hb.get(k)]
        print("헤더(첫 요청, 서명·시각·클라이언트 고유 값 정규화) 다른 곳:", diff or "없음")
        print("헤더 이름: 원본", sorted(a[0]["headers"]), "\n          gjcn", sorted(b[0]["headers"]))
        sa, sb = [sign_check(r) for r in a], [sign_check(r) for r in b]
        hash_ok = lambda rs: sum(1 for r in rs if r["headers"].get("x-amz-content-sha256") in (None, r["raw_sha256"]))
        print("x-amz-content-sha256가 본문 해시와 일치: 원본", hash_ok(a), "/", len(a), "| gjcn", hash_ok(b), "/", len(b))
        if scenario != "bearer":
            print("SigV4 재계산 일치(요청마다): 원본", sum(1 for s in sa if s and s[0]), "/", len(sa), "| gjcn", sum(1 for s in sb if s and s[0]), "/", len(sb))
    totals = {"본문 값": 0, "메시지": 0, "도구": 0}
    for i, (x, y) in enumerate(zip(a, b)):
        sink = []
        walk(strip_tools(x["body"]), strip_tools(y["body"]), "body", sink)
        if sink:
            totals["본문 값"] += len(sink)
            if sum(1 for s in sink if True) and totals["본문 값"] <= 12:
                for path, p, q in sink[:6]:
                    print(f"[요청 {i}] {path}: {p} | {q}")
        if x["raw_sha256"] != y["raw_sha256"] and not sink and x["raw_len"] == y["raw_len"]:
            print(f"[요청 {i}] 본문 바이트가 다르다(키 순서·공백): 원본 {x['raw_len']} / gjcn {y['raw_len']}")
            totals["본문 값"] += 1
    print("요약(다른 곳 수):", json.dumps(totals, ensure_ascii=False))


def sessions():
    rows = {}
    for who in ("orig", "gjcn"):
        import glob
        f = glob.glob(f"{outroot}/{scenario}/{who}/agent/sessions/**/*.jsonl", recursive=True)
        rows[who] = [json.loads(l) for l in open(f[0], encoding="utf-8") if l.strip()] if f else []
    A = {w: [r["message"] for r in rows[w] if r.get("type") == "message" and r["message"]["role"] == "assistant"] for w in rows}
    n = 0
    for i, (x, y) in enumerate(zip(A["orig"], A["gjcn"])):
        for k in sorted(set(x) | set(y)):
            if k in ("timestamp", "duration", "ttft", "promptPrefix"):
                continue
            vol = lambda v: re.sub(r"http-400-requests/\d+-[a-z0-9]+\.json", "http-400-requests/<덤프>.json", json.dumps(v, ensure_ascii=False))
            if vol(x.get(k)) != vol(y.get(k)):
                n += 1
                if n <= 8:
                    print(f"  assistant[{i}].{k}: {json.dumps(x.get(k), ensure_ascii=False)[:300]} | {json.dumps(y.get(k), ensure_ascii=False)[:300]}")
    print(f"세션 assistant 메시지: 원본 {len(A['orig'])} / gjcn {len(A['gjcn'])}, 다른 필드 수 {n}")


ra, pa = run("orig", orig_bin)
rb, pb = run("gjcn", gjcn_bin)
compare(ra, rb, pa, pb)
sessions()
