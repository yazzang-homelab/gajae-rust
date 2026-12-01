#!/usr/bin/env python3
"""남은 설명자 공급자 발견 조사: 공급자마다 격리 HOME에서 환경 키 + 일반 `<NAME>_BASE_URL`(모의)만 주고 `--list-models <공급자>`를
원본과 gjcn으로 돌려 요청(경로·인증 헤더)·models.db 행(authoritative, dynamic ids, 출처 종류)·목록 줄을 비교한다.
모의 `/…/models`는 번들 첫 모델 id와 `zz-only`를 OpenAI 형식(`data[].id`)으로 돌려준다.
실행: tmux-sandbox 안에서 `python3 parity/discovery_survey.py [공급자…]` → `parity/out/discovery-survey/<공급자>.{orig,rust}.txt`, 공급자별 차이 줄 수.
"""
import difflib, http.server, json, os, re, shutil, sqlite3, subprocess, sys, threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
OUT = f"{ROOT}/parity/out/discovery-survey"
BUNDLED = json.load(open(f"{ROOT}/gjcn/crates/gjc-session/data/models.json"))
SEEN = []
KEYS = {
    "alibaba-token-plan": "ALIBABA_TOKEN_PLAN_API_KEY", "fireworks": "FIREWORKS_API_KEY", "firepass": "FIREPASS_API_KEY",
    "nanogpt": "NANO_GPT_API_KEY", "opencode-zen": "OPENCODE_API_KEY", "opencode-go": "OPENCODE_API_KEY", "commandcode-goat": "CMD_API_KEY",
    "openrouter": "OPENROUTER_API_KEY", "kilo": "KILO_API_KEY", "vercel-ai-gateway": "AI_GATEWAY_API_KEY", "ollama-cloud": "OLLAMA_CLOUD_API_KEY",
    "cloudflare-ai-gateway": "CLOUDFLARE_AI_GATEWAY_API_KEY", "kimi-code": "KIMI_API_KEY", "synthetic": "SYNTHETIC_API_KEY", "venice": "VENICE_API_KEY",
    "litellm": "LITELLM_API_KEY", "moonshot": "MOONSHOT_API_KEY", "xiaomi": "XIAOMI_API_KEY", "zenmux": "ZENMUX_API_KEY",
    "opengateway": "OPENGATEWAY_API_KEY", "bizrouter": "BIZROUTER_API_KEY", "zai": "ZAI_API_KEY", "jetbrains-junie": "JUNIE_API_KEY", "google": "GEMINI_API_KEY",
}


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        auth = self.headers.get("Authorization") or self.headers.get("x-api-key")
        SEEN.append(("GET", re.sub(r"key=[^&]*", "key=<k>", self.path), auth and auth[:12]))
        provider = self.path.split("/")[1]
        first = next(iter(BUNDLED.get(provider, {})), None)
        data = [{"id": i, "object": "model"} for i in [first, "zz-only"] if i]
        body = json.dumps({"object": "list", "data": data}).encode()
        if provider == "google":
            # Gemini 형식: 쪽 넘김 한 번, 생성 미지원 항목 하나.
            page2 = "pageToken=" in self.path
            items = [{"name": f"models/{i}", "supportedGenerationMethods": ["generateContent"], "inputTokenLimit": 50000} for i in ([first] if page2 else ["zz-only"]) if i]
            items.append({"name": "models/embed-x", "supportedGenerationMethods": ["embedContent"]})
            body = json.dumps({"models": items, **({} if page2 else {"nextPageToken": "p2"})}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def base_env(provider):
    if provider == "google":
        return "GOOGLE_BASE_URL"
    return re.sub(r"[^A-Za-z0-9]+", "_", provider).upper() + "_BASE_URL"


def run(kind, provider, port):
    home = f"/tmp/discovery-survey-{kind}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc/agent")
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/.gjc/agent", "TERM": "dumb",
           KEYS[provider]: "sk-survey-key", base_env(provider): f"http://127.0.0.1:{port}/{provider}/v1"}
    exe = ORIG if kind == "orig" else RUST
    start = len(SEEN)
    r = subprocess.run([exe, "--list-models", provider], env=env, cwd=home, capture_output=True, text=True, timeout=120)
    lines = [f"rc={r.returncode} requests={sorted(SEEN[start:])}\n"]
    db_path = f"{home}/.gjc/agent/models.db"
    if os.path.exists(db_path):
        db = sqlite3.connect(db_path)
        for p, a, ids, prov in db.execute("select provider_id, authoritative, dynamic_model_ids, dynamic_model_provenance from model_cache order by provider_id"):
            kind_ = re.sub(r"[0-9a-f-]{36}$", "<uuid>", prov) if prov and prov.startswith("gajae:") else (prov and "sha:" + prov[:12])
            lines.append(f"cache {(p, a, ids, kind_)}\n")
        db.close()
    lines.extend(l + "\n" for l in r.stdout.splitlines())
    lines.extend(l + "\n" for l in r.stderr.splitlines()[:2])
    shutil.rmtree(home, ignore_errors=True)
    return [re.sub(r"\d{13}", "", l).replace(str(port), "<P>") for l in lines]


def main():
    http.server.ThreadingHTTPServer.allow_reuse_address = True
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    os.makedirs(OUT, exist_ok=True)
    total = 0
    for provider in sys.argv[1:] or list(KEYS):
        result = {kind: run(kind, provider, port) for kind in ["orig", "rust"]}
        for kind, text in result.items():
            with open(f"{OUT}/{provider}.{kind}.txt", "w") as f:
                f.writelines(text)
        diff = list(difflib.unified_diff(result["orig"], result["rust"], n=0))
        n = max(0, len(diff) - 2) if diff else 0
        total += n
        print(f"{provider} 차이 {n}")
    print(f"합계 차이 {total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
