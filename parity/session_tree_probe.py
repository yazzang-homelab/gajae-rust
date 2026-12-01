#!/usr/bin/env python3
"""세션 트리 복원 교차 탐침(`compaction_probe.py`의 모의 프로바이더·정규화·대조를 재사용한다).

첫 실행이 세션을 만들고(선택: 세션 파일에 가지를 직접 덧붙인다), 둘째 실행이 `--continue`·`--resume <id|경로>`·`--fork <id|경로>`로 잇는다.
첫·둘째 실행의 바이너리를 따로 줄 수 있다(원본→재구현, 재구현→원본 교차).

    python3 session_tree_probe.py <out> <첫 바이너리> <둘째 바이너리> <사례>
    python3 session_tree_probe.py --compare <원본 out> <재구현 out>
    python3 session_tree_probe.py --all <기준 out 루트>      # 사례 × 4조합을 돌려 요약
"""
import glob, json, re, os, subprocess, sys, threading, time, uuid
from http.server import ThreadingHTTPServer

import compaction_probe as cp

PORT = 18478
D = "/tmp/gjc-parity-session-tree"
WORK = D + "/work"
ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
OURS = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"

TURNS = [
    (("bash", {"command": "echo one"}), 2000),
    (None, 3000),
    (("bash", {"command": "echo two"}), 4000),
    (None, 5000),
    (("bash", {"command": "echo three"}), 6000),
    (None, 7000),
]


def branch_fixture(rows):
    """첫 실행의 세션에 가지를 덧붙인다: 첫 사용자 메시지에서 갈라진 새 사용자·어시스턴트 메시지(파일에서 마지막 엔트리 = 활성 잎)."""
    msgs = [r for r in rows if r.get("type") == "message"]
    root = msgs[0]
    ts = "2026-11-20T00:00:00.000Z"
    u = {"type": "message", "id": "bru00001", "parentId": root["id"], "timestamp": ts, "message": {"role": "user", "content": [{"type": "text", "text": "branch task"}], "attribution": "user", "timestamp": 1}}
    a = {"type": "message", "id": "bra00001", "parentId": "bru00001", "timestamp": ts, "message": {
        "role": "assistant", "content": [{"type": "text", "text": "branch answer"}], "api": "anthropic-messages", "provider": "mock", "model": "m",
        "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
        "stopReason": "stop", "timestamp": 2}}
    return [u, a]


def reopen_old_leaf(rows):
    """파일의 끝이 가지인 세션에서 활성 잎을 옛 가지로 되돌린다: 끝에 `branch` 성격이 아닌 라벨 엔트리를 두면 잎이 라벨로 옮겨 가므로, 라벨을 옛 메시지에 건다."""
    msgs = [r for r in rows if r.get("type") == "message"]
    return [{"type": "label", "id": "lab00001", "parentId": msgs[1]["id"], "timestamp": "2026-11-20T00:00:01.000Z", "targetId": msgs[0]["id"], "label": "mark"}]


def tail_row(kind, extra, rows):
    """파일 끝에 `kind` 엔트리를 덧붙인다(부모는 지금의 마지막 엔트리)."""
    return {"type": kind, "id": "xfix0001", "parentId": rows[-1]["id"], "timestamp": "2026-11-20T00:00:02.000Z", **extra}


def chain(entries, **kw):
    def f(rows):
        return [tail_row("configured_model_chain", {"role": "default", "entries": entries, "origin": "model_selection", "explicitHead": True, "cleared": not entries, **kw}, rows)]
    return f


def legacy_model(rows):
    """`configured_model_chain` 엔트리를 모두 지우고 마지막 기본 `model_change`만 `mock/m2`로 바꾼다(체인이 생기기 전의 세션)."""
    out = [r for r in rows if r.get("type") != "configured_model_chain"]
    last = [r for r in out if r.get("type") == "model_change" and r.get("role") == "default"][-1]
    last["model"] = "mock/m2"
    return out


def drop_models(rows):
    """모델 엔트리를 모두 지운다(어시스턴트 메시지의 provider/model로만 추론하는 아주 옛 세션)."""
    keep = [r for r in rows if r.get("type") not in ("configured_model_chain", "model_change")]
    prev = None
    for r in keep[1:]:
        r["parentId"] = prev
        prev = r["id"]
    return keep


def legacy(version):
    """헤더 버전을 낮춘 옛 세션. v1은 `id`·`parentId`와 버전이 없고(원본 `migrateV1ToV2`), v2는 `hookMessage` 역할을 쓴다."""
    def f(rows):
        out = [dict(r) for r in rows]
        out[0]["version"] = version
        if version == 1:
            del out[0]["version"]
            out[0].pop("starredPatchVersion", None)
            for r in out[1:]:
                r.pop("id", None); r.pop("parentId", None)
        if version <= 2:
            for r in out[1:]:
                if r.get("type") == "message" and r["message"].get("role") == "user" and r["message"].get("attribution") == "user" and False:
                    r["message"]["role"] = "hookMessage"
        return out
    return f


def v2_hook(rows):
    """v2 세션: 끝에 `hookMessage` 역할의 메시지를 둔다(v2→v3 이전이 `custom`으로 바꾼다)."""
    out = legacy(2)(rows)
    out.append({"type": "message", "id": "hok00001", "parentId": rows[-1]["id"], "timestamp": "2026-11-20T00:00:00.000Z",
                "message": {"role": "hookMessage", "customType": "note", "content": "hook text", "display": True, "attribution": "agent", "timestamp": 5}})
    return out


def dangling_parent(rows):
    """부모가 없는 id를 가리키는 엔트리를 끝에 둔다."""
    return [{"type": "message", "id": "dng00001", "parentId": "nonexistent", "timestamp": "2026-11-20T00:00:00.000Z", "message": {"role": "user", "content": [{"type": "text", "text": "dangling"}], "attribution": "user", "timestamp": 1}}]


def side_compaction(rows):
    """활성 가지에 없는 가지(첫 메시지에서 갈라짐)에 압축 엔트리를 두고, 활성 잎은 원래 가지로 되돌린다(라벨로 이동)."""
    msgs = [r for r in rows if r.get("type") == "message"]
    comp = {"type": "compaction", "id": "cmp00001", "parentId": msgs[0]["id"], "timestamp": "2026-11-20T00:00:00.000Z", "summary": "side summary", "firstKeptEntryId": msgs[0]["id"], "tokensBefore": 10}
    lab = {"type": "label", "id": "lab00002", "parentId": rows[-1]["id"], "timestamp": "2026-11-20T00:00:01.000Z", "targetId": msgs[0]["id"], "label": "x"}
    return [comp, lab]


# 사례: then_args 둘째 실행 인자(`@ID`는 첫 세션 id, `@FILE`은 세션 파일 경로, `@DIR`은 세션 폴더), model 둘째 실행에 --model을 줄지, fixture 세션 손질.
CASES = {
    "continue": {"then": ["--continue"]},
    "resume_id": {"then": ["--resume", "@ID"]},
    "resume_prefix": {"then": ["--resume", "@PREFIX"]},
    "resume_path": {"then": ["--resume", "@FILE"]},
    "fork_id": {"then": ["--fork", "@ID"]},
    "fork_path": {"then": ["--fork", "@FILE"]},
    "branch_continue": {"then": ["--continue"], "fixture": branch_fixture},
    "branch_resume": {"then": ["--resume", "@ID"], "fixture": branch_fixture},
    "branch_fork": {"then": ["--fork", "@ID"], "fixture": branch_fixture},
    "label_continue": {"then": ["--continue"], "fixture": lambda rows: branch_fixture(rows) + reopen_old_leaf(rows)},
    "continue_nomodel": {"then": ["--continue"], "nomodel": True},
    "resume_nomodel": {"then": ["--resume", "@ID"], "nomodel": True},
    "fork_nomodel": {"then": ["--fork", "@ID"], "nomodel": True},
    "resume_missing": {"then": ["--resume", "zzzz-nope"]},
    "fork_missing": {"then": ["--fork", "zzzz-nope"]},
    "resume_path_missing": {"then": ["--resume", "/tmp/gjc-parity-session-tree/nope/x.jsonl"]},
    "fork_path_missing": {"then": ["--fork", "/tmp/gjc-parity-session-tree/nope/x.jsonl"]},
    "resume_filename_prefix": {"then": ["--resume", "2026"], "twice": True},
    "fork_filename_prefix": {"then": ["--fork", "2026"], "twice": True},
    "resume_other_cwd": {"then": ["--resume", "@ID"], "cwd2": True},
    "fork_other_cwd": {"then": ["--fork", "@ID"], "cwd2": True},
    "resume_other_cwd_path": {"then": ["--resume", "@FILE"], "cwd2": True},
    "continue_other_cwd": {"then": ["--continue"], "cwd2": True},
    "resume_sessiondir": {"then": ["--session-dir", "@DIR", "--resume", "@ID"]},
    "chain_m2_nomodel": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["mock/m2"])},
    "chain_skip_unknown": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["ghost/x", "mock/m2"])},
    "chain_all_unknown": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["ghost/x"])},
    "chain_all_unknown_cfg": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["ghost/x"]), "config": "modelRoles:\n  default: mock/m2\n"},
    "chain_same_provider": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["mock/zzz"])},
    "chain_same_provider_cfg": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["mock/zzz"]), "config": "modelRoles:\n  default: mock/m2\n"},
    "chain_two_unknown": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["ghost/x", "ghost/y"])},
    "chain_cleared": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain([])},
    "chain_continue_explicit_model": {"then": ["--continue"], "fixture": chain(["mock/m2"])},
    "chain_usecurrent": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["mock/m2"]), "config": "modelRoles:\n  default: mock/m\nsession:\n  resumeModelBehavior: useCurrentDefault\n"},
    "legacy_model_change": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": legacy_model},
    "legacy_no_model_entries": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": drop_models},
    "chain_thinking_cfg": {"then": ["--resume", "@ID"], "nomodel": True, "fixture": chain(["mock/m2:high"])},
    "legacy_v3": {"then": ["--continue"], "fixture": legacy(3)},
    "legacy_v2": {"then": ["--continue"], "fixture": legacy(2)},
    "legacy_v1": {"then": ["--continue"], "fixture": legacy(1)},
    "legacy_v2_hook": {"then": ["--continue"], "fixture": v2_hook},
    "dangling_parent": {"then": ["--continue"], "fixture": dangling_parent},
    "side_compaction": {"then": ["--continue"], "fixture": side_compaction},
    "resume_other_model": {"then": ["--resume", "@ID"], "model2": True},
}


def sh(argv, env, cwd=WORK):
    return subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)


def run(out, first, second, name):
    case = CASES[name]
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D]); agent = D + "/agent"; os.makedirs(agent); os.makedirs(WORK)
    open(WORK + "/big.txt", "w").write("x\n")
    cp.state.update({"turn": 0, "requests": [], "fail_summary": False}); cp.TURNS[:] = TURNS
    cp.PORT = PORT
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), cp.H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    time.sleep(1.5)
    models = lambda ids: ("providers:\n  mock:\n    baseUrl: http://127.0.0.1:%d\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n" % PORT) + "".join(
        f"    - id: {i}\n      name: {i}\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 40000\n      maxTokens: 8000\n" for i in ids)
    open(agent + "/models.yml", "w").write(models(["m", "m2"]))
    if case.get("config"):
        open(agent + "/config.yml", "w").write(case["config"])
    env = {"PATH": os.environ["PATH"], "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = sh([first, "-p", "--model", "mock/m", "--mode", "json", "first task"], env)
    if case.get("twice"):
        time.sleep(1.1)
        cp.state["turn"] = 0
        sh([first, "-p", "--model", "mock/m", "--mode", "json", "older task"], env)
    files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True), key=os.path.getmtime)
    src = files[0] if not case.get("twice") else files[-1]
    lines = [l for l in open(src, encoding="utf-8") if l.strip()]
    rows = [json.loads(l) for l in lines]
    sid = rows[0]["id"]
    if case.get("fixture"):
        new = case["fixture"](rows)
        if new and new[0].get("type") == "session":  # 파일 전체를 다시 쓰는 손질
            open(src, "w", encoding="utf-8").write("".join(json.dumps(r, ensure_ascii=False) + "\n" for r in new))
        else:
            with open(src, "a", encoding="utf-8") as f:
                for r in new:
                    f.write(json.dumps(r, ensure_ascii=False) + "\n")
    cp.state["requests"].clear(); cp.state["turn"] = 0
    sub = {"@ID": sid, "@PREFIX": sid[:8], "@FILE": src, "@DIR": os.path.dirname(src)}
    then = [sub.get(a, a) for a in case["then"]]
    pick = [] if case.get("nomodel") else ["--model", "mock/m2" if case.get("model2") else "mock/m"]
    cwd2 = WORK + "2"
    if case.get("cwd2"):
        os.makedirs(cwd2, exist_ok=True)
    p = sh([second, "-p"] + pick + then + ["--mode", "json", "second task"], env, cwd2 if case.get("cwd2") else WORK)
    cp.TURNS[:] = TURNS
    all_files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True)) + sorted(glob.glob(D + "/nope/**/*.jsonl", recursive=True))
    allrows = [[json.loads(l) for l in open(f, encoding="utf-8") if l.strip()] for f in all_files]
    flat = [r for rs in allrows for r in rs]
    json.dump([r.get("model") for r in cp.state["requests"]], open(out + "/models.json", "w"))
    json.dump(cp.state["requests"], open(out + "/requests.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    json.dump(flat, open(out + "/session.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    # 세션 헤더: 파일마다 키와 parentSession 유무(경로는 실행마다 다르다).
    heads = [{"keys": sorted(rs[0]), "parent": "parentSession" in rs[0], "n": len(rs), "cwd": rs[0].get("cwd"), "version": rs[0].get("version")} for rs in allrows]
    json.dump(heads, open(out + "/headers.json", "w"), ensure_ascii=False, indent=1)
    # 새로 쓴 엔트리의 parentId 사슬: 엔트리마다 (type, 부모가 몇 번째 엔트리인가)
    chains = []
    for rs in allrows:
        idx = {r["id"]: n for n, r in enumerate(rs) if "id" in r}
        chains.append([[r.get("type"), idx.get(r.get("parentId"), None) if r.get("parentId") else None] for r in rs[1:]])
    json.dump(chains, open(out + "/chains.json", "w"))
    open(out + "/stdout.txt", "wb").write(p.stdout); open(out + "/stderr.txt", "wb").write(p.stderr); open(out + "/exit.txt", "w").write(str(p.returncode))
    srv.shutdown(); srv.server_close()
    return p.returncode


def load_json(path):
    return json.load(open(path, encoding="utf-8")) if os.path.exists(path) else None


UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_norm_events = cp.norm_events


def _events(events, rows):
    # `model_fallback_switched`의 `scope`는 문자열("session")이고 `eventId`는 UUID라 따로 정리한다.
    fixed = []
    for e in events:
        if isinstance(e.get("scope"), str):
            e = {k: v for k, v in e.items() if k != "eventId"}
            e = {**e, "scope": {"attemptId": "-", "generation": 0, "lineage": e["scope"]}}
        fixed.append(e)
    return _norm_events(fixed, rows)


cp.norm_events = _events
_hide = cp.hide_dump_name
cp.hide_dump_name = lambda t: UUID.sub("<uuid>", _hide(t)) if isinstance(t, str) else t  # 오류 문구의 세션 id는 실행마다 다르다


def compare(orig, ours):
    bad = cp.compare(orig, ours)
    for name in ("headers", "chains", "models"):
        d = cp.first_diff(load_json(f"{orig}/{name}.json"), load_json(f"{ours}/{name}.json"), name)
        print(("다름  " if d else "같음  ") + name + (f"\n      {d}" if d else ""))
        bad += bool(d)
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        sys.exit(1 if compare(sys.argv[2], sys.argv[3]) else 0)
    if sys.argv[1] == "--all":
        root = sys.argv[2]
        names = sys.argv[3:] or list(CASES)
        combos = [("oo", ORIG, ORIG), ("rr", OURS, OURS), ("or", ORIG, OURS), ("ro", OURS, ORIG)]
        total = same = 0
        for n in names:
            for tag, a, b in combos:
                run(f"{root}/{n}-{tag}", a, b, n)
            for tag in ("rr", "or", "ro"):
                total += 1
                import io, contextlib
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    bad = compare(f"{root}/{n}-oo", f"{root}/{n}-{tag}")
                same += not bad
                print(f"{'같음' if not bad else '다름'} {n}-{tag}")
                if bad:
                    print("   " + buf.getvalue().replace("\n", "\n   "))
        print(f"요약: {same}/{total} 같음")
        sys.exit(0)
    run(sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4])
