#!/usr/bin/env python3
"""인터랙티브 TUI 화면 대조 탐침: 원본(gjc)과 재구현(gjcn)을 tmux에 각각 띄워 같은 키 순서를 보내고 단계마다 화면을 견준다.

사용법: tui_screen_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더] [--only 단계,단계] [--cols 100 --rows 30] [--keep]
격리된 HOME(GJC_CODING_AGENT_DIR 포함)과 같은 모의 서버(`parity/tui_mock.py`)를 쓴다. 단계마다 `tmux capture-pane -p`(글)과
`-p -e`(색 포함)를 잡아 정규화한 뒤 줄 단위로 견주고, 단계별 일치 수를 `<out>/report.txt`와 표준 출력에 낸다.

정규화(환경 차이만 지운다):
  - 버전 표지 `vX.Y.Z`(그 표지가 있는 줄의 `─` 채움선 길이는 4칸으로 줄여 견준다)·`gjcn`/`gjc` 이름·`release build`/`dev build`: 모두 같은 자리표시로
  - 시각(`12:34`·`Nm ago`·`Ns ago`)·경과 초(`12s`)·세션 id·tmp 경로(`/tmp/tui-probe-*/work` → `<work>`)
  - 작업 중 스피너 글자(점자 한 칸)와 그 줄의 색(어른거림은 프레임마다 다르다)
  - 각 줄 끝 공백
"""
import argparse, json, os, re, shutil, socket, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SOCK = os.environ.get("TUI_PROBE_SOCK", "tuiprobe")
PORT = int(os.environ.get("TUI_PROBE_PORT", "18831"))
SEED_MODELS = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:%d/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
    "    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)
# 실행 파일을 띄우기 전에 부르는 시드 함수(home, work). agent.db 같은 파일이 아닌 시드에 쓴다.
SEED_HOOK = None
SEED_CONFIG = "startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n"
# 지정하면 `<agent>/keybindings.json`으로 씨앗을 둔다(키 재매핑 시험용; 기본은 없음).
SEED_KEYBINDINGS = None
# 지정하면 Session이 띄우기 전에 파일을 둔다: {"home/…" 또는 "work/…": 내용}(파일 명령·프롬프트 템플릿 시험용).
SEED_FILES = {}
# 실행 환경에 더할 변수(`K=V …`). 실제 외부 끝점에 닿지 않게 프록시를 죽은 포트로 돌릴 때 쓴다.
EXTRA_ENV = ""
# SEED_FILES 파일의 수정 시각(에포크 초): {같은 키: 시각}. 두 실행이 같은 시각을 보도록 고정한다.
SEED_MTIMES = {}


def tm(*a):
    return subprocess.run(["tmux", "-L", SOCK, *a], capture_output=True, text=True).stdout


class Session:
    def __init__(self, label, exe, cols, rows):
        self.label, self.exe, self.cols, self.rows = label, os.path.abspath(exe), cols, rows
        base = f"/tmp/tui-probe-{SOCK}-{label}"
        shutil.rmtree(base, ignore_errors=True)
        self.home, self.work = f"{base}/home", f"{base}/work"
        os.makedirs(f"{self.home}/agent")
        os.makedirs(self.work)
        open(f"{self.home}/agent/models.yml", "w").write(SEED_MODELS % PORT)
        open(f"{self.home}/agent/config.yml", "w").write(SEED_CONFIG)
        for rel, content in SEED_FILES.items():
            root, _, sub = rel.partition("/")
            target = os.path.join(self.home if root == "home" else self.work, sub)
            os.makedirs(os.path.dirname(target), exist_ok=True)
            open(target, "w").write(content)
            if rel in SEED_MTIMES:
                os.utime(target, (SEED_MTIMES[rel], SEED_MTIMES[rel]))
        if SEED_KEYBINDINGS:
            open(f"{self.home}/agent/keybindings.json", "w").write(SEED_KEYBINDINGS)
        if SEED_HOOK:
            SEED_HOOK(self.home, self.work)
        self.target = f"{label}"
        env = f"env HOME={self.home} GJC_CODING_AGENT_DIR={self.home}/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color LANG=C.UTF-8" + (f" {EXTRA_ENV}" if EXTRA_ENV else "")
        # 앞 세션을 막 지운 직후에는 tmux 서버가 내려가는 중이라 새 세션이 사라질 수 있다: 살아 있는지 보고 다시 시도한다.
        for _ in range(8):
            tm("new-session", "-d", "-s", self.target, "-x", str(cols), "-y", str(rows), "-c", self.work, f"{env} {self.exe} --model mock/m")
            time.sleep(0.4)
            if self.alive():
                break
        self.t0 = time.time()

    def cap(self, color=False):
        return tm("capture-pane", "-p", *(["-e"] if color else []), "-t", self.target)

    def alive(self):
        return self.target in tm("list-sessions", "-F", "#{session_name}").split()

    def keys(self, *k):
        tm("send-keys", "-t", self.target, *k)

    def text(self, s):
        tm("send-keys", "-t", self.target, "-l", s)

    def wait_for(self, needle, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            if needle in self.cap():
                return True
            time.sleep(0.1)
        return False

    def settle(self, quiet=1.0, timeout=20):
        """화면이 `quiet`초 동안 변하지 않을 때까지 기다린다(스피너 글자는 같은 글자로 보고 견준다)."""
        last, since, end = None, time.time(), time.time() + timeout
        while time.time() < end:
            cur = SPIN.sub("⠋", self.cap())
            if cur != last:
                last, since = cur, time.time()
            elif time.time() - since >= quiet:
                break
            time.sleep(0.1)

    def kill(self):
        tm("kill-session", "-t", self.target)


SPIN = re.compile("[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]")
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def normalize(text, work, color, ignore_title=False):
    out = []
    for line in text.split("\n"):
        line = line.replace(work, "<work>")
        line = re.sub(r"(/tmp/)?tui-probe-[a-z0-9]+(-[a-z]+)?/work", "<work>", line)
        line = re.sub(r"\bv\d+\.\d+\.\d+\b", "vX", line)
        line = re.sub(r"\b(gjcn|gjc) ", "gjc ", line)
        line = re.sub(r"(release|dev) build", "build", line)
        if "vX" in line:
            # 버전 글자 수가 다르면 같은 줄의 채움선 길이가 달라진다.
            line = re.sub(r"─{4,}", "────", line)
        line = re.sub(r"\(\d+[smhd] ago\)", "(T ago)", line)
        line = re.sub(r"\b\d{1,2}:\d{2}(:\d{2})?\b", "HH:MM", line)
        line = re.sub(r"(?<![\w.])\d+(\.\d+)?s\b", "Ns", line)
        line = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", line)
        line = SPIN.sub("⠋", line)
        if color and "Working" in ANSI.sub("", line):
            line = ANSI.sub("", line)
        if ignore_title:
            # 세션 제목(숨은 모델 호출로 만든다)에 매이는 부분: 상태줄의 경로·이름 칸과 입력창 테두리의 세션 강조색.
            plain = ANSI.sub("", line)
            if plain.startswith(" ⬢ "):
                line = re.sub(r"🗑 .*?(vX|$)", r"🗑 <title> \1", plain)
            line = line.replace("38;2;160;119;248", "38;2;111;71;67")
        out.append(line.rstrip())
    while out and not out[-1]:
        out.pop()
    return "\n".join(out)


def steps(s):
    """(이름, 실행 함수) 목록. 같은 함수를 원본과 재구현에 똑같이 적용한다."""
    def start():
        assert s.wait_for("Type your message", 40), "입력창이 뜨지 않았다"
        s.settle(1.5)

    def submit():
        s.text("안녕"); s.keys("Enter")
        s.wait_for("모의 모델", 15); s.settle(1.5)

    def tool():
        s.text("도구: echo hi"); s.keys("Enter")
        s.wait_for("도구 실행을 마쳤습니다", 20); s.settle(1.5)

    def multiline():
        s.text("첫째 줄"); s.keys("C-j"); s.text("둘째 줄"); s.keys("C-j"); s.text("셋째 줄")
        s.settle(0.8)

    def clear_multi():
        s.keys("C-c"); s.settle(0.8)

    def abort():
        s.text("느린 응답"); s.keys("Enter")
        s.wait_for("조각2", 15); time.sleep(0.3)
        s.keys("Escape"); s.settle(1.5)

    def busy_input():
        s.text("느린 다시"); s.keys("Enter")
        s.wait_for("조각2", 15); time.sleep(0.2)
        s.text("추가 입력"); s.keys("Enter")
        time.sleep(0.8)
        s.cap()

    def busy_done():
        s.wait_for("모의 모델", 40); s.settle(2.0, 40)

    def bash():
        s.text("!echo hi"); s.keys("Enter")
        s.settle(1.5)

    def slash():
        s.text("/"); s.settle(1.0)

    def slash_close():
        s.keys("Escape"); s.keys("C-u"); s.settle(0.8)

    def quit_():
        s.keys("C-c"); time.sleep(0.15); s.keys("C-c")
        for _ in range(30):
            if not s.alive():
                return
            time.sleep(0.1)

    return [("start", start), ("submit", submit), ("tool", tool), ("multiline", multiline), ("clear_multi", clear_multi),
            ("abort", abort), ("busy_input", busy_input), ("busy_done", busy_done), ("bash", bash), ("slash", slash),
            ("slash_close", slash_close), ("quit", quit_)]


def run_one(label, exe, args, only):
    s = Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn in steps(s):
            if only and name not in only and name != "start":
                continue
            fn()
            if name == "quit":
                shots[name] = ("" if not s.alive() else s.cap(), "" if not s.alive() else s.cap(True), s.alive())
            else:
                shots[name] = (s.cap(), s.cap(True), True)
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{ROOT}/parity/out/tui")
    ap.add_argument("--only", default="")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    ap.add_argument("--ignore-title", action="store_true", help="세션 제목 의존 줄(상태줄 경로·이름 칸)과 세션 강조색을 견주지 않는다")
    args = ap.parse_args()
    only = set(filter(None, args.only.split(",")))
    os.makedirs(args.out, exist_ok=True)
    subprocess.run(["tmux", "-L", SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        so, o = run_one("orig", args.orig, args, only)
        sg, g = run_one("gjcn", args.gjcn, args, only)
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", SOCK, "kill-server"], capture_output=True)
    report, tot_t, tot_c, n = [], 0, 0, 0
    tot_lines_t = tot_lines_c = tot_lines = 0
    for name in o:
        if name not in g:
            continue
        n += 1
        ot, oc = normalize(o[name][0], so.work, False, args.ignore_title), normalize(o[name][1], so.work, True, args.ignore_title)
        gt, gc = normalize(g[name][0], sg.work, False, args.ignore_title), normalize(g[name][1], sg.work, True, args.ignore_title)
        open(f"{args.out}/{name}-orig.txt", "w").write(o[name][0]); open(f"{args.out}/{name}-orig.ansi", "w").write(o[name][1])
        open(f"{args.out}/{name}-gjcn.txt", "w").write(g[name][0]); open(f"{args.out}/{name}-gjcn.ansi", "w").write(g[name][1])
        same_t, same_c = ot == gt, oc == gc
        tot_t += same_t; tot_c += same_c
        ol, gl = ot.split("\n"), gt.split("\n")
        bad = [i for i in range(max(len(ol), len(gl))) if (ol[i] if i < len(ol) else None) != (gl[i] if i < len(gl) else None)]
        ocl, gcl = oc.split("\n"), gc.split("\n")
        bad_c = [i for i in range(max(len(ocl), len(gcl))) if (ocl[i] if i < len(ocl) else None) != (gcl[i] if i < len(gcl) else None)]
        tot_lines_t += max(len(ol), len(gl)) - len(bad); tot_lines_c += max(len(ocl), len(gcl)) - len(bad_c); tot_lines += max(len(ol), len(gl))
        report.append(f"[{name}] 글 {'일치' if same_t else '다름'} · 색 {'일치' if same_c else '다름'} · 다른 줄 글 {len(bad)}/{max(len(ol), len(gl))} 색 {len(bad_c)}/{max(len(ocl), len(gcl))}")
        for i in bad[:12]:
            report.append(f"   {i + 1:>3} 원본 | {ol[i] if i < len(ol) else '(없음)'}")
            report.append(f"       재구현| {gl[i] if i < len(gl) else '(없음)'}")
    report.append(f"\n요약: 글 화면 일치 {tot_t}/{n} · 색 화면 일치 {tot_c}/{n} · 줄 일치 글 {tot_lines_t}/{tot_lines} 색 {tot_lines_c}/{tot_lines}")
    open(f"{args.out}/report.txt", "w").write("\n".join(report) + "\n")
    print("\n".join(report))


if __name__ == "__main__":
    main()
