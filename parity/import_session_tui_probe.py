"""`/import-session` TUI 화면 대조(원본 gjc 0.20.0 ↔ gjcn). 픽스처는 `import_session_probe.FIXTURES`를 쓴다.
실행: `tmux-sandbox python3 -B parity/import_session_tui_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, re, sys

sys.path.insert(0, os.path.dirname(__file__))
import import_session_probe as I
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = "/root/tmp/gjc-native"
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def hook(_home, work):
    for key, name in I.FIXTURE_NAMES.items():
        open(os.path.join(work, name), "w").write(I.FIXTURES[key])


STEPS = ["/import-session", "S:", "/import-session codex.jsonl", "S:", "/import-session claude.jsonl --provider codex", "S:", "/import-session claude-export.json", "S:", "/import-session nope.jsonl", "S:"]


def tail(cap, n=10):
    lines = [UUID.sub("<uuid>", re.sub(r"tui-probe-[a-z]+-(orig|rust)", "<base>", l.rstrip())) for l in P.ANSI.sub("", cap).split("\n")]
    while lines and not lines[-1].strip():
        lines.pop()
    body = [l for l in (lines[:-4] if len(lines) > 4 else lines) if l.strip()]
    return body[-n:]


def main():
    P.SEED_HOOK = hook
    res = {}
    for label, exe in (("orig", I.ORIG), ("rust", I.RUST)):
        caps, _ = S.run(label, exe, STEPS)
        res[label] = [tail(c) for c in caps]
    same = sum(a == b for a, b in zip(res["orig"], res["rust"]))
    json.dump(res, open("/tmp/import-session-tui-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"일치 {same}/{len(res['orig'])}")


if __name__ == "__main__":
    main()
