"""`/provider`(원본 `slash-commands/builtin-registry.ts` 2042~2181)의 원본 대비 대조.

원본 `/provider`는 `handleTui`만 있고 `localHeadless`가 없어 print 모드(`-p`)에서는
슬래시 명령으로 처리되지 않는다(프롬프트로 넘어가 "No models available"가 나온다). gjcn도
print 모드에서 내장 슬래시 명령을 처리하지 않으므로 두 쪽의 `-p "/provider ..."` 출력이
바이트로 같아야 한다.

`/provider add`의 쓰기·검증 로직은 원본이 `gjc setup provider` CLI에도 쓰는 것과 같은
`addApiCompatibleProvider`를 돌리므로, 그 CLI를 오라클로 삼아 케이스별 출력·종료 코드·
쓰인 models.yml을 기록한다. gjcn은 `setup` 서브커맨드가 아직 없고(`/provider add`는 TUI
전용), 같은 로직은 `cargo test -p gjc-cli provider_cmd`의 골든 문자열로 고정한다.

실행: `python3 -B parity/provider_cmd_probe.py`
출력: /tmp/provider-cmd-probe.json
"""
import http.server, json, os, shutil, subprocess, sys, threading

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
BASE = "/tmp/provider-cmd-probe"
OUT = "/tmp/provider-cmd-probe.json"
MOCK_PORT = 18797

SLASH_VARIANTS = [
    "/provider",
    "/provider help",
    "/provider status",
    "/provider login",
    "/provider login anthropic",
    "/provider add --preset minimax",
    "/provider add --api-key SECRET --provider x --compat openai --base-url https://x/v1 --model m",
    "/provider bogus",
]

SETUP_CASES = [
    ("missing-all", []),
    ("preset-minimax", ["--preset", "minimax"]),
    ("preset-alias-zai", ["--preset", "zai"]),
    ("preset-alibaba", ["--preset", "alibaba"]),
    ("preset-dup", ["--preset", "minimax"], {"pre": ["--preset", "minimax"]}),
    ("preset-dup-force", ["--preset", "minimax", "--force"], {"pre": ["--preset", "minimax"]}),
    ("preset-model-error", ["--preset", "minimax", "--model", "x"]),
    ("preset-compat-error", ["--preset", "minimax", "--compat", "anthropic"]),
    ("preset-env-error", ["--preset", "minimax", "--api-key-env", "OTHER"]),
    ("preset-discover-error", ["--preset", "minimax", "--discover"]),
    ("preset-param-missing", ["--preset", "litellm"]),
    ("preset-unknown", ["--preset", "bogus"]),
    ("custom-openai", ["--compat", "openai", "--provider", "foo", "--base-url", "https://api.foo.test/v1", "--api-key-env", "FOO_KEY", "--model", "m1,m2"]),
    ("custom-anthropic-local", ["--compat", "anthropic", "--provider", "bar", "--base-url", "http://127.0.0.1:8080/v1", "--api-key-env", "BAR_KEY", "--model", "m3"]),
    ("compat-bad", ["--compat", "bogus", "--provider", "x", "--base-url", "https://x/v1", "--api-key-env", "K", "--model", "m"]),
    ("provider-id-bad", ["--compat", "openai", "--provider", "bad/id", "--base-url", "https://x/v1", "--api-key-env", "K", "--model", "m"]),
    ("provider-id-upper", ["--compat", "openai", "--provider", "FOO2", "--base-url", "https://x/v1", "--api-key-env", "K", "--model", "m"]),
    ("base-url-http-remote", ["--compat", "openai", "--provider", "x", "--base-url", "http://remote.test/v1", "--api-key-env", "K", "--model", "m"]),
    ("base-url-bad", ["--compat", "openai", "--provider", "x", "--base-url", "notaurl", "--api-key-env", "K", "--model", "m"]),
    ("env-name-bad", ["--compat", "openai", "--provider", "x", "--base-url", "https://x/v1", "--api-key-env", "1BAD", "--model", "m"]),
    ("no-models", ["--compat", "openai", "--provider", "x", "--base-url", "https://x/v1", "--api-key-env", "K"]),
    ("raw-api-key", ["--compat", "openai", "--provider", "x", "--base-url", "https://x/v1", "--api-key", "SECRET", "--model", "m"]),
    ("param-litellm-ok", ["--preset", "litellm", "--base-url", "http://127.0.0.1:19000/v1"]),
    ("param-litellm-env", ["--preset", "litellm", "--base-url", "http://127.0.0.1:19000/v1", "--api-key-env", "LITELLM_API_KEY"]),
    ("discover-nokey", ["--compat", "openai", "--provider", "dx", "--base-url", f"http://127.0.0.1:{MOCK_PORT}", "--api-key-env", "FOO_KEY", "--discover"]),
    ("discover-ok", ["--compat", "openai", "--provider", "dx", "--base-url", f"http://127.0.0.1:{MOCK_PORT}", "--api-key-env", "FOO_KEY", "--discover"], {"env": {"FOO_KEY": "abc"}}),
    ("discover-models-unreachable", ["--compat", "openai", "--provider", "dy", "--base-url", "http://127.0.0.1:59999", "--api-key-env", "FOO_KEY", "--discover", "--model", "m1"]),
    ("discover-non-openai", ["--compat", "anthropic", "--provider", "x", "--base-url", "http://127.0.0.1:9000", "--api-key-env", "K", "--discover"]),
]


def run(bin_path, argv, home, extra_env=None, cwd="/tmp"):
    env = {
        "HOME": home,
        "GJC_CODING_AGENT_DIR": f"{home}/.gjc/agent",
        "PATH": "/usr/bin:/bin:/usr/local/bin",
        "TERM": "dumb",
        "USER": "root",
    }
    if extra_env:
        env.update(extra_env)
    try:
        p = subprocess.run([bin_path] + argv, env=env, cwd=cwd, capture_output=True, text=True, timeout=90)
        return {"code": p.returncode, "stdout": p.stdout, "stderr": p.stderr}
    except subprocess.TimeoutExpired as e:
        return {"code": -1, "stdout": e.stdout or "", "stderr": "TIMEOUT"}


def fresh_home(name):
    home = f"{BASE}/{name}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    return home


def models_yml(home):
    p = f"{home}/.gjc/agent/models.yml"
    return open(p).read() if os.path.exists(p) else None


class _ModelsMock(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/v1/models":
            body = json.dumps({"data": [{"id": "z-model"}, {"id": "a-model"}, {"id": "bad id\n"}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()

    def log_message(self, *a):
        pass


def main():
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(BASE, exist_ok=True)
    server = http.server.HTTPServer(("127.0.0.1", MOCK_PORT), _ModelsMock)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    report = {"print_mode": [], "setup_provider_orig": [], "setup_provider_rust": [], "notes": []}

    # 1) print 모드: `/provider`는 양쪽 모두 처리되지 않는다(모델 선택 경로로 넘어간다).
    for args in SLASH_VARIANTS:
        h1 = fresh_home("print-orig")
        h2 = fresh_home("print-rust")
        orig = run(ORIG, ["-p", args], h1)
        rust = run(RUST, ["-p", args], h2)
        # 경로 안에 홈이 박히는 줄은 홈을 치환해 비교한다.
        norm = lambda s, h: s.replace(h, "$HOME")
        report["print_mode"].append({
            "args": args,
            "orig": {**orig, "stdout": norm(orig["stdout"], h1), "stderr": norm(orig["stderr"], h1)},
            "rust": {**rust, "stdout": norm(rust["stdout"], h2), "stderr": norm(rust["stderr"], h2)},
            "equal": orig["code"] == rust["code"] and norm(orig["stdout"], h1) == norm(rust["stdout"], h2) and norm(orig["stderr"], h1) == norm(rust["stderr"], h2),
        })

    # 2) 원본 `setup provider` 오라클(슬래시 `/provider add`와 같은 addApiCompatibleProvider).
    for case in SETUP_CASES:
        name, argv = case[0], case[1]
        opts = case[2] if len(case) > 2 else {}
        home = fresh_home(f"setup-{name}")
        if "pre" in opts:
            run(ORIG, ["setup", "provider"] + opts["pre"], home)
        res = run(ORIG, ["setup", "provider"] + argv, home, extra_env=opts.get("env"))
        report["setup_provider_orig"].append({
            "name": name, "argv": argv,
            "code": res["code"], "stdout": res["stdout"].replace(home, "$HOME"), "stderr": res["stderr"].replace(home, "$HOME"),
            "models_yml": models_yml(home),
        })
        res2 = run(RUST, ["setup", "provider"] + argv, home, extra_env=opts.get("env"))
        report["setup_provider_rust"].append({"name": name, "code": res2["code"], "stdout": res2["stdout"], "stderr": res2["stderr"]})

    report["notes"].append("/provider는 원본도 localHeadless가 없어 print 모드에서 처리되지 않는다(둘 다 모델 경로로 넘어간다).")
    report["notes"].append("gjcn은 `setup` 서브커맨드가 없어 오라클의 add 경로는 `cargo test -p gjc-cli provider_cmd`의 골든 문자열로 고정한다.")
    report["notes"].append("TUI 대조(`/provider` 선택기·`show_status` 출력)는 이 스크립트 범위 밖이다.")

    with open(OUT, "w") as f:
        json.dump(report, f, ensure_ascii=False, indent=2)
    mismatches = [c for c in report["print_mode"] if not c["equal"]]
    print(f"print_mode equal={len(report['print_mode']) - len(mismatches)}/{len(report['print_mode'])}")
    for m in mismatches:
        print("MISMATCH:", m["args"], m["orig"]["code"], m["rust"]["code"])
    print(f"setup cases: {len(report['setup_provider_orig'])} -> {OUT}")


if __name__ == "__main__":
    sys.exit(main())
