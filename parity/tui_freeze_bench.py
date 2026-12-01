#!/usr/bin/env python3
"""TUI 프리징 후보 측정(원본 대 gjcn). tmux 안에서 화면 출력 간격(pipe-pane 시각)·키 입력→화면 반영 지연·CPU를 잰다.

쓰기: TUI_PROBE_SOCK=frz TUI_PROBE_PORT=18901 python3 parity/tui_freeze_bench.py <시나리오> [--reps 3] [--exes 원본,후] [--entries 5000]
  --exe 이름=경로 로 바이너리를 더한다(예: --exe 전=/tmp/base/gjcn).  기본: 원본=.orig/gjc-0.20.0, 후=/tmp/frz-target/release/gjcn.
시나리오
  resume      큰 세션 `-c` 재개: 첫 화면·입력창·마지막 항목이 보일 때까지, 그동안 키 반영 지연(0.3초에 보낸 한 글자), 출력 공백 최대, CPU
  typing      큰 세션을 띄워 가라앉은 뒤 한 글자씩 40자 입력: 반영 지연 중앙/p95/최대
  resize      큰 세션이 떠 있는 상태에서 창 크기를 연속으로 바꾼다: 마지막 변경 뒤 가라앉기까지, 이어 입력 지연
  tool        bash 도구가 `seq 1 N`(--tool-lines)을 흘리는 동안 프레임 간격·키 지연
  picker      `/resume` 세션 목록(--sessions N)을 열어 검색 입력: 열기 지연·입력 지연·CPU
  model       `/model` 선택기(--models N)를 열어 검색 입력(원본은 프리셋 첫 화면이 먼저 떠서 'Browse all models'를 골라 목록을 연다: 목록 열기는 그 Enter부터 잰다)
측정 한 번은 격리 HOME(/tmp/frz-run-*)에서 하고, 운영 ~/.gjc는 쓰지 않는다.
"""
import argparse, json, os, shutil, statistics, subprocess, sys, threading, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_perf_probe as T
import tui_freeze_seed as S

ROOT = P.ROOT
SOCK, PORT = P.SOCK, P.PORT
tm = P.tm


class Run:
    """tmux 세션 하나. pipe-pane으로 출력 덩어리 시각을 모은다."""

    def __init__(self, label, exe, args, home_base, cols=120, rows=40, extra_env=""):
        self.label = label
        self.home = f"{home_base}/home"
        self.work = f"{home_base}/home/work"
        self.stamps, self.stop = [], threading.Event()
        self.fifo = f"/tmp/frz-{SOCK}-{label}.fifo"
        if os.path.exists(self.fifo):
            os.remove(self.fifo)
        os.mkfifo(self.fifo)
        threading.Thread(target=self._reader, daemon=True).start()
        env = f"env HOME={self.home} GJC_CODING_AGENT_DIR={self.home}/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color LANG=C.UTF-8 {extra_env}"
        self.t0 = time.time()
        for _ in range(8):
            tm("new-session", "-d", "-s", label, "-x", str(cols), "-y", str(rows), "-c", self.work, f"{env} {os.path.abspath(exe)} --model mock/m {args}")
            if label in tm("list-sessions", "-F", "#{session_name}").split():
                break
            time.sleep(0.3)
        tm("pipe-pane", "-t", label, f"cat > {self.fifo}")
        self.cols, self.rows = cols, rows

    def _reader(self):
        fd = os.open(self.fifo, os.O_RDONLY)
        while not self.stop.is_set():
            try:
                b = os.read(fd, 65536)
            except OSError:
                break
            if not b:
                time.sleep(0.002)
                continue
            self.stamps.append((time.time(), len(b), b))
        os.close(fd)

    def pane_pid(self):
        return int(tm("display-message", "-p", "-t", self.label, "#{pane_pid}").strip())

    def cap(self):
        return tm("capture-pane", "-p", "-t", self.label)

    def send(self, s):
        tm("send-keys", "-t", self.label, "-l", s)

    def key(self, *k):
        tm("send-keys", "-t", self.label, *k)

    def wait_for(self, pred, timeout, step=0.01):
        end = time.time() + timeout
        while time.time() < end:
            c = self.cap()
            if pred(c):
                return time.time()
            time.sleep(step)
        return None

    def gaps(self, since, until=None):
        until = until or time.time()
        win = [x[0] for x in self.stamps if since <= x[0] <= until]
        return [b - a for a, b in zip(win, win[1:])]

    def kill(self):
        self.stop.set()
        tm("kill-session", "-t", self.label)
        try:
            os.remove(self.fifo)
        except OSError:
            pass


def echo_latencies(run, lead, token, pace=0.06, timeout=3.0):
    """글자를 하나씩 보내고 누적 글이 화면에 나타날 때까지의 시간(ms)을 잰다. 못 본 것은 miss."""
    run.send(lead)
    if run.wait_for(lambda c: lead in c, timeout * 3) is None:
        return {"samples": 0, "miss": len(token), "median": None, "p95": None, "max": None}
    time.sleep(0.15)
    lat, miss = [], 0
    for i in range(1, len(token) + 1):
        want = lead + token[:i]
        t = time.time()
        run.send(token[i - 1])
        seen = run.wait_for(lambda c: want in c, timeout, 0.004)
        if seen is None:
            miss += 1
        else:
            lat.append(1000 * (seen - t))
        time.sleep(max(0, pace - (time.time() - t)))
    lat.sort()
    at = lambda q: lat[min(len(lat) - 1, int(len(lat) * q))] if lat else None
    return {"samples": len(lat), "miss": miss, "median": at(0.5), "p95": at(0.95), "max": lat[-1] if lat else None}


def settle(run, quiet=1.0, timeout=60):
    """출력이 `quiet`초 동안 없을 때까지(스피너 제외 불가: 출력 덩어리가 안 오는 시점)."""
    end = time.time() + timeout
    while time.time() < end:
        last = run.stamps[-1][0] if run.stamps else run.t0
        if time.time() - last >= quiet:
            return last
        time.sleep(0.05)
    return time.time()


def base_dir(label):
    return f"/tmp/frz-run-{SOCK}-{label}"


def seed(label, entries=0, sessions=0, models=0, tool_lines=40, keep_sess=None):
    b = base_dir(label)
    home, work, sess = S.make_home(b, PORT, models)
    if entries:
        S.write_session(f"{sess}/2026-11-20T01-00-00-000Z_big.jsonl", work, entries, tool_lines)
    if sessions:
        S.write_many_sessions(sess, work, sessions)
    return b


def last_answer(root):
    """세션 파일의 마지막 답변 표지."""
    import glob
    path = glob.glob(f"{root}/*/*.jsonl")[0]
    last = None
    with open(path) as f:
        for line in f:
            if "번째 답변입니다" in line:
                last = line
    k = last.split("번째 답변입니다")[0].rsplit('"', 1)[-1].rsplit("\\n", 1)[-1]
    # 답변의 끝(표 둘째 행)을 표지로 쓴다: 답변이 길어 머리가 화면 위로 밀려도 끝은 보인다.
    return f"행{int(k) + 1} "


def open_resume(run, timeout=60):
    """새로 뜬 세션에서 `/resume` 선택기를 열고 첫 항목을 고르기 직전까지 간다. 고른 시각(Enter 직전)을 돌려준다."""
    if run.wait_for(lambda c: "Type your message" in c, 60) is None:
        return None
    time.sleep(1.0)
    run.send("/resume")
    time.sleep(0.3)
    run.key("Enter")
    if run.wait_for(lambda c: "Resume Session" in c and "❯" in c, timeout) is None:
        return None
    time.sleep(0.4)
    return True


def load_big(run, marker, timeout=120):
    """`/resume`로 큰 세션을 불러오고 마지막 항목이 보여 가라앉을 때까지 기다린다."""
    if not open_resume(run):
        return None
    t = time.time()
    run.key("Enter")
    if run.wait_for(lambda c: marker in c, timeout, 0.02) is None:
        return None
    settle(run, 1.5, 90)
    return t


def sc_resume(exe, label, a):
    b = seed(label, entries=a.entries, tool_lines=a.tool_lines)
    marker = last_answer(f"{b}/home/agent/sessions")
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if not open_resume(run):
            return {"오류": "선택기가 안 열림"}
        cpu0 = T.cpu_seconds(pid)
        t_enter = time.time()
        run.key("Enter")
        # 0.3초 뒤 한 글자를 보내 둔다: 불러오는 동안 입력이 얼마나 늦게 반영되는지.
        time.sleep(0.3)
        t_key = time.time()
        run.send("q")
        got = {}
        end = time.time() + 120
        while time.time() < end:
            c = run.cap()
            now = time.time()
            if "mark" not in got and marker in c:
                got["mark"] = now
            if "echo" not in got and "> q" in c:
                got["echo"] = now
            if len(got) == 2 and now - run.stamps[-1][0] > 0.5:
                break
            time.sleep(0.01)
        r["Enter→마지막 항목 표시(ms)"] = 1000 * (got["mark"] - t_enter) if "mark" in got else None
        r["키 반영 지연(ms)"] = 1000 * (got["echo"] - t_key) if "echo" in got else None
        t_settle = settle(run, 1.0, 60)
        r["Enter→가라앉음(ms)"] = 1000 * (t_settle - t_enter)
        g = run.gaps(t_enter, t_settle)
        r["최대 출력 공백(ms)"] = 1000 * max(g) if g else 0
        r["공백>100ms 횟수"] = sum(1 for x in g if x > 0.1)
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
        r["RSS(MB)"] = T.rss_mb(pid)
        r["스크롤백 줄 수"] = int(tm("display-message", "-p", "-t", run.label, "#{history_size}").strip())
        # FRZ_DUMP=<접두>면 스크롤백 원문(창 폭 기준 줄)을 `<접두>-<이름>.txt`로 남긴다(줄 수 차이의 출처를 비교할 때).
        if os.environ.get("FRZ_DUMP"):
            with open(f"{os.environ['FRZ_DUMP']}-{label}.txt", "w") as f:
                f.write(tm("capture-pane", "-p", "-S", "-", "-t", run.label))
    finally:
        run.kill()
    return r


def sc_typing(exe, label, a):
    b = seed(label, entries=a.entries, tool_lines=a.tool_lines)
    marker = last_answer(f"{b}/home/agent/sessions")
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if load_big(run, marker) is None:
            return {"오류": "세션을 못 불러옴"}
        cpu0, t0 = T.cpu_seconds(pid), time.time()
        k = echo_latencies(run, "zqj", "qzxjkvwyqzxjkvwypfghqzxjkvwyqzxjkvwypfgh")
        r["입력 지연 중앙(ms)"], r["p95(ms)"], r["최대(ms)"], r["놓침"] = k["median"], k["p95"], k["max"], k["miss"]
        r["입력 구간 CPU(초)"] = T.cpu_seconds(pid) - cpu0
        r["입력 구간 시간(초)"] = time.time() - t0
        g = run.gaps(t0)
        r["최대 출력 공백(ms)"] = 1000 * max(g) if g else 0
    finally:
        run.kill()
    return r


def sc_stream(exe, label, a):
    """큰 세션이 떠 있는 상태에서 긴 스트리밍 답(`긴글 N`)을 받는다: 프레임 간격·CPU·그 동안의 키 지연."""
    b = seed(label, entries=a.entries, tool_lines=a.tool_lines)
    marker = last_answer(f"{b}/home/agent/sessions")
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if load_big(run, marker) is None:
            return {"오류": "세션을 못 불러옴"}
        cpu0, t0, n0 = T.cpu_seconds(pid), time.time(), len(run.stamps)
        run.send(f"긴글 {a.stream_lines}")
        run.key("Enter")
        run.wait_for(lambda c: "Working" in c, 30)
        end_mark = f"{a.stream_lines - 1}번째 줄"
        done = None
        lat = echo_latencies(run, "qjz", "xqzjwvky", pace=0.3, timeout=10.0)
        end = time.time() + 300
        while time.time() < end:
            c = run.cap()
            if end_mark in c and "Working" not in c:
                done = time.time()
                break
            time.sleep(0.25)
        g = run.gaps(t0, done or time.time())
        r["완료"] = done is not None
        r["걸린 시간(초)"] = (done or time.time()) - t0
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
        r["출력 덩어리"] = len([x for x in run.stamps[n0:] if x[0] <= (done or time.time())])
        r["최대 출력 공백(ms)"] = 1000 * max(g) if g else 0
        sg = sorted(g)
        r["공백 p95(ms)"] = 1000 * sg[int(len(sg) * 0.95)] if sg else 0
        r["스트리밍 중 입력 중앙(ms)"], r["스트리밍 중 입력 최대(ms)"], r["놓침"] = lat["median"], lat["max"], lat["miss"]
    finally:
        run.kill()
    return r


def sc_resize(exe, label, a):
    b = seed(label, entries=a.entries, tool_lines=a.tool_lines)
    marker = last_answer(f"{b}/home/agent/sessions")
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if load_big(run, marker) is None:
            return {"오류": "세션을 못 불러옴"}
        cpu0, t0 = T.cpu_seconds(pid), time.time()
        sizes = [(120, 40), (90, 30), (140, 50), (100, 35)]
        for i in range(a.resizes):
            c, rw = sizes[i % len(sizes)]
            tm("resize-window", "-t", run.label, "-x", str(c), "-y", str(rw))
            time.sleep(a.resize_gap)
        t_last = time.time()
        tm("resize-window", "-t", run.label, "-x", "120", "-y", "40")
        t_last = time.time()
        # 마지막 변경에 대한 첫 출력(재배치 끝)을 기다린 뒤 가라앉기를 본다(그 전에는 화면이 멈춰 있어도 "가라앉은" 것이 아니다).
        end = time.time() + 120
        while time.time() < end and not (run.stamps and run.stamps[-1][0] > t_last):
            time.sleep(0.01)
        t_first = run.stamps[-1][0] if run.stamps and run.stamps[-1][0] > t_last else time.time()
        r["마지막 변경→첫 출력(ms)"] = 1000 * (t_first - t_last)
        t_set = settle(run, 0.6, 90)
        r["마지막 변경→가라앉음(ms)"] = 1000 * (t_set - t_last)
        r["전체 구간(ms)"] = 1000 * (t_set - t0)
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
        g = run.gaps(t0, t_set)
        r["최대 출력 공백(ms)"] = 1000 * max(g) if g else 0
        k = echo_latencies(run, "zqj", "qzxjkvwyqzxjkvwy", timeout=10.0)
        r["변경 뒤 입력 중앙(ms)"], r["최대(ms)"], r["놓침"] = k["median"], k["max"], k["miss"]
    finally:
        run.kill()
    return r


def sc_tool(exe, label, a):
    b = seed(label)
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if run.wait_for(lambda c: "Type your message" in c, 60) is None:
            return {"오류": "입력창 없음"}
        time.sleep(1.0)
        cpu0, t0, n0 = T.cpu_seconds(pid), time.time(), len(run.stamps)
        run.send(a.tool_cmd.format(n=a.tool_lines))
        run.key("Enter")
        done = None
        # 키 지연: 도구가 도는 동안 한 글자씩
        run.wait_for(lambda c: "Working" in c or "Running" in c or "⠋" in c, 20)
        lat = echo_latencies(run, "qjz", "xqzjwvkyxqzjwvky", pace=0.2)
        end = time.time() + 240
        while time.time() < end:
            c = run.cap()
            if "Working" not in c and "Operation" not in c and "도구 실행을 마쳤습니다" in c:
                done = time.time()
                break
            time.sleep(0.25)
        t1 = time.time()
        g = run.gaps(t0, done or t1)
        r["완료"] = done is not None
        r["걸린 시간(초)"] = (done or t1) - t0
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
        r["최대 출력 공백(ms)"] = 1000 * max(g) if g else 0
        r["공백>100ms 횟수"] = sum(1 for x in g if x > 0.1)
        r["출력 덩어리"] = len([x for x in run.stamps[n0:] if x[0] <= (done or t1)])
        r["도구 중 입력 중앙(ms)"], r["도구 중 입력 p95(ms)"], r["도구 중 입력 최대(ms)"], r["놓침"] = lat["median"], lat["p95"], lat["max"], lat["miss"]
        r["RSS(MB)"] = T.rss_mb(pid)
    finally:
        run.kill()
    return r


def sc_picker(exe, label, a):
    b = seed(label, sessions=a.sessions)
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if run.wait_for(lambda c: "Type your message" in c, 60) is None:
            return {"오류": "입력창 없음"}
        time.sleep(1.0)
        cpu0 = T.cpu_seconds(pid)
        run.send("/resume")
        time.sleep(0.3)
        t = time.time()
        run.key("Enter")
        seen = run.wait_for(lambda c: "세션 제목" in c, 60, 0.005)
        r["/resume 열기(ms)"] = 1000 * (seen - t) if seen else None
        if seen:
            time.sleep(0.5)
            k = echo_latencies(run, "", "단어5单", pace=0.15) if False else None
            lat = []
            tok = "세션 제목 1234"
            for i, ch in enumerate(tok):
                t = time.time()
                run.send(ch)
                want = tok[: i + 1]
                s2 = run.wait_for(lambda c: want in c, 5, 0.004)
                lat.append(1000 * (s2 - t) if s2 else float("inf"))
                time.sleep(0.15)
            ok = [x for x in lat if x != float("inf")]
            ok.sort()
            r["검색 입력 중앙(ms)"] = ok[len(ok) // 2] if ok else None
            r["검색 입력 최대(ms)"] = ok[-1] if ok else None
            r["놓침"] = len(lat) - len(ok)
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
        r["RSS(MB)"] = T.rss_mb(pid)
    finally:
        run.kill()
    return r


def sc_model(exe, label, a):
    b = seed(label, models=a.models)
    run = Run(label, exe, "", b)
    pid = run.pane_pid()
    r = {}
    try:
        if run.wait_for(lambda c: "Type your message" in c, 60) is None:
            return {"오류": "입력창 없음"}
        time.sleep(1.0)
        cpu0 = T.cpu_seconds(pid)
        t = time.time()
        run.key("C-l")
        if exe.endswith("gjc-0.20.0"):
            # 원본은 Ctrl+L이 프리셋 첫 화면을 연다. 모델 목록은 맨 아래 'Browse all models'(위쪽 화살표로 돌아가 닿는다)를 고르면 열린다.
            seen = run.wait_for(lambda c: "Model presets" in c, 60, 0.005)
            r["프리셋 화면 열기(ms)"] = 1000 * (seen - t) if seen else None
            time.sleep(0.5)
            run.key("Up")
            time.sleep(0.3)
            t = time.time()
            run.key("Enter")
        seen = run.wait_for(lambda c: "(tab to cycle)" in c and "❯" in c, 60, 0.005)
        r["/model 열기(ms)"] = 1000 * (seen - t) if seen else None
        if seen:
            time.sleep(0.5)
            lat = []
            tok = "x1234"
            for i, ch in enumerate(tok):
                t = time.time()
                run.send(ch)
                want = tok[: i + 1]
                s2 = run.wait_for(lambda c: want in c, 5, 0.004)
                lat.append(1000 * (s2 - t) if s2 else float("inf"))
                time.sleep(0.15)
            ok = sorted(x for x in lat if x != float("inf"))
            r["검색 입력 중앙(ms)"] = ok[len(ok) // 2] if ok else None
            r["검색 입력 최대(ms)"] = ok[-1] if ok else None
            r["놓침"] = len(lat) - len(ok)
        r["CPU(초)"] = T.cpu_seconds(pid) - cpu0
    finally:
        run.kill()
    return r


SCEN = {"stream": sc_stream, "resume": sc_resume, "typing": sc_typing, "resize": sc_resize, "tool": sc_tool, "picker": sc_picker, "model": sc_model}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("scenario", choices=list(SCEN))
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--exes", default="원본,후")
    ap.add_argument("--exe", action="append", default=[], help="이름=경로")
    ap.add_argument("--entries", type=int, default=5000)
    ap.add_argument("--tool-lines", type=int, default=40, help="세션 항목의 도구 결과 줄 수(resume 계열) / tool 시나리오의 seq 줄 수")
    ap.add_argument("--sessions", type=int, default=3000)
    ap.add_argument("--models", type=int, default=300)
    ap.add_argument("--stream-lines", type=int, default=300)
    ap.add_argument("--resizes", type=int, default=30)
    ap.add_argument("--resize-gap", type=float, default=0.05)
    ap.add_argument("--tool-cmd", default="도구: seq 1 {n}")
    ap.add_argument("--out")
    a = ap.parse_args()
    if a.scenario == "tool" and "--tool-lines" not in sys.argv:
        a.tool_lines = 50000
    exes = {"원본": f"{ROOT}/.orig/gjc-0.20.0", "후": "/tmp/frz-target/release/gjcn"}
    for kv in a.exe:
        k, v = kv.split("=", 1)
        exes[k] = v
    names = a.exes.split(",")
    subprocess.run(["tmux", "-L", SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    res = {n: [] for n in names}
    try:
        for rep in range(a.reps):
            for n in names:
                r = SCEN[a.scenario](exes[n], f"{a.scenario[:3]}{n[:1]}{rep}", a)
                res[n].append(r)
                print(rep, n, {k: (round(v, 1) if isinstance(v, float) else v) for k, v in r.items()}, flush=True)
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", SOCK, "kill-server"], capture_output=True)
        for n in names:
            for rep in range(a.reps):
                shutil.rmtree(base_dir(f"{a.scenario[:3]}{n[:1]}{rep}"), ignore_errors=True)
    keys = [k for k in next(iter(res.values()))[0].keys() if k != "오류"] if res[names[0]] else []
    lines = [f"[{a.scenario}] entries={a.entries} tool_lines={a.tool_lines} sessions={a.sessions} models={a.models} reps={a.reps} (중간값)"]
    lines.append(f"{'항목':<26}" + "".join(f"{n:>16}" for n in names))
    for k in keys:
        row = f"{k:<26}"
        for n in names:
            vs = [r[k] for r in res[n] if isinstance(r.get(k), (int, float)) and not isinstance(r.get(k), bool)]
            row += f"{statistics.median(vs):>16.1f}" if vs else f"{'-':>16}"
        lines.append(row)
    print("\n".join(lines))
    if a.out:
        open(a.out, "w").write("\n".join(lines) + "\n\n원자료:\n" + json.dumps(res, ensure_ascii=False, indent=1, default=str) + "\n")


if __name__ == "__main__":
    main()
