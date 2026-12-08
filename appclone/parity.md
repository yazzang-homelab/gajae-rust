# 동등성·속도·안정성 대조 결과

대상: 원본 gjc 0.20.0 릴리스 바이너리 대 `gjcn` 0.1.0(릴리스 빌드, 12,070,440바이트). 호스트 pve3(Xeon E-2124G). 범위는 **print 모드 + openai-completions 프로바이더**뿐이다. 그 밖의 기능은 `features.csv` 참조.

## 판정

헤드리스 코어의 전체 재현은 **미완료**다. 대조한 경로에서는 대부분 같고, 아래 차이가 남아 있다. 기능표 72행 중 검증됨(yes) 5, 부분(partial) 43, 없음(no) 24. must 44행 중 yes 5, partial 36, no 3(2026-11-12 14:00 기준, `features.csv`의 `clone` 열).

## 동등성 (같은 모의 프로바이더, 19회 도구 호출 시나리오)

| 항목 | 결과 |
|---|---|
| 요청 수 | 20 대 20 |
| stdout, 종료 코드 | 같음 |
| 요청 본문 최상위 키 | 같음 |
| assistant 메시지 19개 | 19개 같음 |
| 도구 결과 19개 | 17개 바이트 일치, 2개 다름 |
| 도구 6개(read·bash·edit·find·search·write)의 설명·스키마 | 모두 같음 |
| 시스템 프롬프트 223줄 | 14줄 다름(전부 없는 도구 6개에서 비롯) |
| json 이벤트 종류·최상위 키 | 같음(`agent_end`의 telemetry·coverage 제외) |
| 세션 JSONL | 헤더, 시작 엔트리 3종, 메시지 엔트리 같음. 2종 엔트리 없음 |

남은 차이는 `bugs.md`에 있다.

### 전송 형식별 대조 (2026-11-12, `parity/wire_capture.py`·`wire_compare.py`·`session_compare.py`)

같은 19회 도구 호출 시나리오를 Anthropic Messages와 OpenAI Responses로 돌렸다(생각 끔·켬, 네 묶음). 근거: `parity/out/wire/`.

| 항목 | Anthropic Messages | OpenAI Responses |
|---|---|---|
| POST 요청 수, stdout, 종료 코드 | 20 대 20, 같음, 0 대 0 | 20 대 20, 같음, 0 대 0 |
| 요청 본문 값(시스템·도구·메시지 밖) | 차이 0 | 차이 0 |
| 도구 6개의 이름·설명·스키마 | 같음 | 같음 |
| 시스템 글 | 없는 도구 6개의 인벤토리 줄과 `<tool-discovery>` 구역만 다름 | 같음 |
| 메시지 | 2개 다름(작업 폴더의 `.gjc/_session-<id>/`, 없는 도구 안내 문장) | 같음 |
| 세션 파일의 assistant 메시지 20개 | 같음(`promptPrefix`·시각 제외) | 같음 |
| 헤더 | `user-agent`·`x-stainless-*`·`accept-encoding` 다름 | 같음. 원본은 시작 때 `GET /v1/models`를 한 번 더 보낸다 |

### 도구 결과 넓은 대조 (2026-11-12, `parity/tool_details.py`)

도구 호출의 결과(`content`·`details`·`isError`)를 세션 파일에서 뽑아 견준다. 앞의 19회 시나리오는 좁은 경로만 지나서 아래 차이를 보지 못했다.

| 시점 | 호출 수 | 본문 다름 | `details` 다름 | `isError` 다름 |
|---|---|---|---|---|
| 처음(10:00~11:20) | 90 (read 68, bash 7, search 6, find 5, write 2, edit 1, 없는 도구 1) | 33 | 83 | 0 |
| 고친 뒤(12:35) | 127 (read 68, bash 19, search 24, find 11, write 3, edit 1, 없는 도구 1) | 1 | 0 | 0 |

남은 1개는 없는 도구를 불렀을 때의 안내 문장이다. 원본은 도구 탐색 도구(`search_tool_bm25`)가 있을 때 문장을 덧붙이고, gjcn에는 그 도구가 없다(`bugs.md` B-01).

이 대조가 지나지 않는 곳(미검증): read의 코드 구조 요약·이미지·문서 변환, bash의 내장 셸 문법 차이(gjcn은 시스템 `bash`), search의 전체 일치 2000개 상한, 설정으로 바꾼 한도(모두 원본 기본값 기준). 견주는 값에서 뺀 것은 `tool_details.py`의 정규화 목록(임시 경로, 산출물 id가 아닌 세션 경로, 실행 시간)이다.

### bash 출력 예산·minimizer 대조 (2026-11-24, `parity/bash_budget_probe.py`·`parity/minimizer_probe.py`)

- 출력 예산: `tools.artifactTailBytes`·`artifactHeadBytes`를 명시한 5장면(기본·꼬리·꼬리+머리 가운데 생략·머리만·작은 출력)에서 본문·`details.meta.truncation`·산출물이 원본과 같다(2ec9d0e).
- minimizer(`shellMinimizer` 기본 켜짐): git(status·log·diff·show·branch·stash)·ls·find·make·du·rsync·ps·큰 출력 등 25개 호출이 원본과 같다(e37e725, 원본 2회도 서로 같음). 그 가운데 6개는 minimizer가 글을 실제로 줄여 `[raw output: …]` 꼬리말이 붙는 장면이다.
  - 고친 차이: 원본 bash·ssh는 `artifactPublisher`로 산출물을 `dump` 때 정한다. gjcn은 꼬리 창을 넘는 순간 번호를 잡아, minimizer가 글을 줄여도 쓸모없는 산출물 안내가 붙고 원본 출력 저장의 번호가 밀렸다.
  - 탐침에서 뺀 것: 작업 폴더의 `.gjc/`(세션 상태 폴더). 원본은 첫 도구 호출 전에 상태 파일을 쓰고, gjcn은 상태 쓰기를 뒤 스레드로 미뤄 첫 `git status`에 `.gjc/`가 보이는지가 실행마다 갈린다(3회 중 1회 안 보임). 화면 멈춤을 막으려고 미룬 것이라 그대로 둔다.

### 자동 압축 대조 (2026-11-12, `parity/compaction_probe.py`)

컨텍스트 창 60000토큰짜리 모의 모델(Anthropic Messages)로 응답마다 사용량을 정해 주고, 원본(`gjc-real` 0.20.0)과 gjcn을 같은 시나리오로 돌려 종료 코드·stderr·json 이벤트·보낸 요청·세션 파일을 견준다(observed).

| 시나리오 | 지나는 길 | 결과 |
|---|---|---|
| tiny, tiny-text | 턴 사이 검사에서 압축, 턴 경계에서 자름 | 5항목 같음 |
| split | 턴 가운데를 잘라 턴 앞부분을 요약(요약 요청 하나), 그 뒤에도 사용량이 커서 다음 검사는 건너뛰고 유지보수 실패로 끝남 | 같음 |
| resume, resume-text | 한 프롬프트 안에서 압축한 뒤 사용량이 내려가 끝까지 감(턴 가운데를 잘라 턴 앞부분 요약) | 같음 |
| history | 프롬프트 셋, 줄일 것이 없어 건너뜀 → 유지보수 실패로 실행 종료 → 다음 프롬프트 | 같음 |
| fits | 임계는 넘었지만 줄일 것이 없고 창에는 들어감(그대로 보냄) | 같음 |
| off | `compaction.enabled: false` | 같음 |
| endbig | 실행 끝의 검사, 줄일 것 없음, `Auto-continue skipped` 알림 | 같음 |
| endbig2 | 임계를 넘긴 채 끝난 뒤 다음 프롬프트(프롬프트 앞의 두 검사) | 같음 |
| endcut | 실행 끝의 검사에서 압축 | 같음 |
| endcut2 | 끝에서 압축한 뒤 다음 프롬프트: 프롬프트 앞의 사용량 검사만 건너뛰고, 알림이 사용자 메시지 뒤에 나옴 | 같음 |
| multi | 프롬프트 다섯: 넷째의 턴 사이 검사에서 요약 둘(이력, 턴 앞부분), 다섯째 끝에서 앞선 요약을 이어받는 요약(`<previous-summary>`)과 턴 앞부분 요약 | 요청 14개·세션·stderr 같음. 종료 코드와 이벤트 1줄 다름(U-03) |
| preprompt | 긴 프롬프트가 들어오기 전의 어림 검사에서 압축 | 요청·세션·stderr 같음. 종료 코드와 이벤트 1줄 다름(원본 결함, `bugs.md` U-03) |
| sumfail | 요약 요청이 400으로 실패 | 같음(요청 덤프 내용 포함) |
| turn400 | 에이전트 턴의 요청이 400(Anthropic 오류 JSON)으로 거절 | 같음(요청 덤프 내용 포함) |
| turn400text | 400 본문이 JSON이 아닌 글 | 같음(요청 덤프 내용 포함) |

17개 시나리오, 90항목(시나리오마다 종료 코드·stderr·이벤트·요청·세션, 400 시나리오 셋은 요청 덤프까지) 중 86 같음, 4 다름(preprompt와 multi의 두 항목씩, 모두 U-03). 처음(13개 시나리오, 14:05)에는 65항목 중 61이 같았고, HTTP 오류 문구를 맞춘 뒤(14:20) sumfail의 두 항목이 같아졌다. 이 표의 resume 행은 전에 "`--continue`로 이어받아 다시 압축"이라고 적혀 있었는데 틀린 설명이었다: resume은 한 번의 실행이고, 앞선 요약을 이어받는 길은 multi(14:25 추가)가 처음 지난다. split 행의 "요약 둘"도 틀렸다(요약 요청은 하나였다). 이력 요약과 턴 앞부분 요약이 함께 나가는 것도 multi가 처음이다. 대조 출력은 `parity/out/compaction/compare.txt`, 다시 돌리려면 `python3 parity/compaction_probe.py <출력 폴더> <바이너리> --scenario <이름>`을 양쪽에 돌린 뒤 `--compare <원본 폴더> <재구현 폴더>`.

견주는 값에서 뺀 것: 요청 덤프의 파일 이름(`<시각>-<해시>.json`), 엔트리 id·시각(순서 번호로 바꿈), scope의 `attemptId`(나온 순서로 바꿈), 휘발 컨텍스트의 나무·날짜·시각, 스트리밍 중 이벤트(`message_update`, `tool_execution_update`), `agent_end`의 `telemetry`·`coverage`(B-06), 원본만 쓰는 세션 시작 엔트리(B-05), 요약으로 바뀐 구간의 메시지 본문(원본은 그 구간의 큰 본문을 세션 파일에서 덜어 낸다. 5개 시나리오에서 엔트리 1~3개. gjcn은 원문을 둔다).

이 대조가 지나지 않는 곳(미검증·미구현): 도구 출력 가지치기, 오버플로 오류 뒤의 복구 압축, 실행 가운데 유지보수의 큰 창 모델 올리기, 비상 압축, `handoff` 전략, 압축 뒤 자동 계속(길이 제한으로 끊긴 응답), 프롬프트 앞의 사용량 검사에서 실제로 압축되는 경우의 알림 유무(건너뛴 경우만 관측했다), OpenAI Responses의 원격 압축, 실제 프로바이더의 요약 품질.

#### 자동 인계(`compaction.strategy: handoff`) 대조 (2026-11-27, 같은 탐침)

모의 프로바이더는 `tool_choice: none` 요청을 인계 문서 요청으로 보고 문서를 돌려준다(`handoff_empty`면 빈 응답). 세션 파일은 둘(앞 세션, `parentSession`이 붙은 새 세션)을 이름 순으로 이어 견준다(observed, 원본 `.orig/gjc-0.20.0`).

| 시나리오 | 지나는 길 | 결과 |
|---|---|---|
| handoff | 실행 끝 사용량이 임계를 넘음 → `auto_compaction_start/end {action: handoff}` → `Auto-continue skipped` → `agent_end`, 둘째 프롬프트는 새 세션(나무 없는 휘발 컨텍스트) | 7항목 같음 |
| handoffcont | 길이 제한으로 끊긴 응답이어도 새 세션에는 이어 갈 일이 없어 알림만, print 종결 판정은 `empty_response`(U-03과 같은 이력 길이 결함) | 같음 |
| handoffmid | 턴 사이 검사는 인계하지 않고 실행 끝에서 인계 | 같음 |
| handoffpre | 프롬프트 앞 어림 검사가 그 자리에서 인계(이어 가기·알림 없음), 프롬프트는 새 세션에 들어감 | 같음 |
| handoffempty | 빈 인계 문서 → 시작 이벤트를 다시 내지 않고 맥락 전체 압축(`auto_compaction_end {action: context-full}`) | 같음 |

쉬는 동안의 압축(`compaction.idleEnabled`, 같은 탐침 `HANDOFF_PROBE_IDLE=context-full|handoff`, 임계 1000·대기 60초): 실행이 끝나면(`agent_end`) 입력창이 비었고 맥락(마지막 응답의 `calculatePromptTokens`)이 임계 이상일 때 `idleTimeoutSeconds`(60~3600초로 묶음) 뒤로 예약하고, 새 실행 시작·자동 압축의 시작·끝이 지운다(압축 뒤 다시 잡지 않는다). 시각이 되면 조건을 다시 본 뒤 `reason: "idle"`로 맥락 전체 압축(인계 전략이면 그 자리에서 인계)을 돌린다. `compaction.enabled`는 보지 않고 자동 계속은 없다. 화면: 압축 끝(결과 있음)은 세션으로 대화를 다시 짓고(원본 `rebuildChatFromMessages("reconcile-same-transcript")` — 대화형의 모든 자동 압축에 적용, 요약은 다시 지은 대화의 맨 아래), 입력창 안내 글은 압축 중에 다시 지은 바쁜 문구(`Enter: Steer`)가 다음 실행까지 남는다(원본 `isCompacting`이 참인 채 끝 처리기가 다시 짓는다). 맥락 전체 3/3·인계 3/3(첫 답·발화 뒤·70초 더 기다린 뒤 다시 돌지 않음) 같음.

큰 창 모델로 올리기(`contextPromotion.enabled` + 모델의 `contextPromotionTarget`, `parity/compaction_probe.py` promoteoverflow·promotethreshold·promoteceiling·promotesmall·promoteoff 차이 0): 오버플로 복구는 실패한 응답을 뺀 뒤 압축보다 먼저 올라타 보고, 올라타면 압축 없이 큰 모델로 이어 보낸다(앞 실행의 `agent_end` 없음). 임계 넘김(실행 끝·프롬프트 앞 사용량 검사)은 가지치기 뒤 압축 대신 올라타고 자동 계속도 없다. 세션에는 `model_change`(`role: temporary`)만 적히고 알림·이벤트는 없다. 대상은 `provider/id`가 가용 모델에 있으면 그것, 아니면 같은 공급자의 id이고, 창이 지금보다 커야 하며 자격이 있어야 한다. 올라탄 모델이 기본 임계 천장(300K)에 걸리는 창이면 천장 대신 `창 - effectiveReserveTokens`를 임계로 쓴다(1M 창에서 40만 사용량에도 압축하지 않음). 실행 가운데 유지보수의 올리기는 하지 않는다.

넣지 않은 것: 원본은 프롬프트 앞 사용량 검사(`#checkCompaction(lastAssistant)`)의 인계를 프롬프트 뒤 작업으로 미뤄 막 시작한 실행과 겹쳐 돌린다(관측: 둘째 프롬프트의 `agent_start` 앞에 시작 이벤트, 인계 요청에 새 프롬프트가 실림). 실행 끝 검사가 이미 인계하면 새 세션에 사용량이 없어 걸리지 않으므로 gjcn은 이 검사의 인계를 하지 않는다. 

원본과 다른 점: 새 세션 파일을 쓰지 못하면 gjcn은 경고만 내고 지금 세션을 그대로 둔다(끝 이벤트는 이미 성공으로 나갔다). 원본은 롤백하고 `Auto-compaction failed`를 낸다. 호스트 모드의 자동 인계는 원본과 대조하지 않았다.

대화형 화면(`parity/tui_handoff_probe.py`, tmux 100×30, 글·색): 실행기가 새 세션에 갈아타는 자리에서 화면 포트가 새 세션의 대화로 다시 그리고(`Port::session_replaced`, 원본 handoff 처리기의 `rebuildChatFromMessages("replace-identity")`) `Auto-handoff completed`를 띄운 뒤, 갈아타기를 기다리며 미뤄 둔 자동 계속 알림을 낸다(원본은 그 알림이 `Auto-handoff completed` 줄을 갈아 끼운다). 대화 정체가 바뀐 다음 프레임은 프런티어를 지키지 않고 스크롤백까지 지워 다시 그린다(원본 `#transcriptIdentityReplaced`, gjc-tui에 이식 — `/new`도 같은 길을 탄다). 다시 그리기는 먼저 올린 내 입력 표시(`optimistic`)를 지우지 않으므로, 프롬프트 앞 인계에서는 그 프롬프트가 화면에서 사라지고 뒤이은 `message_start`도 다시 붙이지 않는다(원본과 같다). 기본 모드(실행 끝 인계 두 번) 2/2, `HANDOFF_PROBE_PRE=1`(프롬프트 앞 인계) 2/2 같음. 정규화: 줄 머리 `ESC[49m`, 맨 윗줄 머리의 배경 SGR(상태줄 위 빈 줄 수가 원본 대 원본도 갈려 어느 줄이 맨 위인지가 바뀐다 — 프롬프트 앞 인계에서 원본은 4번 중 3번 빈 줄 둘을 남겼다).

### 세션 이어받기 교차 대조 (2026-11-12 14:25~14:50, `compaction_probe.py --then`)

첫 실행이 만든 세션을 둘째 실행이 `--continue`로 잇는다. 첫 실행과 둘째 실행의 바이너리를 따로 정해 네 조합(원본→원본, 재구현→재구현, 원본→재구현, 재구현→원본)을 돌리고, 원본→원본을 기준으로 나머지 셋의 둘째 실행(종료 코드·stderr·이벤트·보낸 요청)과 세션 파일 전체를 견준다(observed).

| 시나리오 | 세션의 상태 | 재구현→재구현 | 원본→재구현 | 재구현→원본 |
|---|---|---|---|---|
| cross | 도구 호출 둘(읽기, 실패한 bash)과 답, 압축 없음 | 같음 | 같음 | 같음 |
| cross(`--model` 없이 이음) | 위와 같고 둘째 실행이 세션에 적힌 모델을 되살림 | 같음 | 같음 | 같음 |
| crosscut | 첫 실행이 끝에서 압축(원본이 쓴 세션은 요약된 구간의 본문을 덜어 냄) | 같음 | 같음 | 같음 |
| crossbig | 압축 없이 끝 사용량만 큼(프롬프트 앞의 두 검사가 모두 건너뜀) | 같음 | 같음 | 같음 |

12개 조합 72항목 모두 같음. 처음 돌렸을 때는 보낸 요청은 12개 조합 모두 같았고, 재구현이 둘째 실행인 조합에서 세 가지가 달랐다(`bugs.md` B-17, 고침): `--model` 없이 이으면 `No model selected`로 실패, `--model`을 주고 이을 때 원본이 적는 `model_change` 엔트리 없음, 프롬프트 앞 검사 뒤의 `Auto-continue skipped` 알림 없음.

이 대조가 지나지 않는 곳(미검증): `--resume <id>`로 잇기(같은 코드 길이지만 돌리지 않았다), 추론을 지원하는 모델에서 `--thinking`을 주고 잇기(모의 모델이 `reasoning: false`라 원본이 `thinking_level_change`를 적는지 알 수 없다. 이 모델에서는 적지 않았다), 저장된 모델이 레지스트리에 없을 때의 원본 복구 길, 모델 체인이 둘 이상인 세션, 분기(fork)가 있는 세션, 원본의 다른 판이 쓴 세션.

### 고정 원본으로 다시 돌린 압축·이어받기 대조 (2026-11-18, `.orig/gjc-0.20.0`)

대조 원본을 고정 사본으로 바꾼 뒤 위 두 대조를 다시 돌렸다(observed). 시작 때 `configured_model_chain` 두 엔트리와 프롬프트마다의 `custom:workflow-intent-diff`를 구현해, 세션 대조에서 빼던 원본 전용 엔트리(B-05)가 없어졌다: 이제 세션 파일 전체를 견준다.

- 15개 단일 시나리오 중 12개 모두 같음. 이어받기 3개 시나리오 × 3조합(재구현→재구현, 원본→재구현, 재구현→원본) 9개 모두 같음(세션 엔트리 포함).
- preprompt·multi의 종료 코드·이벤트 1줄: 이전과 같은 원본 결함 U-03.
- 원본 쪽 경합 둘(재구현을 바꾸지 않음):
  - endbig2: 고정 사본은 프롬프트 앞 두 검사(모두 건너뜀) 뒤 `agent_start` 앞에 `Auto-continue skipped` 알림을 낸다(3/3). 11-12에 쓴 원본 빌드는 내지 않았고, 같은 꼴의 crossbig(새 프로세스가 이어받음)는 고정 사본도 내지 않는다. 알림은 `#scheduleAutoContinuePrompt`가 건 비동기 작업이 프롬프트 세대가 바뀌기 전에 끝날 때만 나온다(`agent-session.ts` 10240~10275). 재구현은 내지 않는 쪽을 따른다.
  - multi 끝의 요약 둘(이력·턴 앞부분): 원본은 동시에 보낸다. 고정 사본에서는 턴 앞부분(`max_tokens` 8192)이 먼저 도착했고 11-12에는 이력(13107)이 먼저였다. 모의 프로바이더가 도착 차례로 요약 번호를 매기므로 `shortSummary`도 따라 갈린다. 재구현은 이력부터 차례로 보낸다(`maintain.rs` 머리 주석).
- 2026-11-24 다시 봄: endbig2·multi 원본 정답은 11-18에 만든 낡은 것이었다. 같은 고정 사본으로 두 번 새로 돌린 결과는 서로 같았고 gjcn과도 같았다. 정답을 새로 만든 것으로 바꿨다(옛 것은 `/tmp/orig-bak/cp-h3-20261124/`). 위 두 경합 설명은 그때의 관찰로 남긴다.
- 사용자 블록 변환을 원본에 맞췄다(이미지 대조에서 찾음): 공백뿐인 글 블록과 공백뿐인 문자열 메시지는 보내지 않고, 비전이 없는 모델이면 이미지마다가 아니라 끝에 자리표시 글 하나를 단다. OpenAI Responses는 글 블록 → 이미지 → 자리표시 차례로 모은다.

## 속도 (`bench/headless_bench.py`, 중앙값, 원본 5회·gjcn 7회)

| 시나리오 | 원본 벽시계 | gjcn 벽시계 | 원본 시작→첫 요청 | gjcn 시작→첫 요청 | 원본 도구 왕복 | gjcn 도구 왕복 |
|---|---|---|---|---|---|---|
| S1 단일 응답 | 4925 ms | 27 ms | 4378 ms | 23 ms | - | - |
| S2 도구 1회 | 4901 ms | 25 ms | 4348 ms | 17 ms | 108 ms | 0.8 ms |
| S3 도구 8회 | 4269 ms | 62 ms | 3750 ms | 30 ms | 23 ms | 0.9 ms |
| S4 도구 8회, 2만 줄 파일 | 4510 ms | 61 ms | 3749 ms | 27 ms | 54 ms | 1.7 ms |

S3 자원: 최대 RSS 437 MiB 대 9 MiB, CPU user+sys 3.3초 대 0.01초.

**같은 일을 한 것이 아니다.** gjcn은 도구 6개(원본 12개), 첫 요청 본문 40,554바이트(원본 54,510바이트)이고, 원본이 시작 때 하는 모델 디스커버리·확장 로딩·SQLite 초기화·인텐트 분류를 하지 않는다. 이 수치는 "원본 기능 전체를 같은 속도로 낸다"가 아니라 "이 범위의 헤드리스 경로가 이만큼 든다"는 뜻이다. 기능이 늘면 차이는 줄어든다. 측정마다 에이전트 디렉터리가 비어 있어 두 쪽 모두 `lspci`(GPU 캐시)를 한 번씩 실행한다.

시작 명령(15회 중앙값, `bench/baseline-*.json`): `--version` 59.6 ms 대 1.1 ms, `--list-models` 6369.5 ms 대 4.0 ms. `--list-models`도 같은 일이 아니다(원본 266개 + canonical 표, gjcn은 models.yml의 101개).

3 MB 응답(1 KB 델타 3000개, `parity/big_response.py`):

| 모드 | 원본 | gjcn |
|---|---|---|
| text | 124.0초, 최대 RSS 1.27 GB | 0.06초, 24 MB |
| json | 150초 제한 초과(그때까지 0.6 GB 출력) | 14.2초(9.0 GB 출력), 59 MB |

## 안정성 (`parity/stability.py`, 14개 사례)

| 사례 | 원본 종료 코드 | gjcn 종료 코드 | 비고 |
|---|---|---|---|
| 정상 | 0 | 0 | |
| HTTP 400 | 1 | 1 | 문구 같음(요청 덤프 이름만 다름). 2026-11-12 14:20 다시 돌림 |
| 컨텍스트 초과 | 78 | 78 | 문구의 끝 367자 같음(저장한 400자 가운데 덤프 이름 길이만큼 어긋남) |
| 깨진 SSE | 1 | 1 | 오류 문구 다름 |
| 빈 응답 | 1 | 1 | 원본 11.1초(자동 재시도), gjcn 0.02초(재시도 없음) |
| 스트림 도중 끊김 | 0 | 0 | 둘 다 받은 텍스트를 출력하고 성공으로 끝난다 |
| 연결 거부 | 1 | 1 | 15.8초 대 13.9초 |
| 모델 없음 | 1 | 1 | 문구 같음 |
| 없는 @file | 1 | 1 | 문구 같음 |
| 입력 없음(비TTY) | 1 | 1 | 문구 같음 |
| 모르는 플래그 | 2 | 2 | |
| 3 MB 응답 | 120초 제한 초과 | 0 | |
| SIGINT(스트리밍 중) | 0 | 1 | **다름** |
| stdout 닫힘(json) | 0 | 0 | |

13개 사례에서 종료 코드가 같거나 gjcn만 끝까지 마쳤고, 1개(SIGINT)가 다르다. 패닉·멈춤은 없었다. 각 사례는 한 번씩만 돌렸다.

---

## upstream/dev (`0.22.5`, `253a42a859`) 동기화 대조 및 재측정 (2026-12-08)

대상: upstream `Yeachan-Heo/gajae-code` `dev` (`253a42a8593c3b126661ab70f760f98f7d3a91c7`, v0.20.0 대비 +1,472커밋)에서 빌드한 `gjc-dev` (`gjc/0.22.5`, 174 MB) 대 동기화 릴리스 `gjcn` (`gjcn/0.22.5`, 103 MB).

### 1. 신규 `v0.20 -> dev` 대조 탐침 (6/6 통과, 32/32 항목 차이 0)

| 탐침 | 검증 범위 | 결과 |
|---|---|---|
| `parity/session_ownership_probe.py` | `owners-missing`, `protocol-newer`, `protocol-unreadable`, `config-mode`, `held-resume-refusal` (`error: session <id8> is open for writing in a gjc -p run ...`) | **5/5** |
| `parity/edit_no_hashline_probe.py` | `hashline-removed-minimax`, `config-rejects-hashline`, `bash-retention-meta`, `keenable-cli`, `mcp-config-symlink` | **5/5** |
| `parity/providers_dev_probe.py` | `setup-presets` (18종), `catalog-models` (Fable 5.2 / GPT-6.2 Astra+Sol / Gemini 4 Carbon / Google OAuth 제거), `fable-wire-restrictions`, `stale-credential-pin`, `codex-workspace-accounts` | **5/5** |
| `parity/agy_acp_probe.py` | `cold-text-turn`, `bridge-tool-yield` (Inverted MCP Tool-Yield ACP Bridge), `agent-mode` | **3/3** |
| `parity/sdk_dev_controls_probe.py` | `ownerSessionClose: 1`, `session.revise`, `body`→`invalid_input`, `client_ping_pong`+`pong`, Q18 108/108 non-MCP + 17/17 `secureLocalOperations` (`auth.login`, `btw.open`, `session.close ifIdle`) | **12/12** |
| `parity/compaction_dev_probe.py` | `legacy-thinking-scrub` (#8253), `gemini-header-runaway` (#7926) | **2/2** |

### 2. 기존 대조 회귀 스위트 (Before v0.20 → After 0.22.5 개선)

- `setup`: **18/18** *(Before 12/18)* | `edit_mode`: **23/23 (차이 0)** *(Before 실패)* | `read_summary`: **47/47 (차이 0)** *(Before 33/47 차이)* | `file_mention`: **11/11 (기존 HOME, 차이 0)** *(Before 9 차이)* | `tool_details`: **144/145 (details 0, isError 0, webp-vs-jpeg 1)** *(Before 53/145 차이)* | `web_search_cli`: **21/21** *(Before 20/21)* | `print_json`: **13/14 장면 차이 0** *(Before 48 차이)*.
- 기존 완전 일치 유지: `broker` (예기치 않은 차이 0), `notify_cli` 27/27, `subcmd_config_session` 0, `migrate` 15/15, `compaction_tiny` · `compaction_handoff`, `import_session`, `list_models` 107/107, `local_provider` 44/44, `anthropic_replay` 7/7, `codex_error` 13/13, `reasoning_summary` 9/9, `cost` 20/20, `responses_tools_wire` 13/13, `service_tier_wire` 18/18, `remote_compaction` 24/24, `bash_budget` 0, `todo` 24/24, `malformed_breaker` 4/4, `mode_disposition`.
- Rust 워크스페이스 단위·통합 테스트: **3,472+ 통과** (v0.20 기준선 3,091 대비 +381, 회귀 0; 남은 10건은 기존 호스트/픽스처 제약: `sqlite3` CLI 부재 2, `/root/tmp/` 3, gitignore 픽스처 5).
- 비차단 환경 참고 2건: (1) `di_ask`에서 릴리스 `gjcn`이 `bash` 쓰기를 ~10ms 만에 끝내 `250ms` `SETTLE` 타이머 이전에 완료되어 `applied_revision`이 1 대 2로 갈림(스키마·줄 수 1139·ask 거절은 100% 일치); (2) 존재하지 않는 `HOME`에서는 `gjc-dev`가 Bun 부트스트랩 중 `$HOME/.gjc/natives`를 먼저 만드는 반면 `gjcn`은 네이티브 추출을 하지 않음(기존 `HOME`에서 `file_mention` 11/11 일치).

### 3. 헤드리스 재측정 (`appclone/bench/{before,after}-dev-{orig,gjcn}.json`, 유휴 호스트, 7회 중앙값)

| 시나리오 | 항목 | `gjc-dev` 0.22.5 | `gjcn` v0.20 (Before) | **`gjcn` 0.22.5 (After)** | **`gjc-dev ÷ gjcn`** |
|---|---|---:|---:|---:|---:|
| **S1 단일 응답** | 벽시계 | 7,224.8 ms | 614.1 ms | **606.9 ms** | **11.9×** |
| | 시작→첫 요청 | 6,406.2 ms | 571.6 ms | **563.2 ms** | **11.4×** |
| | 첫 요청 바이트 | 51,521 B | 54,517 B | **51,501 B** | *#8103 일치 복원* |
| **S2 도구 1회** | 벽시계 | 7,676.5 ms | 625.4 ms | **635.1 ms** | **12.1×** |
| | 도구 왕복 | 246.7 ms | 6.8 ms | **7.0 ms** | **35.2×** |
| **S3 도구 8회** | 벽시계 | 7,726.7 ms | 732.3 ms | **752.1 ms** | **10.3×** |
| | 도구 왕복 | 84.3 ms | 6.4 ms | **6.0 ms** | **14.1×** |
| | 최대 RSS | 580.8 MB | 72.8 MB | **76.1 MB** | **7.6×** |
| | 총 CPU | 6.99 s | 0.41 s | **0.90 s** | **7.8×** |
| **S4 도구 8회·2만 줄** | 벽시계 | 8,127.3 ms | 785.4 ms | **754.9 ms** | **10.8×** |
| | 도구 왕복 | 145.4 ms | 11.4 ms | **9.8 ms** | **14.8×** |

### 4. TUI 재측정 (`appclone/bench/tui/{before,after}-dev/`, 유휴 호스트, 3회 중앙값, 미표시 델타 0)

| 시나리오 | 항목 | `gjc-dev` 0.22.5 | `gjcn` v0.20 (Before) | **`gjcn` 0.22.5 (After)** | **`gjc-dev ÷ gjcn`** |
|---|---|---:|---:|---:|---:|
| **`20ps-x200`** | 첫 프레임 / Δ→표시 p95 | 4,280.3 / 158.7 ms | 453.4 / 90.2 ms | **269.6 / 70.5 ms** | **15.9× / 2.3×** |
| | CPU (1코어) / RSS | 49% / 467 MB | 24% / 95 MB | **18% / 96 MB** | **2.7× / 4.9×** |
| **`50ps-x400`** | 첫 프레임 / Δ→표시 p95 | 5,185.5 / 320.3 ms | 541.2 / 90.2 ms | **278.0 / 75.1 ms** | **18.7× / 4.3×** |
| | CPU / RSS | 67% / 477 MB | 25% / 92 MB | **20% / 99 MB** | **3.4× / 4.8×** |
| **`500ps-x2000`** | 첫 프레임 / Δ→표시 p95 | 4,667.2 / 603.2 ms | 585.2 / 105.6 ms | **219.6 / 81.5 ms** | **21.3× / 7.4×** |
| | CPU / RSS | 149% / 536 MB | 49% / 91 MB | **36% / 96 MB** | **4.1× / 5.6×** |
| **`1000ps-x6000`** | 첫 프레임 / 스트림 키 p95 | 7,087.6 / 1,237.0 ms (4 miss) | 330.6 / 40.3 ms (0) | **291.6 / 21.8 ms (0 miss)** | **24.3× / 56.7×** |
| | Δ→표시 p95 / 최대 공백 | 3,794.7 / 3,113.9 ms | 100.2 / 99 ms | **82.8 / 50.5 ms** | **45.8× / 61.7×** |
| | FPS / CPU / RSS | 6.3 / 183% / 910 MB | 53.3 / 68% / 91 MB | **42.7 / 54% / 94 MB** | **6.8× / 3.4× / 9.7×** |
| **`500ps-x2000-sdk2`** | 첫 프레임 / Δ→표시 p95 | 4,723.0 / 966.0 ms | 361.3 / 106.5 ms | **249.3 / 80.7 ms** | **18.9× / 12.0×** |
| | 스트림 키 p95 / CPU / RSS | 33.5 ms / 161% / 561 MB | — / 70% / 92 MB | **10.8 ms / 42% / 101 MB** | **3.1× / 3.8× / 5.6×** |
| **`1000ps-x6000-sdk2`** | 첫 프레임 / 스트림 키 p95 | 4,645.3 / 987.4 ms (8 miss) | 288.6 / 29.6 ms (0) | **258.6 / 17.6 ms (0 miss)** | **18.0× / 56.1×** |
| | Δ→표시 p95 / 최대 공백 | 7,435.1 / 6,025.4 ms | 302.9 / 91 ms | **83.7 / 50.5 ms** | **88.8× / 119.3×** |
| | FPS / CPU / RSS | 1.3 / 236% / 1,348 MB | 55.0 / 145% / 106 MB | **42.0 / 113% / 108 MB** | **32.3× / 2.1× / 12.5×** |
