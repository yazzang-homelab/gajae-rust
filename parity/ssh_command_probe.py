"""`/ssh` SSH 호스트 관리 명령 대조(원본 gjc 0.20.0 ↔ gjcn).

화면, 쓴 `ssh.json`(프로젝트·사용자), 다음 요청의 도구 수(`refreshSshTool`로 `ssh`가 활성이 되는지)를 견준다.
실행: `tmux-sandbox python3 -B parity/ssh_command_probe.py [--only a,b]`(gjcn-work.slice 안에서).
"""
import json, os, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as T

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
LOG = "/tmp/ssh-command-probe-mock.jsonl"


def cmd(text, wait=1.0):
    return [f"T:{text}", "K:ENTER", "W:0.3", "K:ENTER", f"W:{wait}", "S:"]


SCENARIOS = [
    ("help", {}, cmd("/ssh") + cmd("/ssh help")),
    ("list-empty", {}, cmd("/ssh list")),
    ("add", {}, cmd('/ssh add box --host 10.0.0.1 --user me --port 2222 --key ~/.ssh/id --desc "my box" --compat') + cmd("/ssh list") + cmd("/ssh add box --host 10.0.0.2") + ["hello", "W:3", "S:"]),
    ("add-user", {}, cmd("/ssh add u1 --host u.example --scope user") + cmd("/ssh add p1 --host p.example --port 22") + cmd("/ssh list") + cmd("/ssh rm u1 --scope user") + cmd("/ssh remove p1") + cmd("/ssh list") + ["hello", "W:3", "S:"]),
    ("errors", {}, cmd("/ssh add") + cmd("/ssh add --host x") + cmd("/ssh add b") + cmd("/ssh add b --host") + cmd("/ssh add b --host h --port 22oops") + cmd("/ssh add b --host h --port 70000") + cmd("/ssh add b --host h --scope x") + cmd("/ssh add b --host h --bad") + cmd('/ssh add "a b" --host h') + cmd("/ssh foo")),
    ("remove-errors", {}, cmd("/ssh remove") + cmd("/ssh remove nope") + cmd("/ssh rm x --scope user") + cmd("/ssh rm x --wat")),
    # 프로젝트 루트의 `ssh.json`·`.ssh.json`은 읽기 전용 발견 목록으로 나온다. 이미 `.gjc/ssh.json`에 있는 이름은 빠진다.
    ("discovered", {
        "work/ssh.json": json.dumps({"hosts": {"legacy": {"host": "l.example", "username": "root", "port": 22}, "dup": {"host": "d.example"}}}),
        "work/.ssh.json": json.dumps({"hosts": {"dot": {"host": "dot.example", "port": "2200"}}}),
        "work/.gjc/ssh.json": json.dumps({"hosts": {"dup": {"host": "proj.example"}}, "extra": 1}),
    }, cmd("/ssh list") + cmd("/ssh add n1 --host n.example") + cmd("/ssh list") + ["hello", "W:3", "S:"]),
    ("broken", {"work/.gjc/ssh.json": "{not json"}, cmd("/ssh list") + cmd("/ssh remove a")),
]


def files(label):
    base = f"/tmp/tui-probe-{P.SOCK}-{label}"
    out = {}
    for rel in ("work/.gjc/ssh.json", "home/agent/ssh.json"):
        p = f"{base}/{rel}"
        if os.path.exists(p):
            out[rel] = (open(p).read(), oct(os.stat(p).st_mode & 0o777))
    return out


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, seed, steps in SCENARIOS:
        if only and name not in only:
            continue
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            P.SEED_FILES = seed
            caps, eff = T.run(label, exe, steps, LOG)
            # 격리 폴더 이름(`…-orig/`·`…-rust/`)만 다른 경로 줄은 같게 본다.
            res[label] = {"caps": [T.norm(c).replace(f"-{label}/", "-X/") if isinstance(T.norm(c), str) else [l.replace(f"-{label}/", "-X/") for l in T.norm(c)] for c in caps], "files": files(label), "tools": [r[2] for r in eff.get("requests", [])]}
        report[name] = res
        same = 0
        a, b = res["orig"], res["rust"]
        for x, y in zip(a["caps"], b["caps"]):
            total += 1
            ok += x == y
            same += x == y
        for key in ("files", "tools"):
            total += 1
            ok += a[key] == b[key]
            same += a[key] == b[key]
        print(f"{name}: {same}/{len(a['caps']) + 2} files={'O' if a['files'] == b['files'] else 'X'} tools={a['tools']} vs {b['tools']}")
    json.dump(report, open("/tmp/ssh-command-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
