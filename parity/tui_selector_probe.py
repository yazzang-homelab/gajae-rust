#!/usr/bin/env python3
"""세션·트리 선택기 흐름을 원본과 재구현에서 같은 키로 돌려 화면을 견준다(`tui_screen_probe`의 Session·normalize를 쓴다)."""
import argparse, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = P.ROOT if hasattr(P, "ROOT") else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def flow(s):
    """(이름, 동작) 목록. 동작 뒤에 화면이 잠잠해질 때까지 기다린다."""
    def sub(text):
        def f():
            s.text(text); time.sleep(0.2); s.keys("Enter")
            time.sleep(0.8)
            end = time.time() + 30
            while "Working" in s.cap() and time.time() < end:
                time.sleep(0.2)
            time.sleep(0.8)
        return f
    def keys(*k):
        def f():
            s.keys(*k); time.sleep(0.6)
        return f
    return [
        ("start", lambda: s.wait_for("Type your message", 40)),
        ("first", sub("alpha first question")),
        ("new", sub("/new")),
        ("second", sub("beta second question")),
        ("resume_open", sub("/resume")),
        ("resume_star", keys("C-s")),
        ("resume_down", keys("Down")),
        ("resume_star2", keys("C-s")),
        ("resume_pick", keys("Enter")),
        ("tree_open", sub("/tree")),
        ("tree_up", keys("Up")),
        ("tree_pick", keys("Enter")),
        ("resume_cancel", sub("/resume")),
        ("resume_esc", keys("Escape")),
    ]


SEED2 = P.SEED_MODELS + (
    "    - id: m2\n      name: mock two\n      reasoning: true\n      input: [text]\n      compat: {supportsReasoningEffort: true}\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)


def model_flow(s, is_orig, flow="model"):
    def sub(text):
        def f():
            s.text(text); time.sleep(0.2); s.keys("Enter"); time.sleep(1.0)
        return f
    def keys(*k):
        def f():
            s.keys(*k); time.sleep(0.6)
        return f
    def text(t):
        def f():
            s.text(t); time.sleep(0.6)
        return f
    def open_models():
        s.text("/model"); time.sleep(0.2); s.keys("Enter"); time.sleep(1.5)
        if is_orig:  # 원본은 프리셋 첫 화면이 먼저다: 맨 아래 "Browse all models"로 가서 연다.
            s.keys("Up"); time.sleep(0.4); s.keys("Enter"); time.sleep(1.5)
    if flow == "model2":
        return [
            ("start", lambda: s.wait_for("Type your message", 40)),
            ("m2_open", open_models),
            ("m2_action", keys("Enter")),
            ("m2_default_inherit_error", keys("Enter")),
            ("m2_action_again", keys("Enter")),
            ("m2_executor", keys("Down", "Enter")),
            ("m2_critic", keys("Enter", "Down", "Down", "Down", "Down", "Enter")),
            ("m2_cancel_action", keys("Enter", "Escape")),
            ("m2_down_pick_canon", keys("Tab", "Down")),
            ("m2_canon_action", keys("Enter")),
            ("m2_canon_agents", keys("Down", "Down", "Down", "Down", "Down", "Down", "Enter")),
            ("m2_close", keys("Escape")),
        ]
    return [
        ("start", lambda: s.wait_for("Type your message", 40)),
        ("model_open", open_models),
        ("model_down", keys("Down")),
        ("model_tab", keys("Tab")),
        ("model_tab2", keys("Tab")),
        ("model_tab_back", keys("BTab", "BTab", "BTab")),
        ("model_search", text("m2")),
        ("model_action", keys("Enter")),
        ("model_action_down", keys("Down", "Down")),
        ("model_action_up", keys("Up", "Up", "Up")),
        ("model_thinking", keys("Enter")),
        ("model_thinking_down", keys("Down", "Down")),
        ("model_assign", keys("Enter")),
        ("model_close", keys("Escape")),
        ("model_ask", sub("hello after model")),
    ]


def run_one(label, exe, args):
    if args.flow.startswith("model"):
        P.SEED_MODELS = SEED2
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        steps = model_flow(s, label == "orig", args.flow) if args.flow.startswith("model") else flow(s)
        for name, fn in steps:
            fn(); s.settle(1.0)
            shots[name] = (s.cap(), s.cap(True))
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    ap.add_argument("--flow", default="session", choices=["session", "model", "model2"])
    ap.add_argument("--out", default=f"{ROOT}/parity/out/tui_sel")
    args = ap.parse_args()
    P.SOCK = "selprobe"
    os.makedirs(args.out, exist_ok=True)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        so, o = run_one("orig", args.orig, args)
        sg, g = run_one("gjcn", args.gjcn, args)
    finally:
        mock.kill(); subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    def cut(text):
        """환영 상자는 선택기가 키운 화면 높이에 맞춰 줄어드는 범위가 다르므로(이 도구의 대상이 아님) 상태줄부터 견준다."""
        lines = text.split("\n")
        for i, l in enumerate(lines):
            if P.ANSI.sub("", l).startswith(" ⬢ "):
                return "\n".join(lines[i:])
        return text
    tt = tc = tl = tlt = tlc = 0
    for name in o:
        ot, oc = cut(P.normalize(o[name][0], so.work, False, True)), cut(P.normalize(o[name][1], so.work, True, True))
        gt, gc = cut(P.normalize(g[name][0], sg.work, False, True)), cut(P.normalize(g[name][1], sg.work, True, True))
        for tag, (a, b) in (("orig", o[name]), ("gjcn", g[name])):
            open(f"{args.out}/{name}-{tag}.txt", "w").write(a); open(f"{args.out}/{name}-{tag}.ansi", "w").write(b)
        ol, gl = ot.split("\n"), gt.split("\n")
        n = max(len(ol), len(gl))
        bad = [i for i in range(n) if (ol[i] if i < len(ol) else None) != (gl[i] if i < len(gl) else None)]
        ocl, gcl = oc.split("\n"), gc.split("\n")
        nc = max(len(ocl), len(gcl))
        badc = [i for i in range(nc) if (ocl[i] if i < len(ocl) else None) != (gcl[i] if i < len(gcl) else None)]
        tt += ot == gt; tc += oc == gc; tl += n; tlt += n - len(bad); tlc += nc - len(badc)
        print(f"[{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'} · 다른 줄 글 {len(bad)}/{n} 색 {len(badc)}/{nc}")
        for i in bad[:10]:
            print(f"   {i + 1:>3} 원본 | {ol[i] if i < len(ol) else '(없음)'}\n       재구현| {gl[i] if i < len(gl) else '(없음)'}")
    print(f"\n요약: 글 화면 일치 {tt}/{len(o)} · 색 {tc}/{len(o)} · 줄 일치 글 {tlt}/{tl} 색 {tlc}/{tl}")


if __name__ == "__main__":
    main()
