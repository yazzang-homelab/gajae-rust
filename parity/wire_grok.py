#!/usr/bin/env python3
"""공급자 `grok-build`(api `grok-cli-responses`) 전송 대조: 같은 모의 서버에 원본과 재구현을 붙여 요청(경로·헤더·본문)을 잡아 견준다.

원본: 번들 확장 `grok-cli-vendor`(provider/stream.ts·version-manager.ts, payload/sanitize.ts). 모의 서버는 OpenAI Responses SSE로 답한다.
`GROK_CLI_OAUTH_TOKEN`으로 인증을 우회하고, `GJC_GROK_CLI_BASE_URL`로 모의 서버를 가리킨다. 127.0.0.1(http)은 허용 호스트가 아니므로
원본 `shared/base-url.ts`대로 `GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL=1`을 함께 준다. 옵트인이 없을 때 재정의가 무시되는 규칙은 기본 주소가
실제 외부 호스트(cli-chat-proxy.grok.com)라 이 스크립트로는 돌리지 않고 `gjc-ai`의 `grok_build` 단위 시험이 확인한다.

사용: wire_grok.py <시나리오> <out_dir> [orig 바이너리] [gjcn 바이너리]
  시나리오:
    plain    도구 호출 하나(read)를 거쳐 글로 끝나는 두 요청. 헤더·본문 정리(instructions, store 제거, prompt_cache_key …)를 견준다.
    effort   추론 모델 grok-4.5에 `--thinking xhigh`: reasoning.effort가 상한 high로 내려가는지.
    r426     첫 요청은 426(최소 버전 안내), 둘째 요청은 새 버전 헤더로 성공해야 한다(1회 재시도).
    r426x2   426이 계속되면 재시도는 한 번뿐이고 오류로 끝난다.
견주는 것: 요청 수, 경로, 헤더(사용자 에이전트·길이 등 전송 계층 값은 제외), 본문 전체.
"""
import json, os, re, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

scenario, out = sys.argv[1], sys.argv[2]
ORIG = sys.argv[3] if len(sys.argv) > 3 else "/root/tmp/gjc-native/.orig/gjc-0.20.0"
NEW = sys.argv[4] if len(sys.argv) > 4 else "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
if scenario not in ("plain", "effort", "r426", "r426x2"):
    sys.exit("시나리오는 plain|effort|r426|r426x2")
PORT = {"orig": 18821, "gjcn": 18822}
MODEL = "grok-4.5" if scenario == "effort" else "grok-build"
SKIP_HEADERS = {"host", "user-agent", "content-length", "accept-encoding", "connection", "accept-language", "sec-fetch-mode", "x-stainless-retry-count", "x-stainless-timeout", "x-stainless-runtime-version", "x-stainless-package-version", "x-stainless-lang", "x-stainless-os", "x-stainless-arch", "x-stainless-runtime"}
VOLATILE = [(re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}"), "<세션 id>"), (re.compile(r"the local time is \d\d:\d\d"), "the local time is <시각>")]


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(body):
    items = body.get("input") if isinstance(body.get("input"), list) else []
    n = sum(1 for i in items if isinstance(i, dict) and i.get("type") == "function_call_output")
    shell = {"id": f"resp_{n}", "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}
    ev = [{"type": "response.created", "response": shell}, {"type": "response.in_progress", "response": shell}]
    if scenario == "plain" and n == 0:
        item = {"type": "function_call", "id": "fc_0", "call_id": "call_0", "name": "read", "arguments": "", "status": "in_progress"}
        args = json.dumps({"path": "data.txt"})
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        ev.append({"type": "response.function_call_arguments.delta", "item_id": "fc_0", "output_index": 0, "delta": args})
        ev.append({"type": "response.function_call_arguments.done", "item_id": "fc_0", "output_index": 0, "arguments": args})
        full = dict(item, arguments=args, status="completed")
    else:
        item = {"type": "message", "id": "msg_0", "role": "assistant", "status": "in_progress", "content": []}
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        ev.append({"type": "response.content_part.added", "item_id": "msg_0", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})
        ev.append({"type": "response.output_text.delta", "item_id": "msg_0", "output_index": 0, "content_index": 0, "delta": "all done"})
        ev.append({"type": "response.output_text.done", "item_id": "msg_0", "output_index": 0, "content_index": 0, "text": "all done"})
        part = {"type": "output_text", "text": "all done", "annotations": []}
        ev.append({"type": "response.content_part.done", "item_id": "msg_0", "output_index": 0, "content_index": 0, "part": part})
        full = dict(item, status="completed", content=[part])
    ev.append({"type": "response.output_item.done", "output_index": 0, "item": full})
    usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 120}
    ev.append({"type": "response.completed", "response": dict(shell, status="completed", output=[full], usage=usage)})
    return sse(ev)


def run(who, binary):
    d = f"/tmp/gjc-parity-wire-grok-{who}"
    subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
    open(work + "/data.txt", "w").write("line 1\nline 2\n")
    # 워크스페이스 트리의 크기·나이 칸이 양쪽에서 같도록 수정 시각을 두 시간 전으로 돌린다.
    os.utime(work + "/data.txt", (time.time() - 7200, time.time() - 7200))
    reqs = []

    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_POST(self):
            raw = self.rfile.read(int(self.headers.get("content-length") or 0))
            try:
                body = json.loads(raw)
            except ValueError:
                body = {"_raw": raw.decode("utf-8", "replace")}
            reqs.append({"method": "POST", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
            nth = len(reqs)
            if scenario == "r426" and nth == 1 or scenario == "r426x2":
                data = b"Your Grok CLI version (1.0.13) is outdated. Please update to version 1.0.99 or later"
                self.send_response(426); self.send_header("content-type", "text/plain"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
                return
            data = answer(body).encode()
            self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    srv = ThreadingHTTPServer(("127.0.0.1", PORT[who]), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "GROK_CLI_OAUTH_TOKEN": "tok-mock", "GJC_GROK_CLI_BASE_URL": f"http://127.0.0.1:{PORT[who]}/v1"}
    env["GJC_GROK_CLI_ALLOW_UNSAFE_BASE_URL"] = "1"
    args = [binary, "-p", "--no-session", "--model", f"grok-build/{MODEL}"] + (["--thinking", "xhigh"] if scenario == "effort" else [])
    try:
        p = subprocess.run(args + ["do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
        stdout, stderr, code = p.stdout, p.stderr, p.returncode
    except subprocess.TimeoutExpired:
        stdout, stderr, code = b"", b"timeout", -1
    srv.shutdown()
    o = f"{out}/{who}"; os.makedirs(o, exist_ok=True)
    json.dump(reqs, open(o + "/requests.json", "w"), ensure_ascii=False, indent=1)
    open(o + "/stdout.txt", "wb").write(stdout); open(o + "/stderr.txt", "wb").write(stderr); open(o + "/exit.txt", "w").write(str(code))
    print(who, "exit", code, "requests", len(reqs), "stdout", stdout[:80], "stderr", stderr[:160])
    return reqs, code, stdout


def norm(v):
    text = json.dumps(v, ensure_ascii=False)
    for pat, mark in VOLATILE:
        text = pat.sub(mark, text)
    return json.loads(text)


def walk(p, q, path, sink):
    if type(p) is not type(q):
        sink.append((path, p, q))
    elif isinstance(p, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", q[k]))
            elif k not in q:
                sink.append((f"{path}/{k}", p[k], "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif isinstance(p, list):
        if len(p) != len(q):
            sink.append((path + "[len]", len(p), len(q)))
        for i, (x, y) in enumerate(zip(p, q)):
            walk(x, y, f"{path}[{i}]", sink)
    elif p != q:
        sink.append((path, p, q))


os.makedirs(out, exist_ok=True)
(a, ca, sa), (b, cb, sb) = run("orig", ORIG), run("gjcn", NEW)
a, b = norm(a), norm(b)
diffs = []
if len(a) != len(b):
    diffs.append(("요청 수", len(a), len(b)))
for i, (x, y) in enumerate(zip(a, b)):
    if x["path"] != y["path"]:
        diffs.append((f"[{i}] path", x["path"], y["path"]))
    hx = {k: v for k, v in x["headers"].items() if k not in SKIP_HEADERS}
    hy = {k: v for k, v in y["headers"].items() if k not in SKIP_HEADERS}
    sink = []; walk(hx, hy, f"[{i}] headers", sink); diffs += sink
    sink = []; walk(x["body"], y["body"], f"[{i}] body", sink); diffs += sink
if (ca == 0) != (cb == 0):
    diffs.append(("종료 코드 성공 여부", ca, cb))
if scenario in ("plain", "effort", "r426") and sa != sb:
    diffs.append(("stdout", sa[:120], sb[:120]))
for d in diffs:
    print("다름", d[0], "|", json.dumps(d[1], ensure_ascii=False)[:200], "|", json.dumps(d[2], ensure_ascii=False)[:200])
if a:
    print("원본 첫 요청 헤더:", json.dumps({k: v for k, v in a[0]["headers"].items() if k.startswith("x-") or k in ("authorization", "accept", "content-type")}, ensure_ascii=False))
    print("원본 마지막 요청 x-grok-client-version:", a[-1]["headers"].get("x-grok-client-version"), "| 재구현:", b[-1]["headers"].get("x-grok-client-version") if b else None)
print(f"시나리오 {scenario}: 요청 {len(a)}|{len(b)}, 다른 곳 {len(diffs)}")
