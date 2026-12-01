#!/usr/bin/env python3
"""`/extensions` 대조 탐침(4291): 원본(gjc)과 재구현(gjcn)에 같은 시드(스킬 2개·훅 1개·MCP 서버 1개를
프로젝트 `.gjc`에, 사용자 스킬 1개를 전역 `agent/skills`에)를 깔고 같은 키를 보내 화면과 부작용을 견준다.

결과는 `/tmp/extensions-probe.json`에 낸다.

쓰임: python3 -B parity/extensions_probe.py [--only 이름,이름]
실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/extensions_probe.py
"""
import argparse, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "LEFT": "Left", "RIGHT": "Right", "TAB": "Tab"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")

SKILL_A = "---\nname: alpha-skill\ndescription: alpha test skill\n---\nalpha body\n"
SKILL_B = "---\nname: beta-skill\ndescription: beta test skill\n---\nbeta body\n"
SKILL_G = "---\nname: gamma-skill\ndescription: gamma user skill\n---\ngamma body\n"
MCP_JSON = '{\n  "mcpServers": {\n    "server-one": {\n      "command": "node",\n      "args": ["server.js"]\n    }\n  }\n}\n'


def seed(home, work):
    """프로젝트 `.gjc`에 스킬 2개·훅 1개·MCP 서버 1개, 전역에 스킬 1개를 둔다."""
    os.makedirs(f"{work}/.gjc/skills/alpha", exist_ok=True)
    os.makedirs(f"{work}/.gjc/skills/beta", exist_ok=True)
    os.makedirs(f"{work}/.gjc/hooks/pre", exist_ok=True)
    os.makedirs(f"{home}/agent/skills/gamma", exist_ok=True)
    open(f"{work}/.gjc/skills/alpha/SKILL.md", "w").write(SKILL_A)
    open(f"{work}/.gjc/skills/beta/SKILL.md", "w").write(SKILL_B)
    open(f"{work}/.gjc/hooks/pre/run.sh", "w").write("#!/bin/sh\necho hi\n")
    open(f"{work}/.gjc/mcp.json", "w").write(MCP_JSON)
    open(f"{home}/agent/skills/gamma/SKILL.md", "w").write(SKILL_G)
    seed_foreign(home, work)


def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


def seed_foreign(home, work):
    """가져오기 마법사가 읽는 Claude Code·Codex 배치(프로젝트·사용자)."""
    # Claude 프로젝트: 스킬 4개(이름 충돌·보호 이름·비안전 이름·정상), 훅 pre 2개·post 1개·확장자 밖 1개, `.mcp.json`.
    w(f"{work}/.claude/skills/alpha/SKILL.md", "---\nname: alpha\ndescription: claude alpha\nallowed-tools: [Read]\n---\n\nClaude alpha body\n")
    w(f"{work}/.claude/skills/ralplan/SKILL.md", "---\nname: ralplan\ndescription: fake ralplan\n---\nx\n")
    w(f"{work}/.claude/skills/fresh/SKILL.md", "---\ndescription: fresh skill\nx-gjc-imported-from: codex\n---\nfresh body\n")
    w(f"{work}/.claude/skills/nodesc/SKILL.md", "---\nname: nodesc\n---\nbody\n")
    w(f"{work}/.claude/hooks/pre/bash.sh", "#!/bin/sh\necho pre\n")
    w(f"{work}/.claude/hooks/pre/run.sh", "#!/bin/sh\necho hi\n")
    w(f"{work}/.claude/hooks/post/edit.ts", "export default () => {}\n")
    w(f"{work}/.claude/hooks/post/notes.txt", "x\n")
    w(f"{work}/.mcp.json", json.dumps({"mcpServers": {
        "server-one": {"command": "node", "args": ["other.js"]},
        "web": {"type": "http", "url": "https://e.example/mcp", "headers": {"Authorization": "Bearer s3cret"}},
        "withenv": {"command": "x", "args": ["${HOME}/a", "${NOPE_VAR:-dflt}", "${NOPE_VAR}"], "env": {"TOKEN": "abc"}, "timeout": 5000, "enabled": False},
        "authy": {"command": "y", "oauth": {"clientId": "c"}},
        "bad/name": {"command": "z"},
        "nocmd": {"type": "stdio"},
        "10": {"url": "https://ten.example", "type": "sse"},
    }}))
    # Claude 사용자: 스킬 2개, `~/.claude.json`.
    w(f"{home}/.claude/skills/gamma/SKILL.md", "---\nname: gamma\ndescription: claude gamma\n---\ng\n")
    w(f"{home}/.claude/skills/zeta/SKILL.md", "---\nname: Zeta Tool\ndescription: zeta\n---\nz\n")
    w(f"{home}/.claude.json", json.dumps({"mcpServers": {"server-one": {"command": "node", "args": ["server.js"]}, "u1": {"command": "u"}}}))
    # Codex 사용자: config.toml, 스킬 1개, 평평한 훅 2개와 규칙 밖 1개.
    w(f"{home}/.codex/config.toml", """[mcp_servers.ctx]
command = "ctx"
args = ["a"]
env_vars = ["TOK", { name = "R", source = "remote" }, "1bad"]
tool_timeout_sec = 1.5

[mcp_servers.remote]
url = "https://r.example/mcp"
http_headers = { X = "y" }
env_http_headers = { "X-Key" = "KEY_VAR" }
bearer_token_env_var = "TOK"

[mcp_servers.oauthy]
url = "https://o.example"
[mcp_servers.oauthy.oauth]
client = "c"
""")
    w(f"{home}/.codex/skills/cx/SKILL.md", "---\nname: cx\ndescription: codex skill\n---\ncx body\n")
    w(f"{home}/.codex/hooks/pre-bash.ts", "export default 1\n")
    w(f"{home}/.codex/hooks/post-edit.js", "module.exports = 1\n")
    w(f"{home}/.codex/hooks/random.ts", "x\n")


# (이름, 단계들). 단계 문법은 tui_slash_probe와 같다.
SCENARIOS = [
    # 열기·Skills 탭·항목 이동·Esc 닫기.
    ("open-close", ["T:/extensions", "K:ENTER", "W:2", "S:", "K:DOWN", "S:", "K:ESC", "S:"]),
    # 탭 전환(Hooks·MCPs)과 범위(s) 전환.
    ("tabs", ["T:/extensions", "K:ENTER", "W:2", "K:RIGHT", "S:", "K:RIGHT", "S:", "K:RIGHT", "S:", "T:s", "S:", "T:s", "S:", "K:ESC"]),
    # e 토글(프로젝트 스킬 끄기·켜기), 설정 `disabledExtensions` 부작용.
    ("toggle", ["T:/extensions", "K:ENTER", "W:2", "T:e", "W:1", "S:", "T:e", "W:1", "S:", "K:ESC"]),
    # MCP 탭에서 e 토글(disabledServers + disabledExtensions 부작용).
    ("toggle-mcp", ["T:/extensions", "K:ENTER", "W:2", "K:RIGHT,RIGHT", "T:e", "W:1", "S:", "T:e", "W:1", "S:", "K:ESC"]),
    # x 삭제 확인 → y 확정.
    ("remove", ["T:/extensions", "K:ENTER", "W:2", "T:x", "S:", "T:y", "W:1", "S:", "K:ESC"]),
    # 훅 탭에서 e는 stored-only 문구를 띄운다(토글 불가).
    # 훅 탭에서 x + y는 훅 파일을 지운다.
    # MCP 탭에서 x + y는 `mcpServers`에서 서버 항목을 지운다.
    ("mcp-remove", ["T:/extensions", "K:ENTER", "W:2", "K:RIGHT,RIGHT", "T:x", "S:", "T:y", "W:1", "S:", "K:ESC"]),
    ("hook-remove", ["T:/extensions", "K:ENTER", "W:2", "K:RIGHT", "T:x", "T:y", "W:1", "S:", "K:ESC"]),
    ("hook-toggle", ["T:/extensions", "K:ENTER", "W:2", "K:RIGHT", "T:e", "W:1", "S:", "K:ESC"]),
    # x 확인을 y가 아닌 키로 취소하고 q로 닫는다.
    ("remove-cancel-quit", ["T:/extensions", "K:ENTER", "W:2", "T:x", "S:", "T:n", "S:", "T:q", "S:"]),
    # 가져오기 마법사(i): 단계 화면, Claude 프로젝트 → Project .gjc, skip 정책, 미리보기 쪽 넘김, 적용·결과·닫기.
    ("import-claude-project-skip", ["T:/extensions", "K:ENTER", "W:2", "T:i", "S:", "K:DOWN", "S:", "K:UP,ENTER", "S:", "K:ENTER", "S:", "K:ENTER", "S:",
        "K:ENTER", "W:1", "S:", "K:RIGHT", "S:", "K:RIGHT", "S:", "K:LEFT", "S:", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:RIGHT", "S:", "K:ESC"]),
    # rename 정책: 이름 충돌이 -imported로 들어간다.
    ("import-claude-project-rename", ["T:/extensions", "K:ENTER", "W:2", "T:i", "K:ENTER", "K:ENTER", "K:ENTER", "K:DOWN,ENTER", "W:1", "S:", "K:RIGHT", "S:",
        "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:RIGHT", "S:", "K:RIGHT", "S:", "K:ESC"]),
    # 전역 스코프(s)에 Claude 사용자 배치를 overwrite로.
    ("import-claude-user-overwrite", ["T:/extensions", "K:ENTER", "W:2", "T:s", "T:i", "S:", "K:ENTER", "K:DOWN,ENTER", "K:ENTER", "K:DOWN,DOWN,ENTER", "W:1", "S:",
        "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:RIGHT,RIGHT", "S:", "K:ESC"]),
    # Codex 사용자 → 전역, 표면 전부, skip.
    ("import-codex-user-global", ["T:/extensions", "K:ENTER", "W:2", "T:s", "T:i", "K:DOWN,ENTER", "S:", "K:DOWN,ENTER", "S:", "K:ENTER", "K:ENTER", "W:1", "S:",
        "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:RIGHT", "S:", "K:ESC"]),
    # Codex 사용자 → 프로젝트(MCP만): 프로젝트 목적지는 환경 변수 참조를 빼고 경고한다.
    ("import-codex-user-project-mcps", ["T:/extensions", "K:ENTER", "W:2", "T:i", "K:DOWN,ENTER", "K:DOWN,ENTER", "K:DOWN,DOWN,DOWN,ENTER", "K:ENTER", "W:1", "S:",
        "K:ENTER", "W:1", "S:", "K:ESC", "S:", "K:ESC"]),
    # 훅만: 프로젝트 저장 전용 경고와 결과 문구.
    ("import-hooks-only", ["T:/extensions", "K:ENTER", "W:2", "T:i", "K:ENTER", "K:ENTER", "K:DOWN,DOWN,ENTER", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:ESC", "S:", "K:ESC"]),
    # 훅 둘이 같은 phase 폴더로 가는 전역 가져오기(원본 거래가 첫 파일 이름으로 묶는 동작까지).
    ("import-hooks-global", ["T:/extensions", "K:ENTER", "W:2", "T:s", "T:i", "K:ENTER", "K:ENTER", "K:DOWN,DOWN,ENTER", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:ESC", "S:", "K:ESC"]),
    # 취소: 첫 단계 Esc, 미리보기 Esc(쓰지 않음), 그 뒤 q.
    ("import-cancel", ["T:/extensions", "K:ENTER", "W:2", "T:x", "T:n", "T:i", "S:", "K:ESC", "S:", "T:i", "K:ENTER,ENTER,ENTER,ENTER", "W:1", "K:ESC", "S:", "T:q", "S:"]),
]


def run(label, exe, steps):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen(
        [sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(0.5)
    P.SEED_HOOK = seed
    s = P.Session(label, exe, 110, 60)
    P.SEED_HOOK = None
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(0.5)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("S:"):
                caps.append(s.cap(True))
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.2)
        s.keys("C-c")
        time.sleep(0.15)
        s.keys("C-c")
        for _ in range(60):
            if not s.alive():
                break
            time.sleep(0.1)
    finally:
        s.kill()
        mock.kill()
    eff = effects(s)
    return caps, eff


def effects(s):
    """시드·토글·삭제가 남긴 파일 부작용(경로는 `<home>`·`<work>`로 지운다)."""
    out = {"config": [], "files": [], "mcp": [], "contents": {}}
    cfg = f"{s.home}/agent/config.yml"
    if os.path.exists(cfg):
        out["config"] = [l.rstrip() for l in open(cfg) if l.strip() and not l.startswith(("configSchemaVersion", "lastChangelogVersion"))]
    # 이 기능이 건드리는 나무만 본다: 프로젝트 `.gjc/{skills,hooks,mcp.json}`와 전역 `agent/{skills,mcp.json}`
    # (원본이 `.gjc/state/sdk`에 두는 실행 산출물은 명령과 무관해 뺀다).
    for sub in ("skills", "hooks"):
        for root, _, files in os.walk(f"{s.work}/.gjc/{sub}"):
            for f in files:
                out["files"].append(os.path.join(root, f).replace(s.work, "<work>"))
    if os.path.exists(f"{s.work}/.gjc/mcp.json"):
        out["files"].append("<work>/.gjc/mcp.json")
    for root, _, files in os.walk(f"{s.home}/agent/skills"):
        for f in files:
            out["files"].append(os.path.join(root, f).replace(s.home, "<home>"))
    if os.path.exists(f"{s.home}/agent/mcp.json"):
        out["files"].append("<home>/agent/mcp.json")
    out["files"].sort()
    mcp = f"{s.work}/.gjc/mcp.json"
    if os.path.exists(mcp):
        out["mcp"] = [l.rstrip().replace(s.home, "<home>").replace(s.work, "<work>") for l in open(mcp)]
    # 가져오기가 쓴 내용·권한(두 스코프의 skills·hooks·mcp.json).
    for top, tag in ((f"{s.work}/.gjc", "<work>/.gjc"), (f"{s.home}/agent", "<home>/agent")):
        for sub in ("skills", "hooks", "mcp.json"):
            base = os.path.join(top, sub)
            paths = [base] if os.path.isfile(base) else [os.path.join(r, f) for r, _, fs in os.walk(base) for f in fs]
            for path in paths:
                st = os.lstat(path)
                text = open(path, errors="replace").read().replace(s.home, "<home>").replace(s.work, "<work>")
                out["contents"][path.replace(top, tag)] = f"{oct(st.st_mode & 0o777)}\n{text}"
    return out


def norm(cap):
    keep = []
    for l in cap.split("\n"):
        l = re.sub(r"/tmp/tui-probe-[a-z0-9]+(-[a-z]+)?/home", "<home>", l)
        l = re.sub(r"/tmp/tui-probe-[a-z0-9]+(-[a-z]+)?/work", "<work>", l)
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        l = re.sub(r"^\x1b\[49m", "", l)
        keep.append(l.rstrip())
    while keep and not ANSI.sub("", keep[-1]).strip():
        keep.pop()
    return [l for l in keep if ANSI.sub("", l).strip()]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default="/tmp/extensions-probe.json")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    result = {"scenarios": {}, "total": 0, "good": 0}
    total = good = 0
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        oc, oe = run("orig", a.orig, steps)
        rc, re_ = run("rust", a.gjcn, steps)
        screens = [(norm(x) == norm(y)) for x, y in zip(oc, rc)]
        matched = [k for k in oe if oe[k] == re_[k]]
        bad = [k for k in oe if oe[k] != re_[k]]
        total += len(screens) + len(oe)
        good += sum(screens) + len(matched)
        result["scenarios"][name] = {
            "screens": screens,
            "effects_matched": matched,
            "effects_bad": bad,
        }
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} 부작용 {len(matched)}/{len(oe)}" + (f"  불일치: {bad}" if bad else ""))
        for i, ok in enumerate(screens):
            if not ok:
                import difflib

                d = [
                    l
                    for l in difflib.unified_diff(norm(oc[i]), norm(rc[i]), lineterm="", n=0)
                    if not l.startswith(("---", "+++", "@@"))
                ]
                print("    [화면", i, "]")
                for l in d[:14]:
                    print("   ", repr(l[:150]))
        for k in bad:
            print("   ", k, "orig:", oe[k], "rust:", re_[k])
    result["total"], result["good"] = total, good
    print(f"합계 일치 {good}/{total}")
    with open(a.out, "w") as f:
        json.dump(result, f, ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()
