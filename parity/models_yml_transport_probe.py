"""models.yml 전송 설정(authHeader·cacheRetention·streamIdleTimeoutMs) 원본 대 재구현 대조.

장면마다 models.yml과 env를 새로 깔고 `-p` 한 번을 돌려, 모의 상류가 받은 인증·세션 헤더, 본문의 캐시 표지
(`cache_control` 전부·`prompt_cache_retention`·`prompt_cache_key` 유무), 종료 코드와 stderr/stdout을 견준다.

실행: python3 -B parity/models_yml_transport_probe.py [--only 이름,...] [-v]
"""
import json, os, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from transform_switch_probe import ORIG, RUST, anth_reply, comp_reply, resp_reply  # noqa: E402

PORT = 19301
BASE = "/tmp/mytp"
STATE = {"reply": b"", "stall": 0.0, "reqs": []}
U = f"http://127.0.0.1:{PORT}"


def google_reply(text):
    chunk = {"candidates": [{"content": {"parts": [{"text": text}], "role": "model"}, "finishReason": "STOP", "index": 0}],
             "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 20, "totalTokenCount": 30}}
    return f"data: {json.dumps(chunk, ensure_ascii=False)}\r\n\r\n".encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_GET(self):
        data = b'{"object":"list","data":[]}'
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        try:
            parsed = json.loads(body)
        except ValueError:
            parsed = None
        STATE["reqs"].append({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": parsed})
        data = STATE["reply"]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("connection", "close")
        self.end_headers()
        stall = STATE["stall"]
        if stall:
            # 첫 이벤트 하나를 보낸 뒤 멈춘다(유휴 감시 대상).
            cut = data.find(b"\n\n") + 2
            self.wfile.write(data[:cut])
            self.wfile.flush()
            time.sleep(stall)
            data = data[cut:]
        try:
            self.wfile.write(data)
            self.wfile.flush()
        except OSError:
            pass
        self.close_connection = True


def provider(name, api, extra="", models="- {id: m, name: m, reasoning: false, input: [text], contextWindow: 200000, maxTokens: 32000}", base=None):
    base = base or {"anthropic-messages": U, "google-generative-ai": f"{U}/v1beta"}.get(api, f"{U}/v1")
    lines = [f"  {name}:", f"    baseUrl: {base}", "    apiKey: sk-lit", f"    api: {api}"]
    lines += [f"    {l}" for l in extra.strip().splitlines() if l.strip()]
    lines.append("    models:")
    lines += [f"    {l}" for l in models.strip().splitlines()]
    return "providers:\n" + "\n".join(lines) + "\n"


ANTH = anth_reply([("text", "답")])
COMP = comp_reply("답")
RESP = resp_reply("요약", "답")
GOOG = google_reply("답")
CLAUDE = "- {id: claude-x, name: claude-x, reasoning: false, input: [text], contextWindow: 200000, maxTokens: 32000}"
CLAUDE_LONG = "- {id: claude-x, name: claude-x, reasoning: false, input: [text], contextWindow: 200000, maxTokens: 32000, cacheRetention: long}"

# (이름, models.yml, 모델, 응답, env, 멈춤 초)
CASES = [
    ("anth-authheader-apikey", provider("p", "anthropic-messages", "auth: apiKey\nauthHeader: true"), "p/m", ANTH, {}, 0),
    ("anth-authheader-oauth", provider("p", "anthropic-messages", "authHeader: true"), "p/m", ANTH, {}, 0),
    ("anth-authheader-false", provider("p", "anthropic-messages", "auth: apiKey\nauthHeader: false"), "p/m", ANTH, {}, 0),
    ("comp-authheader-explicit", provider("p", "openai-completions", "authHeader: true\nheaders: {Authorization: Bearer explicit, X-A: '1'}"), "p/m", COMP, {}, 0),
    ("comp-authheader-literal", provider("p", "openai-completions", "authHeader: true"), "p/m", COMP, {}, 0),
    ("resp-authheader-literal", provider("p", "openai-responses", "authHeader: true"), "p/m", RESP, {}, 0),
    ("anth-model-header-only", provider("p", "anthropic-messages", "auth: apiKey", "- {id: m, name: m, input: [text], headers: {authorization: Bearer mine}}"), "p/m", ANTH, {}, 0),
    ("anth-oauth-model-header-only", provider("p", "anthropic-messages", "", "- {id: m, name: m, input: [text], headers: {authorization: Bearer mine}}"), "p/m", ANTH, {}, 0),
    ("comp-model-header-only", provider("p", "openai-completions", "", "- {id: m, name: m, input: [text], headers: {authorization: Bearer mine}}"), "p/m", COMP, {}, 0),
    ("comp-authheader-env", provider("p", "openai-completions", "authHeader: true").replace("apiKey: sk-lit", "apiKey: MYTP_KEY"), "p/m", COMP, {"MYTP_KEY": "sk-from-env"}, 0),
    ("google-authheader", provider("p", "google-generative-ai", "authHeader: true"), "p/m", GOOG, {}, 0),
    ("google-plain", provider("p", "google-generative-ai"), "p/m", GOOG, {}, 0),
    ("anth-model-authheader-header", provider("p", "anthropic-messages", "auth: apiKey\nauthHeader: true", "- {id: m, name: m, input: [text], headers: {authorization: Bearer mine}}"), "p/m", ANTH, {}, 0),
    ("anth-cr-default", provider("p", "anthropic-messages", "auth: apiKey\ncompat: {supportsLongCacheRetention: true}", CLAUDE), "p/claude-x", ANTH, {}, 0),
    ("anth-cr-none", provider("p", "anthropic-messages", "auth: apiKey\ncacheRetention: none\ncompat: {supportsLongCacheRetention: true}", CLAUDE), "p/claude-x", ANTH, {}, 0),
    ("anth-cr-short", provider("p", "anthropic-messages", "auth: apiKey\ncacheRetention: short\ncompat: {supportsLongCacheRetention: true}", CLAUDE), "p/claude-x", ANTH, {}, 0),
    ("anth-cr-model-over-provider", provider("p", "anthropic-messages", "auth: apiKey\ncacheRetention: none\ncompat: {supportsLongCacheRetention: true}", CLAUDE_LONG), "p/claude-x", ANTH, {}, 0),
    ("anth-cr-env-short", provider("p", "anthropic-messages", "auth: apiKey\ncompat: {supportsLongCacheRetention: true}", CLAUDE), "p/claude-x", ANTH, {"GJC_CACHE_RETENTION": "short"}, 0),
    ("anth-cr-env-pi-long", provider("p", "anthropic-messages", "auth: apiKey\ncompat: {supportsLongCacheRetention: true}", CLAUDE), "p/claude-x", ANTH, {"PI_CACHE_RETENTION": "long"}, 0),
    ("anth-cr-model-beats-env", provider("p", "anthropic-messages", "auth: apiKey\ncompat: {supportsLongCacheRetention: true}", CLAUDE_LONG), "p/claude-x", ANTH, {"GJC_CACHE_RETENTION": "short"}, 0),
    ("anth-cr-long-unsupported", provider("p", "anthropic-messages", "auth: apiKey", CLAUDE_LONG), "p/claude-x", ANTH, {}, 0),
    ("resp-cr-default", provider("p", "openai-responses"), "p/m", RESP, {}, 0),
    ("resp-cr-none", provider("p", "openai-responses", "cacheRetention: none"), "p/m", RESP, {}, 0),
    ("resp-cr-long", provider("p", "openai-responses", "cacheRetention: long"), "p/m", RESP, {}, 0),
    ("resp-env-long", provider("p", "openai-responses"), "p/m", RESP, {"GJC_CACHE_RETENTION": "long"}, 0),
    ("comp-idle-model", provider("p", "openai-completions", "", "- {id: m, name: m, input: [text], streamIdleTimeoutMs: 1500}"), "p/m", COMP, {}, 5),
    ("comp-idle-provider", provider("p", "openai-completions", "streamIdleTimeoutMs: 1500"), "p/m", COMP, {}, 5),
    ("comp-idle-env-beats-model", provider("p", "openai-completions", "", "- {id: m, name: m, input: [text], streamIdleTimeoutMs: 60000}"), "p/m", COMP, {"PI_STREAM_IDLE_TIMEOUT_MS": "1500"}, 5),
    ("resp-idle-model", provider("p", "openai-responses", "", "- {id: m, name: m, input: [text], streamIdleTimeoutMs: 1500}"), "p/m", RESP, {}, 5),
    ("anth-idle-ignored", provider("p", "anthropic-messages", "auth: apiKey\nstreamIdleTimeoutMs: 1500"), "p/m", ANTH, {}, 4),
    ("comp-idle-negative", provider("p", "openai-completions", "streamIdleTimeoutMs: -1"), "p/m", COMP, {}, 0),
    ("comp-cr-invalid", provider("p", "openai-completions", "cacheRetention: forever"), "p/m", COMP, {}, 0),
    ("comp-authheader-invalid", provider("p", "openai-completions", "authHeader: 'yes'"), "p/m", COMP, {}, 0),
    # requestTransform(rt-): 헤더 빼기·넣기·프록시 프로필, extraBody(보호 키·이미 있는 키 무시), 공급자→모델→modelOverrides 합치기.
    ("rt-comp-proxy", provider("p", "openai-completions", "headers: {X-A: '1', X-B: '2'}\nrequestTransform: {profile: openai-proxy, stripHeaders: [x-a], setHeaders: {x-c: '3', x-b: null}, extraBody: {foo: 1, model: hijack, store: true, constructor: 5}}"), "p/m", COMP, {}, 0),
    ("rt-resp-merge", provider("p", "openai-responses", "requestTransform: {extraBody: {foo: 1}, setHeaders: {x-a: prov, x-b: prov}}\nmodelOverrides: {m: {requestTransform: {extraBody: {bar: 2}, setHeaders: {X-A: ov}}}}", "- {id: m, name: m, input: [text], requestTransform: {setHeaders: {x-c: mdl, x-b: mdl}}}"), "p/m", RESP, {}, 0),
    ("rt-comp-compat-extra", provider("p", "openai-completions", "compat: {extraBody: {seed: 7, max_tokens: 1, messages_note: c}}\nrequestTransform: {extraBody: {seed: 9, enable_thinking: true, chat_template_kwargs: {a: 1}, top_k: 4}}"), "p/m", COMP, {}, 0),
    ("rt-strip-auth", provider("p", "openai-completions", "requestTransform: {stripHeaders: [Authorization]}"), "p/m", COMP, {}, 0),
    ("rt-resp-proxy-ua", provider("p", "openai-responses", "requestTransform: {profile: openai-proxy, setHeaders: {User-Agent: mine}}"), "p/m", RESP, {}, 0),
    ("bundled-anth-retention-none", f"providers:\n  anthropic:\n    baseUrl: {U}\n    apiKey: sk-lit\n    cacheRetention: none\n", "anthropic/claude-sonnet-4-5", ANTH, {}, 0),
    ("bundled-openai-retention-long", f"providers:\n  openai:\n    baseUrl: {U}/v1\n    apiKey: sk-lit\n    cacheRetention: long\n", "openai/gpt-4o-mini", RESP, {}, 0),
    ("rt-bundled-openai", f"providers:\n  openai:\n    baseUrl: {U}/v1\n    apiKey: sk-lit\n    requestTransform: {{setHeaders: {{x-c: b}}, extraBody: {{foo: 3}}}}\n", "openai/gpt-4o-mini", RESP, {}, 0),
]

# requestTransform 사례에서 볼 헤더·본문 키(원본 SDK 고유 헤더 `x-stainless-*` 차이는 B-07로 따로 둔다).
RT_HEADERS = ("authorization", "x-a", "x-b", "x-c", "user-agent")
RT_BODY = ("foo", "bar", "model", "store", "constructor", "seed", "max_tokens", "messages_note", "enable_thinking", "chat_template_kwargs", "top_k")

KEEP_HEADERS = ("authorization", "x-api-key", "x-goog-api-key", "session_id", "x-client-request-id", "x-a")


def cache_marks(v, out):
    if isinstance(v, dict):
        for k, x in v.items():
            if k == "cache_control":
                out.append(json.dumps(x, sort_keys=True))
            else:
                cache_marks(x, out)
    elif isinstance(v, list):
        for x in v:
            cache_marks(x, out)
    return out


def run(binary, case):
    name, yml, model, reply, extra_env, stall = case
    shutil.rmtree(BASE, ignore_errors=True)
    agent, work = f"{BASE}/home/agent", f"{BASE}/work"
    os.makedirs(agent)
    os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(yml)
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    env = {"PATH": os.environ["PATH"], "HOME": f"{BASE}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **extra_env}
    STATE.update(reply=reply, stall=stall, reqs=[])
    p = subprocess.run([binary, "-p", "--model", model, "질문"], cwd=work, env=env, capture_output=True, timeout=120)
    reqs = []
    for r in STATE["reqs"]:
        b = r["body"] if isinstance(r["body"], dict) else {}
        reqs.append({
            "headers": {k: r["headers"][k] for k in KEEP_HEADERS if k in r["headers"]},
            "cache": cache_marks(b, []),
            "prompt_cache_retention": b.get("prompt_cache_retention"),
            "prompt_cache_key": "prompt_cache_key" in b,
        })
        if name.startswith("rt-"):
            ua = r["headers"].get("user-agent")
            reqs[-1]["rt_headers"] = {k: r["headers"][k] for k in RT_HEADERS if k in r["headers"] and not (k == "user-agent" and not ua.startswith(("Gajae", "mine")))}
            reqs[-1]["rt_body"] = {k: b[k] for k in RT_BODY if k in b}
    # 세션 id는 실행마다 다르다.
    for r in reqs:
        for k in ("session_id", "x-client-request-id"):
            if k in r["headers"]:
                r["headers"][k] = "<sid>"
    return {"rc": p.returncode, "stdout": p.stdout.decode(errors="replace").strip()[-400:], "stderr": p.stderr.decode(errors="replace").strip()[-400:], "reqs": reqs}


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    verbose = "-v" in sys.argv
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    same = total = 0
    for case in CASES:
        if only and case[0] not in only:
            continue
        total += 1
        a, b = run(ORIG, case), run(RUST, case)
        ok = a == b
        same += ok
        print(f"{'같음' if ok else '다름'} {case[0]}")
        if not ok or verbose:
            print("  O", json.dumps(a, ensure_ascii=False))
            print("  R", json.dumps(b, ensure_ascii=False))
    srv.shutdown()
    print(f"{same}/{total}")


if __name__ == "__main__":
    main()
