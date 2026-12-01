#!/usr/bin/env python3
"""헤드리스(print) 경로 실측. 사용: headless_bench.py <label> <out.json> -- <binary> [고정 인자...]
시나리오마다 N회 실행해 벽시계, 시작→첫 요청, 도구 왕복(응답 끝→다음 요청), CPU, 최대 RSS를 잰다."""
import json, os, shutil, statistics, subprocess, sys, tempfile, time
label, out = sys.argv[1], sys.argv[2]; cmd = sys.argv[sys.argv.index("--") + 1:]
HERE = os.path.dirname(os.path.abspath(__file__)); PORT = 18765; N = int(os.environ.get("BENCH_N", "7"))
def med(x): return round(statistics.median(x), 1) if x else None
def scenario(name, turns, target_lines):
    rows = []
    for i in range(N):
        d = tempfile.mkdtemp(prefix="gjcbench-"); agent = os.path.join(d, "agent"); work = os.path.join(d, "work"); os.makedirs(agent); os.makedirs(work)
        target = os.path.join(work, "data.txt")
        open(target, "w").write("".join(f"line {j} lorem ipsum dolor sit amet\n" for j in range(target_lines)))
        open(os.path.join(agent, "models.yml"), "w").write(f"""providers:
  mock:
    baseUrl: http://127.0.0.1:{PORT}/v1
    apiKey: sk-mock
    api: openai-completions
    auth: apiKey
    models:
    - id: m
      name: mock
      reasoning: false
      input: [text]
      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}
      contextWindow: 200000
      maxTokens: 8000
""")
        log = os.path.join(d, "mock.jsonl")
        srv = subprocess.Popen([sys.executable, os.path.join(HERE, "mock_provider.py"), str(PORT), str(turns), log, target]); time.sleep(0.4)
        env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
        t0 = time.time()
        p = subprocess.Popen(cmd + ["-p", "--no-session", "--model", "mock/m", "read the file"], cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        so, se = p.communicate(); _, st, ru = os.wait4(p.pid, os.WNOHANG) if False else (0, 0, None)
        t1 = time.time(); srv.terminate(); srv.wait()
        ev = [json.loads(l) for l in open(log)] if os.path.exists(log) else []
        req = [e for e in ev if e["ev"] == "request"]; end = [e for e in ev if e["ev"] == "response_end"]
        gaps = [(req[k + 1]["t"] - end[k]["t"]) * 1000 for k in range(min(len(end), len(req) - 1))]
        rows.append({"exit": p.returncode, "wall_ms": (t1 - t0) * 1000, "to_first_request_ms": (req[0]["t"] - t0) * 1000 if req else None,
                     "after_last_response_ms": (t1 - end[-1]["t"]) * 1000 if end else None, "tool_roundtrip_ms": gaps, "requests": len(req),
                     "tools_sent": req[0]["tools"] if req else None, "first_request_bytes": req[0]["bytes"] if req else None,
                     "stdout_bytes": len(so), "stdout_tail": so.decode(errors="replace")[-60:], "stderr_tail": se.decode(errors="replace")[-300:]})
        shutil.rmtree(d, ignore_errors=True)
    ok = [r for r in rows if r["exit"] == 0 and r["requests"] == turns + 1]
    return {"scenario": name, "turns": turns, "target_lines": target_lines, "runs": N, "ok_runs": len(ok),
            "wall_ms": med([r["wall_ms"] for r in ok]), "to_first_request_ms": med([r["to_first_request_ms"] for r in ok]),
            "tool_roundtrip_ms": med([g for r in ok for g in r["tool_roundtrip_ms"]]), "after_last_response_ms": med([r["after_last_response_ms"] for r in ok]),
            "tools_sent": ok[0]["tools_sent"] if ok else None, "first_request_bytes": ok[0]["first_request_bytes"] if ok else None,
            "sample": rows[0] if not ok else {k: ok[0][k] for k in ("stdout_bytes", "stdout_tail")}, "failure_sample": None if ok else rows[0]}
def rss_cpu(turns):
    # /usr/bin/time으로 최대 RSS·CPU를 따로 잰다(1회).
    d = tempfile.mkdtemp(prefix="gjcbench-"); agent = os.path.join(d, "agent"); work = os.path.join(d, "work"); os.makedirs(agent); os.makedirs(work)
    target = os.path.join(work, "data.txt"); open(target, "w").write("x\n" * 200)
    open(os.path.join(agent, "models.yml"), "w").write(f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      contextWindow: 200000\n      maxTokens: 8000\n")
    srv = subprocess.Popen([sys.executable, os.path.join(HERE, "mock_provider.py"), str(PORT), str(turns), os.path.join(d, "l"), target]); time.sleep(0.4)
    env = {"PATH": os.environ["PATH"], "HOME": d, "GJC_CODING_AGENT_DIR": agent, "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    p = subprocess.run(["/usr/bin/time", "-f", "%M %U %S"] + cmd + ["-p", "--no-session", "--model", "mock/m", "read the file"], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True)
    srv.terminate(); srv.wait(); shutil.rmtree(d, ignore_errors=True)
    try:
        m, u, s = p.stderr.decode().strip().splitlines()[-1].split(); return {"max_rss_mb": round(int(m) / 1024, 1), "cpu_user_s": float(u), "cpu_sys_s": float(s)}
    except Exception as e: return {"error": str(e), "stderr": p.stderr.decode()[-200:]}
res = {"label": label, "cmd": cmd, "host": os.uname().nodename, "date": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
       "scenarios": [scenario("S1 단일 응답", 0, 200), scenario("S2 도구 1회", 1, 200), scenario("S3 도구 8회", 8, 200), scenario("S4 도구 8회·큰 파일(2만 줄)", 8, 20000)],
       "resources_S3": rss_cpu(8)}
json.dump(res, open(out, "w"), indent=1, ensure_ascii=False)
for s in res["scenarios"]: print({k: s[k] for k in ("scenario", "ok_runs", "wall_ms", "to_first_request_ms", "tool_roundtrip_ms", "after_last_response_ms", "tools_sent", "first_request_bytes")}); print("  ", s["failure_sample"] or s["sample"])
print(res["resources_S3"])
