#!/usr/bin/env python3
"""트리 이동의 가지 요약(`branchSummary.enabled`)을 원본과 재구현에서 같은 키로 돌려 화면·세션 엔트리·요약 요청을 견준다.

흐름(`--flow`):
  summarize: 두 번 묻고 /tree에서 첫 답으로 올라가 "Summarize"를 고른다 → 요약 엔트리와 요약 요청 본문까지 견준다.
  cancel:    /tree에서 고른 뒤 묻는 상자를 Esc(트리로 돌아감), 다시 골라 "Summarize with custom prompt"의 입력창을 Esc(다시 물음),
             "No summary"로 옮긴다.
  custom:    "Summarize with custom prompt"에 지시를 써서 Ctrl+Enter(CSI-u `ESC[13;5u`, tmux `C-Enter`는 구별되지 않는다)로 낸다.
  abort:     두 번째 질문에 '느린'을 넣어 요약 응답을 늦추고, 요약 중 Esc로 취소한다(트리가 다시 열린다).
  treeesc:   트리에서 지금 leaf를 골라("Already at this point") 묻지 않고 닫은 뒤 다시 묻는다.
  askesc:    묻는 상자를 Esc해 다시 연 트리에서 지금 leaf를 고른 뒤 다시 묻는다.
실행: TUI_PROBE_SOCK=… TUI_PROBE_PORT=… python3 -B parity/tui_branch_probe.py [--flow summarize] [--orig …] [--gjcn …] [--out …]
"""
import argparse, glob, json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def flow(s, name):
    second = "느린 beta second question" if name == "abort" else "beta second question"
    def sub(text):
        def f():
            s.text(text); time.sleep(0.2); s.keys("Enter")
            time.sleep(0.8)
            end = time.time() + 30
            while "Working" in s.cap() and time.time() < end:
                time.sleep(0.2)
            time.sleep(0.8)
        return f

    def keys(*k, wait=0.6):
        def f():
            s.keys(*k); time.sleep(wait)
        return f

    def until_gone(needle, timeout=30):
        def f():
            end = time.time() + timeout
            while needle in s.cap() and time.time() < end:
                time.sleep(0.2)
            time.sleep(0.8)
        return f

    head = [
        ("start", lambda: s.wait_for("Type your message", 40)),
        ("first", sub("alpha first question")),
        ("second", sub(second)),
        ("tree_open", sub("/tree")),
        ("tree_up", keys("Up", "Up")),
        ("tree_pick", keys("Enter")),
    ]
    if name == "summarize":
        return head + [
            ("ask_down", keys("Down")),
            ("ask_pick", keys("Enter", wait=0.3)),
            ("summarized", until_gone("Summarizing branch")),
        ]
    if name == "cancel":
        return head + [
            ("ask_esc", keys("Escape")),
            ("tree_again", keys("Up", "Up")),
            ("tree_again_pick", keys("Enter")),
            ("ask_custom", keys("Down", "Down")),
            ("editor", keys("Enter")),
            ("editor_typed", lambda: (s.text("짧게"), time.sleep(0.6))),
            ("editor_esc", keys("Escape")),
            ("no_summary", keys("Enter")),
        ]
    if name == "custom":
        return head + [
            ("ask_custom", keys("Down", "Down")),
            ("editor", keys("Enter")),
            ("editor_typed", lambda: (s.text("Only list the questions."), time.sleep(0.6))),
            ("editor_newline", keys("Enter")),
            ("editor_submit", keys(*CUSTOM_KEY, wait=0.3)),
            ("summarized", until_gone("Summarizing branch")),
        ]
    if name == "treeesc":
        # 트리를 열고 지금 leaf를 고른 뒤("Already at this point") 묻는다.
        return head[:4] + [("tree_enter", keys("Enter")), ("third", sub("gamma third question"))]
    if name == "askesc":
        # 묻는 상자를 Esc해 다시 연 트리에서 지금 leaf를 고른 뒤 묻는다.
        return head + [("ask_esc", keys("Escape")), ("tree_enter", keys("Enter")), ("third", sub("gamma third question"))]
    if name == "abort":
        return head + [
            ("ask_down", keys("Down")),
            ("summarizing", keys("Enter", wait=1.5)),
            ("abort_esc", keys("Escape", wait=1.0)),
            ("tree_esc", keys("Escape")),
        ]
    raise SystemExit(f"모르는 흐름: {name}")


CUSTOM_KEY = ["-H", "1b", "5b", "31", "33", "3b", "35", "75"]


def session_entries(home):
    files = sorted(glob.glob(f"{home}/**/sessions/**/*.jsonl", recursive=True))
    if not files:
        return []
    out = []
    for line in open(files[-1]):
        line = line.strip()
        if line:
            out.append(json.loads(line))
    return out


def shape(entries):
    """id·시각을 지우고 부모를 엔트리 순번으로 바꾼다(세션 헤더는 뺀다)."""
    idx = {e.get("id"): i for i, e in enumerate(entries) if e.get("id")}
    out = []
    for e in entries:
        if e.get("type") == "session":
            continue
        e = dict(e)
        for k in ("id", "timestamp"):
            e.pop(k, None)
        if "parentId" in e:
            e["parentId"] = idx.get(e["parentId"], e["parentId"])
        if e.get("type") == "branch_summary" and "fromId" in e:
            e["fromId"] = idx.get(e["fromId"], e["fromId"])
        if e.get("type") == "message":
            m = dict(e["message"])
            for k in ("timestamp", "usage", "responseId", "duration", "ttft", "timings"):
                m.pop(k, None)
            if isinstance(m.get("promptPrefix"), dict):
                # 해시는 시스템 프롬프트(작업 폴더 경로가 든다)에 매인다.
                m["promptPrefix"] = {**m["promptPrefix"], "hash": "<hash>"}
            e["message"] = m
        # 키 순서까지 견준다(원본은 엔트리를 만든 순서대로 적는다).
        out.append(json.dumps(e, ensure_ascii=False))
    return out


def summary_requests(dump_lines):
    """요약 요청(`<conversation>`으로 여는 사용자 글)만 고른다."""
    out = []
    for req in dump_lines:
        msgs = req.get("messages") or []
        users = [m for m in msgs if m.get("role") == "user"]
        text = json.dumps(users[-1].get("content"), ensure_ascii=False) if users else ""
        if "<conversation>" in text:
            r = dict(req)
            out.append(json.dumps(r, ensure_ascii=False, sort_keys=True, indent=1))
    return out


def run_one(label, exe, args, dump):
    open(dump, "w").close()
    s = P.Session(label, exe, args.cols, args.rows)
    shots = {}
    try:
        for name, fn in flow(s, args.flow):
            fn(); s.settle(1.0)
            shots[name] = (s.cap(), s.cap(True))
    finally:
        s.kill()
    reqs = [json.loads(l) for l in open(dump) if l.strip()]
    shutil.copy(dump, dump.replace(".jsonl", f"-{label}.jsonl"))
    return s, shots, session_entries(s.home), reqs


def main():
    global CUSTOM_KEY
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=f"{ROOT}/.orig/gjc-0.20.0")
    ap.add_argument("--gjcn", default=f"{ROOT}/gjcn/target/debug/gjcn")
    ap.add_argument("--cols", type=int, default=100)
    ap.add_argument("--rows", type=int, default=30)
    ap.add_argument("--flow", default="summarize", choices=["summarize", "cancel", "custom", "abort", "treeesc", "askesc"])
    ap.add_argument("--custom-key", default=",".join(CUSTOM_KEY))
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    CUSTOM_KEY = args.custom_key.split(",")
    out = args.out or f"{ROOT}/parity/out/tui-branch-{args.flow}"
    os.makedirs(out, exist_ok=True)
    P.SEED_CONFIG += "branchSummary:\n  enabled: true\n"
    dump = f"{out}/mock-dump.jsonl"
    os.environ["TUI_MOCK_DUMP"] = dump
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=os.environ)
    time.sleep(0.5)
    try:
        so, o, oe, oreq = run_one("orig", args.orig, args, dump)
        sg, g, ge, greq = run_one("gjcn", args.gjcn, args, dump)
    finally:
        mock.kill(); subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)

    def cut(text):
        lines = text.split("\n")
        for i, l in enumerate(lines):
            if P.ANSI.sub("", l).startswith(" ⬢ "):
                return "\n".join(lines[i:])
        return text

    tt = tc = 0
    for name in o:
        ot, oc = cut(P.normalize(o[name][0], so.work, False, True)), cut(P.normalize(o[name][1], so.work, True, True))
        gt, gc = cut(P.normalize(g[name][0], sg.work, False, True)), cut(P.normalize(g[name][1], sg.work, True, True))
        for tag, (a, b) in (("orig", o[name]), ("gjcn", g[name])):
            open(f"{out}/{name}-{tag}.txt", "w").write(a); open(f"{out}/{name}-{tag}.ansi", "w").write(b)
        ol, gl = ot.split("\n"), gt.split("\n")
        n = max(len(ol), len(gl))
        bad = [i for i in range(n) if (ol[i] if i < len(ol) else None) != (gl[i] if i < len(gl) else None)]
        tt += ot == gt; tc += oc == gc
        print(f"[{name}] 글 {'일치' if ot == gt else '다름'} · 색 {'일치' if oc == gc else '다름'} · 다른 줄 {len(bad)}/{n}")
        for i in bad[:8]:
            print(f"   {i + 1:>3} 원본 | {ol[i] if i < len(ol) else '(없음)'}\n       재구현| {gl[i] if i < len(gl) else '(없음)'}")
    os_, gs = shape(oe), shape(ge)
    open(f"{out}/session-orig.txt", "w").write("\n".join(os_)); open(f"{out}/session-gjcn.txt", "w").write("\n".join(gs))
    print(f"[session] {'일치' if os_ == gs else '다름'} ({len(os_)}/{len(gs)}개)")
    for i in range(max(len(os_), len(gs))):
        a = os_[i] if i < len(os_) else "(없음)"
        b = gs[i] if i < len(gs) else "(없음)"
        if a != b:
            print(f"   {i}: 원본 {a[:400]}\n      재구현 {b[:400]}")
    orq, grq = summary_requests(oreq), summary_requests(greq)
    open(f"{out}/summary-req-orig.json", "w").write("\n".join(orq)); open(f"{out}/summary-req-gjcn.json", "w").write("\n".join(grq))
    print(f"[summary_request] {'일치' if orq == grq else '다름'} ({len(orq)}/{len(grq)}개)")
    print(f"\n요약: 글 화면 {tt}/{len(o)} · 색 {tc}/{len(o)} · 세션 {'일치' if os_ == gs else '다름'} · 요약 요청 {'일치' if orq == grq else '다름'}")


if __name__ == "__main__":
    main()
