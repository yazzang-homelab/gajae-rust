#!/usr/bin/env python3
"""Coordinator MCP(S1) 대조: 원본(`gjc-0.20.0`)과 gjcn을 같은 격리 HOME 구성으로 띄워 명령줄·stdio JSON-RPC·상태 트리를 견준다.

    coordinator_mcp_probe.py [--tag 태그] [--orig-runs 2] [--only 그룹 …] [--orig-only] [--detail]

그룹: cli, wire, catalog, reads-empty, reads-state, reads-live, gate, dotenv, session-id.
- 원본은 `--orig-runs`번 돌려 흔들리는 사례를 가려 `불안정`으로 빼고 견준다. 원본 출력은 `parity/out/coordinator/<태그>-orig<N>.json`에 남긴다.
- 모드마다 `HOME=/tmp/cmp-<태그>-<모드><N>`(씨앗 `/tmp/tbfollow` 복사), cwd=`$HOME/work`(git init). 운영 `/root/.gjc`는 건드리지 않는다.
- 그룹마다 상태 루트 `$HOME/coord-state/<그룹>`을 따로 쓰고 끝난 뒤 트리(경로·종류·모드·크기·JSON 내용)를 견준다.
- 웹훅·세션 id·sidecar 관련 환경 변수는 모두 지운다. 종료 때 자기 경로(`/tmp/cmp-<태그>-`) 프로세스만 정리한다.
- 운영 가드: 전후 broker.json의 pid·startedAt, `/root/.gjc` 파일 수·최대 mtime, 실제 저장소 cwd의 `.gjc/state/coordinator-mcp` 유무.
"""
import json, os, queue, re, shutil, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = os.environ.get("CMP_GJCN", f"{ROOT}/gjcn/target/debug/gjcn")
SEED = os.environ.get("CMP_SEED", "/tmp/tbfollow")
OPERATIONAL = "/root/.gjc/agent/sdk/broker.json"
OUT = f"{ROOT}/parity/out/coordinator"


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


TAG = arg("--tag", "p")
ORIG_RUNS = int(arg("--orig-runs", "2"))
ONLY = None
if "--only" in sys.argv:
    ONLY = []
    for a in sys.argv[sys.argv.index("--only") + 1:]:
        if a.startswith("--"):
            break
        ONLY.append(a)
ORIG_ONLY = "--orig-only" in sys.argv
PORT = 19600 + sum(TAG.encode()) % 300
PREFIX = f"/tmp/cmp-{TAG}-"


def want(group):
    return not ONLY or group in ONLY


# ───────── 명령줄 사례 ─────────
def cli_cases():
    cases = []
    for sub in ([], ["check"], ["tools"], ["doctor"]):
        cases.append((f"coordinator_{'_'.join(sub) or 'default'}", ["coordinator"] + sub, {}))
        cases.append((f"coordinator_{'_'.join(sub) or 'default'}_json", ["coordinator"] + sub + ["--json"], {}))
        cases.append((f"coordinator_{'_'.join(sub) or 'default'}_j", ["coordinator"] + sub + ["-j"], {}))
    for name, argv in (
        ("bogus", ["coordinator", "bogus"]), ("bogus_json", ["coordinator", "bogus", "--json"]),
        ("help", ["coordinator", "--help"]), ("help_short", ["coordinator", "-h"]),
        ("check_extra", ["coordinator", "check", "extra"]), ("bogus_flag", ["coordinator", "--bogus-flag"]),
        ("alias_check", ["coordinator-mcp", "--check"]), ("alias_check_json", ["coordinator-mcp", "--check", "--json"]),
        ("alias_bad_flag", ["coordinator-mcp", "--bogus", "--check"]),
        ("serve_coord_check", ["mcp-serve", "coordinator", "--check"]),
        ("serve_coord_check_json", ["mcp-serve", "coordinator", "--check", "--json"]),
        ("serve_hermes_check", ["mcp-serve", "hermes", "--check"]),
        ("serve_hermes_check_json", ["mcp-serve", "hermes", "--check", "--json"]),
    ):
        cases.append((name, argv, {}))
    P = "GJC_COORDINATOR_MCP_"
    matrix = [
        ("roots_mixed", {P + "WORKDIR_ROOTS": "a:b,c;d"}),
        ("roots_empty", {P + "WORKDIR_ROOTS": ""}),
        ("mut_all", {P + "MUTATIONS": "all"}), ("mut_session_prompt", {P + "MUTATIONS": "session,prompt"}),
        ("mut_bogus", {P + "MUTATIONS": "bogus"}), ("mut_question_report", {P + "MUTATIONS": "question,report"}),
        ("mut_legacy", {P + "ENABLE_MUTATION_CLASSES": "sessions"}),
        ("cmd_space", {P + "SESSION_COMMAND": "  "}), ("cmd_set", {P + "SESSION_COMMAND": "gjc --worktree"}),
        ("profile_odd", {P + "PROFILE": "my bot!"}), ("repo_empty", {P + "REPO": ""}),
        ("repo_unset", {P + "REPO": None}), ("both_unset", {P + "REPO": None, P + "PROFILE": None}),
    ]
    for name, env in matrix:
        cases.append((f"doctor_{name}", ["coordinator", "doctor"], env))
        cases.append((f"doctor_{name}_json", ["coordinator", "doctor", "--json"], env))
    W = P + "EVENT_WEBHOOK_"
    hooks = [
        ("https", {W + "URL": "https://example.invalid/h"}), ("loopback", {W + "URL": "http://127.0.0.1:9/x"}),
        ("plain_http", {W + "URL": "http://example.com/x"}), ("bad_url", {W + "URL": "::bad"}),
        ("ipv6_loop", {W + "URL": "http://[::1]:9/x"}),
        ("token_rel", {W + "URL": "https://example.invalid/h", W + "TOKEN_FILE": "rel/token"}),
        ("token_abs", {W + "URL": "https://example.invalid/h", W + "TOKEN_FILE": "/nonexistent/token"}),
        ("sessions", {W + "URL": "https://example.invalid/h", W + "SESSION_IDS": "a,b,../c"}),
        ("timeout", {W + "URL": "https://example.invalid/h", W + "TIMEOUT_MS": "99999", W + "MAX_ATTEMPTS": "x"}),
    ]
    for name, env in hooks:
        cases.append((f"doctor_hook_{name}", ["coordinator", "doctor"], env))
        cases.append((f"doctor_hook_{name}_json", ["coordinator", "doctor", "--json"], env))
        # 웹훅이 잡히면 gjcn은 서버 기동을 거절한다(원본은 재생 큐를 돌린다). 서버를 띄우지 않고 doctor만 견준다.
    return cases


# ───────── stdio 대본 ─────────
def call(i, name, args=None, **kw):
    params = {"name": name}
    if args is not None:
        params["arguments"] = args
    return {"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": params}


def tool(n):
    return f"gjc_coordinator_{n}"


WIRE = [
    '5', '[]', '"str"', '{}', 'null',
    {"id": 1},
    {"id": 2, "method": "tools/list"},
    {"method": "tools/list"},
    {"id": 3, "method": "initialize"},
    {"id": 4, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
    {"id": 5, "method": "initialize", "params": {"protocolVersion": "1999"}},
    {"id": 6, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
    {"id": None, "method": "ping"},
    {"id": 7, "method": "ping"},
    {"id": 8, "method": "notifications/initialized"},
    {"method": "notifications/initialized"},
    {"id": {"a": 1}, "method": "tools/list"},
    {"id": "s-9", "method": "tools/list"},
    {"id": 10, "method": 5},
    {"id": 11, "method": "prompts/list"},
    {"id": 12, "method": "resources/list"},
    {"id": 13, "method": "resources/read", "params": {"uri": "x://y"}},
    {"id": 14, "method": "tools/call"},
    {"id": 15, "method": "tools/call", "params": {"name": 5, "arguments": []}},
    {"id": 16, "method": "tools/call", "params": {"name": "nope", "arguments": {}}},
    {"id": 17, "method": "tools/call", "params": {"arguments": {}}},
    {"id": 18, "method": "bogus/method"},
    {"id": 19, "method": "tools/call", "params": {"name": tool("list_artifacts"), "arguments": 5}},
    '{bad json', '   ', '{"id":20,"method":"tools/list"}   ', '{"id":21,"method":"ping"}\r',
    '{"jsonrpc":"2.0","id":22,"method":"ping","params":{"x":1}}',
]

CATALOG = [{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}]

MUTATING = ["register_session", "start_session", "retire_start_session", "activate_session", "stop_session", "send_prompt",
            "submit_question_answer", "report_status", "register_codex_handoff", "ack_codex_handoff"]
DELEGATES = ["gjc_delegate_plan", "gjc_delegate_execute"]


GATE_CLASS = {**{tool(n): "sessions" for n in MUTATING}, tool("submit_question_answer"): "questions", tool("report_status"): "reports",
              "gjc_delegate_plan": "sessions", "gjc_delegate_execute": "sessions"}


def gate_script(enabled=()):
    """변경 도구 12개 × allow_mutation {없음, true}. 등급이 켜진 도구의 `true`는 게이트를 통과해 원본이 실제로 실행하므로 뺀다."""
    names = [tool(n) for n in MUTATING] + DELEGATES
    script, i = [], 0
    for n in names:
        i += 1
        script.append(call(i, n, {}))
        if GATE_CLASS[n] not in enabled:
            i += 1
            script.append(call(i, n, {"allow_mutation": True}))
    return script


def gate_all_script():
    names = [tool(n) for n in MUTATING] + DELEGATES
    script, i = [], 0
    for n in names:
        for flag in (None, False, "true", 1):
            i += 1
            args = {} if flag is None else {"allow_mutation": flag}
            script.append(call(i, n, args))
    return script


def s2_script():
    """S2a: 세션 없는 report_status(멱등 장부·보고 projection·저널), watch_events, 세션 없는 읽기·턴 도구. 변경 등급은 환경 `all`로 연다."""
    turn = "turn-11111111-2222-3333-4444-555555555555"
    steps = [
        ("read_turn", {"turn_id": turn}), ("read_turn", {"turn_id": turn, "session_id": "s1"}), ("await_turn", {"turn_id": turn, "timeout_ms": 50}),
        ("read_turn", {"turn_id": turn, "session_id": "../x"}), ("read_turn", {"turn_id": "t-1"}), ("read_turn", {}),
    ]
    rep = {"summary": "요약\n둘째", "allow_mutation": True, "evidence_paths": ["{WORK}/inner.txt", "{WORK}/adir/../inner.txt"]}
    steps += [
        ("report_status", {"status": "done", "idempotency_key": "k1", **rep}), ("report_status", {"status": "done", "idempotency_key": "k1", **rep}),
        ("report_status", {"status": "blocked", "idempotency_key": "k1", "allow_mutation": True}),
        ("report_status", {"status": "x", "idempotency_key": "k2", "allow_mutation": True, "evidence_paths": ["{HOME}/outside.txt"]}),
        ("report_status", {"status": "x", "idempotency_key": "k3", "allow_mutation": True, "evidence_paths": "nope"}),
        ("report_status", {"status": "x", "allow_mutation": True}),
        ("report_status", {"status": "x", "idempotency_key": "k4", "allow_mutation": True, "session_id": "../x"}),
        ("report_status", {"status": 7, "summary": 5, "blocker": "b", "pr_url": "u", "idempotency_key": "k5", "allow_mutation": True}),
        ("report_status", {"idempotency_key": "k6", "allow_mutation": True}),
        ("report_status", {"status": "x", "idempotency_key": "k7", "allow_mutation": True, "turn_id": turn}),
        ("report_status", {"status": "x", "idempotency_key": "k8", "allow_mutation": True, "session_id": "s1"}),
        ("report_status", {"status": "ok", "idempotency_key": "k9", "allow_mutation": True, "summary": "é" * 5000}),
        ("report_status", {"status": "ok", "idempotency_key": "k10", "allow_mutation": True, "summary": "  a\n\t b   c  " + "x" * 300}),
        ("watch_events", {"timeout_ms": 0}), ("watch_events", {"after_seq": 1, "limit": 1, "timeout_ms": 0}),
        ("watch_events", {"event_types": ["report.written"], "timeout_ms": 0}), ("watch_events", {"event_types": ["turn.created"], "timeout_ms": 0}),
        ("watch_events", {"after_seq": 99, "timeout_ms": 0}), ("watch_events", {"after_seq": "2", "timeout_ms": "0"}),
        ("watch_events", {"after_seq": -1, "timeout_ms": 0}), ("watch_events", {"after_seq": 1.5, "timeout_ms": 0}),
        ("watch_events", {"session_id": "s1", "timeout_ms": 0}), ("watch_events", {"session_id": "../x", "timeout_ms": 0}),
        ("watch_events", {"after_seq": 3, "timeout_ms": 300}), ("watch_events", {"limit": 2, "timeout_ms": -5}), ("watch_events", {"limit": 0, "timeout_ms": 0}),
        ("read_coordination_status", {}), ("read_coordination_status", {"session_id": "s1"}), ("read_coordination_status", {"session_id": "../x"}),
        ("list_questions", {"session_id": "s1"}), ("list_questions", {"session_id": "../x"}), ("list_questions", {}),
    ]
    return [call(i + 1, tool(name), args) for i, (name, args) in enumerate(steps)]


def reads_script():
    s = [
        call(1, tool("list_sessions"), {}), call(2, tool("list_artifacts"), {}),
        call(3, tool("read_status"), {}), call(4, tool("read_status"), {"session_id": "../x"}),
        call(5, tool("read_status"), {"session_id": "s-unknown"}), call(6, tool("read_status"), {"session_id": 5}),
        call(7, tool("read_status"), {"session_id": ""}),
        call(8, tool("read_tail"), {}), call(9, tool("read_tail"), {"session_id": 5}),
        call(10, tool("read_tail"), {"session_id": "s-unknown"}), call(11, tool("read_tail"), {"session_id": "s-unknown", "lines": 5}),
        call(12, tool("read_artifact"), {"path": "{WORK}/inner.txt"}),
        call(13, tool("read_artifact"), {"path": "{HOME}/outside.txt"}),
        call(14, tool("read_artifact"), {"path": "{WORK}/missing.txt"}),
        call(15, tool("read_artifact"), {"path": "{WORK}/adir"}),
        call(16, tool("read_artifact"), {"path": "{WORK}/link.txt"}),
        call(17, tool("read_artifact"), {"path": "{WORK}/big.txt"}),
        call(18, tool("read_artifact"), {"path": "{WORK}/multibyte.txt"}),
        call(19, tool("read_artifact"), {}), call(20, tool("read_artifact"), {"path": ""}), call(21, tool("read_artifact"), {"path": 5}),
        call(22, tool("read_artifact"), {"path": "{WORK}/../w2/../work/inner.txt"}),
        call(23, tool("read_artifact"), {"path": "inner.txt"}),
        call(24, tool("read_artifact"), {"path": "{WORK}/dirlink/inner.txt"}),
        call(25, tool("read_artifact"), {"path": "{WORK}/exact.txt"}),
        call(26, tool("read_artifact"), {"path": "{WORK}/invalid.bin"}),
        call(27, tool("read_artifact"), {"path": "{WORK}/empty.txt"}),
        call(31, tool("read_artifact"), {"path": "{WORK}/bom.txt"}),
        call(32, tool("read_artifact"), {"path": "{WORK}/outlink.txt"}),
        call(28, "nope", {}), call(29, "", {}), call(30, tool("list_sessions"), {"x": 1}),
    ]
    return s


def state_script():
    # 상태 루트가 허용 루트 안에 있는 그룹: state root 거부.
    return [
        call(1, tool("list_artifacts"), {}),
        call(2, tool("read_artifact"), {"path": "{WORK}/cstate/v1"}),
        call(3, tool("read_artifact"), {"path": "{WORK}/cstate"}),
        call(4, tool("read_artifact"), {"path": "{WORK}/cstate/nope.txt"}),
        call(5, tool("read_artifact"), {"path": "{WORK}/inner.txt"}),
    ]


def live_script():
    return [call(1, tool("list_sessions"), {}), call(2, tool("read_status"), {}), call(3, tool("read_status"), {"session_id": "{SID}"}),
            call(4, tool("read_tail"), {"session_id": "{SID}"}), call(5, tool("list_sessions"), {})]


SESSION_ID_PROBE = [call(1, tool("list_artifacts"), {})]


# 원본과 달라도 이유가 확정된 사례. 키는 사례 이름 앞부분(`그룹:번호` 또는 `cli:이름`)이다. 사유는 gjcn/crates/gjc-coordinator/PROGRESS.md.
KNOWN = {}

# ───────── 정규화 ─────────
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
HEX64 = re.compile(r"\b[0-9a-f]{64}\b")
TS = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z")


def normalize(text, ctx):
    text = text.replace(ctx["work"], "<WORK>").replace(ctx["home"], "<HOME>")
    text = UUID.sub("<UUID>", text)
    text = HEX64.sub("<HEX64>", text)
    text = TS.sub("<TS>", text)
    text = re.sub(r"\\?\"(endpointGeneration|endpointMtimeMs|pid|indexSeq|startedAt|heartbeatAt|observedAt|at|lastHeartbeatAt)\\?\":\s*[0-9.]+", r'"\1":<N>', text)
    text = re.sub(r"linux:\d+", "linux:<N>", text)
    text = re.sub(r"ws://127\.0\.0\.1:\d+", "ws://<ADDR>", text)
    if ctx.get("sid"):
        text = text.replace(ctx["sid"], "<SID>")
    return text


# ───────── 실행 ─────────
def sh_kill(home):
    subprocess.run(["pkill", "-TERM", "-f", home], stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    subprocess.run(["pkill", "-KILL", "-f", home], stderr=subprocess.DEVNULL)


def make_fixtures(work, home):
    os.makedirs(f"{work}/adir", exist_ok=True)
    open(f"{work}/inner.txt", "w").write("hello 안녕\n")
    open(f"{work}/adir/inner.txt", "w").write("in adir\n")
    open(f"{work}/big.txt", "w").write("a" * (70 * 1024))
    open(f"{work}/multibyte.txt", "wb").write(b"x" * 65535 + "가".encode() * 10)
    open(f"{work}/multibyte2.txt", "wb").write(b"x" * 65534 + "가".encode() * 10)
    open(f"{work}/exact.txt", "w").write("e" * 65536)
    open(f"{work}/invalid.bin", "wb").write(b"ab\xff\xfecd")
    open(f"{work}/empty.txt", "w").write("")
    open(f"{work}/bom.txt", "wb").write(b"\xef\xbb\xbfbom text\n")
    if not os.path.lexists(f"{work}/outlink.txt"):
        os.symlink(f"{home}/outside.txt", f"{work}/outlink.txt")
    open(f"{home}/outside.txt", "w").write("outside\n")
    for link, target in (("link.txt", "inner.txt"), ("dirlink", "adir")):
        if not os.path.lexists(f"{work}/{link}"):
            os.symlink(target, f"{work}/{link}")


def setup(mode, run):
    home = f"{PREFIX}{mode}{run}"
    work = f"{home}/work"
    ctx = {"home": home, "work": work, "mode": mode, "sid": None}
    sh_kill(home)
    shutil.rmtree(home, ignore_errors=True)
    shutil.copytree(SEED, home + ".seed", symlinks=True)
    os.rename(home + ".seed", home)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if not os.path.lexists(f"{home}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    agent = f"{home}/agent"
    shutil.rmtree(f"{agent}/sdk", ignore_errors=True)
    shutil.rmtree(f"{agent}/sessions", ignore_errors=True)
    models = f"{agent}/models.yml"
    text = open(models).read()
    open(models, "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", text))
    os.makedirs(work)
    subprocess.run(["git", "init", "-q", work], check=True)
    make_fixtures(work, home)
    return ctx


def env_of(ctx, state=None, extra=None):
    env = {k: v for k, v in os.environ.items() if not (k.startswith("GJC_COORDINATOR_") or k in ("GJC_SESSION_ID", "GJC_WORKTREE_DIR", "GJC_SDK_BROKER_AUTOSTART"))}
    env.update(HOME=ctx["home"], GJC_CODING_AGENT_DIR=f"{ctx['home']}/agent", GJC_NOTIFY="off",
               GJC_COORDINATOR_MCP_WORKDIR_ROOTS=ctx["work"], GJC_COORDINATOR_MCP_PROFILE="cmp", GJC_COORDINATOR_MCP_REPO="cmp")
    if state is not None:
        env["GJC_COORDINATOR_MCP_STATE_ROOT"] = state
    for k, v in (extra or {}).items():
        if v is None:
            env.pop(k, None)
        else:
            env[k] = v.replace("{WORK}", ctx["work"]).replace("{HOME}", ctx["home"])
    return env


def binary_of(mode):
    return ORIG if mode == "orig" else GJCN


def run_cli(mode, ctx):
    out = {}
    for name, argv, extra in cli_cases():
        if ONLY and f"cli:{name}" not in ONLY and "cli" not in ONLY:
            continue
        done = subprocess.run([binary_of(mode)] + argv, env=env_of(ctx, f"{ctx['home']}/coord-state/cli", extra), cwd=ctx["work"],
                              capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
        text = f"rc={done.returncode}\n--stdout--\n{done.stdout}--stderr--\n{done.stderr}"
        text = normalize(text, ctx)
        if mode != "orig":
            text = text.replace("gjcn", "gjc")
        out[f"cli:{name}"] = text
    return out


def run_stdio(mode, ctx, script, state, extra_env=None, extra_args=None, cwd=None, server="coordinator"):
    """대본을 한 줄씩 보내 줄 단위 응답을 모은다. `(응답 목록, 종료 코드, stderr, EOF 뒤 걸린 초)`."""
    proc = subprocess.Popen([binary_of(mode), "mcp-serve", server] + (extra_args or []), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, env=env_of(ctx, state, extra_env), cwd=cwd or ctx["work"])
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(l) for l in iter(proc.stdout.readline, b"")] + [lines.put(None)], daemon=True).start()
    errs = []
    threading.Thread(target=lambda: errs.append(proc.stderr.read()), daemon=True).start()
    results = []
    for item in script:
        if isinstance(item, str) and item.startswith("@@sleep"):
            time.sleep(float(item.split()[1]))
            continue
        raw = item if isinstance(item, str) else json.dumps(item, ensure_ascii=False)
        raw = raw.replace("{WORK}", ctx["work"]).replace("{HOME}", ctx["home"]).replace("{SID}", ctx.get("sid") or "no-session-yet")
        try:
            parsed = json.loads(raw.strip())
            expects = isinstance(parsed, dict) and "id" in parsed and parsed["id"] is not None
        except ValueError:
            expects = False
        try:
            proc.stdin.write(raw.encode() + b"\n")
            proc.stdin.flush()
        except BrokenPipeError:
            results.append((raw, "(프로세스 종료)"))
            break
        try:
            got = lines.get(timeout=90 if expects else 0.7)
        except queue.Empty:
            got = None
        results.append((raw, "(응답 없음)" if got is None else (got.decode("utf-8", "replace").rstrip("\n") if got else "(출력 닫힘)")))
    t0 = time.time()
    try:
        proc.stdin.close()
    except Exception:
        pass
    try:
        proc.wait(timeout=120)
    except subprocess.TimeoutExpired:
        proc.kill()
    took = time.time() - t0
    time.sleep(0.1)
    return results, proc.returncode, (errs[0] if errs else b"").decode("utf-8", "replace"), took


def tree_of(root, ctx):
    """상태 트리: 상대 경로·종류·모드·크기와 JSON 내용(정규화)."""
    rows = []
    if not os.path.lexists(root):
        return "(없음)"
    for base, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(dirs + files):
            p = os.path.join(base, name)
            st = os.lstat(p)
            kind = "l" if os.path.islink(p) else ("d" if os.path.isdir(p) else "f")
            row = f"{kind} {oct(st.st_mode & 0o7777)} {os.path.relpath(p, root)}"
            if kind == "f":
                row += f" size={st.st_size}"
                if p.endswith((".json", ".jsonl")):
                    row += " " + normalize(open(p, errors="replace").read().strip(), ctx)
            rows.append(row)
    return "\n".join(rows) or "(빈 디렉터리)"


def write_dotenv_dirs(ctx):
    """cwd `.env` 자동 로드를 재는 디렉터리들. 값은 모두 격리 경로·이름이다(웹훅 변수는 넣지 않는다)."""
    base = f"{ctx['home']}/dotenv"
    cases = {
        "a_env": {".env": "GJC_COORDINATOR_MCP_REPO=fromenv\nGJC_COORDINATOR_MCP_SESSION_COMMAND=cmd-from-env\n"},
        "b_local_only": {".env.local": "GJC_COORDINATOR_MCP_REPO=fromlocal\n"},
        "c_both": {".env": "GJC_COORDINATOR_MCP_REPO=fromenv\n", ".env.local": "GJC_COORDINATOR_MCP_REPO=fromlocal\n"},
        "d_syntax": {".env": "# c\nexport GJC_COORDINATOR_MCP_REPO=\"quoted val\" # tail\nGJC_COORDINATOR_MCP_SESSION_COMMAND='single q'\nGJC_COORDINATOR_MCP_PROFILE=${HOME}x\n"},
        "e_prod": {".env": "GJC_COORDINATOR_MCP_REPO=a\n", ".env.production": "GJC_COORDINATOR_MCP_REPO=prod\n", ".env.development": "GJC_COORDINATOR_MCP_REPO=dev\n"},
        "f_webhook": {".env": "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_URL=https://example.invalid/h\n"},
        "g_empty_override": {".env": "GJC_COORDINATOR_MCP_REPO=fromenv\n"},
        "h_dev_local": {".env.development": "GJC_COORDINATOR_MCP_REPO=dev\n", ".env.local": "GJC_COORDINATOR_MCP_REPO=local\n", ".env": "GJC_COORDINATOR_MCP_REPO=base\nGJC_COORDINATOR_MCP_PROFILE=baseprof\n"},
        "i_parent": {".env": "GJC_COORDINATOR_MCP_REPO=parent\n"},
        "j_crlf_blank": {".env": "\r\n\r\nGJC_COORDINATOR_MCP_REPO=crlf\r\nGJC_COORDINATOR_MCP_PROFILE = spaced \r\n"},
        "l_expand": {".env": "GJC_COORDINATOR_MCP_REPO=pre-$HOME-x\nGJC_COORDINATOR_MCP_PROFILE=${UNDEFINED_ZZ}end\nGJC_COORDINATOR_MCP_SESSION_COMMAND=${GJC_COORDINATOR_MCP_REPO}_y\n"},
        "m_quote_hash": {".env": "GJC_COORDINATOR_MCP_REPO='${HOME} a # b'\nGJC_COORDINATOR_MCP_PROFILE=\"q # r\" z\nGJC_COORDINATOR_MCP_SESSION_COMMAND=\"unterminated\n"},
        "n_misc": {".env": "NOEQUALS\nGJC_COORDINATOR_MCP_REPO=\nGJC_COORDINATOR_MCP_PROFILE=back\\slash \\$HOME\nGJC_COORDINATOR_MCP_SESSION_COMMAND=`bt`\n"},
        "k_dup_quote": {".env": "GJC_COORDINATOR_MCP_REPO=first\nGJC_COORDINATOR_MCP_REPO=second\nGJC_COORDINATOR_MCP_PROFILE=\"multi\\nline\"\nGJC_COORDINATOR_MCP_SESSION_COMMAND=a#b c\n"},
    }
    for name, files in cases.items():
        d = f"{base}/{name}"
        os.makedirs(d, exist_ok=True)
        for fn, body in files.items():
            open(f"{d}/{fn}", "w").write(body)
    return base, list(cases)


def run_groups(mode, run):
    ctx = setup(mode, run)
    out, notes = {}, {}
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{ctx['home']}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    state = lambda g: f"{ctx['home']}/coord-state/{g}"
    try:
        if want("cli"):
            out.update(run_cli(mode, ctx))

        def stdio_group(name, script, state_root=None, tree=None, extra_env=None, extra_args=None, cwd=None, with_stderr=True, c=ctx):
            sroot = state_root if state_root is not None else state(name)
            results, rc, err, took = run_stdio(mode, c, script, sroot, extra_env, extra_args, cwd)
            for i, (req, resp) in enumerate(results):
                out[f"{name}:{i:02d} {normalize(req, c)[:100]}"] = resp if name == "catalog" else normalize(resp, c)
            out[f"{name}:exit"] = f"rc={rc}"
            if with_stderr:
                out[f"{name}:stderr"] = normalize(err, c).replace("gjcn", "gjc")
            out[f"{name}:tree"] = tree_of(tree or sroot, c)
            notes[f"{name}:eof_seconds"] = round(took, 2)

        if want("wire"):
            stdio_group("wire", WIRE)
        if want("catalog"):
            stdio_group("catalog", CATALOG)
        if want("gate"):
            stdio_group("gate", gate_script())
            stdio_group("gate-all", gate_all_script(), extra_env={"GJC_COORDINATOR_MCP_MUTATIONS": "all"})
            stdio_group("gate-session", gate_script({"sessions"}), extra_env={"GJC_COORDINATOR_MCP_MUTATIONS": "session"})
            stdio_group("gate-legacy", gate_script({"questions", "reports"}), extra_env={"GJC_COORDINATOR_MCP_ENABLE_MUTATION_CLASSES": "question,report"})
        if want("reads-empty"):
            stdio_group("reads-empty", reads_script())
            stdio_group("reads-cap", reads_script(), extra_env={"GJC_COORDINATOR_MCP_ARTIFACT_BYTE_CAP": "10"})
            stdio_group("reads-noroots", reads_script(), extra_env={"GJC_COORDINATOR_MCP_WORKDIR_ROOTS": ""})
        if want("s2-reports"):
            stdio_group("s2-reports", s2_script(), extra_env={"GJC_COORDINATOR_MCP_MUTATIONS": "all", "GJC_SDK_BROKER_AUTOSTART": "0"})
        if want("reads-state"):
            sroot = f"{ctx['work']}/cstate"
            stdio_group("reads-state", state_script(), state_root=sroot)
        if want("attach"):
            fresh = setup(mode, "-attach")
            stdio_group("attach-env", [call(1, tool("list_sessions"), {}), call(2, tool("read_status"), {})], extra_env={"GJC_SDK_BROKER_AUTOSTART": "0"}, c=fresh)
            stdio_group("attach-flag", [call(1, tool("list_sessions"), {}), call(2, tool("read_status"), {})], extra_args=["--attach-only"], c=fresh)
            sh_kill(fresh["home"])
        if want("broker-fail"):
            sdk_dir = f"{ctx['home']}/agent/sdk"
            os.makedirs(sdk_dir, exist_ok=True)
            discovery = f"{sdk_dir}/broker.json"
            pair = [call(1, tool("list_sessions"), {}), call(2, tool("read_status"), {})]
            for label, body in (("corrupt", "not json"), ("future", '{"version":2,"stateVersion":2}'), ("array", "[1]")):
                open(discovery, "w").write(body)
                stdio_group(f"broker-fail-{label}", pair, extra_env={"GJC_SDK_BROKER_AUTOSTART": "0"})
            os.remove(discovery)
            open(f"{ctx['home']}/agent-as-file", "w").write("x")
            stdio_group("broker-fail-agentfile", pair, extra_env={"GJC_CODING_AGENT_DIR": "{HOME}/agent-as-file"})
        if want("session-id"):
            stdio_group("session-id", SESSION_ID_PROBE, state_root="", extra_env={"GJC_SESSION_ID": "abc.def/x y"}, tree=f"{ctx['work']}/.gjc")
            stdio_group("session-none", SESSION_ID_PROBE, state_root="", tree=f"{ctx['work']}/.gjc")
        if want("dotenv"):
            base, names = write_dotenv_dirs(ctx)
            unset = {"GJC_COORDINATOR_MCP_REPO": None, "GJC_COORDINATOR_MCP_PROFILE": None, "GJC_COORDINATOR_MCP_WORKDIR_ROOTS": None}
            for n in names:
                extra = dict(unset)
                if n == "g_empty_override":
                    extra["GJC_COORDINATOR_MCP_REPO"] = ""
                cwd = f"{base}/{n}"
                if n == "i_parent":
                    os.makedirs(f"{cwd}/child", exist_ok=True)
                    cwd = f"{cwd}/child"
                done = subprocess.run([binary_of(mode), "coordinator", "doctor", "--json"], env=env_of(ctx, state("dotenv"), extra), cwd=cwd,
                                      capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
                out[f"dotenv:{n}"] = normalize(f"rc={done.returncode}\n{done.stdout}--stderr--\n{done.stderr}", ctx)
        if want("reads-live"):
            # 모의 모델로 세션 하나를 만든다(원본 `mcp-serve sdk` 경로). 두 구현 모두 같은 방식이다.
            created, _, _, _ = run_stdio(mode, ctx, [call(1, "gjc_session_global", {"operation": "session.create", "input": {"cwd": ctx["work"], "modelId": "mock/m"}, "idempotencyKey": "cmp-live"})],
                                         state("live-sdk"), server="sdk")
            m = re.search(r'sessionId\\?":\\?"([^"\\]+)', created[0][1]) if created else None
            ctx["sid"] = m.group(1) if m else None
            out["reads-live:created"] = "ok" if ctx["sid"] else f"실패: {created[:1]}"
            stdio_group("reads-live", live_script())
            ctx["sid"] = None
    finally:
        mock.terminate()
        sh_kill(ctx["home"])
        sh_kill(f"{ctx['home']}-attach")
    return out, notes


def operational_stamp():
    try:
        d = json.load(open(OPERATIONAL))
        return d.get("pid"), d.get("startedAt")
    except Exception as e:
        return str(e)


def op_tree_stamp():
    """`/root/.gjc` 아래 coordinator 흔적(이름이 `coordinator-mcp`이거나 `ns1_`로 시작하는 경로) 목록. 운영 세션이 다른 파일은 계속 쓰므로 stat으로 이 흔적만 본다."""
    found = []
    for base, dirs, files in os.walk("/root/.gjc"):
        dirs[:] = [d for d in dirs if d != "natives"]
        for n in dirs + files:
            if n == "coordinator-mcp" or n.startswith("ns1_"):
                found.append(os.path.join(base, n))
    return sorted(found)


REAL_CWDS = [ROOT, f"{ROOT}/gjcn", f"{ROOT}/upstream", "/root/tmp", "/root"]


def real_cwd_stamp():
    return [os.path.lexists(f"{d}/.gjc/state/coordinator-mcp") for d in REAL_CWDS]


def main():
    before = (operational_stamp(), op_tree_stamp(), real_cwd_stamp())
    os.makedirs(OUT, exist_ok=True)
    orig_runs, all_notes = [], {}
    for i in range(ORIG_RUNS):
        res, notes = run_groups("orig", i)
        orig_runs.append(res)
        all_notes[f"orig{i}"] = notes
        json.dump({"results": res, "notes": notes}, open(f"{OUT}/{TAG}-orig{i}.json", "w"), ensure_ascii=False, indent=1)
        cat = [v for k, v in res.items() if k.startswith("catalog:00")]
        if i == 0 and cat:
            open(f"{OUT}/tools-list.orig.json", "w").write(cat[0] + "\n")
    gjcn = None
    if not ORIG_ONLY:
        gjcn, notes = run_groups("gjcn", 0)
        all_notes["gjcn0"] = notes
        json.dump({"results": gjcn, "notes": notes}, open(f"{OUT}/{TAG}-gjcn0.json", "w"), ensure_ascii=False, indent=1)
    after = (operational_stamp(), op_tree_stamp(), real_cwd_stamp())
    print("EOF 뒤 종료까지(초):", json.dumps(all_notes, ensure_ascii=False))
    print(f"운영 broker.json 전 {before[0]} 후 {after[0]}: {'동일' if before[0] == after[0] else '다름!'}")
    print(f"/root/.gjc coordinator 흔적 전 {before[1]} 후 {after[1]}: {'동일' if before[1] == after[1] else '다름!'}")
    print(f"실제 cwd .gjc/state/coordinator-mcp 전 {before[2]} 후 {after[2]}")
    if gjcn is None:
        sys.exit(0 if before[0] == after[0] else 1)
    keys = list(orig_runs[0].keys())
    for k in gjcn:
        if k not in keys:
            keys.append(k)
    same = diff = unstable = known = 0
    for k in keys:
        runs = [r.get(k, "(없음)") for r in orig_runs]
        if len(set(runs)) > 1:
            unstable += 1
            print(f"불안정  {k}")
            continue
        o, g = runs[0], gjcn.get(k, "(없음)")
        if o == g:
            same += 1
        elif k.split(" ")[0] in KNOWN:
            known += 1
            print(f"알려진 차이  {k.split(' ')[0]}: {KNOWN[k.split(' ')[0]]}")
        else:
            diff += 1
            print(f"다름  {k}\n  원본: {o[:900]}\n  gjcn: {g[:900]}")
    print(f"\n사례 {len(keys)}개: 같음 {same}, 알려진 차이 {known}, 다름 {diff}, 원본이 흔들려 제외 {unstable}")
    sys.exit(0 if diff == 0 and before[0] == after[0] and before[1] == after[1] and before[2] == after[2] else 1)


if __name__ == "__main__":
    main()
