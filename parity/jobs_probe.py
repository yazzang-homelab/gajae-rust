#!/usr/bin/env python3
"""job·monitor·cron 도구 대조: 모의 모델로 같은 도구 호출 대본(`작업도구: <도구>|<JSON> ;; …`, bench/discord_ask_mock.py)을
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 돌려, 모델에 간 요청(`MOCK_REQUEST_DUMP`)·도구 결과 글·세션 엔트리를 뽑아 견준다.

사용: jobs_probe.py <out_dir> <binary> <시나리오>          시나리오를 돌려 <out_dir>에 결과를 쓴다(원본·재구현 모두 `-p --model mock/m`)
      jobs_probe.py --compare <orig_dir> <gjcn_dir>       두 결과를 견준다
시나리오는 SCENARIOS 참고. 격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래이고 운영 `/root/.gjc`는 건드리지 않는다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("JOBS_PROBE_PORT", "18871"))
MON = {"kind": "log", "description": "시험 감시"}


def call(tool, **args):
    return f"{tool}|{json.dumps(args, ensure_ascii=False)}"


def script(*calls):
    return "작업도구: " + " ;; ".join(calls)


def pause(sec=2):
    return call("bash", command=f"sleep {sec}")


SCENARIOS = {
    # 감시 하나를 띄우고 목록·꼬리·취소·취소 뒤 목록
    "monitor-job": script(call("monitor", command="echo 하나; sleep 30", persistent=False, **MON), pause(), call("job", list=True), call("job", tail=["bg_1"]), call("job", cancel=["bg_1"]), call("job", list=True)),
    "monitor-persistent": script(call("monitor", command="echo 하나; echo 둘; sleep 30", persistent=True, **MON), pause(), call("job", list=True), call("job", poll=["bg_1"]), call("job", cancel=["bg_1", "bg_9"]), call("job", cancel=["bg_1"])),
    "job-empty": script(call("job", list=True), call("job", poll=["nope"]), call("job", poll=[]), call("job", cancel=["bg_7"]), call("job", tail=["bg_7"]), call("job", list=True, cancel=["x"])),
    "monitor-errors": script(call("monitor", command="true", timeout=99999, **MON), call("monitor", command="sleep 5", timeout=1, **MON), call("job", list=True)),
    "monitor-coalesce": script(call("monitor", command="for i in 1 2 3 4 5; do echo 줄$i; done; sleep 30", persistent=True, **MON), pause(), call("job", list=True), call("job", tail=["bg_1"]), call("job", cancel=["bg_1"])),
    "monitor-natural": script(call("monitor", command="echo 첫째; echo 둘째", persistent=True, **MON), pause(), call("job", list=True), call("job", poll=["bg_1"]), call("job", list=True)),
    "monitor-natural-unacked": script(call("monitor", command="echo 첫째; echo 둘째", persistent=True, **MON), pause(), call("job", tail=["bg_1"])),
    "monitor-escape": script(call("monitor", command="printf '%s\\n' '<b>&\"x\" it'\"'\"'s'; sleep 30", persistent=False, **MON), pause(), call("job", cancel=["bg_1"])),
    "monitor-long": script(call("monitor", command="head -c 20000 /dev/zero | tr '\\0' a; echo; sleep 30", persistent=False, **MON), pause(), call("job", list=True)),
    "monitor-timeout": script(call("monitor", command="sleep 30", timeout=1, persistent=False, **MON), pause(3), call("job", list=True), call("job", tail=["bg_1"])),
    "monitor-failing": script(call("monitor", command="echo 오류; exit 3", persistent=True, **MON), pause(), call("job", poll=["bg_1"])),
    "job-poll-wait": script(call("monitor", command="sleep 2; echo 끝", persistent=True, **MON), call("job", poll=["bg_1"]), call("job", poll=["bg_1"])),
    "job-poll-many": script(call("monitor", command="sleep 1", persistent=True, **MON), call("monitor", command="sleep 40", persistent=True, **MON), call("job", poll=["bg_1", "bg_2", "bg_2", "zz"], tail=["bg_2"]), call("job", cancel=["bg_2"], poll=["bg_2"]), call("job")),
    "cron": script(call("cron", op="create", cron_expression="*/5 * * * *", prompt="안녕 점검"), call("cron", op="create", cron_expression="0 9 * * 1-5", prompt="평일 아침", recurring=False), call("cron", op="list"),
                   call("cron", op="create", cron_expression="61 * * * *", prompt="x"), call("cron", op="create", cron_expression="* * *", prompt="x"), call("cron", op="create", cron_expression="* * * * *"),
                   call("cron", op="delete"), call("cron", op="delete", id="zzzzzzzz")),
}

# 시나리오별 config.yml(없으면 기본 설정). `bash-async*`는 `async.enabled`를 켜야 bash에 `async` 인자가 생긴다(원본 `bashSchemaWithAsync`).
CONFIGS = {
    "bash-async": "async:\n  enabled: true\n",
    "bash-async-wake": "async:\n  enabled: true\n",
    "bash-async-fail": "async:\n  enabled: true\n",
}
# 워크플로 변경 가드(원본 `workflow-mutation-guard.ts`): `skill`로 ralplan을 켠 뒤 제품 파일 쓰기는 막히고 읽기·/tmp 쓰기는 통과해야 한다.
GUARD_CALLS = (
    call("skill", name="ralplan", args="가드 시험"),
    pause(2),
    call("write", path="src/a.txt", content="x\n"),
    call("bash", command="echo x > b.txt"),
    call("bash", command="ls -a; cat src/a.txt"),
    call("bash", command="mkdir -p /tmp/jobs-guard-scratch && echo ok > /tmp/jobs-guard-scratch/t.txt && cat /tmp/jobs-guard-scratch/t.txt"),
    call("write", path=".gjc/x.json", content="{}"),
    call("bash", command="python3 -c \"open('c.txt','w').write('x')\""),
    call("bash", command="sed -i s/a/b/ README.md"),
    call("monitor", command="touch d.txt", **MON),
)
# bash 쓰기 대상 추출기(heredoc·인터프리터·치환·중첩 셸·sed/awk/dd)를 두루 지나는 명령들. 막힘/통과가 원본과 같아야 한다.
GUARD_BASH = (
    "cat <<'EOF' > notes.md\nhi\nEOF",
    "cat <<EOF\n$(touch hd.txt)\nEOF",
    "perl -pi -e 's/a/b/' x.txt",
    "awk '{print > \"o.txt\"}' /dev/null",
    "awk '{print $1}' /dev/null",
    "dd if=/dev/zero of=z.bin count=1",
    "node -e \"require('fs').writeFileSync('n.txt','x')\"",
    "node -e \"console.log(1)\"",
    "git status --short; rg -n foo . ; find . -name '*.md'",
    "echo hi > /dev/null; echo hi 2>/dev/null",
    "bash -c 'touch q.txt'",
    "echo $(touch r.txt)",
    "ln -s a b",
    "chmod 644 x.txt",
    "rm -rf build",
    "mv a.txt b.txt",
    "cp /etc/hostname h.txt",
    "tee t.txt < /dev/null",
    "sed -n 1p /etc/hostname",
    "sed 'w out.txt' /etc/hostname",
    "python3 - <<'PY'\nopen('py.txt','w').write('x')\nPY",
    "python3 -c 'print(1)'",
    "touch /tmp/jobs-guard-scratch/ok2.txt",
    "eval \"touch ev.txt\"",
    "exec 3>fd.txt",
    "git commit -m x",
    "printf x >| clobber.txt",
    "true && echo y >> app.log",
)
GUARD_DI = (call("skill", name="deep-interview", args="가드 시험"), pause(2)) + tuple(call("bash", command=c) for c in GUARD_BASH) + (
    call("write", path="docs/x.md", content="x\n"),
    call("write", path="/tmp/jobs-guard-scratch/di.md", content="x\n"),
)
GUARD_AR = (
    call("skill", name="autoresearch", args="가드 시험"), pause(2),
    call("write", path="autoresearch.sh", content="#!/bin/sh\necho ok\n"),
    call("write", path="src/p.ts", content="x\n"),
    call("bash", command="echo x > autoresearch.sh"),
    call("bash", command="ls"),
)
GUARD_UG = (
    call("skill", name="ultragoal", args="가드 시험"), pause(2),
    call("write", path="src/u.ts", content="x\n"),
    call("bash", command="echo x > u.txt"),
    call("bash", command="ls"),
)
SCENARIOS.update({
    "guard-ralplan": script(*GUARD_CALLS),
    "guard-deep-interview": script(*GUARD_DI),
    "guard-autoresearch": script(*GUARD_AR),
    "guard-ultragoal": script(*GUARD_UG),
    "bash-async": script(call("bash", command="echo 시작; sleep 1; echo 끝", **{"async": True}), call("job", list=True), call("job", poll=["bg_1"]), call("job", tail=["bg_1"])),
    "bash-async-wake": script(call("bash", command="sleep 1; echo 깨움", timeout=30, **{"async": True}), pause(3)),
    "bash-async-fail": script(call("bash", command="echo 망함; exit 4", timeout=9999, **{"async": True}), call("job", poll=["bg_1"]), call("bash", command="echo 앞마당")),
})


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    if scenario in CONFIGS:
        open(f"{home}/agent/config.yml", "w").write(CONFIGS[scenario])
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    env = {"PATH": os.environ["PATH"], "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", SCENARIOS[scenario]], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=120)
    finally:
        mock.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, f"{home}/agent/sessions") for f in glob.glob(f"{home}/agent/sessions/**/*", recursive=True) if os.path.isfile(f))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, 세션 파일 {len(files)}개")


CRON_IDS = []


def collect_cron_ids(out):
    """cron이 만든 8자 난수 id를 만든 차례대로 모은다(원본·재구현이 각자 다른 id를 쓰므로 차례 번호로 바꾼다)."""
    del CRON_IDS[:]
    CRON_IDS.extend(dict.fromkeys(re.findall(r"Scheduled ([a-z0-9]{8}) \(", open(f"{out}/requests.jsonl").read())))


def norm(text):
    """시각·난수 id·경로를 가린다. `total_tools`(전체 숨은 도구 수)는 다른 도구가 다 들어와야 같아지므로 가린다."""
    text = re.sub(r'\\"total_tools\\":\d+', '\\"total_tools\\":N', text)
    text = re.sub(r'"durationMs": ?\d+', '"durationMs":N', text)
    text = re.sub(r'\\"durationMs\\": ?\d+', '\\"durationMs\\":N', text)
    text = re.sub(r'"(nextFireAt|createdAt)": ?\d+', r'"\1":N', text)
    text = re.sub(r'"total_tools": ?\d+', '"total_tools":N', text)
    text = re.sub(r"the local time is \d\d:\d\d", "the local time is HH:MM", text)
    for i, cid in enumerate(CRON_IDS):
        text = text.replace(cid, f"<CRON{i}>")
    text = re.sub(r'"(duration|score|ttft)": ?[\d.]+', r'"\1":N', text)
    text = re.sub(r'"promptPrefix": ?\{[^}]*\}', '"promptPrefix":P', text)
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    return re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)


def summarize(out):
    rows = []
    for line in open(f"{out}/requests.jsonl"):
        req = json.loads(line)
        msgs = req.get("messages", [])
        rows.append({k: norm(json.dumps(v, ensure_ascii=False, sort_keys=True)) for k, v in {
            "tools": [t["function"]["name"] for t in req.get("tools", [])],
            "roles": [m["role"] for m in msgs],
            "system": msgs[0]["content"] if msgs and msgs[0]["role"] == "system" else None,
            "messages": msgs[1:],
            "tool_defs": [t for t in req.get("tools", []) if t["function"]["name"] in ("job", "monitor", "cron")],
        }.items()})
    return rows


def compare(a, b):
    collect_cron_ids(a)
    ra = summarize(a)
    collect_cron_ids(b)
    rb = summarize(b)
    bad = 0
    print(f"요청 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i in range(max(len(ra), len(rb))):
        if i >= len(ra) or i >= len(rb):
            print(f"[{i}] 한쪽에만 있음"); bad += 1; continue
        for key in ("tools", "roles", "system", "messages", "tool_defs"):
            x, y = ra[i][key], rb[i][key]
            if x != y:
                bad += 1
                at = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
                print(f"[{i}] {key} 다름 (길이 {len(x)}/{len(y)}, 첫 차이 {at})\n  원본: {x[max(0, at - 80):at + 160]}\n  재구현: {y[max(0, at - 80):at + 160]}")
    bad += compare_sessions(a, b)
    print("전부 같음" if not bad else f"다른 곳 {bad}개")


def session_lines(out):
    """세션 JSONL 엔트리를 `id`·`parentId`·시각 없이 정규화한다(도구 결과·custom 메시지가 같은지 보려는 것)."""
    files = glob.glob(f"{out}/home/agent/sessions/**/*.jsonl", recursive=True)
    rows = []
    for line in open(files[0]) if files else []:
        e = json.loads(line)
        for k in ("id", "parentId", "timestamp", "cwd", "toolCallId"):
            e.pop(k, None)
        if isinstance(e.get("message"), dict):
            e["message"].pop("timestamp", None)
            e["message"].pop("usage", None)
            e["message"].pop("responseId", None)
            e["message"].pop("toolCallId", None)
        rows.append(norm(json.dumps(e, ensure_ascii=False, sort_keys=True)))
    return rows


def compare_sessions(a, b):
    collect_cron_ids(a)
    ra = session_lines(a)
    collect_cron_ids(b)
    rb = session_lines(b)
    bad = 0 if len(ra) == len(rb) else 1
    print(f"세션 엔트리 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i, (x, y) in enumerate(zip(ra, rb)):
        if x != y:
            bad += 1
            at = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
            print(f"세션[{i}] 다름 (첫 차이 {at})\n  원본: {x[max(0, at - 80):at + 200]}\n  재구현: {y[max(0, at - 80):at + 200]}")
    return bad


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else "monitor-job")
