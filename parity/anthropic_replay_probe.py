#!/usr/bin/env python3
"""Anthropic 사고 블록 재전송 대조: 첫 턴 응답의 사고 블록 모양을 바꿔 가며, `--continue` 둘째 요청의 assistant 내용을 견준다.

원본 `latestAssistantThinkingIsUnreplayable`(서명 끝점에서 서명 없는 사고·서명은 있는데 글이 빈 사고·빈 redacted)이면
`repairAllAssistantThinking`으로 원래 사고로 되돌아갈 블록을 모두 빼고 보낸다.

사용: anthropic_replay_probe.py [--only a,b] [-v]
포트: 19361.
"""
import json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19361


def ev(kind, body):
    return f"event: {kind}\ndata: {json.dumps(body, ensure_ascii=False)}\n\n"


def stream(blocks):
    """blocks: [(종류, 글, 서명)] — 종류 thinking·redacted·text."""
    out = [ev("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 5, "output_tokens": 0}}})]
    for i, (kind, text, sig) in enumerate(blocks):
        if kind == "thinking":
            out.append(ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "thinking", "thinking": ""}}))
            if text:
                out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "thinking_delta", "thinking": text}}))
            if sig:
                out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "signature_delta", "signature": sig}}))
        elif kind == "redacted":
            out.append(ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "redacted_thinking", "data": text}}))
        else:
            out.append(ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}))
            out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": text}}))
        out.append(ev("content_block_stop", {"type": "content_block_stop", "index": i}))
    out.append(ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}))
    out.append(ev("message_stop", {"type": "message_stop"}))
    return "".join(out).encode()


# (공급자 baseUrl 접미, 첫 응답 블록)
CASES = {
    "signed": ("", [("thinking", "생각", "SIG"), ("text", "답", None)]),
    "unsigned": ("", [("thinking", "생각", None), ("text", "답", None)]),
    "signed-and-unsigned": ("", [("thinking", "서명", "SIG"), ("text", "중간", None), ("thinking", "무서명", None), ("text", "답", None)]),
    "signed-empty": ("", [("thinking", "", "SIG"), ("text", "답", None)]),
    "signed-empty-plus-signed": ("", [("thinking", "", "SIG"), ("text", "중간", None), ("thinking", "생각", "SIG2"), ("text", "답", None)]),
    "redacted-empty": ("", [("redacted", "", None), ("thinking", "생각", "SIG"), ("text", "답", None)]),
    "redacted-ok": ("", [("redacted", "ENC", None), ("text", "답", None)]),
}

STATE = {"bodies": [], "case": None}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(n)
        try:
            STATE["bodies"].append(json.loads(raw))
        except ValueError:
            STATE["bodies"].append(None)
        blocks = CASES[STATE["case"]][1] if len(STATE["bodies"]) == 1 else [("text", "ok", None)]
        data = stream(blocks)
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  anth:
    baseUrl: http://127.0.0.1:{port}{suffix}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - id: claude-sonnet-4-5
      name: claude-sonnet-4-5
      reasoning: true
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
"""


def norm_content(c):
    if isinstance(c, list):
        return [{k: v for k, v in b.items() if k != "cache_control"} for b in c if isinstance(b, dict)]
    return c


def run(binary, label, case):
    suffix, _ = CASES[case]
    base = f"/tmp/anreplay-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT, suffix=suffix))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, bodies=[])
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    args = [binary, "-p", "--model", "anth/claude-sonnet-4-5", "--thinking", "high", "--no-tools"]
    p1 = subprocess.run(args + ["hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    p2 = subprocess.run(args + ["--continue", "next"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    second = STATE["bodies"][1] if len(STATE["bodies"]) > 1 else None
    assistant = None
    if isinstance(second, dict):
        assistant = [norm_content(m.get("content")) for m in second.get("messages", []) if m.get("role") == "assistant"]
    return {"exit": [p1.returncode, p2.returncode], "requests": len(STATE["bodies"]), "assistant": assistant, "thinking": (second or {}).get("thinking")}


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
