#!/usr/bin/env python3
"""`gjc setup` 대조: 원본 0.20.0과 gjcn을 같은 경로(`/tmp/setup-probe`)에서 차례로 돌려
stdout·stderr·종료 코드와 쓰인 파일(에이전트 폴더의 skills·retired·models.yml, `~/.codex/hooks.json`, 작업 폴더)을 비교한다.

다루는 구성 요소: defaults(생략 시 포함)·hooks·provider·python·claude·codex와 플래그 거절 규칙.
`stt`·`credentials`·`hermes`·`paseo`는 gjcn에 없어(“not supported yet”) 대조하지 않는다.
격리 시각(`retired/<name>.<ISO>`)은 `<시각>`으로 바꿔 견준다.
"""
import json, os, re, shutil, stat, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
BASE = "/tmp/setup-probe"
HOME = f"{BASE}/home"
AGENT = f"{BASE}/agent"
CWD = f"{BASE}/proj"
STAMP = re.compile(r"\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z")


def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def edited_defaults():
    w(f"{AGENT}/skills/ralplan/SKILL.md", "local edit\n")
    w(f"{AGENT}/skills/team/SKILL.md", "old team skill\n")


def team_only():
    w(f"{AGENT}/skills/team/SKILL.md", "old team skill\n")


def hooks_existing():
    w(f"{HOME}/.codex/hooks.json", json.dumps({
        "version": 2,
        "hooks": {
            "Stop": [
                {"hooks": [{"type": "command", "command": "/usr/local/bin/gjc codex-native-hook --legacy"}]},
                {"hooks": [{"type": "command", "command": "my-stop", "timeout": 1.5}]},
            ],
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard"}]}],
            "UserPromptSubmit": "not-a-list",
        },
        "z": {"nested": [1, 2.0, None, True]},
    }, indent=4))


def hooks_invalid():
    w(f"{HOME}/.codex/hooks.json", "{not json")


def hooks_installed_only_stop():
    w(f"{HOME}/.codex/hooks.json", json.dumps({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "gjc codex-native-hook"}]}]}}))


def models_existing():
    w(f"{AGENT}/models.yml", "providers:\n  my-oai:\n    baseUrl: https://old.example.com/v1\n    api: openai-completions\n    apiKey: OLD\n    models:\n      - id: old\n")


def plugin_bundle():
    for rel in ("plugins/gajae-code/.claude-plugin/plugin.json", "plugins/.claude-plugin/marketplace.json", "plugins/gajae-code/.codex-plugin/plugin.json"):
        w(f"{CWD}/{rel}", "{}\n")


S = "setup"
CUSTOM = [S, "provider", "--compat", "openai", "--provider", "my-oai", "--base-url", "https://api.example.com/v1", "--api-key-env", "MY_KEY"]
CASES = [
    ("help", [], [[S, "--help"], [S, "provider", "-h"]]),
    ("defaults-fresh", [], [[S], [S, "defaults", "--check"], [S, "defaults", "--check", "--json"], [S, "--json"]]),
    ("defaults-missing-check", [], [[S, "defaults", "--check"], [S, "defaults", "--check", "--json"]]),
    ("defaults-edited", [edited_defaults], [[S, "defaults", "--check"], [S, "defaults", "--check", "--json"], [S, "defaults"], [S, "defaults", "--check"], [S, "-f"], [S, "defaults", "--check"]]),
    ("defaults-retire-json", [team_only], [[S, "defaults", "--json"]]),
    ("hooks-fresh", [], [[S, "hooks", "--check"], [S, "hooks", "--check", "--json"], [S, "hooks"], [S, "hooks", "--json"], [S, "hooks", "--check"], [S, "hooks", "--check", "--json"]]),
    ("hooks-existing", [hooks_existing], [[S, "hooks", "--json"], [S, "hooks"]]),
    ("hooks-invalid", [hooks_invalid], [[S, "hooks", "--check", "--json"], [S, "hooks"]]),
    ("hooks-partial", [hooks_installed_only_stop], [[S, "hooks", "--check"], [S, "hooks", "--check", "--json"]]),
    ("provider-missing", [], [[S, "provider"], [S, "provider", "--json", "--compat", "openai"], [S, "provider", "--discover", "--provider", "x"]]),
    ("provider-preset", [], [[S, "provider", "--preset", "glm"], [S, "provider", "--preset", "glm"], [S, "provider", "--preset", "zai", "--force", "--json"], [S, "provider", "--preset", "bogus"], [S, "provider", "--preset", "litellm", "--json"]]),
    ("provider-custom", [], [[*CUSTOM, "--model", "a,b", "--model", "c", "--models-path", "custom.yml"], [*CUSTOM, "--model", "a", "--json"], [*CUSTOM, "--model", "b"]]),
    ("provider-existing", [models_existing], [[*CUSTOM, "--model", "n"], [*CUSTOM, "--model", "n", "--force"]]),
    ("provider-anthropic", [], [[S, "provider", "--compat", "anthropic", "--provider", "my-ant", "--base-url", "https://ant.example.com", "--api-key-env", "ANT_KEY", "--model", "claude-x", "--json"], [S, "provider", "--compat", "bogus", "--provider", "p", "--base-url", "https://e.com", "--api-key-env", "K", "--model", "m"]]),
    ("python", [], [[S, "python"], [S, "python", "--json"], [S, "python", "--check"]]),
    ("host-plugin", [], [[S, "claude"], [S, "codex"], [S, "claude", "--json"], [S, "codex", "--json", "--check"], [S, "claude", "--check", "--json", "--root", " ", "--root", "sub/../other", "--repo", "  r1  "]]),
    ("host-plugin-bundle", [plugin_bundle], [[S, "claude", "--check", "--json"], [S, "codex", "--check", "--json"]]),
    ("reject", [], [[S, "python", "--preset", "glm"], [S, "--discover"], [S, "claude", "--smoke", "--profile", "p", "--mutation", "all"], [S, "hooks", "--remove", "--mpreset", "x"], [S, "bogus"], [S, "--api-key", "x"], [S, "provider", "--remove", "--smoke"], [S, "defaults", "--timeout", "5"], [S, "defaults", "python"]]),
]


def snapshot():
    out = {}
    for top in (f"{AGENT}/skills", f"{AGENT}/skill-fragments", f"{AGENT}/retired", f"{AGENT}/models.yml", f"{HOME}/.codex", CWD):
        if not os.path.exists(top):
            continue
        walk = [(os.path.dirname(top), [], [os.path.basename(top)])] if os.path.isfile(top) else os.walk(top)
        for base, dirs, files in walk:
            for name in sorted(dirs + files):
                p = os.path.join(base, name)
                st = os.lstat(p)
                key = STAMP.sub("<시각>", p)
                if stat.S_ISDIR(st.st_mode):
                    out[key] = f"dir {oct(st.st_mode & 0o777)}"
                else:
                    out[key] = f"file {oct(st.st_mode & 0o777)}\n" + open(p, errors="replace").read()
    return out


def run(exe, setups, runs, native):
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(HOME)
    os.makedirs(AGENT)
    os.makedirs(CWD)
    for s in setups:
        s()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_"))}
    env.update(HOME=HOME, GJC_CODING_AGENT_DIR=AGENT, CI="1", GJC_NOTIFY="off", TERM="dumb", NO_COLOR="1", MY_KEY="sk-test", ANT_KEY="sk-ant")
    if native:
        os.makedirs(f"{HOME}/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", f"{HOME}/.gjc/natives")
    outs = []
    for args in runs:
        p = subprocess.run([exe, *args], env=env, cwd=CWD, capture_output=True, text=True, timeout=120)
        norm = lambda t: STAMP.sub("<시각>", t.replace("gjcn", "gjc"))
        outs.append((norm(p.stdout), norm(p.stderr), p.returncode))
    if native:
        os.unlink(f"{HOME}/.gjc/natives")
        os.rmdir(f"{HOME}/.gjc")
    return outs, snapshot()


def main():
    only = sys.argv[1:]
    cases = [c for c in CASES if not only or c[0] in only]
    same = 0
    for name, setups, runs in cases:
        o = run(ORIG, setups, runs, True)
        r = run(RUST, setups, runs, False)
        ok = o == r
        same += ok
        print(f"{name}: {'일치' if ok else '다름'}")
        if ok:
            continue
        for i, (a, b) in enumerate(zip(o[0], r[0])):
            for j, tag in enumerate(("stdout", "stderr", "code")):
                if a[j] != b[j]:
                    if tag != "code":
                        al, bl = a[j].splitlines(), b[j].splitlines()
                        for k in range(max(len(al), len(bl))):
                            x = al[k] if k < len(al) else None
                            y = bl[k] if k < len(bl) else None
                            if x != y:
                                print(f"  run{i} {tag} line {k}\n    orig: {x!r}\n    rust: {y!r}")
                                break
                    else:
                        print(f"  run{i} {tag}\n    orig: {a[j]!r}\n    rust: {b[j]!r}")
        for k in sorted(set(o[1]) | set(r[1])):
            if o[1].get(k) != r[1].get(k):
                print(f"  file {k}\n    orig: {(o[1].get(k) or '')[:300]!r}\n    rust: {(r[1].get(k) or '')[:300]!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
