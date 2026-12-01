#!/usr/bin/env python3
"""ollama-cloud 발견 비교: `/api/tags`의 `fetchWithRetry` 재시도와 모델마다 `/api/show`로 능력·컨텍스트를 채우는 경로.
격리 HOME에서 `OLLAMA_CLOUD_API_KEY` + `OLLAMA_CLOUD_BASE_URL`(모의, 경우마다 경로 접두가 다름)만 주고
`--list-models ollama-cloud`를 원본과 gjcn으로 돌려 요청 목록(정렬)·models.db `model_cache` 행·목록 줄을 비교한다.
실행: tmux-sandbox 안에서 `python3 parity/ollama_cloud_probe.py [경우…]` → `parity/out/ollama-cloud/<경우>.{orig,rust}.txt`.
"""
import difflib, http.server, json, os, re, shutil, sqlite3, subprocess, sys, threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
OUT = f"{ROOT}/parity/out/ollama-cloud"
SEEN = []
COUNTS = {}

TAGS = {"models": [
    {"name": "gpt-oss:120b", "model": "gpt-oss:120b"},
    {"name": "Live Seven", "model": "live:7b"},
    {"model": "plain:1b"},
    {"name": "only-name:2b"},
    {"model": "vision:3b"},
    {"model": "strcap:4b"},
]}
SHOW = {
    "gpt-oss:120b": (200, {"capabilities": ["completion", "tools"], "model_info": {"general.architecture": "gptoss", "gptoss.context_length": 65536}}),
    "live:7b": (200, {"capabilities": ["completion", "thinking", "vision"], "model_info": {"x.num_ctx": "8", "qwen3.context_window": 40960}}),
    "plain:1b": (500, {"error": "boom"}),
    "only-name:2b": (200, {"capabilities": [], "model_info": {}}),
    "vision:3b": (200, {"capabilities": ["vision"]}),
    "strcap:4b": (200, {"capabilities": "thinking", "model_info": {"llama.context_length": 262144}}),
}
# 경우: 첫 요청들의 tags 응답 순서(마지막 값을 되풀이). 값은 (상태, 헤더, 본문).
OK = (200, {}, TAGS)
CASES = {
    "show": [OK],
    "retry": [(503, {"Retry-After": "0"}, {}), (429, {}, "Please retry in 100ms"), OK],
    "giveup-404": [(404, {}, {})],
    "hint-too-long": [(429, {"Retry-After": "61"}, {}), OK],
    "bad-shape": [(200, {}, {"models": {"a": 1}})],
}


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, status, headers, body):
        raw = body.encode() if isinstance(body, str) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        case = self.path.split("/")[1]
        SEEN.append(("GET", self.path, self.headers.get("Authorization"), self.headers.get("Accept")))
        n = COUNTS.get(case, 0)
        COUNTS[case] = n + 1
        seq = CASES.get(case, [OK])
        self.reply(*seq[min(n, len(seq) - 1)])

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        SEEN.append(("POST", self.path, self.headers.get("Authorization"), self.headers.get("Content-Type"), body))
        model = json.loads(body).get("model")
        status, payload = SHOW.get(model, (404, {}))
        self.reply(status, {}, payload)


def run(kind, case, port):
    home = f"/tmp/ollama-cloud-probe-{kind}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc/agent")
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/.gjc/agent", "TERM": "dumb",
           "OLLAMA_CLOUD_API_KEY": "oc-probe-key", "OLLAMA_CLOUD_BASE_URL": f"http://127.0.0.1:{port}/{case}/api/"}
    exe = ORIG if kind == "orig" else RUST
    start = len(SEEN)
    COUNTS.pop(case, None)
    r = subprocess.run([exe, "--list-models", "ollama-cloud"], env=env, cwd=home, capture_output=True, text=True, timeout=180)
    lines = [f"rc={r.returncode}\n"]
    lines.extend(f"req {x}\n" for x in sorted(SEEN[start:], key=repr))
    db_path = f"{home}/.gjc/agent/models.db"
    if os.path.exists(db_path):
        db = sqlite3.connect(db_path)
        cols = [c[1] for c in db.execute("pragma table_info(model_cache)")]
        for row in db.execute("select * from model_cache order by provider_id"):
            rec = dict(zip(cols, row))
            for k, v in rec.items():
                if isinstance(v, str) and v.startswith(("[", "{")):
                    try:
                        v = json.loads(v)
                    except ValueError:
                        pass
                lines.append(f"cache {k}={json.dumps(v, sort_keys=False, ensure_ascii=False) if not isinstance(v, str) else v}\n")
        db.close()
    lines.extend(l + "\n" for l in r.stdout.splitlines())
    lines.extend(l + "\n" for l in r.stderr.splitlines()[:2])
    shutil.rmtree(home, ignore_errors=True)
    return [re.sub(r"[0-9a-f-]{36}", "<uuid>", re.sub(r"\d{13}", "<ts>", l)).replace(str(port), "<P>") for l in lines]


def main():
    http.server.ThreadingHTTPServer.allow_reuse_address = True
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    os.makedirs(OUT, exist_ok=True)
    total = 0
    for case in sys.argv[1:] or list(CASES):
        result = {kind: run(kind, case, port) for kind in ["orig", "rust"]}
        for kind, text in result.items():
            with open(f"{OUT}/{case}.{kind}.txt", "w") as f:
                f.writelines(text)
        diff = list(difflib.unified_diff(result["orig"], result["rust"], n=0))
        n = max(0, len(diff) - 2) if diff else 0
        total += n
        print(f"{case} 차이 {n}")
    print(f"합계 차이 {total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
