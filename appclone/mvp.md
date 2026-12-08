# 진보된 독자 MVP — 정의와 현황

사용자 지시(2026-11-23): "잊지 말아야 할 건 진보된 독자 MVP를 구현하는 것". 원본 대조(app-parity-test)는 수단이다. 끝에 남아야 하는 것은 **혼자 설치·실행되고, 일상 작업을 맡길 수 있으며, 원본보다 실측으로 나은** Rust 제품 `gjcn`이다.

- 동작 기준은 upstream `Yeachan-Heo/gajae-code` `dev` (`gjc 0.22.5`, 커밋 `253a42a8593c3b126661ab70f760f98f7d3a91c7`, 기존 v0.20.0 `b4127889c4` 대비 +1,472커밋 반영)이다. 그래서 gjc의 데이터(세션 JSONL·소유권 사이드카·설정·models.yml·SDK 프로토콜)를 그대로 쓸 수 있어야 한다.
- 원본과 다르게 해도 되는 것은 속도·자원·안정성처럼 사용자에게 이득이 되는 쪽뿐이다. 다르게 한 곳은 이 문서와 기능표에 적는다.

## 수용 기준

|축|기준|현재(2026-11-23)|남은 것|
|---|---|---|---|
|A 독자 실행|단일 실행 파일(libc만), Bun·`~/.gjc/natives` 불필요, 설치·갱신 한 줄, gjc 데이터 그대로 사용|실행 파일은 libc·libm·libgcc_s만 링크한다(release 75 MB). `gjcn/deploy/install.sh`가 커밋된 소스만 깨끗한 worktree(`/root/tmp/gjcn-release`)에서 빌드해 `~/.local/bin/gjcn`에 놓는다. 앞 판으로 되돌리는 `--rollback`과 현황을 보는 `--status`가 있고, 기록은 `~/.local/share/gjcn/build.json`에 남는다. 2026-11-23 pve3에 설치했다. gjc와 공존한다.|2026-11-23 natives 없는 격리 홈(`/tmp/mvp2-h`, `~/.gjc/natives` 없음)에서 print·TUI가 실제 모델로 돌았다. 크기는 원본 188 MB(실행 파일 164 MB + natives 24 MB)보다 작다. `strip=symbols`로 바꾸면 9.5 MB를 더 줄일 수 있다. 하지만 그러면 패닉 백트레이스에서 함수 이름이 사라져 E(안정성) 진단을 해치므로 바꾸지 않는다. 남은 일은 없다(A는 닫음).|
|B 일상 흐름|실제 모델(OCI 허브)로 대화형 TUI에서 질문→도구→편집→세션 이어가기→/model 교체→compaction까지 사람이 막힘 없이 씀|모의 모델 기준으로 대부분 원본과 같다(호스트 시나리오 15종 중 14종, TUI 탐침들). 2026-11-23 실제 허브 스모크(`oci-opencodex/anthropic/claude-haiku-4-5`, 격리 홈에 운영 models.yml 사본, 운영 브로커 pid·startedAt 그대로) 결과는 다음과 같다. print 모드에서 write→read→bash가 5.9초에 성공했다. 대화형 TUI(사적 tmux 샌드박스)에서는 read→edit→read와 최종 답, 상태줄·제목, Ctrl-D 종료(코드 0)까지 정상이었다.|2026-11-23 실제 모델로 다음 항목을 더 확인했다.
- `-c -p` 이어가기: 앞 턴의 암호를 기억했다. 모델을 haiku에서 sonnet으로 바꿔 이어도 됐다.
- TUI `-c` 재개: 처음에는 이전 대화가 화면에 하나도 그려지지 않았다. 원본은 그린다. 시작할 때 `renderInitialMessages`를 이식해 고쳤다(`0755388`). 원본과 같은 사본 세션으로 화면을 대조했다.
- TUI `/compact`: "Compacted from 14,752 tokens" 요약 상자가 떴고, 압축 뒤 질문(`lru_cache`)에도 맞게 답했다.
- 모델 목록(운영 models.yml·models.db 사본, 네트워크 차단): `--list-models` 450줄이 원본과 같다. models.yml 공급자 `/v1/models` 디스커버리(`9ec3eea`), thinking 단계 복원(`1903699`), 암묵 로컬 공급자 캐시(`44710e1`)로 맞춘다. 2026-11-24(292) 네트워크를 열면 원본이 glm-zcode·openai-codex를 새로 고쳐 478줄이 되는데, 이 두 공급자와 자격 증거를 이식해 478줄 바이트 동일로 맞췄다. `--model <공급자>/<발견 전용 모델>`도 시작 때 그 공급자를 새로 고쳐 고른다. 294에서 자격 없이 찾는 vllm·sglang·opencodex(로컬 허브) 발견과 `N/A` 키 요청을 맞췄다(`parity/discovery_local.py` 차이 0). 295에서 나머지 설명자 공급자(openrouter·fireworks·zenmux·google 등 24종)의 동적 조회와 발견 모델 주소 재정의·정규 표 이름표를 맞췄다(`parity/discovery_survey.py` 차이 0).
- bash `pty: true`: 대화형 TUI에서 PTY 오버레이로 입력을 받는다(`c0c870a`, sudo·`read -p` 같은 프롬프트).

남은 일은 사람 동행 하루 사용(dogfooding)이다.|
|C SDK·연동|`gjcn --mode host`에 디스코드·텔레그램·앱 브리지가 붙어 실사용과 같은 흐름이 됨|종단 시험: 디스코드 270/270, 텔레그램 254/254, 앱 27/27(모의 모델). 운영 브리지는 아직 원본 gjc 호스트에 붙어 있다.|운영 전환 절차는 `cutover.md`(초안). 남은 것은 사람 승인과 실행이다.|
|D 진보(실측)|원본보다 빠르고 가벼움, 프리징 없음|시작→첫 요청 4436→93 ms, 도구 왕복 29.6→2.1 ms, 최대 RSS 449→44 MB, CPU 3.47→0.12초(아래 표). TUI 타이핑 지연 1781→17 ms, /resume 7.0→0.8초, 3 MB 응답 124초→0.06초, 표 스트리밍 CPU 7.55→1.25초.|창 크기 변경 지연은 `0755388`, bash 내장 셸은 `9f7fa41`·`52890ad`에서 마쳤다(도구 몫 857→29 ms, 아래). S3 도구 왕복 퇴보도 고쳤다. bash PTY는 `c0c870a`.|
|E 안정성|긴 세션·대량 출력·중단·재시작에서 죽지 않고 세션이 깨지지 않음|전체 회귀 2376 통과(h3w9, 938da64; 실패 1건은 부하 중 파일 잠금 1초 재시도가 모자란 `gjc-sdk-state` 시험이라 재시도 한도를 늘림), host 15종은 부하에 민감한 wire·flow를 단독으로 다시 돌려 모두 같음. 대량 출력과 중단 대조 있음. TUI 도구 턴 600회 soak 무사 종료(아래).|2026-11-30 3시간 soak 마침(아래: 2991턴 실패 0·압축 27회·종료 코드 0·세션 JSONL 14993줄 모두 유효). 남은 것: 비정상 종료 뒤 세션 복구 대조는 2026-11-23 표로 마쳤으므로 긴 세션 메모리도 3시간 soak(k3n, 351턴)에서 RSS 99/122/115 MB(처음/최대/끝)·후반 기울기 −4.4 MB/h로 묶였다(원본 376/784/597 MB·+6.8 MB/h, 아래 3항). E는 닫음.|

MVP 완료는 A~E를 모두 충족하고, 사용자가 pve3에서 `gjcn`을 실제로 하루 써 본 뒤 막힌 곳이 없다고 확인하는 것이다. 마지막 확인은 사람이 해야 한다.

## D 실측: 헤드리스 경로 (2026-11-23 17:3x, pve3 load ≈6.5, `gjcn-work.slice`, 각 7회 중앙값)

`bench/headless_bench.py`, 모의 openai-completions, 도구 12개. 첫 요청 본문은 gjcn 54,490바이트, 원본 54,510바이트다. 원본은 `.orig/gjc-0.20.0`, gjcn은 설치본(`90214f5`)이다. 결과 파일은 `appclone/bench/mvp-{orig,gjcn}.json`에 있다.

|시나리오|원본 벽시계|gjcn 벽시계|원본 시작→첫 요청|gjcn 시작→첫 요청|원본 도구 왕복|gjcn 도구 왕복|
|---|---|---|---|---|---|---|
|S1 단일 응답|3938 ms|169 ms|3599 ms|97 ms|-|-|
|S2 도구 1회|4692 ms|173 ms|4220 ms|88 ms|89.8 ms|2.2 ms|
|S3 도구 8회|5733 ms|369 ms|4436 ms|93 ms|29.6 ms|2.1 ms|
|S4 도구 8회·2만 줄|6908 ms|371 ms|4753 ms|102 ms|48.6 ms|3.6 ms|

S3 자원: 최대 RSS 449.1 MB 대 44.0 MB, CPU user+sys 3.47초 대 0.12초.

**고친 퇴보: 도구 왕복**
- 증상: 앞선 측정(같은 날 16:45, `2959ece` 전)에서는 S3 도구 왕복이 원본 19.4~27.7 ms, gjcn 24.0~45.0 ms로 gjcn이 느렸다.
- 원인: strace로 보니 print 모드가 사이드카(`runtime-state.json`과 잠금)를 턴마다 fsync 16회로 같은 스레드에서 썼다. 이 때문에 다음 요청이 그만큼 늦게 나갔다(57 ms 중 44 ms).
- 원본과 비교: 원본도 fsync한다(4턴에 63회). 하지만 큐에 줄 세워 Bun 작업 스레드 5개에 나눠 하므로 요청을 막지 않는다.
- 수정(`90214f5`): print 모드도 대화형처럼 전용 스레드로 보낸다. 끝의 `rt.flush()`가 큐를 비운다.
- 결과: 왕복이 2~4 ms가 됐다.
- 수정 전후 사이드카 비교(`sidecar_probe run`, print·nosession 12개): 최종 파일 트리는 모두 같다. 요청이 도착한 순간의 중간 스냅숏은 5개 시나리오에서 한 박자 늦다. 원본도 큐 방식이라 이 스냅숏은 원래 경주에 걸린다. 같은 탐침에서 원본은 종료할 때 마지막 `agent_end` 쓰기를 잃는 경우가 많다(최종 `running`). 반면 gjcn은 늘 `completed`로 끝난다.

## E 실측: TUI 긴 세션 soak (2026-11-23 19시, pve3 load 6~10, `gjcn-run tmux-sandbox`)

`/tmp/soak.sh`는 tmux 120×40 한 세션에서 mock 모델로 도구 턴("도구: echo turn-i; seq 1 40", 모델 요청 2번)을 N번 보낸다. 턴 시간은 입력부터 둘째 응답이 그려지고 입력란이 돌아올 때까지다. RSS는 각 턴 끝에서 잰다.

|구간|gjcn 턴 중앙값|gjcn RSS|원본 0.20.0 턴 중앙값|원본 RSS|
|---|---|---|---|---|
|1~25|102ms|64 MB|1009ms|560 MB|
|26~50|151ms|71 MB|1122ms|649 MB|
|51~100|375ms|80 MB|2003ms|658 MB|
|101~150|206ms|88 MB|2193ms|645 MB|

- gjcn 600턴: 100턴마다 중앙값 160·318·338·235·265·283ms다. 크래시 없이 종료 코드 0으로 끝났다. 900ms를 넘은 턴은 600개 중 89개이고, 최대는 3.5s다. 원본은 150턴 중 134개가 900ms를 넘었다.
- RSS는 600턴 동안 65→158 MB로 턴당 약 0.15 MB씩 는다. 원본은 150턴에 573→660 MB로 턴당 약 0.6 MB다.
- 증가 원인(계측 빌드로 확인, 계측은 커밋하지 않음): 힙에 살아 있는 바이트는 120턴 동안 27.6→40 MB였다. 이 가운데 세션 엔트리의 메모리 사본이 3.3 MB(엔트리 JSON 744 B당 힙 약 5.6 KB, `serde_json::Value` 객체 비용)이고, 대화 이력이 0.7 MB다. 화면 줄(`previous_lines`)과 채팅 자식 수는 오르내리며 쌓이지 않는다. 나머지는 할당기 단편화다(`MALLOC_ARENA_MAX=1`이면 300턴에 91 MB, 기본은 300턴에 113 MB).
- 판단: 세션이 커지면 커지는 몫이다. 줄줄 새는 곳은 찾지 못했다. 엔트리를 원문 문자열로 두면 더 줄일 수 있지만, 지금 규모(1000턴 ≈ 0.3 GB 미만)에서는 MVP를 막지 않는다.

## E 실측: TUI 3시간 soak (2026-11-30 02:03~05:03 KST, `parity/soak_tui.sh`, release `b71664f`)

설정: `DURATION=10800 PAUSE=3 CTX=60000 KEEP=8000 TUI_MOCK_REAL_USAGE=1`(창 6만 토큰이라 자동 압축이 돈다), `gjcn-work.slice` 안 tmux 샌드박스. 같은 시간대에 cargo 빌드·시험과 원본 30분 soak를 함께 돌렸다(부하 있음).

|항목|gjcn 3시간|원본 0.20.0 30분(같은 스크립트·같은 설정)|
|---|---|---|
|턴 수|2991(실패·느림·죽음 0)|364(실패 0)|
|턴 중앙값·p95·p99|207·630·3792 ms|1321·2772 ms·-|
|가장 느린 턴|28.5 s|38.8 s|
|자동 압축|27회(오류 0)|3회|
|RSS|106 → 441 MB(턴당 약 0.11 MB)|385 → 640 MB(364턴에 턴당 약 0.7 MB)|
|종료|Ctrl-D 코드 0|코드 0|

- 세션 파일: 11 MB·14993줄이 모두 JSON으로 읽힌다.
- 5초를 넘은 턴 25개는 압축이 든 턴이 아니다(압축 27회가 든 턴은 162~898 ms). 이 턴들은 CPU를 평소(턴당 0.1 s)의 3~13배 쓰면서 벽시계는 훨씬 길다. 1517~1563턴(03:36~03:42)과 2090턴(04:13)은 같은 호스트에서 cargo 시험·빌드를 돌린 시각과 겹친다. 나머지가 호스트 부하 때문인지는 확인하지 못했다.
- RSS 증가 가운데 세션 엔트리 몫: 세션 파일 5.4 MB를 `serde_json::Value`로 읽으면 힙이 약 53 MB 든다(10배). 호스트 거울(`set_mirror`)이 그 사본을 하나 더 쥐었으므로 `499293d`에서 엔트리 본문을 `Arc<Value>`로 바꿔 거울과 나눠 쥐게 했다. 같은 설정 600턴 soak에서 400턴 RSS가 147 → 143 MB로 4 MB 줄었을 뿐이다. 따라서 엔트리는 증가의 일부이고, 2026-11-23 계측(살아 있는 힙 40 MB 대 RSS 113 MB)대로 나머지 큰 몫은 할당기 단편화다. 그래서 시작할 때 `mallopt(M_ARENA_MAX, 2)`를 건다(사용자가 `MALLOC_ARENA_MAX`를 주면 그 값). 같은 release로 600턴 soak 두 벌을 나란히 돌린 결과: RSS 149 → 133 MB(-11%)·턴 중앙값 192 → 170 ms·p95 262 → 259 ms·턴당 CPU 8.2 → 8.1틱. 아레나 수는 15 → 1(주 아레나 제외)이다. 기울기(100턴마다 약 5 MB)는 그대로다.

## D 실측: 긴 세션에서 턴당 CPU가 느는 몫 (2026-11-25, 구간 계측 빌드, 600턴 soak, 계측은 커밋하지 않음)

`/tmp/soak2.sh`(soak.sh에 gjcn CPU 열을 더함)로 턴당 CPU를 쟀다. 턴당 CPU는 첫 50턴 35ms에서 끝 50턴 178ms로 는다. 원본은 150턴 무렵 턴 시간이 2s를 넘는다.

끝 구간(10초, 약 38턴)의 몫:

|구간|시간|한 번당|
|---|---|---|
|화면 그리기 전체|1.85s/660회|2.8ms(처음 0.58ms)|
|- 자식 컴포넌트 렌더(줄 모으기)|0.88s/293회|3.0ms|
|- 줄 정규화(`normalize_lines_for_emit`)|0.35s|1.2ms|
|- 차이 쓰기(`render_diff`)|0.30s|1.0ms|
|에이전트 루프|1.80s|-|
|- 응답 스트림(`stream_assistant`)|1.61s/75요청|21ms|
|- 컨텍스트 복제·접두 지문·요청 시작|0.51s|요청당 각 2ms 안팎|
|- 나머지(요청 본문 직렬화·SSE 해석)|약 1.1s|요청당 약 15ms|

- 모두 대화 길이에 비례하는 몫이다(전체 줄 수, 전체 메시지 수). 원본도 같은 일을 매 프레임·매 요청마다 한다. 새는 곳이나 이상한 급증은 없었다.
- 600턴(약 15만 토큰)은 실제로는 자동 압축이 먼저 일어나는 크기다. 그래서 지금은 구조를 바꾸지 않는다. 줄일 수 있는 곳은 자식 렌더 결과 공유(복제 대신 참조), 요청마다의 컨텍스트 깊은 복제 두 번, 접두 지문의 메시지별 재직렬화다.

## E 실측: 신호로 죽인 뒤 세션 무결성 (2026-11-23 20시, `/tmp/killtest.sh`)

첫 도구 턴을 마친 TUI에 둘째 턴을 보낸 뒤 3초 만에 신호를 보낸다. 둘째 턴은 스트림 중("느린 답", 0.4초 간격 40조각)이거나 도구 실행 중("sleep 25")이다. 그 뒤 세션 파일의 모든 줄을 JSON으로 읽고, `-c -p`로 이어서 도구 한 턴을 더 돈다.

|신호|장면|gjcn|원본 0.20.0|
|---|---|---|---|
|KILL|스트림·도구|종료 137, 깨진 줄 0, 이어가기 성공, 남은 프로세스 0|같음(원본은 `sdk broker-internal`이 남는다)|
|TERM|스트림·도구|종료 0, 깨진 줄 0, 이어가기 성공, 남은 프로세스 0|같음(broker 남음)|
|HUP|스트림·도구|종료 129, 깨진 줄 0, 이어가기 성공, 남은 프로세스 0|같음(broker 남음)|

- 의도된 차이: TERM·HUP이 오면 원본은 이미 쓴 엔트리만 flush하고 바로 끝난다(`interactive-mode.ts:872` postmortem). gjcn은 설계 F-5대로 실행을 중단한 뒤 끝난다. 그래서 끊긴 assistant(`stopReason: aborted`)나 `Tool execution was aborted.` toolResult가 남는다. Esc로 중단할 때와 같은 기록이며, 이어갈 때 모델이 무엇이 끊겼는지 본다. 이어간 요청의 역할 순서는 도구 장면에서 원본과 같고, 스트림 장면에서는 끊긴 assistant와 developer 안내가 더 들어간다.
- 272 이전 설치본(시스템 `bash -c`)은 도구 실행 중 SIGKILL을 받으면 `sleep`이 고아로 남았다. 내장 셸 사슬(`9f7fa41`)부터는 감시자가 거두어 0이다.

## D 실측: bash 도구 한 번의 비용 (2026-11-23 20시, print `-p --no-session`, 9회 중앙값, 도구 없는 턴과의 차)

|판|도구 턴|도구 없는 턴|도구 몫|
|---|---|---|---|
|272 이전(시스템 bash)|152ms|126ms|26ms|
|`9f7fa41` 내장 셸|424ms|123ms|301ms|
|pidfd 사전 거르기 + 닫기 비대기|156ms|127ms|29ms|
|원본 0.20.0|4236ms|3379ms|857ms|

- 원인 1: pi-shell이 명령마다 세션 구성원을 찾으면서 `/proc`의 모든 pid(pve3 약 470개)에 stat 두 번과 `pidfd_open`을 했다. 실행기 수명이 250ms였다. `getsid`·`getpgid`로 먼저 거르자 60ms가 됐다.
- 원인 2: 원본처럼 일회용 셸 닫기를 최대 250ms까지 기다렸다(`bash-executor.ts:904`). 사슬 정리(감독자 재수확 3회·감시자 정리)가 그보다 길어 매번 상한에 걸렸다. gjcn은 닫기를 백그라운드로 넘긴다. 백그라운드 자식(`&`·`( &)`·`setsid`·`nohup`)은 실행기가 명령을 끝낼 때 이미 거두므로, print·TUI 모두 결과 직후 남은 프로세스가 원본과 같이 0이다.
- TUI 도구 턴 soak 150회의 구간 중앙값: 89·80·154·150ms(272 이전 102·151·375·206ms).
- 회귀: brush_diff 84/85(알려진 #65), jobs_probe 13/13, tool_details bash 19/19, pi-shell 249·gjc-tools 307·gjc-agent 52 통과.

## D 실측: 시작 퇴보 추적 (2026-11-24 04시, print `-p --no-session "그냥 답"`, 도구 없는 턴, 7~15회 중앙값)

`938da64` 이후 도구 없는 턴이 127ms에서 151ms로 늘었다. 판을 나눠 빌드해 보니 `9ec3eea`(models.yml 공급자 디스커버리)에서 늘었다.

|판|도구 없는 턴|
|---|---|
|`938da64`|127~138ms|
|`9ec3eea`·`1903699`·`23225c4`·`9e23888`|147~155ms|
|번들 카탈로그 한 번만 해석|108~112ms|

- 원인: 번들 `models.json`(약 2 MB)을 `bundled()`·`bundled_raw()`·`is_image_only()`가 저마다 따로 해석했다. `9ec3eea`가 설정 공급자 디스커버리 주소(`bundled_raw`)를 시작마다 찾게 되면서 해석이 한 번(약 13ms) 더 늘었다. 계측: `configured_inputs` 13.2ms → 0.03ms.
- 고침: 공급자별 조각으로 한 번만 해석해 나눠 쓴다. 목록 변환은 공급자별로 처음 조회할 때 한 번 한다. 그래서 `add_bundled`는 자격 없는 공급자를 변환하지 않는다. 공식 id 집합은 변환 없이 id만 모은다.
- `--model` 해석은 원본 `getAll()`처럼 자격 없는 모델까지 후보로 보므로 print 경로에서는 전체 변환(약 20ms)이 남는다.
- 동등성: `--list-models`(자격 4종)·`--model gpt-image-2`·`--model sonnet` 출력이 고치기 전 판과 바이트 단위로 같다.

## B 틈: JS/TS 확장 런타임 (2026-11-30 확인, 같은 날 1단 구현)

gjcn에는 원본 확장 시스템(`extensibility/extensions`: loader·runner·types 약 6.5천 줄)이 없다. `~/.gjc/agent/extensions`의 `.js`·`.ts`를 읽지도 돌리지도 않는다. `/extensions` 대시보드와 `disabledExtensions` 기록만 있다. 이 저장소 사용자의 운영 agent 폴더에는 확장이 셋 있어서, 지금의 gjcn으로 갈아타면 다음이 사라진다.

- `remote-task/`(TS): `remote_task` 도구(`registerTool`)와 세션 수명 사건.
- `dot-scope-guard.js`: `tool_call` 사건으로 dot 공급자 턴의 도구 호출을 호스트 범위 파일에 맞춰 막는다. 보안 경계라서 빠지면 위험하다.
- `omp-gpt62.js`: `before_agent_start`로 시스템 프롬프트를 바꾼다.

쓰는 API는 좁다: `registerTool`과 사건 `tool_call`·`before_agent_start`·`session_start`·`session_switch`·`session_shutdown`·`agent_start`·`agent_end`·`message_start`. 구현 방식은 사용자가 정할 일이다. 확장은 node API(`child_process`·`fs`)와 TS를 쓴다. 그래서 QuickJS 같은 내장 엔진만으로는 돌릴 수 없고, 확장이 있을 때만 외부 JS 런타임(bun·node)을 자식 프로세스로 띄워 JSON 줄로 사건을 주고받아야 한다. 이렇게 하면 A축 "Bun 불필요"는 확장이 없는 설치에서만 성립한다. 결정 전까지 운영 전환(C)은 이 세 확장이 빠진다는 전제로만 할 수 있다.

1단 구현(설계 `appclone/extension-host-design.md`): 확장이 하나라도 발견되면 bun 자식 프로세스(`GJC_EXTENSION_RUNTIME` → PATH의 `bun` → `~/.bun/bin/bun`)에 내장 호스트 번들(zod 4.4.3 포함)을 띄워 JSON 줄로 주고받는다. 확장이 없으면 bun을 찾지도 띄우지도 않는다. 발견(사용자 `<agentDir>/extensions`·전역 설정 `extensions`·`disabledExtensions`, 프로젝트 범위 제외), `registerTool`(zod 스키마·`_i` 의도 칸·실행·중단), 사건 8종(`session_start`·`session_switch`·`session_shutdown`·`before_agent_start`·`agent_start`·`agent_end`·`message_start`·`tool_call`)과 ctx 칸(`cwd`·`hasUI`·`sessionMetadata`·`model`·`sessionManager.getSessionId`·`isIdle`)을 print·TUI·`--mode host`·하위 에이전트에 붙였다. `parity/extension_probe.py` 100/100(두 번): 사건 차례와 ctx, 도구 스키마·결과, `tool_call` 막힘 문구, 처리기 오류의 stderr, 싣기 실패, 발견 차례가 원본과 같다. 운영 확장 `dot-scope-guard.js`·`omp-gpt62.js`도 원본과 요청·결과가 같다. `sendMessage`(remote-task 감시자가 쓰는 `followUp`+`triggerTurn`)도 붙였다: 실행 중이면 턴 끝 follow-up, 쉴 때는 휘발 컨텍스트와 `before_agent_start`가 붙는 새 턴으로 전달되고 TUI에 `[customType]` 상자로 그려진다(TUI 실측이 원본과 같다). print에서 `session_start` 처리기가 부르면 원본은 AgentBusyError로 죽지만 gjcn은 첫 실행의 follow-up으로 전달한다. `tool_result`(실행된 호출에만 오고 처리기 사슬로 content·details·isError를 바꾼다: 성공→오류, 던진 오류 지우기, 오류 글 바꾸기, 막힘·인자 실패에는 오지 않는다)와 대화형 `input`(handled면 `[extension-input-result]` 상자, 바꾼 글은 내장 명령·스킬·`!` 판정 앞에 들어간다, 화면 스레드를 막지 않는다)도 붙였고 관찰·`before_agent_start`·`tool_result`·`input` 처리기에 원본의 30초 시한을 둔다. `parity/extension_probe.py` 100/100, TUI 대조 `parity/extension_tui_probe.py` 6/6(각 두 번). 남은 것: `sendMessage`의 `steer`·`nextTurn`·쉴 때 턴 없이 덧붙이기(부르면 "not supported yet"을 한 번 알린다), `input`의 이미지, 확장 명령의 SDK host 경로·세션 메서드(`waitForIdle`·`newSession`·`compact` 등). 2026-11-30 `getArgumentCompletions`(동기·비동기)를 대화형 자동완성에 붙였다: 입력창이 호스트에 묻고 500ms 안에 답이 없으면 완성 없음. 던지는 완성기에서 원본이 화면에 찍는 처리 안 된 거부와 crash 기록은 따라 하지 않는다(extension_tui_probe complete 사례). 3단(2026-11-30): 확장 명령(`registerCommand`)을 print·대화형에 붙였다. 대화형은 자동완성에 보이고(설명이 없으면 `(hook command)`, 내장 이름과 겹치면 `extension:<이름>`), 쉴 때 사용자 메시지를 먼저 그리며, `ctx.ui.notify`·처리기 오류·미지원 API를 UI 싱크로 상태줄·대화에 띄운다(extension_probe 132/132, extension_tui_probe 16/16). 함께 고친 것: 슬래시 이름을 한 번에 치고 Enter를 누르면 동기 완성이 설명에만 맞은 첫 항목으로 바꿔 엉뚱한 명령을 실행했다(`/warnme`→`/progress`, 원본 0.20.0도 같다). gjcn은 이름이 맞는 항목으로만 완성한다(원본과 일부러 다름).

## 우선순위 (MVP 기준으로 다시 세움)

1. B: 사람 동행 하루 사용(dogfooding)을 요청한다. 실제 모델 확인(print·TUI·이어가기·모델 교체·압축)은 마쳤다.
2. D: 창 크기 변경 지연(270)은 `0755388`에서 마무리했다. resume 스크롤백의 `!cmd` bashExecution 렌더는 `bcf8046`(세션의 원래 메시지 모양으로 재생)에서 고쳤다.
   - 2026-11-23 21:4x 재측정(`938da64` release, `tui_freeze_bench.py resume --reps 1`, 원본/gjcn 스크롤백 줄 수): 항목 600은 4609/5202, 2000은 3053/2713, 5000은 3029/4838이다.
   - 원본도 세션 크기에 따라 3053~4609줄로 달라진다. 차이는 양쪽 방향으로 나며 크기에 비례하지 않는다. 턴 하나가 차지하는 줄 수는 같다(5000항목에서 끝 5턴 58·36·62·43·49줄).
   - 따라서 남은 차이는 렌더 결함이 아니라, 렌더러가 처음 그릴 때 네이티브 스크롤백에 얼마만큼의 과거를 넘기는지의 차이다. 더 쫓지 않는다. 스크롤백 원문은 `FRZ_DUMP=<접두> … resume`으로 남길 수 있다.
3. E: 정지 신호와 강제 종료 뒤 세션 파일 무결성(위 표)과 긴 세션 soak(600턴)를 마쳤다. 남은 것은 몇 시간 단위 soak다. 2026-11-30 배포판 3시간 soak(PAUSE=20·CTX=60000·실제 사용량 모의)는 83턴(문맥 약 75%)부터 매 턴 "Context maintenance could not commit a compaction before the next model request."로 막혀 멈췄다. 같은 설정으로 원본과 나란히 50분 돌리니(p20o·p20n) 원본도 똑같이 83턴부터 막혔다(원본 24회·gjcn 26회): 모의 60k 문맥에 keepRecentTokens를 두지 않은 soak 설정 탓이며 gjcn 회귀가 아니다. 같은 50분 RSS는 원본 393→542 MB·gjcn 97→108 MB. 막히는 까닭: 모의 사용량(요청 길이/4)에는 시스템 프롬프트와 도구 스키마가 크게 들어 있지만 압축이 자를 수 있는 것은 세션 이력뿐이다. 이력 어림이 남길 양(keepRecentTokens/관측 비)보다 작으면 prepare_compaction이 자를 곳을 못 찾아 건너뛴다(양쪽 같은 규칙). KEEP=8000으로 다시 돌린 3시간 soak(k3o·k3n)에서는 양쪽 다 압축이 돌았다. 원본은 83턴에 압축했고 136턴부터 다시 막혔다. gjcn은 87~95턴이 막힌 뒤 96턴에 압축했다. 첫 압축이 되는지는 관측 비(시각 알림처럼 메모리에만 있는 메시지에 따라 달라짐)가 남길 양과 이력의 경계에 걸린 탓이다. 계측 빌드로 같은 설정을 다시 돌리니 gjcn도 첫 시도(82턴·비 1.6·남길 양 5000·이력 5209)에 압축했다. 60k 창의 모의 설정에서만 생기는 경계 현상이며 gjcn 회귀가 아니다. 3시간 soak(k3o·k3n, PAUSE=3·KEEP=8000, 부하 있음, 18:00 끝) 결과: 원본 379턴·실패 0·빠른 턴 중앙값 1110ms·p95 2312ms·RSS 376/784/597 MB(처음/최대/끝)·후반 기울기 +6.8 MB/h, gjcn 351턴·실패 0·216ms·572ms·99/122/115 MB·−4.4 MB/h. 압축 뒤 막힘 구간은 gjcn이 더 길었다(원본 21~23턴·gjcn 46~48턴, 압축 시점 원본 약 52k·gjcn 약 61k). 같은 설정을 부하 없이 나란히 다시 돌리니(2026-11-30, 계측 빌드 e9fc327) PAUSE=1·450턴(f3o·f3n)에서 압축 시점이 원본 43588·43630·43675, gjcn 43581·43630·43589였고, PAUSE=3·260턴(p3o2·p3n)에서는 원본 43626·43631, gjcn 43606·43838이었다. 양쪽 다 막힌 턴은 0이다. 압축 보정 비 계산식(Math.max(1,비)·[0.5·2] 자르기)도 0.20.0 실행 파일과 같았다. 따라서 3시간 soak의 막힘 길이 차이는 부하와 시각에 걸린 경계 현상이며 gjcn 차이가 아니다.
4. bash 내장 셸(272)은 `9f7fa41`에서 들였다. 시작할 때 rc의 export를 환경에 겹쳐 얹는 일은 `938da64`(시작 환경 층)로 해결했다(brush_diff 85/85). PTY 오버레이는 `c0c870a`에서 들였다.
5. C 운영 전환 계획은 `cutover.md`에 세웠다(추천: 분리 agent-dir 병행 인스턴스 → 앱 브리지 `--gjc` drop-in 교체, 되돌리기는 drop-in 삭제). 운영 dir에서는 G1 때문에 `--gjc`만 바꾸면 세션이 계속 원본 호스트에서 돈다는 점이 결정 사항이다. 실행은 사용자 승인 뒤에 한다.

기능표의 나머지 partial 행은 이 순서에 걸리는 것부터 처리한다.

6. 슬래시 명령 이식(2026-11-24~25, 323~333): /notify·/contribute-pr·/aside·/usage·/mcp·/extensions·/debug·/tutorial·/monitors·/pet·/memory·/routing 패널, 수동 뷰포트(PageUp/PageDown), 백그라운드 활동 표시줄을 원본 화면 대조 탐침으로 맞췄다. /agents는 원본이 격리(quarantine)한 명령이라 없는 명령으로 맞췄다. 입력창 앱 동작 키(335: 사고·역할 모델 순환, 사고 블록 숨김과 공급자 요약 생략, 입력 기록 검색, 명령 팔레트, 외부 편집기, Ctrl+Z)도 원본 대조로 맞췄다. 마우스(mouse.enabled: 휠·끌기 선택 복사·여러 번 누름·오버레이 누름, 2026-11-30 mouse_probe 35/35; 복사 주석으로 마크다운 원문·표 칸 탭 잇기·울타리 뺀 코드·코드의 원래 탭·접힌 표 칸 이음 복사, 2026-11-30 mouse_probe 56/56)와 턴 이동(turn_jump_probe 15/15)도 맞췄다. /usage check 실시간 조회는 `d740252`(라이브 사용량 조회: 대화형·ACP)에서 들였다. 남은 TUI 차이: /memory 모델 통합, 픽셀 펫. /extensions 가져오기 마법사는 2026-11-30에 이식했다(extensions_probe 131/131).

## upstream/dev (`0.22.5`, `253a42a859`) 동기화 및 재측정 (2026-12-08)

`Yeachan-Heo/gajae-code` `dev` (`253a42a8593c3b126661ab70f760f98f7d3a91c7`, v0.20.0 대비 +1,472커밋) 전 영역(세션 소유권·컴팩션/하드닝, SDK 제어/브로커, AI 프로바이더·Antigravity ACP·카탈로그, hashline 제거·bash 스필·워크플로/ask·TUI/클립보드)을 1:1 동기화하고 유휴 호스트에서 `gjc-dev` (`0.22.5`, 174 MB)와 동기화 릴리스 `gjcn` (`0.22.5`, 103 MB)을 대조·재측정했다.

- **신규 대조 탐침 6/6 통과 (32/32 항목, 차이 0)**: `session_ownership_probe` 5/5, `edit_no_hashline_probe` 5/5, `providers_dev_probe` 5/5, `agy_acp_probe` 3/3, `sdk_dev_controls_probe` 12/12, `compaction_dev_probe` 2/2.
- **기존 회귀 개선**: `setup` 18/18 (Before 12/18), `edit_mode` 23/23 (Before 실패), `read_summary` 47/47 (Before 33/47 차이), `file_mention` 11/11 (기존 HOME), `tool_details` 144/145 (Before 53/145 차이), `web_search_cli` 21/21, `print_json` 13/14 장면 차이 0 (Before 48 차이). 워크스페이스 테스트 **3,472+ 통과** (+381 vs v0.20 기준선, 회귀 0).
- **헤드리스 (`appclone/bench/after-dev-{orig,gjcn}.json`, 7회 중앙값)**: S1 벽시계 606.9 ms vs 7,224.8 ms (**11.9×**), 시작→첫 요청 563.2 ms vs 6,406.2 ms (**11.4×**), 첫 요청 바이트 51,501 B vs 51,521 B (*#8103 일치 복원*), S2 도구 왕복 7.0 ms vs 246.7 ms (**35.2×**), S3 도구 왕복 6.0 ms vs 84.3 ms (**14.1×**) · 최대 RSS 76.1 MB vs 580.8 MB (**7.6×**) · CPU 0.90 s vs 6.99 s (**7.8×**), S4 벽시계 754.9 ms vs 8,127.3 ms (**10.8×**).
- **TUI (`appclone/bench/tui/after-dev/`, 6시나리오 × 3회 중앙값, 미표시 델타 0)**: 첫 프레임 219.6–291.6 ms vs 4,280.3–7,087.6 ms (**15.9×–24.3×**), `1000ps-x6000-sdk2` 스트림 중 키 p95 17.6 ms (0 miss) vs 987.4 ms (8 miss, **56.1×**) · Δ→표시 p95 83.7 ms vs 7,435.1 ms (**88.8×**) · 최대 공백 50.5 ms vs 6,025.4 ms (**119.3×**) · FPS 42.0 vs 1.3 (**32.3×**) · 최대 RSS 108 MB vs 1,348 MB (**12.5×**). 상세 표는 `appclone/parity.md` 참조.
