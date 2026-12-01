#!/usr/bin/env python3
"""/mcp 슬래시 명령 대조 탐침: 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 각 단계의 화면을 견준다.
가짜 stdio MCP 서버(`fake_mcp_server.py`)를 띄워 connect·disconnect·suspend·resume·reconnect·status의 결과를 비교하고,
제어가 없는 세션(`--no-mcp`)에서 입력이 프롬프트로 흘러가는지도 본다.
세 면: `session`(일반 autoload), `exact`(--mcp-config), `off`(--no-mcp, 프롬프트 통과).
결과 요약은 /tmp/mcp-probe.json에 쓴다."""
import argparse, difflib, glob, json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "TAB": "Tab"}
FAKE = os.path.join(ROOT, "parity/fake_mcp_server.py")

# 일반 autoload 선언: 사용자 폴더라 stdio가 허가다. `off`는 autoload:false, `gone`은 연결이 실패하는 선언이다.
MCP_JSON = json.dumps({"mcpServers": {
    "fake": {"command": "python3", "args": [FAKE]},
    "off": {"command": "python3", "args": [FAKE], "autoload": False},
    "gone": {"command": "python3", "args": ["/tmp/mcp-probe-nonexistent-xyz.py"]},
}}, sort_keys=True)

# 정확한 파일 선언: `off`는 autoload:false라 장부가 몰라 `unavailable`로 보인다.
EXACT_JSON = json.dumps({"mcpServers": {
    "fake": {"type": "stdio", "command": "python3", "args": [FAKE]},
    "off": {"type": "stdio", "command": "python3", "args": [FAKE], "autoload": False},
}}, sort_keys=True)

# (이름, 부가 인자(목록은 세션 폴더 경로에 매인다), seed 파일, 단계들). 단계는 tui_slash_probe의 규칙.
# 명령은 `T:`(한꺼번에 입력)+`K:ENTER,ENTER`로 보낸다: 하위 명령 자동완성이 뜨면 첫 Enter가 완성을 받고 다음 Enter가 보낸다.
SCENARIOS = [
    ("session", [], {"home/agent/mcp.json": MCP_JSON}, [
        "T:/mcp", "K:ENTER,ENTER", "S:",
        "T:/mcp list", "K:ENTER,ENTER", "S:",
        "T:/mcp disconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp status", "K:ENTER,ENTER", "S:",
        "T:/mcp connect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp reconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp disconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp reconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp connect off", "K:ENTER,ENTER", "S:",
        "T:/mcp status", "K:ENTER,ENTER", "S:",
        "T:/mcp suspend fake", "K:ENTER,ENTER", "S:",
        "T:/mcp connect ghost", "K:ENTER,ENTER", "S:",
        "T:/mcp connect", "K:ENTER,ENTER", "S:",
        "T:/mcp status extra", "K:ENTER,ENTER", "S:",
        "T:/mcp disconnect gone", "K:ENTER,ENTER", "S:",
        "T:/mcp connect gone", "K:ENTER,ENTER", "S:",
    ]),
    ("exact", ["--mcp-config", "{base}/exact-mcp.json"], {"base/exact-mcp.json": EXACT_JSON}, [
        "T:/mcp", "K:ENTER,ENTER", "S:",
        "T:/mcp status", "K:ENTER,ENTER", "S:",
        "T:/mcp list", "K:ENTER,ENTER", "S:",
        "T:/mcp suspend fake", "K:ENTER,ENTER", "S:",
        "T:/mcp status", "K:ENTER,ENTER", "S:",
        "T:/mcp resume fake", "K:ENTER,ENTER", "S:",
        "T:/mcp reconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp suspend fake", "K:ENTER,ENTER", "S:",
        "T:/mcp reconnect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp resume fake", "K:ENTER,ENTER", "S:",
        "T:/mcp suspend ghost", "K:ENTER,ENTER", "S:",
        "T:/mcp connect fake", "K:ENTER,ENTER", "S:",
        "T:/mcp suspend", "K:ENTER,ENTER", "S:",
        "T:/mcp status extra", "K:ENTER,ENTER", "S:",
        "T:/mcp bogus", "K:ENTER,ENTER", "S:",
    ]),
    # `--no-mcp`: `/mcp`는 팔레트에 없고 `{prompt: command.text}`로 일반 프롬프트가 된다. 뒤에 팔레트 후보가 없는
    # 인자를 붙여 자동완성이 다른 명령으로 바꾸지 않게 한다(`mcp`만 치면 양쪽 모두 `deep-interview`를 받는다).
    ("off", ["--no-mcp"], {}, [
        "T:/mcp probe-tail", "K:ENTER,ENTER", "S:",
    ]),
]


class McpSession:
    """tui_screen_probe.Session과 같지만 띄울 때 부가 인자를 더할 수 있다."""

    def __init__(self, label, exe, extra_args, seeds):
        self.label, self.cols, self.rows = label, 110, 60
        base = f"/tmp/tui-probe-{P.SOCK}-{label}"
        shutil.rmtree(base, ignore_errors=True)
        self.base, self.home, self.work = base, f"{base}/home", f"{base}/work"
        os.makedirs(f"{self.home}/agent")
        os.makedirs(self.work)
        open(f"{self.home}/agent/models.yml", "w").write(P.SEED_MODELS % P.PORT)
        open(f"{self.home}/agent/config.yml", "w").write(P.SEED_CONFIG)
        for rel, content in seeds.items():
            root, _, sub = rel.partition("/")
            target = os.path.join(self.base if root == "base" else self.home if root == "home" else self.work, sub)
            os.makedirs(os.path.dirname(target), exist_ok=True)
            open(target, "w").write(content)
        self.target = label
        env = f"env HOME={self.home} GJC_CODING_AGENT_DIR={self.home}/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color LANG=C.UTF-8"
        extra = " ".join(a.format(base=base) for a in extra_args)
        cmd = f"{env} {os.path.abspath(exe)} --model mock/m {extra}"
        for _ in range(8):
            P.tm("new-session", "-d", "-s", self.target, "-x", str(self.cols), "-y", str(self.rows), "-c", self.work, cmd)
            time.sleep(0.4)
            if self.alive():
                break

    def cap(self):
        return P.tm("capture-pane", "-p", "-t", self.target)

    def alive(self):
        return self.target in P.tm("list-sessions", "-F", "#{session_name}").split()

    def keys(self, *k):
        P.tm("send-keys", "-t", self.target, *k)

    def text(self, s):
        P.tm("send-keys", "-t", self.target, "-l", s)

    def wait_for(self, needle, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.cap():
                return True
            time.sleep(0.1)
        return False

    def settle(self, quiet=1.0, timeout=20):
        last, since, end = None, time.time(), time.time() + timeout
        while time.time() < end:
            cur = P.SPIN.sub("⠋", self.cap())
            if cur != last:
                last, since = cur, time.time()
            elif time.time() - since >= quiet:
                break
            time.sleep(0.1)

    def kill(self):
        P.tm("kill-session", "-t", self.target)


def run(label, exe, extra_args, seeds, steps):
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = McpSession(label, exe, extra_args, seeds)
    caps = []
    try:
        s.wait_for("Type your message", 60)
        s.settle(2.0)
        for step in steps:
            if step.startswith("S:"):
                caps.append(s.cap())
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(0.5)
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.5)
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
    return caps


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    ap.add_argument("--side", default="", choices=["", "orig", "gjcn"], help="한쪽만 돌린다(다른 쪽 바이너리가 아직 없을 때)")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    total = good = 0
    report = {"scenarios": {}, "matched": 0, "total": 0}
    for name, extra_args, seeds, steps in SCENARIOS:
        if only and name not in only:
            continue
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
        oc = run(f"orig-{name}", a.orig, extra_args, seeds, steps)
        if a.side == "orig":
            for i, c in enumerate(oc):
                print(f"[{name} 화면 {i}]")
                print(c)
            report["scenarios"][name] = {"matched": None, "screens": len(oc), "diffs": []}
            continue
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
        gc = run(f"rust-{name}", a.gjcn, extra_args, seeds, steps)
        if a.side == "gjcn":
            for i, c in enumerate(gc):
                print(f"[{name} 화면 {i}]")
                print(c)
            continue
        on = [S.norm(c) for c in oc]
        gn = [S.norm(c) for c in gc]
        matched = sum(o == g for o, g in zip(on, gn))
        total += max(len(on), len(gn))
        good += matched
        print(f"{name}: 화면 {matched}/{max(len(on), len(gn))}")
        diffs = []
        for i, (o, g) in enumerate(zip(on, gn)):
            if o != g:
                d = [l for l in difflib.unified_diff(o, g, lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                diffs.append({"screen": i, "diff": d[:20]})
                print(f"    [화면 {i}]")
                for l in d[:14]:
                    print("   ", repr(l[:150]))
        report["scenarios"][name] = {"matched": matched, "screens": len(on), "diffs": diffs}
    report["matched"], report["total"] = good, total
    print(f"합계 일치 {good}/{total}")
    with open("/tmp/mcp-probe.json", "w") as f:
        json.dump(report, f, ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()
