#!/usr/bin/env python3
"""Anthropic SSE 디코더 경계 사례: 원본과 gjcn의 최종 assistant 메시지·종료 코드·요청 수를 비교한다.

봉투 위반(message_stop 뒤 이벤트·message_stop 없음·중복 message_start), 모르는 블록/델타,
도구 인자 조각, 인용 델타, 생각·서명·redacted_thinking, 내용 뒤 오류 이벤트를 모의 서버로 낸다.
사용: python3 -B parity/anthropic_envelope_probe.py [--only a,b] [-v]
"""
import json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19391


def ev(kind, body):
    return f"event: {kind}\ndata: {json.dumps(body, ensure_ascii=False)}\n\n"


def start(mid="msg_1", inp=5, out=0, extra=None):
    usage = {"input_tokens": inp, "output_tokens": out}
    usage.update(extra or {})
    return ev("message_start", {"type": "message_start", "message": {"id": mid, "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": usage}})


def bstart(i, block):
    return ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": block})


def delta(i, d):
    return ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": d})


def bstop(i):
    return ev("content_block_stop", {"type": "content_block_stop", "index": i})


def mdelta(reason="end_turn", usage=None):
    d = {"stop_reason": reason} if reason is not None else {}
    return ev("message_delta", {"type": "message_delta", "delta": d, "usage": usage or {"output_tokens": 3}})


STOP = ev("message_stop", {"type": "message_stop"})


def text_block(i, t):
    return bstart(i, {"type": "text", "text": ""}) + delta(i, {"type": "text_delta", "text": t}) + bstop(i)


OK = start() + text_block(0, "ok") + mdelta() + STOP
TOOL = (start() + bstart(0, {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}})
        + delta(0, {"type": "input_json_delta", "partial_json": '{"pa'})
        + delta(0, {"type": "input_json_delta", "partial_json": 'th": "nope.txt"}'})
        + bstop(0) + mdelta("tool_use") + STOP)

# 이름: (첫 요청 SSE, 도구 켬)
CASES = {
    "after-stop": (OK + delta(0, {"type": "text_delta", "text": "늦음"}), False),
    "no-stop": (start() + text_block(0, "반") + mdelta(), False),
    "dup-start": (start("msg_a", 5) + start("msg_b", 50) + text_block(0, "둘") + mdelta() + STOP, False),
    "delta-unknown-index": (start() + text_block(0, "a") + delta(7, {"type": "text_delta", "text": "b"}) + mdelta() + STOP, False),
    "stop-open-block": (start() + bstart(0, {"type": "text", "text": ""}) + delta(0, {"type": "text_delta", "text": "열림"}) + mdelta() + STOP, False),
    "unknown-block": (start() + bstart(0, {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}) + bstop(0)
                      + bstart(1, {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}) + bstop(1)
                      + text_block(2, "결과") + mdelta() + STOP, False),
    "unknown-delta": (start() + bstart(0, {"type": "text", "text": ""}) + delta(0, {"type": "zzz_delta", "x": 1})
                      + delta(0, {"type": "text_delta", "text": "t"}) + bstop(0) + mdelta() + STOP, False),
    "citations": (start() + bstart(0, {"type": "text", "text": ""}) + delta(0, {"type": "text_delta", "text": "인용"})
                  + delta(0, {"type": "citations_delta", "citation": {"type": "web_search_result_location", "url": "https://x", "title": "x", "cited_text": "c"}})
                  + bstop(0) + mdelta() + STOP, False),
    "thinking-redacted": (start() + bstart(0, {"type": "thinking", "thinking": ""}) + delta(0, {"type": "thinking_delta", "thinking": "생각"})
                          + delta(0, {"type": "signature_delta", "signature": "SIG1"}) + bstop(0)
                          + bstart(1, {"type": "redacted_thinking", "data": "REDACTED"}) + bstop(1)
                          + text_block(2, "답") + mdelta() + STOP, False),
    "tool-json": (TOOL, True),
    "start-text-prefilled": (start() + bstart(0, {"type": "text", "text": "앞"}) + delta(0, {"type": "text_delta", "text": "뒤"}) + bstop(0) + mdelta() + STOP, False),
    "usage-only-delta": (start() + text_block(0, "u") + mdelta(None, {"output_tokens": 9}) + STOP, False),
    "error-after-text": (start() + text_block(0, "반쯤") + ev("error", {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}), False),
    "stop-reason-max": (start() + text_block(0, "길") + mdelta("max_tokens") + STOP, False),
    "context-exceeded": (start() + text_block(0, "끝") + mdelta("model_context_window_exceeded") + STOP, False),
    "refusal-then-text": (start() + mdelta("refusal") + text_block(0, "무시") + STOP, False),
    "refusal-details": (start() + text_block(0, "앞") + ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_details": {"type": "refusal", "category": "cyber", "explanation": " 안 돼 "}}, "usage": {"output_tokens": 4}}) + STOP, False),
    "stop-open-tool": (start() + bstart(0, {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}})
                       + delta(0, {"type": "input_json_delta", "partial_json": '{"path": "a'}) + mdelta("tool_use") + STOP, True),
    "pause-turn": (start() + text_block(0, "잠깐") + mdelta("pause_turn") + STOP, False),
}

STATE = {"case": None, "n": 0}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        STATE["n"] += 1
        data = (CASES[STATE["case"]][0] if STATE["n"] == 1 else OK).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  anth:
    baseUrl: http://127.0.0.1:{port}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - id: claude-sonnet-4-5
      name: claude-sonnet-4-5
      reasoning: true
      input: [text, image]
      cost: {{input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75}}
      contextWindow: 200000
      maxTokens: 8000
"""


def last_assistant(stdout):
    last = None
    for line in stdout.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if e.get("type") == "message_end" and e.get("message", {}).get("role") == "assistant":
            m = e["message"]
            last = {k: m.get(k) for k in ("content", "stopReason", "errorMessage", "responseId", "usage")}
            if isinstance(last.get("usage"), dict):
                last["usage"] = {k: v for k, v in last["usage"].items() if k != "cost"} | {"cost": last["usage"].get("cost")}
    return last


def assistants(stdout):
    out = []
    for line in stdout.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if e.get("type") == "message_end" and e.get("message", {}).get("role") == "assistant":
            m = e["message"]
            out.append({k: m.get(k) for k in ("content", "stopReason", "errorMessage", "responseId", "usage")})
    return out


def norm(v):
    s = json.dumps(v, ensure_ascii=False, sort_keys=True)
    s = re.sub(r"/tmp/anenv-(orig|rust)", "/tmp/anenv-X", s)
    s = re.sub(r'"timestamp": \d+', '"timestamp": 0', s)
    return json.loads(s)


def run(binary, label, case):
    base = f"/tmp/anenv-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, n=0)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    args = [binary, "-p", "--mode", "json", "--model", "anth/claude-sonnet-4-5"]
    if not CASES[case][1]:
        args.append("--no-tools")
    p = subprocess.run(args + ["hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    return {"exit": p.returncode, "requests": STATE["n"], "assistants": norm(assistants(p.stdout.decode(errors="replace")))}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    ok = total = 0
    for case in CASES:
        if only and case not in only:
            continue
        a, b = run(ORIG, "orig", case), run(RUST, "rust", case)
        total += 1
        same = a == b
        ok += same
        print(f"{case}: {'같음' if same else '다름'}")
        if not same or verbose:
            print("   O", json.dumps(a, ensure_ascii=False))
            print("   N", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
