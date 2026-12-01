#!/usr/bin/env python3
"""OpenAI 원격 압축(`/responses/compact`)과 `compaction.remoteEndpoint` 동등성 대조.

모의 OpenAI 서버가 Responses SSE와 `/responses/compact`(JSON)를 둘 다 받는다. 요청(경로·헤더·본문)을
통째로 잡아 기록하고, 세션 파일의 `preserveData.openaiRemoteCompaction`과 다음 요청의 `providerPayload`
재생(`openaiResponsesHistory` 항목이 본문 input에 그대로 나타남)을 견준다.

장면(`--scenario`, `GJC_RC_SCENARIO` 기본 resume):
- resume: 한 프롬프트 안에서 압축 한 번 + 둘째 프롬프트의 재생 요청.
- history: 프롬프트 셋. 두 번째 압축의 입력에는 앞선 `replacementHistory`가 앞에 얹힌다.
- fail: `/responses/compact`가 503 → 로컬 요약으로 돌아간다(세션 엔트리에 원격 몫 없음).
- disabled: `compaction.remoteEnabled: false` → compact 요청이 아예 없다.
- endpoint: `compaction.remoteEndpoint`가 붙는다(이력 요약을 `/remote`에서 받는다. `/responses` 요약은 나가지 않는다).
- codex: 공급자 `openai-codex`(`--provider` 대신 장면 자체가 바꾼다).

쓰는 출력(각 실행 폴더): requests.json(경로·헤더·본문), session.json, stdout.txt, stderr.txt, exit.txt.
`--compare <원본 폴더> <재구현 폴더>`로 정규화해 견준다.
"""
import base64
import glob
import json
import os
import re
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("GJC_RC_PORT", "19183"))
SCENARIO = os.environ.get("GJC_RC_SCENARIO", "resume")
PROVIDER = os.environ.get("GJC_RC_PROVIDER", "openai")  # openai | openai-codex

# 사용량만 임계를 넘기는 흐름(compaction_probe의 resume·history와 같은 자리수).
RESUME_TURNS = [
    (("read", {"path": "big.txt:1-300"}), 2000),
    (("read", {"path": "big.txt:301-600"}), 9000),
    (("read", {"path": "big.txt:601-900"}), 16000),
    (("read", {"path": "big.txt:901-1200"}), 23000),
    (("bash", {"command": "echo after"}), 12000),
    (None, 12500),
    (("bash", {"command": "echo second"}), 1000),
    (None, 1200),
]
HISTORY_TURNS = [
    (("read", {"path": "big.txt:1-300"}), 2000),
    (("read", {"path": "big.txt:301-600"}), 9000),
    (("read", {"path": "big.txt:601-900"}), 16000),
    (("read", {"path": "big.txt:901-1200"}), 23000),
    (("bash", {"command": "echo after"}), 12000),
    (None, 12500),
    (("read", {"path": "big.txt:1201-1500"}), 6000),
    (("read", {"path": "big.txt:1501-1800"}), 12000),
    (("read", {"path": "big.txt:1801-2100"}), 18000),
    (("read", {"path": "big.txt:301-450"}), 24000),
    (("read", {"path": "big.txt:451-600"}), 29000),
    (("bash", {"command": "echo third"}), 8000),
    (None, 8500),
    (("read", {"path": "big.txt:601-750"}), 3000),
    (("read", {"path": "big.txt:751-900"}), 11000),
    (("read", {"path": "big.txt:901-1050"}), 19000),
    (("read", {"path": "big.txt:1051-1200"}), 26000),
    (("bash", {"command": "echo fourth"}), 4000),
    (None, 4500),
]
SCENARIOS = {
    "resume": {"turns": RESUME_TURNS, "prompts": ["first task", "second task"]},
    "history": {"turns": HISTORY_TURNS, "prompts": ["first task", "second task", "third task"]},
    "fail": {"turns": RESUME_TURNS, "prompts": ["first task", "second task"], "fail_compact": True},
    "disabled": {"turns": RESUME_TURNS, "prompts": ["first task", "second task"], "config": "compaction:\n  remoteEnabled: false\n"},
    "endpoint": {"turns": RESUME_TURNS, "prompts": ["first task", "second task"], "remote_endpoint": True},
}
WINDOW = int(os.environ.get("GJC_RC_WINDOW", "40000"))
TAG = f"{SCENARIO}-{PROVIDER}"
D = os.environ.get("GJC_RC_DIR", f"/tmp/rc286/{TAG}")
WORK = D + "/work"
OUT = sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] != "--compare" else D + "/out"

spec = SCENARIOS[SCENARIO]
TURNS = spec["turns"]
state = {"turn": 0, "compacts": 0, "requests": [], "lock": threading.Lock()}


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def responses_answer(body, n):
    """`responses_answer`의 짧은 갈래: function_call 또는 "all done" 메시지."""
    rid = f"resp_{n}"
    shell = {"id": rid, "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}
    ev = [{"type": "response.created", "response": shell}, {"type": "response.in_progress", "response": shell}]
    call, tokens = TURNS[min(n, len(TURNS) - 1)]
    if call is None or n >= len(TURNS):
        item = {"type": "message", "id": f"msg_{n:02d}", "role": "assistant", "status": "in_progress", "content": []}
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        ev.append({"type": "response.content_part.added", "item_id": item["id"], "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})
        for part in ("all ", "done"):
            ev.append({"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0, "content_index": 0, "delta": part})
        ev.append({"type": "response.output_text.done", "item_id": item["id"], "output_index": 0, "content_index": 0, "text": "all done"})
        part = {"type": "output_text", "text": "all done", "annotations": []}
        ev.append({"type": "response.content_part.done", "item_id": item["id"], "output_index": 0, "content_index": 0, "part": part})
        full = dict(item, status="completed", content=[part])
    else:
        name, args = call
        args = json.dumps(args, ensure_ascii=False)
        item = {"type": "function_call", "id": f"fc_{n:02d}", "call_id": f"call_{n:02d}", "name": name, "arguments": "", "status": "in_progress"}
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        cut = max(1, len(args) // 2)
        for part in (args[:cut], args[cut:]):
            ev.append({"type": "response.function_call_arguments.delta", "item_id": item["id"], "output_index": 0, "delta": part})
        ev.append({"type": "response.function_call_arguments.done", "item_id": item["id"], "output_index": 0, "arguments": args})
        full = dict(item, arguments=args, status="completed")
    ev.append({"type": "response.output_item.done", "output_index": 0, "item": full})
    usage = {"input_tokens": tokens, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": tokens + 20}
    ev.append({"type": "response.completed", "response": dict(shell, status="completed", output=[full], usage=usage)})
    return sse(ev)


def summary_answer(k):
    rid = f"resp_sum_{k}"
    shell = {"id": rid, "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}
    ev = [{"type": "response.created", "response": shell}, {"type": "response.in_progress", "response": shell}]
    text = f"## Goal\nprobe summary {k}\n\n## Progress\n- ran probe commands"
    item = {"type": "message", "id": f"msg_sum_{k}", "role": "assistant", "status": "in_progress", "content": []}
    ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
    ev.append({"type": "response.content_part.added", "item_id": item["id"], "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})
    ev.append({"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0, "content_index": 0, "delta": text})
    ev.append({"type": "response.output_text.done", "item_id": item["id"], "output_index": 0, "content_index": 0, "text": text})
    part = {"type": "output_text", "text": text, "annotations": []}
    ev.append({"type": "response.content_part.done", "item_id": item["id"], "output_index": 0, "content_index": 0, "part": part})
    full = dict(item, status="completed", content=[part])
    ev.append({"type": "response.output_item.done", "output_index": 0, "item": full})
    usage = {"input_tokens": 500, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 40, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 540}
    ev.append({"type": "response.completed", "response": dict(shell, status="completed", output=[full], usage=usage)})
    return sse(ev)


def compact_answer(body):
    """`/responses/compact`: 살아 보이는 항목(첫 사용자 메시지)과 `compaction` 항목을 돌려준다."""
    items = [i for i in body.get("input", []) if isinstance(i, dict)]
    kept = []
    for i in items:
        if i.get("type") == "message" and i.get("role") == "user":
            kept.append(i)
            break
    n = state["compacts"]
    state["compacts"] += 1
    return json.dumps({"output": kept + [{"type": "compaction", "encrypted_content": f"enc-{n}"}]}, ensure_ascii=False)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data, headers=None):
        if isinstance(data, str):
            data = data.encode()
        self.send_response(code)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"_raw": raw.decode("utf-8", "replace")}
        path = self.path.split("?")[0]
        state["requests"].append({"method": "POST", "path": path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body})
        if path.endswith("/responses/compact"):
            if spec.get("fail_compact"):
                return self.reply(503, "application/json", b'{"error":{"message":"mock compact down"}}')
            return self.reply(200, "application/json", compact_answer(body))
        if path.endswith("/remote"):
            return self.reply(200, "application/json", b'{"summary":"remote endpoint summary\\n\\n## Files\\n- remote"}')
        if not path.endswith("/responses"):
            return self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no such route"}}')
        # 도구가 없는 요청은 요약 요청으로 본다(에이전트 턴은 늘 도구를 싣는다).
        if not body.get("tools"):
            k = sum(1 for r in state["requests"] if r["path"].endswith("/responses") and not (r["body"] or {}).get("tools"))
            return self.reply(200, "text/event-stream", summary_answer(k))
        with state["lock"]:
            n = state["turn"]
            state["turn"] += 1
        self.reply(200, "text/event-stream", responses_answer(body, n))


def fake_jwt():
    b64 = lambda o: base64.urlsafe_b64encode(json.dumps(o).encode()).decode().rstrip("=")
    return b64({"alg": "none"}) + "." + b64({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-mock-1"}}) + ".sig"


def run(out, binary):
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D])
    agent = D + "/agent"
    os.makedirs(agent)
    os.makedirs(WORK)
    os.makedirs(D + "/.gjc", exist_ok=True)
    if os.path.isdir("/root/.gjc/natives"):
        subprocess.run(["ln", "-s", "/root/.gjc/natives", D + "/.gjc/natives"], check=False)
    open(WORK + "/big.txt", "w", encoding="utf-8").write("".join(f"line {i:04d} " + "abcdefghij" * 6 + " 끝\n" for i in range(1, 2401)))
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    time.sleep(1.5)
    if PROVIDER == "openai-codex":
        base_url = f"http://127.0.0.1:{PORT}/backend-api"
        api = "openai-codex-responses"
        key = fake_jwt()
    else:
        base_url = f"http://127.0.0.1:{PORT}/v1"
        api = "openai-responses"
        key = "sk-mock"
    open(agent + "/models.yml", "w").write(
        f"providers:\n  {PROVIDER}:\n    baseUrl: {base_url}\n    apiKey: {key}\n    api: {api}\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        f"      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: {WINDOW}\n      maxTokens: 8000\n")
    if spec.get("config"):
        open(agent + "/config.yml", "w").write(spec["config"])
    env = {"PATH": os.environ["PATH"], "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    if spec.get("remote_endpoint"):
        # `remoteEndpoint`는 전역 설정에서만 읽는다(프로젝트 층에는 없다).
        os.makedirs(D + "/.gjc", exist_ok=True)
        open(D + "/.gjc/config.yml", "w").write(f"compaction:\n  remoteEndpoint: http://127.0.0.1:{PORT}/remote\n")
    argv = [binary, "-p", "--model", f"{PROVIDER}/m", "--mode", "json"] + spec.get("prompts", ["do the thing"])
    p = subprocess.run(argv, cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True))
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    json.dump(state["requests"], open(out + "/requests.json", "w"), ensure_ascii=False, indent=1)
    json.dump(rows, open(out + "/session.json", "w"), ensure_ascii=False, indent=1)
    open(out + "/stdout.txt", "wb").write(p.stdout)
    open(out + "/stderr.txt", "wb").write(p.stderr)
    open(out + "/exit.txt", "w").write(str(p.returncode))
    print(binary, "exit", p.returncode, "requests", len(state["requests"]), "compact", sum(1 for r in state["requests"] if r["path"].endswith("/responses/compact")), "files", len(files))


# ── 대조 정규화 ───────────────────────────────────────────────

VOLATILE_HEADERS = ("session_id", "x-client-request-id", "conversation_id", "prompt_cache_key", "date")
# 전송 계층 차이(원본은 Bun fetch·OpenAI SDK 헤더, 재구현은 reqwest): 대조에서 뺀다.
TRANSPORT_HEADERS = ("content-length", "host", "accept-encoding", "connection", "accept", "user-agent", "openai-client-user-agent")


def scrub(value):
    """문자열 안의 휘발 조각(작업 폴더·날짜·워크스페이스 나무·세션 id)을 가린다."""
    if isinstance(value, str):
        s = value
        s = s.replace(WORK, "<work>").replace(D, "<d>")
        s = re.sub(r"Today is \d{4}-\d\d-\d\d \(\w+\), the local time is \d\d:\d\d(?::\d\d)?[^.\n]*", "Today is <date>", s)
        s = re.sub(r"<system-reminder>\s*<workspace-tree>[\s\S]*?</system-reminder>", "<workspace-tree>", s)
        return s
    if isinstance(value, list):
        return [scrub(v) for v in value]
    if isinstance(value, dict):
        return {k: scrub(v) for k, v in value.items()}
    return value


def norm_requests(reqs):
    out = []
    for r in reqs:
        headers = {k: ("<v>" if k in VOLATILE_HEADERS else v) for k, v in r["headers"].items() if k not in TRANSPORT_HEADERS and not k.startswith("x-stainless-")}
        body = scrub(r["body"])
        if isinstance(body, dict) and "prompt_cache_key" in body:
            body["prompt_cache_key"] = "<v>"
        # 도구 스키마는 이 대조의 범위 밖(원본·재구현의 도구 서술이 애초에 다르다). 이름만 견준다.
        if isinstance(body, dict) and isinstance(body.get("tools"), list):
            body["tools"] = [t.get("name") if isinstance(t, dict) else t for t in body["tools"]]
        out.append({"path": r["path"], "headers": headers, "body": body})
    return out


def brief(m):
    if not isinstance(m, dict):
        return m
    out = {"role": m.get("role")}
    for k in ("stopReason", "errorMessage", "customType", "toolName", "isError", "usage"):
        if k in m:
            out[k] = m[k]
    c = m.get("content")
    out["content"] = scrub(c if isinstance(c, str) else [{k: v for k, v in b.items() if k not in ("thoughtSignature", "partialJson")} for b in (c or [])])
    if m.get("role") == "custom":
        out["content"] = "<volatile>"
    return out


def entry_order(rows):
    ids = [r["id"] for r in rows if r.get("type") == "message"]
    return {i: f"message#{n}" for n, i in enumerate(ids)}


def norm_session(rows):
    order = entry_order(rows)
    out = []
    for r in rows:
        t = r.get("type")
        if t == "session":
            continue
        if t == "compaction":
            c = {k: scrub(v) for k, v in r.items() if k not in ("id", "parentId", "timestamp")}
            c["firstKeptEntryId"] = order.get(r.get("firstKeptEntryId"), "?")
            c["parent"] = order.get(r.get("parentId"), "?")
            out.append(c)
        elif t == "message":
            out.append({"type": t, "message": brief(r.get("message"))})
        else:
            out.append({"type": t, "keys": sorted(k for k in r if k not in ("id", "parentId", "timestamp"))})
    return out


def norm_events(events, rows):
    order = entry_order(rows)
    attempts = {}
    out = []
    for e in events:
        e = dict(e)
        t = e.get("type")
        if t == "session":
            out.append({"type": t, "keys": sorted(e)})
            continue
        if t in ("message_update", "tool_execution_update"):
            continue
        if t == "message_start" and isinstance(e.get("message"), dict) and e["message"].get("role") == "assistant" and e["message"].get("stopReason") != "error":
            e["message"] = {"role": "assistant"}
        scope = e.pop("scope", None)
        if scope is not None:
            scope = {"attempt": attempts.setdefault(scope["attemptId"], len(attempts)), "generation": scope["generation"], "lineage": scope["lineage"]}
        if "message" in e:
            e["message"] = brief(e["message"])
        if "messages" in e:
            e["messages"] = [brief(m) for m in e["messages"]]
        if "toolResults" in e:
            e["toolResults"] = [brief(m) for m in e["toolResults"]]
        if t == "auto_compaction_end" and isinstance(e.get("result"), dict):
            e["result"] = dict(e["result"], firstKeptEntryId=order.get(e["result"].get("firstKeptEntryId"), "?"))
        if t in ("tool_execution_start", "tool_execution_end", "tool_execution_update"):
            e.pop("durationMs", None)
        if isinstance(e.get("error"), dict) and "message" in e["error"]:
            e["error"] = dict(e["error"], message=scrub(e["error"]["message"]))
        if "errorMessage" in e:
            e["errorMessage"] = scrub(e["errorMessage"])
        if t == "agent_end":
            e.pop("coverage", None)
            e.pop("telemetry", None)
        out.append({"scope": scope, **e})
    return out


def first_diff(a, b, path=""):
    if type(a) is not type(b):
        return f"{path}: 형 다름 {type(a).__name__} / {type(b).__name__}: {str(a)[:200]!r} / {str(b)[:200]!r}"
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a or k not in b:
                return f"{path}.{k}: 한쪽에만 있음 (원본 {k in a}, 재구현 {k in b}): {str(a.get(k, b.get(k)))[:200]!r}"
            d = first_diff(a[k], b[k], f"{path}.{k}")
            if d:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: 길이 {len(a)} / {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d:
                return d
        return None
    if a != b:
        if isinstance(a, str):
            n = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
            return f"{path}: 글 다름 @{n} (길이 {len(a)}/{len(b)}): {a[max(0, n - 60):n + 80]!r} / {b[max(0, n - 60):n + 80]!r}"
        return f"{path}: {a!r} / {b!r}"
    return None


def load(out):
    text = open(out + "/stdout.txt", encoding="utf-8").read()
    try:
        events = [json.loads(l) for l in text.splitlines() if l.strip()]
    except ValueError:
        events = [{"type": "text", "stdout": text}]
    return events, json.load(open(out + "/requests.json")), json.load(open(out + "/session.json")), open(out + "/exit.txt").read().strip()


def compare(orig, ours):
    eo, ro, so, xo = load(orig)
    en, rn, sn, xn = load(ours)
    bad = 0
    items = [
        ("exit", xo, xn),
        ("stderr", open(orig + "/stderr.txt", encoding="utf-8").read(), open(ours + "/stderr.txt", encoding="utf-8").read()),
        ("events", norm_events(eo, so), norm_events(en, sn)),
        ("requests", norm_requests(ro), norm_requests(rn)),
        ("session", norm_session(so), norm_session(sn)),
    ]
    for name, a, b in items:
        d = first_diff(a, b, name)
        n = len(a) if isinstance(a, list) else 1
        print(("다름  " if d else "같음  ") + f"{name} ({n}개)" + (f"\n      {d}" if d else ""))
        bad += bool(d)
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        sys.exit(compare(sys.argv[2], sys.argv[3]))
    run(sys.argv[1], sys.argv[2])
