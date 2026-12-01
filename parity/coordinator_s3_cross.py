#!/usr/bin/env python3
"""S3 대조: coordinator(orig|gjcn) × 브로커·호스트(orig|gjcn)로 같은 대본을 돌려 응답과 상태 트리(WAL·저널·projection)를 견준다.
사용:
  python3 parity/coordinator_s3_cross.py --scenario core --pairs orig+orig gjcn+orig gjcn+gjcn   # 대조(쌍마다 같은 대본)
  python3 parity/coordinator_s3_cross.py --scenario core --handoff orig:gjcn gjcn:orig            # A가 만든 상태를 B가 이어 읽고 쓴다
  python3 parity/coordinator_s3_cross.py --scenario core --pairs orig+orig --dump                 # 정규화 전 트리 출력
장면(--scenario): core·front·prompt·turns(앞 조각), stop·stop2·reaper(S3 중지·reaper), register·reads(S2b). `--tag <태그>`로 격리 HOME 접두(/tmp/<태그>-…)와 포트를 가른다.
  python3 parity/coordinator_s3_cross.py --scenario stop --tag s2b --pairs orig+orig gjcn+orig gjcn+gjcn --handoff orig:gjcn gjcn:orig
  CMP_GJCN=/tmp/내-gjcn 으로 시험할 바이너리 복사본을 가리킬 수 있다(다른 작업자의 빌드와 섞이지 않게).
쌍 표기는 `coordinator+broker`. 격리 HOME은 /tmp/<태그>-<쌍>-h, 운영 /root/.gjc는 쓰지 않는다. 시험 뒤 남은 프로세스는 자기 경로만 정리한다.
"""
import argparse, json, os, re, subprocess, sys, time

ap = argparse.ArgumentParser()
ap.add_argument("--scenario", default="core")
ap.add_argument("--pairs", nargs="*", default=[])
ap.add_argument("--handoff", nargs="*", default=[])
ap.add_argument("--dump", action="store_true")
ap.add_argument("--tag", default="s3x")
args = ap.parse_args()
_argv = sys.argv
sys.argv = ["x", "--tag", args.tag]
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import coordinator_mcp_probe as P
sys.argv = _argv
EXTRA = {"GJC_COORDINATOR_MCP_MUTATIONS": "all", "GJC_SDK_BROKER_AUTOSTART": "0", "GJC_COORDINATOR_MCP_FORCE_STOP": "1"}
SKIP_DIRS = ("/.git/", "/natives", "/logs/")


PROMPT_SCENARIO = "--scenario" in sys.argv and sys.argv[sys.argv.index("--scenario") + 1] in ("prompt", "stop2", "reads", "questions")


def parse(raw):
    try:
        return json.loads(json.loads(raw)["result"]["content"][0]["text"])
    except Exception:
        return {"raw": raw[:300]}


def norm_text(text, ctx):
    # 세션이 둘 이상이면 정규화한 이름이 겹쳐 트리가 섞인다 — 세션 id를 순서 표지로 먼저 바꾼다.
    for key, label in (("sid", "<SID>"), ("sid2", "<SID2>")):
        if ctx.get(key):
            text = text.replace(ctx[key], label)
    if ctx.get("bind"):
        text = text.replace(ctx["bind"], "<BIND>")
    text = re.sub(r"wg_[0-9a-f]{8}_", "wg_<G>_", text)
    text = re.sub(r'("elapsed_ms": )\d+', r"\g<1>0", text)
    text = P.normalize(text, ctx)
    text = re.sub(r"ns1_<HEX64>|ns1_[0-9a-f]{32}", "ns1_<NS>", text)
    text = re.sub(r"\b[0-9a-f]{32}\b", "<HEX32>", text)
    text = re.sub(r"turn-<UUID>", "turn-<UUID>", text)
    # 호스트 세션 파일 경로의 작업 폴더 해시·시각은 쌍마다 다르다.
    text = re.sub(r"sessions/v2-[a-z0-9]+/\d{4}-\d\d-\d\dT[\d-]+Z_", "sessions/v2-<H>/<T>_", text)
    text = re.sub(r"\b\d{13}(\.\d+)?\b", "0", text)
    text = text.replace(":<N>", ":0")
    # 호스트 사이드카와 조정자 복구 쓰기의 경주(원본 코드도 같다)로 last_turn_id가 null일 수 있다 — 프롬프트 장면에서만 같게 본다.
    if PROMPT_SCENARIO:
        text = re.sub(r'"last_turn_id":\s?null', '"last_turn_id": "turn-<UUID>"', text)
        text = re.sub(r'"last_turn_id":"turn-<UUID>"', '"last_turn_id": "turn-<UUID>"', text)
    text = re.sub(r'"(key_id|public_key|sidecar_signature|sidecar_key_id)":"[^"]*"', r'"\1":"<K>"', text)
    text = re.sub(r'"(key_id|public_key|sidecar_signature|sidecar_key_id)": "[^"]*"', r'"\1": "<K>"', text)
    text = re.sub(r'"(port)": \d+', r'"\1": 0', text)
    text = re.sub(r'"token": "[^"]*"', '"token": "<TOK>"', text)
    text = re.sub(r"\.gjc-exact-replace-destination-[0-9a-f]+-[0-9a-f]+", ".gjc-exact-replace-destination-<X>", text)
    return text


def tree(root, ctx):
    """상대 경로 → (모드, 정규화한 내용). 잠금 소유자 파일은 내용을 줄인다."""
    out = {}
    for base, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(dirs + files):
            full = os.path.join(base, name)
            rel = norm_text(os.path.relpath(full, root), ctx)
            if any(s in full + "/" for s in SKIP_DIRS):
                continue
            # 호스트 사이드카가 종료 시각과 겹쳐 남기는 잠금 잔해(원본 호스트끼리도 실행마다 다르다)는 견주지 않는다.
            if "/mutation.lock.lock" in full or full.endswith("/projections/locks") or (os.path.isdir(full) and name.endswith(".lock.transition")):
                continue
            mode = oct(os.lstat(full).st_mode & 0o7777)
            if os.path.isdir(full) and not os.path.islink(full):
                out[rel + "/"] = mode
                continue
            try:
                body = open(full, "rb").read().decode("utf-8", "replace")
            except OSError as e:
                body = f"<{e}>"
            if name.endswith((".lock", ".owner")) or "/info" in rel:
                body = "<lock-owner>"
            body_text = norm_text(body, ctx)[:60000]
            if PROMPT_SCENARIO and rel in out and ("/event-index/" in rel or "/projections/turns/" in rel or "/projections/active-turns/" in rel):
                body_text = "\n".join(sorted(set(out[rel][1].split("\n") + body_text.split("\n"))))
            out[rel] = [mode, body_text]
    return out


def start_broker(ctx, broker_mode):
    home = ctx["home"]
    agent = f"{home}/agent"
    env = P.env_of(ctx, f"{home}/coord-state/x", EXTRA)
    if broker_mode == "gjcn":
        env["GJC_BROKER_TEST_PACKAGE_GENERATION"] = "0.20.0"
    log = open(f"{home}/broker.log", "ab")
    bp = subprocess.Popen([P.ORIG if broker_mode == "orig" else P.GJCN, "sdk", "broker", "run", "--agent-dir", agent], cwd=home, env=env,
                          stdin=subprocess.DEVNULL, stdout=log, stderr=log)
    for _ in range(150):
        if os.path.exists(f"{agent}/sdk/broker.json"):
            break
        time.sleep(0.2)
    time.sleep(0.5)
    return bp


def call(i, name, a):
    return P.call(i, P.tool(name) if not name.startswith("gjc_") else name, a)


def scenario(name):
    k = {"allow_mutation": True}
    if name == "core":
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
            ("start-replay", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k}),
                              call(2, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "x", "idempotency_key": "s-1", **k})]),
            ("status", [call(1, "read_status", {"session_id": "{SID}"}), call(2, "read_tail", {"session_id": "{SID}"}), call(3, "list_sessions", {}),
                        call(4, "list_questions", {}), call(5, "read_coordination_status", {}), call(6, "watch_events", {"timeout_ms": 0})]),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "read_status", {"session_id": "{SID}"}),
                      call(3, "watch_events", {"timeout_ms": 0})]),
        ]
    if name == "front":
        # S3 앞 조각: 프롬프트 없는 시작·재생·충돌, 상태·꼬리·목록 읽기(정지는 다음 조각)
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
            ("start-replay", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k}),
                              call(2, "start_session", {"cwd": "{WORK}", "model": "mock/other", "idempotency_key": "s-1", **k}),
                              call(3, "start_session", {"cwd": "{WORK}", "prompt": " ", "idempotency_key": "s-2", **k}),
                              call(4, "start_session", {"cwd": "{WORK}", "model": "mock/m", **k})]),
            ("status", [call(1, "read_status", {"session_id": "{SID}"}), call(2, "read_tail", {"session_id": "{SID}"}), call(3, "read_tail", {"session_id": "{SID}", "lines": 3}),
                        call(4, "list_sessions", {}), call(5, "read_status", {}), call(6, "read_status", {"session_id": "nope"})]),
        ]
    if name == "prompt":
        # S3 프롬프트 길: 프롬프트가 있는 시작 → 상태 → 전송(일반·대기열) → 턴 읽기·기다리기 → 기존 턴 보고(정지·질문·사건 읽기는 제외)
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "안녕", "idempotency_key": "s-1", **k})]),
            ("wait", ["@@sleep 12", call(1, "read_status", {"session_id": "{SID}"}), call(2, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"}),
                      call(3, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "안녕", "idempotency_key": "s-1", **k}),
                      call(4, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "다름", "idempotency_key": "s-1", **k})]),
            ("send", [call(1, "send_prompt", {"session_id": "{SID}", "prompt": "또", "idempotency_key": "p-1", **k}), "@@sleep 8",
                      call(2, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"}), call(3, "await_turn", {"session_id": "{SID}", "turn_id": "{TURN}", "timeout_ms": 5000}),
                      call(4, "send_prompt", {"session_id": "{SID}", "prompt": "또", "idempotency_key": "p-1", **k}),
                      call(5, "send_prompt", {"session_id": "{SID}", "prompt": "다른 글", "idempotency_key": "p-1", **k}),
                      call(6, "send_prompt", {"session_id": "{SID}", "prompt": " ", "idempotency_key": "p-2", **k}),
                      call(7, "read_turn", {"turn_id": "turn-00000000-0000-0000-0000-000000000000"}),
                      call(8, "await_turn", {"turn_id": "nope"})]),
            ("queue", [call(1, "send_prompt", {"session_id": "{SID}", "prompt": "하나 더", "queue": True, "idempotency_key": "p-3", **k}), "@@sleep 12",
                       call(2, "read_status", {"session_id": "{SID}"})]),
            ("report", [call(1, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "ok", "summary": "done", "idempotency_key": "r-1", **k}),
                        call(2, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "ok", "summary": "done", "idempotency_key": "r-1", **k}),
                        call(3, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "other", "idempotency_key": "r-1", **k}),
                        call(4, "report_status", {"session_id": "{SID}", "status": "note", "summary": "메모", "idempotency_key": "r-2", **k}),
                        call(5, "report_status", {"session_id": "{SID}", "turn_id": "turn-00000000-0000-0000-0000-000000000000", "status": "ok", "idempotency_key": "r-3", **k}),
                        call(6, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"})]),
        ]
    if name == "stop":
        # S3 중지: 두 세션 시작 → 문 검사(없는 id·게이트·FORCE_STOP 꺼짐) → 일반 정지·재생 → 강제 정지 → 지난 뒤 읽기
        no_force = {"GJC_COORDINATOR_MCP_FORCE_STOP": None}
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
            ("start2", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-2", **k})]),
            ("gate", ["@@sleep 8", call(1, "stop_session", {**k}), call(2, "stop_session", {"session_id": "../x", **k}), call(3, "stop_session", {"session_id": "nope-1", **k}),
                      call(4, "stop_session", {"session_id": "{SID}"}), call(5, "stop_session", {"session_id": "{SID}", "force": True, **k}),
                      call(6, "stop_session", {"session_id": "nope-1", "force": True, **k}), call(7, "read_status", {"session_id": "{SID}"})], no_force),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", "reason": "끝", **k}), call(2, "stop_session", {"session_id": "{SID}", **k}),
                      call(3, "read_status", {"session_id": "{SID}"}), call(4, "read_tail", {"session_id": "{SID}"}), call(5, "list_sessions", {})]),
            ("force", [call(1, "stop_session", {"session_id": "{SID2}", "force": True, "reason": " ", **k}), call(2, "stop_session", {"session_id": "{SID2}", "force": True, **k}),
                       call(3, "stop_session", {"session_id": "{SID}", **k}), call(4, "list_sessions", {}), call(5, "read_status", {})]),
            ("again", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k}),
                       call(2, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-3", **k})]),
        ]
    if name == "stop2":
        # 턴이 있는 세션: 진행 중 정지는 active_turn, 끝난 뒤 정지는 턴·보고까지 정리
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "안녕", "idempotency_key": "s-1", **k})]),
            ("busy", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "stop_session", {"session_id": "{SID}", "force": True, **k})]),
            ("report", ["@@sleep 12", call(1, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "ok", "summary": "done", "idempotency_key": "r-1", **k}),
                        call(2, "report_status", {"session_id": "{SID}", "status": "note", "summary": "메모", "idempotency_key": "r-2", **k}), call(3, "read_status", {"session_id": "{SID}"})]),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "stop_session", {"session_id": "{SID}", **k}),
                      call(3, "read_turn", {"turn_id": "{TURN}"}), call(4, "list_sessions", {})]),
        ]
    if name == "reaper":
        # 세션 reaper: 짧은 TTL(하한 60초)·점검 주기(하한 30초)로 한 프로세스를 80초 살려 유휴 세션이 회수되는지 본다.
        short = {"GJC_COORDINATOR_MCP_SESSION_IDLE_TTL_MS": "60000", "GJC_COORDINATOR_MCP_SESSION_SWEEP_INTERVAL_MS": "30000"}
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
            ("idle", [call(1, "read_status", {"session_id": "{SID}"}), "@@sleep 80", call(2, "read_status", {"session_id": "{SID}"}), call(3, "list_sessions", {}),
                      call(4, "stop_session", {"session_id": "{SID}", **k})], short),
            ("after", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
        ]
    if name == "register":
        # S2b register_session: 이미 사이드카 권한이 있는 세션만 등록(재등록·재생·충돌·없는 세션·잘못된 입력), 뒤이어 읽기
        reg = {"session_id": "{SID}", "cwd": "{WORK}", **k}
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "idempotency_key": "s-1", **k})]),
            ("register", [call(1, "register_session", {**reg, "idempotency_key": "g-1", "source": "ext", "visible": False, "model": "mock/m", "tmux_session": "t1", "tmux_target": "t1:0.1"}),
                          call(2, "register_session", {**reg, "idempotency_key": "g-1", "source": "ext", "visible": False, "model": "mock/m", "tmux_session": "t1", "tmux_target": "t1:0.1"}),
                          call(3, "register_session", {**reg, "idempotency_key": "g-1", "source": "other"}),
                          call(4, "register_session", {**reg, "idempotency_key": "g-2"}),
                          call(5, "register_session", {**reg}),
                          call(6, "register_session", {**reg, "idempotency_key": "g-3", "tmux_session": "bad name"}),
                          call(7, "register_session", {**reg, "idempotency_key": "g-4", "tmux_target": "!x"}),
                          call(8, "register_session", {"session_id": "nope-1", "cwd": "{WORK}", "idempotency_key": "g-5", **k}),
                          call(9, "register_session", {"session_id": "../x", "cwd": "{WORK}", "idempotency_key": "g-6", **k}),
                          call(10, "register_session", {"session_id": "{SID}", "cwd": "/nonexistent-root", "idempotency_key": "g-7", **k})]),
            ("read", [call(1, "read_status", {"session_id": "{SID}"}), call(2, "list_sessions", {}), call(3, "watch_events", {"timeout_ms": 0}),
                      call(4, "read_coordination_status", {}), call(5, "list_questions", {"session_id": "{SID}"})]),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "register_session", {**reg, "idempotency_key": "g-8"}), call(3, "watch_events", {"timeout_ms": 0})]),
        ]
    if name == "reads":
        # S2b 읽기: 턴이 있는 세션이 있는 이름공간에서 watch_events·list_questions·read_coordination_status(질문 게이트 없음)
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "안녕", "idempotency_key": "s-1", **k})]),
            ("early", [call(1, "watch_events", {"timeout_ms": 0}), call(2, "read_coordination_status", {}), call(3, "list_questions", {"session_id": "{SID}"})]),
            ("wait", ["@@sleep 12", call(1, "read_status", {"session_id": "{SID}"})]),
            ("reads", [call(1, "list_questions", {"session_id": "{SID}"}), call(2, "list_questions", {"session_id": "{SID}", "status": "all", "turn_id": "{TURN}"}),
                       call(3, "list_questions", {"session_id": "{SID}", "turn_id": "bad"}), call(4, "list_questions", {"session_id": "nope-1"}),
                       call(5, "list_questions", {}), call(6, "list_questions", {"session_id": "../x"}),
                       call(7, "read_coordination_status", {}), call(8, "read_coordination_status", {"session_id": "{SID}"}),
                       call(9, "read_coordination_status", {"session_id": "nope-1"}), call(10, "read_coordination_status", {"session_id": "../x"}),
                       call(11, "watch_events", {"timeout_ms": 0}), call(12, "watch_events", {"timeout_ms": 0, "session_id": "{SID}"}),
                       call(13, "watch_events", {"timeout_ms": 0, "after_seq": 1, "limit": 2}), call(14, "watch_events", {"timeout_ms": 0, "event_types": ["turn.completed", "session.state_changed"]}),
                       call(15, "watch_events", {"timeout_ms": 0, "after_seq": 9999}), call(16, "watch_events", {"timeout_ms": 0, "session_id": "nope-1"}),
                       call(17, "watch_events", {"timeout_ms": 0, "after_seq": -1}), call(18, "watch_events", {"timeout_ms": 300, "after_seq": 4}),
                       call(19, "watch_events", {"timeout_ms": 300, "session_id": "{SID}", "after_seq": 4})]),
            ("report", [call(1, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "ok", "summary": "done", "idempotency_key": "r-1", **k}),
                        call(2, "read_coordination_status", {}), call(3, "watch_events", {"timeout_ms": 0, "after_seq": 2}), call(4, "list_questions", {"session_id": "{SID}", "status": "open"})]),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "watch_events", {"timeout_ms": 0}), call(3, "watch_events", {"timeout_ms": 0, "session_id": "{SID}"}),
                      call(4, "read_coordination_status", {}), call(5, "read_coordination_status", {"session_id": "{SID}"}), call(6, "list_questions", {"session_id": "{SID}"})]),
        ]
    if name == "qprobe":
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "묻기: 하나", "idempotency_key": "s-1", **k})]),
            ("asked", ["@@sleep 10", call(1, "list_questions", {"session_id": "{SID}"})]),
            ("f1", [call(1, "list_questions", {"session_id": "{SID}"})]),
            ("f2", [call(1, "list_questions", {"session_id": "{SID}", "turn_id": "bad"})]),
            ("f3", [call(1, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"})]),
        ]
    if name == "questions":
        # S3 질문 길: 묻기 프롬프트로 시작 → 질문 발생 → 읽기 → 답 제출 → 턴 완료
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "묻기: 하나", "idempotency_key": "s-1", **k})]),
            ("asked", ["@@sleep 10", call(1, "read_status", {"session_id": "{SID}"}), call(2, "list_questions", {"session_id": "{SID}"}),
                       call(3, "read_coordination_status", {}), call(4, "watch_events", {"timeout_ms": 0})]),
            ("filters", [call(1, "list_questions", {"session_id": "{SID}", "status": "answered"}), call(2, "list_questions", {"session_id": "{SID}", "status": "all", "turn_id": "{TURN}"}),
                         call(3, "list_questions", {"session_id": "{SID}", "turn_id": "bad"}), call(4, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"})]),
            ("bad", [call(1, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "wrong", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-1", **k}),
                     call(2, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_9"]}, "idempotency_key": "a-2", **k}),
                     call(3, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "nope", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-3", **k}),
                     call(4, "submit_question_answer", {"session_id": "{SID}", "turn_id": "turn-00000000-0000-0000-0000-000000000000", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-4", **k}),
                     call(5, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, **k}),
                     call(6, "submit_question_answer", {"session_id": "{SID}", "turn_id": "bad", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-6", **k}),
                     call(7, "list_questions", {"session_id": "{SID}"})]),
            ("answer", [call(1, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_1"]}, "idempotency_key": "a-7", **k}),
                        call(2, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_1"]}, "idempotency_key": "a-7", **k}),
                        call(3, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-7", **k}),
                        "@@sleep 8", call(4, "submit_question_answer", {"session_id": "{SID}", "turn_id": "{TURN}", "question_id": "{QID}", "answer_binding": "{BIND}", "answer": {"selected": ["opt_0"]}, "idempotency_key": "a-8", **k}), call(5, "list_questions", {"session_id": "{SID}", "status": "all"}), call(6, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"}),
                        call(7, "read_status", {"session_id": "{SID}"}), call(8, "read_coordination_status", {}), call(9, "watch_events", {"timeout_ms": 0})]),
        ]
    if name == "turns":
        return [
            ("start", [call(1, "start_session", {"cwd": "{WORK}", "model": "mock/m", "prompt": "안녕", "idempotency_key": "s-1", **k})]),
            ("wait", ["@@sleep 8", call(1, "read_status", {"session_id": "{SID}"})]),
            ("send", [call(1, "send_prompt", {"session_id": "{SID}", "prompt": "또", "idempotency_key": "p-1", **k}), "@@sleep 6",
                      call(2, "read_turn", {"session_id": "{SID}", "turn_id": "{TURN}"}), call(3, "await_turn", {"session_id": "{SID}", "turn_id": "{TURN}", "timeout_ms": 5000})]),
            ("report", [call(1, "report_status", {"session_id": "{SID}", "turn_id": "{TURN}", "status": "ok", "summary": "done", "idempotency_key": "r-1", **k}),
                        call(2, "list_questions", {"session_id": "{SID}"}), call(3, "watch_events", {"timeout_ms": 0})]),
            ("stop", [call(1, "stop_session", {"session_id": "{SID}", **k}), call(2, "watch_events", {"timeout_ms": 0})]),
        ]
    raise SystemExit(f"알 수 없는 대본: {name}")


class Reorder(Exception):
    pass


def retry_order(fn, *a, **k):
    for _ in range(10):
        try:
            return fn(*a, **k)
        except Reorder:
            print("[재시도] 두 세션 UUID 정렬이 시작 순서와 다름", file=sys.stderr)
    raise SystemExit("UUID 정렬 재시도 초과")


def run_pair(coord, broker, tag, steps_override=None, ctx=None, bp=None):
    own = ctx is None
    if own:
        P.PREFIX = f"/tmp/{tag}-"
        ctx = P.setup(f"{coord}-{broker}", 0)
    home = ctx["home"]
    mock = None
    if own:
        mock = subprocess.Popen([sys.executable, f"{P.ROOT}/bench/discord_ask_mock.py", str(P.PORT), f"{home}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        bp = start_broker(ctx, broker)
    state = f"{home}/coord-state/x"
    out = {"steps": {}, "trees": {}}
    try:
        for item in (steps_override or scenario(args.scenario)):
            step, script = item[0], item[1]
            step_env = {**EXTRA, **(item[2] if len(item) > 2 else {})}
            script = [json.loads(json.dumps(s).replace("{TURN}", ctx.get("turn") or "no-turn").replace("{SID2}", ctx.get("sid2") or "no-session-2").replace("{QID}", ctx.get("qid") or "no-question").replace("{BIND}", ctx.get("bind") or "no-binding")) if isinstance(s, dict) else s for s in script]
            res, rc, err, _ = P.run_stdio(coord, ctx, script, state, extra_env=step_env)
            rows = []
            for req, resp in res:
                payload = parse(resp)
                rows.append(payload)
                if step.startswith("start") and not ctx.get("sid"):
                    ctx["sid"] = (payload.get("session") or {}).get("session_id")
                elif step.startswith("start") and not ctx.get("sid2"):
                    other = (payload.get("session") or {}).get("session_id")
                    if other and other != ctx.get("sid"):
                        ctx["sid2"] = other
                for q in payload.get("questions") or []:
                    if isinstance(q, dict) and q.get("answer_binding") and not ctx.get("bind"):
                        ctx["qid"], ctx["bind"] = q.get("question_id"), q["answer_binding"]
                if ctx.get("sid") and not ctx.get("turn"):
                    t = payload.get("turn_id") or payload.get("active_turn_id")
                    if t:
                        ctx["turn"] = t
            # 두 세션의 복구 순서는 무작위 UUID 정렬을 따른다 — 먼저 시작한 쪽이 정렬에서도 앞선 실행만 비교 대상으로 삼는다.
            if ctx.get("sid2") and ctx["sid"] > ctx["sid2"]:
                raise Reorder()
            out["steps"][step] = {"rc": rc, "stderr": norm_text(err[:400], ctx), "rows": [json.loads(norm_text(json.dumps(r, ensure_ascii=False), ctx)) for r in rows]}
            out["trees"][step] = tree(state, ctx)
            out["trees"][step + ":work"] = tree(f"{ctx['work']}/.gjc", ctx) if os.path.isdir(f"{ctx['work']}/.gjc") else {}
        if args.dump:
            print(json.dumps(out, ensure_ascii=False, indent=1))
    finally:
        if own:
            bp.terminate()
            mock.terminate()
            subprocess.run(["pkill", "-TERM", "-f", home], stderr=subprocess.DEVNULL)
            time.sleep(0.5)
            subprocess.run(["pkill", "-KILL", "-f", home], stderr=subprocess.DEVNULL)
    return out, ctx


def diff(a, b, path=""):
    rows = []
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a:
                rows.append(f"{path}/{k}: gjcn 쪽에만 있음")
            elif k not in b:
                rows.append(f"{path}/{k}: 기준 쪽에만 있음")
            else:
                rows += diff(a[k], b[k], f"{path}/{k}")
    elif a != b and isinstance(a, list) and isinstance(b, list) and len(a) == 2 and isinstance(a[1], str) and isinstance(b[1], str):
        i = next((n for n, (x, y) in enumerate(zip(a[1], b[1])) if x != y), min(len(a[1]), len(b[1])))
        rows.append(f"{path}: 모드 {a[0]}/{b[0]}, 내용이 {i}번째 글자에서 갈림: 기준=...{a[1][max(0,i-80):i+120]!r} / 대상=...{b[1][max(0,i-80):i+120]!r}")
    elif a != b:
        rows.append(f"{path}: 기준={json.dumps(a, ensure_ascii=False)[:300]} / 대상={json.dumps(b, ensure_ascii=False)[:300]}")
    return rows


def handoff(pair, baseline):
    return retry_order(handoff_once, pair, baseline)


def handoff_once(pair, baseline):
    """A가 시작해 만든 상태를 B가 이어 읽고 쓴다. 나머지 단계 응답·트리를 기준(orig+orig)과 견준다."""
    first, second = pair.split(":")
    P.PREFIX = f"/tmp/{args.tag}-ho-{first}-{second}-"
    ctx = P.setup(f"{first}-{second}", 0)
    home = ctx["home"]
    mock = subprocess.Popen([sys.executable, f"{P.ROOT}/bench/discord_ask_mock.py", str(P.PORT), f"{home}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    bp = start_broker(ctx, "orig")
    try:
        steps = scenario(args.scenario)
        out_a, _ = run_pair(first, "orig", "x", steps_override=steps[:1], ctx=ctx, bp=bp)
        out_b, _ = run_pair(second, "orig", "x", steps_override=steps[1:], ctx=ctx, bp=bp)
    finally:
        bp.terminate()
        mock.terminate()
        subprocess.run(["pkill", "-TERM", "-f", home], stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        subprocess.run(["pkill", "-KILL", "-f", home], stderr=subprocess.DEVNULL)
    got = {"steps": {**out_a["steps"], **out_b["steps"]}, "trees": {**out_a["trees"], **out_b["trees"]}}
    return diff(baseline, got)


def main():
    if args.pairs:
        results = {}
        for pair in args.pairs:
            coord, broker = pair.split("+")
            results[pair], _ = retry_order(run_pair, coord, broker, f"{args.tag}-{coord}-{broker}")
            # 프롬프트 장면: 첫 호스트가 가끔 응답을 못 마치는 실행(원본끼리도 발생)은 기준·대상 모두 다시 돌린다.
            for _ in range(3 if PROMPT_SCENARIO else 0):
                if "wait" not in results[pair]["steps"]:
                    break
                wait_rows = results[pair]["steps"].get("wait", {}).get("rows", [])
                if wait_rows and (wait_rows[0].get("status") or {}).get("state") == "completed":
                    break
                print(f"[재시도] {pair}: 호스트가 첫 턴을 끝내지 못함", file=sys.stderr)
                results[pair], _ = retry_order(run_pair, coord, broker, f"{args.tag}-{coord}-{broker}")
        base = results[args.pairs[0]]
        total = 0
        for pair in args.pairs[1:]:
            rows = diff(base, results[pair])
            total += len(rows)
            print(f"== {args.pairs[0]} 대 {pair}: 차이 {len(rows)}")
            for r in rows[:60]:
                print("  ", r)
        print("전체 차이", total)
        for pair in args.handoff:
            rows = handoff(pair, base)
            total += len(rows)
            print(f"== 인계 {pair} 대 {args.pairs[0]}: 차이 {len(rows)}")
            for r in rows[:60]:
                print("  ", r)
        print("전체 차이", total)
        sys.exit(1 if total else 0)


if __name__ == "__main__":
    main()
