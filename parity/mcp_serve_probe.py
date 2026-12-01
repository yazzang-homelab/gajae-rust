#!/usr/bin/env python3
"""`mcp-serve` 대조: 원본(`gjc`)과 gjcn을 같은 격리 HOME 구성으로 띄워 stdio JSON-RPC 대본과 명령줄 사례를 견준다.

    mcp_serve_probe.py [--tag 태그] [--orig-runs 2] [--only 이름 …]

- 원본은 `--orig-runs`번(기본 2) 돌려 실행마다 달라지는 사례를 가려낸다. 달라지는 사례는 `불안정`으로 따로 표시하고 견줌에서 뺀다.
- 각 실행은 씨앗(`/tmp/tbfollow`)을 복사한 격리 HOME `/tmp/mcs-<태그>-<모드>`에서 한다. 브로커는 각자 자동으로 뜬다(원본은 원본 브로커, gjcn은 Rust 브로커).
  호스트가 모델을 부르는 사례는 `bench/discord_ask_mock.py` 모의 서버를 쓴다. 운영 `/root/.gjc`는 건드리지 않는다.
- 응답은 id·시각·경로·토큰·pid·세대 숫자·incarnation 해시를 정규화한 뒤 사례별로 견준다.
- 종료 때 자기 경로(`/tmp/mcs-<태그>-`)를 포함한 프로세스만 정리한다.
"""
import json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = os.environ.get("MCS_GJCN", f"{ROOT}/gjcn/target/debug/gjcn")
SEED = os.environ.get("MCS_SEED", "/tmp/tbfollow")
OPERATIONAL = "/root/.gjc/agent/sdk/broker.json"


def arg(name, default):
    if name in sys.argv:
        return sys.argv[sys.argv.index(name) + 1]
    return default


TAG = arg("--tag", "p")
ORIG_RUNS = int(arg("--orig-runs", "2"))
ONLY = sys.argv[sys.argv.index("--only") + 1:] if "--only" in sys.argv else None
PORT = 19300 + sum(TAG.encode()) % 300

# ───────── 명령줄 사례 ─────────
CLI_CASES = [
    ("help", ["mcp-serve", "--help"]),
    ("help_short", ["mcp-serve", "-h"]),
    ("no_server", ["mcp-serve"]),
    ("bad_server", ["mcp-serve", "foo"]),
    ("bad_server_json", ["mcp-serve", "foo", "--json"]),
    ("bad_server_json_short", ["mcp-serve", "-j", "foo"]),
    ("check_only", ["mcp-serve", "--check"]),
    ("sdk_check", ["mcp-serve", "sdk", "--check"]),
    ("sdk_check_json", ["mcp-serve", "sdk", "--check", "--json"]),
    ("sdk_check_unknown_flag", ["mcp-serve", "sdk", "--bogus", "--check"]),
    ("sdk_check_attach_only", ["mcp-serve", "sdk", "--check", "--attach-only", "--json"]),
    ("coord_check", ["mcp-serve", "coordinator", "--check"]),
    ("coord_check_json", ["mcp-serve", "coordinator", "--check", "--json"]),
    ("hermes_check", ["mcp-serve", "hermes", "--check"]),
    ("hermes_check_json", ["mcp-serve", "hermes", "--check", "-j"]),
    ("extra_positional", ["mcp-serve", "sdk", "extra", "--check"]),
    ("flag_with_value", ["mcp-serve", "sdk", "--check=1"]),
]

# ───────── stdio 대본 ─────────
# 한 줄 = 한 요청(문자열이면 그대로 한 줄, dict면 JSON). `{SID}`는 앞서 만든 세션 id로 바뀐다.
def call(i, name, args):
    return {"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": name, "arguments": args}}


STATIC = [
    '5', '[]', '"str"', '{}',
    {"id": 1},
    {"id": 2, "method": "tools/list"},
    {"method": "tools/list"},
    {"id": 3, "method": "initialize"},
    {"id": 4, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
    {"id": 5, "method": "initialize", "params": {"protocolVersion": "1999"}},
    {"id": 6, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
    {"id": None, "method": "ping"},
    {"id": 7, "method": "notifications/initialized"},
    {"method": "notifications/initialized"},
    {"id": {"a": 1}, "method": "tools/list"},
    {"id": "s-8", "method": "tools/list"},
    {"id": 9, "method": 5},
    {"id": 10, "method": "resources/list"},
    {"id": 11, "method": "tools/call"},
    {"id": 12, "method": "tools/call", "params": {"name": 5, "arguments": []}},
    '{bad json',
    '   ',
    '{"id":13,"method":"tools/list"}   ',
]

NOSESSION = [
    call(1, "gjc_session_foo", {}),
    call(2, "gjc_session_control", {"sessionId": "", "operation": "x"}),
    call(3, "gjc_session_control", {"sessionId": "nope", "operation": "turn.prompt", "input": {"text": "hi"}}),
    call(4, "gjc_session_control", {"sessionId": "nope", "operation": "zzz"}),
    call(5, "gjc_session_control", {"sessionId": "nope", "operation": "bash.execute"}),
    call(6, "gjc_session_control", {"sessionId": "nope", "operation": "turn.image.begin"}),
    call(7, "gjc_session_control", {"sessionId": "nope", "operation": "auth.login"}),
    call(8, "gjc_session_control", {"sessionId": "nope", "operation": "turn.prompt", "input": {"text": "  "}}),
    call(9, "gjc_session_control", {"sessionId": "nope", "operation": "turn.steer", "input": {}}),
    call(10, "gjc_session_control", {"sessionId": "nope", "operation": "turn.prompt", "input": {"text": "x", "stagedImages": [{"id": "a"}], "images": []}}),
    call(11, "gjc_session_control", {"sessionId": "nope", "operation": "turn.prompt", "input": {"text": "x", "stagedImages": []}}),
    call(12, "gjc_session_control", {"sessionId": "nope", "operation": "runtime.reload", "input": {"components": ["x"]}}),
    call(13, "gjc_session_control", {"sessionId": "nope", "operation": "runtime.reload", "input": {}}),
    call(14, "gjc_session_control", {"sessionId": "nope", "operation": "service_tier.set", "input": {"tier": "ultrafast"}}),
    call(15, "gjc_session_control", {"sessionId": "nope", "operation": "service_tier.set", "input": {"tier": "flex"}}),
    call(16, "gjc_session_control", {"sessionId": "nope", "operation": "config.patch", "input": {"a": {"apiKey": "x"}}}),
    call(17, "gjc_session_control", {"sessionId": "nope", "operation": "config.patch", "input": {"x.serviceTier": "ultrafast"}}),
    call(18, "gjc_session_control", {"sessionId": "nope", "operation": "turn.abort", "idempotencyKey": 5}),
    call(19, "gjc_session_control", {"sessionId": "nope", "operation": "turn.abort", "idempotencyKey": ""}),
    call(20, "gjc_session_control", {"sessionId": "nope", "operation": "turn.abort", "idempotencyKey": "k", "confirm": True}),
    call(21, "gjc_session_query", {"sessionId": "nope"}),
    call(22, "gjc_session_query", {"sessionId": "nope", "query": "session.metadata"}),
    call(23, "gjc_session_query", {"sessionId": "nope", "query": "bogus.q"}),
    call(24, "gjc_session_query", {"sessionId": "nope", "query": "permission.requests.list"}),
    call(25, "gjc_session_query", {"sessionId": "nope", "query": "transcript.list", "cursor": 5}),
    call(26, "gjc_session_query", {"sessionId": "nope", "query": "transcript.list", "cursor": ""}),
    call(27, "gjc_session_query", {"sessionId": "nope", "query": "turn.prompt_status"}),
    call(28, "gjc_session_global", {}),
    call(29, "gjc_session_global", {"operation": "session.lookup", "input": {}}),
    call(30, "gjc_session_global", {"operation": "session.get_endpoint", "input": {}}),
    call(31, "gjc_session_global", {"operation": "session.spawn", "input": {}}),
    call(32, "gjc_session_global", {"operation": "bogus.op"}),
    call(33, "gjc_session_global", {"operation": "session.create", "input": {"cwd": "/tmp"}}),
    call(34, "gjc_session_global", {"operation": "session.create", "input": [], "idempotencyKey": ""}),
    call(35, "gjc_session_global", {"operation": "session.create", "idempotencyKey": "x"}),
    call(36, "gjc_session_global", {"operation": "session.close", "input": {"sessionId": "nope"}, "idempotencyKey": "kc"}),
    call(37, "gjc_session_global", {"operation": "session.close", "input": {"sessionId": "nope", "endpointGeneration": 1}, "idempotencyKey": "kc2"}),
    call(38, "gjc_session_global", {"operation": "session.resume", "input": {}, "idempotencyKey": "kr"}),
    call(39, "gjc_session_global", {"operation": "session.delete", "input": {"sessionId": "nope"}, "idempotencyKey": "kd"}),
    call(40, "gjc_session_global", {"operation": "session.reconcile_uncertain", "input": {"sessionId": "nope"}, "idempotencyKey": "kq"}),
    call(41, "gjc_session_global", {"operation": "session.list", "input": {}}),
    call(42, "gjc_session_global", {"operation": "session.list", "input": {"limit": 1}}),
    call(43, "gjc_session_global", {"operation": "session.list", "input": {"cursor": "zzz"}}),
    call(44, "gjc_session_global", {"operation": "session.list", "idempotencyKey": 5}),
    call(45, "gjc_session_list", {}),
    call(46, "gjc_session_list", {"x": 1}),
]

LIFECYCLE = [
    call(1, "gjc_session_global", {"operation": "session.create", "input": {"cwd": "{WORK}", "modelId": "mock/m"}, "idempotencyKey": "mcs-create-1"}),
    call(2, "gjc_session_global", {"operation": "session.create", "input": {"cwd": "{WORK}", "modelId": "mock/m"}, "idempotencyKey": "mcs-create-1"}),
    call(3, "gjc_session_global", {"operation": "session.create", "input": {"cwd": "{WORK}", "modelId": "mock/other"}, "idempotencyKey": "mcs-create-1"}),
    call(4, "gjc_session_list", {}),
    call(5, "gjc_session_global", {"operation": "session.list", "input": {}}),
    call(6, "gjc_session_query", {"sessionId": "{SID}", "query": "session.metadata"}),
    call(7, "gjc_session_query", {"sessionId": "{SID}", "query": "bogus.q"}),
    call(8, "gjc_session_query", {"sessionId": "{SID}", "query": "transcript.list", "input": {}}),
    call(9, "gjc_session_control", {"sessionId": "{SID}", "operation": "turn.prompt", "input": {"text": "답글: 안녕하세요"}}),
    "@@sleep 3",
    call(10, "gjc_session_query", {"sessionId": "{SID}", "query": "session.last_assistant"}),
    call(11, "gjc_session_query", {"sessionId": "{SID}", "query": "transcript.list", "input": {}}),
    call(12, "gjc_session_control", {"sessionId": "{SID}", "operation": "turn.abort", "input": {"mode": "terminal"}}),
    call(13, "gjc_session_control", {"sessionId": "{SID}", "operation": "turn.abort", "input": {"mode": "terminal"}, "idempotencyKey": "mcs-abort"}),
    call(14, "gjc_session_control", {"sessionId": "{SID}", "operation": "turn.abort", "input": {}}),
    call(15, "gjc_session_control", {"sessionId": "{SID}", "operation": "context.clear", "input": {}}),
    call(16, "gjc_session_control", {"sessionId": "{SID}", "operation": "context.clear", "input": {}, "confirm": True}),
    call(17, "gjc_session_control", {"sessionId": "{SID}", "operation": "thinking.set", "input": {"level": "bogus"}}),
    call(18, "gjc_session_control", {"sessionId": "{SID}", "operation": "model.cycle", "input": {}}),
    call(19, "gjc_session_query", {"sessionId": "{SID}", "query": "models.list/current"}),
    call(20, "gjc_session_query", {"sessionId": "{SID}", "query": "tools.list"}),
    call(21, "gjc_session_global", {"operation": "session.close", "input": {"sessionId": "{SID}"}, "idempotencyKey": "mcs-close"}),
    call(22, "gjc_session_global", {"operation": "session.close", "input": {"sessionId": "{SID}"}, "idempotencyKey": "mcs-close"}),
    call(23, "gjc_session_query", {"sessionId": "{SID}", "query": "session.metadata"}),
    call(24, "gjc_session_global", {"operation": "session.delete", "input": {"sessionId": "{SID}"}, "idempotencyKey": "mcs-delete"}),
    call(25, "gjc_session_list", {}),
]

GROUPS = [("static", STATIC, False), ("nosession", NOSESSION, False), ("lifecycle", LIFECYCLE, True)]

# 자동 시작 금지(`GJC_SDK_BROKER_AUTOSTART=0`·`--attach-only`)에서 브로커가 없을 때.
ATTACH_GROUP = [
    call(1, "gjc_session_list", {}),
    call(2, "gjc_session_global", {"operation": "session.list", "input": {}}),
    call(3, "gjc_session_global", {"operation": "session.create", "input": {"cwd": "{WORK}"}, "idempotencyKey": "k"}),
    call(4, "gjc_session_query", {"sessionId": "x", "query": "session.metadata"}),
]

# MCP 서버 밖(호스트·브로커 재구현)에서 생기는 알려진 차이. 사례 이름의 앞부분(`그룹:번호`)으로 맞춘다. 사유는 PROGRESS.md의 'mcp-serve sdk' 절.
# 알려진 차이는 없다(242-BrokerHostGaps에서 모두 고쳤다). 새 차이는 "다름"으로 나온다.
KNOWN = {}

# ───────── 정규화 ─────────
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
HEX64 = re.compile(r"\b[0-9a-f]{64}\b")
TS = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z")


class Cmp(str):
    """정규화한 응답. `alt`는 키를 정렬한 뒤 정규화한 것(키 순서만 다른 사례를 가린다)."""


def normalize(text, ctx):
    result = Cmp(_normalize(text, ctx))
    result.alt = _normalize(sort_keys(text), ctx)
    return result


def _normalize(text, ctx):
    text = text.replace(ctx["home"], "<HOME>").replace(ctx["work"], "<WORK>")
    text = UUID.sub("<UUID>", text)
    text = HEX64.sub("<HEX64>", text)
    text = TS.sub("<TS>", text)
    text = re.sub(r"\\?\"(endpointGeneration|endpointMtimeMs|pid|indexSeq|startedAt|heartbeatAt|observedAt|at|lastHeartbeatAt)\\?\":\s*[0-9.]+", r'"\1":<N>', text)
    text = re.sub(r"linux:\d+", "linux:<N>", text)
    text = re.sub(r"(\\?\"id\\?\":\\?\")[0-9a-f]{8}(\\?\")", r"\1<ID8>\2", text)
    text = re.sub(r"\\?\"endpointFileId\\?\":\\?\"[^\"\\]*\\?\"", '"endpointFileId":"<ID>"', text)
    text = re.sub(r"ws://127\.0\.0\.1:\d+", "ws://<ADDR>", text)
    text = re.sub(r"\b0\.\d+\.\d+\b", "<VER>", text) if False else text
    return text


# ───────── 실행 ─────────
def sh_kill(ctx):
    subprocess.run(["pkill", "-TERM", "-f", ctx["home"]], stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    subprocess.run(["pkill", "-KILL", "-f", ctx["home"]], stderr=subprocess.DEVNULL)


def setup(mode, run):
    home = f"/tmp/mcs-{TAG}-{mode}{run}"
    work = f"{home}-work"
    ctx = {"home": home, "work": work, "agent": f"{home}/agent", "mode": mode}
    sh_kill(ctx)
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(work, ignore_errors=True)
    shutil.copytree(SEED, home, symlinks=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    if not os.path.lexists(f"{home}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    shutil.rmtree(f"{ctx['agent']}/sdk", ignore_errors=True)
    shutil.rmtree(f"{ctx['agent']}/sessions", ignore_errors=True)
    models = f"{ctx['agent']}/models.yml"
    text = open(models).read()
    open(models, "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", text))
    os.makedirs(work)
    return ctx


def env_of(ctx, extra=None):
    env = dict(os.environ, HOME=ctx["home"], GJC_CODING_AGENT_DIR=ctx["agent"], GJC_NOTIFY="off")
    env.pop("GJC_SDK_BROKER_AUTOSTART", None)
    env.update(extra or {})
    return env


def binary_of(mode):
    return ORIG if mode == "orig" else GJCN


def run_cli(mode, ctx):
    out = {}
    for name, argv in CLI_CASES:
        if ONLY and f"cli:{name}" not in ONLY and "cli" not in ONLY:
            continue
        done = subprocess.run([binary_of(mode)] + argv, env=env_of(ctx), cwd=ctx["work"], capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
        text = f"rc={done.returncode}\n--stdout--\n{done.stdout}--stderr--\n{done.stderr}"
        if mode != "orig":
            text = text.replace("gjcn", "gjc")
        out[f"cli:{name}"] = normalize(text, ctx)
    return out


def run_stdio(mode, ctx, name, script, extra_env=None, extra_args=None):
    """대본을 한 줄씩 보내고 줄 단위 응답을 모아 `(응답 목록, 종료 코드, stderr)`를 돌려준다."""
    proc = subprocess.Popen([binary_of(mode), "mcp-serve", "sdk"] + (extra_args or []), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env=env_of(ctx, extra_env), cwd=ctx["work"])
    import threading, queue
    lines = queue.Queue()
    threading.Thread(target=lambda: [lines.put(l) for l in iter(proc.stdout.readline, b"")] + [lines.put(None)], daemon=True).start()
    sid = None
    results = []
    for item in script:
        if isinstance(item, str) and item.startswith("@@sleep"):
            time.sleep(float(item.split()[1]))
            continue
        raw = item if isinstance(item, str) else json.dumps(item, ensure_ascii=False)
        raw = raw.replace("{WORK}", ctx["work"]).replace("{SID}", sid or "no-session-yet")
        expects = True
        try:
            parsed = json.loads(raw)
            expects = isinstance(parsed, dict) and "id" in parsed
            if not isinstance(parsed, dict):
                expects = False
        except ValueError:
            expects = raw.strip() != ""
        try:
            proc.stdin.write(raw.encode() + b"\n")
            proc.stdin.flush()
        except BrokenPipeError:
            results.append((raw, "(프로세스 종료)"))
            break
        deadline = time.time() + (90 if expects else 1.0)
        got = None
        while time.time() < deadline:
            try:
                got = lines.get(timeout=max(0.05, deadline - time.time()))
            except queue.Empty:
                break
            break
        text = "(응답 없음)" if got is None else (got.decode("utf-8", "replace").strip() if got else "(출력 닫힘)")
        results.append((raw, text))
        if sid is None and "session.create" in raw and '"sessionId' in text:
            m = re.search(r'sessionId\\?":\\?"([^"\\]+)', text)
            if m:
                sid = m.group(1)
    try:
        proc.stdin.close()
    except Exception:
        pass
    try:
        proc.wait(timeout=120)
    except subprocess.TimeoutExpired:
        proc.kill()
    err = proc.stderr.read().decode("utf-8", "replace")
    return results, proc.returncode, err, sid


def run_groups(mode, run):
    ctx = setup(mode, run)
    out = {}
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{ctx['home']}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        out.update(run_cli(mode, ctx))
        for name, script, _ in GROUPS:
            if ONLY and name not in ONLY:
                continue
            results, rc, err, sid = run_stdio(mode, ctx, name, script)
            for i, (req, resp) in enumerate(results):
                text = normalize(resp, ctx)
                if sid:
                    alt = text.alt.replace(sid, "<SID>")
                    text = Cmp(text.replace(sid, "<SID>"))
                    text.alt = alt
                out[f"{name}:{i:02d} {normalize(req, ctx)[:110]}"] = text
            out[f"{name}:exit"] = f"rc={rc}"
        if not ONLY or "attach" in ONLY:
            # 새 홈(브로커 없음)에서 자동 시작 금지.
            for label, extra_env, extra_args in (("env", {"GJC_SDK_BROKER_AUTOSTART": "0"}, None), ("flag", None, ["--attach-only"])):
                fresh = setup(mode, f"-attach-{label}")
                results, rc, err, _ = run_stdio(mode, fresh, "attach", ATTACH_GROUP, extra_env, extra_args)
                for i, (req, resp) in enumerate(results):
                    out[f"attach-{label}:{i:02d} {normalize(req, fresh)[:110]}"] = normalize(resp, fresh)
                out[f"attach-{label}:exit"] = f"rc={rc}"
                sh_kill(fresh)
        # 닫힌 stdin: 요청 없이 바로 끝나면 0.
        results, rc, err, _ = run_stdio(mode, ctx, "empty", [])
        out["empty:exit"] = f"rc={rc}"
    finally:
        mock.terminate()
        sh_kill(ctx)
    return out


def operational_stamp():
    try:
        d = json.load(open(OPERATIONAL))
        return d.get("pid"), d.get("startedAt")
    except Exception as e:
        return str(e)


def sort_keys(text):
    """응답 줄(JSON-RPC)과 그 안의 `content[].text` JSON의 키를 정렬한다. 키 순서만 다른 사례를 가르는 데 쓴다."""
    try:
        outer = json.loads(text)
        for part in (outer.get("result") or {}).get("content", []) if isinstance(outer, dict) else []:
            try:
                part["text"] = json.dumps(json.loads(part["text"]), sort_keys=True, ensure_ascii=False)
            except (ValueError, KeyError, TypeError):
                pass
        return json.dumps(outer, sort_keys=True, ensure_ascii=False)
    except ValueError:
        return text


def main():
    before = operational_stamp()
    orig_runs = [run_groups("orig", i) for i in range(ORIG_RUNS)]
    gjcn = run_groups("gjcn", 0)
    after = operational_stamp()
    keys = list(orig_runs[0].keys())
    for k in gjcn:
        if k not in keys:
            keys.append(k)
    same = diff = unstable = order = known = 0
    for k in keys:
        runs = [r.get(k, "(없음)") for r in orig_runs]
        if len(set(runs)) > 1:
            unstable += 1
            print(f"불안정  {k}")
            continue
        o, g = runs[0], gjcn.get(k, "(없음)")
        if o == g:
            same += 1
        elif getattr(o, "alt", o) == getattr(g, "alt", g):
            order += 1
            print(f"키 순서만 다름  {k}")
            if "--detail" in sys.argv:
                print(f"  원본: {o[:900]}\n  gjcn: {g[:900]}")
        elif k.split(" ")[0] in KNOWN:
            known += 1
            print(f"알려진 차이  {k.split(' ')[0]}: {KNOWN[k.split(' ')[0]]}")
            if "--detail" in sys.argv:
                print(f"  요청: {k}\n  원본: {o[:900]}\n  gjcn: {g[:900]}")
        else:
            diff += 1
            print(f"다름  {k}\n  원본: {o[:700]}\n  gjcn: {g[:700]}")
    print(f"\n사례 {len(keys)}개: 같음 {same}, 키 순서만 다름 {order}, 알려진 차이 {known}, 다름 {diff}, 원본이 흔들려 제외 {unstable}")
    print(f"운영 broker.json 전 {before} 후 {after}: {'동일' if before == after else '다름!'}")
    sys.exit(0 if diff == 0 and before == after else 1)


if __name__ == "__main__":
    main()
