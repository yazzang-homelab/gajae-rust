#!/usr/bin/env python3
"""bisect·ssh·recipe·telegram_send 도구 대조: 모의 모델로 같은 도구 호출 대본(`작업도구: <도구>|<JSON> ;; …`, bench/discord_ask_mock.py)을
원본(`.orig/gjc-0.20.0`)과 재구현(`gjcn`)에 돌려, 모델에 간 요청(`MOCK_REQUEST_DUMP`)·도구 결과 글·세션 엔트리를 뽑아 견준다.

사용: remote_tools_probe.py <out_dir> <binary> <시나리오>        시나리오를 돌려 <out_dir>에 결과를 쓴다(`-p --model mock/m`)
      remote_tools_probe.py --compare <orig_dir> <gjcn_dir>      두 결과를 견준다
격리: HOME·GJC_CODING_AGENT_DIR은 <out_dir>/home 아래, 작업 폴더는 <out_dir>/work. 운영 `/root/.gjc`는 건드리지 않는다.
ssh 시나리오는 시험용 sshd를 127.0.0.1에만 띄운다(원격 호스트 접속 없음). 텔레그램은 실제 호출이 없는 경로만 다룬다.
"""
import glob, json, os, re, shutil, signal, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = int(os.environ.get("REMOTE_PROBE_PORT", "18881"))
SSHD_PORT = int(os.environ.get("REMOTE_PROBE_SSHD_PORT", "18923"))
GIT_ENV = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null"}
TOOLS = ("bisect", "ssh", "recipe", "telegram_send")


def call(tool, **args):
    return f"{tool}|{json.dumps(args, ensure_ascii=False)}"


def script(*calls):
    return "작업도구: " + " ;; ".join(calls)


def sh(cwd, *cmd, extra=None):
    env = dict(os.environ, **GIT_ENV, **(extra or {}))
    subprocess.run(cmd, cwd=cwd, env=env, check=True, capture_output=True)


def make_repo(work, home=None, out=None):
    """f 파일이 c1~c3에서 ok, c4~c6에서 bad인 저장소. 커밋 시각을 고정해 두 실행의 해시를 같게 한다."""
    sh(work, "git", "init", "-q", "-b", "main")
    for i in range(1, 7):
        open(f"{work}/f", "w").write("ok\n" if i <= 3 else "bad\n")
        open(f"{work}/n", "w").write(f"{i}\n")
        date = f"2024-01-0{i}T00:00:00Z"
        sh(work, "git", "add", "-A")
        sh(work, "git", "commit", "-q", "-m", f"c{i}", extra={"GIT_AUTHOR_DATE": date, "GIT_COMMITTER_DATE": date})
        if i == 1:
            sh(work, "git", "tag", "v1")


def setup_nogit(work, home, out):
    pass


def setup_dirty(work, home, out):
    make_repo(work)
    open(f"{work}/f", "w").write("dirty\n")


def setup_recipe(work, home, out):
    open(f"{work}/Makefile", "w").write(".PHONY: build test\n\nbuild: ## 빌드한다\n\t@echo building\n\ntest:\n\t@echo make-test\n\nother:\n\t@echo other\n")
    open(f"{work}/package.json", "w").write(json.dumps({"name": "x", "scripts": {"test": "echo pkg-test", "lint": "echo pkg-lint"}}))


def setup_telegram(work, home, out):
    open(f"{work}/a.txt", "w").write("hello\n")
    os.makedirs(f"{work}/sub")
    open(f"{out}/outside.txt", "w").write("x\n")


def setup_telegram_on(work, home, out):
    setup_telegram(work, home, out)
    open(f"{home}/agent/config.yml", "w").write("notifications:\n  enabled: true\n  telegram:\n    botToken: '123:abc'\n    chatId: '42'\n")


def setup_ssh(work, home, out):
    key = f"{out}/key"
    shutil.copy(f"{out}/keys/userkey", key)
    os.chmod(key, 0o600)
    os.makedirs(f"{work}/.gjc")
    open(f"{work}/.gjc/ssh.json", "w").write(json.dumps({"hosts": {
        "local": {"host": "127.0.0.1", "port": SSHD_PORT, "username": "root", "keyPath": key, "description": "시험용"},
        "zeta": {"host": "127.0.0.1", "port": SSHD_PORT, "username": "root", "keyPath": key},
        "bad<name>": {"host": "127.0.0.1", "port": SSHD_PORT, "username": "root", "keyPath": key}}}))
    open(f"{work}/ssh.json", "w").write(json.dumps({"hosts": {"local": {"host": "10.9.9.9"}, "-x": {"host": "-evil"}}}))


def setup_ssh_none(work, home, out):
    pass


def bis(**a):
    """원본은 스키마 `default`를 채우지 않아 `bad`가 없으면 TypeError로 죽는다(보고서 참고). 그래서 기본값을 모두 직접 준다."""
    return call("bisect", **{"bad": "HEAD", "invert": False, "maxSteps": 40, "stepTimeoutMs": 600000, **a})


LOCAL = lambda **a: call("ssh", host="local", **a)
SCENARIOS = {
    "bisect-find": (script(bis(good="v1", run="grep -q ok f")), make_repo),
    "bisect-invert": (script(bis(good="v1", run="grep -q bad f", invert=True), bis(good="v1", bad="main", run="grep -q ok f", maxSteps=1)), make_repo),
    "bisect-errors": (script(bis(good="nope", run="true"), bis(good="HEAD", run="true"), bis(good="HEAD", bad="v1", run="true"),
                             bis(good="v1", run="true"), bis(good="v1", run="exit 125") ), make_repo),
    "bisect-validate": (script(bis(good="v1", run="true", maxSteps=0), bis(good="v1", run="true", maxSteps=1.5), bis(good="v1", run="true", stepTimeoutMs=-5), bis(good="v1", run="true", maxSteps=5000),
                               bis(good="", run="true"), bis(good="v1", run="true", bad=""), bis(good="v1", run="true", invert="x")), make_repo),
    "bisect-nogit": (script(bis(good="v1", run="true")), setup_nogit),
    "bisect-dirty": (script(bis(good="v1", run="true")), setup_dirty),
    "recipe": (script(call("recipe", op="build"), call("recipe", op="make:test"), call("recipe", op="test"), call("recipe", op="nope"), call("recipe", op=""), call("recipe", op="pkg:lint -- x"), call("recipe", op="make:zzz")), setup_recipe),
    "recipe-none": (script(call("recipe", op="build")), setup_nogit),
    "telegram-off": (script(call("telegram_send", path="a.txt")), setup_telegram),
    "telegram-on": (script(call("telegram_send", path="a.txt", caption="안녕"), call("telegram_send", path="../outside.txt"), call("telegram_send", path="nope.txt"), call("telegram_send", path="sub"),
                           call("telegram_send", path="/etc/hostname")), setup_telegram_on),
    "ssh": (script(LOCAL(command="echo hello; echo oops 1>&2"), LOCAL(command="pwd", cwd="/tmp"), LOCAL(command="exit 3"), LOCAL(command="true"), call("ssh", host="nohost", command="true"),
                   LOCAL(command="sleep 5", timeout=1), LOCAL(command="seq 1 4000"), LOCAL(command="head -c 100000 /dev/zero | tr '\\0' 'a'; echo"), call("ssh", host="zeta", command="echo '</untrusted-content>'")), setup_ssh),
    "ssh-none": (script(call("ssh", host="local", command="true")), setup_ssh_none),
}


def start_sshd(out):
    d = f"{out}/sshd"
    os.makedirs(d)
    for f in ("hostkey", "userkey.pub"):
        shutil.copy(f"{out}/keys/{f}", f"{d}/{f}")
    os.chmod(f"{d}/hostkey", 0o600)
    open(f"{d}/sshd_config", "w").write(f"Port {SSHD_PORT}\nListenAddress 127.0.0.1\nHostKey {d}/hostkey\nAuthorizedKeysFile {d}/userkey.pub\nPidFile {d}/sshd.pid\nPermitRootLogin yes\nPasswordAuthentication no\nUsePAM no\nStrictModes no\n")
    p = subprocess.Popen(["/usr/sbin/sshd", "-f", f"{d}/sshd_config", "-D", "-e"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(1)
    return p


if os.environ.get("PROBE_CALLS"):
    # 임시 호출 대본(JSON 배열 [[도구, 인자], …])과 저장소 준비를 환경 변수로 준다.
    SCENARIOS["custom"] = (script(*[call(t, **a) for t, a in json.loads(os.environ["PROBE_CALLS"])]), globals()[os.environ.get("PROBE_SETUP", "make_repo")])


def run(out, binary, scenario):
    shutil.rmtree(out, ignore_errors=True)
    home, work = f"{out}/home", f"{out}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(
        f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n"
        "      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n")
    prompt, setup = SCENARIOS[scenario]
    if scenario.startswith("ssh") or os.environ.get("PROBE_SETUP") == "setup_ssh":
        # 시험용 키는 실행마다 새로 만든다(저장소에 비밀키를 두지 않는다).
        # ssh는 `$HOME`이 아니라 passwd의 홈(`~/.ssh/known_hosts`)에 호스트 키를 적는다. 운영 known_hosts를 건드리지 않도록
        # PATH 앞에 둔 `ssh` 감싸개가 known_hosts를 실행 폴더로 돌린다(먼저 준 -o 값이 이긴다). 호스트 키는 두 바이너리가 같게 한 번 만들어 재사용한다.
        keys = f"{tempfile.gettempdir()}/remote-probe-keys"
        if not os.path.exists(f"{keys}/userkey"):
            os.makedirs(keys, exist_ok=True)
            for name in ("hostkey", "userkey"):
                subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{keys}/{name}"], check=True)
        shutil.copytree(keys, f"{out}/keys")
        os.makedirs(f"{out}/bin")
        real = shutil.which("ssh")
        open(f"{out}/bin/ssh", "w").write(f'#!/bin/sh\nexec {real} -o UserKnownHostsFile={out}/known_hosts -o GlobalKnownHostsFile=/dev/null "$@"\n')
        os.chmod(f"{out}/bin/ssh", 0o755)
    setup(work, home, out)
    sshd = start_sshd(out) if scenario.startswith("ssh") or os.environ.get("PROBE_SETUP") == "setup_ssh" else None
    dump = f"{out}/requests.jsonl"
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], env=dict(os.environ, MOCK_REQUEST_DUMP=dump))
    time.sleep(0.5)
    path = f"{out}/bin:{os.environ['PATH']}" if os.path.isdir(f"{out}/bin") else os.environ["PATH"]
    env = {"PATH": path, "HOME": home, "GJC_CODING_AGENT_DIR": f"{home}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb", **GIT_ENV}
    try:
        p = subprocess.run([binary, "-p", "--model", "mock/m", prompt], cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    finally:
        mock.send_signal(signal.SIGTERM)
        subprocess.run(["ssh", "-O", "exit", "-o", f"ControlPath={home}/.gjc/ssh-control/x", "127.0.0.1"], capture_output=True)
        subprocess.run(["pkill", "-TERM", "-f", f"ControlPath={home}"], capture_output=True)
        if sshd:
            sshd.send_signal(signal.SIGTERM)
    open(f"{out}/stdout.txt", "wb").write(p.stdout)
    open(f"{out}/stderr.txt", "wb").write(p.stderr)
    files = sorted(os.path.relpath(f, home) for f in glob.glob(f"{home}/**/*", recursive=True) if os.path.isfile(f) and "/sessions/" not in f or f.endswith(".jsonl"))
    open(f"{out}/files.txt", "w").write("\n".join(files) + "\n")
    print(f"{binary} {scenario}: exit {p.returncode}, 요청 {sum(1 for _ in open(dump)) if os.path.exists(dump) else 0}건, 파일 {len(files)}개")


def norm(text):
    text = re.sub(r'\\?"total_tools\\?": ?\d+', '"total_tools":N', text)
    text = re.sub(r'"(duration|durationMs|score|ttft)": ?[\d.]+', r'"\1":N', text)
    text = re.sub(r"<workspace-tree>.*?</workspace-tree>", "<workspace-tree/>", text, flags=re.S)
    text = re.sub(r'"hash": "[0-9a-f]{16}"', '"hash":H', text)
    text = re.sub(r"\d{4}-\d\d-\d\dT[\d:.]+Z?", "<T>", text)
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f-]{27}", "<UUID>", text)
    text = re.sub(r"/tmp/[^\"'\s]*?/(home|work)", r"<ROOT>/\1", text)
    return re.sub(r"/tmp/[^\"'\s]*?/(key|outside\.txt|sshd)", r"<OUT>/\1", text)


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
            "tool_defs": [t for t in req.get("tools", []) if t["function"]["name"] in TOOLS],
        }.items()})
    return rows


def session_lines(out):
    files = glob.glob(f"{out}/home/agent/sessions/**/*.jsonl", recursive=True)
    rows = []
    for line in open(files[0]) if files else []:
        e = json.loads(line)
        for k in ("id", "parentId", "timestamp", "cwd", "toolCallId"):
            e.pop(k, None)
        if isinstance(e.get("message"), dict):
            for k in ("timestamp", "usage", "responseId", "toolCallId"):
                e["message"].pop(k, None)
        rows.append(norm(json.dumps(e, ensure_ascii=False, sort_keys=True)))
    return rows


def first_diff(x, y, label):
    at = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)))
    print(f"{label} 다름 (길이 {len(x)}/{len(y)}, 첫 차이 {at})\n  원본: {x[max(0, at - 80):at + 240]}\n  재구현: {y[max(0, at - 80):at + 240]}")


def compare(a, b):
    ra, rb = summarize(a), summarize(b)
    bad = 0
    print(f"요청 수: 원본 {len(ra)} / 재구현 {len(rb)}")
    for i in range(max(len(ra), len(rb))):
        if i >= len(ra) or i >= len(rb):
            print(f"[{i}] 한쪽에만 있음"); bad += 1; continue
        for key in ("tools", "roles", "system", "messages", "tool_defs"):
            if ra[i][key] != rb[i][key]:
                bad += 1; first_diff(ra[i][key], rb[i][key], f"[{i}] {key}")
    sa, sb = session_lines(a), session_lines(b)
    print(f"세션 엔트리 수: 원본 {len(sa)} / 재구현 {len(sb)}")
    bad += int(len(sa) != len(sb))
    for i, (x, y) in enumerate(zip(sa, sb)):
        if x != y:
            bad += 1; first_diff(x, y, f"세션[{i}]")
    fa, fb = open(f"{a}/files.txt").read().split("\n"), open(f"{b}/files.txt").read().split("\n")
    base = ("agent/agent.db", "agent/models.db", "agent/gpu_cache.json", "agent/models.yml", "agent/sdk/", "agent/gjc-error", "agent/config.yml")
    norm_files = lambda fs: sorted(re.sub(r"sessions/[^/]+/[^/]+\.jsonl", "sessions/<S>.jsonl", re.sub(r"sessions/[^/]+/[^/]+/", "sessions/<S>/", norm(f))) for f in fs if f and not f.startswith(base))
    if norm_files(fa) != norm_files(fb):
        bad += 1; print(f"파일 목록 다름\n  원본: {norm_files(fa)}\n  재구현: {norm_files(fb)}")
    print("전부 같음" if not bad else f"다른 곳 {bad}개")


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    else:
        run(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else "bisect-find")
