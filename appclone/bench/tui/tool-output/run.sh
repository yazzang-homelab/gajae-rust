#!/bin/bash
# 도구 출력이 쏟아질 때의 TUI: 출력 없는 도구(대조), 한 번에 20만 줄, 6초에 걸쳐 30만 줄.
cd /data/workspace/tb && cargo build --release -p tuibench 2>&1 | tail -1
B=/data/workspace/gjc-0.20.0
T="target/release/tuibench --binary $B --runs 2 --deltas 200 --gap-ms 20 --shape mixed --home /tmp/toolhome"
rm -rf /tmp/toolout /tmp/toolhome && mkdir -p /tmp/toolout
$T --out /tmp/toolout/none.json > /dev/null 2>&1
$T --tool-cmd 'sleep 6' --out /tmp/toolout/sleep.json > /dev/null 2>&1
$T --tool-cmd 'seq 1 200000' --out /tmp/toolout/burst.json > /dev/null 2>&1
$T --tool-cmd 'for i in $(seq 1 60); do seq 1 5000; sleep 0.1; done' --out /tmp/toolout/sustained.json > /dev/null 2>&1
python3 - <<'PY'
import json
for n in ("none", "sleep", "burst", "sustained"):
    try:
        d = json.load(open(f"/tmp/toolout/{n}.json"))
    except Exception as e:
        print(n, "결과 없음", e); continue
    for r in d["per_run"]:
        s = r["streaming"]; k = r["keys_while_streaming"]
        print(n, "completed", s.get("completed"), "tool_ms", s.get("tool_roundtrip_ms"), "turn_ms", s.get("turn_ms"), "max_gap", s.get("max_output_gap_ms"),
              "gaps", [(g["at_ms"], g["ms"]) for g in s.get("output_gaps_over_200ms", [])][:8], "cpu_s", s.get("cpu_s"), "rss", s.get("rss_mb"),
              "keys", {x: k.get(x) for x in ("median_ms", "p95_ms", "max_ms", "missed", "count")}, "peak_rss", r.get("total_rss_mb"))
PY
pkill -TERM -f "sdk broker-internal --agent-dir /tmp/toolhome" ; true
