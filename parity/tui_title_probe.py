#!/usr/bin/env python3
"""세션 제목 자동 생성 대조 탐침(182): 원본(gjc)과 재구현(gjcn)에 같은 첫 프롬프트를 넣고, 모의 서버가 받은 제목 요청(모델·시스템
프롬프트·사용자 말·도구·tool_choice·출력 한도)과 세션 파일(헤더 title·titleSource·header_patch·엔트리 차례)을 견준다.

사용법: tui_title_probe.py [--orig 경로] [--gjcn 경로] [--first 글] [--then 글] [--out 폴더]
`--then`은 첫 프롬프트 뒤에 한 번 더 넣을 글(예: `/rename`). 격리된 HOME(`/tmp/tui-probe-*`)과 모의 서버(`tui_mock.py`, 기록 파일
`<out>/title-mock-<이름>.jsonl`)를 쓴다. 환경 변수 TUI_PROBE_SOCK·TUI_PROBE_PORT로 다른 탐침과 자리를 가른다.
"""
import argparse, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = P.ROOT


def run(label, exe, first, then, out):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    log = f"{out}/title-mock-{label}.jsonl"
    open(log, "w").close()
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT), log], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = P.Session(label, exe, 110, 40)
    shots = {}
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        shots["before"] = s.cap(True)
        s.text(first)
        s.keys("Enter")
        s.wait_for("모의 모델", 15)
        s.settle(2.0)
        shots["after"] = s.cap(True)
        if then is not None:
            s.text(then)
            s.keys("Enter")
            s.settle(2.0)
            shots["then"] = s.cap(True)
        s.keys("C-c")
        time.sleep(0.15)
        s.keys("C-c")
        for _ in range(40):
            if not s.alive():
                break
            time.sleep(0.1)
    finally:
        s.kill()
        mock.kill()
    requests = [json.loads(l) for l in open(log) if l.strip()]
    files = []
    for f in sorted(glob.glob(s.home + "/agent/sessions/*/*.jsonl")):
        rows = []
        for line in open(f):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            t = e.get("type")
            if t == "session":
                rows.append(("session", e.get("title"), e.get("titleSource")))
            elif t == "header_patch":
                rows.append(("header_patch", json.dumps(e.get("patch"), ensure_ascii=False, sort_keys=True)))
            elif t == "message":
                rows.append(("message", e["message"]["role"]))
            else:
                rows.append((t,))
        files.append(rows)
    return s, shots, requests, files


def env_norm(text):
    """환경 차이(버전 표지·구분선 길이)만 지운다."""
    text = re.sub(r"v\d+\.\d+\.\d+", "vX", text)
    return re.sub(r"─{4,}", "────", text)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--first", default="안녕")
    ap.add_argument("--then", default=None)
    ap.add_argument("--out", default=os.path.join(ROOT, "parity/out/tui"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    so, o_shots, o_req, o_files = run("orig", a.orig, a.first, a.then, a.out)
    sg, g_shots, g_req, g_files = run("gjcn", a.gjcn, a.first, a.then, a.out)
    ok = total = 0
    for name, x, y in [("제목 요청", o_req, g_req), ("세션 파일", o_files, g_files)]:
        total += 1
        same = x == y
        ok += same
        print(f"{name}: {'일치' if same else '다름'}")
        if not same:
            for i in range(max(len(x), len(y))):
                xi = x[i] if i < len(x) else None
                yi = y[i] if i < len(y) else None
                if xi != yi:
                    keys = sorted(set(xi or {}) | set(yi or {})) if isinstance(xi, dict) or isinstance(yi, dict) else [None]
                    for k in keys:
                        xv, yv = (xi or {}).get(k) if k else xi, (yi or {}).get(k) if k else yi
                        if xv != yv:
                            print(f"  [{i}].{k} 원본  : {json.dumps(xv, ensure_ascii=False)[:600]}")
                            print(f"  [{i}].{k} 재구현: {json.dumps(yv, ensure_ascii=False)[:600]}")
    for step in o_shots:
        total += 1
        x = env_norm(P.normalize(o_shots[step], so.work, True))
        y = env_norm(P.normalize(g_shots[step], sg.work, True))
        same = x == y
        ok += same
        print(f"화면(색 포함) {step}: {'일치' if same else '다름'}")
        if not same:
            xl, yl = x.split("\n"), y.split("\n")
            for i in range(max(len(xl), len(yl))):
                if (xl[i] if i < len(xl) else None) != (yl[i] if i < len(yl) else None):
                    print(f"   {i + 1:>3} 원본  | {repr(xl[i]) if i < len(xl) else '(없음)'}")
                    print(f"       재구현| {repr(yl[i]) if i < len(yl) else '(없음)'}")
    print(f"합계 {ok}/{total}")


if __name__ == "__main__":
    main()
