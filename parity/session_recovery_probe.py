"""이어받은 세션의 모델이 사라졌을 때(원본 `resolveMissingSessionModelRecovery`) 원본 대 재구현 대조.

장면마다 홈을 새로 깔고 (1) `--model p/gone`으로 세션을 하나 만든 뒤 (2) models.yml에서 `gone`을 빼고
`-c -p`로 이어받는다. 모의 상류가 받은 모델 id, 종료 코드, stdout/stderr, 두 번째 실행이 세션에 더한 항목을 견준다.

실행: python3 -B parity/session_recovery_probe.py [--only 이름,...] [-v]
"""
import glob, json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from transform_switch_probe import ORIG, RUST, comp_reply  # noqa: E402

PORT = 19311
BASE = "/tmp/srcv"
U = f"http://127.0.0.1:{PORT}"
STATE = {"models": []}
REPLY = comp_reply("답")


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"object":"list","data":[]}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        try:
            STATE["models"].append(json.loads(body).get("model"))
        except ValueError:
            STATE["models"].append(None)
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        try:
            self.wfile.write(REPLY)
            self.wfile.flush()
        except OSError:
            pass
        self.close_connection = True


def yml(models, profiles="", other="", reasoning=False):
    out = f"providers:\n  p:\n    baseUrl: {U}/v1\n    apiKey: sk-lit\n    api: openai-completions\n    models:\n"
    for m in models:
        out += f"      - {{id: {m}, name: {m}, reasoning: {'true' if reasoning else 'false'}, input: [text], contextWindow: 200000, maxTokens: 32000}}\n"
    if other:
        out += other
    return out + profiles


MINE = "profiles:\n  mine:\n    display_name: Mine\n    required_providers: [p]\n    model_mapping:\n      default: p/m2\n"
MINE_HIGH = "profiles:\n  mine:\n    display_name: Mine\n    required_providers: [p]\n    model_mapping:\n      default: p/m2:high\n"
MINE_GONE = "profiles:\n  mine:\n    display_name: Mine\n    required_providers: [p]\n    model_mapping:\n      default: p/zz\n"
Q = f"  q:\n    baseUrl: {U}/v1\n    apiKey: sk-lit\n    api: openai-completions\n    models:\n      - {{id: qm, name: qm, reasoning: false, input: [text], contextWindow: 200000, maxTokens: 32000}}\n"

# (이름, 첫 실행 models.yml, 첫 실행 config 추가, 두 번째 models.yml, 두 번째 config 추가, 두 번째 추가 인자)
CASES = [
    ("durable", yml(["gone", "m", "m2"], MINE), "", yml(["m", "m2"], MINE), "modelProfile:\n  default: mine\n", []),
    ("durable-from-start", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\n", yml(["m", "m2"], MINE), "modelProfile:\n  default: mine\n", []),
    ("durable-thinking", yml(["gone", "m", "m2"], MINE_HIGH), "", yml(["m", "m2"], MINE_HIGH), "modelProfile:\n  default: mine\n", []),
    ("no-durable", yml(["gone", "m", "m2"], MINE), "", yml(["m", "m2"], MINE), "", []),
    ("durable-unresolvable", yml(["gone", "m", "m2"], MINE_GONE), "", yml(["m", "m2"], MINE_GONE), "modelProfile:\n  default: mine\n", []),
    ("durable-use-current", yml(["gone", "m", "m2"], MINE), "", yml(["m", "m2"], MINE), "modelProfile:\n  default: mine\nsession:\n  resumeModelBehavior: useCurrentDefault\n", []),
    ("durable-explicit-model", yml(["gone", "m", "m2"], MINE), "", yml(["m", "m2"], MINE), "modelProfile:\n  default: mine\n", ["--model", "p/m"]),
    ("durable-gone-provider", yml(["gone", "m", "m2"], MINE, Q), "", f"providers:\n{Q}" + MINE.replace("[p]", "[q]").replace("p/m2", "q/qm"), "modelProfile:\n  default: mine\n", []),
    ("restorable-durable", yml(["gone", "m", "m2"], MINE), "", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\n", []),
    ("restorable-durable-from-start", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\n", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\n", []),
    ("restorable-durable-use-current", yml(["gone", "m", "m2"], MINE), "", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\nsession:\n  resumeModelBehavior: useCurrentDefault\n", []),
    ("restorable-durable-explicit", yml(["gone", "m", "m2"], MINE), "", yml(["gone", "m", "m2"], MINE), "modelProfile:\n  default: mine\n", ["--model", "p/m"]),
    ("restorable-reasoning", yml(["gone", "m", "m2"], MINE_HIGH, reasoning=True), "", yml(["gone", "m", "m2"], MINE_HIGH, reasoning=True), "modelProfile:\n  default: mine\n", []),
    ("restorable-reasoning-low", yml(["gone", "m", "m2"], MINE_HIGH, reasoning=True), "", yml(["gone", "m", "m2"], MINE_HIGH, reasoning=True), "modelProfile:\n  default: mine\n", [], ["--thinking", "low"]),
    ("restorable-reasoning-plain", yml(["gone", "m", "m2"], MINE, reasoning=True), "", yml(["gone", "m", "m2"], MINE, reasoning=True), "modelProfile:\n  default: mine\n", [], ["--thinking", "low"]),
    ("durable-reasoning-low", yml(["gone", "m", "m2"], MINE_HIGH, reasoning=True), "", yml(["m", "m2"], MINE_HIGH, reasoning=True), "modelProfile:\n  default: mine\n", [], ["--thinking", "low"]),
    ("resume-thinking-flag", yml(["gone", "m", "m2"], MINE, reasoning=True), "", yml(["gone", "m", "m2"], MINE, reasoning=True), "modelProfile:\n  default: mine\n", ["--thinking", "medium"]),
    ("resume-thinking-flag-noprofile", yml(["gone", "m", "m2"], "", reasoning=True), "", yml(["gone", "m", "m2"], "", reasoning=True), "", ["--thinking", "medium"]),
    ("resume-thinking-flag-plain", yml(["gone", "m", "m2"]), "", yml(["gone", "m", "m2"]), "", ["--thinking", "high"]),
    ("durable-roles", yml(["gone", "m", "m2"], MINE), "", yml(["m", "m2"], MINE), "modelProfile:\n  default: mine\nmodelRoles:\n  default: p/m\n", []),
]

BASE_CFG = "startup:\n  checkUpdate: false\nretry:\n  enabled: false\n"


def entries(path):
    out = []
    for line in open(path, encoding="utf-8"):
        try:
            e = json.loads(line)
        except ValueError:
            continue
        t = e.get("type")
        item = {"type": t}
        for k in ("provider", "modelId", "model", "thinkingLevel", "profileName", "name", "role", "customType"):
            if k in e:
                item[k] = e[k]
        if t == "message":
            m = e.get("message", {})
            item["role"] = m.get("role")
            for k in ("provider", "model"):
                if k in m:
                    item[k] = m[k]
        if t == "custom" and isinstance(e.get("data"), dict):
            item["data"] = {k: v for k, v in e["data"].items() if k not in ("timestamp", "id")}
        out.append(item)
    return out


def run(binary, case):
    name, yml1, cfg1, yml2, cfg2, extra = case[:6]
    first_extra = case[6] if len(case) > 6 else []
    shutil.rmtree(BASE, ignore_errors=True)
    agent, work = f"{BASE}/home/agent", f"{BASE}/work"
    os.makedirs(agent)
    os.makedirs(work)
    env = {"PATH": os.environ["PATH"], "HOME": f"{BASE}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb",
           "GJC_MODEL_PRESET_REGISTRY_DISABLED": "1"}
    open(f"{agent}/models.yml", "w").write(yml1)
    open(f"{agent}/config.yml", "w").write(BASE_CFG + cfg1)
    STATE["models"] = []
    p1 = subprocess.run([binary, "-p", "--model", "p/gone", *first_extra, "첫 질문"], cwd=work, env=env, capture_output=True, timeout=120)
    first = STATE["models"][:]
    files = sorted(glob.glob(f"{agent}/sessions/**/*.jsonl", recursive=True))
    before = len(open(files[0], encoding="utf-8").read().splitlines()) if files else 0
    open(f"{agent}/models.yml", "w").write(yml2)
    open(f"{agent}/config.yml", "w").write(BASE_CFG + cfg2)
    STATE["models"] = []
    p2 = subprocess.run([binary, "-c", "-p", *extra, "둘째 질문"], cwd=work, env=env, capture_output=True, timeout=120)
    files2 = sorted(glob.glob(f"{agent}/sessions/**/*.jsonl", recursive=True))
    added = entries(files2[0])[before:] if files2 else []
    if os.environ.get("RAW") and files2:
        with open(f"/tmp/srcv-raw-{name}-{os.path.basename(binary)}.jsonl", "w") as f:
            f.write("".join(open(files2[0], encoding="utf-8").readlines()))
    return {
        "rc1": p1.returncode, "first": first, "sessions": len(files2),
        "rc": p2.returncode, "models": STATE["models"],
        "stdout": p2.stdout.decode(errors="replace").strip()[-600:], "stderr": p2.stderr.decode(errors="replace").strip()[-600:],
        "added": added,
    }


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    verbose = "-v" in sys.argv
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    same = total = 0
    for case in CASES:
        if only and case[0] not in only:
            continue
        total += 1
        a, b = run(ORIG, case), run(RUST, case)
        ok = a == b
        same += ok
        print(f"{'같음' if ok else '다름'} {case[0]}", flush=True)
        if not ok or verbose:
            print("  O", json.dumps(a, ensure_ascii=False))
            print("  R", json.dumps(b, ensure_ascii=False))
    srv.shutdown()
    print(f"{same}/{total}")


if __name__ == "__main__":
    main()
