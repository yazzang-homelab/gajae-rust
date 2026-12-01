"""`/credential`(`/account`) 대조(원본 gjc 0.20.0 ↔ gjcn).

모의 공급자 `mock`은 키 없이 `agent.db`의 OAuth 행으로만 인증한다. 행을 보여 주는 목록, 선택자 전환, 오류 문구를 화면으로 견주고,
전환 뒤 다음 요청의 `authorization` 헤더가 고른 행의 토큰인지를 모의 서버 기록으로 견준다.
실행: `tmux-sandbox python3 -B parity/credential_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, subprocess, sys, time

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = "/root/tmp/gjc-native"
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"

P.SEED_MODELS = P.SEED_MODELS.replace("    apiKey: sk-mock\n", "    apiKeyEnv: MOCK_KEY_UNSET\n")
SCHEMA = (
    "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
    "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL,"
    " disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
)


def rows_for(kind):
    exp = int((time.time() + 86400) * 1000)
    if kind == "none":
        return []
    rows = [("mock", "oauth", {"type": "oauth", "access": f"tok-{n}", "refresh": "r", "expires": exp, "email": f"{n}@b.c"}) for n in "ab"]
    rows.append(("mock", "oauth", {"type": "oauth", "access": "tok-org", "refresh": "r", "expires": exp, "accountId": "acc-9", "organizationName": "Team X"}))
    if kind == "multi":
        rows.append(("other-prov", "oauth", {"type": "oauth", "access": "tok-o", "refresh": "r", "expires": exp, "email": "a@b.c"}))
        rows.append(("other-prov", "api_key", {"type": "api_key", "key": "sk-o"}))
    return rows


def seeder(kind):
    def hook(home, _work):
        sql = SCHEMA + "".join(
            f"INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('{p}','{k}','{json.dumps(d).replace(chr(39), chr(39) * 2)}');" for p, k, d in rows_for(kind)
        )
        subprocess.run(["sqlite3", f"{home}/agent/agent.db", sql], check=True)
    return hook


SCENARIOS = [
    ("empty", "none", ["/credential", "S:", "/credential id:1", "S:"]),
    # 요청 전 목록(아직 쓴 행 없음) → 요청 → 목록(쓴 행 표시) → 전환 → 요청 → 목록.
    # `S:R`는 행 순서가 세션 id 해시로 정해지는(원본과 같은 무작위) 화면: 표시된 행 대신 표시 개수만 견준다.
    ("switch", "basic", ["/credential", "S:R", "hello", "W:3", "/credential", "S:R", "/credential b@b.c", "S:1", "hello again", "W:3", "/account", "S:"]),
    ("selectors", "basic", ["/credential org:team x", "S:", "/credential account:acc-9", "S:", "/credential mock/id:2", "S:", "/credential id:99", "S:", "/credential bogus", "S:", "/credential nobody@x.y", "S:"]),
    ("multi", "multi", ["/credential", "S:R", "/credential a@b.c", "S:", "/credential other-prov/a@b.c", "S:", "/credential other-prov/id:5", "S:"]),
]


def tail(cap, random=False, n=9):
    lines = [l.rstrip() for l in P.ANSI.sub("", cap).split("\n")]
    # 입력창 위 내용만 본다(상태 줄·입력창 3줄·빈 줄 제외).
    while lines and not lines[-1].strip():
        lines.pop()
    body = lines[:-4] if len(lines) > 4 else lines
    body = [l for l in body if l.strip()]
    if random:
        marks = sum("(active this session)" in l for l in body)
        body = [l.replace(" (active this session)", "") for l in body] + [f"<active rows: {marks}>"]
    return body[-n:]


def main():
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    total = ok = 0
    report = {}
    for name, kind, steps in SCENARIOS:
        if only and name not in only:
            continue
        P.SEED_HOOK = seeder(kind)
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            log = f"/tmp/credential-probe-{label}.jsonl"
            caps, _eff = S.run(label, exe, steps, log)
            auths = [json.loads(l).get("auth") for l in open(log)] if os.path.exists(log) else []
            # `S:<n>`은 위의 무작위 화면이 섞이지 않게 끝 n줄만 본다.
            shots = [(st == "S:R", int(st[2:]) if st[2:].isdigit() else 9) for st in steps if st.startswith("S:")]
            res[label] = {"caps": [tail(c, r, n) for c, (r, n) in zip(caps, shots)], "auth": [a for a in auths if a]}
        report[name] = res
        same = sum(a == b for a, b in zip(res["orig"]["caps"], res["rust"]["caps"])) + (res["orig"]["auth"][-1:] == res["rust"]["auth"][-1:])
        n = len(res["orig"]["caps"]) + 1
        total += n
        ok += same
        print(f"{name}: {same}/{n}")
    json.dump(report, open("/tmp/credential-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
