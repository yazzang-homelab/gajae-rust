#!/usr/bin/env python3
"""Codex SSE 오류 이벤트(`error`·`response.failed`) 대조(원본 openai-codex-responses.ts createCodexProviderStreamError·
tryRetryCodexProviderError).

첫 POST는 `response.created` 뒤 오류 이벤트(사례마다 다름)로, 뒤 POST는 정상 글 답으로 응답한다(`always`면 모두 오류).
요청 수·종료 코드·stdout·stderr와 json 모드 마지막 assistant 메시지의 오류 필드를 견준다.

사용: codex_error_probe.py [--only a,b] [-v]
포트: 19381.
"""
import json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19381

SHELL = {"id": "resp_1", "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}


def sse(events):
    return "".join(f"event: {e.get('type', 'message')}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events).encode()


def answer():
    item = {"type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": []}
    part = {"type": "output_text", "text": "ok", "annotations": []}
    done = dict(item, status="completed", content=[part])
    usage = {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 2, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 12}
    return [
        {"type": "response.created", "response": SHELL},
        {"type": "response.output_item.added", "output_index": 0, "item": item},
        {"type": "response.content_part.added", "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}},
        {"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "ok"},
        {"type": "response.output_text.done", "item_id": "msg_1", "output_index": 0, "content_index": 0, "text": "ok"},
        {"type": "response.content_part.done", "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": part},
        {"type": "response.output_item.done", "output_index": 0, "item": done},
        {"type": "response.completed", "response": dict(SHELL, status="completed", output=[done], usage=usage)},
    ]


TEXT_FIRST = [
    {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_0", "role": "assistant", "status": "in_progress", "content": []}},
    {"type": "response.content_part.added", "item_id": "msg_0", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}},
    {"type": "response.output_text.delta", "item_id": "msg_0", "output_index": 0, "content_index": 0, "delta": "앞"},
]

# 이름: (오류 이벤트, 오류 앞 내용, 모든 요청을 오류로)
CASES = {
    "err-server": ({"type": "error", "code": "server_error", "message": "The server had an error while processing your request"}, [], False),
    "err-invalid": ({"type": "error", "code": "invalid_request_error", "message": "Bad thing"}, [], False),
    "err-nocode-temporary": ({"type": "error", "message": "Service temporarily unavailable"}, [], False),
    "err-nested-prompt": ({"type": "error", "error": {"type": "invalid_request_error", "code": "invalid_prompt", "message": "Request blocked"}}, [], False),
    "err-code-only": ({"type": "error", "code": "weird_code"}, [], False),
    "err-empty": ({"type": "error"}, [], False),
    "err-status": ({"type": "error", "status": "failed", "message": "nope"}, [], False),
    "failed-server": ({"type": "response.failed", "response": dict(SHELL, status="failed", error={"code": "server_error", "message": "boom"})}, [], False),
    "failed-nomsg": ({"type": "response.failed", "response": dict(SHELL, status="failed")}, [], False),
    "failed-overloaded": ({"type": "response.failed", "response": dict(SHELL, status="failed", error={"code": "server_is_overloaded", "message": "busy"})}, [], False),
    "err-after-text": ({"type": "error", "code": "server_error", "message": "server error"}, TEXT_FIRST, False),
    "err-always-server": ({"type": "error", "code": "server_error", "message": "server error"}, [], True),
    "err-chatgpt-account": ({"type": "error", "code": "invalid_request_error", "message": "The 'm' model is not supported when using Codex with a ChatGPT account."}, [], False),
}

STATE = {"case": None, "posts": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"error":{"message":"no GET"}}'
        self.send_response(404)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length") or 0))
        STATE["posts"] += 1
        event, before, always = CASES[STATE["case"]]
        if STATE["posts"] == 1 or always:
            data = sse([{"type": "response.created", "response": SHELL}, *before, event])
        else:
            data = sse(answer())
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(binary, label, case):
    base = f"/tmp/cxerr-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/backend-api\n    apiKey: sk-mock\n    api: openai-codex-responses\n    auth: apiKey\n"
        "    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n"
        "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, posts=0)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--no-session", "--no-tools", "--model", "mock/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    out = {"exit": p.returncode, "posts": STATE["posts"], "stdout": p.stdout.decode(errors="replace"), "stderr": p.stderr.decode(errors="replace")}
    # json 모드: 마지막 assistant 메시지의 오류 필드(시각·사용량·소요·프롬프트 지문 제외).
    STATE.update(posts=0)
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--no-tools", "--model", "mock/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    final = None
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "message_end" and ev.get("message", {}).get("role") == "assistant":
            m = ev["message"]
            final = {k: m.get(k) for k in ("content", "stopReason", "errorMessage", "errorCode", "errorStatus", "transportFailure", "responseId")}
    out["final"] = final
    return out


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    for case in CASES:
        if only and case not in only:
            continue
        a, b = run(ORIG, "orig", case), run(RUST, "rust", case)
        same = a == b
        total += 1
        ok += same
        print(f"{case}: {'같음' if same else '다름'}", flush=True)
        if not same or "-v" in sys.argv:
            print("   orig", json.dumps(a, ensure_ascii=False))
            print("   rust", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
