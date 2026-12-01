#!/usr/bin/env python3
"""Anthropic 거절 뒤 요청 고치기 대조(원본 anthropic.ts 3024–3420).

첫 턴(`-p hi`)은 사고 블록이 든 응답을 받고, 둘째 턴(`--continue next`)의 요청에 거절을 차례로 돌려준다.
요청마다 assistant 블록 모양·strict 도구 수·cache_control 수와 요청 수, 오류 문구를 견준다.

사용: anthropic_recovery_probe.py [--only a,b] [-v]
포트: 19371.
"""
import json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19371


def ev(kind, body):
    return f"event: {kind}\ndata: {json.dumps(body, ensure_ascii=False)}\n\n"


def stream(blocks):
    out = [ev("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 5, "output_tokens": 0}}})]
    for i, (kind, text, sig) in enumerate(blocks):
        if kind == "thinking":
            out.append(ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "thinking", "thinking": ""}}))
            out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "thinking_delta", "thinking": text}}))
            if sig:
                out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "signature_delta", "signature": sig}}))
        else:
            out.append(ev("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}))
            out.append(ev("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": text}}))
        out.append(ev("content_block_stop", {"type": "content_block_stop", "index": i}))
    out.append(ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}))
    out.append(ev("message_stop", {"type": "message_stop"}))
    return "".join(out).encode()


def err(message, kind="invalid_request_error"):
    return json.dumps({"type": "error", "error": {"type": kind, "message": message}})


SIG = err("messages.1.content.0: Invalid `signature` in `thinking` block")
IMMUT = err("messages.1.content.0: `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified. These blocks must remain as they were in the original response.")
MASKED = err("An error occurred while processing the request.", "api_error")
CACHE = err("A maximum of 4 blocks with cache_control may be provided. Found 5.")
CPA = err('cannot restore Claude OAuth MCP tool alias "mcp__gjc__yw7zaf6emg3l_read": no unique request-local match', "api_error")
CPA_UNKNOWN = err('cannot restore Claude OAuth MCP tool alias "mcp__gjc__yw7zaf6emg3l_nosuch": no unique request-local match', "api_error")
IMAGE = err("messages.0.content.1.image.source.base64: Could not process image")
GRAMMAR = err("The compiled grammar is too large, which would cause performance issues. Simplify your tool schemas or reduce the number of strict tools.")
OK = stream([("text", "ok", None)])
SIGNED = [("thinking", "생각", "SIG"), ("text", "답", None)]
PLAIN = [("text", "답", None)]

# 이름: (첫 턴 응답 블록, 둘째 턴 응답 목록 — ("status", 코드, 본문) | ("sse-error", 본문) | ("ok",), 도구 켬)
CASES = {
    "sig-invalid": (SIGNED, [("status", 400, SIG), ("ok",)], False),
    "sig-invalid-twice": (SIGNED, [("status", 400, SIG), ("status", 400, SIG), ("ok",)], False),
    "immutable": (SIGNED, [("status", 400, IMMUT), ("ok",)], False),
    "masked-sse": (SIGNED, [("sse-error", MASKED), ("ok",)], False),
    "masked-sse-no-thinking": (PLAIN, [("sse-error", MASKED), ("ok",)], False),
    "sig-sse": (SIGNED, [("sse-error", SIG), ("ok",)], False),
    "sig-noop": (PLAIN, [("status", 400, SIG), ("ok",)], False),
    "cache-overflow": (PLAIN, [("status", 400, CACHE), ("status", 400, CACHE), ("ok",)], False),
    "cache-overflow-500": (PLAIN, [("status", 500, CACHE), ("ok",)], False),
    "grammar": (PLAIN, [("status", 400, GRAMMAR), ("ok",)], True),
    "image": (PLAIN, [("status", 400, IMAGE), ("ok",)], False),
    "image-twice": (PLAIN, [("status", 400, IMAGE), ("status", 400, IMAGE), ("ok",)], False),
    # CPA 도구 별칭 복원 실패(원본 parseCpaToolAliasRestoreFailure): 교정 글을 붙여 한 번만 다시 보낸다.
    "cpa-sse": (PLAIN, [("sse-error", CPA), ("ok",)], True),
    "cpa-sse-twice": (PLAIN, [("sse-error", CPA), ("sse-error", CPA), ("ok",)], True),
    "cpa-unknown": (PLAIN, [("sse-error", CPA_UNKNOWN), ("ok",)], True),
    "cpa-500": (PLAIN, [("status", 500, CPA), ("status", 500, CPA), ("status", 500, CPA), ("ok",)], True),
    "managed-cpa": (PLAIN, [("sse-error", CPA), ("ok",), ("ok",)], True),
    "managed-cpa-twice": (PLAIN, [("sse-error", CPA), ("sse-error", CPA), ("ok",)], True),
    # 관리형 폴백 사슬(modelRoles 다항, --model 없음): 수리는 기록만 하고 다시 보내지 않는다.
    "managed-sig": (SIGNED, [("status", 400, SIG), ("ok",), ("ok",)], False),
    "managed-image": (PLAIN, [("status", 400, IMAGE), ("ok",), ("ok",)], False),
    "managed-cache": (PLAIN, [("status", 400, CACHE), ("ok",), ("ok",)], False),
    "managed-grammar": (PLAIN, [("status", 400, GRAMMAR), ("ok",), ("ok",)], True),
}
IMAGE_CASES = {"image", "image-twice", "managed-image"}

STATE = {"case": None, "bodies": [], "turn": 1}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"data":[]}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = None
        first, script, _ = CASES[STATE["case"]]
        if STATE["turn"] == 1:
            reply = ("blocks", first)
        else:
            STATE["bodies"].append(body)
            n = len(STATE["bodies"]) - 1
            reply = script[n] if n < len(script) else ("ok",)
        if reply[0] == "status":
            data = reply[2].encode()
            self.send_response(reply[1])
            self.send_header("content-type", "application/json")
        else:
            if reply[0] == "blocks":
                data = stream(reply[1])
            elif reply[0] == "sse-error":
                data = stream([])[:0] + f"event: error\ndata: {reply[1]}\n\n".encode()
            else:
                data = OK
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
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
    - id: claude-opus-4-5
      name: claude-opus-4-5
      reasoning: true
      input: [text, image]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
"""


# 1×1 PNG.
PNG = bytes.fromhex("89504e470d0a1a0a0000000d4948445200000001000000010806000000"
                    "1f15c4890000000d49444154789c6360f8cfc0f01f0005000201e1d9a6c70000000049454e44ae426082")


def last_user_tail(body):
    users = [m for m in body.get("messages", []) if m.get("role") == "user"]
    if not users:
        return None
    c = users[-1].get("content")
    text = c if isinstance(c, str) else " | ".join(b.get("text", b.get("type", "")) for b in c if isinstance(b, dict))
    return text[-260:]


def shape(body):
    if not isinstance(body, dict):
        return None
    assistant = []
    images = []
    for m in body.get("messages", []):
        if isinstance(m.get("content"), list):
            for b in m["content"]:
                if b.get("type") == "image":
                    images.append("image")
                elif b.get("type") == "text" and "omitted" in (b.get("text") or "").lower():
                    images.append(b["text"])
        if m.get("role") == "assistant" and isinstance(m.get("content"), list):
            assistant.append([b.get("type") for b in m["content"]])
    text = json.dumps(body)
    return {
        "assistant": assistant,
        "strict": sum(1 for t in body.get("tools") or [] if t.get("strict") is True),
        "cache_control": text.count('"cache_control"'),
        "thinking": (body.get("thinking") or {}).get("type"),
        "model": body.get("model"),
        "last_user_tail": last_user_tail(body),
        "images": images,
    }


ERR_LINE = re.compile(r"(Anthropic thinking-replay repair[^\n]*|Error:[^\n]*|[^\n]*invalid_request_error[^\n]*)")


def norm_err(text):
    text = re.sub(r"\d+-byte payload \(sha256=[0-9a-f]+\)", "N-byte payload (sha256=X)", text)
    text = re.sub(r"/tmp/anrec-(orig|rust)", "/tmp/anrec-X", text)
    text = re.sub(r"http-400-requests/[0-9a-z-]+\.json", "http-400-requests/X.json", text)
    return text


def run(binary, label, case):
    base = f"/tmp/anrec-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    managed = case.startswith("managed-")
    config = "startup:\n  checkUpdate: false\nretry:\n  enabled: false\n"
    if managed:
        config += "modelRoles:\n  default: anth/claude-sonnet-4-5,anth/claude-opus-4-5\nfallback:\n  maxAttempts: 1\n"
    open(f"{agent}/config.yml", "w").write(config)
    if case in IMAGE_CASES:
        open(f"{work}/pic.png", "wb").write(PNG)
    STATE.update(case=case, bodies=[], turn=1)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    args = [binary, "-p", "--thinking", "high"] + ([] if managed else ["--model", "anth/claude-sonnet-4-5"])
    if not CASES[case][2]:
        args.append("--no-tools")
    first = ["@pic.png", "hi"] if case in IMAGE_CASES else ["hi"]
    p1 = subprocess.run(args + first, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    STATE["turn"] = 2
    p2 = subprocess.run(args + ["--continue", "next"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    out = (p2.stdout + p2.stderr).decode(errors="replace")
    errs = [norm_err(m) for m in ERR_LINE.findall(out)]
    return {"exit": [p1.returncode, p2.returncode], "requests": [shape(b) for b in STATE["bodies"]], "errors": errs[:2],
            "stderr_tail": norm_err(p2.stderr.decode(errors="replace"))[-400:]}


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
