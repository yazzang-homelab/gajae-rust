"""`/background`·완료 알림(`completion.notifyCommand`) 대조(원본 gjc 0.20.0 ↔ gjcn).

작업 제어가 있는 셸(`bash -i`)을 tmux 창에 띄우고 그 안에서 실행 파일을 돌린다. 백그라운드로 돌리면 셸이 멈춘 작업을 알리고,
`bg`로 이어 돌다가 실행이 끝나면 완료 알림 명령이 돈 뒤 끝나야 한다. 알림 명령은 받은 `GJC_NOTIFICATION_*`를 파일에 남긴다.
실행: `tmux-sandbox python3 -B parity/background_probe.py`(gjcn-work.slice 안에서).
"""
import json, os, re, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P

ROOT = "/root/tmp/gjc-native"
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
RUST = f"{ROOT}/gjcn/target/debug/gjcn"
NOTIFY = 'for k in TYPE TITLE BODY STOP_REASON LAST_ASSISTANT_MESSAGE; do eval "printf \'%s=%s\\n\' $k \\"\\$GJC_NOTIFICATION_$k\\""; done >> "$HOME/notify.log"; printf "cwd_ok=%s\\n" "$([ "$GJC_NOTIFICATION_CWD" = "$PWD" ] && echo y || echo n)" >> "$HOME/notify.log"'


def tm(*a):
    return P.tm(*a)


def run(label, exe, steps, config_extra=""):
    base = f"/tmp/bg-probe-{label}"
    shutil.rmtree(base, ignore_errors=True)
    home, work = f"{base}/home", f"{base}/work"
    os.makedirs(f"{home}/agent")
    os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(P.SEED_MODELS % P.PORT)
    open(f"{home}/agent/config.yml", "w").write(P.SEED_CONFIG + "completion:\n  notifyCommand: " + json.dumps(NOTIFY) + "\n" + config_extra)
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    tm("new-session", "-d", "-s", "bg", "-x", "110", "-y", "40", "-c", work, f"env -i PATH=/usr/bin:/bin HOME={home} TERM=xterm-256color LANG=C.UTF-8 PS1='$ ' bash --norc --noprofile -i")
    time.sleep(0.8)
    caps = []
    try:
        tm("send-keys", "-t", "bg", "-l", f"GJC_CODING_AGENT_DIR={home}/agent CI=1 {exe} --model mock/m")
        tm("send-keys", "-t", "bg", "Enter")
        for _ in range(80):
            if "Type your message" in tm("capture-pane", "-p", "-t", "bg"):
                break
            time.sleep(0.25)
        time.sleep(1.5)
        for step in steps:
            if step.startswith("K:"):
                tm("send-keys", "-t", "bg", step[2:])
                time.sleep(0.6)
            elif step.startswith("T:"):
                tm("send-keys", "-t", "bg", "-l", step[2:])
                time.sleep(0.5)
            elif step.startswith("W:"):
                time.sleep(float(step[2:]))
            elif step == "S:":
                caps.append(tm("capture-pane", "-p", "-t", "bg"))
        log = open(f"{home}/notify.log").read() if os.path.exists(f"{home}/notify.log") else ""
    finally:
        tm("kill-session", "-t", "bg")
        subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
        mock.kill()
    return caps, log


def tail(cap, n=6):
    lines = [l.rstrip() for l in cap.split("\n") if l.strip()]
    lines = [re.sub(r"(/tmp/)?bg-probe-(orig|rust)", "<base>", l) for l in lines]
    lines = [re.sub(r"--resume [0-9a-f-]{36}", "--resume <id>", l) for l in lines]
    lines = [re.sub(re.escape(ORIG) + "|" + re.escape(RUST), "<exe>", l) for l in lines]
    return lines[-n:]


SCENARIOS = [
    # 쉬는 중: 경고만. 일반 실행이 끝나면 알림 명령이 돈다(`Complete`, 세션 이름이 생기면 `<이름>: Complete`).
    ("idle", ["T:/background", "K:Enter", "W:1", "S:", "T:hello", "K:Enter", "W:4", "S:"]),
    # 도는 중: 화면을 멈추고 `SIGTSTP` → 셸이 멈춘 작업을 알린다 → `bg`로 이어 돌다 끝나면 알림 후 끝난다.
    ("busy", ["T:느린 답", "K:Enter", "W:2", "T:/background", "K:Enter", "W:2", "S:", "T:bg", "K:Enter", "W:22", "T:jobs", "K:Enter", "W:1", "S:"]),
    # 끝낼 때의 이어받기 안내(원본 `shutdown`: 세션 파일이 있는 세션이면 stderr에 `--resume <id>`).
    ("exit-empty", ["K:C-c", "W:0.3", "K:C-c", "W:2", "S:"]),
    ("exit-after", ["T:hello", "K:Enter", "W:4", "T:/exit", "K:Enter", "W:0.3", "K:Enter", "W:2", "S:"]),
    # 알림을 끈 설정: 명령이 돌지 않는다.
    ("off", ["T:hello", "K:Enter", "W:4", "S:"]),
]


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        extra = "  notify: \"off\"\n" if name == "off" else ""
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, log = run(label, exe, steps, extra)
            res[label] = {"caps": [tail(c) for c in caps], "notify": log}
        report[name] = res
        same = 0
        for a, b in zip(res["orig"]["caps"], res["rust"]["caps"]):
            total += 1
            ok += a == b
            same += a == b
        total += 1
        ok += res["orig"]["notify"] == res["rust"]["notify"]
        same += res["orig"]["notify"] == res["rust"]["notify"]
        print(f"{name}: {same}/{len(res['orig']['caps']) + 1}")
    json.dump(report, open("/tmp/background-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
