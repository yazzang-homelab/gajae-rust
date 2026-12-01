#!/usr/bin/env python3
"""read 묶음(ReadToolGroupComponent) 화면 대조 탐침: 원본과 재구현을 tmux에 띄워 한 메시지의 read 여러 개·접힘/펼침(Ctrl+O)·연이은 메시지의 read를 견준다.

사용법: TUI_PROBE_SOCK=frz TUI_PROBE_PORT=18901 python3 parity/tui_readgroup_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더]
모의 서버는 parity/tui_mock.py(`여럿읽기: 경로 경로 …`). 정규화·견주기는 tui_screen_probe.py를 그대로 쓴다.
"""
import argparse, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = P.ROOT


def steps(s):
    def start():
        assert s.wait_for("Type your message", 40), "입력창이 뜨지 않았다"
        os.makedirs(f"{s.work}/sub", exist_ok=True)
        open(f"{s.work}/a.txt", "w").write("alpha\nbeta\ngamma\ndelta\nepsilon\n")
        open(f"{s.work}/b.rs", "w").write("fn main() {\n    println!(\"hi\");\n}\n")
        open(f"{s.work}/sub/c.md", "w").write("# 제목\n\n본문\n")
        s.settle(1.5)

    def reads():
        s.text("여럿읽기: a.txt b.rs sub/c.md"); s.keys("Enter")
        s.wait_for("읽기를 마쳤습니다", 20); s.settle(1.5)

    def reads_missing():
        s.text("여럿읽기: a.txt nope.txt"); s.keys("Enter")
        s.wait_for("읽기를 마쳤습니다", 20); s.settle(1.5)

    def single():
        s.text("여럿읽기: b.rs"); s.keys("Enter")
        s.wait_for("읽기를 마쳤습니다", 20); s.settle(1.5)

    def expand():
        s.keys("C-o"); s.settle(1.0)

    def collapse():
        s.keys("C-o"); s.settle(1.0)

    def resume_same():
        # 같은 세션을 /resume으로 다시 열어 대화를 세션 기록에서 다시 짓게 한다(원본 renderSessionContext).
        s.text("/resume"); s.keys("Enter"); s.settle(1.5)
        s.keys("Enter"); s.settle(2.0)

    return [("start", start), ("reads", reads), ("reads_missing", reads_missing), ("single", single), ("expand", expand), ("collapse", collapse), ("resume_same", resume_same)]


def run_one(label, exe, args):
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn in steps(s):
            fn()
            shots[name] = (s.cap(), s.cap(True))
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{ROOT}/parity/out/tui_readgroup")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=40)
    ap.add_argument("--preview", action="store_true", help="설정 read.toolResultPreview를 켠다")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    if args.preview:
        P.SEED_CONFIG += "read:\n  toolResultPreview: true\n"
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        so, o = run_one("orig", args.orig, args)
        sg, g = run_one("gjcn", args.gjcn, args)
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    bad_steps = 0
    for name in o:
        ot, oc = P.normalize(o[name][0], so.work, False, True), P.normalize(o[name][1], so.work, True, True)
        gt, gc = P.normalize(g[name][0], sg.work, False, True), P.normalize(g[name][1], sg.work, True, True)
        for tag, (x, y) in (("orig", (o[name][0], o[name][1])), ("gjcn", (g[name][0], g[name][1]))):
            open(f"{args.out}/{name}-{tag}.txt", "w").write(x); open(f"{args.out}/{name}-{tag}.ansi", "w").write(y)
        ok = ot == gt and oc == gc
        bad_steps += not ok
        print(f"[{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'}")
        if not ok:
            ol, gl = ot.split("\n"), gt.split("\n")
            for i in range(max(len(ol), len(gl))):
                a, b = (ol[i] if i < len(ol) else None), (gl[i] if i < len(gl) else None)
                if a != b:
                    print(f"   {i + 1:>3} 원본 | {a}\n       재구현| {b}")
    print(f"요약: 다른 단계 {bad_steps}/{len(o)}")
    return bad_steps


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
