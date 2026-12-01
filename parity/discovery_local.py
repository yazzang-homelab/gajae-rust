#!/usr/bin/env python3
"""자격 없이 찾는 설명자 공급자(vllm·sglang·opencodex) 발견·캐시 대조.

격리 HOME에서 원본과 gjcn을 차례로 돌린다. 모의 서버 둘을 띄운다.
- vllm: `VLLM_BASE_URL=http://127.0.0.1:<p>/v1`(루프백이라 자격 없이 찾는다). `/v1/models`는 `max_model_len`이 있는 모델 둘.
- opencodex: `OPENCODEX_HOME/runtime-port.json`이 가리키는 허브. `/healthz` 신원 확인 뒤 `/v1/models`.
- sglang: 주소를 주지 않아 기본 `127.0.0.1:30000`(아무도 없다) → 실패.
단계: list(세 공급자 목록) → p-vllm(`vllm/qwen-local`로 POST, 본문의 model) → list2(모의가 503일 때).
캐시 행은 (authoritative, dynamic_model_ids, 출처 종류)로 비교한다. 재사용 불가 출처의 uuid는 지운다.
실행: tmux-sandbox 안에서 `python3 parity/discovery_local.py` → `parity/out/discovery-local/{orig,rust}.txt`, 차이 줄 수 출력.
"""
import difflib, http.server, json, os, re, shutil, sqlite3, subprocess, sys, threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
OUT = f"{ROOT}/parity/out/discovery-local"
SEEN = []
MODE = {"fail": False}
PORTS = {}
SSE = (
    'data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"pong"},"finish_reason":null}]}\n\n'
    'data: {"id":"c","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}\n\n'
    "data: [DONE]\n\n"
)

RESP_SSE = "".join(
    f"event: {e['type']}\ndata: {json.dumps(e)}\n\n"
    for e in [
        {"type": "response.created", "response": {"id": "r1", "status": "in_progress", "output": []}},
        {"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "m1", "role": "assistant", "content": []}},
        {"type": "response.content_part.added", "item_id": "m1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": ""}},
        {"type": "response.output_text.delta", "item_id": "m1", "output_index": 0, "content_index": 0, "delta": "pong"},
        {"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "m1", "role": "assistant", "content": [{"type": "output_text", "text": "pong"}]}},
        {"type": "response.completed", "response": {"id": "r1", "status": "completed", "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}},
    ]
)


def handler(name):
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def reply(self, status, body, ctype="application/json"):
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            SEEN.append((name, "GET", self.path, self.headers.get("Authorization")))
            if MODE["fail"]:
                return self.reply(503, b"")
            if name == "ocx" and self.path == "/healthz":
                return self.reply(200, json.dumps({"ok": True, "version": "opencodex", "port": PORTS["ocx"]}).encode())
            if name == "ocx":
                data = [
                    {"id": "gpt-5.4", "displayName": "GPT 5.4 hub", "contextWindow": 272000, "maxTokens": 64000, "input": ["text", "image"]},
                    {"id": "plain", "reasoning": False, "capabilities": {"context_length": 32000}},
                    {"model": "by-model"},
                ]
                return self.reply(200, json.dumps({"data": data}).encode())
            data = [{"id": "qwen-local", "max_model_len": 40960}, {"id": "llama-x", "name": "Llama X"}]
            return self.reply(200, json.dumps({"object": "list", "data": data}).encode())

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            try:
                model = json.loads(body).get("model")
            except Exception:
                model = None
            SEEN.append((name, "POST", self.path, model, self.headers.get("Authorization")))
            self.reply(200, (RESP_SSE if self.path.endswith("/responses") else SSE).encode(), "text/event-stream")

    return H


def cache_rows(db_path):
    db = sqlite3.connect(db_path)
    rows = db.execute("select provider_id, authoritative, dynamic_model_ids, dynamic_model_provenance from model_cache where provider_id in ('vllm','sglang','opencodex') order by provider_id").fetchall()
    db.close()
    out = []
    for p, a, ids, prov in rows:
        kind = re.sub(r"[0-9a-f-]{36}$", "<uuid>", prov) if prov and prov.startswith("gajae:") else (prov and "sha:" + prov[:12])
        out.append((p, a, ids, kind))
    return out


def run(kind):
    MODE["fail"] = False
    home = f"/tmp/discovery-local-{kind}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc/agent")
    os.makedirs(f"{home}/ocx")
    with open(f"{home}/ocx/runtime-port.json", "w") as f:
        json.dump({"hostname": "127.0.0.1", "port": PORTS["ocx"]}, f)
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": home,
        "GJC_CODING_AGENT_DIR": f"{home}/.gjc/agent",
        "VLLM_BASE_URL": f"http://127.0.0.1:{PORTS['vllm']}/v1",
        "OPENCODEX_HOME": f"{home}/ocx",
        "TERM": "dumb",
    }
    exe = ORIG if kind == "orig" else RUST
    lines = []
    steps = [
        ("list", False, ["--list-models"]),
        ("p-ocx", False, ["-p", "--no-session", "--model", "opencodex/opencodex/gpt-5.4", "ping"]),
        ("p-vllm", True, ["-p", "--no-session", "--model", "vllm/qwen-local", "ping"]),
        ("list2", True, ["--list-models"]),
    ]
    for label, fail, args in steps:
        MODE["fail"] = fail
        start = len(SEEN)
        r = subprocess.run([exe, *args], env=env, cwd=home, capture_output=True, text=True, timeout=120)
        reqs = sorted(SEEN[start:])
        lines.append(f"## {label} rc={r.returncode} requests={reqs}\n")
        for row in cache_rows(f"{home}/.gjc/agent/models.db"):
            lines.append(f"cache {row}\n")
        if label.startswith("list"):
            lines.extend(l + "\n" for l in r.stdout.splitlines() if re.match(r"^(vllm|sglang|opencodex)\s", l))
        else:
            lines.append(r.stdout)
        lines.append("".join(l + "\n" for l in r.stderr.splitlines()[:1]))
    shutil.rmtree(home, ignore_errors=True)
    return [re.sub(r"\d{13}", "", l).replace(str(PORTS["vllm"]), "<VP>").replace(str(PORTS["ocx"]), "<OP>") for l in "".join(lines).splitlines(keepends=True)]


def main():
    http.server.ThreadingHTTPServer.allow_reuse_address = True
    servers = []
    for name in ["vllm", "ocx"]:
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler(name))
        PORTS[name] = srv.server_address[1]
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        servers.append(srv)
    os.makedirs(OUT, exist_ok=True)
    result = {kind: run(kind) for kind in ["orig", "rust"]}
    for kind, text in result.items():
        with open(f"{OUT}/{kind}.txt", "w") as f:
            f.writelines(text)
    diff = list(difflib.unified_diff(result["orig"], result["rust"], "orig", "rust", n=0))
    sys.stdout.writelines(diff[:60])
    print(f"차이 {max(0, len(diff) - 2) if diff else 0}")
    for srv in servers:
        srv.shutdown()


if __name__ == "__main__":
    main()
