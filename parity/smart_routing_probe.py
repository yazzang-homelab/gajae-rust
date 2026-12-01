"""`/routing` 스마트 라우팅 패널 TUI 대조(원본 gjc 0.20.0 `showModelSelector({smartRoutingOnly:true})` ↔ gjcn
`SmartRoutingPanelComponent` + `routing_settings.rs`). 실행: `tmux-sandbox python3 -B parity/smart_routing_probe.py`
(gjcn-work.slice 안에서). 결과 `/tmp/smart-routing-probe.json`.

대상: 패널 열림 화면(공급자 목록·미리보기·풋터), `a` 적용(setup·tiers·provenance 배치 쓰기), `t` 토글(enabled +
무효 경고), `c` 지우기 확인, 허용목록 편집(`m`), 공급자 재정렬(↓), 손편집 층 확인 흐름(`a` → 확인 → Enter), 기록
setup의 `r` 새로 고침, `--models` 범위 세션의 읽기 전용.
"""
import hashlib, json, os, re, stat, subprocess, sys, time

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as S

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"

BASE = "startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n"
FP_A = "a" * 64
FP_B = "b" * 64
FP_C = "c" * 64


def tiers_fp(canonical):
    return hashlib.sha256(canonical.encode()).hexdigest()


TIERS_YML = "    tiers:\n      fast:\n        - mock/m\n      balanced:\n        - mock/m\n"
TIERS_CANONICAL = '{"balanced":["mock/m"],"fast":["mock/m"]}'

# 기록 층 지문이 틀린(손편집) 생성 상태: `a`가 확인을 요구한다.
CONFIG_HAND = (
    BASE + "task:\n  autorouting:\n    enabled: true\n" + TIERS_YML + "    provenance:\n      schema: 1\n      source:\n"
    "        catalogFingerprint: " + FP_A + "\n        mapFingerprint: " + FP_B + "\n        generatorVersion: 1\n"
    "      declarationFingerprint: " + FP_C + "\n      tiersFingerprint: " + "d" * 64 + "\n"
)

# 유효한 기록 setup이 있는 생성 상태(`r`가 새로 고침할 수 있다).
CONFIG_SETUP = (
    BASE + "task:\n  autorouting:\n    enabled: true\n    setup:\n      schema: 1\n      providers:\n        - mock\n"
    + TIERS_YML + "    provenance:\n      schema: 1\n      source:\n"
    "        catalogFingerprint: " + FP_A + "\n        mapFingerprint: " + FP_B + "\n        generatorVersion: 1\n"
    "      declarationFingerprint: " + FP_C + "\n      tiersFingerprint: " + tiers_fp(TIERS_CANONICAL) + "\n"
)

# (이름, 시드 config.yml, 단계). 부명령이 없으니 `/routing`은 ENTER 한 번이면 패널이 열린다.
SCENARIOS = [
    ("open", BASE, ["T:/routing", "K:ENTER", "S:", "K:ESC", "S:"]),
    ("apply", BASE, ["T:/routing", "K:ENTER", "T:a", "W:1", "S:"]),
    ("toggle", BASE, ["T:/routing", "K:ENTER", "T:t", "W:1", "S:"]),
    ("clear", BASE, ["T:/routing", "K:ENTER", "T:c", "S:", "K:ENTER", "S:"]),
    ("reorder", BASE, ["T:/routing", "K:ENTER", "K:DOWN", "S:"]),
    ("allowlist", BASE, ["T:/routing", "K:ENTER", "T:m", "T:mock/m", "K:ENTER", "S:"]),
    ("hand-edit", CONFIG_HAND, ["T:/routing", "K:ENTER", "T:a", "S:", "K:ENTER", "S:"]),
    ("refresh", CONFIG_SETUP, ["T:/routing", "K:ENTER", "T:r", "W:1", "S:"]),
]

WRAP = "/tmp/smart-routing-scoped-wrap.sh"


def tail(cap, n=40):
    lines = [re.sub(r"tui-probe-[a-z0-9]+-(orig|rust)", "<base>", l.rstrip()) for l in P.ANSI.sub("", cap).split("\n")]
    lines = [l for l in lines if "unreported crash signature" not in l and not l.strip().startswith("confirmation.")]
    while lines and not lines[-1].strip():
        lines.pop()
    return [l for l in lines if l.strip()][-n:]


def run_scoped(label, exe, steps):
    """`--models mock/*`로 범위 세션을 띄운다."""
    open(WRAP, "w").write(f'#!/bin/sh\nexec {exe} --models "mock/*" "$@"\n')
    os.chmod(WRAP, os.stat(WRAP).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return S.run(label, WRAP, steps)


def main():
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    report, total, ok = {}, 0, 0
    for name, config, steps in SCENARIOS:
        if only and name not in only:
            continue
        P.SEED_CONFIG = config
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, eff = S.run(label, exe, steps)
            res[label] = {"caps": [tail(c) for c in caps], "config": eff["config"]}
        caps_same = sum(a == b for a, b in zip(res["orig"]["caps"], res["rust"]["caps"]))
        cfg_same = res["orig"]["config"] == res["rust"]["config"]
        n = len(res["orig"]["caps"]) + 1
        total += n
        ok += caps_same + int(cfg_same)
        report[name] = {**res, "caps_same": caps_same, "config_same": cfg_same}
        print(f"{name}: 화면 {caps_same}/{len(res['orig']['caps'])} 설정 {'일치' if cfg_same else '불일치'}")
        if not cfg_same:
            import difflib
            for l in list(difflib.unified_diff(res["orig"]["config"], res["rust"]["config"], lineterm=""))[:40]:
                print("   ", l)
        for i, (a, b) in enumerate(zip(res["orig"]["caps"], res["rust"]["caps"])):
            if a != b:
                import difflib
                d = [l for l in difflib.unified_diff(a, b, lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                print(f"    [화면 {i}]")
                for l in d[:16]:
                    print("   ", repr(l[:150]))
    if not only or "scoped" in only:
        P.SEED_CONFIG = BASE
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, eff = run_scoped(label, exe, ["T:/routing", "K:ENTER", "S:", "T:a", "S:", "K:ESC"])
            res[label] = {"caps": [tail(c) for c in caps], "config": eff["config"]}
        caps_same = sum(a == b for a, b in zip(res["orig"]["caps"], res["rust"]["caps"]))
        cfg_same = res["orig"]["config"] == res["rust"]["config"]
        n = len(res["orig"]["caps"]) + 1
        total += n
        ok += caps_same + int(cfg_same)
        report["scoped"] = {**res, "caps_same": caps_same, "config_same": cfg_same}
        print(f"scoped: 화면 {caps_same}/{len(res['orig']['caps'])} 설정 {'일치' if cfg_same else '불일치'}")
        for i, (a, b) in enumerate(zip(res["orig"]["caps"], res["rust"]["caps"])):
            if a != b:
                import difflib
                d = [l for l in difflib.unified_diff(a, b, lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                print(f"    [화면 {i}]")
                for l in d[:16]:
                    print("   ", repr(l[:150]))
    json.dump(report, open("/tmp/smart-routing-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
