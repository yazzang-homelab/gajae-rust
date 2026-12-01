#!/usr/bin/env python3
"""edit 모드 대조: 모델 id 계열·환경 변수·설정으로 edit 모드가 갈릴 때 원본과 재구현을 같은 모의 프로바이더(anthropic-messages)에 붙여 비교한다.

시나리오마다 (모델 id, 환경 변수, config.yml, 시작 파일, 도구 호출 목록)을 정해 두 실행 파일을 각각 돌리고 다음을 견준다.
  1. 첫 요청의 도구 선언(edit·read·search·write의 설명과 스키마) — 모드마다 설명이 다르다.
  2. 도구 호출마다 결과(`content`·`details`·`isError`, 세션 파일 기준).
  3. 끝난 뒤 작업 디렉터리의 파일 목록과 내용.
작업 디렉터리의 절대 경로는 `<W>`로 바꿔 견준다.

사용: edit_mode_probe.py <out_dir> <원본 실행 파일> <재구현 실행 파일> [시나리오 이름 부분 문자열…]
환경 변수: PROBE_KEEP=1 이면 시나리오별 작업·세션 디렉터리를 <out_dir>/<이름>/<orig|gjcn>에 남긴다.
"""
import glob, json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 0  # 임시 포트: main()이 서버를 열며 실제 값을 채운다(다른 시험과 겹치지 않게)
ROOT = f"/tmp/gjc-parity-edit-mode-{os.getpid()}"

DATA = "".join(f"line {i}\n" for i in range(1, 21))
CODE = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n"
DUP = "foo\nbar\nfoo\nbaz\n"
FILES = {"data.txt": DATA, "code.rs": CODE, "dup.txt": DUP, "old.txt": "old one\nold two\n", "gone.txt": "bye\n", "move.txt": "move me\nsecond\n"}


def ap(*lines):
    return "\n".join(["*** Begin Patch", *lines, "*** End Patch"])


def replace_calls():
    return [
        ("read", {"path": "code.rs:1-4"}), ("read", {"path": "code.rs:1-3"}), ("search", {"pattern": "println", "paths": ["code.rs"]}),
        ("edit", {"path": "code.rs", "edits": [{"old_text": "let x = 1;", "new_text": "let x = 2;"}]}),
        ("edit", {"path": "code.rs", "edits": [{"old_text": "zzzzzzzz nothing here", "new_text": "q"}]}),
        ("edit", {"path": "dup.txt", "edits": [{"old_text": "foo", "new_text": "FOO"}]}),
        ("edit", {"path": "missing.txt", "edits": [{"old_text": "a", "new_text": "b"}]}),
        ("edit", {"path": "dup.txt", "edits": [{"old_text": "foo", "new_text": "FOO", "all": True}]}),
        ("edit", {"path": "data.txt", "edits": [{"old_text": "line 2\n", "new_text": "TWO\n"}, {"old_text": "nope nope nope", "new_text": "x"}]}),
        ("edit", {"path": "data.txt", "edits": [{"old_text": "line 3\n", "new_text": "THREE\n"}, {"old_text": "line 4\n", "new_text": "FOUR\n"}]}),
        ("write", {"path": "w.txt", "content": "w\n"}),
    ]


def apply_patch_calls():
    return [
        ("read", {"path": "code.rs:1-4"}), ("read", {"path": "code.rs:1-3"}), ("search", {"pattern": "println", "paths": ["code.rs"]}),
        ("edit", {"input": ap("*** Update File: code.rs", "@@", "-    let x = 1;", "+    let x = 2;")}),
        ("edit", {"input": ap("*** Update File: data.txt", "@@ line 4", " line 4", "-line 5", "+FIVE", " line 6")}),
        ("edit", {"input": ap("*** Update File: data.txt", "@@", "-no such line anywhere", "+x")}),
        ("edit", {"input": ap("*** Update File: dup.txt", "@@", "-foo", "+FOO")}),
        ("edit", {"input": ap("*** Update File: missing.txt", "@@", "-a", "+b")}),
        ("edit", {"input": ap("*** Add File: new/dir/a.txt", "+hello", "+world")}),
        ("edit", {"input": ap("*** Add File: old.txt", "+x")}),
        ("edit", {"input": ap("*** Delete File: gone.txt")}),
        ("edit", {"input": ap("*** Delete File: nothere.txt")}),
        ("edit", {"input": ap("*** Update File: move.txt", "*** Move to: moved/to.txt", "@@", "-move me", "+moved")}),
        ("edit", {"input": ap("*** Add File: m1.txt", "+one", "*** Update File: data.txt", "@@", "-line 10", "+TEN", "*** Delete File: old.txt")}),
        ("edit", {"input": ap("*** Add File: m2.txt", "+one", "*** Update File: data.txt", "@@", "-nonexistent", "+x", "*** Delete File: m1.txt")}),
        ("edit", {"input": "not a patch"}),
        ("edit", {"input": ap()}),
        ("edit", {"input": ap("*** Update File: data.txt")}),
        ("edit", {"input": ap("*** Frobnicate: x")}),
        ("write", {"path": "w.txt", "content": "w\n"}),
    ]


def patch_calls():
    return [
        ("read", {"path": "code.rs:1-4"}),
        ("edit", {"path": "code.rs", "edits": [{"op": "update", "diff": "@@\n-    let x = 1;\n+    let x = 2;\n"}]}),
        ("edit", {"path": "data.txt", "edits": [{"op": "update", "diff": "@@ line 4\n line 4\n-line 5\n+FIVE\n line 6\n"}]}),
        ("edit", {"path": "data.txt", "edits": [{"op": "update", "diff": "@@\n-no such line anywhere\n+x\n"}]}),
        ("edit", {"path": "dup.txt", "edits": [{"op": "update", "diff": "@@\n-foo\n+FOO\n"}]}),
        ("edit", {"path": "missing.txt", "edits": [{"op": "update", "diff": "@@\n-a\n+b\n"}]}),
        ("edit", {"path": "n/c.txt", "edits": [{"op": "create", "diff": "hi\nthere\n"}]}),
        ("edit", {"path": "gone.txt", "edits": [{"op": "delete"}]}),
        ("edit", {"path": "move.txt", "edits": [{"op": "update", "rename": "mv/x.txt", "diff": "@@\n-move me\n+moved\n"}]}),
        ("edit", {"path": "data.txt", "edits": [{"op": "update", "diff": "@@\n-line 11\n+ELEVEN\n"}, {"op": "update", "diff": "@@\n-zzz nope\n+x\n"}]}),
    ]


def hashline_calls():
    return [
        ("read", {"path": "code.rs:1-4"}), ("read", {"path": "code.rs:1-3"}), ("search", {"pattern": "println", "paths": ["code.rs"]}),
        ("edit", {"input": "§code.rs\n≔2sr\nx"}), ("write", {"path": "w.txt", "content": "w\n"}),
    ]


# (이름, 모델 id, 환경 변수, config.yml 본문, 호출 목록)
SCENARIOS = [
    ("claude-replace", "claude-sonnet-4", {}, "", replace_calls()),
    ("gpt-apply_patch", "gpt-5.4", {}, "", apply_patch_calls()),
    ("codex-apply_patch", "gpt-5.3-codex", {}, "", apply_patch_calls()[:6]),
    ("deepseek-replace", "deepseek-v3", {}, "", replace_calls()[:5]),
    ("qwen-replace", "qwen3-coder", {}, "", replace_calls()[:5]),
    ("glm-hashline", "glm-4.6", {}, "", hashline_calls()),
    ("kimi-hashline", "kimi-k2", {}, "", hashline_calls()[:3]),
    ("unknown-hashline", "mystery-1", {}, "", hashline_calls()),
    ("env-patch-on-claude", "claude-sonnet-4", {"GJC_EDIT_VARIANT": "patch"}, "", patch_calls()),
    ("env-apply_patch-on-glm", "glm-4.6", {"GJC_EDIT_VARIANT": "apply_patch"}, "", apply_patch_calls()[:9]),
    ("env-pi-hashline-on-claude", "claude-sonnet-4", {"PI_EDIT_VARIANT": "hashline"}, "", hashline_calls()),
    ("env-auto-on-gpt", "gpt-5.4", {"GJC_EDIT_VARIANT": "auto"}, "", apply_patch_calls()[:5]),
    ("env-invalid", "claude-sonnet-4", {"GJC_EDIT_VARIANT": "bogus"}, "", [("read", {"path": "code.rs:1-4"})]),
    ("setting-replace-on-glm", "glm-4.6", {}, "edit:\n  mode: replace\n", replace_calls()[:6]),
    ("setting-apply_patch-on-claude", "claude-sonnet-4", {}, "edit:\n  mode: apply_patch\n", apply_patch_calls()[:6]),
    ("setting-patch-on-gpt", "gpt-5.4", {}, "edit:\n  mode: patch\n", patch_calls()),
    ("setting-variants-on-claude", "claude-sonnet-4", {}, "edit:\n  modelVariants:\n    claude: hashline\n", hashline_calls()),
    ("setting-variants-beats-mode", "claude-sonnet-4", {}, "edit:\n  mode: replace\n  modelVariants:\n    sonnet: apply_patch\n", apply_patch_calls()[:6]),
    ("setting-variants-invalid", "claude-sonnet-4", {}, "edit:\n  modelVariants:\n    claude: bogus\n", [("read", {"path": "code.rs:1-4"})]),
    ("setting-readLineNumbers-replace", "claude-sonnet-4", {}, "readLineNumbers: true\n", replace_calls()[:3]),
    ("setting-readHashLines-off", "glm-4.6", {}, "readHashLines: false\n", hashline_calls()[:3]),
    # 버전 표지 없는 옛 설정은 `#migrateRawSettings`가 `atom`을 `hashline`으로 옮긴다.
    ("setting-legacy-atom-on-claude", "claude-sonnet-4", {}, "edit:\n  mode: atom\n", hashline_calls()[:3]),
    ("setting-legacy-atom-variant", "claude-sonnet-4", {}, "edit:\n  modelVariants:\n    claude: atom\n", hashline_calls()[:3]),
]


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


STATE = {"calls": [], "reqs": []}


def answer(body):
    n = sum(1 for m in body.get("messages", []) if isinstance(m.get("content"), list) for b in m["content"] if b.get("type") == "tool_result")
    calls = STATE["calls"]
    ev = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if n < len(calls):
        name, args = calls[n]
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{n:03d}", "name": name, "input": {}}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(args, ensure_ascii=False)}})
        stop = "tool_use"
    else:
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "all done"}})
        stop = "end_turn"
    ev += [{"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data):
        self.send_response(code); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/messages"):
            return self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no such route"}}')
        body = json.loads(raw)
        STATE["reqs"].append(body)
        self.reply(200, "text/event-stream", answer(body).encode())


def run_one(label, binary, scn, out):
    name, model, extra_env, config, calls = scn
    d = f"{ROOT}/{label}"
    subprocess.run(["rm", "-rf", d])
    agent, work = d + "/agent", d + "/work"
    os.makedirs(agent); os.makedirs(work)
    for f, text in FILES.items():
        open(f"{work}/{f}", "w", encoding="utf-8", newline="").write(text)
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: {model}\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 2000000\n      maxTokens: 8000\n")
    if config:
        open(agent + "/config.yml", "w").write(config)
    STATE["calls"], STATE["reqs"] = calls, []
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **extra_env}
    p = subprocess.run([binary, "-p", "--model", f"mock/{model}", "do the thing"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    rows = [json.loads(l) for f in glob.glob(agent + "/sessions/**/*.jsonl", recursive=True) for l in open(f, encoding="utf-8") if l.strip()]
    got = [r["message"] for r in rows if r.get("type") == "message" and r["message"].get("role") == "toolResult"]
    results = [{"name": c[0], "args": c[1], "content": m.get("content"), "details": m.get("details"), "isError": m.get("isError")} for c, m in zip(calls, got)]
    tools = {t["name"]: {"description": t.get("description"), "input_schema": t.get("input_schema")} for t in (STATE["reqs"][0].get("tools", []) if STATE["reqs"] else [])}
    system = STATE["reqs"][0].get("system") if STATE["reqs"] else None
    system = system if isinstance(system, str) else "\n".join(b.get("text", "") for b in (system or []))
    tree = {}
    for root, _, fs in os.walk(work):
        for f in fs:
            full = os.path.join(root, f)
            if os.path.relpath(full, work).startswith(".gjc"):
                continue
            tree[os.path.relpath(full, work)] = open(full, encoding="utf-8", errors="replace", newline="").read()
    rec = {"system": system, "tools": tools, "results": results, "tree": tree, "exit": p.returncode, "stderr": p.stderr.decode("utf-8", "replace").replace(d, "<D>")[-600:], "calls": len(calls), "got": len(got), "toolOrder": list(tools)}
    text = json.dumps(rec, ensure_ascii=False).replace(work, "<W>")
    rec = json.loads(text)
    os.makedirs(out, exist_ok=True)
    json.dump(rec, open(f"{out}/{label}.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    if os.environ.get("PROBE_KEEP"):
        shutil.rmtree(f"{out}/{label}.dir", ignore_errors=True)
        shutil.copytree(d, f"{out}/{label}.dir")
    return rec


def cut(v, n=360):
    s = json.dumps(v, ensure_ascii=False)
    return s if len(s) <= n else s[: n // 2] + f"…({len(s)}자)…" + s[-n // 2 :]


def walk(p, q, path, sink):
    if isinstance(p, dict) and isinstance(q, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", cut(q[k])))
            elif k not in q:
                sink.append((f"{path}/{k}", cut(p[k]), "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif p != q:
        sink.append((path, cut(p), cut(q)))


def compare(a, b, scn):
    """(다른 항목 수, 항목 수) — 같은 항목은 세지 않는다."""
    sink = []
    for key in ("system", "tools", "toolOrder", "tree", "exit", "calls", "got"):
        walk(a[key], b[key], key, sink)
    for i, (x, y) in enumerate(zip(a["results"], b["results"])):
        for key in ("content", "details", "isError"):
            if key == "details" and x["name"] == "read":
                continue  # read 상세는 모드와 무관한 기존 차이가 있다(구조 요약 등). 모드가 갈리는 것은 content다.
            walk(x[key], y[key], f"results[{i}:{x['name']}]/{key}", sink)
    if len(a["results"]) != len(b["results"]):
        sink.append(("results/len", len(a["results"]), len(b["results"])))
    return sink


def main():
    out, orig, gjcn = sys.argv[1], os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3])
    only = sys.argv[4:]
    global PORT
    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    PORT = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    total_diff, total_items = 0, 0
    for scn in SCENARIOS:
        if only and not any(o in scn[0] for o in only):
            continue
        a = run_one("orig", orig, scn, out + "/orig")
        b = run_one("gjcn", gjcn, scn, out + "/gjcn")
        sink = compare(a, b, scn)
        items = len(a["results"]) + 1
        total_items += items
        status = "일치" if not sink else f"다름 {len(sink)}건"
        print(f"## {scn[0]} [{scn[1]}] 도구호출 {a['got']}/{a['calls']} vs {b['got']}/{b['calls']} 종료 {a['exit']}/{b['exit']} → {status}")
        for path, p, q in sink[:12]:
            print(f"  {path}\n    원본   {p}\n    재구현 {q}")
        if len(sink) > 12:
            print(f"  … 외 {len(sink) - 12}건")
        total_diff += bool(sink)
    print(f"요약: 다른 시나리오 {total_diff} / {sum(1 for s in SCENARIOS if not only or any(o in s[0] for o in only))}")


main()
