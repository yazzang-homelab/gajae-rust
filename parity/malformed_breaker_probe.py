#!/usr/bin/env python3
"""오형 도구 호출 연속 중단(원본 `MAX_CONSECUTIVE_MALFORMED_TURNS`=5)과 반복 오형 복구 턴 대조 탐침.

모의 Chat Completions가 매 응답마다 인자 검증에 걸리는 도구 호출을 낸다. 장면:
  same    — 같은 오형 호출을 되풀이(반복 → 복구 턴 한 번 → 계속되면 5연속 중단).
  rotate  — 매번 다른 오형 인자(반복이 아니므로 복구 턴 없이 5연속 중단).
  mixed   — 오형 2번 뒤 정상 호출 1번(연속 수가 0으로 돌아가는가) 뒤 다시 오형.
  answer  — 오형 3번 뒤 글로 답한다(중단 없이 끝남).
각 장면에서 종료 코드·stderr·stdout과 요청마다 (도구 수, 마지막 메시지 역할, 도구 결과 앞부분)을 견준다.
사용: malformed_breaker_probe.py [--only same,rotate]
"""
import json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
GJCN = os.environ.get("GJCN_BIN", os.path.join(ROOT, "gjcn/target/debug/gjcn"))
PORT = int(os.environ.get("PORT", "18791"))
STATE = {"scene": "same", "n": 0, "log": []}


def chunk(delta, fin=None):
    return "data: " + json.dumps({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}) + "\n\n"


def tool_call(i, args):
    return chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_{i}", "type": "function", "function": {"name": "read", "arguments": json.dumps(args)}}]}) + chunk({}, "tool_calls")


def plan(scene, i):
    """i번째 요청(0부터)에 낼 응답."""
    if scene == "same":
        return tool_call(i, {"bogus": 1})
    if scene == "rotate":
        return tool_call(i, {"bogus": i})
    if scene == "mixed":
        if i % 3 == 2:
            return tool_call(i, {"path": "a.txt"})
        return tool_call(i, {"bogus": i})
    if scene == "answer":
        if i < 3:
            return tool_call(i, {"bogus": i})
        return chunk({"role": "assistant", "content": "done"}) + chunk({}, "stop")
    raise ValueError(scene)


def summarize(body):
    msgs = body.get("messages", [])
    last = msgs[-1] if msgs else {}
    content = last.get("content")
    if isinstance(content, list):
        content = " ".join(p.get("text", "") for p in content if isinstance(p, dict))
    import hashlib
    return {"tools": len(body.get("tools") or []), "tools_sha": hashlib.sha256(json.dumps(body.get("tools"), sort_keys=True).encode()).hexdigest()[:12], "system_sha": hashlib.sha256(json.dumps(msgs[:1], sort_keys=True).encode()).hexdigest()[:12], "tool_choice": body.get("tool_choice"), "roles": "".join((m.get("role") or "?")[0] for m in msgs), "last": (content or "")[:160]}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"object":"list","data":[]}'
        self.send_response(200); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])) or b"{}")
        if "messages" not in body:
            # 제목 요청 등 다른 요청은 빈 답.
            data = (chunk({"role": "assistant", "content": "t"}) + chunk({}, "stop") + "data: [DONE]\n\n").encode()
        else:
            i = STATE["n"]; STATE["n"] += 1
            STATE["log"].append(summarize(body))
            data = (plan(STATE["scene"], i) + "data: [DONE]\n\n").encode() if i < 30 else (chunk({"role": "assistant", "content": "stop"}) + chunk({}, "stop") + "data: [DONE]\n\n").encode()
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


def run(label, binary, scene):
    d = f"/tmp/gjc-malformed-{label}"
    subprocess.run(["rm", "-rf", d])
    agent, work = d + "/agent", d + "/work"
    os.makedirs(agent); os.makedirs(work)
    open(work + "/a.txt", "w").write("hello\n")
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    STATE.update(scene=scene, n=0, log=[])
    p = subprocess.run([binary, "-p", "--no-session", "--model", "mock/m", "--tools", "read", "go"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    return {"exit": p.returncode, "stdout": p.stdout.decode(errors="replace")[-400:], "stderr": p.stderr.decode(errors="replace")[-600:], "requests": list(STATE["log"])}


def main():
    scenes = ["same", "rotate", "mixed", "answer"]
    if "--only" in sys.argv:
        scenes = sys.argv[sys.argv.index("--only") + 1].split(",")
    threading.Thread(target=ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever, daemon=True).start()
    good = 0
    out = {}
    for scene in scenes:
        o = run("orig", ORIG, scene)
        r = run("rust", GJCN, scene)
        out[scene] = {"orig": o, "rust": r}
        same = o == r
        good += same
        print(f"{scene}: {'같음' if same else '다름'}", flush=True)
        if not same:
            for k in ("exit", "stdout", "stderr"):
                if o[k] != r[k]:
                    print(f"   {k} orig={o[k]!r}\n   {k} rust={r[k]!r}")
            if o["requests"] != r["requests"]:
                print(f"   요청 수 orig={len(o['requests'])} rust={len(r['requests'])}")
                for i in range(max(len(o["requests"]), len(r["requests"]))):
                    a = o["requests"][i] if i < len(o["requests"]) else None
                    b = r["requests"][i] if i < len(r["requests"]) else None
                    if a != b:
                        print(f"   요청{i} orig={a}\n   요청{i} rust={b}")
    json.dump(out, open("/tmp/malformed-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {good}/{len(scenes)}")


if __name__ == "__main__":
    main()
