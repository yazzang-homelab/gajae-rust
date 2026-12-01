"""암묵 로컬 공급자(ollama·llama.cpp·lm-studio·omlx)의 `models.db` 캐시 대조 프로브.

원본(gjc-0.20.0)과 gjcn이 같은 가짜 서버·같은 환경에서
  1) `--list-models` 출력, 2) `models.db` `model_cache` 행(출처 지문·모델 JSON), 3) mock이 받은 요청(메서드·경로·본문)
을 같게 내는지, 그리고 서로가 쓴 캐시 행을 mock이 꺼진 상태에서 읽는지 본다.
격리 HOME(`/tmp/ic-probe-*`)에서만 돌린다. 운영 /root/.gjc 는 건드리지 않는다. 외부 호출 없음(127.0.0.1 mock·닫힌 포트만).

장면 `live`(한 홈): ①첫 실행(요청·행·목록) → ②곧바로 두 번째(신선 캐시, 요청 0) → ③서버를 끈 뒤(캐시 목록)
  → ④llama.cpp 주소를 바꿔 출처 불일치(다시 요청·새 지문 행).
장면 `dead`(새 홈): 넷 다 닫힌 포트로 첫 실행 — 원본처럼 비권위 빈 행(정상 지문)이 남아야 한다.

사용: python3 -B parity/implicit_cache_probe.py <out.json> <절대경로 실행 파일>
      python3 -B parity/implicit_cache_probe.py --compare <a.json> <b.json>
      python3 -B parity/implicit_cache_probe.py --cross <캐시를 쓸 실행 파일 A> <읽을 실행 파일 B>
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

BASE_ENV = {"PATH": "/usr/bin:/bin", "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off", "NO_COLOR": "1"}
DEAD = "http://127.0.0.1:1"

# 고정 포트(19074~19090): 두 실행 파일이 같은 주소를 두드려 지문·주소가 바이트로 같다.
PORTS = {"ollama": 19074, "llama.cpp": 19075, "lm-studio": 19076, "omlx": 19077, "llama-alt": 19078}

# 공급자별 가짜 응답. ollama `/api/show`는 요청 본문의 model로 응답을 가른다.
def ollama_show(model):
    if model == "qwen:7b":
        return {"model_info": {"llama.context_length": 8192}, "capabilities": ["thinking", "vision"]}
    return {"model_info": {"llama.context_length": 4096}}

RESPONSES = {
    "ollama": {
        ("GET", "/api/tags"): {"models": [{"name": "qwen:7b", "model": "qwen:7b"}, {"name": "plain"}]},
    },
    "llama.cpp": {
        ("GET", "/models"): {"data": [{"id": "/models/a.gguf"}, {"id": "/models/b.gguf"}]},
        ("GET", "/props"): {"default_generation_settings": {"n_ctx": 4096}, "modalities": {"vision": True}},
    },
    "lm-studio": {
        ("GET", "/v1/models"): {"data": [{"id": "lm-a"}, {"id": "lm-b", "max_model_len": 32768, "max_tokens": 1024}]},
    },
    "omlx": {
        ("GET", "/v1/models"): {"data": [{"id": "omlx-a", "max_model_len": 65536}]},
    },
    "llama-alt": {
        ("GET", "/models"): {"data": [{"id": "/models/alt.gguf"}]},
        ("GET", "/props"): {"default_generation_settings": {"n_ctx": 8192}},
    },
}


class Handler(http.server.BaseHTTPRequestHandler):
    routes = {}
    log = []

    def log_message(self, *a):
        pass

    def _body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def _respond(self, method):
        body = self._body()
        type(self).log.append({"method": method, "path": self.path, "body": body.decode("utf-8", "replace")})
        key = (method, self.path.rstrip("/") or "/")
        if self.path.startswith("/api/show"):
            payload = json.dumps(ollama_show(json.loads(body or b"{}").get("model", ""))).encode()
        elif key in type(self).routes:
            payload = json.dumps(type(self).routes[key]).encode()
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        self._respond("GET")

    def do_POST(self):
        self._respond("POST")


def start_mock(name):
    cls = type("H", (Handler,), {"routes": RESPONSES[name], "log": []})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", PORTS[name]), cls)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, cls.log


def home(tag, name):
    h = f"/tmp/ic-probe-{tag}-{name}"
    shutil.rmtree(h, ignore_errors=True)
    os.makedirs(f"{h}/.gjc/agent")
    if os.path.isdir("/root/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{h}/.gjc/natives")
    return h


def provider_env(ollama, llama, lm, omlx):
    # 쓰지 않는 외부/디스크립터 공급자는 닫힌 포트로 막아 실제 외부 호출을 막는다
    # (8080의 실제 llama-server를 두드리지 않게 LLAMA_CPP_BASE_URL·OMLX_BASE_URL은 항상 덮는다).
    return {
        "OLLAMA_BASE_URL": ollama,
        "LLAMA_CPP_BASE_URL": llama,
        "LM_STUDIO_BASE_URL": lm,
        "OMLX_BASE_URL": omlx,
        "VLLM_BASE_URL": DEAD,
        "SGLANG_BASE_URL": DEAD,
        "DEVIN_BASE_URL": DEAD,
        "OPENCODEX_BASE_URL": DEAD,
    }


def url(name):
    return f"http://127.0.0.1:{PORTS[name]}"


def list_models(exe, h, extra):
    env = dict(BASE_ENV, HOME=h, GJC_CODING_AGENT_DIR=f"{h}/.gjc/agent", **extra)
    p = subprocess.run([exe, "--list-models"], env=env, capture_output=True, text=True, timeout=180, cwd=h)
    lines = [" ".join(l.split()) for l in p.stdout.splitlines() if l.strip()]
    return {"exit": p.returncode, "stdout": lines, "stderr": p.stderr.strip().splitlines()[-3:]}


WATCH = ("ollama", "llama.cpp", "lm-studio", "omlx")


def rows(h):
    db = f"{h}/.gjc/agent/models.db"
    out = {"watched": {}, "extra": []}
    if not os.path.exists(db):
        return out
    con = sqlite3.connect(db)
    for r in con.execute(
        "SELECT provider_id,version,authoritative,static_fingerprint,dynamic_model_ids,dynamic_model_provenance,discovery_user_agent,models FROM model_cache"
    ):
        pid, ver, auth, fp, ids, prov, ua, models = r
        if pid in WATCH:
            out["watched"][pid] = {
                "version": ver,
                "authoritative": auth,
                "static_fingerprint": fp,
                "dynamic_model_ids": ids,
                "provenance": prov,
                "user_agent": ua,
                "models": json.loads(models) if models else None,
            }
        else:
            out["extra"].append(pid)
    con.close()
    out["extra"].sort()
    return out


def req_count(log):
    # mock이 받은 요청을 (메서드 경로) 다중집합으로 센다.
    from collections import Counter

    return sorted(Counter(f"{r['method']} {r['path']}" for r in log).items())


def run_one(exe, tag):
    result = {}
    # ---- 장면 live ----
    h = home(tag, "live")
    servers = {}
    logs = {}
    for name in ("ollama", "llama.cpp", "lm-studio", "omlx"):
        srv, log = start_mock(name)
        servers[name] = srv
        logs[name] = log
    env1 = provider_env(url("ollama"), url("llama.cpp"), url("lm-studio"), url("omlx"))
    first = list_models(exe, h, env1)
    reqs1 = {n: req_count(l) for n, l in logs.items()}
    r1 = rows(h)
    for l in logs.values():
        l.clear()
    second = list_models(exe, h, env1)
    reqs2 = {n: req_count(l) for n, l in logs.items()}
    for srv in servers.values():
        srv.shutdown()
    third = list_models(exe, h, env1)
    # ④ llama.cpp 주소만 바꾼다: 출처가 달라 다시 요청하고 새 지문 행을 쓴다.
    srv_alt, log_alt = start_mock("llama-alt")
    env2 = provider_env(url("ollama"), url("llama-alt"), url("lm-studio"), url("omlx"))
    fourth = list_models(exe, h, env2)
    srv_alt.shutdown()
    result["live"] = {
        "first": first,
        "requests1": reqs1,
        "rows1": r1,
        "second": second,
        "requests2": reqs2,
        "third": third,
        "fourth": fourth,
        "requests4": req_count(log_alt),
        "rows4": rows(h),
    }
    # ---- 장면 dead ----
    h2 = home(tag, "dead")
    dead_env = provider_env(DEAD, DEAD, DEAD, DEAD)
    d1 = list_models(exe, h2, dead_env)
    d2 = list_models(exe, h2, dead_env)
    result["dead"] = {"first": d1, "rows": rows(h2), "second": d2}
    return result


def cross(exe_a, exe_b):
    """A가 캐시 행을 쓴 HOME에서 서버를 끄고 B를 돌린다. B가 요청 없이 A의 캐시 목록을 내는지 본다."""
    h = home("x", "live")
    servers = {}
    logs = {}
    for name in ("ollama", "llama.cpp", "lm-studio", "omlx"):
        srv, log = start_mock(name)
        servers[name] = srv
        logs[name] = log
    env1 = provider_env(url("ollama"), url("llama.cpp"), url("lm-studio"), url("omlx"))
    a1 = list_models(exe_a, h, env1)
    a2 = list_models(exe_a, h, env1)
    for srv in servers.values():
        srv.shutdown()
    for l in logs.values():
        l.clear()
    b = list_models(exe_b, h, env1)
    reqs = sum(len(l) for l in logs.values())
    same_list = b["stdout"] == a2["stdout"]
    ok = same_list and reqs == 0
    print(f"{'같음' if ok else '[다름]'} B 요청 {reqs}건, 목록 {'같음' if same_list else '다름'}")
    if not same_list:
        print("  A:", a2["stdout"])
        print("  B:", b["stdout"])
    print("  A 첫 실행:", a1["stdout"][-6:])
    return ok


def compare(a, b):
    same = total = 0
    for scene, key in (("live", "live"), ("dead", "dead")):
        ra, rb = a["result"][key], b["result"][key]
        fields = (
            ("first.stdout", lambda r: r["first"]["stdout"]),
            ("requests1", lambda r: r.get("requests1")),
            # 4종 행만 비교한다. 나머지 디스크립터 행(devin·vllm·sglang·opencodex)은 미지원이라 extra로만 낸다.
            ("rows1", lambda r: r.get("rows1", r.get("rows", {})).get("watched")),
            ("second.stdout", lambda r: r["second"]["stdout"]),
            ("requests2", lambda r: r.get("requests2")),
            ("third.stdout", lambda r: r.get("third", {}).get("stdout")),
            ("fourth.stdout", lambda r: r.get("fourth", {}).get("stdout")),
            ("requests4", lambda r: r.get("requests4")),
            ("rows4", lambda r: r.get("rows4", {}).get("watched") if r.get("rows4") is not None else None),
        )
        for fname, pick in fields:
            va, vb = pick(ra), pick(rb)
            if va is None and vb is None:
                continue
            total += 1
            if va == vb:
                same += 1
            else:
                print(f"[다름] {scene}.{fname}")
                print("  a:", json.dumps(va, ensure_ascii=False)[:1800])
                print("  b:", json.dumps(vb, ensure_ascii=False)[:1800])
    print(f"요약: 같은 값 {same} / 전체 {total}")
    for scene in ("live", "dead"):
        ea, eb = a["result"][scene].get("rows1", a["result"][scene].get("rows", {})).get("extra", []), b["result"][scene].get("rows1", b["result"][scene].get("rows", {})).get("extra", [])
        print(f"  extra rows {scene}: a={ea} b={eb}")


def main():
    if sys.argv[1] == "--cross":
        ok1 = cross(sys.argv[2], sys.argv[3])
        ok2 = cross(sys.argv[3], sys.argv[2])
        print(f"교차 요약: {int(ok1) + int(ok2)} / 2")
        return
    if sys.argv[1] == "--compare":
        a = json.load(open(sys.argv[2]))
        b = json.load(open(sys.argv[3]))
        compare(a, b)
        return
    out, exe = sys.argv[1], os.path.abspath(sys.argv[2])
    tag = hashlib.sha256(exe.encode()).hexdigest()[:6]
    result = run_one(exe, tag)
    json.dump({"exe": exe, "result": result}, open(out, "w"), ensure_ascii=False, indent=1, sort_keys=True)
    print(out)


if __name__ == "__main__":
    main()
