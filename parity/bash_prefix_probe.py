#!/usr/bin/env python3
"""역할 에이전트 bash 허용 접두(bashAllowedPrefixes·bashRestrictionProfile) 대조: 모의 모델로 부모가 task로
planner 자식을 띄우고, 자식이 허용·불허·셸 결합·PTY 요청을 bash로 부르게 해서 자식 세션 파일의 도구 결과
(content·details·isError)와 파일 부작용을 원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 견준다.

사용: bash_prefix_probe.py <out_dir> <binary> <시나리오>     시나리오를 돌려 <out_dir>에 결과를 쓴다
      bash_prefix_probe.py --compare <dir_a> <dir_b>        두 결과를 견준다
시나리오:
  child   부모가 `하위작업: planner|Probe|자식도구: […]`로 자식을 띄운다. 자식은 목록의 bash 호출을 차례로 부르고 끝에 yield한다.
  free    제한 없는 일반 세션에서 `실행: git status; touch y`가 그대로 도는지 확인한다(대조 기준선).
격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래이고 운영 `/root/.gjc`는 건드리지 않는다. 포트는 SUBAGENT_PROBE_PORT.
"""
import asyncio, glob, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("SUBAGENT_PROBE_PORT", "19146"))
# 자식이 부를 bash 호출 목록(원본 planner 접두: git status|log|show|diff|blame|rev-parse|ls-files, gjc state, gjc ralplan --write).
CHILD_STEPS = [
    {"command": "git status"},
    {"command": "rm -rf x"},
    {"command": "git status; touch y"},
    {"command": "git log && echo hi"},
    {"command": "git log --format=%s -1"},
    {"command": "git status", "pty": True},
]
PROMPTS = {
    "child": "하위작업: planner|Probe|자식도구: " + json.dumps(CHILD_STEPS, ensure_ascii=False) + "|await",
    "free": "실행: git status; touch y",
}


def chunk(delta, finish=None):
    return "data: " + json.dumps({"id": "c1", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}, ensure_ascii=False) + "\n\n"


def text_of(m):
    c = m.get("content")
    return c if isinstance(c, str) else " ".join(p["text"] for p in (c or []) if isinstance(p, dict) and p.get("text"))


async def serve(port, dump_path):
    async def handle(r, w):
        try:
            while True:
                head = await r.readuntil(b"\r\n\r\n")
                lines = head.decode().split("\r\n")
                hdr = {l.split(":", 1)[0].lower(): l.split(":", 1)[1].strip() for l in lines[1:] if ":" in l}
                body = await r.readexactly(int(hdr.get("content-length", "0")))
                if not body:
                    w.write(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"); await w.drain()
                    continue
                req = json.loads(body)
                msgs = req.get("messages", [])
                last = msgs[-1] if msgs else {}
                with open(dump_path, "a") as f:
                    f.write(json.dumps(req, ensure_ascii=False) + "\n")
                asked = max((i for i, m in enumerate(msgs) if m.get("role") == "user" and not text_of(m).startswith(("<untrusted-content>", "Attached image(s)"))), default=-1)
                said = text_of(msgs[asked]) if asked >= 0 else ""
                names = [t.get("function", {}).get("name") for t in req.get("tools", [])]
                n_tool = sum(1 for m in msgs[asked + 1:] if m.get("role") == "assistant" for c in (m.get("tool_calls") or []))
                out = []
                if "yield" in names and "자식도구:" in said:
                    # 자식: `자식도구: […]`의 bash 호출을 차례로 부르고 끝에 yield한다.
                    steps = json.loads(said.split("자식도구:", 1)[1].splitlines()[0])
                    done = sum(1 for m in msgs[asked + 1:] for c in (m.get("tool_calls") or []) if (c.get("function") or {}).get("name") == "bash")
                    if done < len(steps):
                        call = {"name": "bash", "arguments": json.dumps(steps[done], ensure_ascii=False)}
                    else:
                        call = {"name": "yield", "arguments": json.dumps({"result": {"data": {"echo": "done"}}}, ensure_ascii=False)}
                    out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_c{done}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
                elif "하위작업:" in said:
                    spec = said.split("하위작업:", 1)[1].strip().splitlines()[0].split("|")
                    agent, tid, work = spec[0].strip(), spec[1].strip(), spec[2].strip()
                    if "task" not in names:
                        call = {"name": "search_tool_bm25", "arguments": json.dumps({"query": "task subagent spawn parallel", "limit": 3})}
                        out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_p{n_tool}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
                    elif not any((c.get("function") or {}).get("name") == "task" for m in msgs[asked + 1:] for c in (m.get("tool_calls") or [])):
                        call = {"name": "task", "arguments": json.dumps({"agent": agent, "context": "공통 배경", "tasks": [{"id": tid, "description": "자식 시험", "assignment": work}]}, ensure_ascii=False)}
                        out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_p{n_tool}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
                    elif not any((c.get("function") or {}).get("name") == "subagent" for m in msgs[asked + 1:] for c in (m.get("tool_calls") or [])):
                        call = {"name": "subagent", "arguments": json.dumps({"action": "await", "ids": ["0-" + tid], "timeout_ms": 30000})}
                        out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": f"call_p{n_tool}", "type": "function", "function": call}]}), chunk({}, "tool_calls")]
                    else:
                        out = [chunk({"role": "assistant", "content": "자식 결과를 받았습니다: " + text_of(last)[:200]}), chunk({}, "stop")]
                elif "실행:" in said and n_tool == 0:
                    args = {"command": said.split("실행:", 1)[1].strip(), "timeout": 300}
                    out = [chunk({"role": "assistant", "tool_calls": [{"index": 0, "id": "call_b1", "type": "function", "function": {"name": "bash", "arguments": json.dumps(args, ensure_ascii=False)}}]}), chunk({}, "tool_calls")]
                elif last.get("role") == "tool":
                    out = [chunk({"role": "assistant", "content": "도구 결과를 받았습니다: " + text_of(last)[:200]}), chunk({}, "stop")]
                else:
                    out = [chunk({"role": "assistant", "content": "받은 글: " + said[-100:]}), chunk({}, "stop")]
                w.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                for o in out + ["data: [DONE]\n\n"]:
                    b = o.encode(); w.write(f"{len(b):x}\r\n".encode() + b + b"\r\n")
                w.write(b"0\r\n\r\n"); await w.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            w.close()

    server = await asyncio.start_server(handle, "127.0.0.1", port)
    async with server:
        await server.serve_forever()


def setup_work(work):
    """`git status`·`git log` 출력이 안정되게 저장소를 하나 만든다."""
    os.makedirs(work)
    env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_SYSTEM="/dev/null")
    subprocess.run(["git", "init", "-q"], cwd=work, env=env, check=True)
    open(f"{work}/.gitignore", "w").write(".gjc/\n")
    open(f"{work}/f", "w").write("f\n")
    subprocess.run(["git", "add", ".gitignore", "f"], cwd=work, env=env, check=True)
    subprocess.run(["git", "-c", "user.email=p@p", "-c", "user.name=p", "-c", "commit.gpgsign=false", "commit", "-qm", "init"], cwd=work, env=env, check=True)


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent")
    setup_work(work)
    # 원본 바이너리는 격리 홈의 natives 링크가 필요하다.
    os.makedirs(f"{home}/.gjc", exist_ok=True)
    natives = "/root/.gjc/natives"
    if os.path.isdir(natives):
        os.symlink(natives, f"{home}/.gjc/natives")
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, os.path.abspath(__file__), "--serve", str(PORT), dump])
    time.sleep(0.4)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", PROMPTS[scenario]], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)

    # 자식 세션 파일은 부모 세션 파일과 같은 이름의 폴더 아래 `<id>.jsonl`로 생긴다(부모보다 한 층 깊다).
    files = sorted(f for f in glob.glob(f"{home}/agent/sessions/**/*.jsonl", recursive=True))
    sroot = os.path.realpath(f"{home}/agent/sessions")
    child_files = [f for f in files if os.path.relpath(os.path.realpath(f), sroot).count(os.sep) >= 2]
    calls, results = {}, []
    target = child_files[0] if child_files else (files[0] if files else None)
    if target:
        for line in open(target):
            rec = json.loads(line)
            msg = rec.get("message") or {}
            # assistant의 도구 호출은 content의 {"type":"toolCall", id, name, arguments}다.
            for c in msg.get("content") or []:
                if isinstance(c, dict) and c.get("type") == "toolCall":
                    calls[c.get("id")] = {"toolName": c.get("name"), "arguments": c.get("arguments")}
            if msg.get("role") == "toolResult":
                call = calls.get(msg.get("toolCallId"), {})
                results.append({
                    "toolName": msg.get("toolName"),
                    "arguments": call.get("arguments"),
                    "content": [b.get("text") for b in msg.get("content", []) if isinstance(b, dict)],
                    "details": msg.get("details"),
                    "isError": msg.get("isError"),
                })
    open(f"{out}/child-toolcalls.json", "w").write(json.dumps(results, ensure_ascii=False, indent=1))
    side = sorted(os.path.relpath(f, work) for f in glob.glob(f"{work}/**/*", recursive=True) if os.path.isfile(f) and ".git/" not in f)
    print(f"자식 파일: {[os.path.basename(f) for f in child_files]}")
    open(f"{out}/work-files.txt", "w").write("\n".join(side) + "\n")
    open(f"{out}/files.txt", "w").write("\n".join(sorted(os.path.relpath(f, f"{home}/agent") for f in files)) + "\n")
    print(f"{binary} {scenario}: exit {p.returncode}, 세션 파일 {len(files)}개(자식 {len(child_files)}개), bash 결과 {sum(1 for r in results if r['toolName'] == 'bash')}건, 작업 파일 {side}")


def norm(text):
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)
    return text


def compare(a, b):
    bad = 0
    for name in ("child-toolcalls.json", "work-files.txt"):
        pa, pb = f"{a}/{name}", f"{b}/{name}"
        if not (os.path.exists(pa) and os.path.exists(pb)):
            print(f"{name}: 한쪽에 없음"); bad += 1; continue
        xa, xb = norm(open(pa).read()), norm(open(pb).read())
        if xa != xb:
            bad += 1
            at = next((k for k, (p, q) in enumerate(zip(xa, xb)) if p != q), min(len(xa), len(xb)))
            print(f"{name} 다름 (길이 {len(xa)}/{len(xb)}, 첫 차이 {at})\n  A: {xa[max(0, at - 120):at + 240]}\n  B: {xb[max(0, at - 120):at + 240]}")
    print("전부 같음" if not bad else f"다른 곳 {bad}개")


if __name__ == "__main__":
    if sys.argv[1] == "--serve":
        asyncio.run(serve(int(sys.argv[2]), sys.argv[3]))
    elif sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else "child")
