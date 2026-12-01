#!/usr/bin/env python3
"""TUI 성능 전/후 반복 측정: 원본·기준(변경 전) gjcn·현재 gjcn을 번갈아 N회 재고 중간값 표를 낸다.
쓰기: TUI_PROBE_SOCK=perf TUI_PROBE_PORT=18881 TUI_PERF_BASE=<변경 전 gjcn 경로> python3 parity/tui_perf_bench.py <줄수[,줄수]> [글|코드|표] [반복] [원본,전(HEAD),후]
기준 바이너리는 `git archive HEAD gjcn | tar -x -C /tmp/base`로 풀어 release로 빌드한 것을 쓴다. 측정 한 번은 `tui_perf_probe.measure`.
"""
import sys, os, json, subprocess, time, statistics
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_perf_probe as T
P = T.P
exes = {"원본": f"{P.ROOT}/.orig/gjc-0.20.0", "전(HEAD)": os.environ.get("TUI_PERF_BASE", "/tmp/base/gjcn/target/release/gjcn"), "후": os.environ.get("TUI_PERF_AFTER", f"{P.ROOT}/gjcn/target/release/gjcn")}
lines_list = [int(x) for x in sys.argv[1].split(",")]
shape = sys.argv[2] if len(sys.argv) > 2 else "글"
reps = int(sys.argv[3]) if len(sys.argv) > 3 else 3
only = sys.argv[4].split(",") if len(sys.argv) > 4 else list(exes)
subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
mock = subprocess.Popen([sys.executable, f"{P.ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(0.5)
res = {}
try:
    for n in lines_list:
        for rep in range(reps):
            for name in only:
                r = T.measure(f"b{name[0]}{rep}", exes[name], n, 100, 30, None, shape)
                res.setdefault((n, name), []).append(r)
                print(n, name, rep, {k: (round(v, 2) if isinstance(v, float) else v) for k, v in r.items() if k in ("CPU 시간(초)", "최대 프레임 간격(ms)", "최대 간격 스트리밍 구간(ms)", "간격 p99 스트리밍(ms)", "최대 RSS(MB)", "걸린 시간(초)", "스트리밍 완료")}, flush=True)
finally:
    mock.kill()
    subprocess.run(["tmux", "-L", P.SOCK, "kill-server"], capture_output=True)
keys = ["걸린 시간(초)", "CPU 시간(초)", "최대 프레임 간격(ms)", "최대 간격 스트리밍 구간(ms)", "간격 p99 스트리밍(ms)", "최대 RSS(MB)"]
print("\n== 3회 중간값 ==")
for n in lines_list:
    print(f"\n[{shape} {n}]  " + "".join(f"{k:>26}" for k in keys))
    for name in only:
        rs = res[(n, name)]
        ok = all(r.get("스트리밍 완료") for r in rs)
        print(f"{name:<8}" + "".join(f"{statistics.median([x[k] for x in rs]):>26.2f}" for k in keys) + ("" if ok else "  (미완료 포함)"))
json.dump({f"{n}|{name}": v for (n, name), v in res.items()}, open(f"/tmp/tui-perf-bench-{shape}.json", "w"), ensure_ascii=False, default=str)
