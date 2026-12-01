#!/usr/bin/env python3
"""`modelOverrides` 대조: 번들 카탈로그 모델·정적 models.yml 모델·발견 없는 정적 공급자에 원본과 같은 덮어쓰기가 걸리는지
원본 `gjc-0.20.0`과 gjcn의 `--list-models`·모의 서버 요청을 견준다.

사용: unshare -n python3 parity/model_overrides_probe.py <gjcn 바이너리>   (네트워크 네임스페이스 안에서 실행. 시작에서 `ip link set lo up`을 띄운다)
      ORIG_ONLY=1 / GJCN_ONLY=1 로 한쪽만 돌릴 수 있다. 접두 인자로 장면을 고른다.

장면:
- 번들 anthropic: id·contextWindow·maxTokens·input·name·없는 id 무시.
- 대소문자: 공급자 키 `Anthropic`(원본 normalizeModelOverrideKeys로 소문자화)와 모델 id 키 대소문자 무시.
- gpt-5.4: 정책(contextWindow=1M) 위에 덮어쓰기. contextWindow 없으면 1M 유지, 있으면 덮은 값.
- 정적 hub: name·contextWindow·maxTokens·wireModelId·reasoning 끄기·thinking 덮어쓰기.
- mock: anthropic-messages 모의 서버가 받은 요청(model id·max_tokens·헤더)으로 `--list-models`에 안 보이는 필드를 견준다.
  원본은 anthropic-messages 전송에서 wireModelId를 보내지 않는다(anthropic.ts:895 주석).
- stable: 원본을 두 번 돌려 출력이 흔들리지 않는지 본다.
"""
import json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
GJCN = sys.argv[1]
OUT = os.path.join(ROOT, "parity", "out", "model-overrides")
BASE = "/tmp/mo283"
CWD = f"{BASE}-cwd"
PORT = 19160

BUNDLE_YML = """providers:
  anthropic:
    apiKey: lit-fake
    modelOverrides:
      claude-sonnet-4-5:
        name: Mine Sonnet
        contextWindow: 12345
        maxTokens: 777
        input: [text]
      Claude-Haiku-4-5:
        contextWindow: 22222
      nope-id:
        name: Nobody
"""

OPENAI_KEEP = """providers:
  openai:
    apiKey: lit-fake
    modelOverrides:
      gpt-5.4:
        name: MyGpt
        maxTokens: 555
"""

OPENAI_CTX = OPENAI_KEEP.replace("maxTokens: 555", "maxTokens: 555\n        contextWindow: 500000")

CASE_YML = """providers:
  Anthropic:
    apiKey: lit-fake
    modelOverrides:
      Claude-Sonnet-4-5: { contextWindow: 1111 }
"""

STATIC_YML = """providers:
  hub:
    baseUrl: http://127.0.0.1:9/v1
    apiKey: lit-fake
    api: anthropic-messages
    modelOverrides:
      m: { name: Overridden, contextWindow: 999, maxTokens: 42, wireModelId: wire-m }
      n: { reasoning: false }
      t: { thinking: { mode: effort, minLevel: low, maxLevel: high, defaultLevel: low } }
    models:
      - { id: m, reasoning: true, input: [text] }
      - { id: n, reasoning: true, input: [text] }
      - { id: t, reasoning: true, input: [text] }
"""

THINK_BUNDLE_YML = """providers:
  anthropic:
    apiKey: lit-fake
    modelOverrides:
      claude-sonnet-4-5:
        thinking: { mode: effort, minLevel: low, maxLevel: high, defaultLevel: low }
"""

MOCK_YML = f"""providers:
  hub:
    baseUrl: http://127.0.0.1:{PORT}/v1
    apiKey: lit-fake
    api: anthropic-messages
    modelOverrides:
      m: {{ name: Overridden, maxTokens: 42, wireModelId: wire-m, headers: {{ X-Ov-Hdr: ov }} }}
    models:
      - {{ id: m, reasoning: false, input: [text] }}
"""

# 공급자 재정의(`providers.X`에 models 없이 전송 키만): 번들 모델의 요청 주소가 바뀐다(원본 `#loadBuiltInModels`).
ANTH_OV_YML = f"""providers:
  anthropic:
    baseUrl: http://127.0.0.1:{PORT}
    apiKey: lit-fake
"""

OPENAI_OV_YML = f"""providers:
  openai:
    baseUrl: http://127.0.0.1:{PORT}
    apiKey: lit-fake
"""

# 정적 모델이 번들 id를 덮되 contextWindow를 안 적은 경우(원본 `#mergeCustomModels`: 안 적은 필드는 번들 값 상속).
SHADOW_YML = """providers:
  anthropic:
    baseUrl: http://127.0.0.1:9
    apiKey: lit-fake
    api: anthropic-messages
    models:
      - { id: claude-haiku-4-5 }
      - { id: claude-haiku-4-5-shadowless, contextWindow: 7777 }
"""

# (사례, models.yml, 환경 키, --list-models 패턴)
CASES = [
    ("bundle-sonnet", BUNDLE_YML, {}, "claude-sonnet-4-5"),
    ("bundle-haiku", BUNDLE_YML, {}, "claude-haiku-4-5"),
    ("bundle-all", BUNDLE_YML, {}, ""),
    ("gpt54-keep", OPENAI_KEEP, {}, "gpt-5.4"),
    ("gpt54-ctx", OPENAI_CTX, {}, "gpt-5.4"),
    ("case-provider", CASE_YML, {"ANTHROPIC_API_KEY": "env-k"}, "claude-sonnet-4-5"),
    ("static", STATIC_YML, {}, ""),
    ("think-bundle", THINK_BUNDLE_YML, {}, "claude-sonnet-4-5"),
    ("shadow-inherit", SHADOW_YML, {}, "claude-haiku-4-5"),
    ("shadow-all", SHADOW_YML, {}, ""),
]


def home_of(name):
    home = f"{BASE}-h-{name}"
    agent = f"{home}/agent"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(agent, mode=0o700)
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    link = f"{home}/.gjc/natives"
    if not os.path.islink(link):
        os.symlink("/root/.gjc/natives", link)
    os.makedirs(CWD, exist_ok=True)
    return home, agent


def base_env(home, extra):
    env = {"PATH": "/usr/bin:/bin", "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off"}
    env.update(extra)
    return env


def run_list(binary, yml, extra, pattern, tag, label):
    home, agent = home_of(tag)
    if yml:
        open(f"{agent}/models.yml", "w").write(yml)
    args = [binary, "--list-models"] + ([pattern] if pattern else [])
    try:
        p = subprocess.run(args, cwd=CWD, env=base_env(home, extra), capture_output=True, timeout=120)
        return p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired as e:
        return "timeout", (e.stdout or b"").decode(errors="replace"), (e.stderr or b"").decode(errors="replace")


def sse(text):
    ev = [
        {"type": "message_start", "message": {"id": "msg_0", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                              "usage": {"input_tokens": 10, "output_tokens": 1}}},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 3}},
        {"type": "message_stop"},
    ]
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in ev)


def responses_sse(text):
    """OpenAI Responses 스트림의 최소 완성 응답."""
    ev = [
        {"type": "response.output_text.delta", "delta": text},
        {"type": "response.completed", "response": {"id": "r1", "object": "response", "status": "completed", "model": "m",
                                                    "output": [{"type": "message", "id": "m1", "status": "completed", "role": "assistant",
                                                                "content": [{"type": "output_text", "text": text, "annotations": []}]}],
                                                    "usage": {"input_tokens": 10, "output_tokens": 3, "total_tokens": 13}}},
    ]
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in ev)


REQUESTS = []


class Mock(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        REQUESTS.append({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()}, "body": body.decode(errors="replace")})
        data = (responses_sse("ok") if self.path.rstrip("/").endswith("responses") else sse("ok")).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


def run_print(binary, tag, yml, model, extra=None):
    home, agent = home_of(tag)
    if yml is not None:
        open(f"{agent}/models.yml", "w").write(yml)
    try:
        p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", model, "hi"], cwd=CWD, env=base_env(home, extra or {}), capture_output=True, timeout=120)
        rc, out, err = p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired as e:
        rc, out, err = "timeout", (e.stdout or b"").decode(errors="replace"), (e.stderr or b"").decode(errors="replace")
    return rc, out, err, list(REQUESTS)

def norm_request(req, body_keys=("model", "max_tokens", "stream", "thinking"), header_keys=("x-ov-hdr", "anthropic-version", "authorization", "x-api-key", "content-type")):
    """요청 하나를 대조용으로 정규화한다(경로·본문·관심 헤더)."""
    body = {}
    try:
        body = json.loads(req["body"])
    except Exception:
        pass
    keep_body = {k: body.get(k) for k in body_keys if k in body}
    keep_hdr = {k: ("set" if k in ("session_id", "x-client-request-id", "user-agent") else v) for k, v in req["headers"].items() if k in header_keys}
    return {"path": req["path"], "body": keep_body, "headers": keep_hdr}

def norm_list(out):
    return re.sub(r"\x1b\[[0-9;]*m", "", out)


def main():
    # unshare -n 안에서는 lo가 올라 있어도 라우트가 없을 수 있어 명시적으로 띄운다.
    subprocess.run(["ip", "link", "set", "lo", "up"], check=False, capture_output=True)
    only_orig, only_gjcn = os.environ.get("ORIG_ONLY"), os.environ.get("GJCN_ONLY")
    prefixes = sys.argv[2:]
    os.makedirs(OUT, exist_ok=True)
    diffs = 0
    total = 0

    def one(name, fn):
        nonlocal diffs, total
        if prefixes and not any(name.startswith(p) for p in prefixes):
            return
        res = {}
        for label, binary, skip in (("orig", ORIG, only_gjcn), ("gjcn", GJCN, only_orig)):
            if skip:
                continue
            res[label] = fn(binary, f"{name}-{label}")
            open(f"{OUT}/{name}-{label}.txt", "w").write(str(res[label]))
        total += 1
        if len(res) == 2:
            same = res["orig"] == res["gjcn"]
            diffs += 0 if same else 1
            print(f"{'OK  ' if same else 'DIFF'} {name}")
            if not same:
                for label in ("orig", "gjcn"):
                    print(f"     {label}: {str(res[label])[:400]}")
        else:
            label, r = next(iter(res.items()))
            print(f"{name} {label}: {str(r)[:300]}")

    # --list-models 장면들
    def list_case(binary, tag, yml, extra, pattern):
        rc, out, err = run_list(binary, yml, extra, pattern, tag, "")
        return rc, norm_list(out), err.strip().splitlines()[-3:] if err.strip() else []

    for cname, yml, extra, pattern in CASES:
        one(f"list-{cname}", lambda b, t, y=yml, e=extra, p=pattern: list_case(b, t, y, e, p))

    # 모의 서버 요청 대조(보이지 않는 필드: wireModelId·maxTokens·headers·인증 헤더)
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Mock)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    def mock_case(binary, tag, yml=MOCK_YML, model="hub/m", extra=None, body_keys=None, header_keys=None):
        REQUESTS.clear()
        rc, out, err, reqs = run_print(binary, tag, yml, model, extra)
        kw = {}
        if body_keys is not None:
            kw["body_keys"] = body_keys
        if header_keys is not None:
            kw["header_keys"] = header_keys
        return {"rc": rc, "requests": [norm_request(r, **kw) for r in reqs], "stderr_tail": err.strip().splitlines()[-2:] if err.strip() else []}

    # (d) 정적 anthropic-messages 끝점의 인증 머리: `auth`를 안 적으면 원본은 Bearer만 보낸다(isOAuth).
    one("mock-request", mock_case)
    # (a) `providers.anthropic.baseUrl`만 있으면 번들 모델의 요청이 모의 서버로 온다.
    # 번들 모델의 `thinking` 기본값은 원본과 다른 기존 차이가 있어(추론 기본 수준 해석) 본문 비교에서 뺀다.
    one("mock-anthropic-override", lambda b, t: mock_case(b, t, yml=ANTH_OV_YML, model="anthropic/claude-haiku-4-5",
                                                        body_keys=("model", "max_tokens", "stream"),
                                                        header_keys=("anthropic-version", "anthropic-beta", "authorization", "x-api-key", "content-type")))
    # (b) `providers.openai.baseUrl`도 같은 방식 — 번들 모델의 api(openai-responses) 그대로.
    one("mock-openai-override", lambda b, t: mock_case(b, t, yml=OPENAI_OV_YML, model="openai/gpt-4.1-mini",
                                                     body_keys=("model", "stream", "max_output_tokens", "store", "instructions"),
                                                     header_keys=("authorization", "session_id", "x-client-request-id")))
    # env `<NAME>_BASE_URL`도 번들 공급자의 주소를 바꾼다(models.yml 없음, `resolveProviderBaseUrlFromEnv`).
    one("mock-env-anthropic", lambda b, t: mock_case(b, t, yml=None, model="anthropic/claude-haiku-4-5",
                                                    extra={"ANTHROPIC_API_KEY": "lit-fake", "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{PORT}"},
                                                    body_keys=("model", "max_tokens", "stream"),
                                                    header_keys=("anthropic-version", "anthropic-beta", "authorization", "x-api-key", "content-type")))

    # 원본 안정성: 같은 장면 두 번
    if not only_gjcn:
        a = tuple(run_list(ORIG, BUNDLE_YML, {}, "claude-sonnet-4-5", "stable-a", "")[:2])
        b = tuple(run_list(ORIG, BUNDLE_YML, {}, "claude-sonnet-4-5", "stable-b", "")[:2])
        total += 1
        if a == b:
            print("OK   stable-orig")
        else:
            diffs += 1
            print("DIFF stable-orig")

    print(f"사례 {total}건, 차이 {diffs}건")
    sys.exit(1 if diffs else 0)


main()
