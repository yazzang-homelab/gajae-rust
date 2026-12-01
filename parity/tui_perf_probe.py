#!/usr/bin/env python3
"""대화형 TUI 성능 대조: 원본 gjc와 gjcn을 같은 조건(tmux, 모의 모델)에서 잰다.

재는 것
- 첫 화면까지 시간: 세션을 띄운 뒤 입력 상자(`Type your message`)가 보일 때까지.
- 긴 스트리밍 응답(모의 명령 `긴글 N`)을 흘리는 동안: 프로세스 트리의 CPU 시간(/proc utime+stime), 터미널 출력 덩어리 사이 최대 간격(= 프레임 간격),
  출력 바이트 수, 응답 끝(마지막 줄 `끝`이 아니라 입력 가능 표시 `Alt+Enter: Queue (busy)`가 다시 보일 때)까지 시간.
쓰기: python3 parity/tui_perf_probe.py [--lines 3000] [--gjcn 경로] [--orig 경로]
참고: 이 저장소는 release 빌드를 하지 않으므로 기본 gjcn은 debug 빌드다(수치가 실제보다 나쁘다).
"""
import argparse, os, subprocess, sys, threading, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

TICK = os.sysconf("SC_CLK_TCK")


def tree_pids(root):
    kids = {}
    for d in os.listdir("/proc"):
        if d.isdigit():
            try:
                ppid = int(open(f"/proc/{d}/stat").read().rsplit(")", 1)[1].split()[1])
            except OSError:
                continue
            kids.setdefault(ppid, []).append(int(d))
    out, stack = [], [root]
    while stack:
        p = stack.pop()
        out.append(p)
        stack += kids.get(p, [])
    return out


def cpu_seconds(root):
    total = 0.0
    for p in tree_pids(root):
        try:
            f = open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()
            total += (int(f[11]) + int(f[12])) / TICK
        except OSError:
            pass
    return total


def rss_mb(root):
    kb = 0
    for p in tree_pids(root):
        try:
            for line in open(f"/proc/{p}/status"):
                if line.startswith("VmRSS:"):
                    kb += int(line.split()[1])
        except OSError:
            pass
    return kb / 1024


# 입력 모양별 (명령, 마지막 줄에 나오는 표지)
SHAPES = {"글": ("긴글 {n}", "{last}번째"), "코드": ("긴코드 {n}", "줄{last}"), "표": ("긴표 {n}", "행{last} ")}


def measure(label, exe, lines, cols, rows, dump=None, shape="글"):
    fifo = f"/tmp/tui-perf-{P.SOCK}-{label}.fifo"
    if os.path.exists(fifo):
        os.remove(fifo)
    os.mkfifo(fifo)
    stamps = []
    stop = threading.Event()

    def reader():
        fd = os.open(fifo, os.O_RDONLY)
        while not stop.is_set():
            try:
                b = os.read(fd, 65536)
            except OSError:
                break
            if not b:
                time.sleep(0.002)
                continue
            stamps.append((time.time(), len(b), b))
        os.close(fd)

    th = threading.Thread(target=reader, daemon=True)
    th.start()
    t_launch = time.time()
    s = P.Session(label, exe, cols, rows)
    P.tm("pipe-pane", "-t", s.target, f"cat > {fifo}")
    r = {}
    try:
        if not s.wait_for("Type your message", 60):
            return {"오류": "첫 화면이 뜨지 않음"}
        r["첫 화면(초)"] = time.time() - t_launch
        time.sleep(1.0)
        pane = int(P.tm("display-message", "-p", "-t", s.target, "#{pane_pid}").strip())
        r["유휴 RSS(MB)"] = rss_mb(pane)
        cpu0, t0, n0 = cpu_seconds(pane), time.time(), len(stamps)
        command, marker = (t.format(n=lines, last=lines - 1) for t in SHAPES[shape])
        s.text(command)
        s.keys("Enter")
        s.wait_for("Working", 30)
        done = False
        end = time.time() + 240
        while time.time() < end:
            cap = s.cap()
            if "Working" not in cap and "Operation" not in cap and marker in cap and "Type your message" in cap:
                done = True
                break
            time.sleep(0.25)
        t1 = time.time()
        cpu1 = cpu_seconds(pane)
        win = [x for x in stamps[n0:] if x[0] <= t1]
        gaps = [b[0] - a[0] for a, b in zip(win, win[1:])]
        # 스트리밍 구간: 첫 출력부터 마지막 줄 글(`N번째`)이 처음 나온 덩어리까지. 응답이 끝난 뒤 정적 화면의 스피너·완료 폴링 간격은 뺀다.
        needle = marker.encode()
        last = next((i for i, x in enumerate(win) if needle in x[2]), len(win) - 1)
        sgaps = [b[0] - a[0] for a, b in zip(win[: last + 1], win[1 : last + 1])]
        r["스트리밍 완료"] = done
        r["걸린 시간(초)"] = t1 - t0
        r["CPU 시간(초)"] = cpu1 - cpu0
        r["CPU 사용률(%)"] = 100 * (cpu1 - cpu0) / max(t1 - t0, 1e-9)
        r["최대 프레임 간격(ms)"] = 1000 * max(gaps) if gaps else 0
        r["최대 간격 스트리밍 구간(ms)"] = 1000 * max(sgaps) if sgaps else 0
        r["간격 p99 스트리밍(ms)"] = 1000 * sorted(sgaps)[int(len(sgaps) * 0.99)] if sgaps else 0
        r["스트리밍 구간(초)"] = win[last][0] - t0 if win else 0
        r["출력 덩어리 수"] = len(win)
        r["출력 바이트"] = sum(x[1] for x in win)
        r["최대 RSS(MB)"] = rss_mb(pane)
        if dump:
            # 스크롤백 전체(색 없는 글)를 남긴다: 두 구현의 최종 화면·기록이 같은지 견주는 데 쓴다.
            open(f"{dump}-{label}.txt", "w").write(P.tm("capture-pane", "-p", "-S", "-", "-t", s.target))
    finally:
        stop.set()
        s.kill()
    return r


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{P.ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{P.ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--lines", type=int, default=3000)
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    ap.add_argument("--shape", choices=list(SHAPES), default="글", help="모의 서버가 흘리는 글의 모양(글·코드 블록·표)")
    ap.add_argument("--dump", help="끝난 뒤 스크롤백 전체를 `<경로>-orig.txt`·`<경로>-gjcn.txt`로 저장")
    ap.add_argument("--only", choices=["orig", "gjcn"], help="한쪽만 잰다(반복 측정용)")
    args = ap.parse_args()
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        res = {}
        if args.only != "gjcn":
            res["원본"] = measure("orig", args.orig, args.lines, args.cols, args.rows, args.dump, args.shape)
        if args.only != "orig":
            res["gjcn"] = measure("gjcn", args.gjcn, args.lines, args.cols, args.rows, args.dump, args.shape)
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    keys = list(next(iter(res.values())).keys())
    print(f"{'항목':<22}{'원본':>16}{'gjcn':>16}")
    for k in keys:
        a, b = res.get("원본", {}).get(k, "-"), res.get("gjcn", {}).get(k, "-")
        f = lambda v: f"{v:.2f}" if isinstance(v, float) else str(v)
        print(f"{k:<22}{f(a):>16}{f(b):>16}")


if __name__ == "__main__":
    main()
