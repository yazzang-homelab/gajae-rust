# 07. SDK bus 조사 계약 (텔레그램·디스코드 데몬, 알림 서비스)

- 조사 대상: `packages/coding-agent/src/sdk/bus/` 전체(57,239줄 중 아래 표의 파일을 직접 읽음), `packages/coding-agent/src/sdk/notification-setup.ts`, `packages/coding-agent/src/cli/notify-cli.ts` (upstream 0.20.0, 읽기 전용).
- 근거 표기: `파일:줄`. 약어 — `B` = `packages/coding-agent/src/sdk/bus`, `tg` = `B/telegram-daemon.ts`, `dc` = `B/discord-daemon.ts`, `dl` = `B/discord-live-provider.ts`, `idx` = `B/index.ts`, `ccc` = `B/chat-daemon-control.ts`, `ccli` = `B/chat-daemon-cli.ts`, `crt` = `B/chat-daemon-runtime.ts`, `tcli` = `B/telegram-daemon-cli.ts`, `ns` = `B/notification-service.ts`, `cfg` = `B/config.ts`.
- 표시: **[O]** 소스에서 직접 확인, **[I]** 추정(근거 줄은 추정의 출발점), **[U]** 미확인.
- 한 가지 주의: 디렉터리에 Slack(`slack-daemon.ts` 3562줄 등)도 있다. 질문 범위는 텔레그램·디스코드이나, 중복 구현 분석에서 Slack을 함께 센다.

## 1. 범위와 읽은 파일

| 파일 | 줄 수 | 읽은 범위 | 역할 |
|---|---|---|---|
| `B/telegram-daemon.ts` | 13197 | 1-163, 355-780, 925-1060, 3102-3293, 3559-4048, 4299-4423, 4515-4703, 5147-5560, 6283-6403, 8829-9072, 9073-9640(발췌), 9963-10069, 10180-10203, 11014-11113, 12144-12203, 12599-13197 + 함수 목록 전체 | 텔레그램 데몬 전부(소유권·스폰·폴러·큐·토픽·ask·첨부) |
| `B/index.ts` | 11344 | 1-123, 1661-1763, 4533-4800, 9640-9723, 11140-11344 + 함수 목록 | **세션 프로세스 안에서** 도는 알림 확장(루프백 WS 서버, 프레임 생성). 이진 판정이라 `grep -a`·줄 범위로 읽음 |
| `B/discord-daemon.ts` | 2824 | 25-60, 207-260(목록), 718-772, 2139-2363 + 메서드 목록 | 디스코드 스레드·효과 저널·인바운드 |
| `B/discord-live-provider.ts` | 763 | 1-30, 60-130, 318-660 | 디스코드 REST+게이트웨이 |
| `B/notification-service.ts` | 2080 | 1-83, 1167-1333 + 함수 목록 | 상태·헬스·테스트·복구(이벤트 라우팅 아님) |
| `B/topic-registry.ts` | 1634 | 1-60 + export 목록 | 세션↔포럼 토픽 레코드 |
| `B/chat-daemon-control.ts` | 1481 | 386-402, 569-595, 825-860, 1009-1060 + 목록 | 디스코드/슬랙 데몬 소유권·스폰 |
| `B/chat-daemon-runtime.ts` | 971 | 1-203, 353-475, 목록 | 디스코드/슬랙 공용 런타임 |
| `B/chat-daemon-command-channel.ts` | 921 | 상수·목록 | 데몬 안에서 실행해야 하는 운영자 명령의 파일 기반 요청/응답 |
| `B/chat-daemon-cli.ts` | 394 | 전체 | 디스코드/슬랙 데몬 프로세스 진입점 |
| `B/telegram-daemon-cli.ts` | 653 | 307-653(발췌) | 텔레그램 데몬 프로세스 진입점·워치독 |
| `B/config.ts` | 850 | 1-330(발췌), 680-850 | 설정 파싱·활성 판정·환경 변수 |
| `B/rate-limit-pool.ts` | 284 | 전체 | 호스트 공용 토큰 버킷·레인 |
| `B/daemon-paths.ts`, `managed-daemon.ts`, `daemon-internal-cli-args.ts`, `chat-adapters.ts`, `telegram-reference.ts`(320-376 외), `chat-effect-journal.ts`(1-80), `discord-conversation.ts`, `rich-draft.ts`/`rich-render.ts`(grep), `notification-orchestration.ts`(목록), `telegram-setup.ts`(발췌) | 각 20~930 | 위 | 경로·공용 추상·어댑터·콜백 별칭·저널 |
| `cli/notify-cli.ts` | 993 | 125-333 + 목록·grep | `gjc notify` 서브커맨드 |
| `sdk/notification-setup.ts` | 1151 | 목록만 | TUI/ACP `/notify` 편집기 어댑터 [U: 본문 미독] |

읽지 않은 것: `slack-*`, `reconciliation-store.ts`·`kind-aware-reconciliation.ts`, `prompt-reconciliation.ts`, `telegram-daemon-control.ts`·`telegram-daemon-orphan-reap.ts`·`telegram-adoption-intent.ts` 본문, `index.ts`의 `PresentationArbiter`(666-1260)·`sdkControlSurface`(2713-4148)·`EphemeralTurnHost`(4222-4504) 본문, `html-format.ts`.

## 2. 구조

### 2.1 프로세스 모델 (요약표)

| 구성요소 | 프로세스 | 띄우는 쪽 | 감시하는 쪽 | 근거 |
|---|---|---|---|---|
| 알림 확장 + 세션별 루프백 WS 서버 | **세션(에이전트) 프로세스 내부**. WS 서버는 Rust N-API `NotificationServer` | 세션 시작 | 세션 자신 | `idx:5259` `new NotificationServer(id, token, endpointStateRoot, true)`, `idx:3-5` 주석 [O] |
| 텔레그램 데몬 | **별도 분리(detached) 프로세스**, 호스트당 1개(에이전트 디렉터리·토큰·채팅 단위) | 세션이 `ensureTelegramDaemonRunningDetailed`로 지연 기동 (`tg:3662`), `gjc notify setup`도 기동 | ① 데몬 자신의 5초 하트비트·워치독(`tcli:131-132,574`), ② 다음 `ensure` 호출자가 신선도·소유 튜플로 판정 후 재기동/회수(`tg:3282-3660`), ③ 60초 주기 고아 데몬 정리(`tg:418`) | [O] |
| 디스코드 데몬 / 슬랙 데몬 | **각각 별도 detached 프로세스**. 진입 `gjc daemon discord-internal`, 런타임은 한 클래스 `ChatDaemonRuntime`를 공유 | 세션이 `ensureDiscordDaemon`/`ensureSlackDaemon` (`idx:4533-4541`, `ccc:1019-1031`) | 데몬 5초 하트비트(`ccli` interval 5_000), `transportHealthy`를 상태 파일에 게시(`ccc:1417`), 설정 비활성 2회 연속 시 자진 종료(`ccli` `DISABLED_READS_BEFORE_RETIRE=2`) | [O] |
| 스폰 방식 | 자기 실행 파일을 `notify daemon-internal --owner-id --agent-dir`(텔레그램) / `daemon <kind>-internal`(챗)로 재실행, `detached:true`, stdout·stderr를 `notifications/daemon.log`에 append | — | — | `tg:3158-3190,3245-3252,3102-3123`, `ccc:570-590` [O] |
| 자동 재기동(상시 감독자) | **없음**. 세션 시작·구성 변경 때만 ensure가 호출됨 | — | — | `idx:4803`(kickDaemonOwnership) 호출처 9654, 10062, 10175, 10199뿐 [O: 호출처 grep] / 죽은 데몬이 방치되는 결론은 [I] |

토큰 전달: 데몬 argv에 토큰 없음. 데몬이 기동 후 `<agentDir>/config.yml`을 직접 읽는다 (`cfg:504-505`, `tcli:318`, `ccli` `loadConfig`) [O].

### 2.2 세션 ↔ 데몬 통신

- 데몬은 `SessionRouter`(observer 모드)로 각 세션의 WS에 **클라이언트로 붙는다**. 세션이 서버, 데몬이 구독자 (`tg:5278` `new SessionRouter({observer:true, deps:{onNotificationSubscription…}})`, `tg:5369-5412` `#onAttachment`) [O]. 라우터 자체는 `sdk/router` 조사 문서 소관 [U].
- 연결 직후 데몬이 `hello`(프로토콜·capability 목록) → `event_replay{sinceGeneration, sinceSeq}`를 보낸다 (`tg:5431-5468`). 재생 기준점은 토픽 레코드의 `replayGeneration/replaySeq`(`B/topic-registry.ts:29-80`), 이 값으로 데몬 재시작 후에도 이어받기 [O].
- 프레임마다 `publicationId = ${sessionId}:${generation}:${seq}` (`tg:439-448`)를 만들어 영속 영수증(`#deliveredPublications` 등, 상한 4096: `tg:433-434`)으로 중복 전송을 막는다 [O].
- 데몬 → 세션 방향: `reply`(ask 응답), `user_message`(토픽 안 메시지), `config_command`, `control_command`, `event_replay`, `ephemeral_turn`(/btw) 프레임을 같은 구독으로 전송 (`tg:12716-12886`) [O].
- 디스코드: `ChatDaemonRuntime`이 `SessionRouter`에서 `attachment(sessionId, generation)`을 받아 `attachment.send(...)`로 보낸다 (`crt:353-400` 주입, `dc:1098-1101`) [O].

### 2.3 세션 쪽 프레임 생성 (index.ts)

| 항목 | 값 | 근거 |
|---|---|---|
| 활성 판정(환경 변수) | `GJC_NOTIFICATIONS=1` 또는 `GJC_NOTIFICATIONS_TOKEN` 존재(신뢰된 출처만, repo `.env` 불가) | `idx:1695-1704`, `cfg:694-698` [O] |
| 토큰 | `GJC_NOTIFICATIONS_TOKEN`은 활성화 플래그일 뿐, 엔드포인트 인증값은 매번 `crypto.randomBytes(24)` | `idx:1742-1746` [O] |
| 라이브 스트림 간격 | `max(200, GJC_NOTIFICATIONS_STREAM_INTERVAL_MS || 500)` ms | `idx:1706-1708`, 적용 `idx:11208` [O] |
| 라이브 프레임 조건 | `verbosity==="verbose"` **그리고** stream 켜짐 **그리고** redact 꺼짐. 기본 `lean`이면 라이브는 보내지 않고 turn 종료 후 최종 답만 | `idx:11195-11225`(message_update), `idx:1688`(기본값 `verbosity:"lean"`) [O] |
| 라이브 텍스트 상한 | 3500자 | `idx:11213` [O] |
| 최종 텍스트 상한 | 기본 40,000자, `GJC_NOTIFICATIONS_TURN_MAX`로 [280, 40000] 클램프 | `idx:1719-1723` [O] |
| 이미지 | `message_end`의 이미지를 `image_attachment` 프레임(base64)으로 푸시, redact 시 억제 | `idx:11262-11280` [O] |
| idle/ask | `turn_end`→`action_needed`(kind idle), ask는 `AskAnswerSource` 등록으로 로컬 UI와 경쟁(먼저 온 답이 승) | `idx:8-14` [O] |
| 완료 알림 끄기 | `GJC_NOTIFY=off|0|false` | `cfg:721-724` [O] |

### 2.4 텔레그램

| 항목 | 내용 | 근거 |
|---|---|---|
| 수신 방식 | **롱폴링 `getUpdates`만**. `timeout:25`, `allowed_updates:["message","callback_query"]`. 웹훅(`setWebhook`) 코드는 `telegram-daemon.ts`에 없음(문자열 검색 0건) | `tg:3959-3962` [O] |
| 폴 루프 | 폴 1회 → `sleep(10ms)` 반복. 루프 맨 위에서 소유권 하트비트·제어 중지 확인 | `tg:13064,13080` [O] |
| 업데이트 처리 | 한 배치 안에서 **업데이트를 직렬 `await`**로 처리 후 다음 `getUpdates` | `tg:3993-4012` [O] |
| offset | 메모리에만 있음(`#offset=0`), 재시작 시 0부터. 중복은 `telegram-seen-updates.json`(상한 1000)로 거름 | `tg:3936-3937`, `tg:407,6317-6400` [O] |
| 409 충돌 | 지터 백오프 1s→×1.5~2.0, 최대 10s | `tg:3973-3977`, `tg:3920-3933` [O] |
| 세션·토픽 대응 | 세션마다 **포럼 토픽 1개** (`createForumTopic` → `message_thread_id`). 토픽 레코드(상태·이름·replay 커서·권한 epoch)는 `notifications/telegram-topics.json`에 **파일 락 + 세대(CAS)** 로 영속 | `tg:8000-8090`, `tg:934-1050`, `tcli:343-350` [O] |
| 토픽 없을 때 | 비공개 채팅 + Threaded Mode 거부일 때만 "평면(flat)" 전달, 그 외는 fail-closed | `tg:11030-11040`, `tg:9782` 주석 [O] |
| 사용자가 만든 토픽 | 채택(adoption) 선택 UI(최근 폴더 버튼 `p:`)와 직접 경로 입력 | `tg:11492-12083` 목록 [O], 세부 [U] |
| 권한 판정 | **채팅 ID 일치만** 확인(`updateChatId === pairedChatId`). 발신자 `from.id` 검사 코드는 찾지 못함 | `B/telegram-reference.ts:355-357` [O] / 그룹 채팅이면 모든 멤버가 응답 가능 [I] (비공개 채팅 가드는 `tg:9931`, `tg:12193`) |
| 스트리밍 편집 | 레인 `live`의 편집형(`editable`) 프레임을 `(sessionId, coalesceKey)`로 합쳐(최신만 남김) 1초 플러시 타이머가 `editMessageText`. 최종 프레임이 오면 같은 메시지를 최종 텍스트로 편집, "not modified"는 성공 처리, 편집 실패면 새 메시지로 재전송 | `tg:9964-9973`, `B/rate-limit-pool.ts:128-148`, `tg:9514-9560` [O] |
| 속도 제한 | 호스트 전체 **단일 토큰 버킷**(용량 20, 초당 1), 레인 `ask>finalized>live>idle`, 레인 안 세션 라운드로빈. 플러시는 `flushChain`으로 직렬 | `B/rate-limit-pool.ts:97-100,205-215`, `tg:9073-9078` [O] |
| 429 처리 | `retry_after`(없으면 30초, 1~3600초 클램프)만큼 **봇 전체** 쿨다운, 쿨다운 동안 getUpdates 제외 모든 호출을 억제(재시도 가능 표시)하고 항목을 풀에 재투입 | `tg:4349-4353`, `tg:5166-5182`, `tg:9599-9640` [O] |
| 긴 최종 텍스트 | `splitTelegramHtml`로 분할, 첫 조각만 현재 토큰으로 보내고 나머지는 **새 풀 항목**(토큰 1개씩)으로 재투입 | `tg:9434,9497` 및 이어지는 재투입 루프(9500-9580 부근) [O] |
| 리치/드래프트 | `sendRichMessage`(기본 on), 초안 `sendRichMessageDraft`(기본 off, 1.5초 디바운스), 30초 AbortSignal은 리치 호출에만 | `B/rich-render.ts:73`, `B/rich-draft.ts:15,98`, `tg:9475-9483` [O] |
| 입력 중 표시 | 바쁜 세션마다 4초 주기 `sendChatAction` 계열(풀 **밖**) | `tg:10180-10184`, `tg:10098` [O] |
| 이미지 송신 | 세션이 준 base64 → multipart `sendPhoto`/`sendDocument`, 비호환 형식은 리사이즈·재인코딩(10MiB, 변 10000px, 종횡비 20) 후 실패 시 문서로 | `tg:3764-3835`, `tg:473-500` [O] |
| 파일·이미지 수신 | `getFile` → `/file/bot<token>/…` 다운로드(60초·20MiB, 세션당 20개·50MiB). 이미지는 base64로 세션에 인라인, 그 외는 `os.tmpdir()/gjc-telegram-*`(0700) 하위 0600 파일로 저장하고 경로 문구를 텍스트에 덧붙임. 세션별 직렬 체인 | `tg:8835-8900`, `tg:8921-8940`, `tg:8970-9060` [O] |
| ask 버튼 | `action_needed(kind ask)` → 옵션마다 `callback_data` = `b1_<18바이트 랜덤 base64url>`(≤64B) 별칭 발급, 별칭→(세션, 액션, 답)은 `telegram-callback-aliases.json`에 내구 저장. 별칭은 렌더한 소켓 lease·토픽 권한·대기 중 ask 객체에 묶임 | `tg:11015-11110`, `B/telegram-reference.ts:110-125` [O] |
| 버튼 응답 | 콜백 도착 → 별칭 소비를 **먼저 디스크에 영속**(실패 시 복구) → 권한 재검증 → 세션에 `{type:"reply",id,answer}` 전송 → `answerCallbackQuery`. 일반 텍스트는 대기 ask가 있으면 자유 입력 답으로 취급 | `tg:12790-12893`, `tg:12700-12745` [O] |
| 부가 기능 | `/btw` 곁질문(대기 256, TTL 300초, 4096자), `/model` 선택 버튼(`m:`, TTL 10분), `/session_*` 수명주기 명령, `/rich`·`/verbose`·`/lean`·`/redact` 토글, 반응 이모지 👀(수신)→✅(소비) | `tg:411-416`, `tg:12899-12925`, `tg:396-401` [O] |

### 2.5 디스코드

| 항목 | 내용 | 근거 |
|---|---|---|
| 연결 | 자체 구현 게이트웨이 클라이언트: `GET /gateway/bot` → `wss://…/?v=10&encoding=json`, op10 HELLO에서 하트비트 시작 후 IDENTIFY(op2)/RESUME(op6). 인텐트 `1+512+32768`(GUILDS, GUILD_MESSAGES, MESSAGE_CONTENT) | `dl:12,336-350,370-380,417-424,470-485` [O] |
| 재접속 | 닫힘마다 **고정 250ms** 후 재접속(지수 백오프·지터 없음), op9 불가 재개면 1초, `resume_gateway_url` 사용. 하트비트 ACK 누락 시 4000으로 닫고 재접속. 종료 코드 4004/4010~4014는 재접속 안 함(`gatewayError` 고정) | `dl:498-512`, `dl:482-496`, `dl:16-17,381-392` [O] |
| 채널·스레드 | 구성한 `parentChannelId` 아래에 **세션마다 공개 스레드 1개**. 스레드 생성은 부모 채널에 nonce 마커 시작 메시지를 올리고 거기서 스레드 생성(`auto_archive 1440`), 마커로 중복 생성 탐지. 대응표는 `conversations.json`(식별자만), 아카이브·재개·종료 수명주기를 효과로 구동 | `dl:128-150`, `B/discord-conversation.ts:16-60`, `dc:1553-1743` 목록 [O] |
| 신뢰성 | 모든 외부 효과를 `ChatEffectJournal`(`effects.json`)에 `pending→leased→dispatching→accepted/uncertain→terminal`로 기록, 리스 갱신(1/3 주기), 재시작 시 `findMessageByNonce`(최근 100개 조회)로 이미 보냈는지 재조정 | `dc:2139-2265,2280-2300`, `B/chat-effect-journal.ts:15-40`, `dl:271-275` [O] |
| 속도 제한 | REST 429만 처리: `retry_after`만큼 대기, **최대 2회 재시도**, 요청당 **전체 5초 마감**. 헤더 기반 버킷 추적 없음, 자체 토큰 버킷 없음(텔레그램의 `RateLimitPool`은 디스코드에 연결 안 됨) | `dl:13-14,600-615`, `grep RateLimitPool` → `managed-daemon.ts`·`tg`뿐 [O] |
| 메시지 형식 | 프레임 본문 1800자에서 **잘라냄**(분할 없음), 2000자 한도 처리 코드는 못 찾음. 편집(스트리밍) 없음, 이미지·파일 처리 없음(관련 코드 0건) | `B/chat-adapters.ts:52-60`, `dc` 전체 grep [O] |
| 발행 필터 | lean: **최종 답(`finalAnswer`)과 action_needed만** 게시. verbose: 라이브 제외 모두 | `crt:114-117` [O] |
| ask 응답 | `action_needed` → 셀렉트 메뉴 컴포넌트(옵션 25개, 라벨 100자) + customId(세대·액션·nonce) → `INTERACTION_CREATE` → 내구 수신 영수증 → `attachment.send(reply)` | `dc:2786-2815,2763-2771,737-745` [O] |
| 인바운드 권한 | `authorizedUserId(s)` 허용 목록을 **이벤트마다 `config.yml`을 읽어** 판정. 이 키는 `NotificationSettingsSnapshot`·`gjc notify setup` 플래그 어디에도 없음 | `dc:39-52,761-770`, `cfg:101-120`, `notify-cli.ts:154-170` [O] → 설정 없으면 인바운드 전부 거부 [I] |

### 2.6 알림 서비스·설정·CLI (이벤트가 가는 길)

```
세션(index.ts) --WS 프레임--> [텔레그램 데몬] --Bot API--> 토픽
   turn_stream(live/finalized)/action_needed/identity_header/image_attachment/...
세션(index.ts) --WS 프레임--> [디스코드(또는 슬랙) 데몬] --REST--> 스레드
사용자 --(텔레그램 업데이트 / 디스코드 게이트웨이)--> 데몬 --WS reply/user_message--> 세션
```

- `ns`(notification-service)는 **상태·헬스·테스트·복구 전용**이다. `sendNotificationTest`가 텔레그램은 `fetch .../sendMessage` 직접 호출, 디스코드·슬랙은 어댑터 `sendOneShotTest` (`ns:1167-1330`) [O]. 실사용 이벤트 경로는 위 도표(index.ts → 데몬).
- 활성 판정 우선순위: `GJC_NOTIFICATIONS=0` 하드 끔 > 세션 로컬 끔 > `=1`/`TOKEN` > `sessionScope=primary`인 GJC 스폰 자식 제외 > 설정에 유효 provider 존재 (`cfg:690-705`) [O].
- 스트림 정책: `GJC_NOTIFICATIONS_STREAM` `1`/`0|off|false` > 설정 `streaming.enabled` && 텔레그램 유효 && 비활성 마커 없음 (`cfg:708-721`) [O].
- `gjc notify`: `setup [telegram|discord|slack]`, `status`, `health [--provider --probe]`, `test [--provider --message]`, `recovery [--force-daemon-lock]`, `bind-thread`, `activate-thread`, `daemon-internal` (`notify-cli.ts:125-288`) [O].
- `sdk/notification-setup.ts`: TUI/ACP `/notify` 편집기용 의존성 묶음(`createNotificationsEditorOperations`, 125행) [O: 목록만]. 본문 동작 [U].

## 3. 외부 계약

### 3.1 파일 (`<agentDir>/notifications/` 기준, `B/daemon-paths.ts:35-50`)

| 파일 | 내용 | 비고 |
|---|---|---|
| `telegram-daemon.lock` / `.ownership` / `.state.json` / `.heartbeat.json` / `.roots.json` / `.steal` | 소유권·하트비트·루트 | 하트비트 TTL 20초(`daemon-paths.ts:9`), 갱신 5초(`tg:295`) |
| `telegram-daemon-owners/<id>.json`, `telegram-daemon.recovery.json`, `telegram-daemon.diagnostics.json` | 고아 정리 마커·영수증·진단 | |
| `telegram-callback-aliases.json` | 버튼 별칭 → (세션, 액션, 답) | 소비 시 `fsync` 내구 쓰기(`tg:6298-6315`) |
| `telegram-seen-updates.json` | 최근 update_id 1000개 | fsync 없는 원자 쓰기(`tg:6333-6340`) |
| `telegram-topics.json` | 토픽 레지스트리(v2, `registryGeneration` CAS) | 파일 락 staleMs 10s(`tg:978-1004`) |
| `daemon.log` | 데몬 stdout/stderr | append, 회전 코드 못 찾음(`tg:3251`) [I] |
| `discord/…`, `slack/…` (`ccc:386-400` `CHAT_DAEMON_DIRECTORY/<kind>/`) | `state`, `control`, `owner lock`, 명령 채널 `*.request.json`/`*.response.json`(TTL 30s, 보존 60s, 폴 25ms) | `B/chat-daemon-command-channel.ts:45-60` |
| `…/<kind>/conversations.json`, `effects.json` | 디스코드 대응표·효과 저널(전체 문서 재기록, 터미널 128개 압축) | `B/conversation-store.ts:379-387`, `B/chat-effect-journal.ts:12-14` |
| `<agentDir>/config.yml` | 토큰·설정 **평문** 저장 | `cfg:505`; 파일 권한 [U] |

### 3.2 설정 키 (`config.yml`)

`notifications.enabled`(전역 마스터), `notifications.telegram.{enabled,botToken,chatId,activation,sound(all|important|none),btw.enabled,rich.enabled,richDraft.enabled,toolActivity.enabled,streaming.enabled,topics.nameTemplate}`, `notifications.discord.{enabled,botToken,applicationId,guildId,parentChannelId}`, `notifications.slack.{enabled,botToken,appToken,workspaceId,channelId,authorizedUserId}`, 루트 `redact`·`verbosity(lean|verbose)`·`sessionScope(all|primary)`·`idleTimeoutMs`(기본 60000), `notifications.daemon`(내용 [U]) — `cfg:101-135,330-440`, 기본값 `idx:1678-1699`. 텔레그램 필수: `botToken`+`chatId`; 디스코드 필수 4개; 슬랙 필수 4개(`cfg` `addMissingRequiredProviderIssues`) [O]. 디스코드 `authorizedUserId(s)`는 스키마 밖 키(§2.5).

### 3.3 환경 변수

| 이름 | 효과 | 근거 |
|---|---|---|
| `GJC_NOTIFICATIONS` | `1` 활성, `0` 하드 끔 | `cfg:694-696` |
| `GJC_NOTIFICATIONS_TOKEN` | 존재하면 활성(값은 인증에 안 씀) | `cfg:697`, `idx:1742` |
| `GJC_NOTIFICATIONS_STREAM` | 스트림 강제 on/off | `cfg:711-715` |
| `GJC_NOTIFICATIONS_STREAM_INTERVAL_MS` | 라이브 간격(≥200, 기본 500) | `idx:1707` |
| `GJC_NOTIFICATIONS_TURN_MAX` | 최종 텍스트 상한 | `idx:1720` |
| `GJC_NOTIFY` | `off/0/false`면 완료 알림 비활성 | `cfg:722` |
| `GJC_NOTIFY_BIND_EXISTING_THREAD` | 기존 스레드 바인드 명시 동의 | `B/existing-thread-readiness.ts:20` |
| `GJC_SPAWNED_BY_SESSION` | GJC 스폰 자식 표식(1회 소비) | `cfg:12` |
| `GJC_SDK_RECONCILIATION_DRAIN_TIMEOUT_MS` | 종료 시 조정 드레인 | `idx:290` |
| `GJC_LIFECYCLE_REQUEST_ID` | 수명주기 요청 상관 | `idx:5145` |
| `GJC_CODING_AGENT_DIR` | 데몬 에이전트 디렉터리 폴백 | `tcli:317` |

### 3.4 와이어

- 텔레그램: `https://api.telegram.org/bot<token>/<method>` JSON POST, 사진·문서만 multipart(`tg:3750-3835`). 파일 `…/file/bot<token>/<path>`(`tg:8849`). 재시도: 일시적 네트워크 오류 3회, 200·400·800ms 지수(`tg:365,657-675`).
- 세션↔데몬 프레임(JSON): `hello`, `event_replay`, `identity_header`, `turn_stream{phase live|finalized, messageRef, finalAnswer}`, `action_needed{id,kind ask|idle,question,options,controls}`, `action_resolved`, `image_attachment{mime,data}`, `user_message{updateId,threadId,images}`, `reply{id,answer}`, `control_command`, `config_command`, `session_closed`, `tool_activity`(v1/v2), `awaiting_input` — capability: `client_ping_pong`, `ask_selected_ack_v1`, `ask_controls_v1`, `tool_activity_v2/v1`, `awaiting_input_v1`, `ephemeral_turn_v1` (`tg:299-308,5440-5452`) [O].
- 디스코드: `https://discord.com/api/v10`, `Authorization: Bot <token>`, 게이트웨이 JSON(`dl:11,424-485`).

## 4. 실패·복구 경로와 알려진 취약점

### 4.1 복구 장치(있는 것)

| 장치 | 근거 |
|---|---|
| 하트비트 TTL 20초, 5초 갱신, 데몬 워치독이 하트비트가 3×TTL(60초) 정체하면 스스로 중지 | `daemon-paths.ts:9`, `tcli:132,555-566` |
| 종료 시 영속·정지 완료 못 하면 소유권 유지(재기동자가 판정), 비정상 종료도 postmortem이 stopped 기록 | `tg:13100-13155`, `tcli` postmortem 등록 |
| 재시작 후 replay 커서·영수증으로 이어받기, 중복 억제 | `tg:5446-5465`, `tg:6073-6280` |
| 디스코드 효과 저널 재조정(nonce) | `dc:2280-2300` |
| 설정 변경(토큰·채팅) 감지 시 텔레그램 데몬 자진 종료 | `tcli:530-545` |

### 4.2 취약점 표 (유실·중복·순서·멈춤·누수·노출)

| # | 구분 | 지점 | 설명 | 근거 | 표시 |
|---|---|---|---|---|---|
| F1 | 멈춤 | 텔레그램 HTTP 무타임아웃 | 일반 `sendMessage`/`editMessageText`/`getUpdates` 호출에 요청 타임아웃이 없다(중지 신호·호출자 신호만). 30초 타임아웃은 리치·/btw 등 일부 호출(`tg:6449,6775,9483,11207`), 60초는 첨부(getFile·다운로드)에만 | `tg:3828-3840`, `tg:4448-4454`, `tg:9483` | O(타임아웃 부재) / 실제 정지는 I |
| F2 | 멈춤 | 전역 직렬 플러시 | 모든 세션의 송신이 `flushChain` 하나로 직렬. 한 호출이 걸리면 다른 세션의 전송·편집 전부 대기 | `tg:9073-9078,9094` | O |
| F3 | 멈춤 | 폴 루프와 무거운 처리 직렬 | 첨부 다운로드(최대 60초), 이미지 리사이즈(`resizeImageBuffer`), 토픽 생성, 파일 영속이 `processUpdate` 안에서 `await`되어 그동안 `getUpdates` 중단. 이미지 변환은 메인 스레드 | `tg:3999`, `tg:8970-9040`, `tg:473-500` | O |
| F4 | 멈춤 | 독이 든 업데이트 무한 재시도 | `processTelegramUpdate`가 예외를 잡아 `"retry"` 반환 → 폴러는 offset을 올리지 않고 `sleep` 후 `break`. 같은 업데이트가 영구 반복되어 뒤 업데이트 전체가 막힘 | `tg:12148-12156`, `tg:4000-4003` | O |
| F5 | 멈춤 | 영수증 정산 무기한 대기 | 라우터 프레임 핸들러가 `await #publicationSettlement(...).promise`에 타임아웃 없이 대기. 429 쿨다운(최대 3600초) 동안 해당 구독의 프레임 처리가 멈출 수 있음 | `tg:5488,5502`, `tg:4352` | O(대기)/I(영향 범위) |
| F6 | 멈춤 | 하트비트가 같은 이벤트 루프 | 하트비트·폴·플러시·이미지 변환이 한 스레드. 동기 파일 I/O나 변환이 길면 TTL 20초 초과로 "죽은 소유자" 오판 가능 | `tg:10028-10046`, `daemon-paths.ts:9` | I |
| F7 | 멈춤 | 죽은 데몬 방치 | 상시 감독자 없음. 데몬이 죽거나 디스코드 게이트웨이가 4004 등으로 영구 종료되어도(`transportHealthy=false` 게시만) 다음 세션 시작/구성 변경 전까지 복구 호출 없음 | `idx:9654,10062,10175,10199`, `dl:381-390`, `ccc:1417` | O(호출처)/I(결론) |
| F8 | 유실 | 429 중 라이브 편집 | 쿨다운 동안 라이브 편집은 최신 한 건으로 합쳐져 중간 상태 소실(의도된 설계). 단 ask(레인 최상위)도 같은 쿨다운에 막힘 | `B/rate-limit-pool.ts:128-148`, `tg:5166-5182` | O |
| F9 | 유실 | 디스코드 최종 답 절단 | 본문 1800자 초과분 버림(분할 없음). 텔레그램은 최대 40,000자 분할 | `B/chat-adapters.ts:60`, `idx:1719` | O |
| F10 | 유실 | 디스코드 인바운드 거부 | 허용 목록이 비면 모든 사용자 입력 무시, 설정 경로 없음 | `dc:39-52,761-770` | O/I |
| F11 | 유실 | 디스코드 429 재시도 한도 | 429 2회 재시도·5초 마감 초과 시 실패(`retry_after`가 5초 넘으면 사실상 즉시 실패) | `dl:13-14,600-615` | O |
| F12 | 유실 | 콜백 소비 후 전송 실패 | 별칭을 먼저 영속 소비한 뒤 `transport.send` 실패 시 버튼이 이미 죽어 사용자는 재클릭 불가(오래된 버튼 안내) | `tg:12820-12893` | O(순서)/I(재현) |
| F13 | 중복 | 사용자 메시지 at-least-once | `user_message` 전송 → `rememberSeenUpdateId` 순서. 그 사이 크래시면 재시작 후(offset 0) 같은 메시지가 재주입될 수 있고 seen 목록(1000개)은 순환 | `tg:12762-12775`, `tg:3936`, `tg:407` | O(순서)/I |
| F14 | 중복 | 편집 성공·응답 유실 후 재전송 | 최종 편집이 전송 오류로 실패 처리되면 새 `sendMessage`로 재전송 → 미리보기+최종이 둘 다 남음 | `tg:9514-9560` | O |
| F15 | 중복 | 디스코드 재조정 창 | 효과 재조정은 최근 100개 메시지에서 nonce를 찾음. 100개 밖이면 중복 전송 가능 | `dl:271-275` | I |
| F16 | 순서 | 디스코드 인바운드 병렬 | 게이트웨이 메시지마다 `void #handleGateway`(직렬화 없음), `MESSAGE_CREATE`는 부모 조회 fetch를 `await`해 두 메시지 순서가 뒤바뀔 수 있음 | `dl:373-375,405-415,540-550` | O(구조)/I |
| F17 | 순서 | 분할 조각 재투입 | 긴 최종 텍스트 2번째 이후 조각이 풀에 새 항목으로 들어가, 다른 레인(ask)·세션 항목이 사이에 끼어들 수 있음(같은 세션 안 FIFO는 유지) | `tg:9497-9580`, `B/rate-limit-pool.ts:228-255` | O |
| F18 | 누수 | 첨부 임시 디렉터리 | `os.tmpdir()/gjc-telegram-*`는 **정상 종료 때만** 삭제. 크래시 후 잔존, 디렉터리 청소 코드는 notifications 디렉터리만 대상 | `tg:8921-8940`, `tg:13124`, `tcli:326-336` | O(삭제 시점)/I |
| F19 | 누수 | `daemon.log` 무한 증가 | append 열기만 하고 회전 코드 없음 | `tg:3109-3118` | I |
| F20 | 누수/성능 | 전체 문서 재기록 | 대화·효과 저널·토픽 레지스트리가 상태 전이마다 JSON 전체를 락과 함께 재기록(O(n)) | `B/conversation-store.ts:379-387`, `tg:1020-1050` | O |
| F21 | 노출 | 토큰 평문·argv | `config.yml`에 평문(권한 [U]). `gjc notify setup --token`·`--discord-bot-token`·`--slack-*` 플래그는 프로세스 목록(argv)에 노출 | `cfg:505`, `notify-cli.ts:154-170` | O |
| F22 | 노출 | URL에 토큰 | 모든 Bot API URL에 토큰 포함. 오류 문구가 URL을 담을 수 있어 `sanitizeDiagnostic`(토큰 패턴 제거)을 거쳐 로그한다. 단 일부 로그는 거치지 않음(`String(err)` 그대로) | `ns:61-83`, `tg:12154`, `tg:6359`, `tg:9056` | O(비거침)/I(실제 노출) |
| F23 | 노출 | 텔레그램 발신자 미검증 | 채팅 ID만 검사. 공유 채팅이면 다른 멤버가 ask에 답하거나 세션에 입력 가능 | `B/telegram-reference.ts:355-357` | O/I |
| F24 | 노출 | 첨부 경로 주입 | 저장한 파일의 절대 경로가 사용자 메시지 텍스트(모델 입력)에 들어감. 비신뢰 입력이 프롬프트에 합류 | `tg:9052` | O |
| F25 | 폭주 | 5초 설정 재파싱·50ms 파일 폴 | 텔레그램 워치독이 5초마다 설정 YAML 재파싱, 닥터 제어 파일을 50ms마다 읽음, 제어 중지 확인 750ms. 디스코드는 이벤트마다 `config.yml` 읽기 | `tcli:537,642`, `tg:369`, `dc:761-770` | O |
| F26 | 중복 위험 | 재조정 도중 두 폴러 | 고아 데몬 정리가 사후 보정이라 이중 `getUpdates`(409)가 생긴 뒤에 정리됨. 시작 전 펜싱은 있으나 부분 신뢰 | `tg:12973`, `tg:3560-3640` | I |

## 5. 개편 제안 (우선순위 순)

| 순위 | 문제 | 바꿀 것 | 기대 효과 | 위험 |
|---|---|---|---|---|
| P0-1 | F1·F2·F5: 무타임아웃+전역 직렬 큐 | 모든 Bot API 호출에 요청별 `AbortSignal.timeout`(예: 일반 10s, 업로드 30s, getUpdates 35s). 큐를 **채팅(토픽)별 큐**로 분리해 429/걸림이 다른 세션을 막지 않게 함. 정산 대기에 마감 | 한 호출 정지가 전 세션·구독으로 번지는 것 차단 | 타임아웃 후 "전송됐는지 불명" 처리(ambiguous) 경로가 이미 있으므로 그쪽에 합류시켜야 함 |
| P0-2 | F4: 독 업데이트 | 업데이트별 재시도 횟수·시간 상한, 초과 시 데드레터(진단 파일)로 보내고 offset 전진 | 폴 정지 방지 | 일시 장애 구분(transient vs 영구) 규칙 필요 |
| P0-3 | F3·F6: 폴·하트비트·변환이 한 루프 | 폴 루프와 처리 큐 분리(폴러는 업데이트를 큐에 넣고 즉시 다음 폴, 처리는 세션별 워커), 이미지 변환·큰 JSON 직렬화는 워커로. 하트비트는 처리와 독립 | 폴 지연·오판 제거 | 순서 보장(세션별 FIFO) 설계 필요, offset 확정 시점 변경 |
| P0-4 | F7: 감독자 부재 | 각 세션이 아니라 **데몬 감독 한 곳**(예: 세션 N개 중 리더가 아닌 경량 `ensure` 주기 호출, 또는 OS 서비스 단위)에서 `transportHealthy=false`·stale을 감시해 재기동 | 죽은 데몬·게이트웨이 영구 종료 자동 복구 | 이중 재기동 방지 기존 락·소유 튜플 재사용 |
| P1-1 | **13,197줄 분해** | 아래 §5.1 경계대로 파일 분리(동작 불변 이동 → 인터페이스 정리 순). 진입점 `tg`는 조립만 | 변경 영향 범위 축소, 테스트 격리, 주석 속 불변식 문서화 | 클래스 내부 `#private` 상태 공유가 많아(§5.1) 이동 시 상태 객체화 필요 |
| P1-2 | §6 중복(아래 §5.2) | 소유권·하트비트·스폰·닥터 프로토콜·`defaultPidAlive` 등을 공용 모듈 한 벌로 | 버그 수정 1곳, 상수 드리프트 제거 | 텔레그램은 "provisional" 단계가 있어 챗과 완전 동일하지 않음 → 위상 훅으로 흡수 |
| P1-3 | F9·F10·F11·F16: 디스코드 품질 | 전송 계층 공통화: 분할(2000자), 429 헤더 기반 버킷, 지수 백오프+지터 재접속, 인바운드 세션별 직렬화, 허용 사용자 설정 키·`setup` 플래그 추가 | 디스코드 최종 답 유실·순서 문제 해소 | 디스코드 효과 저널 재조정과 분할 메시지의 nonce 설계 |
| P1-4 | F21·F22·F23·F24 | 토큰은 OS 키체인/환경에서만 읽기, `--token` 플래그 제거(프롬프트·stdin만), 로그는 전부 `sanitizeDiagnostic` 경유하는 단일 로거 래퍼, 발신자 `from.id` 허용 목록, 첨부 경로 문구 제거(경로는 도구 인자로 전달) | 노출·권한 면 축소 | 기존 설정 이전 안내 필요 |
| P2-1 | F20: 전체 재기록 | 대화·효과·토픽 저장소를 SQLite(단일 파일, WAL) 또는 추가 전용 로그+스냅샷으로 | 전이당 비용 O(1), 락 경합 감소 | 마이그레이션, 번들 SQLite 사용 여부는 [U] |
| P2-2 | F13·F14·F15: 중복 | 텔레그램도 디스코드식 효과 저널(의도 기록→전송→영수증)로 통일, offset을 영속 | 크래시 구간 중복 제거, 구현 단일화 | 텔레그램은 nonce 재조정 수단 없음(메시지 조회 API 부재) → 영수증 기반 억제 유지 |
| P2-3 | F18·F19·F25 | 첨부 디렉터리 시작 시 청소, 로그 회전, 설정 변경 감지를 파일 감시 또는 하트비트 시 mtime 비교, 닥터 폴 주기 완화 | 누수·유휴 CPU 감소 | 낮음 |
| P3 | 앱·확장 연동 | 모바일 앱·신규 채널을 추가할 때는 §5.2의 "공용 코어(소유권·큐·저널·프레임 필터) + 채널 어댑터" 위에 얹음. 현재 `NotificationPresentationEngine`(`engine.ts`)과 `ManagedNotificationDaemon`이 그 자리를 의도했으나 후자는 상속자 0개 | 채널 추가 비용 하락 | 추상화 선행 비용 |

### 5.1 `telegram-daemon.ts` 분해 경계 (현재 줄 범위 → 제안 모듈)

| 현재 줄 | 내용 | 제안 파일 | 결합도 메모 |
|---|---|---|---|
| 1-470 | import, 상수, 타입 | `telegram/constants.ts`, `telegram/types.ts` | 낮음 |
| 470-640 | 이미지 준비, `/btw` 파싱, 모델 라벨 | `telegram/inbound-parse.ts`, `telegram/image-prepare.ts` | 순수 함수, 이동 쉬움 |
| 640-1050 | fetch 재시도, 원자 JSON, fsync, 토픽 CAS 권한 | `telegram/fs-durable.ts`, `telegram/topic-registry-authority.ts` | 낮음 |
| 1058-3100 | 소유 잠금·상태·하트비트·전환 락·리더·`acquire/renew/release/markStopped` (약 2,000줄) | `daemon-ownership/*` (챗 데몬과 **공용화** 대상, §5.2) | 중간(타입 `DaemonState` 공유) |
| 3102-3740 | 스폰·ensure·고아 정리·reclaim | `telegram/spawn-ensure.ts` | `telegram-daemon-control.ts`와 합침 검토 |
| 3742-4045 | `TelegramBotTransport`, `TelegramUpdatePoller`, `PollHealth` | `telegram/transport.ts`, `telegram/poller.ts` | 낮음 |
| 4047-4515 | 옵션 타입, BotApi 파이프라인, 분류, 큐 페이로드 타입 | `telegram/bot-api.ts` | 낮음 |
| 4516-13197 | **`TelegramNotificationDaemon` 클래스 약 8,700줄** | 아래 7개 서비스로 분할 | 높음 |
| └ 5895-6280 | 발행 영수증·프레젠테이션 상태 | `PublicationLedger` | `#claimedPublications` 등 10여 개 맵 |
| └ 6284-6400, 6902-7000 | 콜백 별칭·seen update | `CallbackAliasStore`, `SeenUpdateStore` | 별칭 lease 맵 3개 공유 |
| └ 6482-6545, 7610-7830 | 도구 활동 소유·레거시 v1 정산 | `ToolActivityTracker` | 풀 항목과 얽힘 |
| └ 6620-6900 | `/btw` 대기·터미널화 | `BtwTurnManager` | 풀·세션과 얽힘 |
| └ 7056-8660 | 소켓 lease·토픽 권한·`ensureTopic`·보상 펜스·아카이브 | `TopicAuthorityService` | 가장 큼(약 1,600줄), 레지스트리 CAS와 직결 |
| └ 8756-8830, 11492-12083 | 사용자 토픽 채택 | `TopicAdoptionFlow` | 선택 별칭 맵 |
| └ 8921-9072 | 첨부 다운로드·저장 | `InboundAttachmentService` | 독립에 가깝다 |
| └ 9073-9866, 9733 | 풀 플러시(분기가 크다: btw·selectedAck·리치·편집·분할) | `OutboundDispatcher` | 위 서비스 전부 참조 |
| └ 10288-11373 | `handleSessionMessage`(세션→텔레그램 프레임 처리 1,100줄) | `SessionFrameHandler` | 렌더·토픽·풀 결합 |
| └ 12160-12893 | `handleTelegramUpdate`(텔레그램→세션 730줄) | `UpdateRouter` | 별칭·토픽·세션 결합 |
| └ 12931-13197 | `run()` 수명주기 | `telegram-daemon.ts`(조립만 남김) | — |

순서 제안: ① 순수·저결합부 이동(1-1050, 3742-4515) → ② 소유권 공용 모듈화 → ③ 클래스 상태 맵을 서비스별 객체로 묶기(생성자 의존성 주입) → ④ `OutboundDispatcher` 분리와 P0-1(채팅별 큐) 동시 진행. 테스트용 `...HarnessForTest` 메서드(`tg:5300-5336`)는 서비스 경계에서 자연스럽게 사라질 수 있다.

### 5.2 두 데몬의 공통 부분과 중복 구현 (구체)

| 영역 | 텔레그램 | 디스코드/슬랙 | 비고 |
|---|---|---|---|
| 소유권·하트비트·상태 파일·세대 비교 | `tg:1058-3020`(≈2,000줄), `B/telegram-daemon-control.ts`(803줄) | `ccc`(1481줄) | 같은 개념 3벌 [O] |
| 상수 중복 | `HEARTBEAT_TTL_MS` `daemon-paths.ts:9` | 같은 값 `ccc:338` 재정의 | 드리프트 위험 |
| 우아한 종료 8s/3s | `tg:377-378`, `telegram-daemon-control.ts:53` | `ccc:339-340` | |
| `defaultPidAlive` | `tg:3079`, `telegram-daemon-control.ts:233`, `tcli:257` | `ccc:481`, `ccli:80` | 그 외 `conversation-store.ts:449`, `notification-orchestration.ts:65`, `ns:311` → **총 8곳** [O] |
| JSON 읽기·원자 쓰기 | `tg:684-720`(`readJson`/`writeJsonAtomic`) | `ccc:522-540`, `B/conversation-store.ts` | 3벌 |
| 닥터 재시작 프로토콜(prepare/commit/cancel) | `tcli:602-640` | `ccli` 서브루프 | 동일 의미, 별도 구현 |
| 스폰 인자·detached 스폰 | `tg:3158-3190,3102` | `ccc:570-590` | |
| 설정 변경 시 자진 종료 | `tcli:530-545` | `ccli`(`retireIfDisabled`) | 판정 기준만 다름 |
| 프레임 필터(lean/verbose) | 렌더러 안(`B/threaded-render.ts`) | `crt:114-117` | 규칙 이원화 |
| 내구 효과 기록 | 영수증 맵 + JSON(`tg:5895-6280`) | `ChatEffectJournal` | **같은 목적, 다른 구현** |
| 중복 제거 id | `seenUpdateIds` 1000 | `boundedDedupe` | |
| 슬랙↔디스코드 | — | `dc`와 `slack-daemon.ts`가 같은 이름의 메서드를 다수 보유(`#claimInbound`·`#dispatchInbound`·`#drainPendingDispatches`·`#adoptOrphanInbound`·`#scheduleLeaseRecovery`·`#recoverLeasedEffects`·`#drainProviderEffects` 각 양쪽 존재) | 템플릿 메서드로 합칠 후보 |
| `chat-adapters.ts` | — | Discord/Slack 어댑터가 `render` 본문 거의 동일(본문 포맷만 차이) | `chat-adapters.ts:79-120` |
| 죽은 추상화 | `ManagedNotificationDaemon`(`B/managed-daemon.ts:9-20`)을 **상속하는 클래스 없음**(검색 결과 `managed-daemon.ts`만) | | 삭제하거나 실제 코어로 승격 |

공용으로 이미 쓰는 것: `SessionRouter`(`tg` 5275, `crt` 라우터), `NotificationPresentationEngine`(디스코드/슬랙만), `sanitizeDiagnostic`·설정 파서(`cfg`), 소유자 id 검증(`daemon-internal-cli-args.ts`) [O].

## 6. 미확인 목록

| # | 항목 | 이유 |
|---|---|---|
| U1 | `SessionRouter`·`NotificationSubscription`의 재연결·배압·큐 한도 | `sdk/router` 미독(다른 조사 소관). 세션→데몬 프레임 폭주 시 동작 [U] |
| U2 | Rust `NotificationServer`의 프레임 버퍼 한도·느린 구독자 처리 | 네이티브 코드 미독 |
| U3 | `config.yml` 쓰기 시 파일 권한(0600 여부) | `ConfigFile`/`atomic-yaml-patch` 미독 |
| U4 | 토픽 채택(adoption) 전체 흐름·`/session_*` 수명주기 명령 상세 | `tg:11492-12083`, `lifecycle-commands.ts` 본문 미독 |
| U5 | `index.ts` 중 `PresentationArbiter`(666-1260), SDK 제어면(2713-4148), `EphemeralTurnHost`, 세션 시작·정리 본문 | 범위상 목록·주변부만 읽음 |
| U6 | 슬랙 데몬 동작(디스코드와 동형이라는 것은 메서드 이름 비교만) | 본문 미독 |
| U7 | `telegram-daemon-orphan-reap.ts`·`telegram-daemon-control.ts`의 세부 판정, `reconciliation-store.ts`/`kind-aware-reconciliation.ts`의 역할 | 미독 |
| U8 | 텔레그램 `flushPoolInner` 후반(9640-9866)·`handleSessionMessage` 대부분의 분기 | 일부만 읽음(발췌) |
| U9 | `daemon.log` 회전·`notifications.daemon` 설정 키 내용 | 코드 못 찾음/미독 |
| U10 | 실제 지연 수치(플러시 1초·풀 대기·429 빈도)의 실측 | 실행 금지. 정적 읽기만(앞 측정치: 텔레그램은 TUI 경로와 무관) |
| U11 | `sdk/notification-setup.ts` 본문 동작 | 함수 목록만 확인 |
