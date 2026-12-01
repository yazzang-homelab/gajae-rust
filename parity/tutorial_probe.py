#!/usr/bin/env python3
"""`/tutorial`(마찰 없는 온보딩) 대조 탐침: 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 단계별 화면과
부작용(`onboarding/frictionless.json`·`config.yml`의 `ui.language`)을 견주고 `/tmp/tutorial-probe.json`에 결과를 쓴다.

사용법: tutorial_probe.py [--orig 경로] [--gjcn 경로] [--only 이름,이름] [--dump]
격리된 HOME(`/tmp/tui-probe-*`)과 모의 서버(`tui_mock.py`)를 쓴다. 운영 `/root/.gjc`는 건드리지 않는다.

견주지 않는 것(실행마다 다르다): 환영 상자·입력창 상자·상태줄·버전 표지. `lang-*` 시나리오는 언어 선택기가 뜨는
첫 `/tutorial`을 본다(두 번째 호출부터는 `ui.language` 기호가 저장돼 언어 단계를 건너뛴다 — `reopen`에서 따로 본다).
"""
import argparse, difflib, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "TAB": "Tab"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")

# 분석 경로용 codex 롤아웃 픽스처: 최근(90일 안) 시각과 워크플로 단어(영어)를 담은 사용자 메시지 두 개.
CODEX_FIXTURE = "\n".join([
    '{"type":"session_meta","timestamp":"2026-11-20T00:00:00.000Z","payload":{"id":"codex-ob-1","cwd":"/tmp/proj","title":"Codex onboarding seed"}}',
    '{"type":"response_item","timestamp":"2026-11-20T00:00:01.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"please test the file and fix the bug"}]}}',
    '{"type":"response_item","timestamp":"2026-11-20T00:00:02.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi there"}]}}',
    '{"type":"response_item","timestamp":"2026-11-20T00:00:03.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"please refactor the docs and commit the change"}]}}',
]) + "\n"

SEED_CODEX = {"home/.codex/sessions/2026/11/25/rollout-ob.jsonl": CODEX_FIXTURE}

TUTORIAL = ["T:/tutorial", "K:ENTER", "W:1"]
# 언어 선택기를 지나 disclosure 단계까지 가는 앞부분(영어 선택).
ENGLISH = TUTORIAL + ["K:ENTER", "W:1"]
# manual 단계까지 가는 앞부분(disclosure의 두 번째 항목).
MANUAL = ENGLISH + ["K:DOWN", "K:ENTER", "W:1"]
# preview 단계까지 가는 앞부분(manual의 첫 항목 = migration).
PREVIEW = MANUAL + ["K:ENTER", "W:1"]

# (이름, 단계들, 시드 파일). 단계 문법은 tui_slash_probe와 같다.
SCENARIOS = [
    # 첫 /tutorial은 언어 선택기로 시작한다(ui.language 기호가 없을 때).
    ("lang-open", TUTORIAL + ["S:"], {}),
    ("lang-nav", TUTORIAL + ["K:DOWN", "S:", "K:DOWN,DOWN", "S:", "K:UP", "S:"], {}),
    # 언어 선택기 Esc는 취소가 아니라 en으로 진행한다(원본: finish(undefined) → 'en' 저장 → disclosure).
    ("lang-esc", TUTORIAL + ["K:ESCAPE", "W:1", "S:"], {}),
    ("lang-ko", TUTORIAL + ["K:DOWN", "K:ENTER", "W:1", "S:", "K:DOWN,DOWN", "K:ENTER", "W:1", "S:"], {}),
    # 두 번째 /tutorial은 저장된 기호 때문에 언어 단계를 건너뛴다(Esc로 닫은 뒤 다시 연다).
    ("reopen", ENGLISH + ["K:ESCAPE", "W:1", "T:/tutorial", "K:ENTER", "W:1", "S:"], {}),
    # disclosure 단계: 네 선택지, 되돌아가는 위/아래.
    ("disclosure", ENGLISH + ["S:", "K:DOWN", "S:", "K:DOWN,DOWN", "S:", "K:UP", "S:"], {}),
    ("disclosure-esc", ENGLISH + ["K:ESCAPE", "W:1", "S:"], {}),
    # Later는 아무것도 쓰지 않고 닫는다.
    ("later", ENGLISH + ["K:DOWN,DOWN,DOWN", "K:ENTER", "W:1", "S:"], {}),
    # skip: frictionless.json에 {"version":1,"decision":"skipped"}를 쓴다.
    ("skip", ENGLISH + ["K:DOWN,DOWN", "K:ENTER", "W:1", "S:"], {}),
    # manual 단계: 세 선택지.
    ("manual", MANUAL + ["S:", "K:DOWN", "S:"], {}),
    # migration/learn → preview 단계.
    ("preview-migration", PREVIEW + ["S:"], {}),
    ("preview-learn", MANUAL + ["K:DOWN", "K:ENTER", "W:1", "S:"], {}),
    # apply → hook 확인 → Yes면 도움말 패널 + completed 저장, No면 preview로 되돌아온다.
    ("apply-confirm", PREVIEW + ["K:ENTER", "W:1", "S:"], {}),
    ("apply-no", PREVIEW + ["K:ENTER", "K:DOWN", "K:ENTER", "W:1", "S:"], {}),
    ("apply-yes", PREVIEW + ["K:ENTER", "K:ENTER", "W:2", "S:"], {}),
    # analyze: 뿌리 증거가 없으면 manual 단계로 간다(부재 출처는 생략 경고로 나열).
    ("analyze-empty", ENGLISH + ["K:UP,UP,UP", "K:ENTER", "W:2", "S:"], {}),
    # codex 세션 뿌리를 심으면 analyze가 preview 단계로 간다(지원 세션 증거).
    ("analyze-codex", ENGLISH + ["K:UP,UP,UP", "K:ENTER", "W:2", "S:"], SEED_CODEX),
    # preview에서 manual로 되돌아갈 수 있다.
    ("preview-back-manual", PREVIEW + ["K:DOWN", "K:ENTER", "W:1", "S:"], {}),
]


def run(label, exe, steps, seed_files):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    P.SEED_FILES = seed_files
    s = P.Session(label, exe, 110, 60)
    P.SEED_FILES = {}
    P.tm("set-option", "-g", "set-clipboard", "on")
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("TS:"):
                for ch in step[3:]:
                    s.text(ch)
                    time.sleep(0.15)
                time.sleep(0.5)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(0.5)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("S:"):
                caps.append(s.cap(True))
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.2)
        s.keys("C-c")
        time.sleep(0.15)
        s.keys("C-c")
        for _ in range(60):
            if not s.alive():
                break
            time.sleep(0.1)
    finally:
        s.kill()
        mock.kill()
    return caps, side_effects(s)


def side_effects(s):
    out = {"onboarding": [], "config": []}
    for f in sorted(glob.glob(s.home + "/agent/onboarding/*")):
        out["onboarding"].append(open(f).read())
    config = s.home + "/agent/config.yml"
    if os.path.exists(config):
        out["config"] = [l.rstrip() for l in open(config) if l.strip() and not l.startswith(("configSchemaVersion", "lastChangelogVersion"))]
        out["config"] = [re.sub(r"^(\S+): $", r"\1:", l) for l in out["config"]]
    return out


def norm(cap):
    keep = []
    for l in cap.split("\n"):
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        if re.search(r"/home/agent/sessions/|^\s*\d-\d\d-\d\dT|ID: ", plain):
            continue
        l = re.sub(r"^\x1b\[49m", "", l)
        keep.append(l.rstrip())
    while keep and not ANSI.sub("", keep[-1]).strip():
        keep.pop()
    return [l for l in keep if ANSI.sub("", l).strip()]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    ap.add_argument("--dump", action="store_true", help="원본 화면을 /tmp/tutorial-probe-orig-*.txt에 저장한다")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    report = {"scenarios": {}, "matched": 0, "total": 0}
    for name, steps, seeds in SCENARIOS:
        if only and name not in only:
            continue
        oc, oe = run("orig", a.orig, steps, seeds)
        rc, re_ = run("rust", a.gjcn, steps, seeds)
        if a.dump:
            for i, cap in enumerate(oc):
                open(f"/tmp/tutorial-probe-orig-{name}-{i}.txt", "w").write(cap)
        screens = [(norm(x) == norm(y)) for x, y in zip(oc, rc)]
        if len(oc) != len(rc):
            screens.append(False)
        effects = [k for k in oe if oe[k] == re_[k]]
        bad = [k for k in oe if oe[k] != re_[k]]
        report["total"] += len(screens) + len(oe)
        report["matched"] += sum(screens) + len(effects)
        entry = {"screens": screens, "effects": sorted(effects), "bad_effects": bad}
        report["scenarios"][name] = entry
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} 부작용 {len(effects)}/{len(oe)}" + (f"  불일치: {bad}" if bad else ""))
        for i, ok in enumerate(screens):
            if not ok:
                d = [l for l in difflib.unified_diff(norm(oc[i]) if i < len(oc) else [], norm(rc[i]) if i < len(rc) else [], lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                print("    [화면", i, "]")
                for l in d[:14]:
                    print("   ", repr(l[:160]))
        for k in bad:
            print("   ", k, "orig:", oe[k], "rust:", re_[k])
    # --only 배치로 나눠 돌릴 때도 한 파일에 누적한다(같은 이름의 옛 결과는 새 결과로 덮는다).
    try:
        prior = json.load(open("/tmp/tutorial-probe.json"))
        merged = dict(prior.get("scenarios", {}))
    except Exception:
        merged = {}
    merged.update(report["scenarios"])
    report["scenarios"] = merged
    report["matched"] = sum(sum(s["screens"]) + len(s["effects"]) for s in merged.values())
    report["total"] = sum(len(s["screens"]) + len(s["effects"]) + len(s["bad_effects"]) for s in merged.values())
    print(f"누적 일치 {report['matched']}/{report['total']}")
    report["summary"] = f"{report['matched']}/{report['total']}"
    open("/tmp/tutorial-probe.json", "w").write(json.dumps(report, ensure_ascii=False, indent=1))


if __name__ == "__main__":
    main()
