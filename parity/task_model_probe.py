#!/usr/bin/env python3
"""task 자식 에이전트의 모델 결정 대조: 같은 설정(models.yml·config.yml)으로 원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에
`하위작업:`을 시켜, 모의 서버가 받은 요청(`MOCK_REQUEST_DUMP`)에서 자식(도구에 `yield`가 있는 요청)의 모델·사고 노력을 뽑아 견준다.

사용: task_model_probe.py <out.txt> <binary>              변형 전부를 돌려 결과를 쓴다
      task_model_probe.py --only <이름,…> <out.txt> <binary>   일부만
      task_model_probe.py --compare <orig.txt> <gjcn.txt>      두 결과를 견준다
변형: 설정(`task.agentModelOverrides`·`modelRoles`·`task.autorouting`·`disabledProviders`)과 에이전트·티어의 조합.
프로필(`model.profile.set`)은 세션 호스트가 있어야 하므로 `host_probe.py --taskmodel`이 맡는다(같은 `자식 요청 모델` 구획을 낸다).
격리: HOME·GJC_CODING_AGENT_DIR은 /tmp/tm-probe-<태그> 아래이고 운영 `/root/.gjc`는 건드리지 않는다. 태그는 TM_PROBE_TAG.
"""
import json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("TM_PROBE_PORT", "18871"))
TAG = os.environ.get("TM_PROBE_TAG", "x")

MODELS = (
    "providers:\n"
    "  mock:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n"
    "    - id: m\n      name: mock-m\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n"
    "    - id: r\n      name: mock-r\n      reasoning: true\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 100000\n      maxTokens: 4000\n"
    "  mock2:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock2\n    api: openai-completions\n    auth: apiKey\n    models:\n"
    "    - id: t\n      name: mock2-t\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n"
    "    - id: u\n      name: mock2-u\n      reasoning: true\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 100000\n      maxTokens: 4000\n"
)

TIERS = "task:\n  autorouting:\n    enabled: true\n    tiers:\n      fast: [mock/m]\n      balanced: [mock2/t]\n      strong: [mock/r:high, mock2/u]\n"

# 이름: (config.yml 본문, 에이전트, 티어)
VARIANTS = {
    "base": ("", "executor", None),
    "agent-planner": ("", "planner", None),
    "agent-architect": ("", "architect", None),
    "override-qualified": ("task:\n  agentModelOverrides:\n    executor: mock/r\n", "executor", None),
    "override-level": ("task:\n  agentModelOverrides:\n    executor: mock/r:high\n", "executor", None),
    "override-level-off": ("task:\n  agentModelOverrides:\n    executor: mock/r:off\n", "executor", None),
    "override-other-provider": ("task:\n  agentModelOverrides:\n    executor: mock2/t\n", "executor", None),
    "override-chain": ("task:\n  agentModelOverrides:\n    executor: [mock/none, mock/r]\n", "executor", None),
    "override-chain-valid-first": ("task:\n  agentModelOverrides:\n    executor: [mock/r, mock/none]\n", "executor", None),
    "override-chain-two-valid": ("task:\n  agentModelOverrides:\n    executor: [mock2/t, mock/r]\n", "executor", None),
    "override-chain-single-unknown-first-bare": ("task:\n  agentModelOverrides:\n    executor: [nothing, mock/r]\n", "executor", None),
    "override-comma": ("task:\n  agentModelOverrides:\n    executor: 'mock/none, mock2/u'\n", "executor", None),
    "override-bare": ("task:\n  agentModelOverrides:\n    executor: r\n", "executor", None),
    "override-bare-unknown": ("task:\n  agentModelOverrides:\n    executor: nothing\n", "executor", None),
    "override-closed-missing": ("task:\n  agentModelOverrides:\n    executor: mock/none\n", "executor", None),
    "override-closed-disabled": ("disabledProviders: [mock2]\ntask:\n  agentModelOverrides:\n    executor: [mock2/t, mock2/u]\n", "executor", None),
    "override-closed-chain": ("disabledProviders: [mock2]\ntask:\n  agentModelOverrides:\n    executor: [mock/none, mock2/t]\n", "executor", None),
    "override-mixed-chain": ("task:\n  agentModelOverrides:\n    executor: [mock/none, nothing]\n", "executor", None),
    "override-glob": ("task:\n  agentModelOverrides:\n    executor: 'mock2/*'\n", "executor", None),
    "override-default-word": ("task:\n  agentModelOverrides:\n    executor: default\n", "executor", None),
    "override-pi-default": ("modelRoles:\n  default: mock2/t\ntask:\n  agentModelOverrides:\n    executor: pi/default\n", "executor", None),
    "override-pi-default-level": ("modelRoles:\n  default: mock2/u\ntask:\n  agentModelOverrides:\n    executor: pi/default:low\n", "executor", None),
    "override-pi-default-chain": ("modelRoles:\n  default: [mock/none, mock2/u]\ntask:\n  agentModelOverrides:\n    executor: pi/default\n", "executor", None),
    "override-pi-default-unset": ("task:\n  agentModelOverrides:\n    executor: pi/default\n", "executor", None),
    "override-for-other-agent": ("task:\n  agentModelOverrides:\n    planner: mock/r\n", "executor", None),
    "override-planner": ("task:\n  agentModelOverrides:\n    planner: mock/r\n", "planner", None),
    "override-planner-level": ("task:\n  agentModelOverrides:\n    planner: mock/r:low\n", "planner", None),
    "roles-default-only": ("modelRoles:\n  default: mock2/t\n", "executor", None),
    "disabled-provider": ("disabledProviders: [mock2]\ntask:\n  agentModelOverrides:\n    executor: mock2/t\n", "executor", None),
    "disabled-provider-bare": ("disabledProviders: [mock2]\ntask:\n  agentModelOverrides:\n    executor: t\n", "executor", None),
    "autorouting-off-tier": ("task:\n  autorouting:\n    enabled: false\n    tiers:\n      fast: [mock2/t]\n", "executor", "fast"),
    "autorouting-default": (TIERS, "executor", None),
    "autorouting-fast": (TIERS, "executor", "fast"),
    "autorouting-balanced": (TIERS, "executor", "balanced"),
    "autorouting-strong": (TIERS, "executor", "strong"),
    "autorouting-unmatched": ("task:\n  autorouting:\n    enabled: true\n    tiers:\n      fast: [mock/none, nothing/x]\n", "executor", "fast"),
    "autorouting-missing-tier": ("task:\n  autorouting:\n    enabled: true\n    tiers:\n      fast: [mock/m]\n", "executor", None),
    "autorouting-unmatched-override": ("task:\n  autorouting:\n    enabled: true\n    tiers:\n      fast: [mock/none]\n  agentModelOverrides:\n    executor: mock/r\n", "executor", "fast"),
    "autorouting-over-override": (TIERS + "  agentModelOverrides:\n    executor: mock/r\n", "executor", "fast"),
}


def run(out_dir, binary, name):
    config, agent, tier = VARIANTS[name]
    home, work = f"{out_dir}/home", f"{out_dir}/work"
    shutil.rmtree(out_dir, ignore_errors=True)
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(MODELS.format(port=PORT))
    if config:
        open(f"{home}/agent/config.yml", "w").write(config)
    dump = f"{out_dir}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out_dir}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    task = f"하위작업: {agent}|Probe|자식끝내기 모델시험 {name}|await|{tier or ''}"
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", task], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    finally:
        mock.send_signal(signal.SIGTERM)
        mock.wait()
    return p, dump


def rows(dump):
    """부모 요청(도구에 yield 없음)과 자식 요청(있음)의 `model`·노력."""
    parent, child = [], []
    if not os.path.exists(dump):
        return parent, child
    for line in open(dump):
        req = json.loads(line)
        names = [t["function"]["name"] for t in req.get("tools", [])]
        effort = req.get("reasoning_effort") or (req.get("reasoning") or {}).get("effort") or "-"
        (child if "yield" in names else parent).append(f"{req.get('model')} effort={effort}")
    return parent, child


def tool_result(dump):
    """부모가 받은 마지막 도구 결과 글의 앞부분(자식 실패 문구 견주기용)."""
    last = ""
    if os.path.exists(dump):
        for line in open(dump):
            req = json.loads(line)
            if any(t["function"]["name"] == "yield" for t in req.get("tools", [])):
                continue
            for m in req.get("messages", []):
                if m.get("role") == "tool":
                    c = m.get("content")
                    last = c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
    return re.sub(r"\s+", " ", last)[:700]


def norm(text):
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"\d+(\.\d+)?m?s\b", "<D>", text)
    text = re.sub(r"/tmp/tm-probe-[^/\s\"']*", "<ROOT>", text)
    return re.sub(r"\b\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)


def main_run(out, binary, only):
    lines = []
    for name in (only or list(VARIANTS)):
        p, dump = run(f"/tmp/tm-probe-{TAG}-{name}", binary, name)
        parent, child = rows(dump)
        lines.append(f"## {name}")
        lines.append(f"부모 {parent}")
        lines.append(f"자식 {sorted(child)}")
        lines.append(f"결과 {norm(tool_result(dump))}")
        lines.append(f"종료 {p.returncode}")
    open(out, "w").write("\n".join(lines) + "\n")
    print(f"{out}: {len(lines)}줄")


def sections(path):
    out, name = {}, None
    for line in open(path).read().splitlines():
        if line.startswith("## "):
            name = line[3:]
            out[name] = []
        elif name:
            # 결과 글은 앞 700자만 싣는데 소요 시간 글자 수가 달라 자르는 자리가 흔들린다. 첫 `<synopsis`(자식 소요 시간 글자 수가 달라 700자 자르는 자리가 흔들리므로) 앞까지만 견준다.
            out[name].append(norm(re.split(r"</?synopsis", line)[0] if line.startswith("결과 ") else line))
    return out


def compare(a_path, b_path):
    a, b = sections(a_path), sections(b_path)
    bad = 0
    for name in a:
        if name not in b:
            print(f"다름  {name}: 재구현에 없음"); bad += 1; continue
        if a[name] == b[name]:
            print(f"같음  {name}")
            continue
        bad += 1
        print(f"다름  {name}")
        for x, y in zip(a[name], b[name]):
            if x != y:
                print(f"      원본   {x}\n      재구현 {y}")
    print(f"구획 {len(a)}개 중 {len(a) - bad} 같음")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    args = sys.argv[1:]
    if args and args[0] == "--compare":
        compare(args[1], args[2])
    else:
        only = None
        if args and args[0] == "--only":
            only = args[1].split(","); args = args[2:]
        main_run(args[0], args[1], only)
