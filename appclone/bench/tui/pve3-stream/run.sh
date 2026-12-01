#!/bin/bash
# pve3에서 릴리스 바이너리(쓰고 있는 gjc 0.20.0)의 빠른 스트림 기준값. 패치는 여기서 돌리지 않는다.
T=/root/tmp/gjc-native/gjcn/target/release/tuibench
for shape in mixed korean; do
  for gap in 1 5; do
    $T --binary /root/.local/bin/gjc-real --runs 3 --deltas 6000 --gap-ms $gap --shape $shape --home /tmp/gm/pve3/home --out /tmp/gm/pve3/base-$shape-$gap.json > /tmp/gm/pve3/log-$shape-$gap.txt 2>&1 || echo "fail $shape $gap" >> /tmp/gm/pve3/done.txt
  done
done
pkill -TERM -f "sdk broker-internal --agent-dir /tmp/gm/pve3/home/agent"
uptime >> /tmp/gm/pve3/done.txt
echo done >> /tmp/gm/pve3/done.txt
