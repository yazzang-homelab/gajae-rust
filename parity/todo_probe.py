#!/usr/bin/env python3
"""todo_write 도구: 원본과 gjcn이 같은 호출 순서에 같은 도구 결과(본문·details·isError)를 내는지 비교한다.

모의 Anthropic 서버가 장면의 호출 목록을 한 턴에 하나씩 tool_use로 내고, 끝나면 글로 답한다.
비교 대상: 세션 파일의 toolResult(content·details·isError)와 종료 코드.
사용: python3 -B parity/todo_probe.py [--only a,b] [-v]
"""
import time
import glob, json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19401

INIT = {"op": "init", "list": [{"phase": "준비", "items": ["읽기", "쓰기"]}, {"phase": "검사", "items": ["시험"]}]}

# 이름: todo_write 인자 목록(한 턴에 하나)
CASES = {
    "init": [{"ops": [INIT]}],
    "start-done": [{"ops": [INIT]}, {"ops": [{"op": "start", "task": "쓰기"}]}, {"ops": [{"op": "done", "task": "쓰기"}, {"op": "done", "phase": "검사"}]}],
    "done-alias": [{"ops": [INIT, {"op": "complete", "task": "읽기"}, {"op": "completed", "task": "쓰기"}]}],
    "drop-rm": [{"ops": [INIT, {"op": "drop", "task": "읽기"}, {"op": "rm", "phase": "검사"}]}, {"ops": [{"op": "rm"}]}],
    "append": [{"ops": [INIT, {"op": "append", "phase": "새", "items": ["가", "나"]}, {"op": "append", "phase": "준비", "items": ["다"]}]}],
    "append-dup": [{"ops": [INIT, {"op": "append", "phase": "준비", "items": ["읽기"]}]}],
    "note": [{"ops": [INIT, {"op": "note", "task": "읽기", "text": "이유  \n"}, {"op": "note", "task": "읽기", "text": "둘째"}]}],
    "note-empty": [{"ops": [INIT, {"op": "note", "task": "읽기", "text": "   "}]}],
    "note-nonstring": [{"ops": [INIT, {"op": "note", "task": "읽기", "text": 5}]}],
    "missing-task": [{"ops": [INIT, {"op": "start", "task": "없는 일"}]}],
    "id-task": [{"ops": [INIT, {"op": "done", "task": "task-2"}]}],
    "empty-list": [{"ops": [{"op": "done", "task": "읽기"}]}],
    "missing-phase": [{"ops": [INIT, {"op": "done", "phase": "없음"}]}],
    "content-synonym": [{"ops": [INIT, {"op": "start", "content": "시험"}]}],
    "unknown-op": [{"ops": [INIT, {"op": "finish", "task": "읽기"}]}],
    "unknown-key": [{"ops": [INIT, {"op": "start", "task": "읽기", "status": "x"}]}],
    "no-ops": [{"ops": []}],
    "ops-missing": [{}],
    "init-no-list": [{"ops": [{"op": "init"}]}],
    "append-no-items": [{"ops": [INIT, {"op": "append", "phase": "준비"}]}],
    "two-in-progress": [{"ops": [INIT, {"op": "start", "task": "읽기"}, {"op": "start", "task": "시험"}]}],
    "all-done": [{"ops": [INIT, {"op": "done"}]}],
    "intent-field": [{"_i": "할 일 만들기", "ops": [INIT]}],
    "carry-over": [{"ops": [INIT]}, {"ops": [{"op": "append", "phase": "검사", "items": ["검토"]}]}, {"ops": [{"op": "done", "phase": "준비"}]}],
}

STATE = {"case": None, "n": 0}


def ev(kind, body):
    return f"event: {kind}\ndata: {json.dumps(body, ensure_ascii=False)}\n\n"


def reply(i, args):
    out = [ev("message_start", {"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": {"input_tokens": 5, "output_tokens": 0}}})]
    if args is None:
        out += [ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "끝"}}),
                ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}})]
    else:
        out += [ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{i}", "name": "todo_write", "input": {}}}),
                ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(args, ensure_ascii=False)}}),
                ev("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}})]
    out.append(ev("message_stop", {"type": "message_stop"}))
    return "".join(out).encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        calls = CASES[STATE["case"]]
        i = STATE["n"]
        # 조사용: TODO_PROBE_DUMP 폴더에 요청 본문을 남긴다.
        dump = os.environ.get("TODO_PROBE_DUMP")
        if dump:
            os.makedirs(dump, exist_ok=True)
            open(f"{dump}/req{i}.json", "wb").write(body)
        STATE["n"] += 1
        # 시점 민감도 시험용: TODO_PROBE_DELAY_MS만큼 응답을 늦춘다(기본 0).
        delay = int(os.environ.get("TODO_PROBE_DELAY_MS", "0"))
        if delay:
            time.sleep(delay / 1000)
        data = reply(i, calls[i] if i < len(calls) else None)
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
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def tool_results(agent):
    files = glob.glob(f"{agent}/sessions/**/*.jsonl", recursive=True)
    out = []
    for f in files:
        for line in open(f, encoding="utf-8"):
            e = json.loads(line)
            m = e.get("message") or {}
            if e.get("type") == "message" and m.get("role") == "toolResult":
                out.append({k: m.get(k) for k in ("toolName", "content", "details", "isError")})
            elif e.get("type") == "custom" and e.get("customType", "").startswith("todo"):
                out.append({"custom": e.get("customType"), "data": e.get("data")})
    return out


def run(binary, label, case):
    base = f"/tmp/todo-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    STATE.update(case=case, n=0)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    args = [binary, "-p", "--model", "anth/claude-sonnet-4-5", "--tools", "todo_write", "hi"]
    p = subprocess.run(args, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    res = json.loads(re.sub(r"/tmp/todo-(orig|rust)", "/tmp/todo-X", json.dumps(tool_results(agent), ensure_ascii=False)))
    return {"exit": p.returncode, "requests": STATE["n"], "results": res, "stdout": p.stdout.decode(errors="replace")[-200:]}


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
