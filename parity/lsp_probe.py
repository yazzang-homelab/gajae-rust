#!/usr/bin/env python3
"""lsp 도구 대조: 모의 LSP 서버(`parity/mock_lsp.py`)를 사용자 설정(`<agentDir>/lsp.json`)으로 물려, 같은 도구 호출 대본을
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 돌려 도구 결과 글·세션 엔트리·서버가 받은 메시지를 견준다.

사용: lsp_probe.py <out_dir> <binary> <시나리오>        시나리오를 돌려 <out_dir>에 결과를 쓴다(`-p --model mock/m`)
      lsp_probe.py --compare <orig_dir> <gjcn_dir>      두 결과를 견준다
      lsp_probe.py --texts <out_dir>                    도구 호출별 결과 글을 찍는다
격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래, 작업 폴더는 <out_dir>/work. 운영 `/root/.gjc`는 건드리지 않는다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import remote_tools_probe as rtp

ROOT = rtp.ROOT
PORT = int(os.environ.get("LSP_PROBE_PORT", "18942"))
rtp.TOOLS = ("lsp",)
MOCK = f"{ROOT}/parity/mock_lsp.py"

A = "import b\ndef foo\n  sub inner\ndef bar\nfoo ERR here\ncall foo and foo\nWARN x\nINFO y TODO z\nnone arr\n"
B = "import a\ndef baz\nfoo baz\n"
FLAT = "def f1\n  sub s1\n"


def L(**a):
    return ["lsp", a]


def setup(work, home, out, servers=True, extra=None):
    open(f"{work}/a.mock", "w").write(A)
    open(f"{work}/b.mock", "w").write(B)
    open(f"{work}/flat.mock", "w").write(FLAT)
    os.makedirs(f"{work}/sub")
    open(f"{work}/sub/c.mock", "w").write("import a\nERR c\n")
    open(f"{work}/plain.txt", "w").write("hello\n")
    if servers:
        cfg = {"servers": {"mock-lsp": {"command": "python3", "args": [MOCK], "fileTypes": [".mock"], "rootMarkers": ["."]}}}
        if extra:
            cfg["servers"]["mock-lsp"].update(extra)
        os.makedirs(f"{home}/.gjc/agent", exist_ok=True)
        open(f"{home}/.gjc/agent/lsp.json", "w").write(json.dumps(cfg))


def setup_none(work, home, out):
    setup(work, home, out, servers=False)


def setup_linter(work, home, out):
    setup(work, home, out, extra={"isLinter": True})


def setup_progress(work, home, out):
    setup(work, home, out, extra={"args": [MOCK, "--progress"]})


def setup_crash(work, home, out):
    setup(work, home, out)


SCENARIOS = {
    "none": ([L(action="status"), L(action="diagnostics", file="a.mock"), L(action="hover", file="a.mock", line=2, symbol="foo"), L(action="capabilities"), L(action="request", query="x/y"), L(action="reload", file="*"),
              L(action="symbols", file="*", query="f"), L(action="rename_file", file="a.mock", new_name="z.mock")], setup_none),
    "basic": ([L(action="status"), L(action="diagnostics", file="a.mock"), L(action="diagnostics", file="b.mock"), L(action="diagnostics", file="plain.txt"), L(action="diagnostics", file="a.m*"),
               L(action="diagnostics", file="nope/*.mock"), L(action="diagnostics", file="a.mock", timeout=1), L(action="diagnostics")], setup),
    # 글롭 순서는 디렉터리 항목 순서(실행마다 다름)를 따른다: 줄 집합만 견준다.
    "glob": ([L(action="diagnostics", file="*.mock"), L(action="diagnostics", file="**/*.mock")], setup),
    "nav": ([L(action="definition", file="a.mock", line=5, symbol="foo"), L(action="definition", file="a.mock", line=6, symbol="foo#2"), L(action="definition", file="a.mock", line=5),
             L(action="definition", file="a.mock", line=5, symbol="nothere"), L(action="definition", file="a.mock", line=6, symbol="foo#3"), L(action="type_definition", file="a.mock", line=5, symbol="foo"),
             L(action="implementation", file="a.mock", line=5, symbol="foo"), L(action="references", file="a.mock", line=5, symbol="foo"), L(action="references", file="a.mock", line=9, symbol="none"),
             L(action="hover", file="a.mock", line=5, symbol="foo"), L(action="hover", file="a.mock", line=9, symbol="none"), L(action="hover", file="a.mock", line=9, symbol="arr"),
             L(action="hover", file="a.mock", line=1), L(action="hover", file="nofile.mock", line=1), L(action="symbols", file="a.mock"), L(action="symbols", file="flat.mock"), L(action="symbols", file="b.mock", line=1, symbol="zz"),
             L(action="symbols", file="*", query="f"), L(action="symbols", file="*", query="zzzz"), L(action="symbols", file="*"), L(action="symbols", query="x")], setup),
    "actions": ([L(action="hover", file="a.mock", line=2, symbol="foo"), L(action="code_actions", file="a.mock", line=5, symbol="ERR"), L(action="code_actions", file="a.mock", line=5, symbol="ERR", query="quickfix"), L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True, query="0"),
                 L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True, query="run mock"), L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True, query="unresolved"),
                 L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True, query="nomatch"), L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True, query="  "), L(action="code_actions", file="a.mock", line=5, symbol="ERR", apply=True)], setup),
    "rename": ([L(action="rename", file="a.mock", line=2, symbol="foo", new_name="qux", apply=False), L(action="rename", file="a.mock", line=2, symbol="foo", new_name="dc_qux", apply=False), L(action="rename", file="a.mock", line=2, symbol="foo"),
                L(action="rename", file="a.mock", line=2, symbol="bar"), L(action="rename", file="a.mock", line=2, symbol="bar", new_name="bar2"), L(action="rename", file="plain.txt", line=1, symbol="hello", new_name="x")], setup),
    "rename-file": ([L(action="rename_file", file="a.mock", new_name="z.mock", apply=False), L(action="rename_file", file="a.mock", new_name="z.mock"), L(action="rename_file", file="nofile.mock", new_name="q.mock"), L(action="rename_file", file="b.mock", new_name="b.mock"),
                     L(action="rename_file", file="b.mock", new_name="flat.mock"), L(action="rename_file", file="sub", new_name="sub2"), L(action="rename_file", file="b.mock"), L(action="diagnostics", file="z.mock")], setup),
    "request": ([L(action="request", query="mock/echo", payload="{\"a\":1}"), L(action="request", query="mock/echo", file="a.mock", line=2, symbol="foo"), L(action="request", query="mock/echo", file="a.mock"), L(action="request", query="mock/echo"),
                 L(action="request", query="nosuch/method"), L(action="request", query="mock/echo", payload="{bad"), L(action="request", query=" "), L(action="request", query="mock/echo", file="plain.txt"),
                 L(action="capabilities"), L(action="capabilities", file="a.mock"), L(action="capabilities", file="plain.txt"), L(action="reload", file="a.mock"), L(action="reload", file="*"), L(action="hover", file="a.mock", line=2, symbol="foo")], setup),
    "linter": ([L(action="definition", file="a.mock", line=5), L(action="references", file="a.mock", line=5), L(action="diagnostics", file="a.mock"), L(action="hover", file="a.mock", line=2)], setup_linter),
    "slow": ([L(action="request", query="mock/slow", payload="{\"seconds\":8}", timeout=5), L(action="hover", file="a.mock", line=2, symbol="foo")], setup),
    "crash": ([L(action="request", query="mock/crash", payload="{}"), L(action="hover", file="a.mock", line=2, symbol="foo")], setup),
    "write2": ([["write", {"path": "w1.mock", "content": "def w\nERR here\nWARN a TODO b\n"}], ["write", {"path": "w2.mock", "content": "def ok\n"}], ["write", {"path": "w1.mock", "content": "def w\nINFO x\n"}], ["write", {"path": "sub/n.mock", "content": "ERR n\n"}]], setup_progress),
    "write": ([["write", {"path": "w1.mock", "content": "def w\nERR here\n"}], ["write", {"path": "w2.mock", "content": "def ok\n"}], ["write", {"path": "w3.txt", "content": "ERR in txt\n"}],
               ["edit", {"path": "a.mock", "edits": [{"loc": "1#", "content": "import b"}]}]], setup),
}


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent")
    os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    calls, prep = SCENARIOS[scenario]
    prep(work, home, out)
    prompt = rtp.script(*[rtp.call(t, **a) for t, a in calls])
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", "MOCK_LSP_LOG": f"{out}/lsp.log", "MOCK_LSP_TS": f"{out}/lsp.ts", **rtp.GIT_ENV}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, work) for f in glob.glob(f"{work}/**/*", recursive=True) if os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    for f in files:
        if f.endswith((".mock", ".txt")):
            shutil.copy(f"{work}/{f}", f"{out}/work-{f.replace('/', '__')}.snap")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건")


def tool_texts(out):
    """도구 호출별 결과 글(도구 호출 순서)."""
    rows = [json.loads(l) for l in open(f"{out}/requests.jsonl")]
    msgs = rows[-1]["messages"]
    return [rtp.norm(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"], ensure_ascii=False)) for m in msgs if m["role"] == "tool"]


def proto_log(out):
    path = f"{out}/lsp.log"
    if not os.path.exists(path):
        return []
    rows = []
    for line in open(path):
        line = re.sub(r'"processId": \d+', '"processId": N', line.rstrip("\n"))
        rows.append(rtp.norm(line))
    return rows


def compare(a, b):
    ta, tb = tool_texts(a), tool_texts(b)
    bad = 0
    print(f"도구 결과 수: 원본 {len(ta)} / 재구현 {len(tb)}")
    order_only = False
    for i in range(max(len(ta), len(tb))):
        x, y = (ta[i] if i < len(ta) else None), (tb[i] if i < len(tb) else None)
        if x != y and x and y and sorted(re.split(r"\n(?=[✔✘])", x)) == sorted(re.split(r"\n(?=[✔✘])", y)):
            order_only = True
            print(f"[결과 {i}] 순서만 다름(디렉터리 항목 순서)")
        elif x != y:
            bad += 1
            print(f"[결과 {i}] 다름\n  원본: {x!r}\n  재구현: {y!r}")
    if order_only and not bad:
        print("글롭 순서만 다름: 서버 메시지·세션 견주기는 건너뜀")
        return
    pa, pb = proto_log(a), proto_log(b)
    print(f"서버가 받은 메시지 수: 원본 {len(pa)} / 재구현 {len(pb)}")
    for i in range(max(len(pa), len(pb))):
        x, y = (pa[i] if i < len(pa) else None), (pb[i] if i < len(pb) else None)
        if x != y:
            bad += 1
            print(f"[메시지 {i}] 다름\n  원본: {x}\n  재구현: {y}")
            if bad > 12:
                break
    sa, sb = rtp.session_lines(a), rtp.session_lines(b)
    print(f"세션 엔트리 수: 원본 {len(sa)} / 재구현 {len(sb)}")
    bad += int(len(sa) != len(sb))
    for i, (x, y) in enumerate(zip(sa, sb)):
        if x != y:
            bad += 1
            rtp.first_diff(x, y, f"세션[{i}]")
    snaps_a = sorted(glob.glob(f"{a}/work-*.snap"))
    snaps_b = sorted(glob.glob(f"{b}/work-*.snap"))
    if [os.path.basename(x) for x in snaps_a] != [os.path.basename(x) for x in snaps_b]:
        bad += 1
        print("작업 폴더 파일 목록 다름", [os.path.basename(x) for x in snaps_a], [os.path.basename(x) for x in snaps_b])
    for x, y in zip(snaps_a, snaps_b):
        if open(x).read() != open(y).read():
            bad += 1
            print(f"파일 내용 다름: {os.path.basename(x)}")
    ra, rb = rtp.summarize(a), rtp.summarize(b)
    for i in range(min(len(ra), len(rb))):
        for key in ("tools", "roles", "system", "tool_defs"):
            if ra[i][key] != rb[i][key]:
                bad += 1
                rtp.first_diff(ra[i][key], rb[i][key], f"[요청 {i}] {key}")
    print("전부 같음" if not bad else f"다른 곳 {bad}개")


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "--texts":
        for i, t in enumerate(tool_texts(sys.argv[2])):
            print(f"--- [{i}]\n{t}")
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else "basic")
