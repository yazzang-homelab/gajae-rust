#!/usr/bin/env python3
"""print 모드 json(이벤트 스트림) 대조: 같은 모의 응답으로 원본과 재구현의 `-p --mode json` 출력을 만들어 견준다.

사용: print_json_probe.py run <out_dir> <binary> [시나리오,...]   시나리오별 raw/<이름>.jsonl 과 norm/<이름>.jsonl 을 쓴다
      print_json_probe.py cmp <orig_dir> <gjcn_dir> [--verbose]     줄 수·이벤트 종류 순서·키 구조·값을 견준다
      print_json_probe.py same <dir_a> <dir_b>                      같은 바이너리 두 번 실행의 흔들림 확인(= cmp)
정규화(값을 "<키>"로 바꾼다): attemptId·timestamp·duration·ttft·totalLatencyMs·hash·id(세션)·raw-http-request 경로·cwd·작업 폴더 경로·시각 문장·파일 시각(mtime)·
  toolCallId 는 모의가 정하므로 유지. 정규화한 키 목록은 <out>/normalized.txt 에 남는다.
"""
import json, os, re, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 18791
BASE = "/tmp/gjc-parity-print-json"
T = lambda s: ("text", s)
C = lambda name, args: ("tool", name, args)
# 시나리오: 응답 단계 목록. ("text",글) · ("tool",이름,인자) · ("err",상태,본문) · ("stop",stop_reason,글) · ("cut",) 연결 끊기
SCEN = {
    "plain": {"steps": [T("안녕하세요 hello")]},
    "read": {"steps": [C("read", {"path": "data.txt:1-3"}), T("done")]},
    "read-err": {"steps": [C("read", {"path": "nope.txt"}), T("done")]},
    "bash": {"steps": [C("bash", {"command": "echo hi; echo err >&2"}), T("done")]},
    "bash-fail": {"steps": [C("bash", {"command": "exit 3"}), T("done")]},
    "edit": {"steps": [C("write", {"path": "w.txt", "content": "a\nb\n"}), C("edit", {"input": "§w.txt\n≔1zz"}), T("done")]},
    "search": {"steps": [C("search", {"pattern": "line 2", "paths": ["data.txt"]}), C("find", {"paths": ["*.txt"]}), T("done")]},
    "find-twice": {"steps": [C("find", {"paths": ["*.txt"]}), C("find", {"paths": ["*.txt"]}), T("done")]},
    "unknown-tool": {"steps": [C("nope", {}), T("done")]},
    "multi-tool": {"steps": [C("read", {"path": "data.txt:1-2"}), C("bash", {"command": "true"}), C("search", {"pattern": "x", "paths": ["data.txt"]}), T("done")]},
    "http400": {"steps": [("err", 400, '{"type":"error","error":{"type":"invalid_request_error","message":"bad request"}}')]},
    "http401": {"steps": [("err", 401, '{"type":"error","error":{"type":"authentication_error","message":"nope"}}')]},
    "max-tokens": {"steps": [("stop", "max_tokens", "잘린 답")]},
    "refusal": {"steps": [("stop", "refusal", "")]},
    "empty": {"steps": [("stop", "end_turn", "")]},
}
only_env = [s for s in os.environ.get("PJ_ONLY", "").split(",") if s]


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


STATE = {"steps": [], "n": 0}


def answer(i):
    steps = STATE["steps"]
    step = steps[i] if i < len(steps) else T("(범위 밖)")
    ev = [{"type": "message_start", "message": {"id": f"msg_{i}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    stop = "end_turn"
    if step[0] == "tool":
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": f"toolu_{i:03d}", "name": step[1], "input": {}}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": json.dumps(step[2], ensure_ascii=False)}})
        stop = "tool_use"
    else:
        text = step[1] if step[0] == "text" else step[2]
        if step[0] == "stop":
            stop = step[1]
        if text:
            ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
            ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}})
    if len(ev) > 1:
        ev.append({"type": "content_block_stop", "index": 0})
    ev += [{"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}}, {"type": "message_stop"}]
    return sse(ev)


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, ctype, data):
        self.send_response(code); self.send_header("content-type", ctype); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length") or 0))
        i = STATE["n"]; STATE["n"] += 1
        step = STATE["steps"][i] if i < len(STATE["steps"]) else T("")
        if step[0] == "err":
            return self.reply(step[1], "application/json", step[2].encode())
        # 이벤트마다 끊어서 조금씩 보낸다. 한 덩어리로 보내면 원본은 아직 쓰이는 부분 메시지 객체를 나중에 직렬화해
        # message_start/update 가 최종 상태로 찍히는 타이밍 효과가 생긴다(실제 스트리밍과 다름).
        data = answer(i).encode()
        self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("transfer-encoding", "chunked"); self.end_headers()
        for block in data.decode().split("\n\n"):
            if not block:
                continue
            chunk = (block + "\n\n").encode()
            self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n"); self.wfile.flush(); time.sleep(0.04)
        self.wfile.write(b"0\r\n\r\n"); self.wfile.flush()


# 정규화: 키 이름으로 값을 가린다. 목록은 normalized.txt 에 남긴다.
NORM_KEYS = {"attemptId", "timestamp", "duration", "ttft", "hash", "cwd", "mtime", "mtimeMs", "startedAt", "endedAt", "createdAt", "updatedAt", "totalLatencyMs"}
SEEN = {}


def norm(v, key=None, work=""):
    if isinstance(v, dict):
        if v.get("type") == "session" and "id" in v:
            v = dict(v); v["id"] = "<session-id>"; SEEN["session.id"] = 1
        return {k: norm(x, k, work) for k, x in v.items()}
    if isinstance(v, list):
        return [norm(x, key, work) for x in v]
    if key in NORM_KEYS:
        SEEN[key] = 1
        return f"<{key}>"
    if isinstance(v, str):
        s = v.replace(work, "<work>") if work else v
        s = re.sub(r"the local time is [^,]*,", "the local time is <time>,", s)
        s = re.sub(r"\d+(\.\d+)?(ms|s)\b", lambda m: m.group(0) if False else "<dur>", s) if key == "text" and "Took" in s else s
        s = re.sub(r"raw-http-request=\S+", "raw-http-request=<path>", s)
        s = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", "<iso>", s)
        if s != v:
            SEEN["문자열(경로·시각)"] = 1
        return s
    return v


def run(out, binary, names):
    os.makedirs(out + "/raw", exist_ok=True); os.makedirs(out + "/norm", exist_ok=True)
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    for name in names:
        d = f"{BASE}/{name}"
        subprocess.run(["rm", "-rf", d]); os.makedirs(d + "/agent"); os.makedirs(d + "/work")
        w = d + "/work"
        open(w + "/data.txt", "w").write("".join(f"line {i}\n" for i in range(1, 11)))
        # 워크스페이스 트리의 나이 칸이 실행 지연에 따라 갈리지 않게 수정 시각을 한 시간 반 전으로 둔다(방금 고친 파일은 크기·나이 칸이 비는 경계가 있다).
        old = time.time() - 5400
        os.utime(w + "/data.txt", (old, old)); os.utime(w, (old, old))
        open(d + "/agent/models.yml", "w").write(
            f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
            "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
        env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": d + "/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
        STATE["steps"] = SCEN[name]["steps"]; STATE["n"] = 0
        p = subprocess.run([binary, "-p", "--mode", "json", "--no-session", "--model", "mock/m", "시나리오 " + name], cwd=w, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
        open(f"{out}/raw/{name}.jsonl", "wb").write(p.stdout)
        open(f"{out}/raw/{name}.stderr", "wb").write(p.stderr)
        lines = []
        for l in p.stdout.decode("utf-8", "replace").splitlines():
            try:
                lines.append(json.dumps(norm(json.loads(l), None, w), ensure_ascii=False))
            except ValueError:
                lines.append("<json 아님> " + l)
        lines.append(f"<exit {p.returncode}> <요청 {STATE['n']}회>")
        open(f"{out}/norm/{name}.jsonl", "w", encoding="utf-8").write("\n".join(lines) + "\n")
        print(name, "exit", p.returncode, "줄", len(lines) - 1)
    open(out + "/normalized.txt", "w").write("\n".join(sorted(SEEN)) + "\n")


def shape(v):
    if isinstance(v, dict):
        return {k: shape(x) for k, x in v.items()}
    if isinstance(v, list):
        return [shape(x) for x in v]
    return type(v).__name__


def walk(p, q, path, sink):
    if isinstance(p, dict) and isinstance(q, dict):
        for k in dict.fromkeys(list(p) + list(q)):
            if k not in p:
                sink.append((f"{path}/{k}", "(없음)", cut(q[k])))
            elif k not in q:
                sink.append((f"{path}/{k}", cut(p[k]), "(없음)"))
            else:
                walk(p[k], q[k], f"{path}/{k}", sink)
        if [k for k in p if k in q] != [k for k in q if k in p]:
            sink.append((path + " [키 순서]", list(p), list(q)))
    elif isinstance(p, list) and isinstance(q, list):
        if len(p) != len(q):
            sink.append((path + " [길이]", len(p), len(q)))
        for i, (a, b) in enumerate(zip(p, q)):
            walk(a, b, f"{path}[{i}]", sink)
    elif p != q or type(p) is not type(q):
        sink.append((path, cut(p), cut(q)))


def cut(v, n=300):
    s = json.dumps(v, ensure_ascii=False)
    return s if len(s) <= n else s[: n // 2] + f"…({len(s)}자)…" + s[-n // 2 :]


def load(path):
    out = []
    for l in open(path, encoding="utf-8").read().splitlines():
        try:
            out.append(json.loads(l))
        except ValueError:
            out.append(l)
    return out


def merge_updates(rows):
    # 델타 개수는 모의 쪼개기에 따라 달라지므로 message_update 는 종류별로 묶어 비교하지 않고 그대로 둔다.
    return rows


def cmp(a_dir, b_dir, verbose, ref_dir=None):
    # ref_dir: 원본 2차 실행. 원본 두 번이 서로 다른 칸(라이브 객체 경합·타이밍)은 gjcn 차이에서 뺀다.
    names = sorted(f[:-6] for f in os.listdir(a_dir + "/norm") if f.endswith(".jsonl") and os.path.exists(f"{b_dir}/norm/{f}"))
    total = 0
    for name in names:
        a = load(f"{a_dir}/norm/{name}.jsonl"); b = load(f"{b_dir}/norm/{name}.jsonl")
        ta = [r.get("type") if isinstance(r, dict) else r for r in a]; tb = [r.get("type") if isinstance(r, dict) else r for r in b]
        sink = []
        if ta != tb:
            sink.append(("이벤트 순서", " ".join(map(str, ta)), " ".join(map(str, tb))))
        for i, (x, y) in enumerate(zip(a, b)):
            if ta[i] == tb[i]:
                s2 = []
                walk(x, y, "", s2)
                sink += [(f"#{i} {ta[i]}{p}", u, w) for p, u, w in s2]
        if ref_dir and os.path.exists(f"{ref_dir}/norm/{name}.jsonl"):
            r = load(f"{ref_dir}/norm/{name}.jsonl")
            tr = [x.get("type") if isinstance(x, dict) else x for x in r]
            flaky = set()
            if tr != ta:
                flaky.add("이벤트 순서")
            for i, (x, y) in enumerate(zip(a, r)):
                if ta[i] == tr[i]:
                    s2 = []
                    walk(x, y, "", s2)
                    flaky |= {f"#{i} {ta[i]}{q}" for q, _, _ in s2}
            masked = sum(1 for d in sink if d[0] in flaky)
            sink = [d for d in sink if d[0] not in flaky]
            if masked:
                print(f"   (원본 2회 불일치로 제외 {masked})")
        total += len(sink)
        print(f"## {name}: 줄 {len(a)}/{len(b)} 차이 {len(sink)}")
        for p, u, w in sink[: (10**6 if verbose else 12)]:
            print(f"  {p}\n    원본   {u}\n    gjcn   {w}")
    print("총 차이:", total)


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "run":
        run(sys.argv[2], os.path.abspath(sys.argv[3]), (sys.argv[4].split(",") if len(sys.argv) > 4 else (only_env or list(SCEN))))
    else:
        cmp(sys.argv[2], sys.argv[3], "--verbose" in sys.argv, next((a[6:] for a in sys.argv if a.startswith("--ref=")), None))
