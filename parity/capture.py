#!/usr/bin/env python3
"""동등성 대조: 같은 모의 프로바이더(openai-completions)에 원본과 재구현을 붙여 요청 본문을 통째로 잡아 비교한다.
사용: capture.py <out_dir> <binary> ; 시나리오: read 도구 1회 → bash 1회 → 최종 텍스트."""
import json, os, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
out, binary = sys.argv[1], sys.argv[2]; os.makedirs(out, exist_ok=True); reqs = []
CALLS = [("read", lambda t: {"path": t}), ("bash", lambda t: {"command": "printf 'a\\nb\\n'; echo err >&2; exit 3"}), ("read", lambda t: {"path": t + ":5-7"}), ("find", lambda t: {"paths": ["*.txt"]}), ("read", lambda t: {"path": "/nonexistent/x"}),
         ("search", lambda t: {"pattern": "line 29\\d", "paths": [t]}), ("edit", lambda t: {"input": "§data.txt\n≔5fr\nLINE FIVE"}), ("edit", lambda t: {"input": "§data.txt\n≔6zz\nx"}), ("read", lambda t: {"path": "data.txt:1-8"}),
         ("write", lambda t: {"path": "sub/new.txt", "content": "hello\n한글\n"}), ("bash", lambda t: {"command": "true"}), ("bash", lambda t: {"command": "echo hi; printf no-newline"}), ("read", lambda t: {"path": "."}), ("read", lambda t: {"path": "sub/new.txt:raw"}),
         ("nope", lambda t: {}), ("read", lambda t: {}), ("bash", lambda t: {"command": "sleep 5", "timeout": 1}), ("search", lambda t: {"pattern": "zzzz-none"}), ("find", lambda t: {"paths": ["**/*.rs"]})]
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        reqs.append({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
        n = sum(1 for m in body["messages"] if m["role"] == "tool")
        def chunk(delta, fin=None, usage=None):
            o = {"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}
            if usage: o["usage"] = usage
            return "data: " + json.dumps(o) + "\n\n"
        u = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
        if n < len(CALLS):
            name, mk = CALLS[n]
            parts = [chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n}", "type": "function", "function": {"name": name, "arguments": ""}}]}),
                     chunk({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(mk(TARGET))}}]}), chunk({}, "tool_calls", u)]
        else:
            parts = [chunk({"role": "assistant", "content": "all "}), chunk({"content": "done"}), chunk({}, "stop", u)]
        data = ("".join(parts) + "data: [DONE]\n\n").encode()
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
d = "/tmp/gjc-parity-fixed"; subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
TARGET = work + "/data.txt"; open(TARGET, "w").write("".join(f"line {i} 한글\n" for i in range(1, 301)))
srv = ThreadingHTTPServer(("127.0.0.1", 18766), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
open(agent + "/models.yml", "w").write("providers:\n  mock:\n    baseUrl: http://127.0.0.1:18766/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
mode = sys.argv[3:] or []
base = ["-p", "--model", "mock/m"] + ([] if os.environ.get("KEEP_SESSION") else ["--no-session"])
p = subprocess.run([binary, *base, *mode, "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
json.dump(reqs, open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
if os.environ.get("KEEP_SESSION"):
    subprocess.run(["rm", "-rf", out + "/agent"]); subprocess.run(["cp", "-r", agent, out + "/agent"])
print(binary, "exit", p.returncode, "requests", len(reqs), "stdout", len(p.stdout))
