"""`/transcript` 대화 기록 살펴보기 오버레이 대조(원본 gjc 0.20.0 ↔ gjcn).

장면마다 같은 키를 보내고 화면을 견준다(`tui_slash_probe.run`·`norm`).
실행: `tmux-sandbox python3 -B parity/transcript_probe.py [--only a,b]`(gjcn-work.slice 안에서).
"""
import json, os, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as T

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
LOG = "/tmp/transcript-probe-mock.jsonl"
OPEN = ["T:/transcript", "K:ENTER", "W:1"]
# `app.transcript.browse`는 기본 키가 없다. 모든 장면에 alt+y를 묶어 단축키 경로도 본다(`key` 장면).
P.SEED_KEYBINDINGS = '{"app.transcript.browse": "alt+y"}\n'


SCENARIOS = [
    ("empty", OPEN + ["S:", "K:j", "S:", "K:Space", "S:", "K:ENTER", "S:", "K:ESC", "S:", "K:ESC", "S:"]),
    ("basic", ["hello", "W:3", "도구: read", "W:4"] + OPEN + ["S:", "K:DOWN", "S:", "K:Space", "S:", "K:DOWN,DOWN", "S:", "K:Space", "S:", "K:ENTER", "S:", "K:ESC", "S:", "K:r", "S:", "K:g", "S:", "K:G", "S:", "K:k", "S:", "K:ESC", "S:"]),
    ("thinking", ["생각해 봐", "W:4"] + OPEN + ["S:", "K:DOWN", "S:", "K:Space", "S:", "K:ENTER", "S:", "K:ESC,ESC", "S:"]),
    ("long", ["긴글 80", "W:10", "S:"] + OPEN + ["S:", "K:DOWN", "S:", "K:ENTER", "S:", "K:j", "S:", "K:PageDown", "S:", "K:k", "S:", "K:ESC", "S:", "K:r", "S:", "K:PageDown", "S:", "K:PageUp", "S:", "K:ESC", "S:"]),
    ("code", ["긴코드 30", "W:5"] + OPEN + ["S:", "K:DOWN", "S:", "K:Space", "S:", "K:G", "S:", "K:ESC", "S:"]),
    # 모의 서버는 도구 호출 id를 늘 `call_1`로 낸다. 두 번 부르면 원본은 열지 못하고 오류를 낸다(`dup-tool`).
    ("dup-tool", ["도구: read", "W:4", "도구: read", "W:4"] + OPEN + ["S:"]),
    ("many", ["hello", "W:3", "도구: read", "W:4", "긴글 12", "W:4", "생각해 봐", "W:4", "hello", "W:3", "긴코드 8", "W:4", "hello", "W:3"] + OPEN + ["S:", "K:G", "S:", "K:PageUp", "S:", "K:k,k", "S:", "K:PageDown", "S:", "K:j", "S:", "K:g", "S:", "K:PageDown,PageDown", "S:"]),
    # 도는 중에 연다: 끝난 메시지가 열린 창에 들어오는지(원본은 이벤트마다 다시 짓는다).
    ("live", ["hello", "W:3", "느린 답", "W:1"] + OPEN + ["S:", "W:4", "S:", "W:14", "S:", "K:G", "S:"]),
    ("key", ["hello", "W:3", "K:M-y", "W:1", "S:", "K:ESC", "S:"]),
    ("narrow", ["hello", "W:3", "도구: read", "W:4"] + OPEN + ["S:", "K:G", "K:Space", "S:", "K:ENTER", "S:"]),
]


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, _ = T.run(label, exe, steps, LOG)
            res[label] = [T.norm(c) for c in caps]
        report[name] = res
        same = 0
        for a, b in zip(res["orig"], res["rust"]):
            total += 1
            ok += a == b
            same += a == b
        print(f"{name}: 화면 {same}/{len(res['orig'])}")
    json.dump(report, open("/tmp/transcript-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
