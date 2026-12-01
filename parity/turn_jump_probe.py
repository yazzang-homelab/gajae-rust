#!/usr/bin/env python3
"""전사 턴 이동(`app.transcript.prevTurn`/`app.transcript.nextTurn`, 기본 키 없음) 대조 탐침.

격리 HOME의 `agent/keybindings.json`(원본이 읽는 경로·형식: `<agentDir>/keybindings.json`의 JSON)에
`alt+up`/`alt+down`을 지정하고, 모의 모델로 여러 턴(긴 답 포함)을 만든 뒤 이전 턴 여러 번·다음 턴·끝 경계·
End 라이브 복귀·`-c` 재개 후 이동을 원본과 gjcn에서 화면으로 견준다.

장면:
  jump   — 세 턴(알파·브라보 긴 답, 찰리 짧은 답) 뒤 M-Up×4(끝 경계 포함)·M-Down×3·End.
  resume — 두 턴을 만들고 나간 뒤 `-c`로 이어 열어 M-Up·M-Down.

결과는 `/tmp/turn-jump-probe.json`에 남기고 일치 수를 출력한다. 원본은 렌더 경합으로 실행마다 빈 줄이
달라질 수 있어 원본을 두 번 돌려 둘 중 하나와 같으면 일치로 본다(둘과 다른 차이만 보고한다).
"""
import json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# 원본이 읽는 경로·형식 그대로: `<agentDir>/keybindings.json`(JSON). prevTurn/nextTurn은 기본 키가 없어 여기서 단다.
P.SEED_KEYBINDINGS = json.dumps({"app.transcript.prevTurn": "alt+up", "app.transcript.nextTurn": "alt+down"}, ensure_ascii=False)

COLS, ROWS = 100, 40
# 원본이 설정 핫리로드 때 대화에 넣는 비동기 상태 메시지(실행기마다 뜨는 때·EACCES 여부가 달라 잡음이다).
CONFIG_NOISE = re.compile(r"Configuration (hot reload validate failed|reloaded\.)")
STATUS = re.compile(r"^ ⬢ ")


def norm(text):
    out = []
    for line in text.split("\n"):
        line = P.ANSI.sub("", line)
        line = re.sub(r"/tmp/tui-probe-\S+/work", "<work>", line)
        line = re.sub(r"\bv\d+\.\d+\.\d+\b", "vX", line)
        line = P.SPIN.sub("⠋", line)
        if CONFIG_NOISE.search(line):
            continue
        out.append(line.rstrip())
    while out and not out[-1]:
        out.pop()
    # 상태줄은 기존 차이가 있다(실행 이름·토큰율): 한 줄째만 지운다.
    return "\n".join(l for l in out if not STATUS.match(l))


def quit_app(s):
    s.keys("C-c")
    time.sleep(0.15)
    s.keys("C-c")
    for _ in range(60):
        if not s.alive():
            return
        time.sleep(0.1)


def scenario_jump(s):
    """세 턴을 만들고 턴 이동을 누른다. 화면 잡기 목록을 돌려준다."""
    caps = []
    s.wait_for("Type your message", 40)
    s.settle(1.5)
    for text in ("알파턴입니다 긴글 45", "브라보턴입니다 긴글 45", "찰리턴입니다"):
        s.text(text)
        time.sleep(0.4)
        s.keys("Enter")
        s.settle(2.0, 30)
    caps.append(("turns", s.cap()))
    # 이전 턴: 찰리 → 브라보 → 알파 → (끝 경계)알파 그대로.
    for name in ("prev1", "prev2", "prev3", "prev4-bound"):
        s.keys("M-Up")
        s.settle(1.2)
        caps.append((name, s.cap()))
    # 다음 턴: 브라보 → 찰리 → (끝 경계)찰리 그대로.
    for name in ("next1", "next2", "next3-bound"):
        s.keys("M-Down")
        s.settle(1.2)
        caps.append((name, s.cap()))
    # End: 라이브 복귀.
    s.keys("End")
    s.settle(1.2)
    caps.append(("end-live", s.cap()))
    return caps


def scenario_resume(label, exe):
    """세션을 만들어 나간 뒤 `-c`로 이어 열어 턴 이동을 누른다."""
    s = P.Session(label, exe, COLS, ROWS)
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for text in ("재개알파 긴글 45", "재개브라보 긴글 45"):
            s.text(text)
            time.sleep(0.4)
            s.keys("Enter")
            s.settle(2.0, 30)
        quit_app(s)
    finally:
        s.kill()
    # 같은 HOME으로 `-c` 재개: 과거 턴이 앵커를 갖는지 확인한다.
    resumed = P.Session.__new__(P.Session)
    import shutil
    resumed.label, resumed.exe, resumed.cols, resumed.rows = label + "-c", exe, COLS, ROWS
    resumed.home, resumed.work = s.home, s.work
    resumed.target = label + "-c"
    env = f"env HOME={resumed.home} GJC_CODING_AGENT_DIR={resumed.home}/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color LANG=C.UTF-8"
    for _ in range(8):
        P.tm("new-session", "-d", "-s", resumed.target, "-x", str(COLS), "-y", str(ROWS), "-c", resumed.work, f"{env} {resumed.exe} --model mock/m --continue")
        time.sleep(0.4)
        if resumed.alive():
            break
    resumed.t0 = time.time()
    try:
        resumed.wait_for("Type your message", 40)
        resumed.settle(2.0, 30)
        caps.append(("resumed", resumed.cap()))
        for name in ("r-prev1", "r-prev2", "r-prev3-bound"):
            resumed.keys("M-Up")
            resumed.settle(1.2)
            caps.append((name, resumed.cap()))
        resumed.keys("M-Down")
        resumed.settle(1.2)
        caps.append(("r-next1", resumed.cap()))
        resumed.keys("End")
        resumed.settle(1.2)
        caps.append(("r-end-live", resumed.cap()))
        quit_app(resumed)
    finally:
        resumed.kill()
    return caps


def run(label, exe):
    """원본 모의 서버를 띄우고 장면 둘을 돌린다."""
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    out = {}
    try:
        s = P.Session(label, exe, COLS, ROWS)
        try:
            out["jump"] = scenario_jump(s)
            quit_app(s)
        finally:
            s.kill()
        out["resume"] = scenario_resume(label, exe)
    finally:
        mock.kill()
    return out


def main():
    orig = os.path.join(ROOT, ".orig/gjc-0.20.0")
    gjcn = os.path.join(ROOT, "gjcn/target/debug/gjcn")
    res = {"orig1": run("orig1", orig), "rust": run("rust", gjcn)}
    # 원본 경합 확인용 두 번째 실행.
    res["orig2"] = run("orig2", orig)
    json.dump(res, open("/tmp/turn-jump-probe.json", "w"), ensure_ascii=False, indent=1)

    total = good = 0
    for scenario in ("jump", "resume"):
        rust = res["rust"][scenario]
        o1 = res["orig1"][scenario]
        o2 = res["orig2"][scenario]
        names = [n for n, _ in rust] + [n for n, _ in o1 if n not in dict(rust)]
        for name in names:
            total += 1
            rc = next((c for n, c in rust if n == name), None)
            ca = next((c for n, c in o1 if n == name), None)
            cb = next((c for n, c in o2 if n == name), None)
            rn = norm(rc) if rc else ""
            na = norm(ca) if ca else ""
            nb = norm(cb) if cb else ""
            ok = rn == na or rn == nb
            good += ok
            mark = "일치" if ok else "다름"
            print(f"{scenario}/{name}: {mark}")
            if not ok:
                import difflib
                base = na or nb
                for l in list(difflib.unified_diff(base.split("\n"), rn.split("\n"), lineterm="", n=1))[:16]:
                    print("   ", l[:130])
    print(f"합계 일치 {good}/{total}")


if __name__ == "__main__":
    main()
