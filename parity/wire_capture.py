#!/usr/bin/env python3
"""전송 형식별 동등성 대조: 같은 모의 프로바이더에 원본과 재구현을 붙여 요청(경로·헤더·본문)을 통째로 잡는다.

`capture.py`(openai-completions)와 같은 19회 도구 호출 시나리오를 Anthropic Messages와 OpenAI Responses 형식으로 돌린다.
모의 프로바이더는 그 형식의 SSE로 답한다. 도구 결과를 몇 개 받았는지로 다음 도구 호출을 정한다.

사용: wire_capture.py <api> <out_dir> <binary> [추가 인자…]
  api: anthropic-messages | openai-responses
환경 변수:
  WIRE_THINKING=1  모델을 추론 모델로 등록하고, 답마다 생각 블록(Anthropic: thinking+signature, Responses: reasoning 항목)을 앞에 붙인다.
  WIRE_OAUTH=1     `auth: apiKey`를 빼서 OAuth 끝점으로 등록한다.
  KEEP_SESSION=1   세션을 남기고 agent 디렉터리를 <out_dir>/agent로 복사한다.
"""
import json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

api, out, binary = sys.argv[1], sys.argv[2], sys.argv[3]
if api not in ("anthropic-messages", "openai-responses"):
    sys.exit("api는 anthropic-messages 또는 openai-responses")
THINK = os.environ.get("WIRE_THINKING") == "1"
# WIRE_OAUTH=1: `auth: apiKey`를 빼 사용자 끝점을 OAuth로 본다(Anthropic은 Claude Code 꾸밈: 도구 접두·청구 머리말·지시문).
OAUTH = os.environ.get("WIRE_OAUTH") == "1"
PORT = {"anthropic-messages": 18767, "openai-responses": 18768}[api]
os.makedirs(out, exist_ok=True)
reqs = []
CALLS = [("read", lambda t: {"path": t}), ("bash", lambda t: {"command": "printf 'a\\nb\\n'; echo err >&2; exit 3"}), ("read", lambda t: {"path": t + ":5-7"}), ("find", lambda t: {"paths": ["*.txt"]}), ("read", lambda t: {"path": "/nonexistent/x"}),
         ("search", lambda t: {"pattern": "line 29\\d", "paths": [t]}), ("edit", lambda t: {"input": "§data.txt\n≔5fr\nLINE FIVE"}), ("edit", lambda t: {"input": "§data.txt\n≔6zz\nx"}), ("read", lambda t: {"path": "data.txt:1-8"}),
         ("write", lambda t: {"path": "sub/new.txt", "content": "hello\n한글\n"}), ("bash", lambda t: {"command": "true"}), ("bash", lambda t: {"command": "echo hi; printf no-newline"}), ("read", lambda t: {"path": "."}), ("read", lambda t: {"path": "sub/new.txt:raw"}),
         ("nope", lambda t: {}), ("read", lambda t: {}), ("bash", lambda t: {"command": "sleep 5", "timeout": 1}), ("search", lambda t: {"pattern": "zzzz-none"}), ("find", lambda t: {"paths": ["**/*.rs"]})]


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def halves(text):
    """인자 JSON을 두 조각으로 나눈다(조각 이어 붙이기를 거치게)."""
    cut = max(1, len(text) // 2)
    return [text[:cut], text[cut:]]


def anthropic_answer(body):
    n = sum(1 for m in body.get("messages", []) if isinstance(m.get("content"), list) for b in m["content"] if b.get("type") == "tool_result")
    ev = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    idx = 0
    if THINK:
        ev += [{"type": "content_block_start", "index": idx, "content_block": {"type": "thinking", "thinking": "", "signature": ""}},
               {"type": "content_block_delta", "index": idx, "delta": {"type": "thinking_delta", "thinking": f"생각 {n} 앞 "}},
               {"type": "content_block_delta", "index": idx, "delta": {"type": "thinking_delta", "thinking": "뒤"}},
               {"type": "content_block_delta", "index": idx, "delta": {"type": "signature_delta", "signature": f"sig-{n}"}},
               {"type": "content_block_stop", "index": idx}]
        idx += 1
    if n < len(CALLS):
        name, mk = CALLS[n]
        ev.append({"type": "content_block_start", "index": idx, "content_block": {"type": "tool_use", "id": f"toolu_{n:02d}", "name": ("proxy_" + name) if OAUTH else name, "input": {}}})
        ev += [{"type": "content_block_delta", "index": idx, "delta": {"type": "input_json_delta", "partial_json": part}} for part in halves(json.dumps(mk(TARGET), ensure_ascii=False))]
        stop = "tool_use"
    else:
        ev.append({"type": "content_block_start", "index": idx, "content_block": {"type": "text", "text": ""}})
        ev += [{"type": "content_block_delta", "index": idx, "delta": {"type": "text_delta", "text": part}} for part in ("all ", "done")]
        stop = "end_turn"
    ev += [{"type": "content_block_stop", "index": idx},
           {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}},
           {"type": "message_stop"}]
    return sse(ev)


def responses_answer(body):
    items = body.get("input") if isinstance(body.get("input"), list) else []
    n = sum(1 for i in items if isinstance(i, dict) and i.get("type") == "function_call_output")
    rid = f"resp_{n}"
    shell = {"id": rid, "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}
    ev = [{"type": "response.created", "response": shell}, {"type": "response.in_progress", "response": shell}]
    done_items = []
    oi = 0
    if THINK:
        r = {"type": "reasoning", "id": f"rs_{n}", "summary": []}
        ev.append({"type": "response.output_item.added", "output_index": oi, "item": r})
        ev.append({"type": "response.reasoning_summary_part.added", "item_id": r["id"], "output_index": oi, "summary_index": 0, "part": {"type": "summary_text", "text": ""}})
        ev += [{"type": "response.reasoning_summary_text.delta", "item_id": r["id"], "output_index": oi, "summary_index": 0, "delta": part} for part in (f"생각 {n} 앞 ", "뒤")]
        text = f"생각 {n} 앞 뒤"
        ev.append({"type": "response.reasoning_summary_text.done", "item_id": r["id"], "output_index": oi, "summary_index": 0, "text": text})
        ev.append({"type": "response.reasoning_summary_part.done", "item_id": r["id"], "output_index": oi, "summary_index": 0, "part": {"type": "summary_text", "text": text}})
        full = {"type": "reasoning", "id": r["id"], "summary": [{"type": "summary_text", "text": text}], "encrypted_content": f"enc-{n}"}
        ev.append({"type": "response.output_item.done", "output_index": oi, "item": full})
        done_items.append(full)
        oi += 1
    if n < len(CALLS):
        name, mk = CALLS[n]
        args = json.dumps(mk(TARGET), ensure_ascii=False)
        item = {"type": "function_call", "id": f"fc_{n:02d}", "call_id": f"call_{n:02d}", "name": name, "arguments": "", "status": "in_progress"}
        ev.append({"type": "response.output_item.added", "output_index": oi, "item": item})
        ev += [{"type": "response.function_call_arguments.delta", "item_id": item["id"], "output_index": oi, "delta": part} for part in halves(args)]
        ev.append({"type": "response.function_call_arguments.done", "item_id": item["id"], "output_index": oi, "arguments": args})
        full = dict(item, arguments=args, status="completed")
    else:
        item = {"type": "message", "id": f"msg_{n:02d}", "role": "assistant", "status": "in_progress", "content": []}
        ev.append({"type": "response.output_item.added", "output_index": oi, "item": item})
        ev.append({"type": "response.content_part.added", "item_id": item["id"], "output_index": oi, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})
        ev += [{"type": "response.output_text.delta", "item_id": item["id"], "output_index": oi, "content_index": 0, "delta": part} for part in ("all ", "done")]
        ev.append({"type": "response.output_text.done", "item_id": item["id"], "output_index": oi, "content_index": 0, "text": "all done"})
        part = {"type": "output_text", "text": "all done", "annotations": []}
        ev.append({"type": "response.content_part.done", "item_id": item["id"], "output_index": oi, "content_index": 0, "part": part})
        full = dict(item, status="completed", content=[part])
    ev.append({"type": "response.output_item.done", "output_index": oi, "item": full})
    done_items.append(full)
    usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 120}
    ev.append({"type": "response.completed", "response": dict(shell, status="completed", output=done_items, usage=usage)})
    return sse(ev)


LISTING_AT = next(i for i, (name, mk) in enumerate(CALLS) if name == "read" and mk("") == {"path": "."})


def listing_next(body):
    """이 요청의 답이 디렉터리 읽기(`read .`)인가. 그 앞에서 1.2초 쉬어 방금 쓴 파일의 나이 칸이 양쪽 다 `just now`가 되게 한다
    (1초 안에 고친 항목은 원본도 재구현도 크기·나이 칸을 내지 않는다. 빠른 쪽만 칸이 비면 견줄 수 없다)."""
    if api == "anthropic-messages":
        n = sum(1 for m in body.get("messages", []) if isinstance(m.get("content"), list) for b in m["content"] if b.get("type") == "tool_result")
    else:
        items = body.get("input") if isinstance(body.get("input"), list) else []
        n = sum(1 for i in items if isinstance(i, dict) and i.get("type") == "function_call_output")
    return n == LISTING_AT


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        reqs.append({"method": "GET", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": None})
        data = b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}'
        self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"_raw": raw.decode("utf-8", "replace")}
        reqs.append({"method": "POST", "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
        want = "/messages" if api == "anthropic-messages" else "/responses"
        if not self.path.split("?")[0].endswith(want):
            data = b'{"error":{"type":"not_found_error","message":"mock: no such route"}}'
            self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        data = (anthropic_answer(body) if api == "anthropic-messages" else responses_answer(body)).encode()
        if listing_next(body):
            time.sleep(1.2)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


d = f"/tmp/gjc-parity-wire-{api}"
subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
TARGET = work + "/data.txt"
open(TARGET, "w").write("".join(f"line {i} 한글\n" for i in range(1, 301)))
# 시작이 빠른 쪽에서도 워크스페이스 트리에 크기·나이 칸이 나오게 수정 시각을 두 시간 전으로 돌린다.
os.utime(TARGET, (time.time() - 7200, time.time() - 7200))
srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
base_url = f"http://127.0.0.1:{PORT}" + ("" if api == "anthropic-messages" else "/v1")
open(agent + "/models.yml", "w").write(
    f"providers:\n  mock:\n    baseUrl: {base_url}\n    apiKey: sk-mock\n    api: {api}\n{"" if OAUTH else "    auth: apiKey\n"}    models:\n    - id: m\n      name: mock\n"
    f"      reasoning: {'true' if THINK else 'false'}\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n")
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
if OAUTH:
    # 배경 버전 갱신(배포 채널·npm 조회)이 끝나는 시점에 따라 요청마다 버전이 달라지지 않게 고정한다.
    env["GJC_CLAUDE_CODE_VERSION"] = "2.1.284"
mode = sys.argv[4:] or []
base = ["-p", "--model", "mock/m"] + ([] if os.environ.get("KEEP_SESSION") else ["--no-session"])
p = subprocess.run([binary, *base, *mode, "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
json.dump(reqs, open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
if os.environ.get("KEEP_SESSION"):
    subprocess.run(["rm", "-rf", out + "/agent"]); subprocess.run(["cp", "-r", agent, out + "/agent"])
print(binary, api, "exit", p.returncode, "requests", len(reqs), "stdout", len(p.stdout))
