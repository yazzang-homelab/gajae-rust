# Coordinator MCP S1 진행

- 2026-11-21 03:40:59 시작 (S1 지시서 0~7단계)
- 0단계 실측(수동, 격리 HOME /tmp/cmp-m, 원본 .orig/gjc-0.20.0):
  - `coordinator --help`/`-h`: 사용법 블록(ACTION 설명 `Action to run (check or tools)`), 종료 0.
  - doctor ok:false 종료 코드 0. unknown 하위명령 종료 1.
  - stdin EOF: tools/list·list_artifacts만 하면 종료 0, 지연 0.01~0.3s. 이 프로세스가 브로커를 자동 기동한 경우(list_sessions)는 EOF 뒤 종료가 ~31s 늦다(브로커 자식 대기로 추정; 브로커가 이미 있으면 즉시).
  - cwd `.env` 자동 로드: 한다(원본 doctor가 cwd `.env`의 REPO·WORKDIR_ROOTS를 읽음). 셸 env가 `.env`보다 우선.
  - tools/list는 상태를 만들지 않는다. tools/call은 첫 호출에서 네임스페이스(0700 v1/<ns>/{events,sessions}, namespace-registry.v1.json 0600)를 만든다. lock 파일 흔적 없음.
- 1단계 일부: ensure_dir·write_atomic을 gjc-sdk-state/src/durability.rs로 이동, sidecar/lock.rs가 재수출.
- 0단계 완료(`parity/coordinator_mcp_probe.py --tag s0 --orig-runs 2 --orig-only`, 결과 `parity/out/coordinator/s0-orig{0,1}.json`, 골든 `tools-list.orig.json`). 두 번 사이 달라진 사례는 `dotenv:d_syntax`(HOME 경로 확장, 정규화 한계)뿐.
  - 상태 트리: tools/call 첫 호출에 `v1/<ns>`(0700)/`events`(0700)/`sessions`(0700)/`namespace-registry.v1.json`(0600, 224바이트, 한 줄) 생성, 잠금 흔적 없음. 같은 트리가 GJC_SESSION_ID 있을 때는 `<cwd>/.gjc/_session-abc%2Edef%2Fx%20y/state/coordinator-mcp/…`, 둘 다 없으면 `<cwd>/.gjc/state/coordinator-mcp/…`.
  - 종료 코드: doctor ok:false → 0, unknown 하위명령 → 1. stdin EOF → 0. 지연은 0.01s이고 브로커를 이 프로세스가 기동한 경우만 ~32s(원본 Bun이 브로커 자식을 기다린 결과; gjcn은 떼어 낸 브로커라 즉시 끝난다 → 알려진 차이 K1).
  - Bun cwd `.env` 자동 로드(R7): 한다. 규칙은 `gjc-coordinator/src/env.rs` 머리말에 실측 그대로 적었다. 웹훅 변수는 `.env`가 아니라 신뢰 출처(`$credentialEnv`)만 본다(`dotenv:f_webhook`).
  - read_artifact: invalid UTF-8은 첫 잘못된 바이트 앞까지만(`ab\xff\xfecd`→`ab`, bytes 2, truncated false), 상한 경계에서 다중 바이트가 잘리면 그 앞까지.
  - 브로커 없음(--attach-only/AUTOSTART=0): list_sessions·read_status 모두 `broker_unavailable`.
  - 라이브 세션 1개: list_sessions `{session_id, live:true, registered:false}`, read_status 목록 `statuses[].status={authority:"sdk_broker", live:true}`, read_status/read_tail(session_id)은 not_found.
  - 게이트: MUTATIONS 없음이면 allow_mutation과 무관하게 12개 모두 `unavailable`(등급 꺼짐). 등급 켜짐+allow_mutation 없음/false/"true"/1 → `reason:"coordinator_mutation_call_not_allowed:<sessions|questions|reports>"`. 등급 이름은 3종(prompt는 sessions로 매핑).
- (이 파일은 크레이트 생성 뒤 `appclone/coordinator-PROGRESS.md`에서 옮겼다. 앞쪽은 0단계 기록이다.)
- 1~6단계 구현 완료: `gjc-coordinator`(contract·schema·policy·env·errors·util·webhook_config·artifact·state·broker_read·server·pump·stdio), gjc-cli `subcmd/coordinator.rs`(check·tools·doctor), `mcp_serve.rs`(coordinator·hermes 서버 연결, 별칭 `coordinator-mcp`는 `subcmd::dispatch`에서 `mcp-serve coordinator`로 바꾼다).
- 계획과 실측이 다른 점: (1) EOF 종료 지연 — 계획은 "0단계 측정값을 따른다"; 원본은 자기가 브로커를 띄운 경우만 ~32초 늦다(K1). (2) `coordinator` 도움말·doctor 종료 코드·cwd `.env` 자동 로드는 실측대로 구현. (3) webhook 설정이 정상 파싱되면 기동 거절(종료 1), 잘못된 값이면 원본처럼 전달만 끄고 계속한다.
- 확인: `parity/coordinator_mcp_probe.py --tag s1 --orig-runs 2` 377건 중 같음 329, 다름 45는 모두 `cli:*doctor*`(프로브가 `gjcn→gjc` 치환을 정규화보다 먼저 해서 작업 경로가 깨진 프로브 버그, 수정 뒤 `--only cli` 69/69 같음), 흔들림 3건(`dotenv:d_syntax·l_expand·m_quote_hash`)은 HOME 경로 확장 때문이고 gjcn 값은 원본과 경로 이름만 다르다. 추가 사례(BOM, 바깥 링크, 브로커 실패 4종: 깨진 broker.json·미래 버전·배열·agent-dir이 파일)는 `--only reads-empty broker-fail` 125/125 같음.
- 알려진 차이:
  - K1: 원본은 list_sessions로 브로커를 자동 기동한 프로세스에서 stdin EOF 뒤 ~32초 늦게 끝난다(Bun이 브로커 자식을 기다림). gjcn은 떼어 낸 브로커라 즉시 끝난다(종료 코드는 둘 다 0).
  - K2: 잘못된 webhook 설정일 때 원본은 `<ns>/projections/event-webhook-errors.log`에 한 줄을 남긴다. gjcn은 남기지 않는다(전달은 둘 다 꺼짐).
  - K3: 브로커 목록 쪽 넘김은 원본이 쪽마다 ensure·연결을 새로 하고 gjcn은 루트마다 연결 하나로 모두 읽는다(관찰 결과 동일).
  - K4: JS `URL`과 Rust `url` 크레이트의 파서 차이는 doctor 행렬 사례에서는 나타나지 않았다.
- 거절 목록(단위 시험 `server::tests`로 고정): 비지 않은 정식 네임스페이스 5종 조건 전 호출(S2), 게이트를 통과한 변경 도구 12개(S2~S4), list_questions·read_coordination_status·watch_events(S2), read_turn·await_turn(S3), read_codex_handoff(S4), 등록된 projection이 있는 read_status·read_tail(S2).

## S2

- 2026-11-21 04:19:52 시작 (S2: 내구 상태 핵심 + 등록 세션 읽기 + 지역 변경). 원본 실측 → 재분할 순.
- 2026-11-21 04:33:00 S2a 구현 중: journal.rs·idempotency.rs·reports.rs(세션 없는 report_status)·reads.rs(watch_events·세션 없는 reads) 작성, 저널 경로를 projections/events로 정정(실측), sdk-state에 state_lock 공유 이전. 다음: 시험·대조 프로브·교차.

### S2a 결과 (재분할)

**재분할 이유**: 원본의 등록 세션 읽기(`read_status` 세션 모드·`list_questions`·`read_turn`·`await_turn`·`read_coordination_status`·`submit_question_answer`)는 모두 `reconcileSessionRuntime`·`ensureQuestionTransaction`·`recoverCanonicalNamespaceProjections`를 거치며 읽기마다 WAL 개정·roster·projection·시각을 갱신하고(실측: 호출당 약 4초, 호스트가 살아 있지 않으면 `endpoint_stale`/`query_unavailable`), 세션 트랜잭션(`sessions/<sid>/transaction.v1.json`)·사이드카 관측·Q12 재조정 전체를 옮겨야 같은 트리가 나온다. 한 번에 정확히 옮길 수 없어 S2a만 끝까지 하고 나머지를 S2b로 남긴다(근사 금지).

**S2a 범위(구현·대조 완료)**
- 이벤트 저널: `journal.rs`(원본 server.ts 1836-2200·2535-2675). 경로는 **`<ns>/projections/events/`**(계획·S1의 `<ns>/events/`는 틀렸음, 실측) — `event-journal.jsonl`(0600, 한 줄 JSON), `latest-seq.json`(`{"seq","updated_at"}`), `event-index/<sha256(id)>.json`(`{"seq","offset"}`), `event-journal-index.v1.migrated.json`, 잠금 `event-journal.lock`. 끊긴 꼬리 자르기·깨진 줄 닫힌 실패(`event_journal_corrupt`/`state_corrupt`)·stable id 중복 제거·최초 마이그레이션 표지 포함. 정식 쪽 `<ns>/events/`는 빈 채로 init이 만든다(S1 그대로, `StatePaths.journal`만 정정).
- 멱등 장부: `idempotency.rs`(5388-5640). `projections/idempotency/<sha256(key)>.json`(한 줄+개행), 잠금 `projections/idempotency-locks/<digest>.json.lock`(+`.transition.owner`, 원본 소유자 JSON 형식 그대로). 상태 파일 잠금은 gjc-cli 사이드카 구현을 `gjc-sdk-state::state_lock`으로 옮겨 둘이 공유한다(동작 불변).
- `report_status`(세션·턴 없음): `reports.rs`(11459-11785) — 요청 정규화·`canonicalJson` 요청 다이제스트·증거 경로 허용 루트 검사·보고 projection `reports/report-<sha256("report\\0"+key)>.json`(2칸 들여쓰기+개행)·저널 `report.written`·응답 봉인. 공개 응답은 `public.rs`(`boundedPublicValue` 등).
- 읽기: `reads.rs` — `watch_events`(after_seq·limit·event_types·`cursor_ahead`·롱폴 대기), 세션 없는 `read_coordination_status`·`list_questions`·`read_turn`·`await_turn`의 오류·빈 결과.
- 대조: `parity/coordinator_mcp_probe.py`에 `s2-reports` 그룹(+`s2_script`), 교차 `parity/coordinator_mcp_cross_s2.py`(A가 쓴 상태를 B가 이어받음: orig→gjcn, gjcn→orig 모두 같음).

**S2b로 남김(명시 거절 유지, 진단 한 줄)**: 비어 있지 않은 정식 네임스페이스(등록 세션·creations·roster 등)에서의 모든 호출, `register_session`, `submit_question_answer`, 기존 턴에 대한 `report_status`·`read_turn`·`await_turn`, 등록 projection이 있는 `read_status`·`read_tail`. 계획(S3 `start_session` 등)이 세션 WAL을 만들기 전에는 gjcn만으로 이 상태에 이르지 못하므로, S2b는 S3의 세션 트랜잭션 코어와 함께 가는 편이 맞다.
2026-11-21 07:48:24 시작 (S3: start→send→await→report→stop 앞 조각)

## S3

- 2026-11-21 07:48:24 [251-CoordinatorS3] 시작: S3 앞 조각(start→send→await→report→stop)과 필요한 세션 WAL·트랜잭션·reconcile. 원본 실측·재분할 순.
- 2026-11-21 [251-CoordinatorS3] 재분할 결정: 범위가 커서(턴 길·질문 게이트·삭제 장부·reaper) 앞 조각 = **프롬프트 없는 세션 수명(start_session)과 등록 세션의 read_status·read_tail**을 끝까지 하고, 나머지는 아래 계획으로 남긴다.

### S3 앞 조각 결과

**구현(원본 근거)**
- `wal.rs`·`txn.rs`·`creation.rs`·`delivery.rs`: 세션 WAL(`sessions/<sid>/transaction.v1.json`)·네임스페이스 레지스트리(`roster`·`creations`·`deletions`·`retained_sessions`)·`withSessionTransaction`(question-state.ts 1580-1743)·`claimCreationRequest`·`commitCreationWal`·`creationIntentDigest`·`advanceCreationReceipt`·공개 전달 장부.
- `sidecar_key.rs`: Ed25519 사이드카 검증키 발급(원본 `mintSidecarVerifier` server.ts 3632). Node가 내는 PKCS8 v1·SPKI를 손으로 만든다(`ring` 기본은 v2). 개인키는 프로세스 메모리(`Server.sidecar_keys`)에만 둔다.
- `broker_call.rs`: `brokerSession`·`brokerResult`·`strictBrokerSessionClose`·`exactBrokerSessionAuthority`·`assertCoordinatorWorkdir`(관리 워크트리 루트 포함)·생성 호출 기한(준비 시간×2+1000ms).
- `projection.rs`: 세션·세션 상태 projection, `writeSessionState`(2838-2985), `canonicalCreationSnapshot`·`sessionFromCreationSnapshot`(3669-3728), `repairCanonicalProjections`·`recoverCanonical*`, `ensureQuestionTransaction`.
- `lifecycle.rs`: `gjc_coordinator_start_session`(9942-10228) 프롬프트 없는 길 — 멱등 키 → 작업 디렉터리 → `model.resolve` → 생성 클레임 → `session.create`(사이드카 키 동봉) → 정확 권한 확인 → WAL·projection·상태·`session.started` 저널 → 영수증 `completed`. 실패 시 `session.close` 보상(`:compensate-create`), 보상 불가는 `broker_compensation_unobserved`(봉인하지 않음).
- `session_read.rs`: `read_status`(세션 모드, 8828-8947)·`read_tail`(8918)·턴 없는 `reconcileSessionRuntime`·`unported_reason`(서버 문 열림 조건).
- `idempotency.rs`: `with_tool_idempotency_nonterminal`(원본 `isNonterminal` 훅). `policy.rs`: `managed_worktree_roots`·`require_worktree`·`force_stop_enabled`.
- 서버 문: 비어 있지 않은 네임스페이스라도 **턴·질문·보고·요청이 없는 세션만**이면 호출을 받는다(`unported_reason`). 그 상태에서 watch_events·list_questions·read_coordination_status·read_turn·await_turn·report_status는 진단 한 줄과 함께 거절한다(읽기 도구가 빈 네임스페이스를 가정).

**확인(실제 결과)**
- `cargo test -p gjc-coordinator` 53 통과, `cargo test -p gjc-cli coordinator`(2)·`mcp_serve`(8) 통과, `cargo clippy -p gjc-coordinator --all-targets` 이 크레이트 경고 0(다른 크레이트의 기존 경고만 남음).
- `parity/coordinator_s3_cross.py --scenario front --pairs orig+orig gjcn+orig gjcn+gjcn --handoff orig:gjcn gjcn:orig`(원본 브로커·호스트에 gjcn coordinator가 `GJC_SDK_BROKER_AUTOSTART=0`으로 붙는 ①): **orig+orig 대 gjcn+orig 차이 0**(응답 + 상태 트리 전체: 레지스트리·WAL·저널·projection·멱등 장부·잠금), 인계 orig→gjcn·gjcn→orig 모두 차이 0. 대본: 시작, 같은 키 재생, 같은 키 다른 모델(`idempotency_conflict`), 빈 프롬프트, 키 없음, `read_status`(세션·목록·없는 세션), `read_tail`(기본·`lines:3`), `list_sessions`. 정규화: 무작위 검증키·시각·포트·토큰.
- ② gjcn × gjcn(coordinator·브로커·호스트 모두 gjcn): coordinator 상태 트리(`v1/ns1_*`)는 차이 0. 차이 18건은 모두 **호스트 쪽 sdk 상태**(`work/state/sdk/<sid>.json` 직렬화 형식, `.lifecycle*.json`의 effectMarker 모양, 원본 호스트만 만드는 `snapshots/` 객체)로 coordinator 범위 밖이다(기존 호스트 차이).
- 회귀: `coordinator_mcp_probe.py --tag s3reg --orig-runs 2 --only s2-reports cli reads-empty broker-fail` 235사례 같음 234, 다름 0, 원본이 흔들려 제외 1. `coordinator_mcp_cross_s2.py` A/B 4조합 모두 통과. 시험 뒤 `s3x-*` 남은 프로세스 0.
- 운영: `/root/.gjc` broker.json 시험 전후 pid 3362007·startedAt 1795149336910 동일, 운영 쪽 coordinator 흔적 없음.

**알려진 차이**
- `assertTransaction`은 구조 검사만 한다(깨진 WAL 입력의 거절 이유가 원본과 다를 수 있음).
- `read_tail`은 영속 `SessionRouter` 대신 호출마다 브로커에서 endpoint를 받아 호스트에 붙는다(라우터의 부착 재검증 없음).
- 이전 형식(legacy) 프로젝션 가져오기는 하지 않는다(WAL이 없으면 `resource_gone`).
- 원본은 `read_tail` 질의 때 호스트가 `snapshots/`를 남긴다(호스트 쪽 차이, coordinator와 무관).

**남은 일 계획(S3 뒤 조각, 모두 명시 거절 중)**
1. `stop_session`·`reapSession`: 삭제 장부(`deletions` intent→broker_closed→cleanup_pending→completed), `completeDeletionCleanup`·`recoverIntentDeletion`·`isSupersededDeletionIntent`, `force_not_authorized`, `endpoint_stale` 강제 해제, 세션 reaper(유휴 TTL·청소 주기, `GJC_COORDINATOR_MCP_*` 미독해). `txn.rs`에 `admit_session_close`·`record_deletion_intent`·`advance_deletion`·`remove_session_transaction`이 이미 있다.
2. 프롬프트 길: `claimCanonicalPrompt`·`dispatchOrRecoverPrompt`·`recordAcceptedPrompt`·`commitCanonicalTurn`, `send_prompt`, `start_session`의 `prompt`, 턴 projection·활성 턴 표지, `read_turn`·`await_turn`, 기존 턴에 대한 `report_status`, `reconcileSessionRuntime` 전체(사이드카 터미널 관측·`waiting_for_answer`·Q12 재조정), 사이드카 서명 검증(`isStrictTerminalRuntimeState`·`hasExactRuntimeWriterIdentity`).
3. `retire_start_session`·`activate_session`·`prepare_existing_thread`, `mpreset`(model-preset 레지스트리), 워크트리(`GJC_COORDINATOR_MCP_SESSION_COMMAND`·`worktree` 인자), `delegate_plan`·`delegate_execute`.
4. S2b 나머지: `register_session`, 등록 세션이 있는 네임스페이스에서의 `watch_events`·`list_questions`·`read_coordination_status`(읽기 때 roster·projection 개정이 4~7번 오르는 경로 추적 필요: 원본 기준 덤프 `/tmp/s3-orig-core.json`), `submit_question_answer`와 질문 게이트 코덱.
2026-11-21 08:55 [253-CoordinatorPrompt] 시작: S3 프롬프트 길(남은 일 2번) — 원본 읽기 후 재분할
- 2026-11-21 09:20 [253] 재분할 결정 전 기초: turns.rs(턴 레코드·projection·outbox 보조), sidecar_verify.rs(서명·엄격 종료 검사), repair_canonical_projections 전면판(턴·보고·활성 표지·종료 사이드카 칸 승계) 구현

## S3 프롬프트 길 (253-CoordinatorPrompt)
2026-11-21 [253-CoordinatorPrompt] 끝.
- 옮긴 것(원본 `coordinator-mcp/server.ts`): `claimCanonicalPrompt` 7358·`dispatchOrRecoverPrompt` 7628(`prompt.rs`), `recordAcceptedPrompt` 8252·`commitCanonicalTurn` 8084·`commitTerminalTransition` 7706(`turn_commit.rs`), `start_session`의 prompt 9942~10230(`lifecycle.rs`), `send_prompt` 10555~(`send.rs`: turn.prompt / follow_up(`queue`) / abort_and_prompt(`force`)), 턴 투영·활성 턴 표지(`turns.rs`), `read_turn`·`await_turn`(`turn_read.rs`, mtime 폴링), 기존 턴 `report_status`(`report_turn.rs`), `reconcileSessionRuntime`의 사이드카 종료 관찰·무게이트 Q12(`reconcile.rs`), 사이드카 서명 검증 `isStrictTerminalRuntimeState`·`hasExactRuntimeWriterIdentity`(`sidecar_verify.rs`). 턴이 있는 이름공간에서 `read_status`·`read_tail`·`list_sessions`·`read_turn`·`await_turn`·`report_status` 허용.
- 고친 공통 차이: `with_admitted_session_transaction`이 로스터 revision을 커밋 전 값으로 적던 것을 커밋 뒤 값으로(원본은 같은 객체를 계속 쥔다). 보고 응답은 여덟 칸 모두 키로 두고 빠진 값은 null.
- 대본: `parity/coordinator_s3_cross.py --scenario prompt`(시작+prompt, 같은 키 재생·충돌, send_prompt 일반/중복/충돌/빈 글/없는 턴, queue, 기존 턴 report_status 재생·충돌·턴 없는 보고, read_turn·await_turn). 기준(orig 브로커+호스트+mock 모델)과 응답+상태 트리 전체 비교. 정규화 보강: `last_turn_id` null↔값(호스트 사이드카와 복구 쓰기의 경주, 원본 코드도 동일), 호스트 세션 파일 경로 해시, 같은 정규화 이름 파일(event-index·turns) 병합. 기준 호스트가 첫 턴을 못 끝내는 실행은 자동 재시도.
- 결과: `--pairs orig+orig gjcn+orig` 차이 0(여러 번), `--handoff orig:gjcn gjcn:orig` 차이 0. gjcn+gjcn은 coordinator 상태 트리 차이 0이며 호스트 쪽 차이(`start` 사이드카의 `correlation_id`, 작업 폴더의 token-log·sdk 스냅샷 크기)만 남음 — 호스트 SDK 상태 형식 차이로 별도 보고.
- 회귀: `--scenario front --pairs orig+orig gjcn+orig gjcn+gjcn --handoff orig:gjcn gjcn:orig` 차이 0. `coordinator_mcp_probe.py --tag s3p --orig-runs 2 --only s2-reports cli reads-empty broker-fail` 235사례 같음 234·다름 0·원본 흔들림 제외 1. `coordinator_mcp_cross_s2.py` A/B 4조합 출력 동일. `cargo test -p gjc-coordinator` 56 통과, `-p gjc-cli coordinator` 2·`mcp_serve` 8 통과, clippy gjc-coordinator 경고 0.
- 남은 일(`not_ported`): 질문 길(게이트·Q12 항목·`needs_user_input`/waiting_for_answer·사이드카 `needs_user_input` 관찰), `send_prompt steer:true`와 런타임 steer 처분, mpreset, prepare_existing_thread, worktree 명령, tmux 키 ack 시간 초과 길. `watch_events`·`list_questions`·`read_coordination_status`는 턴이 있는 이름공간에서 여전히 거절(S2b).
2026-11-21 09:59:27 [257-CoordinatorStopS2b] 시작: S3 남은 일 1번(stop_session·reaper·삭제 장부)과 4번(register_session·S2b 읽기)

## S3 중지·S2b (257-CoordinatorStopS2b)
2026-11-21 [257-CoordinatorStopS2b] 끝(질문 길만 계획으로 남김).
- 옮긴 것(원본 `coordinator-mcp/server.ts`): `stop_session`·`reapSession` 6351-6735·삭제 장부(intent→broker_closed→cleanup_pending→completed)·`completeDeletionCleanup`·`recoverIntentDeletion`·`isSupersededDeletionIntent`·`force_not_authorized`·`endpoint_stale` 강제 해제(`stop.rs`·`reap.rs`), 세션 reaper(`session-reaper.ts`, 연속 `endpoint_stale` 3회면 사망 표시; `reaper.rs`)와 `GJC_COORDINATOR_MCP_SESSION_IDLE_TTL_MS`(기본 30분·하한 60초)·`..._SESSION_SWEEP_INTERVAL_MS`(기본 5분·하한 30초)(`policy.rs`), `register_session` 8581-8696(`register.rs`), 세션이 있는 이름공간의 `watch_events` 9091-9340·`list_questions` 7051·`read_coordination_status` 8948-9090과 그 재조정(`reconcileWatchAdmissions` 8349·`reconcileWatchEventSessions`·`reconcileWatchQuestions` 8434·`reconcileActiveTurnAcknowledgements` 8473·`authorizedCanonicalSessionIds` 3987·`authorizedCoordinatorEvents` 4037; `populated.rs`). `reconcile_questions`는 이제 `diagnostics`·`reconciliation`을 돌려주고 커밋 뒤 `exportRetainedDeliveries`를 부른다(원본과 같음).
- 읽기 때 roster·projection 개정이 오르는 경로: `reconcile_watch_admissions`가 순회 커서(`scheduler_cursor`)를 레지스트리에 쓰고, `reconcile_session_runtime`·`reconcile_questions`→`repair_canonical_projections`가 WAL revision을, `ensure_question_transaction`→`ensure_scheduler_roster`가 roster entry revision·`scheduler_revision`을 올린다.
- 대본: `parity/coordinator_s3_cross.py --scenario stop|stop2|reaper|register|reads`(`--tag`로 격리 접두 분리; 두 세션 대본은 먼저 시작한 세션이 UUID 정렬에서도 앞선 실행만 비교하도록 자동 재시도).
- 결과: `--pairs orig+orig gjcn+orig gjcn+gjcn --handoff orig:gjcn gjcn:orig` stop·reaper(80초 한 프로세스, TTL 60초)·register·reads·core·front 차이 0(gjcn+gjcn은 호스트 쪽 sdk 상태 `correlation_id`·token-log 폴더만 stop2·reads에서 남음 — 기존 호스트 차이). 회귀: probe `--orig-runs 2 --only s2-reports cli reads-empty broker-fail` 235사례 같음 234·다름 0·원본 흔들림 제외 1, `coordinator_mcp_cross_s2.py` A/B 4조합 통과, `cargo test -p gjc-coordinator` 62 통과, `-p gjc-cli coordinator` 2·`mcp_serve` 8 통과, clippy gjc-coordinator 경고 0. 운영 broker.json(pid 3362007, startedAt 1795149336910) 전후 동일.
- 알려진 차이: `--scenario prompt`의 `queue` 단계 `active_turn_id`는 원본 자체가 실행마다 null/값으로 갈린다(orig 단독 6회 중 4회 값) — gjcn은 늘 null이라 orig+orig 대 gjcn+orig가 가끔 27건 갈린다(턴 완료 경주, 앞 조각에서도 존재). `register_session`의 성공 길은 이미 시작된 세션에 불러도 정식 WAL의 생성 의도가 달라 원본과 같게 `idempotency_conflict`로 끝난다(양쪽 동일 확인) — WAL 없이 사이드카 권한만 남은 세션을 만드는 장면은 대본에 없다.
- 남은 일(`not_ported`, 명시 거절): 질문 길 — `reconcileQuestions`가 Q12 게이트 행을 받는 길·`submit_question_answer`·`needs_user_input`/`waiting_for_answer`·질문 게이트 코덱·`markTurnFailedForUnavailableSession`(활성 턴의 세션 기록이 없을 때). 게이트가 있는 세션은 `unported_reason`이 거절하거나 `not_ported`로 끝난다.
- 2026-11-21 12:03:45 [cqa] S3 질문 길 시작
- 2026-11-21 [cqa] S3 질문 길 — 구현 (원본 `server.ts` 4184-5060·10850-11480, `question-gate-codec.ts`, `workflow-gate-schema.ts`·`workflow-gate-types.ts`, `session-state-sidecar.ts` 380-700)
  - 측정: 원본 호스트에서 mock 모델은 프롬프트가 `묻기: <종류>`로 시작하면 `ask` 도구를 부른다(`bench/discord_ask_mock.py`에 이미 있음, 추가 없음). 사이드카 상태는 `needs_user_input`이 아니라 `running`+활동 `ask/started`(진행 중 ask)로 남고, Q12에 대기 게이트가 뜬다. 원본 조정자는 `liveInFlightAnswerAdmitted`로 이 상태의 답을 받는다 — 같은 길을 옮겼다.
  - 새 파일: `gate_codec.rs`(스키마 해시·게이트 스키마 검증기·`decodeAskGateV1`·공개 질문 투영·답 검증/번역·답 바인딩), `questions.rs`(`reconcileQuestions` 전체 — Q12 행 분기: deferred_link/malformed/stale/ownership_*/unsupported_gate, 진행 중 ask 승인, 사라진 게이트의 stale 처리, `question.opened` 사건), `answer.rs`(`submit_question_answer` — 답 장부 claimed→remote_started→completed/rejected/uncertain, 재생, 승인 철회, 원격 직전 재증명), `activity.rs`(사이드카 `activity` 읽기·터미널 정리·공개 투영).
  - 고친 곳: `reconcile.rs`(`reconcile_session_runtime`을 원본 전체로: 터미널 관측, `needs_user_input`→`waiting_for_answer` 전이와 `waiting_token`, deadline 인자; `reconcile_runtime_ack`가 이미 확인된 턴에도 확인 의도를 게시 — 원본 `onAcknowledged`), `projection.rs`(공개 상태에 `activity`, 상태 쓰기가 활동을 잇고 터미널에서 취소로 정리), `populated.rs`(`list_questions` 상태/턴 필터·실제 질문, `read_coordination_status`의 `question_state` 사건·질문 스냅샷·`answer_binding` 제거, 세션 기록이 없는 활성 턴을 실패 처리), `session_read.rs`(질문·게이트·답이 있는 이름공간 거절 제거), `server.rs`(도구 배선), `turn_read.rs`.
  - 대본: `coordinator_s3_cross.py --scenario questions`(start → asked → filters → bad(잘못된 바인딩·선택지·질문·턴·키 없음) → answer(제출·재생·충돌·대기 후 재제출·턴 완료)). `{QID}`·`{BIND}` 치환과 `answer_binding`·`wg_<hex>_`·`elapsed_ms` 정규화를 하네스에 추가.
  - 알려진 차이(명시): (해소: 브로커가 띄운 gjcn 호스트는 `ask_gates.rs`로 Q12 게이트·`workflow.gate_answer`를 낸다, 아래 'Q12 호스트 게이트'절.) 인계(handoff) 실행은 start 응답이 담는 사이드카 상태 시점(search_tool_bm25 finished 대 ask started)과 원본 `.gjc-delete-session-state-lock-*` 흔적이 실행마다 갈린다(원본 자체 경주). steer·mpreset·worktree는 그대로 `not_ported`.
- 2026-11-21 [cqa] S3 질문 길 — 확인 결과
  - `cargo test -p gjc-coordinator` 70건 통과(게이트 코덱 5·활동 2·답 검증 1 추가), `-p gjc-cli coordinator`·`mcp_serve` 통과, `cargo clippy -p gjc-coordinator --all-targets` 이 크레이트 경고 0.
  - `--scenario questions`: orig+orig 대 gjcn+orig 차이 0이 대부분(7회 중 5회). 나머지 2회는 start 응답이 담는 사이드카 활동 시점(seq 1 search_tool_bm25 started / 3 ask started)이 갈리는 start 단계 경주뿐이고 질문·답 행·트리는 같았다. gjcn+gjcn은 gjcn 호스트 Q12가 빈 목록이라 질문 길이 안 열려 갈린다(호스트 쪽). 인계 orig:gjcn·gjcn:orig는 위 start 경주와 원본 `.gjc-delete-session-state-lock-*` 흔적만 실행마다 갈렸다.
  - 회귀: front·core·stop·register·reads 3쌍 차이 0, prompt는 이전 알려진 queue 경주만(이번엔 gjcn+orig 0), `coordinator_mcp_probe --only s2-reports cli reads-empty broker-fail` 235건 같음 234·다름 0·원본 흔들림 제외 1, `coordinator_mcp_cross_s2.py` 4조합 출력 동일(md5 일치). 운영 broker.json 전후 동일(3362007, 1795149336910), 내 프로세스 잔류 0.
  - 남은 계획: gjcn 호스트 Q12(`host_meta.rs`)가 게이트를 돌려주게 하는 일(호스트 작업), `needs_user_input` 사이드카 길의 실호스트 측정(mock이 쓰지 않아 단위 시험 없음), steer·mpreset·worktree.

### Q12 호스트 게이트 (264-HostWorkflowGates)
- gjcn 호스트(브로커가 띄운 헤드리스 형태만; TUI·ACP는 원본처럼 게이트 없음)가 `ask`를 게이트로 열고 Q12·`workflow.gate_answer`·`workflow.plan_approve`·capabilities를 낸다(`gjc-cli/src/ask_gates.rs`, `ask.rs`의 `run_gated`).
- `--scenario questions --pairs orig+orig gjcn+gjcn`: 질문·제출·재생·충돌·턴 완료 행은 같다. 남는 차이는 (a) start 단계 사이드카 활동 시점(known race), (b) `asked` 단계의 watch 이벤트 순서(session_state 대 turn_state, updated_at 차이: 원본은 search_tool_bm25가 1초를 넘겨 둘째 turn_start가 running을 다시 쓰고 재구현은 빨라 1초 하트비트 생략에 걸림 = 같은 시점 경주), (c) 스냅샷 object 어느 쪽이 남는지(쓰기 순서). 인계 orig:gjcn 0, gjcn:orig는 (a)만. front·reads 0.
