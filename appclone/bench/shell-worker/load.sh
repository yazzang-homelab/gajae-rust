#!/bin/bash
# N개의 CPU 점유 프로세스를 띄운 채 워커 준비 시간을 잰다. 끝나면 자기가 띄운 것만 끝낸다.
N=$1; pids=()
for i in $(seq 1 $N); do timeout 40 sh -c 'while :; do :; done' & pids+=($!); done
sleep 1
python3 probe.py /root/.local/bin/gjc-real 5 "CPU 점유 $N개"
kill -TERM "${pids[@]}" 2>/dev/null; wait 2>/dev/null
