# SDK 브로커 재구현 조사와 계획 (읽기 전용)

경로 약칭: `U/` = `upstream/packages/coding-agent/src/`, `N/` = `gjcn/crates/`, `P/` = `parity/`. 줄 번호는 이번 조사에서 직접 확인한 것이다. 파일은 고치지 않았고, 프로세스도 띄우지 않았으며, 운영 `/root/.gjc`는 읽기만 했다.

## 0. 요약
- 원본 브로커는 agent-dir 하나당 하나만 뜨는 루프백 WebSocket 서비스다. 세션 목록, endpoint 중개, 수명 주기(create/resume/fork/close/delete), 제어 전달을 맡는다.
- 세션 **등록은 브로커 RPC를 거치지 않는다.** 각 호스트가 공유 색인 `sdk/sessions/index.jsonl`에 파일 잠금을 걸고 직접 쓴다. 브로커는 이 색인을 읽어서 답한다.
- 재구현에는 브로커 *클라이언트*(gjc-sdk)만 있다. 브로커 서버, 색인 쓰기, `gjcn sdk` 명령은 없다. 재구현 호스트가 색인에 등록하지 않으므로 원본 브로커, ACP, 앱, 원본 채팅 데몬 어디에서도 Rust 세션이 보이지 않는다.
- Rust 사이드카(bridge, 텔레그램, 디스코드)는 브로커를 쓰지 않고 `<cwd>/.gjc/state/sdk/*.json`을 직접 읽는다. gjc-mobile만 원본 `gjc --mode=acp`와 `gjc sdk session raw`를 거쳐 간접적으로 원본 브로커에 의존한다.
- **순서의 근거**: 공유 상태층(파일 잠금과 색인)과 호스트 등록을 먼저 만들면, Rust 브로커가 없어도 *원본 브로커*를 기준으로 Rust 호스트를 검증할 수 있다. 그래서 S1 → (S2 ∥ S3) → S4 → S5 순서를 권한다.
- **가장 큰 위험**: 운영 `~/.gjc/agent/sdk/`를 지금 원본 브로커가 쓰고 있다(broker.json mtime이 방금 시각). Rust 쪽 색인 형식이나 잠금 프로토콜이 조금이라도 어긋나면 원본 브로커가 fail-closed로 막히거나 행이 격리된다.

## 1. 원본 브로커의 역할

### 1.1 누가 띄우는가
| 띄우는 쪽 | 근거 |
|---|---|
| **모든 대화형 TUI 세션**: 시작할 때 `ensureBroker`를 부르고 색인에 직접 등록한다. 실패하면 백오프로 다시 시도한다. | `U/sdk/host/session-runtime.ts:8170-8440`(등록·하트비트·해제 본체 8196-8270). 원본 changelog에도 "Every terminal session already registered its SDK endpoint with the broker"라고 적혀 있다(`N/gjc-cli/src/interactive/changelog_full.md:2721-2722`). |
| ACP(`gjc --mode acp`): `session/load` 전에 `session.list`로 범위를 확인한다. | `U/modes/acp/acp-agent.ts:4637`, `:3598-3612` |
| Coordinator MCP | `U/coordinator-mcp/server.ts:306-309,5663` |
| SDK CLI(`gjc sdk session …`): `raw`는 `session.control`로 간다. | `U/sdk/cli/session-cli.ts:1144,2433-2478` |
| 감독자: `gjc sdk broker run [--agent-dir]`. 전경에서만 돌고, 다른 브로커가 살아 있으면 exit 1로 끝난다. | `U/cli/public-command-registry.ts:250-263` |

- **띄우는 경로**: `ensureBroker`(`U/sdk/broker/ensure.ts:1935`)가 잠금 `broker.spawn`/`broker.startup`(`:693-694`)을 잡는다. 이어서 trampoline(posix, darwin, windows-hop, direct 중 하나)이 숨은 명령 `gjc sdk broker-internal --agent-dir <d>`를 실행한다(argv 계약 `U/commands/sdk.ts:1634-1650`, 실행 `:1866-1925`).
- **붙기만 하는 모드**: `GJC_SDK_BROKER_AUTOSTART=0`이면 새로 띄우지 않고 기존 브로커에 붙기만 한다(`ensure.ts:1922-1925`).
- **교체**: discovery의 `packageGeneration`이 자기 package.json 버전과 다르면 브로커를 은퇴시킨다(`ensure.ts:606-609,647-668`, `retireUnusableBroker` `:1441-1484`). 먼저 shutdown RPC를 보내고, 실패하면 pid와 incarnation을 대조해 reap한다.
- **자기 정리**: 분리 autostart로 뜬 브로커만 버려지면 스스로 내려간다(`abandonedGraceMs`/`reapWhenAbandoned`, `U/sdk/broker/broker.ts:179-203`). `broker run`은 스스로 내려가지 않는다.

### 1.2 파일 (agentDir = `GJC_CODING_AGENT_DIR`, 기본값 `~/.gjc/agent`)
- **`sdk/broker.json`**: discovery 파일. 필드는 packageGeneration, runtime, ownerId, pid, incarnation, port, url, token(64 hex), startedAt, heartbeatAt, restartRequestId이고, 하트비트 TTL은 15초다(`U/sdk/service-artifact-paths.ts:6-11`). 같은 필드가 Rust 쪽 `N/gjc-sdk/src/broker.rs:59-72`에 있다.
- **`sdk/broker.lock/owner.json`**: mkdir로 만드는 디렉터리 잠금이다.
  - 레코드: {version, ownerId, pid, acquiredAt, incarnation, ownerHostId, rootDigest}(`broker.ts:4186-4224`).
  - 회수 가드: `withFileLock("broker.lock.reclaim")`(`:4137-4142`).
  - 기동 경합에서 지면 exit 0으로 물러난다(`:4363-4380`).
  - 호스트 id: `<agentDir>/sdk`를 설정 루트로 쓰는 HMAC 값이다(`U/sdk/broker/lock-host-identity.ts:11-20`).
- **기타 브로커 파일**: `sdk/broker.restart.json`, `broker.startup-failure.json`, `broker.exit.json`, `broker-spawn.<uuid>.log`.
- **색인**: `sdk/sessions/index.jsonl`, `index.snapshot.json`, `index-audit.jsonl`(`U/sdk/broker/session-index.ts:299-303`).
  - 체크섬: checksum 키를 뺀 이벤트를 `JSON.stringify`한 결과의 sha256이다(`:299-300`).
  - 형식: 버전 4, locator v2 = {cwd: realpath, worktreeRoot: git 루트, stateRoot}(`:100-138`, `state-version.ts`).
  - 이벤트 칸: `:139-182`.
  - 주기와 보존: 하트비트 60초, 죽은 호스트 판정 600초, 보존 30일/25,000행(`:374-379`).
  - 잠금: 100ms 간격으로 600회 재시도한다(`:810-813,909-916`). 프로토콜은 `U/config/file-lock.ts`의 `<file>.lock/` 디렉터리와 그 안의 `info` 파일이다. staging dir를 rename-no-replace로 게시하고 removal transition을 둔다(`file-lock.ts:830,1122-1124,3617-3900`).
- **`sdk/event-generations/<sha256(sessionId)>.json`**: 세션별 세대 high-water 값. 시계가 역행해도 세대가 단조 증가하도록 보장한다(`session-index.ts:1174-1240`).
- **나머지**: `sdk/lifecycle-ledger.jsonl`(멱등 원장), `spawn-authority.jsonl`, `broker.identity`, `secure-local-authority.key`.
- **호스트 endpoint**: `<stateRoot>/sdk/<id>.json`. 등록할 때 이 파일을 descriptor로 읽어 dev:ino와 mtime을 색인에 싣는다(`session-runtime.ts:8202-8235`, `U/sdk/broker/endpoint-authority.ts:25-118`).
- **운영 실측(읽기만)**: `/root/.gjc/agent/sdk/`에 다음이 있다.
  - broker.json(방금), broker.lock/owner.json
  - index.jsonl 330KB, snapshot 970KB, lifecycle-ledger 774KB
  - event-generations 240개 이상
  - `index.jsonl.lock.manual-quarantine-*` 흔적(과거에 잠금 사고가 있었다는 증거)

### 1.3 프로토콜
- **연결**: `ws://127.0.0.1:<port>/?token=…`. Upgrade 요청이 아니면 426, 토큰이 틀리면 401이다. 토큰 비교는 sha256 값에 timingSafeEqual을 쓴다(`U/sdk/broker/transport.ts:44-46,87-99`). 연결이 열리면 브로커가 `broker_hello{protocolVersion:3}`를 보낸다(`:102-104`).
- **프레임**: `broker_request{id,operation,input(object),idempotencyKey?}` → `broker_response{id,ok,result|error{code,message}}`.
  - 4MiB를 넘으면 `payload_too_large`, 깨진 JSON이면 `invalid_input`, 모르는 연산이면 `unknown_operation`, 종료 중이면 `unavailable`(`transport.ts:6-8,121-160`).
  - 요청을 소켓마다 병렬로 처리하므로 응답 순서는 보장되지 않는다.
- **연산 19개**(`transport.ts:10-…`):
  - broker.*: diagnostics, status, shutdown, prepare_restart, commit_restart, cancel_restart, lookup_lifecycle
  - session.*: list, get_endpoint, create, fork, resume, close, delete, reconcile_uncertain, lookup, control, spawn
  - 기타: model.resolve, task.dag
- **게이트**: 처리 전에 잠금 소유를 다시 확인하고, 실패하면 `unavailable`이다. 재시작 준비 중이면 `broker_restarting`이다(`broker.ts:5478-5513`). spawn과 task.dag는 별도 경로로 간다(`:5541-5553`).
- **session.list**: 커서 TTL 15분, 최대 32개, `cwd_cursor_mismatch`/`scope_cursor_mismatch`(`broker.ts:5313`). `resolveSessionId`와 `cwd`를 함께 주면 저장된 세션 후보도 스캔한다(`:5571-5600`).
- **get_endpoint**: 오류는 `resource_gone`/`endpoint_stale`이다(`broker.ts:5065`). 권한 값은 sha256({endpointGeneration, round(mtime), endpointFileId, pid, sessionId})이다(`endpoint-authority.ts:25-56`).
- **session.control**: 멱등 키가 필수다. `turn.abort`는 `__gjcBrokerAbortCapability`를 붙여 호스트로 전달한다(`broker.ts:5228`).
- **수명 주기 호스트**:
  - 띄우기: `session-host-internal`을 env GJC_AGENT_DIR, GJC_CODING_AGENT_DIR, GJC_SESSION_ID, GJC_STATE_ROOT, GJC_LIFECYCLE_REQUEST_ID, GJC_SDK_LIFECYCLE_REQUEST와 함께 띄운다(`U/sdk/broker/lifecycle.ts:875,1664,1699-1754`).
  - 준비 판정: endpoint와 색인 권한을 확인한 뒤 `event_replay`에서 `session_ready`(지연 모드면 `session_prepared`)를 찾는다(`lifecycle.ts:5877-5960`).
  - 기한: 3단계로 나눈다(`:509-535`).
  - close: `__gjcBrokerCloseCapability` = lifecycleRequestId(`lifecycle.ts:7784`, `U/sdk/host/control/runtime-gate.ts:12-15`).
  - 자동 종료: 브로커가 10분 동안 없으면(`U/commands/sdk.ts:146`), 붙는 클라이언트가 30분 동안 없으면(`:287`) 호스트가 내려간다.
- **호스트에서 금지된 연산**: `session.fork`/`session.handoff`는 "available only through the Broker lifecycle service"로 거절된다(bench `host-ops2-original.txt`, `U/sdk/protocol/operation-registry.ts:142-152`).

### 1.4 사용자 명령 (`public-command-registry.ts:217-511`)
- **공개**:
  - `sdk serve`(stdio/소켓 중계)
  - `sdk broker run | attest-spawn-anchors`
  - `sdk search`, `sdk spawn`
  - `sdk session list|inspect|send|status|tail|retire|raw(control|query|global)`
  - `sdk guides`
- **숨김**: `sdk broker-internal | broker-trampoline-internal | session-host-internal | stderr-drain-internal`(`commands/sdk.ts:1634-1699`).
- **관련 명령**: `daemon`(`:508`)은 채팅 데몬용이고 브로커와 무관하다. `mcp-serve`는 `sdk | coordinator | hermes`를 받는다.

## 2. 재구현 현황
| 영역 | 상태 | 근거 |
|---|---|---|
| 브로커 클라이언트 | discovery와 TTL, incarnation(`linux:<starttime>`), BrokerClient(request/status/list/get_endpoint/close/shutdown), `ensure_broker`, `connect_session`이 있다. launcher가 없으면 `broker_unavailable`을 내고, 낡은 브로커를 죽이지 않는다. 원본 TUI+원본 브로커 종단 시험 69/69. | `N/gjc-sdk/src/broker.rs:17-21,59-72,372-397,441-457,473-528,533`, `appclone/features.csv:64` |
| 브로커 서버 | 없음. e2e의 rust 모드는 "BROKER 재구현에는 발견 파일이 없다"만 확인한다. | `N/gjc-sdk/examples/e2e.rs:6-7,262-272` |
| `gjcn sdk` 명령 | 없음. 이름만 있고 `not_supported_yet`으로 끝난다. subcmd `Entry`는 동기식이고 출력을 버퍼에 모으므로 장기 실행 브로커에는 맞지 않는다. 호스트 모드처럼 main.rs에서 따로 갈라야 한다. | `N/gjc-cli/src/root_cli.rs:87-90`, `subcmd/mod.rs:523-543`, `main.rs:112-114,132-137,354-359` |
| 호스트 endpoint | {version:1,sessionId,url,token,pid}를 0700/0600, tmp→rename으로 쓴다. hello v3, event_replay, `session_ready`가 있다. 세대는 `now_ms()`이고 high-water가 아니다. | `N/gjc-cli/src/host.rs:1882-1890,2214-2219,2262,2300,2313-2317`, `host_meta.rs:995-1007` |
| 색인 등록 | 없음. 수명 주기 env는 지우기만 한다. | `N/gjc-cli/src/user_bash.rs:241`(gjcn 안에 host_registered가 없음) |
| 브로커형 호스트 질의면 | `--host-form broker`가 이미 있다. ACP가 쓴다. | `args.rs:42-43,322-325`, `host_meta.rs:29-31,650-660`, `acp/link.rs:84` |
| ACP | 브로커 없이 자식 호스트를 직접 띄우고 endpoint 파일로 붙는다. | `N/gjc-cli/src/acp/link.rs:1-5,61-87` |
| 대화형 TUI | SDK endpoint가 없다. `write_endpoint`는 run_host_mode 안에서만 부른다. | `host.rs:2219,2317` |
| 재사용 가능한 부품 | `subcmd/gc_index.rs`: 색인 checksum, 스캔, compact, 스냅샷 검증(잠금 없음). `sidecar/lock.rs:96`의 `installation_host_id`. | `gc_index.rs:1-9` |
| **재사용 불가** | `sidecar/lock.rs`의 `with_state_lock`은 `session-state-lock.ts` 프로토콜이라 색인용 `config/file-lock.ts`와 다르다. `gc_stores.rs`는 staging 이름을 관찰만 한다. 즉 `withFileLock`은 아직 Rust로 옮겨지지 않았다. | `sidecar/lock.rs:1-22`, `gc_stores.rs:3,11` |

## 3. 사이드카와 브로커
- **gjc-bridge(디스코드·텔레그램 공통)**: `gjc_sdk::discover(cwd)`로 endpoint를 직접 읽는다(`N/gjc-bridge/src/lib.rs:3`, `host.rs:8,47-49,129,173`). tmux에서 `gjc --model m [--resume]`을 띄운다(`launch.rs`). 브로커와 무관하다.
- **gjc-telegram / gjc-discord**: 같은 방식이다. 원본 텔레그램 데몬과 같은 봇을 함께 쓸 수 없다(getUpdates 409, `N/gjc-telegram/src/main.rs:1-12`).
- **gjc-mobile**: 간접적으로 원본 브로커에 의존한다.
  - `gjc --mode=acp` 자식을 띄우는데, 원본 ACP는 브로커를 쓴다(`acp.rs:140-159`).
  - `gjc sdk session raw control|query … --json`을 같은 agent_dir로 실행한다(`sdk_cli.rs:1-40`). `permission.channel.set`에 쓴다(`hub/host.rs:113`).
  - 브로커 소켓이 망가지면 ACP 프로세스를 다시 띄운다(`hub/mod.rs:683-702`).
  - tmux에 `GJC_CODING_AGENT_DIR`를 넘긴다(`hub/mod.rs:420`).
- **원본 채팅 데몬(`U/sdk/bus/*`)**: SessionRouter가 색인을 직접 읽고 호스트에 붙는다. 목록만 브로커 `session.list`로 받는다(`U/sdk/router/session-router.ts:237-247,1267-1300`, `bus/chat-daemon-runtime.ts:318`, `bus/telegram-daemon.ts:5278`).
- **결론**: 브로커를 직접 쓰는 Rust 코드는 없다. 브로커와 색인이 생기면 이득을 보는 곳은 셋이다.
  - 앱의 `sdk session raw`
  - ACP의 목록과 live attach
  - 브리지의 여러 cwd에 걸친 세션 찾기(지금은 cwd마다 endpoint를 스캔한다)

## 4. 계획

### 4.1 Intent Diff
- **요청**: 브로커를 Rust로 다시 만드는 것.
- **보강**:
  - 브로커보다 먼저 **공유 상태층(파일 잠금과 색인)**이 필요하다. A(브로커)와 B(호스트) 양쪽이 이 층을 쓴다.
  - **호스트 등록이 브로커보다 먼저 가치를 낸다.** 원본 브로커, ACP, 앱이 곧바로 Rust 세션을 보게 된다.
  - spawn, task.dag, 재시작은 이번 5조각에서 뺀다(4.4).

### 4.2 Decision Drivers
1. **운영 무손상**: 원본 prod 브로커, 색인, 원장을 망가뜨리지 않는다.
2. **바이트 호환**: 색인, 잠금, endpoint 권한 해시는 원본과 공유하는 데이터 계약이다.
3. **사용자 가치 순서**: 앱, 텔레그램, 디스코드가 Rust 세션을 보는 시점을 앞당긴다.
4. **TUI와 턴 경로 무정지**: 색인 잠금 대기(최대 60초)를 UI와 턴 경로에서 떼어 낸다.

### 4.3 Options
**작업 순서**
- **O1(추천)**: S1 상태층 → S2 호스트 등록(원본 브로커로 검증) ∥ S3 브로커 기반 → S4 조회·제어 → S5 수명 주기.
- **O2**: 브로커 서버부터 만든다. "브로커 있음"은 빨리 보이지만, 그 사이 Rust 세션은 원본 클라이언트에 계속 보이지 않는다. 비교 기준(원본 브로커와 Rust 호스트의 조합)도 늦게 생긴다.
- **O3**: 브로커 없이 색인만 둔다. 앱의 raw control과 ACP 수명 주기를 해결하지 못하므로 채택하지 않는다.

**세대 정책**
- **G1(추천)**:
  - Rust 브로커는 `packageGeneration`을 고유값(`gjcn-<ver>`)으로 게시한다.
  - Rust 클라이언트는 원본("0.20.0") 브로커에도 붙을 수 있게 한다.
  - Rust 쪽 autostart는 기본으로 끈다. 현행 `launcher: None`을 그대로 두는 것이라 새 설정이 필요 없다.
  - 공유 dir에서는 원본이 Rust 브로커를 은퇴시키도록 둔다. 원본이 이기는 쪽이 안전하다.
- **G2**: "0.20.0"을 사칭한다. 그러면 원본 TUI, ACP, 앱이 Rust 브로커를 그대로 쓰게 되고, 아직 없는 연산(spawn, task.dag, restart)에서 운영이 깨진다. 컷오버 때만 고려한다.
- **열린 질문(사용자 결정)**: 원본을 완전히 대체할 때 G2로 넘어갈지, 운영 agent-dir를 분리할지.

### 4.4 범위
- **안**: S1~S5.
- **밖(후속)**:
  - session.spawn, task.dag, spawn-authority(마스터·에이전트 흐름)
  - broker.prepare/commit/cancel_restart와 doctor restart, daemon-entry 후계
  - sdk serve, search, spawn, guides, attest-spawn-anchors
  - trampoline(windows, darwin)
  - Rust autostart 기본값 켜기

### 4.5 슬라이스
파일은 서로 겹치지 않는다. 다만 예외가 있다:
- `N/gjc-broker/src/lib.rs`와 `dispatch.rs`의 모듈·연산 등록 한 줄
- `N/gjc-cli/Cargo.toml`의 의존 한 줄
- `N/gjc-cli/src/sdk_cmd.rs`의 하위 명령 갈래 한 줄

이 예외 파일들은 소유 조각을 정해 두었고, 뒤 조각은 의존 순서상 소유 조각이 끝난 뒤에만 한 줄을 더한다. S2와 S3는 병렬로 돌지만 `Cargo.toml`에서 서로 다른 줄만 건드린다.

#### S1 공유 SDK 상태층 (새 crate `N/gjc-sdk-state/`, 의존 없음)
- **범위**:
  - `src/file_lock.rs`: `config/file-lock.ts`의 `withFileLock`을 Linux 기준으로 옮긴다. `<file>.lock/info`, staging 게시, removal transition, 죽은 소유자 회수, host id, 600×100ms 재시도.
  - `src/index.rs`: 색인 로그와 스냅샷 읽기, append, reduce(listSessions, live, ambiguous, terminal), 체크섬, compact, audit.
  - `src/generation.rs`: event-generations 할당.
  - `src/host_identity.rs`: `installation_host_id`를 이 crate로 옮긴다.
  - 기존 파일 정리: `N/gjc-cli/src/subcmd/gc_index.rs`가 이 crate의 checksum, scan, compact를 쓰도록 바꾸고(중복 제거), `N/gjc-cli/src/sidecar/lock.rs:96`은 이 crate의 함수를 쓰도록 바꾼다.
- **원본 근거**: `file-lock.ts:830,1122,3617-3900`; `session-index.ts:100-240,299-303,374-379,810-916,1174-1240,1901`; `state-version.ts`; `lock-host-identity.ts:11-20`.
- **패리티 방법**:
  - (a) **골든 비교**: 운영 색인을 격리 HOME으로 복사한다(원본은 읽기만). 원본 `.orig/gjc-0.20.0 sdk broker run --agent-dir <격리>`의 `session.list`와 Rust `index::list_sessions` 결과를 정규화해 비교한다.
  - (b) **교차 쓰기**: 격리 dir에서 원본 TUI 호스트 2개가 하트비트를 쓰는 동안 새 예제 `N/gjc-sdk-state/examples/index_stress.rs`가 append 1,000건을 동시에 쓴다. 그 뒤 원본 `gjc gc --json`의 session_index 상태를 확인하고, 원본 브로커를 다시 띄운다.
  - (c) **잠금 상호배제**: Rust가 잠금을 쥔 동안 원본 append가 기다리는지 이벤트 ts 순서로 확인한다.
- **수용 기준**:
  - 골든 비교에서 sessionId, live, terminal, ambiguous, endpointGeneration이 100% 같다.
  - Rust가 쓴 이벤트를 원본이 받아들인다: audit의 `rejected_*`가 0이고, 체크섬 오류와 quarantine이 0이다.
  - 교차 쓰기 뒤 행 손실이 0이고, 원본 브로커가 정상 기동한다.
  - `cargo test -p gjc-sdk-state`가 체크섬의 키 순서와 JS 숫자 서식, 세대 단조 증가(시계 역행, 같은 ms에 두 번)를 고정한다.

#### S2 호스트 색인 등록 (`gjcn --mode host`, S1에 의존)
- **범위**:
  - 새 `N/gjc-cli/src/host_index.rs`:
    - 등록 시점: endpoint 게시 직후. 파일을 descriptor로 읽어 dev:ino와 mtime을 싣는다.
    - locator: realpath와 git worktree를 쓴다.
    - 하트비트: 60초.
    - 해제: SIGTERM 경로.
    - 회복: 백오프.
    - 잠금 대기: 모두 `spawn_blocking`에서 한다.
  - `N/gjc-cli/src/host.rs`: 2214-2300 구간에서 등록을 부르고, 종료 경로에서 해제한다. `:2262`의 `now_ms()` 세대를 `generation::allocate`로 바꾼다.
  - `host_meta.rs:995-1007`: restart 세대도 같은 방식으로 바꾼다.
  - 하네스 소유:
    - `P/sdk_client_e2e.py`에 `SDKC_BROKER=<sdk broker-internal을 가진 실행 파일>`을 더한다. rust 모드에서도 이 실행 파일로 BROKER 구간을 돌리고, `lines_of()`의 BROKER 제외를 없앤다.
    - 하네스가 빌드된 `examples/broker_*` 바이너리를 모두 돌리게 한다(glob). 이후 조각은 예제 파일만 더하면 된다.
    - `N/gjc-sdk/examples/e2e.rs:154`의 "0.20.0" 하드코드를 env 값으로 바꾸고, `:262-272`의 rust 분기를 실제 BROKER 시험으로 바꾼다.
- **원본 근거**: `session-runtime.ts:8196-8270`; `endpoint-authority.ts:68-118`; `session-index.ts:100-138`; `acp-agent.ts:3598-3612`(cwd가 어긋나면 "Broker returned conflicting session scope", bench에서 실제로 본 버그).
- **패리티 방법**: 원본 브로커와 Rust 호스트를 함께 띄운다.
  - `SDKC_BROKER=.orig/gjc-0.20.0`으로 BROKER 구간을 돌린다: list에 Rust 세션이 live로 나오는지, get_endpoint → connect_session hello가 되는지.
  - 원본 `gjc --mode acp`의 `session/load`가 conflict 없이 attach하는지 본다.
  - 원본 `gjc sdk session raw query <id>`가 동작하는지 본다(앱 경로).
  - `host_probe.py` 기본 11구획 결과가 여전히 원본과 같은지 본다.
- **수용 기준**:
  - 위 항목이 모두 PASS다.
  - SIGTERM 직후 list에서 `live:false`가 된다.
  - 같은 세션을 빠르게 두 번 재시작해도 세대가 증가한다.
  - 색인 잠금을 다른 프로세스가 30초 쥐고 있어도 `turn.prompt` 응답 지연이 100ms 미만이다.

#### S3 브로커 프로세스 기반 (새 crate `N/gjc-broker/`, S1에 의존, S2와 병렬)
- **범위**:
  - `src/owner.rs`: broker.lock/owner.json 디렉터리 잠금, reclaim 가드, 죽은 소유자 회수, 다른 호스트나 host id 없는 소유자는 거절.
  - `src/discovery.rs`: 원자적 게시, 15초 TTL 안의 하트비트, 소유 상실 감시, 종료할 때 discovery·lock 정리와 exit 기록.
  - `src/transport.rs`: tokio-tungstenite로 구현한다. 426/401, hello, 4MiB 상한, 요청 병렬 처리, shutdown 응답을 보낸 뒤 정지.
  - `src/dispatch.rs`: 이 조각에서는 broker.status/shutdown/diagnostics만 등록한다. 아직 없는 연산은 `unknown_operation`으로 정직하게 거절한다. 운영에는 내보내지 않는다.
  - `src/abandon.rs`: 분리 기동한 브로커만 버려지면 스스로 내려간다.
  - 새 `N/gjc-cli/src/sdk_cmd.rs`:
    - `gjcn sdk broker-internal --agent-dir <d>`: argv를 원본과 똑같이 맞춘다. 하네스가 이 문자열로 `pkill -f`를 하기 때문이다.
    - `gjcn sdk broker run [--agent-dir]`: SIGTERM이면 143, SIGINT이면 130으로 끝나고, 다른 소유자가 있으면 1로 끝난다.
  - `main.rs`: `subcmd::dispatch` 앞에서 `sdk` 갈래를 따로 처리하고 tokio 런타임을 띄운다.
- **원본 근거**: `broker.ts:179-203,4137-4243,4327-4420,5478-5513`; `transport.ts:6-160`; `ensure.ts:647-668,1441-1484`; `public-command-registry.ts:250-263`; `commands/sdk.ts:1634-1731`.
- **패리티 방법**:
  - `SDKC_BROKER=gjcn/target/debug/gjcn`으로 e2e BROKER 구간을 돌린다(발견 필드, status, shutdown, 프로세스 종료, ensure를 두 번 불러도 같은 pid, 세대 불일치 거절). orig 결과와 PASS 이름 집합을 비교한다.
  - 격리 dir에서 Rust 브로커가 떠 있을 때 원본 `ensureBroker`(원본 TUI 기동)가 shutdown RPC로 Rust 브로커를 은퇴시키고 자기 브로커를 세우는지 확인한다.
- **수용 기준**:
  - 브로커 두 개를 동시에 띄우면 하나만 소유하고, 진 쪽은 exit 0이다.
  - kill -9 뒤 다음 기동이 낡은 잠금을 회수한다.
  - 4MiB+1 바이트 프레임은 `payload_too_large`로 거절하고 연결은 유지한다.
  - shutdown 뒤 discovery와 lock이 남지 않는다.
  - 원본이 은퇴시킨 뒤에도 잔여물이 없다.

#### S4 조회·제어 연산과 `gjcn sdk session` (S2, S3에 의존)
- **범위**:
  - `N/gjc-broker/src/ops_list.rs`: session.list 페이지, 커서(15분, 32개), scope, resolveSessionId로 저장 세션 후보 찾기.
  - `src/ops_endpoint.rs`: get_endpoint 권한 해시, `resource_gone`/`endpoint_stale`.
  - `src/ops_control.rs`: session.control 멱등 처리와 abort capability 전달, model.resolve.
  - 새 `N/gjc-cli/src/subcmd/sdk_session.rs`: `sdk session list|inspect|status|tail|send|raw control|query|global`.
  - 새 예제 `N/gjc-sdk/examples/broker_query.rs`.
- **원본 근거**: `broker.ts:5065,5228,5313,5553-5600`; `endpoint-authority.ts:25-56`; `session-cli.ts:1144,2433-2478`.
- **패리티 방법**:
  - e2e의 list, get_endpoint, attach, 오류 코드 줄과 `broker_query`(커서 만료, cwd 불일치, 같은 멱등 키 재전송 시 같은 응답, 응답 순서 뒤섞임)를 orig와 rust에서 비교한다.
  - gjc-mobile `sdk_cli` 시험을 `SdkCliOptions.command`를 gjcn으로 바꿔 돌리고 원본과 같은 JSON인지 본다.
- **수용 기준**: 비교한 줄이 모두 같고, 원본 ACP `session/load`가 Rust 브로커를 거쳐 live attach한다(세대 정책 G1에서는 원본 클라이언트를 격리 dir에서 attach-only로 돌리지 않고, Rust 클라이언트로 검증한다).

#### S5 수명 주기 (S4에 의존)
- **범위**:
  - `N/gjc-broker/src/ledger.rs`: lifecycle-ledger. 멱등 키 지문, 터미널 결과 보존.
  - `src/lifecycle.rs`: 호스트 띄우기. `gjcn --mode host --host-form broker`를 env와 함께 띄우고 3단계 기한을 적용한다. 준비 판정은 endpoint, 색인, `event_replay`의 session_ready 순서로 하고, 실패하면 정리한다.
  - `src/ops_lifecycle.rs`: create/resume/fork/close/delete/reconcile_uncertain/lookup/lookup_lifecycle.
  - 새 `N/gjc-cli/src/host_lifecycle.rs`: `GJC_SDK_LIFECYCLE_REQUEST`를 읽고, lifecycleRequestId를 색인 등록에 싣고, close capability를 확인한다. 브로커가 10분 없으면, 붙는 클라이언트가 30분 없으면, 첫 접속이 60분 안에 없으면 내려간다.
  - `host.rs`: hook 한 곳을 추가한다(S2 뒤에 하므로 충돌하지 않는다).
  - `P/host_probe.py`: `--via-broker <gjc|gjcn>` 옵션을 더한다.
  - 새 예제 `examples/broker_lifecycle.rs`.
- **원본 근거**: `lifecycle.ts:509-535,875,1664,1699-1754,5877-5960,7021-7272,7784`; `runtime-gate.ts:12-15`; `commands/sdk.ts:146,287`; `broker.ts:5541-5560`.
- **패리티 방법**:
  - e2e의 create, get_endpoint, attach, close 줄을 비교한다.
  - `broker_lifecycle`로 다음을 비교한다: 같은 키로 재요청하면 같은 결과, 같은 키에 다른 입력이면 거절, close 뒤 resume, fork를 호스트에 직접 보내면 거절.
  - host_probe의 기본·`--controls` 대본을 브로커가 띄운 호스트에 돌려 orig와 비교한다.
- **수용 기준**:
  - 위 비교가 모두 같다.
  - 준비 기한을 넘기면 고아 프로세스와 endpoint가 0개다.
  - 브로커를 kill한 뒤 재기동하면 원장으로 상태를 복원한다.

### 4.6 운영 위험과 격리
1. **색인 오염**
   - 위험: Rust가 운영 `index.jsonl`에 형식이 틀린 이벤트를 쓰면 원본이 fail-closed로 막힌다(`UnsupportedStateVersionError`, quarantine). 그러면 앱, ACP, 데몬에서 모든 세션이 사라진다.
   - 대응: S2의 운영 활성화는 S1의 (a)~(c) 통과가 게이트다. 그 전에는 격리 dir에서만 쓴다.
2. **브로커 전쟁**
   - 위험: G2("0.20.0" 사칭)로 가면 원본 클라이언트가 미구현 연산을 Rust 브로커에 보낸다. 반대로 Rust autostart를 운영 dir에서 켜면, 원본이 Rust 브로커를 은퇴시키고 Rust가 다시 띄우는 일이 반복된다.
   - 대응: G1을 쓰고 autostart를 끈다. 운영 dir에서는 이번 범위 동안 Rust 브로커 기동을 금지한다.
3. **pid 사살**
   - 위험: `P/sdk_client_e2e.py`의 `run()`은 `pkill -f "sdk broker-internal --agent-dir <agent>"`로 agent 경로를 한정해 죽인다. 경로 없이 `pkill -f broker-internal`을 쓰면 운영 브로커가 죽는다.
   - 대응: 모든 새 정리 코드는 agent 경로를 반드시 포함한다.
4. **경로 격리**
   - 시험은 항상 `HOME=/tmp/<tag>`와 `GJC_CODING_AGENT_DIR=/tmp/<tag>/agent`로 돌린다(SDKC_TAG, HOST_PROBE_TAG).
   - 작업 폴더도 /tmp를 쓴다. 실제 저장소 cwd의 `.gjc/state/sdk`에는 운영 세션의 endpoint가 있기 때문이다.
   - host id 설정 루트가 `<agentDir>/sdk`이므로 HOME과 agent-dir를 둘 다 격리한다.
5. **TUI 멈춤**
   - 위험: 색인 잠금은 최대 60초까지 기다린다. 원본도 idle 폴링에서 매번 잠금을 다시 잡아 hot loop가 생겼었다(#4689, `U/sdk/bus/chat-daemon-control.ts:129-136`).
   - 대응: Rust의 등록, 하트비트, 읽기는 모두 백그라운드에서 한다. 읽기 폴링은 stat만으로 바뀜을 확인하고 잠금을 잡지 않는다.
6. **동시 편집**
   - 위험: S2와 S5는 `host.rs`/`host_meta.rs`를 고친다. 지금 `224-HostRevisionOrder`(executor)가 호스트 쪽을 다루고 있을 수 있다.
   - 대응: 착수 전에 0-Main에게 조율을 요청한다.
7. **운영 무오염 확인**
   - 시험 전후로 `/root/.gjc/agent/sdk/broker.json`의 pid와 startedAt이 같아야 한다.
   - 운영 `index.jsonl`에 시험 sessionId가 없어야 한다(읽기 검색으로만 확인).

## 5. 그 밖의 큰 SDK 빈칸 (우선순위)
| 순위 | 빈칸 | 근거와 메모 |
|---|---|---|
| **P0** | **대화형 TUI 안의 SDK 호스트** | 원본은 모든 TUI 세션이 endpoint를 열고 색인에 등록한다(changelog 2721-2722). 재구현 TUI에는 endpoint가 없다(`host.rs:2219,2317`만 있다). 앱, 텔레그램, 디스코드가 사람이 쓰는 TUI 세션에 붙으려면 꼭 필요하다. 호스트는 렌더 루프 밖의 별도 런타임 스레드에서 돌려야 한다(멈춤 위험). S2의 등록 코드를 그대로 쓴다. |
| P1 | ACP의 색인·브로커 경로 | 원본은 목록, live attach, 수명 주기를 브로커로 처리한다(`acp-agent.ts:3598-3612,4637`). 재구현은 자식 호스트를 직접 띄운다(`acp/link.rs:1-5`, `features.csv:62` partial). S4/S5 뒤에 `session/list`·`load`를 색인 기준으로 바꾸면 호스트가 이중으로 뜨는 일을 막을 수 있다. |
| P1 | 브리지의 색인 기반 세션 찾기 | gjc-bridge는 cwd마다 endpoint를 스캔한다(`gjc-bridge/src/host.rs:47-49`). S1의 reader로 여러 cwd와 이동한 세션을 찾게 한다. 원본 SessionRouter와 같은 모델이다(`session-router.ts:237-247`). |
| P2 | 원본 채팅 데몬(`gjc daemon` / `U/sdk/bus/*`: telegram, discord, slack, `sdk/daemons` 소유권) | Rust add-on 봇이 이미 실사용 중이다(`features.csv:66-67`: 270/270, 254/254). 슬랙과 원본 봇 계약이 필요할 때만 한다. |
| P2 | `mcp-serve sdk`(gjc_session_control/query/global, `U/sdk/mcp/server.ts:16-37`)와 Coordinator MCP(`mcp-serve coordinator`, `coordinator check|tools|doctor`) | S5(create/close)에 의존한다. `features.csv:65`가 no다. |
| P2 | 브로커 재시작(prepare/commit/cancel, `broker.restart.json`, doctor, daemon-entry) | 운영 컷오버 전에 필요하다. |
| P3 | session.spawn/task.dag(spawn-authority), `sdk serve`/`search`/`spawn`/`guides`, attest-spawn-anchors | 마스터·에이전트 흐름은 별도 계획으로 다룬다. |

## 6. 순서, 검증, 게이트
- **순서**: S1 → (S2 ∥ S3) → S4 → S5. P0 TUI 호스트는 S2 뒤에 따로 묶는다. P1 두 항목은 S4/S5 뒤에 한다.
- **검증 명령(실행할 것)**:
  - `cargo test -p gjc-sdk-state`, `cargo test -p gjc-broker`, `cargo test -p gjc-cli host_index`
  - `cargo build -p gjc-sdk --examples && cargo build -p gjc-cli`
  - S2: `SDKC_TAG=s2 SDKC_BROKER=.orig/gjc-0.20.0 python3 parity/sdk_client_e2e.py rust gjcn/target/debug/gjcn`, 이어서 `… orig .orig/gjc-0.20.0`과 `--compare`
  - S3~S5: 같은 명령을 `SDKC_BROKER=gjcn/target/debug/gjcn`으로 돌린다. 이제 `--compare`에 BROKER 줄이 포함된다.
  - S5: `HOST_PROBE_TAG=s5 python3 parity/host_probe.py --via-broker gjcn …`, 이어서 `--compare`
- **게이트(Escalation/Risk Gate)**:
  - 운영 agent-dir에서 Rust가 쓰기를 하는 변경은 S1 교차 쓰기 시험과 운영 색인 사본 골든 비교를 통과하고 사용자 승인을 받은 뒤에만 한다.
  - 운영 dir에서 Rust 브로커를 띄우는 것은 이번 범위에서 금지한다.
  - G2 전환은 사용자가 결정한다.
- **위임**:
  - S1~S5 구현은 executor가 조각마다 하나씩 맡는다.
  - S1의 `file_lock` 포트(원본 4210줄)는 구현 전에 architect가 Linux 전용 축소 범위를 검토한다.
  - S2·S3 병합 전에는 critic이 운영 격리 체크리스트를 대조한다.


## 판정
계획 완료. 5조각 순서는 S1 → (S2 ∥ S3) → S4 → S5다. 최우선 위험은 운영 색인과 브로커 오염이며, 운영 dir 쓰기는 S1 교차 시험과 사용자 승인을 게이트로 둔다.

## 열린 질문
- 컷오버 때 G2("0.20.0" 사칭)로 넘어갈지, 운영 agent-dir를 분리할지
- S2/S5의 host.rs 편집과 224-HostRevisionOrder 작업의 조율
