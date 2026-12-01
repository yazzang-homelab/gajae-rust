#!/usr/bin/env python3
"""`/usage` 명령 대조 탐침(2026-11-25): 원본(gjc)과 재구현(gjcn)을 같은 키 순서로 돌려 `/usage`·`/usage check`·
쓰임새 오류의 화면과 `agent.db` 건강 캐시 부작용을 견준다.

씨앗(`seed_usage_db`): `auth_credentials`에 anthropic oauth(이메일 신원)·openai-codex oauth(계정 신원) 한 줄씩과
`cache`에 사용량 보고·건강 행을 둔다. 모의 공급자(`mock`)는 models.yml `apiKey`라 "config API key" 합성 행이 더해진다.
씨앗 OAuth 행은 실제 사용량·토큰 끝점을 부르므로 `HTTPS_PROXY`를 죽은 포트로 돌려 막는다(`P.EXTRA_ENV`): 두 쪽 모두
연결 실패로 `usage probe returned no data for this credential`이 된다. 모의 끝점을 쓰는 탐침 결과 대조는 `tui_usage_probe.py`.
"""
import argparse, json, os, re, sqlite3, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
import tui_slash_probe as S

ROOT = S.ROOT
# 씨앗 OAuth 행(anthropic·openai-codex)은 대화형 시작·`/usage check`에서 실제 사용량·토큰 끝점을 부른다: 죽은 프록시로 막는다.
P.EXTRA_ENV = "HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost"
KEYS = S.KEYS
ANSI = S.ANSI

SCENARIOS = [
    ("usage-args", ["T:/usage bogus", "K:ENTER,ENTER", "S:"]),
    ("usage-text", ["T:/usage", "K:ENTER,ENTER", "W:1", "S:"]),
    ("usage-check", ["T:/usage check", "K:ENTER,ENTER", "W:8", "S:"]),
    ("usage-check-seeded", ["T:/usage check", "K:ENTER,ENTER", "W:12", "S:"], True),
    ("usage-panel", ["T:/usage", "K:ENTER,ENTER", "W:1", "S:"], True),
]


def seed_usage_db(home, work):
    """`agent.db`에 자격 두 줄과 사용량 보고·건강 캐시를 심는다(시각은 씨앗 시점 기준 큰 단위로 둔다)."""
    db = os.path.join(home, "agent", "agent.db")
    now = int(time.time() * 1000) + 15_000
    con = sqlite3.connect(db)
    con.executescript(
        "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL,"
        " credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL,"
        " identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1,"
        " created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);"
        "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL);"
        "INSERT INTO auth_schema_version (id, version) VALUES (1, 5);"
        "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);"
    )
    con.execute(
        "INSERT INTO auth_credentials (provider, credential_type, data, identity_key, created_at, updated_at) VALUES (?,?,?,?,?,?)",
        (
            "anthropic",
            "oauth",
            json.dumps({"access": "sk-ant-oat01-x", "refresh": "rt-1", "expires": now + 3_600_000, "email": "user@example.com"}),
            "email:user@example.com",
            now,
            now,
        ),
    )
    con.execute(
        "INSERT INTO auth_credentials (provider, credential_type, data, identity_key, created_at, updated_at) VALUES (?,?,?,?,?,?)",
        (
            "openai-codex",
            "oauth",
            json.dumps({"access": "codex-at", "refresh": "codex-rt", "expires": now + 3_600_000, "accountId": "acct-42"}),
            "account:acct-42",
            now,
            now,
        ),
    )
    # 모의 공급자는 탐침 구현이 없어 백그라운드 사용량 갱신이 닿지 않는다: 패널 자료는 이 행으로 고정한다.
    con.execute(
        "INSERT INTO auth_credentials (provider, credential_type, data, identity_key, created_at, updated_at) VALUES (?,?,?,?,?,?)",
        (
            "mock",
            "oauth",
            json.dumps({"access": "mock-at", "refresh": "mock-rt", "expires": now + 3_600_000, "email": "u2@example.com"}),
            "email:u2@example.com",
            now,
            now,
        ),
    )
    report_anthropic = {
        "provider": "anthropic",
        "fetchedAt": now - 61_000,
        "metadata": {"email": "user@example.com"},
        "limits": [
            {
                "id": "all-5h",
                "label": "All models",
                "scope": {"provider": "anthropic", "windowId": "5h"},
                "window": {"id": "5h", "label": "5h session", "durationMs": 18_000_000, "resetsAt": now + 7_200_000},
                "amount": {"used": 12.5, "limit": 100.0, "remaining": 87.5, "usedFraction": 0.125, "remainingFraction": 0.875, "unit": "percent"},
                "status": "ok",
            },
            {
                "id": "all-7d",
                "label": "All models",
                "scope": {"provider": "anthropic", "windowId": "7d"},
                "window": {"id": "7d", "label": "7d window", "durationMs": 604_800_000, "resetsAt": now + 302_400_000},
                "amount": {"usedFraction": 0.91, "remainingFraction": 0.09, "unit": "percent"},
                "status": "warning",
            },
        ],
    }
    report_codex = {
        "provider": "openai-codex",
        "fetchedAt": now - 122_000,
        "metadata": {},
        "limits": [
            {
                "id": "codex-5h",
                "label": "All models",
                "scope": {"provider": "openai-codex", "windowId": "5h"},
                "window": {"id": "5h", "label": "5h session", "durationMs": 18_000_000, "resetsAt": now + 3_630_000},
                "amount": {"usedFraction": 0.4, "remainingFraction": 0.6, "unit": "percent"},
                "status": "ok",
            }
        ],
    }
    # 캐시 키는 `report:<저장 공급자>:<baseUrl|default>:<oauth|api_key>|<신원>`이다(`usage_cache:` 접두 포함).
    # base는 공급자의 모델 `baseUrl`(번들 기본값 포함)이라 anthropic·openai-codex·mock은 아래 실 주소를 쓴다.
    report_mock = {
        "provider": "mock",
        "fetchedAt": now - 91_000,
        "metadata": {},
        "limits": [
            {
                "id": "mock-5h",
                "label": "All models",
                "scope": {"provider": "mock", "windowId": "5h"},
                "window": {"id": "5h", "label": "5h session", "durationMs": 18_000_000, "resetsAt": now + 5_430_000},
                "amount": {"usedFraction": 0.25, "remainingFraction": 0.75, "unit": "percent"},
                "status": "ok",
            },
            {
                "id": "mock-7d",
                "label": "All models",
                "scope": {"provider": "mock", "windowId": "7d"},
                "window": {"id": "7d", "label": "7d window", "durationMs": 604_800_000, "resetsAt": now + 201_600_000},
                "amount": {"usedFraction": 0.6, "remainingFraction": 0.4, "unit": "percent"},
                "status": "warning",
            },
        ],
    }
    for key, entry in (
        ("usage_cache:report:anthropic:https://api.anthropic.com:oauth|email:user@example.com", {"value": report_anthropic, "expiresAt": now + 600_000}),
        ("usage_cache:report:openai-codex:https://chatgpt.com/backend-api:oauth|account:acct-42", {"value": report_codex, "expiresAt": now + 600_000}),
        ("usage_cache:report:mock:http://127.0.0.1:%d/v1:oauth|email:u2@example.com" % P.PORT, {"value": report_mock, "expiresAt": now + 600_000}),
    ):
        con.execute(
            "INSERT INTO cache (key, value, expires_at) VALUES (?,?,?)",
            (key, json.dumps(entry), int((now + 600_000) / 1000)),
        )
    con.execute(
        "INSERT INTO cache (key, value, expires_at) VALUES (?,?,?)",
        (
            "account_health:v1:local:row:1",
            json.dumps({"v": 1, "status": "ok", "reason": None, "checkedAt": now - 30_000, "retainUntil": now + 86_400_000}),
            int((now + 86_400_000) / 1000),
        ),
    )
    con.commit()
    con.close()


def health_rows(home):
    """`/usage check`가 남긴 건강 캐시(`account_health:*`)를 견줄 수 있는 꼴로 돌려준다."""
    db = os.path.join(home, "agent", "agent.db")
    if not os.path.exists(db):
        return []
    rows = []
    for _ in range(20):
        try:
            con = sqlite3.connect(db, timeout=10)
            rows = con.execute("SELECT key, value FROM cache WHERE key LIKE 'account_health:%' ORDER BY key").fetchall()
            con.close()
            break
        except sqlite3.Error:
            time.sleep(0.5)
    else:
        return []
    out = []
    for key, value in rows:
        try:
            v = json.loads(value)
        except ValueError:
            out.append((key, value))
            continue
        out.append((key, v.get("status"), v.get("reason")))
    return out


def run(label, exe, steps):
    subprocess = S.subprocess
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen(
        [sys.executable, os.path.join(ROOT, "parity/tui_mock.py"), str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    time.sleep(0.5)
    s = P.Session(label, exe, 110, 60)
    caps = []
    try:
        s.wait_for("Type your message", 40)
        s.settle(1.5)
        for step in steps:
            if step.startswith("K:"):
                for k in step[2:].split(","):
                    s.keys(KEYS.get(k, k))
                s.settle(1.0)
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
        health = health_rows(s.home)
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
    return caps, health


def norm(cap):
    keep = []
    for l in cap.split("\n"):
        plain = ANSI.sub("", l)
        if plain.startswith(("╭", "│", "╰")) or re.search(r"v\d+\.\d+\.\d+", plain) or "/ 🗑" in plain:
            continue
        l = re.sub(r"^\x1b\[49m", "", l)
        # 렌더 시점마다 다른 상대 시각·카운트다운·로컬 시각은 자리표시로 둔다.
        l = re.sub(r"\(\d+(\.\d+)?[smhd] ago\)", "(T ago)", l)
        l = re.sub(r"usage fresh \S+ ago", "usage fresh T ago", l)
        l = re.sub(r"resets in [^(]*", "resets in T", l)
        l = re.sub(r" \(\d+[dhms]+\)", " (T)", l)
        l = re.sub(r"\d{1,2}:\d{2}(:\d{2})? [AP]M", "HH:MM XM", l)
        l = re.sub(r"[A-Z][a-z]{2} \d{1,2},", "MDY,", l)
        keep.append(l.rstrip())
    return [l for l in keep if ANSI.sub("", l).strip()]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--orig", default=os.path.join(ROOT, ".orig/gjc-0.20.0"))
    ap.add_argument("--gjcn", default=os.path.join(ROOT, "gjcn/target/debug/gjcn"))
    ap.add_argument("--only", default="")
    a = ap.parse_args()
    only = set(filter(None, a.only.split(",")))
    total = good = 0
    report = {}
    for spec in SCENARIOS:
        name, steps = spec[0], spec[1]
        seeded = len(spec) > 2 and spec[2]
        if only and name not in only:
            continue
        P.SEED_HOOK = seed_usage_db if seeded else None
        oc, oh = run("orig", a.orig, steps)
        rc, rh = run("rust", a.gjcn, steps)
        P.SEED_HOOK = None
        screens = [norm(x) == norm(y) for x, y in zip(oc, rc)]
        health_ok = oh == rh
        total += len(screens) + 1
        good += sum(screens) + (1 if health_ok else 0)
        line = f"{name}: 화면 {sum(screens)}/{len(screens)} 건강캐시 {'일치' if health_ok else '불일치'}"
        print(line)
        report[name] = {"screens": screens, "health_match": health_ok}
        for i, ok in enumerate(screens):
            if ok:
                continue
            import difflib

            d = [l for l in difflib.unified_diff(norm(oc[i]), norm(rc[i]), lineterm="", n=0) if not l.startswith(("---", "+++", "@@"))]
            report[name][f"diff_{i}"] = d[:16]
            print("    [화면", i, "]")
            for l in d[:12]:
                print("   ", repr(l[:160]))
        if not health_ok:
            print("    건강 orig:", oh, "rust:", rh)
            report[name]["health"] = {"orig": oh, "rust": rh}
    print(f"합계 일치 {good}/{total}")
    with open("/tmp/usage-probe.json", "w") as f:
        json.dump(report, f, ensure_ascii=False, indent=1)


if __name__ == "__main__":
    main()
