#!/bin/bash
# E soak(원래 /tmp/soak3.sh): TUI 한 세션에서 도구 턴 N번(CTX env로 창 크기를 줄여 자동 압축을 일으킨다). 턴 시간과 RSS를 적는다. 인자: 태그 실행파일 N 포트
# DURATION(초)을 주면 N 대신 그 시간 동안 돈다. PAUSE(초)는 턴 사이 쉬는 시간(사람처럼 쉬엄쉬엄). 출력 열: 턴 ms RSS(kB) CPU틱 mockCPU틱 시각(초) 상태(ok|slow|dead)
# 자동 압축까지 돌리려면 CTX와 함께 TUI_MOCK_REAL_USAGE=1을 준다(모의 서버가 요청 길이로 사용량을 알린다).
# EXTRA_ENV는 실행 파일 환경에 더 얹을 `이름=값` 목록이다(예: `MALLOC_ARENA_MAX=2`).
# 반드시 `gjcn-run tmux-sandbox`(또는 gjcn/tools/slice/tmux-sandbox) 아래에서 돌린다.
set -u
TAG=$1; BIN=$2; N=$3; PORT=$4
H=/tmp/soak-$TAG-h; W=/tmp/soak-$TAG-w; S=/tmp/soak-$TAG-sock; L=/tmp/soak-$TAG-mock.log; OUT=/tmp/soak-$TAG.tsv
rm -rf $H $W $L $OUT; mkdir -p $H $W; mkdir -p $H/agent
printf 'providers:\n  mock:\n    baseUrl: http://127.0.0.1:%s/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n' $PORT > $H/agent/models.yml
printf 'startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n' > $H/agent/config.yml
sed -i "s#contextWindow: 200000#contextWindow: ${CTX:-200000}#" $H/agent/models.yml; [ -n "${KEEP:-}" ] && printf "\ncompaction:\n  keepRecentTokens: %s\n" "$KEEP" >> $H/agent/config.yml
[ "$TAG" = "${TAG%o}" ] || { mkdir -p $H/.gjc; ln -s /root/.gjc/natives $H/.gjc/natives; }
python3 -B /root/tmp/gjc-native/parity/tui_mock.py $PORT $L & MP=$!
sleep 1; cd $W
tmux -S $S new -d -x 120 -y 40 "env HOME=$H GJC_CODING_AGENT_DIR=$H/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color LANG=C.UTF-8 ${EXTRA_ENV:-} $BIN --model mock/m; echo EXITED \$?; sleep 30"
sleep 6; tmux -S $S send-keys Escape; sleep 0.5
# 같은 실행 파일로 soak 둘을 함께 돌려도 남의 것을 잡지 않게, 이 tmux 창의 자식만 찾는다.
PID=$(pgrep -P "$(tmux -S $S list-panes -F '#{pane_pid}')" -f "^$BIN --model mock/m" | head -n1)
reqs() { if [ -f $L ]; then grep -vc "\"kind\": \"title\"" $L; else echo 0; fi; }
START=$(date +%s); i=0
while :; do
  i=$((i + 1))
  if [ -n "${DURATION:-}" ]; then [ $(( $(date +%s) - START )) -ge "$DURATION" ] && break; else [ $i -gt $N ] && break; fi
  kill -0 $PID 2>/dev/null || { echo -e "$i\t0\t0\t0\t0\t$(( $(date +%s) - START ))\tdead" >> $OUT; break; }
  before=$(reqs)
  t0=$(date +%s%N)
  tmux -S $S send-keys -l "도구: echo turn-$i; seq 1 40"; tmux -S $S send-keys Enter
  for k in $(seq 1 600); do [ "$(reqs)" -ge $((before + 2)) ] && break; sleep 0.05; done
  # 둘째 응답 그리기까지 조금 더 기다린다
  st=slow
  for k in $(seq 1 200); do tmux -S $S capture-pane -p | grep -q "turn-$i" && tmux -S $S capture-pane -p | tail -n 8 | grep -q "Type your message" && { st=ok; break; }; sleep 0.05; done
  t1=$(date +%s%N)
  rss=$(awk "/VmRSS/{print \$2}" /proc/$PID/status 2>/dev/null); cpu=$(awk "{print \$14+\$15}" /proc/$PID/stat); mcpu=$(awk "{print \$14+\$15}" /proc/$MP/stat)
  echo -e "$i\t$(( (t1 - t0) / 1000000 ))\t$rss\t$cpu\t$mcpu\t$(( $(date +%s) - START ))\t$st" >> $OUT
  [ -n "${PAUSE:-}" ] && sleep "$PAUSE"
done
tmux -S $S send-keys C-d; sleep 1; tmux -S $S send-keys C-d; sleep 3
tmux -S $S capture-pane -p | grep -o "EXITED [0-9]*"
tmux -S $S kill-server; kill $MP
