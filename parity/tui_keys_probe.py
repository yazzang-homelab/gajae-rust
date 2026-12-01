#!/usr/bin/env python3
"""TUI 키 재매핑 대조 탐침: `keybindings.json`을 바꿔 둔 채 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 화면(글·색)을 견준다.

사용법: TUI_PROBE_SOCK=tkb TUI_PROBE_PORT=18899 tui_keys_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더] [--only 변형,변형]
`tui_screen_probe.py`의 Session(`SEED_KEYBINDINGS`)·정규화와 `tui_queue_probe.py`의 정규화를 그대로 쓴다.
변형(keybindings.json 씨앗):
  remap : 여러 동작을 새 키로 다시 묶는다. 새 키가 듣고 옛 키가 안 듣는지, 입력창 안내(placeholder)·대기 줄 안내가 새 키 이름으로 바뀌는지.
  empty : 동작의 키 목록을 비운다(안내가 사라지고 옛 키도 멎는다).
  bad   : 틀린 키 문법·틀린 값 형식·모르는 동작이 섞인 파일(그 항목만 버리고 기본 키를 쓴다).
  broken: JSON이 깨진 파일(전부 기본 키).
"""
import argparse, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_queue_probe as Q

P.SEED_CONFIG += ""
VARIANTS = {
    "remap": '{"app.message.queue": "ctrl+q", "app.message.dequeue": "alt+d", "app.model.select": "alt+m", "app.session.new": "alt+u",'
             ' "tui.input.newLine": "ctrl+j"}\n',
    "empty": '{"app.message.queue": [], "app.message.dequeue": [], "app.model.select": []}\n',
    "bad": '{"app.message.queue": "notakey!!", "app.model.select": ["ctrl+x", "bogus+"], "app.thinking.cycle": 5, "unknown.action": "ctrl+z",'
           ' "app.message.dequeue": "ALT+D", "app.session.new": ["ctrl+k", "alt+u"]}\n',
    "broken": '{"app.message.queue": "ctrl+q",\n',
}


def scenarios(s):
    """(이름, 함수, 검사) 목록. 검사가 있으면 화면 전체 대신 그 글이 있느냐 없느냐가 원본과 같은지만 견준다(모델 선택기의 첫 화면은 원본만 프리셋 목록이라 내용은 견주지 않는다)."""
    def start():
        assert s.wait_for("Type your message", 40), "입력창이 뜨지 않았다"
        s.settle(1.5)

    def clear_editor():
        s.keys("C-u"); time.sleep(0.2)

    def key(*k, wait=0.8):
        def f():
            s.keys(*k); time.sleep(wait)
        return f

    def newline_keys():
        clear_editor()
        s.text("가"); s.keys("C-j"); s.text("나"); s.keys("C-j"); s.text("다"); time.sleep(0.6)

    def busy():
        clear_editor()
        s.text("느린 하나"); s.keys("Enter")
        assert s.wait_for("조각2", 15), "스트리밍이 시작되지 않았다"
        time.sleep(0.2)

    def queue_start():
        busy()
        s.text("팔로1"); s.keys("C-q"); time.sleep(0.6)
        s.text("팔로2"); s.keys("M-Enter"); time.sleep(0.8)

    def drain():
        s.keys("Escape"); s.settle(2.0, 40)

    def queue_idle():
        # 쉴 때 새 대기 키: follow-up은 모델이 돌 때만 쓸 수 있어 입력창에 그대로 남는다.
        clear_editor()
        s.text("쉴때"); s.keys("C-q"); time.sleep(0.6)

    return [
        ("start", start, None),
        ("newline_keys", newline_keys, None),
        ("model_new", key("M-m", wait=3.0), ("Models:", "Model presets")),
        ("model_close", key("Escape"), None),
        ("model_old", key("C-l", wait=2.0), ("Models:", "Model presets")),
        ("model_old_close", key("Escape"), None),
        ("queue_idle", queue_idle, None),
        ("queue_start", queue_start, None),
        ("dequeue_new", key("M-d"), None),
        ("dequeue_end", key("Escape", wait=0.6), None),
        ("dequeue_old", key("M-Up"), None),
        ("dequeue_old_end", key("Escape", wait=0.6), None),
        ("drain", drain, None),
        ("session_new", key("M-u", wait=1.2), None),
    ]


def run_one(label, exe, args, only):
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn, check in scenarios(s):
            fn()
            shots[name] = (s.cap(), s.cap(True), check)
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{P.ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{P.ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{P.ROOT}/parity/out/tui-keys")
    ap.add_argument("--only", default="")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    args = ap.parse_args()
    only = set(filter(None, args.only.split(",")))
    os.makedirs(args.out, exist_ok=True)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    same_n = n = 0
    try:
        for vname, seed in VARIANTS.items():
            if only and vname not in only:
                continue
            P.SEED_KEYBINDINGS = seed
            so, o = run_one("orig", args.orig, args, only)
            sg, g = run_one("gjcn", args.gjcn, args, only)
            for name in o:
                n += 1
                check = o[name][2]
                if check:
                    needle = "/".join(check)
                    got_o, got_g = any(c in o[name][0] for c in check), any(c in g[name][0] for c in check)
                    ok = got_o == got_g
                    same_n += ok
                    print(f"[{vname}/{name}] '{needle}' 원본 {'있음' if got_o else '없음'} · 재구현 {'있음' if got_g else '없음'} → {'일치' if ok else '다름'}")
                    continue
                ot, oc = Q.norm(o[name][0], so.work, False), Q.norm(o[name][1], so.work, True)
                gt, gc = Q.norm(g[name][0], sg.work, False), Q.norm(g[name][1], sg.work, True)
                ot, gt = Q.bottom_align(ot, gt)
                oc, gc = Q.bottom_align(oc, gc)
                open(f"{args.out}/{vname}-{name}-orig.txt", "w").write(o[name][0]); open(f"{args.out}/{vname}-{name}-gjcn.txt", "w").write(g[name][0])
                ok = ot == gt and oc == gc
                same_n += ok
                print(f"[{vname}/{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'}")
                if not ok:
                    ol, gl = ot.split("\n"), gt.split("\n")
                    for i in range(max(len(ol), len(gl))):
                        a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                        if a != b:
                            print(f"   {i + 1:>3} 원본 | {a}\n       재구현| {b}")
                    if ot == gt:
                        ol, gl = oc.split("\n"), gc.split("\n")
                        for i in range(max(len(ol), len(gl))):
                            a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                            if a != b:
                                print(f"   {i + 1:>3} 원본(색) | {a!r}\n       재구현(색)| {b!r}")
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    print(f"\n요약: {same_n}/{n}")


if __name__ == "__main__":
    main()
