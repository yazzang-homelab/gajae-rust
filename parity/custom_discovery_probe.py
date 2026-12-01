"""models.yml 사용자 공급자 디스커버리 대조 프로브(원본 `model-registry.ts` 암묵 `openai-models-list`·명시 `discovery`).

원본(gjc-0.20.0)과 gjcn이 같은 models.yml·같은 `/v1/models` 응답에서
  1) `--list-models <공급자>` 출력, 2) `models.db` `model_cache` 행(출처 지문·모델 JSON), 3) mock이 받은 요청(경로·인증 머리)
을 같게 내는지, 그리고 서로가 쓴 캐시 행을 mock이 꺼진 상태에서 읽는지 본다.
격리 HOME(`/tmp/cd-probe-*`)에서만 돌린다. 운영 /root/.gjc 는 건드리지 않는다. 외부 호출 없음(127.0.0.1 mock만).

사용: python3 -B parity/custom_discovery_probe.py <out.json> <실행 파일>
      python3 -B parity/custom_discovery_probe.py --compare <a.json> <b.json>
      python3 -B parity/custom_discovery_probe.py --cross <캐시를 쓸 실행 파일 A> <읽을 실행 파일 B>
"""
import hashlib
import http.server
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import threading

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BASE_ENV = {"PATH": "/usr/bin:/bin", "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off", "NO_COLOR": "1"}

MODELS = {
    "object": "list",
    "data": [
        {"id": "gpt-5.5", "object": "model", "owned_by": "hub"},
        {"id": "anthropic/claude-sonnet-4-6", "object": "model", "owned_by": "hub", "context_length": 1000000, "max_output_tokens": 128000},
        {"id": "deepseek/deepseek-v4", "object": "model", "owned_by": "hub", "supports_reasoning": True, "reasoning_efforts": ["low", "high", "max"]},
        {"id": "static-one", "object": "model"},
        {"id": "text-embedding-3-small", "object": "model"},
    ],
}

REQUESTS = []


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        REQUESTS.append({"path": self.path, "auth": self.headers.get("Authorization"), "x-tenant": self.headers.get("X-Tenant")})
        if self.path.rstrip("/").endswith("/models"):
            body = json.dumps(MODELS).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()


def start_mock():
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


STATIC = "    models:\n    - id: static-one\n      name: Static One\n"


def scenarios(port):
    base = f"http://127.0.0.1:{port}/v1"
    return {
        # 암묵 openai-models-list: api(OpenAI 계열)+baseUrl, discovery 없음.
        "implicit-literal": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKey: lit-key-123\n    api: openai-responses\n{STATIC}", {}),
        "implicit-env": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKeyEnv: HUB_KEY\n    api: openai-completions\n{STATIC}", {"HUB_KEY": "env-key-456"}),
        "implicit-nov1": (f"providers:\n  hub:\n    baseUrl: http://127.0.0.1:{port}\n    apiKey: lit-key-123\n    api: openai-completions\n{STATIC}", {}),
        "explicit": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKey: lit-key-123\n    api: openai-completions\n    discovery:\n      type: openai-models-list\n{STATIC}", {}),
        "headers": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKey: lit-key-123\n    api: openai-completions\n    headers:\n      X-Tenant: t1\n{STATIC}", {}),
        "anthropic-api": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKey: lit-key-123\n    api: anthropic-messages\n{STATIC}", {}),
        "override": (f"providers:\n  hub:\n    baseUrl: {base}\n    apiKey: lit-key-123\n    api: openai-responses\n    compat:\n      supportsReasoningEffort: true\n    modelOverrides:\n      gpt-5.5:\n        name: Hub GPT\n        contextWindow: 400000\n{STATIC}", {}),
    }


def rows(h):
    db = f"{h}/agent/models.db"
    if not os.path.exists(db):
        return {}
    con = sqlite3.connect(db)
    out = {}
    for r in con.execute(
        "SELECT provider_id,version,authoritative,static_fingerprint,dynamic_model_ids,dynamic_model_provenance,discovery_user_agent,models FROM model_cache"
    ):
        pid, ver, auth, fp, ids, prov, ua, models = r
        if pid != "hub":
            continue
        out[pid] = {
            "version": ver,
            "authoritative": auth,
            "static_fingerprint": fp,
            "dynamic_model_ids": ids,
            "provenance": prov if prov and not prov.startswith("gajae:non-cacheable") else ("non-cacheable" if prov else prov),
            "user_agent": ua,
            "models": json.loads(models) if models else None,
        }
    con.close()
    return out


def home(tag, name):
    h = f"/tmp/cd-probe-{tag}-{name}"
    shutil.rmtree(h, ignore_errors=True)
    os.makedirs(f"{h}/agent")
    os.makedirs(f"{h}/.gjc", exist_ok=True)
    if os.path.isdir("/root/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{h}/.gjc/natives")
    return h


def list_models(exe, h, extra):
    env = dict(BASE_ENV, HOME=h, GJC_CODING_AGENT_DIR=f"{h}/agent", **extra)
    p = subprocess.run([exe, "--list-models", "hub"], env=env, capture_output=True, text=True, timeout=120, cwd=h)
    lines = [" ".join(l.split()) for l in p.stdout.splitlines() if l.strip()]
    return {"exit": p.returncode, "stdout": lines, "stderr": p.stderr.strip().splitlines()[-3:]}


def run_one(exe, tag):
    srv = start_mock()
    port = srv.server_address[1]
    result = {}
    for name, (yml, extra) in scenarios(port).items():
        h = home(tag, name)
        with open(f"{h}/agent/models.yml", "w") as f:
            f.write(yml)
        REQUESTS.clear()
        first = list_models(exe, h, extra)
        reqs = list(REQUESTS)
        r = rows(h)
        # 같은 HOME에서 두 번째 실행: 캐시를 재사용하면 요청이 0이다.
        REQUESTS.clear()
        second = list_models(exe, h, extra)
        reqs2 = list(REQUESTS)
        result[name] = {"first": first, "requests": reqs, "rows": r, "second": second, "requests2": reqs2}
    srv.shutdown()
    # 포트가 매번 달라 지문·주소가 달라지므로 비교용으로 포트를 PORT로 바꾼다.
    text = json.dumps(result, ensure_ascii=False, sort_keys=True).replace(f"127.0.0.1:{port}", "127.0.0.1:PORT")
    return json.loads(text), port


def cross(exe_a, exe_b):
    """A가 캐시 행을 쓴 HOME에서 B를 돌린다. B가 요청을 보내지 않고(재사용 가능한 출처의 장면) A의 두 번째 실행과 같은 목록을 내는지 본다."""
    srv = start_mock()
    port = srv.server_address[1]
    same = total = 0
    for name, (yml, extra) in scenarios(port).items():
        h = home("x", name)
        with open(f"{h}/agent/models.yml", "w") as f:
            f.write(yml)
        list_models(exe_a, h, extra)
        a2 = list_models(exe_a, h, extra)
        REQUESTS.clear()
        b = list_models(exe_b, h, extra)
        reqs = len(REQUESTS)
        reusable = name not in ("headers", "anthropic-api")
        ok = b["stdout"] == a2["stdout"] and (reqs == 0 if reusable else True)
        total += 1
        same += ok
        print(f"{'같음' if ok else '[다름]'} {name}: B 요청 {reqs}건, 목록 {'같음' if b['stdout'] == a2['stdout'] else '다름'}")
        if b["stdout"] != a2["stdout"]:
            print("  A:", a2["stdout"][-6:])
            print("  B:", b["stdout"][-6:])
    srv.shutdown()
    print(f"교차 요약: {same} / {total}")


def main():
    if sys.argv[1] == "--cross":
        cross(sys.argv[2], sys.argv[3])
        return
    if sys.argv[1] == "--compare":
        a = json.load(open(sys.argv[2]))
        b = json.load(open(sys.argv[3]))
        same = total = 0
        for name in a["result"]:
            for key in ("first", "requests", "rows", "second", "requests2"):
                total += 1
                va = a["result"][name].get(key)
                vb = b["result"].get(name, {}).get(key)
                if key == "rows":
                    # 출처 지문은 포트가 들어가 실행마다 다르다: 지문의 유무·재사용 가능 여부만 비교한다.
                    va = {k: dict(v, provenance=bool(v["provenance"]) and v["provenance"] != "non-cacheable") for k, v in (va or {}).items()}
                    vb = {k: dict(v, provenance=bool(v["provenance"]) and v["provenance"] != "non-cacheable") for k, v in (vb or {}).items()}
                if va == vb:
                    same += 1
                else:
                    print(f"[다름] {name}.{key}")
                    print("  a:", json.dumps(va, ensure_ascii=False)[:1500])
                    print("  b:", json.dumps(vb, ensure_ascii=False)[:1500])
        print(f"요약: 같은 값 {same} / 전체 {total}")
        return
    out, exe = sys.argv[1], sys.argv[2]
    tag = hashlib.sha256(exe.encode()).hexdigest()[:6]
    result, port = run_one(exe, tag)
    json.dump({"exe": exe, "port": port, "result": result}, open(out, "w"), ensure_ascii=False, indent=1, sort_keys=True)
    print(out)


if __name__ == "__main__":
    main()
