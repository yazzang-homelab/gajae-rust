#!/usr/bin/env python3
"""OpenAI Responses 자유 형식(custom) `apply_patch` 대조: 내장 `openai` 프로바이더(모델 `gpt-5.4`, 카탈로그의 applyPatchToolType=freeform)를
모의 서버로 돌려 원본과 재구현의 요청을 견준다.

모의 서버는 첫 요청에 `custom_tool_call`(apply_patch, 갱신·추가·삭제·이름 바꾸기가 든 봉투)을 내고, 둘째 요청(도구 결과 포함)에 글로 답한다.
견주는 것: 첫 요청의 `tools`(custom 선언: name·description·format 문법)와 `tool_choice`, 둘째 요청의 `input`(되돌린 custom_tool_call과 custom_tool_call_output),
작업 폴더의 파일, 도구 결과 글.
사용: edit_freeform_probe.py <out_dir> <원본 실행 파일> <재구현 실행 파일>

주의: 재구현은 내장 프로바이더(`openai`)의 models.yml `baseUrl` 덮어쓰기를 카탈로그 모델에 적용하지 않아(실측: 모의 서버가 아니라
api.openai.com으로 간다) 재구현 실행은 FREEFORM_RUN_GJCN=1일 때만 한다. 기본은 원본의 요청만 잡아 <out_dir>/orig.json에 남기고,
재구현의 선언·되돌림 형식은 `gjc-ai`의 단위 시험(`freeform_*`)이 이 기록과 같은 값을 못 박는다.
"""
import json, os, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

out, ORIG, NEW = sys.argv[1], os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3])
ENVELOPE = "\n".join([
    "*** Begin Patch",
    "*** Update File: a.txt",
    "@@",
    "-one",
    "+ONE",
    "*** Add File: sub/b.txt",
    "+hello",
    "*** Delete File: gone.txt",
    "*** Update File: m.txt",
    "*** Move to: moved/m.txt",
    "@@",
    "-mv",
    "+MV",
    "*** End Patch",
])
FILES = {"a.txt": "one\ntwo\n", "gone.txt": "bye\n", "m.txt": "mv\n"}
reqs = []


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(body):
    items = body.get("input") if isinstance(body.get("input"), list) else []
    n = sum(1 for i in items if isinstance(i, dict) and i.get("type") in ("function_call_output", "custom_tool_call_output"))
    shell = {"id": f"resp_{n}", "object": "response", "created_at": 1, "model": "m", "status": "in_progress", "output": []}
    ev = [{"type": "response.created", "response": shell}, {"type": "response.in_progress", "response": shell}]
    if n == 0:
        item = {"type": "custom_tool_call", "id": "ctc_00", "call_id": "call_00", "name": "apply_patch", "input": "", "status": "in_progress"}
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        half = len(ENVELOPE) // 2
        for part in (ENVELOPE[:half], ENVELOPE[half:]):
            ev.append({"type": "response.custom_tool_call_input.delta", "item_id": "ctc_00", "output_index": 0, "delta": part})
        ev.append({"type": "response.custom_tool_call_input.done", "item_id": "ctc_00", "output_index": 0, "input": ENVELOPE})
        full = dict(item, input=ENVELOPE, status="completed")
    else:
        item = {"type": "message", "id": "msg_00", "role": "assistant", "status": "in_progress", "content": []}
        ev.append({"type": "response.output_item.added", "output_index": 0, "item": item})
        ev.append({"type": "response.content_part.added", "item_id": "msg_00", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})
        ev.append({"type": "response.output_text.delta", "item_id": "msg_00", "output_index": 0, "content_index": 0, "delta": "all done"})
        ev.append({"type": "response.output_text.done", "item_id": "msg_00", "output_index": 0, "content_index": 0, "text": "all done"})
        part = {"type": "output_text", "text": "all done", "annotations": []}
        ev.append({"type": "response.content_part.done", "item_id": "msg_00", "output_index": 0, "content_index": 0, "part": part})
        full = dict(item, status="completed", content=[part])
    ev.append({"type": "response.output_item.done", "output_index": 0, "item": full})
    usage = {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 120}
    ev.append({"type": "response.completed", "response": dict(shell, status="completed", output=[full], usage=usage)})
    return sse(ev)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data):
        self.send_response(code); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"message":"no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/responses"):
            return self.reply(404, "application/json", b'{"error":{"message":"no such route"}}')
        body = json.loads(raw)
        reqs.append(body)
        self.reply(200, "text/event-stream", answer(body).encode())


def run(label, binary, port):
    d = f"/tmp/gjc-freeform-{os.getpid()}/{label}"
    subprocess.run(["rm", "-rf", d])
    agent, work = d + "/agent", d + "/work"
    os.makedirs(agent); os.makedirs(work)
    for f, t in FILES.items():
        open(f"{work}/{f}", "w").write(t)
    open(agent + "/models.yml", "w").write(f"providers:\n  openai:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock\n")
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", "OPENAI_API_KEY": "sk-mock"}
    reqs.clear()
    p = subprocess.run([binary, "-p", "--model", "openai/gpt-5.4", "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    tools = {(t.get("name"), t.get("type")): t for t in (reqs[0].get("tools", []) if reqs else [])}
    tree = {}
    for root, _, fs in os.walk(work):
        for f in fs:
            full = os.path.join(root, f)
            if not os.path.relpath(full, work).startswith(".gjc"):
                tree[os.path.relpath(full, work)] = open(full).read()
    second = reqs[1] if len(reqs) > 1 else {}
    tail = [i for i in second.get("input", []) if i.get("type") in ("custom_tool_call", "custom_tool_call_output", "function_call", "function_call_output")]
    rec = {"exit": p.returncode, "stderr": p.stderr.decode("utf-8", "replace").replace(d, "<D>")[-400:], "requests": len(reqs),
           "tools": [{"key": list(k), "tool": v} for k, v in sorted(tools.items(), key=lambda kv: str(kv[0]))],
           "toolChoice": reqs[0].get("tool_choice") if reqs else None, "tail": tail, "tree": tree}
    return json.loads(json.dumps(rec).replace(work, "<W>").replace(d, "<D>"))


def diff(a, b, path, sink):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in dict.fromkeys(list(a) + list(b)):
            diff(a.get(k, "(없음)"), b.get(k, "(없음)"), f"{path}/{k}", sink)
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        for i, (x, y) in enumerate(zip(a, b)):
            diff(x, y, f"{path}[{i}]", sink)
    elif a != b:
        sink.append((path, json.dumps(a, ensure_ascii=False)[:300], json.dumps(b, ensure_ascii=False)[:300]))


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    os.makedirs(out, exist_ok=True)
    recs = {}
    runs = [("orig", ORIG)] + ([("gjcn", NEW)] if os.environ.get("FREEFORM_RUN_GJCN") == "1" else [])
    for label, binary in runs:
        recs[label] = run(label, binary, port)
        json.dump(recs[label], open(f"{out}/{label}.json", "w"), ensure_ascii=False, indent=1)
    if "gjcn" not in recs:
        print(f"원본만 실행: 요청 {recs['orig']['requests']}회, 도구 {[t['key'] for t in recs['orig']['tools']]}, 파일 {sorted(recs['orig']['tree'])} → {out}/orig.json")
        return
    sink = []
    diff(recs["orig"], recs["gjcn"], "", sink)
    print(f"요청 수 {recs['orig']['requests']}/{recs['gjcn']['requests']} 종료 {recs['orig']['exit']}/{recs['gjcn']['exit']} → {'일치' if not sink else f'다름 {len(sink)}건'}")
    for path, p, q in sink[:40]:
        print(f"  {path}\n    원본   {p}\n    재구현 {q}")
    sys.exit(1 if sink else 0)


main()
