"""`/notify` TUI 화면 대조(원본 gjc 0.20.0 ↔ gjcn).
실행: `tmux-sandbox python3 -B parity/notify_probe.py`(gjcn-work.slice 안에서). 결과 `/tmp/notify-probe.json`.
시나리오:
  misc      미설정 환경 /notify, status, setup, bogus
  health    미설정 환경 health 변형(인자 오류 포함)
  test      미설정 환경 test 변형(인자 오류 포함)
  recovery  미설정 환경 recovery
  onoff     /notify on·/notify off(확장 없으면 프롬프트로 전송됨 — mock 응답 대기)
  seeded    가짜 텔레그램 토큰 설정 + 데몬 상태·엔드포인트 파일 시드 환경의 status·health·recovery·test
  seededprobe 가짜 토큰 환경 health --probe(실제 api.telegram.org로 getMe → 401 대조)
"""
import json, os, re, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as S

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"

# 가짜 봇 토큰(형식만 실물과 같고 실제 권한은 없다). api.telegram.org는 401을 돌려준다.
FAKE_TOKEN = "123456789:AAFakeTokenFakeTokenFakeTokenFakeT0ken"
FAKE_CHAT = "42424242"

CONFIG_WITH_TG = (
    "startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n"
    "notifications:\n  enabled: true\n"
    f"  telegram:\n    botToken: {FAKE_TOKEN}\n    chatId: \"{FAKE_CHAT}\"\n"
)

SCENARIOS = [
    ("misc", [
        "/notify", "K:ENTER", "W:2", "S:",
        "/notify status", "K:ENTER", "W:2", "S:",
        "/notify bogus", "K:ENTER", "W:2", "S:",
        "/notify setup", "K:ENTER", "W:2", "S:",
    ]),
    ("health", [
        "/notify health", "K:ENTER", "W:2", "S:",
        "/notify health --probe", "K:ENTER", "W:4", "S:",
        "/notify health telegram --probe", "K:ENTER", "W:4", "S:",
        "/notify health bogus", "K:ENTER", "W:2", "S:",
        "/notify health telegram extra", "K:ENTER", "W:2", "S:",
        "/notify health --bogus", "K:ENTER", "W:2", "S:",
    ]),
    ("test", [
        "/notify test", "K:ENTER", "W:2", "S:",
        "/notify test telegram", "K:ENTER", "W:2", "S:",
        "/notify test hello world", "K:ENTER", "W:2", "S:",
        "/notify test --probe x", "K:ENTER", "W:2", "S:",
        "/notify test --provider bogus", "K:ENTER", "W:2", "S:",
        "/notify test --provider telegram hi", "K:ENTER", "W:2", "S:",
    ]),
    ("recovery", ["/notify recovery", "K:ENTER", "W:2", "S:"]),
    ("onoff", [
        "/notify on", "K:ENTER", "W:6", "S:",
        "/notify off", "K:ENTER", "W:6", "S:",
    ]),
    ("seeded", [
        "/notify status", "K:ENTER", "W:2", "S:",
        "/notify health", "K:ENTER", "W:2", "S:",
        "/notify health telegram", "K:ENTER", "W:2", "S:",
        "/notify test", "K:ENTER", "W:3", "S:",
        "/notify test telegram hi there", "K:ENTER", "W:3", "S:",
        "/notify recovery", "K:ENTER", "W:3", "S:",
    ]),
    ("seededprobe", [
        "/notify health --probe", "K:ENTER", "W:8", "S:",
        "/notify health telegram --probe", "K:ENTER", "W:8", "S:",
    ]),
]


def seed_notifications(home, work):
    """가짜 텔레그램 설정 + 죽은 소유자 데몬 기록 + 엔드포인트 후보 파일을 둔다."""
    open(f"{home}/agent/config.yml", "w").write(CONFIG_WITH_TG)
    ddir = f"{home}/agent/notifications"
    os.makedirs(ddir, exist_ok=True)
    # 죽은 pid의 소유자 기록: health는 "not alive"를, recovery는 잠금 제거를 시도한다.
    open(f"{ddir}/telegram-daemon.state.json", "w").write(json.dumps({
        "pid": 1999999998, "incarnation": "linux:1", "ownerId": "dead-owner",
        "acquisitionId": "acq-dead", "tokenFingerprint": "f" * 12, "chatId": FAKE_CHAT,
        "startedAt": 1, "heartbeatAt": 1, "version": 1, "generation": 222,
    }))
    open(f"{ddir}/telegram-daemon.lock", "w").write(json.dumps({
        "pid": 1999999998, "incarnation": "linux:1", "ownerId": "dead-owner", "acquisitionId": "acq-dead",
    }))
    # 죽은 pid의 세션 엔드포인트와 pid 없는 엔드포인트를 둔다.
    edir = f"{work}/.gjc/state/sdk"
    os.makedirs(edir, exist_ok=True)
    open(f"{edir}/dead-ep.json", "w").write(json.dumps({
        "sessionId": "dead-ep", "pid": 1999999998, "url": "ws://x", "token": "t",
    }))
    open(f"{edir}/stale-ep.json", "w").write(json.dumps({
        "sessionId": "stale-ep", "stale": True, "url": "ws://x", "token": "t",
    }))
    open(f"{edir}/pidless-ep.json", "w").write(json.dumps({
        "sessionId": "pidless-ep", "url": "ws://x", "token": "t",
    }))
    open(f"{edir}/notjson.json", "w").write("{oops")


def tail(cap, n=40):
    lines = [re.sub(r"tui-probe-[a-z]+-(orig|rust)", "<base>", l.rstrip()) for l in P.ANSI.sub("", cap).split("\n")]
    while lines and not lines[-1].strip():
        lines.pop()
    return [l for l in lines if l.strip()][-n:]


def main():
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    report, total, ok = {}, 0, 0
    seeded_names = {"seeded", "seededprobe"}
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        P.SEED_HOOK = seed_notifications if name in seeded_names else None
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, _ = S.run(label, exe, steps)
            res[label] = [tail(c) for c in caps]
        P.SEED_HOOK = None
        same = sum(a == b for a, b in zip(res["orig"], res["rust"]))
        total += len(res["orig"])
        ok += same
        report[name] = res
        print(f"{name}: {same}/{len(res['orig'])}")
        for i, (a, b) in enumerate(zip(res["orig"], res["rust"])):
            if a != b:
                print(f"  [{i}] --- orig ---")
                print("   " + "\n   ".join(a[-18:]))
                print(f"  [{i}] --- rust ---")
                print("   " + "\n   ".join(b[-18:]))
    json.dump(report, open("/tmp/notify-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
