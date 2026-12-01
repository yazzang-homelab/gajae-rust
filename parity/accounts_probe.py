#!/usr/bin/env python3
"""`gjc accounts list|check|pin|prefer|logout` 대조(원본 `cli/accounts-cli.ts`).

장면마다 같은 경로에 `agent.db`(자격 행·캐시)·`config.yml`·`models.yml`을 새로 만들고 원본·우리 실행 파일을 차례로 돌린다.
비교: 종료 코드, stdout(`generatedAt`만 가림), stderr(처리 안 된 예외의 스택·crash 줄 제거), 실행 뒤 `config.yml`, 남은 자격 행 id.

  python3 -B parity/accounts_probe.py [--only a,b] [-v]
"""
import json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cred_config_probe import clean_err  # noqa: E402
import cred_rotation_probe as cr  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.environ.get("ORIG_BIN", f"{ROOT}/.orig/gjc-0.20.0")
RUST = os.environ.get("GJCN_BIN", f"{ROOT}/gjcn/target/debug/gjcn")
BASE = "/tmp/acctprobe"
AGENT = f"{BASE}/home/agent"
DB = f"{AGENT}/agent.db"
EXP = int((time.time() + 86400) * 1000)
NOW = int(time.time() * 1000)

CACHE_SQL = "CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);"


def oauth(email=None, **extra):
    d = {"type": "oauth", "access": f"tok-{email}", "refresh": f"r-{email}-{len(extra)}", "expires": EXP}
    if email:
        d["email"] = email
    d.update(extra)
    return d


def api(key):
    return {"type": "api_key", "key": key}


# 행: (공급자, 자격 JSON, disabled_cause)
STD = [("cp", oauth("a@b.c"), None), ("cp", oauth("b@b.c", accountId="acc-b"), None), ("cp", api("sk-1"), None), ("cp", oauth("d@b.c"), "auth failure")]
ORGS = [
    ("cp", oauth("x@b.c", organizationId="o1", organizationName="Acme"), None),
    ("cp", oauth("x@b.c", organizationId="o2", organizationName="Beta"), None),
    ("cp", oauth("y@b.c", organizationId="acme", organizationName="Zed"), None),
]
APIONLY = [("cp", api("sk-1"), None), ("cp", api("sk-2"), None)]
DUPEMAIL = [("cp", oauth("s@b.c", accountId="acc-1"), None), ("cp", oauth("s@b.c", accountId="acc-2"), None), ("cp", oauth(None, projectId="p-only"), None)]
MULTI = STD + [("zz", oauth("z@b.c"), None), ("yy", oauth("y@b.c"), "replaced")]
OPENAI = [("openai", oauth("o@b.c"), None), ("cp", oauth("a@b.c"), None)]
CODEX = [("openai-codex", oauth("c@b.c", accountId="acct-c"), None)]

# 캐시: 행 1 건강(보존 중), 행 2 건강(만료), 출처 건강(env)
CACHE_ROWS = [
    ("account_health:v1:local:row:1", json.dumps({"v": 1, "status": "ok", "reason": "fine", "checkedAt": NOW - 1000, "retainUntil": NOW + 3600_000}), (NOW + 3600_000) // 1000),
    ("account_health:v1:local:row:2", json.dumps({"v": 1, "status": "failed", "reason": "old", "checkedAt": NOW - 9000, "retainUntil": NOW - 1000}), (NOW + 3600_000) // 1000),
    ("account_health:v1:source:openai:env", json.dumps({"status": "unverifiable", "reason": "no probe", "checkedAt": NOW - 500, "retainUntil": NOW + 3600_000}), (NOW + 3600_000) // 1000),
]

PINS_OTHER = "auth:\n  credentialPins:\n    zz: id:9\n    qq: email:q@b.c\n  credentialPinStoreIdentity: local:/other/agent.db\n"
PINS_SAME = "auth:\n  credentialPins:\n    zz: id:9\n    cp: id:1\n  credentialPinStoreIdentity: local:{db}\n"
PINS_EMAIL = "auth:\n  credentialPins:\n    cp: email:b@b.c\n    zz: id:9\n  credentialPinStoreIdentity: local:{db}\n"
PINS_ONLY_CP = "auth:\n  credentialPins:\n    cp: id:1\n  credentialPinStoreIdentity: local:{db}\n"
PREFS_OTHER = "auth:\n  credentialPreferences:\n    zz: [z@b.c]\n    cp: [b@b.c]\n"
BROKER = "auth:\n  broker:\n    url: https://broker.example\n"

# 이름 → (행, config.yml 추가, 인수, 환경 추가, 캐시 행)
SCENES = {
    "help": (STD, "", [], {}, None),
    "bad-action": (STD, "", ["bogus"], {}, None),
    "list": (STD, "", ["list"], {}, None),
    "list-json": (STD, "", ["list", "--json"], {}, None),
    "list-empty": ([], "", ["list"], {}, None),
    "list-empty-json": ([], "", ["list", "--json"], {}, None),
    "list-orgs-json": (ORGS, "", ["list", "--json"], {}, None),
    "list-multi": (MULTI, "", ["list"], {}, None),
    "list-multi-json": (MULTI, "", ["list", "--json"], {}, None),
    "list-cache-json": (OPENAI, "", ["list", "--json"], {"OPENAI_API_KEY": "sk-env"}, CACHE_ROWS),
    "list-env": (OPENAI, "", ["list"], {"OPENAI_API_KEY": "sk-env"}, None),
    "list-auth-bad": (STD, "auth: 5\n", ["list"], {}, None),
    "list-auth-bad-json": (STD, "auth: 5\n", ["list", "--json"], {}, None),
    "list-dup-prefs": (STD, "auth:\n  credentialPreferences:\n    cp: [b@b.c, account:acc-b]\n", ["list"], {}, None),
    "check": (STD, "", ["check"], {}, None),
    "check-json": (STD, "", ["check", "--json"], {}, None),
    "check-cp-json": (STD, "", ["check", "cp", "--json"], {}, None),
    "check-empty": ([], "", ["check"], {}, None),
    "check-empty-cp": ([], "", ["check", "cp"], {}, None),
    "check-nope": (STD, "", ["check", "nope"], {}, None),
    "check-device": ([], "", ["check", "openai-codex-device", "--json"], {}, None),
    "pin-no-persist": (STD, "", ["pin", "cp", "a@b.c"], {}, None),
    "pin-no-persist-json": (STD, "", ["pin", "cp", "a@b.c", "--json"], {}, None),
    "pin-email": (STD, "", ["pin", "cp", "a@b.c", "--persistent"], {}, None),
    "pin-id-json": (STD, "", ["pin", "cp", "id:2", "--persistent", "--json"], {}, None),
    "pin-account": (STD, "", ["pin", "cp", "account:acc-b", "--persistent"], {}, None),
    "pin-email-prefix": (STD, "", ["pin", "cp", "email:B@b.c", "--persistent"], {}, None),
    "pin-clear": (STD, "", ["pin", "cp", "--clear", "--persistent"], {}, None),
    "pin-clear-json": (STD, "", ["pin", "cp", "--clear", "--persistent", "--json"], {}, None),
    "pin-api-row": (STD, "", ["pin", "cp", "id:3", "--persistent"], {}, None),
    "pin-disabled": (STD, "", ["pin", "cp", "d@b.c", "--persistent"], {}, None),
    "pin-missing": (STD, "", ["pin", "cp", "zz@b.c", "--persistent"], {}, None),
    "pin-missing-json": (STD, "", ["pin", "cp", "zz@b.c", "--persistent", "--json"], {}, None),
    "pin-bad-sel": (STD, "", ["pin", "cp", "bad", "--persistent"], {}, None),
    "pin-unknown-provider": (STD, "", ["pin", "nope", "a@b.c", "--persistent"], {}, None),
    "pin-bundled-provider": (STD, "", ["pin", "anthropic", "a@b.c", "--persistent"], {}, None),
    "pin-two": (STD, "", ["pin", "cp", "a@b.c", "b@b.c", "--persistent"], {}, None),
    "pin-no-provider": (STD, "", ["pin", "--persistent"], {}, None),
    "pin-ctrl-provider": (STD, "", ["pin", "c\x01p", "a@b.c", "--persistent"], {}, None),
    "pin-no-sel": (STD, "", ["pin", "cp", "--persistent"], {}, None),
    "pin-sel-and-clear": (STD, "", ["pin", "cp", "a@b.c", "--clear", "--persistent"], {}, None),
    "pin-org-exact": (ORGS, "", ["pin", "cp", "org:acme", "--persistent"], {}, None),
    "pin-org-name": (ORGS, "", ["pin", "cp", "org:Beta", "--persistent"], {}, None),
    "pin-email-ambiguous": (ORGS, "", ["pin", "cp", "x@b.c", "--persistent"], {}, None),
    "pin-api-only": (APIONLY, "", ["pin", "cp", "a@b.c", "--persistent"], {}, None),
    "pin-api-only-id": (APIONLY, "", ["pin", "cp", "id:1", "--persistent"], {}, None),
    "pin-env-override": (OPENAI, "", ["pin", "openai", "o@b.c", "--persistent"], {"OPENAI_API_KEY": "sk-env"}, None),
    "pin-other-store": (STD, PINS_OTHER, ["pin", "cp", "a@b.c", "--persistent"], {}, None),
    "pin-same-store": (STD, PINS_SAME, ["pin", "cp", "b@b.c", "--persistent"], {}, None),
    "pin-clear-keeps-numeric": (STD, PINS_SAME, ["pin", "cp", "--clear", "--persistent"], {}, None),
    "pin-clear-other-store": (STD, PINS_OTHER, ["pin", "qq", "--clear", "--persistent"], {}, None),
    "pin-pins-malformed": (STD, "auth:\n  credentialPins: 5\n", ["pin", "cp", "--clear", "--persistent"], {}, None),
    "pin-pins-nonstring": (STD, "auth:\n  credentialPins:\n    cp: 5\n", ["pin", "cp", "a@b.c", "--persistent"], {}, None),
    "pin-auth-malformed": (STD, "auth: 5\n", ["pin", "cp", "--clear", "--persistent"], {}, None),
    "pin-auth-malformed-sel": (STD, "auth: 5\n", ["pin", "cp", "a@b.c", "--persistent"], {}, None),
    "pin-device": (CODEX, "", ["pin", "openai-codex-device", "c@b.c", "--persistent"], {}, None),
    "prefer": (STD, "", ["prefer", "cp", "a@b.c", "b@b.c=75"], {}, None),
    "prefer-100-json": (STD, "", ["prefer", "cp", "b@b.c=100", "--json"], {}, None),
    "prefer-id-cap": (STD, "", ["prefer", "cp", "id:2=50"], {}, None),
    "prefer-frac": (STD, "", ["prefer", "cp", "a@b.c=7.5", "account:acc-b=075"], {}, None),
    "prefer-dup": (STD, "", ["prefer", "cp", "a@b.c", "a@b.c"], {}, None),
    "prefer-dup-alias": (STD, "", ["prefer", "cp", "b@b.c", "account:acc-b"], {}, None),
    "prefer-cap0": (STD, "", ["prefer", "cp", "a@b.c=0"], {}, None),
    "prefer-cap-bad": (STD, "", ["prefer", "cp", "a@b.c=7x"], {}, None),
    "prefer-cap-bad-json": (STD, "", ["prefer", "cp", "a@b.c=101", "--json"], {}, None),
    "prefer-eq-local": (STD, "", ["prefer", "cp", "a=1@b.c"], {}, None),
    "prefer-clear": (STD, PREFS_OTHER, ["prefer", "cp", "--clear"], {}, None),
    "prefer-clear-json": (STD, "", ["prefer", "cp", "--clear", "--json"], {}, None),
    "prefer-none": (STD, "", ["prefer", "cp"], {}, None),
    "prefer-and-clear": (STD, "", ["prefer", "cp", "a@b.c", "--clear"], {}, None),
    "prefer-unknown-provider": (STD, "", ["prefer", "nope", "a@b.c"], {}, None),
    "prefer-api-row": (STD, "", ["prefer", "cp", "id:3"], {}, None),
    "prefer-keeps-other": (STD, PREFS_OTHER, ["prefer", "cp", "a@b.c"], {}, None),
    "prefer-dupemail": (DUPEMAIL, "", ["prefer", "cp", "account:acc-2", "id:1=40"], {}, None),
    "prefer-no-portable": (DUPEMAIL, "", ["prefer", "cp", "id:3"], {}, None),
    "prefer-earliest": (STD, "auth:\n  credentialRankingMode: earliest-reset\n", ["prefer", "cp", "a@b.c"], {}, None),
    "prefer-prefs-malformed": (STD, "auth:\n  credentialPreferences: 5\n", ["prefer", "cp", "--clear"], {}, None),
    "prefer-auth-malformed": (STD, "auth: 5\n", ["prefer", "cp", "--clear"], {}, None),
    "logout-none": (STD, "", ["logout", "cp"], {}, None),
    "logout-both": (STD, "", ["logout", "cp", "--account", "4", "--all"], {}, None),
    "logout-email": (STD, "", ["logout", "cp", "--account", "a@b.c"], {}, None),
    "logout-id": (STD, "", ["logout", "cp", "--account", "id:4"], {}, None),
    "logout-num": (STD, "", ["logout", "cp", "--account", "3"], {}, None),
    "logout-missing": (STD, "", ["logout", "cp", "--account", "zz"], {}, None),
    "logout-missing-json": (STD, "", ["logout", "cp", "--account", "zz", "--json"], {}, None),
    "logout-all-json": (STD, "", ["logout", "cp", "--all", "--json"], {}, None),
    "logout-all-empty": ([], "", ["logout", "cp", "--all"], {}, None),
    "logout-account-empty": ([], "", ["logout", "cp", "--account", "a@b.c"], {}, None),
    "logout-org": (ORGS, "", ["logout", "cp", "--account", "org:acme"], {}, None),
    "logout-org-name": (ORGS, "", ["logout", "cp", "--account", "ORG:beta"], {}, None),
    "logout-ambiguous": (ORGS, "", ["logout", "cp", "--account", "x@b.c"], {}, None),
    "logout-label": (ORGS, "", ["logout", "cp", "--account", "X@b.c (Beta)"], {}, None),
    "logout-clears-id-pin": (STD, PINS_SAME, ["logout", "cp", "--account", "1"], {}, None),
    "logout-clears-only-pin": (STD, PINS_ONLY_CP, ["logout", "cp", "--account", "1"], {}, None),
    "logout-clears-email-pin": (STD, PINS_EMAIL, ["logout", "cp", "--account", "b@b.c"], {}, None),
    "logout-keeps-pin": (STD, PINS_SAME, ["logout", "cp", "--account", "2"], {}, None),
    "logout-broker": (STD, BROKER, ["logout", "cp", "--all"], {"GJC_AUTH_BROKER_TOKEN": "t"}, None),
    "logout-broker-notoken": (STD, BROKER, ["logout", "cp", "--all"], {}, None),
    "logout-device": (CODEX, "", ["logout", "openai-codex-device", "--all"], {}, None),
}

GEN_AT = re.compile(r'"generatedAt": \d+')


def setup(name):
    rows, cfg, _argv, _env, cache = SCENES[name]
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(AGENT)
    os.makedirs(f"{BASE}/work")
    open(f"{AGENT}/models.yml", "w").write(cr.MODELS.format(port=1, key_line="    apiKeyEnv: CP_KEY_UNSET\n"))
    open(f"{AGENT}/config.yml", "w").write("startup:\n  checkUpdate: false\n" + cfg.replace("{db}", DB))
    sql = cr.SCHEMA + CACHE_SQL
    for provider, data, cause in rows:
        sql += "INSERT INTO auth_credentials(provider, credential_type, data, disabled_cause) VALUES ({}, {}, {}, {});".format(
            q(provider), q(data["type"]), q(json.dumps(data)), "NULL" if cause is None else q(cause)
        )
    for key, value, exp in cache or []:
        sql += f"INSERT INTO cache VALUES ({q(key)}, {q(value)}, {exp});"
    subprocess.run(["sqlite3", DB, sql], check=True)


def q(s):
    return "'" + s.replace("'", "''") + "'"


def run(binary, name):
    setup(name)
    _rows, _cfg, argv, env_extra, _cache = SCENES[name]
    env = {"PATH": os.environ["PATH"], "HOME": f"{BASE}/home", "GJC_CODING_AGENT_DIR": AGENT, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **env_extra}
    p = subprocess.run([binary, "accounts", *argv], cwd=f"{BASE}/work", env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    ids = subprocess.run(["sqlite3", DB, "SELECT group_concat(id) FROM (SELECT id FROM auth_credentials ORDER BY id)"], capture_output=True, text=True).stdout.strip()
    return {
        "exit": p.returncode,
        # 사용 줄의 실행 파일 이름(`gjc`/`gjcn`)은 가린다.
        "stdout": GEN_AT.sub('"generatedAt": <T>', p.stdout.decode(errors="replace")).replace("$ gjcn ", "$ gjc "),
        "stderr": clean_err(p.stderr.decode(errors="replace")),
        "config": open(f"{AGENT}/config.yml").read(),
        "ids": ids,
    }


def main():
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    ok = total = 0
    for name in SCENES:
        if only and name not in only:
            continue
        a, b = run(ORIG, name), run(RUST, name)
        same = a == b
        total += 1
        ok += same
        print(f"{name}: {'같음' if same else '다름'}", flush=True)
        if not same or verbose:
            for k in a:
                if a[k] != b[k] or verbose:
                    print(f"   [{k}] orig {json.dumps(a[k], ensure_ascii=False)}")
                    print(f"   [{k}] rust {json.dumps(b[k], ensure_ascii=False)}")
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
