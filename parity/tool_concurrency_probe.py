#!/usr/bin/env python3
"""도구 동시성(shared/exclusive) 대조: 모의 Anthropic 모델이 한 답에 도구 호출 여럿을 내고, 원본과 gjcn의
`-p --mode json` 출력에서 `tool_execution_start`/`tool_execution_end`의 차례와, 세션에 남은 도구 결과의 차례를 견준다.

원본 `agent-loop.ts` 5845: shared는 앞 exclusive가 끝나면 바로 돌고, exclusive는 앞 exclusive와 그 뒤 shared가 모두 끝나야 돈다.
bash `sleep`으로 끝나는 시각을 벌려 차례가 갈리게 한다. read·find·search는 shared, bash·write·edit는 exclusive.

실행: python3 -B parity/tool_concurrency_probe.py [--only 이름,…]   (gjcn-work.slice 안에서)
"""
import json, os, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
PORT = 18793
B = lambda cmd: ("bash", {"command": cmd})
R = lambda p: ("read", {"path": p})
F = lambda pat: ("find", {"paths": [pat]})
W = lambda p, c: ("write", {"path": p, "content": c})

# 시나리오: 첫 답의 도구 호출 목록(둘째 답은 글로 끝낸다).
SCEN = {
    # 느린 bash(exclusive) 뒤의 shared 둘은 bash가 끝나야 시작한다.
    "excl-then-shared": [B("sleep 0.8; echo a"), R("a.txt"), F("*.txt")],
    # shared 셋이 먼저 돌고, exclusive는 앞 shared가 모두 끝난 뒤.
    "shared-then-excl": [R("a.txt"), F("*.txt"), R("b.txt"), B("echo done")],
    # exclusive 둘은 차례대로(앞이 느려도 뒤가 먼저 끝나지 않는다).
    "excl-excl": [B("sleep 0.8; echo first"), B("echo second")],
    # 느린 shared가 있어도 다른 shared는 기다리지 않는다: bash로 shared를 늦출 수 없으니 read 여럿과 쓰기 섞기.
    "mixed": [R("a.txt"), W("c.txt", "새 글\n"), R("c.txt"), B("sleep 0.5; cat c.txt"), F("*.txt")],
}

STATE = {"calls": [], "n": 0}


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(i):
    ev = [{"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if i == 0:
        for k, (name, args) in enumerate(STATE["calls"]):
            ev.append({"type": "content_block_start", "index": k, "content_block": {"type": "tool_use", "id": f"toolu_{k:03d}", "name": name, "input": {}}})
            ev.append({"type": "content_block_delta", "index": k, "delta": {"type": "input_json_delta", "partial_json": json.dumps(args, ensure_ascii=False)}})
            ev.append({"type": "content_block_stop", "index": k})
        stop = "tool_use"
    else:
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "끝"}})
        ev.append({"type": "content_block_stop", "index": 0})
        stop = "end_turn"
    ev += [{"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev).encode()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
        # 제목 생성 같은 곁가지 요청은 실패시켜 본 흐름의 차례를 흐리지 않는다.
        if any((t.get("name") == "set_title") for t in body.get("tools") or []):
            self.send_response(500); self.send_header("content-length", "0"); self.end_headers(); return
        i = STATE["n"]; STATE["n"] += 1
        data = answer(i)
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)


MODELS = f"""providers:
  mock:
    baseUrl: http://127.0.0.1:{PORT}
    apiKey: sk-mock
    api: anthropic-messages
    auth: apiKey
    models:
    - id: m
      name: mock
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
"""


def run(binary, label, name):
    base = f"/tmp/tcp-{label}"
    shutil.rmtree(base, ignore_errors=True)
    agent, work = f"{base}/home/agent", f"{base}/work"
    os.makedirs(agent); os.makedirs(work)
    open(f"{agent}/models.yml", "w").write(MODELS)
    open(f"{agent}/config.yml", "w").write("startup:\n  checkUpdate: false\nretry:\n  enabled: false\n")
    open(f"{work}/a.txt", "w").write("가\n")
    open(f"{work}/b.txt", "w").write("나\n")
    # find는 고친 시각 차례로 낸다: 같은 밀리초에 쓴 두 파일의 차례가 흔들리지 않게 시각을 벌린다.
    os.utime(f"{work}/a.txt", (1_700_000_000, 1_700_000_000))
    os.utime(f"{work}/b.txt", (1_700_000_100, 1_700_000_100))
    STATE.update(calls=SCEN[name], n=0)
    env = {"PATH": os.environ["PATH"], "HOME": f"{base}/home", "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", "mock/m", "시작"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    order, results = [], []
    for line in p.stdout.decode(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        t = ev.get("type")
        if t in ("tool_execution_start", "tool_execution_end"):
            order.append(f"{t[15:]}:{ev.get('toolCallId')}")
        if t == "message_end" and (ev.get("message") or {}).get("role") == "toolResult":
            m = ev["message"]
            text = "".join(c.get("text", "") for c in m.get("content") or [] if c.get("type") == "text")
            results.append(f"{m.get('toolCallId')}:{'E' if m.get('isError') else 'ok'}:{text.strip()[:40]}")
    # 함께 도는 shared 도구끼리 끝나는 차례는 경합이다: 같은 종류(시작·끝)가 잇달아 나온 묶음 안은 정렬해 견준다.
    groups, cur = [], []
    for e in order:
        if cur and cur[-1].split(":")[0] != e.split(":")[0]:
            groups.append(sorted(cur)); cur = []
        cur.append(e)
    if cur:
        groups.append(sorted(cur))
    return {"order": groups, "results": sorted(results), "exit": p.returncode}


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    only = set(sys.argv[sys.argv.index("--only") + 1].split(",")) if "--only" in sys.argv else None
    ok = total = 0
    report = {}
    for name in SCEN:
        if only and name not in only:
            continue
        a, b = run(ORIG, "orig", name), run(RUST, "rust", name)
        report[name] = {"orig": a, "rust": b}
        total += 1
        same = a == b
        ok += same
        print(f"{name}: {'같음' if same else '다름'}")
        for k in ("order", "results", "exit"):
            if a[k] != b[k]:
                print(f"   {k} orig {a[k]}")
                print(f"   {k} rust {b[k]}")
    json.dump(report, open("/tmp/tool-concurrency.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")
    srv.shutdown()


if __name__ == "__main__":
    main()
