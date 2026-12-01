"""모델 없이 여는 대화형 시작을 원본과 대조한다(원본 `main.ts` `shouldOpenModelSelectorOnStartup`·`NoModelSelectedError`).

장면마다 시작 화면과 (선택기를 Esc로 닫고) `hi`를 보낸 뒤의 화면에서, 환영 상자 아래 대화 줄과 상태 줄의 모델 칸을 비교한다.
선택기 자체(원본은 프리셋 보기)는 비교하지 않는다. 환영 상자의 모델·공급자 칸(`[ ⬢ … ]`)은 선택기를 닫은 뒤 화면에서 비교한다.

실행: tmux-sandbox 안에서 `TUI_PROBE_SOCK=nomodel python3 -B parity/no_model_start_probe.py [--only 이름,이름]`.
"""
import argparse
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BINS = (("orig", f"{ROOT}/.orig/gjc-0.20.0"), ("rust", f"{ROOT}/gjcn/target/debug/gjcn"))
SEED = P.SEED_MODELS
# (이름, models.yml, 인자)
CASES = [
    ("no-credentials", "# %d\n", ""),
    ("model-not-found", SEED, "--model zz/zz"),
    ("bare-model-not-found", SEED, "--model zzzz"),
]


def wrapper(label, exe, args):
    path = f"/tmp/no-model-{label}.sh"
    open(path, "w").write(f"#!/bin/sh\n{exe} {args}\nsleep 60\n")
    os.chmod(path, 0o755)
    return path


def view(cap):
    """환영 상자 칸과, 상자 아래부터 상태 줄까지의 대화 줄(상태 줄은 모델 칸만)."""
    lines = [l.rstrip() for l in P.ANSI.sub("", cap).split("\n")]
    pills = [l.strip("│ ").strip() for l in lines if re.search(r"\[ (⬢|📦) ", l)]
    pills = [re.sub(r"\s*│.*$", "", p) for p in pills]
    out, inside = [], False
    for l in lines:
        if l.startswith("╰") and "┴" in l:
            inside = True
            continue
        if not inside:
            continue
        if l.startswith(" ⬢ "):
            out.append(l.split(" / ")[0].strip())
            break
        if l.strip():
            out.append(l.strip())
    return pills, out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    only = [x for x in ap.parse_args().only.split(",") if x]
    same = total = 0
    for name, yml, args in CASES:
        if only and name not in only:
            continue
        P.SEED_MODELS = yml
        got = {}
        for label, exe in BINS:
            P.tm("kill-server")
            time.sleep(0.3)
            s = P.Session(label, wrapper(label, exe, args), 160, 50)
            time.sleep(12)
            # 시작 화면은 선택기 높이(원본 프리셋 보기가 더 길다)에 따라 환영 상자가 밀려 나가므로 대화 줄만 본다.
            start = ([], view(s.cap())[1])
            s.keys("Escape")
            time.sleep(1.5)
            s.keys("-l", "hi")
            time.sleep(1)
            s.keys("Enter")
            time.sleep(3)
            got[label] = (start, view(s.cap()))
            P.tm("kill-server")
        for i, tag in enumerate(("start", "hi")):
            total += 1
            ok = got["orig"][i] == got["rust"][i]
            same += ok
            print("같음" if ok else "다름", f"{name}/{tag}")
            if not ok:
                for label in ("orig", "rust"):
                    pills, chat = got[label][i]
                    print(f"   {label} {pills}", *chat, sep="\n      ")
    print(f"{same}/{total}")


if __name__ == "__main__":
    main()
