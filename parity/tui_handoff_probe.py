#!/usr/bin/env python3
"""TUI 자동 인계 대조 탐침: `compaction.strategy: handoff`에서 첫 답의 사용량이 임계를 넘으면 원본은 실행 끝에 인계 문서를 만들고
새 세션으로 갈아탄다. 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 인계 직후 화면과 다음 프롬프트 뒤 화면을 견준다.

사용법: TUI_PROBE_SOCK=<소켓> TUI_PROBE_PORT=<포트> tui_handoff_probe.py [--orig 경로] [--gjcn 경로] [--out 폴더]
`tui_screen_probe.py`의 Session·정규화와 `tui_mock.py`(인계 문서 요청에도 보통 답을 준다)를 쓴다. 정규화·정렬은 `tui_queue_probe.py`의 것.
"""
import argparse, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_queue_probe as Q

# 임계 1000 토큰. 기본 모드는 모의 서버가 요청 본문 길이/4를 사용량으로 알려 실행 끝 검사가 늘 넘는다.
# `HANDOFF_PROBE_PRE=1`이면 고정 사용량(100)이라 실행 끝 검사는 넘지 않고, 긴 프롬프트의 프롬프트 앞 어림 검사만 넘는다.
# `HANDOFF_PROBE_IDLE=context-full|handoff`면 쉬는 동안의 압축(`idleEnabled`, 임계 1000, 최소 대기 60초)을 본다. 실행 끝 임계는
# 기본(창의 백분율)이라 걸리지 않고, 최근 보존 토큰을 줄여 짧은 대화도 줄일 것이 있게 한다.
PRE = os.environ.get("HANDOFF_PROBE_PRE") == "1"
IDLE = os.environ.get("HANDOFF_PROBE_IDLE", "")
if IDLE:
    P.SEED_CONFIG += f"compaction:\n  strategy: {IDLE}\n  keepRecentTokens: 10\n  idleEnabled: true\n  idleThresholdTokens: 1000\n  idleTimeoutSeconds: 60\n"
else:
    P.SEED_CONFIG += "compaction:\n  strategy: handoff\n  thresholdTokens: 1000\n"


def scenarios(s):
    """모의 서버는 사용량을 요청 본문 길이/4로 알린다(`TUI_MOCK_REAL_USAGE=1`). 첫 프롬프트 앞 어림 검사(사용량 닻이 없어 시스템 프롬프트·
    도구까지 어림)는 옮길 메시지가 없어 `Auto-compaction failed: Nothing to hand off`로 끝나고, 실행 끝 검사가 인계해 새 세션으로 간다.
    둘째 프롬프트는 새 세션에서 돌고 끝에서 다시 인계한다."""
    def start():
        assert s.wait_for("Type your message", 40), "입력창이 뜨지 않았다"
        s.settle(1.5)

    def handed_off():
        s.text("안녕"); s.keys("Enter")
        # 원본은 `Auto-handoff completed` 상태 줄을 곧이어 오는 자동 계속 상태 줄로 갈아 끼운다: 인계 문서가 그려지기를 기다린다.
        assert s.wait_for("handoff-context>", 60), "인계가 끝나지 않았다:\n" + s.cap()
        time.sleep(2)
        s.settle(2.0, 40)

    def second():
        # 앞 인계의 상태 줄이 남아 있어 글로 기다릴 수 없다: 답과 둘째 인계가 끝나 화면이 멎을 때까지 기다린다.
        s.text("둘째"); s.keys("Enter")
        time.sleep(5)
        s.settle(2.0, 60)

    def pre_first():
        s.text("안녕"); s.keys("Enter")
        assert s.wait_for("모의 모델", 60), "첫 답이 오지 않았다:\n" + s.cap()
        s.settle(2.0, 40)

    def pre_handoff():
        # 실행 끝 검사는 고정 사용량(100)이라 걸리지 않는다. 긴 둘째 프롬프트는 프롬프트 앞 어림 검사에 걸려 인계한 뒤 새 세션에서 돈다.
        s.text("word " * 1000); s.keys("Enter")
        time.sleep(6)
        s.settle(2.0, 60)

    def idle_first():
        s.text("안녕"); s.keys("Enter")
        assert s.wait_for("모의 모델", 60), "첫 답이 오지 않았다:\n" + s.cap()
        s.settle(2.0, 40)

    def idle_fired():
        # 쉬는 동안의 압축은 60초(최소 대기) 뒤에 돈다. 끝난 화면이 멎을 때까지 기다린다.
        time.sleep(58)
        needle = "handoff-context>" if IDLE == "handoff" else "Compacted from"
        assert s.wait_for(needle, 40), "쉬는 동안의 압축이 돌지 않았다:\n" + s.cap()
        time.sleep(2)
        s.settle(2.0, 40)

    def idle_after():
        # 압축 뒤에는 다시 잡지 않는다(원본: 끝 이벤트가 예약을 지우고 `agent_end`가 없다). 70초 더 기다려도 화면이 같아야 한다.
        time.sleep(70)
        s.settle(2.0, 20)

    if IDLE:
        return [("start", start), ("idle_first", idle_first), ("idle_fired", idle_fired), ("idle_after", idle_after)]
    if PRE:
        return [("start", start), ("pre_first", pre_first), ("pre_handoff", pre_handoff)]
    return [("start", start), ("handed_off", handed_off), ("second", second)]


def norm(text, work, color):
    """`tui_queue_probe.norm` + 줄 머리의 배경 기본값 복원(`ESC[49m`) 지우기. 대화를 다시 그린 뒤 tmux가 이 무효 SGR을 어느 줄 머리에
    붙이는지는 앞서 그려진 칸에 달려 있다(원본은 다음 글줄, 재구현은 빈 줄 — 화면 모습은 같다, `tui_slash_probe.norm`과 같은 처리)."""
    return "\n".join(re.sub(r"^\x1b\[49m", "", l) for l in Q.norm(text, work, color).split("\n"))


def run_one(label, exe, args):
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn in scenarios(s):
            fn()
            shots[name] = (s.cap(), s.cap(True))
            # 스크롤백까지(진단용): 화면 밖으로 밀려난 줄의 차례를 본다.
            open(f"{args.out}/{name}-{label}.hist", "w").write(P.tm("capture-pane", "-p", "-S", "-", "-t", s.target))
    finally:
        s.kill()
    return s, shots


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{P.ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{P.ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--out", default=f"{P.ROOT}/parity/out/tui-handoff" + ("-pre" if PRE else "") + (f"-idle-{IDLE}" if IDLE else ""))
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            env={**os.environ, "TUI_MOCK_REAL_USAGE": "0" if PRE else "1"})
    time.sleep(0.5)
    try:
        so, o = run_one("orig", args.orig, args)
        sg, g = run_one("gjcn", args.gjcn, args)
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
        ot, gt = Q.bottom_align(ot, gt)
        oc, gc = Q.bottom_align(oc, gc)
        # 맨 윗줄 머리의 배경 SGR은 화면 밖으로 밀려난 줄에서 이어진 상태다. 상태줄 위 빈 줄 수(원본 대 원본도 갈린다,
        # `tui_queue_probe.norm`)에 따라 어느 줄이 맨 위가 되는지가 바뀌므로 지운다.
        oc, gc = (re.sub(r"^(\x1b\[(?:48;[0-9;]+|49)m)+", "", x) for x in (oc, gc))
        open(f"{args.out}/{name}-orig.txt", "w").write(o[name][0]); open(f"{args.out}/{name}-gjcn.txt", "w").write(g[name][0])
        open(f"{args.out}/{name}-orig.ansi", "w").write(o[name][1]); open(f"{args.out}/{name}-gjcn.ansi", "w").write(g[name][1])
        ok = ot == gt and oc == gc
        same_n += ok
        print(f"[{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'}")
        if ot != gt:
            ol, gl = ot.split("\n"), gt.split("\n")
            for i in range(max(len(ol), len(gl))):
                a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                if a != b:
                    print(f"   {i + 1:>3} 원본 | {a}\n       재구현| {b}")
        elif oc != gc:
            ol, gl = oc.split("\n"), gc.split("\n")
            for i in range(max(len(ol), len(gl))):
                a, b = ol[i] if i < len(ol) else "(없음)", gl[i] if i < len(gl) else "(없음)"
                if a != b:
                    print(f"   {i + 1:>3} 원본(색) | {a!r}\n       재구현(색)| {b!r}")
    print(f"\n요약: {same_n}/{n}")


if __name__ == "__main__":
    main()
