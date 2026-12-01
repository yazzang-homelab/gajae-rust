#!/usr/bin/env python3
"""내장 셸(brush) 차이 탐침: 시스템 bash와 내장 셸이 갈리는 명령을 같은 목록으로 원본과 재구현에 시키고, 세션 파일의 도구 결과를 견준다.

`tool_details.py`와 같은 틀(모의 Anthropic 프로바이더 + `-p` 한 번)이되 호출 목록이 brush 쪽이다: brush 내장 명령과 `set -o`, 배열·확장,
없는 명령 문구, 호출 사이에 이어지는 지속 셸(변수·함수), 셸 스냅샷(`$HOME/.bashrc`의 별칭·함수), 끝의 `| head` 걷어내기,
시간 초과 뒤 손자 프로세스 정리, 자기 신호.

사용: brush_diff_probe.py <out_dir> <binary>                       시나리오를 돌려 <out_dir>/results.json을 쓴다
      brush_diff_probe.py --compare <orig_dir> <gjcn_dir>         두 결과를 견준다(다른 호출마다 양쪽 값, 끝에 같은 호출 수/전체)
정본(`parity/out/*`)은 건드리지 않는다. 임시 파일은 `/tmp/brush-probe-*`, 작업 폴더는 `/tmp/gjc-parity-brush-diff`.
"""
import glob, json, os, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 18772
D = "/tmp/gjc-parity-brush-diff"
WORK = D + "/work"
PIDFILE = "/tmp/brush-probe-pid"


def B(command, **kw):
    return ("bash", {"command": command, **kw})


CALLS = [
    # brush 내장 명령과 셸 옵션
    B("type cd; type echo; type printf"), B("compgen -b | wc -l"), B("echo ${BASH_VERSINFO[0]}"), B("echo $BASH_VERSION | cut -c1-1"),
    B("set -o | grep -c ' on'"), B("set -o | grep -E '^(errexit|pipefail|noglob|posix)'"), B("shopt -p nullglob extglob globstar"),
    B("(set -o pipefail; false | true; echo $?)"), B("(set -e; false; echo after)"), B("(set -u; echo ${undefined_var}; echo after)"),
    B("echo $0; echo ${BASH_SOURCE[0]:-none}"), B("echo $-"), B("echo $SHELLOPTS | tr ':' '\\n' | sort | head -c 0; echo done"),
    # 배열·확장
    B("a=(1 2 3); echo ${#a[@]} ${a[1]} ${a[@]:1}"), B("declare -A m; m[x]=1; m[y]=2; echo ${m[x]} ${#m[@]}"), B("echo {1..3} {a,b}{1,2}"),
    B("v=hello; echo ${v^^} ${v:1:3} ${v/l/L} ${v//l/L} ${#v}"), B("echo ${unset:-def} ${unset:=set} $unset"), B("echo $((2**10)) $((7%3)) $((1<<4))"),
    B("echo $'a\\tb\\x41'"), B("shopt -s nullglob; echo nomatch*; shopt -u nullglob; echo nomatch*"), B("[[ abc =~ b(c) ]] && echo ${BASH_REMATCH[1]}"),
    B("echo $(echo nested $(echo deep))"), B("cat <<EOF\nline $((1+1))\nEOF"), B("printf '%s|%5.2f|%q\\n' a 3.14159 'x y'"), B("echo $RANDOM | grep -c '^[0-9]*$'"),
    B("f() { echo in-f $1; }; f arg; declare -f f | head -c 0; type -t f"), B("case abc in a*) echo glob;; esac"), B("for i in 1 2 3; do echo $i; done | paste -sd,"),
    B("echo $(( 10 / 0 ))"), B("x=$(false); echo $?"), B("echo \"${PIPESTATUS[@]}\"; true | false | true; echo ${PIPESTATUS[@]}"),
    B("mapfile -t lines < <(printf 'a\\nb\\n'); echo ${#lines[@]}"), B("read -r a b <<< 'one two'; echo $b"), B("echo $!"), B("sleep 0.2 & echo started; wait; echo waited"),
    B("trap 'echo bye' EXIT; echo hi"), B("exec echo via-exec"), B("ulimit -n | grep -c '^[0-9]*$'"), B("command -v nonexistent_cmd; echo $?"), B("hash -r; echo ok"),
    # 없는 명령·오류 문구
    B("nonexistent_cmd"), B("nonexistent_cmd; echo status=$?"), B("echo x | nonexistent_cmd"), B("cd /no/such/dir"), B("ls /no/such/dir"), B("echo ${"), B("if then fi"),
    B("source /no/such/file"), B("./no-such-script.sh"), B("kill -9 $$"), B("kill -s TERM 99999999"), B("wait 99999999"), B("exit 7"), B("false"),
    # 호출 사이에 이어지는 지속 셸(원본은 세션 키로 한 셸을 재사용한다)
    B("PERSIST_VAR=kept; export PERSIST_EXPORT=exp; pf() { echo fn-kept; }; alias pa='echo alias-kept'"), B("echo [$PERSIST_VAR] [$PERSIST_EXPORT]; pf"),
    B("shopt -s expand_aliases; pa"), B("cd many; echo moved"), B("pwd | sed 's#.*/##'"), B("set -o noclobber"), B("echo x > clobber.txt; echo y > clobber.txt; echo rc=$?; set +o noclobber; rm -f clobber.txt"),
    # 같은 셸 프로세스를 재사용하는가(런타임 pid가 호출 사이에 같은가)
    B("echo $$ > /tmp/brush-probe-rt; echo ok"), B("[ \"$(cat /tmp/brush-probe-rt)\" = \"$$\" ] && echo same-shell || echo new-shell; rm -f /tmp/brush-probe-rt"),
    # 셸 스냅샷($HOME/.bashrc의 별칭·함수·옵션)
    B("type snapfn; snapfn"), B("echo $SNAP_PATH_MARK"), B("alias | grep -c snapalias"),
    # 끝의 `| head`·`| tail`·`2>&1` 걷어내기(원본 `applyBashFixups`)
    B("seq 1 6 | head -2"), B("seq 1 6 | tail -n 2"), B("echo hi 2>&1"), B("seq 1 3 2>&1 | cat"), B("seq 1 5 | head -2; echo after"),
    # 환경·cwd·타임아웃
    B("echo $PAGER $GIT_PAGER $GIT_EDITOR $GJCCODE $CLAUDECODE"), B("echo $FOO", env={"FOO": "bar baz"}), B("pwd", cwd="many"), B("cd many && pwd"),
    B("sleep 5", timeout=1), B("echo before; sleep 5; echo after", timeout=1),
    # 시간 초과·취소 뒤 손자 정리: 자식이 pid를 파일에 적고 오래 잔다 → 다음 호출이 살아 있는지 본다
    B(f"sh -c 'echo $$ > {PIDFILE}; exec sleep 300' & wait", timeout=1),
    B(f"sleep 1; kill -0 $(cat {PIDFILE}) 2>/dev/null && echo alive || echo gone"),
    B(f"setsid sh -c 'echo $$ > {PIDFILE}; exec sleep 300' & sleep 5", timeout=1),
    B(f"sleep 1; kill -0 $(cat {PIDFILE}) 2>/dev/null && echo alive || echo gone; kill -KILL $(cat {PIDFILE}) 2>/dev/null; true"),
    # 자기 신호: 호스트는 산다
    B("kill -KILL $$"), B("kill -TERM $$"), B("echo after-signal"),
]
only = [s for s in os.environ.get("BRUSH_PROBE_ONLY", "").split(",") if s]
if only:
    CALLS = [c for c in CALLS if any(o in c[1]["command"] for o in only)]


def fixtures():
    os.makedirs(f"{WORK}/many", exist_ok=True)
    open(f"{WORK}/many/f1.txt", "w").write("x\n")
    open(f"{D}/.bashrc", "w").write("snapfn() { echo snap-fn-ok; }\nalias snapalias='echo snap-alias-ok'\nexport SNAP_PATH_MARK=from-rc\n")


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
