#!/usr/bin/env python3
"""세션 수준 자동 재시도(auto retry) 탐침.

자체 mock 서버(표준 라이브러리)가 시나리오 단계대로 응답하고, 원본과 재구현을 같은 시나리오로
돌려 종료 코드·stderr·json 이벤트 열·mock이 받은 요청 수·세션 파일을 견준다.
`parity/compaction_probe.py`의 산출물 구조를 본뜬다.

사용: retry_probe.py run <out_dir> <binary> <시나리오>      결과를 <out_dir>에 쓴다
      retry_probe.py run-all <접두> <binary>               전 시나리오를 <접두>-<시나리오>에 쓴다
      retry_probe.py --compare <orig_dir> <gjcn_dir>       두 산출물을 견준다
시나리오 단계: {"err":상태,본문[,헤더]} {"text":글} {"empty":1} {"sse_err":[앞 텍스트,오류본문]}
              {"cut":1} {"slow":ms,"step":단계}
"""
import glob
import json
import os
import re
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("RETRY_PROBE_PORT", "19110"))
D = os.environ.get("RETRY_PROBE_DIR", "/tmp/gjc-parity-retry")
WORK = D + "/work"

RATE_LIMIT = '{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}'
OVERLOADED = '{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}'
BAD_REQUEST = '{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}'
API_ERROR = '{"type":"error","error":{"type":"api_error","message":"weird upstream thing"}}'
BAD_REQ = '{"type":"error","error":{"type":"invalid_request_error","message":"bad request"}}'

SMALL_DELAY = {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0}}
BARE_NO_SDK = {"retry": {"requestMaxRetries": 0, "streamMaxRetries": 0}}
DISABLED = {"retry": {"enabled": False, "requestMaxRetries": 0, "streamMaxRetries": 0}}
LEGACY_ONE = {"retry": {"maxRetries": 1, "baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0}}
FIRST_EVENT = {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0, "streamFirstEventTimeoutMs": 300}}

SCENARIOS = {
    # 429 한 번 뒤 성공(legacy 설정 경로): 재시도 → 복구.
    "rate-then-ok": {"steps": [{"err": [429, RATE_LIMIT]}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 500 한 번 뒤 성공, 설정 없음(bare default): 상태 코드 사실이 있어 재시도하지 않는다.
    "bare-500": {"steps": [{"err": [500, '{"error":{"message":"upstream broke"}}']}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # 503(로컬 엔드포인트 패턴 일치): bare → typed 사실이 재시도를 막는다.
    "bare-503": {"steps": [{"err": [503, OVERLOADED]}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # 같은 503, legacy: 로컬 모델 가용성 분류(local_unavailable)로 재시도 대상이 아니다.
    "legacy-503": {"steps": [{"err": [503, OVERLOADED]}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 500 한 번 뒤 성공(legacy): 일시 오류로 무제한 재시도.
    "legacy-500": {"steps": [{"err": [500, '{"error":{"message":"upstream broke"}}']}, {"text": "recovered"}], "config": SMALL_DELAY},
    # Retry-After 지시: 429 + retry-after: 1 (legacy).
    "retry-after": {"steps": [{"err": [429, RATE_LIMIT, {"retry-after": "1"}]}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 내용 없는 과부하 봉투(typed overload): bare default에서도 재시도한다.
    "envelope-bare": {"steps": [{"sse_err": ["", OVERLOADED]}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # 같은 봉투, legacy 경로: typed overload는 유한 재시도(unbounded 아님).
    "envelope-legacy": {"steps": [{"sse_err": ["", OVERLOADED]}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 한도 소진: 429만 준다(legacy, transient는 무제한) → 단계 끝까지 재시도.
    "exhaust": {"steps": [{"err": [429, RATE_LIMIT]}] * 8, "config": SMALL_DELAY},
    # unknown 분류(알 수 없는 typed 오류)는 유한(maxRetries=3) → 1+3=4 요청 뒤 실패.
    "unknown-exhaust": {"steps": [{"sse_err": ["", '{"type":"error","error":{"type":"mystery_error","message":"weirdness"}}']}] * 8, "config": SMALL_DELAY},
    # 빈 응답(내용 없는 end_turn, 사용량 0) 뒤 성공.
    "empty": {"steps": [{"empty": 1}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 빈 응답만 옴: 유한 재시도 → 4 요청 뒤 실패.
    "empty-exhaust": {"steps": [{"empty": 1}] * 8, "config": SMALL_DELAY},
    # 내용이 일부 나간 뒤 스트림 오류: 재시도 금지.
    "partial-err": {"steps": [{"sse_err": ["partial answer", OVERLOADED]}, {"text": "recovered"}], "config": SMALL_DELAY},
    # retry.enabled: false → 즉시 표면.
    "disabled": {"steps": [{"err": [429, RATE_LIMIT]}, {"text": "recovered"}], "config": DISABLED},
    # legacy 설정 경로: maxRetries 1 → unknown 분류는 재시도 1회만(1+1=2 요청).
    "legacy-one": {"steps": [{"sse_err": ["", '{"type":"error","error":{"type":"mystery_error","message":"weirdness"}}']}] * 8, "config": LEGACY_ONE},
    # 첫 이벤트 타임아웃(openai-completions, 느린 응답): 유한 재시도 뒤 한도 문구.
    "first-event": {"api": "openai-completions", "steps": [{"hold": [2000, {"text": "late"}]}] * 6, "config": FIRST_EVENT},
    # 연결 끊김(소켓): 응답 전 연결을 닫는다. bare default에서 소켓 끊김 재시도 갈래.
    "cut": {"steps": [{"cut": 1}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # 401 인증 오류(legacy): 터미널 → 재시도하지 않는다.
    "auth": {"steps": [{"err": [401, '{"type":"error","error":{"type":"authentication_error","message":"no"}}']}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 스트림이 응답 없이 끝남(bare default): 종결 없는 본문 → 스트림 레벨 오류.
    "bare-empty": {"steps": [{"empty": 1}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # SIGINT: 대기 중 취소(긴 지연으로 재시도 대기를 만든다).
    "abort": {"steps": [{"err": [429, RATE_LIMIT, {"retry-after": "60"}]}, {"text": "recovered"}],
              "config": {"retry": {"enabled": True, "requestMaxRetries": 0, "streamMaxRetries": 0}}, "sigint": 0.5},
    # openai-completions API로 429(bare) → 상태 사실로 재시도 없음.
    "oac-429": {"api": "openai-completions", "steps": [{"err": [429, '{"error":{"message":"slow","type":"rate_limit_error","code":"rate_limit_exceeded"}}']}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # openai-completions API로 429(legacy) → 재시도.
    "oac-legacy": {"api": "openai-completions", "steps": [{"err": [429, '{"error":{"message":"slow","type":"rate_limit_error","code":"rate_limit_exceeded"}}']}, {"text": "recovered"}], "config": SMALL_DELAY},
    # 내용 뒤 오류, bare default: 내용이 있어 재시도 금지.
    "bare-partial": {"steps": [{"sse_err": ["partial", OVERLOADED]}, {"text": "recovered"}], "config": BARE_NO_SDK},
    # ── 관리형 폴백 사슬(modelRoles 다항 체인, --model 없음) ──
    # 같은 모델 재시도 한 번 뒤 성공.
    "fb-retry-ok": {"no_model": True, "models": ["m", "m2"],
                    "steps": {"m": [{"err": [429, RATE_LIMIT]}, {"text": "recovered"}]},
                    "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                               "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 첫 실패가 바로 다음 셀렉터로 진행(fallback.maxAttempts=1): switched → m2 성공.
    "fb-advance": {"no_model": True, "models": ["m", "m2"],
                   "steps": {"m": [{"err": [429, RATE_LIMIT]}], "m2": [{"text": "recovered"}]},
                   "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                              "fallback": {"maxAttempts": 1},
                              "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 사슬 소진: 두 모델 모두 한 번씩 실패 → 알림·소진 메시지·auto_retry_end.
    "fb-exhaust": {"no_model": True, "models": ["m", "m2"],
                   "steps": {"m": [{"err": [429, RATE_LIMIT]}], "m2": [{"err": [429, RATE_LIMIT]}]},
                   "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                              "fallback": {"maxAttempts": 1},
                              "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 레지스트리에 없는 중간 셀렉터는 해석 단계에서 건너뛴다(unknown_model skip).
    "fb-skip-unknown": {"no_model": True, "models": ["m", "m2"],
                        "steps": {"m": [{"err": [429, RATE_LIMIT]}], "m2": [{"text": "recovered"}]},
                        "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                                   "fallback": {"maxAttempts": 1},
                                   "modelRoles": {"default": "mock/m,mock/missing,mock/m2"}}},
    # 서킷 재방문: 사슬이 머리로 돌아올 때 마지막 항목이라 서킷이 열려 있어도 조사한다.
    "fb-circuit": {"no_model": True, "models": ["m", "m2"],
                   "steps": {"m": [{"err": [429, RATE_LIMIT]}, {"text": "recovered"}], "m2": [{"err": [429, RATE_LIMIT]}]},
                   "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                              "fallback": {"maxAttempts": 1},
                              "modelRoles": {"default": "mock/m,mock/m2,mock/m"}}},
    # Retry-After를 단 rate_limit: 억제 + 지정 시각까지 서킷.
    "fb-rate-after": {"no_model": True, "models": ["m", "m2"],
                      "steps": {"m": [{"err": [429, RATE_LIMIT, {"retry-after": "1"}]}], "m2": [{"text": "recovered"}]},
                      "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                                 "fallback": {"maxAttempts": 1},
                                 "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 사실은 있지만 트리거가 other인 400: agent-loop가 시도를 커밋하고 세션 처리기가 사슬을 진행한다.
    "fb-400-advance": {"no_model": True, "models": ["m", "m2"],
                       "steps": {"m": [{"err": [400, BAD_REQUEST]}], "m2": [{"text": "recovered"}]},
                       "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                                  "fallback": {"maxAttempts": 1},
                                  "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 커밋 갈래의 소진: 끝 메시지는 원래 오류 그대로, 소진 문구는 알림으로만.
    "fb-400-exhaust": {"no_model": True, "models": ["m", "m2"],
                       "steps": {"m": [{"err": [400, BAD_REQUEST]}], "m2": [{"err": [400, BAD_REQUEST]}]},
                       "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                                  "fallback": {"maxAttempts": 1},
                                  "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 전송 사실 없는 SSE 오류(api_error): 커밋 갈래로 진행·소진.
    "fb-sse-exhaust": {"no_model": True, "models": ["m", "m2"],
                       "steps": {"m": [{"sse_err": ["", API_ERROR]}], "m2": [{"sse_err": ["", API_ERROR]}]},
                       "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                                  "fallback": {"maxAttempts": 1},
                                  "modelRoles": {"default": "mock/m,mock/m2"}}},
    # 종결 오류는 시도가 커밋된다(트랜잭션 밖).
    "fb-terminal": {"no_model": True, "models": ["m", "m2"],
                    "steps": {"m": [{"err": [401, '{"type":"error","error":{"type":"authentication_error","message":"no"}}']}]},
                    "config": {"retry": {"baseDelayMs": 30, "maxDelayMs": 120, "requestMaxRetries": 0, "streamMaxRetries": 0},
                               "fallback": {"maxAttempts": 1},
                               "modelRoles": {"default": "mock/m,mock/m2"}}},
}

state = {"n": 0, "requests": [], "steps": [], "n_by_model": {}, "lock": threading.Lock()}


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def anthropic_message(i, text, empty=False):
    in_toks = 0 if empty else 100
    ev = [{"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                "usage": {"input_tokens": in_toks, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0 if empty else 1}}}]
    if text:
        ev += [{"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
               {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
               {"type": "content_block_stop", "index": 0}]
    ev += [{"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": 0 if empty else 20}}, {"type": "message_stop"}]
    return sse(ev)


def anthropic_partial_err(i, text, err_body):
    ev = [{"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if text:
        ev += [{"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
               {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
               {"type": "content_block_stop", "index": 0}]
    ev.append({"type": "error", "error": json.loads(err_body).get("error", {"type": "overloaded_error", "message": "Overloaded"})})
    return sse(ev)


def oac_message(i, text, empty=False):
    # openai-completions: chat.completion 청크 스트림.
    usage = {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0} if empty else {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
    ev = [{"id": f"chatcmpl_{i}", "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": None}]},
          {"id": f"chatcmpl_{i}", "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": usage}]
    return "".join(f"data: {json.dumps(e, ensure_ascii=False)}\n\n" for e in ev) + "data: [DONE]\n\n"


def oac_partial_err(i, text, err_body):
    ev = [{"id": f"chatcmpl_{i}", "object": "chat.completion.chunk", "created": 1, "model": "m",
           "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": None}]}]
    return "".join(f"data: {json.dumps(e, ensure_ascii=False)}\n\n" for e in ev)


def api_of(scenario):
    return scenario.get("api", "anthropic-messages")


def step_response(i, step, api):
    """단계 → (HTTP 상태, content-type, 본문 bytes, 헤더) 또는 'cut'/'slow'."""
    if "cut" in step:
        return "cut"
    if "slow" in step:
        return "slow"
    if "hold" in step:
        return "hold"
    if "err" in step:
        status, body, *rest = step["err"]
        return (status, "application/json", body.encode(), rest[0] if rest else {})
    if "empty" in step:
        if api == "anthropic-messages":
            return (200, "text/event-stream", anthropic_message(i, "", empty=True).encode(), {})
        return (200, "text/event-stream", oac_message(i, "", empty=True).encode(), {})
    if "sse_err" in step:
        text, body = step["sse_err"]
        if api == "anthropic-messages":
            return (200, "text/event-stream", anthropic_partial_err(i, text, body).encode(), {})
        # openai-completions은 본문 델타 뒤 종결 없이 끊는다(부분 내용 + 전송 끊김).
        return (200, "text/event-stream", oac_partial_err(i, text, body).encode(), {})
    text = step.get("text", "")
    if api == "anthropic-messages":
        return (200, "text/event-stream", anthropic_message(i, text).encode(), {})
    return (200, "text/event-stream", oac_message(i, text).encode(), {})


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data, extra=None):
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply(404, "application/json", b'{"error":{"type":"not_found_error","message":"mock: no GET route"}}')

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("content-length") or 0))
        try:
            body = json.loads(raw)
        except ValueError:
            body = {"_raw": raw[:200].decode("utf-8", "replace")}
        with state["lock"]:
            state["requests"].append(body)
            steps = state["steps"]
            if isinstance(steps, dict):
                # 관리형 폴백 장면: 모델별 단계열. 본문의 model로 수를 따로 센다.
                mid = body.get("model", "*")
                i = state["n_by_model"].get(mid, 0)
                state["n_by_model"][mid] = i + 1
                seq = steps.get(mid, steps.get("*", []))
            else:
                i = state["n"]
                state["n"] += 1
                seq = steps
            step = seq[i] if i < len(seq) else {"text": "fell off"}
            api = state.get("api", "anthropic-messages")
        out = step_response(i, step, api)
        if out == "cut":
            try:
                self.connection.shutdown(2)
            except OSError:
                pass
            self.connection.close()
            return
        if out == "slow":
            time.sleep(step["slow"][0] / 1000.0)
            out = step_response(i, step["slow"][1], api)
        if out == "hold":
            # 스트림을 열고 이벤트 없이 멈춰 첫 이벤트 감시를 태운다.
            ms, inner = step["hold"]
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            self.wfile.flush()
            time.sleep(ms / 1000.0)
            code, ctype, data, extra = step_response(i, inner, api)
            chunk = data
            self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n0\r\n\r\n")
            self.wfile.flush()
            return
        code, ctype, data, extra = out
        self.reply(code, ctype, data, extra)


def write_config(agent, config):
    if not config:
        return
    lines = []
    for group, kv in config.items():
        lines.append(f"{group}:")
        for k, v in kv.items():
            lines.append(f"  {k}: {json.dumps(v)}")
    open(agent + "/config.yml", "w").write("\n".join(lines) + "\n")


def run(out, binary, scenario_name):
    scenario = SCENARIOS[scenario_name]
    os.makedirs(out, exist_ok=True)
    subprocess.run(["rm", "-rf", D])
    agent = D + "/agent"
    os.makedirs(agent)
    os.makedirs(WORK)
    api = api_of(scenario)
    models = scenario.get("models", ["m"])
    entries = "\n".join(
        f"    - id: {mid}\n      name: mock-{mid}\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
        for mid in models)
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: {api}\n    auth: apiKey\n    models:\n{entries}")
    write_config(agent, scenario.get("config"))
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    time.sleep(1.5)
    state["n"] = 0
    state["n_by_model"] = {}
    state["requests"] = []
    state["steps"] = scenario["steps"]
    state["api"] = api
    env = {"PATH": os.environ["PATH"], "HOME": D, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    argv = [binary, "-p", "--mode", "json"]
    if not scenario.get("no_model"):
        argv += ["--model", "mock/m"]
    argv.append(scenario.get("prompt", "hi"))
    sigint = scenario.get("sigint")
    if sigint:
        import pty
        # stdout를 pty로 열어 줄 단위로 나오게 한다(파이프에 물리면 Bun이 버퍼에 담아 신호로 끝날 때 잃는다).
        master, slave = pty.openpty()
        p = subprocess.Popen(argv, cwd=WORK, env=env, stdin=subprocess.DEVNULL, stdout=slave, stderr=subprocess.PIPE)
        os.close(slave)
        seen = {"buf": bytearray()}
        def watch():
            try:
                while True:
                    b = os.read(master, 1)
                    if not b:
                        return
                    seen["buf"] += b
                    if b"auto_retry_start" in seen["buf"]:
                        return
            except OSError:
                return
        wt = threading.Thread(target=watch, daemon=True)
        wt.start()
        wt.join(timeout=90)
        time.sleep(sigint)
        if p.poll() is None:
            p.send_signal(signal.SIGINT)
        try:
            se = p.communicate(timeout=120)[1]
        except subprocess.TimeoutExpired:
            p.kill()
            se = p.communicate()[1]
        wt.join(timeout=15)
        rest = b""
        try:
            while True:
                chunk = os.read(master, 65536)
                if not chunk:
                    break
                rest += chunk
        except OSError:
            pass
        os.close(master)
        so, rc = bytes(seen["buf"]) + rest, p.returncode
        # pty의 CRLF를 LF로 되돌린다.
        so = so.replace(b"\r\n", b"\n")
    else:
        p = subprocess.run(argv, cwd=WORK, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=240)
        so, se, rc = p.stdout, p.stderr, p.returncode
    files = sorted(glob.glob(agent + "/sessions/**/*.jsonl", recursive=True))
    rows = [json.loads(l) for f in files for l in open(f, encoding="utf-8") if l.strip()]
    json.dump(state["requests"], open(out + "/requests.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    json.dump(rows, open(out + "/session.json", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    open(out + "/stdout.txt", "wb").write(so)
    open(out + "/stderr.txt", "wb").write(se)
    open(out + "/exit.txt", "w").write(str(rc))
    types = []
    for l in so.decode("utf-8", "replace").splitlines():
        try:
            types.append(json.loads(l).get("type", "?"))
        except ValueError:
            types.append("<json 아님>")
    json.dump({"types": types}, open(out + "/types.json", "w"), ensure_ascii=False, indent=1)
    srv.shutdown()
    # 듣는 소켓을 닫아야 다음 시나리오가 같은 포트를 다시 연다(`shutdown`은 루프만 멈춘다).
    srv.server_close()
    print(binary, scenario_name, "exit", rc, "requests", len(state["requests"]), "events", len(types))


NORM_KEYS = {"attemptId", "eventId", "timestamp", "duration", "ttft", "hash", "id", "parentId", "totalLatencyMs", "createdAt", "updatedAt", "generation"}


def norm(v, key=None):
    # scope 사전은 세대·시도 지문이 다르므로 먼저 잡아 정규화한다(dict 재귀 전에 검사한다).
    if key == "scope" and isinstance(v, dict):
        return {"generation": "<gen>", "attemptId": "<attempt>", **{k: norm(x, k) for k, x in v.items() if k not in ("generation", "attemptId")}}
    if isinstance(v, dict):
        return {k: norm(x, k) for k, x in v.items()}
    if isinstance(v, list):
        return [norm(x, key) for x in v]
    if key in NORM_KEYS:
        return f"<{key}>"
    if key == "delayMs":
        return "<delayMs>"
    if isinstance(v, str):
        v = v.replace(D, "<D_RUN>")
        s = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", "<iso>", v)
        s = re.sub(r"(elapsed|waited|remaining|next in)[^\s,;]*(\s*ms|s\b)", r"\1<T>", s)
        s = re.sub(r"elapsed=\d+ms", "elapsed=<T>ms", s)
        s = re.sub(r"waited \d+ms", "waited <T>ms", s)
        s = re.sub(r"/tmp/gjc-parity-retry|<D_RUN>", "<D>", s)
        s = re.sub(r"raw-http-request=\S+", "raw-http-request=<path>", s)
        return s
    return v


def load(out):
    text = open(out + "/stdout.txt", encoding="utf-8").read()
    try:
        events = [json.loads(l) for l in text.splitlines() if l.strip()]
    except ValueError:
        events = [{"type": "text", "stdout": text}]
    reqs = json.load(open(out + "/requests.json", encoding="utf-8"))
    rows = json.load(open(out + "/session.json", encoding="utf-8"))
    return events, reqs, rows, open(out + "/exit.txt").read().strip(), open(out + "/stderr.txt", encoding="utf-8").read()


def brief_msg(m):
    if not isinstance(m, dict):
        return m
    keep = ["role", "stopReason", "errorMessage", "errorStatus", "errorCode", "errorKind", "api", "provider", "model", "transportFailure", "providerDiagnostic"]
    out = {k: norm(m[k]) for k in keep if k in m}
    if "content" in m:
        out["content"] = [
            {kk: (norm(vv) if kk in ("text", "thinking") else vv) for kk, vv in c.items() if kk in ("type", "text", "thinking", "name", "id")}
            for c in m["content"] if isinstance(c, dict)
        ]
    for k in ("usage",):
        if k in m:
            out[k] = m[k]
    return out


def norm_events(events, rows):
    out = []
    for e in events:
        # 스트리밍 도중의 이벤트는 대조하지 않는다. 원본의 assistant `message_start`는 같은 묶음으로 도착한
        # 뒤쪽 조각(글·끝 사유)까지 담고 나온다(bugs.md B-06, `compaction_probe.py`와 같은 정규화).
        if isinstance(e, dict) and e.get("type") in ("message_update", "tool_execution_update"):
            continue
        if isinstance(e, dict) and e.get("type") == "message_start" and isinstance(e.get("message"), dict) and e["message"].get("role") == "assistant":
            e = dict(e, message={"role": "assistant"})
        e = norm(e)
        if isinstance(e, dict) and "message" in e:
            e["message"] = brief_msg(e["message"])
        if isinstance(e, dict) and "messages" in e:
            e["messages"] = [brief_msg(m) for m in e["messages"]]
        out.append(e)
    return out


def norm_session(rows):
    out = []
    for r in rows:
        r = norm(r)
        if isinstance(r, dict) and "message" in r:
            r["message"] = brief_msg(r["message"])
        out.append(r)
    return out


def norm_requests(reqs):
    out = []
    for r in reqs:
        n = len(r.get("messages", [])) if isinstance(r, dict) else 0
        last = r.get("messages", [])[-1] if isinstance(r, dict) and n else {}
        role = last.get("role") if isinstance(last, dict) else None
        out.append({"n_messages": n, "last_role": role})
    return out


def first_diff(a, b, path=""):
    if type(a) is not type(b):
        return f"{path}: type {type(a).__name__} != {type(b).__name__}"
    if isinstance(a, dict):
        for k in list(a) + [k for k in b if k not in a]:
            if k not in a:
                return f"{path}/{k}: 원본에 없음"
            if k not in b:
                return f"{path}/{k}: gjcn에 없음"
            d = first_diff(a[k], b[k], f"{path}/{k}")
            if d:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}: 길이 {len(a)} != {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d:
                return d
        return None
    if a != b:
        sa, sb = json.dumps(a, ensure_ascii=False), json.dumps(b, ensure_ascii=False)
        return f"{path}: {sa[:160]} != {sb[:160]}"
    return None


def compare(orig, ours):
    eo, ro, so, xo, eo_err = load(orig)
    en, rn, sn, xn, en_err = load(ours)
    bad = 0
    for label, a, b in [
        ("exit", xo, xn),
        ("events", norm_events(eo, so), norm_events(en, sn)),
        ("requests-count", len(ro), len(rn)),
        ("requests-shape", norm_requests(ro), norm_requests(rn)),
        ("session", norm_session(so), norm_session(sn)),
        ("stderr", eo_err, en_err),
    ]:
        d = first_diff(a, b)
        if d:
            bad += 1
            print(f"[{label}] {d}")
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        sys.exit(1 if compare(sys.argv[2], sys.argv[3]) else 0)
    if sys.argv[1] == "run-all":
        prefix, binary = sys.argv[2], sys.argv[3]
        names = sys.argv[4:] or list(SCENARIOS)
        for name in names:
            run(f"{prefix}-{name}", binary, name)
        sys.exit(0)
    run(sys.argv[2], sys.argv[3], sys.argv[4])
