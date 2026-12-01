# JS/TS 확장 런타임 설계 (2026-11-30)

근거: `mvp.md`의 "B 틈: JS/TS 확장 런타임 없음". 원본은 `upstream/packages/coding-agent/src/extensibility/extensions/`(loader·runner·wrapper·types).

## 방식

- gjcn은 JS를 직접 돌리지 않는다. 확장 모듈이 하나 이상 발견될 때만 외부 `bun`을 자식 프로세스(확장 호스트)로 띄운다. 확장이 없으면 아무것도 띄우지 않는다(A축 "Bun 불필요"는 확장 없는 설치에서 그대로 성립).
- 확장이 `bun:sqlite`·node 내장 모듈·TS를 쓰므로 node나 내장 엔진(QuickJS)이 아니라 bun이어야 한다.
- bun 찾기: `GJC_EXTENSION_RUNTIME`(실행 파일 경로) → `PATH`의 `bun` → `~/.bun/bin/bun`. 없으면 확장마다 원본 로드 오류와 같은 자리에 "bun not found" 오류를 남기고 확장 없이 계속한다.
- 호스트 스크립트는 gjcn 실행 파일에 넣는다(`include_str!`). zod 4.4.3(원본 루트 `package.json` 고정판)을 묶은 단일 ESM 번들이다. 번들은 저장소에 커밋한 생성물이고, 만드는 스크립트를 같이 둔다. 실행할 때 `<agentDir>/cache/`에 내용 해시 이름으로 한 번 쓴다.
- Rust와 호스트는 stdin/stdout JSON 줄로 말한다. 호스트 stderr는 gjcn 로그로 간다.

## 프로토콜(줄마다 JSON 하나)

- Rust→호스트: `load{paths, cwd}` · `event{id, name, event, ctx}` · `tool{id, name, toolCallId, params, ctx}` · `abort{id}` · `state{idle}` · `shutdown`.
- 호스트→Rust: `loaded{extensions:[{path, tools:[{name,label,description,parameters}], events:[…], errors}]}` · `result{id, value}` · `error{id, message}` · `update{id, partial}` · `send_message{message, options}` · `unsupported{api}`.
- `ctx`는 Rust가 사건마다 값으로 만든다: `cwd`·`hasUI`·`sessionId`(호스트가 `sessionManager.getSessionId()`로 감싼다)·`sessionMetadata{kind,taskDepth}`·`model`. `isIdle()`은 동기 함수라 호스트가 `state{idle}`로 받은 마지막 값을 돌려준다.

## 1단(이번 범위)

- 발견: 원본 `discoverAndLoadExtensions`와 같은 규칙. 사용자 범위 `<agentDir>/extensions`(직접 `*.ts|*.js`, 하위 폴더 `index.ts|index.js`, `package.json`의 `gjc|pi.extensions`), 설정의 `extensions` 경로, `disabledExtensions`의 `extension-module:<이름>`. 프로젝트 범위 모듈은 원본처럼 싣지 않는다.
- API: `registerTool`(zod 매개변수 → 원본 `ai/src/utils/schema/wire.ts`와 같은 JSON Schema), `on`, `zod`. 나머지 API(`registerCommand`·`registerShortcut`·`registerFlag`·`registerMessageRenderer`·`sendUserMessage`·`appendEntry` 등)는 부르면 "not supported yet"를 한 번 남긴다.
- 사건: `session_start`·`session_switch`·`session_shutdown`·`before_agent_start`(systemPrompt 바꾸기)·`agent_start`·`agent_end`·`message_start`·`tool_call`(막기).
- 도구 실행: `execute(toolCallId, params, signal, onUpdate, ctx)`. 중단은 `abort`로 호스트의 AbortController를 끊는다. 결과 `{content, details, isError}`는 원본 `RegisteredToolAdapter`대로 바꾼다.
- 경로: print·대화형 TUI·`--mode host`. 원본이 확장을 싣는 다른 세션(하위 에이전트 등)도 같은 규칙을 따른다.

## 2단(뒤)

`sendMessage`(triggerTurn·deliverAs), `tool_result` 수정, `input`, 명령 등록. remote-task의 자동 깨움(Watcher)이 `sendMessage`와 `isIdle`을 쓴다.

2단 구현(2026-11-30):
- `sendMessage(followUp, triggerTurn)`: 세션 JobHub 알림(`Notice`, cron·monitor와 같은 길)으로 넣는다. 실행 중이면 턴 끝 follow-up, 쉴 때는 `opens_prompt` 알림이라 새 프롬프트 턴(휘발 컨텍스트·`before_agent_start`)이 열린다. 대화형은 보이는 custom 메시지를 `CustomMessageComponent`로 바로 그린다.
- `input` 이미지(2026-11-30): 처리기가 글과 함께 돌려준 `images`는 다음 처리기의 `event.images`가 되고(원본 `result.images ?? currentEvent.images`), 대화형 제출의 프롬프트·줄 세운 메시지에 실린다. 이미지가 붙은 확장 명령은 원본 `#tryExecuteExtensionCommand`처럼 "Local slash commands do not accept image attachments."로 거절하고, 압축 중이면 "Compaction in progress. Retry after it completes to send images." 상태를 띄운다. 이미지 붙은 사용자 메시지는 원본 `withUnreferencedImageMarkers`대로 `[image: <mime>]` 표지를 단다(실시간·세션에서 다시 그리기). 이 실행기에는 입력창 이미지 붙여넣기가 없어 `event.images`는 늘 없다(원본도 붙인 이미지가 없으면 undefined).
- SDK 호스트(`--mode host`)의 `turn.prompt`: 원본은 `/명령`이 확장 명령이어도 실행하지 않고 글 그대로 모델에 보낸다(실측, `host_probe.py --extcmd`). gjcn도 같다.
- `sendMessage`의 나머지 전달(2026-11-30, 원본 `sendCustomMessage`): `Extensions`의 `Outbox`가 받는다.
  - 실행 중 `steer`는 실행기의 steering 줄(`take_steers`)로 다음 턴 경계에 끼운다. 쉴 때 `steer`는 follow-up이라 장부 알림으로 새 턴을 연다.
  - 실행 중 `nextTurn`은 다음 프롬프트 앞에 싣는다(`take_next_turn`, 원본 `#pendingNextTurnMessages`). `triggerTurn`이 있으면 실행이 끝난 뒤 그것들로 새 프롬프트 턴을 열고(print 루프·대화형 `run_session`), 그 앞 실행의 `agent_end`는 원본 `suppressPredecessorAgentEnd`처럼 확장·포트 어디에도 내지 않는다.
  - 쉴 때 `triggerTurn`이 없으면(`followUp`·`nextTurn`·없음) 턴 없이 맥락과 세션(`custom_message`)에 덧붙인다(`take_appends`, 다음 실행 앞이나 대화형 쉼 루프).
  - 대화형은 쉴 때 `display` 메시지를 받으면 원본 `#applyCustomMessageDisplay`처럼 대화 영역을 세션으로 다시 짓는다.
  - 호스트는 쉴 때 받은 명령을 앞서 받은 관찰 사건(`agent_end` 등)이 끝난 뒤 돌린다(원본 `prompt()`는 그 처리기를 마치고 돌아온다).
  - 대화형 도구 상자 제목은 확장 도구의 `label`이다(원본 `tool?.label ?? toolName`).
  - 검증: `extension_probe.py send_modes`(print), `extension_tui_probe.py send`(대화형, 보이는 화면만 견주고 분이 바뀌어 다시 실린 시각 컨텍스트는 뺀다). print에서 쉴 때의 steer·triggerTurn은 원본이 다음 명령과 겨루다 AgentBusyError로 죽어 대화형에서만 본다.
- `tool_result`: 루프의 결과 후 훅(`AfterToolCallContext.executed`·`thrown`)에 걸어 실행된 호출에만 보낸다. TTSR 결과 후 훅보다 앞이다(원본: 래퍼 안의 `tool_result` 다음 루프의 `afterToolCall`). 규칙은 원본 `ExtensionToolWrapper.execute`를 따른다.
- `input`: 대화형 제출에서 내장 명령보다 먼저 보낸다. 답은 배경 스레드가 받고 `drain_actions`가 다음 틱에 이어 간다(뒤 입력 동작은 그동안 미룬다).
- 처리기 시한: 관찰 사건·`before_agent_start`·`tool_result`·`input`은 30초(원본 `EXTENSION_HANDLER_TIMEOUT_MS`), `tool_call`은 없음.

## 3단 구현(2026-11-30)

- `registerCommand`: 호스트가 load 보고에 명령 목록을 싣고, Rust→호스트 `command{id,command,args,ctx}`로 실행한다(나중에 실린 확장이 이긴다). 처리기가 던지면 `handler_error{path:"command:<이름>"}`.
- print: `/`로 시작하고 이미지가 없으며 스킬 한 번 부르기가 아닌 프롬프트가 확장 명령이면 턴 없이 실행한다. 마지막 프롬프트가 명령이면 원본처럼 "Turn completed without assistant text."로 끝난다.
- 대화형: 자동완성 차례는 내장 → 확장 명령 → 스킬 → 파일 명령. 내장 이름과 겹치면 `extension:<이름>` 별칭(원본 `getRegisteredCommands(reserved)`). 쉴 때는 사용자 메시지를 먼저 그린다(`startPendingSubmission`).
- UI 싱크(`UiEvent`): `ctx.ui.notify`(hasUI일 때만)·처리기 오류·미지원 API를 대화형은 상태줄·대화로, print·host는 stderr로 낸다.
- 남은 것: SDK host 경로의 확장 명령, 명령 ctx의 세션 메서드, `getArgumentCompletions`(→ `e9fc327`에서 들임).

## 4단 구현(2026-11-30)

- 명령 ctx(원본 `ExtensionCommandContextActions`, print `modes/runtime-init.ts`·대화형 `extension-ui-controller.ts`):
  - `newSession`·`branch`·`switchSession`은 원본처럼 `<session.new|session.branch|session.switch> is available only through the Broker lifecycle service.`(`code: operation_prohibited`)로 던진다.
  - `getContextUsage()`는 Rust가 명령 ctx에 실은 `contextUsage`(원본 `AgentSession.getContextUsage`와 같은 `Runtime::context_usage`)다. print는 명령 직전, 대화형은 상태줄을 고칠 때마다 갱신하고, 명령이 압축하면 압축 뒤 값으로 바뀐다.
  - `waitForIdle()`은 호스트의 쉼 상태(`state{idle}`)를 기다린다.
  - `compact(지시문|{onComplete,onError})`: 호스트→Rust `session_op{id,op:"compact",args}`, Rust→호스트 `op_result{id,value|error}`. print는 명령이 도는 동안 같은 자리에서 `Runtime::serve_extension_op`(원본 `runExtensionCompact` → `session.compact`)를 돌려 실패를 원본 문구(`Nothing to compact (session too small)`·`Already compacted`·`Compaction cancelled`)로 던진다. 대화형은 주 루프가 쉴 때 `/compact`와 같은 화면(원본 `executeCompaction`)으로 압축하고 실패는 대화 영역에 보이며 확장 쪽은 그대로 끝난다.
  - `navigateTree(targetId, {summarize})`는 `Runtime::navigate_tree`(원본 `session.navigateTree`)로 `{cancelled}`를 돌려준다. 대화형은 원본처럼 옮기기만 하고 대화 영역을 다시 그리지 않는다.
  - `reload()`는 원본 `reload` → `switchSession(지금 파일)`: `session_before_switch`(reason resume, signal 없음)가 취소하지 않으면 지금 파일로 `resume_session`한다. 메모리 세션(`--no-session`)은 원본처럼 아무것도 하지 않는다. 대화형은 대화 영역을 다시 짓고 `Reloaded session`을 보인다. 작업 폴더 나무 갱신 주기는 원본 `#cachedWorkspaceTreeAt`처럼 다시 연 뒤에도 이어진다(`/resume`도 같다). 대화형 `/resume`도 같은 `Runtime::switch_to_file`을 거쳐 `session_before_switch`가 취소하면 갈아타지 않는다.
- 트리 사건: `navigate_tree`가 `session_before_tree`({preparation: targetId·oldLeafId·commonAncestorId·entriesToSummarize·userWantsSummary}, signal)를 보낸다. `cancel`이면 옮기지 않고(`/tree`는 `Navigation cancelled`), 요약을 원할 때 돌려준 `summary`({summary, details})는 기본 요약 대신 `fromExtension: true` 가지 요약으로 적는다. 옮긴 뒤 `session_tree`({newLeafId, oldLeafId, summaryEntry, fromExtension})를 기다린다.
- 압축 사건: `Maintainer`가 확장을 쥐고 수동·자동 압축 모두에서 `session_before_compact`({preparation, branchEntries, customInstructions?, signal})를 보낸다. 결과 `cancel`이면 중단(수동은 `Compaction cancelled`, 자동은 `auto_compaction_end{aborted}`), `compaction`이면 요약 없이 그것을 `fromExtension: true`로 적는다(원본 `#prepareCompactionFromHooks`처럼 `<compaction-state>`를 덧붙임). 적은 뒤 `session_compact`({compactionEntry, fromExtension})를 보내고 기다린다. 호스트의 `session_before_*` 결과 모으기는 원본 `emit`처럼 마지막 결과를 남기고 `cancel`에서 멈춘다. `signal`은 Rust가 보낼 수 없어 끊기지 않는 AbortSignal이다.
- 검증: `extension_probe.py command_session`(print: 사용량·쉼·거절·compact 지시문·압축 사건·압축 뒤 사용량), `extension_tui_probe.py session`(대화형). 원본은 분할 턴 압축의 두 요약 요청을 동시에 보내 도착 차례가 경합이라 이어진 요약 요청은 차례 없이 견준다. extension_probe 189/189(compact_hook·tree_reload·send_modes 포함)·extension_tui_probe 32/32(tree·send·input 이미지·pic 포함).

## 검증

`parity/extension_probe.py`: 같은 모의 공급자(openai-completions, `parity/capture.py` 방식)에 원본 0.20.0과 gjcn을 붙인다. 고정 확장(도구 등록, bash 막기, 시스템 프롬프트 덧붙이기, ctx 값을 파일로 쓰기)을 격리 agent 폴더에 두고 요청 본문(도구 목록·시스템 프롬프트·도구 결과)·stdout·종료 코드·확장이 쓴 파일을 비교한다.
