#!/usr/bin/env python3
"""MCP 클라이언트 대조: 모의 MCP 서버(parity/mock_mcp.py)와 모의 모델 서버(bench/discord_ask_mock.py)로
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)을 각각 격리된 HOME·작업 폴더에서 print 모드(`-p --mode json --model mock/m`)로 돌려
모델에 간 요청(도구 목록·시스템 프롬프트·메시지), MCP 서버가 받은 요청, 도구 결과, 세션 엔트리를 견준다.

사용:
  mcp_probe.py run <out_dir> <binary> <시나리오>             한 시나리오를 돌려 <out_dir>에 날것 결과를 둔다
  mcp_probe.py dump <out_dir> <시나리오> <파일>               정규화한 결과를 <파일>에 쓴다
  mcp_probe.py compare <시나리오>…|all                        parity/out/mcp/<시나리오>-orig.txt·-gjcn.txt·-compare.txt를 만든다
                                                             (환경변수 MCP_PROBE_ORIG_ONLY=1이면 원본만, MCP_PROBE_GJCN_ONLY=1이면 재구현만 다시 돌린다)
격리: HOME·GJC_CODING_AGENT_DIR는 <out>/home 아래, 작업 폴더는 <out>/work. 운영 `/root/.gjc`는 건드리지 않는다.
외부 서버는 부르지 않는다(모의 서버만 127.0.0.1에 띄운다).
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = f"{ROOT}/gjcn/target/debug/gjcn"
OUT_DIR = f"{ROOT}/parity/out/mcp"
MODEL_PORT = int(os.environ.get("MCP_PROBE_PORT", "18891"))
MCP_PORT = int(os.environ.get("MCP_PROBE_MCP_PORT", "18892"))
MOCK_MCP = f"{ROOT}/parity/mock_mcp.py"
PY = sys.executable


def call(tool, **args):
    return f"{tool}|{json.dumps(args, ensure_ascii=False)}"


def script(*calls):
    return "작업도구: " + " ;; ".join(calls)


def stdio_server(out, *extra):
    return {"command": PY, "args": [MOCK_MCP, "--stdio", "--log", f"{out}/mcp.log", *extra]}


def http_server(*extra_headers, **kw):
    cfg = {"type": "http", "url": f"http://127.0.0.1:{MCP_PORT}/mcp"}
    cfg.update(kw)
    return cfg


def write_json(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(json.dumps(value, indent=2, ensure_ascii=False))


def user_mcp(ctx, servers, **extra):
    write_json(f"{ctx['home']}/agent/mcp.json", {"mcpServers": servers, **extra})


def project_mcp(ctx, servers, **extra):
    write_json(f"{ctx['work']}/.gjc/mcp.json", {"mcpServers": servers, **extra})


def config_yml(ctx, text):
    open(f"{ctx['home']}/agent/config.yml", "w").write(text)


ALL_TOOLS = script(call("mcp__mock_echo", text="안녕"), call("mcp__mock_fail"), call("mcp__mock_pixel"), call("mcp__mock_weird_name_v", n=7), call("mcp__mock_schema_probe", mode="a"))
ECHO = script(call("mcp__mock_echo", text="안녕"))


def sc_stdio(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"])})


def sc_stdio_defer(ctx):
    sc_stdio(ctx)
    config_yml(ctx, "mcp:\n  discoveryDeferAutoload: true\n")


def sc_stdio_nodisc(ctx):
    sc_stdio(ctx)
    config_yml(ctx, "tools:\n  discoveryMode: 'off'\n")


def sc_stdio_mcponly(ctx):
    sc_stdio(ctx)
    config_yml(ctx, "tools:\n  discoveryMode: 'off'\nmcp:\n  discoveryMode: true\n")


def sc_stdio_defaults(ctx):
    sc_stdio(ctx)
    config_yml(ctx, "mcp:\n  discoveryDeferAutoload: true\n  discoveryDefaultServers: [mock]\n")


def sc_stdio_page(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"], "--page")})


def sc_stdio_resources(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"], "--resources")})


def sc_stdio_changed(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"], "--notify-changed")})


def sc_stdio_env(ctx):
    user_mcp(ctx, {"mock": {**stdio_server(ctx["out"], "--prefix", "${MCP_PROBE_PREFIX:-dflt}-"), "env": {"MCP_PROBE_X": "${MCP_PROBE_VAL}", "TOKEN_X": "${MY_SECRET_TOKEN}"}}})


def sc_two_servers(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"]), "other": {"command": PY, "args": [MOCK_MCP, "--stdio", "--log", f"{ctx['out']}/mcp2.log", "--prefix", "O-"]}})


def sc_slow(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"], "--delay", "1.5")})


def sc_slow_timeout(ctx):
    user_mcp(ctx, {"mock": {**stdio_server(ctx["out"], "--delay", "1.0"), "timeout": 5000}})


def sc_missing_cmd(ctx):
    user_mcp(ctx, {"mock": {"command": "/nonexistent/mcp-server-xyz", "args": []}})


def sc_bad_json(ctx):
    open(f"{ctx['home']}/agent/mcp.json", "w").write("{ not json")


def sc_hang(ctx):
    user_mcp(ctx, {"mock": {**stdio_server(ctx["out"], "--hang-call"), "timeout": 1500}})


def sc_disabled(ctx):
    user_mcp(ctx, {"mock": {**stdio_server(ctx["out"]), "enabled": False}, "off": {**stdio_server(ctx["out"]), "autoload": False}}, disabledServers=["x"])


def sc_disabled_list(ctx):
    user_mcp(ctx, {"mock": stdio_server(ctx["out"])}, disabledServers=["mock"])


def sc_invalid(ctx):
    user_mcp(ctx, {"mock": {"command": PY, "url": "http://127.0.0.1:1/x"}, "nocmd": {"type": "stdio"}, "nourl": {"type": "http"}})


def sc_project_stdio(ctx):
    project_mcp(ctx, {"mock": stdio_server(ctx["out"])})


def sc_project_stdio_ok(ctx):
    project_mcp(ctx, {"mock": stdio_server(ctx["out"])})
    config_yml(ctx, "mcp:\n  enableProjectConfig: true\n")


def sc_project_off(ctx):
    project_mcp(ctx, {"mock": http_server()})
    config_yml(ctx, "mcp:\n  enableProjectConfig: false\n")


def sc_project_user_override(ctx):
    project_mcp(ctx, {"mock": {**http_server(), "url": f"http://127.0.0.1:{MCP_PORT}/mcp"}})
    user_mcp(ctx, {"mock": stdio_server(ctx["out"], "--prefix", "U-")})
    config_yml(ctx, "mcp:\n  enableProjectConfig: true\n")


def sc_root_mcp_json(ctx):
    write_json(f"{ctx['work']}/.mcp.json", {"mcpServers": {"mock": stdio_server(ctx["out"])}})
    write_json(f"{ctx['work']}/mcp.json", {"mcpServers": {"mock": stdio_server(ctx["out"])}})


def sc_dot_mcp(ctx):
    write_json(f"{ctx['home']}/agent/.mcp.json", {"mcpServers": {"mock": stdio_server(ctx["out"])}})


def sc_http(ctx):
    user_mcp(ctx, {"mock": http_server()})


def sc_http_sse_flag(ctx):
    user_mcp(ctx, {"mock": http_server(type="sse")})


def sc_http_headers(ctx):
    user_mcp(ctx, {"mock": http_server(headers={"X-Mock": "${MCP_PROBE_HDR:-hdr-default}", "Authorization": "Bearer ${MCP_PROBE_NOPE:-lit}"})})


def sc_http_auth(ctx):
    user_mcp(ctx, {"mock": http_server(headers={"X-Mock": "need"})})


def sc_http_refused(ctx):
    user_mcp(ctx, {"mock": {"type": "http", "url": "http://127.0.0.1:1/mcp"}})


def sc_http_notype(ctx):
    user_mcp(ctx, {"mock": {"url": f"http://127.0.0.1:{MCP_PORT}/mcp"}})


def sc_http_legacy_pref(ctx):
    user_mcp(ctx, {"mock": http_server(protocol="legacy")})


def sc_root_http(ctx):
    write_json(f"{ctx['work']}/mcp.json", {"mcpServers": {"mock": http_server(protocol="legacy")}})
    config_yml(ctx, "mcp:\n  enableProjectConfig: true\n")


def sc_http_hang(ctx):
    user_mcp(ctx, {"mock": {**http_server(), "timeout": 1500}})


def sc_http_strict(ctx):
    user_mcp(ctx, {"mock": http_server(protocol="2026-07-28")})


# 시나리오: (프롬프트, 준비, 모의 HTTP 서버 옵션(None이면 안 띄움), 추가 환경변수)
SCENARIOS = {
    "stdio": (ALL_TOOLS, sc_stdio, None, {}),
    "stdio-defer": (ALL_TOOLS, sc_stdio_defer, None, {}),
    "stdio-nodisc": (ALL_TOOLS, sc_stdio_nodisc, None, {}),
    "stdio-mcponly": (ALL_TOOLS, sc_stdio_mcponly, None, {}),
    "stdio-defaults": (ALL_TOOLS, sc_stdio_defaults, None, {}),
    "stdio-page": (ECHO, sc_stdio_page, None, {}),
    "stdio-resources": (ECHO, sc_stdio_resources, None, {}),
    "stdio-changed": (script(call("mcp__mock_echo", text="a"), call("mcp__mock_added")), sc_stdio_changed, None, {}),
    "stdio-env": (ECHO, sc_stdio_env, None, {"MCP_PROBE_VAL": "v1", "MY_SECRET_TOKEN": "s3"}),
    "two-servers": (script(call("mcp__mock_echo", text="a"), call("mcp__other_echo", text="b")), sc_two_servers, None, {}),
    "slow": ("안녕", sc_slow, None, {}),
    "slow-timeout": (ECHO, sc_slow_timeout, None, {}),
    "missing-cmd": ("안녕", sc_missing_cmd, None, {}),
    "bad-json": ("안녕", sc_bad_json, None, {}),
    "hang": (script(call("mcp__mock_echo", text="a")), sc_hang, None, {}),
    "disabled": ("안녕", sc_disabled, None, {}),
    "disabled-list": ("안녕", sc_disabled_list, None, {}),
    "invalid": ("안녕", sc_invalid, None, {}),
    "project-stdio": ("안녕", sc_project_stdio, None, {}),
    "project-stdio-ok": (ECHO, sc_project_stdio_ok, None, {}),
    "project-http": (ECHO, lambda c: project_mcp(c, {"mock": http_server()}), [], {}),
    "project-off": ("안녕", sc_project_off, [], {}),
    "project-override": (ECHO, sc_project_user_override, [], {}),
    "root-mcp-json": ("안녕", sc_root_mcp_json, None, {}),
    "dot-mcp": ("안녕", sc_dot_mcp, None, {}),
    "http-legacy": (ALL_TOOLS, sc_http, [], {}),
    "http-legacy-sse": (ALL_TOOLS, sc_http, ["--sse"], {}),
    "http-modern": (ALL_TOOLS, sc_http, ["--era", "modern"], {}),
    "http-modern-sse": (ALL_TOOLS, sc_http, ["--era", "modern", "--sse"], {}),
    "http-sse-type": (ECHO, sc_http_sse_flag, [], {}),
    "http-headers": (ECHO, sc_http_headers, ["--require-header", "X-Mock=hdr-default"], {}),
    "http-headers-env": (ECHO, sc_http_headers, ["--require-header", "X-Mock=from-env"], {"MCP_PROBE_HDR": "from-env"}),
    "http-auth-fail": ("안녕", sc_http_auth, ["--require-header", "X-Mock=other"], {}),
    "http-refused": ("안녕", sc_http_refused, None, {}),
    "http-notype": (ECHO, sc_http_notype, [], {}),
    "http-legacy-pref": (ECHO, sc_http_legacy_pref, ["--era", "modern"], {}),
    "http-strict-legacy": ("안녕", sc_http_strict, [], {}),
    "http-strict-modern": (ECHO, sc_http_strict, ["--era", "modern"], {}),
    "root-http": ("안녕", sc_root_http, ["--era", "modern"], {}),
    "http-hang": (script(call("mcp__mock_echo", text="a")), sc_http_hang, ["--hang-call"], {}),
    "http-page": (ECHO, sc_http, ["--page"], {}),
    "http-resources": (ECHO, sc_http, ["--resources"], {}),
}


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{MODEL_PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    prompt, setup, http_opts, extra_env = SCENARIOS[scenario]
    ctx = {"home": home, "work": work, "out": out}
    setup(ctx)
    dump = f"{out}/requests.jsonl"
    procs = []
    mock = subprocess.Popen([PY, f"{ROOT}/bench/discord_ask_mock.py", str(MODEL_PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    procs.append(mock)
    if http_opts is not None:
        procs.append(subprocess.Popen([PY, MOCK_MCP, "--http", str(MCP_PORT), "--log", f"{out}/mcp.log", *http_opts]))
    time.sleep(0.6)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **extra_env}
    try:
        p = subprocess.run([binary, "-p", "--mode", "json", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=int(os.environ.get('MCP_PROBE_TIMEOUT','180')))
    finally:
        time.sleep(0.5)  # 클라이언트가 닫은 stdio 서버가 EOF를 로그에 쓸 시간(경합 방지)
        for proc in procs:
            proc.send_signal(signal.SIGTERM)
        for proc in procs:
            proc.wait(timeout=10)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, home) for f in glob.glob(f"{home}/**/*", recursive=True) if os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    # 자식 프로세스가 남았는지(원본은 세션을 닫을 때 stdio 서버를 끝낸다).
    left = subprocess.run(["pgrep", "-f", f"{out}/mcp"], capture_output=True, text=True).stdout.split()
    open(f"{out}/leftover.txt", "w").write(f"{len(left)}\n")
    print(f"{os.path.basename(binary)} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, 남은 서버 프로세스 {len(left)}")


def norm(text, out):
    text = text.replace(out, "<OUT>")
    text = re.sub(r"/tmp/[^\"'\s]*?/(?:orig|gjcn)/", "<OUT>/", text)
    text = re.sub(r"<workspace-tree>.*?</workspace-tree>", "<workspace-tree/>", text, flags=re.S)
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"the local time is \d\d:\d\d", "the local time is HH:MM", text)
    text = re.sub(r"sess-\d+", "sess-<PID>", text)
    text = re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:<PORT>", text)
    text = re.sub(r'"(duration|durationMs|ttft)": ?[\d.]+', r'"\1":N', text)
    return text


def section(title, lines):
    return [f"## {title}"] + list(lines) + [""]


def summarize(out):
    rows = []
    dump = f"{out}/requests.jsonl"
    reqs = [json.loads(l) for l in open(dump)] if os.path.exists(dump) else []
    prev_tools = prev_system = None
    for i, req in enumerate(reqs):
        msgs = req.get("messages", [])
        tools = [norm(json.dumps(t, ensure_ascii=False, sort_keys=True), out) for t in req.get("tools", [])]
        rows += section(f"요청 {i} 도구 목록", tools if tools != prev_tools else ["(앞 요청과 같음)"])
        prev_tools = tools
        system = msgs[0]["content"] if msgs and msgs[0]["role"] == "system" else None
        system = norm(system if isinstance(system, str) else json.dumps(system, ensure_ascii=False), out)
        rows += section(f"요청 {i} 시스템 프롬프트", [system] if system != prev_system else ["(앞 요청과 같음)"])
        prev_system = system
        rows += section(f"요청 {i} 메시지", [norm(json.dumps(m, ensure_ascii=False, sort_keys=True), out) for m in msgs[1:]])
    mcp = []
    for name in ("mcp.log", "mcp2.log"):
        path = f"{out}/{name}"
        if os.path.exists(path):
            for line in open(path):
                e = json.loads(line)
                for key in ("headers",):
                    if key in e:
                        e[key] = {k: v for k, v in e[key].items() if k not in ("accept-encoding",)}
                mcp.append(norm(f"{name} " + json.dumps(e, ensure_ascii=False, sort_keys=True), out))
    rows += section("MCP 서버가 받은 메시지", mcp)
    # 세션 엔트리
    files = glob.glob(f"{out}/home/agent/sessions/**/*.jsonl", recursive=True)
    entries = []
    for line in open(files[0]) if files else []:
        e = json.loads(line)
        for k in ("id", "parentId", "timestamp", "cwd", "toolCallId"):
            e.pop(k, None)
        if isinstance(e.get("message"), dict):
            for k in ("timestamp", "usage", "responseId", "toolCallId"):
                e["message"].pop(k, None)
            # promptPrefix.hash는 원본이 JS 객체 JSON.stringify 바이트에 거는 값이라 재구현과 다른 것으로 알려져 있다(host.rs 문서). 모양만 견준다.
            if isinstance(e["message"].get("promptPrefix"), dict):
                e["message"]["promptPrefix"].pop("hash", None)
        entries.append(norm(json.dumps(e, ensure_ascii=False, sort_keys=True), out))
    rows += section("세션 엔트리", entries)
    # print 모드 json 출력의 도구 실행 이벤트
    events = []
    for line in open(f"{out}/stdout.txt", errors="replace"):
        try:
            e = json.loads(line)
        except Exception:
            events.append("RAW " + norm(line.rstrip(), out)); continue
        if e.get("type") in ("tool_execution_start", "tool_execution_end"):
            for k in ("timestamp", "toolCallId"):
                e.pop(k, None)
            events.append(norm(json.dumps(e, ensure_ascii=False, sort_keys=True), out))
    rows += section("도구 실행 이벤트", events)
    rows += section("stderr", [norm(l, out) for l in open(f"{out}/stderr.txt", errors="replace").read().splitlines()])
    rows += section("남은 서버 프로세스", [open(f"{out}/leftover.txt").read().strip()])
    base = ("agent/agent.db", "agent/models.db", "agent/gpu_cache.json", "agent/models.yml", "agent/sdk/", "agent/gjc-error", "agent/config.yml", "agent/mcp.json", "agent/.mcp.json")
    norm_files = sorted(re.sub(r"sessions/[^/]+/[^/]+\.jsonl", "sessions/<S>.jsonl", re.sub(r"sessions/[^/]+/[^/]+/", "sessions/<S>/", f)) for f in open(f"{out}/files.txt").read().split("\n") if f and not f.startswith(base) and "history.db" not in f and "agent.db" not in f)
    rows += section("파일 목록", norm_files)
    return rows


def write_dump(out, scenario, path):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(f"# 시나리오 {scenario}\n" + "\n".join(summarize(out)) + "\n")


def compare_dumps(a, b):
    la, lb = open(a).read().split("\n"), open(b).read().split("\n")
    out = []
    import difflib
    diff = list(difflib.unified_diff(la, lb, "원본", "재구현", lineterm="", n=1))
    if not diff:
        return "전부 같음\n"
    return "\n".join(l if len(l) < 1500 else l[:1500] + "…" for l in diff) + f"\n다른 곳 있음 ({len([l for l in diff if l.startswith(('+', '-')) and not l.startswith(('+++', '---'))])}줄)\n"


def compare(names):
    os.makedirs(OUT_DIR, exist_ok=True)
    only_orig, only_gjcn = os.environ.get("MCP_PROBE_ORIG_ONLY"), os.environ.get("MCP_PROBE_GJCN_ONLY")
    for name in names:
        for label, binary, skip in (("orig", ORIG, only_gjcn), ("gjcn", GJCN, only_orig)):
            if skip:
                continue
            work = f"/tmp/mcp-probe/{label}/{name}"
            run(work, binary, name)
            write_dump(work, name, f"{OUT_DIR}/{name}-{label}.txt")
        a, b = f"{OUT_DIR}/{name}-orig.txt", f"{OUT_DIR}/{name}-gjcn.txt"
        if not (os.path.exists(a) and os.path.exists(b)):
            continue
        result = compare_dumps(a, b)
        open(f"{OUT_DIR}/{name}-compare.txt", "w").write(result)
        print(f"== {name}: {result.splitlines()[-1]}")


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "run":
        run(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "dump":
        write_dump(sys.argv[2], sys.argv[3], sys.argv[4])
    elif cmd == "compare":
        names = list(SCENARIOS) if sys.argv[2:] == ["all"] else sys.argv[2:]
        compare(names)
    else:
        sys.exit(__doc__)
