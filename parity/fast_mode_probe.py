"""`/fast [on|off|status]`·서비스 등급(serviceTier) 대조(원본 gjc 0.20.0 ↔ gjcn).

모의 모델에 `compat.supportsServiceTier: true`를 주어 OpenAI 호환 요청에 `service_tier`가 실리는지 본다.
장면마다 화면·모의 서버가 받은 `service_tier`·세션의 `service_tier_change` 엔트리를 견준다.
실행: `tmux-sandbox python3 -B parity/fast_mode_probe.py [--only a,b]`(gjcn-work.slice 안에서).
"""
import json, os, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as T

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
LOG = "/tmp/fast-mode-probe-mock.jsonl"

P.SEED_MODELS = P.SEED_MODELS.replace("      maxTokens: 8000\n", "      maxTokens: 8000\n      compat: {supportsServiceTier: true}\n")
BASE_CONFIG = P.SEED_CONFIG

# (이름, 설정 덧붙임, 단계)
SCENARIOS = [
    ("status0", "", ["T:/fast status", "K:ENTER,ENTER", "W:1", "S:"]),
    ("toggle", "", ["T:/fast", "K:ENTER,ENTER", "W:1", "S:", "질문 하나", "W:3", "S:", "T:/fast status", "K:ENTER,ENTER", "W:1", "S:"]),
    ("on-off", "", ["T:/fast on", "K:ENTER,ENTER", "W:1", "S:", "T:/fast off", "K:ENTER,ENTER", "W:1", "S:", "질문 둘", "W:3", "S:"]),
    ("toggle-twice", "", ["T:/fast", "K:ENTER,ENTER", "W:1", "T:/fast", "K:ENTER,ENTER", "W:1", "S:"]),
    ("on-twice", "", ["T:/fast on", "K:ENTER,ENTER", "W:1", "T:/fast on", "K:ENTER,ENTER", "W:1", "S:"]),
    ("usage", "", ["T:/fast nope", "K:ENTER,ENTER", "W:1", "S:"]),
    ("upper", "", ["T:/fast ON", "K:ENTER,ENTER", "W:1", "S:"]),
    ("set-priority", "serviceTier: priority\n", ["T:/fast status", "K:ENTER,ENTER", "W:1", "S:", "질문 셋", "W:3", "S:"]),
    ("set-openai-only", "serviceTier: openai-only\n", ["T:/fast status", "K:ENTER,ENTER", "W:1", "S:", "T:/fast", "K:ENTER,ENTER", "W:1", "S:", "질문 넷", "W:3", "S:"]),
    ("set-claude-only", "serviceTier: claude-only\n", ["T:/fast status", "K:ENTER,ENTER", "W:1", "S:", "T:/fast off", "K:ENTER,ENTER", "W:1", "질문 다섯", "W:3", "S:"]),
    ("set-flex", "serviceTier: flex\n", ["질문 여섯", "W:3", "T:/fast status", "K:ENTER,ENTER", "W:1", "S:", "T:/fast", "K:ENTER,ENTER", "W:1", "S:"]),
    ("roles", "modelRoles:\n  default: mock/m\ntask:\n  serviceTier: none\n  agentModelOverrides:\n    executor: mock/m\n", ["T:/fast on", "K:ENTER,ENTER", "W:1", "T:/fast status", "K:ENTER,ENTER", "W:1", "S:"]),
    ("new", "", ["T:/fast on", "K:ENTER,ENTER", "W:1", "T:/new", "K:ENTER,ENTER", "W:2", "질문 일곱", "W:3", "S:"]),
]


def mock_tiers(log):
    out = []
    for line in open(log) if os.path.exists(log) else []:
        r = json.loads(line)
        if r.get("kind") != "title":
            out.append((r.get("said", "")[-12:], r.get("service_tier")))
    return out


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, extra, steps in SCENARIOS:
        if only and name not in only:
            continue
        P.SEED_CONFIG = BASE_CONFIG + extra
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, eff = T.run(label, exe, steps, LOG)
            tiers = [e for e in eff.get("entries", []) if e and e[0] in ("service_tier_change", "session", "context_clear")]
            res[label] = ([T.norm(c) for c in caps], [mock_tiers(LOG), tiers])
        report[name] = res
        for a, b in zip(res["orig"][0], res["rust"][0]):
            total += 1
            ok += a == b
        total += 1
        ok += res["orig"][1] == res["rust"][1]
        print(f"{name}: 화면 {'같음' if res['orig'][0] == res['rust'][0] else '다름'} 부작용 {'같음' if res['orig'][1] == res['rust'][1] else '다름'}")
    json.dump(report, open("/tmp/fast-mode-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
