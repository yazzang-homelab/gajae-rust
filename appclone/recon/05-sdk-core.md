# 05. SDK 코어 조사: 세션 endpoint · 전송 · 호스트/클라이언트 · 라우터 · 수명주기

- 기준: upstream 0.20.0 (`/root/tmp/gjc-native/upstream`). 근거 표기 `S:` = `packages/coding-agent/src/sdk/`. 그 밖은 upstream 상대 경로 그대로.
- 판정 표기: **[O]** 소스에서 직접 확인 / **[I]** 추정 / **[U]** 미확인.
- 명령 실행 없음. 읽기만 했다. `broker/`·`bus/`는 경계 인터페이스만 봤다.

## 1. 범위와 읽은 파일

| 파일 | 줄 수 | 역할 |
|---|---|---|
| `S:host/websocket-transport.ts` | 409 | TUI 프로세스 안 WS 서버, endpoint 파일 게시/삭제 |
| `S:host/host.ts` | 886 | 프레임 분기(`#onFrame`), 이벤트 링, 활성화, 브로커 등록 |
| `S:host/events.ts` | 190 | 이벤트 링(256개) + 재생/갭 |
| `S:host/session-runtime.ts` | 8619 | 호스트 조립·수명주기·스트림 발행·브로커 등록/복구 (핵심 구간만 읽음) |
| `S:host/reverse-leases.ts` | 395 | 클라이언트가 도구를 등록하는 역방향 lease (제목·상수·타이머만) |
| `S:host/control/dispatch.ts` | 636 | `control_request` 분기 (100–330 + 체인 구간) |
| `S:host/query/revision-store.ts` / `handlers.ts` | 1261 / 934 | 쿼리 스냅샷 spill, 응답 크기 상수 (상수·쓰기 경로만) |
| `S:client/client.ts` | 1196 | `SdkClient` WS 클라이언트 (1–1112 읽음) |
| `S:client/discovery.ts` / `liveness.ts` | 153 / 49 | endpoint 파일 목록/판정 |
| `S:transport/{relay,socket,stdio,auth-preface,serve-cli,index}.ts` | 342/198/21/82/621/19 | `gjc sdk serve` 로컬 릴레이 (유닉스 소켓·stdio) |
| `S:router/session-router.ts` | 2655 | 세션 발견/부착/재생 (≈60% 읽음) |
| `S:lifecycle/{service,broker-client,client,recent-sessions}.ts` | 1540/81/234/363 | 브로커 `session.*` 래퍼 (broker-client 전부, service는 타입·타임아웃만) |
| `S:session.ts` | 6763 | `createAgentSession` 시작 순서, SDK 호스트 부착 지점 (4220–4420, 2615–2665, 구조 grep) |
| `S:session-reconnect.ts` / `lifecycle-session.ts` | 87 / 201 | 재접속·요청 시간 상수 / 수명주기 세션 생성 |
| `S:acp/adapter.ts`, `S:mcp/server.ts`, `S:cli/*`, `S:diagnostics/observe-broker.ts` | 1310/502/…/654 | 소비자 어댑터·CLI. **grep 수준만**, 정독 안 함 |
| `S:broker/{endpoint-authority,process-incarnation}.ts`, `S:broker/broker.ts:5030-5200`, `S:broker/lifecycle.ts:6940-7010` | — | 경계 확인용 (오류 문구 근원) |
| `packages/bridge-client/` | CHANGELOG 170줄만 | **소스 없음**. 은퇴 패키지 [O] |

핵심 발견 요약:
- `packages/bridge-client`는 "SDK-owned session lifecycle refactor에서 은퇴, 공개 대체 전송 없음" (`packages/bridge-client/CHANGELOG.md` 64줄 이후 `Retired`) [O]. 대체 구현은 `S:client/client.ts`.
- TUI 안 SDK 호스트는 **전송 계층 하트비트가 없다**. 활동 상태는 turn 시작/끝에서만 기록(`S:host/session-runtime.ts:6605,6640`) [O].
- 스트리밍 델타 발행이 TUI 주 이벤트 루프 안에서 **프레임 전체를 구성원마다 `JSON.stringify`** 한다 (§5-A) [O/I].

## 2. 구조

### 2.1 구성요소와 프로세스 경계

| 구성요소 | 위치 | 프로세스 |
|---|---|---|
| 세션 호스트 (`SessionSdkHost` + `SessionSdkRuntime`) | `S:host/host.ts:298`, `S:host/session-runtime.ts:558` | **TUI 프로세스 안**, 같은 이벤트 루프 [O] (스레드/워커 사용 흔적 없음: `Worker` grep 안 함 [U]) |
| WS 전송 `createSdkWebSocketTransport` | `S:host/websocket-transport.ts:66` | TUI 프로세스, `Bun.serve` (127.0.0.1, 임의 포트) |
| 호스트 확장 부착 | `S:session.ts:4235,4338-4351` (`createSdkSessionRuntimeExtension`) | 대화형 모드일 때만 (`sdkHostModeSupported = isInteractive`, `main.ts:2579`) [O] |
| 알림 어댑터 경로 | `S:session.ts:4233-4240` (`await import("../sdk/bus")`) | 알림 설정 시 bus 확장이 호스트를 대신 조립 — bus 담당 [U 내부] |
| 브로커 | 별도 detached 프로세스 (`S:broker/ensure.ts:1935`) | 다른 작업 범위 |
| 세션 인덱스 | `<agentDir>/sdk/sessions` (`S:broker/session-index.ts:301`) | 파일 락 + append, TUI도 직접 append (`S:host/session-runtime.ts:8180,8221`) |
| `SessionRouter` | 데몬/CLI 쪽 (`S:router/session-router.ts:634`) | 호스트가 아니라 **소비자 프로세스** (텔레그램 데몬, `gjc sdk session` 등) |
| `gjc sdk serve` 릴레이 | `S:transport/serve-cli.ts` | 별도 CLI 프로세스, 유닉스 소켓/stdio ↔ WS 변환 |
| ACP / MCP 어댑터 | `S:acp/adapter.ts`, `S:mcp/server.ts` | 별도 프로세스, `SdkClient` 사용 [O: import 확인] |

- 호스트 조건: `shouldHostSdk` = 최상위 세션 && `GJC_SDK_DISABLE !== "1"` (`S:host/host.ts:216`) [O]. 즉 **모든 대화형 TUI가 기본으로 WS 서버를 연다.**

### 2.2 데이터 흐름

```
agent 세션 이벤트 ──(동기 subscribe)──> streamTurnEvent ──> sendFrameTo(connId) ─ JSON.stringify ─> ws.send   (링 미사용, 비재생)
lifecycle 이벤트 (agent_start/end 등) ──> runtime.emitEvent ──> ring(256) + broadcastFrame(JSON.stringify 1회) ─> 전 소켓
클라이언트 프레임 ──> ws message ──> JSON.parse ──> host.#onFrame (fire-and-forget) ──> control/query/replay/…
```
- 스트림 구독: `ctx.onSessionEvent` → `streamTurnEvent` (`S:host/session-runtime.ts:8116-8118,6888`), 대상 타입 `message_update/message_end/tool_execution_*` (6880-6886) [O].
- 라이프사이클 이벤트는 링 256개 보관 (`S:host/events.ts:82`, `emit` 119-133) 후 브로드캐스트 (`S:host/session-runtime.ts:660-667`) [O].
- 스트림 내용은 링을 우회하고 재생 불가 (`session-runtime.ts:667-680` 주석, 5824-5830) [O]. 시작 전 도착분은 최대 256개 보관 후 오래된 것 폐기 (5872, 6913-6929) [O].

## 3. 외부 계약

### 3.1 세션 endpoint 파일 (과제 1)

| 항목 | 내용 | 근거 |
|---|---|---|
| 경로 | `<cwd>/.gjc/state/sdk/<sessionId>.json` (`stateRoot = <cwd>/.gjc/state`) | `S:host/session-runtime.ts:6960`, `S:host/websocket-transport.ts:79` [O] |
| chat 범위 | `<repo>/.gjc/state/chat/sdk/` 별도 | `S:client/discovery.ts:39` [O] |
| 형식 | JSON `{version:1, sessionId, url, token, pid}` — **이것이 전부**. generation/incarnation/mtime 필드 없음 | `S:host/websocket-transport.ts:274-280` [O] |
| 권한 | 디렉터리 0700, 파일 0600 | 같은 파일 191, 283, 289 [O] |
| 게시 방식 | `<file>.<uuid>.tmp`에 `wx`로 쓰고 → chmod → stat(identity 캡처) → `rename` | 같은 파일 190-311 [O] |
| url | `ws://127.0.0.1:<임의포트>/` | 같은 파일 193-194, 183-187 [O] |
| token | `randomBytes(24).base64url` (세션 시작마다 새로 생성) | `S:host/session-runtime.ts:6961` [O] |
| 읽기 규칙(브로커 쪽) | O_NOFOLLOW·O_NONBLOCK, 일반 파일, `nlink==1`, 크기 ≤ 4096B, 읽는 동안 identity 불변 | `S:broker/endpoint-authority.ts:7,66-98` [O] |
| 클라이언트 파싱 | `version>1` 거부, 파일명과 sessionId 불일치 거부, `token` 비면 `stale:true`가 아닌 한 거부, `stale` 필드는 **읽기만 함(쓰는 곳 못 찾음)** | `S:client/discovery.ts:70-104` [O] / 쓰는 곳 [U] |
| 만드는 곳 | 호스트 `transport.start()` (`startRuntime` → `runtime.start()`) | `S:host/session-runtime.ts:8407` [O] |
| 지우는 곳 (정상) | `transport.stop()` → `removeEndpoint()` → native `exactUnlink(identity)`; identity 불일치(후속 파일 존재)면 지우지 않음 | `S:host/websocket-transport.ts:113-146,343-361` [O] |
| 지우는 곳 (사망 후) | 브로커 `removeExactDeadSessionEndpoint` (`.gjc-dead-endpoint-*` 격리 후 삭제) | `S:broker/lifecycle.ts:5521-5570` [O 확인 범위: 선두만] |
| 정상 종료 훅 | `session_shutdown` → `stopActive` → `runtime.stop` | `S:host/session-runtime.ts:8604-8618,8537` [O] |
| 비정상 종료 정리 | **TUI 쪽 `process.on("exit")` 없음**(소켓 서버만 있음, `S:transport/socket.ts:77`) → SIGKILL/크래시 시 파일 잔존 | `grep process.on(` 결과 [O] / 정리 주체는 브로커 [I] |

**incarnation 개념** (`S:broker/endpoint-authority.ts:25-55`) [O]:
- 파일에 저장되지 않는다. 인덱스 행에서 `sha256(JSON{endpointGeneration, round(endpointMtimeMs), endpointFileId(dev:ino), pid, sessionId})`로 **파생**한 64자 hex.
- `endpointGeneration` = 호스트 시작마다 증가하는 이벤트 세대. `<agentDir>/sdk/event-generations/<sha256(sessionId)>.json`에서 락 하에 할당 (`S:broker/session-index.ts:1175,1193`, 호출 `S:host/session-runtime.ts:7952`) [O].
- 같은 sessionId라도 호스트가 다시 시작(session_switch/branch 포함: `session-runtime.ts:8610-8618`은 `stopActive` 후 `startRuntime`)하면 새 파일(새 inode/mtime/포트/토큰) → incarnation 변경 [O/I].
- 프로세스 incarnation(`linux:<starttime>` 등)은 별개: `processIncarnation(pid)` (`S:broker/process-incarnation.ts:209`), PID 재사용 방어용 [O].

**오류 `Session is already live but its incarnation-bound endpoint is unavailable.`** (과제 1) [O]:
- 위치: `S:broker/lifecycle.ts:6980-6985`, 코드 `live_session`. `session.resume` 요청에서 대상이 이미 live일 때만.
- 조건: `broker.handleRequest("session.get_endpoint", {sessionId, endpointGeneration, endpointIncarnation})`가 `!ok` (`lifecycle.ts:6975-6979`).
- `get_endpoint` 실패 원인 (모두 같은 문구로 뭉개짐 — 원인 코드 폐기):
  - `resource_gone`: 인덱스에 없음/권한 부적격/live 아님/파일 없음 (`S:broker/broker.ts:5077-5086,5126-5135`)
  - `endpoint_stale`: generation 또는 incarnation 불일치 (5081 `matchesEndpointAuthority`), 파일 읽기 불안정/크기·nlink 위반 (5131-5137), pid 불일치·`stale:true`·mtime/fileId 불일치 (5142-5149), 읽은 뒤 인덱스가 바뀜 (5151-5154)
- 직전 단계는 "endpoint incarnation is unavailable"(6967-6968, 인덱스 행에 mtime/pid 없음), 이후 단계는 `endpoint_stale`로 별도 문구 (6990-7005).
- 발생 경합 [I]: ① resume 도중 호스트가 재시작(endpoint 파일 교체) ② 호스트가 막 죽어 파일이 사라졌는데 인덱스는 아직 live ③ 인덱스 heartbeat 갱신/refresh 사이 행 변경.

### 3.2 와이어 (WS, 텍스트 JSON 한 프레임 = 한 메시지)

| 항목 | 값 | 근거 |
|---|---|---|
| 소켓 | WS `ws://127.0.0.1:<port>/?token=<token>` (루프백 전용) | `websocket-transport.ts:193-200` [O] |
| 프레이밍 | WS 텍스트 메시지 1개 = JSON 객체 1개. 배열/비객체는 `invalid_frame` | 같은 파일 232-236, `host.ts:360-366` [O] |
| 인증 | URL 쿼리 `token` 문자열 `!==` 비교(상수시간 아님), 실패 401, 업그레이드 아니면 426 | `websocket-transport.ts:197-201` [O] |
| 프로토콜 버전 | 호스트 hello `protocolVersion: 3`; 클라이언트 hello는 `protocolVersion === 3`일 때만 능력 협상 | 같은 파일 206-210, 236-239 [O] |
| 하트비트/ping | **앱 레벨 없음**. `Bun.serve`에 `idleTimeout`/`sendPings` 설정 없음 → Bun 기본값 의존 | grep 결과 [O] / 기본값 [U] |
| 역압 | `socket.send()` 반환값(Bun: 큐잉 -1/드롭 0) **무시** (`:171`, `:388`) → 느린 클라이언트 대응 없음 | [O] / Bun 동작 [I] |
| 최대 페이로드 | 코드에서 `maxPayloadLength` 미설정 → Bun 기본값 | [O]/[U] |
| 직접 프레임 상한 | `directedFrameCeilingBytes: null` → replay 결과 무제한(링 256개 통째) | `websocket-transport.ts:155`, `host.ts:150-185` [O] |
| 클라 연결 타임아웃 | open: `timeoutMs`(기본 10s, 세션 클라이언트는 별도), hello 대기 동일 타임아웃 | `S:client/client.ts:918-948`, `DEFAULT_SDK_REQUEST_TIMEOUT_MS = 10_000` (`:77`) [O] |
| 요청 타임아웃 | 기본 10s. 세션 요청 `SESSION_REQUEST_TIMEOUT_MS = 2×20s = 40s`, `turn.abort`은 10s | `S:session-reconnect.ts:69,87`, `S:bus/daemon-paths.ts:10` [O] |
| 재접속 | 기본 3회, 기준 25ms, 최대 2s 지수. 세션용(`ACP_SESSION_RECONNECT`)은 250ms→2s 상한, 합계 ≥ 40s | `client.ts:332-336`, `session-reconnect.ts:11-45` [O] |
| 재접속 대상 | **생성 시 고정된 url/token**으로만 재시도. discovery 재조회 없음 | `client.ts:312-313 (#url,#token readonly)`, `:842-845` [O] |
| 전송 중 실패 | 보낸 요청 + 연결 끊김 → `uncertain_after_send`(재전송 안 함, 최근 256개 sent record 보관) | `client.ts:1085-1112,520-528` [O] |
| 마감 | `deadline` 절대시각이 연결·hello·재시도·요청 모두를 제한 | `client.ts:91,352,702-712` [O] |

**유닉스 소켓/stdio 릴레이** (`gjc sdk serve`) [O]:
- 다운스트림은 JSONL(`\n` 구분). 첫 줄 인증 프리앰블 `gjc-sdk-transport/1 token=<token>\n`, 4KiB 한도, 1s 제한, `timingSafeEqual(sha256)` (`S:transport/auth-preface.ts:6-9,47-64`). 실패 코드: `auth_missing|auth_malformed|auth_invalid|auth_oversize|auth_timeout|unsupported_version` → `{"type":"transport_error","code":"auth_failed"}` 한 줄.
- 한 줄 최대 256KiB (`REQUEST_FRAME_BYTES`), 대기 큐 상한 기본 8MiB (`relay.ts:3-4`), 초과 시 `transport_error` `frame_oversize|pending_overflow|protocol_error` 후 종료 (`relay.ts:11-13,190-215`).
- 업스트림 hello가 올 때까지(10s) 다운스트림 프레임을 버퍼, 이후 원문 그대로 순서 전달 (`relay.ts:6,157-163,295-303`). 업스트림 비텍스트 프레임 → `protocol_error`.
- 소켓 경로: 길이 한도, 부모 디렉터리 소유자=현재 uid + 그룹/타인 쓰기 금지, 이미 존재하면 `socket_path_in_use`, 바인드 후 0600 (`socket.ts:19-43,172-178`). 종료 시 소유 inode 확인 후 unlink, `process.on("exit")`에서 동기 unlink (`socket.ts:56-77`).
- 환경 변수 `GJC_SDK_SERVE_PENDING_CEILING_BYTES`, 플래그 `--stdio|--socket <path>|--session <id>|--pending-ceiling <n>` (`serve-cli.ts:494,538`, 파싱 `:170-200`). 세션 endpoint는 브로커 `session.get_endpoint`로 받는다 (`serve-cli.ts:523-524`).
- **재접속 없음**: 릴레이 쌍은 업스트림 WS가 닫히면 `close()`로 끝난다 (`relay.ts:onClose/close`) [O]. 모바일 앱이 이 릴레이를 쓴다면 재개는 앱 책임.

### 3.3 와이어 메시지 종류 전체 표

**클라이언트 → 호스트 (WS)**

| type | 용도 | 호스트 처리 | 근거 |
|---|---|---|---|
| `hello` | 능력 협상 `{protocolVersion:3, capabilities[]}`(옵션) | 능력 합집합 저장 (최초 1회만 hello로 인정) | `client.ts:880-884`, `websocket-transport.ts:236-255` |
| `event_replay` | `{id, sinceGeneration?, sinceSeq?, capabilities?}` | 링 재생 + `gap` | `host.ts:760-796` |
| `control_request` | `{id, operation, input, expectedRevision?, idempotencyKey?, confirm?}` | prepared 상태면 `not_activated`; 아니면 dispatch | `host.ts:667-720`, `dispatch.ts:147-157` |
| `query_request` | `{id, query, input, cursor?}` | `query_response` | `host.ts:797-803` |
| `session_activate` | `{id, sessionId?, endpointGeneration?}` | 지연 준비 세션 활성화 | `host.ts:731-759` |
| `master_capability_verify` | master 확인 `{nonce, attestationEpoch, capability}` | 결과 프레임 | `host.ts:652-666` |
| `register_provider` / `provider_heartbeat` / `lease_release` / `reverse_response` | 클라이언트 제공 도구(역방향 RPC) | lease TTL 15s, 하트비트 5s | `host.ts:804-860`, `reverse-leases.ts:4-6` |
| (브로커 전용) `broker_request` | `{operation, input}` | **세션 호스트가 아니라 브로커가 처리** | `client.ts:global()` |
| 알 수 없는 type | 조용히 무시(전방 호환) | | `host.ts:864-867` |

**호스트 → 클라이언트**

| type | 내용 | 근거 |
|---|---|---|
| `hello` | `{protocolVersion:3, connectionId, capabilities:[awaiting_input_v1, tool_activity_v2, turn_stream, session_host_observer_v1]}` | `websocket-transport.ts:204-218` |
| `event` | `{kind|…, payload, generation, seq, revision?}` (링 이벤트) / 스트림 내용은 `seq` 없이 `{type:"event", kind, payload}` (+`commandId/turnId`) | `events.ts:119-133`, `session-runtime.ts:5836-5858` |
| `event_replay_result` | `{id, ok, events[], gap?, generation, lastSeq}`; gap = `generation_reset|sequence_gap` + `resyncQueries["Q01","Q02","Q03"]` | `host.ts:150-157`, `events.ts:6-18,77` |
| `control_response` | `{id, ok, result|error{code,message,currentRevision?,details?}}` | `host.ts:687`, `dispatch.ts:59-72` |
| `query_response` | `{id, ok, …}` | `host.ts:801` |
| `session_activate_result` | `{id, ok, status, sessionId, generation, error?}` | `host.ts:750-758` |
| `protocol_error` | `{ok:false, error{code:"invalid_frame"}}` | `host.ts:360-366` |
| `master_capability_verify_result`, `register_provider_result`, `lease_state` | 해당 요청의 응답 | `host.ts:659,818,~180` |
| `reverse_request` / `reverse_cancel` | 호스트가 클라이언트 도구 호출 | `reverse-leases.ts:241,261` |
| `control_command_result` | 클라이언트가 `message` 문자열을 재파싱해 풀어 쓰는 레거시 래퍼 | `client.ts:976-977` |

- 능력 게이트 이벤트: `tool_activity`, `reasoning_summary` → `tool_activity_v2`; `awaiting_input` → `awaiting_input_v1` (`host.ts:136-141`). 라이브/재생 동일 게이트.
- 라이프사이클 이벤트 이름(링): `session_ready`, `session_prepared`(지연 모드), `agent_start`, `agent_end`, `agent_failed`, `turn_start`, `notice`, `bash_folded`, `workflow_gate` 등 (`host.ts:23-36`, `session-runtime.ts:6194,6799-6803,7498-7511,8097`) [O 일부]. 전체 목록 [U].
- 호스트 연산 레지스트리: control 약 63종, global 10종, query 약 33종 (`S:protocol/operation-registry.ts:74-193`, 정확한 개수는 세지 않음) [O]. 어댑터 노출 정책은 `ADAPTERS = telegram|discord|slack|mcp|acp|daemonCli` 별 disposition (`operation-registry.ts:1-24`) [O].
- 응답 페이지: 목표 256KiB, 상한 1MiB (`host/query/handlers.ts:19-20`).

### 3.4 환경 변수·설정 키

| 이름 | 효과 | 근거 |
|---|---|---|
| `GJC_SDK_DISABLE=1` | 호스트(WS 서버) 끔 | `host.ts:216-218` |
| `GJC_SDK_BROKER_AUTOSTART=0` | 브로커를 띄우지 않고 attach만 | `S:broker/ensure.ts:1909-1914` |
| `GJC_SDK_SERVE_PENDING_CEILING_BYTES` | 릴레이 대기 상한 | `serve-cli.ts:494` |
| `GJC_LIFECYCLE_REQUEST_ID` | 수명주기 요청 식별 | `S:host/control/runtime-gate.ts:15` |
| 설정 `sdk.promptDeadlineMs` / `sdk.promptMaxRuntimeMs` / `sdk.flushWorktreeOnDeadline` | 프롬프트 마감 | `session-runtime.ts:7003-7004`, `S:prompt-deadline-flush.ts` |
| 테스트용 `GJC_SDK_TEST_FACTORY_FAILURE/SECRET` | 무시 가능 | `session.ts:4254-4255` |

## 4. 흐름: 연결 → 구독 → 명령 → 재개 (과제 3)

### 4.1 호스트 쪽 (TUI 프로세스) 시작 순서 [O]
1. `session_start` 훅 (`session-runtime.ts:8604`; 호출부 `modes/runtime-init.ts:489`에서 **await**; 핸들러 상한 30s `extensibility/extensions/runner.ts:130`) → `startRuntime`.
2. `RevisionStore` 생성, `reconciliation.hydrate()`, `steerReconciliation.hydrateFromStore()` (`session-runtime.ts:6962-6995`) — 세션 파일 기반 영속 상태 복원 (await).
3. `runtime.start()` (`:8407`) = `host.start()` → `allocateEventGeneration`(락) → 링 리셋 → `session_ready`/`session_prepared` 발행 → `transport.start()` (`Bun.serve` + endpoint 파일 게시).
4. `await startupImageCapture` (`:8414`, 런타임 이미지 신원 캡처).
5. `registerBroker()` (`:8417-8423`): 필수 모드는 await, 선택 모드는 **비동기**. 내용: `ensureBroker` (브로커 프로세스 보장/spawn) → `SessionIndex.open()` → `processIncarnation(process.pid)` (동기 네이티브/`/proc` 읽기, `:8183`) → endpoint 파일을 다시 읽어 url/token/pid 일치 검증 (`:8205-8221`) → 인덱스에 `host_registered` append.
6. 실패 시 30s 주기 복구 타이머(`unref`) + 백오프, 최대 시도 초과 시 "재시작 필요" (`:8363-8383`, `SESSION_BROKER_RECOVERY_INTERVAL_MS` 321).

### 4.2 외부 클라이언트 (모바일 앱 등) 순서 [O 코드 경로 / I 앱 적용]
1. **발견**: ① 같은 머신: `<repo>/.gjc/state/sdk/*.json` 읽기 + `kill(pid,0)` (`client/discovery.ts:107-132`, `liveness.ts:17-27`) 또는 ② 브로커 `session.list` + `session.get_endpoint` (`serve-cli.ts:513-524`). 브로커 발견 파일은 `<agentDir>/sdk/broker.json` (`discovery.ts:149`).
2. **연결**: WS 오픈 → 서버 `hello` 수신(이 시점부터 활성) → (옵션) 자기 `hello`로 능력 선언 (`client.ts:866-885,1056-1073`). 서버 hello가 먼저 도착해도 버퍼링 (`:988-992`).
3. **구독**: `event_replay{sinceGeneration, sinceSeq}` 요청 → 이후 라이브 `event` 수신. 스트림 델타를 받으려면 hello에 `turn_stream`. 알림형 관찰자는 `session_host_observer_v1` (수요로 세지 않음, `host.ts:127-130`) [O].
4. **명령**: `control_request{id, operation, input, idempotencyKey}` → `control_response`. 모든 control은 세션별 체인으로 직렬화 (`dispatch.ts:102,471-473`), 같은 `idempotencyKey`는 15분·256개 캐시 (`dispatch.ts:99-100`). `turn.prompt`는 수락 영수증만 주고 결과는 `turn.result`(Q26) 또는 `agent_end` 이벤트.
5. **끊김 후 재개**: 새 연결의 hello `connectionId`가 바뀌면 `onReconnect` 콜백 (`client.ts:1005-1013,1056-1072`) → 클라이언트가 `event_replay{sinceGeneration=마지막, sinceSeq=마지막}` 재요청. 응답의 `gap`이 오면 `resyncQueries`(Q01-Q03) 재실행 필수. **세대가 바뀌면(호스트 재시작) 항상 `generation_reset`** (`events.ts:152-159`).
6. 요청 도중 끊기면 `uncertain_after_send` — 같은 `clientRef`로 `turn.result` 조회 후 재전송 여부 판단 (`session-reconnect.ts` 주석, `bridge-client/CHANGELOG.md` Fixed).
7. 스트림 내용(`turn_stream`)은 재생 불가: 끊긴 동안의 델타는 복구 안 되고 `agent_end`/`turn.result`로만 확정 (`session-runtime.ts:5824-5830`) [O].

## 5. 실패·복구 경로와 알려진 취약점

### 5.A TUI 주 이벤트 루프를 막을 수 있는 지점 (과제 5)

`sdk/` 아래(broker·bus 제외)에서 동기 파일 I/O 호출 검색 결과: `readFileSync/writeFileSync/statSync/existsSync/spawnSync/Atomics.wait` 등은 **`transport/socket.ts:69-71`(종료 시 동기 unlink)뿐** [O]. 따라서 병목은 동기 I/O가 아니라 **직렬화·스트림·await 체인**이다.

| # | 지점 | 근거 | 판정/영향 |
|---|---|---|---|
| A1 | **델타마다 전체 이벤트를 구성원 수만큼 `JSON.stringify`**: `publishContentFrames`가 `toAgentWireEventPayload(event)`로 `{event_type, event}`를 만들고(원본 객체 통째, `modes/shared/agent-wire/event-envelope.ts:142-144`), 제출자 연결마다·`turn_stream` 구독 연결마다 `sendFrameTo` → `transport.sendFrame` → `JSON.stringify(frame)` (`websocket-transport.ts:171`) | `session-runtime.ts:5830-5858,6888-6945`, `ctx.onSessionEvent`는 **동기 구독**(8116) | **[O]** 경로. 이벤트에 `message`·`assistantMessageEvent.partial` 포함 [O](`event-envelope.ts:148-152`가 이 필드들을 제거하는 compact 변형을 가짐). 길이 n 메시지에서 델타당 O(n) → 총 O(n²) **[I]**. 6000토큰 한 메시지 CPU 90% 관찰(원본 측정)과 일치하는 후보 |
| A2 | **compact 인코더가 정의돼 있으나 호스트가 안 씀**: `AgentWireCompactEventEncoder`(체크포인트 32개마다 전체 메시지)는 정의 파일 밖 사용처 없음 | `event-envelope.ts:25,160-188`; grep 결과 | **[O]** 이미 있는 수정 경로 |
| A3 | `broadcastFrame`은 **소켓 0개여도** `JSON.stringify(frame)`를 먼저 수행 | `websocket-transport.ts:383-388` | **[O]**. 라이프사이클 이벤트 빈도는 낮음(영향 작음 [I]) |
| A4 | 각 `message_update`마다 `connectionIdsWithCapabilities([...])`가 연결 Set을 순회해 새 배열 할당 | `session-runtime.ts:6892`, `:688-696` | **[O]**, 영향 작음 [I] |
| A5 | 수신 `JSON.parse(String(message))`가 WS `message` 핸들러에서 동기 실행, 크기 제한 코드 없음(릴레이는 256KiB 제한, 직접 WS는 없음) | `websocket-transport.ts:232-234`, 릴레이 `relay.ts:3` | **[O]**. 큰 요청 한 번이 TUI 프레임을 막음 **[I]** |
| A6 | `event_replay` 응답은 링 최대 256개(큰 `agent_end` 포함)를 **상한 없이** 한 번에 직렬화·전송 (`directedFrameCeilingBytes: null`) | `websocket-transport.ts:155`, `host.ts:783-793` | **[O]**. 모바일 재접속마다 발생 **[I]** |
| A7 | `session_start`가 await 대상 — 호스트 시작(`hydrate`, 세대 할당 락, `Bun.serve`, endpoint 게시, 이미지 신원 캡처)이 그 안에서 순차 await | `runtime-init.ts:489`, `session-runtime.ts:6988,8407,8414` | **[O]** 순서. 첫 프레임 이전인지는 **[U]** (interactive-mode 호출 순서 미확인) |
| A8 | `reportActivity("active"/"idle")`가 turn마다 인덱스 파일 락+append (`index.append`) 수행 — fire-and-forget이지만 락 대기 시 마이크로태스크/타이머 누적 | `session-runtime.ts:6605,6640`, `host.ts:608-628` | **[O]** 호출. 락 비용은 broker 담당 **[U]** |
| A9 | `RevisionStore.#encode`가 값 단위 `await` 재귀로 큰 쿼리 결과를 청크 직렬화(청크 4MiB, 메모리 한도 16MiB, 스냅샷 TTL 15분, `fsync` 포함) | `revision-store.ts:32-38,619-660,700-716,1160` | **[O]** 구조. await가 모두 이미 해결된 프라미스면 마이크로태스크로만 이어져 타이머/입력을 굶길 수 있음 **[I]** |
| A10 | `stopServer`가 `server.stop(true)`를 최대 250ms 대기(`Promise.race`), `exactUnlink`는 동기 네이티브 호출 | `websocket-transport.ts:87-88,115` | **[O]**. 세션 전환/종료 때만 |
| A11 | `processIncarnation(process.pid)` 동기 호출(네이티브 우선, 실패 시 `/proc` 동기 읽기, Windows는 `Bun.spawnSync(powershell)` 최대 5s) | `session-runtime.ts:8183`, `process-incarnation.ts:127-150,53-58` | **[O]**. Linux/macOS는 미미 **[I]**, Windows 첫 호출 위험 |

### 5.B 전송·클라이언트 실패 지점

| # | 문제 | 근거 | 판정 |
|---|---|---|---|
| B1 | 호스트에 하트비트·유휴 정리 코드 없음. 얼어붙은 TUI와 유휴 TUI를 연결 상태로 구분 불가 | `websocket-transport.ts` 전체, `host.ts:608-628`(활동은 전이 때만) | [O] |
| B2 | 주석은 "호스트가 20s 안에 pong 못 받은 클라이언트를 정리"라 하나, Bun 호스트 코드에는 ping/pong 없음 → 해당 동작은 네이티브 `NotificationServer` 경로 것이거나 Bun 기본 | `session-reconnect.ts:19-21`(주석) | 코드 부재 [O], 실제 동작 [U] |
| B3 | 클라이언트 재접속이 고정 url/token만 사용 → 호스트 재시작(새 포트/토큰) 뒤에는 40s 예산을 전부 `ECONNREFUSED`에 소모하고 `reconnect_exhausted` | `client.ts:312,842`, `session-reconnect.ts:11-45` | [O]. 앱은 discovery를 다시 해야 함 |
| B4 | 호스트가 구연결을 `terminate`로 닫는 순서: stop 시 모든 소켓 terminate 후 서버 stop. 정상 종료 알림 프레임 없음 | `websocket-transport.ts:96-110` | [O] 클라이언트가 종료 원인 구분 불가 |
| B5 | `turn_stream` 델타 유실이 복구 불가이고, 유실 신호(시퀀스)도 없음 (`seq` 없는 프레임) | `session-runtime.ts:5836-5858` | [O] |
| B6 | WS 토큰이 URL 쿼리, 비상수 시간 비교 | `websocket-transport.ts:197` | [O] (루프백 한정이라 영향 낮음 [I]) |
| B7 | endpoint 임시 파일 `<id>.json.<uuid>.tmp`가 쓰기~rename 사이 크래시하면 잔존, 정리 주체 불명 | `websocket-transport.ts:188,325-331` | [O] 잔존 / 정리 [U] |
| B8 | 릴레이: 업스트림 끊김 시 재접속 없이 종료, 다운스트림 쓰기 대기는 10ms 폴링(`waitForWebSocketDrain`) | `relay.ts:102-113,270-290` | [O] |
| B9 | 연결 관련 `onFrame` 처리가 fire-and-forget → 같은 연결의 요청도 병렬 시작(직렬화는 control 체인에서만) | `host.ts:#startHost onFrame`(`void this.#onFrame`) | [O] |

### 5.C 세션 발견·살아 있음 판정·정리 (과제 4)

| 단계 | 방식 | 근거 |
|---|---|---|
| 발견 (파일) | `readdir(.gjc/state/sdk)` → 모든 `*.json` 병렬 읽기, 깨진 파일은 경고로 분리 | `client/discovery.ts:107-132` [O] |
| 살아 있음 (파일 기반) | `stale` 플래그 → `pid` 없음=unknown → `kill(pid,0)`: ESRCH=dead, EPERM=live. **PID 재사용에 취약** | `liveness.ts:15-27` [O] |
| 발견/판정 (브로커 기반) | 인덱스 행 `live` + `heartbeatSessions` (broker 프로세스에서 PID 증거 확인) + incarnation 해시 | `broker.ts:5057-5090`, `lifecycle.ts:6930-6945` [O 경계] |
| 라우터 주기 | 2s 틱 = 인덱스 변경 스탬프 확인 + 전송 부활(`connect()` no-op). 전체 attach/retire 본문은 변경 시 또는 30s idle sweep | `session-router.ts:776,441,1361` [O] |
| 부착 병렬도/타임아웃 | 동시 4, 연결 10s, 시작 대기 5s(초과분은 백그라운드 계속), 종료 대기 5s | `session-router.ts:408,428,425,432` [O] |
| 재생 | 시도 3회(백오프 100ms×2^n), 호스트가 응답 없는 live 전송이면 즉시 장벽 실패 → 2s 틱이 재부착. 재생 대기 정체 10s | `session-router.ts:403-407,2507-2560` [O] |
| 죽은 세션 정리 | 라우터는 부착 해제·알림 구독 해제만. endpoint 파일/인덱스 정리는 broker 수명주기가 identity 일치 후 격리 삭제 | `session-router.ts:2265`(`#retireAttachment`), `lifecycle.ts:5521-5570` [O 경계] |
| 경합 지점 | ① 부착 중 호스트 재시작: `retirementVersions`로 재시도 (`:1687-1701`) ② 같은 세션 부착 직렬화 `attachmentTails` (`:1671`) ③ endpoint 읽기 후 인덱스 재확인 (`#readProvenEndpoint`, 1590 부근 [U 정확 줄]) ④ 호스트 `registerBroker` 시 파일 재검증 (`session-runtime.ts:8205-8221`) | [O] |
| 알림 소비 실패 | 로컬 디스패치 실패 5회 연속이면 구독 포기(`NOTIFICATION_LOCAL_FAILURE_LIMIT`), 전달 시도 3회 | `session-router.ts:453,407` [O] |

### 5.D 수명주기 서비스·세션 생성
- 앱/CLI의 세션 생성·재개는 `AgentDirSessionLifecycleClient.global()`: 호출마다 **`ensureBroker` → 브로커 discovery 읽기 → 새 `SdkClient.connect` → 요청 1건 → close** (`S:lifecycle/broker-client.ts:19-47`) [O]. 호출당 새 연결, 풀링 없음 (지연·브로커 spawn 대기 가능).
- `ensureBroker` 총 예산 = 낡은 브로커 회수 + 시작 락 대기 + 발행 대기 (`S:broker/ensure.ts:690`); 구체 수치 [U].
- 수명주기로 시작된 세션은 지연 준비(`readiness: deferred`) 가능: `session_prepared` → `session_activate` 전까지 control은 `not_activated` (`host.ts:23-36,667-685`) [O].
- 오류 코드 `live_session`/`endpoint_stale` 매핑은 §3.1.

## 6. 개편 제안 (우선순위 순)

| # | 문제 | 바꿀 것 | 기대 효과 | 위험 |
|---|---|---|---|---|
| P1 | 스트림 델타를 연결마다 전체 이벤트로 직렬화 (§5.A1) | `publishContentFrames`에서 **델타 1회만 `AgentWireCompactEventEncoder`(이미 존재, A2)로 컴팩트화**, 한 번 만든 JSON 문자열을 모든 연결에 재사용. 소켓 0개면 건너뜀(`connectionIdsWithCapabilities`가 빈 배열이고 제출자 없으면 현재도 조기 반환됨 `:6905` — 유지) | 델타당 비용 O(n)→O(델타), 6000토큰 CPU·입력 지연 개선 가능 (**미측정 [U]**) | 클라이언트(ACP/MCP/앱)가 `message`/`partial` 전체를 기대하면 호환 깨짐 → `compact` 능력 협상 필요 (`hello.capabilities`로 가능) |
| P2 | 스트림 프레임이 시퀀스 없음 → 유실 감지/복구 불가 (B5) | 스트림 프레임에 연결별 `streamSeq`와 `checkpoint_message`(P1의 체크포인트) 부여 | 모바일 끊김 후 델타 공백 감지 + 체크포인트로 복구 | 프레임 필드 추가(전방 호환) |
| P3 | 호스트 하트비트·유휴/역압 처리 부재 (B1, §3.2) | `Bun.serve websocket`에 `idleTimeout`·`sendPings`·`maxPayloadLength`·`backpressureLimit` 명시, `send()` 반환값(-1/0) 처리해 느린 클라이언트 `close(1013)`. 앱 레벨 `ping/pong` 프레임 또는 호스트 주기 `heartbeat` 이벤트 | 모바일 회선 단절 조기 감지, TUI 메모리 보호, 얼어붙은 호스트 판별 | Bun 옵션 동작은 실행 검증 필요 [U] |
| P4 | `event_replay` 응답 무제한·동기 직렬화 (A6) | 루프백에서도 상한(예: 256KiB~1MiB)을 두고 `boundEventReplayResult`(이미 존재 `host.ts:176`) 사용, 초과분은 gap으로 | 재접속 때 TUI 정지 방지 | 큰 `agent_end` 최종 텍스트 손실 → `turn.result`로 보충 |
| P5 | 직접 WS 요청 크기 무제한 (A5) | `maxPayloadLength` 256KiB로 릴레이와 동일 | 악성/버그 큰 프레임 방어 | 이미지 업로드는 이미 청크(`turn.image.*`)라 영향 작음 |
| P6 | 시작 경로 직렬 await (A7) | 호스트 시작을 `session_start`에서 분리해 **첫 프레임 이후** 비동기 시작, 준비되면 이벤트로 알림 (선택 모드는 이미 브로커 등록이 비동기: `session-runtime.ts:8423`). 세대 할당·hydrate도 백그라운드화 | 시작 첫 프레임(1.4~2.0s) 단축 후보 | 호스트 준비 전 도착 control 처리 필요 (`prepared` 개념 재사용 가능). 효과는 **측정 전 [U]** |
| P7 | 재접속이 고정 url/token (B3) | 클라이언트에 `resolveEndpoint()` 콜백: 재시도마다 discovery 재조회(새 generation/incarnation), 실패 코드 `endpoint_stale`로 즉시 전환 | 호스트 재시작(session_switch) 후 모바일 자동 복구 | 토큰 교체 시 인증 경로 정리 필요 |
| P8 | 오류 `incarnation-bound endpoint is unavailable`가 5가지 원인을 한 문구로 뭉갬 (§3.1) | `endpoint.error.code`(resource_gone/endpoint_stale)와 원인 필드를 `details`에 전달 | 앱에서 재시도 vs 포기 판단 가능 | 오류 문구 계약 변경 (브로커 담당과 조율) |
| P9 | 크래시 시 endpoint 파일 잔존 + PID 기반 `classifyEndpoint` (B7, §5.C) | 호스트에 `process.on("exit")` 동기 정리 + 모바일은 `kill(pid,0)` 대신 브로커 `live` 판정/incarnation 사용 | 유령 세션·PID 재사용 오판 감소 | 브로커 우선 정책과 중복 확인 필요 |
| P10 | 모바일 원격 접속 경로 부재 | 호스트는 127.0.0.1 전용. 앱용 경로는 `gjc sdk serve --socket/--stdio`(로컬) 뿐. 원격은 **별도 중계(예: 데스크톱 측 데몬 → 앱)**와 인증/재개(§4.2) 규약이 필요 | 설계 선결 과제 | 새 보안 경계 |
| P11 | 세션 명령 호출마다 `ensureBroker` + 새 연결 (§5.D) | 앱 쪽 연결 풀/장수명 브로커 클라이언트 | 명령 지연 감소 | 브로커 재시작 때 재연결 로직 필요 |

권장 착수 순서: **P1 → P4/P5 → P3 → P7 → P2 → P6**. P1·P3 외에는 측정 전 효과 확정 불가.

## 7. 미확인 목록 [U]

- Bun `websocket` 기본값(`idleTimeout`, `sendPings`, `maxPayloadLength`, `backpressureLimit`, `send()` 반환값 의미)의 실제 동작 — 실행 검증 필요.
- `message_update` 이벤트의 실제 직렬화 크기(메시지 길이별) — 미측정. 원본 측정(CPU 90%, 입력 p95 79ms)과의 인과는 **추정**.
- `session_start` 훅이 첫 프레임 이전에 대기되는지 (`modes/interactive-mode.ts` 호출 순서 미확인).
- 알림 설정 시(bus 경로) endpoint 파일 작성 주체와 ping/pong 동작 (네이티브 `NotificationServer`) — bus 담당 영역.
- `stale:true` endpoint를 기록하는 코드 (`discovery.ts`는 읽기만) 존재 여부.
- 크래시로 남은 endpoint 파일·`.tmp`를 청소하는 주기 작업의 존재 여부 (broker `heartbeatSessions` 범위 미정독).
- `ensureBroker` 예산 수치 (`STALE_BROKER_RETIREMENT_TIMEOUT_MS` 등), `SessionIndex.open()`의 비용(인덱스 크기 의존).
- `host/session-runtime.ts`(8619줄) 중 읽지 않은 구간(재시도·steer·image·deadline 상세), `host/query/handlers.ts` 대부분, `host/external-permissions.ts`, `host/prompt-image-upload.ts`.
- `acp/adapter.ts`, `mcp/server.ts`, `cli/session-cli.ts`(2627줄), `diagnostics/*`, `lifecycle/service.ts`·`recent-sessions.ts` 본문 — 구조 grep만.
- 이벤트 `kind` 전체 목록과 `tool_activity`/`awaiting_input` 발행 위치(bus 쪽 추정).
- 스레드/워커 사용 여부 (호스트가 전부 메인 스레드라는 증거는 Worker grep을 하지 않아 불완전).
