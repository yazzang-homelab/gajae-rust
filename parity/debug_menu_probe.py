#!/usr/bin/env python3
"""`/debug` 슬래시 명령 대조 탐침: 원본(gjc)과 재구현(gjcn)에 같은 시드(날짜별 로그 파일·오래된 산출물 폴더)를 깔고
같은 키를 보내 메뉴·로그 뷰어·시스템 정보·트랜스크립트·보고 묶음·캐시 비우기 화면을 견준다.

결과는 `/tmp/debug-menu-probe.json`에 낸다.

쓰임: python3 -B parity/debug_menu_probe.py [--only 이름,이름]
실행:  gjcn/tools/slice/tmux-sandbox python3 -B parity/debug_menu_probe.py

정규화(환경·구현 차이만 지운다):
  - 로그 뷰어 요약 ` # N/M logs`의 M(원본은 자기 시작 로그를 오늘 파일에 더 쓴다)
  - 시스템 정보의 Bun/Rust/Node 버전 줄과 Memory의 free 값(런타임·측정 차이)
  - 보고 묶음 이름의 시각, 세션 id, 작업·홈 경로
비교 밖: 없음 차이(원본은 `/debug` 자체가 되고 gjcn만 안내 경고로 두는 JS 런타임 전용 항목)는 별도 목록으로 기록한다.
"""
import argparse, datetime, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "LEFT": "Left", "RIGHT": "Right",
        "C_P": "C-p", "C_A": "C-a", "C_O": "C-o", "C_C": "C-c", "S_UP": "S-Up", "S_DOWN": "S-Down", "TAB": "Tab"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")

TODAY = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
YESTERDAY = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=1)).strftime("%Y-%m-%d")
DAYBEFORE = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=2)).strftime("%Y-%m-%d")

FIXED_TS = "2026-11-20T00:00:{:02d}.000Z"


def seed_logs(home, work):
    """날짜별 로그를 `home/.gjc/logs`에 심는다(오늘 파일은 원본이 시작 때 자기 줄을 더 쓴다)."""
    logs = f"{home}/.gjc/logs"
    os.makedirs(logs, exist_ok=True)
    today = "".join('{"timestamp":"%s","level":"info","pid":4242,"message":"seedtoday%d"}\n' % (FIXED_TS.format(i), i) for i in range(60))
    open(f"{logs}/gjc.{TODAY}.log", "w").write(today)
    yesterday = "".join('{"timestamp":"%s","level":"info","pid":4242,"message":"seedyesterday%d"}\n' % (FIXED_TS.format(i), i) for i in range(30))
    open(f"{logs}/gjc.{YESTERDAY}.log", "w").write(yesterday)


def seed_cache(home, work):
    """세션 루트 `agent/sessions` 아래에 mtime이 오래된 프로젝트 디렉터리 하나를 둔다(30일 규칙에 걸린다).
    원본 `getArtifactCacheStats`는 세션 루트의 각 디렉터리(v2-프로젝트 폴더)의 직속 파일만 센다."""
    proj = f"{home}/agent/sessions/v2-oldproj"
    os.makedirs(proj, exist_ok=True)
    open(f"{proj}/old.jsonl", "w").write("body")
    open(f"{proj}/0.bash.log", "w").write("body")
    old = time.time() - 60 * 24 * 3600
    os.utime(proj, (old, old))


def seed_both(home, work):
    seed_logs(home, work)
    seed_cache(home, work)


# (이름, 시드, 단계들). 단계 문법은 tui_slash_probe와 같다.
EXPECTED_NOTES = {
    # 원본은 세션 시작 때 산출물 디렉터리를 바로 만들어 캐시가 비지 않고 확인창이 뜬다. gjcn은 첫 산출물 때 만든다.
    "clear-cache-empty": "원본은 세션 산출물 디렉터리를 시작 때 만들어 Yes/No 확인창이 뜬다(gjcn은 첫 산출물 때 만들어 'empty' 문구)",
    # JS 런타임(Bun 프로파일러·work 프로파일·SSE 디버그 버퍼) 전용이라 이식하지 않고 안내 경고를 둔다.
    "js-perf": "JS 전용: 원본은 CPU 프로파일을 시작한다(상호작용). gjcn은 안내 경고",
    "js-work": "JS 전용: 원본은 work 프로파일을 연다('No work profile data'). gjcn은 안내 경고",
    "js-memory": "JS 전용: 원본은 heap 스냅숏+묶음을 만든다. gjcn은 안내 경고",
    "js-sse": "JS 전용: 원본은 SSE 뷰어를 연다('No raw SSE frames captured'). gjcn은 안내 경고",
    "open-artifacts": "원본은 세션 산출물 디렉터리를 시작 때 만들어 xdg-open으로 연다(gjcn은 없다는 경고)",
}
SCENARIOS = [
    ("menu-open", None, ["T:/debug", "K:ENTER", "W:1", "S:", "K:ESC", "S:"]),
    ("menu-move", None, ["T:/debug", "K:ENTER", "W:1", "K:DOWN,DOWN,DOWN", "S:", "K:UP", "S:", "K:ESC"]),
    ("menu-bottom", None, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 8 + ["S:", "K:ESC"]),
    ("logs-open", seed_logs, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 5 + ["K:ENTER", "W:1", "S:", "K:ESC", "S:"]),
    # 필터로 양쪽이 같은 줄만 보이게 한다(원본의 자기 시작 줄은 걸러진다).
    ("logs-filter", seed_logs, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 5 + ["K:ENTER", "W:1", "T:seed", "S:", "T:5", "S:", "K:ESC,ESC"]),
    ("logs-keys", seed_logs, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 5 + ["K:ENTER", "W:1", "K:UP", "S:", "K:RIGHT", "S:", "K:LEFT", "S:", "K:C_P", "S:", "K:C_A", "S:", "K:ESC,ESC"]),
    ("logs-older", seed_logs, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 5 + ["K:ENTER", "W:1", "K:C_O", "W:1", "S:", "K:ESC,ESC"]),
    ("system", None, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 6 + ["K:ENTER", "W:1", "S:", "K:ESC"]),
    ("transcript", None, ["hello", "W:3", "T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 8 + ["K:ENTER", "W:1", "S:"]),
    ("dump", None, ["hello", "W:3", "T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 3 + ["K:ENTER", "W:2", "S:"]),
    ("clear-cache-empty", None, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 9 + ["K:ENTER", "W:1", "S:"]),
    ("clear-cache", seed_cache, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 9 + ["K:ENTER", "W:1", "S:", "K:ENTER", "W:1", "S:"]),
    ("js-perf", None, ["T:/debug", "K:ENTER", "W:1", "K:DOWN", "K:ENTER", "W:1", "S:", "K:ESC"]),
    ("js-sse", None, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 7 + ["K:ENTER", "W:1", "S:", "K:ESC,ESC"]),
    ("js-work", None, ["T:/debug", "K:ENTER", "W:1", "K:DOWN,DOWN", "K:ENTER", "W:1", "S:", "K:ESC"]),
    ("js-memory", None, ["T:/debug", "K:ENTER", "W:1"] + ["K:DOWN"] * 4 + ["K:ENTER", "W:1", "S:", "K:ESC"]),
    ("open-artifacts", None, ["T:/debug", "K:ENTER", "W:1", "K:ENTER", "W:1", "S:"]),
]


def normalize_debug(text, session):
    """환경 차이만 지운다(위 docstring)."""
    out = []
    prev_pad = False
    in_welcome = False
    welcome_done = False
    for line in text.split("\n"):
        # 첫 `╭…╰` 상자(환영 화면)는 항목 회전·뷰포트 차이가 커 통째로 자리표로 둔다.
        if not welcome_done and line.startswith("╭"):
            in_welcome = True
            welcome_done = True
            out.append("WELCOME")
            continue
        if in_welcome:
            if line.startswith("╰"):
                in_welcome = False
            continue
        # 원본은 시작 때 자기 로그 줄을 오늘 파일에 더 쓰므로 뷰어의 두 수·Selected/Expanded 수가 어긋난다.
        line = re.sub(r" # \d+/\d+ logs", " # N/N logs", line)
        line = re.sub(r"Selected: \d+", "Selected: N", line)
        line = re.sub(r"Expanded: \d+", "Expanded: N", line)
        line = re.sub(r"Memory:  .*", "Memory: <mem>", line)
        # JS 런타임 자리: Bun→Runtime, Node 줄은 네이티브 빌드에 없어 뺀다.
        if re.match(r"^\s*Node:", line):
            continue
        line = re.sub(r"^(\s*)(Bun|Rust|Runtime):.*", r"\1Runtime: <rt>", line)
        line = re.sub(r"^(\s*)App:.*", r"\1App: <v>", line)
        line = re.sub(r"gjc-report-\d{4}-\d{2}-\d{2}T[\d-]+Z", "gjc-report-<ts>", line)
        line = re.sub(r"^(\s*)Files: \d+", r"\1Files: N", line)
        line = re.sub(r"^(\s*)Found \d+ artifact files \([^)]*\)", r"\1Found N artifact files (<size>)", line)
        line = line.replace(session.home, "<home>").replace(session.work, "<work>")
        line = re.sub(r"/tmp/gjc-debug-transcript-[^/\s]+", "/tmp/gjc-debug-transcript-<id>", line)
        line = re.sub(r"tui-probe-[a-z0-9]+-[a-z0-9]+", "tui-probe-X", line)
        line = re.sub(r"(release|dev) build", "build", line)
        # 환영 화면의 What's New는 프로세스마다 다른 항목 창을 돌린다(로그 줄 `▸ {`은 건드리지 않는다).
        line = re.sub(r"▸ (?!\{)[^│]{5,}", "▸ <news>", line)
        # 상태 줄·제목 줄의 채움 길이는 두 빌드에서 1칸 다를 수 있다(기존 화면 차이).
        if line.startswith(" ⬢") or line.startswith("╭"):
            line = re.sub(r"─+", "─", line)
        # 환영 상자의 이중 기둥 빈 줄은 뷰포트 따라 수가 다르다 → 연속을 하나로 눌러 비교한다.
        is_pad = bool(re.match(r"^│\s*│\s*│\s*$", line))
        if is_pad and prev_pad:
            continue
        prev_pad = is_pad
        # 원본의 비동기 경고(구성 핫 리로드)는 실행마다 다르게 끼어든다.
        if "Configuration hot reload validate failed" in line:
            continue
        out.append(line.rstrip())
    return "\n".join(out)


# 시드한 로그 줄의 날짜 접두. 이 날짜가 아닌 timestamp를 가진 줄은 그 프로세스가 시작 때 직접 쓴 줄이다.
SEED_DAY = "2026-11-20"


def log_shot_parts(capture):
    """로그 뷰어 상자를 (상자 바깥 줄들, 본문 줄들)로 나눈다. 상자가 없으면 본문은 비다."""
    lines = capture.split("\n")
    fi = next((i for i, l in enumerate(lines) if l.startswith("│ filter")), None)
    si = next((i for i, l in enumerate(lines) if l.startswith("│ Selected")), None)
    if fi is None or si is None or si <= fi:
        return lines, []
    # filter 줄과 status(Selected) 줄 사이에서, 틀 문자만으로 된 구분 줄을 뺀 것이 본문이다.
    body = [l.strip("│").rstrip() for l in lines[fi + 1:si] if not set(l) <= set("│─├┤ ")]
    return lines[:fi + 1] + lines[si:], body


def row_is_own_log(line):
    """그 프로세스가 시작 때 직접 쓴 로그 줄인가(시드 날짜가 아닌 timestamp)."""
    m = re.search(r'"timestamp":"([^"]+)"', line)
    return bool(m) and not m.group(1).startswith(SEED_DAY)


def compare_log_shots(ocap, rcap):
    """로그 뷰어를 견준다. 원본은 시작 때 자기 로그 줄을 오늘 파일에 더 쓰므로 원본의
    자기 줄·세션 경계 경고를 빼고, 남은 원본 본문이 gjcn 본문의 연속 구간과 같으면
    "shifted"(창만 밀린 동일 동작)로 본다. 상자 바깥은 줄 단위로 그대로 비교한다."""
    o_out, o_body = log_shot_parts(ocap)
    r_out, r_body = log_shot_parts(rcap)
    outside_same = o_out == r_out

    row_start = re.compile(r"^\s*[❯• ]?[▸▾]|^###")

    def strip_own(rows):
        """자기 로그 줄과 그 펼침 이어줄(마커가 없는 들여쓴 줄)을 뺀다."""
        out, in_own = [], False
        for l in rows:
            if "older than current session" in l:
                continue
            if row_start.match(l):
                in_own = row_is_own_log(l)
                if not in_own:
                    out.append(l)
            elif not in_own:
                out.append(l)
        return out

    # 마커(❯/•)는 커서·선택을, 폴드(▾/▸)는 펼침을 가리킨다 — 본문 비교에서는 지우고 개수·상태 줄로 본다.
    # 펼친 줄의 이어줄은 양쪽이 다른 줄을 폈을 수 있어 창 비교에서는 뺀다(펼침 자체는 상태·행 수로 본다).
    strip_marks = lambda rows: [l.replace("❯", " ").replace("•", " ").replace("▾", "▸") for l in rows]
    starts_only = lambda rows: [l for l in rows if row_start.match(l)]
    ob = strip_marks(starts_only(strip_own(o_body)))
    rb = strip_marks(starts_only(strip_own(r_body)))
    marks_same = sum(l.count("❯") for l in o_body) == sum(l.count("❯") for l in r_body)

    def is_slice(small, big):
        if not small:
            return True
        return any(big[i:i + len(small)] == small for i in range(len(big) - len(small) + 1))

    if ob == rb and outside_same and marks_same:
        return "equal"
    if (is_slice(ob, rb) or is_slice(rb, ob)) and outside_same and marks_same:
        return "shifted"
    return "diff"


def run(label, exe, steps, seed):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    if seed:
        P.SEED_HOOK = seed
    s = P.Session(label, exe, 110, 40)
    P.SEED_HOOK = None
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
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
    caps = [normalize_debug(c, s) for c in caps]
    eff = {
        "reports": sorted(os.path.basename(f) for f in glob.glob(s.home + "/.gjc/reports/*.tar.gz")),
        "transcripts": [os.path.basename(os.path.dirname(f)) for f in glob.glob("/tmp/gjc-debug-transcript-*/transcript.txt")],
        "cache_dirs": sorted(glob.glob(s.home + "/agent/sessions/*/*/")),
    }
    return caps, eff


def compare(name, ocaps, rcaps):
    shots = []
    for i, (o, r) in enumerate(zip(ocaps, rcaps)):
        # 로그 뷰어가 보이는 캡처는 전용 비교기(원본의 자기 로그 줄로 창이 밀리는 것을 "shifted"로 둔다).
        if ("│ filter" in o) or ("│ filter" in r) or ("│ Selected" in o) or ("│ Selected" in r):
            verdict = compare_log_shots(o, r)
            shots.append({"shot": i, "match": verdict in ("equal", "shifted"), "verdict": verdict,
                          "orig": o if verdict == "diff" else None, "gjcn": r if verdict == "diff" else None})
        else:
            verdict = "equal" if o == r else "diff"
            shots.append({"shot": i, "match": o == r, "verdict": verdict,
                          "orig": o if o != r else None, "gjcn": r if o != r else None})
    return shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default="/tmp/debug-menu-probe.json")
    args = ap.parse_args()
    only = set(args.only.split(",")) if args.only else None

    report = {}
    for name, seed, steps in SCENARIOS:
        if only and name not in only:
            continue
        ocaps, oeff = run("origdbg", args.orig, steps, seed)
        rcaps, reff = run("rustcdbg", args.gjcn, steps, seed)
        shots = compare(name, ocaps, rcaps)
        # 부작용은 파일 이름의 시각을 지워 견준다.
        ofx = [re.sub(r"\d{4}-\d{2}-\d{2}T[\d-]+Z", "<ts>", f) for f in oeff["reports"]]
        rfx = [re.sub(r"\d{4}-\d{2}-\d{2}T[\d-]+Z", "<ts>", f) for f in reff["reports"]]
        note = EXPECTED_NOTES.get(name)
        report[name] = {
            "match": all(s["match"] for s in shots),
            "expected_note": note,
            "shots": shots,
            "side_effects": {"orig": {**oeff, "reports": ofx}, "gjcn": {**reff, "reports": rfx}, "equal": oeff["reports"] == reff["reports"] or ofx == rfx},
        }
        verdicts = ",".join(s.get("verdict", "?") for s in shots)
        mark = "EXPECTED" if note and not report[name]["match"] else ("MATCH" if report[name]["match"] else "DIFF")
        print(f"{name}: {mark} ({len(shots)} captures: {verdicts}){(' — ' + note) if note else ''}")
    json.dump(report, open(args.out, "w"), ensure_ascii=False, indent=1)
    print(f"-> {args.out}")


if __name__ == "__main__":
    main()
