#!/usr/bin/env python3
"""`gjc migrate` 대조: 원본 0.20.0과 gjcn을 같은 경로(`/tmp/mig-probe`)에 같은 출처 설정을 깔고 차례로 돌려
stdout·stderr·종료 코드와 쓰인 파일(목적지 트리의 경로·권한·내용)을 비교한다.

출처: Claude Code(`~/.claude.json`·skills·commands·agents·CLAUDE.md·settings 훅/모델/권한/env),
Codex(`config.toml` mcp_servers·설정·prompts·AGENTS.md), OpenCode(`opencode.json`·skills 트리·commands).
OpenCode 스킬 트리는 readdir 순서로 내려가는데 ZFS는 새 폴더마다 순서가 달라지므로 층마다 폴더를 하나만 둔다.
목적지 상태(기존 MCP·비활성 서버·기존 스킬·낡은 스킬 폴더·기존 명령·막힌 경로)도 경우별로 깐다.
"""
import json, os, re, shutil, stat, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
BASE = "/tmp/mig-probe"
HOME = f"{BASE}/home"
AGENT = f"{BASE}/agent"
CWD = f"{BASE}/proj"


def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def claude():
    w(f"{HOME}/.claude.json", json.dumps({
        "other": 1,
        "mcpServers": {
            "fs": {"command": "npx", "args": ["-y", "@x/fs"], "env": {"A": "1"}, "weird": 1, "enabled": False, "timeout": 5000},
            "web": {"type": "http", "url": "https://e.com/mcp", "headers": {"Authorization": "Bearer x"}, "protocol": "bogus"},
            "sse1": {"type": "sse", "url": "https://e.com/sse", "protocol": "legacy"},
            "bad name": {"command": "x"},
            "nocmd": {"type": "stdio"},
            "badargs": {"command": "x", "args": "no"},
            "badenv": {"command": "x", "env": {"A": 1}},
            "neither": {},
            "notobj": 5,
            "10": {"command": "num", "cwd": "/w"},
        },
    }))
    w(f"{HOME}/.claude/skills/alpha/SKILL.md", "---\nname: Alpha Tool\ndescription: Does alpha things\nallowed-tools: [Read, Bash]\nversion: 2\n---\n\n# Alpha\n\nBody text.\n")
    w(f"{HOME}/.claude/skills/beta/SKILL.md", "# Beta heading\n\nbody without frontmatter\n")
    os.makedirs(f"{HOME}/.claude/skills/gamma", exist_ok=True)
    w(f"{HOME}/.claude/skills/weird!!!/SKILL.md", "---\ndescription: \"yes\"\nkey: 'a: b'\n---\nweird body")
    w(f"{HOME}/.claude/skills/한글/SKILL.md", "no slug")
    w(f"{HOME}/.claude/skills/empty/SKILL.md", "")
    os.symlink(f"{HOME}/.claude/skills/alpha", f"{HOME}/.claude/skills/link")
    w(f"{HOME}/.claude/commands/review.md", "Review the change: $ARGUMENTS\n")
    w(f"{HOME}/.claude/commands/grp/sub.md", "sub command\n")
    w(f"{HOME}/.claude/commands/Grp2/Deep/x.md", "deep\n")
    w(f"{HOME}/.claude/commands/bad name.md", "bad\n")
    w(f"{HOME}/.claude/commands/.hidden.md", "hidden\n")
    w(f"{HOME}/.claude/commands/notes.txt", "txt\n")
    w(f"{HOME}/.claude/agents/rev.md", "---\nname: reviewer\ndescription: Reviews code\ntools: Read, Write, Bash, LS, Foo, edit\n---\nYou review.\n")
    w(f"{HOME}/.claude/agents/executor.md", "---\ndescription: Executes\ntools: [Task, WebFetch]\n---\nRun it.\n")
    w(f"{HOME}/.claude/agents/nodesc.md", "---\nname: nodesc\n---\nbody\n")
    w(f"{HOME}/.claude/agents/badname.md", "---\nname: bad name\ndescription: x\n---\nbody\n")
    w(f"{HOME}/.claude/agents/plain.md", "---\ndescription: \"Plain: agent\"\n---\n\n  Do plain things.  \n")
    w(f"{HOME}/.claude/CLAUDE.md", "# User instructions\nBe terse.\n")
    w(f"{HOME}/.claude/settings.json", json.dumps({
        "model": "claude-opus",
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo pre \"$X\""}]}],
            "PostToolUse": [{"hooks": [{"type": "command", "command": "echo post"}, {"type": "command", "command": "  "}]}],
            "Notification": [{"hooks": [{"command": "notify-send a"}, {"command": "notify-send b"}]}],
            "Stop": [{"matcher": "", "hooks": [{"command": "echo stop"}]}],
            "UserPromptSubmit": [{"hooks": [{"command": "echo ups"}]}],
        },
        "permissions": {"allow": ["Bash(ls)", "Read"], "deny": ["Bash(rm)"], "ask": []},
        "env": {"ZED": "1", "ALPHA": "2", "M1": "", "M2": "", "M3": "", "M4": "", "M5": "", "M6": "", "M7": ""},
    }))


def codex():
    w(f"{HOME}/.codex/config.toml", """model = "gpt-5"
approval_policy = "never"
sandbox_mode = "workspace-write"

[shell_environment_policy]
set = { Z = "1", A = "2" }
unset = ["X", "B"]

[mcp_servers.ctx]
command = "ctx"
args = ["a", "b"]
tool_timeout_sec = 30
env_vars = ["T"]
startup_timeout_sec = 5
extra = true

[mcp_servers.remote]
url = "https://r.example/mcp"
http_headers = { X = "y" }
bearer_token_env_var = "TOK"

[mcp_servers.fs]
command = "codex-fs"
""")
    w(f"{HOME}/.codex/prompts/p1.md", "prompt one\n")
    w(f"{HOME}/.codex/prompts/P2.md", "prompt two\n")
    w(f"{HOME}/.codex/AGENTS.md", "codex agents\n")


def opencode():
    w(f"{HOME}/.config/opencode/opencode.json", json.dumps({"mcp": {
        "loc": {"type": "local", "command": "oc", "args": ["x"]},
        "rem": {"type": "remote", "url": "https://o.example", "headers": {"K": "v"}},
        "bare": {"command": "bare-cmd"},
        "weird": {"type": "other"},
    }}))
    w(f"{HOME}/.config/opencode/skills/a/SKILL.md", "---\ndescription: A skill\n---\nA\n")
    w(f"{HOME}/.config/opencode/skills/a/nested/b/SKILL.md", "---\nname: alpha tool\n---\nDup of claude alpha\n")
    w(f"{HOME}/.config/opencode/commands/oc1.md", "---\ndescription: oc one\n---\nOC one body\n")
    w(f"{HOME}/.config/opencode/commands/Fancy Name.md", "fancy\n")


def existing_dest():
    w(f"{AGENT}/mcp.json", json.dumps({"mcpServers": {"web": {"type": "http", "url": "https://old"}}, "disabledServers": ["web"]}, indent=2))
    w(f"{AGENT}/skills/beta/SKILL.md", "---\ndescription: old beta\n---\nold\n")
    os.makedirs(f"{AGENT}/skills/stale", exist_ok=True)
    w(f"{AGENT}/skills/other/SKILL.md", "---\nname: weird\ndescription: owns weird\n---\nx\n")
    w(f"{AGENT}/commands/claude-code/Review.md", "existing review\n")
    w(f"{AGENT}/agents/reviewer.md", "---\nname: reviewer\ndescription: old\n---\nold\n")
    w(f"{AGENT}/AGENTS.md", "existing agents\n")
    w(f"{AGENT}/hooks/migrated-claude-code.ts", "// old\n")


def blocked_dest():
    w(f"{AGENT}/mcp.json", "{ broken")
    w(f"{AGENT}/skills", "not a dir")
    os.makedirs(f"{AGENT}/real", exist_ok=True)
    os.symlink(f"{AGENT}/real", f"{AGENT}/agents")
    os.makedirs(f"{AGENT}/AGENTS.md", exist_ok=True)


def project_src():
    w(f"{CWD}/.claude/commands/proj.md", "project command\n")
    w(f"{CWD}/CLAUDE.md", "project claude\n")
    w(f"{CWD}/.claude/agents/pa.md", "---\ndescription: project agent\n---\nPA\n")
    w(f"{CWD}/.claude/settings.local.json", json.dumps({"hooks": {"SessionStart": [{"hooks": [{"command": "echo start"}]}]}, "env": {"P": "1"}}))
    w(f"{CWD}/.claude/settings.json", "{bad json")


def malformed_src():
    w(f"{HOME}/.claude.json", "[1, 2")
    w(f"{HOME}/.codex/config.toml", "model = \n")
    w(f"{HOME}/.config/opencode/opencode.json", "null")
    w(f"{HOME}/.claude/settings.json", "42")
    os.makedirs(f"{HOME}/.claude/CLAUDE.md", exist_ok=True)
    w(f"{HOME}/real-cmds/x.md", "x\n")
    os.symlink(f"{HOME}/real-cmds", f"{HOME}/.claude/commands")


def all_src():
    claude(); codex(); opencode()


# (이름, 깔기 함수들, 실행 인자 목록[여러 번 이어 돌림])
CASES = [
    ("help", [], [["migrate", "--help"]]),
    ("no-from", [], [["migrate"]]),
    ("bad-from", [], [["migrate", "--from", "cursor"]]),
    ("empty-home-all", [], [["migrate", "--from", "all", "--dry-run"]]),
    ("empty-home-json", [], [["migrate", "--from", "all", "--dry-run", "--json"]]),
    ("all-dry", [all_src], [["migrate", "--from", "all", "--dry-run"]]),
    ("all-dry-json", [all_src], [["migrate", "--from", "codex", "--from", " Claude-Code ", "--from", "opencode", "--dry-run", "-j"]]),
    ("all-live-rerun-force", [all_src], [["migrate", "--from", "all"], ["migrate", "--from", "all", "--json"], ["migrate", "--from", "all", "--force", "--json"]]),
    ("existing-dest", [all_src, existing_dest], [["migrate", "--from", "all", "--json"]]),
    ("existing-dest-force", [all_src, existing_dest], [["migrate", "--from", "all", "--force", "--json"]]),
    ("blocked-dest", [all_src, blocked_dest], [["migrate", "--from", "all", "--json"]]),
    ("blocked-dest-force", [all_src, blocked_dest], [["migrate", "--from", "all", "--force"]]),
    ("project", [all_src, project_src], [["migrate", "--from", "all", "--project", "--json"], ["migrate", "--from", "claude-code", "--project", "--force"]]),
    ("malformed", [malformed_src], [["migrate", "--from", "all", "--json"]]),
    ("codex-only", [codex], [["migrate", "--from", "codex"]]),
]


def snapshot():
    out = {}
    for top in (AGENT, f"{CWD}/.gjc"):
        if not os.path.exists(top):
            continue
        for base, dirs, files in os.walk(top):
            for name in sorted(dirs + files):
                p = os.path.join(base, name)
                st = os.lstat(p)
                if stat.S_ISLNK(st.st_mode):
                    out[p] = "link->" + os.readlink(p)
                elif stat.S_ISDIR(st.st_mode):
                    out[p] = f"dir {oct(st.st_mode & 0o777)}"
                else:
                    out[p] = f"file {oct(st.st_mode & 0o777)}\n" + open(p, errors="replace").read()
    return out


def run(exe, setups, runs, native):
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(HOME)
    os.makedirs(AGENT)
    os.makedirs(CWD)
    for s in setups:
        s()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_"))}
    env.update(HOME=HOME, GJC_CODING_AGENT_DIR=AGENT, CI="1", GJC_NOTIFY="off", TERM="dumb", NO_COLOR="1")
    if native:
        # 원본은 natives를 `~/.gjc/natives`에서 찾는다. 출처 홈을 건드리지 않게 잠깐 링크를 두고 실행 뒤 지운다.
        os.makedirs(f"{HOME}/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", f"{HOME}/.gjc/natives")
    outs = []
    for args in runs:
        p = subprocess.run([exe, *args], env=env, cwd=CWD, capture_output=True, text=True, timeout=120)
        err = p.stderr
        if "[Uncaught Exception]" in err:
            err = "\n".join(err.splitlines()[:2])
        # Codex TOML 해석 오류의 본문은 파서마다 다르다(Bun TOML ↔ toml 크레이트). 경로까지만 견준다.
        stdout = re.sub(r"(invalid TOML in [^:]+: )[^\n\"]*", r"\1<TOML 오류>", p.stdout)
        outs.append((stdout.replace("gjcn", "gjc"), err.replace("gjcn", "gjc"), p.returncode))
    if native:
        os.unlink(f"{HOME}/.gjc/natives")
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
                    if tag == "stdout":
                        al, bl = a[j].splitlines(), b[j].splitlines()
                        for k in range(max(len(al), len(bl))):
                            x = al[k] if k < len(al) else None
                            y = bl[k] if k < len(bl) else None
                            if x != y:
                                print(f"  run{i} stdout line {k}\n    orig: {x!r}\n    rust: {y!r}")
                                break
                    else:
                        print(f"  run{i} {tag}\n    orig: {a[j]!r}\n    rust: {b[j]!r}")
        for k in sorted(set(o[1]) | set(r[1])):
            if o[1].get(k) != r[1].get(k):
                print(f"  file {k}\n    orig: {o[1].get(k)!r}\n    rust: {r[1].get(k)!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
