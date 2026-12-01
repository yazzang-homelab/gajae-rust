"""`/routing [on|off|status]` TUI·print 대조(원본 gjc 0.20.0 ↔ gjcn).
실행: `tmux-sandbox python3 -B parity/routing_probe.py`(gjcn-work.slice 안에서). 결과 `/tmp/routing-probe.json`.

알려진 차이(보고서에만 적는다): print 모드는 원본이 `/routing`을 headless로 처리하지 않아(localHeadless 미지정)
둘 다 모델 프롬프트로 보낸다. 패널 장면은 `smart_routing_probe.py`가 견준다.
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

# 원본 `canonicalAutoroutingJson`(키 정렬·배열 순서 유지)의 SHA-256 — `matchesRecordedTiersFingerprint`가 비교하는 값.
def tiers_fp(tiers_canonical_json):
    return hashlib.sha256(tiers_canonical_json.encode()).hexdigest()

# 원본이 시작 때 config.yml을 다시 쓰는 모양(블록 배열)으로 시드를 둬 쓰지 않는 시나리오의 파일도 같게 한다.
TIERS_YML = "    tiers:\n      fast:\n        - mock/m\n      balanced:\n        - mock/m\n"
TIERS_CANONICAL = '{"balanced":["mock/m"],"fast":["mock/m"]}'

CONFIG_TIERS = BASE + "task:\n  autorouting:\n    enabled: true\n" + TIERS_YML
CONFIG_GENERATED = (
    CONFIG_TIERS + "    provenance:\n      schema: 1\n      source:\n        catalogFingerprint: " + FP_A + "\n"
    "        mapFingerprint: " + FP_B + "\n        generatorVersion: 1\n      declarationFingerprint: " + FP_C + "\n"
    "      tiersFingerprint: " + tiers_fp(TIERS_CANONICAL) + "\n"
)
CONFIG_HAND_EDITED = CONFIG_GENERATED.replace(tiers_fp(TIERS_CANONICAL), "d" * 64)
CONFIG_MALFORMED = CONFIG_GENERATED.replace("schema: 1", "schema: 2")

# (이름, 시드 config.yml, 단계). `no-arg`는 스마트 라우팅 패널이 열리는 것만 본다(패널 내부는 smart_routing_probe.py).
# 인자 있는 명령은 `/routing`의 부명령 자동완성이 Enter를 계속 먹어, ESC로 목록을 닫은 뒤 Enter로 제출한다.
SCENARIOS = [
    ("off", BASE, ["T:/routing status", "K:ESC", "K:ENTER", "S:"]),
    ("bad-arg", BASE, ["T:/routing bogus", "K:ESC", "K:ENTER", "S:"]),
    ("toggle", BASE, ["T:/routing on", "K:ESC", "K:ENTER", "S:", "T:/routing status", "K:ESC", "K:ENTER", "S:", "T:/routing off", "K:ESC", "K:ENTER", "S:"]),
    ("no-arg", BASE, ["T:/routing", "K:ENTER", "W:1", "S:"]),
    ("tiers", CONFIG_TIERS, ["T:/routing status", "K:ESC", "K:ENTER", "S:", "T:/routing off", "K:ESC", "K:ENTER", "S:"]),
    ("generated", CONFIG_GENERATED, ["T:/routing status", "K:ESC", "K:ENTER", "S:"]),
    ("hand-edited", CONFIG_HAND_EDITED, ["T:/routing status", "K:ESC", "K:ENTER", "S:"]),
    ("malformed", CONFIG_MALFORMED, ["T:/routing status", "K:ESC", "K:ENTER", "S:"]),
]

WRAP = "/tmp/routing-scoped-wrap.sh"


def tail(cap, n=40):
    lines = [re.sub(r"tui-probe-[a-z0-9]+-(orig|rust)", "<base>", l.rstrip()) for l in P.ANSI.sub("", cap).split("\n")]
    # 환경 잡음(이전 실행의 crash report 알림)은 지운다.
    lines = [l for l in lines if "unreported crash signature" not in l and not l.strip().startswith("confirmation.")]
    while lines and not lines[-1].strip():
        lines.pop()
    return [l for l in lines if l.strip()][-n:]


def run_scoped(label, exe, steps):
    """`--models mock/*`로 범위 세션을 띄운다(래퍼가 뒤에 붙는 `--model mock/m` 앞에 넣는다)."""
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
    # 범위 세션(`--models`): `/routing on`은 거절, `/routing status`는 보고를 낸다. config.yml은 안 바뀐다.
    if not only or "scoped" in only:
        P.SEED_CONFIG = BASE
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, eff = run_scoped(label, exe, ["T:/routing on", "K:ESC", "K:ENTER", "S:", "T:/routing status", "K:ESC", "K:ENTER", "S:"])
            res[label] = {"caps": [tail(c) for c in caps], "config": eff["config"]}
        caps_same = sum(a == b for a, b in zip(res["orig"]["caps"], res["rust"]["caps"]))
        cfg_same = res["orig"]["config"] == res["rust"]["config"]
        n = len(res["orig"]["caps"]) + 1
        total += n
        ok += caps_same + int(cfg_same)
        report["scoped"] = {**res, "caps_same": caps_same, "config_same": cfg_same}
        print(f"scoped: 화면 {caps_same}/{len(res['orig']['caps'])} 설정 {'일치' if cfg_same else '불일치'}")
    json.dump(report, open("/tmp/routing-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
