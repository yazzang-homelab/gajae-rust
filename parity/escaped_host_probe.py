"""이스케이프 인자 호출의 호스트 임시 이벤트 거절 대조(원본 gjc 0.20.0 ↔ gjcn, print json 모드, 모의 Anthropic).

원본 세션 호스트는 스트리밍 중 `escapedNonAsciiArguments`가 붙은 도구 호출 블록의 임시 이벤트를 거절한다
(`setProvisionalAssistantMessageEventInterceptor` → `false`). 그 이벤트는 나가지 않고, 앞서 글이 나갔어도 그 응답은 재샘플된다.
장면마다 요청 수, 출력 이벤트 종류 순서(갱신 이벤트는 하위 종류까지), 세션의 도구 결과를 견준다.
`managed-*` 장면은 사슬 2개(`modelRoles.default`)의 관리형 폴백에서 모델별 응답을 주고, 요청마다 모델·역할·복구 지시 여부와
메시지·알림·사슬 이동 이벤트의 내용까지 견준다(원본 `escaped_arguments_discarded` → 같은 모델 재시도 2회 → 사슬 이동/소진).
실행: `python3 -B parity/escaped_host_probe.py [--only a,b] [-v]`(gjcn-work.slice 안에서).
"""
import glob, json, os, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN = f"{ROOT}/gjcn/target/debug/gjcn"
PORT = 19421
STATE = {"case": None, "n": 0}

# 짝 없는 서로게이트 이스케이프: JSON으로는 읽히지만 실행할 수 없는 인자(원본 `collectUnsafeUnicodeEscapeEvidence`).
LONE = '{"command":"echo \\ud800"}'
OK = '{"command":"echo ok"}'
CASES = {
    # 도구 호출만: 내용 이벤트가 호출 블록뿐이다.
    "call-only": [[("tool", LONE)], [("text", "끝")]],
    # 글이 먼저 나간 뒤 이스케이프 호출: 원본 호스트는 호출 이벤트를 거절해 재샘플한다.
    "text-then-call": [[("text", "먼저"), ("tool", LONE)], [("text", "끝")]],
    # 정상 호출과 이스케이프 호출이 한 응답에.
    "ok-and-bad": [[("tool", OK), ("tool", LONE)], [("text", "끝")]],
    # 재샘플 예산(2회)을 다 쓰면 호출별 거절.
    "exhaust": [[("text", "a"), ("tool", LONE)], [("text", "b"), ("tool", LONE)], [("text", "c"), ("tool", LONE)], [("text", "끝")]],
    # 관리형 폴백(사슬 2개): 모델별 응답 목록. 앞 모델이 계속 이스케이프하면 같은 모델 재시도 뒤 사슬을 옮긴다.
    "managed-advance": {"claude-sonnet-4-5": [[("tool", LONE)]] * 8, "claude-2": [[("text", "끝")]]},
    # 관리형: 한 번 이스케이프한 뒤 고쳐 쓴다.
    "managed-recover": {"claude-sonnet-4-5": [[("tool", LONE)], [("tool", OK)], [("text", "끝")]], "claude-2": [[("text", "둘째")]]},
    # 관리형: 두 모델 모두 계속 이스케이프 — 사슬 끝에서 닫힌다.
    "managed-exhaust": {"claude-sonnet-4-5": [[("tool", LONE)]] * 8, "claude-2": [[("tool", LONE)]] * 8},
}


def ev(name, data):
    return f"event: {name}\ndata: {json.dumps(data, ensure_ascii=False)}\n\n"


def reply(i, blocks):
    out = [ev("message_start", {"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "content": [], "stop_reason": None, "usage": {"input_tokens": 1, "output_tokens": 1}}})]
    stop = "end_turn"
    for k, (kind, body) in enumerate(blocks):
        if kind == "text":
            out += [ev("content_block_start", {"type": "content_block_start", "index": k, "content_block": {"type": "text", "text": ""}}),
                    ev("content_block_delta", {"type": "content_block_delta", "index": k, "delta": {"type": "text_delta", "text": body}})]
        else:
            stop = "tool_use"
            out += [ev("content_block_start", {"type": "content_block_start", "index": k, "content_block": {"type": "tool_use", "id": f"toolu_{i}_{k}", "name": "bash", "input": {}}}),
                    ev("content_block_delta", {"type": "content_block_delta", "index": k, "delta": {"type": "input_json_delta", "partial_json": body}})]
        out.append(ev("content_block_stop", {"type": "content_block_stop", "index": k}))
    out += [ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 1}}), ev("message_stop", {"type": "message_stop"})]
    return out


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        steps = CASES[STATE["case"]]
        i = STATE["n"]
        STATE["n"] += 1
        model = body.get("model", "")
        last = (body.get("messages") or [{}])[-1]
        content = last.get("content")
        text = content if isinstance(content, str) else "".join(c.get("text", "") for c in content or [] if isinstance(c, dict))
        STATE["log"].append({"model": model, "role": last.get("role"), "recovery": "escaped" in text.lower() and "utf-8" in text.lower(), "roles": [m.get("role") for m in body.get("messages") or []], "last": text[:80]})
        if isinstance(steps, dict):
            seq = steps.get(model, [])
            j = STATE["per"].get(model, 0)
            STATE["per"][model] = j + 1
            blocks = seq[j] if j < len(seq) else [("text", "끝")]
        else:
            blocks = steps[i] if i < len(steps) else [("text", "끝")]
        parts = [e.encode() for e in reply(i, blocks)]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(sum(map(len, parts))))
        self.end_headers()
        # 실제 스트리밍처럼 이벤트마다 나눠 보낸다. 한 번에 보내면 원본 공급자가 블록 끝까지 먼저 처리해, 앞선 델타 이벤트의
        # 공유 부분 메시지에도 이스케이프 표지가 이미 붙어 거절 범위가 시점에 따라 달라진다.
        for part in parts:
            self.wfile.write(part)
            self.wfile.flush()
            time.sleep(0.03)


MODELS = """providers:
  anth:
    baseUrl: http://127.0.0.1:{port}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - id: claude-sonnet-4-5
      name: claude-sonnet-4-5
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
    - id: claude-2
      name: claude-2
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, case, tag):
    base = f"/tmp/escaped-host-probe/{tag}-{case}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS.format(port=PORT))
    managed = isinstance(CASES[case], dict)
    config = "startup:\n  checkUpdate: false\nretry:\n  enabled: false\n"
    if managed:
        config = ("startup:\n  checkUpdate: false\nretry:\n  baseDelayMs: 30\n  maxDelayMs: 120\n  requestMaxRetries: 0\n  streamMaxRetries: 0\n"
                  "fallback:\n  maxAttempts: 1\nmodelRoles:\n  default: anth/claude-sonnet-4-5,anth/claude-2\n")
    open(f"{agent}/config.yml", "w").write(config)
    STATE.update(case=case, n=0, log=[], per={})
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    model_args = [] if managed else ["--model", "anth/claude-sonnet-4-5"]
    p = subprocess.run([binary, "-p", "--mode", "json", *model_args, "--tools", "bash", "hi"],
                       cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    events = []
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        t = e.get("type")
        if t == "message_update":
            t += ":" + (e.get("assistantMessageEvent") or {}).get("type", "?")
        if t and not t.startswith("session") and t not in ("todo_reminder",):
            if t in ("message_start", "message_end"):
                m = e.get("message") or {}
                t += ":" + json.dumps({"role": m.get("role"), "model": m.get("model"), "stop": m.get("stopReason"), "error": m.get("errorMessage"), "content": (m.get("content") if m.get("role") != "custom" else len(m.get("content") or "") > 0) if m.get("role") != "assistant" else [c.get("type") for c in m.get("content") or []]}, ensure_ascii=False)
            if t in ("notice", "model_fallback_switched", "auto_retry_start", "auto_retry_end"):
                t += ":" + json.dumps({k: v for k, v in e.items() if k not in ("type", "timestamp", "delayMs", "eventId")}, ensure_ascii=False, sort_keys=True)
            events.append(t)
    results = []
    for f in glob.glob(f"{agent}/sessions/*/*.jsonl"):
        for line in open(f):
            e = json.loads(line)
            m = e.get("message") or {}
            if e.get("type") == "message" and m.get("role") == "toolResult":
                text = "".join(c.get("text", "") for c in m.get("content") or [] if c.get("type") == "text")
                results.append({"text": text[:300], "isError": m.get("isError", False)})
            if e.get("type") == "message" and m.get("role") == "assistant":
                results.append({"assistant": [c.get("type") for c in m.get("content") or []], "stop": m.get("stopReason"), "model": m.get("model"), "error": m.get("errorMessage")})
    out = {"rc": p.returncode, "requests": STATE["n"], "events": events, "session": results}
    if managed:
        out["log"] = STATE["log"]
    return out


def main():
    args = sys.argv[1:]
    verbose = "-v" in args
    only = set(args[args.index("--only") + 1].split(",")) if "--only" in args else None
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    names = [c for c in CASES if not only or c in only]
    same = 0
    for case in names:
        a, b = run(ORIG, case, "orig"), run(GJCN, case, "gjcn")
        ok = a == b
        same += ok
        print(f"{case}: {'같음' if ok else '다름'}")
        if not ok or verbose:
            print("   원본", json.dumps(a, ensure_ascii=False))
            print("   gjcn", json.dumps(b, ensure_ascii=False))
    print(f"합계 일치 {same}/{len(names)}")


if __name__ == "__main__":
    main()
