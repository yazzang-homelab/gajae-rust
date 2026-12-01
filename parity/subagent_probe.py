#!/usr/bin/env python3
"""task·subagent·irc 도구 대조: 모의 모델로 부모가 task를 부르고 자식이 답한 뒤 부모가 subagent로 결과를 받는 시나리오를
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 같게 돌려, 모델에 간 요청(`MOCK_REQUEST_DUMP`)·도구 결과 글·세션 파일을 뽑는다.

사용: subagent_probe.py <out_dir> <binary> <시나리오>          시나리오를 돌려 <out_dir>에 결과를 쓴다
      subagent_probe.py --compare <orig_dir> <gjcn_dir>       두 결과를 견준다
시나리오: await(기본)·list·inspect·cancel. 부모 프롬프트는 `하위작업: executor|Probe|<과업>|<방식>`(bench/discord_ask_mock.py).
격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래이고 운영 `/root/.gjc`는 건드리지 않는다. 자식 세션 파일도 그 아래에만 생긴다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("SUBAGENT_PROBE_PORT", "18861"))
TASKS = {m: f"하위작업: executor|Probe|자식끝내기 확인용 과업|{m}" for m in ("await", "list", "inspect", "cancel", "none")}
TASKS.update({"slow-" + m: f"하위작업: executor|Probe|자식끝내기 느린자식 과업|{m}" for m in ("await", "list", "inspect", "cancel", "none")})


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    # SUBAGENT_PROBE_CONFIG: `config.yml` 내용(예: 서비스 등급·`task.serviceTier` 시험).
    if os.environ.get("SUBAGENT_PROBE_CONFIG"):
        open(f"{home}/agent/config.yml", "w").write(os.environ["SUBAGENT_PROBE_CONFIG"])
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", TASKS[scenario]], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, f"{home}/agent/sessions") for f in glob.glob(f"{home}/agent/sessions/**/*", recursive=True) if os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, 세션 파일 {len(files)}개")


def norm(text):
    """시각·난수 id·경로를 가린다."""
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"total_tools\\\":\d+", "total_tools:N", text)
    text = re.sub(r"\[\d+(\.\d+)?m?s\]", "[D]", text)
    text = re.sub(r"local time is \d\d:\d\d", "local time is <HM>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    return re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)


def summarize(out):
    rows = []
    for line in open(f"{out}/requests.jsonl"):
        req = json.loads(line)
        msgs = req.get("messages", [])
        rows.append({
            "tools": [t["function"]["name"] for t in req.get("tools", [])],
            "roles": [m["role"] for m in msgs],
            "system": msgs[0]["content"] if msgs and msgs[0]["role"] == "system" else None,
            "messages": msgs[1:],
            "tool_defs": req.get("tools", []),
            "service_tier": req.get("service_tier"),
        })
    return rows


def compare(a, b):
    """부모 요청과 자식 요청(도구에 yield가 있다)을 따로 줄 세워 견준다: 둘이 섞이는 순서는 시각 경쟁이라 비교하지 않는다."""
    ra, rb = summarize(a), summarize(b)
    ra = [r for r in ra if "yield" not in r["tools"]] + [r for r in ra if "yield" in r["tools"]]
    rb = [r for r in rb if "yield" not in r["tools"]] + [r for r in rb if "yield" in r["tools"]]
    bad = 0
    print(f"요청 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i in range(max(len(ra), len(rb))):
        if i >= len(ra) or i >= len(rb):
            print(f"[{i}] 한쪽에만 있음"); bad += 1; continue
        for key in ("tools", "roles", "system", "messages", "tool_defs", "service_tier"):
            if key in ("messages", "tool_defs") and "total_tools" in json.dumps(ra[i][key]):
                pass
            x, y = norm(json.dumps(ra[i][key], ensure_ascii=False, sort_keys=True)), norm(json.dumps(rb[i][key], ensure_ascii=False, sort_keys=True))
            if x != y:
                bad += 1
                at = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
                print(f"[{i}] {key} 다름 (길이 {len(x)}/{len(y)}, 첫 차이 {at})\n  원본: {x[max(0, at - 80):at + 160]}\n  재구현: {y[max(0, at - 80):at + 160]}")
    print("전부 같음" if not bad else f"다른 곳 {bad}개")


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else "await")
