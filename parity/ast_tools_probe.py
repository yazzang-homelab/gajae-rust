#!/usr/bin/env python3
"""ast_grep·ast_edit 도구 대조: remote_tools_probe.py의 모의 모델 대본·요약·견주기를 그대로 쓰고 ast 시나리오만 더한다.

사용: ast_tools_probe.py <out_dir> <binary> <시나리오>        시나리오를 돌려 <out_dir>에 결과를 쓴다
      ast_tools_probe.py --compare <orig_dir> <gjcn_dir>     두 결과를 견준다(작업 폴더 파일 내용도 견준다)
"""
import json, os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import remote_tools_probe as rp

TS = "import { x } from './x';\nconst a = foo(1, 2);\nconst b = foo(3);\nfunction run() {\n  console.log(a);\n  console.log(b, 'two');\n}\nlet bad = ;\n"
TS_OK = "const a = foo(1, 2);\nconst b = foo(3);\nfunction run() {\n  console.log(a);\n  console.log(b, 'two');\n}\n"
RS = "fn main() {\n    let v = vec![1, 2];\n    println!(\"{}\", v.len());\n    let w = v.len();\n}\n\nfn other() -> usize {\n    unwrap_me().unwrap()\n}\n"
PY = "def f(x):\n    print(x)\n    return g(x, 1)\n\n\nclass K:\n    def m(self):\n        print('m')\n"


def put(work, rel, text):
    p = f"{work}/{rel}"
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, "w").write(text)


def setup_tree(work, home, out):
    put(work, "a.ts", TS_OK)
    put(work, "b.rs", RS)
    put(work, "c.py", PY)
    put(work, "src/d.ts", TS_OK + "foo(9);\n")
    put(work, "src/deep/e.ts", "export const q = foo(7, 8);\n")
    put(work, "bad.ts", TS)
    put(work, "notes.txt", "foo(1)\n")
    put(work, "data.json", '{"k": 1, "name": "x"}\n')
    put(work, "pg.html", "<html><body><script>const z = foo(5);</script></body></html>\n")
    put(work, ".gitignore", "ignored/\n")
    put(work, "ignored/i.ts", "foo(0);\n")
    put(work, "node_modules/m/i.ts", "foo(0);\n")


def setup_ts_only(work, home, out):
    put(work, "a.ts", TS_OK)
    put(work, "src/d.ts", TS_OK + "foo(9);\n")
    put(work, "src/deep/e.ts", "export const q = foo(7, 8);\n")


def setup_big(work, home, out):
    for i in range(30):
        put(work, f"f{i:02}.ts", "".join(f"const v{j} = foo({j});\n" for j in range(5)))


def g(pat, paths, **kw):
    return rp.call("ast_grep", pat=pat, paths=paths, **kw)


def e(ops, paths):
    return rp.call("ast_edit", ops=[{"pat": p, "out": o} for p, o in ops], paths=paths)


def r(action="apply", reason="ok"):
    return rp.call("resolve", action=action, reason=reason)


S = rp.SCENARIOS
S["grep-basic"] = (rp.script(g("foo($$$A)", ["."]), g("foo($A)", ["a.ts"]), g("console.log($X)", ["a.ts"]), g("fn $N() { $$$B }", ["b.rs"]), g("print($X)", ["c.py"]), g("$X = foo($Y)", ["src"])), setup_tree)
S["grep-forms"] = (rp.script(g("foo($$$A)", ["src/**/*.ts"]), g("foo($$$A)", ["a.ts", "c.py"]), g("foo($$$A)", ["a.ts", "src"]), g("foo($$$A)", ["pg.html"]), g('"k": $V', ["data.json"]), g("foo($A)", ["*.txt"]), g("foo($A)", ["nope"]), g("foo($$$A)", ["."], skip=2)), setup_tree)
S["grep-errors"] = (rp.script(g("", ["a.ts"]), g("   ", ["a.ts"]), g("foo($A", ["a.ts"]), g("foo($$$A)", ["bad.ts"]), g("let", ["bad.ts"]), g("foo($A)", ["a.ts"], skip=-1), g("foo($A)", [""]), g("$$$", ["a.ts"]), g("foo($A)", ["notes.txt"]), g("a b c d", ["a.ts"])), setup_tree)
S["grep-limit"] = (rp.script(g("foo($A)", ["."]), g("foo($A)", ["."], skip=49), g("foo($A)", ["f00.ts", "f01.ts", "f02.ts"], skip=2)), setup_big)
S["edit-preview"] = (rp.script(e([("foo($A)", "bar($A)")], ["a.ts"]), r("discard", "no")), setup_ts_only)
S["edit-apply"] = (rp.script(e([("foo($A, $B)", "baz($B, $A)"), ("console.log($X)", "logger.info($X)")], ["src"]), r("apply", "go")), setup_ts_only)
S["edit-dir"] = (rp.script(e([("foo($$$A)", "bar($$$A)")], ["src", "*.ts"]), r()), setup_ts_only)
S["edit-errors"] = (rp.script(e([("foo($A", "x")], ["a.ts"]), e([("zzz($A)", "x")], ["a.ts"]), e([("foo($A)", "x"), ("foo($A)", "y")], ["a.ts"]), e([("", "x")], ["a.ts"]), e([("foo($A)", "x")], ["nope"]), r(), e([("foo($A)", "x")], ["a.ts", "b.rs"])), setup_tree)
S["edit-multi"] = (rp.script(e([("foo($A)", "bar($A)")], ["a.ts", "src/d.ts"]), r(), e([("foo($A)", "bar($A)")], ["a.ts"]), r()), setup_ts_only)
S["edit-stale"] = (rp.script(e([("foo($A)", "bar($A)")], ["a.ts"]), rp.call("bash", command="echo 'foo(1)' >> a.ts"), r(), rp.call("bash", command="echo ok")), setup_ts_only)
def setup_ts_json(work, home, out):
    setup_ts_only(work, home, out)
    put(work, "data.json", '{"k": 1}\n')


S["edit-dir-lang"] = (rp.script(rp.call("bash", command="find .gjc -type f"), e([("foo($$$A)", "bar($$$A)")], ["."]), g("foo($A)", ["."]), rp.call("bash", command="find .gjc -type f")), setup_ts_json)
S["edit-dir-gjc"] = (rp.script(rp.call("bash", command="find .gjc -name '*.json'"), e([("foo($$$A)", "bar($$$A)")], ["."]), g("foo($$$A)", [".gjc"])), setup_ts_only)
def setup_nested(work, home, out):
    put(work, "n.ts", "const x = foo(foo(1));\nconst y = foo(2) + foo(foo(3));\n")


S["edit-nested"] = (rp.script(e([("foo($A)", "bar($A)")], ["n.ts"]), r(), e([("foo($A)", "[$A]")], ["n.ts"]), r(), g("foo($A)", ["n.ts"])), setup_nested)
S["edit-overlap"] = (rp.script(e([("foo($A)", "bar($A)"), ("foo(1)", "baz")], ["a.ts"]), r()), setup_ts_only)
S["edit-rust"] = (rp.script(e([("let $V = $E;", "let $V = ($E);")], ["b.rs"]), r(), e([("$X.unwrap()", "$X.expect(\"x\")")], ["b.rs"]), r()), setup_tree)

rp.TOOLS = rp.TOOLS + ("ast_grep", "ast_edit", "resolve")


def dump_work(out):
    """작업 폴더의 파일 경로·내용을 한 파일로 모은다(치환 결과 대조용)."""
    rows = []
    for root, _, names in sorted(os.walk(f"{out}/work")):
        for n in sorted(names):
            f = os.path.join(root, n)
            rows.append(f"== {os.path.relpath(f, out + '/work')}\n{open(f, errors='replace').read()}")
    open(f"{out}/workfiles.txt", "w").write("\n".join(rows))


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        rp.compare(sys.argv[2], sys.argv[3])
        a, b = open(f"{sys.argv[2]}/workfiles.txt").read(), open(f"{sys.argv[3]}/workfiles.txt").read()
        print("작업 폴더 파일 같음" if a == b else "작업 폴더 파일 다름")
        if a != b:
            rp.first_diff(a, b, "workfiles")
    else:
        rp.run(sys.argv[1], sys.argv[2], sys.argv[3])
        dump_work(sys.argv[1])
