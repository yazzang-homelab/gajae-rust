#!/usr/bin/env python3
"""수동 뷰포트(앱 안 스크롤) 대조 탐침: PageUp/PageDown·수동 중 새 출력·라이브 복귀를 원본과 견준다.

장면:
  pages   — 긴 답 두 개 뒤 PPage×2 → NPage → End(임의 키 라이브 복귀).
  notice  — 도구 실행 중 PPage → 도구가 끝날 때 수동 화면 위에 "New output — type to follow"가 뜨는가.
  top_end — 맨 위까지 연속 PPage(소유 상한) → 임의 키로 라이브 복귀.

비교는 화면 전체에서 상태줄 한 줄(실행 이름·토큰율 등 기존 차이)만 지우고 견준다.
"""
import json, os, re, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

SCENARIOS = [
    ("pages", ["첫질문 긴글 60", "W:6", "둘째질문 긴글 60", "W:6", "S:", "K:PPage", "S:", "K:PPage", "S:", "K:NPage", "S:", "K:End", "S:"]),
    ("notice", ["긴글 70", "W:8", "도구: sleep 4 && echo hi", "W:1", "K:PPage", "S:", "W:3", "S:", "W:5", "S:", "K:End", "S:"]),
    ("stream", ["긴글 70", "W:8", "느린 응답", "W:1", "K:PPage", "S:", "W:3", "S:", "W:8", "S:"]),
    ("type_back", ["긴글 70", "W:8", "K:PPage", "S:", "T:한글자", "S:"]),
    ("top_end", ["긴글 40", "W:8", "K:PPage", "K:PPage", "K:PPage", "K:PPage", "S:", "K:End", "S:"]),
]

STATUS = re.compile(r"^ ⬢ ")
# 원본이 설정 핫리로드 때 대화에 넣는 비동기 상태 메시지(실행기마다 뜨는 때·EACCES 여부가 달라 잡음이다).
CONFIG_NOISE = re.compile(r"Configuration (hot reload validate failed|reloaded\.)")


def norm(lines, work):
    out = []
    for l in lines:
        l = l.replace(work, "<work>")
        l = re.sub(r"\bv\d+\.\d+\.\d+\b", "vX", l)
        l = P.SPIN.sub("⠋", l)
        l = re.sub(r"⤴ [\d.]+/s\b", "⤴ R/s", l)
        if CONFIG_NOISE.search(l):
            continue
        out.append(l.rstrip())
    while out and not out[-1]:
        out.pop()
    # 상태줄은 기존 차이가 있다(실행 이름·토큰율): 한 줄째만 지운다.
    return "\n".join(l for l in out if not STATUS.match(l))


def main():
    orig = os.path.join(ROOT, ".orig/gjc-0.20.0")
    gjcn = os.path.join(ROOT, "gjcn/target/debug/gjcn")
    res = {"orig": {}, "rust": {}}
    for name, steps in SCENARIOS:
        for label, exe in (("orig", orig), ("rust", gjcn)):
            caps, _ = S.run(label, exe, steps)
            res[label][name] = [P.ANSI.sub("", c).split("\n") for c in caps]
    json.dump(res, open("/tmp/manual-viewport-probe.json", "w"), ensure_ascii=False, indent=1)
    total = good = 0
    for name, _ in SCENARIOS:
        o, r = res["orig"][name], res["rust"][name]
        for i in range(max(len(o), len(r))):
            total += 1
            oc = norm(o[i], "tui-probe-tuiprobe-orig") if i < len(o) else None
            rc = norm(r[i], "tui-probe-tuiprobe-rust") if i < len(r) else None
            ok = oc == rc
            good += ok
            mark = "일치" if ok else "다름"
            print(f"{name} 화면{i}: {mark}")
            if not ok:
                import difflib
                for l in list(difflib.unified_diff((oc or "").split("\n"), (rc or "").split("\n"), lineterm="", n=1))[:14]:
                    print("   ", l[:140])
    print(f"합계 일치 {good}/{total}")


if __name__ == "__main__":
    main()
