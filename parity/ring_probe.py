#!/usr/bin/env python3
"""세션 호스트가 `turn_stream` 능력 없이 붙은 클라이언트에게 무엇을 보내는지 본다.

사용법: ring_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, 능력 없는 구독자와 `turn_stream` 구독자를 하나씩 붙인 뒤
글 한 번, 도구 한 번, 질문 한 번을 돌려 두 구독자가 받은 프레임을 나란히 적는다.
"""
import json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/ring-probe", "/tmp/ring-probe-work", "ring-probe", 18795
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")

subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
models = f"{HOME}/agent/models.yml"
content = open(models).read()
open(models, "w").write(re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", content))
mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"])
time.sleep(0.5)
subprocess.run(["tmux", "new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", WORK,
                f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"], check=True)
followers = {}
sent = []
try:
    for label, caps in (("능력 없음", ""), ("tool_activity_v2,awaiting_input_v1", "tool_activity_v2,awaiting_input_v1"), ("turn_stream", "turn_stream")):
        followers[label] = subprocess.Popen([f"{EX}/follow", WORK, "70"], env=dict(ENV, FOLLOW_CAPS=caps, FOLLOW_DUMP="600"), stdout=subprocess.PIPE, text=True)
    time.sleep(8)

    def control(operation, payload):
        done = subprocess.run([f"{EX}/control", WORK, operation, json.dumps(payload, ensure_ascii=False)], env=ENV, capture_output=True, text=True)
        sent.append(f"{operation} {json.dumps(payload, ensure_ascii=False)} → {(done.stdout + done.stderr).strip()[:300]}")

    control("turn.prompt", {"text": "안녕", "clientRef": "probe-1"}); time.sleep(4)
    def shorten(value):
        """긴 글은 길이와 앞머리만 남긴다."""
        if isinstance(value, dict):
            return {k: shorten(v) for k, v in value.items()}
        if isinstance(value, list):
            return [shorten(v) for v in value]
        if isinstance(value, str) and len(value) > 120:
            return f"<{len(value)}자, {len(value.encode())}바이트> {value[:60]}…"
        return value

    def lookup(query, selector):
        got = subprocess.run([f"{ROOT}/gjcn/target/release/examples/probe", WORK, "lookup", query, json.dumps(selector)], env=dict(ENV, PROBE_CAP="400000"), capture_output=True, text=True)
        raw = (got.stdout + got.stderr).strip()
        head, _, body = raw.partition(" ok ")
        try:
            raw = f"{head} ok {json.dumps(shorten(json.loads(body)), ensure_ascii=False)}"
        except ValueError:
            pass
        sent.append(f"조회 {query} {json.dumps(selector)} → {raw}")

    lookup("turn.result", {"kind": "prompt", "clientRef": "probe-1"})
    control("turn.prompt", {"text": "실행: echo hi", "clientRef": "probe-2"}); time.sleep(6)
    lookup("turn.result", {"kind": "prompt", "clientRef": "probe-2"})
    control("turn.prompt", {"text": "질문 해 줘"}); time.sleep(6)
    query = subprocess.run([f"{ROOT}/gjcn/target/release/examples/probe", WORK, "query", "session.last_assistant"], env=dict(ENV, PROBE_CAP="600"), capture_output=True, text=True)
    sent.append(f"조회 session.last_assistant(목록) → {(query.stdout + query.stderr).strip()}")
    lookup("session.last_assistant", {})
    asks = subprocess.run([f"{ROOT}/gjcn/target/release/examples/probe", WORK, "query", "ask.requests.list"], env=ENV, capture_output=True, text=True).stdout
    found = re.search(r'"id":\s*"([^"]+)"', asks)
    if found:
        control("ask.answer", {"id": found.group(1), "answer": {"kind": "value", "value": "빠르게"}})
        time.sleep(3)
    control("turn.prompt", {"text": "아주긴글 줘", "clientRef": "probe-4"}); time.sleep(5)
    lookup("turn.result", {"kind": "prompt", "clientRef": "probe-4"})
    lookup("session.last_assistant", {})
    control("turn.prompt", {"text": "오류내기", "clientRef": "probe-5"}); time.sleep(8)
    lookup("turn.result", {"kind": "prompt", "clientRef": "probe-5"})
    lookup("session.last_assistant", {})
    lookup("turn.result", {"kind": "skill", "clientRef": "probe-1"})
    with open(OUT, "w") as out:
        out.write("== 보낸 제어\n" + "\n".join(sent) + "\n\n")
        for label, proc in followers.items():
            lines = proc.communicate()[0].splitlines()
            kinds = {}
            for line in lines:
                key = " ".join(line.split(" ")[:1] + [w for w in line.split(" ")[1:4] if not w.startswith(("gen=", "seq="))][:1])
                kinds[key] = kinds.get(key, 0) + 1
            out.write(f"== {label}: {len(lines)}줄, 종류별 {json.dumps(kinds, ensure_ascii=False)}\n")
            out.write("\n".join(lines) + "\n\n")
finally:
    for proc in followers.values():
        if proc.poll() is None:
            proc.kill()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
