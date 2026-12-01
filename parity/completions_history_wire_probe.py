#!/usr/bin/env python3
"""Chat Completions 요청 본문 대조: 도구 호출 이력이 든 두 번째 요청(원본 vs gjcn).

첫 응답은 (추론 +) 도구 호출 `read`를 돌려주고, 도구 실행 뒤 두 번째 요청 본문을 비교한다.
공급자별 compat 특례(Kimi·DeepSeek·Mistral·OpenRouter Anthropic cache_control·라우팅·requiresAssistantAfterToolResult 등)를 본다.

알려진 차이: thinking-as-text(requiresThinkingAsText + 글 + 추론)는 원본이 `z.unshift is not a function`으로 요청 전에 실패한다.
gjcn은 추론 글을 앞 조각, 답 글을 뒤 조각으로 보낸다.

정규화: system·developer 메시지 내용은 `<sys>`, 도구 목록은 이름만, 도구 결과 내용은 앞 40자만 둔다.
"""
import json
import os
import shutil
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19341
STATE = {"case": None, "bodies": []}


def chunk(delta=None, finish=None, usage=None):
    c = {"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta or {}, "finish_reason": finish}]}
    if usage:
        c["usage"] = usage
    return c


def sse(*chunks):
    return b"".join(b"data: " + json.dumps(c, ensure_ascii=False).encode() + b"\n\n" for c in chunks) + b"data: [DONE]\n\n"


USAGE = {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
TOOL = chunk({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"nope.txt\"}"}}]})


def first(reasoning=None, text=None, field="reasoning_content"):
    parts = []
    if reasoning:
        parts.append(chunk({field: reasoning}))
    if text:
        parts.append(chunk({"content": text}))
    return sse(*parts, TOOL, chunk({}, "tool_calls", USAGE))


DONE = sse(chunk({"content": "done"}), chunk({}, "stop", USAGE))

# 이름: (공급자, 모델 id, baseUrl 경로 꼬리(호스트 흉내는 못 하므로 공급자 id로 고른다), 추론 모델?, compat(YAML 한 줄 dict), 첫 응답)
CASES = {
    "plain": ("mock", "m", False, None, first()),
    "plain-text": ("mock", "m", False, None, first(text="읽을게")),
    "plain-reasoning": ("mock", "m", True, None, first(reasoning="생각")),
    "kimi": ("mock", "kimi-k2-instruct", True, None, first(reasoning="생각")),
    "kimi-noreason": ("mock", "kimi-k2-instruct", False, None, first()),
    "deepseek-direct": ("deepseek", "deepseek-reasoner", True, None, first(reasoning="생각")),
    "deepseek-direct-noreason-block": ("deepseek", "deepseek-reasoner", True, None, first()),
    "deepseek-other": ("mock", "deepseek-v3", True, None, first(reasoning="생각")),
    "mistral": ("mistral", "devstral", False, None, first(text="읽을게")),
    "openrouter-anthropic": ("openrouter", "anthropic/claude-sonnet-4", True, None, first(text="읽을게")),
    "openrouter-other": ("openrouter", "openai/gpt-4o", False, None, first()),
    "after-tool-result": ("mock", "m", False, "{requiresAssistantAfterToolResult: true}", first()),
    "after-tool-result-text": ("mock", "m", False, "{requiresAssistantAfterToolResult: true}", first(text="읽을게")),
    "content-for-tools": ("mock", "m", False, "{requiresAssistantContentForToolCalls: true}", first()),
    "reasoning-for-tools": ("mock", "m", True, "{requiresReasoningContentForToolCalls: true}", first()),
    "reasoning-for-tools-field": ("mock", "m", True, "{requiresReasoningContentForToolCalls: true, reasoningContentField: reasoning}", first(reasoning="생각", field="reasoning_text")),
    "thinking-as-text": ("mock", "m", True, "{requiresThinkingAsText: true}", first(reasoning="생각", text="읽을게")),
    "thinking-as-text-notext": ("mock", "m", True, "{requiresThinkingAsText: true}", first(reasoning="생각")),
    "mistral-reasoning": ("mistral", "magistral", True, None, first(reasoning="생각")),
    "after-tool-result-reasoning": ("mock", "m", True, "{requiresAssistantAfterToolResult: true, requiresReasoningContentForToolCalls: true}", first(reasoning="생각")),
    "deepseek-synthetic-override": ("deepseek", "deepseek-reasoner", True, "{allowsSyntheticReasoningContentForToolCalls: true}", first()),
    "tool-result-name": ("mock", "m", False, "{requiresToolResultName: true}", first()),
    "mistral-ids": ("mock", "m", False, "{requiresMistralToolIds: true}", first()),
    "openrouter-routing": ("openrouter", "openai/gpt-4o", False, "{openRouterRouting: {only: [anthropic], allow_fallbacks: false}}", first()),
}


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
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        try:
            STATE["bodies"].append(json.loads(body))
        except ValueError:
            STATE["bodies"].append(None)
        data = CASES[STATE["case"]][4] if len(STATE["bodies"]) == 1 else DONE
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
      reasoning: {reasoning}
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 32000
{compat}"""


def normalize(body):
    if not isinstance(body, dict):
        return body
    b = dict(body)
    if "tools" in b:
        b["tools"] = sorted(t.get("function", {}).get("name") for t in b["tools"])
    msgs = []
    for m in b.get("messages", []):
        m = dict(m)
        if m.get("role") in ("system", "developer") and isinstance(m.get("content"), str):
            m["content"] = "<sys>"
        if m.get("role") == "tool" and isinstance(m.get("content"), str):
            m["content"] = m["content"][:40]
        if m.get("role") == "user" and isinstance(m.get("content"), str) and "<workspace-tree" in m["content"]:
            m["content"] = "<volatile>"
        if m.get("role") == "user" and isinstance(m.get("content"), list):
            m["content"] = [{**c, "text": "<volatile>"} if isinstance(c, dict) and "<workspace-tree" in str(c.get("text")) else c for c in m["content"]]
        msgs.append(m)
    b["messages"] = msgs
    return b


def run(binary, label, case):
    prov, mid, reasoning, compat, _ = CASES[case]
    base = f"/tmp/chwire-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    compat_line = f"      compat: {compat}\n" if compat else ""
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, mid=mid, reasoning="true" if reasoning else "false", compat=compat_line))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, bodies=[])
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    args = [binary, "-p", "--no-session", "--model", f"{prov}/{mid}"]
    if reasoning:
        args += ["--thinking", "high"]
    p = subprocess.run(args + ["hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    bodies = [normalize(b) for b in STATE["bodies"]]
    second = bodies[1] if len(bodies) > 1 else None
    first_keys = sorted(bodies[0].keys()) if bodies and isinstance(bodies[0], dict) else None
    return {"exit": p.returncode, "requests": len(bodies), "first_keys": first_keys, "second": second}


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
