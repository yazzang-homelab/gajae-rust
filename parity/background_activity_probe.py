#!/usr/bin/env python3
"""백그라운드 활동 표시줄·접힘 표시 대조 탐침.
원본 `syncActivityIndicator`/`resolveActivityIndicatorMessage`의 `⠋ Background: N monitor…` 줄과,
steer로 접힌 도구 상자(`⏳` 보류 아이콘 + `fold:` 안내 줄)를 원본·gjcn이 같은지 화면으로 비교한다.
상태줄 작업 칸(🦞 monitors·⏱ crons·⏸ N folded·`N job running`)도 같은 단계에서 잰다.

  python3 -B parity/background_activity_probe.py [--only fold] [--out /tmp/background-activity-probe.json]
"""

import json, re, subprocess, sys, time, argparse, os

ROOT = "/root/tmp/gjc-native"
sys.path.insert(0, f"{ROOT}/parity")
import tui_screen_probe as P
from monitors_probe import side_effects, KEYS

# monitors_probe와 같은 정규화에서, 이번에 고친 표시 자리(`Background:`·`fold:`·⏳/✔ 아이콘)는 뺀다.
# 대신 상태줄을 줄째 지우지 않고 안쪽만 정규화한다(작업 칸 🦞·⏱·⏸·`N job running` 비교 대상).
def normalize(caps, work, home):
    out = []
    for l in caps.split("\n"):
        l = l.rstrip()
        plain = re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", l))
        if re.match(r"[╭│╰]", plain):
            continue
        if re.search(r"\d+ \*+ \S+ \(.*\)$", plain) or re.match(r"\[\s*\S+ \d+ \S+\]", plain):
            continue
        plain = plain.replace(work, "<work>").replace(home, "<home>")
        plain = re.sub(r"/tmp/tui-probe-\S*", "<t>", plain)
        plain = re.sub(r"tui-probe-\S*/work", "<work>", plain)
        plain = re.sub(r"v\d+\.\d+\.\d+", "vX", plain)
        # 난수 식별자(cron·작업·배경 id).
        plain = re.sub(r"Scheduled \S+", "Scheduled <id>", plain)
        plain = re.sub(r"cron:\S+|monitor:\S+|folded:\S+", "<ref>", plain)
        plain = re.sub(r"job:\d+|bg_\d+", "<id>", plain)
        plain = re.sub(r"\bin \d+[mh]\b|\b\d+m ago\b", "<rel>", plain)
        # 작업 소요 시간 `(3.9s)`.
        plain = re.sub(r"\(\d+(?:\.\d+)?s\)", "(<dur>)", plain)
        if re.search(r"\d+% | 0\.\d+\.\d+$", plain):
            continue
        if "Warning: Configuration hot reload validate failed" in plain:
            continue
        if "Error: Stream disconnected" in plain:
            continue
        plain = re.sub(r"[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]", "◆", plain)
        plain = re.sub(r"─+", "─", plain)
        out.append(plain)
    while out and not out[-1].strip():
        out.pop()
    while out and not out[0].strip():
        out.pop(0)
    return [l for l in out if l.strip()]


def run(label, exe, steps):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = P.Session(label, exe, 110, 40)
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(2)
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
                caps.append(s.cap())
            elif step.startswith("WF:"):
                # 화면에 글이 뜰 때까지 기다린다(최대 WF:<글>:<초>).
                text, _, limit = step[3:].rpartition(":")
                s.wait_for(text, float(limit or 30))
                s.settle(2)
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.2)
    finally:
        s.kill()
        mock.kill()
    return caps, side_effects(s), s.work, s.home


# (label, steps)
SCENARIOS = [
    # 감시를 걸면 쉬는 동안 `⠋ Background: 1 monitor…`가 돌고, 모델이 도는 동안 `Working…⟦esc⟧ · 1 monitor`가 돈다.
    ("monitor", [
        "감시: tail -f /dev/null", "W:4", "S:",
        "느린", "W:1", "S:",
        "WF:모의 모델:30", "S:",
    ]),
    # 감시가 끝나면 활동 표시줄이 사라진다(끝남 알림이 새 실행을 연다).
    ("monitor-done", [
        "감시: sleep 3", "W:4", "S:",
        "WF:모의 모델:30", "W:2", "S:",
    ]),
    # steer가 오면 앞마당 명령이 접혀 `⏳` 상자 + `fold:` 줄 + `Background: 1 background bash…`가 남는다.
    ("fold", [
        "도구: sleep 60", "W:3",
        "계속해", "WF:Background::30", "W:1.5", "S:",
    ]),
    # 감시 + 접힌 명령: `Background: 1 background bash, 1 monitor…` (background bash가 먼저).
    ("monitor-fold", [
        "감시: tail -f /dev/null", "W:4",
        "도구: sleep 60", "W:3",
        "계속해", "WF:Background::30", "W:1.5", "S:",
    ]),
    # 크론만으로는 활동 표시줄이 뜨지 않는다(상태줄 ⏱ 칸만 생긴다).
    ("cron", [
        "크론: */5 * * * *|시험 프롬프트", "W:4", "S:",
    ]),
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default="/tmp/background-activity-probe.json")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    report = {}
    total = good = 0
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        oc, oe, ow, oh = run(f"actorig-{name}", a.orig, steps)
        rc, re_, rw, rh = run(f"actrust-{name}", a.gjcn, steps)
        on = [normalize(c, ow, oh) for c in oc]
        rn = [normalize(c, rw, rh) for c in rc]
        shots = []
        for i, (o, r) in enumerate(zip(on, rn)):
            shots.append({"shot": i, "match": o == r, "orig": None if o == r else o, "gjcn": None if o == r else r})
        effects_equal = oe == re_
        n_match = sum(1 for s in shots if s["match"]) + int(effects_equal)
        total += len(shots) + 1
        good += n_match
        report[name] = {"match": all(s["match"] for s in shots) and effects_equal, "shots": shots, "side_effects": {"orig": oe, "gjcn": re_, "equal": effects_equal}}
        mark = "MATCH" if report[name]["match"] else "DIFF"
        print(f"{name}: {mark} ({n_match}/{len(shots) + 1})")
        for s in shots:
            if not s["match"]:
                import difflib
                d = [l for l in difflib.unified_diff(s["orig"], s["gjcn"], lineterm="", n=1) if not l.startswith(("---", "+++", "@@"))]
                print("    [화면", s["shot"], "]")
                for l in d[:20]:
                    print("   ", l[:160])
        if not effects_equal:
            print("    [부작용] orig:", oe, "rust:", re_)
    print(f"합계 일치 {good}/{total}")
    json.dump(report, open(a.out, "w"), ensure_ascii=False, indent=1)
    print(f"-> {a.out}")


if __name__ == "__main__":
    main()
