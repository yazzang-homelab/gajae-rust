#!/usr/bin/env python3
"""`/move` 응답성 측정: 파일 수만 개인 폴더로 옮긴 직후와 그 폴더에서 첫 프롬프트를 보내는 동안, 입력 글자가 화면에 나타나기까지 걸린 시간(ms).
사용: python3 move_probe.py [원본|재구현|둘다] [파일 수]  (격리 HOME·tmux 소켓·모의 서버를 쓴다)"""
import os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
os.environ.setdefault("TUI_PROBE_SOCK", "s184")
os.environ.setdefault("TUI_PROBE_PORT", "18851")
import tui_screen_probe as P  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXES = {"원본": os.path.join(ROOT, ".orig/gjc-0.20.0"), "재구현": os.path.join(ROOT, "gjcn/target/debug/gjcn")}


def make_tree(base, files):
    os.makedirs(base, exist_ok=True)
    per = 100
    for d in range(files // per):
        sub = os.path.join(base, f"d{d // 20:03d}", f"s{d % 20:02d}")
        os.makedirs(sub, exist_ok=True)
        for f in range(per):
            open(os.path.join(sub, f"f{f:03d}.txt"), "w").close()


def echo_latencies(s, chars, gap=0.15, limit=20.0):
    """글자를 `gap`초 간격으로 하나씩 보내고, 입력줄에 나타나기까지의 시간을 잰다."""
    out = []
    typed = ""
    for c in chars:
        typed += c
        t0 = time.time()
        s.text(c)
        while time.time() - t0 < limit:
            if typed in s.cap().replace("\n", ""):
                break
            time.sleep(0.005)
        out.append(round((time.time() - t0) * 1000))
        time.sleep(gap)
    return out


def measure(name, exe, big):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = P.Session("mv" + name, exe, 110, 40)
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        s.text(f"/move {big}")
        time.sleep(0.4)
        s.keys("Enter")
        t0 = time.time()
        lat1 = echo_latencies(s, "abcdef")
        s.wait_for("Session moved", 30)
        moved = round((time.time() - t0) * 1000)
        s.settle(1.0)
        # 새 폴더에서 첫 프롬프트: 작업 폴더 구조(트리)를 이때 읽는다.
        s.keys("C-u")
        s.text("hello")
        time.sleep(0.3)
        s.keys("Enter")
        t1 = time.time()
        lat2 = echo_latencies(s, "uvwxyz")
        s.wait_for("모의 모델", 60)
        reply = round((time.time() - t1) * 1000)
        return {"이동 직후 입력 지연(ms)": lat1, "이동 표시까지(ms)": moved, "첫 프롬프트 중 입력 지연(ms)": lat2, "응답 표시까지(ms)": reply}
    finally:
        s.kill()
        mock.kill()


def main():
    which = sys.argv[1] if len(sys.argv) > 1 else "둘다"
    files = int(sys.argv[2]) if len(sys.argv) > 2 else 40000
    big = f"/tmp/s184-big-{files}"
    if not os.path.isdir(big):
        make_tree(big, files)
    print(f"파일 {files}개: {big}")
    for name, exe in EXES.items():
        if which in ("둘다", name):
            r = measure(name, exe, big)
            print(name)
            for k, v in r.items():
                print("  ", k, v)


main()
