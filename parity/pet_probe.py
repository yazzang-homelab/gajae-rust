#!/usr/bin/env python3
"""`/pet` 대조 탐침: 원본(gjc)과 재구현(gjcn)에 같은 키를 보내 화면·config.yml의 pet.mode를 견준다.

결과는 `/tmp/pet-probe.json`에 낸다.

정규화(환경·시간 차이만 지운다): `tui_slash_probe.norm`의 기본 규칙에 더해, 펫 문자 그림이
애니메이션 프레임마다 다른 색·픽셀을 그리므로 펫 셀(▀·▄)은 "채워진 셀이 있는가"의 자리만
남긴다(P로 치환하고 그 줄의 SGR은 뺀다). 그림이 없으면 같은 자리에 공백이 남아 그대로 견준다.

쓰임: python3 -B parity/pet_probe.py [--only 이름,이름]
실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/pet_probe.py
"""
import json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = S.KEYS
ANSI = re.compile(r"\x1b\[[0-9;]*m")

# 단계 표기는 `tui_slash_probe`와 같다(`T:`는 입력만, `K:`는 키, `S:`는 화면 잡기, `W:`는 기다림).
SCENARIOS = [
    ("pet-set-red", ["T:/pet red", "K:ENTER,ENTER", "W:1.5", "S:"]),
    ("pet-set-blue", ["T:/pet blue", "K:ENTER,ENTER", "W:1.5", "S:"]),
    ("pet-set-ouroboros", ["T:/pet ouroboros", "K:ENTER,ENTER", "W:1.5", "S:"]),
    ("pet-on-alias", ["T:/pet on", "K:ENTER,ENTER", "W:1.5", "S:"]),
    ("pet-bogus", ["T:/pet bogus", "K:ENTER,ENTER", "W:1", "S:"]),
    ("pet-off-after-red", ["T:/pet red", "K:ENTER,ENTER", "W:1.5", "T:/pet off", "K:ENTER,ENTER", "W:1.5", "S:"]),
    ("pet-selector", ["T:/pet", "K:ENTER", "W:0.6", "S:", "K:DOWN", "W:0.5", "S:", "K:ENTER", "W:1.5", "S:"]),
    ("pet-selector-cancel", ["T:/pet", "K:ENTER", "W:0.6", "K:DOWN", "W:0.5", "S:", "K:ESCAPE", "W:1.5", "S:"]),
    ("pet-selector-ouroboros", ["T:/pet", "K:ENTER", "W:0.6", "K:DOWN,DOWN,DOWN", "K:ENTER", "W:1.5", "S:"]),
]

PET_CELL = re.compile(r"[▀▄]")


def pet_norm(cap):
    """`S.norm`에 펫 셀 치환을 얹는다: ▀·▄가 있는 줄은 SGR을 버리고 셀만 'P'로 둔다."""
    out = []
    for line in S.norm(cap):
        if PET_CELL.search(ANSI.sub("", line)):
            line = PET_CELL.sub("P", ANSI.sub("", line))
        out.append(line)
    return out


def pet_config(home):
    """config.yml의 `pet:` 블록만 돌려준다(다른 키는 이 탐침이 건드리지 않는다)."""
    cfg = os.path.join(home, "agent", "config.yml")
    if not os.path.exists(cfg):
        return []
    lines = open(cfg).read().split("\n")
    out, i = [], 0
    while i < len(lines):
        if lines[i].startswith("pet:"):
            out.append(lines[i])
            i += 1
            while i < len(lines) and lines[i].startswith(" "):
                out.append(lines[i])
                i += 1
            continue
        i += 1
    return out


def main():
    orig = os.environ.get("ORIG", os.path.join(ROOT, ".orig/gjc-0.20.0"))
    gjcn = os.environ.get("GJCN", os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    only = set(filter(None, os.environ.get("ONLY", "").split(",")))
    report = {"total": 0, "ok": 0, "scenarios": {}}
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        oc, _ = S.run("orig", orig, steps)
        rc, _ = S.run("rust", gjcn, steps)
        screens = [pet_norm(x) == pet_norm(y) for x, y in zip(oc, rc)]
        home_o = f"/tmp/tui-probe-{P.SOCK}-orig"
        home_r = f"/tmp/tui-probe-{P.SOCK}-rust"
        cfg_o, cfg_r = pet_config(home_o + "/home"), pet_config(home_r + "/home")
        cfg_ok = cfg_o == cfg_r
        report["total"] += len(screens) + 1
        report["ok"] += sum(screens) + int(cfg_ok)
        detail = {"screens": sum(screens), "of": len(screens), "config_ok": cfg_ok, "config": {"orig": cfg_o, "rust": cfg_r}}
        if not all(screens):
            import difflib
            diffs = []
            for i, ok in enumerate(screens):
                if not ok:
                    d = [l for l in difflib.unified_diff(pet_norm(oc[i]), pet_norm(rc[i]), lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                    diffs.append({"screen": i, "diff": d[:16]})
            detail["diffs"] = diffs
        report["scenarios"][name] = detail
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} pet.config {'일치' if cfg_ok else '다름'}")
        for d in detail.get("diffs", []):
            print("   [화면", d["screen"], "]")
            for l in d["diff"]:
                print("   ", repr(l[:150]))
        if not cfg_ok:
            print("    orig:", cfg_o, "rust:", cfg_r)
    print(f"합계 일치 {report['ok']}/{report['total']}")
    json.dump(report, open("/tmp/pet-probe.json", "w"), ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()
