"""`--list-models` 원본(gjc-0.20.0)·gjcn 대조. 격리 HOME마다 같은 시드를 깔고 두 실행 파일의 stdout을 바이트로 비교한다.

사용: python3 -B parity/list_models.py <gjcn 실행 파일> [출력 디렉터리(기본 parity/out/list-models)]
시드 HOME은 /tmp/lm-parity-<사례>/ 에만 만든다. 운영 /root/.gjc 는 건드리지 않는다.
원본은 models.dev 원격 가져오기 결과를 캐시해 쓰므로 번들 카탈로그와 다른 행이 나올 수 있다(출력에 그대로 남는다).
"""
import os
import shutil
import sqlite3
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
GJCN = sys.argv[1]
OUT = sys.argv[2] if len(sys.argv) > 2 else os.path.join(ROOT, "parity", "out", "list-models")
BASE_ENV = {"PATH": os.environ["PATH"], "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off"}

MODELS_YML = """providers:
  my-local:
    baseUrl: http://127.0.0.1:9/v1
    auth: none
    api: openai-completions
    models:
      - id: tiny
        name: Tiny
        contextWindow: 32000
        maxTokens: 4096
      - id: thinker
        reasoning: true
        thinking: { minLevel: low, maxLevel: high, mode: effort }
        input: [text, image]
"""


def seed(case):
    home = f"/tmp/lm-parity-{case['name']}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/agent")
    return home


def run(exe, home, env, args):
    e = dict(BASE_ENV, HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", **env)
    p = subprocess.run([exe, "--list-models", *args], env=e, capture_output=True, text=True, timeout=90)
    return p.returncode, p.stdout


def add_credential(home, provider, kind, data):
    db = f"{home}/agent/agent.db"
    con = sqlite3.connect(db)
    con.execute(
        "CREATE TABLE IF NOT EXISTS auth_credentials(id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT, identity_key TEXT, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER, updated_at INTEGER)"
    )
    con.execute("INSERT INTO auth_credentials(provider,credential_type,data) VALUES(?,?,?)", (provider, kind, data))
    con.commit()
    con.close()


CASES = [
    {"name": "none", "env": {}, "args": []},
    {"name": "anthropic", "env": {"ANTHROPIC_API_KEY": "x"}, "args": []},
    {"name": "pattern", "env": {"ANTHROPIC_API_KEY": "x"}, "args": ["opus 4"]},
    {"name": "nomatch", "env": {"ANTHROPIC_API_KEY": "x"}, "args": ["zzzzqq"]},
    {"name": "multi", "env": {"OPENAI_API_KEY": "x", "GROQ_API_KEY": "x", "MISTRAL_API_KEY": "x"}, "args": []},
    {"name": "yml", "env": {}, "args": [], "yml": MODELS_YML},
    {"name": "disabled", "env": {"ANTHROPIC_API_KEY": "x"}, "args": [], "settings": "disabledProviders:\n  - anthropic\n  - llama.cpp\n  - omlx\n"},
    {"name": "stored", "env": {}, "args": [], "cred": ("google", "api_key", '{"type":"api_key","key":"k"}')},
]


def main():
    os.makedirs(OUT, exist_ok=True)
    rows = []
    for case in CASES:
        res = {}
        for who, exe in (("orig", ORIG), ("gjcn", GJCN)):
            home = seed(case)
            if "yml" in case:
                open(f"{home}/agent/models.yml", "w").write(case["yml"])
            if "settings" in case:
                open(f"{home}/agent/config.yml", "w").write(case["settings"])
            if "cred" in case:
                # 원본이 agent.db 스키마를 만든 뒤 행을 넣도록 한 번 돌리고 시드한다.
                run(exe, home, {}, ["zzzzqq"])
                add_credential(home, *case["cred"])
            res[who] = run(exe, home, case["env"], case["args"])
        o, g = res["orig"], res["gjcn"]
        open(f"{OUT}/{case['name']}-orig.txt", "w").write(o[1])
        open(f"{OUT}/{case['name']}-gjcn.txt", "w").write(g[1])
        ol, gl = o[1].splitlines(), g[1].splitlines()
        same = sum(1 for a, b in zip(ol, gl) if a == b)
        rows.append((case["name"], o[0], g[0], len(ol), len(gl), same, o[1] == g[1]))
    lines = ["사례  종료(원본/gjcn)  줄수(원본/gjcn)  같은줄  바이트동일"]
    for n, oc, gc, ol, gl, same, eq in rows:
        lines.append(f"{n}  {oc}/{gc}  {ol}/{gl}  {same}  {'예' if eq else '아니오'}")
    text = "\n".join(lines) + "\n"
    open(f"{OUT}/summary.txt", "w").write(text)
    print(text)


main()
