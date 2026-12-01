#!/usr/bin/env python3
"""루트 플래그(--no-mcp·--mcp-config·--no-lsp·--models·--provider·--mpreset·--default·--credential·--prefer-credential·
--clipboard-*·--allow-home·--provider-session-id·--no-rules·--no-title·--no-pty) 원본(.orig/gjc-0.20.0)·재구현(gjcn) 대조.

사용:  flags_probe.py compare <시나리오>…|all     (환경변수 FLAGS_PROBE_ORIG_ONLY=1 / FLAGS_PROBE_GJCN_ONLY=1)
각 시나리오를 격리된 HOME·작업 폴더에서 print 모드(`-p --mode json`)로 돌려, 모델에 간 요청(도구·시스템 프롬프트·메시지)·세션 엔트리·
종료 코드·stderr·남긴 설정 파일을 견준다. 결과: parity/out/flags/<시나리오>-{orig,gjcn,compare}.txt.
모델은 bench/discord_ask_mock.py(모의)만 부르고 운영 /root/.gjc는 건드리지 않는다. mcp_probe.py의 정규화·요약을 재사용한다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mcp_probe as M  # noqa: E402

ROOT = M.ROOT
OUT_DIR = f"{ROOT}/parity/out/flags"
PORT = int(os.environ.get("FLAGS_PROBE_PORT", "18921"))
MCP_PORT = int(os.environ.get("FLAGS_PROBE_MCP_PORT", "18922"))
M.MODEL_PORT = PORT
M.MCP_PORT = MCP_PORT

MODELS = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n"
    "    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n"
    "    - id: r\n      name: mock-r\n      reasoning: true\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 100000\n      maxTokens: 4000\n"
    "  other:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-other\n    api: openai-completions\n    auth: apiKey\n    models:\n"
    "    - id: o\n      name: other-o\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 100000\n      maxTokens: 4000\n"
    "profiles:\n"
    "  mp:\n    required_providers: [mock]\n    display_name: 모의 프로필\n    model_mapping:\n      default: mock/r:high\n      executor: [mock/m, mock/r]\n"
    "  mq:\n    required_providers: [nobody]\n    model_mapping:\n      default: nobody/x\n"
)

ECHO = M.script(M.call("mcp__mock_echo", text="안녕"))


def models_extra(ctx, text):
    open(f"{ctx['home']}/agent/models.yml", "a").write(text)


def mcp_stdio(ctx):
    M.user_mcp(ctx, {"mock": M.stdio_server(ctx["out"])})


def mcp_file(ctx):
    M.write_json(f"{ctx['out']}/exact.json", {"mcpServers": {"mock": M.stdio_server(ctx["out"])}})


def mcp_both(ctx):
    mcp_stdio(ctx)
    mcp_file(ctx)


CRED_MODELS = (
    "  cp:\n    baseUrl: http://127.0.0.1:{port}/v1\n    api: openai-completions\n    auth: apiKey\n    apiKeyEnv: CP_KEY_UNSET\n    models:\n"
    "    - id: c\n      name: cp-c\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 100000\n      maxTokens: 4000\n"
)


def seed_creds(ctx):
    """키 없는 공급자 `cp`의 저장 자격 행: 1·2는 api_key, 3은 이메일 있는 oauth(만료 전)."""
    models_extra_before_profiles(ctx)
    db = f"{ctx['home']}/agent/agent.db"
    rows = [
        ("cp", "api_key", json.dumps({"type": "api_key", "key": "sk-row1"})),
        ("cp", "api_key", json.dumps({"type": "api_key", "key": "sk-row2"})),
        ("cp", "oauth", json.dumps({"type": "oauth", "access": "tok-row3", "refresh": "r", "expires": int((time.time() + 86400) * 1000), "email": "a@b.c"})),
    ]
    subprocess.run(["sqlite3", db, "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
        "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
        + "".join(f"INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('{p}','{k}','{d.replace(chr(39), chr(39)*2)}');" for p, k, d in rows)], check=True)


def seed_oauth_rows(ctx):
    """키 없는 공급자 `cp`의 만료 전 OAuth 행 셋(이메일 a·b·c, 액세스 토큰 tok-a·tok-b·tok-c)."""
    models_extra_before_profiles(ctx)
    db = f"{ctx['home']}/agent/agent.db"
    exp = int((time.time() + 86400) * 1000)
    rows = [("cp", "oauth", json.dumps({"type": "oauth", "access": f"tok-{n}", "refresh": "r", "expires": exp, "email": f"{n}@b.c"})) for n in "abc"]
    subprocess.run(["sqlite3", db, "CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL); INSERT INTO auth_schema_version VALUES (1, 5);"
        "CREATE TABLE auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);"
        + "".join(f"INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('{p}','{k}','{d.replace(chr(39), chr(39)*2)}');" for p, k, d in rows)], check=True)


def models_extra_before_profiles(ctx):
    path = f"{ctx['home']}/agent/models.yml"
    text = open(path).read().replace("profiles:\n", CRED_MODELS.format(port=PORT) + "profiles:\n", 1)
    open(path, "w").write(text)


def seed_auth(ctx):
    """agent.db에 OAuth 두 행과 api_key 한 행을 만든다(원본·재구현 모두 같은 스키마를 읽는다)."""
    db = f"{ctx['home']}/agent/agent.db"
    schema = open(f"{ROOT}/parity/fixtures/auth_schema.sql").read() if os.path.exists(f"{ROOT}/parity/fixtures/auth_schema.sql") else None
    return db, schema


# 시나리오: 이름 → dict(args, prompt, setup, env, http, cwd_home)
SC = {}


def sc(name, args=None, prompt="안녕", setup=None, env=None, http=None, cwd_home=False, model=True, cfg=None, cwd_rel=None):
    """cfg: model=False일 때 쓰는 config.yml 본문(None이면 DEFAULT_CFG, ""면 파일 없음)."""
    SC[name] = dict(args=args or [], prompt=prompt, setup=setup or (lambda c: None), env=env or {}, http=http, cwd_home=cwd_home, model=model, cfg=cfg, cwd_rel=cwd_rel)


sc("base")
sc("bare", [], model=False)
sc("no-lsp", ["--no-lsp"])
sc("no-mcp", ["--no-mcp"], "안녕", mcp_stdio)
sc("mcp-default", [], ECHO, mcp_stdio)
sc("mcp-config", ["--mcp-config", "{out}/exact.json"], ECHO, mcp_file)
sc("mcp-config-no-user", ["--mcp-config", "{out}/exact.json"], ECHO, mcp_both)
sc("mcp-config-missing", ["--mcp-config", "{out}/absent.json"], "안녕", lambda c: None)
sc("mcp-config-rel", ["--mcp-config", "exact.json"], "안녕", mcp_file)
sc("no-mcp-and-config", ["--no-mcp", "--mcp-config", "{out}/exact.json"], "안녕", mcp_file)
sc("provider-model", ["--provider", "mock", "--model", "r"], model=False)
sc("provider-prefixed", ["--provider", "mock", "--model", "mock/m"], model=False)
sc("provider-unknown", ["--provider", "nope", "--model", "m"], model=False)
sc("provider-wrong", ["--provider", "other", "--model", "m"], model=False)
sc("provider-case", ["--provider", "MOCK", "--model", "m"], model=False)
sc("provider-colon", ["--provider", "mock", "--model", "nope:high"], model=False)
sc("provider-only", ["--provider", "mock"], model=True)
sc("model-colon-bad", ["--model", "nope:high"], model=False)
sc("models-first", ["--models", "mock/r,mock/m"], model=False)
sc("models-single", ["--models", "other/o"], model=False)
sc("models-thinking", ["--models", "mock/r:low,mock/m"], model=False)
sc("models-glob", ["--models", "mock/*"], model=False)
sc("models-none", ["--models", "zzz/none"], model=False)
sc("models-with-model", ["--models", "mock/r:low", "--model", "m"], model=False)
sc("models-remembered", ["--models", "mock/r,mock/m"], model=False,
   setup=lambda c: M.config_yml(c, "modelRoles:\n  default: mock/m\n"))
sc("models-remembered-out", ["--models", "mock/r,other/o"], model=False,
   setup=lambda c: M.config_yml(c, "modelRoles:\n  default: mock/m\n"))
sc("models-thinking-flag", ["--models", "mock/r:low", "--thinking", "high"], model=False)
sc("enabled-models", [], model=False, setup=lambda c: M.config_yml(c, "enabledModels:\n  - mock/r\n"))
sc("mpreset", ["--mpreset", "mp"], model=False)
sc("mpreset-model", ["--mpreset", "mp", "--model", "m"], model=False)
sc("mpreset-thinking", ["--mpreset", "mp", "--thinking", "low"], model=False)
sc("mpreset-unknown", ["--mpreset", "nope"], model=False)
sc("mpreset-cred", ["--mpreset", "mq"], model=False)
sc("mpreset-default", ["--mpreset", "mp", "--default"], model=False)
sc("mpreset-default-twice", ["--mpreset", "mp", "--default"], model=False,
   setup=lambda c: M.config_yml(c, "modelRoles:\n  default: mock/m\nmodelProfile:\n  default: mp\n  ownership:\n    schemaVersion: 1\n    version: 4\n    marker:\n      kind: profile\n      profile: mp\ntask:\n  agentModelOverrides: {}\ndefaultThinkingLevel: high\n"))
sc("mpreset-default-bad-owner", ["--mpreset", "mp", "--default"], model=False,
   setup=lambda c: M.config_yml(c, "modelRoles:\n  default: mock/m\nmodelProfile:\n  ownership:\n    schemaVersion: 2\n"))
_MD = "modelRoles:\n  default: mock/m\n"
sc("mdefault", [], model=False, cfg=_MD + "modelProfile:\n  default: mp\n")
sc("mdefault-thinking", [], model=False, cfg=_MD + "modelProfile:\n  default: mp\ndefaultThinkingLevel: low\n")
sc("mdefault-model", ["--model", "mock/m"], model=False, cfg=_MD + "modelProfile:\n  default: mp\n")
sc("mdefault-thinking-flag", ["--thinking", "minimal"], model=False, cfg=_MD + "modelProfile:\n  default: mp\n")
sc("mdefault-no-config-model", [], model=False, cfg="modelProfile:\n  default: mp\n")
sc("mdefault-unknown", [], model=False, cfg=_MD + "modelProfile:\n  default: nope\n")
sc("mdefault-unknown-tolerated", ["--mpreset", "mp"], model=False, cfg=_MD + "modelProfile:\n  default: nope\n")
sc("mdefault-cred", [], model=False, cfg=_MD + "modelProfile:\n  default: mq\n")
sc("mdefault-cred-model", ["--model", "mock/m"], model=False, cfg=_MD + "modelProfile:\n  default: mq\n")
sc("nodefault-mpreset", ["--mpreset", "mp"], model=False, cfg="")
sc("nodefault-thinking", ["--thinking", "low"], model=False, cfg="")
sc("default-alone", ["--default"], model=True)
sc("clip-ssh-nohost", ["--clipboard-transport", "ssh"])
sc("clip-ssh-host", ["--clipboard-transport", "ssh", "--clipboard-ssh-host", "mac"])
sc("clip-ssh-config-host", ["--clipboard-transport", "ssh"], setup=lambda c: M.config_yml(c, "clipboard:\n  sshHost: mac\n"))
sc("clip-host-only", ["--clipboard-ssh-host", "mac"])
sc("clip-osc52", ["--clipboard-transport", "osc52"])
sc("allow-home", ["--allow-home"], cwd_home=True)
sc("auto-chdir", [], cwd_home=True)
sc("provider-session-id", ["--provider-session-id", "my-session-xyz"])
sc("no-rules", ["--no-rules"], setup=lambda c: (os.makedirs(f"{c['work']}/.gjc/rules", exist_ok=True), open(f"{c['work']}/.gjc/rules/a.md", "w").write("---\ndescription: 한 규칙\nalwaysApply: true\n---\n항상 따를 것\n")))
sc("rules-present", [], setup=lambda c: (os.makedirs(f"{c['work']}/.gjc/rules", exist_ok=True), open(f"{c['work']}/.gjc/rules/a.md", "w").write("---\ndescription: 한 규칙\nalwaysApply: true\n---\n항상 따를 것\n")))
sc("no-title", ["--no-title"])
sc("no-pty", ["--no-pty"])
sc("plan-flag", ["--plan", "mock/r"], model=True)
sc("credential-conflict-key", ["--credential", "id:1", "--api-key", "k"])
sc("credential-conflict-prefer", ["--credential", "id:1", "--prefer-credential", "id:2"])
sc("prefer-conflict-key", ["--prefer-credential", "id:1", "--api-key", "k"])
sc("credential-bad", ["--credential", "nonsense"])
sc("credential-missing", ["--credential", "id:99"])
sc("credential-noprov-missing", ["--credential", "mock/id:99"])
sc("prefer-bad", ["--prefer-credential", "nonsense"])
# 세션 id를 고정한다: 저장 행이 여럿이고 고정이 없으면 시작 행이 `xxHash32(세션 id) % 행 수`로 정해진다(`auth-storage.ts` 3112).
# my-session-xyz → api_key 행 2개 중 1번째(sk-row2), sid-a → 0번째(sk-row1).
sc("cred-none", ["--model", "cp/c", "--provider-session-id", "my-session-xyz"], model=False, setup=seed_creds)
sc("cred-none-sid-a", ["--model", "cp/c", "--provider-session-id", "sid-a"], model=False, setup=seed_creds)
# sid-a·sid-b·sid-c·sid-d는 3행 중 2·1·0·0번째, my-session-xyz는 1번째.
for _sid in ("sid-a", "sid-b", "sid-c"):
    sc(f"cred-oauth-{_sid}", ["--model", "cp/c", "--provider-session-id", _sid], model=False, setup=seed_oauth_rows)
sc("cred-oauth-prefer", ["--model", "cp/c", "--prefer-credential", "cp/a@b.c", "--provider-session-id", "sid-a"], model=False, setup=seed_oauth_rows)
sc("cred-pin-id2", ["--model", "cp/c", "--credential", "id:2"], model=False, setup=seed_creds)
sc("cred-pin-oauth", ["--model", "cp/c", "--credential", "a@b.c"], model=False, setup=seed_creds)
sc("cred-pin-prov", ["--model", "cp/c", "--credential", "cp/id:2"], model=False, setup=seed_creds)
sc("cred-pin-nomatch", ["--model", "cp/c", "--credential", "id:99"], model=False, setup=seed_creds)
sc("cred-pin-noprov", ["--model", "mock/m", "--credential", "email:a@b.c"], model=False, setup=seed_creds)
sc("cred-pin-badprov", ["--model", "cp/c", "--credential", "zz/id:1"], model=False, setup=seed_creds)
sc("cred-prefer-oauth", ["--model", "cp/c", "--prefer-credential", "a@b.c"], model=False, setup=seed_creds)
sc("cred-prefer-prov", ["--model", "cp/c", "--prefer-credential", "cp/a@b.c", "--provider-session-id", "my-session-xyz"], model=False, setup=seed_creds)
sc("cred-prefer-apikey-row", ["--model", "cp/c", "--prefer-credential", "cp/id:2"], model=False, setup=seed_creds)
sc("cred-prefer-nomatch", ["--model", "cp/c", "--prefer-credential", "cp/id:99"], model=False, setup=seed_creds)
sc("nodefault", [], model=False, cfg="")
sc("nodefault-provider", ["--provider", "other"], model=False, cfg="")
sc("nodefault-enabled", [], model=False, cfg="enabledModels:\n  - other/o\n")
sc("nodefault-bad-default", [], model=False, cfg="modelRoles:\n  default: mock/zzz\n")
sc("nodefault-order", [], model=False, cfg="modelProviderOrder:\n  - other\n")
sc("nodefault-none", [], model=False, cfg="", setup=lambda c: open(f"{c['home']}/agent/models.yml", "w").write(""))
sc("nodefault-enabled-none", [], model=False, cfg="enabledModels:\n  - zzz/none\n")
sc("nodefault-keyless-first", [], model=False, cfg="", setup=models_extra_before_profiles)
sc("prefer-missing", ["--prefer-credential", "email:x@y.z"])


DEFAULT_CFG = "modelRoles:\n  default: mock/m\n"


def run(out, binary, name):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work); os.makedirs(f"{home}/tmp", exist_ok=False) if False else None
    open(f"{home}/agent/models.yml", "w").write(MODELS.format(port=PORT))
    spec = SC[name]
    ctx = {"home": home, "work": work, "out": out}
    if spec["model"] is False and spec["cfg"] != "":
        M.config_yml(ctx, DEFAULT_CFG if spec["cfg"] is None else spec["cfg"])
    spec["setup"](ctx)
    dump = f"{out}/requests.jsonl"
    procs = [subprocess.Popen([M.PY, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump, MOCK_AUTH_DUMP=f"{out}/auth.txt"))]
    if spec["http"] is not None:
        procs.append(subprocess.Popen([M.PY, M.MOCK_MCP, "--http", str(MCP_PORT), "--log", f"{out}/mcp.log", *spec["http"]]))
    time.sleep(0.6)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **spec["env"]}
    args = [a.replace("{out}", out).replace("{work}", work) for a in spec["args"]]
    argv = [binary, "-p", "--mode", "json"] + (["--model", "mock/m"] if spec["model"] else []) + args + [spec["prompt"]]
    cwd = home if spec["cwd_home"] else (os.path.join(work, spec["cwd_rel"]) if spec.get("cwd_rel") else work)
    try:
        try:
            p = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=int(os.environ.get("FLAGS_PROBE_TIMEOUT", "60")))
        except subprocess.TimeoutExpired as e:
            p = subprocess.CompletedProcess(argv, 124, e.stdout or b"", (e.stderr or b"") + "[시간 초과]".encode())
    finally:
        time.sleep(0.5)
        for proc in procs:
            proc.send_signal(signal.SIGTERM)
        for proc in procs:
            proc.wait(timeout=10)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, home) for f in glob.glob(f"{home}/**/*", recursive=True) if os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    left = subprocess.run(["pgrep", "-f", f"{out}/mcp"], capture_output=True, text=True).stdout.split()
    open(f"{out}/leftover.txt", "w").write(f"{len(left)}\n")
    open(f"{out}/exit.txt", "w").write(f"{p.returncode}\n")
    print(f"{os.path.basename(binary)} {name}: exit {p.returncode}")


def dump_text(out, name):
    rows = M.summarize(out)
    cfg = f"{out}/home/agent/config.yml"
    # 원본은 설정을 쓰며 `configSchemaVersion`을 붙이고 `키: `처럼 콜론 뒤 공백을 남긴다. 재구현이 쓰는 YAML 모양 차이는 접는다.
    lines = [l.rstrip() for l in open(cfg).read().splitlines() if not l.startswith("configSchemaVersion")] if os.path.exists(cfg) else ["(없음)"]
    rows += M.section("config.yml", lines)
    auth = f"{out}/auth.txt"
    rows += M.section("Authorization 머리", open(auth).read().splitlines() if os.path.exists(auth) else ["(요청 없음)"])
    rows += M.section("종료 코드", [open(f"{out}/exit.txt").read().strip()])
    return f"# 시나리오 {name}\n" + "\n".join(rows) + "\n"


def compare(names):
    os.makedirs(OUT_DIR, exist_ok=True)
    only_orig, only_gjcn = os.environ.get("FLAGS_PROBE_ORIG_ONLY"), os.environ.get("FLAGS_PROBE_GJCN_ONLY")
    for name in names:
        for label, binary, skip in (("orig", M.ORIG, only_gjcn), ("gjcn", M.GJCN, only_orig)):
            if skip:
                continue
            work = f"/tmp/flags-probe/{label}/{name}"
            run(work, binary, name)
            open(f"{OUT_DIR}/{name}-{label}.txt", "w").write(dump_text(work, name).replace(work, "<OUT>"))
        a, b = f"{OUT_DIR}/{name}-orig.txt", f"{OUT_DIR}/{name}-gjcn.txt"
        if not (os.path.exists(a) and os.path.exists(b)):
            continue
        result = M.compare_dumps(a, b)
        open(f"{OUT_DIR}/{name}-compare.txt", "w").write(result)
        print(f"== {name}: {result.splitlines()[-1]}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["compare"]:
        compare(list(SC) if sys.argv[2:] == ["all"] else sys.argv[2:])
    else:
        sys.exit(__doc__)
