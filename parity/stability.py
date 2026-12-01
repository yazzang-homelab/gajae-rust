#!/usr/bin/env python3
"""안정성 점검: 같은 고장 상황에서 원본과 재구현의 종료 코드·stderr·소요 시간을 나란히 잰다.
사용: stability.py <binary> <label>"""
import json, os, signal, socket, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
binary, label = sys.argv[1], sys.argv[2]; MODE = {"v": "ok"}; PORT = 18767; STREAMING = threading.Event()
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"])); m = MODE["v"]
        def send(code, data, ctype="text/event-stream"):
            self.send_response(code); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
        ch = lambda d, fin=None: "data: " + json.dumps({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": d, "finish_reason": fin}]}) + "\n\n"
        if m == "http400": return send(400, b'{"error":{"message":"bad request from mock","type":"invalid_request_error"}}', "application/json")
        if m == "overflow": return send(400, b'{"error":{"message":"This model\'s maximum context length is 200000 tokens. However, your messages resulted in 250000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}', "application/json")
        if m == "garbage": return send(200, b"data: {not json\n\ndata: [DONE]\n\n")
        if m == "empty": return send(200, (ch({"role": "assistant", "content": ""}) + ch({}, "stop") + "data: [DONE]\n\n").encode())
        if m == "cut":
            self.send_response(200); self.send_header("content-type", "text/event-stream"); self.end_headers(); self.wfile.write(ch({"role": "assistant", "content": "partial"}).encode()); self.wfile.flush(); self.connection.shutdown(socket.SHUT_RDWR); return
        if m == "slow":
            self.send_response(200); self.send_header("content-type", "text/event-stream"); self.end_headers(); STREAMING.set()
            try:
                for i in range(600): self.wfile.write(ch({"content": f"w{i} "}).encode()); self.wfile.flush(); time.sleep(0.05)
            except Exception: pass
            self.close_connection = True; return
        if m == "big": return send(200, ("".join(ch({"content": "x" * 1000 + "\n"}) for _ in range(3000)) + ch({}, "stop") + "data: [DONE]\n\n").encode())
        send(200, (ch({"role": "assistant", "content": "ok"}) + ch({}, "stop") + "data: [DONE]\n\n").encode())
threading.Thread(target=ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever, daemon=True).start()
d = f"/tmp/gjc-stab-{label}"; subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
def models(port): open(agent + "/models.yml", "w").write(f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n")
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
res = []
def run(name, mode, args=None, port=PORT, action=None, stdin=subprocess.DEVNULL, timeout=120):
    MODE["v"] = mode; models(port); STREAMING.clear(); t0 = time.time()
    p = subprocess.Popen([binary] + (args or ["-p", "--no-session", "--model", "mock/m", "hi"]), cwd=work, env=env, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if action: action(p)
    try: so, se = p.communicate(timeout=timeout); code = p.returncode
    except subprocess.TimeoutExpired: p.kill(); so, se = p.communicate(); code = "TIMEOUT"
    r = {"case": name, "exit": code, "sec": round(time.time() - t0, 2), "stdout_bytes": len(so), "stdout_tail": so.decode(errors="replace")[-80:], "stderr": se.decode(errors="replace")[-400:]}
    res.append(r); print(json.dumps(r, ensure_ascii=False)); return r
run("정상", "ok")
run("HTTP 400", "http400")
run("컨텍스트 초과(종료 78 기대)", "overflow")
run("깨진 SSE", "garbage")
run("빈 응답", "empty")
run("스트림 도중 끊김", "cut")
run("연결 거부", "ok", port=18799)
run("모델 없음", "ok", args=["-p", "--no-session", "--model", "nope/none", "hi"])
run("없는 @file", "ok", args=["-p", "--no-session", "--model", "mock/m", "@missing.txt", "hi"])
run("입력 없음(비TTY)", "ok", args=["--no-session", "--model", "mock/m"])
run("모르는 플래그", "ok", args=["-p", "--definitely-not-a-flag", "hi"])
run("3MB 응답", "big")
# 원본은 시작에 4초쯤 걸린다: 시각이 아니라 응답이 흐르기 시작한 뒤 1초에 보낸다(시작 도중 신호를 견주지 않게).
def sigint(p):
    STREAMING.wait(30); time.sleep(1.0); p.send_signal(signal.SIGINT)
run("SIGINT(스트리밍 중)", "slow", action=sigint, timeout=60)
def closepipe(p): time.sleep(6 if "gjc-real" in binary else 0.5); p.stdout.close()
MODE["v"] = "slow"; models(PORT); t0 = time.time()
p = subprocess.Popen([binary, "-p", "--no-session", "--mode", "json", "--model", "mock/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
closepipe(p)
try: p.wait(timeout=60); code = p.returncode
except subprocess.TimeoutExpired: p.kill(); code = "TIMEOUT"
r = {"case": "stdout 닫힘(EPIPE, json)", "exit": code, "sec": round(time.time() - t0, 2), "stderr": p.stderr.read().decode(errors="replace")[-300:]}; res.append(r); print(json.dumps(r, ensure_ascii=False))
json.dump(res, open(f"out/stability-{label}.json", "w"), ensure_ascii=False, indent=1)
