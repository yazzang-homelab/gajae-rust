#!/usr/bin/env python3
"""런타임 사이드카(`.gjc/_session-<id>/{runtime,token-logs,locks}`) 동등성 대조.

    sidecar_probe.py run <결과 JSON> <실행 파일> <시나리오> <모드> [환경 NAME=값…]
    sidecar_probe.py compare <원본 JSON> <재구현 JSON>
    sidecar_probe.py all <원본 실행 파일> <재구현 실행 파일>     # 모든 시나리오×모드를 돌려 견준다

시나리오: text(글 한 줄) tools(bash 성공·bash 실패·read 성공 뒤 글) parallel(한 턴에 도구 둘) badtool(없는 도구) err(HTTP 400)
모드: print(`-p`) nosession(`-p --no-session`) host(`--mode host`, 표준 입출력으로 프롬프트 한 번)
모의 Anthropic 서버가 요청이 올 때마다 작업 폴더의 runtime-state.json을 찍어 두어 도중 상태의 순서를 견준다.
"""
import glob, json, os, re, select, shutil, subprocess, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 18791
COST = os.environ.get("SIDECAR_PROBE_COST", "{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}")
T0 = time.time()
TIMES = []
SCENARIOS = {
    "text": [("text", "안녕 반가워")],
    "tools": [("bash", {"command": "echo hi"}), ("bash", {"command": "exit 3"}), ("read", {"path": "data.txt"}), ("text", "다 했다")],
    "parallel": [("multi", [("read", {"path": "data.txt"}), ("bash", {"command": "echo p"})]), ("text", "둘 다 했다")],
    "badtool": [("nope", {}), ("text", "없는 도구 뒤")],
    "badargs": [("read", {}), ("bash", {"command": "sleep 3", "timeout": 1}), ("text", "인자 오류 뒤")],
    "err": [("http400", None)],
}


def sse(events):
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events)


def answer(step, n):
    kind, arg = step
    ev = [{"type": "message_start", "message": {"id": f"msg_{n}", "type": "message", "role": "assistant", "model": "m", "content": [], "stop_reason": None, "stop_sequence": None,
                                                 "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 1}}}]
    if kind == "text":
        ev.append({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
        ev.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": arg}})
        ev.append({"type": "content_block_stop", "index": 0})
        stop = "end_turn"
    else:
        calls = arg if kind == "multi" else [(kind, arg)]
        for i, (name, inp) in enumerate(calls):
            ev.append({"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": f"toolu_{n:02d}_{i}", "name": name, "input": {}}})
            ev.append({"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(inp)}})
            ev.append({"type": "content_block_stop", "index": i})
        stop = "tool_use"
    ev.append({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 20}})
    ev.append({"type": "message_stop"})
    return sse(ev)


def state_files(work):
    return sorted(glob.glob(work + "/.gjc/_session-*/runtime/runtime-state.json"))


def read_state(work):
    for f in state_files(work):
        try:
            return json.load(open(f))
        except (OSError, ValueError):
            return {"_unreadable": True}
    return None


def watch(work, timeline, stop):
    """20ms마다 runtime-state.json을 읽어 (state,event,활동 seq,도구,단계,결과,개수) 변화를 차례로 적는다."""
    last = None
    while not stop.is_set():
        st = read_state(work)
        if st and not st.get("_unreadable"):
            a = st.get("activity") or {}
            key = (st.get("state"), st.get("event"), a.get("seq"), a.get("tool"), a.get("phase"), a.get("outcome"), a.get("active_tool_count"),
                   (st.get("worker_integration") or {}).get("status"), (st.get("terminal_persistence") or {}).get("status"))
            if key != last:
                timeline.append(list(key)); TIMES.append(round(time.time() - T0, 3)); last = key
        time.sleep(float(os.environ.get("SIDECAR_WATCH", "0.0005")))


def make_handler(steps, work, snaps):
    state = {"n": 0}

    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers.get("content-length") or 0))
            time.sleep(float(os.environ.get("SIDECAR_PROBE_DELAY", "0.4")))  # 비동기 사이드카 쓰기가 가라앉도록
            snaps.append(read_state(work))
            n = state["n"]; state["n"] += 1
            step = steps[min(n, len(steps) - 1)]
            if step[0] == "http400":
                data = b'{"type":"error","error":{"type":"invalid_request_error","message":"mock bad"}}'
                self.send_response(400); self.send_header("content-type", "application/json"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
                return
            data = answer(step, n).encode()
            self.send_response(200); self.send_header("content-type", "text/event-stream"); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)

    return H


ISO = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
SHA = re.compile(r"\b[0-9a-f]{64}\b")


def norm(v, work):
    """시각·id·경과·해시를 자리표시로 바꾼다."""
    if isinstance(v, dict):
        return {k: ("<ms>" if k == "elapsed_ms" and isinstance(x, int) else norm(x, work)) for k, x in v.items()}
    if isinstance(v, list):
        return [norm(x, work) for x in v]
    if isinstance(v, str):
        s = v.replace(work, "<work>")
        s = re.sub(r"/tmp/gjc-sidecar-probe-[^/]+/agent/sessions/v2-[a-z0-9]+/\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z_", "<agent>/sessions/<scope>/<ts>_", s)
        return SHA.sub("<sha>", UUID.sub("<uuid>", ISO.sub("<ts>", s)))
    return v


def collect(work):
    root = work + "/.gjc"
    files, modes = {}, {}
    for dirpath, dirs, fs in os.walk(root):
        for name in dirs + fs:
            p = os.path.join(dirpath, name)
            rel = UUID.sub("<uuid>", os.path.relpath(p, root))
            modes[rel] = oct(os.stat(p).st_mode & 0o777)
            if name in fs:
                files[rel] = open(p, "rb").read().decode("utf-8", "replace")
    out = {"modes": modes, "files": {}}
    for rel, text in sorted(files.items()):
        if rel.endswith(".jsonl"):
            out["files"][rel] = [norm(json.loads(l), work) for l in text.splitlines() if l.strip()]
        elif rel.endswith((".json", ".lock", ".owner")):
            try:
                out["files"][rel] = norm(json.loads(text), work)
            except ValueError:
                out["files"][rel] = {"_raw": text[:80]}
        else:
            out["files"][rel] = {"_size": len(text)}
    return out


RAW = os.path.dirname(os.path.dirname(os.path.abspath(__file__))) + "/gjcn/target/release/examples/raw"


def run_host(binary, work, env, d):
    """호스트(원본은 tmux 안의 대화형 세션, 재구현은 `--mode host`)를 띄워 SDK 연결로 프롬프트 하나를 보낸다.
    프롬프트가 끝난 뒤의 트리를 `live`, tmux 세션을 죽인 뒤의 트리를 `after_kill`로 돌려 준다(종료 때 쓰는 상태 확인)."""
    tmux = "sidecar-probe-" + os.path.basename(d)[-12:].replace(".", "_")
    subprocess.run(["tmux", "kill-session", "-t", "=" + tmux], stderr=subprocess.DEVNULL)
    envs = " ".join(f"{k}={v}" for k, v in env.items() if k in ("HOME", "GJC_CODING_AGENT_DIR", "GJC_NOTIFY") or k.startswith("GJC_COORDINATOR"))
    argv = [binary] + (["--mode", "host"] if "gjcn" in os.path.basename(binary) else []) + ["--model", "mock/m"]
    subprocess.run(["tmux", "new-session", "-d", "-s", tmux, "-x", "160", "-y", "50", "-c", work, f"env {envs} {' '.join(argv)} 2>{d}/host.stderr"], check=True)
    sdk = work + "/.gjc/state/sdk"
    deadline = time.time() + 40
    while time.time() < deadline and not (os.path.isdir(sdk) and any(n.endswith(".json") and not n.startswith(".") for n in os.listdir(sdk))):
        time.sleep(0.2)
    time.sleep(1.5)
    script = '{"type":"control_request","id":"c1","operation":"turn.prompt","input":{"text":"go","clientRef":"p1"}}\nwait 9000\n'
    done = subprocess.run([RAW, work, ""], input=script, env=dict(os.environ, **env), capture_output=True, text=True, timeout=120)
    time.sleep(0.5)
    live = collect(work) if os.path.isdir(work + "/.gjc") else None
    subprocess.run(["tmux", "kill-session", "-t", "=" + tmux], stderr=subprocess.DEVNULL)
    time.sleep(2.5)
    after = collect(work)
    return 0, done.stdout[-300:], {"live": live, "after_kill": after}


def run(result, binary, scenario, mode, extra_env):
    global T0
    T0 = time.time(); TIMES.clear()
    d = f"/tmp/gjc-sidecar-probe-{os.path.basename(result)}"
    shutil.rmtree(d, ignore_errors=True)
    agent, work = d + "/agent", d + "/work"
    os.makedirs(agent); os.makedirs(work)
    open(work + "/data.txt", "w").write("line 1\nline 2\n")
    snaps, timeline, stop = [], [], threading.Event()
    threading.Thread(target=watch, args=(work, timeline, stop), daemon=True).start()
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), make_handler(SCENARIOS[scenario], work, snaps))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    open(agent + "/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}\n    apiKey: sk-mock\n    api: anthropic-messages\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        f"      reasoning: false\n      input: [text]\n      cost: {COST}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    for kv in extra_env:
        k, _, v = kv.partition("=")
        env[k] = v
    extra_trees = None
    if mode == "host":
        code, out, extra_trees = run_host(binary, work, env, d)
    else:
        args = [binary, "-p", "--model", "mock/m"] + (["--no-session"] if mode == "nosession" else []) + ["go"]
        p = subprocess.run(args, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
        code, out = p.returncode, p.stdout.decode("utf-8", "replace")
    time.sleep(0.5)
    stop.set(); srv.shutdown(); srv.server_close()
    res = {"exit": code, "stdout": out.strip()[:200], "snapshots": [norm(s, work) for s in snaps], "timeline": timeline, "timeline_s": [t for t in TIMES], "tree": collect(work) if os.path.isdir(work + "/.gjc") else None}
    if extra_trees:
        res["host_trees"] = extra_trees
    json.dump(res, open(result, "w"), ensure_ascii=False, indent=1, sort_keys=True)
    print(result, "exit", code, "snaps", len(snaps), "files", len((res["tree"] or {}).get("files", {})))


def diff(a, b, path=""):
    out = []
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a:
                out.append(f"{path}/{k}: 원본에 없음")
            elif k not in b:
                out.append(f"{path}/{k}: 재구현에 없음")
            else:
                out += diff(a[k], b[k], f"{path}/{k}")
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            out.append(f"{path}: 길이 {len(a)} != {len(b)}")
        for i, (x, y) in enumerate(zip(a, b)):
            out += diff(x, y, f"{path}[{i}]")
    elif a != b:
        out.append(f"{path}: {json.dumps(a, ensure_ascii=False)[:100]} != {json.dumps(b, ensure_ascii=False)[:100]}")
    return out


def compare(fa, fb):
    a, b = json.load(open(fa)), json.load(open(fb))
    a.pop("timeline_s", None); b.pop("timeline_s", None)
    d = diff(a, b)
    print("일치" if not d else f"차이 {len(d)}건")
    for line in d[:40]:
        print("  ", line)
    return len(d)


def main():
    cmd = sys.argv[1]
    if cmd == "run":
        run(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6:])
    elif cmd == "compare":
        sys.exit(1 if compare(sys.argv[2], sys.argv[3]) else 0)
    elif cmd == "all":
        orig, new = sys.argv[2], sys.argv[3]
        os.makedirs("/tmp/gjc-sidecar-out", exist_ok=True)
        total = 0
        for sc in SCENARIOS:
            for mode in ("print", "nosession", "host"):
                ro, rn = f"/tmp/gjc-sidecar-out/{sc}-{mode}-orig.json", f"/tmp/gjc-sidecar-out/{sc}-{mode}-new.json"
                run(ro, orig, sc, mode, []); run(rn, new, sc, mode, [])
                print(f"== {sc} {mode}")
                total += compare(ro, rn)
        print("총 차이", total)
        sys.exit(1 if total else 0)


main()
