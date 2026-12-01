#!/usr/bin/env python3
"""전역 시작 인증 설정 대조(원본 `resolveStartupAuthConfig`, `session/startup-auth-config.ts`).

`config.yml`의 `auth.credentialPins`·`auth.credentialPinStoreIdentity`·`auth.credentialPreferences`·`auth.credentialRankingMode`와
`auth.broker`·`auth.gateway` 모양 검사, 옛 점 표기 키 거절, 루트·YAML 오류를 본다.
모의 openai-completions 서버(`cred_rotation_probe`의 것)가 요청의 Authorization 키를 적어 두므로 어느 저장 행이 쓰였는지 보인다.
비교: 종료 코드, 요청 키 순서, json 이벤트(메시지 끝·자동 재시도), 텍스트 모드 stdout·stderr.

  python3 -B parity/cred_config_probe.py [--only a,b] [-v]
"""
import json, os, shutil, subprocess, sys, threading, time
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cred_rotation_probe as cr  # noqa: E402

PORT = 19443
cr.PORT = PORT
BASE_CFG = "startup:\n  checkUpdate: false\nretry:\n  requestMaxRetries: 0\n"


def oauth(n, accounts=False):
    exp = int((time.time() + 86400) * 1000)
    rows = []
    for c in "abc"[:n]:
        d = {"type": "oauth", "access": f"tok-{c}", "refresh": "r", "expires": exp, "email": f"{c}@b.c"}
        if accounts:
            d["accountId"] = f"acc-{c}"
        rows.append(("oauth", d))
    return rows


API3 = cr.api_rows(3)
OA3 = oauth(3)

# 이름 → (자격 행, 응답 차례, 추가 인수, config.yml 본문(None이면 BASE_CFG + auth 줄), auth 줄)
# `{db}`는 그 실행의 agent.db 절대 경로로 바뀐다.
SCENES = {
    "pin-id-nostore": (API3, [], [], None, "auth:\n  credentialPins:\n    cp: id:2\n"),
    "pin-id-store": (API3, [], [], None, "auth:\n  credentialPinStoreIdentity: local:{db}\n  credentialPins:\n    cp: id:2\n"),
    "pin-id-badstore": (API3, [], [], None, "auth:\n  credentialPinStoreIdentity: local:/elsewhere/agent.db\n  credentialPins:\n    cp: id:2\n"),
    "pin-id-missing": (API3, [], [], None, "auth:\n  credentialPinStoreIdentity: local:{db}\n  credentialPins:\n    cp: id:9\n"),
    "pin-email": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: email:b@b.c\n"),
    "pin-email-case": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: '  email:B@B.c '\n"),
    "pin-email-nomatch": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: email:z@b.c\n"),
    "pin-other-provider": (OA3, [], [], None, "auth:\n  credentialPins:\n    zz: email:c@b.c\n"),
    "pin-cli-override": (OA3, [], ["--credential", "cp/email:a@b.c"], None, "auth:\n  credentialPins:\n    cp: email:b@b.c\n"),
    "pin-cli-noprov": (OA3, [], ["--credential", "email:a@b.c"], None, "auth:\n  credentialPins:\n    cp: email:b@b.c\n"),
    "pin-prefer-flag": (OA3, [], ["--prefer-credential", "cp/email:a@b.c"], None, "auth:\n  credentialPins:\n    cp: email:b@b.c\n"),
    "pin-429": (OA3, ["429", "429"], [], None, "auth:\n  credentialPins:\n    cp: email:b@b.c\n"),
    "pin-invalid": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: bogus\n"),
    "pin-bare-email": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: c@b.c\n"),
    "pin-project": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: project:p1\n"),
    "pin-id0": (API3, [], [], None, "auth:\n  credentialPins:\n    cp: id:0\n"),
    "pin-notmap": (OA3, [], [], None, "auth:\n  credentialPins: [a]\n"),
    "pin-number": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: 3\n"),
    "pin-emptyprov": (OA3, [], [], None, "auth:\n  credentialPins:\n    ' ': email:c@b.c\n"),
    "pref-order": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: [b@b.c, a@b.c]\n"),
    "pref-single": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: email:b@b.c\n"),
    "pref-cap": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp:\n      - b@b.c: 50\n      - a@b.c\n"),
    "pref-cap100": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp:\n      - b@b.c: 100\n"),
    "pref-missing": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: [z@b.c, a@b.c]\n"),
    "pref-429": (OA3, ["429", "429"], [], None, "auth:\n  credentialPreferences:\n    cp: [b@b.c, a@b.c]\n"),
    "pref-prefer-flag": (OA3, [], ["--prefer-credential", "cp/email:a@b.c"], None, "auth:\n  credentialPreferences:\n    cp: [b@b.c]\n"),
    "pref-account": (oauth(3, True), [], [], None, "auth:\n  credentialPreferences:\n    cp: [account:acc-b]\n"),
    "pref-dup-row": (oauth(3, True), [], [], None, "auth:\n  credentialPreferences:\n    cp: [b@b.c, account:acc-b]\n"),
    "pref-dup-entry": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: [c@b.c, email:C@b.c]\n"),
    "pref-id": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: [id:1]\n"),
    "pref-cap0": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp:\n      - c@b.c: 0\n"),
    "pref-cap-str": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp:\n      - c@b.c: '50'\n"),
    "pref-twokeys": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp:\n      - {c@b.c: 50, a@b.c: 20}\n"),
    "pref-empty": (OA3, [], [], None, "auth:\n  credentialPreferences:\n    cp: []\n"),
    "pref-notmap": (OA3, [], [], None, "auth:\n  credentialPreferences: c@b.c\n"),
    "pref-and-pin": (OA3, [], [], None, "auth:\n  credentialPins:\n    cp: email:a@b.c\n  credentialPreferences:\n    cp: [b@b.c]\n"),
    "ranking-bad": (OA3, [], [], None, "auth:\n  credentialRankingMode: fast\n"),
    "ranking-ok": (OA3, [], [], None, "auth:\n  credentialRankingMode: earliest-reset\n"),
    "auth-notmap": (OA3, [], [], None, "auth: 5\n"),
    "auth-null": (OA3, [], [], None, "auth:\n"),
    "broker-bad": (OA3, [], [], None, "auth:\n  broker: 5\n"),
    "broker-url-num": (OA3, [], [], None, "auth:\n  broker:\n    url: 1\n"),
    "gateway-bad": (OA3, [], [], None, "auth:\n  gateway:\n    token: [x]\n"),
    "legacy-key": (OA3, [], [], None, "auth.credentialPins:\n  cp: email:c@b.c\n"),
    "legacy-two": (OA3, [], [], None, "auth.credentialRankingMode: balanced\nauth.broker.url: http://x\n"),
    "root-list": (OA3, [], [], "- a\n- b\n", ""),
    "bad-yaml": (OA3, [], [], "auth: [\n", ""),
    "empty-file": (OA3, [], [], "   \n", ""),
    "comment-only": (OA3, [], [], "# only a comment\n", ""),
    "unreadable": (OA3, [], [], "<DIR>", ""),
}

# `--version`·`--list-models`도 시작 인증 설정을 먼저 읽는다(원본 `main.ts` 2228).
CMD_SCENES = {
    "version-pin-invalid": ("pin-invalid", ["--version"]),
    "list-models-legacy": ("legacy-key", ["--list-models", "cp"]),
}


def clean_err(text):
    """처리 안 된 예외는 메시지만 남긴다: 스택(`    at …`)·crash 기록 줄을 빼고, 원본이 스택 머리로 되풀이하는 여러 줄 메시지 꼬리를 접는다."""
    lines = [l for l in text.split("\n") if not l.startswith("    at ") and "crash recorded at" not in l]
    for i, l in enumerate(lines):
        if l.startswith("[Uncaught Exception] "):
            tail = lines[i + 1:]
            while tail and tail[-1] == "":
                tail.pop()
            half = len(tail) // 2
            if len(tail) % 2 == 0 and half > 0 and tail[:half] == tail[half:]:
                tail = tail[:half]
            lines = lines[:i + 1] + tail + [""]
            break
    return "\n".join(lines)


def run(binary, label, name, mode, argv=None):
    rows, plan, extra, raw_cfg, auth = SCENES[name]
    base = f"/tmp/credcfg-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent)
    os.makedirs(work)
    db = f"{agent}/agent.db"
    open(f"{agent}/models.yml", "w").write(cr.MODELS.format(port=PORT, key_line="    apiKeyEnv: CP_KEY_UNSET\n"))
    cfg = raw_cfg if raw_cfg is not None else BASE_CFG + auth.replace("{db}", db)
    if cfg == "<DIR>":
        os.makedirs(f"{agent}/config.yml")
    else:
        open(f"{agent}/config.yml", "w").write(cfg)
    sql = cr.SCHEMA + "".join(
        "INSERT INTO auth_credentials(provider, credential_type, data) VALUES ('cp','{}','{}');".format(k, json.dumps(d).replace("'", "''")) for k, d in rows
    )
    subprocess.run(["sqlite3", db, sql], check=True)
    with cr.LOCK:
        cr.STATE["plan"] = list(plan)
        cr.STATE["keys"] = []
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    if argv is None:
        cmd = [binary, "-p", "--mode", mode, "--no-session", "--provider-session-id", "probe-session-1", "--model", "cp/c", *extra, "hi"]
    else:
        cmd = [binary, *argv]
    p = subprocess.run(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
    out = {"exit": p.returncode, "keys": list(cr.STATE["keys"])}
    if mode == "json":
        evs = []
        for line in p.stdout.decode(errors="replace").splitlines():
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            n = cr.norm_event(ev)
            if n is not None:
                evs.append(json.loads(cr.mask(json.dumps(n, ensure_ascii=False))))
        out["events"] = evs
        out["stderr"] = clean_err(cr.mask(p.stderr.decode(errors="replace")))
    else:
        out["stdout"] = cr.mask(p.stdout.decode(errors="replace"))
        out["stderr"] = clean_err(cr.mask(p.stderr.decode(errors="replace")))
    if argv is not None and "--version" in argv:
        out["stdout"] = "<버전>" if p.returncode == 0 else out["stdout"]
    return out


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), cr.H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    verbose = "-v" in sys.argv
    ok = total = 0
    jobs = [(name, mode, None) for name in SCENES for mode in ("json", "text")]
    jobs += [(name, "text", (scene, argv)) for name, (scene, argv) in CMD_SCENES.items()]
    for name, mode, cmd in jobs:
        if only and name not in only:
            continue
        scene, argv = cmd if cmd else (name, None)
        a, b = run(cr.ORIG, "orig", scene, mode, argv), run(cr.RUST, "rust", scene, mode, argv)
        same = a == b
        total += 1
        ok += same
        print(f"{name}/{mode}: {'같음' if same else '다름'}", flush=True)
        if not same or verbose:
            print("   orig", json.dumps(a, ensure_ascii=False))
            print("   rust", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
