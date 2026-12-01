#!/usr/bin/env python3
"""gjc-sdk 클라이언트 종단 시험: 실제 호스트를 띄우고 `gjcn/crates/gjc-sdk/examples/e2e.rs`로 붙어 본다.

    sdk_client_e2e.py orig <원본 gjc>        원본 0.20.0 TUI 호스트(+ 호스트가 띄우는 원본 브로커)에 붙는다
    sdk_client_e2e.py rust <gjcn>            재구현 호스트(`gjcn --mode host`)에 붙는다. 호스트는 브로커를 띄우지 않으므로 하네스가 SDKC_BROKER의 브로커를 띄운다
    sdk_client_e2e.py --compare              두 결과를 견준다: 같아야 하는 줄(PASS/FAIL 이름, INFO)이 같은지

격리된 HOME(씨앗 /tmp/tbfollow)과 모의 프로바이더(`bench/discord_ask_mock.py`)를 쓴다. 실제 모델을 부르지 않는다.
환경 변수 SDKC_TAG로 경로·tmux 이름·포트를 갈라 다른 실행과 겹치지 않게 한다(기본 `sdkc`). 결과는 `parity/out/sdkclient/<태그>-<orig|rust>.txt`.
사전에 `cargo build -p gjc-sdk --examples`가 돼 있어야 한다(디버그 빌드의 `e2e` 예제를 쓴다).

BROKER 구간은 두 모드 모두에서 돈다. 환경 변수:
  SDKC_BROKER             `sdk broker-internal`을 가진 실행 파일(기본 원본 `.orig/gjc-0.20.0`). rust 모드는 이것으로 브로커를 띄운다.
                          `orig` 모드의 브로커는 원본 호스트가 띄우지만, 새 agent 폴더에서 브로커를 띄워 보는 시험에는 이 실행 파일을 쓴다.
  SDKC_BROKER_GENERATION  그 브로커가 게시해야 할 packageGeneration(원본이면 0.20.0, 그 밖의 실행 파일은 꼭 지정한다).
  SDKC_BROKER_LIFECYCLE   0이면 session.create/close 시험을 건너뛴다(원본이 아닌 브로커는 생명주기 연산이 아직 없다).
  SDKC_BROKER_MODEL       모델 없이는 못 뜨는 호스트(재구현)를 위해 session.create에 실을 modelId(예 mock/m). 하네스 agent 폴더의 models.yml을 새 브로커 폴더에 옮긴다.
"""
import os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TAG = os.environ.get("SDKC_TAG", "sdkc")
SEED = os.environ.get("SDKC_SEED", "/tmp/tbfollow")
PORT = 19100 + sum(TAG.encode()) % 200
OUT = f"{ROOT}/parity/out/sdkclient"
EXAMPLE = f"{ROOT}/gjcn/target/debug/examples/e2e"
ORIG_GJC = f"{ROOT}/.orig/gjc-0.20.0"
BROKER = os.environ.get("SDKC_BROKER", ORIG_GJC)


def paths(mode):
    home = f"/tmp/sdkc-{TAG}-{mode}"
    return home, f"{home}-work", f"sdkc-{TAG}-{mode}"


def run(mode, binary):
    home, work, tmux = paths(mode)
    agent = f"{home}/agent"
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {agent}"], stderr=subprocess.DEVNULL)
    subprocess.run(["tmux", "kill-session", "-t", f"={tmux}"], stderr=subprocess.DEVNULL)
    shutil.rmtree(home, ignore_errors=True)
    shutil.copytree(SEED, home, symlinks=True)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    shutil.rmtree(f"{agent}/sessions", ignore_errors=True)
    shutil.rmtree(f"{agent}/sdk", ignore_errors=True)
    models = f"{agent}/models.yml"
    text = re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", open(models).read())
    open(models, "w").write(text)
    broker = None
    if mode == "rust":
        # 호스트는 브로커를 띄우지 않으니(자동 기동 없음) 브로커를 먼저 띄워 호스트 등록을 받게 한다.
        broker = subprocess.Popen([BROKER, "sdk", "broker-internal", "--agent-dir", agent],
                                  env=dict(os.environ, HOME=home, GJC_CODING_AGENT_DIR=agent),
                                  stdout=subprocess.DEVNULL, stderr=open(f"{home}/broker.stderr", "w"))
        deadline = time.time() + 40
        while time.time() < deadline and not os.path.exists(f"{agent}/sdk/broker.json"):
            time.sleep(0.2)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{home}/mock.jsonl"],
                            env=dict(os.environ, MOCK_REQUEST_DUMP=f"{home}/requests.jsonl"))
    time.sleep(0.5)
    command = f"{binary} --mode host --model mock/m" if mode == "rust" else f"{binary} --model mock/m"
    subprocess.run(["tmux", "new-session", "-d", "-s", tmux, "-x", "160", "-y", "50", "-c", work,
                    f"env HOME={home} GJC_CODING_AGENT_DIR={agent} GJC_NOTIFY=off {command} 2>{home}/host.stderr"], check=True)
    try:
        sdk = f"{work}/.gjc/state/sdk"
        deadline = time.time() + 40
        while time.time() < deadline and not (os.path.isdir(sdk) and any(n.endswith(".json") and not n.startswith(".") for n in os.listdir(sdk))):
            time.sleep(0.2)
        # 호스트가 브로커에 등록해야 `session.list`에 보인다(원본은 호스트가 브로커를 띄운다).
        deadline = time.time() + 40
        while time.time() < deadline and not os.path.exists(f"{agent}/sdk/broker.json"):
            time.sleep(0.2)
        time.sleep(3)
        args = [EXAMPLE, mode, work, agent, BROKER]
        done = subprocess.run(args, env=dict(os.environ, HOME=home, GJC_CODING_AGENT_DIR=agent), capture_output=True, text=True, timeout=300)
        os.makedirs(OUT, exist_ok=True)
        path = f"{OUT}/{TAG}-{mode}.txt"
        open(path, "w").write(done.stdout + (f"\nSTDERR\n{done.stderr}" if done.stderr.strip() else ""))
        print(done.stdout, end="")
        if done.stderr.strip():
            print("STDERR", done.stderr.strip())
        print(f"결과 파일: {path}")
        return done.returncode
    finally:
        subprocess.run(["tmux", "kill-session", "-t", f"={tmux}"], stderr=subprocess.DEVNULL)
        subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {agent}"], stderr=subprocess.DEVNULL)
        mock.terminate()
        if broker is not None:
            broker.terminate()


def lines_of(mode):
    """견줄 줄: PASS/FAIL 이름과 INFO 값(BROKER 구간 포함)."""
    out = []
    for line in open(f"{OUT}/{TAG}-{mode}.txt").read().splitlines():
        if line.startswith(("PASS ", "FAIL ", "INFO ")):
            out.append(line)
    return out


def compare():
    a, b = lines_of("orig"), lines_of("rust")
    only_a, only_b = [l for l in a if l not in b], [l for l in b if l not in a]
    print(f"견줄 줄 원본 {len(a)}개, 재구현 {len(b)}개")
    for l in only_a:
        print("원본에만:", l)
    for l in only_b:
        print("재구현에만:", l)
    print("같음" if not only_a and not only_b else "다름")
    return 0 if not only_a and not only_b else 1


if __name__ == "__main__":
    if sys.argv[1:] == ["--compare"]:
        sys.exit(compare())
    if len(sys.argv) != 3 or sys.argv[1] not in ("orig", "rust"):
        sys.exit(__doc__)
    sys.exit(run(sys.argv[1], sys.argv[2]))
