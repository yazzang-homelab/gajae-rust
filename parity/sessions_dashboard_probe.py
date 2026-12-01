"""`/sessions` 읽기 전용 세션 대시보드 대조(원본 gjc 0.20.0 ↔ gjcn).

격리 HOME의 `agent/sessions/` 아래에 세션 파일을 심고(수정 시각 고정) 같은 키를 보내 화면을 견준다.
실행: `tmux-sandbox python3 -B parity/sessions_dashboard_probe.py [--only a,b]`(gjcn-work.slice 안에서).
"""
import json, os, sys, time
from datetime import datetime, timezone

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as T

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
OPEN = ["T:/sessions", "K:ENTER", "W:1.5"]
BASE = 1767225600  # 2026-01-01T00:00:00Z


def iso(t):
    return datetime.fromtimestamp(t, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")


def session(sid, cwd, *, title=None, starred=None, messages=(), short_summary=None, pad=0):
    header = {"type": "session", "version": 5, "id": sid, "timestamp": iso(BASE), "cwd": cwd}
    if starred is not None:
        header["starredPatchVersion"] = 1
        header["starred"] = starred
    if title is not None:
        header["title"] = title
    lines = [header]
    parent = None
    for i, (role, text) in enumerate(messages):
        eid = f"e{i:07d}"
        msg = {"role": role, "content": [{"type": "text", "text": text}], "timestamp": BASE * 1000}
        lines.append({"type": "message", "id": eid, "parentId": parent, "timestamp": iso(BASE), "message": msg})
        parent = eid
    if short_summary:
        lines.append({"type": "compaction", "id": "c0000000", "parentId": parent, "timestamp": iso(BASE), "summary": "s", "shortSummary": short_summary, "firstKeptEntryId": parent, "tokensBefore": 1})
    for i in range(pad):
        eid = f"p{i:07d}"
        lines.append({"type": "message", "id": eid, "parentId": parent, "timestamp": iso(BASE), "message": {"role": "user", "content": [{"type": "text", "text": "채움 " + "x" * 120}], "timestamp": BASE * 1000}})
        parent = eid
    return "".join(json.dumps(l, ensure_ascii=False) + "\n" for l in lines)


def seed_basic(now):
    files, mtimes = {}, {}

    def put(dirname, sid, minute, content, presence=None):
        rel = f"home/agent/sessions/{dirname}/2026-01-01T00-00-00-000Z_{sid}.jsonl"
        files[rel] = content
        mtimes[rel] = BASE + minute * 60
        if presence is not None:
            files[rel + ".presence.json"] = presence

    put("proj-a", "aaaa0001", 1, session("aaaa0001", "/srv/proj-a", title="첫 세션  제목\n둘째 줄", messages=[("user", "안녕"), ("assistant", "반가워")]), json.dumps({"expiresAt": iso(now + 240)}))
    put("proj-a", "aaaa0002", 5, session("aaaa0002", "/srv/proj-a", messages=[("user", "제목 없는 세션의 첫 말"), ("assistant", "답")]), json.dumps({"expiresAt": iso(now - 60)}))
    put("proj-b", "bbbb0001", 3, session("bbbb0001", "/srv/proj  b", starred=True, title="별 표시", messages=[("user", "q")]))
    put("proj-b", "bbbb0002", 2, session("bbbb0002", "/srv/proj-b", messages=[("user", "요약 전")], short_summary="압축 요약 제목"), "{bad json")
    put("proj-c", "cccc0001", 4, session("cccc0001", "/srv/proj-c", title="큰 세션", messages=[("user", "시작")], pad=60), json.dumps({"expiresAt": iso(now + 3600)}))
    put("proj-c", "cccc0002", 6, session("cccc0002", "/srv/proj-c", starred=False, title="아주 " * 40 + "긴 제목"))
    return files, mtimes


def seed_many(now):
    files, mtimes = {}, {}
    for i in range(40):
        sid = f"dddd{i:04d}"
        rel = f"home/agent/sessions/proj-d/2026-01-01T00-00-00-000Z_{sid}.jsonl"
        files[rel] = session(sid, f"/srv/d/{i}", title=f"세션 {i}", messages=[("user", f"말 {i}")] * (i % 4))
        mtimes[rel] = BASE + i * 60
    return files, mtimes


SCENARIOS = [
    ("empty", None, OPEN + ["S:", "K:DOWN", "S:", "K:ESC", "S:"]),
    ("basic", seed_basic, OPEN + ["S:", "K:DOWN", "S:", "K:ESC", "S:", "T:/sessions", "K:ENTER", "W:1.5", "S:", "K:ESC", "S:"]),
    ("many", seed_many, OPEN + ["S:", "K:DOWN", "S:", "K:PageDown", "S:", "K:PageDown", "S:", "K:UP", "S:", "K:PageUp,PageUp", "S:", "K:ESC", "S:"]),
    # 창이 떠 있는 동안 다른 키는 편집기로 가지 않는다(원본은 처리하지 않는 키를 버린다).
    ("keys", seed_basic, OPEN + ["T:abc", "S:", "K:ENTER", "S:", "K:ESC", "S:"]),
]


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, seed, steps in SCENARIOS:
        if only and name not in only:
            continue
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            P.SEED_FILES, P.SEED_MTIMES = seed(time.time()) if seed else ({}, {})
            caps, _ = T.run(label, exe, steps)
            res[label] = [T.norm(c) for c in caps]
        report[name] = res
        same = 0
        for a, b in zip(res["orig"], res["rust"]):
            total += 1
            ok += a == b
            same += a == b
        print(f"{name}: 화면 {same}/{len(res['orig'])}")
    json.dump(report, open("/tmp/sessions-dashboard-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
