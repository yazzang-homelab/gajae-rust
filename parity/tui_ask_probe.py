#!/usr/bin/env python3
"""대화형 TUI의 `ask` 선택기를 원본(gjc)과 재구현(gjcn)에서 같은 키로 돌려 화면과 모델에 간 도구 결과를 견준다.

사용법: tui_ask_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더] [--only 시나리오,…] [--cols 100 --rows 30]
모의 모델(`parity/tui_mock.py`)이 `search_tool_bm25`로 숨은 `ask`를 켠 뒤 `ask`를 부른다(말에 `질문단일`·`질문복수`·`질문둘`이 들어 있으면).
시나리오마다 새 tmux 세션을 띄워 키를 보내고 단계마다 화면(글·색)을 `tui_screen_probe.normalize`로 정규화해 줄 단위로 견준다.
환영 상자는 화면 높이에 따라 줄어드는 범위가 달라 이 도구의 대상이 아니므로 떼고 견준다.
모델에 간 도구 결과(`ask`의 결과 글)와 선택기가 끝난 뒤 모델 요청이 더 갔는지는 모의 서버의 기록 파일에서 읽는다.
"""
import argparse, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = P.ROOT
SEED_CONFIG = P.SEED_CONFIG
P.PORT = int(os.environ.get("TUI_PROBE_PORT", "18861"))

# 시나리오 이름 → (config.yml에 덧붙일 글, 환경 변수). 이름이 없으면 기본 설정.
EXTRA = {
    "deadline": ("ask:\n  timeout: 3\n", {}),
    "deadline_multi": ("ask:\n  timeout: 3\n", {}),
    "editor": ("", {"EDITOR": "/tmp/askprobe-editor.sh"}),
    "editor_cancel": ("", {"EDITOR": "/tmp/askprobe-editor-fail.sh"}),
}

# (이름, 말, [(단계 이름, 동작…)]) — 동작: ("keys", "Down", "Enter") / ("text", "글") / ("wait_done",) / ("none",)
SCENARIOS = [
    ("single", "질문단일", [
        ("open", ("none",)),
        ("down", ("keys", "Down")),
        ("space", ("keys", "Space")),
        ("up", ("keys", "Up")),
        ("up_edge", ("keys", "Up", "Up", "Up")),
        ("pick", ("keys", "Down", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("multi", "질문복수", [
        ("open", ("none",)),
        ("down", ("keys", "Down")),
        ("space", ("keys", "Space")),
        ("toggle1", ("keys", "Enter")),
        ("toggle2", ("keys", "Down", "Enter")),
        ("untoggle", ("keys", "Enter")),
        ("toggle_again", ("keys", "Up", "Enter")),
        ("done", ("keys", "Down", "Down", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("two", "질문둘", [
        ("open", ("none",)),
        ("left_edge", ("keys", "Left")),
        ("right_empty", ("keys", "Right")),
        ("left_back", ("keys", "Left")),
        ("pick_first", ("keys", "Down", "Enter")),
        ("q2_toggle", ("keys", "Down", "Enter")),
        ("q2_back", ("keys", "Left")),
        ("q1_forward", ("keys", "Right")),
        ("q2_toggle2", ("keys", "Down", "Enter")),
        ("finish", ("keys", "Right")),
        ("after", ("wait_done",)),
    ]),
    ("other", "질문단일", [
        ("open", ("none",)),
        ("other_enter", ("keys", "Down", "Down", "Down", "Enter")),
        ("typed", ("text", "hello")),
        ("esc_back", ("keys", "Escape")),
        ("other_again", ("keys", "Enter")),
        ("typed_ko", ("text", "한글 입력")),
        ("newline", ("keys", "S-Enter")),
        ("typed_more", ("text", "둘째 줄")),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("other_empty", "질문단일", [
        ("open", ("none",)),
        ("other_enter", ("keys", "Down", "Down", "Down", "Enter")),
        ("empty_enter", ("keys", "Enter")),
        ("spaces_enter", ("text", "   "), ("keys", "Enter")),
        ("typed", ("text", "ok")),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("multi_other", "질문복수", [
        ("open", ("none",)),
        ("toggle", ("keys", "Enter")),
        ("other", ("keys", "Down", "Down", "Down", "Down", "Enter")),
        ("typed", ("text", "기타 기능")),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("esc", "질문단일", [
        ("open", ("none",)),
        ("escape", ("keys", "Escape")),
        ("after", ("wait_done",)),
    ]),
    ("esc_two", "질문둘", [
        ("open", ("none",)),
        ("pick_first", ("keys", "Enter")),
        ("escape", ("keys", "Escape")),
        ("after", ("wait_done",)),
    ]),
    ("clarify", "질문심화", [
        ("open", ("none",)),
        ("down", ("keys", "Down", "Down", "Down")),
        ("clarify_enter", ("keys", "Enter")),
        ("typed", ("text", "가가 무슨 뜻인가요?")),
        ("esc_back", ("keys", "Escape")),
        ("clarify_again", ("keys", "Enter")),
        ("typed2", ("text", "다시 물어요")),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("deep_pick", "질문심화", [
        ("open", ("none",)),
        ("pick", ("keys", "Down", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("deadline", "질문단일", [
        ("open", ("none",)),
        ("after", ("wait_done",)),
    ]),
    ("deadline_multi", "질문복수", [
        ("open", ("none",)),
        ("moved", ("keys", "Down")),
        ("after", ("wait_done",)),
    ]),
    ("editor", "질문단일", [
        ("open", ("none",)),
        ("other_enter", ("keys", "Down", "Down", "Down", "Enter")),
        ("typed", ("text", "앞글")),
        ("ctrl_g", ("keys", "C-g")),
        ("back", ("sleep", 2)),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("editor_cancel", "질문단일", [
        ("open", ("none",)),
        ("other_enter", ("keys", "Down", "Down", "Down", "Enter")),
        ("typed", ("text", "그대로")),
        ("ctrl_g", ("keys", "C-g")),
        ("back", ("sleep", 2)),
        ("submit", ("keys", "Enter")),
        ("after", ("wait_done",)),
    ]),
    ("small", "질문둘", [
        ("open", ("none",)),
        ("down", ("keys", "Down", "Down")),
        ("other", ("keys", "Down", "Down", "Enter")),
        ("typed", ("text", "작은 화면")),
    ]),
]


def strip_welcome(text):
    """환영 상자(전체이든 위쪽이 스크롤로 잘린 아랫부분이든)와 앞쪽 빈 줄을 뗀다. 컨텍스트 사용률(`6.4%`)은 모의 요청 수에 따라 달라서 가린다."""
    lines = text.split("\n")
    for i, line in enumerate(lines[:16]):
        plain = P.ANSI.sub("", line)
        if plain.startswith("╰") and "┴" in plain:
            lines = lines[i + 1:]
            break
    while lines and not P.ANSI.sub("", lines[0]).strip():
        lines = lines[1:]
    return re.sub(r"(⬢ m · )\d+(\.\d+)?%", r"\1N%", "\n".join(lines))


def read_log(path):
    rows = []
    for line in open(path).read().split("\n"):
        if line.strip():
            try:
                rows.append(json.loads(line))
            except ValueError:
                pass
    return [r for r in rows if r.get("kind") != "title"]


def run_one(label, exe, scen, cols, rows, log):
    open(log, "w").close()
    name, prompt, steps = scen
    extra, env = EXTRA.get(name, ("", {}))
    P.SEED_CONFIG = SEED_CONFIG + extra
    if env:
        # 세션이 `exe`를 직접 실행하므로 환경 변수는 감싸는 스크립트로 준다.
        wrap = f"/tmp/askprobe-wrap-{label}.sh"
        open(wrap, "w").write("#!/bin/sh\nunset VISUAL EDITOR\n" + "".join(f"export {k}={v}\n" for k, v in env.items()) + f'exec {os.path.abspath(exe)} "$@"\n')
        os.chmod(wrap, 0o755)
        exe = wrap
    s = P.Session(label, exe, cols, rows)
    shots = {}
    try:
        if not s.wait_for("Type your message", 40):
            raise RuntimeError("입력창이 뜨지 않았다")
        s.settle(1.5)
        s.text(prompt); time.sleep(0.2); s.keys("Enter")
        if not s.wait_for("Wheel: transcript", 30):
            shots["open"] = (s.cap(), s.cap(True))
            raise RuntimeError(f"{label}: 선택기가 뜨지 않았다")
        s.settle(1.0)
        for step in steps:
            sname, actions = step[0], step[1:]
            for action in actions:
                if action[0] == "keys":
                    for k in action[1:]:
                        s.keys(k); time.sleep(0.15)
                elif action[0] == "text":
                    s.text(action[1]); time.sleep(0.3)
                elif action[0] == "sleep":
                    time.sleep(action[1])
                elif action[0] == "wait_done":
                    s.wait_for("ASKRESULT", 15) or s.wait_for("aborted", 3)
                    time.sleep(1.5)
            s.settle(1.0)
            shots[sname] = (s.cap(), s.cap(True))
        time.sleep(1.0)
    finally:
        s.kill()
    return s, shots, read_log(log)


def last_ask_result(reqs):
    got = [r for r in reqs if r.get("n_tool", 0) >= 2]
    return got[-1]["tool_results"][-1] if got else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{ROOT}/parity/out/tui_ask")
    ap.add_argument("--only", default="")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    args = ap.parse_args()
    only = set(filter(None, args.only.split(",")))
    P.SOCK = os.environ.get("TUI_ASK_TAG", "askprobe")
    os.makedirs(args.out, exist_ok=True)
    # Ctrl+G 시험용 편집기: 파일을 정해진 글로 덮어쓴다 / 실패(종료 코드 1)한다.
    open("/tmp/askprobe-editor.sh", "w").write('#!/bin/sh\nprintf "에디터가 쓴 글" > "$1"\n')
    open("/tmp/askprobe-editor-fail.sh", "w").write("#!/bin/sh\nexit 1\n")
    os.chmod("/tmp/askprobe-editor.sh", 0o755)
    os.chmod("/tmp/askprobe-editor-fail.sh", 0o755)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    log = f"/tmp/tui_ask_probe-{P.SOCK}.log"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT), log], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    report, tot_steps, same_steps, same_color, results_ok, results_n = [], 0, 0, 0, 0, 0
    try:
        for scen in SCENARIOS:
            name = scen[0]
            if only and name not in only:
                continue
            rows = 14 if name == "small" else args.rows
            cols = 60 if name == "small" else args.cols
            try:
                so, o, ol = run_one("orig", args.orig, scen, cols, rows, log)
                sg, g, gl = run_one("gjcn", args.gjcn, scen, cols, rows, log)
            except RuntimeError as e:
                report.append(f"[{name}] 실패: {e}")
                continue
            for step in o:
                ot = strip_welcome(P.normalize(o[step][0], so.work, False, True))
                oc = strip_welcome(P.normalize(o[step][1], so.work, True, True))
                gt = strip_welcome(P.normalize(g[step][0], sg.work, False, True)) if step in g else ""
                gc = strip_welcome(P.normalize(g[step][1], sg.work, True, True)) if step in g else ""
                for tag, (c, t) in (("orig", o[step]), ("gjcn", g.get(step, ("", "")))):
                    open(f"{args.out}/{name}-{step}-{tag}.txt", "w").write(c)
                    open(f"{args.out}/{name}-{step}-{tag}.ansi", "w").write(t)
                tot_steps += 1
                st, sc = ot == gt, oc == gc
                same_steps += st
                same_color += sc
                ol_, gl_ = ot.split("\n"), gt.split("\n")
                bad = [i for i in range(max(len(ol_), len(gl_))) if (ol_[i] if i < len(ol_) else None) != (gl_[i] if i < len(gl_) else None)]
                report.append(f"[{name}/{step}] 글 {'일치' if st else '다름'} · 색 {'일치' if sc else '다름'}" + ("" if st else f" · 다른 줄 {len(bad)}/{max(len(ol_), len(gl_))}"))
                for i in bad[:10]:
                    report.append(f"   {i + 1:>3} 원본 | {ol_[i] if i < len(ol_) else '(없음)'}")
                    report.append(f"       재구현| {gl_[i] if i < len(gl_) else '(없음)'}")
            ro, rg = last_ask_result(ol), last_ask_result(gl)
            n_o, n_g = len([r for r in ol if r.get("n_tool", 0) >= 2]), len([r for r in gl if r.get("n_tool", 0) >= 2])
            results_n += 1
            ok = ro == rg and n_o == n_g
            results_ok += ok
            report.append(f"[{name}] 모델에 간 ask 결과 {'일치' if ok else '다름'}: 원본={ro!r}(후속 요청 {n_o}) 재구현={rg!r}(후속 요청 {n_g})")
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    report.append(f"\n요약: 단계 글 일치 {same_steps}/{tot_steps} · 색 일치 {same_color}/{tot_steps} · 도구 결과·후속 요청 일치 {results_ok}/{results_n}")
    open(f"{args.out}/report.txt", "w").write("\n".join(report) + "\n")
    print("\n".join(report))


if __name__ == "__main__":
    main()
