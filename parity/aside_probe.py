"""`/aside` 대조(원본 gjc 0.20.0 ↔ gjcn): TUI 화면 + print 모드(stdout·종료 코드).
가짜 Aside CLI(`$HOME/.local/bin/aside`, 셸 스크립트)를 심은 경우와 없는 경우를 본다.
실행: `tmux-sandbox python3 -B parity/aside_probe.py`(gjcn-work.slice 안에서). 결과 `/tmp/aside-probe.json`.
"""
import json, os, re, shutil, subprocess, sys

sys.path.insert(0, os.path.dirname(__file__))
import import_session_probe as I
import tui_screen_probe as P
import tui_slash_probe as S

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
FAKE = """#!/bin/sh
if [ "$1" = --version ]; then echo 'aside 9.9.9'; exit 0; fi
echo "argv:$#:$*"
[ "$2" = fail ] && { echo oops >&2; exit 4; }
[ "$2" = quiet ] && exit 2
exit 0
"""
CMDS = ["/aside", "/aside help", "/aside mcp", "/aside mcp x", "/aside repl", "/aside hi there", "/aside exec", "/aside exec 'x", "/aside exec -m \"a b\" fail", "/aside exec quiet", "/aside --flag a", "/aside account list", "/aside REPL"]


def plant(home):
    d = os.path.join(home, ".local", "bin")
    os.makedirs(d, exist_ok=True)
    p = os.path.join(d, "aside")
    open(p, "w").write(FAKE)
    os.chmod(p, 0o755)


def norm(text):
    text = re.sub(r"\b(orig|rust)-(home|agent)", r"L-\2", text)
    return re.sub(r"tui-probe-([a-z]+)-(orig|rust)", r"tui-probe-\1-L", text)


def tui_steps():
    steps = []
    for c in CMDS:
        steps += [c, "W:2", "S:"]
    return steps


def tail(cap, n=14):
    lines = [norm(l.rstrip()) for l in P.ANSI.sub("", cap).split("\n")]
    # 원본 설정 감시의 비동기 경고(명령과 무관, 나타나는 시점이 매번 다름)는 뺀다.
    body = [l for l in lines if l.strip() and "Configuration hot reload" not in l and "Configuration reloaded" not in l]
    # 환영 상자·상태줄·입력창 줄은 빼고 출력 줄만 본다.
    body = [l for l in body if not l.lstrip().startswith(("│", "╭", "╰", "─")) and "⬢" not in l]
    return body[-n:]


def print_case(label, exe, cmd, fake):
    home = f"{I.BASE}/{label}-home"
    agent = f"{I.BASE}/{label}-agent"
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(agent, ignore_errors=True)
    os.makedirs(agent)
    os.makedirs(I.WORK, exist_ok=True)
    if fake:
        plant(home)
    open(os.path.join(agent, "models.yml"), "w").write(I.MODELS_YML)
    open(os.path.join(agent, "config.yml"), "w").write(I.CONFIG_YML)
    env = {"HOME": home, "GJC_CODING_AGENT_DIR": agent, "PATH": "/usr/bin:/bin", "CI": "1", "GJC_NOTIFY": "off"}
    r = subprocess.run([exe, "-p", cmd], cwd=I.WORK, env=env, capture_output=True, text=True, timeout=120)
    return {"exit": r.returncode, "stdout": norm(r.stdout), "stderr": norm(r.stderr.strip())[:300]}


def main():
    report, ok, total = {}, 0, 0
    for fake in (False, True):
        key = "fake" if fake else "missing"
        P.SEED_HOOK = (lambda home, _w: plant(home)) if fake else None
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, _ = S.run(label, exe, tui_steps())
            res[label] = [tail(c) for c in caps]
        same = sum(a == b for a, b in zip(res["orig"], res["rust"]))
        print(f"tui-{key}: {same}/{len(res['orig'])}")
        ok += same
        total += len(res["orig"])
        report[f"tui-{key}"] = res
        pres = {"orig": [], "rust": []}
        for cmd in CMDS:
            for label, exe in (("orig", ORIG), ("rust", RUST)):
                pres[label].append(print_case(label, exe, cmd, fake))
        same = sum(a == b for a, b in zip(pres["orig"], pres["rust"]))
        print(f"print-{key}: {same}/{len(CMDS)}")
        ok += same
        total += len(CMDS)
        report[f"print-{key}"] = pres
    json.dump(report, open("/tmp/aside-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
