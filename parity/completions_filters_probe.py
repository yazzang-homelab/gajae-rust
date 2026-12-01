#!/usr/bin/env python3
"""Chat Completions 스트림 거르개 대조(원본 vs gjcn).

원본 `openai-completions.ts`의 공급자 특례와 추론 채널 처리:
- MiniMax(minimax-code·minimax-code-cn) `<think>`·`<thinking>` 태그 → 추론 블록
- DeepSeek(nvidia·deepseek 공급자) 템플릿 토큰 `<｜...｜>` 지우기
- Kimi K2 도구 호출 토큰 복구(`ToolCallHealer`)·구조화 tool_calls가 같이 오면 되살린 호출 버리기
- 추론 채널 펜스 토큰 지우기(`ToolFenceStripper`)
- 추론 채널 반복 감시(`StreamRepetitionGuard`, 12회)와 걸린 뒤 창, 감시 종료 메시지

`-p --mode json` 이벤트(message_update의 종류·위치·델타·내용)와 마지막 assistant 메시지(내용·stopReason·errorMessage·errorCode·ttft 유무)를 비교한다.
되살린 호출 id(`call_` + 16진 24자)는 무작위라 `call_X`로 바꾼다.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19331
STATE = {"case": None, "requests": 0}


def chunk(delta=None, finish=None, usage=None):
    c = {"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta or {}, "finish_reason": finish}]}
    if usage:
        c["usage"] = usage
    return c


def sse(*chunks):
    out = b""
    for c in chunks:
        out += b"data: " + json.dumps(c, ensure_ascii=False).encode() + b"\n\n"
    return out + b"data: [DONE]\n\n"


USAGE = {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}


def texts(*parts, finish="stop"):
    return sse(*[chunk({"content": p}) for p in parts], chunk({}, finish, USAGE))


def reasoning(*parts, after=(), finish="stop"):
    return sse(*[chunk({"reasoning_content": p}) for p in parts], *after, chunk({}, finish, USAGE))


def tool_delta(cid, name, args):
    return {"tool_calls": [{"index": 0, "id": cid, "type": "function", "function": {"name": name, "arguments": args}}]}


DONE = texts("done")
KIMI = "<|tool_calls_section_begin|> <|tool_call_begin|>functions.read:0<|tool_call_argument_begin|>{ \"path\" : \"nope.txt\" }<|tool_call_end|> <|tool_calls_section_end|>"
LINE = "I will check the file again now.\n"

# 이름: (공급자, 모델 id, 첫 응답)
CASES = {
    "minimax-tags": ("minimax-code", "m", texts("앞 <thi", "nk>생각 중", "</th", "ink>답")),
    "minimax-thinking-tag": ("minimax-code-cn", "m", texts("<thinking>a</thinking>b<think>c")),
    "minimax-partial-tail": ("minimax-code", "m", texts("답 <thi")),
    "minimax-off-other-provider": ("mock", "m", texts("<think>x</think>y")),
    "deepseek-nvidia": ("nvidia", "deepseek-v3", texts("Hi <｜tool", "▁calls▁begin｜> there <|end|>")),
    "deepseek-only-token": ("deepseek", "deepseek-chat", texts("<｜tool▁calls▁begin｜>", "  ")),
    "deepseek-other-provider": ("mock", "deepseek-v3", texts("Hi <｜end｜>")),
    "deepseek-held-lt": ("nvidia", "deepseek-r1", texts("a <", "b")),
    "kimi-heal": ("mock", "kimi-k2-test", texts("읽을게 " + KIMI[:40], KIMI[40:])),
    "kimi-structured": ("mock", "kimi-k2-test", sse(chunk({"content": "x " + KIMI, **tool_delta("call_s", "read", "{\"path\":\"nope2.txt\"}")}), chunk({}, "tool_calls", USAGE))),
    "kimi-literal": ("mock", "kimi-k2-test", texts("형식 <|tool_call_end|> 설명", " 끝 <|tool_")),
    "kimi-moonshot-provider": ("moonshot", "m", texts(KIMI)),
    "fence-thinking": ("mock", "m", reasoning("생각 <|tool_ca", "ll_end|> 이어서", after=[chunk({"content": "답"})])),
    "fence-thinking-tail": ("mock", "m", reasoning("생각 <|tool", after=[chunk({"content": "답"})])),
    "reasoning-only-ttft": ("mock", "m", reasoning("생각만")),
    "reasoning-field-switch": ("mock", "m", sse(chunk({"reasoning_content": "a"}), chunk({"reasoning": "b"}), chunk({"reasoning_content": "c"}), chunk({"content": "답"}), chunk({}, "stop", USAGE))),
    "repeat-line": ("mock", "m", reasoning(*([LINE] * 14), after=[chunk({"content": "답"})])),
    "repeat-line-11": ("mock", "m", reasoning(*([LINE] * 11), after=[chunk({"content": "답"})])),
    "repeat-no-newline": ("mock", "m", reasoning(LINE * 11 + LINE.strip(), after=[chunk({"content": "답"})])),
    "repeat-ngram": ("mock", "m", reasoning("go on " * 70, after=[chunk({"content": "답"})])),
    "repeat-then-tool": ("mock", "m", reasoning(*([LINE] * 13), after=[chunk(tool_delta("call_t", "read", "{\"path\":")), chunk(tool_delta(None, None, "\"nope3.txt\"}"))], finish="tool_calls")),
    "repeat-drain-cut": ("mock", "m", reasoning(*([LINE] * 13), after=[chunk({"content": f"t{i} "}) for i in range(80)])),
    "repeat-drain-cut-slow": ("mock", "m", reasoning(*([LINE] * 13), after=[chunk({"content": f"t{i} "}) for i in range(80)])),
    "repeat-text-channel": ("mock", "m", texts(*([LINE] * 14))),
    # 원본 iterateWithNetworkErrorRetry: 내용 전 network_error면 2초 뒤 새 요청, 내용 뒤면 그대로 오류.
    "network-error-retry": ("mock", "m", sse(chunk({"role": "assistant", "content": ""}), chunk({}, "network_error"), chunk({"content": "뒤"}))),
    "network-error-usage-only": ("mock", "m", sse(chunk({}, None, USAGE), chunk({}, "network_error", USAGE))),
    "network-error-after-text": ("mock", "m", texts("앞", finish="network_error")),
    "network-error-after-reasoning": ("mock", "m", reasoning("생각", finish="network_error")),
    "network-error-after-tool": ("mock", "m", sse(chunk(tool_delta("call_n", "read", "{\"path\":\"x\"}")), chunk({}, "network_error"))),
    # 원본 strictFallbackErrorMessage: strict 탓 거절 뒤 strict 없이 다시 보내 성공해도 첫 거절 문구가 errorMessage로 남는다.
    "strict-reject": ("mock", "m", (400, b'{"error":{"message":"Invalid schema for function: strict mode requires additionalProperties false","type":"invalid_request_error"}}')),
    "strict-grammar-openrouter": ("openrouter", "anthropic/claude-sonnet-4.5", (400, b'{"error":{"message":"The compiled grammar is too large","type":"invalid_request_error"}}')),
}
# 걸린 뒤 창이 다 차기 전에 응답 전체가 이미 받아져 있으면 원본은 끊지 못하고 끝까지 처리한다(repeat-drain-cut).
SLOW = {"repeat-drain-cut-slow"}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"object":"list","data":[]}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", "0")))
        STATE["requests"] += 1
        data = CASES[STATE["case"]][2] if STATE["requests"] == 1 else DONE
        if STATE["requests"] == 1 and STATE["case"] in SLOW:
            # 청크를 하나씩 10ms 간격으로 흘려 네트워크 읽기 한 번에 SSE 이벤트 하나가 오게 한다(걸린 뒤 창이 실제로 스트림을 끊는지 본다).
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            try:
                for part in data.split(b"\n\n"):
                    if not part:
                        continue
                    piece = part + b"\n\n"
                    self.wfile.write(b"%x\r\n%s\r\n" % (len(piece), piece))
                    self.wfile.flush()
                    time.sleep(0.01)
                self.wfile.write(b"0\r\n\r\n")
            except (BrokenPipeError, ConnectionResetError):
                pass
            self.close_connection = True
            return
        if isinstance(data, tuple):
            status, data = data
            self.send_response(status)
            self.send_header("content-type", "application/json")
        else:
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = """providers:
  {prov}:
    baseUrl: http://127.0.0.1:{port}/v1
    apiKey: sk-mock
    api: openai-completions
    auth: apiKey
    models:
    - id: {mid}
      name: {mid}
      reasoning: true
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
"""

CALL_ID = re.compile(r"call_[0-9a-f]{24}")


DUMP = re.compile(r"http-400-requests/[0-9a-z-]+\.json")


def run(binary, label, case):
    prov, mid, _ = CASES[case]
    base = f"/tmp/cfilt-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, mid=mid))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, requests=0)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", f"{prov}/{mid}", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    events, finals = [], []
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(DUMP.sub("http-400-requests/X.json", CALL_ID.sub("call_X", line)).replace(base, "BASE"))
        except ValueError:
            continue
        if ev.get("type") == "message_update":
            a = ev.get("assistantMessageEvent") or {}
            events.append([a.get("type"), a.get("contentIndex"), a.get("delta"), a.get("content"), (a.get("toolCall") or {}).get("arguments")])
        if ev.get("type") == "message_end" and ev.get("message", {}).get("role") == "assistant":
            m = ev["message"]
            finals.append({"content": m.get("content"), "stopReason": m.get("stopReason"), "errorMessage": m.get("errorMessage"), "errorCode": m.get("errorCode"), "ttft": "ttft" in m, "transportFailure": m.get("transportFailure")})
    return {"exit": p.returncode, "events": events, "finals": finals, "requests": STATE["requests"]}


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
