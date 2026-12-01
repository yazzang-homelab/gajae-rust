"""OpenAI Responses 도구 선언 대조(원본 gjc 0.20.0 ↔ gjcn, print 모드).

모의 서버가 받은 첫 본 요청의 `tools`(도구마다 이름·type·strict·parameters), `tool_choice`, `parallel_tool_calls`를 적는다.
원본 `supportsStrictMode`(공급자 openai·azure·github-copilot 또는 OpenAI 본가 주소)면 도구를 strict로 강제하고,
`resolveReservedToolNames`(opencode-zen·opencode-go의 `web_search`)는 선언에서 뺀다.
두 쪽의 기본 도구 목록이 다를 수 있어 양쪽에 다 있는 도구만 견주고, 한쪽에만 있는 이름은 따로 적는다.
실행: `python3 -B parity/responses_tools_wire_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, shutil, subprocess, sys, threading
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import service_tier_wire_probe as W

PORT = 19243
STATE = {"reqs": []}


class H(W.H):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length", "0"))) or b"{}"
        body = json.loads(raw)
        if body.get("tools") and any((t.get("name") or (t.get("function") or {}).get("name")) == "set_title" for t in body["tools"]):
            self.send_response(500); self.send_header("content-length", "0"); self.end_headers(); return
        STATE["reqs"].append(body)
        # 거절 장면: strict가 실린 첫 요청을 strict 탓으로 400 거절한다.
        if STATE.get("reject") and any((t.get("function") or {}).get("strict") for t in body.get("tools") or []):
            err = json.dumps({"error": {"message": "Tools with mixed values for 'strict' are not allowed", "type": "invalid_request_error"}}).encode()
            self.send_response(400); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(err))); self.end_headers(); self.wfile.write(err); return
        data = W.responses_reply(None) if self.path.endswith("/responses") else W.completions_reply(None)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


MODELS = """providers:
  {prov}:
    baseUrl: http://127.0.0.1:{port}/v1
    apiKey: sk-mock
    api: {api}
    auth: apiKey
    models:
    - id: gpt-5
      name: gpt-5
      reasoning: false
      input: [text]
      cost: {{input: 1, output: 2, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 64000
"""

# (이름, 공급자 id, api, 추가 인자)
SCENES = [
    ("openai-strict", "openai", "openai-responses", []),
    ("mock-plain", "mock", "openai-responses", []),
    ("zen-reserved", "opencode-zen", "openai-responses", []),
    ("openai-no-tools", "openai", "openai-responses", ["--no-tools"]),
    ("comp-openai-strict", "openai", "openai-completions", []),
    ("comp-mock-plain", "mock", "openai-completions", []),
    ("comp-cerebras-all", "cerebras", "openai-completions", []),
    ("comp-cerebras-strict-only", "cerebras", "openai-completions", ["--tools", "read,find"]),
    ("comp-cerebras-reject", "cerebras", "openai-completions", ["--tools", "read,find"]),
    ("tools-todo", "mock", "openai-completions", ["--tools", "read,todo_write"]),
    # 이름 차례가 사용자 차례인지 레지스트리 차례인지 가른다.
    ("tools-order", "mock", "openai-completions", ["--tools", "find,todo_write,ask,read"]),
    # 도구 찾기를 끄면 묶음 나누기 없이 사용자 차례다.
    ("tools-order-off", "mock", "openai-completions", ["--tools", "find,todo_write,ask,read"], "tools:\n  discoveryMode: \"off\"\n"),
    # 숨은·선택 도구 전부: 기본 목록에 없는 도구 스키마의 키 순서까지 견준다.
    ("tools-all", "mock", "openai-completions", ["--tools", "read,bash,edit,ast_grep,ast_edit,ask,debug,bisect,eval,python,ssh,find,search,lsp,browser,task,subagent,job,monitor,cron,recipe,irc,todo_write,web_search,search_tool_bm25,skill_discovery,telegram_send,write,skill,goal,move_session,resolve"]),
]


def summarize(body):
    if body is None:
        return None
    tools = body.get("tools")
    # 키 순서까지 견준다(요청 바이트·캐시 접두가 순서에 묶인다).
    return {
        "tools": None if tools is None else {(t.get("name") or t["function"]["name"]): json.dumps(t, ensure_ascii=False) for t in tools},
        "order": None if tools is None else [t.get("name") or t["function"]["name"] for t in tools],
        "tool_choice": body.get("tool_choice"),
        "parallel_tool_calls": body.get("parallel_tool_calls"),
    }


def run(binary, label, scene):
    name, prov, api, extra = scene[:4]
    extra_cfg = scene[4] if len(scene) > 4 else ""
    base = f"/tmp/rtw-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(prov=prov, port=PORT, api=api))
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n" + extra_cfg)
    STATE["reqs"] = []
    STATE["reject"] = name.endswith("-reject")
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--no-session", *extra, "--model", f"{prov}/gpt-5", "hi"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    # 거절 장면은 두 번째(다시 보낸) 요청과 요청 수를 본다.
    pick = STATE["reqs"][-1] if STATE["reject"] and STATE["reqs"] else (STATE["reqs"][0] if STATE["reqs"] else None)
    out = {"req": summarize(pick), "exit": p.returncode}
    if STATE["reject"]:
        out["req"]["count"] = len(STATE["reqs"])
    return out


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
        ta = (a["req"] or {}).get("tools")
        tb = (b["req"] or {}).get("tools")
        only_a = sorted(set(ta or {}) - set(tb or {}))
        only_b = sorted(set(tb or {}) - set(ta or {}))
        common = sorted(set(ta or {}) & set(tb or {}))
        diffs = [n for n in common if ta[n] != tb[n]]
        rest_same = {k: v for k, v in (a["req"] or {}).items() if k != "tools"} == {k: v for k, v in (b["req"] or {}).items() if k != "tools"}
        same = not diffs and rest_same and a["exit"] == b["exit"] and (ta is None) == (tb is None)
        total += 1
        ok += same
        print(f"{scene[0]}: {'같음' if same else '다름'} (공통 도구 {len(common)}개)")
        if only_a or only_b:
            print(f"   원본에만 {only_a} · gjcn에만 {only_b}")
        for n in diffs:
            print(f"   {n} orig {json.dumps(ta[n], ensure_ascii=False)[:300]}")
            print(f"   {n} rust {json.dumps(tb[n], ensure_ascii=False)[:300]}")
        if not rest_same or a["exit"] != b["exit"] or (ta is None) != (tb is None):
            print("   orig", json.dumps({k: v for k, v in (a["req"] or {}).items() if k != "tools"} | {"exit": a["exit"], "tools?": ta is not None}, ensure_ascii=False))
            print("   rust", json.dumps({k: v for k, v in (b["req"] or {}).items() if k != "tools"} | {"exit": b["exit"], "tools?": tb is not None}, ensure_ascii=False))
    json.dump(report, open("/tmp/responses-tools-wire.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
