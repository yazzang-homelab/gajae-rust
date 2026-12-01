#!/usr/bin/env python3
"""입력창 앱 동작 키 대조 탐침: 원본(gjc)과 재구현(gjcn)에 같은 키를 보내 화면·세션 항목·config.yml을 견준다.

대상(원본 `input-controller.ts`의 `actionRegistry`): Shift+Tab 사고 단계 순환(`app.thinking.cycle`),
Alt+N·Alt+Shift+N 역할 모델 순환(`app.model.cycleForward/Backward`), Ctrl+T 사고 블록 숨김(`app.thinking.toggle`),
Ctrl+R 입력 기록 검색(`app.history.search`), Ctrl+P 명령 팔레트(`app.commandPalette.open`), Ctrl+G 외부 편집기(`app.editor.external`).

결과는 `/tmp/key-actions-probe.json`에 낸다. 정규화는 `tui_slash_probe.norm`을 그대로 쓴다.

실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/key_actions_probe.py [--only 이름,이름]
"""
import argparse, difflib, glob, json, os, stat, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

BASE_MODELS = P.SEED_MODELS
BASE_CONFIG = P.SEED_CONFIG
# 사고를 하는 모의 모델(m)과 역할 순환용 두 번째 모델(m2).
REASON_MODELS = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:%d/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
    "    models:\n    - id: m\n      name: mock\n      reasoning: true\n      input: [text]\n"
    "      thinking: {mode: effort, minLevel: low, maxLevel: high}\n"
    "      compat: {supportsReasoningEffort: true}\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
    "    - id: m2\n      name: mock two\n      reasoning: false\n      input: [text]\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)
CYCLE_CONFIG = BASE_CONFIG + "cycleOrder:\n  - default\n  - smol\n  - slow\nmodelRoles:\n  smol: mock/m2\n  slow: mock/nope\n"
# 외부 편집기: 받은 파일 앞에 줄을 붙인다(편집기 명령은 `$VISUAL`→`$EDITOR`).
EDITOR_SCRIPT = "#!/bin/sh\nf=\"$1\"\nprintf 'edited: ' > \"$f.new\"\ncat \"$f\" >> \"$f.new\"\nmv \"$f.new\" \"$f\"\n"

SCENARIOS = [
    # (이름, 모델 씨앗, 설정 씨앗, 단계)
    ("think-cycle-noreason", BASE_MODELS, BASE_CONFIG, ["K:BTab", "S:"]),
    ("think-cycle", REASON_MODELS, BASE_CONFIG, ["K:BTab", "S:", "K:BTab", "S:", "K:BTab,BTab,BTab,BTab", "S:", "K:BTab", "S:"]),
    ("think-cycle-session", REASON_MODELS, BASE_CONFIG, ["hello", "W:2", "K:BTab", "S:", "K:BTab", "S:"]),
    ("model-cycle-one", REASON_MODELS, BASE_CONFIG, ["K:M-n", "S:", "K:M-N", "S:"]),
    ("model-cycle", REASON_MODELS, CYCLE_CONFIG, ["hello", "W:2", "K:M-n", "S:", "K:M-n", "S:", "K:M-n", "S:"]),
    ("model-cycle-temp", REASON_MODELS, CYCLE_CONFIG, ["hello", "W:2", "K:M-N", "S:", "K:M-N", "S:", "W:2"]),
    ("thinking-toggle", REASON_MODELS, BASE_CONFIG, ["생각", "W:3", "S:", "K:C-t", "S:", "K:C-t", "S:"]),
    ("history-search", BASE_MODELS, BASE_CONFIG, ["hello", "W:2", "second one", "W:2", "K:C-r", "S:", "T:hel", "S:", "K:ENTER", "S:"]),
    ("history-search-cancel", BASE_MODELS, BASE_CONFIG, ["hello", "W:2", "K:C-r", "S:", "K:ESC", "S:"]),
    ("history-search-empty", BASE_MODELS, BASE_CONFIG, ["K:C-r", "S:", "K:ESC", "S:"]),
    ("palette", BASE_MODELS, BASE_CONFIG, ["K:C-p", "S:", "T:model", "S:", "K:ESC", "S:"]),
    ("palette-run", BASE_MODELS, BASE_CONFIG, ["K:C-p", "T:hotkeys", "S:", "K:ENTER", "S:"]),
    # 팔레트가 보낸 명령이 끝난 뒤에는 다시 열린다(원본 `#paletteCommandInFlight`가 내려간다).
    ("palette-again", BASE_MODELS, BASE_CONFIG, ["K:C-p", "T:hotkeys", "K:ENTER", "S:", "K:ESC", "S:", "K:C-p", "S:"]),
    ("external-editor", BASE_MODELS, BASE_CONFIG, ["T:draft text", "K:C-g", "W:1", "S:"]),
]


def model_entries(label):
    """세션 파일의 모델·사고 항목을 쓰인 차례대로: model_change·configured_model_chain·thinking_level_change."""
    out = []
    home = f"/tmp/tui-probe-{P.SOCK}-{label}/home"
    for f in sorted(glob.glob(home + "/agent/sessions/*/*.jsonl")):
        for line in open(f):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get("type") in ("model_change", "configured_model_chain", "thinking_level_change"):
                out.append({k: v for k, v in e.items() if k not in ("id", "parentId", "timestamp")})
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    ap.add_argument("--side", default="both", choices=["both", "orig", "rust"])
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    editor = "/tmp/key-actions-editor.sh"
    open(editor, "w").write(EDITOR_SCRIPT)
    os.chmod(editor, os.stat(editor).st_mode | stat.S_IXUSR)
    os.environ["EDITOR"] = editor
    os.environ.pop("VISUAL", None)
    report = {"total": 0, "ok": 0, "scenarios": {}}
    for name, models, config, steps in SCENARIOS:
        if only and name not in only:
            continue
        P.SEED_MODELS, P.SEED_CONFIG = models, config
        # EDITOR는 이 프로세스 환경으로 넣는다: run()이 tmux 서버를 새로 띄우므로 세션이 그대로 물려받는다.
        sides = {}
        for label, exe in (("orig", a.orig), ("rust", a.gjcn)):
            if a.side not in ("both", label):
                continue
            caps, eff = S.run(label, exe, steps)
            eff["model_entries"] = model_entries(label)
            sides[label] = (caps, eff)
        if len(sides) < 2:
            for label, (caps, eff) in sides.items():
                print(f"== {name} [{label}]")
                for i, c in enumerate(caps):
                    print(f"-- 화면 {i}")
                    print("\n".join(l.rstrip() for l in S.ANSI.sub("", c).split("\n") if l.strip()))
                print("부작용:", json.dumps(eff, ensure_ascii=False))
            continue
        (oc, oe), (rc, re_) = sides["orig"], sides["rust"]
        screens = [S.norm(x) == S.norm(y) for x, y in zip(oc, rc)]
        bad = [k for k in oe if oe[k] != re_[k]]
        report["total"] += len(screens) + len(oe)
        report["ok"] += sum(screens) + len(oe) - len(bad)
        detail = {"screens": sum(screens), "of": len(screens), "bad_effects": bad}
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} 부작용 {len(oe) - len(bad)}/{len(oe)}" + (f"  불일치 부작용: {bad}" if bad else ""))
        diffs = []
        for i, ok in enumerate(screens):
            if not ok:
                d = [l for l in difflib.unified_diff(S.norm(oc[i]), S.norm(rc[i]), lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                diffs.append({"screen": i, "diff": d[:20]})
                print("    [화면", i, "]")
                for l in d[:14]:
                    print("   ", repr(l[:160]))
        for k in bad:
            print("   ", k, "orig:", oe[k], "rust:", re_[k])
        detail["diffs"] = diffs
        detail["effects"] = {"orig": oe, "rust": re_}
        report["scenarios"][name] = detail
    if report["total"]:
        print(f"합계 일치 {report['ok']}/{report['total']}")
        json.dump(report, open("/tmp/key-actions-probe.json", "w"), ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()
