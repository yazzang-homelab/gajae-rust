# 06. SDK broker 조사 (sdk/broker + agent-wire)

기준: `/root/tmp/gjc-native/upstream` 0.20.0. 경로는 `packages/coding-agent/src/` 기준 상대 경로. 표기: **[O]** observed(직접 확인), **[I]** inferred(추정), **[U]** unknown.

## 0. 핵심 요약

- "broker"는 이름이 두 개다. 둘은 별개 구성요소다.
  - **SDK broker 데몬** (`sdk/broker/`): agent-dir 하나당 하나 뜨는 별도 프로세스. 세션 생성·종료·목록·endpoint 조회만 맡는 **제어면**이다. 이벤트 스트림, ask 질문, 승인 응답은 **지나가지 않는다** [O] (`sdk/broker/transport.ts:10-31` 허용 연산 전부가 lifecycle/조회/restart/`session.control`/`task.dag`).
  - **WorkflowGateBroker** (`modes/shared/agent-wire/workflow-gate-broker.ts`): 세션 호스트 **프로세스 안**의 라이브러리 객체. ask 질문과 승인·실행 게이트의 영속·멱등·1회 전진을 맡는다 [O] (`session/agent-session.ts:15590-15597`).
- 클라이언트가 세션과 대화하려면 ① broker에서 `session.get_endpoint`로 세션 host의 url+token을 받고 ② 세션 host에 직접 WebSocket을 연다 [O] (`sdk/broker/broker.ts:5065-5088`, `5123-5156`). 따라서 모바일·텔레그램 연동의 ask/승인 경로 신뢰성은 broker 데몬이 아니라 **세션 host + gate store**가 정한다.
- broker 데몬의 상태는 전부 **파일**(JSONL, JSON, 디렉터리 잠금)이다. SQLite 없음 [O] (`sdk/broker/session-index.ts:302-304`, `lifecycle-ledger.ts:318`, `spawn-authority.ts:714`).

## 1. 범위와 읽은 파일

| 파일 | 줄 수 | 역할 | 읽은 정도 |
|---|---|---|---|
| sdk/broker/broker.ts | 6100 | `Broker` 클래스: 시작·종료·교체·요청 분기·heartbeat | 핵심 경로 정독 |
| sdk/broker/transport.ts | 190 | loopback WebSocket 서버, 프레임 검증 | 전체 |
| sdk/broker/discovery.ts | 677 | `sdk/broker.json` 발행·heartbeat·restart intent | 형식·검증 정독 |
| sdk/broker/ensure.ts | 2112 | 클라이언트 쪽 "없으면 띄우기"(spawn 잠금, trampoline) | 흐름 정독, 세부 훑음 |
| sdk/broker/daemon-entry.ts | 402 | 교체(successor) 기동 | 앞 140줄 + 개요 |
| sdk/broker/session-index.ts | 2919 | 세션 등록부(JSONL 이벤트 로그+스냅샷) | 구조·상수·잠금 정독 |
| sdk/broker/lifecycle-ledger.ts | 1267 | 멱등 원장(JSONL) | `begin`·open 정독 |
| sdk/broker/spawn-authority.ts | 1254 | `session.spawn` 클레임 저널 | 타입·상태 정독 |
| sdk/broker/lifecycle.ts | 9441 | create/fork/resume/close/delete 실행 | 시그니처·deadline·sweep만 |
| sdk/broker/identity.ts | 101 | 멱등 키 HMAC | 전체 |
| sdk/broker/operation-receipt-ledger.ts | 153 | clientRef 영수증 | 앞 60줄. 호출처는 broker 디렉터리 밖(미확인) |
| sdk/broker/publication-liveness-watchdog*.ts | 260+52 | worker 스레드 하드 종료 감시 | 앞부분만 |
| sdk/broker/managed-task-dag.ts, managed-task-verification.ts | 1930/642 | `task.dag` 관리형 작업 그래프 | 머리말만 (범위 밖 판단) |
| sdk/broker/{spawn-substrate,spawn-authority,master-capability,hop,startup-*,broker-exit*,…}.ts | 합 약 5000 | 보조 | 미독 또는 머리말 |
| sdk/lifecycle/broker-client.ts | 81 | 클라이언트 호출 래퍼 | 전체 |
| sdk/client/client.ts | 1196 | `SdkClient` | `broker_request`·timeout 상수만 |
| modes/shared/agent-wire/workflow-gate-broker.ts | 1860 | 게이트 broker·emitter·store | 핵심 정독 |
| modes/shared/agent-wire/{approval-gate,deep-interview-gate}.ts | 160/303 | 승인·질문 게이트 매핑 | approval 앞부분 |
| modes/shared/agent-wire/{event-envelope,event-contract}.ts | 216/170 | 프레임 봉투, seq | 전체 |
| modes/shared/agent-wire/{workflow-gate-types,workflow-gate-schema,event-observation}.ts | 421/353/431 | 타입·스키마·관찰 | 머리말만 |
| tools/ask.ts | 2176 | ask 도구의 gate 경유 대기 | 995-1050, 1470-1510 |

미독 상세(lifecycle.ts 본문 약 9000줄, spawn-substrate, hop, managed-task-*)는 §6에 적는다.

## 2. 구조

### 2.1 프로세스 모델 [O]

| 프로세스 | 수 | 시작 주체 | 근거 |
|---|---|---|---|
| broker 데몬 (`broker-internal`) | agent-dir당 1 | 첫 클라이언트의 `ensureBroker`가 detached로 spawn | `sdk/broker/ensure.ts:1935-1941`, `1541-1680` |
| 세션 host (`session-host-internal`) | 세션당 1 | broker lifecycle(`session.create` 등) 또는 사용자 `gjc` | `sdk/broker/runtime.ts:11-15`, `sdk/host/session-runtime.ts:8178-8180` |
| watchdog worker 스레드 | broker당 1 | broker.start | `sdk/broker/publication-liveness-watchdog.ts:1-30`, `broker.ts:4540` |
| exit-record writer worker | 종료 때 | `#complete` | `sdk/broker/broker-exit-writer-worker.ts:1-40` |

- `GJC_SDK_BROKER_AUTOSTART=0`이면 클라이언트는 spawn 없이 attach만 한다 (`ensure.ts:1916-1933`).
- 운영자가 `gjc sdk broker run`으로 띄운 broker는 스스로 종료하지 않는다. 자동 시작 broker만 `reapWhenAbandoned` (`broker.ts:187-199`, `commands/sdk.ts:2289`).
- 플랫폼별 기동: windows-hop / posix-trampoline / darwin-trampoline / direct (`ensure.ts:1585-1640`).
- 클라이언트 연결은 요청마다 짧게 연결→1요청→close다. 상주 연결 구독 모델이 아님 [O] (`sdk/lifecycle/broker-client.ts:22-40`). broker는 클라이언트 수를 `#clients` 집합으로만 센다 (`transport.ts:77`).

### 2.2 broker가 중개하는 것 [O]

| 대상 | 방식 | 근거 |
|---|---|---|
| 세션 inventory | 세션 호스트가 index 파일에 직접 `host_registered/heartbeat/unregistered`를 append, broker는 읽고 합성 | `session-index.ts:28-36`, `host/session-runtime.ts:8180` |
| 세션 수명 | `session.create/fork/resume/close/delete/reconcile_uncertain` | `transport.ts:13-23`, `lifecycle.ts:8989` |
| endpoint 전달 | `session.get_endpoint`가 세션별 endpoint 파일의 url+token을 반환 | `broker.ts:5123-5156` |
| 운영자 abort | `session.control`만 지원, 현재 `turn.abort` 하나 | `broker.ts:5228-5292` |
| 자식 세션 spawn(마스터 권한) | `session.spawn`, 클레임 저널 | `broker.ts:1834`, `spawn-authority.ts:6-30` |
| 모델 해석 | `model.resolve` | `broker.ts:5694` |
| 작업 그래프 | `task.dag` | `broker.ts:2032` |
| 승인·ask·워크플로 게이트 | **중개 안 함** (세션 안 gate broker가 담당) | §2.5 |

### 2.3 시작 절차 [O] (`Broker.start`, `broker.ts:4327-4598`)

1. ledger 버전 검증 + 기존 discovery 읽기.
2. `sdk/broker.lock/` 디렉터리를 `mkdir`로 생성해 소유권 획득 (`broker.ts:4185-4230`). 안에 `owner.json`(ownerId, pid, incarnation, ownerHostId, rootDigest).
3. 충돌 시: 살아있는 discovery가 있으면 양보하고 종료(exit 0). 잠금 소유자가 살아있고 discovery 없으면 최대 대기 후 거부. 죽었으면 stale 잠금 reclaim (`broker.ts:4343-4400`).
4. restart intent 확인 → `SessionIndex.open` → `ledger.open` → `SpawnAuthorityStore.open` → 클레임 복구(`#recoverSpawnClaims`) → 관리형 작업 복구.
5. `BrokerTransport.start()`로 `127.0.0.1` 임의 포트 listen, 32바이트 hex 토큰 생성.
6. 세션 heartbeat 체크포인트 1회 후 `publishBrokerDiscovery` (`sdk/broker.json` tmp→fsync→rename→dir fsync, 0600) 후 native retained 핸들 획득.
7. `setInterval` 주기: `min(5000ms, ttl/3)`마다 publication 감시, spawn 고아 정리, 방치 정리 (`broker.ts:4549-4560`).

### 2.4 종료·교체 절차 [O]

- 종료 원인: `broker.shutdown` 요청, 신호, 방치(120초), 소유권 상실(lost-root), liveness 타임아웃, restart 커밋 (`broker.ts:4912-5063`, `broker-exit.ts`).
- 종료 순서: 종료 기록 파일 쓰기(1~2초 제한) → transport 정지 → 진행 중 요청 `allSettled`(lost-root는 2초 상한) → 소유 시 discovery unlink + 잠금 해제 (`broker.ts:4950-5010`).
- **교체(restart)는 3단계 intent 프로토콜**: `broker.prepare_restart`(새 요청 차단·admitted 대기·`sdk/broker.restart.json` prepared 기록, 최대 30초 lease) → `broker.commit_restart`(committed로 재기록, 0ms 뒤 `#complete("owned-root","restart-committed")`) → 후임이 `GJC_BROKER_RESTART_REQUEST` 환경변수로 기동해 intent를 clear (`broker.ts:4630-4741`, `daemon-entry.ts:176-246`, `discovery.ts:372-410`).
- 교체 거부 조건 `#restartBusy`: **살아있는 세션이 하나라도 있으면 busy** (`broker.ts:4624-4629`). 즉 세션이 떠 있는 동안은 정상 교체 불가 [O].

### 2.5 승인·ask·워크플로 게이트 (세션 안) [O]

- 세션마다 `BrokerWorkflowGateEmitter` + `WorkflowGateBroker` 1쌍. 저장소는 영속 세션+endpoint 공개일 때 `FileGateStore(<stateDir>/workflow-gates.json)`, 아니면 `MemoryGateStore` (`session/agent-session.ts:15585-15597`).
- 단계: `deep-interview`/`ralplan`/`ultragoal`, 종류: `question`/`approval`/`execution` (`workflow-gate-types.ts:5-14`). gate_id = `wg_<run8>_<stage>_<seq6>` (`workflow-gate-broker.ts:1576-1596`).
- ask 도구 분기: 화면(TUI) 있으면 로컬 선택기, 없고 answer source도 없으면 gate emitter로 `emitGate` 후 응답 대기 (`tools/ask.ts:996-1011`, `1493-1497`).
- 프레임 종류: `ready, event, response, ui_request, permission_request, host_tool_call, host_uri_request, reset, workflow_gate, error` (`event-contract.ts:134-149`). 봉투 `{protocol_version:2, session_id, seq, frame_id, correlation_id?, type, payload}` (`event-contract.ts:154-166`). 게이트 프레임의 correlation_id는 gate_id (`event-envelope.ts:209-215`).

## 3. 외부 계약

### 3.1 broker 와이어 (WebSocket, protocolVersion 3) [O]

| 방향 | 프레임 | 필드 | 근거 |
|---|---|---|---|
| 서버→클라 | `broker_hello` | `protocolVersion:3` | `transport.ts:104` |
| 클라→서버 | `broker_request` | `id`(필수), `operation`, `input`(객체 필수), `idempotencyKey?` | `transport.ts:34-40`, `130-160` |
| 서버→클라 | `broker_response` | `id`, `ok`, `result` 또는 `error{code,message}` | `transport.ts:58-60` |

- 접속: `ws://127.0.0.1:<port>/?token=<hex>`. 토큰은 `timingSafeEqual`(sha256 다이제스트)로 비교 (`transport.ts:42-48`, `94`). 업그레이드 아닌 요청은 426, 토큰 불일치 401.
- 한도: 프레임 4MiB 초과 거부(`payload_too_large`), 소켓 maxPayload 8MiB (`transport.ts:8`, `101`, `122`).
- 허용 연산(20개): `broker.diagnostics, session.list, session.get_endpoint, session.create, session.fork, session.resume, session.close, session.delete, session.reconcile_uncertain, session.lookup, broker.shutdown, broker.status, broker.prepare_restart, broker.commit_restart, broker.cancel_restart, session.control, broker.lookup_lifecycle, model.resolve, session.spawn, task.dag` (`transport.ts:10-31`). 연산 이름은 소스 그대로.
- 오류 코드(관찰된 것): `invalid_input, unknown_operation, payload_too_large, unavailable, broker_restarting, broker_restart_in_progress(ensure 쪽), resource_gone, endpoint_stale, operator_control_unsupported, terminal_uncertain, idempotency_conflict` (`transport.ts:125-185`, `broker.ts:5170-5260`, `lifecycle-ledger.ts:1040-1068`). 전체 목록은 `broker.ts:266` `BrokerErrorCode`에 있으나 미정독 [U].
- 클라이언트 기본 요청 timeout 10초 (`sdk/client/client.ts:82`), 재연결 기본 3회, broker 내부의 세션 제어 호출은 0회 (`client.ts:337`, `broker.ts:5251-5255`).

### 3.2 파일 형식 (agent-dir = `<agentDir>/sdk/…`) [O]

| 파일 | 형식 | 쓰기 방식 | 근거 |
|---|---|---|---|
| `broker.json` | JSON 1줄: version, protocolVersion:3, packageGeneration, runtime, ownerId, pid, incarnation, host, port, url, token, startedAt, heartbeatAt(13자리 고정폭), restartRequestId?, rootDigest | tmp→fsync→rename→dir fsync, 0600. 이후 heartbeat는 native retained 핸들로 in-place | `discovery.ts:372-402`, `452-478` |
| `broker.lock/owner.json` | 디렉터리 잠금 + 소유자 JSON | `mkdir` 원자성 + `wx` | `broker.ts:4185-4210` |
| `broker.restart.json` | `{requestId, lease, expiresAt, phase}` | native 핸들 | `discovery.ts:406-411` |
| `broker.identity` | 64hex 키, 멱등 키 HMAC용 | tmp→`link` 원자 발행 | `identity.ts:12-45` |
| `sessions/index.jsonl` | 세션 이벤트 로그, 행마다 checksum(sha256) | append, 4MiB에서 snapshot 회전 | `session-index.ts:139-181`, `299-304`, `373` |
| `sessions/index.snapshot.json` | `{version:4, indexSeq, events}` | 회전·compaction | `session-index.ts:2222-2230` |
| `sessions/index-audit.jsonl` | 거부 행 감사 | append, 회전 `.1` | `session-index.ts:304` |
| `lifecycle-ledger.jsonl` | 멱등 원장 행 | append, 상한 64MiB/행 8MiB/10,000행 | `lifecycle-ledger.ts:150-155`, `318` |
| `spawn-authority.jsonl` | 클레임 저널(HMAC 키 사용) | append | `spawn-authority.ts:676-700`, `714` |
| 세션별 `<stateRoot>/sdk/<sessionId>.json` | endpoint(url, token, pid …) | 호스트가 씀 | `broker.ts:5130-5140` |
| 세션별 `workflow-gates.json` | `{version:1, counters, gates, runtimeInstanceId}` | 전체 재기록 | `workflow-gate-broker.ts:652`, `1106-1130` |
| `.corrupt-<ts>` | 손상 gate store 격리 | rename | `workflow-gate-broker.ts:1092-1100` |

### 3.3 환경 변수·설정 [O]

| 이름 | 효과 | 근거 |
|---|---|---|
| `GJC_SDK_BROKER_AUTOSTART=0` | attach 전용 | `ensure.ts:1916` |
| `GJC_BROKER_RESTART_REQUEST` | 후임 broker가 intent id 인수 | `daemon-entry.ts:194`, `commands/sdk.ts:1837` |
| `GJC_BUILD_ID` | 진단용 빌드 id | `broker.ts:1712` |
| `GJC_ASK_ANSWER_DEADLINE_MS` | headless ask 답변 상한(미설정=무제한) | `tools/ask.ts:153-158` |
| `GJC_AGENT_DIR` | host-internal 필수 | `commands/sdk.ts:670` |
| 설정 `ask.timeout`(초, 0=끔) | TUI ask 타임아웃(plan mode면 무시) | `tools/ask.ts:1405-1410` |

### 3.4 주요 시간 상수 [O]

| 상수 | 값 | 근거 |
|---|---|---|
| discovery heartbeat TTL | 15 s | `discovery.ts:371` |
| publication 감시 주기 | 5 s (상한) | `broker.ts:1486` |
| publication 손실 grace / 모호 grace / liveness grace | 15 s / 120 s / 60 s | `broker.ts:1487,1495,1510` |
| 방치 종료 grace / 마스터 고아 grace | 120 s / 120 s | `broker.ts:681-682` |
| 세션 heartbeat 간격 / dead-host 침묵 | 60 s / 600 s | `session-index.ts:375-377` |
| 세션 index 잠금 | 재시도 600×100ms(≈60 s) | `session-index.ts:809-813` |
| ensure 전체 discovery 예산 | 5+9+15=약 29 s | `ensure.ts:681-690` |
| session.control 호출 | 10 s | `broker.ts:1084` |
| 종료 기록 쓰기 | 1 s(신호 2 s) | `broker.ts:1516-1517` |
| session.list 커서 | TTL 15분, 최대 32개 | `broker.ts:501-502`, `5294-5311` |
| dead 등록 sweep | 60 s, 회당 64개 | `lifecycle.ts:9358-9366` |
| 파일 보존 | 세션 index 30일/25,000행 | `session-index.ts:378-379` |

## 4. 메시지·순서·중복·재전송

### 4.1 broker ↔ 클라이언트

- 순서: 요청은 `id`로 상관. 한 소켓에서 `message` 핸들러가 `void`로 병렬 실행되어 **응답 순서 보장 없음**, id로만 매칭 [O] (`transport.ts:114`, `130`).
- 같은 대상의 변경 연산은 `#chains`(target별 Promise 체인)로 직렬화 [O] (`broker.ts:5240-5247`, lifecycle 분기 `5842`).
- 멱등: 변경 연산은 `idempotencyKey`→ HMAC 신원(`broker.identity` 키) → ledger 행. 응답 분류: `new / replay(terminal 응답 재사용) / idempotency_conflict(요청 해시 다름) / terminal_uncertain / in_progress(→ `broker_restarting` 오류)` (`lifecycle-ledger.ts:1013-1070`, `broker.ts` 응답 매핑 `5947`).
- `session.control`은 키 필수(≤128B, 제어문자 금지), 호스트에 `turn.abort`를 `confirm:true`+같은 키로 전달 (`broker.ts:5228-5290`).
- 재전송 정책: broker는 클라이언트 요청을 **서버 측에서 재전송하지 않는다**. 클라이언트는 같은 키로 재시도해야 replay가 성립한다. `session.spawn`은 키가 있을 때만 replay (`client.ts:640대 주석`).
- 이벤트·ask는 broker 경로가 아님. 아래 4.2.

### 4.2 세션 host ↔ 클라이언트 (agent-wire, broker가 주소만 알려줌)

| 항목 | 규칙 | 근거 |
|---|---|---|
| 순서 | 세션별 `seq` 1부터 단조 증가, 프레임마다 `frame_id`(UUID) | `event-envelope.ts:88-124` |
| 상태 보존 | `AgentWireFrameSequencer.#seq`는 **메모리만**. 호스트 재시작 시 1로 되돌아감 | `event-envelope.ts:92` [I: 영속화 코드 미발견] |
| 델타 압축 | `message_update`는 델타만, 32번째마다 전체 메시지 checkpoint | `event-envelope.ts:23`, `176-199` |
| 게이트 상관 | `workflow_gate` 프레임 correlation_id = gate_id | `event-envelope.ts:209-215` |
| 게이트 응답 멱등 | `idempotency_key` + 본문 해시(`answerHashOf`) | `workflow-gate-broker.ts:1652-1700` |

### 4.3 게이트 응답 멱등 표 [O] (`resolveUnlocked`, `workflow-gate-broker.ts:1652-1790`)

| 기존 상태 | 요청 | 결과 |
|---|---|---|
| 없음/quarantined | 아무것 | `unknown_gate` |
| accepted | 같은 키+같은 본문 | 같은 runtime·계속 가능이면 저장된 resolution 반환(`idempotent_replay`). 다른 runtime이거나 continuation 손실이면 `unknown_gate`(replay_unproven) |
| accepted | 같은 키+다른 본문 | `idempotency_conflict` |
| accepted | 키 없음/다른 키 | `already_resolved` |
| pending | 스키마 위반 | `rejected` 반환, gate는 pending 유지 |
| pending | 유효 | accepted 영속 → finalize → terminalize → `advance` → `advanced:true` 영속 → `completeAccepted`(waiter resolve) |

- 게이트별 잠금은 프로세스 내 Promise 체인 `withGateLock` (`workflow-gate-broker.ts:1301-1313`).
- 영속 순서가 핵심: pending 영속 후 emit (`1576-1626`), accepted 영속 후 advance (`1740-1775`).

## 5. 실패·복구와 알려진 취약점

### 5.1 상황별 진행 중 요청의 운명 [O]

| 상황 | ask·승인 대기(세션 안) | lifecycle 요청(broker) |
|---|---|---|
| 클라이언트 끊김 | 영향 없음. gate는 pending으로 남고 `onGateEmitted` 구독이 다시 붙으면 pending을 재방출 (`workflow-gate-broker.ts:248-252`) | 응답 유실. 같은 키로 재시도하면 ledger replay |
| 세션 host 재시작/프로세스 교체 | 새 runtimeInstanceId가 이전 소유의 pending/accepted-미전진 gate를 전부 `quarantined`(`orphaned_after_process_restart`/`accepted_unadvanced_after_process_restart`) 처리. **답을 받을 수 없음** (`workflow-gate-broker.ts:1170-1200`) | — |
| 같은 세션 안에서 emitter 교체 | 이전 emitter `fence()`가 waiter를 reject하고 continuation 해제 (`workflow-gate-broker.ts:293-308`, `session/agent-session.ts:15640-15660`) | — |
| broker 데몬 종료/교체 | **영향 없음**(게이트는 broker 소관 아님). 단 `session.get_endpoint`·`list`·`create`는 순간 실패 | 종료 중 요청은 `allSettled`로 마무리 후 transport 정지. 새 요청은 `unavailable`/`broker_restarting` (`broker.ts:5000대`, `5488-5494`, `5544`) |
| broker 크래시(요청 도중) | 영향 없음 | ledger가 `accepted`면 재시도 시 `new`, `effect_started` 이후면 `in_progress`/`terminal_uncertain`. 시작 시 `open()`이 비종결 행을 `terminal_uncertain`로 봉인 (`lifecycle-ledger.ts:1062-1068`, `open` 후반) |
| 크래시 후 spawn 클레임 | `substrate_starting`→`uncertain`, `authority_active`→검증 후 `seed_prepared` 또는 `uncertain` | (`broker.ts:3323-3377`) |
| gate 저장 쓰기 불확실(rename 후 fsync 실패) | `GateStoreWriteError("uncertain")`이면 해당 gate를 quarantine, 이후 재로딩 | `workflow-gate-broker.ts:1106-1136`, `1637-1650` |
| `completeAccepted` 실패(advanced 영속 후) | 메모리 `#continuationLost`에 기록, 같은 키 재시도는 `accepted_incomplete`로 내려 가짜 성공 방지 | `workflow-gate-broker.ts:1299`, `1346-1380` |
| 텔레그램 selected ack | 8초/10초 데드라인, 초과 시 `unknown/host_timeout`로 기록 후 진행 | `workflow-gate-broker.ts:427-437`, `511-518` |

### 5.2 알려진 취약점 (근거 줄 포함)

| # | 유형 | 지점 | 근거 | 확인 |
|---|---|---|---|---|
| V1 | 무한 대기 | headless ask는 `GJC_ASK_ANSWER_DEADLINE_MS` 미설정 시 `null` → 답이 영영 안 와도 대기. 앱·봇이 죽으면 세션 턴이 멈춤 | `tools/ask.ts:153-158`, `1024-1026` | O |
| V2 | 무한 대기 | `emitGate`의 waiter는 signal이 없으면 timeout이 없다 | `workflow-gate-broker.ts:194-246` | O |
| V3 | 응답 유실 | 호스트 재시작 시 pending 게이트는 복구가 아닌 quarantine. 모바일이 답을 보내도 `unknown_gate`. 질문을 새로 던지려면 모델이 다시 ask해야 함 | `workflow-gate-broker.ts:1170-1200`, `1672-1676` | O |
| V4 | 응답 유실 | `seq`가 메모리 전용이라 재시작 후 재접속 클라이언트의 `seq` 커서가 의미를 잃음. 재생(replay) 저장소 흔적 없음 | `event-envelope.ts:92` | I |
| V5 | 이중 처리 | `FileGateStore`는 프로세스 내 잠금뿐, **다중 프로세스 쓰기 잠금 없음**. 같은 세션 store를 두 프로세스가 열면(재시작 겹침) 서로 전체 파일을 덮어씀(last-writer-wins) | `workflow-gate-broker.ts:1058-1136` | I(잠금 코드 부재는 O) |
| V6 | 성능·프리징 | gate store 변경마다 **전체 JSON을 pretty-print 후 `fsync` 2회**(파일+디렉터리)를 **동기** 호출. 이벤트 루프 블록. 게이트당 `nextSeq`,`put`이 여러 번 | `workflow-gate-broker.ts:1106-1130`, `1146-1160` | O |
| V7 | 메모리·디스크 증가 | accepted gate 기록을 지우는 경로 없음, `gates` 맵이 계속 커짐(조회 응답만 32개로 제한) | `workflow-gate-broker.ts:41`, `1555` | I |
| V8 | 이중 처리 | gate 잠금 `gateLocks`는 단일 프로세스 한정 | `workflow-gate-broker.ts:1301-1313` | O |
| V9 | 프리징 | broker 메인 스레드가 15초 이상 막히면 `broker.json` heartbeat가 끊겨 클라이언트가 broker를 죽은 것으로 판단하고 새 broker를 띄우려 함. 방어책은 worker 감시 후 하드 종료 | `discovery.ts:371`, `broker.ts:4549-4570`, `publication-liveness-watchdog.ts` | O(방어), I(실제 발생) |
| V10 | 경합·프리징 | 세션 index 잠금을 머신 전역 파일 잠금으로 모든 `gjc` 시작·heartbeat·broker가 공유. 재시도 최대 약 60초. 긴 소유자는 신규 시작을 굶김(코드 주석이 인정) | `session-index.ts:806-813`, `1989-1991`, `9358-9366` 주석 | O |
| V11 | 성능 | heartbeat 체크포인트가 5초 주기마다 index 잠금·재생을 수행. 인덱스가 커지면 시작·`session.list`마다 재파싱 | `broker.ts:4829-4844`, `session-index.ts:1457-1470` | I |
| V12 | 이중 처리/오탐 | 교체 불가 조건이 "살아있는 세션 1개 이상": 업데이트 때 broker 교체가 세션 종료 없이는 안 됨. 대신 stale 판정은 세대(packageGeneration) 불일치 때 `retireUnusableBroker` 경로로 5초 안에 강제 폐기될 수 있음 | `broker.ts:4624-4629`, `ensure.ts:1441-1486` | I(강제 폐기 조건 미정독) |
| V13 | 무한 대기 후보 | `#chains` 체인은 앞 작업이 안 끝나면 뒤 요청이 영원히 대기. lifecycle은 deadline 있으나 `session.control`은 호출 timeout만 있고 앞선 호출이 `finally`로 release함(안전). 그 외 연산의 체인 hang 가능성 미확인 | `broker.ts:5240-5290` | U |
| V14 | 응답 유실 | `broker.shutdown`은 응답 전송 후 25ms 뒤 정지. 백프레셔면 drain 이벤트까지 대기하나 drain이 안 오면 정지가 시작되지 않을 수 있음 | `transport.ts:170-188` | I |
| V15 | 누수 | 클라이언트 종료 없이 사라진 broker는 120초 grace 뒤 스스로 종료하나, 이는 자동 시작본만 해당. 감독 서비스본은 영구 상주 | `broker.ts:3980-4001`, `187-199` | O |
| V16 | 보안 | broker 토큰을 가진 로컬 프로세스는 `session.get_endpoint`로 모든 세션의 endpoint 토큰(=세션 완전 제어)을 얻는다. 토큰은 0600 파일 `broker.json` | `broker.ts:5123-5156`, `discovery.ts:452-478` | O |
| V17 | 순서 | 소켓에서 요청을 병렬 처리. 같은 소켓의 두 요청 응답 순서가 바뀔 수 있음. 클라이언트는 id로 구분하므로 정확성 영향은 낮음 | `transport.ts:114` | O |
| V18 | 설계 위험 | `session.control`은 호출마다 세션 endpoint에 새 WebSocket을 열고 닫음(연결 재사용 없음) | `broker.ts:5251-5283` | O |

## 6. 개편 제안 (우선순위 순)

| # | 문제 | 바꿀 것 | 기대 효과 | 위험 |
|---|---|---|---|---|
| P1 | V1/V2 ask·승인이 앱이 사라져도 무한 대기 | 게이트에 **만료 시각(expires_at)** 과 **상태 가시화** 도입. 기본 답변 상한(예: 24h)과 푸시 재알림 훅. 만료 시 `expired` 터미널 상태로 영속하고 모델에 "미응답"을 명시 전달 | 모바일·봇 단절 때 세션이 영구 정지하지 않음 | 기존 장기 대기 워크플로 의존 시 동작 변경. 설정 가능한 기본값 필요 |
| P2 | V3/V4 호스트 재시작 시 pending 게이트 소실, seq 초기화 | gate와 이벤트 **영속 로그**(append-only, 세션별 seq 영속) 기반 **재개 가능 구독**(`last_seq` 재생). 재시작 후 pending 게이트를 quarantine 대신 "재요청 필요(re-ask)" 상태로 유지하고 앱에 노출 | 앱이 재접속해도 질문·승인이 이어짐 | 로그 크기 관리, 스키마 버전 상향. 질문 의미가 재시작 사이 바뀌지 않는지 검증 필요 |
| P3 | V6 gate store 동기 전체 재기록 | 게이트 변경을 **JSONL append + 주기 compaction**으로 변경, `fsync`는 배치. 동기 호출이면 별도 스레드/비동기로 분리 | 메인 이벤트 루프 블록 제거. TUI 프리징 완화(키 입력 p95 영향) | 내구성 보장 경계가 바뀜(커밋 의미를 문서화해야 함) |
| P4 | V5/V8 다중 프로세스 gate store | store에 파일 잠금(소유자 pid·incarnation) 또는 세션 host 단일 소유 보장(이미 다른 호스트가 열고 있으면 거부) | 재시작 겹침 때 이중 기록 방지 | 잠금 고착 복구 로직 필요(기존 `config/file-lock` 재사용 가능) |
| P5 | V10/V11 머신 전역 index 잠금과 5초 heartbeat | 세션 등록을 파일 잠금 대신 **broker 단일 작성자**(소켓 RPC)로 이관하거나 호스트별 파일로 샤딩(`sessions/<id>.json`). heartbeat는 호스트 PID 생존 확인(경량)과 분리 | 다수 세션·다수 `gjc` 시작 시 경합·시작 지연 감소 | 호스트가 broker 없이도 등록되던 현 보장이 깨짐. 마이그레이션 필요 |
| P6 | 이벤트가 broker를 우회, 클라이언트마다 호스트 직결 | 앱·텔레그램·디스코드용 **단일 구독 허브 연산**(`session.subscribe` 류)을 broker 또는 별도 bus 프로세스에 추가: 알림 팬아웃, 재생, 다중 클라이언트 | 연동 클라이언트가 호스트 토큰을 직접 들지 않아도 됨. 권한 분리 가능 | broker 부하·장애 영향 증가. 보안 모델 재설계 |
| P7 | V16 broker 토큰 하나가 모든 세션 제어권 | 클라이언트별 **범위 한정 토큰**(세션·권한 목록·만료)을 broker가 발급. `get_endpoint`는 호스트 토큰이 아니라 위임 토큰 반환 | 모바일 앱 분실·유출 때 피해 범위 축소 | 호스트 쪽 토큰 검증 변경 필요 |
| P8 | V12/V14/V18 교체·종료 경로의 복잡도 | 세션이 있어도 교체 가능한 **무중단 교체**(호스트는 broker 없이 동작, broker는 index 재구성) 규약 확정. `session.control`용 연결 풀 | 업데이트 때 세션 강제 종료 불필요 | 규약·테스트 범위 큼. 우선 P1~P4 안정화 뒤 |
| P9 | broker 코드 규모(약 3.2만 줄)와 보안 사다리 | 필요한 보증(원자 발행, 신원 검증, 멱등)별로 모듈을 문서화하고, SDK 개편 시 연산 표면(§3.1 20개)을 계약 테스트로 고정 | 개편 중 회귀 방지 | 문서·테스트 선행 비용 |

## 7. 미확인 목록

| 항목 | 이유 |
|---|---|
| `lifecycle.ts` 본문 9000여 줄(create/fork/resume의 실제 host spawn, worktree 준비, cleanup 증거 흐름) | 시그니처·deadline·sweep만 읽음 |
| `broker.ts:266` `BrokerErrorCode` 전체와 `normalizeBrokerInput`(866-1257) 입력 검증 규칙 | 미정독 |
| `spawn-substrate.ts`, `hop.ts`, `master-capability.ts`, `startup-*.ts`, `broker-exit*.ts` 세부 | 머리말만 |
| `managed-task-dag.ts`·`managed-task-verification.ts`(`task.dag`) 동작 | SDK 범위 밖 판단으로 미독 |
| `operation-receipt-ledger.ts` 호출처 | broker 디렉터리 안에는 없음(검색 결과 없음). 세션 host 쪽 사용 여부 미확인 |
| `workflow-gate-schema.ts`, `deep-interview-gate.ts` 검증 상세, `event-observation.ts` 맵핑 | 머리말만 |
| 세션 host 쪽 WebSocket 서버(재접속·replay·`ui-responses` endpoint) 구현 | 담당 영역이 다름(다른 문서). 이 문서에서는 seq 영속 부재만 추정 |
| 네이티브 모듈 `@gajae-code/natives`의 retained publication, exact unlink 동작 | Rust 측 미독 |
| 클라이언트 `SdkClient` 재연결·replay 세부 | 상수만 확인 |
| V5(다중 프로세스 gate store 경합)의 실제 발생 빈도, V9 실제 프리징 사례 | 실행 금지로 측정 불가 |
