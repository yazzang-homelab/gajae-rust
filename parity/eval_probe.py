#!/usr/bin/env python3
"""eval·python 도구 대조: 모의 모델로 같은 도구 호출 대본(`작업도구: <도구>|<JSON> ;; …`, bench/discord_ask_mock.py)을
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 돌려, 모델에 간 요청·도구 결과 글·세션 엔트리·작업 폴더 파일을 견준다.

사용: eval_probe.py <out_dir> <binary> <시나리오>        시나리오를 돌려 <out_dir>에 결과를 쓴다(`-p --model mock/m`)
      eval_probe.py --compare <orig_dir> <gjcn_dir>      두 결과를 견준다
      eval_probe.py --list                               시나리오 이름
격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래, 작업 폴더는 <out_dir>/work. 운영 `/root/.gjc`는 건드리지 않는다.
시나리오는 (대본, 준비 함수, 추가 환경) 셋이다. 파이썬·bun은 이 호스트에 이미 있는 것만 쓴다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("EVAL_PROBE_PORT", "18941"))
TOOLS = ("eval", "python")


def call(tool, **args):
    return f"{tool}|{json.dumps(args, ensure_ascii=False)}"


def script(*calls):
    return "작업도구: " + " ;; ".join(calls)


def cell(language, code, **kw):
    return {"language": language, "code": code, **kw}


def ev(*cells):
    return call("eval", cells=list(cells))


def none(work, home, out):
    pass


def files(work, home, out):
    open(f"{work}/a.txt", "w").write("alpha\nbeta\ngamma\n")
    open(f"{work}/b.txt", "w").write("alpha\nBETA\ngamma\ndelta\n")
    os.makedirs(f"{work}/sub/deep")
    open(f"{work}/sub/x.txt", "w").write("x\n")
    open(f"{work}/.hidden", "w").write("h\n")
    open(f"{work}/mod.mjs", "w").write("export const answer = 42;\nexport default function hi() { return 'hi'; }\n")


PY = lambda code, **kw: cell("py", code, **kw)
JS = lambda code, **kw: cell("js", code, **kw)

SCENARIOS = {
    # --- JS ---
    "js-basic": (script(ev(JS("1+1")), ev(JS("'text'")), ev(JS("console.log('a', {b: 1}); console.warn('w'); console.error('e'); 7")),
                        ev(JS("const x = 5; let y = [1,2]; class K {}; function f() { return x }; var z = 1")), ev(JS("x + y.length + f()")),
                        ev(JS("return 3")), ev(JS("undefined")), ev(JS("null")), ev(JS("({a:1,b:[1,2,{c:3}]})")), ev(JS("[1,2,3].map(n => n * 2)")),
                        ev(JS("print('hello')")), ev(JS("")), ev(JS("await Promise.resolve(11)"))), files, {}),
    "js-multi": (script(ev(JS("const a = 1; console.log('one')", title="first"), JS("console.log(a + 1)", title="second"), JS("a * 10")),
                        ev(JS("1", title="ok"), JS("")), ev(JS("throw new Error('boom')"), JS("2"))), none, {}),
    "js-errors": (script(ev(JS("throw new Error('boom')")), ev(JS("null.x")), ev(JS("nope()")), ev(JS("var = ;")), ev(JS("throw 'str'")),
                         ev(JS("await tool.nonexistent({})")), ev(JS("await tool.read({})")), ev(JS("Promise.reject(new TypeError('rej'))"))), none, {}),
    "js-reset": (script(ev(JS("var keep = 9")), ev(JS("keep")), ev(JS("typeof keep", reset=True)), ev(JS("var k2 = 1"), JS("k2", reset=True), JS("typeof k2"))), none, {}),
    "js-helpers": (script(ev(JS("await write('out/w.txt', 'hello\\nworld\\n')")), ev(JS("await read('out/w.txt')")), ev(JS("await append('out/w.txt', 'more\\n'); await read('out/w.txt', {offset: 2, limit: 1})")),
                          ev(JS("sort('b\\na\\nc\\na', {unique: true})")), ev(JS("uniq('a\\na\\nb', {count: true})")), ev(JS("counter(['x','y','x'])")),
                          ev(JS("await diff('a.txt', 'b.txt')")), ev(JS("await tree('.', {maxDepth: 2})")), ev(JS("env('FOO', 'bar'); env('FOO')")), ev(JS("Object.keys(env()).includes('FOO')")),
                          ev(JS("await read('nope.txt')")), ev(JS("await read('sub')")), ev(JS("await read('http://x/y')")), ev(JS("await write('x', 5)")),
                          ev(JS("display({a: 1}); display('str'); display(5); 'end'")), ev(JS("display({type:'image', mimeType:'image/png', data:'iVBORw0KGgo='}); 1")),
                          ev(JS("display({type:'image', mimeType:'image/png', data:12})"))), files, {}),
    "js-tools": (script(ev(JS("await tool.read({path: 'a.txt'})")), ev(JS("const r = await tool.read({path: 'a.txt'}); typeof r + ':' + r.length")),
                        ev(JS("await tool.bash({command: 'echo hi'})")), ev(JS("await tool.write({path: 'tw.txt', content: 'q'})")), ev(JS("await tool.find({pattern: '*.txt'})")),
                        ev(JS("await output('nope')"))), files, {}),
    "js-import": (script(ev(JS("import { answer } from './mod.mjs'; answer")), ev(JS("import hi from './mod.mjs'; hi()")), ev(JS("const m = await import('./mod.mjs'); m.answer")),
                         ev(JS("import fs2 from 'node:fs'; typeof fs2.readFileSync")), ev(JS("const t: number = 5; t + 1")), ev(JS("interface A { x: number }\nconst o: A = { x: 3 };\no.x"))), files, {}),
    "js-timeout": (script(ev(JS("await new Promise(r => setTimeout(r, 5000))", timeout=1)), ev(JS("1"))), none, {}),
    "js-timeout-sync": (script(ev(JS("while (true) {}", timeout=1)), ev(JS("2"))), none, {}),
    "js-big": (script(ev(JS("for (let i = 0; i < 3000; i++) console.log('line ' + i + ' ' + 'x'.repeat(40)); 1")), ev(JS("console.log('y'.repeat(2000)); 2")),
                      ev(JS("console.log('é'.repeat(30000)); 3"))), none, {}),
    "js-env-only-py": (script(ev(JS("1"))), none, {"GJC_PY": "py"}),
    "js-disabled": (script(ev(JS("1"))), none, {"GJC_PY": "1"}),
    # --- Python ---
    "py-basic": (script(ev(PY("1+1")), ev(PY("print('text')")), ev(PY("x = 5\nprint(x)")), ev(PY("x * 2")), ev(PY("")), ev(PY("print('a'); print('b', file=__import__('sys').stderr)")),
                        ev(PY("import sys\nsys.stdout.write('no newline')")), ev(PY("'str'")), ev(PY("[1, 2, {'a': None}]")), ev(PY("None")), ev(PY("await __import__('asyncio').sleep(0.01)\n'async ok'")),
                        ev(PY("def f(a):\n    return a + x\nf(1)"))), none, {}),
    "py-multi": (script(ev(PY("a = 1\nprint('one')", title="first"), PY("print(a + 1)", title="second"), PY("a * 10")),
                        ev(PY("1", title="ok"), PY("pass")), ev(PY("1/0"), PY("print(2)"))), none, {}),
    "py-errors": (script(ev(PY("1/0")), ev(PY("raise ValueError('boom')")), ev(PY("undefined_name")), ev(PY("def (:")), ev(PY("import nonexistent_mod")),
                         ev(PY("raise SystemExit(3)")), ev(PY("input('x')"))), none, {}),
    "py-reset": (script(ev(PY("keep = 9")), ev(PY("keep")), ev(PY("'keep' in dir()", reset=True)), ev(PY("k2 = 1"), PY("k2", reset=True), PY("'k2' in dir()"))), none, {}),
    "py-helpers": (script(ev(PY("write('out/w.txt', 'hello\\nworld\\n')")), ev(PY("read('out/w.txt')")), ev(PY("append('out/w.txt', 'more\\n'); read('out/w.txt', offset=2, limit=1)")),
                          ev(PY("sort('b\\na\\nc\\na', unique=True)")), ev(PY("uniq('a\\na\\nb', count=True)")), ev(PY("counter(['x','y','x'])")),
                          ev(PY("diff('a.txt', 'b.txt')")), ev(PY("tree('.', max_depth=2)")), ev(PY("env('FOO', 'bar'); env('FOO')")), ev(PY("'FOO' in env()")),
                          ev(PY("read('nope.txt')")), ev(PY("display({'a': 1}); display('str'); 'end'")), ev(PY("print(pwd if 'pwd' in dir() else 'nopwd')"))), files, {}),
    "py-tools": (script(ev(PY("tool.read({'path': 'a.txt'})")), ev(PY("r = tool.read(path='a.txt'); type(r).__name__ + ':' + str(len(r))")),
                        ev(PY("tool.bash(command='echo hi')")), ev(PY("tool.write(path='tw.txt', content='q')")), ev(PY("tool.find(pattern='*.txt')")),
                        ev(PY("tool.nonexistent({})")), ev(PY("tool.read({})")), ev(PY("tool.read('a')"))), files, {}),
    "py-magics": (script(ev(PY("%pwd")), ev(PY("%cd sub\n%pwd")), ev(PY("!echo shell")), ev(PY("%env HOME_X=1")), ev(PY("%who")), ev(PY("%%bash\necho cellbash"))), files, {}),
    "py-display": (script(ev(PY("class H:\n    def _repr_markdown_(self):\n        return '**md**'\nH()")), ev(PY("class T:\n    def _repr_html_(self):\n        return '<b>bold</b><p>para</p>'\nT()")),
                          ev(PY("class J:\n    def _repr_json_(self):\n        return {'k': 1}\nJ()")), ev(PY("import base64\nclass P:\n    def _repr_png_(self):\n        return base64.b64decode('iVBORw0KGgo=')\nP()"))), none, {}),
    "py-timeout": (script(ev(PY("import time\ntime.sleep(5)", timeout=1)), ev(PY("print('after')")), ev(PY("x")), ev(PY("while True:\n    pass", timeout=1)), ev(PY("print('after2')"))), none, {}),
    "py-big": (script(ev(PY("for i in range(3000): print('line', i, 'x' * 40)")), ev(PY("print('y' * 2000)")), ev(PY("print('é' * 30000)"))), none, {}),
    "py-env-only-js": (script(ev(PY("1"))), none, {"GJC_PY": "js"}),
    "py-disabled": (script(ev(PY("1"))), none, {"GJC_PY": "0"}),
    "py-nopython": (script(ev(PY("1"))), none, {"PATH": "/nonexistent-eval-probe"}),
    "mix": (script(ev(PY("a = 1"), JS("var b = 2"), PY("print(a)"), JS("b")), ev(PY("a + 1"), JS("b + 1"))), none, {}),
    "bad-args": (script(call("eval", cells=[]), call("eval", cells=[{"language": "ruby", "code": "1"}]), call("eval", cells=[{"language": "js"}]), call("eval", cells=[{"language": "js", "code": "1", "timeout": 0}]),
                        call("eval", cells=[{"language": "js", "code": "1", "timeout": 601}]), call("eval"), call("eval", cells=[{"language": "js", "code": "1", "extra": 1}])), none, {}),
    # --- python 도구 ---
    "pytool": (script(call("python", code="x = 41\nprint('p')"), call("python", code="x + 1"), call("python", action="execute", code="1/0"), call("python", action="clear"),
                      call("python", code="'x' in dir()"), call("python", action="execute"), call("python", code="print('n')", action="bogus")), none, {}),
    "pytool-eval-separate": (script(call("python", code="s = 1"), ev(PY("'s' in dir()"))), none, {}),
    # --- 제한: 원본 bash 허용 목록 ---
    "readonly": (script(ev(JS("1"))), none, {"GJC_RESTRICT_NOTE": "x"}),
}


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    prompt, setup, extra = SCENARIOS[scenario]
    setup(work, home, out)
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    env = {"PATH": os.environ["PATH"], "SHELL": "/bin/bash", "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **extra}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=600)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    fl = sorted(os.path.relpath(f, out) for f in glob.glob(f"{out}/**/*", recursive=True) if os.path.isfile(f) and f.startswith((f"{out}/work", f"{out}/home/agent/sessions")) or f.startswith(f"{out}/work/.gjc") and os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(fl) + "\n")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, 파일 {len(fl)}개")


def norm(text):
    text = re.sub(r'\\?"total_tools\\?": ?\d+', '"total_tools":N', text)
    text = re.sub(r'"(duration|durationMs|score|ttft)": ?[\d.]+', r'"\1":N', text)
    text = re.sub(r"<workspace-tree>.*?</workspace-tree>", "<workspace-tree/>", text, flags=re.S)
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"\d{8}T\d{6}Z", "<T>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"0x[0-9a-f]{9,16}", "0xADDR", text)
    text = re.sub(r"/tmp/gjc-python-runner-[A-Za-z0-9]+/", "<RUNNER>/", text)
    text = re.sub(r"js-cell-<UUID>\.js", "js-cell.js", text)
    # 스택 끝의 런타임 내부 프레임(원본은 컴파일된 바이너리의 /$bunfs, 재구현은 보조 프로세스 스크립트)은 재현 대상이 아니다
    text = re.sub(r"\\n    at (?:async )?[\w#$<>.]+ \((?:/\$bunfs|/tmp/gjc-eval-js)[^)]*\)", "", text)
    text = re.sub(r"\\n    at processTicksAndRejections \(native:[\d:]+\)", "", text)
    text = re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)
    text = re.sub(r"the local time is [\d:]+ UTC[+-]\d\d:\d\d", "the local time is T", text)
    text = re.sub(r'"timestamp": ?\d+', '"timestamp":N', text)
    text = re.sub(r'"hash": "[0-9a-f]{16}"', '"hash":H', text)  # 접두 해시는 작업 트리 글(파일 크기·시각)이 들어가 달라진다
    return text


def summarize(out):
    rows = []
    for line in open(f"{out}/requests.jsonl"):
        req = json.loads(line)
        msgs = req.get("messages", [])
        rows.append({k: norm(json.dumps(v, ensure_ascii=False, sort_keys=True)) for k, v in {
            "tools": [t["function"]["name"] for t in req.get("tools", [])],
            "roles": [m["role"] for m in msgs],
            "system": msgs[0]["content"] if msgs and msgs[0]["role"] == "system" else None,
            "messages": msgs[1:],
            "tool_defs": [t for t in req.get("tools", []) if t["function"]["name"] in TOOLS],
        }.items()})
    return rows


def session_lines(out):
    fs = glob.glob(f"{out}/home/agent/sessions/**/*.jsonl", recursive=True)
    rows = []
    for line in open(fs[0]) if fs else []:
        e = json.loads(line)
        for k in ("id", "parentId", "timestamp", "cwd", "toolCallId"):
            e.pop(k, None)
        if isinstance(e.get("message"), dict):
            for k in ("timestamp", "usage", "responseId", "toolCallId"):
                e["message"].pop(k, None)
            if e["message"].get("role") == "assistant" and e["message"].get("stopReason") == "stop":
                # 모의 모델의 마지막 에코는 도구 결과를 글자 수로 자른 것이라 내부 프레임 길이에 따라 잘리는 곳이 달라진다. 도구 결과 엔트리를 따로 견준다.
                e["message"]["content"] = "<echo>"
        rows.append(norm(json.dumps(e, ensure_ascii=False, sort_keys=True)))
    return rows


def first_diff(x, y, label):
    at = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
    print(f"{label} 다름 (길이 {len(x)}/{len(y)}, 첫 차이 {at})\n  원본: {x[max(0, at - 80):at + 300]}\n  재구현: {y[max(0, at - 80):at + 300]}")


def compare(a, b):
    ra, rb = summarize(a), summarize(b)
    bad = 0
    print(f"요청 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i in range(max(len(ra), len(rb))):
        if i >= len(ra) or i >= len(rb):
            print(f"[{i}] 한쪽에만 있음"); bad += 1; continue
        for key in ("tools", "roles", "system", "messages", "tool_defs"):
            if ra[i][key] != rb[i][key]:
                bad += 1; first_diff(ra[i][key], rb[i][key], f"[{i}] {key}")
    sa, sb = session_lines(a), session_lines(b)
    print(f"세션 엔트리 수: 원본 {len(sa)} / 재구현 {len(sb)}")
    bad += int(len(sa) != len(sb))
    for i, (x, y) in enumerate(zip(sa, sb)):
        if x != y:
            bad += 1; first_diff(x, y, f"세션[{i}]")
    fa, fb = open(f"{a}/files.txt").read().split("\n"), open(f"{b}/files.txt").read().split("\n")
    nf = lambda fs: sorted(re.sub(r"sessions/[^/]+/[^/]+\.jsonl", "sessions/<S>.jsonl", re.sub(r"sessions/[^/]+/[^/]+/", "sessions/<S>/", norm(re.sub(r"_session-[0-9a-f-]+", "_session-<ID>", f)))) for f in fs if f and "/home/" not in f or f.startswith("home/agent/sessions"))
    if nf(fa) != nf(fb):
        bad += 1; print(f"파일 목록 다름\n  원본: {nf(fa)}\n  재구현: {nf(fb)}")
    print("전부 같음" if not bad else f"다른 곳 {bad}개")
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        sys.exit(1 if compare(sys.argv[2], sys.argv[3]) else 0)
    elif sys.argv[1] == "--list":
        print("\n".join(SCENARIOS))
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3])
