#!/usr/bin/env python3
"""bash 출력 minimizer 탐침: 원본 `shellMinimizer`(기본 켜짐, pi-shell `minimizer/`)가 줄이는 명령을 원본과 재구현에 똑같이 시키고
세션 파일의 도구 결과(content·details·isError)를 견준다. 틀은 `brush_diff_probe.py`와 같다(모의 Anthropic 프로바이더 + `-p` 한 번).

사용: minimizer_probe.py <out_dir> <binary>                시나리오를 돌려 <out_dir>/results.json을 쓴다
      minimizer_probe.py --compare <orig_dir> <gjcn_dir>  두 결과를 견준다
환경: MIN_PROBE_PORT(기본 18773), MIN_PROBE_DIR(기본 /tmp/gjc-parity-minimizer). 정본(`parity/out/*`)은 건드리지 않는다.
"""
import glob, json, os, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("MIN_PROBE_PORT", "18773"))
D = os.environ.get("MIN_PROBE_DIR", "/tmp/gjc-parity-minimizer")
WORK = D + "/work"
PIDFILE = D + "/pid"


def B(command, **kw):
    return ("bash", {"command": command, **kw})


CALLS = [
    # git: 작업 트리 상태·이력·차이·브랜치(커밋 시각·작성자는 고정해 둔다)
    B("git status"), B("git status --short"), B("git log"), B("git log --oneline"), B("git log -p -1"), B("git diff"), B("git diff --stat"),
    B("git show HEAD"), B("git branch -a"), B("git stash list"), B("git log --graph --oneline --all"),
    # 목록·시스템
    B("ls -la nest/mk"), B("ls -la big"), B("find . -name '*.txt' | sort"), B("df -h / | head -c 0; echo df-skip"), B("tree big 2>/dev/null || echo no-tree"),
    # 빌드 도구 흉내(실제 도구가 없어도 출력 모양으로 감지되는지)
    B("make -C mk 2>&1"), B("printf 'Compiling foo v0.1.0\\n   Compiling bar v0.2.0\\nwarning: unused\\n    Finished dev [unoptimized] target(s) in 1.00s\\n'"),
    # 정의 파일(defs/*.toml) 필터
    B("du -a big | sort -k2"), B("ps -p 1 -o comm="), B("rsync -an big/ dest/"),
    # 큰 출력과 줄이지 않는 명령
    B("seq 1 3000"), B("echo plain"), B("git --no-pager log --oneline | cat"), B("GIT_PAGER=cat git log -3"),
]
only = [s for s in os.environ.get("MIN_PROBE_ONLY", "").split(",") if s]
if only:
    CALLS = [c for c in CALLS if any(o in c[1]["command"] for o in only)]


def fixtures():
    # 원본은 네이티브 모듈을 $HOME/.gjc/natives에서 찾는다.
    os.makedirs(D + "/.gjc", exist_ok=True)
    if not os.path.exists(D + "/.gjc/natives"):
        os.symlink("/root/.gjc/natives", D + "/.gjc/natives")
    os.makedirs(f"{WORK}/big", exist_ok=True)
    for i in range(60):
        open(f"{WORK}/big/file{i:02d}.txt", "w").write(f"x{i}\n")
    os.makedirs(f"{WORK}/mk", exist_ok=True)
    open(f"{WORK}/mk/Makefile", "w").write("all:\n\t@echo building\n\t@for i in 1 2 3 4 5; do echo step $$i; done\n")
    env = dict(os.environ, GIT_AUTHOR_NAME="probe", GIT_AUTHOR_EMAIL="p@x", GIT_COMMITTER_NAME="probe", GIT_COMMITTER_EMAIL="p@x",
               GIT_AUTHOR_DATE="2026-01-01T00:00:00Z", GIT_COMMITTER_DATE="2026-01-01T00:00:00Z", HOME=D)
    g = lambda *a: subprocess.run(["git", *a], cwd=WORK, env=env, check=True, capture_output=True)
    g("init", "-q", "-b", "main")
    for n in range(12):
        open(f"{WORK}/notes.txt", "a").write(f"line {n}\n" * 5)
        g("add", "-A")
        g("commit", "-q", "-m", f"commit number {n}\n\nbody {n}")
    g("branch", "feature")
    open(f"{WORK}/notes.txt", "a").write("changed\n" * 30)
    open(f"{WORK}/new.txt", "w").write("new\n")
    # `.gjc/`: 세션 상태 폴더가 첫 도구 호출 전에 생기는지는 gjcn에서 시점에 따라 갈린다(parity.md). 여기서는 minimizer만 본다.
    open(f"{WORK}/.gitignore", "w").write("big/\nmk/\nnest/\n.gjc/\n")
    os.makedirs(f"{WORK}/nest/mk", exist_ok=True)
    open(f"{WORK}/nest/mk/Makefile", "w").write("all:\n\t@echo nested\n")
    # `ls -la`가 보이는 시각을 두 실행에서 같게 둔다(`..`까지 고정되도록 한 단계 안쪽을 본다).
    for sub in ("big", "mk", "nest/mk", "nest"):
        for name in os.listdir(f"{WORK}/{sub}"):
            os.utime(f"{WORK}/{sub}/{name}", (1767225600, 1767225600))
        os.utime(f"{WORK}/{sub}", (1767225600, 1767225600))


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(body):
    n = sum(1 for m in body.get("messages", []) if isinstance(m.get("content"), list) for b in m["content"] if b.get("type") == "tool_result")
    ev = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if n < len(CALLS):
        name, args = CALLS[n]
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
        self.reply(200, "text/event-stream", answer(json.loads(raw)).encode())


def run(out, binary):
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D, PIDFILE]); agent = D + "/agent"; os.makedirs(agent); os.makedirs(WORK)
    fixtures()
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 2000000\n      maxTokens: 8000\n")
    env = {"PATH": os.environ["PATH"], "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--model", "mock/m", "do the thing"], cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=900)
    files = glob.glob(agent + "/sessions/**/*.jsonl", recursive=True)
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    got = [r["message"] for r in rows if r.get("type") == "message" and r["message"].get("role") == "toolResult"]
    results = [{"name": name, "args": args, "content": m.get("content"), "details": m.get("details"), "isError": m.get("isError")} for (name, args), m in zip(CALLS, got)]
    json.dump(results, open(out + "/results.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
    print(binary, "exit", p.returncode, "calls", len(CALLS), "results", len(got), "stdout", p.stdout[-40:])


def cut(v, n=300):
    s = json.dumps(v, ensure_ascii=False)
    return s if len(s) <= n else s[: n // 2] + f"…({len(s)}자)…" + s[-n // 2 :]


def compare(a_dir, b_dir):
    a = json.load(open(a_dir + "/results.json", encoding="utf-8")); b = json.load(open(b_dir + "/results.json", encoding="utf-8"))
    print(f"결과 수: 원본 {len(a)} / 재구현 {len(b)}")
    same = 0
    for i, (x, y) in enumerate(zip(a, b)):
        if all(x[k] == y[k] for k in ("content", "details", "isError")):
            same += 1
            continue
        print(f"## {i} {json.dumps(x['args'], ensure_ascii=False)}")
        for k in ("content", "details", "isError"):
            if x[k] != y[k]:
                print(f"  {k}\n    원본   {cut(x[k])}\n    재구현 {cut(y[k])}")
    print(f"요약: 같은 호출 {same} / 전체 {min(len(a), len(b))} (원본 {len(a)}, 재구현 {len(b)})")


if sys.argv[1] == "--compare":
    compare(sys.argv[2], sys.argv[3])
else:
    run(sys.argv[1], os.path.abspath(sys.argv[2]))
