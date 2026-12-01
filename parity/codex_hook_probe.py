#!/usr/bin/env python3
"""`gjc codex-native-hook` 대조: 원본 0.20.0과 gjcn을 같은 경로(`/tmp/cnhp`)에서 차례로 돌려
stdout·stderr·종료 코드와 `<cwd>/.gjc`(세션 상태·감사·로그) 및 에이전트 폴더에 쓰인 파일을 비교한다.

다루는 경우: 빈 stdin, 깨진 JSON, 알 수 없는 이벤트, 평문 프롬프트, 질문 전용 프롬프트,
네 워크플로 스킬 활성화(`$deep-interview`·`$ralplan`·`$ultragoal`·`$autoresearch`·`$gjc:` 접두),
재활성화 충돌, 파이프라인 상류 제거, MCP 위임 흐름, 활성 ultragoal 문맥·BLOCK_ULTRAGOAL_COMPLETION,
Stop(상태 없음·활성 심화 면접/ralplan/ultragoal·모드 상태 없음·지운 뒤), 회복 진단, config.yml 반영,
세션 해석(env·자동 감지)과 신뢰된 GJC_SESSION_ID의 로그 파일.

정규화: ISO 시각→`<ts>`, uuid→`<uuid>`, sha256 hex→`<sha>`, `gjcn`→`gjc`.
상태 심기는 파이썬이 파일을 직접 쓴다(원본·gjcn 모두 같은 파일을 읽는다).
"""
import json, os, re, shutil, stat, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
BASE = "/tmp/cnhp"
HOME = f"{BASE}/home"
AGENT = f"{BASE}/agent"
CWD = f"{BASE}/proj"
TS = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
SHA = re.compile(r"\b[0-9a-f]{64}\b")


AMBIGUOUS = re.compile(r"ambiguous latest session among \[[^\]]*\]")


def norm(t):
    t = t.replace("gjcn", "gjc")
    t = UUID.sub("<uuid>", t)
    t = SHA.sub("<sha>", t)
    t = TS.sub("<ts>", t)
    # 세션 나열 순서는 readdir 순서를 따르므로 원본도 실행마다 뒤바뀐다: 정렬해 고정한다.
    def sort_ambiguous(m):
        inner = m.group(0)[len("ambiguous latest session among ["):-1]
        return "ambiguous latest session among [" + ", ".join(sorted(inner.split(", "))) + "]"
    t = AMBIGUOUS.sub(sort_ambiguous, t)
    return t


def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def sd(session, *parts):
    return os.path.join(CWD, ".gjc", f"_session-{session}", *parts)


def entry(skill, session, phase, active=True):
    return json.dumps({"skill": skill, "phase": phase, "active": active, "activated_at": "2026-01-01T00:00:00.000Z", "updated_at": "2026-01-01T00:00:00.000Z", "session_id": session, "source_state_revision": 1, "state_revision": 1})


def mode(skill, session, phase, active=True, extra=None):
    v = {"active": active, "version": 2, "current_phase": phase, "skill": skill, "cwd": CWD, "updated_at": "2026-01-01T00:00:00.000Z", "session_id": session}
    if extra:
        v.update(extra)
    return json.dumps(v)


def seed(session, skill, phase, active=True, extra=None):
    w(sd(session, "state", "active", f"{skill}.json"), entry(skill, session, phase, active))
    w(sd(session, "state", f"{skill}-state.json"), mode(skill, session, phase, active, extra))


def seed_ug_durable(session, goals):
    plan = {"version": 1, "brief": "b", "gjcGoalMode": "aggregate", "gjcObjective": "obj", "goals": goals, "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"}
    w(sd(session, "ultragoal", "goals.json"), json.dumps(plan))


def goal(gid, status="active"):
    return {"id": gid, "title": "t", "objective": "o", "status": status, "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"}


def ups(prompt, session=None, **kw):
    p = {"hook_event_name": "UserPromptSubmit", "prompt": prompt, "cwd": CWD}
    if session:
        p["session_id"] = session
    p.update(kw)
    return json.dumps(p)


def stop(session=None, **kw):
    p = {"hook_event_name": "Stop", "cwd": CWD}
    if session:
        p["session_id"] = session
    p.update(kw)
    return json.dumps(p)


# ── 사례 준비 ──

def seed_di_interviewing():
    seed("s-1", "deep-interview", "interviewing")


def seed_ralplan_planner():
    seed("s-1", "ralplan", "planner")


def seed_ug_active():
    seed("s-1", "ultragoal", "goal-planning")


def seed_ug_incomplete():
    seed("s-1", "ultragoal", "goal-planning")
    seed_ug_durable("s-1", [goal("G001")])


def seed_ug_blocked():
    seed("s-1", "ultragoal", "goal-planning")
    seed_ug_durable("s-1", [goal("G001", "blocked")])


def seed_autoresearch():
    seed("s-1", "autoresearch", "intake")


def seed_di_entry_only():
    w(sd("s-1", "state", "active", "deep-interview.json"), entry("deep-interview", "s-1", "interviewing"))


def seed_corrupt():
    w(sd("s-1", "state", "skill-active-state.json"), "{corrupt")
    w(sd("s-1", "state", "ultragoal-state.json"), "{corrupt")


def seed_config():
    w(f"{CWD}/.gjc/config.yml", "skills:\n  enabled: false\n  trustProjectSkills: false\n  customDirectories: [mine]\n  ignoredSkills: [bad]\ndisabledExtensions:\n  - skill:some\n")


def seed_agent_config():
    w(f"{AGENT}/config.yml", "skills:\n  enableClaudeUser: true\n")


def seed_dotenv_session():
    w(f"{CWD}/.env", "GJC_SESSION_ID=s-1\n")


def seed_activity():
    w(sd("s-9", ACTIVITY_NAME), json.dumps({"session_id": "s-9", "updated_at": "2026-01-01T00:00:00.000Z", "writer": "state-runtime"}))


ACTIVITY_NAME = ".session-activity.json"


def leak_session_file(text):
    """평문 누출 시험용 최소 세션 파일(원본 `loadEntriesFromFile`이 받는 헤더+message 항목)."""
    header = {"type": "session", "version": 3, "id": "sess-1", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": CWD}
    msg = {"type": "message", "id": "m1", "parentId": None, "timestamp": "2026-01-01T00:00:01.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": text}], "api": "anthropic", "provider": "anthropic", "model": "x", "stopReason": "stop", "timestamp": 0}}
    w(f"{BASE}/sess.jsonl", json.dumps(header) + "\n" + json.dumps(msg) + "\n")


LEAK_TEXT = "Here is my understanding.\n\nDoes this capture what you want before I crystallize the spec?\n\nOptions:\n- Yes, crystallize\n- Adjust wording\n- Missing scope\n"
LEAK_FINAL_TEXT = "# Final Specification\n\nEverything is done.\n"


def seed_leak(text=LEAK_TEXT):
    seed("s-1", "deep-interview", "interviewing")
    leak_session_file(text)

# (이름, 준비, [(stdin, 환경 추가)], 반복 횟수 아님)
CASES = [
    ("help", [], [("", {}, ["--help"])]),
    ("empty-stdin", [], [("", {}, [])]),
    ("malformed", [], [("{bad", {}, [])]),
    ("malformed-quote", [], [("{'single'}", {}, [])]),
    ("malformed-ident", [], [("nope", {}, [])]),
    ("empty-object", [], [("{}", {}, [])]),
    ("unknown-event", [], [(json.dumps({"hook_event_name": "Bogus", "cwd": CWD, "session_id": "s-1"}), {}, [])]),
    ("ups-plain", [], [(ups("hello there", "s-1"), {}, [])]),
    ("ups-no-session", [], [(ups("hello there"), {}, [])]),
    ("ups-env-session", [], [(ups("hello there"), {"GJC_SESSION_ID": "s-1"}, [])]),
    ("question-only", [], [(ups("what does X do?", "s-1"), {}, [])]),
    ("question-action", [], [(ups("why is it broken, fix it?", "s-1"), {}, [])]),
    ("bare-question", [], [(ups("?", "s-1"), {}, [])]),
    ("activate-ralplan", [], [(ups("please $ralplan this project", "s-1"), {}, [])]),
    ("activate-deep-interview", [], [(ups("start $deep-interview now", "s-1"), {}, [])]),
    ("activate-ultragoal", [], [(ups("$ultragoal big goal", "s-1"), {}, [])]),
    ("activate-autoresearch", [], [(ups("$autoresearch the topic", "s-1"), {}, [])]),
    ("activate-gjc-prefix", [], [(ups("use $gjc:ralplan now", "s-1"), {}, [])]),
    ("activate-thread-turn", [], [(ups("$ralplan x", "s-1", thread_id="th-1", turn_id="tu-1"), {}, [])]),
    ("reactivate-conflict", [], [(ups("$ralplan once", "s-1"), {}, []), (ups("$ralplan twice", "s-1"), {}, [])]),
    ("slash-no-activate", [], [(ups("/skill:ralplan do it", "s-1"), {}, [])]),
    ("explicit-foo-blocks", [], [(ups("use $foo only", "s-1"), {}, [])]),
    ("supersede", [], [(ups("$deep-interview a", "s-1"), {}, []), (ups("$ralplan b", "s-1"), {}, [])]),
    ("mcp-delegate", [], [(ups("run $gjc-mcp-delegate-flow for this", "s-1", thread_id="th-1"), {}, [])]),
    ("mcp-delegate-nosession", [], [(ups("run $gjc-mcp-delegate-flow for this"), {}, [])]),
    ("ups-ultragoal-active", [seed_ug_active], [(ups("continue working", "s-1"), {}, [])]),
    ("ups-ultragoal-block", [seed_ug_incomplete], [(ups("mark the goal complete", "s-1"), {}, [])]),
    ("ups-ultragoal-plain-with-durable", [seed_ug_incomplete], [(ups("continue please", "s-1"), {}, [])]),
    ("stop-empty", [], [(stop("s-1"), {}, [])]),
    ("stop-no-session", [], [(stop(), {}, [])]),
    ("stop-di-interviewing", [seed_di_interviewing], [(stop("s-1"), {}, [])]),
    ("stop-di-cleared", [seed_di_interviewing], [(stop("s-1"), {}, [])], {"preclear": ("deep-interview", "s-1")}),
    ("stop-ralplan", [seed_ralplan_planner], [(stop("s-1"), {}, [])]),
    ("stop-ultragoal-no-durable", [seed_ug_active], [(stop("s-1"), {}, [])]),
    ("stop-ultragoal-incomplete", [seed_ug_incomplete], [(stop("s-1"), {}, [])]),
    ("stop-ultragoal-blocked", [seed_ug_blocked], [(stop("s-1"), {}, [])]),
    ("stop-autoresearch", [seed_autoresearch], [(stop("s-1"), {}, [])]),
    ("stop-missing-mode", [seed_di_entry_only], [(stop("s-1"), {}, [])]),
    ("stop-handoff-phase-ralplan", [lambda: seed("s-1", "ralplan", "handoff")], [(stop("s-1"), {}, [])]),
    ("corrupt-recovery", [seed_corrupt], [(ups("hello", "s-1"), {}, [])]),
    ("config-skills", [seed_config], [(ups("$ralplan x", "s-1"), {}, [])]),
    ("config-agent", [seed_agent_config], [(ups("$ralplan x", "s-1"), {}, [])]),
    ("dotenv-untrusted", [seed_dotenv_session], [(ups("$ralplan x", "s-1"), {"GJC_SESSION_ID": "s-1"}, [])]),
    ("error-log-file", [], [(ups("$ralplan x", "s-1"), {"GJC_SESSION_ID": "s-trusted"}, [])], {"preseed_mode": ("ralplan", "s-1")}),
    ("activate-twice-env-log", [], [(ups("$ralplan x", "s-1"), {"GJC_SESSION_ID": "s-1"}, [])]),
    ("malformed-array", [], [("[", {}, [])]),
    ("malformed-colon", [], [('{"a":}', {}, [])]),
    ("malformed-trailing", [], [('{"a":1}xyz', {}, [])]),
    ("malformed-trailing-comma", [], [('{"a":1,}', {}, [])]),
    ("keyword-inside-word", [], [(ups("x$ralplan embedded", "s-1"), {}, [])]),
    ("keyword-uppercase", [], [(ups("$RALPLAN upper", "s-1"), {}, [])]),
    ("question-and-activation", [], [(ups("$ralplan what does X do?", "s-1"), {}, [])]),
    ("autodetect-session", [seed_activity], [(ups("$ralplan x"), {}, [])]),
    ("ambiguous-session", [], [(ups("hi"), {}, [])], {"two_sessions": True}),
    ("unsafe-env-session", [], [(ups("hi"), {"GJC_SESSION_ID": "../evil"}, [])]),
    ("unsafe-env-session-stop", [], [(stop(), {"GJC_SESSION_ID": "../evil"}, [])]),
    ("stop-thread-mismatch", [seed_di_interviewing], [(stop("s-1", thread_id="th-other"), {}, [])]),
    ("supersede-reverse", [], [(ups("$ralplan a", "s-1"), {}, []), (ups("$deep-interview b", "s-1"), {}, [])]),
    ("ups-di-active-no-context", [seed_di_interviewing], [(ups("continue", "s-1"), {}, [])]),
    ("stop-inactive-mode-entry", [lambda: seed("s-1", "deep-interview", "complete", active=False)], [(stop("s-1"), {}, [])]),
    ("stop-di-uncrystallized", [lambda: seed("s-1", "deep-interview", "complete")], [(stop("s-1"), {}, [])]),
    ("stop-di-crystallized", [lambda: (seed("s-1", "deep-interview", "complete", extra={"spec_path": "spec.md"}), w(f"{CWD}/spec.md", "# spec\n"))], [(stop("s-1"), {}, [])]),
    ("stop-di-abort-no-block", [lambda: seed("s-1", "deep-interview", "cancelled")], [(stop("s-1"), {}, [])]),
    ("stop-ug-stale-mode", [lambda: (seed("s-1", "ultragoal", "complete"), seed_ug_durable("s-1", [goal("G001")]))], [(stop("s-1"), {}, [])]),
    ("stop-ug-perstory-incomplete", [lambda: (seed("s-1", "ultragoal", "active"), seed_ug_durable("s-1", [goal("G001")]), w(sd("s-1", "ultragoal", "goals.json"), json.dumps({"version": 1, "brief": "b", "gjcGoalMode": "per-story", "gjcObjective": "obj", "goals": [goal("G001"), goal("G002")], "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:05:00.000Z"})))], [(stop("s-1"), {}, [])]),
    ("stop-ug-review-blocked", [lambda: (seed("s-1", "ultragoal", "active"), seed_ug_durable("s-1", [goal("G001", "review_blocked")]))], [(stop("s-1"), {}, [])]),
    ("stop-slug-phase", [lambda: seed("s-1", "autoresearch", "Post-Interview X")], [(stop("s-1"), {}, [])]),
    ("encoded-session", [], [(ups("$ralplan x", "s.1"), {}, [])]),
    ("unicode-session", [], [(ups("$ralplan x", "세션"), {}, [])]),
    ("ups-ug-bypass-verified", [seed_ug_active], [(ups("goal complete now", "s-1"), {}, [])]),
    ("stop-di-plaintext-leak", [seed_leak], [(stop("s-1", session_file=f"{BASE}/sess.jsonl"), {}, [])]),
    ("stop-di-plaintext-final", [lambda: seed_leak(LEAK_FINAL_TEXT)], [(stop("s-1", session_file=f"{BASE}/sess.jsonl"), {}, [])]),
    ("stop-di-leak-no-file", [seed_di_interviewing], [(stop("s-1", session_file=f"{BASE}/missing.jsonl"), {}, [])]),
    ("array-payload", [], [("[1,2]", {}, [])]),
    ("string-payload", [], [('"text"', {}, [])]),
    ("reactivate-corrupt-mode", [], [(ups("$ralplan once", "s-1"), {}, [])], {"preseed_mode_corrupt": ("ralplan", "s-1")}),
]


def canonical(v):
    if isinstance(v, dict):
        return "{" + ",".join(json.dumps(k) + ":" + canonical(v[k]) for k in sorted(v.keys())) + "}"
    if isinstance(v, list):
        return "[" + ",".join(canonical(x) for x in v) + "]"
    return json.dumps(v, separators=(",", ":"))


def validate_hashes(text):
    """모드 상태 파일의 receipt.content_sha256을 원본 알고리즘으로 다시 계산해 `<hashok>`/`<hashbad>`로 바꾼다.
    (정규화가 sha256을 지우므로, 해시 계산 자체의 어긋남은 이렇게 따로 잡는다.)"""
    import hashlib
    try:
        data = json.loads(text)
    except Exception:
        return text
    receipt = data.get("receipt") if isinstance(data, dict) else None
    sha = receipt.get("content_sha256") if isinstance(receipt, dict) else None
    if not isinstance(sha, dict) or "value" not in sha:
        return text
    copy = json.loads(json.dumps(data))
    del copy["receipt"]["content_sha256"]
    digest = hashlib.sha256(canonical(copy).encode()).hexdigest()
    return text.replace(sha["value"], "<hashok>" if digest == sha["value"] else "<hashbad>")


def snapshot():
    out = {}
    for top in (CWD, AGENT, f"{HOME}/.codex"):
        if not os.path.exists(top):
            continue
        for base, dirs, files in os.walk(top):
            for name in sorted(dirs + files):
                p = os.path.join(base, name)
                if os.path.islink(p):
                    continue
                st = os.lstat(p)
                key = norm(os.path.relpath(p, BASE))
                if stat.S_ISDIR(st.st_mode):
                    out[key] = f"dir {oct(st.st_mode & 0o777)}"
                else:
                    out[key] = f"file {oct(st.st_mode & 0o777)}\n" + norm(validate_hashes(open(p, errors="replace").read()))
    return out


def run(exe, setups, runs, native, extra_case):
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(HOME)
    os.makedirs(AGENT)
    os.makedirs(CWD)
    for s in setups:
        s()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_"))}
    env.update(HOME=HOME, GJC_CODING_AGENT_DIR=AGENT, CI="1", GJC_NOTIFY="off", TERM="dumb", NO_COLOR="1")
    if native:
        os.makedirs(f"{HOME}/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", f"{HOME}/.gjc/natives")
    # 사례별 추가 준비: 미리 심는 모드 상태(충돌 유도) 또는 clear.
    if extra_case.get("preseed_mode"):
        skill, session = extra_case["preseed_mode"]
        w(sd(session, "state", f"{skill}-state.json"), json.dumps({"active": True, "current_phase": "planner", "skill": skill, "session_id": session, "state_revision": 1}))
    if extra_case.get("preseed_mode_corrupt"):
        skill, session = extra_case["preseed_mode_corrupt"]
        w(sd(session, "state", f"{skill}-state.json"), "{not valid json")
    if extra_case.get("two_sessions"):
        for s9 in ("s-a", "s-b"):
            w(sd(s9, ACTIVITY_NAME), json.dumps({"session_id": s9, "updated_at": "2026-01-01T00:00:00.000Z", "writer": "state-runtime"}))
    if extra_case.get("preclear"):
        skill, session = extra_case["preclear"]
        modep = sd(session, "state", f"{skill}-state.json")
        v = json.load(open(modep))
        v["active"] = False
        v["current_phase"] = "complete"
        w(modep, json.dumps(v))
        ent = sd(session, "state", "active", f"{skill}.json")
        if os.path.exists(ent):
            os.unlink(ent)
    outs = []
    for stdin_text, extra_env, extra_args in runs:
        e = dict(env)
        e.update(extra_env)
        p = subprocess.run([exe, "codex-native-hook", *extra_args], input=stdin_text, env=e, cwd=CWD, capture_output=True, text=True, timeout=120)
        outs.append((norm(p.stdout), norm(p.stderr), p.returncode))
    if native:
        shutil.rmtree(f"{HOME}/.gjc", ignore_errors=True)
    return outs, snapshot()


def main():
    only = sys.argv[1:]
    cases = [c for c in CASES if not only or c[0] in only]
    same = 0
    for case in cases:
        name, setups, runs = case[0], case[1], case[2]
        extra = case[3] if len(case) > 3 else {}
        o = run(ORIG, setups, runs, True, extra)
        r = run(RUST, setups, runs, False, extra)
        ok = o == r
        same += ok
        print(f"{name}: {'일치' if ok else '다름'}")
        if ok:
            continue
        for i in range(max(len(o[0]), len(r[0]))):
            a = o[0][i] if i < len(o[0]) else None
            b = r[0][i] if i < len(r[0]) else None
            if a == b:
                continue
            for j, tag in enumerate(("stdout", "stderr", "code")):
                if a is None or b is None or a[j] != b[j]:
                    av = a[j] if a else "<없음>"
                    bv = b[j] if b else "<없음>"
                    if tag != "code" and a and b:
                        al, bl = a[j].splitlines(), b[j].splitlines()
                        for k in range(max(len(al), len(bl))):
                            x = al[k] if k < len(al) else None
                            y = bl[k] if k < len(bl) else None
                            if x != y:
                                print(f"  run{i} {tag} line {k}\n    orig: {x!r}\n    rust: {y!r}")
                                break
                        else:
                            if len(a[j]) != len(b[j]):
                                print(f"  run{i} {tag} length {len(a[j])} vs {len(b[j])}")
                        continue
                    print(f"  run{i} {tag}\n    orig: {av!r}\n    rust: {bv!r}")
        for k in sorted(set(o[1]) | set(r[1])):
            if o[1].get(k) != r[1].get(k):
                ov = (o[1].get(k) or "<없음>")
                rv = (r[1].get(k) or "<없음>")
                print(f"  file {k}\n    orig: {ov[:400]!r}\n    rust: {rv[:400]!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
