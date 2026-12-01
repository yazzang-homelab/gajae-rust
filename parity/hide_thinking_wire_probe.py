"""사고 숨김(설정 `hideThinkingBlock` → 원본 `hideThinkingSummary`) 요청 대조(원본 gjc 0.20.0 ↔ gjcn, print 모드).

모의 서버(`service_tier_wire_probe`의 응답기)가 받은 본문의 `thinking`(Anthropic)·`reasoning`(Responses·Azure 꼴)
칸과 gpt-5 최소 추론 지시 유무를 적는다. 장면마다 설정 `hideThinkingBlock`과 `--thinking`을 바꾼다.
실행: `python3 -B parity/hide_thinking_wire_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, shutil, subprocess, sys, threading
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import service_tier_wire_probe as W

PORT = 19242
STATE = {"reqs": []}


class H(W.H):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", "0"))) or b"{}"
        body = json.loads(raw)
        if body.get("tools") and any((t.get("name") or (t.get("function") or {}).get("name")) == "set_title" for t in body["tools"]):
            self.send_response(500); self.send_header("content-length", "0"); self.end_headers(); return
        STATE["reqs"].append({"path": self.path, "thinking": body.get("thinking"), "reasoning": body.get("reasoning"), "juice": "Juice" in raw.decode(errors="replace")})
        data = W.anthropic_reply() if self.path.endswith("/messages") else W.responses_reply(None)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


MODELS = """providers:
  {prov}:
    baseUrl: http://127.0.0.1:{port}{suffix}
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: {mid}
      name: {name}
      reasoning: true
      input: [text]
      thinking: {{mode: {mode}, minLevel: low, maxLevel: high}}
      compat: {{supportsReasoningEffort: true}}
      cost: {{input: 1, output: 2, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 64000
"""

# 공급자 id `anthropic`은 실제 호스트가 아니면 사고 단계를 지운다(원본 `clampThinkingLevelForModel`): 다른 id를 쓴다.
# (이름, 공급자, api, 모델 id, 표시 이름, thinking mode, hideThinkingBlock, --thinking)
SCENES = [
    ("anth-budget-shown", "anth", "anthropic-messages", "claude-sonnet-4-5", "sonnet", "budget", False, "high"),
    ("anth-budget-hidden", "anth", "anthropic-messages", "claude-sonnet-4-5", "sonnet", "budget", True, "high"),
    ("anth-adaptive-hidden", "anth", "anthropic-messages", "claude-opus-4-7", "opus", "anthropic-adaptive", True, "high"),
    ("anth-off-hidden", "anth", "anthropic-messages", "claude-sonnet-4-5", "sonnet", "budget", True, "off"),
    ("resp-shown", "openai", "openai-responses", "gpt-5", "gpt-5", "effort", False, "high"),
    ("resp-hidden", "openai", "openai-responses", "gpt-5", "gpt-5", "effort", True, "high"),
    ("resp-off-shown", "openai", "openai-responses", "gpt-5", "gpt-5", "effort", False, "off"),
    ("resp-off-hidden", "openai", "openai-responses", "gpt-5", "gpt-5", "effort", True, "off"),
]


def run(binary, label, scene):
    name, prov, api, mid, mname, mode, hide, thinking = scene
    base = f"/tmp/htw-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    suffix = "" if api == "anthropic-messages" else "/v1"
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, suffix=suffix, api=api, mid=mid, name=mname, mode=mode))
    open(f"{agent}/config.yml", "w").write(f"startup:\n  checkUpdate: false\nhideThinkingBlock: {'true' if hide else 'false'}\nretry:\n  enabled: false\n")
    STATE["reqs"] = []
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--no-session", "--no-tools", "--model", f"{prov}/{mid}", "--thinking", thinking, "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    return {"reqs": STATE["reqs"], "exit": p.returncode}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    report = {}
    for scene in SCENES:
        if only and scene[0] not in only:
            continue
        a, b = run(W.ORIG, "orig", scene), run(W.RUST, "rust", scene)
        report[scene[0]] = {"orig": a, "rust": b}
        total += 1
        ok += a == b
        print(f"{scene[0]}: {'같음' if a == b else '다름'}")
        if a != b:
            print("   orig", json.dumps(a, ensure_ascii=False)[:400])
            print("   rust", json.dumps(b, ensure_ascii=False)[:400])
    json.dump(report, open("/tmp/hide-thinking-wire.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
