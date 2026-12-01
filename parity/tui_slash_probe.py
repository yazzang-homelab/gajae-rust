#!/usr/bin/env python3
"""슬래시 명령 대조 탐침(179): 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 명령마다 화면(글+색)과 부작용(세션 파일 엔트리·
설정 파일 키·내보낸 파일)을 견주고 일치 수를 낸다.

사용법: tui_slash_probe.py [--orig 경로] [--gjcn 경로] [--only 이름,이름]
격리된 HOME(`/tmp/tui-probe-*`)과 모의 서버(`tui_mock.py`)를 쓴다. 운영 `/root/.gjc`는 건드리지 않는다.

정규화(환경 차이만 지운다): 환영 상자·입력창 상자·상태줄·버전 표지, 세션 파일 경로·세션 id, 내보낸 파일 이름의 시각·id, 줄 끝 공백.
견주지 않는 것(재구현에 없음, 보고서에 적음): `/session`의 `Session Memory` 구역.
"""
import argparse, glob, json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KEYS = {"ENTER": "Enter", "ESC": "Escape", "DOWN": "Down", "UP": "Up", "TAB": "Tab"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")

# (이름, 단계들). 단계: `T:글`=입력만(한꺼번에), `TS:글`=한 글자씩 입력, `K:키,키`=키, `S:`=화면 잡기, `W:초`=기다림, 그 밖의 글=입력 후 엔터.
SCENARIOS = [
    ("session", ["hello", "W:3", "T:/session info", "K:ENTER", "S:"]),
    ("clear", ["hello", "W:3", "T:/clear", "K:ENTER,ENTER", "S:"]),
    ("new", ["hello", "W:3", "T:/new", "K:ENTER,ENTER", "S:", "hello", "W:3", "S:"]),
    ("drop", ["hello", "W:3", "T:/drop", "K:ENTER,ENTER", "W:1", "S:"]),
    ("drop-empty", ["T:/drop", "K:ENTER,ENTER", "W:1", "S:"]),
    ("fork", ["hello", "W:3", "second", "W:3", "T:/fork", "K:ENTER,ENTER", "S:", "K:UP", "S:", "K:ENTER", "W:2", "S:"]),
    ("fork-one", ["hello", "W:3", "T:/fork", "K:ENTER,ENTER", "S:", "K:ENTER", "W:2", "S:"]),
    ("two-turns", ["hello", "W:3", "second", "W:3", "S:"]),
    ("session-delete", ["hello", "W:3", "T:/session delete", "K:ENTER,ENTER", "S:", "K:ENTER", "W:2", "S:", "K:ESCAPE", "S:"]),
    ("session-delete-no", ["hello", "W:3", "T:/session delete", "K:ENTER,ENTER", "K:DOWN", "K:ENTER", "W:1", "S:"]),
    ("session-delete-empty", ["T:/session delete", "K:ENTER,ENTER", "W:1", "S:"]),
    ("progress", ["T:/progress", "K:ENTER,ENTER", "W:1", "S:"]),
    ("fork-cancel", ["hello", "W:3", "T:/fork", "K:ENTER,ENTER", "S:", "K:ESCAPE", "S:"]),
    ("fork-empty", ["T:/fork", "K:ENTER,ENTER", "W:1", "S:"]),
    ("help", ["T:/help", "K:ENTER", "S:"]),
    ("hotkeys", ["T:/hotkeys", "K:ENTER", "S:"]),
    ("copy", ["hello", "W:3", "T:/copy", "K:ENTER", "S:", "T:/copy x", "K:ENTER", "S:"]),
    ("export", ["hello", "W:3", "T:/export", "K:ENTER", "S:", "T:/export copy", "K:ENTER", "S:"]),
    ("compact", ["hello", "W:3", "T:/compact", "K:ENTER", "S:"]),
    ("move", ["hello", "W:3", "T:/move " + "/tmp/tui-probe-slash-dir", "K:ENTER", "S:", "T:/move /nonexist", "K:ENTER", "S:", "T:/move", "K:ENTER", "S:"]),
    ("rename", ["hello", "W:3", "T:/rename 새 제목", "K:ENTER", "S:"]),
    ("effort-session", ["hello", "W:3", "T:/effort", "K:ENTER", "S:", "K:ENTER", "S:", "K:ENTER", "S:"]),
    ("effort-default", ["hello", "W:3", "T:/effort", "K:ENTER", "K:ENTER", "K:DOWN", "K:ENTER", "S:"]),
    # 나머지 슬래시 명령(184): 화면과 클립보드·세션 파일 부작용.
    ("changelog", ["T:/changelog", "K:ENTER", "S:", "TS:/changelog x", "K:ENTER", "S:"]),
    ("jobs", ["T:/jobs", "K:ENTER", "S:"]),
    ("tools", ["T:/tools", "K:ENTER", "S:"]),
    ("dump", ["hello", "W:3", "T:/dump", "K:ENTER", "S:"]),
    ("retry-none", ["T:/retry", "K:ENTER", "S:", "hello", "W:3", "T:/retry", "K:ENTER", "S:"]),
    ("retry-error", ["오류내기", "W:3", "S:", "T:/retry", "K:ENTER", "W:3", "S:"]),
    ("theme", ["T:/theme", "K:ENTER", "S:", "K:DOWN", "S:", "K:ENTER", "S:"]),
    # /settings(184): 탭 막대 아래 목록·하위 메뉴·글 입력·값 쓰기. 외형 탭 전체 목록은 원본에만 있는 맞춤 편집기 행 때문에 검색으로 좁혀서 견준다.
    ("settings-tabs", ["T:/settings", "K:ENTER", "W:2", "K:TAB", "S:", "K:TAB,TAB", "S:", "K:ESC", "S:"]),
    ("settings-toggle", ["T:/settings", "K:ENTER", "W:2", "K:TAB", "T:Hide Thinking", "K:ENTER", "S:", "K:ESC,ESC", "S:"]),
    ("settings-submenu", ["T:/settings", "K:ENTER", "W:2", "K:TAB", "T:Service Tier", "K:ENTER", "S:", "K:DOWN", "S:", "K:ENTER", "S:"]),
    ("settings-text", ["T:/settings", "K:ENTER", "W:2", "K:TAB,TAB,TAB", "T:Handoff Prompt", "K:ENTER", "T:abc", "S:", "K:ENTER", "S:"]),
    ("settings-language", ["T:/settings", "K:ENTER", "W:2", "T:Language", "K:ENTER", "S:", "K:DOWN", "K:ENTER", "S:"]),
    ("settings-theme", ["T:/settings", "K:ENTER", "W:2", "T:Dark", "K:ENTER", "S:", "K:DOWN", "S:", "K:ENTER", "S:"]),
    ("settings-compaction", ["T:/settings", "K:ENTER", "W:2", "K:TAB,TAB,TAB", "T:Auto-Compact", "K:ENTER", "S:", "K:ESC,ESC", "S:"]),
    ("language", ["T:/language", "K:ENTER", "S:", "T:/language ko", "K:ENTER", "S:", "T:/language xx", "K:ENTER", "S:", "T:/language", "K:ENTER", "S:"]),
    # 2026-11-24 /star·/unstar(updateSessionStar): 상태 줄 문구·세션 header_patch
    ("star", ["hello", "W:3", "T:/star", "K:ENTER,ENTER", "W:1", "S:", "T:/star", "K:ENTER,ENTER", "W:1", "S:", "T:/unstar", "K:ENTER,ENTER", "W:1", "S:", "T:/unstar", "K:ENTER,ENTER", "W:1", "S:"]),
    ("star-args", ["T:/star now", "K:ENTER,ENTER", "W:1", "S:"]),
    ("star-empty", ["T:/unstar", "K:ENTER,ENTER", "W:1", "S:", "T:/star", "K:ENTER,ENTER", "W:1", "S:"]),
    # 2026-11-24 /handoff(handleHandoffCommand·AgentSession.handoff): 메시지 없음 경고·생성 요청·새 세션(parentSession·handoff custom_message)
    ("handoff-empty", ["T:/handoff", "K:ENTER,ENTER", "W:1", "S:"]),
    ("handoff", ["hello", "W:3", "T:/handoff", "K:ENTER,ENTER", "W:4", "S:", "second", "W:3", "S:"]),
    ("handoff-focus", ["hello", "W:3", "T:/handoff 테스트 위주로", "K:ENTER", "W:4", "S:"]),
    # 2026-11-24 /compact <지침>: 요약 요청 끝의 Additional focus
    ("compact-focus", ["hello", "W:3", "second", "W:3", "T:/compact 테스트 위주로", "K:ENTER", "W:5", "S:"]),
]


def run(label, exe, steps, log=None):
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    if log and os.path.exists(log):
        os.remove(log)
    mock = subprocess.Popen([sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)] + ([log] if log else []), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    s = P.Session(label, exe, 110, 60)
    P.tm("set-option", "-g", "set-clipboard", "on")
    caps = []
    clip = ""
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
            elif step.startswith("TS:"):
                # 사람처럼 한 글자씩 친다: 한꺼번에 들어오면 원본은 비동기 자동완성 결과를 버려(입력 위치가 바뀜) 목록이 안 뜬다.
                for ch in step[3:]:
                    s.text(ch)
                    time.sleep(0.15)
                time.sleep(0.5)
            elif step.startswith("T:"):
                s.text(step[2:])
                time.sleep(0.5)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step.startswith("S:"):
                caps.append(s.cap(True))
            else:
                s.text(step)
                time.sleep(0.4)
                s.keys("Enter")
                s.settle(1.2)
        clip = P.tm("show-buffer")
        s.keys("C-c")
        time.sleep(0.15)
        s.keys("C-c")
        for _ in range(60):
            if not s.alive():
                break
            time.sleep(0.1)
    finally:
        s.kill()
        mock.kill()
    eff = side_effects(s)
    if log:
        # 모의 서버가 받은 요청(핸드오프 장면만): 마지막 사용자 말·역할 순서·도구 수·tool_choice·시스템 프롬프트 머리.
        reqs = []
        for line in open(log) if os.path.exists(log) else []:
            r = json.loads(line)
            if r.get("kind") == "title":
                continue
            reqs.append((r.get("said", "").replace(s.work, "<work>")[-120:], r.get("roles"), len(r.get("tools") or []), r.get("tool_choice"), r.get("system")))
        eff["requests"] = reqs
    if clip.strip():
        # 클립보드(OSC 52이 tmux 버퍼에 닿은 글): 환경 차이(작업·홈 폴더, 시각, id)만 지운다.
        text = clip.replace(s.work, "<work>").replace(s.home, "<home>")
        text = re.sub(r"/tmp/tui-probe-[a-z0-9]+(-[a-z]+)?", "<probe>", text)
        text = re.sub(r"\d{4}-\d\d-\d\d(T| )[\d:.-]+Z?", "<time>", text)
        text = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", text)
        # `Available Tools`의 `Parameters:` 블록은 견주지 않는다: 원본은 zod 스키마 객체의 내부 속성(def·shape·parse 등)을 그대로 XML로 찍는다.
        lines, skipping = [], False
        for l in text.split("\n"):
            if l == "</tool>":
                skipping = False
            if not skipping:
                lines.append(l)
            if l == "Parameters:":
                skipping = True
        eff["clipboard"] = lines
    return caps, eff


def side_effects(s):
    out = {"entries": [], "config": [], "files": []}
    for f in sorted(glob.glob(s.home + "/agent/sessions/*/*.jsonl")):
        for line in open(f):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            t = e.get("type")
            if t == "header_patch":
                out["entries"].append(("header_patch", json.dumps(e.get("patch"), ensure_ascii=False, sort_keys=True)))
            elif t == "thinking_level_change":
                out["entries"].append((t, e.get("thinkingLevel"), e.get("operatorIntent")))
            elif t in ("context_clear", "compaction"):
                out["entries"].append((t,))
            elif t == "service_tier_change":
                out["entries"].append((t, e.get("serviceTier")))
            elif t == "custom_message":
                c = e.get("content")
                out["entries"].append((t, e.get("customType"), e.get("display"), e.get("attribution"), c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)))
            elif t == "session":
                # 부모 세션은 경로인지(.jsonl) 여부만 남긴다(경로·id는 실행마다 다르다).
                parent = e.get("parentSession")
                out["entries"].append((t, e.get("cwd", "").replace(s.work, "<work>")) + (("parent:" + ("file" if str(parent).endswith(".jsonl") else "id"),) if parent else ()))
    out["config"] = [l.rstrip() for l in open(s.home + "/agent/config.yml") if l.strip() and not l.startswith(("configSchemaVersion", "lastChangelogVersion"))]
    out["config"] = [re.sub(r"^(\S+): $", r"\1:", l) for l in out["config"]]
    out["files"] = sorted(re.sub(r"\d{4}-\d\d-\d\dT[\d-]+Z_[0-9a-f-]+", "<id>", os.path.basename(f)) for f in glob.glob(s.work + "/*.html") + glob.glob("/tmp/tui-probe-slash-dir/*"))
    return out


def collapse_tabs(lines):
    """설정 선택기 탭 막대: 원본에만 있는 탭(알림·플러그인·번들)과 줄바꿈 차이를 지우고 활성 탭 글자만 남긴다."""
    out, i = [], 0
    while i < len(lines):
        plain = ANSI.sub("", lines[i])
        if re.match(r"(Settings|설정|设置|設定):", plain):
            chunk = []
            while i < len(lines):
                chunk.append(lines[i])
                if re.search(r"\((tab to cycle|Tab 키로 전환|按 Tab 切换|Tabで切り替え)\)", ANSI.sub("", lines[i])):
                    i += 1
                    break
                i += 1
            joined = " ".join(chunk)
            m = re.search(r"\x1b\[48;[0-9;]+m([^\x1b]*)", joined)
            out.append("<탭 막대 활성: %s>" % (m.group(1).strip() if m else "?"))
            continue
        out.append(lines[i])
        i += 1
    return out


def norm(cap):
    keep = []
    for l in cap.split("\n"):
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        if re.search(r"/home/agent/sessions/|^\s*\d-\d\d-\d\dT|ID: ", plain) or plain.strip().startswith(("Session Memory", "Cold Retirement", "Hot Resident", "Metadata Resident", "Allocated Caches", "Reserved Budget", "Sidecar Files", "Budget Accounted")):
            continue
        # 줄 머리의 배경 기본값 복원(`ESC[49m`)은 화면을 다시 그린 경로(대화 재구성) 뒤에 원본만 덧붙이는 무효 SGR이다.
        l = re.sub(r"^\x1b\[49m", "", l)
        l = re.sub(r"raw-http-request=\S+", "raw-http-request=<path>", l)
        # 덤프 파일 이름의 난수 길이가 실행마다 달라 줄바꿈된 꼬리(`son`·`json` 등)가 생기기도 한다: 그 꼬리 줄은 버린다.
        if keep and "raw-http-request=<path>" in ANSI.sub("", keep[-1]) and re.fullmatch(r"\s*\S{1,8}", plain):
            continue
        l = re.sub(r"gjc-session-\d{4}-\d\d-\d\dT[\d-]+Z_[0-9a-f-]+", "gjc-session-<id>", l)
        keep.append(l.rstrip())
    while keep and not ANSI.sub("", keep[-1]).strip():
        keep.pop()
    return collapse_tabs([l for l in keep if ANSI.sub("", l).strip()])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    os.makedirs("/tmp/tui-probe-slash-dir", exist_ok=True)
    total = good = 0
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        log = "/tmp/tui-probe-slash-mock.jsonl" if name.startswith(("handoff", "compact-focus")) else None
        oc, oe = run("orig", a.orig, steps, log)
        rc, re_ = run("rust", a.gjcn, steps, log)
        screens = [(norm(x) == norm(y)) for x, y in zip(oc, rc)]
        effects = [k for k in oe if oe[k] == re_[k]]
        bad = [k for k in oe if oe[k] != re_[k]]
        total += len(screens) + len(oe)
        good += sum(screens) + len(effects)
        print(f"{name}: 화면 {sum(screens)}/{len(screens)} 부작용 {len(effects)}/{len(oe)}" + (f"  불일치 부작용: {bad}" if bad else ""))
        for i, ok in enumerate(screens):
            if not ok:
                import difflib
                d = [l for l in difflib.unified_diff(norm(oc[i]), norm(rc[i]), lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
                print("    [화면", i, "]")
                for l in d[:12]:
                    print("   ", repr(l[:150]))
        for k in bad:
            print("   ", k, "orig:", oe[k], "rust:", re_[k])
    print(f"합계 일치 {good}/{total}")


if __name__ == "__main__":
    main()
