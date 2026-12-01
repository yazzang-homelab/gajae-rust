#!/usr/bin/env python3
"""debug 도구 대조: 모의 모델의 도구 호출 대본(`작업도구: debug|<JSON> ;; …`)을 원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 같게 주고,
모델에 간 요청·도구 결과 글·세션 엔트리를 견준다(`remote_tools_probe.py`와 같은 방식). 이 호스트에는 gdb·lldb-dap·dlv·debugpy가 없어
`parity/dap_mock_adapter.py`(모의 DAP 어댑터)를 `lldb-dap`·`dlv` 이름으로 PATH 앞에 둔다. 실제 외부 서비스·홈 파일은 건드리지 않는다.

사용: debug_probe.py <out_dir> <binary> <시나리오>          시나리오를 돌려 <out_dir>에 결과를 쓴다(`-p --model mock/m`)
      debug_probe.py --compare <orig_dir> <gjcn_dir>        두 결과를 견준다
      debug_probe.py --all <out_root> <orig_bin> <gjcn_bin>  모든 시나리오를 두 바이너리로 돌려 견준다
"""
import json, os, shutil, signal, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import remote_tools_probe as rt  # noqa: E402

ROOT = rt.ROOT
MOCK = f"{ROOT}/parity/dap_mock_adapter.py"
rt.TOOLS = ("debug",)
PORT = int(os.environ.get("DEBUG_PROBE_PORT", "18891"))
rt.PORT = PORT


def d(**a):
    return rt.call("debug", **a)


def script(*calls):
    return rt.script(*calls)


def setup(work, home, out, adapters=("lldb-dap", "dlv")):
    for n in range(1, 4):
        pass
    open(f"{work}/prog.c", "w").write("".join(f"line {i}\n" for i in range(1, 21)))
    open(f"{work}/prog.go", "w").write("package main\n")
    os.makedirs(f"{work}/sub")
    if adapters:
        os.makedirs(f"{out}/bin")
        for n in adapters:
            p = f"{out}/bin/{n}"
            open(p, "w").write(f'#!/bin/sh\nexec python3 {MOCK} "$@"\n')
            os.chmod(p, 0o755)


def setup_none(work, home, out):
    setup(work, home, out, adapters=())


def setup_gdb_too(work, home, out):
    setup(work, home, out, adapters=("lldb-dap", "dlv", "gdb"))


L = lambda **a: d(action="launch", program="prog.c", **a)

SCENARIOS = {
    "basic": (script(
        L(), d(action="sessions"),
        d(action="set_breakpoint", file="prog.c", line=5), d(action="set_breakpoint", file="prog.c", line=13, condition="x > 1"),
        d(action="set_breakpoint", function="main"), d(action="set_breakpoint", function="ghost", condition="n == 2"),
        d(action="continue"), d(action="stack_trace"), d(action="stack_trace", levels=1), d(action="threads"), d(action="scopes"),
        d(action="scopes", frame_id=1001), d(action="variables", scope_id=2001), d(action="variables", variable_ref=2003), d(action="variables", scope_id=9),
        d(action="evaluate", expression="p"), d(action="evaluate", expression="bare", context="watch"), d(action="evaluate", expression="boom"),
        d(action="step_over"), d(action="step_in"), d(action="step_out"),
        d(action="remove_breakpoint", file="prog.c", line=5), d(action="remove_breakpoint", function="main"), d(action="remove_breakpoint", function="ghost"),
        d(action="output"), d(action="sessions"), d(action="pause"), d(action="continue"), d(action="continue"), d(action="sessions"),
        d(action="terminate"), d(action="terminate"), d(action="sessions"), d(action="output")), setup),
    "errors": (script(
        d(action="stack_trace"), d(action="terminate"), d(action="sessions"), d(action="output"), d(action="continue"), d(action="set_breakpoint", file="prog.c", line=1),
        d(action="launch"), d(action="launch", program="sub"), d(action="launch", program=".", cwd="sub"), d(action="launch", program="prog.c", adapter="nope"),
        d(action="launch", program="prog.c", adapter="gdb"), d(action="attach"), d(action="attach", pid=1, adapter="gdb"),
        d(action="launch", program="prog.c", cwd="missing-dir"),
        L(), L(), d(action="variables"), d(action="set_breakpoint"), d(action="set_breakpoint", file="prog.c"), d(action="remove_breakpoint"),
        d(action="evaluate"), d(action="custom_request"), d(action="set_instruction_breakpoint"), d(action="data_breakpoint_info"),
        d(action="set_data_breakpoint"), d(action="remove_data_breakpoint"), d(action="remove_instruction_breakpoint"),
        d(action="disassemble"), d(action="disassemble", instruction_count=2, memory_reference="0x1000", timeout=7), d(action="read_memory"), d(action="read_memory", memory_reference="0x10"),
        d(action="write_memory"), d(action="write_memory", memory_reference="0x10"), d(action="scopes"), d(action="variables", variable_ref=2003, timeout=1),
        d(action="terminate")), setup_gdb_too),
    "caps": (script(
        L(), d(action="disassemble", instruction_count=4), d(action="disassemble", instruction_count=3, memory_reference="0x2000", offset=4, instruction_offset=-1, resolve_symbols=True),
        d(action="read_memory", memory_reference="0x1000", count=50), d(action="read_memory", memory_reference="0x1000", count=5, offset=2),
        d(action="write_memory", memory_reference="0x1000", data="AQID", allow_partial=True), d(action="write_memory", memory_reference="0x1000", data="AQID", offset=4),
        d(action="modules"), d(action="modules", start_module=1, module_count=1), d(action="loaded_sources"),
        d(action="set_instruction_breakpoint", instruction_reference="0x1000", offset=8, condition="a", hit_condition="3"), d(action="set_instruction_breakpoint", instruction_reference="0x0800"),
        d(action="remove_instruction_breakpoint", instruction_reference="0x1000", offset=8), d(action="remove_instruction_breakpoint", instruction_reference="0x0800"),
        d(action="data_breakpoint_info", name="x"), d(action="data_breakpoint_info", name="none", variable_ref=2001, frame_id=1000),
        d(action="set_data_breakpoint", data_id="var:x", access_type="write", condition="c"), d(action="set_data_breakpoint", data_id="var:y", hit_condition="2"), d(action="remove_data_breakpoint", data_id="var:x"),
        d(action="custom_request", command="custom", arguments={"a": 1, "b": [1, 2]}), d(action="custom_request", command="custom"), d(action="custom_request", command="nope"),
        d(action="terminate")), setup),
    "minimal": (script(
        L(), d(action="disassemble", instruction_count=4), d(action="read_memory", memory_reference="1", count=1), d(action="write_memory", memory_reference="1", data="AA"),
        d(action="modules"), d(action="loaded_sources"), d(action="set_instruction_breakpoint", instruction_reference="1"), d(action="remove_instruction_breakpoint", instruction_reference="1"),
        d(action="data_breakpoint_info", name="x"), d(action="set_data_breakpoint", data_id="x"), d(action="remove_data_breakpoint", data_id="x"), d(action="terminate")), setup),
    "hang": (script(
        L(args=["--hang"]), d(action="continue", timeout=5), d(action="sessions"), d(action="evaluate", expression="hang", timeout=5), d(action="step_over", timeout=5),
        d(action="pause", timeout=5), d(action="terminate")), setup),
    "exit": (script(
        L(args=["--exit"]), d(action="continue"), d(action="sessions"), d(action="stack_trace"), d(action="threads"), L(), d(action="terminate")), setup),
    "terminal": (script(
        L(args=["--terminal"]), d(action="output"), d(action="terminate"), L(args=["--terminal-escape"]), d(action="output"), d(action="terminate"),
        L(args=["--terminal"], cwd="sub"), d(action="output"), d(action="terminate")), setup),
    "launcherr": (script(L(args=["--launcherr"]), d(action="sessions"), d(action="stack_trace")), setup),
    "crash": (script(L(args=["--crash"]), d(action="sessions"), L(), d(action="terminate")), setup),
    "none": (script(L(), d(action="attach", pid=5), d(action="launch", program="prog.c", adapter="debugpy")), setup_none),
    "dlv": (script(d(action="launch", program="prog.go"), d(action="sessions"), d(action="set_breakpoint", file="prog.go", line=7), d(action="continue"), d(action="stack_trace"), d(action="terminate")), setup),
    "attach": (script(d(action="attach", pid=42), d(action="sessions"), d(action="stack_trace"), d(action="terminate"), d(action="attach", port=4711, host="h", adapter="dlv"), d(action="sessions"), d(action="terminate")), setup),
    "noconfig": (script(L(), d(action="sessions"), d(action="set_breakpoint", file="prog.c", line=4), d(action="continue"), d(action="terminate")), setup),
    "pending": (script(L(), d(action="terminate")), setup),
}
ENVS = {"minimal": {"MOCK_DAP_CAPS": "minimal"}, "noconfig": {"MOCK_DAP_CAPS": "noconfig"}}


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent")
    os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    prompt, setup_fn = SCENARIOS[scenario]
    setup_fn(work, home, out)
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    path = f"{out}/bin:{os.environ['PATH']}" if os.path.isdir(f"{out}/bin") else os.environ["PATH"]
    env = {"PATH": path, "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **rt.GIT_ENV, **ENVS.get(scenario, {})}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    open(f"{out}/files.txt", "w").write("")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건")


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        rt.compare(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "--all":
        root, orig, new = sys.argv[2:5]
        for name in SCENARIOS:
            run(f"{root}/{name}-orig", orig, name)
            run(f"{root}/{name}-new", new, name)
            print(f"== {name}")
            rt.compare(f"{root}/{name}-orig", f"{root}/{name}-new")
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3])
