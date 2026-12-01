#!/usr/bin/env python3
"""`--model`/`--provider` 해석(원본 `resolveCliModel`: 번들+models.yml '전체' 목록, 자격 무관) 원본·gjcn 대조.

사용: python3 -B parity/model_resolve_probe.py <gjcn 실행 파일> [사례 이름 접두…]   (환경변수 ORIG_ONLY=1 / GJCN_ONLY=1)
사례: nokey(키 없음)·mock(models.yml 모의 공급자: 키 있는 mock, 키 없는 cp)·ext(퍼지·정식 id·glob·이미지 전용·openrouter 접미)·
dis(settings disabledProviders)·use(agent.db model_usage 사용 순서). 이름 접두(`ext-1` 등)로 일부만 돌린다(한 번에 300초를 넘기기 쉽다).
격리 HOME /tmp/mres-h 에서만(운영 /root/.gjc 는 건드리지 않는다). 시나리오마다 agent 폴더를 새로 만들고 print 모드(`-p hi --no-session`)로 돌려
stdout·stderr(색 제거)·종료 코드를 견준다. 실제 요청은 나가지 않는다: 키가 없거나, 있는 모의 공급자는 닫힌 로컬 포트(127.0.0.1:9)를 본다.
결과: parity/out/model-resolve/<사례>-{orig,gjcn}.txt, 마지막에 표.
"""
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
GJCN = sys.argv[1]
OUT = os.path.join(ROOT, "parity", "out", "model-resolve")
HOME = "/tmp/mres-h"
AGENT = f"{HOME}/agent"
CWD = "/tmp/mres-cwd"

NOKEY = ""
MOCK = """providers:
  mock:
    baseUrl: http://127.0.0.1:9/v1
    apiKey: sk-mock
    api: openai-completions
    auth: apiKey
    models:
      - id: m
        name: mock
        input: [text]
        contextWindow: 200000
        maxTokens: 8000
      - id: r
        name: mock-r
        reasoning: true
        input: [text]
        contextWindow: 100000
        maxTokens: 4000
  cp:
    baseUrl: http://127.0.0.1:9/v1
    api: openai-completions
    auth: apiKey
    apiKeyEnv: CP_KEY_UNSET
    models:
      - id: c
        name: cp-c
        input: [text]
        contextWindow: 100000
        maxTokens: 4000
"""

SELECTORS = [
    ["--model", "anthropic/claude-sonnet-4-5"],
    ["--model", "claude-sonnet-4-5"],
    ["--model", "claude-sonnet"],
    ["--model", "sonnet"],
    ["--model", "opus"],
    ["--model", "gpt-5"],
    ["--model", "gpt"],
    ["--model", "gemini-2.5-pro"],
    ["--model", "ANTHROPIC/Claude-Sonnet-4-5"],
    ["--model", "anthropic/*sonnet-4-5"],
    ["--model", "*sonnet-4-5*"],
    ["--model", "claude-sonnet-4-5:high"],
    ["--model", "anthropic/claude-sonnet-4-5:high"],
    ["--model", "claude-sonnet:high"],
    ["--model", "claude-sonnet-4-5:bogus"],
    ["--model", "nope/x"],
    ["--model", "nope"],
    ["--model", "nope:high"],
    ["--provider", "anthropic", "--model", "claude-sonnet-4-5"],
    ["--provider", "anthropic", "--model", "anthropic/claude-sonnet-4-5"],
    ["--provider", "anthropic", "--model", "nope"],
    ["--provider", "nope", "--model", "x"],
    ["--model", "gpt-image-1"],
    # 모의 공급자(models.yml)
    ["--model", "mock/m"],
    ["--model", "m"],
    ["--model", "mock/r"],
    ["--model", "r:high"],
    ["--model", "cp/c"],
    ["--model", "c"],
    ["--model", "mock/*"],
    ["--provider", "mock", "--model", "m"],
    ["--provider", "cp", "--model", "c"],
]

# 확장: 퍼지·정식 id·glob·이미지 전용·openrouter 경로 접미·thinking 접미(키 없는 HOME).
EXT = [
    ["--model", "sonnet-4-5"], ["--model", "haiku"], ["--model", "gpt-4o"], ["--model", "gpt-4o-mini"], ["--model", "o3"],
    ["--model", "claude-3-5-haiku"], ["--model", "llama"], ["--model", "kimi-k2"], ["--model", "qwen"], ["--model", "deepseek"],
    ["--model", "flash"], ["--model", "gemini"], ["--model", "gemini-2.5-flash"], ["--model", "claude-opus-4"], ["--model", "claude-opus-4-1"],
    ["--model", "gpt-5.1"], ["--model", "gpt-5-codex"], ["--model", "*opus*"], ["--model", "gpt-?"], ["--model", "claude-sonnet-4-[45]"],
    ["--model", "{claude-sonnet-4-5,gpt-5}"], ["--model", "anthropic/claude-sonnet-4-5:off"], ["--model", "claude-sonnet:minimal"],
    ["--model", "kilo/~anthropic/claude-sonnet-latest"], ["--model", "gpt-image-2"], ["--model", "openai/gpt-image-2"],
    ["--provider", "openai", "--model", "gpt-image-2"], ["--model", "gpt-image-2:high"], ["--model", "openrouter/openai/gpt-4o:nitro"],
    ["--model", "openrouter/openai/gpt-4o-2024-08-06:nitro"], ["--provider", "openrouter", "--model", "openai/gpt-4o"],
    ["--provider", "OpenAI", "--model", "gpt-5"], ["--model", " gpt-5 "], ["--model", "anthropic/"], ["--model", "/claude"],
    ["--model", "grok"], ["--model", "grok-build"], ["--model", "ollama/llama3"],
]

# 설정 `disabledProviders`는 해석 목록에서 모델을 빼지 않는다(원본 `getAll()`).
DISABLED = "disabledProviders:\n  - anthropic\n"
# 사용 순서(`agent.db`의 model_usage)는 동점 선호에 쓰인다.
USAGE = ["anthropic/claude-sonnet-4-5", "openai/gpt-4o", "google-gemini-cli/gemini-2.5-pro", "mistral/devstral-medium-latest"]
USAGE_SELECTORS = [["--model", "claude-sonnet"], ["--model", "sonnet"], ["--model", "gpt-5"], ["--model", "gpt-4o"], ["--model", "gemini-2.5-flash"], ["--model", "flash"], ["--model", "claude-sonnet-4-5"], ["--model", "devstral"], ["--model", "gemini"]]

# (사례 이름, models.yml, config.yml, 사용 순서, 선택자들)
CASES = [
    ("nokey", NOKEY, "", [], SELECTORS),
    ("mock", MOCK, "", [], SELECTORS),
    ("ext", NOKEY, "", [], EXT),
    ("dis", NOKEY, DISABLED, [], [["--model", "anthropic/claude-sonnet-4-5"], ["--model", "claude-sonnet-4-5"], ["--model", "claude-3-5-haiku"]]),
    ("use", NOKEY, "", USAGE, USAGE_SELECTORS),
]


def run(binary, yml, config, usage, sel):
    shutil.rmtree(AGENT, ignore_errors=True)
    os.makedirs(AGENT, mode=0o700)
    os.makedirs(CWD, exist_ok=True)
    os.makedirs(f"{HOME}/.gjc", exist_ok=True)
    link = f"{HOME}/.gjc/natives"
    if not os.path.islink(link):
        os.symlink("/root/.gjc/natives", link)
    if yml:
        open(f"{AGENT}/models.yml", "w").write(yml)
    if config:
        open(f"{AGENT}/config.yml", "w").write(config)
    if usage:
        # 원본 `AgentStorage`가 만드는 것과 같은 표(스키마 버전 5). 가장 최근에 쓴 것이 앞이다.
        import sqlite3
        db = sqlite3.connect(f"{AGENT}/agent.db")
        db.execute("CREATE TABLE model_usage (model_key TEXT PRIMARY KEY, last_used_at INTEGER NOT NULL DEFAULT 0)")
        db.execute("CREATE TABLE schema_version (version INTEGER PRIMARY KEY)")
        db.execute("INSERT INTO schema_version(version) VALUES (5)")
        for i, key in enumerate(usage):
            db.execute("INSERT INTO model_usage VALUES (?, ?)", (key, 1000 - i))
        db.commit()
        db.close()
    env = {"PATH": "/usr/bin:/bin", "HOME": HOME, "GJC_CODING_AGENT_DIR": AGENT, "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off"}
    try:
        p = subprocess.run([binary, *sel, "--no-session", "-p", "hi"], cwd=CWD, env=env, capture_output=True, timeout=60)
        rc, out, err = p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired as e:
        rc, out, err = "timeout", (e.stdout or b"").decode(errors="replace"), (e.stderr or b"").decode(errors="replace")
    err = re.sub(r"\x1b\[[0-9;]*m", "", err)
    return rc, out, err


def main():
    only_orig, only_gjcn = os.environ.get("ORIG_ONLY"), os.environ.get("GJCN_ONLY")
    prefixes = sys.argv[2:]
    os.makedirs(OUT, exist_ok=True)
    diffs = 0
    total = 0
    for cname, yml, config, usage, selectors in CASES:
        for i, sel in enumerate(selectors):
            name = f"{cname}-{i:02d}"
            if prefixes and not any(name.startswith(p) for p in prefixes):
                continue
            res = {}
            for label, binary, skip in (("orig", ORIG, only_gjcn), ("gjcn", GJCN, only_orig)):
                if skip:
                    continue
                res[label] = run(binary, yml, config, usage, sel)
                rc, out, err = res[label]
                open(f"{OUT}/{name}-{label}.txt", "w").write(f"args: {' '.join(sel)}\nrc: {rc}\n--- stdout\n{out}\n--- stderr\n{err}\n")
            total += 1
            flat = lambda r: (r[0], r[1].strip(), r[2].strip())
            if len(res) == 2:
                same = flat(res["orig"]) == flat(res["gjcn"])
                diffs += 0 if same else 1
                print(f"{'OK  ' if same else 'DIFF'} {name} {' '.join(sel)}")
                if not same:
                    for label in ("orig", "gjcn"):
                        rc, out, err = res[label]
                        print(f"     {label}: rc={rc} out={out.strip()[:120]!r} err={err.strip()[:200]!r}")
            else:
                label, (rc, out, err) = next(iter(res.items()))
                print(f"{name} {' '.join(sel)}\n     {label}: rc={rc} out={out.strip()[:120]!r} err={err.strip()[:200]!r}")
    print(f"사례 {total}건, 차이 {diffs}건")
    sys.exit(1 if diffs else 0)


main()
