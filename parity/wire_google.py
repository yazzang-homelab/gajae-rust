#!/usr/bin/env python3
"""Google Gemini(`google-generative-ai`) 전송 형식 동등성 대조: `wire_capture.py`와 같은 19회 도구 호출 시나리오를
Gemini `streamGenerateContent?alt=sse` 모의 프로바이더에 원본과 재구현을 붙여 요청(경로·헤더·본문)을 통째로 잡는다.

사용: wire_google.py <out_dir> <binary> [추가 인자…]
환경 변수:
  WIRE_THINKING=1   모델을 추론 모델로 등록하고 답마다 생각 파트(thought:true + thoughtSignature)를 앞에 붙인다.
  WIRE_MODEL=<id>   모델 id(기본 gemini-2.5-flash). gemini-3-* 이면 thinking.mode=google-level로 등록한다.
  WIRE_ERROR=<상태> 첫 요청에 그 HTTP 상태와 Google 오류 JSON으로 답한다(오류 문구·덤프 대조).
  WIRE_ERROR_BODY=<본문> WIRE_ERROR의 응답 본문을 바꾼다.
  WIRE_SAFETY=1     첫 응답을 finishReason SAFETY로 끝낸다.
  WIRE_THINKING_LEVEL=<단계> 호출에 `--thinking <단계>`를 준다.
  KEEP_SESSION=1    세션을 남기고 agent 디렉터리를 <out_dir>/agent로 복사한다.
"""
import json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

out, binary = sys.argv[1], sys.argv[2]
THINK = os.environ.get("WIRE_THINKING") == "1"
MODEL = os.environ.get("WIRE_MODEL", "gemini-2.5-flash")
ERROR = os.environ.get("WIRE_ERROR")
SAFETY = os.environ.get("WIRE_SAFETY") == "1"
PORT = 18781
os.makedirs(out, exist_ok=True)
reqs = []
CALLS = [("read", lambda t: {"path": t}), ("bash", lambda t: {"command": "printf 'a\\nb\\n'; echo err >&2; exit 3"}), ("read", lambda t: {"path": t + ":5-7"}), ("find", lambda t: {"paths": ["*.txt"]}), ("read", lambda t: {"path": "/nonexistent/x"}),
         ("search", lambda t: {"pattern": "line 29\\d", "paths": [t]}), ("edit", lambda t: {"input": "§data.txt\n≔5fr\nLINE FIVE"}), ("edit", lambda t: {"input": "§data.txt\n≔6zz\nx"}), ("read", lambda t: {"path": "data.txt:1-8"}),
         ("write", lambda t: {"path": "sub/new.txt", "content": "hello\n한글\n"}), ("bash", lambda t: {"command": "true"}), ("bash", lambda t: {"command": "echo hi; printf no-newline"}), ("read", lambda t: {"path": "."}), ("read", lambda t: {"path": "sub/new.txt:raw"}),
         ("nope", lambda t: {}), ("read", lambda t: {}), ("bash", lambda t: {"command": "sleep 5", "timeout": 1}), ("search", lambda t: {"pattern": "zzzz-none"}), ("find", lambda t: {"paths": ["**/*.rs"]})]


def sse(chunks):
    return "".join(f"data: {json.dumps(c, ensure_ascii=False)}\r\n\r\n" for c in chunks)


def halves(text):
    cut = max(1, len(text) // 2)
    return [text[:cut], text[cut:]]


def answered(body):
    return sum(1 for c in body.get("contents", []) for p in c.get("parts", []) if "functionResponse" in p)


def gemini_answer(body):
    n = answered(body)
    chunks = []
    if THINK:
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": f"생각 {n} 앞 ", "thought": True}]}}]})
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": "뒤", "thought": True, "thoughtSignature": "QUJDRA=="}]}}]})
    usage = {"promptTokenCount": 100 + n, "cachedContentTokenCount": 10, "candidatesTokenCount": 20, "thoughtsTokenCount": 5 if THINK else 0, "totalTokenCount": 125 + n}
    if SAFETY:
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": "부분"}]}, "finishReason": "SAFETY"}], "usageMetadata": usage})
    elif n < len(CALLS):
        name, mk = CALLS[n]
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": f"호출 {n} "}]}}]})
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": name, "args": mk(TARGET)}, "thoughtSignature": "QUJD"}]}, "finishReason": "STOP"}], "usageMetadata": usage, "modelVersion": MODEL})
    else:
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": "all "}]}}]})
        chunks.append({"candidates": [{"content": {"role": "model", "parts": [{"text": "done", "thoughtSignature": "QUJDRA=="}]}, "finishReason": "STOP"}], "usageMetadata": usage})
    return sse(chunks)


LISTING_AT = next(i for i, (name, mk) in enumerate(CALLS) if name == "read" and mk("") == {"path": "."})


def listing_next(body):
    """이 요청의 답이 디렉터리 읽기(`read .`)인가. 그 앞에서 1.2초 쉬어 방금 쓴 파일의 나이 칸이 양쪽 다 `just now`가 되게 한다
    (1초 안에 고친 항목은 원본도 재구현도 크기·나이 칸을 내지 않는다. 빠른 쪽만 칸이 비면 견줄 수 없다)."""
    return answered(body) == LISTING_AT


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        reqs.append({"method": "GET", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": None})
        data = b'{"error":{"code":404,"message":"mock: no GET route","status":"NOT_FOUND"}}'
        self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"_raw": raw.decode("utf-8", "replace")}
        reqs.append({"method": "POST", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
        if ERROR and len(reqs) == 1:
            data = os.environ.get("WIRE_ERROR_BODY", json.dumps({"error": {"code": int(ERROR), "message": "mock google error", "status": "INVALID_ARGUMENT"}})).encode()
            self.send_response(int(ERROR)); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        if not self.path.split("?")[0].endswith(":streamGenerateContent"):
            data = b'{"error":{"code":404,"message":"mock: no such route","status":"NOT_FOUND"}}'
            self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        data = gemini_answer(body).encode()
        if listing_next(body):
            time.sleep(1.2)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


d = "/tmp/gjc-parity-wire-google"
subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
TARGET = work + "/data.txt"
open(TARGET, "w").write("".join(f"line {i} 한글\n" for i in range(1, 301)))
os.utime(TARGET, (time.time() - 7200, time.time() - 7200))
srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
thinking_yml = ""
if THINK:
    thinking_yml = "      thinking: {mode: google-level, minLevel: minimal, maxLevel: high}\n" if MODEL.startswith("gemini-3") else "      thinking: {mode: budget, minLevel: minimal, maxLevel: high}\n"
open(agent + "/models.yml", "w").write(
    f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1beta\n    apiKey: sk-mock\n    api: google-generative-ai\n    auth: apiKey\n    models:\n    - id: {MODEL}\n      name: mock\n"
    f"      reasoning: {'true' if THINK else 'false'}\n{thinking_yml}      input: [text]\n      cost: {{input: 1, output: 2, cacheRead: 0.5, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n")
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
mode = sys.argv[3:] or []
base = ["-p", "--model", f"mock/{MODEL}"] + ([] if os.environ.get("KEEP_SESSION") else ["--no-session"])
if os.environ.get("WIRE_THINKING_LEVEL"):
    base += ["--thinking", os.environ["WIRE_THINKING_LEVEL"]]
p = subprocess.run([binary, *base, *mode, "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
json.dump(reqs, open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
if os.environ.get("KEEP_SESSION"):
    subprocess.run(["rm", "-rf", out + "/agent"]); subprocess.run(["cp", "-r", agent, out + "/agent"])
print(binary, "google", "exit", p.returncode, "requests", len(reqs), "stdout", len(p.stdout))
