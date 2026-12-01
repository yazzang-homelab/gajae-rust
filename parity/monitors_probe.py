#!/usr/bin/env python3
"""`/monitors` 슬래시 명령 대조 탐침: 원본(gjc)과 재구현(gjcn)에서 같은 순서로 작업(monitor·cron·뒤로 넘긴 bash)을 만들고
`/monitors` 오버레이의 목록·상세·확인 화면과 부작용(작업 취소·cron 삭제, 세션 파일 엔트리)을 견준다.

`/agents`는 원본 0.20.0에서 `QUARANTINED_UTILITY_SLASH_COMMANDS`로 격리돼 명령이 아니다 — 타이핑한 대로의 자동완성 첫
항목이 실행되거나 프롬프트로 가는 동작만 견준다(`agents-*` 시나리오).

결과는 `/tmp/monitors-probe.json`에 낸다.

쓰임: python3 -B parity/monitors_probe.py [--only 이름,이름]
실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/monitors_probe.py

정규화(환경 차이만 지운다):
  - `in Nm`/`in Nh`/`Nm ago`/`now` 상대 시각(벽시계 경계에 따라 1분 어긋난다)
  - cron·작업 id·세대(`job:N`) 문자열(난수·카운터)
  - 환영 상자·입력창 상자·상태줄·버전 표지, 세션 파일 경로·세션 id
  - 원본의 비동기 경고·워크플로 활동 줄(실행마다 다르다)
"""
import argparse, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "TAB": "Tab"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")

# (이름, 단계들). 단계 문법은 tui_slash_probe와 같다.
SCENARIOS = [
    # 빈 장부: 닫기 항목 하나 → Enter로 닫기.
    ("empty", ["T:/monitors", "K:ENTER", "W:1", "S:", "K:ENTER", "S:"]),
    # monitor 작업: 목록 → 상세(상태·레이블·시작·출력) → Esc로 닫기.
    # monitor 작업: 목록 → 상세(필드 행+Cancel+Back) → Esc로 닫기.
    ("monitor-list", ["감시: tail -f /dev/null", "W:4", "T:/monitors", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:ESC", "S:"]),
    # monitor 취소: 상세 → Down×4로 "Cancel this monitor" → Enter → 확인에서 Down 후 Enter(Yes) → 빈 목록.
    ("monitor-cancel", ["감시: tail -f /dev/null", "W:4", "T:/monitors", "K:ENTER", "W:1", "K:ENTER", "K:DOWN,DOWN,DOWN,DOWN,ENTER", "W:1", "S:", "K:DOWN,ENTER", "W:1", "S:"]),
    # 확인에서 Esc는 상세로, 거기서 Esc는 닫기.
    ("monitor-back", ["감시: tail -f /dev/null", "W:4", "T:/monitors", "K:ENTER", "W:1", "K:ENTER", "K:DOWN,DOWN,DOWN,DOWN,ENTER", "W:1", "S:", "K:ESC", "S:", "K:ESC"]),
    # cron 작업: 목록 → 상세(스케줄·반복·다음 발사·프롬프트).
    ("cron-list", ["크론: */5 * * * *|시험 프롬프트", "W:4", "T:/monitors", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:ESC"]),
    # cron 삭제: 상세 → Down×4로 "Delete this cron" → Enter → 확인에서 Down 후 Enter(Yes) → 빈 목록.
    ("cron-delete", ["크론: */5 * * * *|시험 프롬프트", "W:4", "T:/monitors", "K:ENTER", "W:1", "K:ENTER", "K:DOWN,DOWN,DOWN,DOWN,ENTER", "W:1", "S:", "K:DOWN,ENTER", "W:1", "S:"]),
    # steer로 뒤로 넘긴 bash: 접힌 칸(read-only) 목록 → 상세(파괴 행동 없음).
    ("folded", ["도구: sleep 60", "W:6", "계속해", "W:8", "T:/monitors", "K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:", "K:ESC"]),
    # `/agents`는 격리 명령: 자동완성 목록 모습과, Enter가 첫 항목을 고르는(또는 프롬프트가 되는) 모습만 견준다.
    ("agents-menu", ["T:/agents", "S:", "K:ESC,ESC"]),
    ("agents-enter", ["T:/agents", "K:ENTER", "W:5", "S:", "K:ESC,ESC", "W:1"]),
]


def normalize(c, work, home):
    """환경 차이(세션 id·경로·난수 id·벽시계)를 지운다."""
    out = []
    for l in c.split("\n"):
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        # 원본의 비동기 경고·워크플로 활동 줄(실행마다 다르고 이 명령과 무관하다).
        if "Warning:" in plain or "press Esc again" in plain or "◆" in plain or "[skill]" in plain:
            continue
        # `Background:` 활동 표시줄과 `fold:` 안내·⏳ 상자는 이제 원본과 같다 — 지우지 않고 견준다.
        l = l.replace(work, "<work>").replace(home, "<home>")
        l = re.sub(r"/tmp/tui-probe-\S+", "<t>", l)
        # 상대 시각 표기(상세의 Started·Next fire).
        l = re.sub(r"\bin \d+[mh]\b|\b\d+m ago\b", "<rel>", l)
        l = re.sub(r"(?<=: )now\b|\bnow\b(?= |$)", "<rel>", l)
        # cron·monitor·세대 식별자(난수·카운터).
        l = re.sub(r"cron:\S+|monitor:\S+|folded:\S+", "<ref>", l)
        l = re.sub(r"job:\d+|bg_\d+", "<id>", l)
        l = re.sub(r"Scheduled \S+", "Scheduled <id>", l)
        l = re.sub(r"task \S+|task-id \S+", "task <id>", l)
        l = re.sub(r"Generation: \S+", "Generation: <id>", l)
        l = re.sub(r"\bid \S+|taskId\": ?\"\S+\"", "id <id>", l)
        # 스피너 프레임(시간차로 매번 다르다).
        l = re.sub(r"[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]", "◆", l)
        # 상자 테두리 길이는 그리기 폭 차이로 갈린다 — `─` 묶음을 한 개로 접는다.
        l = re.sub(r"─+", "─", l)
        # 세션 파일·제목의 난수 부분.
        l = re.sub(r"sessions/\S+", "sessions/<id>", l)
        out.append(l.rstrip())
    return [l for l in out if ANSI.sub("", l).strip()]

# 오버레이 칸만 견주는 시나리오: `folded`는 채팅 칸 위쪽이 프런티어 패딩(고정 꼬리 앞 빈 줄, 방출 이력의 순간 피크 차이)으로 한두 줄 밀린다 —
# `fold:`·`⏳` 상자·`Background:` 줄의 내용은 같고(전체 화면 비교는 parity/background_activity_probe.py의 fold·monitor-fold가 한다) 남은 차이는 스크롤 위치뿐이다.
TAIL_OVERLAY = {"folded"}


def tail_overlay(lines):
    """오버레이 윗선(끝에서 두 번째 `─` 단독 줄)부터 끝까지."""
    idxs = [i for i, l in enumerate(lines) if ANSI.sub("", l).strip() == "─"]
    return lines[idxs[-2]:] if len(idxs) >= 2 else lines


def side_effects(s):
    out = {"entries": [], "config": []}
    for f in sorted(glob.glob(s.home + "/agent/sessions/*/*.jsonl")):
        for line in open(f):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            t = e.get("type")
            if t == "custom_message":
                c = e.get("content")
                body = c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
                # monitor/cron/작업 id는 난수라 모양만 남긴다.
                body = re.sub(r"bg_\d+|\b[a-z0-9]{8}\b(?=\s|:|\)|\])", "<id>", body)
                body = body.replace(s.work, "<work>").replace(s.home, "<home>")
                out["entries"].append((t, e.get("customType"), e.get("display"), body[:200]))
    out["config"] = [l.rstrip() for l in open(s.home + "/agent/config.yml")] if os.path.exists(s.home + "/agent/config.yml") else []
    # 설정 이전(migration)이 쓰는 줄은 `/monitors`와 무관하다.
    out["config"] = [l for l in out["config"] if not l.startswith(("configSchemaVersion", "lastChangelogVersion"))]
    return out


def run(label, exe, steps):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = P.Session(label, exe, 110, 40)
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(2)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("TS:"):
                for ch in step[3:]:
                    s.text(ch)
                    time.sleep(0.3)
                s.settle(0.8)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(0.5)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("S:"):
                caps.append(s.cap())
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.2)
    finally:
        s.kill()
        mock.kill()
    return caps, side_effects(s), s.work, s.home


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default="/tmp/monitors-probe.json")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    report = {}
    total = good = 0
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        oc, oe, ow, oh = run(f"monorig-{name}", a.orig, steps)
        rc, re_, rw, rh = run(f"monrust-{name}", a.gjcn, steps)
        on = [normalize(c, ow, oh) for c in oc]
        rn = [normalize(c, rw, rh) for c in rc]
        if name in TAIL_OVERLAY:
            # 접힘 채팅 표현의 줄 수 차로 원본 화면이 한 줄 밀려 스크롤 밖으로 나간다 — 오버레이 칸(마지막 `─`선부터)만 견준다.
            on = [tail_overlay(c) for c in on]
            rn = [tail_overlay(c) for c in rn]
        shots = []
        for i, (o, r) in enumerate(zip(on, rn)):
            shots.append({"shot": i, "match": o == r, "orig": None if o == r else o, "gjcn": None if o == r else r})
        effects_equal = oe == re_
        n_match = sum(1 for s in shots if s["match"]) + int(effects_equal)
        total += len(shots) + 1
        good += n_match
        report[name] = {"match": all(s["match"] for s in shots) and effects_equal, "shots": shots, "side_effects": {"orig": oe, "gjcn": re_, "equal": effects_equal}}
        mark = "MATCH" if report[name]["match"] else "DIFF"
        print(f"{name}: {mark} ({n_match}/{len(shots) + 1})")
        for s in shots:
            if not s["match"]:
                import difflib
                d = [l for l in difflib.unified_diff(s["orig"], s["gjcn"], lineterm="", n=1) if not l.startswith(("---", "+++", "@@"))]
                print("    [화면", s["shot"], "]")
                for l in d[:14]:
                    print("   ", l[:150])
        if not effects_equal:
            print("    [부작용] orig:", oe, "rust:", re_)
    print(f"합계 일치 {good}/{total}")
    json.dump(report, open(a.out, "w"), ensure_ascii=False, indent=1)
    print(f"-> {a.out}")


if __name__ == "__main__":
    main()
