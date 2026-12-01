"""`/import-session`(원본 `session-import/`, issue #3709)의 원본 대비 대조.

세 형식(codex-rollout-jsonl, claude-code-jsonl, claude-export-json)의 합성 픽스처와
인자 오류 케이스를 양쪽 실행 파일에 똑같이 넣고, print 모드(`-p`) 출력·종료 코드·
새로 만든 세션 JSONL 엔트리를 비교한다(id·timestamp·targetSessionId·importedAt 같은
무작위/시각 값은 정규화). 격리 HOME/GJC_CODING_AGENT_DIR만 쓰고 운영 ~/.gjc는 건드리지 않는다.
tmux를 쓰지 않는다.

실행: `python3 -B parity/import_session_probe.py`
출력: /tmp/import-session-probe.json
"""
import json, os, re, shutil, subprocess, sys

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
BASE = "/tmp/imp-probe"
WORK = f"{BASE}/work"  # 양쪽이 같은 cwd를 쓰도록 고정(세션 헤더의 cwd 비교용).
OUT = "/tmp/import-session-probe.json"

MODELS_YML = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:18791\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n"
    "    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)
CONFIG_YML = "startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n"

FIXTURES = {
    "codex": "\n".join([
        '{"type":"session_meta","timestamp":"2026-01-01T00:00:00.000Z","payload":{"id":"codex-session-123","cwd":"/tmp/proj","title":"Codex test session"}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:01.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello codex"}]}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:02.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi there"}]}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:03.000Z","payload":{"type":"function_call","name":"shell","arguments":"{\\"command\\":[\\"ls\\",\\"-la\\"]}"}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:04.000Z","payload":{"type":"function_call_output","output":"file1\\nfile2"}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:05.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done listing"}]}}',
        '{"type":"event_msg","timestamp":"2026-01-01T00:00:06.000Z","payload":{"type":"user_message","message":"second question"}}',
        '{"type":"event_msg","timestamp":"2026-01-01T00:00:07.000Z","payload":{"type":"agent_message","message":"second answer"}}',
        '{"type":"turn_context","timestamp":"2026-01-01T00:00:08.000Z","payload":{}}',
        '{"type":"response_item","timestamp":"2026-01-01T00:00:09.000Z","payload":{"type":"weird_thing","x":1}}',
        "not json at all",
    ]) + "\n",
    "claude": "\n".join([
        '{"type":"summary","summary":"Claude test session","leafUuid":"abc","sessionId":"claude-456","cwd":"/tmp/proj2"}',
        '{"type":"user","sessionId":"claude-456","cwd":"/tmp/proj2","timestamp":"2026-01-02T00:00:00.000Z","message":{"role":"user","content":"hello claude"}}',
        '{"type":"assistant","sessionId":"claude-456","timestamp":"2026-01-02T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}',
        '{"type":"user","sessionId":"claude-456","timestamp":"2026-01-02T00:00:02.000Z","message":{"role":"user","content":[{"type":"tool_result","content":"output text"}]}}',
        '{"type":"system","sessionId":"claude-456","timestamp":"2026-01-02T00:00:03.000Z","message":{}}',
        '{"type":"weird","sessionId":"claude-456"}',
    ]) + "\n",
    "claude_export": (
        '[{"uuid":"export-1","name":"Exported conv","created_at":"2026-01-03T00:00:00Z","chat_messages":['
        '{"sender":"human","created_at":"2026-01-03T00:00:01Z","content":[{"type":"text","text":"hi claude.ai"}]},'
        '{"sender":"assistant","created_at":"2026-01-03T00:00:02Z","text":"hello human"}]}]\n'
    ),
}
FIXTURE_NAMES = {"codex": "codex.jsonl", "claude": "claude.jsonl", "claude_export": "claude-export.json"}

# 원본 `parseImportSessionArgs`·파이프라인 오류 문구가 표준출력에 그대로 나오는지 보는 케이스.
ERROR_CASES = [
    ("no_args", "/import-session"),
    ("two_files", "/import-session a.jsonl b.jsonl"),
    ("unknown_option", "/import-session --bogus x"),
    ("provider_missing", "/import-session $CODEX --provider"),
    ("provider_bogus", "/import-session $CODEX --provider=bogus"),
    ("provider_conflict", "/import-session $CODEX --provider codex --provider claude"),
    ("missing_file", "/import-session /nonexistent.jsonl"),
    ("provider_mismatch", "/import-session $CODEX --provider claude"),
    ("bad_format", "/import-session $BADJSON"),
]

UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def normalize_session_file(path):
    """세션 JSONL을 id/시각이 빠진 형태로 정규화한다."""
    lines = [json.loads(l) for l in open(path) if l.strip()]
    norm = []
    id_map = {}
    for i, rec in enumerate(lines):
        if rec.get("type") == "session":
            sid = rec.get("id")
            out = {k: ("<SID>" if k == "id" else "<TS>" if k == "timestamp" else v) for k, v in rec.items()}
            norm.append(out)
            if sid:
                id_map[sid] = "<SID>"
            continue
        rec = dict(rec)
        eid = rec.pop("id", None)
        pid = rec.pop("parentId", None)
        rec.pop("timestamp", None)
        canon = {"type": rec.pop("type", None)}
        canon["id"] = f"E{i}"
        canon["parentId"] = id_map.get(pid, pid)
        id_map[eid] = f"E{i}"
        canon.update(rec)
        # provenance/details 안의 무작위 값도 정규화.
        data = canon.get("data")
        if isinstance(data, dict):
            for k in ("targetSessionId",):
                if k in data:
                    data[k] = "<SID>"
            if "importedAt" in data:
                data["importedAt"] = "<TS>"
        details = canon.get("details")
        if isinstance(details, dict) and "importedAt" in details:
            details["importedAt"] = "<TS>"
        norm.append(canon)
    return norm


def imported_session_file(agent_dir):
    """가져오기가 만든 세션 파일: 2번째 줄이 customType=session-import인 custom 엔트리."""
    root = os.path.join(agent_dir, "sessions")
    if not os.path.isdir(root):
        return None
    found = []
    for dirpath, _dirs, files in os.walk(root):
        for name in files:
            if not name.endswith(".jsonl"):
                continue
            p = os.path.join(dirpath, name)
            try:
                lines = open(p).read().splitlines()
            except OSError:
                continue
            for line in lines[1:]:
                try:
                    rec = json.loads(line)
                except ValueError:
                    break
                if rec.get("type") == "custom" and rec.get("customType") == "session-import":
                    found.append(p)
                break
    assert len(found) <= 1, f"import 세션이 둘 이상: {found}"
    return found[0] if found else None


def normalize_stdout(text):
    return UUID_RE.sub("<SID>", text)


def run_case(label, exe, argv_extra, fixture_files):
    home = f"{BASE}/{label}-home"
    agent = f"{BASE}/{label}-agent"
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(agent, ignore_errors=True)
    os.makedirs(agent)
    os.makedirs(WORK, exist_ok=True)
    open(os.path.join(agent, "models.yml"), "w").write(MODELS_YML)
    open(os.path.join(agent, "config.yml"), "w").write(CONFIG_YML)
    env = {"HOME": home, "GJC_CODING_AGENT_DIR": agent, "PATH": "/usr/bin:/bin", "CI": "1", "GJC_NOTIFY": "off"}
    r = subprocess.run([exe] + argv_extra, cwd=WORK, env=env, capture_output=True, text=True, timeout=120)
    sess = imported_session_file(agent)
    return {
        "exit": r.returncode,
        "stdout": normalize_stdout(r.stdout),
        "stderr": r.stderr.strip()[:500],
        "session": normalize_session_file(sess) if sess else None,
    }


def main():
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(WORK, exist_ok=True)
    fixtures = {}
    for key, name in FIXTURE_NAMES.items():
        path = os.path.join(BASE, name)
        open(path, "w").write(FIXTURES[key])
        fixtures[key] = path
    bad_json = os.path.join(BASE, "bad.jsonl")
    open(bad_json, "w").write("hello world\n")

    results = {}
    cases = []
    for key, path in fixtures.items():
        cases.append((f"fixture_{key}", ["/import-session", path]))
        cases.append((f"fixture_{key}_forced", ["/import-session", path, "--provider", "codex" if key == "codex" else "claude"]))
    for name, tmpl in ERROR_CASES:
        args = tmpl.replace("$CODEX", fixtures["codex"]).replace("$BADJSON", bad_json)
        # `/import-session <file> ...` 형태로 넣을 수 있게 argv를 나눈다(따옴표 케이스는 단일 -p 문자열로).
        argv = ["-p", args]
        cases.append((name, argv[1:]))

    for case_name, cmd_args in cases:
        prompt = " ".join(cmd_args)
        results[case_name] = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            results[case_name][label] = run_case(label, exe, ["-p", prompt], fixtures)

    report = {}
    all_equal = True
    for case_name, sides in results.items():
        o, r = sides["orig"], sides["rust"]
        same = (o["exit"], o["stdout"], o["session"]) == (r["exit"], r["stdout"], r["session"])
        all_equal = all_equal and same
        entry = {"equal": same, "exit": {"orig": o["exit"], "rust": r["exit"]}}
        if not same:
            entry["orig"] = o
            entry["rust"] = r
        report[case_name] = entry

    payload = {"all_equal": all_equal, "cases": report, "detail": results}
    open(OUT, "w").write(json.dumps(payload, ensure_ascii=False, indent=1) + "\n")
    print(json.dumps({k: v["equal"] for k, v in report.items()}, ensure_ascii=False, indent=1))
    print("all_equal:", all_equal)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
