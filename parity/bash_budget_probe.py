#!/usr/bin/env python3
"""bash 출력 예산 대조: `tools.artifactTailBytes`·`tools.artifactHeadBytes` 명시가 원본과 gjcn의
bash 도구 결과(content 글·details·산출물 유무)를 같게 바꾸는지 print json 모드로 견준다.

원본 판정(`tools/output-meta.ts` `resolveBashOutputSink*Bytes`): 명시(`has`)했을 때만 KiB×1024,
꼬리 기본 1024바이트·머리 기본 0(꼬리만). 스키마 기본값(20 KiB)은 bash에 적용되지 않는다.

사용: bash_budget_probe.py          원본(두 번)·gjcn을 모두 돌려 /tmp/bb281 아래에 둔다
      bash_budget_probe.py --compare  o- vs n-, o- vs o2- 를 견준다

장면: (a) 설정 없음 seq 1 20000, (b) tail 2KiB, (c) tail 2KiB + head 1KiB,
      (d) head 1KiB만, (e) 예산보다 작은 출력.
"""
import glob, json, os, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 19131
BASE = "/tmp/bb281"
ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
GJCN = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"

# 장면별 명령과 전역 config.yml 내용(None이면 설정 파일을 두지 않는다).
SCEN = {
    "a": {"cmd": "seq 1 20000", "config": None},
    "b": {"cmd": "seq 1 20000", "config": "tools:\n  artifactTailBytes: 2\n"},
    "c": {"cmd": "seq 1 20000", "config": "tools:\n  artifactTailBytes: 2\n  artifactHeadBytes: 1\n"},
    "d": {"cmd": "seq 1 20000", "config": "tools:\n  artifactHeadBytes: 1\n"},
    "e": {"cmd": "seq 1 50", "config": "tools:\n  artifactTailBytes: 2\n  artifactHeadBytes: 1\n"},
}
STATE = {"steps": [], "n": 0}
T = lambda s: ("text", s)
C = lambda name, args: ("tool", name, args)


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(i):
    step = STATE["steps"][i] if i < len(STATE["steps"]) else T("")
    ev = [{"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    stop = "end_turn"
    if step[0] == "tool":
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{i:03d}", "name": step[1], "input": {}}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(step[2], ensure_ascii=False)}})
        stop = "tool_use"
    elif step[1]:
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": step[1]}})
    if len(ev) > 1:
        ev.append({"type": "content_block_stop", "index": 0})
    ev += [{"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length") or 0))
        if not self.path.split("?")[0].endswith("/messages"):
            data = b'{"error":{"type":"not_found_error","message":"mock: no such route"}}'
            self.send_response(404); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        data = answer(STATE["n"]).encode(); STATE["n"] += 1
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("transfer-encoding", "chunked"); self.end_headers()
        for block in data.decode().split("\n\n"):
            if not block:
                continue
            chunk = (block + "\n\n").encode()
            self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n"); self.wfile.flush(); time.sleep(0.01)
        self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()


def artifact_receipts(home):
    """산출물 파일(`*.bash.log`)의 수·크기·앞뒤 조각. 내용 전체는 크므로 접수표만 낸다."""
    out = []
    for f in sorted(glob.glob(home + "/**/*.bash.log", recursive=True)):
        size = os.path.getsize(f)
        with open(f, "rb") as fh:
            head = fh.read(80)
            fh.seek(max(0, size - 80))
            tail = fh.read()
        out.append({"file": os.path.basename(f), "size": size, "head": head.decode("utf-8", "replace"), "tail": tail.decode("utf-8", "replace")})
    return out


def run_one(tag, binary, scene):
    """한 장면을 돌리고 도구 결과 접수표를 /tmp/bb281/<tag>-<scene>에 쓴다."""
    home = f"{BASE}-h-{tag}-{scene}"
    work, agent = home + "/work", home + "/agent"
    subprocess.run(["rm", "-rf", home]); os.makedirs(work); os.makedirs(agent); os.makedirs(home + "/.gjc")
    os.symlink("/root/.gjc/natives", home + "/.gjc/natives")
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    if SCEN[scene]["config"]:
        open(agent + "/config.yml", "w").write(SCEN[scene]["config"])
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    STATE["steps"] = [C("bash", {"command": SCEN[scene]["cmd"]}), T("done")]; STATE["n"] = 0
    p = subprocess.run([binary, "-p", "--mode", "json", "--model", "mock/m", "장면 " + scene], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=300)
    open(f"{BASE}/raw-{tag}-{scene}.jsonl", "wb").write(p.stdout)
    tool_results = []
    for line in p.stdout.decode("utf-8", "replace").splitlines():
        try:
            d = json.loads(line)
        except ValueError:
            continue
        m = d.get("message")
        if isinstance(m, dict) and m.get("role") == "toolResult" and m.get("toolName") == "bash":
            tool_results.append(m)
    # 같은 결과가 message_start·message_end로 두 번 흐를 수 있으니 마지막(가장 완성된) 것을 쓴다.
    m = tool_results[-1] if tool_results else {}
    receipt = {
        "content": m.get("content"),
        "details": m.get("details"),
        "isError": m.get("isError"),
        "artifacts": artifact_receipts(home),
        "exit": p.returncode,
        "toolResultEvents": len(tool_results),
    }
    json.dump(receipt, open(f"{BASE}/{tag}-{scene}", "w", encoding="utf-8"), ensure_ascii=False, indent=1)
    print(tag, scene, "exit", p.returncode, "toolResult 이벤트", len(tool_results), "산출물", len(receipt["artifacts"]))


def cut(v, n=400):
    s = json.dumps(v, ensure_ascii=False)
    return s if len(s) <= n else s[: n // 2] + f"…({len(s)}자)…" + s[-n // 2 :]


def walk(p, q, path, sink):
    if isinstance(p, dict) and isinstance(q, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", cut(q[k])))
            elif k not in q:
                sink.append((f"{path}/{k}", cut(p[k]), "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
    elif isinstance(p, list) and isinstance(q, list) and len(p) == len(q):
        for i, (x, y) in enumerate(zip(p, q)):
            walk(x, y, f"{path}[{i}]", sink)
    elif p != q:
        sink.append((path, cut(p), cut(q)))


def compare():
    for scene in SCEN:
        for pair in (("o", "n"), ("o", "o2")):
            a = json.load(open(f"{BASE}/{pair[0]}-{scene}", encoding="utf-8"))
            b = json.load(open(f"{BASE}/{pair[1]}-{scene}", encoding="utf-8"))
            sink = []
            walk(a, b, "", sink)
            print(f"## 장면 {scene}: {pair[0]} vs {pair[1]} — 차이 {len(sink)}")
            for path, x, y in sink[:12]:
                print(f"  {path}\n    {pair[0]} {x}\n    {pair[1]} {y}")


if __name__ == "__main__":
    os.makedirs(BASE, exist_ok=True)
    if len(sys.argv) > 1 and sys.argv[1] == "--compare":
        compare()
        sys.exit(0)
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    for scene in SCEN:
        run_one("o", ORIG, scene)
    for scene in SCEN:
        run_one("o2", ORIG, scene)
    for scene in SCEN:
        run_one("n", GJCN, scene)
    compare()
