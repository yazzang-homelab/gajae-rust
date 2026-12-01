#!/usr/bin/env python3
"""전송 형식별 동등성 대조: 같은 모의 프로바이더에 원본과 재구현을 붙여 요청(경로·헤더·본문)을 통째로 잡는다.

`capture.py`(openai-completions)와 같은 19회 도구 호출 시나리오를 Anthropic Messages와 OpenAI Responses 형식으로 돌린다.
모의 프로바이더는 그 형식의 SSE로 답한다. 도구 결과를 몇 개 받았는지로 다음 도구 호출을 정한다.

사용: wire_oac.py <api> <out_dir> <binary> [추가 인자…]
  api: ollama-chat | azure-openai-responses | openai-codex-responses
  ollama-chat는 NDJSON(`/api/chat`), azure는 Responses SSE(`/openai/v1/responses?api-version=…`), codex는 ChatGPT 구독 OAuth(agent.db의 가짜 자격)다.
환경 변수:
  WIRE_THINKING=1  모델을 추론 모델로 등록하고, 답마다 생각 블록(Anthropic: thinking+signature, Responses: reasoning 항목)을 앞에 붙인다.
  KEEP_SESSION=1   세션을 남기고 agent 디렉터리를 <out_dir>/agent로 복사한다.
"""
import json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

api, out, binary = sys.argv[1], sys.argv[2], sys.argv[3]
if api not in ("ollama-chat", "azure-openai-responses", "openai-codex-responses"):
    sys.exit("api는 ollama-chat, azure-openai-responses, openai-codex-responses 중 하나")
RESP = api != "ollama-chat"
THINK = os.environ.get("WIRE_THINKING") == "1"
# WIRE_SCENARIO: 모든 POST에 같은 오류·변칙 응답을 준다. http<상태>[:본문 JSON], nodone(종결 청크 없이 끝), length(길이로 끝, 잘린 도구 호출), strargs(인자가 문자열인 도구 호출)
SCENARIO = os.environ.get("WIRE_SCENARIO", "")
PORT = {"ollama-chat": 18790, "azure-openai-responses": 18791, "openai-codex-responses": 18792}[api]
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


def ollama_answer(body):
    n = sum(1 for m in body.get("messages", []) if m.get("role") == "tool")
    lines = []
    if THINK:
        lines += [{"message": {"role": "assistant", "content": "", "thinking": f"생각 {n} 앞 "}}, {"message": {"role": "assistant", "content": "", "thinking": "뒤"}}]
    if n < len(CALLS):
        name, mk = CALLS[n]
        lines.append({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": name, "arguments": mk(TARGET)}}]}})
        reason = "stop"
    else:
        lines += [{"message": {"role": "assistant", "content": "all "}}, {"message": {"role": "assistant", "content": "done"}}]
        reason = "stop"
    lines.append({"model": "m", "done": True, "done_reason": reason, "message": {"role": "assistant", "content": ""}, "prompt_eval_count": 100, "eval_count": 20})
    return "".join(json.dumps(l, ensure_ascii=False) + "\n" for l in lines)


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
    if api == "ollama-chat":
        n = sum(1 for m in body.get("messages", []) if m.get("role") == "tool")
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
        want = "/api/chat" if api == "ollama-chat" else ("/codex/responses" if api == "openai-codex-responses" else "/responses")
        if not self.path.split("?")[0].endswith(want):
            data = b'{"error":{"type":"not_found_error","message":"mock: no such route"}}'
            self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        if SCENARIO.startswith("http"):
            status, _, text = SCENARIO[4:].partition(":")
            data = (text or '{"error":"boom"}').encode()
            hdr = {"retry-after": "0"} if status in ("429", "500", "502", "503") else {}
            self.send_response(int(status)); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data)))
            for k, v in hdr.items():
                self.send_header(k, v)
            self.end_headers(); self.wfile.write(data)
            return
        if SCENARIO and api == "ollama-chat" and (len([q for q in reqs if q["method"] == "POST"]) == 1 or SCENARIO not in ("length", "strargs")):
            msg = lambda **k: {"message": dict({"role": "assistant", "content": ""}, **k)}
            lines = {"nodone": [msg(content="부분")],
                     "length": [msg(content="앞"), msg(tool_calls=[{"function": {"name": "read", "arguments": "{\"path\": \"a"}}]), {"done": True, "done_reason": "length", "prompt_eval_count": 3, "eval_count": 4}],
                     "strargs": [msg(tool_calls=[{"function": {"name": "read", "arguments": "{\"path\": \"data.txt\"}"}}, {"function": {"name": "bash", "arguments": {"command": "true"}}}]), {"done": True, "prompt_eval_count": 3, "eval_count": 4}],
                     "badjson": [msg(content="x")]}[SCENARIO]
            data = ("".join(json.dumps(l, ensure_ascii=False) + "\n" for l in lines) + ("{oops\n" if SCENARIO == "badjson" else "")).encode()
            self.send_response(200); self.send_header("content-type", "application/x-ndjson"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        data = (ollama_answer(body) if api == "ollama-chat" else responses_answer(body)).encode()
        ctype = "application/x-ndjson" if api == "ollama-chat" else "text/event-stream"
        if listing_next(body):
            time.sleep(1.2)
        self.send_response(200); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


d = f"/tmp/gjc-parity-wire-{api}"
subprocess.run(["rm", "-rf", d]); agent = d + "/agent"; work = d + "/work"; os.makedirs(agent); os.makedirs(work)
TARGET = work + "/data.txt"
open(TARGET, "w").write("".join(f"line {i} 한글\n" for i in range(1, 301)))
# 시작이 빠른 쪽에서도 워크스페이스 트리에 크기·나이 칸이 나오게 수정 시각을 두 시간 전으로 돌린다.
os.utime(TARGET, (time.time() - 7200, time.time() - 7200))
srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
base_url = f"http://127.0.0.1:{PORT}" + {"ollama-chat": "", "azure-openai-responses": "/openai/v1", "openai-codex-responses": "/backend-api"}[api]
open(agent + "/models.yml", "w").write(
    f"providers:\n  mock:\n    baseUrl: {base_url}\n    apiKey: sk-mock\n    api: {api}\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
    f"      reasoning: {'true' if THINK else 'false'}\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n")
# WIRE_OAUTH=1(codex): 공급자 이름을 openai-codex로 하고 `agent.db`에 만료 안 된 가짜 OAuth 자격(JWT 액세스 토큰, 계정 id 포함)을 넣는다.
# 토큰 갱신(`agent.db` 쓰기)은 이 대조의 범위 밖이라 만료되지 않은 토큰으로 피한다.
PROV = "mock"
if os.environ.get("WIRE_OAUTH") == "1" and api == "openai-codex-responses":
    import base64, sqlite3
    PROV = "openai-codex"
    b64 = lambda o: base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
    jwt = b64({"alg": "none"}) + "." + b64({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-mock-1"}}) + ".sig"
    yml = open(agent + "/models.yml").read().replace("providers:\n  mock:", "providers:\n  openai-codex:").replace("    apiKey: sk-mock\n    api:", "    apiKeyEnv: WIRE_UNSET_KEY_ENV\n    api:").replace("auth: apiKey", "auth: oauth")
    open(agent + "/models.yml", "w").write(yml)
    con = sqlite3.connect(agent + "/agent.db")
    con.execute("CREATE TABLE IF NOT EXISTS auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT (unixepoch()), updated_at INTEGER NOT NULL DEFAULT (unixepoch()))")
    con.execute("INSERT INTO auth_credentials(provider,credential_type,data,identity_key) VALUES('openai-codex','oauth',?,?)", (json.dumps({"access": jwt, "refresh": "r-mock", "expires": int(time.time() * 1000) + 3600_000, "accountId": "acct-mock-1"}), "account:acct-mock-1"))
    con.commit(); con.close()
env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
mode = sys.argv[4:] or []
base = ["-p", "--model", PROV + "/m"] + ([] if os.environ.get("KEEP_SESSION") else ["--no-session"])
p = subprocess.run([binary, *base, *mode, "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
json.dump(reqs, open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
if os.environ.get("KEEP_SESSION"):
    subprocess.run(["rm", "-rf", out + "/agent"]); subprocess.run(["cp", "-r", agent, out + "/agent"])
print(binary, api, "exit", p.returncode, "requests", len(reqs), "stdout", len(p.stdout))
