#!/usr/bin/env python3
"""마우스(SGR 보고) 대조 탐침: `mouse.enabled`를 켠 원본과 gjcn에 같은 SGR 바이트를 보내 화면을 견준다.

단계 문법은 `tui_slash_probe`와 같고, `M:<seq>`는 SGR 마우스 보고 바이트를 그대로 보낸다(예: `M:wheel-up:10,5`).
비교는 화면(글+색)과 tmux 클립보드 버퍼(OSC 52)를 정규화한 뒤다.
"""
import json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

STATUS = re.compile(r"^ ⬢ ")
CONFIG_NOISE = re.compile(r"Configuration (hot reload validate failed|reloaded\.)")
REV = re.compile(r"\x1b\[7m|\x1b\[27m")


RATE = re.compile(r"⤴ [\d.]+/s / ")


def status_without_rate(line):
    """상태줄에서 출력 속도 칸(과 뒤 구분자)을 빼고, 그 폭을 메우던 채움선·공백 길이와 색은 견주지 않는다."""
    if "⬢" not in line:
        return line
    plain = re.sub(r"\x1b\[[0-9;]*m", "", line)
    return re.sub(r" +", " ", re.sub(r"─+", "─", RATE.sub("", plain)))


def norm(lines, work, color):
    out = []
    for l in lines:
        if color:
            # 반전 선택만 남기고 나머지 SGR은 지운다(원본 렌더 경합의 무의미 SGR 잡음을 줄인다).
            l = REV.sub(lambda m: "<7>" if m.group(0) == "\x1b[7m" else "<27>", l)
            l = P.ANSI.sub("", l)
        l = l.replace(work, "<work>")
        l = re.sub(r"\bv\d+\.\d+\.\d+\b", "vX", l)
        # 원본은 배포 빌드, 견주는 gjcn은 디버그 빌드다: 머리 상자의 빌드 표지는 길이까지 같게 맞춘다.
        l = re.sub(r"release build( · GJC Forge (?:\x1b\[[\d;]*m)?)─{9}", r"dev build\1" + "─" * 13, l)
        l = P.SPIN.sub("⠋", l)
        l = re.sub(r"⤴ [\d.]+/s\b", "⤴ R/s", l)
        if CONFIG_NOISE.search(l):
            continue
        out.append(l.rstrip())
    while out and not out[-1]:
        out.pop()
    return "\n".join(l for l in out if not STATUS.match(l))


# 마우스 보기 쉬운 별명 → SGR 바이트. `x,y`는 끝의 `:<x>,<y>`로 채운다.
def sgr(name, x, y):
    body = {
        "wheel-up": "64",
        "wheel-down": "65",
        "press": "0",
        "drag": "32",
        "release": "0",
    }[name]
    term = "m" if name == "release" else "M"
    return f"\x1b[<{body};{x};{y}{term}"


def run(label, exe, steps, mouse=True):
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    P.SEED_FILES = {"home/agent/config.yml": P.SEED_CONFIG + ("mouse:\n  enabled: true\n" if mouse else "")}
    s = P.Session(label, exe, 100, 30)
    P.SEED_FILES = {}
    P.tm("set-option", "-g", "set-clipboard", "on")
    caps = []
    clip = ""
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("M:"):
                name, _, xy = step[2:].partition(":")
                x, _, y = xy.partition(",")
                s.text(sgr(name, x or "10", y or "5"))
                s.settle(0.6)
            elif step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(k)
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
        clip = P.tm("show-buffer")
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
    return caps, clip, s


def main():
    orig = os.path.join(ROOT, ".orig/gjc-0.20.0")
    gjcn = os.path.join(ROOT, "gjcn/target/debug/gjcn")
    scenarios = [
        # (이름, 단계들, 마우스 설정). 단계는 tui_slash_probe 문법 + `M:이름:x,y`(SGR 보고 주입).
        ("wheel", ["긴글 60 천천", "W:9", "S:", "M:wheel-up:10,5", "S:", "M:wheel-up:10,5", "S:", "M:wheel-down:10,5", "M:wheel-down:10,5", "S:"], True),
        ("drag", ["긴글 30 천천", "W:6", "M:press:5,8", "M:drag:30,8", "S:", "M:release:30,8", "S:"], True),
        ("multi", ["긴글 30 천천", "W:6", "M:press:10,8", "M:release:10,8", "M:press:10,8", "S:", "M:release:10,8", "S:", "M:press:10,8", "M:release:10,8", "M:press:10,8", "S:", "M:release:10,8", "S:"], True),
        ("overlay", ["T:/model", "K:Enter", "S:", "M:press:40,15", "M:release:40,15", "S:"], True),
        # 설정 꺼짐: 터미널이 보고하지 않으니 휠은 무시(주입한 바이트에는 원본 기준 같은 동작이어야 한다).
        ("disabled", ["긴글 40 천천", "W:7", "M:wheel-up:10,5", "S:", "M:press:5,8", "M:drag:30,8", "S:", "M:release:30,8", "S:"], False),
        # 복사 주석(원본 `retainCopyAnnotations`): 답 전체를 끌어 고르면 클립보드에 마크다운 원문·표 칸 탭 잇기·코드 원문이 간다.
        ("copy-md", ["안녕", "W:2", "M:press:2,21", "M:drag:99,26", "M:release:99,26", "S:"], True),
        ("copy-table", ["긴표 3", "W:2", "M:press:2,18", "M:drag:99,26", "M:release:99,26", "S:"], True),
        ("copy-code", ["긴코드 3", "W:2", "M:press:2,22", "M:drag:99,26", "M:release:99,26", "S:"], True),
        # 탭이 든 코드: 코드 줄은 원래 철자(탭)로, 목록 안 코드도 원래 줄 조각으로, 답 전체는 탭 그대로의 원문으로 복사한다.
        ("copy-tab", ["탭코드", "W:2", "M:press:2,13", "M:drag:99,16", "M:release:99,16", "S:"], True),
        ("copy-tab-list", ["탭코드", "W:2", "M:press:2,22", "M:drag:99,23", "M:release:99,23", "S:"], True),
        # 칸이 접힌 표 줄은 칸마다 지운 이음 글(공백)로 다시 이어 한 줄로 복사한다(원본 cellGaps).
        ("copy-wrap", ["접힌표", "W:2", "M:press:2,20", "M:drag:99,25", "M:release:99,25", "S:"], True),
        ("copy-tab-all", ["탭코드", "W:2", "M:press:2,10", "M:drag:99,26", "M:release:99,26", "S:"], True),
    ]
    only = sys.argv[1:]
    if only:
        scenarios = [s for s in scenarios if s[0] in only]
    res = {"orig": {}, "rust": {}, "clip": {}}
    for name, steps, mouse in scenarios:
        for label, exe in (("orig", orig), ("rust", gjcn)):
            caps, clip, s = run(label, exe, steps, mouse)
            res[label][name] = [c.split("\n") for c in caps]
            res["clip"][f"{label}:{name}"] = clip
    json.dump(res, open("/tmp/mouse-probe.json", "w"), ensure_ascii=False, indent=1)
    total = good = 0
    for name, _, _ in scenarios:
        o, r = res["orig"][name], res["rust"][name]
        if name.startswith("copy-"):
            # 짧은 답은 턴 시간이 출력 속도 칸의 최소 100ms 문턱 근처라 빠른 쪽만 칸을 숨긴다: 복사 장면에서는 그 칸을 견주지 않는다.
            o, r = ([[status_without_rate(l) for l in c] for c in side] for side in (o, r))
        for i in range(max(len(o), len(r))):
            total += 1
            oc = norm(o[i], f"tui-probe-{P.SOCK}-orig", False) if i < len(o) else None
            rc = norm(r[i], f"tui-probe-{P.SOCK}-rust", False) if i < len(r) else None
            ok = oc == rc
            good += ok
            print(f"{name} 화면{i} 글: {'일치' if ok else '다름'}")
            if not ok:
                import difflib
                for l in list(difflib.unified_diff((oc or "").split("\n"), (rc or "").split("\n"), lineterm="", n=1))[:16]:
                    print("   ", l[:140])
            # 반전(`<7>`…`<27>`)만 남긴 색 비교.
            total += 1
            oa = norm(o[i], f"tui-probe-{P.SOCK}-orig", True) if i < len(o) else None
            ra = norm(r[i], f"tui-probe-{P.SOCK}-rust", True) if i < len(r) else None
            ok = oa == ra
            good += ok
            print(f"{name} 화면{i} 반전: {'일치' if ok else '다름'}")
            if not ok:
                import difflib
                for l in list(difflib.unified_diff((oa or "").split("\n"), (ra or "").split("\n"), lineterm="", n=1))[:16]:
                    print("   ", l[:140])
        co, cr = res["clip"][f"orig:{name}"], res["clip"][f"rust:{name}"]
        print(f"{name} 클립보드: {'일치' if co == cr else '다름'}")
        if co != cr:
            print("   orig:", repr(co[:300]))
            print("   rust:", repr(cr[:300]))
        total += 1
        good += co == cr
    print(f"합계 일치 {good}/{total}")


if __name__ == "__main__":
    main()
