"""`/provider` TUI 화면 대조(원본 gjc 0.20.0 ↔ gjcn).
실행: `tmux-sandbox python3 -B parity/provider_tui_probe.py`(gjcn-work.slice 안에서). 결과 `/tmp/provider-tui-probe.json`.
"""
import json, os, re, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as S

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"

SCENARIOS = [
    ("help", ["/provider help", "S:", "/provider login", "S:", "/provider login anthropic", "S:", "/provider bogus", "S:"]),
    ("status", ["/provider status", "S:"]),
    ("add", ["/provider add", "S:", "/provider add --api-key sk-x", "S:", "/provider add --preset bogus", "S:", "/provider add --preset minimax", "S:", "/provider add --preset minimax", "S:"]),
    ("selector", ["/provider", "W:1", "S:", "K:DOWN", "S:", "K:ESC", "S:"]),
]


def tail(cap, n=40):
    lines = [re.sub(r"tui-probe-[a-z]+-(orig|rust)", "<base>", l.rstrip()) for l in P.ANSI.sub("", cap).split("\n")]
    while lines and not lines[-1].strip():
        lines.pop()
    return [l for l in lines if l.strip()][-n:]


def main():
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    report, total, ok = {}, 0, 0
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, _ = S.run(label, exe, steps)
            res[label] = [tail(c) for c in caps]
        same = sum(a == b for a, b in zip(res["orig"], res["rust"]))
        total += len(res["orig"])
        ok += same
        report[name] = res
        print(f"{name}: {same}/{len(res['orig'])}")
    json.dump(report, open("/tmp/provider-tui-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
