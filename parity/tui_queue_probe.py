#!/usr/bin/env python3
"""TUI 대기 줄 대조 탐침: 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 대기 줄(steer·follow-up) 화면을 견준다.

사용법: TUI_PROBE_SOCK=<소켓> TUI_PROBE_PORT=<포트> tui_queue_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더] [--only 이름,이름]
`tui_screen_probe.py`의 Session·정규화·모의 서버(`느린` 응답 = 조각 40개를 0.4초 간격)를 그대로 쓴다.
시나리오: steer 칩, follow-up 칩(Alt+Enter), Alt+Up 선택기, Esc 중단 뒤 steer 이어받기, 끝까지 돌아 차례대로 소비,
선택기의 원본 키(Alt+Up/Down 순환·Ctrl+Up/Down 순서·Delete·Enter 편집·Esc)와 Esc·Ctrl+C 갈래(follow-up만/steer 두 번/선택기 위/실행 중).
"""
import argparse, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

# 압축 시험: 최근 보존 토큰을 줄여 짧은 대화도 압축하게 하고, 기본 키가 없는 `app.queue.togglePane`에 Alt+Q를 묶는다.
P.SEED_CONFIG += "compaction:\n  keepRecentTokens: 10\n"
P.SEED_KEYBINDINGS = '{"app.queue.togglePane": "alt+q"}\n'


def scenarios(s):
    def start():
        assert s.wait_for("Type your message", 40), "입력창이 뜨지 않았다"
        s.settle(1.5)

    def busy():
        s.text("느린 하나"); s.keys("Enter")
        assert s.wait_for("조각2", 15), "스트리밍이 시작되지 않았다"
        time.sleep(0.2)

    def chips():
        busy()
        s.text("스티어1"); s.keys("Enter"); time.sleep(0.5)
        s.text("스티어2"); s.keys("Enter"); time.sleep(0.5)
        s.text("팔로1"); s.keys("M-Enter"); time.sleep(0.5)
        s.text("팔로2"); s.keys("M-Enter"); time.sleep(0.8)

    def dequeue():
        s.keys("M-Up"); time.sleep(0.8)

    def abort_restore():
        s.keys("Escape"); s.settle(1.5, 30)

    def restore_run():
        busy()
        s.text("이어받기"); s.keys("Enter"); time.sleep(0.5)
        s.keys("Escape"); s.wait_for("모의 모델", 30); s.settle(2.0, 40)

    def drain():
        busy()
        s.text("스티어A"); s.keys("Enter"); time.sleep(0.4)
        s.text("팔로A"); s.keys("M-Enter"); time.sleep(0.4)
        s.text("팔로B"); s.keys("M-Enter"); time.sleep(0.4)
        s.wait_for("스티어A", 5)
        time.sleep(26)
        s.settle(2.0, 60)

    # 아래는 선택 모드의 원본 키마다(`QueuedMessageSelectorComponent`)와 Esc·Ctrl+C 갈래. 각 사례는 쉬는 상태에서 시작해 쉬는 상태로 끝난다.
    def clear_editor():
        s.keys("C-c"); time.sleep(0.8)

    def four_chips():
        clear_editor()
        busy()
        s.text("스티어1"); s.keys("Enter"); time.sleep(0.4)
        s.text("스티어2"); s.keys("Enter"); time.sleep(0.4)
        s.text("팔로1"); s.keys("M-Enter"); time.sleep(0.4)
        s.text("팔로2"); s.keys("M-Enter"); time.sleep(0.6)

    def sel_nav():
        four_chips()
        s.keys("M-Up"); time.sleep(0.5)
        s.keys("M-Down"); time.sleep(0.3)   # 끝에서 처음으로 감김
        s.keys("M-Down"); time.sleep(0.3)
        s.keys("Down"); time.sleep(0.3)

    def sel_move():
        s.keys("C-Up"); time.sleep(0.5)
        s.keys("C-Up"); time.sleep(0.5)     # 맨 앞이라 더 못 감
        s.keys("C-Down"); time.sleep(0.5)

    def sel_delete():
        s.keys("DC"); time.sleep(0.5)

    def sel_edit():
        s.keys("Enter"); time.sleep(0.6)

    def sel_end():
        s.keys("Escape"); s.settle(1.5, 40)

    def esc_follow():
        clear_editor()
        busy()
        s.text("팔로X"); s.keys("M-Enter"); time.sleep(0.4)
        s.text("팔로Y"); s.keys("M-Enter"); time.sleep(0.6)
        s.keys("Escape"); s.settle(1.5, 30)

    def esc_twice():
        clear_editor()
        busy()
        s.text("스티어X"); s.keys("Enter"); time.sleep(0.4)
        s.text("스티어Y"); s.keys("Enter"); time.sleep(0.6)
        s.keys("Escape"); time.sleep(0.15); s.keys("Escape"); s.settle(1.5, 30)

    def ctrlc_sel():
        clear_editor()
        busy()
        s.text("팔로P"); s.keys("M-Enter"); time.sleep(0.4)
        s.text("팔로Q"); s.keys("M-Enter"); time.sleep(0.6)
        s.keys("M-Up"); time.sleep(0.5)
        s.keys("C-c"); s.settle(1.5, 30)

    def ctrlc_busy():
        clear_editor()
        busy()
        s.text("스티어Z"); s.keys("Enter"); time.sleep(0.6)
        s.keys("C-c"); s.settle(2.0, 40)

    def dequeue_one():
        clear_editor()
        busy()
        s.text("팔로W"); s.keys("M-Enter"); time.sleep(0.6)
        s.keys("M-Up"); time.sleep(0.6)
        s.keys("Escape"); s.settle(1.5, 30)

    def esc_stale():
        # 원본 `#steerConsumePending`은 조용히 이어받은 뒤에도 남는다: Ctrl+C 없이 다음 실행에서 steer를 세우고 Esc를 누르면 줄이 입력창으로 돌아가고 끊긴다.
        clear_editor()
        busy()
        s.text("스티어M"); s.keys("Enter"); time.sleep(0.5)
        s.keys("Escape"); s.settle(2.0, 40)
        busy()
        s.text("스티어N"); s.keys("Enter"); time.sleep(0.5)
        s.keys("Escape"); s.settle(1.5, 30)

    # 압축 중 대기열: 모의 모델은 요약 요청의 마지막 사용자 말(대화 전문이 들어 있다)에 `느린`이 있으면 요약을 16초 동안 흘려 준다.
    def compact_prep():
        clear_editor()
        s.text("느린 둘"); s.keys("Enter")
        assert s.wait_for("조각2", 15), "스트리밍이 시작되지 않았다"
        s.settle(2.0, 40)
        s.text("둘째 말"); s.keys("Enter"); time.sleep(0.5); s.settle(1.5, 20)

    def cmp_queue():
        compact_prep()
        s.text("/compact"); s.keys("Enter"); time.sleep(1.5)
        s.text("압축A"); s.keys("Enter"); time.sleep(0.5)
        s.text("압축B"); s.keys("M-Enter"); time.sleep(0.5)
        s.text("압축C"); s.keys("Enter"); time.sleep(0.8)

    def cmp_select():
        s.keys("M-Up"); time.sleep(0.8)
        s.keys("C-Up"); time.sleep(0.8)     # 압축 대기 항목끼리 자리 바꿈(C가 위로)
        s.keys("Down"); time.sleep(0.8)

    def cmp_delete():
        s.keys("DC"); time.sleep(0.6)

    def cmp_select_end():
        s.keys("Escape"); time.sleep(0.8)

    def cmp_toggle_empty():
        # 대기열 창은 세션 줄만 보인다: 압축 대기뿐이면 비었다는 알림만 난다.
        s.keys("M-q"); time.sleep(0.6)

    def wait_compaction_end():
        end = time.time() + 60
        while time.time() < end and "Compacting context" in s.cap():
            time.sleep(0.2)

    def cmp_flush():
        # 압축이 끝나면 맨 앞 항목(압축A)이 새 프롬프트로 돌고 나머지는 줄에 서서 차례로 소비된다.
        wait_compaction_end(); s.settle(3.0, 60)

    def pane_open():
        clear_editor()
        busy()
        s.text("스티어1"); s.keys("Enter"); time.sleep(0.4)
        s.text("스티어2"); s.keys("Enter"); time.sleep(0.4)
        s.text("팔로1"); s.keys("M-Enter"); time.sleep(0.6)
        s.keys("M-q"); time.sleep(0.8)

    def pane_nav():
        s.keys("M-Down"); time.sleep(0.4)
        s.keys("Down"); time.sleep(0.4)
        s.keys("C-Up"); time.sleep(0.6)

    def pane_delete():
        s.keys("DC"); time.sleep(0.6)

    def pane_toggle_close():
        s.keys("M-q"); time.sleep(0.8)

    def pane_edit():
        s.keys("M-q"); time.sleep(0.6)
        s.keys("Enter"); time.sleep(0.8)

    def pane_end():
        s.keys("Escape"); time.sleep(0.2); s.keys("Escape"); s.settle(2.0, 40)

    def cmp_esc():
        compact_prep()
        s.text("/compact"); s.keys("Enter"); time.sleep(1.5)
        s.text("취소A"); s.keys("Enter"); time.sleep(0.5)
        s.text("취소B"); s.keys("M-Enter"); time.sleep(0.6)
        s.keys("Escape"); time.sleep(1.0)

    def cmp_esc_end():
        wait_compaction_end(); s.settle(3.0, 60)

    extra = [("sel_nav", sel_nav), ("sel_move", sel_move), ("sel_delete", sel_delete), ("sel_edit", sel_edit), ("sel_end", sel_end),
             ("esc_follow", esc_follow), ("esc_twice", esc_twice), ("ctrlc_sel", ctrlc_sel), ("ctrlc_busy", ctrlc_busy), ("dequeue_one", dequeue_one), ("esc_stale", esc_stale),
             ("cmp_queue", cmp_queue), ("cmp_select", cmp_select), ("cmp_delete", cmp_delete), ("cmp_select_end", cmp_select_end), ("cmp_toggle_empty", cmp_toggle_empty), ("cmp_flush", cmp_flush),
             ("pane_open", pane_open), ("pane_nav", pane_nav), ("pane_delete", pane_delete), ("pane_toggle_close", pane_toggle_close), ("pane_edit", pane_edit), ("pane_end", pane_end),
             ("cmp_esc", cmp_esc), ("cmp_esc_end", cmp_esc_end)]
    return [("start", start), ("chips", chips), ("dequeue", dequeue), ("abort", abort_restore), ("restore_run", restore_run), ("drain", drain)] + extra


def norm(text, work, color):
    """공용 정규화(--ignore-title: 상태줄의 제목 칸·버전 폭 때문에 채움선 길이가 다르다) + `조각N` 개수 + 상태줄 위 빈 줄 수(아래 기준 정렬) + 상태줄의 컨텍스트 %(스트리밍 도중 캡처 시각에 따라 달라 원본 대 원본도 갈린다)."""
    out = []
    for line in P.normalize(text, work, color, True).split("\n"):
        # 모의 서버가 0.4초마다 내는 `조각N`: 캡처·중단 시각에 따라 몇 개째인지가 달라진다(원본 대 원본도 갈린다).
        line = re.sub(r"조각\d+( 조각\d+)*", "조각…", line)
        if "⬢" in line:
            line = re.sub(r"\d+(\.\d+)?%", "N%", line)
        out.append(line)
    # 상태줄 바로 위의 빈 줄: 칩이 줄어든 뒤 화면 아래가 몇 줄 비어 남는지는 렌더 시각에 달라 원본 대 원본도 갈린다(esc_twice 실측).
    # 지운 만큼 위쪽이 더 보이므로 호출쪽이 아래를 기준으로 길이를 맞춘다.
    kept = []
    for line in out:
        if "⬢" in line:
            while kept and not kept[-1]:
                kept.pop()
        kept.append(line)
    # 연이은 `조각…` 줄은 하나로 접는다(캡처 시각에 따라 줄바꿈 수가 달라 줄 수가 갈린다).
    folded = []
    for line in kept:
        if line.strip() == "조각…" and folded and folded[-1].strip() == "조각…":
            continue
        folded.append(line)
    return "\n".join(folded)


def bottom_align(a, b):
    """두 화면을 아래 기준으로 같은 줄 수로 자른다(위쪽 줄은 스크롤에 밀려난다)."""
    al, bl = a.split("\n"), b.split("\n")
    n = min(len(al), len(bl))
    return "\n".join(al[len(al) - n:]), "\n".join(bl[len(bl) - n:])


def run_one(label, exe, args, only):
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn in scenarios(s):
            if only and name not in only and name != "start":
                continue
            fn()
            shots[name] = (s.cap(), s.cap(True))
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{P.ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{P.ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{P.ROOT}/parity/out/tui-queue")
    ap.add_argument("--only", default="")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    args = ap.parse_args()
    only = set(filter(None, args.only.split(",")))
    os.makedirs(args.out, exist_ok=True)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    try:
        so, o = run_one("orig", args.orig, args, only)
        sg, g = run_one("gjcn", args.gjcn, args, only)
    finally:
        mock.kill()
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    same_n = n = 0
    for name in o:
        if name not in g or name == "start":
            continue
        n += 1
        ot, oc = norm(o[name][0], so.work, False), norm(o[name][1], so.work, True)
        gt, gc = norm(g[name][0], sg.work, False), norm(g[name][1], sg.work, True)
        ot, gt = bottom_align(ot, gt)
        oc, gc = bottom_align(oc, gc)
        open(f"{args.out}/{name}-orig.txt", "w").write(o[name][0]); open(f"{args.out}/{name}-gjcn.txt", "w").write(g[name][0])
        ok = ot == gt and oc == gc
        same_n += ok
        print(f"[{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'}")
        if not ok:
            ol, gl = ot.split("\n"), gt.split("\n")
            for i in range(max(len(ol), len(gl))):
                a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                if a != b:
                    print(f"   {i + 1:>3} 원본 | {a}\n       재구현| {b}")
            if ot == gt:
                # 글은 같고 색만 다른 줄: 이스케이프 열을 보이게 찍는다.
                ol, gl = oc.split("\n"), gc.split("\n")
                for i in range(max(len(ol), len(gl))):
                    a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                    if a != b:
                        print(f"   {i + 1:>3} 원본(색) | {a!r}\n       재구현(색)| {b!r}")
    print(f"\n요약: {same_n}/{n}")


if __name__ == "__main__":
    main()
