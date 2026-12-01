#!/usr/bin/env python3
"""`/agents` 대조 탐침: 원본 0.20.0은 `agents`를 `QUARANTINED_UTILITY_SLASH_COMMANDS`로 격리해 활성 명령이 아니다
(`Agent Control Center` 대시보드로 가는 길이 없다). 그래서 "명령이 없다"는 동작만 견준다 — 자동완성에 `/agents`
항목이 안 뜨고, Enter는 다른 첫 자동완성 항목을 고르거나 프롬프트로 넘긴다.

결과는 `/tmp/agents-probe.json`에 낸다(시나리오·정규화는 monitors_probe.py와 공유).

쓰임: python3 -B parity/agents_probe.py
실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/agents_probe.py
"""
import json, os, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import monitors_probe as M

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = "/tmp/agents-probe.json"


def main():
    orig = f"{ROOT}/.orig/gjc-0.20.0"
    gjcn = f"{ROOT}/gjcn/target/debug/gjcn"
    report = {"note": "원본은 agents를 격리해 명령이 없다 — 없음 동작만 견준다."}
    total = good = 0
    for name, steps in M.SCENARIOS:
        if not name.startswith("agents-"):
            continue
        oc, oe, ow, oh = M.run(f"agorig-{name}", orig, steps)
        rc, re_, rw, rh = M.run(f"agrust-{name}", gjcn, steps)
        on = [M.normalize(c, ow, oh) for c in oc]
        rn = [M.normalize(c, rw, rh) for c in rc]
        shots = [{"shot": i, "match": o == r, "orig": None if o == r else o, "gjcn": None if o == r else r} for i, (o, r) in enumerate(zip(on, rn))]
        effects_equal = oe == re_
        n = sum(1 for s in shots if s["match"]) + int(effects_equal)
        total += len(shots) + 1
        good += n
        report[name] = {"match": all(s["match"] for s in shots) and effects_equal, "shots": shots, "side_effects": {"orig": oe, "gjcn": re_, "equal": effects_equal}}
        print(f"{name}: {'MATCH' if report[name]['match'] else 'DIFF'} ({n}/{len(shots) + 1})")
    print(f"합계 일치 {good}/{total}")
    json.dump(report, open(OUT, "w"), ensure_ascii=False, indent=1)
    print(f"-> {OUT}")


if __name__ == "__main__":
    main()
