# 02. 에이전트 루프 및 프로바이더 동작 계약 (gajae-code 0.20.0)

- 대상: `packages/agent/src`(루프·Agent), `packages/ai/src`(타입·스트림·프로바이더), `packages/utils/src`(SSE·재시도).
- 경로 표기: 모든 경로는 `/root/tmp/gjc-native/upstream/packages/` 기준 상대 경로. 형식 `경로:줄`.
- 판단 표기: **[O]** observed(소스에서 직접 확인), **[I]** inferred(추정), **[U]** unknown.
- 범위 밖(미조사): bedrock/google/codex/ollama/cursor/kiro 등 `KnownApi` 나머지 어댑터, 세션 수준 재시도(coding-agent), 압축(compaction) 구현.

---

## 1. 핵심 타입

### 1.1 Api 식별자
- `KnownApi` 13종 [O] `ai/src/types.ts:55-68`: `openai-completions`, `openai-responses`, `openai-codex-responses`, `azure-openai-responses`, `anthropic-messages`, `bedrock-converse-stream`, `google-generative-ai`, `google-gemini-cli`, `google-vertex`, `ollama-chat`, `cursor-agent`, `devin-acp`, `kiro-codewhisperer-stream`.
- `ThinkingControlMode` = `effort | budget | google-level | anthropic-adaptive | anthropic-budget-effort` [O] `ai/src/types.ts:98`.
- `Effort`(추론 레벨) 값: `minimal | low | medium | high | xhigh | max` [O] `ai/src/providers/openai-responses.ts:147`.
- `MessageAttribution` = `"user" | "agent"` [O] `ai/src/types.ts:220`. `CacheRetention` = `"none" | "short" | "long"` [O] `ai/src/types.ts:246`.

### 1.2 메시지 4종 (`Message` 유니온) [O] `ai/src/types.ts:1021`
```ts
type Message = UserMessage | DeveloperMessage | AssistantMessage | ToolResultMessage
```
- `UserMessage` [O] `ai/src/types.ts:878-888`: `{role:"user", content: string | (TextContent|ImageContent)[], synthetic?: boolean, attribution?: MessageAttribution, providerPayload?: ProviderPayload, timestamp:number(ms)}`
- `DeveloperMessage` [O] `ai/src/types.ts:890-898`: `{role:"developer", content: string | (TextContent|ImageContent)[], attribution?, providerPayload?, timestamp}`
- `AssistantMessage` [O] `ai/src/types.ts:931-991`:
  - 필수: `role:"assistant"`, `content:(TextContent|ThinkingContent|RedactedThinkingContent|ToolCall)[]`, `api`, `provider`, `model`(문자열), `usage: Usage`, `stopReason: StopReason`, `timestamp`
  - 선택: `responseId`, `serviceTier`, `errorMessage`, `errorCode`, `errorKind`(`provider_safety_stop|local_empty_response|local_snapshot_failure|local_buffer_overflow`, `ai/src/types.ts:843-847`), `bufferOverflow`(`ai/src/types.ts:854-867`), `errorStatus:number`, `providerDiagnostic`, `googleGeminiCliDiagnostics`, `transportFailure`, `disabledFeatures:string[]`, `providerPayload`, `duration`(ms), `ttft`(ms), `promptPrefix`
- `ToolResultMessage` [O] `ai/src/types.ts:1007-1019`: `{role:"toolResult", toolCallId, toolName, content:(TextContent|ImageContent)[], details?, isError:boolean, attribution?, prunedAt?, timestamp}`
- `AgentMessage = Message | CustomAgentMessages[...]` [O] `agent/src/types.ts:682` (확장점; `convertToLlm`이 LLM 메시지로 변환).

### 1.3 콘텐츠 블록 [O] `ai/src/types.ts:704-793`
```ts
TextContent        {type:"text", text, textSignature?}                // textSignature: 레거시 id 문자열 또는 TextSignatureV1 JSON
TextSignatureV1    {v:1, id, phase?: "commentary"|"final_answer"}
ThinkingContent    {type:"thinking", thinking, thinkingSignature?, itemId?, provenance?: "summary"|"raw"|"mixed", summaryText?, rawText?}
RedactedThinkingContent {type:"redactedThinking", data}
ImageContent       {type:"image", data(base64), mimeType}
ToolCall           {type:"toolCall", id, name, arguments: Record<string,any>, thoughtSignature?, intent?, customWireName?,
                    incompleteArguments?: boolean, incompleteArgumentsReason?: "truncated"|"malformed"|"conflicting"|"ambiguous",
                    escapedNonAsciiArguments?: boolean, escapedUnicodeArgumentEvidence?}
```
- 직렬화 예(세션 JSON 한 줄): `{"type":"toolCall","id":"toolu_01A","name":"read","arguments":{"path":"a.ts"}}`.
- `ThinkingContent.thinkingSignature` 의미는 프로바이더별: Anthropic=서명 바이트열, OpenAI Responses=reasoning item 전체의 `JSON.stringify`, OpenAI Completions=스트림에서 본 필드명(`reasoning_content|reasoning|reasoning_text`) [O] `ai/src/providers/openai-responses-shared.ts:895`, `ai/src/providers/openai-completions.ts:1220`.

### 1.4 Usage / StopReason [O] `ai/src/types.ts:795-842`
```ts
Usage {input, output, cacheRead, cacheWrite, totalTokens, premiumRequests?, reasoningTokens?,
       cttl?: {ephemeral5m?, ephemeral1h?}, server?: {webSearch?, webFetch?},
       cost: {input, output, cacheRead, cacheWrite, total}}   // 달러
StopReason = "stop" | "length" | "toolUse" | "error" | "aborted"
```
- 빈 사용량 예: `{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}` [O] `ai/src/providers/anthropic.ts:2122-2132`.
- 비용 계산 `calculateCost` [O] `ai/src/models.ts:115-135`: `cost.X = (pricing.X / 1_000_000) * usage.X`; 가격표 선택 우선순위 = `getAnthropicModelCost` → `getOpenAIModelCost` → `getDiscoveredLongContextCost` → `model.cost`(총 입력 토큰 = input+cacheRead+cacheWrite 기준 구간). Anthropic 1시간 캐시 쓰기 토큰(`usage.cttl.ephemeral1h`)은 별도 1h 요율, 나머지는 `cacheWrite` 요율.

### 1.5 Tool / Context
- `Tool` [O] `ai/src/types.ts:1162-1194`: `{name, description, parameters(TSchema), rawArgumentValidation?, strict?: boolean, customFormat?: {syntax:"lark"|"regex", definition}, customWireName?, safeSummary?, safeSummaryFields?}`
- `Context` [O] `ai/src/types.ts:1196-1200`: `{systemPrompt?: string[], messages: Message[], tools?: Tool[]}` — **systemPrompt는 문자열 배열**.
- `AgentTool extends Tool` [O] `agent/src/types.ts:741-818`: `label`, `hidden?`, `deferrable?`, `loadMode?: "essential"|"discoverable"`, `summary?`, `nonAbortable?`, `concurrency?: "shared"|"exclusive"`(기본 shared), `lenientArgValidation?`, `intent?: "omit"|"optional"|"require"|fn`, `execute(toolCallId, params, signal?, onUpdate?, context?) => Promise<AgentToolResult>`.
- `AgentToolResult` [O] `agent/src/types.ts:699-707`: `{content:(Text|Image)[], details?, isError?}`.
- `AgentContext` [O] `agent/src/types.ts:821-825`: `{systemPrompt: string[], messages: AgentMessage[], tools?: AgentTool[]}`.
- `Model<TApi>` [O] `ai/src/types.ts:1461`: `id, name, api, provider, baseUrl, reasoning:boolean, input:("text"|"image")[], cost:{input,output,cacheRead,cacheWrite}($/1M), contextWindow, maxTokens, maxTokensSource?, headers?, compat?, cacheRetention?, thinking?:{mode}, wireModelId?, streamIdleTimeoutMs?, premiumMultiplier?, requestTransform?` (전체 필드 목록은 [U], 사용처에서 확인된 것만 기재).

### 1.6 StreamOptions 주요 필드 [O] `ai/src/stream.ts:1109-1148`(mapOptionsForApi가 복사하는 목록)
`temperature, topP, topK, minP, presencePenalty, repetitionPenalty, maxTokens, signal, apiKey, authCredentialType, fallbackManaged, fallbackAttempt, cacheRetention, headers, initiatorOverride, maxRetryDelayMs, requestMaxRetries, streamMaxRetries, metadata, sessionId, providerSessionId, providerSessionState, onPayload, onResponse, onStreamCreated, onProviderDispatch, disableProviderRetries, onSseEvent, attemptScope, streamFirstEventTimeoutMs, streamIdleTimeoutMs, fetch, endpointConfiguration`.

---

## 2. 스트림 이벤트

### 2.1 `AssistantMessageEvent` 전 종류 [O] `ai/src/types.ts:1202-1239`
| type | 필드 |
|---|---|
| `start` | `partial` |
| `text_start` / `text_delta` / `text_end` | `contentIndex`, (`delta` \| `content`), `partial` |
| `thinking_start/_delta/_end` | 동일 형태 |
| `reasoning_summary_start/_delta/_end` | 동일 형태(요약 텍스트 전용) |
| `toolcall_start` / `toolcall_delta` / `toolcall_end` | `contentIndex`, `delta`(부분 JSON 문자열) \| `toolCall`(완성 객체), `partial` |
| `done` | `reason: "stop"\|"length"\|"toolUse"`, `message` |
| `error` | `reason: "aborted"\|"error"`, `error: AssistantMessage`, `partial?` |
| `toolChoiceIncapability` | `api, provider, model, requestedLevel, resolvedLevel, reason, registryKey` |

### 2.2 순서·불변식 [O]
- 항상 `start` 먼저 → 블록별 `*_start → *_delta* → *_end` → 마지막에 정확히 하나의 `done` 또는 `error` (`ai/src/providers/anthropic.ts:2548,3483,3512`, `ai/src/providers/openai-completions.ts:741,1398-1401`, `ai/src/providers/openai-responses.ts:428,488-491`).
- `contentIndex` = `output.content` 배열 인덱스(블록은 시작 시 push됨).
- 종결 판정/결과 추출: `EventStream` 생성자에 `event.type==="done"||"error"`와 결과 매핑(`done→message`, `error→error`) 전달 [O] `ai/src/utils/event-stream.ts:254-269`.
- 요약 thinking: Anthropic `thinking.display==="summarized"`이면 `thinking_*` 대신 `reasoning_summary_*` 이벤트를 낸다 (`ai/src/providers/anthropic.ts:2507-2509,2711-2718,2781-2797,2849-2864`).
- `error` 이벤트: `stopReason`은 호출자 abort면 `"aborted"` 아니면 `"error"` (`ai/src/providers/anthropic.ts:3491`, `ai/src/providers/openai-completions.ts:1420`).
- 스트림 도중 실패해도 예외로 끝나지 않고 반드시 `error` 이벤트로 종결(각 프로바이더 최상위 try/catch) [O] `ai/src/providers/anthropic.ts:3485-3513`.

### 2.3 AgentEvent [O] `agent/src/types.ts:848-908`
```ts
{type:"agent_start", scope?}
{type:"agent_failed", error:{code,message,providerDiagnostic?}, scope?}
{type:"agent_end", messages, stopReason?: "completed"|"paused"|"cancelled"|"maintenance", maintenanceOutcome?, disownedSteering?, telemetry?, coverage?, scope?}
{type:"turn_start", scope?}
{type:"turn_end", message, toolResults: ToolResultMessage[], scope?}
{type:"message_start", message, scope?}
{type:"message_update", message, assistantMessageEvent, scope?}
{type:"message_end", message, scope?}
{type:"tool_execution_start", toolCallId, toolName, args, intent?, scope?}
{type:"tool_execution_update", toolCallId, toolName, args, partialResult, scope?}
{type:"tool_execution_end", toolCallId, toolName, result, isError?, scope?}
```
- 종결 이벤트는 `agent_end`(`createAgentStream`의 isComplete) [O] `agent/src/agent-loop.ts:1251-1256`.
- `MidRunMaintenanceOutcome` = `not-needed|pruned|compacted|promoted|failed|aborted` [O] `agent/src/types.ts:223`.
- 도구 실패 envelope: `details: {failureKind: "argument_validation"|"execution"}` [O] `agent/src/types.ts:916-942`.

---

## 3. 에이전트 루프 알고리즘

### 3.1 진입점 [O]
- `agentLoop(prompts, context, config, signal?, streamFn?, emitAgentStart=true, initialScope?)` `agent/src/agent-loop.ts:1159-1199`: 컨텍스트 = `[...context.messages, ...prompts]`. 이벤트 순서: `agent_start`(옵션) → `turn_start` → 각 prompt마다 `message_start`,`message_end` → `runLoop`.
- `agentLoopContinue(context, config, ...)` `agent/src/agent-loop.ts:1209-1249`: 오류 메시지 원문
  - 메시지 0개: `Cannot continue: no messages in context`
  - 마지막이 assistant: `Cannot continue from message role: assistant`
  - 프롬프트 메시지 없이 `agent_start`/`turn_start`부터 시작.
- 진입 함수의 비동기 본문에서 예외 시 `stream.fail(err)` (`agent/src/agent-loop.ts:1192-1195`).
- `runLoop`는 invoke_agent 텔레메트리 span으로 `runLoopBody`(3865-4731)를 감쌈 [O] 3817-3865.

### 3.2 `runLoopBody` 턴 알고리즘 [O] `agent/src/agent-loop.ts:3865-4731`
이중 루프: 바깥 `while(true)`(3948), 안쪽 `while(hasMoreToolCalls || pendingMessages.length>0)`(3952).
1. 시작 시 `pendingMessages = await config.getSteeringMessages?.() || []` (3885).
2. 안쪽 루프 각 반복:
   1. 첫 턴이 아니면 `turn_start` 푸시(3970-3972).
   2. `pendingMessages`가 있으면 `commitMessages`(각각 `message_start`,`message_end` → context/newMessages에 push) 후 비움(3978-3981, 3938-3945).
   3. **컨텍스트 유지보수**: `config.maintainContext && modelHasResponded && !aborted`일 때만 호출(3991-4035). 결과가 `not-needed`가 아니면 `agent_end{stopReason:"maintenance", maintenanceOutcome}`로 종료(`failed`면 먼저 오류 assistant 메시지 삽입; 기본 문구 `Context maintenance failed before the next model request; the unchanged context was not resubmitted.`).
   4. `config.syncContextBeforeModelCall?.(ctx)` (4038).
   5. `streamAssistantResponse` 호출(4089).
   6. 하모니 누출 감지 시 복구(트렁케이트-재개 최대 2회, 재시도 최대 2회, 초과 시 `GPT-5 Harmony leak ...` 오류) (4113-4199) — 상세는 3.7.
   7. 비관리 모드(`!fallbackManaged`)에서 `stopReason==="error"` & `isInvalidPromptError` 이면 **1회** 히스토리 수리 후 재전송(4214-4236); 추론 컨텐츠 재생 오류도 **1회**(4249-4270).
   8. `\uXXXX` 이스케이프된 비ASCII 도구 인자는 최대 `MAX_ESCAPED_NONASCII_RESAMPLES = 2`회 재샘플(406, 4311-4376).
   9. 컨텍스트 오버플로 판정 `managedContextOverflow`(750). 비관리 모드에서 `stop`+빈 content+오버플로 신호면 `stopReason="error"`, `errorMessage += " | Provider returned an empty response with anomalously low token usage (possible context overflow via proxy)"` (4400-4405).
   10. `stopReason==="error"|"aborted"`: 모든 도구 호출에 대해 `createAbortedToolResult` 합성 결과(텍스트 `Tool execution was aborted.`/`Tool execution failed due to an error.` + 선택적 `: <errorMessage>`; `isError:true`, `details:{}`), `turn_end` 푸시 후 aborted→`finishCancelled`(`agent_end{stopReason:"cancelled"}`), error→`agent_end{stopReason:"completed"}`로 **즉시 종료** (4470-4507, 5942-5994).
   11. 아니면 `toolCalls = content.filter(toolCall && !isProviderResolvedToolCall)`; `hasMoreToolCalls = toolCalls.length>0`; `lastAttemptAcceptedFinalAssistantMessage = !hasMoreToolCalls` (4511-4516).
   12. 도구 호출이 있으면 `executeToolCalls`(4540) — 단, 직전이 "반복 오형 도구 호출 복구" 턴이면 도구를 실행하지 않고 각 호출에 `Tool calls are disabled during repeated malformed tool-call recovery.` 오류 결과 생성(4522-4538).
   13. 모든 도구 호출이 인자 검증 실패(오형)면 `consecutiveMalformedTurns += 1`, 서명 집합 비교로 `repeatedMalformedToolCall` 판정; 아니면 0으로 리셋(4555-4568).
   14. 도구 결과를 context/newMessages에 push(4570-4573). `turn_end{message, toolResults}`(4581).
   15. **스티어링**: 실행 중 감지된 스티어링(`steeringMessagesFromExecution`)이 있으면 — signal 미중단이면 `pendingMessages`로 승격 후 `continue`, 중단이면 `config.requeueSteeringMessages?.()` 후 `break` (4583-4594). 없으면 `getSteeringMessages()` 폴링, 동일 처리(4595-4607).
   16. `loopSignal.aborted` → `break`. `config.shouldPause?.()` → `agent_end{stopReason:"paused"}` 즉시 종료(4612-4622).
   17. 복구 단계 설정: composer bash 정책 차단 1회 복구 후 재발 시 `stopReason="error"` + 문구 `Composer bash policy blocked repository file I/O again after its one automatic recovery turn. Continue with dedicated repository tools.`(4623-4640); 반복 오형 호출 → 1회 복구(`repeated-tool-failure-recovery.md` 프롬프트, 도구 비활성); `consecutiveMalformedTurns >= MAX_CONSECUTIVE_MALFORMED_TURNS(=5)` → `stopReason="error"`, 문구 `Stopping after ${n} consecutive turns of malformed tool calls; the model did not produce a usable tool call or answer.` 후 `agent_end{completed}` (394, 4641-4664).
3. 안쪽 루프 탈출 후(바깥 루프, 4668-4721):
   - aborted & 최종 assistant 미수락 → `finishCancelled`.
   - `config.onBeforeYield?.()`; 재확인 후 `shouldPause` → paused 종료.
   - `getSyntheticRecoveryMessage?.()`; aborted면(최종 수락 & 합성 없음이면 break, 아니면 cancelled).
   - `followUpMessages = await config.getFollowUpMessages?.() || []`; 있으면 `pendingMessages = followUp; continue`(4707-4711); 합성 복구 메시지가 있으면 `pendingRecovery={kind:"provider",inserted:true,...}; continue`; 아니면 `break`.
4. 종료: `publishAgentEnd(buildAgentEndEvent(newMessages, telemetry, stepCount, "completed", lastAttemptScope))` + `stream.end(newMessages)` (4724-4730).

**종료 조건 요약**: (a) 도구 호출 없는 최종 assistant + 스티어링/팔로업 큐 비어 있음 → completed, (b) assistant `error` → completed(오류 메시지 포함), (c) `aborted` → cancelled, (d) `shouldPause` → paused, (e) 유지보수 outcome ≠ not-needed → maintenance, (f) 오형 도구 5연속 → error completed, (g) 관리형(fallbackManaged)에서 재시도 가능 실패/오버플로/취소 → `onManagedAttemptOutcome` 콜백 후 `stream.end(newMessages)`로 **`agent_end` 없이** 종료(4384-4431).

### 3.3 `streamAssistantResponse` [O] `agent/src/agent-loop.ts:4754-5261`
- 입력 변환: `config.transformContext(messages, signal, scope)` → `convertAndNormalizeMessages`(= `config.convertToLlm` + `normalizeMessagesForProvider`) → `llmContext = {systemPrompt, messages, tools: normalizeTools(tools, intentTracing)}`; `appendOnlyContext`가 있으면 그것의 `syncMessages/build`로 대체(4781-4809).
- 복구 모드(`recoveryMode`): 합성 user 메시지를 `convertToLlm`로 변환해 끝에 추가, `disableTools`면 `tools=[]`(4810-4831).
- `streamFunction = streamFn || streamSimple`(4832). API 키: `(await config.getApiKey?.(provider)) || config.apiKey`(4837). 도구 선택 우선순위: 복구 `disableTools`→`"none"`, `forceAutoToolChoice`→`"auto"`, 아니면 `getToolChoice?.() ?? config.toolChoice`(4857-4882). 추론: `getReasoning?.() ?? config.reasoning`(4862,4883). 하모니 재시도 시 `temperature + 0.05`(4876-4877).
- 호출 옵션: `{...config, attemptScope, fallbackAttempt, apiKey, authCredentialType, metadata, sessionId: config.providerSessionId ?? config.sessionId, providerSessionId, toolChoice, reasoning, temperature, signal, onResponse}` (4953-4967).
- signal이 이미 중단이면 `emitAbortedAssistantMessage`(5263-5298): `{content:[], stopReason:"aborted", errorMessage:"Request was aborted", usage:0}`, `message_start` → `message_end`.
- 이벤트 매핑(5138-5228): `start`→`context.messages.push(partial)` + `message_start`(복사본); 블록 이벤트 12종→`context.messages[last]=partial` + `message_update{assistantMessageEvent, message:{...partial}}`(signal 중단 시 업데이트 푸시 생략 5194); `toolChoiceIncapability`→`config.onToolChoiceIncapability`; `done|error`→`finishResponse()` 결과로 마지막 메시지 교체 + `message_end`(부분 메시지가 없었으면 `message_start` 선행).
- 빈 응답 승격 `promoteEmptyResponseStop` [O] 887-923: provider 메시지가 `stopReason:"stop"`, content 빈 배열, errorMessage/errorKind/errorStatus 없음, usage 전 항목 0이면 `stopReason="error"`, `errorMessage="Provider returned an empty response with zero token usage"`, `errorKind="local_empty_response"`.

### 3.4 `executeToolCalls` [O] `agent/src/agent-loop.ts:5345-5936`
- 대상: `content`의 `toolCall` 중 provider-resolved 제외(5370). `batchId = ${assistantMessage.timestamp ?? Date.now()}_${toolCalls[0]?.id ?? "batch"}`(5375).
- 중단 신호: `toolSignal = AbortSignal.any([loopSignal, resourceCancellationDomain.signal, steeringAbortController.signal])`(5378-5383). `toolInterruptPolicy` 기본 `"abort_tools"`(5362); `"finish_tools"`면 `shouldInterruptImmediately=false`(스티어링이 와도 도구를 끝까지 실행).
- 스티어링 검사 `checkSteering`: 각 도구 종료 후 호출(5838). `getSteeringMessages()` 결과가 있으면 `interruptState.triggered=true` + `steeringAbortController.abort()` (5405-5428). 이후 아직 실행되지 않은/실행 중이던 도구는 `Skipped due to queued user message.`(오류 결과)로 방출(5813, 5996-6001).
- **동시성 규칙** [O] 5841-5895: 각 도구의 `concurrency ?? "shared"`.
  - shared: 직전 exclusive 작업 완료 후 시작(`start = lastExclusive`), 서로 병렬.
  - exclusive: `Promise.all([lastExclusive, ...sharedTasks])` 완료 후 단독 시작; 이후 `sharedTasks`는 비워짐.
  - 결과 메시지는 **완료 순서**가 아니라 `emitToolResult` 호출 시점(=각 도구 종료 시점) 순으로 `emittedToolResults`에 쌓임(5481) — 즉 병렬 도구의 결과 순서는 완료 순서. [I] (명시적 재정렬 코드 없음 확인).
- 도구별 파이프라인 `runTool`(5561-5839), 순서:
  1. `skipped`/`interruptState.triggered`면 즉시 반환.
  2. `intentTracing`이면 `extractIntent`로 `intent` 분리.
  3. 불완전 인자(`incompleteArguments` 또는 오형): 오류 `The terminal arguments for tool call "<name>" did not decode to a valid JSON object. The arguments cannot be executed. Re-issue the call with valid, complete arguments.`(malformed) / `...streamed and terminal arguments ... disagree. ... Re-issue the call with consistent arguments.`(conflicting) / `The identity of tool call "<name>" was ambiguous on the wire (duplicate call id or id/call_id collision), so its arguments cannot be safely attributed. Re-issue the call.`(ambiguous) / truncated·length: `Tool call "<name>" was cut off before its arguments finished streaming (the response hit its output token limit). The partial arguments cannot be executed. Re-issue the call with complete arguments, splitting the work into smaller steps if needed.` / 기타: `Tool call "<name>" was incomplete before its arguments finished streaming. The partial arguments cannot be executed. Re-issue ...` (5621-5639, 413).
  4. `\uXXXX` 이스케이프 인자 거부: `Tool call "<name>" spelled printable text as \uXXXX escapes instead of literal UTF-8 characters. Escaped text cannot be verified — a single wrong hex digit silently becomes a different character — so the call was not executed. Re-issue it writing every printable character literally.`(5667-5673).
  5. 도구 미존재: `Tool ${name} not found` (+ discovery 도구가 활성이면 `. If you are unsure whether this tool exists or how to use it, call \`<TOOL_DISCOVERY_NAME>\` to discover and activate the matching tool, then retry.`)(5690-5697).
  6. `validateToolArguments(tool, {...toolCall, arguments})`; 실패 시 `tool.lenientArgValidation`이면 원본 인자로 진행, 아니면 `argumentValidationFailed=true` 후 throw(5700-5710).
  7. `beforeToolCall({assistantMessage, toolCall, args, context}, toolSignal)`; `{block:true, reason}` → `ToolCallBlockedError(reason)`. 이후 취소 재확인 시 `Tool call was cancelled before dispatch`(5712-5731).
  8. `getToolContext({batchId,index,total,toolCalls:[{id,name}]})` (+`attemptScope`)(5735-5745) → `transformToolCallArguments(effectiveArgs, name)`(5746) → `tool.nonAbortable`이면 signal 제거(5749).
  9. `tool_execution_start` 푸시(`publishToolDispatch`) 후 `execute(toolCallId, executionArgs, signal, onUpdate, toolContext)`(5753-5765). `onUpdate`는 `tool_execution_update{partialResult: coerceToolResult(...).result}` 푸시(5535-5544).
  10. `coerceToolResult`; `coerced.malformed || result.isError`이면 오류(5766-5768). 예외 시 `{content:[{type:"text",text:e.message}], details: toolFailureEnvelope(...)}`, `isError=true`(5769-5776).
  11. `afterToolCall({assistantMessage, toolCall, args, result, isError, context}, toolSignal)`: 반환의 `content/details/isError`로 덮어쓰기(5778-5807). `AfterToolCallResult {content?, details?, isError?}`, `BeforeToolCallResult {block?, reason?}` [O] `agent/src/types.ts:608,619`.
  12. 방출 `emitToolResult`(5430-5485): `tool_execution_end{toolCallId,toolName,result,isError}` → `ToolResultMessage{role:"toolResult",toolCallId,toolName,content,details,isError,timestamp}` 생성 → `message_start`,`message_end` 푸시. 도구가 시작되지 못했으면(비디스패치) `tool_execution_start`를 먼저 합성해서 푸시.
- 중단: 루프 signal이 abort되면 결과 없는 도구마다 `Tool execution was aborted.` 오류 결과 방출(5898-5916). 최종 안전망: 결과 없는 도구는 `Skipped due to queued user message.`(5918-5928).
- 반환: `{toolResults, steeringMessages, malformedToolCallSignatures}`; 서명 = `${name}:${JSON.stringify(arguments)}` (인자 검증 실패 & isError인 것만)(5930-5935).

### 3.5 Agent 클래스: 스티어링/팔로업 큐 [O] `agent/src/agent.ts`
- 옵션 `steeringMode`/`followUpMode` 기본 `"one-at-a-time"`(669-670; 옵션 선언 305-312). `"one-at-a-time"`은 한 번에 1개, 다른 모드는 큐 전체 [I](모드 값 목록은 [U]).
- `steer()` 1337: `SteerAdmission` 반환 — `{admitted:false, reason:"idle"|"aborting"}` 또는 `{admitted:true, runId}`. `followUp()` ~1406. `#steeringUnits`/`#dequeueSteeringMessages` 1517-1582.
- 동시 실행 방지: `AgentBusyError` 클래스 273, 던지는 지점 1794/1844/1899.
- 루프 레벨 catch(2409-2473): 오류 assistant 메시지 합성:
```json
{"role":"assistant","content":[{"type":"text","text":""}],"api":"<model.api>","provider":"<p>","model":"<id>","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"error","errorMessage":"Agent run failed.","errorCode":"agent_failed","errorStatus":500,"timestamp":0}
```
  - `stopReason`은 abort면 `"aborted"` 아니면 `"error"`; `errorMessage`는 **항상 고정 문구 `Agent run failed.`**(원본 오류 텍스트는 자격증명 누출 방지로 로그에만) [O] `agent/src/agent.ts:126-130,2429-2456`.
  - `errorCode` 허용 집합 `RUNTIME_FAILURE_CODES`(68-86): `agent_failed, aborted, local_snapshot_failure, provider_down, provider_unavailable, provider_rejected, provider_http_402, provider_http_429, upstream_stream_interrupted, argument_validation, execution, local_buffer_overflow, escaped_arguments_discarded, prompt_failed, prompt_deadline_exceeded, skill_runtime, io_error`. provider가 제공 가능한 부분집합(92-98): `provider_down, provider_unavailable, upstream_stream_interrupted, argument_validation, execution`.
  - abort가 아닐 때만 `agent_failed` 이벤트 방출(2461-2469); 이어 `requestRunTerminal(..., {stopReason: aborted?"cancelled":"error", messages:[errorMsg]})`.
  - 루프 내부(관리형 아님) 오류 메시지의 `errorMessage`는 프로바이더가 만든 원문(예: `Request was aborted`)이며 위 고정 문구와 다름(두 경로 구분 필요).

### 3.6 AgentLoopConfig 핵심 옵션 [O] `agent/src/types.ts:238-588`(이름만 확인한 것)
`model, convertToLlm, transformContext, getApiKey, getAuthCredentialType, getSteeringMessages, requeueSteeringMessages, getFollowUpMessages, getSyntheticRecoveryMessage, getToolChoice, getReasoning, getToolContext, transformToolCallArguments, beforeToolCall, afterToolCall, maintainContext, syncContextBeforeModelCall, shouldPause, onBeforeYield, toolInterruptPolicy("abort_tools" 기본|"finish_tools"), intentTracing, appendOnlyContext, fallbackManaged, onManagedAttemptOutcome, onManagedAttemptAccepted, nextFallbackAttempt, onAssistantMessageEvent, onProvisionalAssistantMessageEvent, onToolChoiceIncapability, onHarmonyLeak, metadataResolver, resourceLedger/resourceRunId/resourceCancellationDomain, attemptMinter, initialScope, transientRecoveryMessage, promptPrefixTracker`. 각 필드의 정확한 시그니처/기본값은 대부분 [U].

### 3.7 복구·관리형 상수 [O]
- `MAX_CONSECUTIVE_MALFORMED_TURNS=5`(394), `MAX_ESCAPED_NONASCII_RESAMPLES=2`(406), `MANAGED_ATTEMPT_MAX_STAGED_EVENTS=10_000`(111), `MANAGED_ATTEMPT_MAX_STAGED_BYTES=16MiB`(112) (`agent/src/agent-loop.ts`).
- 하모니 누출(GPT-5): 트렁케이트-재개 ≥2면 `GPT-5 Harmony leak recurred after truncate-and-resume recovery (<signals>).`, 재시도 ≥2면 `GPT-5 Harmony leak persisted after <n> retries (<signals>).`(4150-4186).
- 관리형 모드(`fallbackManaged`): 루프는 시도를 `ManagedAttemptTransaction`에 스테이징, 오류/오버플로/취소 시 `transaction.discard()` + 컨텍스트 롤백(`splice(contextMessageCount)`) 후 `onManagedAttemptOutcome`을 호출하고 `agent_end` 없이 종료(4384-4431). 이때 프로바이더 내부 재시도는 `requestMaxRetries=0, streamMaxRetries=0, onAuthError=undefined`로 강제(`ai/src/stream.ts:742-750,1132-1133`). `managedFailureMessage`(1059)는 `stopReason:"error"`, `errorMessage`, 0 usage, `content:[]`의 어시스턴트 메시지를 만든다.
- 합성 user 복구 메시지: `{role:"user", content:<프롬프트>, synthetic:true, timestamp}`(4080-4086). 프롬프트 파일: `agent/src/prompts/repeated-tool-failure-recovery.md`, `escaped-nonascii-recovery.md` (본문은 구현 시 그대로 복사 필요).
- 어시스턴트 메시지 `turn-aborted` 가이던스(트랜스폼 단계에서 developer 메시지로 삽입) 원문 [O] `ai/src/prompts/turn-aborted-guidance.md:1-4`:
```
<turn-aborted>
The previous turn was aborted. Any running tools/commands were terminated. 
If tools were aborted, they may have partially executed; verify current state before retrying.
</turn-aborted>
```

---

## 4. 프로바이더별 요청 본문 변환

### 4.0 공통 단계 [O]
1. 진입 `streamSimple`(`ai/src/stream.ts:734`) → `mapOptionsForApi`(1104-1330)로 `SimpleStreamOptions`를 API별 옵션으로 변환 후 프로바이더 `stream*` 호출.
2. 기본 `maxTokens`: `resolveDefaultRequestMaxTokens`(stream.ts:1094-1102): 요청값이 양의 안전 정수면 그 값; `model.maxTokensSource==="configured"`면 `model.maxTokens`; 아니면 `min(model.maxTokens, DEFAULT_REQUEST_MAX_TOKENS=32000)`; `model.maxTokens`가 무효면 32000. 상수 `MIN_OUTPUT_TOKENS=1024`(995), `DEFAULT_REQUEST_MAX_TOKENS=32000`(996), `OUTPUT_FALLBACK_BUFFER=4000`(997) [stream.ts].
3. `transformMessages(messages, model, normalizeToolCallId?, options?)`(`ai/src/providers/transform-messages.ts:169-492`)가 모든 프로바이더 공통 사전 처리:
   - assistant `provider/api/model` 3요소가 모두 현재 모델과 같으면 `isSameModel`.
   - thinking: 오류/중단된 assistant(`stopReason` error|aborted)의 thinking·redactedThinking은 제거(214,230). 같은 모델+서명 있으면 보존(단 anthropic-messages에서 서명 있고 텍스트가 빈 thinking은 제거 — `clear_thinking` 이슈 #4247, 242-246). 이종 모델이면 thinking → `text` 블록(반복 단락 압축: 같은 단락이 64회 이상 연속되고 절감 문자 ≥4096이면 `[Repeated paragraph occurred exactly ${n} consecutive times; only its first occurrence is shown.]`로 대체, 88-139). redactedThinking은 이종이면 제거.
   - toolCall: 이종 모델이면 `thoughtSignature` 삭제, `normalizeToolCallId(id, model, source)`로 id 재매핑하고 대응 toolResult의 `toolCallId`도 같이 치환(279-297, 187-193).
   - 짝 맞추기: assistant 직후 결과 없는 toolCall마다 `{role:"toolResult", content:[{type:"text",text:"No result provided"}], isError:true}` 합성(340-356). error/aborted assistant의 tool call에는 `aborted` 텍스트 결과 + 이어서 `developer` 메시지(turn-aborted 가이던스) 삽입(358-380). 대응 toolCall 없는 고아 toolResult는 `<stale-tool-result tool="..." id="..." [is-error="true"]>\n본문\n</stale-tool-result>` 형태의 `user` 메시지로 강등(XML 이스케이프 `& < >`, 속성은 `" '`도)(457-471).
   - anthropic-messages 대상이면 인접 thinking 블록 압축(`collapseAdjacentThinking`, 72-86, 304-305).
4. 모든 문자열은 `toWellFormed()`로 정규화해서 전송 [O] 예: anthropic.ts:4374, openai-completions.ts:2172.
5. `normalizeToolCallId`(범용) [O] `ai/src/utils.ts:62-65`: `[^a-zA-Z0-9_-]`→`_`, 길이 64로 절단.

### 4.1 Anthropic Messages (`anthropic-messages`) — `ai/src/providers/anthropic.ts`

**엔드포인트**: SDK(`@anthropic-ai/sdk`)가 `${baseUrl}/v1/messages`로 POST (디버그 덤프 URL이 이 형태 [O] 2456). `baseURL`은 `normalizeAnthropicBaseUrl`: 앞뒤 공백 제거 → 끝 `/` 제거 → 끝 `/v1`이면 제거 [O] 154-161. `anthropic` 프로바이더 기본 `https://api.anthropic.com`(1327). `github-copilot`/`glm-zcode`/Foundry는 별도 해석(1309-1325).

**SDK 클라이언트 옵션** [O] 3718-3730: `{apiKey: oauth?null:key, authToken: oauth?key:undefined, baseURL, maxRetries: resolveRetryBudget(requestMaxRetries, 5), timeout?: sdkTimeoutMs, dangerouslyAllowBrowser:true, defaultHeaders, logLevel, fetch: debugFetch}`. `sdkTimeoutMs`=`resolveAnthropicSdkRequestTimeoutMs`(5.4절).

**헤더** [O] `buildAnthropicHeaders` 283-341, `sharedHeaders` 207-213:
```
Accept: text/event-stream            (stream=true; 아니면 application/json)
Accept-Encoding: gzip, deflate, br, zstd
Connection: keep-alive
Content-Type: application/json
Anthropic-Version: 2023-06-01
Anthropic-Dangerous-Direct-Browser-Access: true
Anthropic-Beta: <쉼표 결합·중복제거>
```
- 인증 분기: ① 공식 API 키 → `X-Api-Key: <key>`(332-339); ② OAuth 토큰(`key.includes("sk-ant-oat")`, `ai/src/utils.ts:538-540`) → `Authorization: Bearer <key>` + `claudeCodeHeaders` + `X-App: cli` + `User-Agent: claude-cli/<ver> (external, cli)`(들어온 UA가 `claude-cli`로 시작하면 그대로)(303-317); ③ 비공식 baseUrl(호스트가 `api.anthropic.com` 아님) → `Authorization: Bearer <key>` + (모델 헤더의) UA(318-331); ④ cloudflare-ai-gateway → `cf-aig-authorization: Bearer <key>`(293-301). Copilot은 `Authorization: Bearer <accessToken>`만(3631-3644).
- 베타 기본값: 일반 `context-management-2025-06-27,prompt-caching-scope-2026-01-05`; OAuth는 앞에 `claude-code-20250219,oauth-2025-04-20` 추가(177-178). 추가: 도구가 있고 `supportsEagerToolInputStreaming=false`면 `fine-grained-tool-streaming-2025-05-14`(3597,3662); `interleavedThinking`(기본 true)이고 모델이 adaptive-display 미지원이면 `interleaved-thinking-2025-05-14`(3596,3665); 우선 서비스 티어면 `fast-mode-2026-02-01`(2306-2309).

**요청 본문 `buildParams`** [O] 4059-4257:
```json
{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"max_tokens":10666,"stream":true,
 "system":[{"type":"text","text":"..."}],"tools":[{"name":"read","description":"...","input_schema":{...},"eager_input_streaming":true}],
 "thinking":{"type":"enabled","budget_tokens":8192,"display":"summarized"},"tool_choice":{"type":"auto"},
 "cache_control":{"type":"ephemeral","ttl":"1h"}}
```
- `max_tokens = options.maxTokens || (model.maxTokens/3)|0`(4078). `stream:true` 고정. (`mapOptionsForApi`가 항상 maxTokens를 채우므로 `/3` 경로는 직접 호출 시에만 [I].)
- 샘플링: `temperature`는 `thinkingEnabled`가 아닐 때만(4081-4083); `top_p`, `top_k`, `stop_sequences`(최대 `ANTHROPIC_STOP_SEQUENCES_MAX=4`개로 절단, 350, 4091-4102). 모델 id가 샘플링 제한형이면 `top_p/top_k/temperature` 삭제(4105-4109).
- `system`: `buildAnthropicSystemBlocks`(3532-3573): `context.systemPrompt`(문자열 배열)의 각 항목을 `{type:"text",text}` 블록으로. OAuth(+모델 id가 `claude-3-5-haiku`로 시작하지 않음)이면 앞에 청구 헤더 블록(`createClaudeBillingHeader`)과 `"You are a Claude agent, built on Anthropic's Claude Agent SDK."`(959) 블록을 삽입(4230-4244).
- `messages` = `convertAnthropicMessages`(4354-4501):
  - user/developer(모두 `role:"user"`): 빈 문자열 건너뜀; 배열 콘텐츠는 `convertContentBlocks`(1114~): 텍스트 블록(trim 후 비어있지 않은 것), 이미지 `{type:"image",source:{type:"base64",media_type,data}}`. 이미지 불가 모델/비정상 base64는 텍스트(`NON_VISION_IMAGE_PLACEHOLDER` 또는 data 문자열)로 강등. 텍스트만 남으면 줄바꿈 join 문자열 반환.
  - assistant: text(공백뿐이면 생략), thinking(서명 있으면 `{type:"thinking",thinking,signature}`; 서명 없으면 비서명 엔드포인트(zai/glm-zcode/deepseek)에선 `signature:""`로 유지, 그 외엔 `text`로 강등; 같은 메시지에 서명 있는 thinking이 하나라도 있으면 서명 없는 것은 텍스트로/빈 건 생략)(4400-4444), redactedThinking→`{type:"redacted_thinking",data}`(빈 data 생략), toolCall→`{type:"tool_use",id,name,input: sanitizeJsonStrings(arguments ?? {})}`(OAuth면 이름에 `proxy_` 접두, 단 `web_search|code_execution|text_editor|computer`는 제외, 1080-1085). 블록이 하나도 없으면 메시지 생략.
  - toolResult: **연속된 toolResult를 하나의 user 메시지로 묶음** — `{role:"user",content:[{type:"tool_result",tool_use_id,content:<convertContentBlocks>,is_error}]}`; zai 엔드포인트는 비표준 `id` 별칭도 추가(4297-4309, 4465-4487).
  - 후처리: `collapseAdjacentThinkingBlocks`(연속 thinking/redacted_thinking은 첫 블록만 유지, 4336-4352), 마지막이 assistant면 `{role:"user",content:"Continue."}` 추가(4495-4498).
- `tools` = `convertTools`(4928-4947): `{name(OAuth면 접두), description:tool.description||"", input_schema: plan.inputSchema, [eager_input_streaming:true if supportsEagerToolInputStreaming(기본 true)], [strict:true if plan.strict]}`. 스키마는 화이트리스트 변환(4503~: 미지원 키는 description에 `\n\n{key: value}`로 강등). Strict는 OAuth/Copilot이거나 `disableStrictTools`면 비활성(4119).
- `tool_choice`(`mapAnthropicToolChoice` 3815-3835 & `stream.ts:1037-1052`): `"required"`→`{type:"any"}`; 문자열 `auto|none|any`→`{type:<값>}`; 함수/이름 지정→`{type:"tool",name}`(OAuth면 접두).
- 강제 tool_choice(`any|tool`) 전송 시 `thinking` 제거(`disableThinkingIfToolChoiceForced` 3747-3765; Haiku 5+는 `{type:"disabled"}` 유지, effort `xhigh|max`→`high`), 이어 `output_config` 삭제. thinking 블록이 이미 메시지에 있으면 전체 재변환(`repairAllAssistantThinking:true`)(4202-4207).
- thinking 설정(4124-4167):
  - 기본 off: `thinkingEnabled===false` & 모델이 "off 시 명시 disable 필요"면 `{type:"disabled"}`.
  - `model.thinking.mode==="anthropic-adaptive"`(그리고 `compat.disableAdaptiveThinking` 아님): `thinking={type:"adaptive"[,display]}`, `output_config={effort}`; `display`는 모델이 지원하면 `options.thinkingDisplay ?? "summarized"`.
  - 그 외: `thinking={type:"enabled",budget_tokens: options.thinkingBudgetTokens||1024, display: options.thinkingDisplay ?? "summarized"}`; `mode==="anthropic-budget-effort"`이면 `output_config={effort}`.
  - 예산표(`stream.ts:1000-1007`): `minimal 1024, low 4096, medium 8192, high 16384, xhigh 32768, max 65536`. `options.thinkingBudgets[reasoning]`가 있으면 우선. 예산 ≤ 0이면 thinking 비활성.
  - 비어댑티브 + `ANTHROPIC_USE_INTERLEAVED_THINKING`(기본 true; env `PI_NO_INTERLEAVED_THINKING==="1"`이면 false, stream.ts:998): `thinkingBudgetTokens=예산`, `maxTokens`는 변경 없음. false면 `maxTokens=min((base.maxTokens||0)+예산, model.maxTokens)`, `maxTokens<=예산`이면 `예산=maxTokens-1024`(1229-1262).
  - adaptive에서 명시 maxTokens가 없고 기본값(32000)이며 `model.maxTokens>32000`이면 `maxTokens=model.maxTokens`(1196-1206).
  - 최종 `ensureMaxTokensForThinking`(3840-3867): `thinking.type==="enabled"`일 때 `max_tokens < budget+4000`이면 `min(budget+4000, model.maxTokens)`로 올리고, 그래도 `max_tokens-4000 < budget`이면 budget을 `max_tokens-4000`으로 축소(≤0이면 `{type:"disabled"}`).
- `metadata.user_id`(4169-4172), 우선 티어 → `speed:"fast"`(4174-4176).
- **캐시 제어**(`cache_control`) [O] 911-954, 3956-4057:
  - 보존: `cacheRetention`(기본 `"long"`; `"none"`이면 비활성). 모드 `none|explicit|automatic`: `model.compat.promptCacheMode`, 없으면 공식 API는 automatic, 커스텀 baseUrl의 Claude 계열은 explicit. `ttl:"1h"`는 long 보존이 지원될 때만(`compat.supportsLongCacheRetention` 기본 true). `AnthropicCacheControl={type:"ephemeral", ttl?:"1h"|"5m"}`(343).
  - 생성 예산 `GeneratedCacheBudget` 2|1|0(기본 2). 총 브레이크포인트 최대 4(`enforceCacheControlLimit(params,4)`, 4249-4250; 4 아니면 `Anthropic supports exactly four cache breakpoints` 오류).
  - automatic: 최상위 `params.cache_control = {...cacheControl}`; 예산>1이고 system 배열에 이미 없으면 마지막 system 블록에도 부착(4014-4031).
  - explicit: 마지막 사용자(`isHumanUserMessage`) 메시지의 마지막 cacheable 블록(문자열이면 `[{type:"text",text,cache_control}]`로 변환), 그리고 그 이전 assistant 중 최신 하나의 마지막 cacheable 블록에 부착(3956-4004).
  - 오류 복구: 400류 "cache breakpoint 초과"이면 예산을 2→1→0으로 낮춰 재시도(3313-3342).
- 오류 시 요청 수정 재시도(스트림 첫 토큰 이전, `!fallbackManaged && !disableProviderRetries`): strict 문법 과대(`isAnthropicStrictGrammarTooLargeError`) → strict 끔; 강제 tool_choice 미지원 → `tool_choice` 제거 + `toolChoiceIncapability` 이벤트 방출(`resolvedLevel:"auto"`) (3070-3119); fast 모드 거부 → `speed` 제거(~3300); 이미지 처리 불가 → 최대 `ANTHROPIC_MAX_IMAGE_OMISSION_REPAIRS`회 이미지 생략(3125~); thinking 재생 거부 → 최대 `ANTHROPIC_MAX_THINKING_REPAIRS=1`회 thinking 제거 재전송(374). 이 재시도들은 `providerRetryAttempt=0`으로 리셋.

### 4.2 OpenAI Chat Completions (`openai-completions`) — `ai/src/providers/openai-completions.ts`

**엔드포인트**: SDK `client.chat.completions.create(params,{signal}).withResponse()` → `POST {baseURL}/chat/completions` (덤프 URL `buildRequestUrl(requestBaseUrl,"chat/completions",requestQuery)` [O] 664). `baseURL`: 프로바이더 `openai`면 `resolveOpenAIProviderBaseUrl(model.baseUrl, authCredentialType, endpointConfiguration)`, 그 외 `model.baseUrl`; URL의 쿼리는 분리 후 각 요청에 재부착(1551-1554 및 `splitBaseUrlQuery`). OpenAI 키 없으면 오류 `OpenAI API key is required. Set OPENAI_API_KEY environment variable or pass it as an argument.`(1502).

**헤더** [O] 1509-1548: `model.headers` ⊕ `extraHeaders`; openrouter는 `User-Agent: Gajae-Code/<ver>`, `HTTP-Referer: https://gaebal-gajae.dev/`, `X-OpenRouter-Title: Gajae-Code`, `X-OpenRouter-Categories: cli-agent`, `X-OpenRouter-Cache: true`, `X-OpenRouter-Cache-TTL: 3600`; `compat.sendSessionHeaders`이고 sessionId 있으면 `session_id`, `x-session-id`; kimi-code/alibaba-token-plan/requestTransform은 별도 헤더 병합. SDK `maxRetries: resolveRetryBudget(requestMaxRetries, 5)`, `timeout: resolveOpenAISdkRequestTimeoutMs(...)`(1645-1655).

**본문 `buildParams`** [O] 1668-1942:
```json
{"model":"gpt-4o","messages":[{"role":"system","content":"..."},{"role":"user","content":"hi"}],"stream":true,
 "stream_options":{"include_usage":true},"store":false,"max_completion_tokens":32000,
 "tools":[{"type":"function","function":{"name":"read","description":"...","parameters":{...},"strict":true}}],
 "tool_choice":"auto","reasoning_effort":"high"}
```
- `model` = `model.wireModelId ?? (fireworks/firepass 변환 | model.id)`(1694-1700).
- `stream_options.include_usage=true` (`compat.supportsUsageInStreaming!==false`; Cerebras는 false)(1708). `store:false`는 `compat.supportsStore`(비표준 호스트는 false)(1712).
- max tokens 필드: `compat.maxTokensField` — `max_tokens`(mistral·chutes·fireworks·직접 DeepSeek) 또는 `max_completion_tokens`(기본)(1716-1722; compat 365-366). `effectiveMaxTokens = options.maxTokens ?? (Kimi면 model.maxTokens)`. 값이 falsy면 필드 생략.
- 샘플링: `temperature, top_p, top_k, min_p, presence_penalty, repetition_penalty, frequency_penalty`; `stop` = 1개면 문자열, 아니면 앞 4개 배열(1742-1745). 서비스 티어: `flex|scale|priority`→`service_tier`, `ultrafast`는 모델 지원 시만(1749-1767).
- tools: `context.tools?.length`면 `convertTools`(2488-2531): `{type:"function",function:{name,description:tool.description||"",parameters,strict?:true}}`; 스키마는 `flattenToolRootCombinators(toolWireSchema(tool))` 후 strict 적용 시 `adaptSchemaForStrict`. `toolStrictMode`(`all_strict`|`mixed`|`none`; 기본 compat은 Cerebras만 all_strict, 나머지 mixed, 400/422 + `/wrong_api_format|mixed values for 'strict'|tool[s]?\b.*strict|\bstrict\b.*tool/i`이면 `none`으로 1회 재시도, 2533-2550). `context.tools===undefined`이고 히스토리에 도구 이력이 있으면 `tools: []`(1773-1782). `tool_choice:"none"`인데 tools가 비면 `tool_choice` 삭제(1799-1809).
- tool_choice 매핑 `mapToOpenAICompletionsToolChoice` [O] `ai/src/utils/tool-choice.ts:46-55`: `any`→`"required"`; `auto|none|required` 그대로; 이름 지정→`{type:"function",function:{name}}`.
- **추론 매핑**(우선순위 순, 1811-1871): MiniMax toggle → `thinking:{type:"disabled"|"adaptive"}`; `thinkingFormat==="zai"`(zai/moonshot-kimi) → `thinking:{type:enabled|disabled}`; `"qwen"` → `enable_thinking:boolean`; `"qwen-chat-template"` → `chat_template_kwargs:{enable_thinking, reasoning_effort?}`; `"openrouter"` → `reasoning:{effort}` 또는 `{enabled:false}`; 기본(`"openai"` + `compat.supportsReasoningEffort`) → `reasoning_effort = reasoningEffortMap[effort] ?? effort`; `disableReasoning`이면 `getSupportedEfforts(model)[0]`(최소 레벨)로 설정(없으면 `Model <provider>/<id> has no supported reasoning efforts`). `reasoningEffortMap` 예: DeepSeek `minimal|low|medium|high→"high"`, `xhigh|max→"max"`(332-340); Fireworks `minimal→"none"`(341-346); groq `qwen/qwen3-32b` 전부 `"default"`(314-322). `supportsReasoningParams=false`(copilot 등)이면 `reasoning*`, `thinking`, `enable_thinking`, `chat_template_kwargs` 전부 삭제(1933-1939). `compat.extraBody`는 `max_tokens*`/`max_output_tokens`/`tool_choice`(조건부) 제외하고 `Object.assign`(1889-1911). 직접 DeepSeek reasoning은 `extraBody={thinking:{type:"enabled"}}`(compat 399).
- `messages` = `convertMessages`(2070-2486):
  - system 프롬프트: `model.reasoning && compat.supportsDeveloperRole`이면 role `developer`, 아니면 `system`. `supportsMultipleSystemMessages`면 항목별 메시지, 아니면 `\n\n` 결합(2127-2149).
  - user/developer: developer는 `supportsDeveloperRole`이 아니면 `user`로. 이미지: `{type:"image_url",image_url:{url:"data:<mime>;base64,<data>"}}`; 비전 불가면 `NON_VISION_IMAGE_PLACEHOLDER` 텍스트.
  - assistant: 텍스트는 비어있지 않은 블록 `join("")`; `content`는 텍스트 없으면 `null`(`requiresAssistantAfterToolResult`면 `""`). thinking은 `requiresThinkingAsText`(Mistral)면 텍스트로 앞에 붙이고, `requiresReasoningContentForToolCalls`(Kimi·DeepSeek reasoning·OpenRouter reasoning)면 첫 thinking의 `thinkingSignature`(허용: `reasoning_content|reasoning|reasoning_text`) 필드명으로 메시지에 부착, 없으면 `""` 또는 합성 `"."`(2245-2349). `tool_calls`: `{id, type:"function", function:{name, arguments: serializeToolArguments(arguments)}}`(`serializeToolArguments`: 객체면 `JSON.stringify(sanitizeJsonStrings)`, 문자열이면 파싱→객체일 때만 재직렬화, 그 외 `"{}"`, 206-228). `thoughtSignature`가 JSON이면 `reasoning_details` 배열로. 내용·tool_calls·reasoning 모두 없으면 메시지 생략(2392-2394).
  - tool id 정규화(2077-2092): Mistral은 영숫자만 9자(부족하면 `ABCDEFGHI`로 패딩, 154-167); `|` 포함 시 앞부분을 `[^a-zA-Z0-9_-]→_` 후 40자; provider `openai`는 40자 절단; 빈 값이면 `call_<Bun.hash(...).toString(36)>`.
  - toolResult: 연속 toolResult를 순서대로 `{role:"tool", content: <텍스트 join("\n") 또는 "(see attached image)" 또는 "">, tool_call_id}`; `requiresToolResultName`(Mistral)이면 `name` 추가. 이미지(비전 가능)는 모은 뒤 **뒤에 별도 user 메시지** `[{type:"text",text:"Attached image(s) from tool result:"}, ...image_url]` 추가(2396-2474).
- 기타: OpenRouter `provider` 라우팅(1874), Vercel gateway `providerOptions`(1879-1887), `applyOpenAIRequestTransformBody`(1932).
- Compat 기본값 요약 [O] `ai/src/openai-completions-compat.ts:349-401`: `supportsStore=!isNonStandard`, `supportsDeveloperRole=!isNonStandard`, `supportsMultipleSystemMessages=<default>`, `supportsReasoningEffort`는 감사된 호스트(`AUDITED_REASONING_EFFORT_HOST_SUFFIXES`, 6-41)에서만, `thinkingFormat` 기본 `"openai"`, `reasoningContentField:"reasoning_content"`, `requiresAssistantAfterToolResult:false`, `toolStrictMode: isCerebras?"all_strict":"mixed"`. (`isNonStandard` 정의 및 `supportsMultipleSystemMessagesDefault` 값은 [U]).

### 4.3 OpenAI Responses (`openai-responses`) — `ai/src/providers/openai-responses.ts`, `openai-responses-shared.ts`

**엔드포인트**: SDK `client.responses.create(params,{signal}).withResponse()` → `POST {baseURL}/responses`(`buildRequestUrl(requestBaseUrl,"responses",requestQuery)`, 374). 기본 baseUrl: provider `openai`이고 비어있으면 `OPENAI_DEFAULT_BASE_URL`(584-586; 실제 값은 [U]). 이미지 전용 모델이면 오류 `IMAGE_ONLY_CHAT_MESSAGE`(상수 원문 [U]) (330).

**헤더** [O] 569-609: `model.headers ⊕ extraHeaders`; Copilot은 동적 헤더(`buildCopilotDynamicHeaders`) 병합 후 baseUrl을 `resolveGitHubCopilotBaseUrl`로 교체; 세션 어피니티 조건(`shouldSendOpenAIResponsesSessionHeaders`)에서 `session_id`, `x-client-request-id`에 캐시 세션 id. 캐시 세션 id = `normalizeOpenAIResponsesPromptCacheKey(options.sessionId)`: 64자 이하면 그대로, 초과면 `pc_<Bun.hash(wellFormed).toString(36)>`(138-143).

**본문 `buildParams`** [O] 658-761:
```json
{"model":"gpt-5","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}],"instructions":"...","stream":true,
 "prompt_cache_key":"sess-1","prompt_cache_retention":"24h","store":false,"stream_options":{"include_obfuscation":false},
 "max_output_tokens":32000,"tools":[{"type":"function","name":"read","description":"...","parameters":{...},"strict":true}],
 "tool_choice":"auto","include":["reasoning.encrypted_content"],"reasoning":{"effort":"medium","summary":"auto"}}
```
- `model = model.wireModelId ?? model.id`; `store:false` 고정; `stream_options:{include_obfuscation:false}`는 provider `openai`일 때만(715).
- `prompt_cache_retention`: `cacheRetention==="long"` && baseUrl이 기본 OpenAI일 때만 `"24h"`, 아니면 생략(128-136).
- 시스템 프롬프트: `model.reasoning && ((provider==="openai"&&!baseUrl)||supportsDeveloperRole(baseUrl||model))`이면 `input` 앞에 `{role:"developer",content:text}` 항목들, 아니면 `instructions = systemPrompts.join("\n\n")`(683-703). `supportsDeveloperRole`: 공식 OpenAI 호스트·Azure·Copilot 계열만 true(786-800).
- 공통 샘플링 `applyCommonResponsesSamplingParams`(shared 1291-1317): `max_output_tokens=options.maxTokens`, `temperature, top_p, top_k, min_p, presence_penalty, repetition_penalty`, 서비스 티어(`flex|scale|priority|ultrafast`).
- tools: `convertTools(tools, strictMode, model)`(955-991): 일반 `{type:"function",name,description,parameters,strict}`; `apply_patch` 자유형(`model.applyPatchToolType==="freeform"` && `tool.customFormat`)이면 `{type:"custom",name: customWireName??name, description, format:{type:"grammar",syntax,definition}}` — custom 도구가 있으면 `parallel_tool_calls=false`(750-752). 예약 이름(opencode-go/zen의 `web_search`)은 선언에서 제외(945-958). strict 지원은 provider `openai|azure|github-copilot` 또는 기본 OpenAI/Azure URL(774-784).
- tool_choice `mapToOpenAIResponsesToolChoice` [O] `ai/src/utils/tool-choice.ts:74-83`: `any→"required"`, `auto|none|required` 그대로, 이름 지정→`{type:"function",name}`(freeform 도구면 `{type:"custom",name}`, 909-923).
- **추론** `applyResponsesReasoningParams` [O] shared 1329-1360: `model.reasoning`이면 항상 `include:["reasoning.encrypted_content"]`; 제어 가능 모델이면 `options.reasoning` 또는 `reasoningSummary !== undefined`일 때 `reasoning={effort: map(요청 ?? "medium"), summary: (reasoningSummary===null? 생략 : reasoningSummary||"auto")}`; 그렇지 않고 모델명이 `gpt-5`로 시작하면 입력에 `{role:"developer",content:[{type:"input_text",text:"# Juice: 0 !important"}]}` 추가. `hideThinkingSummary`는 `reasoningSummary:null`로 전달(stream.ts:1315).
- `input` = `convertConversationMessages`(802-895) → `repairOrphanResponsesToolOutputs`:
  - user: `[{type:"input_text",text}]` / 이미지 `{type:"input_image",detail:"auto",image_url:"data:<mime>;base64,<data>"}` (shared 266-299).
  - assistant: 네이티브 재생(`providerPayload.type==="openaiResponsesHistory"`의 `items`를 그대로, `dt`가 true면 이어붙이고 아니면 전체 치환) 가능하면 사용, 아니면 변환 `convertResponsesAssistantMessage`(shared 301-375): thinking은 `thinkingSignature`를 `JSON.parse`해 reasoning item으로, text는 `{type:"message",role:"assistant",content:[{type:"output_text",text,annotations:[]}],status:"completed",id,phase}`(id는 `textSignature`에서; 64자 초과면 `msg_<hash>`; 없으면 `msg_<index>`), toolCall은 `{type:"function_call",id,call_id,name,arguments:JSON.stringify(sanitizeJsonStrings(arguments))}`(custom이면 `{type:"custom_tool_call",id,call_id,name:customWireName,input}`).
  - toolResult: 모아서 `appendResponsesToolResultMessages`: `{type:"function_call_output",call_id,output}`(custom은 `custom_tool_call_output`); 텍스트 없으면 `"(see attached image)"`; 이미지는 배치 끝에 하나의 user 메시지 `[input_text "Attached image(s) from tool result:", input_text "call_id=<id>", input_image ...]`로(shared 377-484). `strictResponsesPairing`(Azure/Copilot 기본 true)이면 알려진 call_id 없는 결과 건너뜀.
  - tool id: 내부 `ToolCall.id`는 `"<call_id>|<item_id>"`(shared 93-96); 정규화 `normalizeResponsesToolCallId`(`ai/src/utils.ts:86-99`): 둘 다 있으면 call_id는 접두 유지·64자 절단, item_id는 `fc_`/`ctc_` 접두 정규화; 하나뿐이면 `call_<Bun.hash>` / `<prefix>_<hash>`. 이종 프로바이더 id는 `callId|fc_<hash>`로 변환(shared 98-120).
- 타임아웃/재시도: 4.4·6장.

### 4.4 Azure/Codex 등
`azure-openai-responses`, `openai-codex-responses`는 `mapOptionsForApi`(stream.ts:1318-1330)에서 동일한 옵션 형태로 분기됨 [O]; 어댑터 본체는 미조사 [U].

---

## 5. 프로바이더별 SSE 응답 파싱

### 5.1 SSE 파서(공통) [O] `utils/src/stream.ts:420-496`, `ai/src/utils/sse-debug.ts`
- `readSseEvents(stream, signal?, options?: {maxEventBytes?, maxTotalBytes?})`: 바이트 라인 분리(LF, 직전 CR 제거), 빈 줄에서 이벤트 디스패치. 필드는 `event:`와 `data:`만 해석(`id`,`retry` 무시), `:`로 시작하는 줄은 주석(raw에만 보존), `:` 뒤 선행 공백 1개 제거, 여러 `data:`는 `\n`으로 결합, 종료 시 남은 이벤트 flush. 한도 초과 시 오류 `SSE event exceeds size limit` / `SSE stream exceeds size limit`. signal이 abort된 상태의 예외는 조용히 종료(493). 출력 `ServerSentEvent {event: string|null, data: string, raw: string[]}`.
- `readSseJson`: `data===""`는 건너뛰고 `data==="[DONE]"`이면 종료, 나머지 `JSON.parse(data)`(255-270).
- OpenAI 계열은 SDK 스트림 사용(SDK가 `[DONE]`/JSON 파싱); Anthropic은 `iterateAnthropicEvents`(`ai/src/providers/anthropic.ts:1711-1760`)가 직접 파싱: `event: error` → `new Error(sse.data)`에 provider 진단 부착해 throw; `event: ping` → `{type:"ping"}`; `ANTHROPIC_MESSAGE_EVENTS`에 없는 이벤트는 무시; 나머지는 `parseJsonWithRepair`(실패 시 `repairJson`)로 JSON화.
- 디버그 관찰자 `notifyRawSseEvent`는 예외를 삼켜 생성에 영향 없음(`ai/src/utils/sse-debug.ts:9-21`).

### 5.2 부분 JSON 처리 [O] `ai/src/utils/json-parse.ts`
- `parseStreamingJson(partial)`(581-597): `trimStart` 후 빈 값이면 `{}`; `JSON.parse` 시도 → 실패 시 `repairJson` 후 `partialParse`(partial-json 파서)로 관대 파싱 → 모두 실패 시 `{}`. 항상 객체 반환.
- `isCompleteJson(text)`(606-615): trim 후 빈 값은 true(인자 없는 도구 호출 허용), 엄격 `JSON.parse` 성공 여부.
- `parseJsonWithRepair`(562-572): `JSON.parse` 실패 시 `repairJson`(144~, 문자열 내부 제어문자·잘못된 이스케이프 등 수리) 결과가 다르면 재파싱, 아니면 원 오류 throw. `repairJson` 세부 규칙 [U].
- 누적 규칙: 각 delta마다 `partialJson += delta; arguments = parseStreamingJson(partialJson)`로 **델타마다 arguments를 갱신**하고 `toolcall_delta{delta}`를 푸시.

### 5.3 Anthropic SSE → 내부 이벤트 [O] `ai/src/providers/anthropic.ts:2614-2972`
| Anthropic 이벤트 | 처리 |
|---|---|
| `ping` | 무시(진행 판정 predicate에서만 사용) |
| `message_start` | 최초 1회: `output.responseId=message.id`; usage ← `input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens`(각 `||0`); `applyAnthropicUsageExtras`; `totalTokens=input+output+cacheRead+cacheWrite`; `calculateCost` |
| `content_block_start` text | `{type:"text",text:"",index}` push → `text_start` |
| `content_block_start` thinking | `{type:"thinking",thinking:"",thinkingSignature:"",index}` → `thinking_start`(+요약 모드면 `reasoning_summary_start`) |
| `content_block_start` redacted_thinking | `{type:"redactedThinking",data}` push(이벤트 없음) |
| `content_block_start` tool_use | `input`은 객체여야 함(아니면 `Anthropic tool_use started with non-object arguments`); `{type:"toolCall",id,name(OAuth면 `proxy_` 제거),arguments:input,partialJson:"",index}` → `toolcall_start` |
| `content_block_delta` `text_delta` | `block.text += text` → `text_delta` |
| `thinking_delta` | `block.thinking += ...` → `thinking_delta`(요약 모드면 `reasoning_summary_delta`) |
| `input_json_delta` | `partialJson += partial_json`; `arguments = parseStreamingJson`; `toolcall_delta`. 문자열이 아니면 throw `Anthropic stream sent a non-string input_json_delta tool-argument increment; failing the turn instead of assembling wrong tool arguments` |
| `signature_delta` | `thinkingSignature += signature` (이벤트 없음) |
| `content_block_stop` | text→`text_end`; thinking→(요약 모드: `summaryText/provenance="summary"` 기록 후 `reasoning_summary_end`) + `thinking_end`; tool_use→`isCompleteJson(partialJson)` 아니면 `incompleteArguments=true, incompleteArgumentsReason="truncated"`; `partialJson.trim()`이면 `parseStreamingJson` 결과가 객체여야 함(아니면 `Anthropic tool_use completed with non-object arguments`), `captureUnicodeEscapeEvidence`; `partialJson` 삭제 → `toolcall_end{toolCall}` |
| `message_delta` | `stop_reason` → `mapStopReason`; 안전 정지(`refusal`/`sensitive` 또는 `stop_details.type`)면 `stopReason="error"`, `errorMessage = "Refusal (<category>): <explanation>"` / `"Refusal"` / `"Refusal (no details provided)"` / `"Content flagged by safety filters"`; usage는 `!= null`인 필드만 덮어쓰기(input/output/cacheRead/cacheWrite), `totalTokens` 재계산, `calculateCost` |
| `message_stop` | 종료 신호 |
- `content_block` 인덱스는 Anthropic `index` ↔ `output.content` 위치 매핑(`blocksByAnthropicIndex`); 활성 인덱스 재사용 시 `Anthropic stream reused an active content block index`(양쪽 tool 블록에 `incompleteArgumentsReason="ambiguous"`).
- **정지 이유 매핑** `mapStopReason` [O] 4949-4969: `end_turn→stop`, `max_tokens→length`, `tool_use→toolUse`, `refusal→error`, `pause_turn→stop`, `stop_sequence→stop`, `sensitive→error`, 그 외 throw `Unhandled stop reason: <값>`.
- 봉투 검증: `message_start` 이전 이벤트는 무시 가능 접두 이벤트만 허용, 아니면 `received <type> before message_start`; `message_stop` 후 이벤트는 `received event after message_stop`; 종료 시 `stream ended before message_start` / `stream ended before terminal stop signal`(`createAnthropicStreamEnvelopeError`, 접두사 상수 `ANTHROPIC_STREAM_ENVELOPE_ERROR_PREFIX` 값은 [U]) (2641-2674, 2982-2987).
- 종료 후 정리(3441-3460): 미종결 tool 블록은 `incompleteArguments=true, reason="truncated"`로 `arguments` 파싱 후 `partialJson` 삭제. `output.duration`, `output.ttft`(첫 `content_block_start` 시각) 기록, `done{reason:output.stopReason, message}` 푸시(3461-3484).
- 오류 처리(3485-3513): `stopReason = 호출자abort ? "aborted" : "error"`, `errorStatus=extractHttpStatusFromError`, `transportFailure`, `errorMessage`(로컬 중단 사유 > `finalizeAnthropicErrorMessage`), `rewriteCopilotError`; `error{reason, error:output}`.
- 사용량 계산: **`totalTokens = input + output + cacheRead + cacheWrite`**(`input_tokens`는 캐시 제외분) [O] 2663-2664, 2966-2967.

### 5.4 OpenAI Chat Completions SSE → 내부 이벤트 [O] `ai/src/providers/openai-completions.ts:1118-1360`
청크(`ChatCompletionChunk`)마다:
1. `responseServiceTier` 반영, `output.responseId ||= chunk.id`.
2. `chunk.usage`가 있으면 `applyUsage`; 없고 `choice.usage`가 있으면 그것(1138-1149). `applyUsage`는 `parseChunkUsage` 결과의 `totalTokens >= output.usage.totalTokens`일 때만 교체(1098).
3. `choice = chunk.choices[0]`. `choice.finish_reason`이 있으면 `mapStopReason`(안전: `content_filter`면 provider safety stop).
4. `delta.refusal`(문자열) → 텍스트 델타 + safety stop(`Provider returned a safety refusal`).
5. `delta.content`: 문자열 또는 파트 배열(`normalizeStreamingContentText`, 181~, 텍스트 파트만 결합). MiniMax는 `<think>/<thinking>` 태그 파싱, DeepSeek(nvidia/deepseek 호스트)는 템플릿 토큰(`<｜…｜>`) 제거, Kimi는 텍스트로 새어나온 tool call 복구(healer). 일반 경로는 `text_start`(블록 전환 시) → `text_delta`.
6. 추론 델타: `reasoning_content`, `reasoning`, `reasoning_text` 중 **처음으로 비어있지 않은 필드** 하나만 사용(1203-1221). `thinking_start`(블록/서명 전환 시) → `thinking_delta`; `thinkingSignature`=필드명.
7. `delta.tool_calls[]`: `currentBlock`이 toolCall이 아니거나 `toolCall.id`가 다르면 새 블록 `{type:"toolCall",id: id||"",name: function.name||"",arguments:{},partialArgs:""}` + `toolcall_start`; `function.name`/`id` 갱신; `function.arguments`를 `partialArgs`에 누적하고 `arguments=parseStreamingJson(partialArgs)`; 매 청크 `toolcall_delta{delta}`(1223-1259). 블록 종료 `finishCurrentBlock`: text/thinking은 `*_end`, toolCall은 `parseStreamingJson` 후 `toolcall_end`(817-833).
8. `delta.reasoning_details[]` 중 `type:"reasoning.encrypted"`이고 `id`,`data`가 있으면 같은 id의 toolCall에 `thoughtSignature = JSON.stringify(detail)`(1261-1273).
- 스트림 종료 후(1300-1402): 태그 버퍼 flush, 반복 가드 finalize(thinking 기본 임계 `DEFAULT_REPETITION_THRESHOLD=12`, 텍스트 기본 비활성; 트립 시 `stopReason="error"`, `errorCode=REPETITION_GUARD_ERROR_CODE`), Kimi healed tool call이 있고 `stop`이면 `toolUse`로 승격(1340-1346), `stopReason==="length"`이고 마지막 tool 인자 미완이면 `incompleteArguments=true, reason="truncated"`(1353-1359), 오류 정지면 `throw new Error(errorMessage || "Provider returned an error stop reason")`. **빈 응답 감지** `isEmptyOpenAICompletionsResponse`(513-529): 명시적 usage 보고가 있고 모든 토큰 0, `stopReason==="stop"`, content 없음이면 `stopReason="error"`, `errorMessage="Provider returned an empty response with zero token usage"`, `transportFailure={kind:"transport",providerCode:EMPTY_RESPONSE_PROVIDER_CODE}`.
- **정지 이유 매핑** `mapStopReason` [O] 2551-2575: `null→stop`; `stop|end→stop`; `length→length`; `function_call|tool_calls→toolUse`; `content_filter→error("Provider finish_reason: content_filter")`; `network_error→error("Provider finish_reason: network_error")`; 그 외 `error("Provider finish_reason: <값>")`.
- **사용량 계산** `parseChunkUsage` [O] 1975-2028: `cachedTokens = usage.cached_tokens ?? prompt_tokens_details.cached_tokens ?? prompt_cache_hit_tokens ?? 0`; `cacheWrite = prompt_tokens_details.cache_write_tokens ?? 0`(OpenRouter, prompt_tokens에 **포함**); `input = max(0, prompt_cache_miss_tokens ?? prompt_tokens - cachedTokens - cacheWrite)`; `output = completion_tokens`(`reasoning_tokens`는 부분집합이므로 합산 안 함, `reasoningTokens`로만 기록); `totalTokens = max(input+output+cacheRead+cacheWrite, total_tokens)`; 서비스 티어 비용 배수 `flex 0.5, priority 2, ultrafast 6`(1962-1973 / shared 490-501).
- 네트워크 오류 재시도: 청크 `finish_reason==="network_error"`이고 `!fallbackManaged && !disableProviderRetries`이고 아직 재생-안전(텍스트/툴 델타 방출 전)하면 최대 `OPENAI_COMPLETIONS_NETWORK_ERROR_RETRY_MAX_RETRIES=3`회(`resolveRetryBudget(streamMaxRetries,3)`), 지연 `2000 * 2^(attempt-1)` ms(478-479, 753-801).

### 5.5 OpenAI Responses SSE → 내부 이벤트 [O] `ai/src/providers/openai-responses-shared.ts:509-1113`
진행 이벤트 집합 `OPENAI_RESPONSES_PROGRESS_EVENT_TYPES`(40-59): `response.created, response.output_item.added, response.reasoning_summary_part.added, response.reasoning_summary_text.delta, response.reasoning_summary_part.done, response.reasoning_text.delta, response.content_part.added, response.output_text.delta, response.refusal.delta, response.function_call_arguments.delta, response.function_call_arguments.done, response.custom_tool_call_input.delta, response.custom_tool_call_input.done, response.output_item.done, response.completed, response.incomplete, response.failed, error` (idle 타이머 갱신 판정용).

| 이벤트 | 처리 |
|---|---|
| `response.created` | `output.responseId = response.id` |
| `response.output_item.added` | 첫 토큰 콜백. `reasoning`→`{type:"thinking",thinking:"",itemId}` + `thinking_start`; `message`→`{type:"text",text:""}` + `text_start`; `function_call`→`{type:"toolCall",id:"<call_id>|<item_id>"(없으면 fc_<hash>),name,arguments:{},partialJson:""}` + `toolcall_start`; `custom_tool_call`→`arguments:{input},customWireName=name,partialJson=input` + `toolcall_start` |
| `response.reasoning_summary_part.added` | summary 배열에 part push; 최초면 `reasoning_summary_start` |
| `response.reasoning_summary_text.delta` | `thinking += delta`, `summaryBuffer`, `reasoning_summary_delta` |
| `response.reasoning_summary_part.done` | `"\n\n"`을 thinking/summary에 추가하고 `reasoning_summary_delta{delta:"\n\n"}` |
| `response.reasoning_text.delta` | `thinking += delta`, `rawBuffer`, `thinking_delta` |
| `response.content_part.added` | message item content에 `output_text|refusal` part push |
| `response.output_text.delta` / `response.refusal.delta` | `text += delta` → `text_delta` (refusal도 텍스트로) |
| `response.function_call_arguments.delta` | `partialJson += delta`, `arguments=parseStreamingJson`, `toolcall_delta` |
| `response.function_call_arguments.done` | `partialJson = event.arguments` (이벤트 없음) |
| `response.custom_tool_call_input.delta/done` | `arguments={input: partialJson}` |
| `response.output_item.done` | `onOutputItemDone(item)`(네이티브 히스토리용 원본 수집). reasoning: `thinkingSignature=JSON.stringify(item)`, summary/raw 텍스트 조합 `provenance`(summary/raw/mixed), `thinking = provenance==="raw" ? raw : (summary||raw)`, `reasoning_summary_end`(요약 있을 때) + `thinking_end`; message: `text = content parts 결합`, `textSignature=encodeTextSignatureV1(id,phase)`(=`{"v":1,"id":"msg_x","phase":"final_answer"}` JSON), `text_end`; function_call: 스트림 인자와 최종 인자 비교 → `isCompleteJson`·객체 여부·충돌(`isEquivalentJsonPayload`로 동치 판정) 검사, 불완전이면 `incompleteArguments=true`, 이유 `ambiguous|conflicting|malformed`, `toolcall_end`; custom_tool_call: `arguments={input: raw}` + `toolcall_end` |
| `response.completed` / `response.incomplete` | 종결 표식 `sawTerminalEvent`. `populateResponsesUsageFromResponse` + `calculateCost` + 티어 배수. `stopReason`: `incomplete`면(status가 failed/cancelled가 아니면) `length`, 그 외 `mapOpenAIResponsesStopReason(status)`; `length`이고 `incomplete_details.reason==="content_filter"`면 `errorMessage = "Provider reported content_filter: the response was stopped by content filtering, not an output-token limit."`; status가 failed/cancelled면 `"<code|unknown>: <message|no message>"` / `"incomplete: <reason>"` / `"status_details: <reason>"` / `"Unknown error (no error details in response)"` 로 throw. 이후 tool call이 있고 `stop`이면 `toolUse`로 승격; 미종결 tool은 `flagTruncatedToolCalls`(1032-1097) |
| `error` | throw `Error Code <code>: <message>` (`upstream_stream_interrupted` 코드) |
| `response.failed` | `sawTerminalEvent=true`, 위와 같은 메시지 구성으로 throw |
- 항목 식별: `id:`/`call:`/`idx:` 3종 키 맵 + `lastKey` 폴백(`resolveEntry`, 556-591); id와 call_id 충돌 시 `ambiguousIdentity`로 표시해 인자 불완전 처리.
- **정지 이유** `mapOpenAIResponsesStopReason` [O] 1230-1248: `completed→stop`, `incomplete→length`, `failed|cancelled→error`, `in_progress|queued→stop`, 미정의 undefined→`stop`.
- **사용량** `populateResponsesUsageFromResponse` [O] 1363-1399: `cached = input_tokens_details.cached_tokens||0`; `cacheWrite = input_tokens_details.cache_write_tokens`(유효 정수·`cached+cacheWrite<=input_tokens`일 때만, 아니면 0); `input = max(0, input_tokens - cached - cacheWrite)`; `output = output_tokens`; `totalTokens = total_tokens||0`; `reasoningTokens = output_tokens_details.reasoning_tokens`(>0일 때만).
- 후처리 `streamOpenAIResponses` [O] openai-responses.ts:455-492: `sawTerminalEvent`가 false면 throw `unexpectedResponsesStreamEndError()`(에러 코드 `RESPONSES_STREAM_FAILURE_CODE="upstream_stream_interrupted"`, shared 1123-1142; 문구 [U]); `output.providerPayload = createOpenAIResponsesHistoryPayload(provider, nativeOutputItems)`; OpenCode-Go 빈 완료 응답이면 `Provider returned an empty response with zero token usage`. 오류 시 `invalid_prompt` 판정이면 `transportFailure.providerCode="invalid_prompt"`(514-523).

---

## 6. 재시도·오버플로·타임아웃

### 6.1 HTTP 상태/오류 분류 [O] `utils/src/fetch-retry.ts`
- `isRetryableStatus(status)` = `status >= 500 || status === 408 || status === 429` (274-276).
- `extractHttpStatusFromError`(217-268): 오류 객체의 `status`/`statusCode`/`response.status`(숫자 또는 숫자 문자열, 100~599) → 메시지 정규식 `/\berror\s*[:=]\s*(\d{3})\b/i`, `/error\s*\((\d{3})\)/i`, `/status\s*[:=]?\s*(\d{3})/i`, `/\bhttp\s*(\d{3})\b/i`, `/\b(\d{3})\s*(?:status|error)\b/i` → `cause` 재귀(깊이 ≤2).
- `isRetryableError(error)`(298-312) 순서: ① `name==="AbortError"` 또는 메시지 `/timeout|timed out|aborted/i` → true; ② 상태가 있으면 retryable이면 true, 4xx 비재시도면 false; ③ 메시지 `/invalid|validation|bad request|unsupported|schema|missing required|not found|unauthorized|forbidden/i`면 false; ④ `socket connection (was )?closed unexpectedly` 또는 `/overloaded|rate.?limit|too many requests|service.?unavailable|server error|internal error|connection.?error|unable to connect|fetch failed|network error|stream stall|other side closed/i`면 true.
- `fetchWithRetry`(125-167): 기본 `maxAttempts=5`, `maxDelayMs=60_000`, 기본 지연 `500 * 2^attempt` ms(속성 `defaultDelayMs`로 숫자/배열/함수 대체 가능), 타이머 상한 `2_147_483_647`. 네트워크 오류는 `fetch failed`+cause를 `Network error: <cause>`로 래핑, signal abort면 `Request was aborted`. 재시도 가능 상태면 힌트(`extractRetryHint(response)` 헤더 우선, 없으면 본문) 사용, 힌트 > `maxDelayMs`면 **재시도하지 않고 응답 반환**. 이 래퍼는 codex/bedrock/ollama/gemini-cli 용(openai·anthropic SDK 경로는 비사용 — `ai/src/providers/openai-bounded-rate-limits.ts:15-18`).
- `extractRetryHint`(29-76): 헤더 `retry-after`(초 또는 HTTP 날짜), `x-ratelimit-reset`(epoch 초, 미래만), `x-ratelimit-reset-after`(초); 본문 정규식 `reset after (?:(\d+)h)?(?:(\d+)m)?(\d+(?:\.\d+)?)s`, `Please retry in ([0-9.]+)(ms|s)`, `"retryDelay":\s*"([0-9.]+)(ms|s)"`, `try again in\s+(\d+(?:\.\d+)?)\s*(ms|s)(?:ec)?`.
- `getRetryAfterMsFromHeaders`(`ai/src/utils/retry-after.ts:19-29`): `retry-after`(양수 초 올림 ms 또는 날짜), `x-ratelimit-reset-ms`, `x-ratelimit-reset` 중 최댓값; 값 크기에 따라 epoch(ms>1e12, 초>1e9)와 상대값 구분(82-110). `formatErrorMessageWithRetryAfter`는 메시지에 ` retry-after-ms=<ms>` 부착(5-17).

### 6.2 SDK 레벨 재시도 [O]
- OpenAI/Anthropic SDK `maxRetries = resolveRetryBudget(options.requestMaxRetries, 5)`; `resolveRetryBudget(value, fallback)` = 미정/비유한이면 `fallback`, 아니면 `max(0, floor(value))` (`ai/src/utils/retry-budget.ts:1-4`). `fallbackManaged`이면 0.
- **사용량 소진 429는 재시도 금지**: OpenAI — 본문 `/monthly usage limit|usage limit reached|usage_limit_reached|out_of_credits|insufficient_quota|quota[ _]?exceeded/i` 이거나 retry-after가 상한(기본 `OPENAI_RETRY_DELAY_CAP_MS=60_000`, 옵션 `maxRetryDelayMs`; 0이면 비활성) 초과 → 응답 헤더에 `x-should-retry: false` 설정(`ai/src/providers/openai-bounded-rate-limits.ts:4-57`). Anthropic — 헤더 `anthropic-ratelimit-unified-overage-disabled-reason: out_of_credits`, retry-after > 상한(`ANTHROPIC_RETRY_DELAY_CAP_MS=60_000`), 또는 본문 `rate_limit_error` + (`request would exceed your account.?s rate limit` | `out_of_credits`) → 동일하게 `x-should-retry:false`(`ai/src/providers/anthropic.ts:1514,1559-1607`).
- 첫 토큰 이전의 Copilot `400 model_not_supported`: `callWithCopilotModelRetry` 최대 `COPILOT_MODEL_RETRY_MAX_ATTEMPTS=3`회, 대기 `400 * (attempt+1)` ms(= 400, 800); 대상 오류는 `model_not_supported` 또는 `isRetryableError`; `fallbackManaged`/`requestMaxRetries===0`/`disableProviderRetries`면 비적용 [O] `ai/src/utils/retry.ts:17-67`.

### 6.3 Anthropic 스트림 재시도 루프 [O] `ai/src/providers/anthropic.ts:1842-1887, 3415-3438`
- 상수: `PROVIDER_MAX_RETRIES=3`, `PROVIDER_BASE_DELAY_MS=2000`; 지연 `2000 * 2^(attempt-1)`(= 2s, 4s, 8s); 최대 횟수는 `resolveRetryBudget(options.streamMaxRetries, 3)`. `providerRetryWait` 훅이 있으면 그것으로 대기, 아니면 `scheduler.wait(delayMs,{signal})`.
- 재시도 조건: (`isTransientStreamParseError`||`isTransientStreamEnvelopeError`) && `!streamedReplayUnsafeContent`(텍스트/툴 콘텐츠 이미 방출 전) **또는** (`firstTokenTime===undefined` && `isProviderRetryableError`). 호출자 abort/로컬 abort/안전정지면 재시도 없음.
- `isProviderRetryableError`(2104-2120): Copilot `model_not_supported`; `isUsageLimitError(msg)`면 false; `socket closed unexpectedly` 또는 `/rate.?limit|too many requests|overloaded|service.?unavailable|internal_error|stream error.*received from peer|1302|timed?\s*out while waiting for the first event|timeout waiting for first/i`, 파싱 오류/봉투 오류(`stream event order|before message_start`) → true; 그 외 `isRetryableError`.
- 첫 이벤트 타임아웃 최대 시도: 요청 본문 ≥ `ANTHROPIC_LARGE_REQUEST_BYTES=1_000_000`이면 1, 미만이면 `ANTHROPIC_SMALL_FIRST_EVENT_TIMEOUT_MAX_ATTEMPTS=2`(1845-1887, 3060-3069).
- 커스텀 엔드포인트(호스트가 `api.anthropic.com`/https/443/경로 `/`가 아님)이고 요청 ≥1MB이면 첫 이벤트 워치독에 `ANTHROPIC_CUSTOM_ENDPOINT_FIRST_EVENT_GRACE_MS=120_000` 가산, SDK 재시도는 0(1844-1881, 2566-2585).

### 6.4 컨텍스트 오버플로 판정 [O] `ai/src/utils/overflow.ts`
`classifyContextOverflow(message, transportFailure?, contextWindow?)`(220-258) 순서:
1. `transportFailure.status === 429` → false.
2. 타입 코드(`openaiErrorCode`,`anthropicErrorType`,`providerCode`, 소문자)가 `OVERFLOW_PROVIDER_CODES={"context_length_exceeded","request_too_large"}`에 있으면 true(129).
3. `NON_OVERFLOW_PROVIDER_CODES`(`authentication_error, invalid_api_key, invalid_token, token_expired, unauthorized, forbidden, insufficient_quota, quota_exceeded, quota_exhausted, usage_limit_reached, usage_not_included, out_of_credits, rate_limit, rate_limit_error, rate_limit_exceeded, too_many_requests, empty_response`, 135-153) 중 하나면 false.
4. `invalid_request_error`(일반 봉투, 182)면: 메시지가 `/prompt is too long:\s*(\d+)\s*tokens?\s*>\s*(\d+)\s*maximum/i`이고 used>maximum인 자체검증 측정이 아니면 false(194-210).
5. `status`가 400/413이고 `errorMessage`가 없거나 `/\b4(00|13)\s*(status code)?\s*\(no body\)/i`이면 true(212-218).
6. `stopReason==="error"`이고 `errorMessage`가 `OVERFLOW_PATTERNS` 중 하나(아래) 또는 위 `(no body)` 패턴이면 true.
7. `contextWindow`가 주어지고 `usage.input+cacheRead+cacheWrite > contextWindow`면 true(조용한 오버플로).
8. `stopReason==="stop"`이고 `content.length===0`이고 `usage.input+usage.output <= EMPTY_RESPONSE_USAGE_THRESHOLD(=5)`면 true.
- `OVERFLOW_PATTERNS`(29-55, 전부 `/i`): `prompt is too long`, `input is too long for requested model`, `exceeds the context window`, `input token count.*exceeds the maximum`, `maximum prompt length is \d+`, `reduce the length of the messages`, `maximum context length is \d+ tokens`, `exceeds the limit of \d+`, `exceeds the available context size`, `requested tokens?.*exceed.*context (window|length|size)`, `context (window|length|size).*(exceeded|overflow|too small)`, `(prompt|input).*(too long|too large).*(context|n_ctx)`, `requested tokens?.*(exceeds?|greater than).*(n_ctx|context)`, `greater than the context length`, `context window exceeds limit`, `exceeded model token limit`, `context[_ ]length[_ ]exceeded`, `too many tokens`, `token limit exceeded`, `request_too_large`, `request exceeds the maximum size`, `payload too large`, `entity too large`, `\b413\b.*\b(request|payload|entity)\b.*\btoo large\b`, `model_context_window_exceeded`.
- `isContextOverflow(message, contextWindow?)` = `classifyContextOverflow(message, undefined, contextWindow)`(266-268). 루프 측 소비: `managedContextOverflow`(`agent/src/agent-loop.ts:750`), 비관리 모드에서 빈 `stop` 응답 오버플로 승격(4400-4405).

### 6.5 타임아웃 [O] `ai/src/utils/idle-iterator.ts`
- 기본값: `DEFAULT_STREAM_IDLE_TIMEOUT_MS=120_000`(4), `DEFAULT_STREAM_FIRST_EVENT_TIMEOUT_MS=100_000`(5), Anthropic idle `600_000`(18), xai/grok-build 및 Grok 모델 id idle `300_000`(19, 23-24, 35-40, 99-102). 프로바이더별 첫 이벤트 하한: alibaba-token-plan 600_000, lm-studio 300_000, ollama-cloud 300_000, kimi-code 300_000(6-16, 42-47).
- 환경변수: idle = `GJC_OPENAI_STREAM_IDLE_TIMEOUT_MS` → `PI_STREAM_IDLE_TIMEOUT_MS` → `PI_OPENAI_STREAM_IDLE_TIMEOUT_MS` 순; 첫 이벤트 = `PI_STREAM_FIRST_EVENT_TIMEOUT_MS`. 값이 `<=0`이면 해당 워치독 비활성, 비유한이면 폴백(`normalizeIdleTimeoutMs` 49-55).
- `getStreamFirstEventTimeoutMs(idle, fallback=100_000)` = `env ?? max(fallback, idle)`(127-133).
- SDK 요청 타임아웃: Anthropic `resolveAnthropicSdkRequestTimeoutMs`(192-208) = 첫 이벤트 타임아웃(오버라이드 0이면 undefined, 오버라이드가 있으면 `max(env값, override)`); OpenAI `resolveOpenAISdkRequestTimeoutMs`(151-175) 동일 + `MAX_TIMER_DELAY_MS`로 상한.
- 워치독 메시지(원문): Anthropic `Anthropic stream stalled while waiting for the next event`, `Anthropic stream timed out while waiting for the first event`; Completions `OpenAI completions stream stalled while waiting for the next event`, `OpenAI completions stream timed out while waiting for the first event`; Responses `OpenAI responses stream stalled while waiting for the next event`, `OpenAI responses stream timed out while waiting for the first event`.
- 진행 판정(`isProgressItem`): Anthropic은 실제 텍스트/thinking/partial_json/signature 델타, 블록 start/stop, message_start/stop, `stop_reason` 또는 증가하는 `output_tokens`만 진행으로 인정; `ping`은 공개 thinking이 아닌 경우(silentThinking)에만 최대 `idle * 3`(`ANTHROPIC_SILENT_THINKING_IDLE_WINDOWS=3`)까지 진행으로 인정(2013-2072). OpenAI Responses는 5.5의 이벤트 집합.
- 유휴/첫 이벤트 타임아웃 발동 시 요청 AbortController를 abort → `abortTracker.getLocalAbortReason()`을 throw해 오류 메시지로 사용(예: anthropic.ts:2975-2978).

### 6.6 루프/에이전트 레벨 [O/U]
- 루프 자체는 HTTP 재시도를 하지 않음(프로바이더 내부 + 상위 세션 계층 담당). 루프의 단발 복구: invalid_prompt 1회, reasoning-content 재생 1회, 이스케이프 재샘플 2회, 하모니 2회, 오형 도구 5연속 차단(3.2, 3.7).
- 세션 수준 재시도/폴백 정책(`fallbackManaged` 소비자)은 이 패키지 밖(coding-agent 등) [U].

---

## 재구현 우선순위 (must / should / could)

| 우선 | 항목 | 근거 |
|---|---|---|
| must | `Message`/`ContentBlock`/`Usage`/`StopReason`/`Context`/`Tool` 직렬화 정확 일치 | `ai/src/types.ts:704-1021,1196` |
| must | `AssistantMessageEvent` 순서 불변식(start→블록→done/error 단일 종결, 실패도 error 이벤트) | `ai/src/types.ts:1202`, `anthropic.ts:3483-3513` |
| must | 에이전트 루프 이중 루프 + 도구 실행 파이프라인(검증→before→execute→after→결과 메시지) + 이벤트 순서 | `agent/src/agent-loop.ts:3865-4731,5345-5936` |
| must | 스티어링/팔로업 큐 의미(도구 사이 인터럽트, `Skipped due to queued user message.`) | `agent-loop.ts:5405-5428,4583-4711` |
| must | 도구 동시성 shared/exclusive 규칙 | `agent-loop.ts:5841-5895` |
| must | Anthropic Messages 변환(system 배열, tool_result 묶음, thinking 서명 규칙, cache_control, 헤더, `/v1/messages`) | `anthropic.ts:283-341,4059-4501,3956-4057` |
| must | Anthropic SSE 파서(부분 JSON 누적/복구, usage 합산, stop_reason 매핑) | `anthropic.ts:2614-2972,4949-4969`, `json-parse.ts:581-615` |
| must | OpenAI Chat Completions 변환 + SSE(tool_calls 누적, usage 계산, finish_reason 매핑) | `openai-completions.ts:1668-2575,1118-1360,1975-2028` |
| must | OpenAI Responses 변환 + SSE(아이템 상태 머신, id `call|item`, usage) | `openai-responses.ts:658-761`, `openai-responses-shared.ts:509-1113` |
| must | SSE 파서(`readSseEvents`) 규칙 | `utils/src/stream.ts:420-496` |
| must | transformMessages 공통 전처리(짝 맞추기·고아 결과·thinking 강등) | `transform-messages.ts:169-492` |
| should | 재시도 정책(상태 코드, 지수 백오프 2s·4s·8s, 소진 429 차단, Retry-After 파싱) | `fetch-retry.ts`, `anthropic.ts:3415-3438`, `retry-after.ts` |
| should | 오버플로 판정 규칙 전체 | `overflow.ts:29-258` |
| should | 타임아웃 상수·env·진행 판정 | `idle-iterator.ts:4-208`, `anthropic.ts:2013-2072` |
| should | 루프 복구(오형 도구 5연속, 이스케이프 재샘플 2, invalid_prompt/reasoning 1회) | `agent-loop.ts:394,406,4214-4376,4641-4664` |
| should | Agent 클래스 실패 메시지/`errorCode` 집합 | `agent.ts:68-130,2409-2473` |
| should | 추론 매핑(Anthropic 예산표·adaptive, OpenAI effort 맵·thinkingFormat 분기) | `stream.ts:1000-1262`, `openai-completions.ts:1811-1871` |
| could | 관리형 시도 트랜잭션(`fallbackManaged`) 스테이징 한도(10_000 이벤트/16MiB) | `agent-loop.ts:111-112,4384-4431` |
| could | 하모니 누출 완화, composer bash 정책 복구 | `agent-loop.ts:4113-4199,4623-4640` |
| could | 프로바이더별 특례(Kimi healer, MiniMax think 태그, DeepSeek 토큰 제거, Mistral id, zai id 별칭, Copilot 헤더) | `openai-completions.ts:804-1100`, `anthropic.ts:4297-4309` |
| could | 프롬프트 캐시 오류 시 예산 감소·strict 폴백·thinking 재생 수리 | `anthropic.ts:3070-3342` |
| could | 텔레메트리(span/속성), providerDiagnostic/transportFailure 상세 | `agent-loop.ts` 전반 |

---

## 미확인 항목

1. `Model<TApi>` 전체 필드·기본값 (`compat` 세부, `requestTransform`, `thinking` 정확 스키마, `applyPatchToolType`) — `ai/src/types.ts:1461-1559`는 일부만 확인. [U]
2. `AgentLoopConfig` 각 필드의 정확한 시그니처·기본값(`steeringMode` 값 목록, `getFollowUpMessages` 호출 빈도 등)과 `Agent` 클래스 `prompt()/continue()` 내부 흐름(`agent.ts:1700~2400`). 큐 모드 `"all"` 등 다른 값의 의미. [U]
3. 병렬 도구 결과의 최종 순서가 완료 순서임은 코드 읽기 기반 추정. 명시적 정렬 코드는 못 찾음. [I]
4. `IMAGE_ONLY_CHAT_MESSAGE`, `OPENAI_DEFAULT_BASE_URL`, `ANTHROPIC_STREAM_ENVELOPE_ERROR_PREFIX`, `REPETITION_GUARD_ERROR_CODE`/`REPETITION_GUARD_STOP_MESSAGE`, `EMPTY_RESPONSE_PROVIDER_CODE`, `unexpectedResponsesStreamEndError()` 메시지 원문. [U]
5. `repairJson`의 정확한 수리 규칙(`json-parse.ts:144-247`), `captureUnicodeEscapeEvidence`/`UnicodeEscapeEvidence` 검증 규칙(`json-parse.ts:79-560`). [U]
6. `validateToolArguments`, `coerceToolResult`, `normalizeMessagesForProvider`, `convertAndNormalizeMessages`, `annotateUntrustedToolImageContent`(`agent-loop.ts:3565-3772`)의 정확한 동작. [U]
7. `openai-completions-compat.ts`의 `isNonStandard`, `supportsMultipleSystemMessagesDefault`, `detectStrictModeSupport` 정의 및 `resolveOpenAICompat` 병합 규칙 전체. [U]
8. `openai-request-transform.ts`, `openai-base-url.ts`(URL 분해·쿼리 부착), `wrapFetchForOpenCodeGoSession`, `wrapAnthropicFetchForGzip`, Claude Code TLS/헤더(`claudeCodeHeaders`, `getClaudeCodeVersion`) 구현. [U]
9. 하모니 누출 감지·복구(`recoverHarmonyToolCall`)·`isInvalidPromptError`/`repairInvalidPromptHistory`/`isReasoningContentReplayError` 세부 조건. [U]
10. `ManagedAttemptTransaction` 스테이징/flush/discard 세부, `managedRetryableFailure`(839)·`managedContextOverflow`(750) 판정식. [U]
11. 세션 수준 재시도·폴백·압축(coding-agent), `onAuthError` 재시도 래퍼(`stream.ts:751-~980`) 세부. [U]
12. bedrock/google/codex/azure/ollama/cursor/devin/kiro 어댑터 요청·응답 규칙. [U]
13. `ai/README.md`(1194줄)는 목차만 확인(`ai/README.md:1-60`의 섹션 목록: Tools, Thinking/Reasoning, Stop Reasons, Error Handling, Cross-Provider Handoffs 등)하고 본문 대조는 하지 않음. 코드와 다를 경우 코드가 우선. [U]
14. `SseLineBuffer`(`utils/src/stream.ts` 내부)의 CR 경계 처리·`maxEventBytes` 경계 `heldEvent` 로직의 완전한 의미(443-476). [I]
