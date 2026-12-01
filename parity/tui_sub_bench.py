#!/usr/bin/env python3
"""TUI 성능을 turn_stream 구독자 0명·1명으로 잰다(release). 쓰기: SUB=0|1 TUI_PROBE_SOCK=.. TUI_PROBE_PORT=.. subbench.py <exe> <줄수> <반복>"""
import os, subprocess, sys, threading, time, glob
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_perf_probe as T
P = T.P
RAW = os.environ.get("TUI_SUB_RAW") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "../gjcn/target/release/examples/raw")
SUB = os.environ.get("SUB") == "1"
watchers = []
orig_init = P.Session.__init__


def init(self, *a, **k):
    orig_init(self, *a, **k)
    if not SUB:
        return
    def attach():
        for _ in range(600):
            if glob.glob(f"{self.work}/.gjc/state/sdk/*.json"):
                break
            time.sleep(0.05)
        env = dict(os.environ, HOME=self.home, GJC_CODING_AGENT_DIR=f"{self.home}/agent")
        w = subprocess.Popen([RAW, self.work, "turn_stream"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env, text=True)
        w.stdin.write("wait 120000\n"); w.stdin.close()
        watchers.append(w)
    threading.Thread(target=attach, daemon=True).start()


P.Session.__init__ = init
exe, n, reps = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(0.5)
try:
    for rep in range(reps):
        r = T.measure(f"sb{int(SUB)}{rep}", exe, n, 100, 30, None, "글")
        print(n, "구독자" + str(int(SUB)), rep, {k: (round(v, 2) if isinstance(v, float) else v) for k, v in r.items() if k in ("CPU 시간(초)", "최대 프레임 간격(ms)", "간격 p99 스트리밍(ms)", "걸린 시간(초)", "스트리밍 완료", "오류")}, "watchers", len(watchers), flush=True)
        for w in watchers:
            w.kill()
        watchers.clear()
finally:
    mock.terminate()
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
