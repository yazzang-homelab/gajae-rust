# gjc-agent 진행 기록

## 2026-11-20 단발 복구 3종 (원본 `agent/src/agent-loop.ts` `runLoopBody`)

구현 완료. 시험: `cargo test -p gjc-agent`(43), `cargo test -p gjc-ai`(206), clippy `-p gjc-agent --all-targets` 경고 0, `cargo check -p gjc-cli --tests` 통과.

- 이스케이프된 비ASCII 인자 재샘플(원본 4290-4387, 5185-5205, `json-parse.ts`)
  - `gjc-core`: `ToolCall.escaped_non_ascii_arguments`(직렬화, 원본 `escapedNonAsciiArguments`), `escaped_unicode_argument_evidence`(`serde(skip)`, 원본의 비열거 속성), `UnicodeEscapeEvidence`.
  - `gjc-ai/src/unicode_escape.rs`: `findUnnecessaryUnicodeEscape`·`collectUnicodeEscapeEvidence`·`collectUnsafeUnicodeEscapeEvidence`·`captureUnicodeEscapeEvidence` 이식(UTF-16 오프셋). 공급자 끝맺음 자리에 연결: anthropic(2곳)·openai_completions(2곳)·openai_responses(function_call done)·ollama(done)·bedrock(블록 끝). google·codex는 원본도 안 건다.
  - `gjc-agent/src/lib.rs`: `stream_assistant`가 이력 반영 없이 `Attempt`를 돌려주고(`MessageStart`는 내용 이벤트 전까지 쥠), 루프가 재샘플 여부를 정한 뒤 `commit_attempt`. 턴당 최대 `MAX_ESCAPED_NONASCII_RESAMPLES`(2). 이미 내용 이벤트가 나간 응답은 재샘플하지 않고 `prepare`가 호출별로 거절.
  - 진단: `LoopConfig.diagnostics`(`DiagnosticSink`)로 원본 `logger.debug` 두 건(`discarded`/`rejected`)을 같은 필드로 낸다. 호스트(`runtime.rs`)는 `None`을 건다.
- 반복 도구 실패 복구 턴: 같은 오형 호출 서명(`이름:인자JSON`)이 한 턴 안에서 겹치거나 직전 오형 턴과 같으면 다음 요청 한 번만 도구를 비우고(`tool_choice none`) `repeated-tool-failure-recovery.md`를 합성 user 메시지(`synthetic:true`, 이력 비저장)로 붙인다. 그 턴의 호출은 실행하지 않고 오류 결과.
- composer bash 정책 복구: `bash`가 낸 오류 결과 문구가 `gjc_ai::composer_discipline::format_composer_bash_policy_error`와 정확히 같으면 1회 복구 턴(도구 켬, `tool_choice auto`, `gjc-ai/prompts/composer-bash-policy-recovery.md`), 재발하면 마지막 assistant 응답을 `error`로 바꾸고 문구를 이어 붙여 끝낸다.
- 프롬프트 3개는 `prompts/`에 원본 바이트 그대로(`include_str!`), 시험이 원본과 대조한다.

### 남은 연결점·차이
- composer 차단 신호를 만드는 쪽(`gjc-tools` bash의 `checkComposerBashPolicy`, 원본 `coding-agent/src/tools/bash.ts:1465`)은 이 재구현에 없다. 루프는 문구만 보고 동작한다.
- 표시 전용 필드 예외(`displaySafeEscapedArgFields`, 원본 `ask`가 선언)와 호스트 임시 이벤트 거절(`onProvisionalAssistantMessageEvent`)은 미구현. 증거의 HMAC 봉인은 타입이 대신한다.
- 호스트가 진단 sink를 연결하지 않았다(원본은 디버그 로그 파일).

## beforeToolCall/afterToolCall 훅 + AST 조건 TTSR
- `LoopConfig.before_tool_call`/`after_tool_call`로 `tool_result_hook` 대체(원본 agent-loop.ts 5712-5806). 차단 문구 "Tool execution was blocked", 취소 "Tool call was cancelled before dispatch", 비디스패치 `tool_execution_start` 합성.
- `abort_run`(TTSR 끊김)은 원본처럼 차단 결과보다 끊김이 앞서 결과가 "Tool execution was aborted."로 채워진다.
- gjc-core `matcher_entries`/`matcher_digest`, gjc-tools edit/write 구현, gjc-ast `ast_match`, gjc-session `check_ast_snapshot`, gjc-cli `ttsr_runtime` before_hook. 래퍼(ValidatedTool/GuardedTool/WithMetaNotice/NoIntent)가 두 메서드를 위임.
- print.rs `Scope.abort_tail`은 스트림 도중 끊김에만 켠다.
- rules_probe: 기존 67 + AST 8 = 75/75 원본과 일치.
