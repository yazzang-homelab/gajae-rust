#!/usr/bin/env python3
"""3MB(1KB 델타 3000개) 응답 하나를 text/json 모드로 받아 시간과 최대 RSS를 잰다. 사용: big_response.py <binary> [timeout초]"""
import json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
binary = sys.argv[1]; limit = int(sys.argv[2]) if len(sys.argv) > 2 else 120
ch = lambda d, fin=None: "data: " + json.dumps({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": d, "finish_reason": fin}]}) + "\n\n"
data = ("".join(ch({"content": "x" * 1000 + "\n"}) for _ in range(3000)) + ch({}, "stop") + "data: [DONE]\n\n").encode()
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"])); self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
threading.Thread(target=ThreadingHTTPServer(("127.0.0.1", 18769), H).serve_forever, daemon=True).start()
d = "/tmp/gjc-big"; subprocess.run(["rm", "-rf", d]); os.makedirs(d + "/agent"); os.makedirs(d + "/work")
open(d + "/agent/models.yml", "w").write("providers:\n  mock:\n    baseUrl: http://127.0.0.1:18769/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": d + "/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
for mode in ([], ["--mode", "json"]):
    t = time.time()
    # json 모드는 델타마다 진행 중 메시지 전체를 싣기 때문에 출력이 수 GB가 된다. 바이트 수만 세고 버린다.
    p = subprocess.Popen(["/usr/bin/time", "-f", "maxrss_kb=%M", binary, "-p", "--no-session", "--model", "mock/m", *mode, "hi"], cwd=d + "/work", env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    n = 0; code = None
    while True:
        if time.time() - t > limit:
            subprocess.run(["pkill", "-KILL", "-P", str(p.pid)]); p.kill(); code = f"TIMEOUT>{limit}s"; break
        b = p.stdout.read1(1 << 20)
        if not b: break
        n += len(b)
    p.wait(); se = p.stderr.read()
    print(json.dumps({"mode": mode or ["text"], "exit": code if code else p.returncode, "sec": round(time.time() - t, 2), "stdout_bytes": n, "stderr_tail": se.decode(errors="replace")[-40:].strip()}, ensure_ascii=False))
