# 09. SDK 세션 호스트 원격 명령 조사 (디스코드 봇용)

- 조사 대상: `/root/tmp/gjc-native/upstream` (읽기 전용으로만 열람).
- 경로 약어: `S/` = `packages/coding-agent/src/`, `R/` = `crates/gjc-sdk/src/`. 모든 근거는 `경로:줄`이다.
- 표기: **[O]** observed(소스에서 직접 확인) / **[I]** inferred(추론) / **[U]** unknown(확인 못 함).
- 실행·빌드·테스트는 하지 않았다. 줄 번호는 읽은 시점 기준이다.

## 0. 먼저 알아둘 결론

1. 세션 하나에 붙는 WebSocket 프레임은 네 종류다.
   - `control_request{id, operation, input, confirm?, idempotencyKey?}` [O] `S/sdk/client/client.ts:433-441,533-541`
   - `query_request{id, query, input, cursor?}` [O] `S/sdk/client/client.ts:449`
   - `broker_request{id, operation, input}`: 세션 밖의 "글로벌" 작업용이며 브로커 엔드포인트로 간다. [O] `S/sdk/client/client.ts:454-460`
   - 연결을 열면 클라이언트가 `{"type":"hello","protocolVersion":3,"capabilities":[...]}`를 보낸다. [O] `S/sdk/client/client.ts:878-886`
   - 토큰·엔드포인트 발견 절차는 읽지 못했다. [U]
2. `/new`, `/resume`, `/exit`는 세션 호스트 쪽 `control_request`로는 **불가능**하다.
   - 이 셋은 브로커 전용이다. 세션에 보내면 `operation_prohibited` 오류가 난다. [O] `S/sdk/host/control/dispatch.ts:89-98,538-545`
   - 대신 글로벌 `session.create` / `session.resume` / `session.close` / `session.list`가 있고, 브로커에 `broker_request`로 보낸다. [O] `S/sdk/protocol/operation-registry.ts:140-151`
3. 원본 TS 디스코드 데몬은 위 글로벌 작업 중 `session.list`만 중계한다. [O] `S/sdk/bus/chat-daemon-runtime.ts:928`
   - 디스코드 쪽 레지스트리 정책도 `session.create/fork/resume/close/delete`(G03~G08)를 `prohibited`로 막는다. [O] `S/sdk/protocol/operation-registry.ts:~337-346`
   - 그러나 이 정책은 TS 어댑터(chat/mcp/daemonCli)에서만 검사한다. [O] `S/sdk/bus/chat-command-policy.ts:29-30`, `S/sdk/mcp/server.ts:157-159`, `S/sdk/cli/session-cli.ts:534`
   - Rust 애드온이 직접 브로커/세션에 붙는 경우 이 정책이 적용된다는 근거는 없다. [I]
4. 원본 디스코드 데몬은 슬래시 명령(Application Command)을 등록하지 않는다. [O, 부재 확인] 5절 참조.
   - 스레드 안의 텍스트 메시지 `/sdk control|query|global <operation> <JSON>`만 해석한다.
   - 결과 본문은 디스코드에 돌려주지 않고 `{"ok":true,"result":{"operation":...,"status":"completed"}}`만 올린다.
5. `/retry`는 `retry.last`로 정확히 대응한다. `/model`은 `model.set` + Q10, `/effort`는 `thinking.set`, `/skill:<name>`은 `skill.invoke`로 대응한다.
   - `/skills`는 TUI 내장 명령이 아니다(6절).

---

## 1. 제어 명령 표 (`sdk/host/control/dispatch.ts`의 `switch (operation)`)

### 1.1 공통 프레임·오류

- 요청: `ControlRequest = {id, operation, input, expectedRevision?, idempotencyKey?, confirm?}`. 응답: `ControlResponse = {id, ok, result?, error?:{code, message, currentRevision?, details?}}`. [O] `S/sdk/host/control/dispatch.ts` 앞부분(타입 정의), 오류 형태 `S/sdk/host/session-runtime.ts` quiescingFrame의 `{type:"control_response", id, ok:false, error:{code,message}}`
- 공통 오류 코드: `unknown_operation`, `invalid_input`, `operation_prohibited`, `operation_not_session_owned`, `idempotency_conflict`, `revision_conflict`, `busy`, `resource_gone`, `unavailable`, `session_quiescing`. [O] `dispatch.ts:511-516,538-545,552-558,596-606`; 그 외 `S/sdk/protocol/operation-registry.ts:292-338`
- 세션이 해당 작업을 설치하지 않았으면 `operation_not_session_owned`. [O] `dispatch.ts:552-558`
- `context.clear`, `session.delete`는 `confirm:true`가 없으면 `invalid_input`. [O] `dispatch.ts:604-606`
- 직렬화 정책
  - `ordered` 작업은 세션별로 직렬화된다. `turn.steer`, `retry.now`는 제외된다. [O] `dispatch.ts:630-635`
  - `idempotent` 작업은 `idempotencyKey`로 15분 캐시된다. 같은 키에 다른 입력이면 `idempotency_conflict`. [O] `dispatch.ts:99-100,500-508,625-626`
- 디스코드 데몬의 `/sdk control`은 항상 `confirm:true`와 새 UUID `idempotencyKey`를 붙인다. [O] `S/sdk/bus/chat-daemon-runtime.ts:896`
- 아래 `C번호`는 레지스트리 순서다. 정의 줄은 `C(n)` = `S/sdk/protocol/operation-registry.ts:77+n`(n≥6)이다. [O] 74-137행이 배열이며 `btw.ask`=137행=C60.
- "채팅 허용"은 TS 채팅 어댑터(텔레그램·디스코드·슬랙) 정책이다. 세션 호스트 자체의 제한이 아니다. [O] `operation-registry.ts:251-290`
  - 어댑터 정책상 막힌 C번호: C25~C32, C34, C38~C40, C48, C52, C54~C59.
  - 이 중 C25, C39, C40은 `EXPLICITLY_PROHIBITED_OPERATION_IDS`로도 따로 막힌다. G02도 포함. [O] `S/sdk/bus/chat-command-policy.ts:22`

### 1.2 요청된 17개 작업 (정확히)

| 작업 | C | `input` 필드 (타입, 필수) | 성공 `result` | 대표 오류 코드 | 근거 | 표기 |
|---|---|---|---|---|---|---|
| `model.set` | C13 | `id: string` 필수 — `"provider/modelId"` 또는 모델 id만(예: `"anthropic/claude-x"`). 합성 프로필 `gajae-code/<profile>`도 가능. `thinkingLevel?: string` 선택 | 일반 모델: `{changed:true}`. 합성 프로필: `thinkingLevel` 없으면 `{changed:true}`, 있으면 `{provider, modelId, thinkingLevel:"off"}` | `invalid_input`(모델 없음: `Model <id> was not found.`, 합성 프로필의 thinkingLevel이 `"off"`가 아님: `model.set thinkingLevel for a synthetic profile must be "off".`, 예약 네임스페이스 충돌), `unavailable`(`Model unavailable for this session.`), `busy`, `default_model_selection_recovery` | `session-runtime.ts:5001-5023`, `session-runtime.ts:3291-3343`(resolveModel, setSyntheticModel), `dispatch.ts:329-330`, `operation-registry.ts:304` | O |
| `model.cycle` | C14 | 없음(`{}`) | `ctx.cycleModel()` 반환 그대로. `AgentSession.cycleModel`은 `{model, thinkingLevel|undefined, isScoped}`를 돌려준다. | `unavailable`(`cycleModel` 훅 없음), 기본 `invalid_request`, `busy` | `session-runtime.ts:5025`, `dispatch.ts:333`, `S/session/agent-session.ts:23537`(summary), `:17522` | 결과 형태 I |
| `model.profile.set` | C53 | `id: string` 필수(프로필 이름) | `ctx.setModelProfile(id)` 반환 그대로. `AgentSession.activateModelProfileForControl`은 boolean(changed). 객체로 감싸는지는 확인 못 함. | `unavailable`, `invalid_request`, `busy` | `session-runtime.ts:5024`, `dispatch.ts:331`, `S/session/agent-session.ts:17523` | 결과 형태 I/U |
| `thinking.set` | C15 | `level: string` — `inherit/off/minimal/low/medium/high/xhigh/max`. 모델별로 유효값이 다름(Q10 `thinking.validLevels`) | `{changed:true}` | 잘못된 값의 오류 코드는 확인 못 함 | `session-runtime.ts:5026-5029`, `dispatch.ts:335-336`, `S/sdk/bus/config-commands.ts:47` | 성공 형태 O / 오류 U |
| `thinking.cycle` | C16 | 없음 | `{level: <다음 레벨 또는 undefined>}`. 추론이 없는 모델이면 undefined. | `unavailable` | `session-runtime.ts:5030-5031`, `dispatch.ts:337-338` | O |
| `skill.invoke` | C09 | `name: string` 필수, `args?: string`(문자열이 아니면 `invalid_input`), `clientRef?: string` | `submit("skill")` 결과 = `{accepted:true, commandId, turnId, clientRef?, name, path, lineCount?, args?}` | `invalid_input`(이름 비어 있음, 스킬 없음 — 메시지에 `Available: …` 목록, args 비문자열), `unavailable`, `client_ref_conflict`, `reconciliation_capacity`, `reconciliation_persist_failed` | `session-runtime.ts:4972-4996`, `dispatch.ts:317-322`, `S/session/agent-session.ts:15361-15385`, `operation-registry.ts:300` | O |
| `session.close` | C30 | 외부에는 입력 없음. 브로커 내부 용량 토큰 필드 `__gjcBrokerCloseCapability`가 있어야 통과 | (브로커 경로에서만) | 외부 클라이언트는 `operation_prohibited`: `session.close is available only through the Broker lifecycle service.` | `dispatch.ts:89-98,533-545`, `session-runtime.ts:5047-5051`, `S/sdk/host/control/runtime-gate.ts`(summary) | O |
| `session.rename` | C33 | `name: string` 필수 | `{renamed: boolean}`. 사용자 이름이 우선이면 false일 수 있음. | `invalid_request`, `busy` | `S/modes/runtime-init.ts:383-384`, `session-runtime.ts:5054`, `dispatch.ts:367-368` | O |
| `compaction.run` | C21 | 없음 | `{started:true}`. 단 `await ctx.compact()` 이후에 반환하므로 **압축이 끝난 뒤** 응답된다. | 기본 `invalid_request`, `busy` | `session-runtime.ts:5035-5038`, `dispatch.ts:353-354` | O |
| `retry.abort` | C24 | 없음 | `{aborted:true}` (대기 중 재시도가 없어도 항상 true) | 기본 오류 | `runtime-init.ts:380-382`, `dispatch.ts:359-360` | O |
| `retry.auto.set` | C23 | `on: boolean` — `on === true`만 켬. 누락·비불리언은 꺼짐으로 처리됨 | `{changed:true}` (실제 변경 여부와 무관) | 기본 오류 | `runtime-init.ts:377-379`, `dispatch.ts:357-358` | O |
| `turn.steer` | C02 | `text: string` 필수, `clientRef?: string`(`abort-and-prompt:` 접두사는 거부), `expectedSdkRunToken?: string`(`commandId:turnId` 형식) | clientRef 없음: `{accepted:true, commandId, turnId}`. clientRef 있음: `{accepted, ...reservation.result}`. 거부 시 `{accepted:false,...}`(토큰 지정 시에는 예외) | `invalid_input`(빈 프롬프트 `Prompt must not be empty.`, clientRef 접두사, 토큰 형식), `turn_not_active`, `client_ref_conflict` | `dispatch.ts:280-290,548-558`, `session-runtime.ts:4867`, `S/sdk/protocol/adapter-validation.ts`(summary), `operation-registry.ts:76,297` | O |
| `turn.follow_up` | C03 | `text: string` 필수 | `surface.followUp(text)` 결과. `{accepted, commandId, turnId}` 계열로 추정 | 동일 | `dispatch.ts:291-292`, `session-runtime.ts:4872` | 결과 형태 I |
| `turn.abort_and_prompt` | C05 | `text: string` 필수(`idempotencyKey`는 프레임 최상위 필드) | 요청자가 실행을 소유하지 않고 세션이 바쁘면 `{...steerResult, aborted:false, queuedAs:"steer"}`. 소유하면 `ctx.abort()` 뒤 새 프롬프트 제출 결과 | `invalid_input`, `busy`, `model_not_selected`, `turn_not_active`, `client_ref_conflict` | `dispatch.ts:295-296,567-568`, `session-runtime.ts:4915-4953`, `operation-registry.ts:79-82,300-305` | O |
| `permission.respond` | C59 | **정확히** `{sessionId: string, id: string(≤64), optionId: string(≤512), comment?: string(≤4096)}`. 그 외 키는 거부 | `{accepted:true}` | `invalid_input`(다른 세션, 이미 처리됨·만료), `resource_gone`, `too_many_outstanding`, `payload_too_large`. 외부 권한 미설치 시 `invalid_input`: `External permissions are unavailable.` | `S/sdk/host/external-permissions.ts:~280-310`(respond), `dispatch.ts:344-346`, `operation-registry.ts:324` | O |
| `mode.plan.set` | C10 | `on: boolean` | `ctx.setPlanMode(on)` 결과. `AgentSession.setSdkPlanMode`는 `PlanModeState|undefined` = `{enabled, planFilePath, workflow?, reentry?}` | `unavailable`(훅 없음) | `session-runtime.ts:4997`, `dispatch.ts:323-324`, `S/modes/runtime-init.ts:171`, `S/session/agent-session.ts:15427`, `S/plan-mode/state.ts:1` | 결과 형태 I |
| `runtime.reload` | C37 | `components: array` — 어댑터 검증은 `config/models/skills/extensions/tools`만 허용하고 위반 시 `invalid_reload_component` | `{reloaded:true}`. **`components` 값은 무시되고 항상 `session.reload()` 전체 재적재**를 수행한다. | `invalid_reload_component`, `invalid_request`, `busy` | `runtime-init.ts:400-402`, `session-runtime.ts:5103`, `dispatch.ts:373-374`, `S/sdk/protocol/adapter-validation.ts`(summary) | O |

### 1.3 그 밖의 나머지 작업 (switch 전체)

`dispatch.ts:266-409`의 case를 모두 나열한다. 입력·결과를 확인한 것만 적고, 나머지는 U로 둔다.

| 작업(C) | 입력 | 결과 | 근거 | 표기 |
|---|---|---|---|---|
| `turn.prompt`(C01) | `text: string` 필수, `images?`, `clientRef?`, `stagedImages?`(직접 이미지와 혼용 금지: `Direct and staged images cannot be mixed.`) | `{accepted, commandId, turnId, clientRef}` | `dispatch.ts:266-267`, `session-runtime.ts:4816`, `3838` | O |
| `turn.image.begin/append/finish/discard`(C54~57) | `surface.imageX(input)`에 통째로 전달 | 미설치면 `invalid_input`: `Image uploads are not installed for this session.` | `dispatch.ts:268-279` | 입력 필드 U |
| `turn.abort`(C04) | `{mode?:"terminal", scope?:"turn"|"owned", operator?:true}` | `{aborted, turn}` | `dispatch.ts:293-294,567-590`(terminal은 idempotencyKey 필수·≤128바이트) | O |
| `ask.answer`(C06) | **정확히** `{id: 비어있지 않은 string, answer}` | `{id, sessionId, settlement}`. `answer`는 `{kind:"value", value:string}` 또는 `{kind:"control", controlId}` 중 하나(키 2개 정확히). selector형이면 value는 `options` 중 하나 | `dispatch.ts:297-305`, `S/tools/pending-asks.ts:70-95` | O |
| `workflow.gate_answer`(C07) | `id`, `response`, `expectedSessionId?` | 해소 결과 | `dispatch.ts:306-314` | 필드 일부 O |
| `workflow.plan_approve`(C08) | `id`, `choice`, `expectedSessionId?` | 해소 결과 | `dispatch.ts:315-316` | 필드 일부 O |
| `mode.goal.operate`(C11) | `op: string`, `objective?: string` | `ctx.operateGoal` 결과 | `dispatch.ts:325-326`, `session-runtime.ts:4998` | op 집합 U |
| `todo.replace`(C12) | `items: TodoPhase[]` — 각 phase는 `{name, tasks:[{content, status}]}`, status는 `pending/in_progress/completed/abandoned` | `{replaced: phases}` | `runtime-init.ts:~296-318` | O |
| `permission_mode.set`(C17) | `mode: "prompt"|"allow"|"deny"`(별칭 `always-allow`, `always-deny`) | `{changed, mode}` | `runtime-init.ts:321-334` | O |
| `permission.channel.set`(C58) | **정확히** `{enabled: boolean}` | `{enabled}` | `external-permissions.ts:~216-245`, `dispatch.ts:341-343` | O |
| `queue.steering_mode.set` / `queue.follow_up_mode.set`(C18, C19) | `mode: "all"|"one-at-a-time"` | `{changed:true}` | `dispatch.ts:347-350`, `runtime-init.ts:160-170` | O |
| `queue.tool_interrupt_policy.set`(C20) | `mode: "abort_tools"|"finish_tools"` | `{changed:true}` | `dispatch.ts:351-352`, `runtime-init.ts:~165-170` | O |
| `compaction.auto.set`(C22) | `on: boolean` | `{changed:true}` | `runtime-init.ts:374-376` | O |
| `bash.execute`(C25) | `cmd: string` 비어있지 않음 | `{exitCode, signal, cancelled, output, truncated}` | `runtime-init.ts:336-347` | O |
| `bash.abort`(C26) | 없음 | `{aborted: boolean}` | `runtime-init.ts:348-352` | O |
| `session.new/fork/resume/switch/branch/handoff/delete`(C27~C29, C31, C32, C34, C48) | — | 세션 호스트에서는 항상 `operation_prohibited` | `dispatch.ts:89-98,538-545`, `runtime-init.ts:27-42` | O |
| `session.export_html`(C35) | `path?: string` | `{path}` | `runtime-init.ts:385-399` | O |
| `config.patch`(C36) | `patch: object`(비밀 키 포함 시 `invalid_input`) | `{patched:[키…], revision}` | `session-runtime.ts:5057-5101` | O |
| `auth.login`(C38), `host_tools.register`(C39), `host_uri.register`(C40) | `provider` / `defs` | U | `dispatch.ts:375-380` | U |
| `service_tier.set`(C41) | `tier` — `SERVICE_TIERS` 중 하나 | `{changed:true}` | `runtime-init.ts:403-405` | O |
| `tools.active.set`(C42) | `names: string[]` | `{changed:true}` | `session-runtime.ts:5108-5116` | O |
| `queue.message.remove/move/update`(C43~C45) | `id`, 이동은 `before?/after?`, 갱신은 `patch:{text}` | `{removed}` / `{moved}` / `{updated:true}` | `runtime-init.ts:406-433` | O |
| `extension.set_enabled`(C46) | `id: string`, `on: boolean` | `{changed:true, enabled}` | `runtime-init.ts:~434-460` | O |
| `context.clear`(C47) | `confirm:true` 필수 | `{cleared: boolean}` | `session-runtime.ts:5118-5121`, `dispatch.ts:396-397` | O |
| `session.cwd.move`(C49) | `path: string` | `{moved:true, cwd}` | `runtime-init.ts:~461-463` | O |
| `retry.last`(C50) | 없음 | 성공 `{retried:true}`. 오류 `nothing_to_retry`: `There is no failed or interrupted turn to retry.` | `S/modes/runtime-init.ts:~354-360`, `dispatch.ts:400-401`, `operation-registry.ts:341` | O |
| `retry.now`(C51) | 없음 | `{retried:true, immediate:true}`. 오류 `retry_not_pending`: `No retry backoff is pending.` | 같은 파일 | O |
| `bash.background`(C52) | 없음 | `{backgrounded:true, jobId}`. 오류 `not_foldable/already_backgrounded/no_active_bash` | `runtime-init.ts:~366-370`, `operation-registry.ts:342` | O |
| `btw.ask`(C60) | `input`과 `signal` 전달 | U | `dispatch.ts:406-407` | U |

### 1.4 새 세션 / 이어하기 / 마지막 턴 재시도 / 종료 — 있나?

| 기능 | 세션 호스트 control 작업 | 있나 | 비고 |
|---|---|---|---|
| 새 세션 | `session.new`(C27) | **막힘.** 호스트에서 `operation_prohibited` | `dispatch.ts:89-98,538`. 글로벌 `session.create`(G03)는 브로커 경로로 존재 [O] `operation-registry.ts:140-143`. |
| 이어하기 | `session.resume`(C29) | **막힘** | 글로벌 `session.resume`(G05)가 존재. 세션 목록은 `session.list`(G01) |
| 마지막 턴 재시도 | `retry.last`(C50) | **있음** | TUI `/retry`와 같은 `session.retry()` 호출 |
| 종료 | `session.close`(C30) | **막힘**(브로커 토큰 없이는) | 글로벌 `session.close`(G07). 브로커가 내부에서 용량 토큰으로 호출 |

#### TUI가 실제로 부르는 것

- `/new`: `handleClearCommand()` → `#runNewSessionFlow()` → `this.ctx.session.newSession(options)`. [O] `S/slash-commands/builtin-registry.ts:2306-2313`, `S/modes/controllers/command-controller.ts:1338-1340,1370-1372`
  - 같은 세션 ID로 컨텍스트만 비우는 것은 별개 명령 `/clear`다. [O] `builtin-registry.ts:2290-2304` (`clearContext()`)
- `/resume`: `showSessionSelector()` → 선택 시 `handleResumeSession(path)` → `this.ctx.session.switchSession(writableSessionPath, …)`. [O] `builtin-registry.ts:2438-2445`, `S/modes/controllers/selector-controller.ts:2348,2464-2500`
- `/retry`: `await runtime.ctx.session.retry()`; false면 `Nothing to retry`. [O] `builtin-registry.ts:2482-2491`
- `/exit`(별칭 `quit`): `handleTui: shutdownHandlerTui` → 인터랙티브 모드 `shutdown()`. [O] `builtin-registry.ts:858,2648-2652`, `S/modes/interactive-mode.ts:1937-1975`

#### SDK로 같은 일을 할 수 있나 (판단)

- `/retry`: 동일하게 가능. `retry.last` [O].
- `/new`: **같은 프로세스에서 TUI처럼 세션을 갈아끼우는 방식은 불가능**하다. 대신 브로커 글로벌 `session.create`로 새 세션을 띄우고 새 엔드포인트에 붙어야 한다. [I]
  - 현재 세션 안에서 대화만 비우려면 `context.clear`(`confirm:true`). [O]
- `/resume`: 브로커 `session.list` → `session.resume`. 입력 정규화 규칙은 `sessionId`(별칭 `id`)가 안전한 canonical 식별자여야 하고, `cwd`는 별칭 `path`/`target.path`를 받는다. [O] `S/sdk/broker/broker.ts:866-910`. `session.resume`의 완전한 입력·결과 스키마는 확인 못 했다. [U]
- `/exit`: 브로커 `session.close`(G07). 결과·입력 스키마 U. 브로커가 쓰는 `session.close`는 관리 프로세스를 닫는 것이지 TUI 종료와 같다고 보장할 수 없다. [I]
- ACP 어댑터가 쓰는 대응 관계가 참고가 된다. `newSession→session.create`, `loadSession/resumeSession→session.resume`, `listSessions→session.list`, `forkSession→session.fork`, `closeSession→session.close`. [O] `S/sdk/acp/adapter.ts:217-224`

#### 글로벌(브로커) 작업 목록 (G01~G10)

`S/sdk/protocol/operation-registry.ts:140-151` [O]: `session.list`, `session.get_endpoint`, `session.create`, `session.fork`, `session.resume`, `session.close`, `session.delete`, `session.reconcile_uncertain`, `session.spawn`, `session.lookup`.

- 요청 프레임: `{type:"broker_request", id, operation, input, idempotencyKey?}`. [O] `client.ts:454-460,533-541`. 응답 프레임 이름·형태는 확인 못 했다. [U]
- `session.list`
  - 입력: `{cwd?: string, limit?: number, cursor?: string, resolveSessionId?: string, scope?: ScopeRequestV1}`. `cursor`는 `resolveSessionId`와 함께 쓸 수 없고, `scope`는 `cwd`·`resolveSessionId`와 함께 쓸 수 없다. [O] `S/sdk/broker/broker.ts:884-904`
  - 결과: `{indexSeq, sessions:[…], warnings, scope?, observedAt?, continuationCursor?}`. 각 session은 `IndexedSession`에서 `lifecycleRequestId`와 `abortCapability`를 뺀 것에 `endpointIncarnation?`, `spawnedBy?`가 붙는다. [O] `broker.ts:5373-5401`
  - `IndexedSession` 주요 키: `sessionId, locator, endpointGeneration, pid, live, indexSeq, activity?, terminal, ambiguous, lastHeartbeatAt?`. [O] `S/sdk/broker/session-index.ts:183-214`
  - 임시(`ephemeral`) 세션은 목록에서 제외. [O] `broker.ts:5366-5367`
- `session.create` 입력
  - 정규화되는 키: `sessionId`(별칭 `id`), `cwd`(별칭 `path`, `target.path`), `stateRoot`(없어도 `cwd/.gjc/state`로 고정), `target`. `directoryMigration`은 클라이언트가 못 보낸다. [O] `broker.ts:866-955`
  - 모델 프로필 오류 코드 `unknown_model_profile`, `model_profile_registry_error`가 있다. [O] `operation-registry.ts:397-402`
  - 나머지 필드는 U.

---

## 2. 조회 표 (Q01~Q34, `sdk/host/query/handlers.ts`)

- 요청: `{type:"query_request", id, query, input?, cursor?}`. `query`는 이름(`"models.list"`) 또는 번호(`"Q10"`) 모두 가능. [O] `handlers.ts:162-200` 및 `S/sdk/host/query/handlers.ts` 전반(summary)
- 응답: `{id, ok:true, page:{items, complete, revision, continuationCursor?, preview?}}` 또는 `{id, ok:false, error}`. [O] `handlers.ts:738-770`
- 스칼라 조회(비배열)는 `items`가 원소 1개짜리 배열이 된다. 페이지 목표 256 KiB, 응답 한도 1 MiB. [O] `handlers.ts:738-770`
- **예외: Q33은 `page`가 아니라 `{id, ok:true, result}`로 돌려준다.** [O] `handlers.ts:276-279`
- 번호는 Q28이 비어 있고 Q26에 흡수됐다. [O] `operation-registry.ts:195`
- 정의 줄: Q10 = `operation-registry.ts:163`, Q11 = 164, Q33 = 191, Q34 = 192, 전체 배열 153-193. [O]
- 채팅 어댑터(디스코드 포함) 정책: Q23~Q27, Q29~Q32는 `prohibited`, Q33도 `prohibited`. [O] `operation-registry.ts:362-377`

| Q | 이름 | 입력 | `items` 원소 주요 키 | 근거 | 표기 |
|---|---|---|---|---|---|
| Q01 | `transcript.list` | `{}`, `cursor`, `checkpointToken?` | 대화 항목(role, id, body/content) | `handlers.ts:132-160`, `session-runtime.ts:2604-2605` | 키 상세 U |
| Q02 | `transcript.body` | `{entryId}` | `{entryId, byteOffset, body, complete}` | `handlers.ts:~575-600`, `chunkRange` | O |
| Q03 | `context.get` | `{}` | `{usage, systemPrompt, isStreaming, steeringQueueDepth, followupQueueDepth}` — **세션이 바쁜지(`isStreaming`)와 대기열 깊이** | `session-runtime.ts:2364-2373,2606-2610` | O (`usage` 내부 U) |
| Q04 | `goal.list/get` | `{}` | 목표 상태 `{enabled, goal, mode?, reason?, message?}` | `session-runtime.ts:2580-2603` | O |
| Q05 | `todo.list` | `{}` | TodoPhase 배열 | `session-runtime.ts:2612-2613` | O |
| Q06 | `diff.list_files` | `{}` | `{id, path, body}` (git diff 파일 단위) | `session-runtime.ts:2614`, getDiff | O |
| Q07 | `diff.list_hunks` | `{fileId}` | 헝크 | `handlers.ts:139-141` | 상세 U |
| Q08 | `diff.read_hunk` | `{fileId, hunkId}` | 헝크 본문 | 같음 | 상세 U |
| Q09 | `usage.get` | `{}` | `sessionManager.getUsageStatistics()` = `{input, output, cacheRead, cacheWrite, premiumRequests, cost}` | `session-runtime.ts:2615`, `S/sdk/bus/index.ts:~1859-1868` | O |
| **Q10** | `models.list` / `models.current` | `{}` | `Q10Model` = `{provider, id, name, contextWindow, maxTokens, reasoning, thinking:{validLevels, minLevel?, maxLevel?, mode?, defaultLevel?, levels?}, current:boolean, currentThinkingLevel?}`. **현재 모델 = `current:true`인 원소, 현재 사고 수준 = 그 원소의 `currentThinkingLevel`.** 합성 프로필 행은 `provider:"gajae-code"`(SYNTHETIC_PROVIDER_ID), `reasoning:false`, `validLevels:["off"]` | `S/sdk/models.ts:32-42,98-160`, `session-runtime.ts:2616-2740` | O |
| **Q11** | `skill.list` / `skill.state` | `{}` | `{name, description}` | `S/modes/runtime-init.ts:174`, `session-runtime.ts` getSkillState | 스킬 "state" 항목의 추가 키 U |
| Q12 | `workflow.gates.list` | `{}` | 워크플로 게이트 | `handlers.ts:~147` | 상세 U |
| Q13 | `config.list` / `config.get` | `{}` 또는 키 | 비밀이 아닌 설정 항목 | `runtime-init.ts:~175` | 상세 U |
| **Q14** | `session.metadata` | `{}` | `{sessionId, name, cwd, kind}` (`kind` 기본 `"main"`) | `session-runtime.ts:2374-2379` | O |
| Q15 | `session.stats` | `{}` | Q09와 같은 사용량 통계 | `session-runtime.ts:2615` 근처 | O |
| Q16 | `session.branch_candidates` | `{}` | `sessionManager.getTree()` | `runtime-init.ts:176` | 키 U |
| Q17 | `session.last_assistant` | `{}` | 마지막 어시스턴트 텍스트(없으면 null) | `session-runtime.ts:2380-2392` | O |
| Q18 | `runtime.capabilities` | `{}` | 기능 목록 | `session-runtime.ts:2739` | 키 U |
| Q19 | `auth.providers` | `{}` | 제공자 이름 목록(자격 증명 제외) | `session-runtime.ts:2743-2744` | O |
| Q20 | `tools.list` | `{}` | 도구 | `handlers.ts:~152` | 키 U |
| Q21 | `queue.messages.list` | `{}` | 큐 항목 `{id, text, mode, …}` | `S/session/agent-session.ts:19117-19124` | 일부 O |
| Q22 | `extensions.list` | `{}` | 확장 경로 | `runtime-init.ts:177` | O |
| Q23 | `resource.body` | `{resourceKind, resourceId, itemId?, field?, revision, byteOffset}` | `{…, byteOffset, body, complete}` | `handlers.ts:~668-700` | O |
| Q24 | `artifact.read` | `{artifactId, offset?, length?}` | 결과는 `page`가 아니라 `result:{artifactId, offset, bytes(base64), complete}` | `handlers.ts:~722-740` | O |
| Q25 | `runtime.jobs.list` | `{}` | 비동기 작업 스냅샷 | `runtime-init.ts:~190` | 키 U |
| Q26 | `turn.result` (별칭 `turn.prompt_status`, `skill.invoke_status`) | `{kind:"prompt"|"skill"}` + 선택자 정확히 하나(`clientRef` 또는 `commandId`+`turnId`). 커서 불가 | `result`: 제출된 턴의 최종 결과(16 KiB 이하) | `handlers.ts:~605-640,~680-740` | 결과 키 U |
| Q27 | `models.profiles.list` | 필드 없음(있으면 `invalid_request`) | `{id, …, available}` 프로필 카탈로그 | `session-runtime.ts:2617-2634` | 일부 O |
| (Q28) | 없음(Q26에 흡수) | | | `operation-registry.ts:195` | O |
| Q29 | `providers.list` / `providers.active` | `{}` | `{provider, connectionKind}` | `S/sdk/providers.ts:3-6` | O |
| Q30 | `session.checkpoint` | `{}` 또는 `checkpointToken` | `result:{checkpointToken, checkpoint, revisionId, issuedAt, expiresAt}` | `handlers.ts:~490-545` | O |
| Q31 | `turn.steer_status` | `{commandId, turnId}`(함께) 또는 `{clientRef}`; 커서 불가 | 스티어 수락 상태 | `handlers.ts:844-868` | 결과 키 U |
| Q32 | `session.progress` | `{}` | `gjc.project_progress.v1` 스냅샷 | `runtime-init.ts:~192-194` | 키 U |
| **Q33** | `permission.requests.list` | `{}`만(커서 불가) | `result:{sessionId, enabled, requests:[{id, sessionId, toolCall:{toolCallId, toolName, title, kind?, status?, rawInput?, content?, locations?}, options:[{optionId, name, kind:"allow_once"|"allow_always"|"reject_once"|"reject_always"}], expiresAt}]}` | `handlers.ts:276-279`, `external-permissions.ts:29-45,~255-262` | O |
| **Q34** | `ask.requests.list` | `{}`만(그 외 `invalid_input`: `ask.requests.list accepts only empty input.`) | `PendingAskRequest` = `{questionId, id, sessionId, question, options:string[], interaction:"selector"|"custom_editor"|"clarification_editor", editor?:{title, prefill}, controls:[{id, enabled,…}], recommendedIndex?, multi?, selectedOptions?, timeoutMs?, transitionCount?, answerSchema}` | `handlers.ts:291-294`, `S/tools/pending-asks.ts:12-17`, `S/tools/index.ts:93-115`, `session-runtime.ts:2740` | O |

#### 요청하신 항목 요약

- **현재 모델 / 사고 수준**: Q10에서 `current:true`인 행. `currentThinkingLevel`은 `current`인 행에만 붙는다. [O] `S/sdk/models.ts:119-135`
- **세션 상태(바쁨/유휴)**: Q03의 `isStreaming`. 전용 "state" 조회는 찾지 못했다. [O/U] `session-runtime.ts:2364-2373`
- **사용 가능한 모델**: Q10 전체 행. 인증된 프로필만 합성 행으로 나온다(`gajae-code/<profile>`). [O] `S/sdk/models.ts:~145-180`
- **스킬 목록**: Q11.
- **세션 목록**: 조회(Q)가 아니라 **글로벌 `session.list`**. [O] 위 1.4 참조
- **대기 중 ask**: Q34. 답변은 `ask.answer {id, answer:{kind:"value", value}}`. [O]
- **권한 요청**: Q33 + `permission.respond`. 이를 쓰려면 먼저 `permission.channel.set {enabled:true}`가 필요하다(켜면 `permission_mode`가 `prompt`로 설정됨). [O] `external-permissions.ts:~216-245`

---

## 3. TUI 슬래시 명령 → SDK 대응표

정의 줄은 `S/slash-commands/builtin-registry.ts` 기준이다.

| TUI 명령 | 정의 줄 | TUI 동작 | 대응 control / query | 비고 | 표기 |
|---|---|---|---|---|---|
| `/model` (별칭 `/models`) | 1167 | 선택기 UI 열기(ACP 텍스트 모드는 현재 선택 표시) | **조회 Q10 → 제어 `model.set {id, thinkingLevel?}`**; 프로필은 `model.profile.set {id}`; 순환은 `model.cycle` | 선택자는 `provider/modelId` | O |
| `/effort` | 1342 | 선택기 UI 또는 `handleEffortCommand` | **`thinking.set {level}`**, `thinking.cycle`; 유효 수준은 Q10의 `thinking.validLevels` | 레벨: inherit/off/minimal/low/medium/high/xhigh/max | O |
| `/resume` | 2438 | `showSessionSelector()` → `session.switchSession(path)` | 세션 호스트 control **없음**. 브로커 글로벌 `session.list` → `session.resume` | 1.4 | O |
| `/retry` | 2482 | `session.retry()` | **`retry.last`** (+ `retry.now`, `retry.abort`) | | O |
| `/exit` (`/quit`) | 2648 | `shutdownHandlerTui` → `shutdown()` | 세션 호스트 control **없음**. 브로커 글로벌 `session.close` | | O |
| `/new` | 2306 | `session.newSession()` | 세션 호스트 control **없음**. 브로커 글로벌 `session.create` | `/clear`(2290) ↔ `context.clear` | O |
| `/clear` | 2290 | `session.clearContext()` | `context.clear` (`confirm:true`) | | O |
| `/skills` | — | `S/slash-commands/builtin-registry.ts`에 같은 이름의 TUI 내장 명령이 **없다**. `skills`는 별도 CLI 서브커맨드 `S/cli-main.ts:45`일 뿐이다. | **조회 Q11** (스킬 목록) | 디스코드 쪽 `/skills`는 Q11 호출로 자체 구현해야 한다 | 부재 O |
| `/skill:<name> [args]` | 입력 처리 `S/modes/controllers/input-controller.ts:1113-1119,1680` | `#invokeSkillCommand` → `session.invokeSkill` | **`skill.invoke {name, args?}`** 또는 `turn.prompt {text:"/skill:<name> args"}` — 후자는 `resolvePromptSkillInvocation`이 처리하나 **이미지가 있으면 적용되지 않는다** | `S/session/agent-session.ts:16438-16443,16485` | O |
| `/compact [지침]` | 2323 | `session.compact(instructions)` | `compaction.run` — **지침 입력 필드 없음**(`runCompaction`이 인자 없이 `ctx.compact()`) | 지침을 붙이려면 `turn.prompt "/compact …"`가 되는지는 확인 못 함 | 필드 부재 O / 프롬프트 경로 U |
| `/plan` | — | 슬래시 내장 명령으로는 찾지 못함. 키 바인딩 `app.plan.toggle` → `planModeController.handleCommand()` (`input-controller.ts:854-855`) | **`mode.plan.set {on}`** | | 정의 U / 대응 O |
| `/goal` | 1139 | 하위: `set <objective>`, `show`, `pause`, `resume`, `drop` | **`mode.goal.operate {op, objective?}`** + 조회 Q04 | `op` 허용 문자열은 확인 못 함 | op 집합 U |
| `/btw <질문>` | 2456 | 임시 곁대화 패널 | **`btw.ask`** (C60) | 입력 필드 U | O/U |
| `/btw-handoff` | 2467 | 곁대화를 메인으로 전달 | 없음 | | O |
| `/status` | — | 이름이 `status`인 내장 명령은 없다. `status`는 `/notify`(912), `/fast`(1372), `/routing`(1455), `/mcp`(1883)의 하위 명령 | 없음(필요하면 Q03·Q10·Q14를 조합) | | 부재 O |
| `/context` | 1721 | 컨텍스트 사용량 | Q03 `usage` | | O |
| `/usage` | 1758 | 사용량·한도 | Q09 | | O |
| `/session`, `/sessions` | 1584, 2447 | 세션 정보 / 목록 대시보드 | Q14 / 글로벌 `session.list` | | O |
| `/rename [title]` | 2577 | 세션 이름 변경 | `session.rename {name}` | | O |
| `/move <path>` | 2606 | 세션 작업 디렉터리 이동 | `session.cwd.move {path}` | | O |
| `/export [path]` | 1523 | HTML 내보내기 | `session.export_html {path?}` | | O |
| `/tools` | 1860 | 도구 목록 | Q20 | | O |
| `/jobs` | 1671 | 백그라운드 작업 | Q25 | | O |
| `/fast` | 1365 | 서비스 티어 토글 | `service_tier.set {tier}` | | I |
| `/handoff` | 2357 | 핸드오프 후 새 세션 | 세션 호스트 control 없음(`session.handoff` C34는 호스트에서 `operation_prohibited`) | | O |
| `/fork`, `/tree` | 2029, 2021 | 이전 프롬프트에서 새 세션 / 가지 이동 | `session.fork`·`session.branch`는 호스트에서 금지, 글로벌 `session.fork`(G04) | | O |

참고: 사용자가 `/command`를 `turn.prompt`의 `text`로 보내면 일반 프롬프트 경로(`AgentSession.prompt`)가 스킬 → 확장 명령 → 커스텀 명령 → 파일 기반 슬래시 명령 순으로 풀어본다. **TUI 내장 명령(`/model` 등)은 이 경로에서 실행되지 않는다**(내장 명령은 TUI 입력 컨트롤러·ACP 쪽 디스패처가 처리). [O] `S/session/agent-session.ts:16483-16520`, `S/slash-commands/acp-builtins.ts:41-63`

---

## 4. 기능 대응이 가장 가까운 기존 경로: 텔레그램 `control_command`

TS 텔레그램 데몬은 별도의 "결정론적 제어 명령" 프레임으로 `/model`, `/reasoning`, `/usage`, `/context`, `/compact`를 구현했다. 디스코드 애드온이 모델·추론 수준을 다룰 때 참고할 가장 가까운 선례다.

- 파서: `S/sdk/bus/config-commands.ts:68-124` [O]. `TelegramControlCommand` = `{name:"reasoning", action:"cycle|status|set|show|hide", level?, global?}` | `{name:"usage"}` | `{name:"context"}` | `{name:"compact", instructions?}` | `{name:"model", action:"list|set", selector?}`.
- 송신: `{"type":"control_command","sessionId":...,"requestId":"tg:<updateId>","updateId":...,"threadId":...,"command":{...}}`. [O] `S/sdk/bus/telegram-daemon.ts:12716-12728`
- 프레임 정의: `R/protocol.rs:1078-1095` — `session_id`, `token`(세션 토큰), `request_id`, `update_id?`, `thread_id?`, `command`. [O] 라우터가 `control_command`를 토큰 인증 프레임으로 취급. [O] `S/sdk/router/session-router.ts:457-466`
- 응답 `control_command_result{sessionId, requestId, updateId?, status:"ok"|"error"|"unavailable", message, modelChoices?:[{selector, label}]}`. [O] `R/protocol.rs:1121-1135`
- 실행: `executeNotificationControlCommand` (`S/sdk/bus/index.ts:~2029-2118`). `/model` 목록은 `modelRegistry.getAvailable()`을 `provider/id`로 정렬해 **최대 40개**. [O] `index.ts:~2000-2013`(`TELEGRAM_MODEL_CHOICE_LIMIT = 40`)
- 이 경로는 `model.set`이 아니라 `api.setModelTemporaryForControl(model, expectedSessionId)`를 쓴다(세션 한정 임시 변경). `thinking.set`은 `setThinkingLevelForControl(level, global)`로 `--global` 옵션이 있으나, SDK `thinking.set`은 항상 `global=false`다. [O] `index.ts:~2029-2075`, `session-runtime.ts:5027`
- 라우터는 이 프레임을 `token`이 없으면 조용히 버린다. [O] `S/sdk/router/session-router.ts:453-466`

---

## 5. 원본 디스코드 데몬 동작 (`S/sdk/bus/discord-daemon.ts`, `discord-live-provider.ts`, `discord-provider.ts`)

### 5.1 한눈에

| 항목 | 내용 | 근거 | 표기 |
|---|---|---|---|
| 등록된 슬래시 명령 | **없음.** `applicationCommands`/`/applications/.../commands` 등록 코드를 찾지 못했다. 사용하는 REST 경로는 채널·스레드·메시지·인터랙션 콜백뿐 | `discord-live-provider.ts` 전체 검색(REST 경로 139,152,171,221,250,259,266,273,291,314,531), `discord-daemon.ts` 검색 | **부재 O** |
| 명령 입력 방식 | 스레드 안의 **텍스트 메시지** `/sdk control|query|global <operation> <JSON객체>` | `S/sdk/bus/chat-daemon-runtime.ts:868`, `discord-daemon.ts:778` | O |
| 게이트웨이 인텐트 | `1 + 512 + 32768` = GUILDS + GUILD_MESSAGES + MESSAGE_CONTENT | `discord-live-provider.ts:12` | O |
| 수신 이벤트 | `MESSAGE_CREATE`, `INTERACTION_CREATE`만 처리 | `discord-live-provider.ts:710,735` | O |
| 임베드 | **사용 안 함.** 전송 본문에 `embeds` 없음 | `discord-live-provider.ts:221-247` | 부재 O |
| 버튼 | **사용 안 함.** 컴포넌트 타입 1(액션 행) + 타입 3(문자열 셀렉트)만 | `discord-provider.ts:23-34`, `discord-daemon.ts:2786-2810` | O |
| 셀렉트 메뉴 | ask 질문에만 붙음 | 아래 5.3 | O |
| 인터랙션 응답 | `POST /interactions/{id}/{token}/callback` 본문 `{"type":6}`(DEFERRED_UPDATE_MESSAGE) 하나뿐 | `discord-live-provider.ts:247-256` | O |
| DM | **무시된다.** `MESSAGE_CREATE`는 `guild_id`와 `parent_id`가 있어야 이벤트가 만들어진다 | `discord-live-provider.ts:710-733` | O |
| 서버 채널 | 설정된 부모 채널에 "스타터 메시지"를 올리고 그 메시지에서 **스레드를 만들어** 세션 1개 = 스레드 1개로 매핑. 스레드 이름·`auto_archive_duration:1440` | `discord-live-provider.ts:127-151`, `discord-daemon.ts` `#byThread` | O |
| 허용 사용자 | 알림 설정 파일의 actor 허용 목록에 있는 `authorId`만 처리. 봇 자신·다른 봇 무시 | `discord-daemon.ts:39-60,718-722,809-818` | O |
| 스트리밍 편집 | **디스코드에는 없다.** 메시지 전송은 `POST /channels/{thread}/messages`뿐이고 메시지 `PATCH`/편집 호출이 없다(`PATCH`는 스레드 보관/해제 `:259-270`만). 알림을 일회성 새 메시지로 게시 | `discord-live-provider.ts:221-247,259-270` | 부재 O |
| (참고) 텔레그램 편집 | `editMessageText`로 라이브 메시지를 제자리 편집. 플러시 간격 1000 ms(`RATE_LIMIT_FLUSH_INTERVAL_MS`), 타이핑 갱신 4000 ms | `telegram-daemon.ts:362,403,9514` | O |
| 메시지 멱등성 | 모든 게시에 `nonce` + `enforce_nonce:true`(효과 ID의 SHA-256 앞 21자 `gjc-…`). 재시도는 `findMessageByNonce`로 조정 | `discord-daemon.ts:2263-2330,2820-2824`, `discord-live-provider.ts:225` | O |
| 멘션 차단 | `allowed_mentions:{parse:[]}`는 `chat-adapters.ts`의 어댑터 payload에만 있고, 실제 `postMessage` 본문에는 실리지 않는다 | `S/sdk/bus/chat-adapters.ts:95`, `discord-live-provider.ts:221-247` | O |
| 2000자 제한 대응 | 분할·잘라내기 로직은 찾지 못했다 | — | U |

### 5.2 명령 결과 표시 방식

- 스레드에서 `/sdk …`가 오면 `onCommand` → `#runChatCommandBody`가 `authorizeChatOperation`(레지스트리 정책 + 비밀 필드 검사 + `validateAdapterControl`)을 거쳐 세션에 `control_request`/`query_request`를 보낸다. [O] `S/sdk/bus/chat-command-policy.ts:68-98`, `chat-daemon-runtime.ts:868-912`
- `global`은 `session.list`만 허용하고 나머지는 `ChatDeliveryError("pre_send")`. [O] `chat-daemon-runtime.ts:928`
- 결과는 `projectChatCommandOutcome`을 거쳐 `{"ok":true,"result":{"operation":"<name>","status":"completed"}}` 또는 `{"ok":false,"error":{"code":"<code>","message":"Command could not be completed."}}` 문자열로만 스레드에 올라간다. 본문 조회(`transcript.body`, `context.get`, `diff.read_hunk`, `session.last_assistant`, `resource.body`, `artifact.read`)는 `{"status":"content_withheld"}`. [O] `chat-command-policy.ts:99-125`, `chat-daemon-runtime.ts:~950-960`
- 따라서 **원본 디스코드 데몬을 그대로 모방하면 Q10·Q11 결과를 사용자에게 보여줄 수 없다.** 애드온은 응답 `page.items`를 직접 읽어 렌더링해야 한다. [I]

### 5.3 ask 표시와 응답

- 알림 파이프라인: 세션 프레임 `action_needed{id, kind, question?, options?, summary?}`를 받아 `#notificationEvent`로 변환. [O] `chat-daemon-runtime.ts:~963-990`
- 본문 텍스트(`actionText`): 
  - `kind==="idle"`: `Agent idle` (+ 줄바꿈 + 요약 ≤1200자)
  - 그 외: `Question: <질문 ≤1200자>`, 옵션이 있으면 줄마다 `**<번호>.** <옵션 ≤180자>`, 없으면 `Reply with text.`
  - 근거 `S/sdk/bus/chat-adapters.ts:33-52`. [O]
- 옵션이 있으면 컴포넌트를 붙인다(와이어 JSON, `postMessage` 변환 후): [O] `discord-live-provider.ts:221-247`, `discord-daemon.ts:2786-2810`

```json
{
  "content": "Question: ...\n**1.** A\n**2.** B",
  "nonce": "gjc-<21hex>",
  "enforce_nonce": true,
  "components": [
    {"type": 1, "components": [
      {"type": 3,
       "custom_id": "gjc:<generation>:<actionId>:<uuid>",
       "placeholder": "Choose an option",
       "min_values": 1, "max_values": 1,
       "options": [{"label": "<옵션 ≤100자 또는 'Option N'>", "value": "0"}]}
    ]}
  ]
}
```

  - 옵션은 최대 25개로 잘린다(`options.slice(0, 25)`). `value`는 **0부터의 인덱스 문자열**. [O]
  - `custom_id` 형식은 정규식 `^gjc:(\d+):([^:]+):([0-9a-f-]{36})$`. [O] `discord-daemon.ts:2763-2770`
  - 옵션이 없는 ask(자유 입력)는 컴포넌트 없이 텍스트만 올라간다. [O] `discord-daemon.ts:503-511`
- 선택 시: `INTERACTION_CREATE`의 `data.custom_id`, `data.values[0]`를 읽어 → `deferInteraction`(type 6) → 정수 인덱스로 변환(`componentAnswer`) → `{type:"reply", id:<actionId>, answer:<인덱스>}` 프레임을 세션에 보낸다. 같은 actionNonce는 한 번만 처리하고 세대(generation)가 다르면 거부한다. [O] `discord-daemon.ts:777-780,1000-1010,1090-1106,2812-2818`
  - 이 `reply`는 `control_request ask.answer`와는 **다른 레거시 프레임**이며 토큰 인증 프레임 목록(`user_message`, `reply`, …)에 있다. [O] `S/sdk/router/session-router.ts:457-466`, `chat-daemon-runtime.ts:606`
- **일반 텍스트 응답은 디스코드에서 ask 답변이 되지 않는다.** `/sdk ` 접두사가 없고 컴포넌트 라우트가 없는 메시지는 `invalid`로 거부된다. 반면 텔레그램은 일반 텍스트를 보류 중인 ask의 답으로 보낸다. [O] `discord-daemon.ts:777-780`, `telegram-daemon.ts:12725-12739`
- 애드온이 새로 구현한다면 Q34(`ask.requests.list`)와 `ask.answer`가 더 안전한 정식 경로다. 정식 경로에서는 `answer:{kind:"value", value:"<옵션 문자열 그대로>"}`이며 **인덱스가 아니라 문자열**이다. [O] `S/tools/pending-asks.ts:70-95`

### 5.4 텔레그램 데몬과의 공유 계층 (5줄 이내)

1. 공유: `S/sdk/bus/chat-daemon-runtime.ts`(디스코드·슬랙 공용 런타임, `/sdk` 파서, `ChatTransport`), `chat-command-policy.ts`(레지스트리 기반 허용/차단), `chat-adapters.ts`(디스코드·슬랙 텍스트 렌더), `engine.ts`(`NotificationEvent`·redact), `S/sdk/router/session-router.ts`(세션 부착·토큰 프레임). [O]
2. 텔레그램은 자체 `telegram-daemon.ts`(약 13,000줄)를 쓰며 `control_command` 프레임과 인라인 키보드, 메시지 편집이라는 더 풍부한 경로를 갖는다. [O]
3. `ChatTransport`는 `telegram|discord|slack` 타입이지만 텔레그램이 같은 `/sdk` 경로를 실제로 쓰는지는 확인 못 했다. [U]

---

## 6. Rust 애드온 `gjc-discord`용 요청 JSON 예시

공통 가정(확인 못 한 부분은 [U])
- 세션 WS에 붙은 뒤 `hello`를 보내고, 요청마다 `id`(UUID)를 넣는다. 연결·토큰 절차 [U].
- 응답은 `{"type":"control_response","id":...,"ok":...,...}` / `{"type":"query_response",...}`. (오류 형태는 [O] `session-runtime.ts` quiescingFrame, 성공 응답의 `type` 이름은 [I])
- 각 줄은 한 줄 JSON이다.

### `/model`

- 목록(현재 모델 포함):
  `{"type":"query_request","id":"q-1","query":"models.list","input":{}}`
  - 응답 `page.items[]`에서 `current:true`가 현재 모델. 선택지는 `provider/id`로 만든다. 합성 프로필 행(`provider:"gajae-code"`)도 섞여 있다. 
- 변경:
  `{"type":"control_request","id":"c-1","operation":"model.set","input":{"id":"anthropic/claude-sonnet-4","thinkingLevel":"high"},"idempotencyKey":"<uuid>"}` — 모델 id 예시는 가짜이며 실제 값은 Q10에서 읽는다. `thinkingLevel`은 생략 가능.
- 프로필: `{"type":"control_request","id":"c-2","operation":"model.profile.set","input":{"id":"<프로필명>"}}`

### `/effort`

- 현재 수준: 위 `models.list`의 `current` 행 `currentThinkingLevel`.
- 변경: `{"type":"control_request","id":"c-3","operation":"thinking.set","input":{"level":"high"}}` — 유효값은 해당 모델 `thinking.validLevels`.
- 순환: `{"type":"control_request","id":"c-4","operation":"thinking.cycle","input":{}}`

### `/skills`

`{"type":"query_request","id":"q-2","query":"skill.list","input":{}}` — `page.items[]`는 `{name, description}`. 번호 `"Q11"`도 가능. [O]

### `/skill:<name>`

`{"type":"control_request","id":"c-5","operation":"skill.invoke","input":{"name":"ralplan","args":"작업 설명","clientRef":"dc:<message_id>"},"idempotencyKey":"<uuid>"}`

- `args`는 문자열이어야 한다. 결과 `{accepted:true, commandId, turnId, clientRef?, name, path, ...}`.
- 최종 결과는 `{"type":"query_request","id":"q-3","query":"turn.result","input":{"kind":"skill","clientRef":"dc:<message_id>"}}`로 확인한다. 
- 대안(이미지 없을 때): `{"type":"control_request","id":"c-6","operation":"turn.prompt","input":{"text":"/skill:ralplan 작업 설명","clientRef":"dc:<id>"}}`

### `/retry`

`{"type":"control_request","id":"c-7","operation":"retry.last","input":{},"idempotencyKey":"<uuid>"}`

- 오류 `nothing_to_retry`면 "다시 시도할 턴이 없습니다"로 표시.
- 재시도 백오프 대기 중이면 `retry.now`, 중단은 `retry.abort`.

### `/new`

- **세션 호스트로는 대응 없음:** `session.new`는 호스트에서 `operation_prohibited`. [O]
- 브로커에 새 세션 생성을 요청하는 방식은 가능하나 입력 스키마를 전부 확인하지 못했다. 최소 형태(추론):
  `{"type":"broker_request","id":"b-1","operation":"session.create","input":{"cwd":"/abs/path"},"idempotencyKey":"<uuid>"}` [I/U]
  - 같은 프로세스의 TUI `/new`와 같은 동작은 아니며 **새 엔드포인트에 새로 붙어야 한다.**
- 대화만 비우기: `{"type":"control_request","id":"c-8","operation":"context.clear","input":{},"confirm":true}`

### `/resume`

- 목록: `{"type":"broker_request","id":"b-2","operation":"session.list","input":{"cwd":"/abs/path","limit":25}}`
- 이어하기: `{"type":"broker_request","id":"b-3","operation":"session.resume","input":{"sessionId":"<id>","cwd":"/abs/path"},"idempotencyKey":"<uuid>"}` [I/U — 필드 구성 추정]
- 세션 호스트 `control_request session.resume`은 `operation_prohibited`. [O]

### `/exit`

- **세션 호스트로는 대응 없음**(`session.close`는 브로커 용량 토큰 필요). [O]
- 브로커: `{"type":"broker_request","id":"b-4","operation":"session.close","input":{"sessionId":"<id>"},"idempotencyKey":"<uuid>"}` [I/U]
- 현재 턴만 멈추려면 `{"type":"control_request","id":"c-9","operation":"turn.abort","input":{}}`. 터미널 모드(`{"mode":"terminal"}`)는 비어 있지 않은 `idempotencyKey`가 필수. [O] `dispatch.ts:575-590`

---

## 7. 확인하지 못한 것 (unknown)

- WS 접속 절차(엔드포인트 발견, 토큰 부여 위치, `hello` 응답 형태, 성공 응답 프레임의 `type` 문자열). `S/sdk/transport/auth-preface.ts` 등은 읽지 않았다.
- 브로커 `session.create/resume/close/fork`의 완전한 입력·결과 스키마와 `broker_response` 프레임 형태.
- `model.cycle`, `model.profile.set`, `mode.plan.set`, `turn.follow_up`의 실제 직렬화 결과(컨텍스트 래퍼가 객체를 어떻게 돌려주는지).
- `thinking.set`에 잘못된 레벨을 줄 때의 오류 코드.
- `mode.goal.operate`의 `op` 허용값, `btw.ask` 입력 필드.
- Q01, Q07, Q08, Q12, Q13, Q16, Q18, Q20, Q25, Q26, Q31, Q32의 `items` 세부 키.
- 디스코드 2000자 제한 처리, 실제 게이트웨이 재연결 상세.
- 레지스트리 정책이 Rust 직결 클라이언트에 적용되는지(적용 코드는 TS 어댑터에만 보임).
