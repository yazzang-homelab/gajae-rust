# Coordinator MCP 재구현 조사와 계획 (읽기 전용)

경로 약칭: `U/` = `upstream/packages/coding-agent/src/`, `N/` = `gjcn/crates/`, `P/` = `parity/`. 줄 번호는 이번 조사에서 파일을 직접 읽어 확인했다. 원본 바이너리는 이 조사 세션에서 실행하지 못했다(bash 제한). 원본 출력이 필요한 기대값은 모두 S1 0단계 측정으로 정한다. 파일은 고치지 않았다.

## 0. 요약
- Coordinator MCP는 원본 `U/coordinator-mcp/` 12개 파일 약 1.8만 줄이다. `server.ts` 12126, `question-state.ts` 2953, `projection-scan.ts` 593, `codex-handoff.ts` 553, `codex-wake-publisher.ts` 430, `question-gate-codec.ts` 390, `policy.ts` 385, `event-webhook.ts` 317, `session-reaper.ts` 202, `durability.ts` 201, `model-preset.ts` 117, `safety.ts` 81. 계약은 `U/coordinator/contract.ts`에 있다.
- 외부 컨트롤러(Hermes, Codex/Claude 플러그인, 일반 봇)에게 줄 단위 JSON-RPC 위에서 MCP 도구 23개를 내놓는다. 상태는 SDK 브로커와 자체 내구 상태 사이에 있다. 자체 상태는 WAL, 레지스트리, 저널, projection으로 이루어진다.
- gjcn에는 이미 `mcp-serve coordinator|hermes --check`가 있다(`N/gjc-cli/src/subcmd/mcp_serve.rs` 83-152). 서버 본체와 `gjcn coordinator`는 없다. 지금은 `mcp-serve coordinator`가 'not supported yet'(종료 2)을 내고, `coordinator`는 `main.rs:145`의 not_supported_yet으로 간다.
- 순서: S1(CLI·전송·카탈로그·빈 네임스페이스 읽기) → S2(내구 상태 핵심·등록 세션 읽기) → S3(생명주기·턴 변경, 선행 B-coord) → S4(webhook·Codex egress·전환).
- 가장 큰 위험은 세 가지다.
  - ① 읽기 호출조차 공유 상태를 쓴다.
  - ② 서버를 띄우기만 해도 webhook과 Codex로 재전송이 일어난다.
  - ③ gjcn 브로커와 호스트는 아직 coordinator 생명주기 입력과 사이드카 서명을 지원하지 않는다. 그래서 S3은 먼저 원본 브로커·호스트와 짝지어 검증한다.

## 1. 원본이 하는 일과 사용자
### 1.1 하는 일
- **전송**: `runCoordinatorMcpStdio`(`U/coordinator-mcp/server.ts` 12109-12126)가 `pumpCoordinatorMcpStream`(11933-12107)을 돌린다. 동작은 다음과 같다.
  - 개행으로 끝나는 JSON 한 줄이 요청 하나다.
  - 깨진 줄은 응답 없이 버린다. SDK 서버는 -32700을 내는 것과 다르다.
  - id가 없거나 null이면 알림이므로 응답하지 않는다.
  - `ping`은 큐를 거치지 않는 제어 차선으로 처리한다.
  - 동시에 32개까지 처리하고, 큐는 256까지 받는다. 넘치면 `-32000 server_busy: coordinator request queue is full`이다.
  - 처리기가 예외를 던지면 `-32603 coordinator_request_failed`이다.
  - EOF가 오면 처리 중인 일과 쓰기를 최대 30초 동안 마저 끝낸다. EPIPE는 조용히 끝낸다.
- **메서드**(`handleJsonRpc` 11793-11834):
  - `initialize`: `{protocolVersion:"2024-11-05", capabilities:{tools:{},prompts:{},resources:{}}, serverInfo:{name:"gjc-coordinator-mcp", version}}`. 클라이언트가 보낸 protocolVersion은 보지 않는다(SDK 서버는 협상한다).
  - `ping`: `{}`.
  - `tools/list`: `COORDINATOR_MCP_TOOL_NAMES.map(toolSchema)`.
  - `prompts/list`: `{prompts:[]}`. `resources/list`: `{resources:[]}`.
  - `tools/call`: `coordinatorToolResult`(11847-11854)로 감싼다.
  - 나머지: `-32601 unknown_method:<method>`.
- **tools/call 공통**(`callTool` 8560-11790):
  - 맨 먼저 `ensureQuestionStateReady()`(3531-3545)를 부른다. 이 함수는 `initializeCoordinatorNamespace`를 실행하고, 이어 `reconcileCompletedDelegateResponsePins`(7261-)를 실행한다. 모르는 도구도 이 단계를 거친다.
  - 모르는 도구의 답은 `{ok:false, reason:"unknown_tool", tool}`(11786)이다.
  - 예외는 `publicError`(5325-5360)가 공개 코드로 바꾼다. 코드 표 `PUBLIC_ERROR_MESSAGES`는 1267-에 있다. 표에 없는 코드는 `unavailable`이다.
  - 결과 본문은 `textResult`(573-581)가 만든다. `JSON.stringify(payload)` 한 줄이다. `isError`는 `ok===false`이면 참이다. 단, `wait_expired:true`이면서 `reason:"timeout"`이고 error가 없으면 거짓이다.
- **변경 게이트**: `requireCoordinatorMutation`(`U/coordinator-mcp/policy.ts` 334-342)은 변경 도구 12개 모두에서 처리기 첫 줄에 있다.
  - 등급이 꺼져 있으면 `coordinator_mutation_class_disabled:<c>`가 나고, publicError를 거쳐 `unavailable`이 된다.
  - `allow_mutation !== true`이면 `{ok:false, reason:"coordinator_mutation_call_not_allowed:<c>"}`이다.
- **설정**(`buildCoordinatorMcpConfig` policy.ts 189-227). 입력은 `process.env`이며, Bun이 cwd `.env`를 자동으로 읽어 넣었을 수 있다.
  - 환경 변수: `GJC_COORDINATOR_MCP_WORKDIR_ROOTS`(구분자 `[\n,;]`와 `:`), `_MUTATIONS`(없으면 `_ENABLE_MUTATION_CLASSES`. `all`, 별칭 session/prompt/question/report), `_ARTIFACT_BYTE_CAP`(없으면 `_ARTIFACT_MAX_BYTES`. 기본 64KiB, 최대 1MiB, 숫자만), `_PROFILE`/`_REPO`(cleanScope: `[^a-zA-Z0-9_.-]+`를 `-`로 바꾸고 100자까지), `_STATE_ROOT`, `_CODEX_TOKEN_ROOT`, `_SESSION_COMMAND`, `_REQUIRE_WORKTREE`, `_SESSION_IDLE_TTL_MS`/`_SWEEP_INTERVAL_MS`, `_FORCE_STOP`, `GJC_WORKTREE_DIR`(프로젝트 dotenv는 무시), `GJC_SESSION_ID`.
  - 네임스페이스 id: `ns1_` + sha256(canonicalJson{profile_exact, profile_present, repo_exact, repo_present})의 앞 32 hex(48-60).
- **상태 배치**.
  - stateRoot: `_STATE_ROOT`가 있으면 그것을 쓴다. `GJC_SESSION_ID`가 있으면 `<cwd>/.gjc/_session-<encodeURIComponent, '.'→%2E>/state/coordinator-mcp`이다(`U/gjc-runtime/session-layout.ts` 36-38, 72-75, 104-106, 186-188). 둘 다 없으면 `<cwd>/.gjc/state/coordinator-mcp`이다.
  - 정식(canonical) 상태: `<stateRoot>/v1/<ns>/{namespace-registry.v1.json, namespace-registry.lock, events/event-journal.jsonl(+.lock), sessions/<id>/transaction.v1.json(+transaction.lock, history.*.v1.json)}`(question-state.ts 449-469).
  - projection: `<stateRoot>/v1/<ns>/projections/{sessions/<id>.json, session-states, turns, reports, codex-handoffs, codex-wake-events, event-webhook-*}`(policy.ts 354-356).
  - 레지스트리 초기값: `{schema_version:1, namespace_id, creations:{}, deletions:{}, roster:{}, scheduler_revision:0, scheduler_cursor:"", retained_sessions:{}, delivery_discovery_cursor:"@session:"}`(question-state.ts 1302-1323). JSON 한 줄이고 원자적으로 쓰며 0600이다. 디렉터리는 0700이다.
- **기동 때 부수 효과**(3439-3530): 서버를 만들자마자 아래가 돈다.
  - webhook 설정을 읽는다. 설정이 잘못되면 `event-webhook-errors.log`에 적는다.
  - webhook이 켜져 있으면 저널 전체를 재생 큐에 넣는다.
  - 모든 Codex handoff의 wake를 재발행 큐에 넣는다.
  - stdio이면 session reaper를 시작한다(12111). reaper는 ephemeral 세션만 거두며, 유휴 TTL 기본 30분(최소 1분), 주기 5분(최소 30초)이다(6954-).

### 1.2 사용자
| 사용자 | 띄우는 법 | 근거 |
|---|---|---|
| Hermes 컨트롤러 | `gjc setup hermes --root … [--gjc-command X]`가 `{command: gjc|X, args:[mcp-serve, coordinator], env:{WORKDIR_ROOTS, PROFILE, REPO, STATE_ROOT, GJC_CODING_AGENT_DIR, MUTATIONS, ARTIFACT_BYTE_CAP, SESSION_COMMAND, REQUIRE_WORKTREE, SETUP_*서명}}`를 렌더한다. 토큰 하나면 실행 파일만 바꾸고, 여러 개면 명령 전체를 그대로 쓴다. | `U/setup/hermes-setup.ts` 414-436, 525-561, `upstream/docs/hermes-mcp-bridge.md` 5-60, 320-358 |
| Codex·Claude Code 플러그인 | `gjc setup codex|claude`가 `.codex.mcp.json`/`.mcp.json`에 `gjc mcp-serve coordinator`와 env(ROOTS=프로젝트, REPO, SESSION_COMMAND=`gjc --worktree`, 변경 기본 꺼짐)를 넣는다. 호스트는 `gjc_delegate_plan/execute`를 부른다. Codex 재개 다리는 `register_codex_handoff`, 네이티브 훅의 호스트 문맥(`U/hooks/mcp-delegate-host-context.ts:108`), wake 발행기다. | `U/setup/host-plugin-setup.ts` 55-120 |
| 일반 봇 | `gjc mcp-serve coordinator`. `hermes`는 같은 계약의 별칭이다. | `upstream/docs/bot-integration.md` 13-25, 57-61, 83-85 |
| 사람·스크립트 | `gjc coordinator [check|tools|doctor] [-j]`는 읽기 전용이다. `gjc coordinator-mcp …`는 레거시 루트 별칭으로 `mcp-serve coordinator`로 바뀐다. | `U/commands/coordinator.ts` 1-130, `U/cli-main.ts` 374-377 |

`gjc coordinator` 동작(`U/commands/coordinator.ts`):
- action이 없으면 `check`이다.
- 알 수 없는 action: stderr에 `unknown_coordinator_subcommand:<a>`, 종료 1. `--json`이면 `{ok:false, reason, subcommand}`를 낸다.
- `check`: 사람용 출력은 `server/protocol/readOnly/tools` 네 줄이고, JSON은 `{ok, server{name, protocolVersion}, readOnly:true, tools}`이다.
- `tools`: 한 줄에 하나, 또는 JSON `{ok, tools}`.
- `doctor`: 사람용 출력은 `ok: <b>` 다음에 `status\tid\tdetail` 줄들이다. JSON은 `{ok, checks}`이다. 검사는 순서대로 workdir_roots(비면 fail, detail은 roots를 `:`로 이은 것), session_mutations, session_command(없으면 warn), namespace(profile·repo가 모두 있어야 pass), event_webhook이다. event_webhook은 `parseEventWebhookConfig()`이며 명시 env 없이 `$credentialEnv`로 찾는다. 결과가 ok:false여도 종료 코드는 지정하지 않는다(0으로 추정되며 측정이 필요하다).

## 2. 도구 표 (계약 `COORDINATOR_MCP_TOOL_NAMES` = 23개, 행 23개)
- 등급: R은 읽기다. 변경 도구는 S=sessions, Q=questions, P=reports 등급이다.
- 스키마 줄과 처리 줄은 모두 `U/coordinator-mcp/server.ts` 기준이다. 스키마 함수 `toolSchema`는 583-1039에 있다.
- *는 필수 입력이다. 변경 도구는 모두 `idempotency_key*`와 `allow_mutation*`가 필수다. 예외는 stop_session으로, idempotency_key가 없다.

| # | 도구 | 입력 요지 | 등급 | 의존 하위 시스템 | 스키마 | 처리 | 슬라이스 |
|---|---|---|---|---|---|---|---|
| 1 | gjc_coordinator_list_sessions | {} | R | 브로커 `session.list`(root마다 쪽 넘김 5864-5943, `brokerSession` 5640-5690, `listSessions` 6068-6097), 범위 거르기·공개 모양(1679-1735), projections/sessions 스캔 `registered`(6111-6128) | 1026-1037 | 8565-8580 | S1 |
| 2 | gjc_coordinator_read_status | session_id? | R | 목록 모드: 브로커 목록 + brokerLiveness. 세션 모드: `recoverCanonicalNamespaceProjections`(8034-8070), projection, `reconcileSessionRuntime`(4184-), WAL broker 신원, `findPersistedBrokerAuthority`(5944-), session-states | 866-872 | 8828-8917 | S1(목록·not_found·invalid) / S2(등록 세션) |
| 3 | gjc_coordinator_read_tail | session_id*, lines?(기본 80, 최대 400. 3291-3295) | R | projection, reconcileSessionRuntime, 세션 질의 `session.last_assistant`(5265-5288, 라우터 5104-5167) | 873-879 | 8918-8937 | S1(not_found·invalid) / S2 |
| 4 | gjc_coordinator_list_questions | session_id*, turn_id?, status?(기본 pending, all, open) | R | question-state WAL(`ensureQuestionTransaction` 4094-), `reconcileQuestions`(4504-, Q12 쪽 스냅샷 5168-5263), question-gate-codec | 880-891 | 8938 → 7051-7068 | S2 |
| 5 | gjc_coordinator_list_artifacts | {} | R | 설정 allowedRoots | 892-894 | 8939 | S1 |
| 6 | gjc_coordinator_read_artifact | path* | R | policy(roots, state root 거부, O_NOFOLLOW, `/proc/self/fd` 신원 policy.ts 358-385), 바이트 상한과 UTF-8 경계(3376-3438). Linux 전용 설명 문구 | 855-865 | 8940-8947 | S1 |
| 7 | gjc_coordinator_read_coordination_status | session_id? | R | WAL·roster, projection 복구, `reconcileActiveTurnAcknowledgements`(8473-), 브로커 목록, session-states·turns·reports 스캔(projection-scan.ts), listQuestions, `exportRetainedDeliveries`(3547-), 저널 스냅샷(2067-2190), 권한 거르기(3987-4060) | 895-905 | 8948-9090 | S2 |
| 8 | gjc_coordinator_watch_events | after_seq?, session_id?, event_types?(종류 19개, 441-480), timeout_ms?(≤30초), limit? | R(장기 폴링) | 저널 읽기(2166-), fs.watch 대기(3297-3560), 삭제 레지스트리, `publicWatchSuccess`(1922-) | 906-924 | 9091-9342 | S2 |
| 9 | gjc_coordinator_register_session | session_id*, cwd*, tmux_session, tmux_target, visible, warp_attached, source, model | S | workdir 정책, 브로커 목록 신원, 앞선 projection의 sidecar_verifier(8606-8615), WAL 생성, `withToolIdempotency`(5480-5640), 저널 session.registered | 620-642 | 8581-8695 | S2 |
| 10 | gjc_coordinator_start_session | cwd*, prompt?, prepare_existing_thread?, mpreset?, model?, worktree? | S | model-preset.ts, 브로커 `model.resolve`(5690-), creation 레지스트리(claim/remote_started, question-state.ts 1744-1870), sidecar verifier 발급(ed25519, 3737-3765), 브로커 `session.create`(coordinatorStateDir·SigningKey·KeyId, readiness deferred, 10041-10062), 보상 `session.close`, 첫 프롬프트 | 643-667 | 9942-10228 | S3 |
| 11 | gjc_coordinator_retire_start_session | cwd, session_id, state_root, endpoint_generation, endpoint_mtime_ms, process_incarnation, host_incarnation, lifecycle_request_id, remote_create_key, creation_idempotency_key, request_digest (모두 필수) | S | creation 은퇴 증명, 브로커 `session.reconcile_uncertain`(10435) | 668-707 | 10229-10512 | S3 |
| 12 | gjc_coordinator_activate_session | session_id* | S | prepared 상태 증명, 세션 제어, 사이드카 서명 확인(279-292) | 708-723 | 10513-10617 | S3 |
| 13 | gjc_coordinator_stop_session | session_id*, force?, reason?, allow_mutation* | S | `reapSession`(6351-), `completeDeletionCleanup`(6223-6350), `forceEvictStaleSession`(6846-), 브로커 `session.close`, FORCE_STOP 능력, 저널 session.reaped | 724-743 | 9920-9941 | S3 |
| 14 | gjc_coordinator_send_prompt | session_id*, prompt*, queue?, steer?, turn_id?, force? | S | `claimCanonicalPrompt`(7358-7627), `dispatchOrRecoverPrompt`(7628-), 세션 제어 turn.prompt·follow_up·abort_and_prompt·`turn.steer`(10679), ACK 대기(`GJC_COORDINATOR_MCP_PROMPT_ACK_TIMEOUT_MS`), `withSessionTransition`(5028-) | 744-767 | 10618-10843 | S3 |
| 15 | gjc_coordinator_submit_question_answer | session_id*, turn_id*, question_id*, answer_binding*, answer*(`buildCoordinatorAskAnswerSchema` question-gate-codec.ts 159-) | Q | question-gate-codec, 답 바인딩, 제어 `workflow.gate_answer`·`ask.answer`, WAL 영수증 | 802-828 | 10850-11458 | S3 |
| 16 | gjc_coordinator_read_turn | turn_id*, session_id? | R | turns projection, reconcileSessionRuntime(observeQuestions) | 768-778 | 10844-10846 → 7086-7175 | S2 |
| 17 | gjc_coordinator_await_turn | turn_id*, session_id?, timeout_ms?(≤30분), poll_interval_ms?(≤10초) | R(장기) | 위와 같음, 대기 `waitForTurnStateChange`, `wait_expired` 계약 | 779-801 | 10847-10849 → 7176- | S2 |
| 18 | gjc_coordinator_report_status | status*, session_id?, turn_id?, summary?, blocker?, pr_url?, evidence_paths?(roots 안) | P | evidence 경로 정책(7072-7084), withToolIdempotency, WAL reports·outbox, reports projection, 저널 report.written | 829-854 | 11459-11785 | S2 |
| 19 | gjc_coordinator_register_codex_handoff | session_id*, thread_id*, endpoint*(unix 또는 루프백 tcp), token_file? | S | `registerCodexHandoff`(codex-handoff.ts 303-355), 토큰 파일 인가(codex-wake-publisher.ts 50-93), 엔드포인트 검사(94-115), `assertCanonicalHandoffAuthority`(3981-) | 925-949 | 8696-8752 | S4 |
| 20 | gjc_coordinator_read_codex_handoff | session_id* | R | readCodexHandoff(356-370), wake 이벤트 목록(527-551) | 950-956 | 8753-8788 | S4 |
| 21 | gjc_coordinator_ack_codex_handoff | session_id*, wake_key* | S | ackCodexWakeEvent(513-526) | 957-972 | 8789-8827 | S4 |
| 22 | gjc_delegate_plan | cwd*, task|prompt, session_id?, codex_host_session_id?, queue?, force?, mpreset?, model?, worktree?, await_completion?, timeout_ms?, poll_interval_ms? | S | start/send 경로 전부, `workflowPrompt`(/skill:ralplan, 1066-), 응답 핀(7261-), Codex 자동 바인딩(bindDelegateCodexHandoff 371-405, 호스트 문맥) | 973-1025 | 9343-9919 | S3(Codex 바인딩은 S4) |
| 23 | gjc_delegate_execute | 22와 같다(/skill:ultragoal) | S | 22와 같다 | 973-1025 | 9343-9919 | S3(Codex 바인딩은 S4) |

세기: 읽기 11개(1-8, 16, 17, 20), 변경 12개(9-15, 18, 19, 21-23). 이 중 questions 등급은 15번 하나, reports 등급은 18번 하나이고 나머지 10개는 sessions 등급이다.

## 3. gjcn에서 재사용할 것
| 자산 | 위치 | 쓰임 |
|---|---|---|
| `mcp-serve` 인자 처리, `--check` 페이로드, `--attach-only`, 계약 상수 | `N/gjc-cli/src/subcmd/mcp_serve.rs` 15-45(상수), 63-99(check), 101-152(run) | 상수는 새 계약 모듈로 옮겨 한 곳에서만 정의한다. coordinator 분기에서 서버를 띄운다. |
| 브로커 보장 정책 G1과 세션 붙기 | `N/gjc-cli/src/subcmd/mcp_serve_sdk.rs`의 `ensure`, `ensure_error_payload`, `session.get_endpoint`로 붙기, 쪽 넘김 루프(370-) | `brokerSession`의 ensure 단계(5648-5653)에 해당한다. S2의 read_tail, Q12, `context.get` 질의에 쓴다. 펌프는 그대로 쓰지 않는다: SDK는 깨진 줄에 -32700을 내고 요청마다 스레드를 띄운다(611-660). coordinator는 깨진 줄을 버리고 32/256 제한을 둔다. |
| SDK 브로커 클라이언트 | `N/gjc-sdk/src/broker.rs` 197-349 (`connect`, `request`/`request_frame`, `session_list`, `session_list_all`(커서 반복 검출), `get_endpoint`, `session_create/resume`, `EndpointAuthority::from_row`) | `paginatedBrokerSessionList`, `model.resolve`, `session.create`, `session.close`, `session.reconcile_uncertain` |
| 세션 호스트 클라이언트 | `N/gjc-sdk/src/lib.rs` 209-323 (`Client::connect`, `request_query(_page)`, `request_control`) | `querySession`, `controlSession`, Q12 쪽 스냅샷 |
| 연산 표 | `N/gjc-cli/src/sdk_ops.rs` 1-130 | S3 제어 연산(turn.prompt, turn.steer, ask.answer, workflow.gate_answer, GenericSafe) 확인 |
| 파일 잠금 | `N/gjc-sdk-state/src/file_lock.rs:1596` `with_file_lock`(원본 `config/file-lock.ts` 이식) | 레지스트리, 저널, 전사 잠금. 원본 프로세스와 같은 잠금 파일을 쓴다. |
| 원자적 쓰기와 0700 디렉터리 | `N/gjc-cli/src/sidecar/lock.rs` 36-63 `ensure_dir`, 65- `write_atomic`(원본 `durability.ts` 이식) | S1에서 `gjc-sdk-state`(새 `durability.rs`)로 옮기고 sidecar가 그것을 쓰게 한다. 하위 크레이트가 gjc-cli에 거꾸로 기대지 않게 하려는 것이다. |
| JS 호환 JSON | `N/gjc-sdk-state/src/js.rs:69` `js_json`, `N/gjc-cli/src/subcmd/config.rs:78` | `textResult` 본문(한 줄)과 CLI `writeJson`(2칸 들여쓰기). serde_json `preserve_order`가 이미 켜져 있다(gjc-cli Cargo.toml:27). |
| 자격 환경 | `N/gjc-session/src/models.rs` 117-178 `CredentialEnv::from_paths` | webhook 변수 찾기. 셸 rc 출처가 빠져 있다(§6 R7). |
| `encodeURIComponent` | `N/gjc-cli/src/owner.rs:34`(`session_create.rs:153`처럼 `.`→`%2E`를 더한다) | stateRoot `_session-<enc>` |
| Rust 브로커 | `N/gjc-broker`(session.list, get_endpoint, model.resolve, 생명주기 S5) | 짝지어 시험할 상대. coordinator 입력은 아직 거절한다(§4 B-coord). |
| 대조 도구 뼈대 | `P/mcp_serve_probe.py`(CLI_CASES, STATIC 대본, `--orig-runs 2` 불안정 사례 제외, 정규화, 자기 경로 프로세스만 정리, 운영 broker.json 확인) | `P/coordinator_mcp_probe.py`로 확장한다(§5). |

## 4. 슬라이스

### S1 — CLI, 전송, 카탈로그, 브로커·파일 읽기 도구(빈 정식 네임스페이스)
- **범위**
  - `gjcn coordinator [check|tools|doctor] [-j|--json]`과 레거시 별칭 `gjcn coordinator-mcp …`(→ `mcp-serve coordinator …`).
  - `gjcn mcp-serve coordinator|hermes`(stdio): 펌프, initialize, ping, tools/list(23개 스키마를 바이트까지 같게), prompts/list, resources/list, 모르는 메서드.
  - tools/call 공통: 네임스페이스 초기화, unknown_tool, publicError, 결과 감싸기.
  - 읽기 도구: list_sessions, read_status(목록 모드, 그리고 세션 모드의 not_found·invalid_session_id), read_tail(not_found·invalid), list_artifacts, read_artifact.
  - 변경 도구 12개의 게이트 거절 두 가지(등급 꺼짐, allow_mutation 아님).
- **S1이 다루지 않는 길(명시 거절)**: 아래 경우 원본 공개 오류 모양 `{ok:false, error:{code:"unavailable", message:"Coordinator service is unavailable."}}`로 답한다. stderr에는 `gjcn: coordinator <tool>: <이유> is not ported yet (S<n>)`를 한 번 찍는다.
  - ① 정식 네임스페이스가 비어 있지 않을 때의 모든 tools/call. 비어 있지 않다는 것은 다음 중 하나다: 레지스트리의 roster·creations·deletions·retained_sessions 중 하나라도 비어 있지 않음, `v1/<ns>/sessions/`에 `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` 항목이 있음, `projections/sessions/*.json`이 있음, `projections/codex-handoffs/`가 비어 있지 않음, 레거시 `<stateRoot>/<profile|unscoped-profile>/<repo|unscoped-repo>/sessions`가 비어 있지 않음.
  - ② 게이트를 통과한 변경 도구.
  - ③ list_questions, read_coordination_status, watch_events, read_turn, await_turn, read_codex_handoff.
  - 이유: 이 길들은 원본에서 WAL 복구와 재조정을 거치면서 상태를 쓴다. 흉내만 내면 공유 상태를 망가뜨린다.
  - 거절 목록은 PROGRESS와 단위 시험으로 고정하고, 해당 슬라이스가 들어오면 지운다. 이 단계에서는 운영 컨트롤러 설정을 gjcn으로 바꾸지 않는다.
- **파일**: 새 크레이트 `N/gjc-coordinator`(lib)를 만든다. 원본은 약 1.8만 줄이고 브로커도 별도 크레이트로 둔 선례가 있다.
  - `contract.rs`: 서버 이름, 프로토콜 버전, 도구 이름 23개, 이벤트 종류 19개.
  - `schema.rs`: `toolSchema` 583-1039와 `buildCoordinatorAskAnswerSchema()` 기본값(question-gate-codec.ts 159-).
  - `policy.rs`: policy.ts 48-227, 330-385, 그리고 `requireCoordinatorMutation`.
  - `webhook_config.rs`: event-webhook.ts 136-197. 검사만 하고 전달은 하지 않는다.
  - `errors.rs`: 1267-1350과 publicError 5322-5360, `toCoordinatorBrokerError` 211-245.
  - `state.rs`: question-state.ts 403, 449-470, 1302-1347(레지스트리 읽기), 빈 네임스페이스 판정, `registeredSessionIds`.
  - `broker_read.rs`: 1679-1735, 5640-5690, 5864-5943, 6068-6128.
  - `artifact.rs`: 3376-3438, policy.ts 228-260, 330-385.
  - `server.rs`: callTool S1 분기, handleJsonRpc, coordinatorToolResult.
  - `pump.rs`: 11933-12107.
  - `gjc-sdk-state/src/durability.rs`: sidecar/lock.rs의 ensure_dir와 write_atomic을 옮긴다.
  - gjc-cli 쪽: `subcmd/coordinator.rs`(새 파일), `subcmd/mod.rs` `entries()`에 등록, `subcmd/mcp_serve.rs`(상수 제거, 서버 호출), `main.rs`(별칭 경로 바꾸기).
- **원본 근거**: 위 줄 번호와 `U/commands/coordinator.ts` 1-130, `U/commands/mcp-serve.ts`(서버 분기 92-153), `U/cli-main.ts` 374-377.
- **대조**: `P/coordinator_mcp_probe.py`의 cli, wire, catalog, reads-empty, reads-live, gate 그룹과 상태 트리 대조(§5).
- **수용 기준**: §7 지시서의 A1-A7.
- **크기**: Rust 구현 2.3~2.8k줄. 대략 schema 550, policy 350, pump 250, server 350, broker_read 300, artifact 150, state 200, errors 150, webhook_config 120, CLI 200. 시험 0.7k줄, 대조 도구 0.5k줄(Python).

### S2 — 내구 상태 핵심 + 등록 세션 읽기 + 지역 변경
- **범위**
  - question-state.ts 대부분: 레지스트리, roster, WAL v1 검증·읽기·쓰기, history, delivery 커서, 은퇴 레지스트리 읽기.
  - projection-scan.ts, durability.ts(append, fsync 장벽).
  - 저널: 읽기와 꼬리 수리(2067-2190), 추가(2535-), 요약, publicWatchSuccess.
  - 대기 3297-3560: inotify 또는 같은 의미의 폴링. 원본 timeout과 limit 경계를 지킨다.
  - 복구와 재조정: recoverCanonical*(8034-), reconcileActiveTurnAcknowledgements(8473-), exportRetainedDeliveries(3547-), reconcileSessionRuntime(4184-).
  - 사이드카 runtime-state 읽기와 ed25519 서명 검증(279-292).
  - withToolIdempotency(5480-5640), delegate 응답 핀 정리(7261-).
  - 도구: read_status·read_tail(등록 세션), list_questions, read_coordination_status, watch_events, read_turn, await_turn, register_session, report_status.
- **유지할 가드**: webhook 설정이나 Codex handoff가 있으면 기동을 거절한다(§6 R3·R4). S3 도구는 계속 거절한다.
- **파일**: `gjc-coordinator/src/{wal.rs, registry.rs, journal.rs, watch.rs, projection.rs, recovery.rs, reconcile.rs, idempotency.rs, questions.rs, turns.rs, reports.rs, sidecar_verify.rs}`.
- **대조**
  - ① 원본끼리 기준선을 만든다. 원본 coordinator가 원본 브로커·호스트와 모의 모델로 start_session → send_prompt → await → report까지 만든 상태 디렉터리를 두 벌 복사한다. 원본과 gjcn이 각자 같은 읽기 대본을 돌린다. 응답과 끝난 뒤의 상태 트리를 견준다.
  - ② 역방향: gjcn이 report_status와 register_session을 쓴 상태를 원본이 읽는다.
  - ③ 잠금 교차: 원본과 gjcn이 같은 네임스페이스에 report_status를 각 50회 동시에 보낸다. 저널 seq가 끊기지 않고, state_corrupt가 0이고, 두 구현이 모두 읽을 수 있어야 한다.
- **수용 기준**: 미설명 차이 0. 교차 읽기·쓰기가 양방향으로 된다. 저널·WAL 불변식(seq 단조, 체크섬, 0600/0700)을 지킨다. 운영 가드가 그대로다.
- **크기**: Rust 9~11k줄. 크면 S2a(상태·저널·읽기 도구)와 S2b(register/report, 멱등)로 나눈다.

### B-coord — S3의 선행 조건 (브로커·호스트 쪽, 별도 담당)
- gjcn 브로커는 coordinator가 보내는 `session.create` 입력을 거절한다. 거절 대상은 `coordinatorStateDir`, `coordinatorSidecarSigningKey`, `coordinatorSidecarKeyId`, `ephemeral:true`, worktree target, `readiness:"deferred"`이다(`N/gjc-broker/src/ops_lifecycle.rs` 615-634).
- gjcn 호스트 사이드카에는 서명이 없다(`N/gjc-cli/src/sidecar.rs:23`).
- 옮길 원본:
  - `U/sdk/broker/lifecycle.ts` 7378-7382: 서명 env를 호스트에 넘긴다.
  - `U/gjc-runtime/session-state-sidecar.ts` 50-87, 902-905, 1819-1823: 사이드카 서명.
  - 브로커 deferred readiness와 ephemeral 처리.

### S3 — 생명주기·턴 변경 도구
- **범위**
  - start_session, retire_start_session, activate_session, stop_session, send_prompt, submit_question_answer, gjc_delegate_plan/execute. Codex 바인딩은 빼고 S4에서 한다.
  - model-preset.ts, question-gate-codec.ts, creation 레지스트리, sidecar verifier 발급(ed25519). 개인키는 프로세스 메모리에만 둔다.
  - claim·dispatch·ACK(7358-8030), reapSession·삭제 정리(6223-6952), session reaper(session-reaper.ts, server.ts 6954-).
- **대조 순서**: ① gjcn coordinator를 원본 브로커·호스트에 붙인다(격리 HOME에 원본 브로커를 띄우고 gjcn은 `--attach-only`). 이것을 원본 coordinator × 원본 브로커·호스트와 견준다. ② B-coord가 끝난 뒤 gjcn × gjcn 브로커·호스트로 다시 한다.
- **대본**: start(prepare 포함) → send → await → 질문 → answer → steer, queue → report → stop(force 게이트) → delegate plan(await_completion) → 같은 키 재요청 → 다른 입력의 같은 키(idempotency_conflict) → reaper(TTL 1분, 주기 30초).
- **수용 기준**: 미설명 차이 0. 남은 호스트 프로세스 0. 운영 가드가 그대로다.
- **크기**: Rust 8~10k줄. B-coord는 따로 1.5~2.5k줄.

### S4 — 외부 egress와 전환
- **범위**
  - event-webhook.ts 전부: outbox 기록 형식 공유(199-205), 재시도, 토큰 파일, `guardedPublicFetch` URL 가드(공인 주소 확인, 루프백 http만 허용), 기동 재생, 진단 로그, 세션 id 범위.
  - server.ts의 webhook 큐(2198-2530).
  - codex-handoff.ts와 codex-wake-publisher.ts: unix·tcp 위 WebSocket, 토큰 파일 인가, 10초 제한, `buildCodexWakePrompt` 126-143. server.ts의 wake 부분(2527-)과 도구 19-21. delegate의 `codex_host_session_id`와 호스트 문맥 추론.
  - CredentialEnv에 셸 rc 출처를 더한다.
  - S1·S2 기동 가드를 지운다.
- **전환**: `gjc setup hermes --gjc-command /path/gjcn`의 렌더 확인(한 토큰이면 `mcp-serve coordinator`가 붙는다). Codex 플러그인 `.codex.mcp.json`의 command 교체 절차를 적는다. 되돌리기는 설정 복원이다.
- **대조**: 루프백 가짜 webhook 수신기(본문, 헤더, 시도 순서 기록, 처음 N회 실패 주입)와 가짜 Codex app-server(unix와 127.0.0.1, 받은 프레임 기록)로 한다. 같은 저널에서 POST 열과 wake 프레임이 같아야 한다.
- **크기**: Rust 3~4k줄.

## 5. 대조 도구 설계: `P/coordinator_mcp_probe.py`
- **뼈대**: `P/mcp_serve_probe.py`를 따른다: `--tag`, `--orig-runs 2`(흔들리는 사례 제외), `--only`, 정규화, 자기 경로 프로세스만 정리. 원본은 `.orig/gjc-0.20.0`, gjcn은 `gjcn/target/debug/gjcn`이다.
- **격리**
  - 모드마다 `HOME=/tmp/cmp-<tag>-<mode>`를 쓴다(`/tmp/tbfollow` 씨앗 복사).
  - `cwd=$HOME/work`(git init), `GJC_CODING_AGENT_DIR=$HOME/.gjc/agent`, `GJC_COORDINATOR_MCP_STATE_ROOT=$HOME/coord-state`, `GJC_COORDINATOR_MCP_WORKDIR_ROOTS=$HOME/work`, `GJC_COORDINATOR_MCP_PROFILE=cmp`, `GJC_COORDINATOR_MCP_REPO=cmp`.
  - 다음을 반드시 지운다: `GJC_COORDINATOR_MCP_EVENT_WEBHOOK_*`, `GJC_SESSION_ID`, `GJC_COORDINATOR_SESSION_*`, `GJC_COORDINATOR_SIDECAR_*`.
  - 씨앗과 HOME의 `.env`와 셸 rc에 webhook 변수가 없음을 먼저 확인한다. 있으면 중단한다.
  - cwd에는 `.env`를 두지 않는다. Bun 자동 로드 영향은 별도 사례 하나로만 잰다.
- **대본 그룹(S1)**
  - `cli`: 아래 사례마다 stdout, stderr, 종료 코드를 견준다.
    - `coordinator`, `check`, `tools`, `doctor`와 각각의 `--json`·`-j`.
    - `bogus`, `bogus --json`, `--help`, `-h`, `check extra`, `--bogus-flag`.
    - `coordinator-mcp --check [--json]`, `mcp-serve coordinator|hermes --check [--json]`.
    - doctor 환경 행렬: roots `a:b,c;d`, MUTATIONS `all`/`session,prompt`/`bogus`/레거시 변수, SESSION_COMMAND 공백, PROFILE `my bot!`/REPO 빈 값.
    - doctor webhook 행렬: `https://example.invalid/h`, `http://127.0.0.1:9/x`, `http://example.com/x`, `::bad`, TOKEN_FILE 상대 경로, SESSION_IDS. doctor는 파싱만 하므로 송신이 없다.
  - `wire`: mcp_serve_probe의 STATIC과 같은 줄들. 숫자, 배열, 문자열, `{}`, id만 있는 줄, 알림, id 객체·문자열, method 숫자, `null` 줄, 깨진 JSON, 빈 줄, CRLF, prompts/list, resources/list, resources/read, initialize의 여러 버전.
  - `catalog`: tools/list 응답 줄을 정규화 없이 바이트로 비교한다.
  - `reads-empty`
    - list_sessions, list_artifacts.
    - read_status: `{}`, `{session_id:"../x"}`, `{session_id:"s-unknown"}`.
    - read_tail: `{}`, `{session_id:5}`, `{session_id:"s-unknown"}`.
    - read_artifact: 안쪽 파일, 바깥, state root 안, 없는 파일, 디렉터리, 마지막 구성 요소가 심링크, 70KiB(상한 경계에 다중 바이트), `{}`.
    - 도구 `nope`, params 없는 tools/call.
    - roots가 비었을 때와 `--attach-only`로 브로커가 없을 때.
  - `reads-live`: 각 모드의 바이너리로 `sdk session raw global session.create`를 실행해 root 안에 세션 하나를 만든다(모의 모델 `bench/discord_ask_mock.py`). 그다음 list_sessions와 read_status `{}`를 부른다.
  - `gate`: 변경 도구 12개 × {MUTATIONS 없음, MUTATIONS=all이면서 allow_mutation 없음/false/"true"(문자열)}. 게이트를 통과하는 사례는 원본이 실제로 실행하므로 S1에서는 견주지 않는다.
- **정규화**: ISO 시각, 세션 id(`<SID>`), HOME 접두사, 브로커 요청 uuid, pid와 세대 숫자. 네임스페이스 id(`ns1_…`)는 결정적이므로 정규화하지 않고 같아야 한다.
- **상태 트리 대조**: 대본마다 끝난 뒤 `coord-state` 아래 모든 항목의 상대 경로, 종류, 모드, 크기를 견준다. JSON은 시각을 정규화한 내용까지 본다. 잠금 묘비 파일 모양도 포함한다.
- **S2 이후 확장**
  - `--pair {orig|gjcn}-coord+{orig|gjcn}-broker` 조합.
  - `--handoff`: 한 구현이 쓴 상태를 두 벌 복사해 양쪽이 읽고 견준다.
  - `--contend`: 같은 네임스페이스에서 동시에 변경한다.
  - S4의 `fake_webhook`, `fake_codex` 내장 서버.
- **운영 가드**(모든 실행 전후)
  - `/root/.gjc/agent/sdk/broker.json`의 pid와 startedAt이 같다.
  - `/root/.gjc` 아래 새로 생기거나 mtime이 바뀐 파일이 0이다(stat으로만 확인).
  - 실제 저장소 cwd들에 `.gjc/state/coordinator-mcp`가 새로 생기지 않는다.
  - `/tmp/cmp-<tag>-` 밖의 프로세스는 건드리지 않는다.

## 6. 운영 상태·외부 서비스 위험과 격리
| # | 위험 | 근거 | 격리·대응 |
|---|---|---|---|
| R1 | 읽기 호출도 상태를 쓴다(네임스페이스 초기화, 핀 정리, 복구). 기본 stateRoot는 cwd 아래이며 원본과 공유한다. | server.ts 8560-8564, 3531-3545. question-state.ts 1302-1323. policy.ts 182-192 | 시험은 STATE_ROOT를 늘 격리 경로로 둔다. S1은 빈 네임스페이스에서만 동작한다. 상태 트리 대조와 실제 cwd 감시를 한다. 운영 컨트롤러 설정은 S4 전까지 바꾸지 않는다. |
| R2 | 브로커 자동 기동이나 운영 브로커 교체 | `brokerSession` 5648-5653(ensureBroker) | G1 정책(`mcp_serve_sdk::ensure`)을 재사용한다: 격리 agent-dir에서만 띄우고, 운영 dir에서는 붙기만 한다. `--attach-only`. 운영 broker.json 전후를 확인한다. |
| R3 | webhook: 기동하면 저널 전체를 재생하고, URL은 `$credentialEnv`(agent·설정 루트·홈 `.env`, 셸 rc)에서 찾는다. 운영 수신처로 중복 POST가 나갈 수 있다. | server.ts 3469-3506. event-webhook.ts 136-197. utils/env.ts 251-267, 485-494 | S4 전까지 gjcn은 webhook 설정이 잡히면 기동을 거절한다(이유와 함께 종료 1. doctor에는 원본대로 표시). S4는 원본 outbox 형식을 공유해 이미 보낸 것을 다시 보내지 않는다. 시험은 루프백 가짜 수신기로만 하고 외부 URL은 파싱 사례에만 쓴다. |
| R4 | Codex: 기동 때 모든 handoff의 wake를 재발행해 실제 사용자의 Codex 스레드에 턴을 넣는다. 토큰 파일을 다룬다. | server.ts 3511-3526. codex-wake-publisher.ts 50-93, 145-290 | S4 전까지 `codex-handoffs`가 있으면 기동을 거절한다. 시험의 token root와 가짜 app-server는 격리 HOME 안에만 둔다. 토큰 값은 로그와 진단에 내지 않는다(원본 `boundedCodexHandoffResponse` 1522-1545). |
| R5 | session reaper가 같은 네임스페이스의 ephemeral 세션을 닫는다. 두 구현을 같은 네임스페이스에서 동시에 돌리면 서로의 세션을 거둘 수 있다. | server.ts 6954-, 12111 | gjcn은 S3에서만 reaper를 켠다. 시험마다 PROFILE/REPO로 네임스페이스를 나눈다. 교차 시험은 `--contend`에서만 의도적으로 한다. |
| R6 | 잠금과 파일 모양이 어긋나면 원본이 state_corrupt나 잠금 대기에 빠진다. | question-state.ts 1302-1347, `config/file-lock.ts` | `gjc-sdk-state::file_lock`과 원자적 쓰기만 쓴다. S2에서 교차 잠금 시험(`--contend`)을 한다. |
| R7 | 신뢰 env 출처 차이: gjcn CredentialEnv에는 셸 rc가 없다. Bun 컴파일 바이너리가 cwd `.env`를 자동으로 읽는지는 아직 측정하지 않았다. | models.rs 117-167. policy.ts 189(`process.env`) | S1에서는 알려진 차이로 기록한다. S4에서 rc를 더한다. 대조 도구에 `.env` 사례 하나를 두어 원본 동작을 잰다. |
| R8 | S3의 선행 조건: gjcn 브로커가 coordinator 입력을 거절하고 호스트에 서명이 없다. | ops_lifecycle.rs 615-634. sidecar.rs:23 | B-coord를 따로 관리한다. S3은 원본 브로커·호스트와 짝지어 먼저 검증한다. |
| R9 | `GJC_SESSION_ID`가 있는 컨트롤러 환경에서는 stateRoot가 `_session-<id>` 아래로 간다. | policy.ts 182-192 | 대조 도구에 `GJC_SESSION_ID` 사례를 하나 둔다(상태 경로만 견준다). |

## 7. S1 실행자 지시서 (초안, 그대로 넘길 수 있게)
**목표**: 다음을 원본 `gjc-0.20.0`과 같은 바깥 동작으로 만든다: `gjcn coordinator [check|tools|doctor] [-j]`, `gjcn coordinator-mcp …` 별칭, `gjcn mcp-serve coordinator|hermes` stdio 서버의 전송·메서드·카탈로그, 읽기 도구 5개(list_sessions, read_status, read_tail, list_artifacts, read_artifact). 모든 사실은 측정과 원본 줄 번호로 확인한다. 운영 `/root/.gjc`에는 쓰지 않는다.

**0단계 — 원본 측정(코드보다 먼저)**: `P/coordinator_mcp_probe.py`의 `cli`, `wire`, `catalog`, `reads-empty`, `gate` 그룹을 원본 모드로만 두 번 돌린다(§5의 격리 env). 결과를 `P/out/coordinator/`에 남긴다.
- tools/list 응답 줄은 `tools-list.orig.json`으로 저장한다. 단위 시험 골든 파일이 된다.
- 함께 기록할 것: `coordinator --help` 출력, doctor의 ok:false 때 종료 코드, stdin EOF 뒤 종료 코드와 걸린 시간, 상태 트리(레지스트리 내용과 0600/0700).

**1단계 — 크레이트와 공용 이동**
- `N/gjc-coordinator`(lib)를 만들고 workspace 멤버로 넣는다. 의존: gjc-sdk, gjc-sdk-state, gjc-session, serde_json(preserve_order), sha2, uuid.
- `N/gjc-cli/src/sidecar/lock.rs`의 `ensure_dir`와 `write_atomic`(원본 `durability.ts` `ensureCoordinatorDirectory`·`writeCoordinatorAtomic`)을 `gjc-sdk-state/src/durability.rs`로 옮기고, sidecar가 그것을 쓰게 한다. 동작은 바꾸지 않는다. 기존 sidecar 시험이 그대로 통과해야 한다.
- `mcp_serve.rs` 15-45의 상수를 `gjc_coordinator::contract`로 옮긴다.

**2단계 — 순수 계층(브로커 없음)**
- `policy.rs`: policy.ts 48-227을 옮긴다.
  - `parseList`와 `parseRootList`의 차이를 지킨다(루트는 `:`와 `[\n,;]`).
  - TTL과 상한은 숫자만 받는다. cleanScope.
  - 네임스페이스 id는 sha256 canonicalJson이다. 키는 정렬하고 `JSON.stringify`로 쓴다.
  - stateRoot 결정은 STATE_ROOT, GJC_SESSION_ID, 기본값 순이다.
  - managedWorktreeRoots(`GJC_WORKTREE_DIR`): 프로젝트 dotenv 판정은 S1에서는 프로세스 env만 본다. 차이로 기록한다.
  - `assertCoordinatorArtifactPath`와 `safeOpenCoordinatorArtifact`(330-385), `requireCoordinatorMutation`(334-342).
- `webhook_config.rs`: event-webhook.ts 136-197(URL https 또는 루프백 http, SESSION_IDS, TOKEN_FILE은 절대 경로, TIMEOUT 5000/30000, ATTEMPTS 5/10). 오류 문자열은 원본 그대로다. 값은 `CredentialEnv::from_paths`로 찾는다.
- `errors.rs`: `PUBLIC_ERROR_MESSAGES`(server.ts 1267-1350) 표 전체, `publicError`(5325-5360), `toCoordinatorBrokerError`(211-245).
- `schema.rs`: `toolSchema`(583-1039)를 키 순서까지 옮긴다. read_artifact 설명은 Linux 문구다. watch_events enum은 이벤트 종류 19개를 441-480 순서로 쓴다. answer 스키마는 question-gate-codec.ts 159-의 기본 인자다. 단위 시험에서 `tools/list` 결과를 0단계 골든과 바이트로 견준다.
- `contract.rs`: 서버 이름, `2024-11-05`, 도구 23개(순서 = contract.ts), 이벤트 종류.

**3단계 — 상태 계층**
- `state.rs`: `coordinatorStatePaths`(question-state.ts 449-460)와 projections 경로(policy.ts 354-356).
- `initialize_namespace`(1302-1323): 0700 디렉터리 `v1/<ns>`, `sessions`, `events`를 만든다. `with_file_lock(namespace-registry.lock)` 안에서 레지스트리가 없으면 원본과 같은 JSON 한 줄을 원자적으로 쓴다. 있는데 schema_version이나 namespace_id가 다르면 `state_corrupt`이며 publicError로 `unavailable`이 된다.
- 빈 정식 네임스페이스 판정(§4 S1 정의).
- `registered_session_ids`(server.ts 6111-6124): `projections/sessions/*.json` 중 id 패턴에 맞고 `cwd`가 문자열인 것.

**4단계 — 브로커 읽기**
- `broker_read.rs`의 broker 접근은 gjc-cli가 주입한다: `trait BrokerAccess { fn discovery(&self) -> Result<BrokerDiscovery, SdkError> }`. 구현은 `mcp_serve_sdk::ensure`를 그대로 쓴다(G1, `--attach-only`).
- `listSessions`(6068-6097): roots를 realpath하고 플랫폼 비교로 중복을 없앤다. root마다 `session.list {cwd:root}`를 쪽 넘김한다(5864-5943, `BrokerClient::session_list_all`). `locator.cwd`로 범위를 거른다(1684-1705). id 중복은 뒤의 것이 이긴다.
- `publicBrokerSession`과 `brokerLiveness`(1707-1735). 오류 단계는 ensure, read, connect, request, close이며 `toCoordinatorBrokerError`로 매핑한다.
- roots가 비면 브로커에 묻지 않고 `[]`이다.

**5단계 — 도구 처리(`server.rs`)**
- tools/call은 항상 먼저 초기화한다.
  - 빈 네임스페이스가 아니면 S1 거절을 낸다.
  - 도구 이름이 23개에 없으면 `{ok:false, reason:"unknown_tool", tool:<name 또는 "">}`이다.
  - 변경 도구 12개는 게이트를 먼저 본다(등급표 §2). 통과하면 S1 거절이다.
- list_sessions(8565-8580): `{ok:true, sessions:[{session_id?, live?, terminal_uncertain?, registered}]}`.
- read_status(8828-8917)
  - session_id가 없으면 목록 모드다: `{ok:true, sessions, statuses:[{session, status}]}`. 브로커 오류는 sdkError를 거친다.
  - 있으면 `safeExternalId("session")`로 검사한다. 실패하면 `invalid_session_id`다(2754-2757, 패턴은 question-state.ts 403).
  - projection이 없거나 cwd가 없으면 `{ok:false, error:{code:"not_found", message:"Coordinator session not found: <원래 값>"}}`이다.
  - projection이 있는 경우는 빈 네임스페이스 정의상 생기지 않는다.
- read_tail(8918-8937): 같은 검사를 하고 메시지 `Coordinator session not found: <id>`를 낸다.
- list_artifacts: `{ok:true, roots: allowedRoots}`.
- read_artifact(8940-8947, 3408-3438)
  - 경로가 roots 밖이면 `{ok:false, reason:"artifact_outside_allowed_roots"}`이다.
  - 그 밖의 모든 실패(path 없음, roots 없음, state root 안, 심링크, 디렉터리, 없는 파일)는 `{ok:false, error:{code:"artifact_unavailable", message:"Coordinator artifact could not be read."}}`이다.
  - 성공하면 `{ok:true, path: path.resolve(입력), text, bytes, truncated}`이다. 상한+1 바이트를 읽고, `decodeUtf8WithinByteCap`(3376-3406)대로 경계를 자른다.
- `coordinatorToolResult`(11847-11854)와 `textResult`(573-581): `js_json` 한 줄.

**6단계 — 펌프와 진입점**
- `pump.rs`(11933-12107)
  - std 스레드와 세마포어 32, VecDeque 256으로 짠다. 넘치면 `{jsonrpc:"2.0", id, error:{code:-32000, message:"server_busy: coordinator request queue is full"}}`이다.
  - ping은 바로 실행한다. id가 없거나 null이면 응답하지 않는다. 깨진 JSON과 `null` 줄은 버린다.
  - 처리기가 panic하면 -32603 `coordinator_request_failed`이다.
  - 출력은 Mutex로 감싼 stdout에 한 줄씩 쓰고 flush한다. EPIPE이면 조용히 끝낸다.
  - EOF가 오면 최대 30초 동안 마저 끝낸다. 종료 코드는 0단계 측정값을 따른다.
- `handleJsonRpc`(11793-11834): serverInfo.version은 `crate::VERSION`("0.20.0")이다.
- gjc-cli 쪽
  - `subcmd/coordinator.rs`: `CommandDef::new("coordinator", "Inspect GJC coordinator MCP bridge contracts")`, strict=false, arg `action`("Action to run (check or tools)"), flag `json -j`. 동작은 commands/coordinator.ts 86-128 그대로다. `entries()`에 등록한다.
  - `mcp_serve.rs`: coordinator와 hermes이면 `gjc_coordinator::run_stdio(...)`를 부른다. 기존 시험 `coordinator_server_is_reported_unsupported`는 지우고 새 시험으로 바꾼다.
  - `main.rs`: 서브커맨드 분기 전에 argv[0]==`coordinator-mcp`이면 `["mcp-serve","coordinator",…]`로 바꾼다(cli-main.ts 374-377).

**7단계 — 대조 도구**: §5의 `P/coordinator_mcp_probe.py`를 만든다. S1 그룹, 정규화, 상태 트리 대조, 운영 가드를 넣는다.

**하지 말 것**
- WAL, 저널, 복구, webhook 전송, Codex, reaper를 흉내 내지 않는다. 해당 길은 명시 거절한다.
- 운영 agent-dir에서 브로커를 띄우지 않는다.
- 실제 저장소 cwd에서 서버를 돌리지 않는다.
- 원본 코드의 동작을 측정 없이 추측해 기대값을 만들지 않는다.

**수용 기준**
- A1: `cargo test -p gjc-coordinator`, `cargo test -p gjc-cli coordinator`, `cargo test -p gjc-cli mcp_serve`, `cargo test -p gjc-cli sidecar`가 통과한다. 손댄 파일에 clippy 새 경고가 0이다.
- A2: `P/coordinator_mcp_probe.py --tag s1 --orig-runs 2`에서 cli, wire, catalog, reads-empty, reads-live, gate의 미설명 차이가 0이다. tools/list는 바이트까지 같다. 알려진 차이(R7 등)는 PROGRESS에 이유와 함께 적는다.
- A3: 대본마다 끝난 뒤 상태 트리(경로, 모드, 레지스트리 내용, 잠금 흔적)가 원본과 같다.
- A4: 운영 가드 전후가 같다(broker.json pid·startedAt, `/root/.gjc` 변경 0, 실제 cwd에 `.gjc/state/coordinator-mcp` 없음).
- A5: S1 거절 경계가 단위 시험으로 고정되어 있다. 대상은 게이트를 통과한 변경 도구 12개, 비지 않은 네임스페이스 5종 조건, S2 읽기 도구 6개이며, stderr 진단 한 줄도 확인한다.
- A6: stdin EOF 뒤 종료 코드가 원본 측정값과 같다. 큐가 넘치거나 ping이 끼어드는 경우를 단위 시험으로 확인한다(막히는 시험용 처리기).
- A7: 계약 상수는 한 곳에서만 정의한다. `TOOL_NAMES.len()==23`이고 순서는 contract.ts와 같다. `mcp-serve coordinator --check` 출력은 변경 전과 같다.

**예상 크기**: Rust 구현 2.3~2.8k줄 + 시험 0.7k줄 + 대조 도구 0.5k줄(Python).

## 8. 이번 조사에서 하지 못한 것
- 원본 바이너리를 실측하지 못했다. 그래서 다음은 S1 0단계에서 정한다: `coordinator --help` 문구, doctor의 ok:false 종료 코드, EOF 종료 코드와 지연, Bun 컴파일 바이너리의 cwd `.env` 자동 로드 여부, list_sessions의 브로커 오류 코드.
- `reconcileSessionRuntime`(4184-) 이하 S2·S3 본문은 경계와 줄 범위만 확인했고 세부 분기는 읽지 않았다. S2 착수 때 다시 쪼갠다.