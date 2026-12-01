# 대화형 TUI 안 SDK 호스트 설계 (228 architect)

## report_path_suggestion

appclone/tui-host-design.md

## architectural_status

WATCH

## code_review_recommendation

COMMENT

## recommended_design

C(호스트 코어를 TUI 루프에 얹기: 네트워크는 워커 스레드, 프로토콜 State는 실행기와 같은 스레드)

## slices

- S1 호스트 실행 코어 추출(동작 불변)
- S2 TUI 줄을 SteerBox로 통합
- S3 TUI endpoint(열기·전환·종료·원격 프롬프트 표시·멈춤 방지)
- S4 ask 로컬 UI 경합과 권한 표시 정책
- S5 e2e 재지정과 색인 등록 연결

## findings

- {"severity": "HIGH", "ref": "N/ask.rs:502-541, N/runtime.rs:763-775", "title": "TUI에서 ask 도구에 답할 길이 없다"}
- {"severity": "HIGH", "ref": "N/interactive/mod.rs:163-167, N/host.rs:1141-1151", "title": "TUI 줄과 SteerBox가 따로 있다(통합하지 않으면 원격 steer가 소비되지 않는다)"}
- {"severity": "MEDIUM", "ref": "N/host.rs:1622,1822-1827; N/host_meta.rs:564", "title": "diff 조회가 git을 동기로 실행한다"}
- {"severity": "MEDIUM", "ref": "N/host.rs:683,1728-1729", "title": "구독자가 없어도 이벤트마다 JSON을 렌더·직렬화한다"}
- {"severity": "MEDIUM", "ref": "N/interactive/mod.rs:340-346", "title": "TUI에 SIGTERM·SIGHUP 처리가 없다"}
- {"severity": "MEDIUM", "ref": "P/telegram_e2e.py:337-340", "title": "gjcn TUI에 계획 검토 창이 없다"}
- {"severity": "LOW", "ref": "N/interactive/driver.rs:297-311", "title": "refresh_status가 git status를 동기로 실행한다"}
- {"severity": "LOW", "ref": "appclone/sdk-broker-plan.md:284", "title": "P0 메모의 '별도 스레드' 전제가 실행기 구조와 맞지 않는다"}

## report

# TUI 안의 SDK 호스트 설계

표기: `U/` = `upstream/packages/coding-agent/src/`, `N/` = `gjcn/crates/gjc-cli/src/`, `P/` = `parity/`. 이 문서는 파일만 읽고 썼다. 빌드나 실행은 하지 않았다.

## 0. 요약

- 원본은 대화형 루트 세션마다 SDK endpoint를 연다. 연결과 직렬화는 N-API 네이티브 서버가 맡는다. 프로토콜 처리(알림 확장 `sdk/bus`)는 TUI와 같은 JS 스레드에서 돈다.
- 재구현에는 `--mode host`에만 endpoint가 있다. 이 모드는 사실상 "원본 TUI의 와이어를 화면 없이 흉내 내는" 형태다: `N/host.rs:1-4`, `N/args.rs:542-546`의 기본값 `--host-form tui`, `P/host_probe.py:17-18`의 원본 쪽 기준선이 plain TUI다.
- **추천은 C다.** 호스트 코어를 TUI 루프에 얹는다. 네트워크는 지금처럼 tokio 워커 스레드에 두고, 프로토콜 State는 실행기와 같은 메인 스레드에 둔다. 렌더 스레드에는 막는 작업을 금지하고, 측정 게이트로 확인한다.
- 5조각으로 나눈다: S1 코어 추출 → S2 줄 통합 → S3 TUI endpoint → S4 ask 경합 → S5 e2e 재지정.

## 1. 원본: TUI가 endpoint를 여는 길

### 1.1 여는 시점과 자격
- `U/main.ts:2578-2580`: 대화형이면 다음을 켠다.
  - `hasUI`, `notificationHostModeSupported`, `sdkHostModeSupported`를 참으로 둔다.
  - `setPrimaryControlSurface(…, "cli")`를 부른다.
- `U/sdk/session.ts:4234-4235`: `sdkHostEligible = shouldHostSdk(cfg, isTopLevel) && sdkHostModeSupported`.
- `U/sdk/session.ts:4245-4265`: 알림 확장(`sdk/bus`)을 등록한다.
- `U/sdk/host/host.ts:216-217`: 루트 세션이고 `GJC_SDK_DISABLE !== "1"`일 때만 연다.
- `U/sdk/bus/index.ts:5122-5124`: 서브에이전트 세션(`kind === "sub"`)은 제외한다.
- 여는 시점은 `session_start` 이벤트다. 처리기는 `api.on("session_start")`(`bus/index.ts:10307`)이고, 이어서 `startSession`(5136)이 돈다.
  - `new NotificationServer(id, token, stateRoot, true)`(5259): 루프백 WebSocket을 연다.
  - `<cwd>/.gjc/state/sdk/<id>.json`을 게시한다.
  - 권한 공급자를 건다(`ctx.setSdkPermissionProvider`).
  - 답 원천 두 개를 등록한다: 권한 쪽 `registerAskAnswerSource(…permission…)`(5296)와 `ui.elicit`(5345).
- 색인 등록은 `session-runtime.ts:8170-8280`(`ensureBroker`, `SessionIndex`, `readEndpointFile`의 pid·url·token 검증)이 맡는다.

### 1.2 제공하는 것, 헤드리스와 다른 점
- 제어와 조회는 헤드리스 호스트와 같은 표를 쓴다. 차이는 표면 정책(`U/sdk/host/surface-policy.ts`)에서 난다.
  - `permission.requests.list`는 권한 공급자가 있어야 한다.
  - `session.progress`는 `getProjectProgress`가 필요해 헤드리스 전용이다.
  - 게이트 연산은 게이트 브리지가 있을 때만 광고한다.
- **소유권**: 터미널에서 시작한 실행은 어느 SDK 연결의 것도 아니다. 그래서 원격 `turn.abort`에는 `no_active_turn`/`aborted:false`로 답한다(`session-runtime.ts:4890-4912`). e2e도 이 동작을 확인한다: "/stop은 멈출 수 없다고 알림"(`P/telegram_e2e.py:998-1001`).
- **화면 주입**: 원격 `turn.prompt`는 `sendSdkUserMessage → internalApi.sendUserMessage`(`session-runtime.ts:3270-3287`)로 들어간다.
  - TUI에서는 `#sendExtensionUserMessage`(`U/modes/controllers/extension-ui-controller.ts:1576-1597`)가 받아 `applyInjectedUserSubmission`을 부른다.
  - 실행 중이면 steer 줄로 간다(`session-runtime.ts:3529-3533`).
- 세션을 다른 폴더로 옮겨도(`/move`) endpoint는 띄운 폴더에 남는다(`P/telegram_e2e.py:641`).

### 1.3 원격 프롬프트·질문·권한과 TUI의 경합
- **프롬프트**: 터미널 입력과 같은 줄을 쓴다. 쉬는 중이면 바로 실행되고, 실행 중이면 steer 줄에 선다.
- **질문**(`U/tools/ask.ts`):
  - `hasInteractiveUi`가 참이면 답 기한이 없다(1003-1015).
  - 로컬 선택기와 원격 답이 경합하고, 먼저 온 유효한 답이 이긴다. 진 쪽은 취소된다(1107-1145).
    - 로컬이 이기면 원격 대기를 끊고 `action_resolved resolvedBy=local`을 알린다(`bus/index.ts:9-12`).
    - 원격이 이기면 `localController.abort()`로 TUI 대화상자를 닫는다.
  - 원격이 답 없이 닫았을 때(`answer === undefined`):
    - TUI가 있으면 영원히 풀리지 않는 약속을 돌려준다(1143-1145). 대화상자는 남고 실행도 이어간다.
    - TUI가 없을 때만 `throwRemoteCancellation`이 턴을 멈춘다(1088-1096).
- **권한**:
  - 기본 모드는 `allow`다(`U/session/agent-session.ts:4167`). 이 모드에서는 바로 실행한다(14131-14133).
  - 클라이언트가 prompt 모드로 바꾸면 `#sdkPermissionProvider`가 원격 응답만 기다린다(14084-14137). 기한은 60초, 대기 수 한도는 64개다(`sdk/host/external-permissions.ts`).
  - TUI에는 권한 대화상자가 없다. external-permissions에 UI 호출이 없고, interactive 쪽 컨트롤러들에서도 찾지 못했다.
- **계획 승인**: 터미널에서만 된다(F14, `plan-mode-controller.ts:295-345`). 브리지는 tmux로 Esc를 눌러 창을 닫는다(`gjc-bridge/src/launch.rs:120-166`).

### 1.4 세션 전환과 종료
- `/new`·fork·resume은 "A를 먼저 내리고 B를 게시"한다(`bus/index.ts:10318-10323`).
  - 이벤트 처리기는 `session_switch`(10439)와 `session_branch`(10447)이고, 둘 다 `rotateSessionAuthority`를 부른다.
  - `preparePredecessorForTerminal`이 inbound를 막고(`inboundFenced`) `host.stop()`을 부른다.
- `stopSession`(4921)이 정리하는 것: 다음 순서로 부르고 마지막에 런타임을 지운다(`runtimes.delete`).
  - `inboundFenced`와 `stopping`을 세운다.
  - btw 질문 중단, 이미지 업로드 닫기.
  - 합류한 프롬프트 주인 퇴역, 임시 턴 중단, 세션 이름 감시 중지.
- 종료 처리기는 컨트롤러 정지를 기다린다.
- 실측(F7): 종료 때 close 핸드셰이크가 없고 `.gjc-delete-endpoint-*`가 남는다.
- 신호로 끝날 때도 postmortem 정리를 돈다(changelog 4569·4922: SIGHUP/SIGTERM).

## 2. 재구현 구조

### 2.1 호스트(`N/host.rs`)
- **진입**: `main.rs:347-359`. multi_thread 런타임의 `block_on`에서 돈다. 실행 future는 `boxed_local`이고 메인 스레드에서 돈다(`host.rs:2426-2434`).
- **네트워크**: 수락기(acceptor)와 `serve_connection`은 Send인 tokio 작업이다(2226 부근, 1901). 연결마다 `UnboundedSender<String>`이 있다(`Incoming`·`Conn` 197-210).
- **State**: `Rc<RefCell<State>>`. `on_incoming`(1005)은 Runtime을 만지지 않는다.
  - 실행기에 반영할 일은 다음 칸에 미뤄 둔다: `runtime_ops`(426), `queue`, `flow.retry`, `jobs`, `exports`.
  - 줄은 `Arc<Mutex<SteerBox>>`(263, `host_flow.rs:35-94`)이고, `set_steering`과 `follow_up`으로 실행기에 건다(2237-2246).
- **루프**(2311-2491):
  - 쉴 때: reload, rename, ops, jobs, exports를 처리하고 다음 일을 고른다. 고르는 차례는 queued → waking → retry → enforce → continuation이다. 할 일이 없으면 `select!`로 기다린다(2389-2402).
  - 실행 전: `Active`를 세운다(2405-2421).
  - 실행 중: 실행 future, `incoming`, jobs, 종료 신호를 함께 기다린다(`select!` 2436-2458).
  - 실행 뒤: 목표·계획을 처리한다(2462-2491).
  - 종료: 수락기를 끊고 endpoint 파일을 지운다(2492-2499). `session_closed`는 내지 않는다.
- **HostPort**(1719-1815): 모든 이벤트를 `JsonSink::render`로 만든 뒤 State에 반영한다. `emit_unscoped`는 비어 있다(1815).
- **수명 주기 8종**은 `operation_prohibited`로 거절한다(`host_meta.rs:14-15,922-923`). 원본과 같다.

### 2.2 TUI(`N/interactive/*`)
- `mod.rs:142` `run_async`: `Runtime::start`를 부른다. 그 뒤 `Queues{steer, follow: VecDeque<String>}`(`app.rs:25-35`)를 `set_steering`과 `follow_up`에 건다(`mod.rs:163-167`).
- `main_loop`(348-410): 쉴 때는 `app.pump(50, false)`가 터미널 입력을 최대 50ms 동기로 기다린다(`driver.rs:214-216`).
- `run_session`(413-470): `app.drive(fut)`는 8ms마다 `pump(0, true)`를 돌리며 실행 future를 함께 기다린다(`driver.rs:314-327`).
- 이벤트는 `TuiPort`(`app.rs:153-155,228-238`)가 받는다.
- 낙관적 표시와 중복 제거는 `chat.optimistic`이 맡는다(`chat.rs:45-46,253-258`).
- 세션 전환은 `Runtime` 자체를 바꿔 끼운다(`runtime.rs:1179-1189,1288-1298`). 따라서 `asks`, `goal`, `plan` 핸들도 함께 바뀐다.
- 질문: TUI에는 ask UI가 없다. `set_interactive(true)`도 호스트에서만 부른다(`host.rs:2196`). 그런데 ask 도구는 TUI에도 등록된다(`runtime.rs:763-775`). 그래서 TUI에서는 답할 길이 없다(발견 F-1).

### 2.3 공유 가능한 경계와 걸림돌
- **경계 ①**: `Port` 트레이트(`runtime.rs:33-37`). TUI용 Port와 HostPort를 겹치는 tee Port를 쓰면 된다.
- **경계 ②**: `Incoming` 채널. Send라서 TUI 메인 스레드에서 `try_recv`로 비울 수 있다.
- **경계 ③**: State가 Runtime과 분리되어 있다. 같은 스레드의 `RefCell`이라 `select!` 가지 사이에 겹친 빌림이 없다. 호스트 루프가 이미 이 방식으로 돈다.
- **걸림돌 ①**: 줄이 둘이다(Queues와 SteerBox). 발견 F-2.
- **걸림돌 ②**: 처리기 안에서 프로세스를 동기로 실행한다. diff 조회의 `git diff`(`host.rs:1622,1822`, `host_meta.rs:564`)와 `refresh_status`의 `git status`(`mod.rs:111-113`)다.
- **걸림돌 ③**: 구독자가 없어도 델타마다 렌더·직렬화한다(`host.rs:683,1728`).
- **걸림돌 ④**: 색인 API(`gjc-sdk-state`)가 blocking이다. `lib.rs:1-4`가 spawn_blocking에서 부르라고 적어 두었다.
- **걸림돌 ⑤**: TUI에 SIGTERM·SIGHUP 처리가 없다.

## 3. 설계 비교

**(A) 호스트 루프를 라이브러리로 만들고 TUI를 같은 프로세스의 클라이언트로**
- 실행기는 호스트 루프 하나다. TUI는 입력을 제어 프레임이나 명령으로 보내고, 이벤트를 구독해 그린다.
- host_probe: 실행 경로가 하나라 가장 잘 맞는다.
- 걸림: TUI 명령 약 40개가 `&mut Runtime`을 직접 받는다.
  - 예: `cmd_effort.rs:42-132`, `model_picker.rs:320-433`, `cmd_fork.rs:84`, `pickers.rs:289-325`, `cmd_goal.rs:145-194`, `cmd_context.rs:303`.
  - 이 명령들을 전부 제어 연산으로 옮기거나 우회로를 열어야 한다.
  - 터미널 실행이 "로컬 연결 소유"가 되므로, 원격 abort 거절 같은 원본 소유권 규칙(1.2)을 따로 손봐야 한다.
- 멈춤: 같은 스레드라 위험은 C와 같다.
- 변경 크기와 회귀: 가장 크다. 위험은 TUI 쪽에 몰린다.
- 원본 구조와 다르다. 원본은 AgentSession을 중심에 두고 TUI와 bus가 각각 관찰하고 주입하는 구조다.

**(B) 별도 스레드의 endpoint 서버가 명령을 TUI 루프로 넘기고 이벤트를 복제**
- State를 서버 스레드로 옮긴다. 그러려면 `Rc<RefCell>`을 Send로 다시 짜거나, 프로토콜 상태를 한 벌 더 만들어야 한다.
- 실행 future는 Send가 아니다(`host.rs:2426-2434`). 그래서 실행기는 메인 스레드에 남고, 이벤트와 명령이 스레드를 건넌다.
- host_probe: 차례가 어긋날 위험이 크다.
  - State는 "이벤트가 실행기와 같은 차례로 처리된다"에 기대고 있다(`host.rs:701-702` attach_next_steering, `1737-1743` turn_start 뒤의 respond_accepted, 묶어 둔 end).
  - 그래서 queue·flow·goal 대본에서 차이가 날 가능성이 높다.
- 조회(`context.get`, `transcript.*`, `session.last_assistant`, 사용량, 모델)에는 Runtime 데이터가 필요하다. 스냅샷을 쓰면 오래된 값이 나가고, 왕복을 하면 결국 TUI 스레드가 처리한다.
- 멈춤: 네트워크와 직렬화만 보면 가장 낮다.
- 변경 크기와 회귀: 크다. ACP가 쓰는 `--mode host`(`acp/link.rs:83-84`)까지 흔든다.

**(C) 호스트 코어를 TUI 루프에 얹기(추천)**
- 수락기와 연결 작업은 지금처럼 워커 스레드에서 돈다.
- State와 HostPort는 TUI 메인 스레드에 둔다.
  - 비우는 곳: `pump`는 개수 한도를 두고 `Incoming`을 `try_recv`로 비운다. `drive`의 `select!`에는 `incoming.recv()` 가지를 더한다.
  - 쉴 때와 실행 전후의 장부 처리는 S1에서 뽑아낸 공용 함수로 한다.
- 원본과 같은 모양이다: 네트워크는 네이티브(`bus/index.ts:5-6,5259`), 프로토콜은 TUI 스레드.
- host_probe: State 코드가 같으므로 차이는 루프의 일 고르기 차례에서만 생긴다. S1에서 그 차례도 공유한다.
- 멈춤: 4.2의 규칙과 게이트로 막는다.
- 변경 크기: 중간이다.
  - 호스트 루프 약 180줄(2311-2491)을 함수로 뽑는다.
  - TUI 쪽에는 루프 접점, tee Port, 전환과 종료 처리를 더한다.

| 기준 | A | B | C |
|---|---|---|---|
| host_probe 16대본을 TUI에 | 가능, 높은 일치 | 가능, 차례 어긋남 위험 큼 | 가능, 일치(차이 ⊆ `--mode host`의 차이) |
| 렌더 멈춤 위험 | 중(같은 스레드) | 낮음(대신 정합성 손실) | 중 → 규칙과 측정으로 낮춤 |
| 변경 크기와 회귀 | 최대(TUI 명령층) | 큼(State 재작성 또는 이중화) | 중(코어 추출과 접점) |
| 원본 구조와의 일치 | 낮음 | 낮음 | 높음 |
| e2e 재지정 | 같음 | 같음 | 같음(아래 S5) |

## 4. 추천: C

### 4.1 구조
- `HostCore`(새 파일. `host.rs`의 `#[path]` 하위 모듈 관례를 따른다):
  - 필드: `state: Rc<RefCell<State>>`, `incoming: UnboundedReceiver<Incoming>`, 수락기 핸들, endpoint 경로, 토큰.
  - 함수:
    - `open(&Runtime, form)`, `close()`
    - `drain(limit)`
    - `idle_work(&mut Runtime) -> Option<Pending>`
    - `begin_run(pending, cancel)`, `end_run(&mut Runtime, cancelled)`
    - `port() -> HostPort`
- `Active.cancel`은 밖에서 받는다. TUI에서는 `app.cancel`을 넘긴다. 그러면 Esc와 원격 abort가 같은 취소를 쓴다.
- **TeePort**(`app.rs`):
  - `emit`은 TuiPort와 HostPort 둘 다에 보낸다.
  - `emit_unscoped`는 TuiPort와 HostPort(지금은 빈 함수) 둘 다에 보낸다.
  - `begin_run`도 둘 다에 넘긴다. JsonSink가 `begin_run`을 쓴다.
- **자격**: 세션이 저장되고(호스트의 요구, `host.rs:2181-2182`), 루트 세션이고, `GJC_SDK_DISABLE != "1"`이며, host form이 tui일 때 연다.
  - `--no-session` TUI는 열지 않는다. 원본과 다를 수 있는 점이라 S3에서 확인한다.
- **endpoint 경로**: 띄운 cwd에 고정한다(1.2).

### 4.2 멈춤 방지 규칙(렌더 스레드)
1. 네트워크를 기다리지 않는다. 보내기는 unbounded 채널(`host.rs:627-655`)로만 하고, 받기는 `try_recv`로만 한다.
2. 한 번의 `pump`에서 처리하는 프레임 수에 한도(예: 64)를 둔다. 남은 것은 다음 틱에 처리한다.
3. 처리기 안에서 프로세스를 동기로 실행하지 않는다.
   - `git diff`는 spawn_blocking으로 돌리고 늦게 응답한다(`Incoming::Bash` 패턴, `host.rs:202`).
   - 원격 제어의 화면 반영은 `pickers::sync_status`처럼 가볍게 한다. `refresh_status`의 git status는 실행이 끝날 때만 부른다.
4. 색인 잠금과 등록, endpoint 해제 확인은 spawn_blocking에서 한다. 종료 때 기다리는 시간에 한도를 둔다.
5. 원격 jobs(`compaction.run`, `context.clear`의 `flow::run_jobs`)는 `app.drive(…)` 안에서 돌린다. 그동안에도 화면이 돈다.
6. 내용 프레임을 받을 연결이 없으면 STREAMED 종류의 렌더와 직렬화를 건너뛴다. JsonSink의 상태 갱신은 유지한다(`print.rs:513-566`).
7. **게이트**: tuibench로 입력→표시 p95를 잰다. 기준선은 endpoint 끔, 비교 대상은 SDK 클라이언트 0·1·4개(`--sdk-clients`, F3/F4와 같은 스트림 설정)다.
   - 0개는 endpoint 끔 대비 +5ms 이내여야 한다.
   - 4개는 0개 대비 +20% 이내여야 하고, 원본 실측(338ms)보다 낮아야 한다.
   - 넘으면 내용 프레임의 직렬화와 팬아웃을 워커 작업으로 옮긴다.

### 4.3 TUI 화면에 보이는 것(원본 기준)
- **원격 프롬프트, 쉴 때**: 직접 입력한 것처럼 사용자 메시지가 바로 대화에 오른다(optimistic). 편집기 이력(↑)에도 들어가고(`injected-user-submission.ts`), 곧 실행이 시작된다.
  - 메시지 시작 이벤트는 서명(`${text}\0${imageCount}`)으로 중복을 거른다(`event-controller.ts:550-560`). 재구현은 `chat.optimistic`으로 같은 일을 한다.
- **원격 프롬프트, 실행 중**: 대기 칩으로 보인다(`updatePendingMessagesDisplay`). 턴 경계에서 꺼내지면 사용자 메시지로 오른다.
- **실패**: 원본은 `Extension sendUserMessage failed: …`를 오류 줄로 띄운다. 재구현에서는 입력 검사 오류가 클라이언트 응답으로만 가므로 화면에는 나오지 않는다.
- **질문**: 편집기 자리에 선택기가 뜬다(재구현 `dialogs.rs:1-5`의 hook selector류).
  - 원격이 답하면 선택기가 닫힌다.
  - 로컬에서 답하면 원격 대기가 끝난다.
  - 원격이 취소해도 선택기는 남는다.
- **권한**: 대화상자는 없다. 기본 allow에서는 묻지 않는다. prompt 모드에서는 도구가 실행 중인 상태로 원격 응답(60초)을 기다린다.
- **원격 제어**(`model.set`, `thinking.set`, `mode.goal.operate`): 상태줄과 배지에 반영된다.
- **원격 `turn.abort`**: 터미널에서 시작한 턴은 거절된다. 프롬프트를 낸 연결의 턴이면 Esc와 같은 중단 표시가 나온다.

## 5. 조각

### S1 호스트 실행 코어 추출(동작 불변)
- **파일**: `N/host.rs`의 `run_host_mode` 2174-2499를 새 `N/host_core.rs`(`#[path]`)로 옮긴다. `N/host_flow.rs`는 필요한 경우 공개 범위만 조정한다.
- **범위**:
  - State 생성(2268-2297), 수락기·endpoint 쓰기·reload(2311-2330), 쉴 때의 일(2331-2402), 실행 전후(2405-2491), 종료(2492-2499)를 `HostCore` 함수로 바꾼다.
  - `run_host_mode`는 얇은 루프만 남긴다.
  - `Active.cancel`을 밖에서 받게 한다.
- **원본 근거**: bus는 세션과 TUI를 관찰하는 독립 확장이다(`bus/index.ts:1-20,5136`).
- **검증**:
  - `cargo test -p gjc-cli host`
  - `P/host_probe.py` 16대본(기본 + `--queue/images/permission/bridge/plan/planmodel/goal/ask/skill/profile/skillinv/bashop/meta/flow/controls`)을 `--mode host`로 돌려 추출 전후를 비교한다.
  - `acp_probe.py`(ACP는 `--mode host` 자식을 띄운다)
- **수용 기준**: 정규화한 결과가 추출 전과 완전히 같다. 단위 시험이 모두 통과한다.
- **충돌 지점**:
  - `host.rs`는 브로커 계획 S2(`host_index.rs`, 2214-2300과 `host_meta.rs:995-1007`에 붙는 고리)와 S5 고리가 함께 고치는 파일이다. 착수 전에 0-Main과 조율한다.
  - `P/host_probe.py`는 지금 작업 트리에서 수정 중이다(git status M).

### S2 TUI 줄을 SteerBox로 통합
- **파일**: `N/interactive/app.rs`(25-35, 69), `mod.rs`(163-167), `driver.rs`(286-295), `input.rs`(136-175), `N/host_flow.rs`(SteerBox 공개 범위).
- **범위**:
  - TUI의 steer와 follow를 `Arc<Mutex<SteerBox>>`로 바꾼다. 로컬 입력은 record None으로 넣는다.
  - 대기 칩은 `entries()`로 그린다.
  - steering과 follow_up 모드 설정을 따른다.
- **원본 근거**: 세션 하나에 줄이 하나다(`session-runtime.ts:3529-3533`). 대기 표시는 `updatePendingMessagesDisplay`다.
- **검증**:
  - `cargo test -p gjc-cli interactive`
  - TUI 화면 시험(`P/tui_screen_probe.py`)
  - 새 단위 시험: 로컬 steer와 follow의 차례, 칩 표시, Esc로 steer 이어받기
- **수용 기준**: TUI 동작과 화면이 바뀌지 않는다. tuibench 회귀가 없다.
- **충돌 지점**: `N/runtime.rs`의 `set_steering`과 `follow_up`. 지금 다른 작업이 runtime.rs를 수정 중이다(git status M). `input.rs`와 `editor.rs`는 편집기 관련 작업과 겹칠 수 있다.

### S3 TUI endpoint(핵심)
- **파일**:
  - `N/interactive/mod.rs`: `run_async` 142-170에서 열고, 340-346에서 닫는다. `main_loop` 쉴 때 `idle_work`의 원격 Pending을 실행한다.
  - `driver.rs`: `App.host: Option<HostCore>`를 둔다. `pump`에서 비우고, `drive`에 가지를 더한다.
  - `app.rs`: TeePort.
  - `cmd_session.rs`·`pickers.rs`·`cmd_fork.rs`: 세션 전환.
  - `N/host.rs`: 늦은 diff 응답, 구독자 0일 때 생략.
- **범위**:
  1. 자격을 보고 연다(4.1). `session_ready`를 게시한다.
  2. 원격 Pending은 쉴 때 시작한다. 시작 전에 `add_user_message`, `optimistic`, 편집기 이력 반영을 한다.
  3. 로컬 실행은 `Active{record: None}`로 연다. 소유자가 없는 실행이 된다.
  4. 원격 ops, jobs, exports를 반영하고 상태줄을 가볍게 갱신한다.
  5. `/new`·`/resume`·`/fork`에서는 A를 닫고(파일 삭제, 연결 끊기) 새 Runtime으로 B를 연다. 토큰은 새로 만든다.
  6. 종료(`/exit`, Ctrl+C 두 번, SIGTERM·SIGHUP)에서는 실행 취소 → 수락기 중단 → 파일 삭제 → 화면 복구 순서로 정리한다. SIGINT는 받지 않는다.
  7. 4.2의 규칙을 지킨다.
- **원본 근거**: 1.1-1.4. `bus/index.ts:5259,10318-10323,10439-10451,4921`, `extension-ui-controller.ts:1576-1597`, `session-runtime.ts:4890-4912`.
- **검증**:
  - `host_probe.py out/tui-<대본>.txt <seed> <gjcn> --model mock/m`으로 16대본을 tmux TUI에서 돌린다. 원본 결과와 `--compare`로 비교한다.
  - tuibench 게이트(4.2-7)
  - 전환 시험: `/new` 뒤 A 파일이 사라진 다음에 B 파일이 생기는지, 토큰이 다른지, A에 붙어 있던 연결이 끊기는지 본다.
  - `kill -TERM`과 tmux kill-window(SIGHUP) 뒤 파일이 남지 않는지 본다.
- **수용 기준**:
  - TUI의 `--compare` 차이 집합이 `--mode host`의 차이 집합에 포함된다. 새 차이가 0이다.
  - tuibench 게이트를 통과한다.
  - 전환과 종료 시험이 모두 통과한다.
- **충돌 지점**: `interactive/mod.rs`·`driver.rs`·`app.rs`(TUI 작업이 몰리는 파일), `host.rs`.

### S4 ask 로컬 UI 경합과 권한 표시
- **파일**: `N/ask.rs`(로컬 UI 깃발, 원격 취소 의미, 변경 알림), `N/interactive/dialogs.rs` 또는 `selector.rs`(질문 선택기, multi, Other→편집기), `driver.rs`(pump 고리).
- **범위**:
  - pump가 `rt.asks.list()`의 맨 앞 요청을 보고 선택기를 연다.
  - 로컬에서 고르면 `PendingAsks::answer(id, 타입 있는 상호작용)`을 부른다. Mutex 덕에 먼저 온 유효한 답이 이긴다.
  - 요청이 목록에서 사라지면 선택기를 닫는다.
  - 로컬 UI가 있을 때는 원격 취소가 실행을 멈추지 않는다(`ask.rs:522-530` 분기를 바꾼다).
  - TUI에서도 `set_interactive(true)`를 켠다. 그러면 기한이 없어진다.
  - 권한 대화상자는 만들지 않는다(원본과 같다).
- **원본 근거**: `ask.ts:1003-1015,1088-1096,1107-1145`, `bus/index.ts:9-12`, `agent-session.ts:4167,14131-14137`.
- **검증**:
  - `host_probe.py --ask`를 TUI에서 돌려 원본과 비교한다.
  - 새 TUI 시험:
    - (a) 원격 `ask.answer` → 화면의 선택기가 닫힌다(tmux capture-pane).
    - (b) 로컬 선택 → `ask.requests.list`가 비고, 늦게 온 `ask.answer`는 `stale_request`를 받는다.
    - (c) 원격 취소 → 선택기가 남고 실행이 이어간다.
- **수용 기준**: (a)-(c)가 통과한다. `--ask` 대본에 새 차이가 0이다.
- **충돌 지점**: `ask.rs`(State.asks와 함께 씀), `dialogs.rs`.

### S5 e2e 재지정과 색인 등록 연결
- **파일**: `P/telegram_e2e.py`, `P/discord_e2e.py`, `P/mobile_e2e.ts`, `N/interactive/mod.rs`(색인 고리).
- **범위**:
  - telegram과 discord는 이미 `{GJC} --model mock/m`으로 TUI를 띄운다(`telegram_e2e.py:848`, `discord_e2e.py:952-954`). 인자에 gjcn을 넘기기만 하면 된다.
    - "터미널에서 시작한 턴" 사례(`telegram_e2e.py:432,992,998`)는 지금 `examples/control`로 흉내 낸다. 이를 tmux `send-keys`로 실제로 입력하는 방식으로 바꾼다.
    - 계획 검토 사례(`telegram_e2e.py:337-340`, `discord_e2e.py:375-378`)는 gjcn에 계획 검토 창이 없어서 알려진 빈칸으로 따로 센다.
  - mobile의 tmux 모드: 브리지가 `--mode=acp`를 빼고 TUI를 띄운 뒤 endpoint pid로 세션을 찾는다(`gjc-mobile/src/tmux.rs:127-140,207-228`). 그래서 S3만으로도 연결된다.
    - 권한 채널은 `gjc sdk session raw`를 쓴다(`sdk_cli.rs:81-87`). gjcn에는 이 명령이 없으므로 브로커 계획 S4에 의존한다.
    - mobile의 기본 모드(`--mode=acp`)는 ACP 자식 호스트를 쓰므로 이 작업과 상관없다.
  - 브로커 계획 S2의 `host_index`가 생기면 S3의 열기와 닫기에 등록과 해제를 spawn_blocking으로 붙인다.
- **원본 근거**: `session-runtime.ts:8170-8280`, `appclone/sdk-broker-plan.md:176-200`.
- **검증**: 세 e2e를 gjcn TUI로 돌려 통과 수를 원본 실행과 나란히 적는다.
- **수용 기준**:
  - 계획 검토 사례와 `sdk session raw`에 의존하는 사례를 뺀 모든 사례가 통과한다.
  - 뺀 사례 목록을 문서로 남긴다.
- **충돌 지점**: parity 대본. 다른 작업이 host_probe.py를 수정 중이다.

## 6. 발견 사항
- **F-1 HIGH**: TUI에서 ask 도구에 답할 길이 없다. 모델이 ask를 부르면 환경 변수 기한이나 Esc가 올 때까지 멈춘다(`ask.rs:502-541`, `runtime.rs:763-775`). → S4
- **F-2 HIGH**: TUI의 Queues와 호스트의 SteerBox가 따로 있다. State만 얹으면 원격 steer와 follow-up이 실행기에 닿지 않는다(`mod.rs:163-167`, `host.rs:1141-1151,1215-1244`). → S2
- **F-3 MEDIUM**: diff 조회가 `git diff`를 동기로 실행한다. 지금도 호스트 루프를 막고, TUI에 얹으면 렌더가 멈춘다(`host.rs:1622,1822-1827`, `host_meta.rs:564`). → S3
- **F-4 MEDIUM**: 구독자가 없어도 델타마다 JSON을 렌더하고 직렬화한다(`host.rs:683,1728-1729`). → S3, tuibench 게이트
- **F-5 MEDIUM**: TUI에 SIGTERM·SIGHUP 처리가 없다. 브리지의 종료 요청(`gjc-bridge/src/launch.rs:104-107`)과 창 닫기 뒤에 endpoint 파일이 남게 된다. → S3
- **F-6 MEDIUM**: gjcn TUI에 계획 검토 창이 없다. e2e의 계획 승인 사례가 TUI에서도 실패한다. → S5에서 빈칸으로 따로 셈, 별도 과제
- **F-7 LOW**: `refresh_status`가 git status를 동기로 실행한다. 원격 프레임마다 부르면 렌더가 멈춘다(`driver.rs:297-311`, `mod.rs:111-113`).
- **F-8 LOW**: `sdk-broker-plan.md:284`의 "별도 런타임 스레드" 전제는 실행 future가 Send가 아니고 이벤트 차례에 기대는 구조와 맞지 않는다. 네트워크와 직렬화만 분리하도록 문구를 고친다.

## 7. 판정
- **Architectural Status: WATCH.**
  - C는 원본 구조와 같고, 재구현의 경계(Port, Incoming, State와 Runtime의 분리)를 그대로 쓴다.
  - 다만 렌더 멈춤(F-3, F-4, F-7)과 줄 이중화(F-2)를 S2와 S3에서 먼저 풀어야 한다.
- **Code Review Recommendation: COMMENT.** 지금은 설계 단계이고 바뀐 코드가 없다. F-1과 F-2는 실행 전에 반드시 다룬다.

## 8. 열린 질문
- `--no-session` TUI에서 원본이 endpoint만 열고 색인 등록은 하지 않는지(changelog 2257). 재구현 State는 세션 id를 요구한다.
- 원본 헤더(`bus/index.ts:16`)에는 종료 때 `session_closed`를 낸다고 적혀 있다. 실측(F7)은 핸드셰이크 없음이다. 원본 바이너리로 한 번 더 재서 어느 쪽을 따를지 정한다.
- 다음 작업들과의 파일 조율이 필요하다: S1·S3의 host.rs와 브로커 계획 S2/S5, S2의 runtime.rs와 현재 진행 중인 작업.
