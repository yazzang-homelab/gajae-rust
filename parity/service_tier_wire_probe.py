"""서비스 등급(serviceTier) 요청 대조(원본 gjc 0.20.0 ↔ gjcn, print 모드).

모의 서버가 anthropic-messages·openai-responses·openai-completions 요청을 받아 본문의 등급 관련 칸
(`service_tier`·`speed`)과 `anthropic-beta` 머리를 적는다. 장면마다 설정 `serviceTier`·모델 compat를 바꾼다.
`reject` 장면은 Anthropic이 첫 요청을 `speed` 미지원 400으로 거절해 `speed` 없이 다시 보내는지 본다.
출력의 비용(`--mode json`의 마지막 어시스턴트 usage.cost.total)도 견준다.
실행: `python3 -B parity/service_tier_wire_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 19241
STATE = {"reqs": [], "reject": 0}


def sse(events):
    return "".join(f"event: {e}\ndata: {json.dumps(d)}\n\n" if e else f"data: {json.dumps(d)}\n\n" for e, d in events).encode()


def anthropic_reply():
    usage = {"input_tokens": 1000, "output_tokens": 100, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
    return sse([
        ("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "usage": usage}}),
        ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        ("content_block_stop", {"type": "content_block_stop", "index": 0}),
        ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 100}}),
        ("message_stop", {"type": "message_stop"}),
    ])


def responses_reply(tier):
    usage = {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100, "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}
    item = {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "ok", "annotations": []}]}
    resp = {"id": "resp_1", "object": "response", "status": "completed", "model": "m", "output": [item], "usage": usage}
    if tier:
        resp["service_tier"] = tier
    return sse([
        ("response.created", {"type": "response.created", "response": {**resp, "status": "in_progress", "output": []}}),
        ("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": {**item, "status": "in_progress", "content": []}}),
        ("response.content_part.added", {"type": "response.content_part.added", "item_id": "msg_1", "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
        ("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": "ok"}),
        ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": item}),
        ("response.completed", {"type": "response.completed", "response": resp}),
    ])


def completions_reply(tier):
    base = {"id": "c1", "object": "chat.completion.chunk", "model": "m"}
    if tier:
        base["service_tier"] = tier
    usage = {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100}
    return sse([
        (None, {**base, "choices": [{"index": 0, "delta": {"role": "assistant", "content": "ok"}}]}),
        (None, {**base, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage}),
    ]) + b"data: [DONE]\n\n"


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        self.send_response(404)
        self.send_header("content-length", "0")
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", "0"))) or b"{}")
        if body.get("tools") and any((t.get("name") or (t.get("function") or {}).get("name")) == "set_title" for t in body["tools"]):
            self.send_response(500); self.send_header("content-length", "0"); self.end_headers(); return
        STATE["reqs"].append({"path": self.path, "service_tier": body.get("service_tier"), "speed": body.get("speed"), "beta": sorted(b for b in (self.headers.get("anthropic-beta") or "").split(",") if "fast" in b)})
        if self.path.endswith("/messages") and STATE["reject"] > 0 and body.get("speed"):
            STATE["reject"] -= 1
            data = json.dumps({"type": "error", "error": {"type": "invalid_request_error", "message": "speed is not supported for this model"}}).encode()
            self.send_response(400); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data); return
        tier = STATE.get("answer_tier")
        data = anthropic_reply() if self.path.endswith("/messages") else responses_reply(tier) if self.path.endswith("/responses") else completions_reply(tier)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


MODELS = """providers:
  {prov}:
    baseUrl: http://127.0.0.1:{port}{suffix}
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: m
      name: mock
      reasoning: false
      input: [text]
      cost: {{input: 1, output: 2, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
{compat}"""

# (이름, 공급자 id, api, compat, 설정 serviceTier, 거절 횟수, 응답 등급)
SCENES = [
    ("anth-priority", "anthropic", "anthropic-messages", "", "priority", 0, None),
    ("anth-claude-only", "anthropic", "anthropic-messages", "", "claude-only", 0, None),
    ("anth-openai-only", "anthropic", "anthropic-messages", "", "openai-only", 0, None),
    ("anth-flex", "anthropic", "anthropic-messages", "", "flex", 0, None),
    ("anth-reject", "anthropic", "anthropic-messages", "", "priority", 1, None),
    ("resp-priority-openai", "openai", "openai-responses", "", "priority", 0, "priority"),
    ("resp-openai-only", "openai", "openai-responses", "", "openai-only", 0, None),
    ("resp-flex-openai", "openai", "openai-responses", "", "flex", 0, "flex"),
    ("resp-ultrafast-openai", "openai", "openai-responses", "", "ultrafast", 0, None),
    ("resp-priority-mock", "mock", "openai-responses", "", "priority", 0, None),
    ("resp-priority-mock-st", "mock", "openai-responses", "      compat: {supportsServiceTier: true}\n", "priority", 0, "priority"),
    ("resp-ultrafast-mock-st", "mock", "openai-responses", "      compat: {supportsServiceTier: true}\n", "ultrafast", 0, None),
    ("resp-ultrafast-mock-uf", "mock", "openai-responses", "      compat: {supportsServiceTier: true, supportsUltrafastTier: true}\n", "ultrafast", 0, "ultrafast"),
    ("comp-priority-st", "mock", "openai-completions", "      compat: {supportsServiceTier: true}\n", "priority", 0, "priority"),
    ("comp-flex-st", "mock", "openai-completions", "      compat: {supportsServiceTier: true}\n", "flex", 0, None),
    ("comp-priority-deepinfra", "deepinfra", "openai-completions", "", "priority", 0, None),
    ("comp-flex-deepinfra", "deepinfra", "openai-completions", "", "flex", 0, None),
    ("comp-none-st", "mock", "openai-completions", "      compat: {supportsServiceTier: true}\n", "none", 0, None),
]


def run(binary, label, scene):
    name, prov, api, compat, tier, reject, answer = scene
    base = f"/tmp/stw-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    suffix = "" if api == "anthropic-messages" else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, suffix=suffix, api=api, compat=compat))
    open(f"{agent}/config.yml", "w").write(f"startup:\n  checkUpdate: false\nserviceTier: {tier}\nretry:\n  enabled: false\n")
    STATE.update(reqs=[], reject=reject, answer_tier=answer)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--no-tools", "--model", f"{prov}/m", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    cost = extra = None
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        msg = ev.get("message") if isinstance(ev, dict) else None
        if ev.get("type") == "message_end" and isinstance(msg, dict) and msg.get("role") == "assistant":
            cost = round(((msg.get("usage") or {}).get("cost") or {}).get("total", 0), 9)
            extra = {k: msg.get(k) for k in ("serviceTier", "disabledFeatures", "stopReason") if k in msg}
    return {"reqs": STATE["reqs"], "cost": cost, "msg": extra, "exit": p.returncode}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    report = {}
    for scene in SCENES:
        if only and scene[0] not in only:
            continue
        a, b = run(ORIG, "orig", scene), run(RUST, "rust", scene)
        report[scene[0]] = {"orig": a, "rust": b}
        total += 1
        ok += a == b
        print(f"{scene[0]}: {'같음' if a == b else '다름'}")
    json.dump(report, open("/tmp/service-tier-wire.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
