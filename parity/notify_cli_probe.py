#!/usr/bin/env python3
"""`gjc notify` 대조: 원본 0.20.0과 gjcn을 같은 경로(`/tmp/notify-probe`)에서 차례로 돌려
stdout·stderr·종료 코드와 알림 상태 파일(에이전트 `notifications/`, 프로젝트 `.gjc/state`)을 비교한다.

처리 안 된 예외는 원본 Bun의 첫 줄(`[Uncaught Exception] …`)만 비교한다(스택·crash 기록·오류 속성 줄 제외).
gjcn이 "not supported yet"로 멈추는 경로(실제 페어링·스레드 결속·데몬 본체)는 대조하지 않는다.
"""
import json, os, re, shutil, stat, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
BASE = "/tmp/notify-cli-probe"
HOME = f"{BASE}/home"
AGENT = f"{BASE}/agent"
CWD = f"{BASE}/proj"
NOTI = f"{AGENT}/notifications"
SDK = f"{CWD}/.gjc/state/sdk"
DEAD = 1999999998
TOKEN = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken"


def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def cfg(text):
    return lambda: w(f"{AGENT}/config.yml", text)


telegram_on = cfg(f"notifications:\n  enabled: true\n  telegram:\n    enabled: true\n    botToken: \"{TOKEN}\"\n    chatId: \"42\"\n")
telegram_master_off = cfg(f"notifications:\n  enabled: false\n  telegram:\n    enabled: true\n    botToken: \"{TOKEN}\"\n    chatId: \"42\"\n")
slack_on = cfg("notifications:\n  enabled: true\n  slack:\n    enabled: true\n    botToken: xoxb-1-2-abc\n    appToken: xapp-1-abc\n    workspaceId: T1\n    channelId: C1\n")
discord_partial = cfg("notifications:\n  enabled: true\n  discord:\n    enabled: true\n    botToken: abc\n")
malformed_root = cfg("notifications: 3\n")
bad_verbosity = cfg("notifications:\n  verbosity: loud\n")


def dead_owner_lock():
    w(f"{NOTI}/telegram-daemon.state.json", json.dumps({"pid": DEAD, "incarnation": "linux:1", "ownerId": "dead", "acquisitionId": "a", "tokenFingerprint": "f", "chatId": "c", "startedAt": 1, "heartbeatAt": 1, "version": 1, "generation": 222}))
    w(f"{NOTI}/telegram-daemon.lock", "{}")


def orphan_lock():
    w(f"{NOTI}/telegram-daemon.lock", "{}")


def endpoints():
    w(f"{SDK}/dead-ep.json", json.dumps({"sessionId": "dead-ep", "pid": DEAD, "url": "ws://x", "token": "t"}))
    w(f"{SDK}/pidless.json", json.dumps({"sessionId": "pidless", "url": "ws://x", "token": "t"}))
    w(f"{SDK}/bad.json", "{oops")


N = "notify"
CASES = [
    ("status-default", [], [[N], [N, "status"]]),
    ("status-telegram", [telegram_on], [[N, "status"]]),
    ("status-master-off", [telegram_master_off], [[N, "status"]]),
    ("status-slack", [slack_on], [[N, "status"]]),
    ("status-discord-partial", [discord_partial], [[N, "status"]]),
    ("status-ignores-flags", [], [[N, "status", "--token", "x", "--probe"]]),
    ("health-default", [], [[N, "health"], [N, "health", "--probe"], [N, "health", "--probe", "--probe"]]),
    ("health-provider", [discord_partial], [[N, "health", "--provider", "discord"], [N, "health", "--provider", "discord", "--probe"], [N, "health", "--provider", "slack"]]),
    ("health-telegram", [telegram_on], [[N, "health"], [N, "health", "--provider", "telegram"]]),
    ("health-probe-network", [telegram_on], [[N, "health", "--provider", "telegram", "--probe"]]),
    ("health-dead-owner", [dead_owner_lock], [[N, "health"]]),
    ("test-default", [], [[N, "test"], [N, "test", "--message", "hi"]]),
    ("test-telegram", [telegram_on], [[N, "test"], [N, "test", "--provider", "telegram", "--message", "hi"], [N, "test", "--provider", "slack"]]),
    ("test-master-off", [telegram_master_off], [[N, "test", "--provider", "telegram"]]),
    ("recovery-empty", [], [[N, "recovery"]]),
    ("recovery-dead-owner", [dead_owner_lock, endpoints], [[N, "recovery"], [N, "recovery"]]),
    ("recovery-orphan-lock", [orphan_lock], [[N, "recovery"]]),
    ("config-malformed", [malformed_root], [[N, "status"], [N, "health"]]),
    ("config-bad-verbosity", [bad_verbosity], [[N, "status"]]),
    ("errors", [], [
        [N, "bogus"],
        [N, "status", "x"],
        [N, "test", "x"],
        [N, "status", "--provider", "telegram"],
        [N, "recovery", "--provider", "slack"],
        [N, "health", "--provider", "bogus"],
        [N, "recovery", "--force-daemon-lock"],
        [N, "status", "--nope"],
        [N, "setup", "bogus"],
    ]),
    ("help", [], [[N, "--help"], [N, "status", "-h"]]),
    ("setup-validation", [], [
        [N, "setup"],
        [N, "setup", "telegram"],
        [N, "setup", "telegram", "extra"],
        [N, "setup", "--token", ""],
        [N, "setup", "--token", "  "],
        [N, "setup", "discord"],
        [N, "setup", "discord", "--discord-bot-token", "a", "--discord-application-id", "b"],
        [N, "setup", "discord", "--discord-bot-token", "a", "--discord-application-id", "--x"],
        [N, "setup", "slack"],
        [N, "setup", "slack", "--slack-bot-token", "a", "--slack-app-token", "b", "--slack-workspace-id", "c"],
        [N, "setup", "--chat-id", "1"],
    ]),
    ("bind-thread", [], [
        [N, "bind-thread"],
        [N, "bind-thread", "--session-id", "s"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "abc"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1234567890123.2"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2", "--token", "t", "--redact"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2", "--owner-id", "o"],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2", "--token", ""],
        [N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2", "--smoke"],
    ]),
    ("activate-thread", [], [
        [N, "activate-thread"],
        [N, "activate-thread", "--session-id", "s"],
        [N, "activate-thread", "--session-id", "s", "--thread-ts", "1.2"],
        [N, "activate-thread", "--session-id", "s", "--agent-dir", "/x"],
        [N, "activate-thread", "--session-id", "s", "--probe", "--message", "m"],
    ]),
    ("daemon-internal-args", [], [
        [N, "daemon-internal"],
        [N, "daemon-internal", "--owner-id", "--x"],
        [N, "daemon-internal", "--owner-id", "-x"],
        [N, "daemon-internal", "--help"],
        [N, "daemon-internal", "--owner-id", "bad\u2028id"],
        [N, "daemon-internal", "--owner-id"],
    ]),
    ("bind-thread-bad-config", [malformed_root], [[N, "bind-thread", "--session-id", "s", "--thread-ts", "1.2"]]),
    ("setup-bad-config", [malformed_root], [[N, "setup"], [N, "setup", "discord"]]),
]

UNCAUGHT = re.compile(r"^\[Uncaught Exception\] ")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def norm_err(text):
    lines = text.split("\n")
    if not any(UNCAUGHT.match(l) for l in lines):
        return text
    keep = []
    for l in lines:
        if l.startswith("    at ") or "crash recorded at" in l or l.startswith("{\"code\""):
            continue
        keep.append(l)
    return "\n".join(keep)


def snapshot():
    out = {}
    for top in (NOTI, f"{CWD}/.gjc"):
        if not os.path.exists(top):
            continue
        for base, dirs, files in os.walk(top):
            for name in sorted(dirs + files):
                p = os.path.join(base, name)
                st = os.lstat(p)
                key = UUID.sub("<uuid>", p)
                if stat.S_ISDIR(st.st_mode):
                    out[key] = "dir"
                else:
                    out[key] = "file\n" + open(p, errors="replace").read()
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
        os.makedirs(f"{HOME}/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", f"{HOME}/.gjc/natives")
    outs = []
    for args in runs:
        p = subprocess.run([exe, *args], env=env, cwd=CWD, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120)
        norm = lambda t: t.replace("gjcn", "gjc")
        outs.append((norm(p.stdout), norm_err(norm(p.stderr)), p.returncode))
    if native:
        os.unlink(f"{HOME}/.gjc/natives")
        os.rmdir(f"{HOME}/.gjc")
    snap = snapshot()
    # 원본만 쓰는 crash 기록은 비교에서 뺀다.
    return outs, {k: v for k, v in snap.items() if not k.endswith("gjc-crash.log")}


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
                                print(f"  run{i} {' '.join(runs[i])} {tag} line {k}\n    orig: {x!r}\n    rust: {y!r}")
                                break
                    else:
                        print(f"  run{i} {' '.join(runs[i])} {tag}\n    orig: {a[j]!r}\n    rust: {b[j]!r}")
        for k in sorted(set(o[1]) | set(r[1])):
            if o[1].get(k) != r[1].get(k):
                print(f"  file {k}\n    orig: {(o[1].get(k) or '')[:300]!r}\n    rust: {(r[1].get(k) or '')[:300]!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
