# gjc-broker (S3 브로커 프로세스 기반) 진행

## 끝낸 것
- `owner.rs` 잠금·회수 가드·죽은 소유자 회수·다른 호스트/호스트 id 없는 소유자 거절, `discovery.rs` 원자 게시·제자리 하트비트·소유 상실 감시·종료 기록, `transport.rs` 426/401/hello/4MiB 한도/요청 병렬 처리/shutdown 뒤 정지, `dispatch.rs`(broker.status/diagnostics/shutdown, 그 밖은 `unknown_operation`), `abandon.rs`, `run.rs`(`broker run`·`broker-internal` 진입, SIGTERM 143·SIGINT 130, 경합 진 쪽 1/0).
- `gjc-cli/src/sdk_cmd.rs`: `sdk broker-internal --agent-dir <d>`, `sdk broker run [--agent-dir]`, 원본과 같은 사용법 오류(stderr 7줄, 종료 2). `main.rs`에 mod 한 줄 + 분기 한 줄, `gjc-cli/Cargo.toml`에 의존성 한 줄. 다른 `sdk` 하위 명령은 가로채지 않는다(기존 동작).
- 시험: `cargo test -p gjc-broker`(단위 17 + 통합 14), `cargo clippy -p gjc-broker --all-targets` 경고 0, `cargo check -p gjc-cli`.
- 정합: `parity/broker_probe.py`(원본 vs Rust, 116개 항목 중 113 일치, 나머지 3은 기대한 차이).

## 남은 것(이식하지 않음)
세션 하트비트 체크포인트, 죽은 등록 정리, 재시작 의도 쓰기(읽기·차단만 이식), 원장·스폰 권한(`broker.identity`), 시작 감시자, 나머지 17개 연산(원본 연산은 20개, 계획서의 19는 오기), 자동 기동 연결 없음.
`broker.status.capabilities.ephemeralSessions`는 false, `packageGeneration`은 `gjcn-<버전>`(G1).

# S4 조회·제어 연산과 `gjcn sdk session`

## 이 조각의 연산(원본 20개 중)
`broker.status`·`broker.diagnostics`·`broker.shutdown`(S3) + `session.list`·`session.get_endpoint`·`session.control`(turn.abort만)·`model.resolve` = 7개. 나머지 13개(`session.create/resume/fork/close/delete` 등 생명주기·스폰·원장 연산)는 S5라 `unknown_operation` 그대로(시험으로 고정).
- `ops_list.rs`: 쪽 나눔(커서 15분·최대 32개, cwd·limit·scope 고정), 색인 최상위 `indexSeq`. `ops_endpoint.rs`: 권한 해시, `resource_gone`/`endpoint_stale`. `ops_control.rs`: 멱등 키(같은 키 같은 응답), 세션별 잠금 줄, abort capability 전달, `model.resolve`. `git.rs`: cwd/저장소 해석(gjc-cli도 재사용).
- 색인: `gjc-sdk-state`에 하트비트 체크포인트(시작 시 + 하트비트마다), `js_integer` 추가.

## CLI(`gjcn sdk session list|inspect|status|tail|send|raw control|query|global`)
- 클라이언트는 `gjc-sdk`(`Client::control_frame/query_frame`, `BrokerClient::request_frame`)를 재사용. 인자·출력·종료 코드·오류 봉투는 원본 `session-cli.ts`·`public-command-*`를 따른다(`sdk_scan/sdk_ops/sdk_failure/sdk_session.rs`). `gjc-mobile`이 쓰는 `raw` 출력(`{"ok":true,"result":…}` / command-error JSON)을 만족.
- 자동 기동(G1): 격리 디렉터리에서만 현재 실행 파일로 Rust 브로커를 띄울 수 있다. 운영 디렉터리·`--attach-only`·`GJC_SDK_BROKER_AUTOSTART=0`이면 기동·종료·은퇴를 하지 않고 기존(원본) 브로커에 붙기만 하며 없으면 `broker_unavailable`. 이유: 운영 원본 브로커(세대 다름)를 은퇴시키는 사고 방지.

## 이식하지 않은 것(차이)
- 저장 세션(saved session) 후보 탐색·recap·은퇴 대상·이전 영수증, `savedSession`/`savedSessionOmission` 필드(가짜로 만들지 않음).
- 살아 있는 `tail`(체크포인트·Q01 전사 쪽·이벤트 재생·until-idle), `retire`, 생명주기 raw global(create/fork/resume/close/delete/…): `unavailable` 실패(종료 1, 아무것도 보내지 않음, stderr 안내).
- `model.resolve`: 정식 표·사용 순서 선호·cwd 프로젝트 설정 없음. 격리 디렉터리에서 모델이 없을 때 오류 문구가 다르다(원본 `Model "x" not found…`, Rust `No models available…`; ok:false/unknown_model 구조는 같음).
- `session.control`의 호스트 결과가 null이면 `{ok:true}`(result 없음). 큰 실패 참조는 증거 저장소가 없어 `evidence.unavailable`.

## 정합 결과(`parity/broker_query_probe.py`, 격리 `/tmp/bqp-*`)
- CLI 원본 vs gjcn 30건(list/inspect/status/raw query·control·global/send/tail 인자 오류 등): 차이 0.
- 브로커 요청 35개(원본 브로커 정지 후 같은 agent 디렉터리에서 Rust 브로커): 차이 2개 = 위 `model.resolve` 오류 문구뿐. (처음엔 색인 복사본으로 비교해 GC 울타리 행 경로가 달라 live/ambiguous가 다르게 나왔다. 시험 쪽 오류였고 같은 디렉터리로 바꿔 해소.)
- 운영 `broker.json` pid 3362007·startedAt 1795149336910 전후 동일.

# S2 호스트 색인 등록 (`gjcn --mode host`, 234-HostIndexS2)

## 이식한 것
- `gjc-sdk-state/src/index.rs`: `SessionIndex::unregister_if_current(expected, reason)`(원본 `unregisterIfCurrent` 2061-2165). 잠금 아래에서 재생해 `expected`(등록 때 받은 `host_registered` 행)가 아직 그 세션의 현재 권한 행(같은 세대·pid·endpoint mtime·file id·incarnation·locator, 종료·불확실 아님, 뒤에 같은 신원의 해제 없음)일 때만 `host_unregistered`를 덧붙인다. OS 조사는 잠금 밖. 시험 1개 추가(낡은 세대·다른 pid·두 번 해제).
- 새 `gjc-cli/src/host_index.rs`(`host.rs`의 `#[path] mod hostindex`):
  - 등록: endpoint 게시 직후 `publish`로 알리면 배경 작업이 endpoint 파일을 **연 descriptor에서** 읽어(O_NOFOLLOW·O_NONBLOCK, nlink 1, ≤4096B, 읽는 동안 dev·ino·nlink·size·mtimeNs 불변, 원본 `readEndpointFile`) sessionId·pid·url·token을 게시한 transport와 대조하고 `host_registered`를 덧붙인다(`stateRoot`·`endpointMtimeMs`·`endpointFileId "dev:ino"`·locator{cwd realpath, worktreeRoot(git), stateRoot}). 브로커가 띄운 호스트(`GJC_LIFECYCLE_REQUEST_ID`)는 `lifecycleRequestId`, 아니면 abort 표지(`abortCapability`, base64url 32바이트)를 싣는다(원본 `runtime-abort-capability.ts`; 없으면 Rust 브로커의 `turn.abort` 라우팅이 거절한다).
  - 활동: 실행 시작·끝(`begin_run`/`end_run`)마다 `host_heartbeat`(activity active/idle). 같은 값은 쓰지 않는다(원본 `reportActivity`). 60초마다 신선도 갱신(방금 쓴 게 주기 절반 안이면 건너뜀).
  - 복구: 등록 실패는 30초 점검 주기 + 백오프(60초 시작, 2배, 상한 30분, 영영 멈추지 않음; 원본 `RecoveryBackoffTracker`). 낡은 세대 예약 실패(시계 때우기)는 등록 전에 정확히 그 세대로 예약해야 올린다(원본 `#publishRegistration`).
  - 해제: 정상 종료·SIGTERM 경로에서 `core.close`가 `host_unregistered`를 쓴다(이유 없음, 원본 호스트 종료와 같음). 잠금이 10초 넘게 바쁘면 행을 남기고 간다(pid가 죽으면 live가 아니라 fail-closed; 원본 `allowLockContention`).
  - 잠금·파일 입출력은 전부 `spawn_blocking`. 호스트 쪽은 채널 송신뿐이라 응답이 잠금에 묶이지 않는다. 세대 할당만 시작·재시작에서 기다리되 재시작은 기다리는 동안 `inbox.service()`를 계속 돈다. `main.rs`는 호스트 모드 런타임을 `shutdown_timeout(500ms)`로 내려 잠금을 기다리는 막는 작업이 종료를 붙잡지 않게 했다.
- 세대: `HostCore::open`의 `now_ms()` 세대와 `State::restart`의 `now_ms()`를 `generation::allocate_session_event_generation`(세션별 내구 상한, 잠금 아래)으로 바꿨다. restart는 `floor = max(now, 현재 세대+1)`.

## 운영 보호(켜는 조건)
- 운영 agent-dir(`<passwd 홈>/.gjc/agent`)에서는 **색인·세대 파일 어느 쪽도 쓰지 않는다**(세대는 기존처럼 `now_ms()`). 판정은 `gjc_broker::guard_operational_dir`(HOME 환경 변수 위조 불가).
- 켜는 법: 격리 dir(자동), 또는 환경 변수 `GJC_SDK_INDEX_REGISTER=1`(운영 dir에서도 명시적으로 켬, 사용자 승인 뒤에만). `=0`이면 격리 dir에서도 끈다.
- 호스트는 브로커를 띄우지 않는다(원본의 `ensureBroker`는 이식하지 않음; 자동 기동은 S5).

## 하네스
- `parity/sdk_client_e2e.py`: `SDKC_BROKER`(기본 원본 `.orig/gjc-0.20.0`)로 rust 모드에서도 브로커를 띄워 BROKER 구간을 돌리고, `lines_of()`의 BROKER 제외를 없앴다. `SDKC_BROKER_GENERATION`(기본 0.20.0), `SDKC_BROKER_LIFECYCLE=0`(생명주기 시험 건너뜀) 추가. `gjc-sdk/examples/e2e.rs`: "0.20.0" 하드코드를 env로, rust 분기를 실제 BROKER 시험으로 바꿨고 시동 시간은 `INFO`가 아닌 `TIME` 줄로 낸다(견주기에서 제외).
- 새 `parity/host_index_probe.py`: 격리 dir에서 원본 브로커 + Rust 호스트(list live, 원본 `raw query`, 원본 `--mode acp` `session/load`, `gc --json`, 잠금 30초 보유 중 지연, SIGTERM 해제, 재시작 세대), Rust 브로커 + Rust 호스트(`gjcn sdk session list/raw query`, SIGTERM). 운영 broker.json·index.jsonl 확인 포함.
- 계획 S2의 "`examples/broker_*` glob" 항목은 그런 예제가 아직 없어(예제는 `broker.rs` 하나) 하지 않았다.

## S2 확인 결과 (234-HostIndexS2)
- 60초 신선도 갱신 실측: 격리 호스트를 135초 놔두니 `host_registered`(0초), `host_heartbeat`(0, 59, 120초). 정상 종료 뒤 마지막 행은 `host_unregistered`.
- 단위: `cargo test -p gjc-cli host` 104개, `-p gjc-sdk-state` 33개 통과. clippy는 손댄 파일에 새 경고 0.
- `sdk_client_e2e`(SDKC_TAG=s2): rust 69/69, orig 69/69, `--compare` 원본 87개·재구현 87개 같음. Rust 브로커(`SDKC_BROKER=gjcn`, `SDKC_BROKER_GENERATION=gjcn-0.1.0`, `SDKC_BROKER_LIFECYCLE=0`)로도 60/60(처음 한 번 session.list가 비어 2 실패했으나 같은 조건 3회 재실행 모두 통과 — 등록이 늦은 일시 현상, 재현 못 함. 시험 쪽이 등록을 기다리지 않고 바로 list하는 경쟁).
- host_probe 15종(HOST_PROBE_TAG=s2, debug): ask·bridge·controls·flow·goal·images·permission·plan·profile·queue 정본 100% 일치. skill·skillinv·planmodel·meta·bashop은 태그 s2가 경로 길이를 바꿔 정본과 어긋나므로 같은 태그 원본과 대조: 단독 재실행 bashop 15/15, skill 13/15, planmodel 6/7, meta 10/12. 등록을 끈(`GJC_SDK_INDEX_REGISTER=0`) 변경 전 기준선은 skill 11/15, planmodel 2/7, meta 9/12로 오히려 같거나 더 낮다 → 남은 차이는 부하·순서 경쟁이지 색인 등록 때문이 아니다(host_probe는 세대를 `<수>`로 정규화하므로 세대 방식 변경도 출력에 영향 없음).
- 지연(debug): `turn.prompt` 응답 잠금 없음 [268,146,127,127,172]ms, 잠금 30초 보유 중 [111,137,145,127,135]ms. 등록을 끈 기준선도 125-145ms라 절대값은 debug 빌드 비용이며 잠금과 무관. `session.metadata` 질의는 잠금 중에도 ~41ms.
- 운영 보호: 시험 전후 운영 broker.json pid 3362007·startedAt 1795149336910 동일, 운영 index.jsonl에 시험 sessionId 0건.

# S5 수명 주기 (237-BrokerLifecycleS5)

## 이식한 것
- `src/ledger.rs`: 원본 `lifecycle-ledger.ts`·`lifecycle-codec.ts`의 `lifecycle-ledger.jsonl` 형식(행 키 순서, accepted→effect_started→awaiting_ready→terminal_ok|terminal_error|terminal_uncertain, 지문·요청 해시·종료 결과 보존, 시작 때 복원과 진행 중 행의 terminal_uncertain 닫기). 키 지문 불일치는 `idempotency_conflict`.
- `src/lifecycle.rs`: 호스트 띄우기(`<exe> --mode host --host-form broker`, 환경 `GJC_SESSION_ID`·`GJC_STATE_ROOT`·`GJC_LIFECYCLE_REQUEST_ID`·`GJC_SDK_LIFECYCLE_REQUEST`·`GJC_(CODING_)AGENT_DIR`), 세 단계 마감(`deriveLifecycleDeadlines`), 준비 순서 endpoint→색인→`session_ready`, 실패 때 프로세스 그룹 SIGTERM→SIGKILL과 표지·endpoint 정리, 닫기(호스트에 닫기 권한 → SIGTERM → SIGKILL). 시험용으로 `GJC_SDK_HOST_EXECUTABLE`이 호스트 실행 파일을 바꾼다.
- `src/ops_lifecycle.rs`: `session.create|resume|fork|close|delete|reconcile_uncertain`, `session.lookup`, `broker.lookup_lifecycle`. 대상별 직렬화, 같은 키 재요청은 저장된 결과를 되돌린다(종료 결과의 endpoint는 살아 있는 색인에서 다시 읽는다).
- `gjc-cli/src/host_lifecycle.rs`(+`host.rs` 훅 한 곳): `GJC_SDK_LIFECYCLE_REQUEST` 검증, 준비 표지(`<id>.lifecycle.ready.json`), 닫기 권한(`__gjcBrokerCloseCapability`), 브로커 10분 부재·첫 접속 60분·분리 30분 자기 종료.
- CLI: `gjcn sdk session raw global`의 생명주기 연산·lookup, `retire`(reconcile). `close` 하위 명령은 원본 공개 목록에도 없어 만들지 않았다.

## 이식하지 않은 것(차이, `unavailable` "… is not supported by this broker.")
worktree 준비·ephemeral·deferred 준비·mcpServers/env/unsetEnv/coordinator 칸·`forceRetireStale`·delete의 다단계 정리 영수증(단순화: 대화록·산출물 폴더 삭제)·reconcile_uncertain의 퇴출 증명(앞 관문만)·v3 legacy 신원 이전·`session tail`. `session.spawn`·`task.dag`는 `unknown_operation` 그대로.
- 모델이 없는 호스트: 원본 TUI 호스트는 모델 없이도 뜨지만 재구현 `--mode host`는 모델이 필요해(`No models available`) 브로커 create에 `modelId`와 models.yml이 있는 agent 폴더가 필요하다.
- 브로커 생성 호스트의 endpoint 파일은 직접 띄운 재구현과 같고(원본 브로커 형은 `host`·`port`·`stale` 등이 더 있다), 상태 폴더에 `<id>.lifecycle(.ready).json` 표지 두 개가 더 생긴다(원본도 같다).

## 확인 결과(격리 `/tmp/s5-*`·`/tmp/sdkc-s5e-*`·`/tmp/host-probe-s5`)
- `cargo test -p gjc-broker` 55+14개, `-p gjc-cli host` 110개, `sdk` 19개 통과. clippy는 손댄 파일에 새 경고 0.
- `sdk_client_e2e rust`(`SDKC_BROKER=gjcn SDKC_BROKER_MODEL=mock/m`): 69개 전부 PASS(create·같은 키·lookup·목록 live·get_endpoint·attach·close·shutdown).
- 새 `examples/broker_lifecycle.rs`: 원본 브로커와 재구현 브로커의 출력이 줄 단위로 같다(같은 키→같은 결과, 같은 키 다른 입력→`idempotency_conflict`, 없는 키 lookup→`not_found`, 호스트에 직접 fork→`operation_prohibited`, close, close 뒤 resume, 같은 키 resume 같은 결과, 살아 있는 세션 resume→같은 세션).
- `host_probe --via-broker`(HOST_PROBE_TAG=s5): 기본·`--controls` 대본이 정본과 구획 12/11개 중 11/10개 같고 머리(endpoint 파일 3개: 표지 2개 추가)만 다르다. 원본 브로커 경유도 같은 표지 2개가 생긴다.
- 마감 초과(호스트가 준비되지 않고 TERM을 무시, 손자 프로세스 포함, 준비 4000ms): 3.9초에 `readiness_timeout`, 남은 프로세스 0·endpoint 0. 브로커 `kill -9` 뒤 재시작: 끝난 행은 같은 오류로 재생(새 호스트 없음), 진행 중 행은 `terminal_uncertain`.
- 운영 보호: 시험 전후 운영 broker.json pid 3362007·startedAt 1795149336910 동일, 운영 index.jsonl에 시험 id 0건.

# mcp-serve sdk (240-McpServeSdk)

## 이식한 것
- `gjc-cli/src/subcmd/mcp_serve.rs`(원본 `commands/mcp-serve.ts`): `[server]`·`--json/-j`·`--check`·`--attach-only`(= `GJC_SDK_BROKER_AUTOSTART=0`), `strict=false`(알 수 없는 플래그 무시), 잘못된 server 이름(종료 1, `--json`이면 JSON), `--check` 요약(sdk, coordinator/hermes. coordinator 도구 23개 이름·프로토콜 상수는 원본 그대로, `broker.discovery_status`는 발견 파일만 읽는다). `coordinator`/`hermes` 서버 실행은 `gjcn: mcp-serve <이름> is not supported yet`(종료 2).
- `gjc-cli/src/subcmd/mcp_serve_sdk.rs`(원본 `sdk/mcp/server.ts`): stdio JSON-RPC(initialize·tools/list 스키마 키 순서까지 동일·tools/call), 도구 4개(control/query/global/list)의 검증 순서·오류 문구(어댑터 처분 표 `adapterDispositions.mcp`, 비밀 필드, 프롬프트·reload·service_tier 검사, idempotencyKey), `session.list` 쪽 모으기(반복 커서·쪽 한도), 수명 주기 연산(멱등 키 해시 `sdk:mcp`/`gjc-sdk-mcp`, 결과 줄이기, 확실성 분류), 브로커 자동 시작은 `gjcn sdk session`과 같은 길(운영 agent-dir·`--attach-only`·AUTOSTART=0이면 붙기만, 없으면 `broker_unavailable`). 요청은 스레드에서 병렬 처리, stdin 종료 뒤 진행 중 요청을 끝내고 종료.
- 공유 코드: `sdk_session.rs`의 순수 함수 몇 개를 `pub(crate)`로 열고 `derive_actor_lifecycle_key`를 뺐다. `gjc-sdk`의 요청 id를 원본처럼 UUID로 바꿨다(`next_id` 필드 제거, uuid는 Cargo.lock에 이미 있음) — MCP 출력에 응답 프레임 id가 그대로 나오기 때문.
- 시험: `cargo test -p gjc-cli`(435, 새 단위 9), `cargo test -p gjc-sdk`(44), clippy 새 경고 0. 대조 도구 `parity/mcp_serve_probe.py`(명령줄 17 + stdio 대본 3그룹 + 자동 시작 금지 2가지, 원본 2회 실행으로 불안정 사례 제외).

## 이식하지 않은 것 / 원본과 다른 것
- coordinator·hermes 서버(원본 약 1.8만 줄).
- 원본 `SessionRouter`의 상주 연결·재생·2초 재조정: 요청마다 브로커에서 endpoint를 받아 호스트에 붙었다 끊는다. 세션 도구는 떠 있는 브로커가 필요하다(원본은 색인 파일만으로도 붙는다). 한 번 붙었던(또는 `session.list`로 살아 있다고 본) 세션이 사라지면 `pre_send`, 처음 보는 세션이면 `not_found`로 원본의 두 갈래를 흉내 낸다.
- 입력 줄이 JSON `null`이면 원본은 Bun 처리되지 않은 거절로 종료 1; 여기서도 종료 1이지만 stderr 글은 다르다. 종료 지연(원본은 stdin 종료 뒤 30초쯤 걸림)은 따라하지 않는다.
- 아래 알려진 차이는 MCP 층이 아니라 호스트·브로커 재구현 쪽이다.

## 대조 결과(격리 `/tmp/mcs-*`, 모의 모델)
- 125개 사례: 같음 111, 키 순서만 다름 1(호스트 `control_response.result` 키 순서), 알려진 차이 11, 원본이 흔들려 제외 2(원본 라우터 경쟁 상태, 모델 목록 시각 등), 미설명 차이 0.
- 알려진 차이: ① 호스트 색인 행에 `processIncarnation` 없음(S2) ② gjcn 호스트의 `turn.abort mode:terminal`(멱등 키 요구·결과 모양)·`thinking.set` 결과 모양 ③ 브로커 `session.close` 결과에 `note` 없음 ④ 브로커 `session.delete`: 색인에 없는/닫힌 세션에 원본은 ok 또는 `terminal_uncertain`, gjcn은 `invalid_input`(sessionPath 요구)·`endpoint_stale`.
- 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
2026-11-21 01:35:56 [242-BrokerHostGaps] 시작: S5 뒤 남은 차이 4건

# S5 뒤 남은 차이 (242-BrokerHostGaps)
`parity/mcp_serve_probe.py` 전체(태그 bhg, `--detail`로 차이 원문 출력 추가): 125개 중 같음 124, 키 순서만 다름 0, 알려진 차이 0, 다름 0, 원본이 흔들려 제외 1. `KNOWN`은 비웠다(이전: 알려진 11 + 키 순서 1).
- ① 호스트 색인 행 `processIncarnation`: `host_index.rs register`가 `pid` 바로 뒤에 싣는다(원본 행 실측 순서). 하트비트도 이어 받는다(원본 `heartbeat` 콜백과 같다). 단위 시험 추가.
- ② `session.close`의 `note`: 원인은 브로커가 아니라 호스트다. 원본 0.20.0 컴파일 바이너리의 호스트는 올바른 닫기 표지를 실어도 `session.close`를 `operation_prohibited`로 거절한다(원본 호스트에 `raw` 예제로 직접 보내 확인; 소스 `runtime-gate.ts`대로라면 통과해야 하는데 컴파일 결과물은 지연 초기화 모듈 `Pe=x(()=>{ft=process.env.GJC_LIFECYCLE_REQUEST_ID…})`가 읽는다 — 값이 왜 비는지는 확인 못 함). 그래서 원본 브로커의 닫기는 늘 SIGTERM 길로 가 `note`가 붙는다. 같은 바깥 동작을 위해 `host_lifecycle::close_capability`가 닫기 권한을 켜지 않는다(브로커의 신호 길은 이미 원본과 같았다). **되돌리기**: 그 함수가 `GJC_LIFECYCLE_REQUEST_ID`를 돌려주게 하면 우아한 닫기 길이 다시 켜진다(note 차이가 다시 생긴다).
- ③ `session.delete`: 원본 `broker.ts` 5785–5822 — `cwd`·`sessionPath` 둘 다 없이 `sessionId`만 준 삭제는 원장에 적기 전에 가른다(저장된 응답 재생 → 색인에 있으면 `terminal_uncertain` "Indexed session requires durable locator authority before deletion" → 없으면 ok `{sessionId}`). `ops_lifecycle.rs mutate`에 같은 순서로 넣었다. 원본의 task-artifact 정리 대기 판정은 이 구현에 정리 영수증이 없어 해당 없음.
- ④ 호스트(브로커 형태 = `--host-form broker`; TUI 형태 호스트는 기존대로): 원본 컴파일 바이너리를 격리 호스트에 직접 보내 실측(`parity`의 raw 예제)한 대로 맞췄다. 소스(`session-runtime.ts`)와 컴파일 결과가 다른 곳이 있어(예: `disposition`) 소스가 아니라 실측을 따랐다.
  - 새 `gjc-cli/src/host_abort.rs`: `turn.abort` 일반·terminal. terminal은 입력 검사 차례(운영자 표지 → 모양 → confirm → 키 비움·128바이트)·`idempotency_conflict`(키 장부, confirm은 지문 아님, 같은 키의 일반 중단도 충돌)·쉴 때 `terminal_no_effect` 결과·도는 실행을 끊고 `agent_end.terminal`(scope turn: left_running/enabled/true, owned: 이벤트 uncertain·응답 stopped). 운영자 표지는 `GJC_LIFECYCLE_REQUEST_ID` 또는 색인에 올린 표지와 같을 때만(`host_core`가 `meta.abort_capability`를 채운다).
  - 브로커 호스트 일반 `turn.abort`: 끊은 실행 `{aborted:true,disposition:"cancelled"}`, 끊을 실행이 없거나 남의 실행이면 `{aborted:true,disposition:"idle"}`.
  - `control_response.result` 키 순서: 브로커 호스트의 `accepted_result`는 `commandId,turnId,accepted,clientRef`(TUI 호스트는 `accepted`가 먼저).
  - `model.cycle`(알려진 차이 목록의 "thinking.set"은 오기, 실제는 `model.cycle`): 바꿀 모델이 없으면 브로커 호스트는 `{changed:false}`. `thinking.set`은 원래 같았다(둘 다 `{changed:true}`).
- 시험: `cargo test -p gjc-broker` 56(새 1), `-p gjc-sdk-state` 33, `-p gjc-cli host` 113(새 3: terminal 입력 검사·키 장부, 도는 실행 terminal·브로커 disposition, 색인 행 processIncarnation). clippy 손댄 파일 새 경고 0. `sdk_client_e2e`(SDKC_TAG=bhg, gjcn 브로커) rust 69/69. `broker_lifecycle` 원본 대비 PASS/FAIL 줄 SAME(12개). 원본·gjcn 직접 호스트 raw 대본(abort 12종 + model.cycle + 도는 실행 terminal/owned/키 재요청)은 결과 줄 동일(`revision` 칸·응답 순서는 이벤트 재생의 다른 알려진 차이).
- 남은 차이: 브로커 호스트 `turn.abort` 중 terminal 도는 실행의 owned 일(백그라운드 작업 등)은 이 구현이 실행에 딸린 일을 따로 쥐지 않아 항상 위 값. `model.cycle`이 모델 둘 이상일 때의 브로커 호스트 결과는 원본 미확인(TUI 형태와 같게 둠). 일반 `turn.abort`에 키가 있어도 terminal 장부에 없으면 캐시하지 않는다(원본의 일반 제어 키 캐시는 여전히 미이식). 호스트 이벤트 재생 `revision` 칸 등은 다른 작업.
- 불안정(재현 안 됨): 첫 실행에서 gjcn 브로커 자동 시작이 한 번 `broker publication is unavailable`(nosession:34), 원본 브로커로 `broker_lifecycle` 첫 실행이 같은 오류 — 둘 다 재실행에서 사라짐(콜드 스타트 경쟁).
- 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
2026-11-21 02:42:42 [245-BrokerSavedRestart] 시작: session.list savedSession 이식 + 브로커 재시작(P2)
2026-11-21 02:49:51 [245] 1단계 코드 끝: managed_scope.rs·recap.rs·ops_list savedSession·acp saved_path 브로커화(단위 62 통과, check 통과). 대조 시험 남음. 이어 P2 재시작 조사
2026-11-21 03:15:00 [245-BrokerSavedRestart] 끝: savedSession 이식 + 브로커 재시작(P2)
# savedSession · 재시작 (245)
- savedSession: `managed_scope.rs`(resolveManagedScope·후보 목록·preflight/inspect·tombstone·receiptMatches·no-follow 캡처), `recap.rs`(readCurrentSessionRecap·validateSessionRecap), `ops_list.rs attach_saved_session`(scope_unavailable/candidate_scan_failed/candidate_invalid/candidate_not_found/candidate_ambiguous/성공, source_changed 재스캔 1회). ACP `agent.rs`는 `acp/broker.rs saved_path`로 브로커 결과를 쓴다(브로커 없을 때만 직접 탐색).
  - 원본과 다른 점: owner-only 검사는 uid==euid·mode&0o077==0 근사; cwd 신원은 realpath+디렉터리; `sourceArtifactCleanup`이 있는 영수증은 비일치(레거시 후보가 보이는 쪽, fail-closed); posix 전용.
- 재시작: `restart.rs`(prepare/commit/cancel + `broker.restart.json` 읽기·쓰기 + 클라이언트 `restart_broker`=원본 `restartBrokerForDoctor`·`launchAuthorizedBrokerSuccessor`), `dispatch.rs`(재시작 연산은 정지 게이트 앞, 준비되면 일반 요청 `broker_restarting` "broker restart is prepared"), `lib.rs`(`ExitReason::RestartCommitted`, 승계자 시작 검증·게시 뒤 의도 삭제, `BrokerSettings.restart_request_id/deadline_at`), `run.rs`(`GJC_BROKER_RESTART_REQUEST/DEADLINE` 소비), `gjc-sdk spawn_broker(extra_env)` 공개.
  - 원본 실측으로 정한 것: 의도 파일 inode에 묶임(바뀌면 commit·cancel이 건드리지 않고 응답은 성공), 준비 파일이 이미 있으면(낡아도) prepare 실패, `broker.shutdown`은 준비 파일을 지우지 않는다(앞선 조사 메모의 "지워진다"는 틀렸다), 만료 타이머가 cancel, commit은 파일 보존 + `broker.exit.json` reason `restart-committed`.
  - CLI: 원본에도 `gjc sdk restart`는 없다. 사용자 경로는 `gjc doctor --fix --repair service.restart-owned --target …:broker [--drain]`뿐이라 `subcmd/doctor.rs`에 그 보수만 연결(계획·저널·확인 절차는 없음, 결과 `{repair:{id,outcome:{kind,…}}}` 한 줄).
- 시험: `cargo test -p gjc-broker` 65(새 단위 3 외 managed_scope 3·recap 3), `-p gjc-cli acp` 28·`sdk` 24·`doctor` 3 통과. gjc-sdk-state는 부하 중 동시성 시험 두 개가 흔들렸으나(내 변경 없음) 단독 재실행 통과. clippy 손댄 파일 새 경고 0.
- 대조: `parity/broker_restart_probe.py`(원본 대 gjcn, 같은 대본): 재시작 40사례 diff 0(오류 코드·문구, 의도 파일 바이트·모드, 멱등 prepare, wrong order, 살아 있는 호스트 restart_busy, shutdown 뒤 파일, commit 뒤 종료 코드·exit 기록, 일반 시작 거절, 승계 시작 restartRequestId·의도 삭제, 승계자 색인 상속), savedSession 12사례 diff 0(present/absent/other-cwd/no-cwd/no-id/bad-cwd/empty-id/alias/ambiguous/invalid-sibling/loose-mode/restored). 시험 중 `broker.identity` 파일은 원본만 만든다(재시작과 무관한 기존 차이, leftovers 비교에서 제외).
- 회귀: `sdk_client_e2e rust` 69/69(SDKC_TAG=brr), `mcp_serve_probe --tag brr` 124/125(1 원본 흔들림, 다름 0), `acp_probe broker` 17/20(전과 같은 3개: peer_load_live·peer_prompt·load_closed).
- 남은 차이: doctor 보수의 저널·계획·확인·`--yes`·위험 허가 없음. `restart_busy` 판정의 task artifact 정리 대기 없음. 옛 소유자 종료 확인은 pid 부재(좀비는 살아 있는 것으로 보임; 원본은 observeProcessIncarnation).
- 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
2026-11-21 06:17:57 [250-BrokerCoordPrereq] 시작: B-coord (coordinator session.create 입력·서명 env·사이드카 서명·deferred/ephemeral)
2026-11-21 06:30:00 [250] 재개: 브로커 입력·요청 JSON·env·deferred 신호·ephemeral 거절 코드 반영, 호스트 요청 읽기 반영(check 통과). 다음: 사이드카 서명(ring)
2026-11-21 06:40 [250] 사이드카 서명(sidecar/signing.rs: ring Ed25519, canonical JSON, 이전 표지 검증·오류문) 구현, main에서 키 거둠(check 통과). 다음: 호스트 ephemeral·deferred
2026-11-21 06:55 [250] 호스트 ephemeral(SessionManager 메모리 세션·host_registered ephemeral·사이드카 session_file null)·deferred(Slack 대상 없음 거절) 구현, check 통과. 다음: worktree 판단, 시험
2026-11-21 07:40 [250] 단위시험 추가(signing 3·host_lifecycle 1·ops_tests 1), 교차(원본 coordinator×gjcn 브로커) 통과, 회귀 실행 중
2026-11-21 08:05 [250-BrokerCoordPrereq] 끝: B-coord
# B-coord (250)
- 브로커: `ops_lifecycle.rs` 거절부 교체(ephemeral 불리언·create 전용·호스트 오버라이드면 `ephemeral_unsupported`, readiness immediate|deferred(deferred는 create 전용), 조정자 stateDir/서명 키/검증자 id 짝 규칙, worktree 모양 검사, `coordinatorSessionId/Branch`), `lifecycle.rs`(요청 JSON을 원본 키 순서로, 호스트 env `GJC_COORDINATOR_SESSION_STATE_FILE`·`…_SIDECAR_SIGNATURE_REQUIRED/SIGNING_KEY/KEY_ID`, 응답 `coordinatorSidecarKeyId`·`readiness:"prepared"`, 서명 비밀 진단 가림, deferred 대기 신호 `session_prepared`), `dispatch.rs capabilities.ephemeralSessions`는 호스트 오버라이드 유무로 계산(원본 `supportsEphemeralSessions`), 디버그 빌드 전용 `GJC_BROKER_TEST_PACKAGE_GENERATION`(원본 클라이언트 교차 시험용).
- 호스트: `sidecar/signing.rs`(ring Ed25519, PKCS8 DER base64 키, 시작 때 환경에서 거두어 지움, canonical JSON 서명·이전 표지 검증·원본 오류 문구), `sidecar.rs`(서명 필수 판정, 씨앗 예외, 서명 칸 포함 하트비트 비교), `host_lifecycle.rs`(요청의 ephemeral·readiness·조정자 칸 검증), `gjc-session SessionManager::in_memory_with_id`(임시 세션: 디스크 쓰기 없음), `print.rs open_session`·`runtime.rs`(임시면 session_file null), `host_index.rs`(`host_registered`에 `ephemeral:true`, 원본 칸 순서), `host.rs`(deferred는 원본 Slack 문구로 거절).
- 대조: `parity/broker_coord_probe.py` 38사례, 차이 2(deferred 실패 산출물 모양, worktree 준비 미이식). 교차: `parity/coordinator_broker_cross.py` 원본 coordinator × gjcn 브로커·호스트 start_session→read_status→send_prompt→stop_session이 원본×원본과 같은 결과.
- 시험: gjc-broker 66+14, gjc-cli sidecar·host, gjc-session 184 통과. sdk_client_e2e 69/69(첫 실행 1건 `broker publication is unavailable` 흔들림, 재실행 69/69), broker_restart_probe diff 0, mcp_serve_probe 124/125(원본 흔들림 1), clippy 손댄 파일 새 경고 0.
- 남은 차이: worktree 준비(`planLaunchWorktree` 계열) 미이식 → `unavailable`; deferred 성공 경로(`session_prepared`·`session_activate`)와 시작 실패 산출물(`lifecycle.failure.*.json`·롤백 증거) 미이식 → deferred는 spawn_failed 일반 진단; 서명 키 부트스트랩 URL 미이식.
- 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
2026-11-21 08:54:44 호스트 sdk 상태 형식: 시작

## 호스트 sdk 상태 형식 (254-HostSdkStateFormat, 2026-11-21)
- 시작 09:00. 대조: `parity/coordinator_s3_cross.py --scenario front` orig+orig 대 gjcn+gjcn(복사본으로 격리 경로) 호스트 쪽 차이 18건 → **0건**(원본 2회 실행도 서로 0). 18건 = ① `work/state/sdk/<sid>.json` 직렬화 ×3단계, ② `.lifecycle.json`·`.lifecycle.ready.json`의 effectMarker ×6, ③ `.gjc-exact-replace-destination-*` 자리표시 파일 ×3, ④ `snapshots/…` 5개.
- 원본 근거(0.20.0): endpoint는 브로커가 띄운 호스트(`--host-form broker`)에서 네이티브 `NotificationServer`가 `gjc-sdk/src/discovery.rs` `write_endpoint`로 쓴다(pretty JSON, 키 순서 `version·sessionId·pid·host·port·url·token·startedAt·updatedAt·stale`, 끝 줄바꿈 없음, `url=ws://127.0.0.1:<port>`). 터미널 화면 호스트(`GJC_NOTIFY=off`)는 `sdk/host/websocket-transport.ts`의 한 줄 JSON `{version·sessionId·url·token·pid}`(`url` 끝 `/`)이다. 두 형태를 실측으로 갈랐다(헤더 probe의 `# endpoint 키` 줄이 원본과 같다).
- effectMarker: 원본 `lifecycle.ts` 7144 `randomUUID()`. 이쪽은 `lc-<hex32>`였다 → UUID v4(`ops_lifecycle::uuid_v4`, `lifecycle.rs start_host`).
- 준비 표지: 원본 `writeSessionLifecycleReady`(lifecycle.ts 2236~)가 목적지에 빈 파일을 만들고 네이티브 `exactReplacePath`(path_identity.rs 7420 `.gjc-exact-replace-destination-{ino:x}-{pid:x}`)로 바꿔 비워진 자리표시 파일이 0600으로 남는다. 같은 끝 상태를 하드 링크로 낸다(`host_lifecycle.rs write_ready_marker`).
- snapshots: 원본 `RevisionStore`(`sdk/host/query/revision-store.ts`)가 조회마다 `<상태 루트>/sdk/snapshots/<세션>/{objects/<청크 sha256>, manifests/<판 sha256>.json}`을 쓴다. 새 `host_snapshots.rs`가 직렬화(정규 JSON 4 MiB 청크, 배열 `items`·객체 `fields`·문자열 색인 `plainStringBytes/isString/stringIndex`), 판 수명(자원당 8판, 핀 된 판 보존, 같은 해시는 새 파일 정리), 닫을 때 디렉터리 삭제를 옮겼다. 쓰기는 전용 스레드(조회 응답 길을 막지 않음). 훅: `host.rs page`·`host_meta.rs revision_of`(생성), `Meta::grant/forget`(핀), `close`/`restart`(삭제).
- 확인: `cargo test -p gjc-cli host`(121+)·`sidecar`(19)·`-p gjc-broker`(66+14) 통과, clippy 손댄 파일 새 경고 0. `sdk_client_e2e.py` Rust 브로커 69/69, `host_index_probe.py` 19/19, `host_probe` 기본 12/12·`--controls` 11/11(2회)·`--meta`(`--mode host`) 원본 2회째와 12/12(원본 1회째는 원본 자체가 부하로 흔들려 orig 대 orig도 3구획 다름). 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
- 남은 차이: 15분 TTL `sweep()`·일반 실수의 JS `Number` 지수 표기·정수형 키의 JS 키 순서는 따르지 않는다. 자원 id는 항상 `default`(원본 `selector.resourceId`는 이 호스트가 받지 않는다).

# spawn 권한 (259-BrokerSpawnAuthority)
2026-11-21 11:01:48 [259-BrokerSpawnAuthority] 시작: session.spawn·task.dag 이식 (태그 spw)

## 조사 결과 (원본 실측, 격리 `/tmp/spw-h`, 모의 모델)
- 원본 `session.spawn`은 **마스터 세션**(`gjc --master`, 대화형 TUI 전용·TTY 필수)만 부를 수 있다. 마스터 호스트가 색인에 `masterRole{version:2,ownerSessionId,launchPid,launchProcessIncarnation,role:"master",attestationEpoch}`를 올리고(직접 행 endpointGeneration 0 + 유효 endpoint 행), 마스터의 Bash 도구가 `gjc sdk spawn --cwd … --prompt … --json`을 **프로세스 안에서** 처리해 `GJC_MASTER_CAPABILITY`(메모리에만 있는 32바이트)를 브로커 `session.spawn`에 실어 보낸다(원본 `tools/bash.ts` `isStrictDirectSdkSpawnCommand`, `sdk/cli/master-cli.ts`). 브로커는 색인에서 유효한 마스터 호스트 행을 정확히 하나 찾고 그 호스트 endpoint에 WebSocket으로 붙어 `master_capability_verify`(nonce·epoch·capability)를 보내 `ok`를 확인한다(`master-capability.ts`).
- 실측한 정상 생성(원본 마스터 TUI → 원본 브로커): `sdk/spawn-authority.jsonl` 7줄(prepared → substrate_starting(childId) → substrate_starting(+substrateProof) → authority_active(+authority) → seed_prepared → dispatching → accepted), `sdk/lifecycle-ledger.jsonl` 1줄 `{version,identity,requestHash,spawnAnchor:true,state:"accepted",ts}`, 응답 `{code:"spawn_accepted",claimId,sessionId,substrateKind,seed:{phase:"accepted",clientRef,commandId,turnId,status:"accepted"}}`. 원본은 tmux가 있으면 **tmux 기판**(`native-tmux`, 마스터가 tmux 안에 있든 없든 `resolveGjcTmuxBinary`로 고른다)을 쓰고 없으면 headless. 이 구현은 tmux 기판을 옮기지 않았고 headless만 쓴다(차이로 기록).
- 원본 저널 7줄을 Rust `SpawnStore`가 그 신원 키로 그대로 다시 읽는다(HMAC·정렬 규칙 일치, 단위 시험 `replays_the_journal_written_by_the_original_broker`, 고정물 `parity/fixtures/spawn-authority/`).

## 조각 계획
1. **A. 장부(`spawn_authority.rs`)** — 끝: 검증기·상태 간선·claimOrJoin·persistTransition/Authority/SeedObservation·저널 복구. 단위 시험 4.
2. **B. 마스터 권한 검증(`master_capability.rs`)** — 색인 + endpoint 읽기 + `master_capability_verify` WS.
3. **C. headless 기판(`spawn_substrate.rs`)** — 발사·증명 상태 파일(`spawn-substrates/<providerIdentity>.json`)·검증·소유자 해석·닫기.
4. **D. `session.spawn`(`ops_spawn.rs`)** — 입력 검사, 진행 중 중복, 관리 작업 충돌 거절, claim 구동, 등록 대기, 핀 고정 prompt 전달, 재생·터미널 응답, 시작 때 claim 복구, `session.list.spawnedBy`.
5. **E. 클라이언트·CLI** — `gjc-sdk` spawn 호출, `gjcn sdk spawn`(마스터 환경에서만).
6. **F. 검증** — `parity/broker_spawn_probe.py`.
7. **G. task.dag** — 이번에 하지 않으면 계획으로만 남긴다(`managed-task-dag.ts` 1930줄 + `managed-task-verification.ts` 642 + 도메인 스냅샷·enrollment).

[259] 조각 A(장부)·B(마스터 검증)·C(headless 기판)·D(`session.spawn`: 입력·신원·진행 중·claim 구동·재생·복구·닫기·고아 거두기·`spawnedBy`) 코드 작성, `cargo check -p gjc-broker` 통과. 다음: 모의 마스터 호스트 시험과 원본 대조.
2026-11-21 12:03:45 hsc 시작: 호스트 쪽 남은 차이 조사

2026-11-21 13:20 [259] 조각 D 확인·마무리 (`session.spawn`, 태그 spw, 격리 `/tmp/spw-h`).
- 검증 도구 `parity/broker_spawn_probe.py`: 같은 요청 열을 원본 브로커(PATH에서 tmux를 뺀 headless)와 Rust 브로커에 보낸다. 권한 있는 경로는 원본 마스터 TUI(`gjc --master`, 모의 모델)의 Bash 도구가 `gjc sdk spawn`을 돌려 만든다(마스터 권한은 TUI 메모리에만 있다). 입력 검사 15건·권한 거절 3건(잘못된 capability·owner·epoch)·정상 생성·같은 키 재생(같은 sessionId)·같은 키 다른 cwd 충돌·모르는 모델·`session.list.spawnedBy`·`session.close`(자식 닫기, 재시도)·`spawn-authority.jsonl` 모양(키 목록·상태 열 9줄)·`lifecycle-ledger.jsonl`의 spawnAnchor 행을 정규화해 비교한다. 원본 2회 사이 다른 칸 0개, 원본 대 Rust 비교 517칸 중 다른 칸은 아래 두 가지뿐.
- 차이 1: `task.dag` — 원본 `invalid_input`("task.dag authorization is invalid"), Rust `unknown_operation`. **task.dag 미이식(계획만)**: `managed-task-dag.ts` 1930줄 + `managed-task-verification.ts` 642줄 + 도메인 스냅샷·enrollment 저장소가 필요하다. 대신 `<agentDir>/.gjc/managed-task-enrollments/index.json`이 있으면 브로커가 시작을 거절하고(원본 "Broker cannot establish complete managed enrollment membership.") spawn 접수도 fail-closed 한다.
- 차이 2: 자식 `<cwd>/.gjc/state/sdk/` — 원본은 `<id>.json`(호스트 상태 파일)·`.lifecycle.ready.json`도 남기고 Rust 호스트는 `<id>.lifecycle.json`만 남긴다. 브로커 쪽이 아니라 호스트(hsc 담당) 쪽 차이다. 응답·장부·저널에는 영향 없다.
- 이식하지 않고 명시 거절/차이로 둔 것: tmux/psmux 기판(항상 `substrateKind:"headless"`), `modelPreset`(`unavailable`, 프로필 검증이 gjc-cli에 있어 순환), 호스트 시작 실패 산출물(`readSessionLifecycleFailure`; 시작 실패 사유는 항상 `child_registration_timeout`), `gjc-sdk`·`gjcn sdk spawn` 클라이언트(마스터 권한이 Rust 호스트에는 없어 쓸 곳이 없다).
- 단위 시험: `ops_tests`의 session.spawn 입력 거절·`broker.rs`의 키 없는 spawn 프레임을 원본 실측으로 고쳤고 `cargo test -p gjc-broker` 70+14, `-p gjc-sdk` 44 통과. clippy: 건드린 파일 새 경고 0(collapsible_if 1건 고침).
- 회귀: `sdk_client_e2e.py rust`(SDKC_TAG=spw, 세대 gjcn-0.1.0) 69/69, `broker_probe.py` 다른 것 0(runtime 경로만), `broker_query_probe.py` CLI 30건 0건·브로커 35건 중 2건(`model.known/unknown` — 격리 HOME에 모델이 없어 나는 문구, 이번 변경과 무관한 하네스 환경 차이).

## 호스트 쪽 남은 차이 (261-HostSdkCorrelation, 태그 hsc, 2026-11-21)
- 재생: `coordinator_s3_cross.py --scenario stop2|reads|prompt --pairs orig+orig gjcn+gjcn` 호스트 쪽 차이 stop2 14(① `start`·`busy`의 사이드카 `correlation_id` ×2, ② 작업 폴더 `_session-<sid>/token-logs/token-log.jsonl` ×12)·prompt 8(sdk 스냅샷 객체·manifest 크기). 원인 3가지.
- ① `correlation_id`·토큰 로그는 **TUI 호스트만** 쓴다. 원본 `main.ts` 2533 `onChatUsage`(토큰 로그)와 `agent-session.ts` 6096~6190 `publicationCorrelationId`(`sdkRunTokensByAttemptScope`)는 `--host-form broker`로 띄운 헤드리스 자식(`createLifecycleAgentSession`)에는 없다 — 원본 호스트를 두 형태로 직접 띄워 실측(TUI 호스트: 토큰 로그·`correlation_id` 있음, 브로커 호스트: 둘 다 없음). `sidecar.rs`에 `broker_form`(`set_broker_form`)을 두고 `token_log`·`post_publication`의 correlation에서 건너뛴다. `host_core.rs`가 `args.host_broker`를 `Runtime::set_broker_form`(runtime.rs)으로 전한다.
- ② 후속 기록 키 순서: 원본 `session-state-sidecar.ts` 2194 `{status, correlation_id, error, observed_at}`. 이쪽은 error·observed_at 뒤에 붙였다 → 순서를 맞춤(`post_publication`).
- ③ 스냅샷 `usage.tokens` 51 차이: 원본 `context-estimation.ts` 76 `estimateToolSchemaTokens(session.agent.state.tools)`는 `_i` 의도 필드를 요청 때 `agent-loop.ts` 3735~가 끼우므로 세지 않는다. 이쪽 `Runtime::context_usage`(runtime.rs)는 이미 `_i`가 든 스키마를 세던 것을 `_i`(properties·required)를 뺀 사본으로 센다(`/context`의 `cmd_context.rs` 70과 같은 처리). 세션 시험 `host`/`sidecar` 143 통과(새 시험 `브로커가_띄운_호스트는_토큰_로그와_상관_id를_쓰지_않는다`).
- 결과: stop2·reads·prompt 호스트 쪽 차이 **0**(orig+orig 대 gjcn+gjcn; prompt는 orig 재시도 1회 포함). 알려진 흔들림: stop2에서 6회 중 1회 원본 쪽 호스트가 stop 단계에 endpoint·snapshots를 더 오래 들고 있어 35건 "기준 쪽에만"(부하 때 원본 호스트 정리 지연, 3회 재실행 0). front 차이 0 유지는 아래 회귀로 확인.
- 회귀: `sdk_client_e2e.py rust`(SDKC_TAG=hsc, 세대 gjcn-0.1.0, Rust 브로커) 69/69, `host_index_probe.py` 19/19, host_probe(HOST_PROBE_TAG=hsc) 기본 12/12·`--controls` 11/11·`--meta` 원본 2회째와 12/12(원본 1·3회째는 원본끼리도 10/12, 프레임 도착 순서 경주)·`--queue` 원본 2·3회째와 6/6(첫 실행은 부하로 2/6), clippy 손댄 파일 새 경고 0. 운영 broker.json pid 3362007·startedAt 1795149336910 전후 동일.
