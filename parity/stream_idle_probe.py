#!/usr/bin/env python3
"""스트림 감시 시간(첫 이벤트·idle) 대조: 모의 서버가 응답 중간에 멈추면 원본과 gjcn이 언제·어떻게 끊고, 몇 번 다시 보내며,
어떤 오류를 내는지 견준다(print `--mode json`).

감시 시간은 env(`PI_STREAM_FIRST_EVENT_TIMEOUT_MS`·`PI_STREAM_IDLE_TIMEOUT_MS`·`GJC_OPENAI_STREAM_IDLE_TIMEOUT_MS`)와 설정
(`retry.streamFirstEventTimeoutMs`)으로 짧게 준다. 견주는 것: 요청 수, 종료 코드, 마지막 assistant 메시지의
stopReason·errorMessage(경과 ms만 가림), 걸린 시간의 구간(0.5초 단위로 내림). 걸린 시간은 각 실행 파일의 기동 비용(대조군
`anth-ok`의 시간)을 뺀 뒤 1초 넘게 벌어질 때만 차이로 본다.

실행: python3 -B parity/stream_idle_probe.py [--only 이름,…]   (gjcn-work.slice 안에서)
"""
import json, os, re, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 18794
STATE = {"n": 0, "mode": "", "api": ""}

# (이름, api, 멈춤 방식, env, 설정 덧붙임)
#   멈춤: first = 머리만 보내고 첫 이벤트 전에 멈춤, mid = 글 조각 하나 뒤 멈춤, ok = 정상(대조군),
#         ping-first·ping-mid = 멈춘 동안 keepalive `ping`만 0.3초마다 보냄(진행 이벤트가 아니므로 감시가 끊어야 한다),
#         role-first = 역할만 있는 머리 청크 뒤 멈춤(진행이 아니므로 유휴가 아니라 첫 이벤트 시간이 적용된다)
SCENES = [
    ("anth-first", "anthropic-messages", "first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "1500"}, ""),
    ("anth-mid", "anthropic-messages", "mid", {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, ""),
    ("anth-mid-retry", "anthropic-messages", "mid", {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, "retry:\n  enabled: true\n  maxRetries: 1\n  baseDelayMs: 100\n"),
    ("anth-first-retry", "anthropic-messages", "first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "1500"}, "retry:\n  enabled: true\n  maxRetries: 3\n  baseDelayMs: 100\n"),
    ("comp-first-retry", "openai-completions", "first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "1500"}, "retry:\n  enabled: true\n  maxRetries: 3\n  baseDelayMs: 100\n"),
    ("anth-first-setting", "anthropic-messages", "first", {}, "retry:\n  enabled: false\n  streamFirstEventTimeoutMs: 1500\n"),
    ("comp-first", "openai-completions", "first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "1500"}, ""),
    ("comp-mid", "openai-completions", "mid", {"GJC_OPENAI_STREAM_IDLE_TIMEOUT_MS": "1500"}, ""),
    ("resp-mid", "openai-responses", "mid", {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, ""),
    ("anth-ping-first", "anthropic-messages", "ping-first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "1500"}, ""),
    ("anth-ping-mid", "anthropic-messages", "ping-mid", {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, ""),
    ("comp-role-first", "openai-completions", "role-first", {"PI_STREAM_FIRST_EVENT_TIMEOUT_MS": "3000", "GJC_OPENAI_STREAM_IDLE_TIMEOUT_MS": "1000"}, ""),
    ("anth-ok", "anthropic-messages", "ok", {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, ""),
]


def anth_events():
    usage = {"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
    return [
        ("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": usage}}),
        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "조각"}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        ("message_stop", {"type": "message_stop"}),
    ]


def comp_events():
    base = {"id": "c1", "object": "chat.completion.chunk", "model": "m"}
    return [
        (None, {**base, "choices": [{"index": 0, "delta": {"role": "assistant", "content": "조각"}}]}),
        (None, {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
    ]


def resp_events():
    usage = {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15, "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}
    item = {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "조각", "annotations": []}]}
    resp = {"id": "resp_1", "object": "response", "status": "completed", "model": "m", "output": [item], "usage": usage}
    return [
        ("response.created", {"type": "response.created", "response": {**resp, "status": "in_progress", "output": []}}),
        ("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress", "content": []}}),
        ("response.content_part.added", {"type": "response.content_part.added", "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
        ("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "조각"}),
        ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item}),
        ("response.completed", {"type": "response.completed", "response": resp}),
    ]


def frame(e, d):
    return (f"event: {e}\ndata: {json.dumps(d, ensure_ascii=False)}\n\n" if e else f"data: {json.dumps(d, ensure_ascii=False)}\n\n").encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def chunk(self, data):
        self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n"); self.wfile.flush()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
        if any(((t.get("name") or (t.get("function") or {}).get("name")) == "set_title") for t in body.get("tools") or []):
            self.send_response(500); self.send_header("content-length", "0"); self.end_headers(); return
        STATE["n"] += 1
        api, mode = STATE["api"], STATE["mode"]
        events = anth_events() if api == "anthropic-messages" else comp_events() if api == "openai-completions" else resp_events()
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("transfer-encoding", "chunked"); self.end_headers()
        try:
            if mode == "first":
                time.sleep(8)
                return
            if mode == "role-first":
                base = {"id": "c1", "object": "chat.completion.chunk", "model": "m"}
                self.chunk(frame(None, {**base, "choices": [{"index": 0, "delta": {"role": "assistant"}}]}))
                time.sleep(8)
                return
            if mode.startswith("ping"):
                if mode == "ping-mid":
                    for e, d in events[:3]:
                        self.chunk(frame(e, d)); time.sleep(0.02)
                for _ in range(26):
                    self.chunk(frame("ping", {"type": "ping"})); time.sleep(0.3)
                return
            cut = {"anthropic-messages": 3, "openai-completions": 1, "openai-responses": 4}[api] if mode == "mid" else len(events)
            for e, d in events[:cut]:
                self.chunk(frame(e, d)); time.sleep(0.02)
            if mode == "mid":
                time.sleep(8)
                return
            if api == "openai-completions":
                self.chunk(b"data: [DONE]\n\n")
            self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


MODELS = """providers:
  mock:
    baseUrl: http://127.0.0.1:{port}{suffix}
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: m
      name: mock
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, label, scene):
    name, api, mode, env_extra, cfg = scene
    base = f"/tmp/sip-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT, suffix="" if api == "anthropic-messages" else "/v1", api=api))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\n" + (cfg or "retry:\n  enabled: false\n"))
    STATE.update(n=0, api=api, mode=mode)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **env_extra}
    t0 = time.time()
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--no-tools", "--model", "mock/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    took = time.time() - t0
    last = None
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        m = ev.get("message") if isinstance(ev, dict) else None
        if ev.get("type") == "message_end" and isinstance(m, dict) and m.get("role") == "assistant":
            text = "".join(c.get("text", "") for c in m.get("content") or [] if c.get("type") == "text")
            msg = re.sub(r"elapsed=\d+ms", "elapsed=<n>ms", m.get("errorMessage") or "") or None
            last = {"stopReason": m.get("stopReason"), "errorMessage": msg, "text": text}
    err = re.sub(r"/tmp/sip-(orig|rust)", "<base>", p.stderr.decode(errors="replace")).strip().splitlines()[-3:]
    return {"requests": STATE["n"], "exit": p.returncode, "last": last, "stderr": err, "took": int(took * 2) / 2}


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass  # 클라이언트가 감시 시간으로 끊은 연결의 예외는 정상이다.


def main():
    srv = Server(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    report = {}
    # 기동 비용: 대조군을 한 번 돌려 각 실행 파일의 고정 시간을 잰다.
    ok_scene = next(s for s in SCENES if s[0] == "anth-ok")
    base_a, base_b = run(ORIG, "orig", ok_scene)["took"], run(RUST, "rust", ok_scene)["took"]
    print(f"기동 비용: 원본 {base_a}s · gjcn {base_b}s")
    for scene in SCENES:
        if only and scene[0] not in only:
            continue
        a, b = run(ORIG, "orig", scene), run(RUST, "rust", scene)
        report[scene[0]] = {"orig": a, "rust": b}
        same = {k: v for k, v in a.items() if k != "took"} == {k: v for k, v in b.items() if k != "took"} and abs((a["took"] - base_a) - (b["took"] - base_b)) <= 1.0
        total += 1
        ok += same
        print(f"{scene[0]}: {'같음' if same else '다름'} (원본 {a['took']}s · gjcn {b['took']}s)")
        for k in ("requests", "exit", "last", "stderr"):
            if a[k] != b[k]:
                print(f"   {k} orig {json.dumps(a[k], ensure_ascii=False)[:300]}")
                print(f"   {k} rust {json.dumps(b[k], ensure_ascii=False)[:300]}")
    json.dump(report, open("/tmp/stream-idle.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
