# 남은 차이와 결함

대조에서 확인한 것만 적는다. 대조하지 않은 영역의 차이는 여기에 없다(`test-plan.md` 끝).

| ID | 내용 | 근거 | 상태 |
|---|---|---|---|
| B-01 | 원본 도구 6개가 없다: search_tool_bm25, skill_discovery, skill, goal, move_session, resolve. 그래서 시스템 프롬프트 14줄(인벤토리, `<tool-discovery>`)과 `Tool <name> not found` 뒤의 안내 문장이 다르다 | `parity/out/compare.txt` 32번 메시지 | 미구현 |
| B-02 | read 디렉터리 목록: 원본은 작업 폴더에 `.gjc/_session-<id>/`(워크플로 상태 폴더)를 만들어 목록에 한 갈래가 더 나온다. 같은 트리를 두면 글자까지 같다(`gjc-tools` 시험 `원본이_만드는_세션_폴더가_있으면_목록이_원본과_글자까지_같다`) | `parity/out/wire/anthropic` 28번 메시지 | 형식 같음. 폴더는 워크플로 미구현에서 비롯 |
| B-03 | 스트리밍 중 SIGINT: 원본은 출력 없이 0, gjcn은 `Request was aborted`와 1 | `stability-*.json`(2026-11-26부터 응답이 흐르기 시작한 뒤 1초에 보낸다. 그 전에는 원본 시작 4초 도중에 보내 시작 중 신호를 쟀다), `/tmp/sigp/p.py` 5장면 | 다름(의도적으로 맞추지 않음). 원인 확인(2026-11-26): 원본 `lsp/client.ts` 1086~1097이 모듈 적재 때 SIGINT·SIGTERM 수신기를 걸어 `shutdownAll()` 뒤 `process.exit(0)`한다("ordinary LSP hosts retain their graceful zero exit"). postmortem의 130·143보다 먼저 끝나 print·json·세션 유무·응답 대기 중 모두 신호 뒤 30ms 안에 출력 없이 0이고 json은 agent_end 없이 멈추며 첫 턴이면 세션 파일도 없다(strace: 쓰기 없이 exit_group(0)). gjcn은 설계 F-5(mvp.md E 실측)대로 실행을 끊어 aborted 기록을 남기고 SIGINT 1·SIGTERM 143·SIGHUP 129로 끝난다 |
| B-04 | 빈 응답 자동 재시도가 없다(원본은 약 8초 동안 재시도 후 실패) | `stability-*.json` | 해결(305 재시도 구조). 2026-11-24 재측정: 빈 SSE(내용·사용량 0)를 늘 돌려주는 모의 서버에 print 한 번 → 원본·gjcn 모두 요청 4번 뒤 `Provider returned an empty response with zero token usage`·종료 1. 재시도 간격은 둘 다 무작위 지연(원본 0.5~7.6초·gjcn 0.04~5.3초, 3회) |
| B-05 | 세션 시작 엔트리 `configured_model_chain`(2개), `custom:workflow-intent-diff`를 쓰지 않는다 | `parity/out/orig-json/agent/sessions/` | 고침(2026-11-18, `runtime.rs` 시작 체인·`workflow_intent.rs`; 압축·이어받기·호스트 대조가 세션 파일 전체를 견줌) |
| B-06 | json 이벤트: `agent_end`의 `telemetry`·`coverage` 없음, 도구 결과 `details`의 절단 메타 없음, 스트리밍 중 `partialArgs` 없음. assistant 메시지의 `promptPrefix`는 넣었으나(2026-11-14, `gjc-agent/src/prompt_prefix.rs`) `hash` 값은 원본과 다르다(원본은 JS `JSON.stringify` 바이트에 xxh64). bash는 끝날 때 최종 글을 진행 이벤트로 한 번 더 낸다(원본 `reportProgress(finalText)`); 그 앞의 진행 이벤트 수는 출력 조각 수에 달려 원본(4)과 다를 수 있다. 2026-11-25 재대조(`parity/print_json_probe.py` 15시나리오): 14개 줄·값 차이 0, bash 1개만 진행 이벤트 수가 다르다. 원본 3회가 3·2·2개, gjcn 2회가 2·2개로 출력 조각이 갈리는 시점에 따라 양쪽 모두 흔들린다(마지막 진행 글은 같다) | `parity/out/*-json/stdout.txt`, `parity/out/host/wire-compare.txt` | 고침(남은 차이는 출력 조각 경쟁) |
| B-07 | HTTP 헤더가 다르다: 원본은 번들된 JS SDK의 `user-agent`(`zr/JS 0.94.0`·`ve/JS 6.49.0`)와 `x-stainless-*`를 보낸다. gjcn은 `user-agent: gjcn/<판>`만 보낸다 | `parity/out/wire/*` 헤더 줄 | 의도적으로 다름(그 SDK가 아니다) |
| B-08 | HTTP 오류 문구가 원본과 달랐다: SDK 문구의 자리(Anthropic은 본문 전체, OpenAI는 `error.message`), Chat Completions의 `message (type=…)` 줄, `retry-after-ms=` 붙이기, 모델 없음 안내, 400 요청 덤프(`<로그 폴더>/http-400-requests/`, 0600, 최근 50개)와 그 경로 안내. 요청 단계 실패의 `message_start`도 달랐다(원본은 완성된 오류 메시지를 싣는다) | `gjc-ai/src/http_error.rs`, `parity/compaction_probe.py`의 sumfail·turn400·turn400text(덤프 내용까지 같음), `stability-*.json`의 HTTP 400·컨텍스트 초과 | 고침(2026-11-12). 남은 것: Anthropic context-management 중간자 진단, Copilot 문구, 깨진 SSE의 JS 엔진 문구 |
| B-09 | 연결 실패 시 원본은 8회 시도, gjcn은 6회. 앞 2회의 출처를 밝히지 못했다 | `retry_probe.py` 출력 | 해명·고침(2026-11-24): 앞 2회는 시작 때의 모델 발견(GET /models) 연결이다. 조사 중 찾은 실제 차이(Anthropic의 공급자 재시도가 SDK 재시도를 감싸 6×6회·openai는 6회, HTTP 재시도 간격은 SDK 방식)는 `gjc-ai/src/lib.rs`·`retry.rs`에서 고쳐 지속 503·ECONNRESET의 횟수·간격이 원본과 같다 |
| B-10 | `--list-models`가 models.yml 모델만 보여 준다(101 대 266), canonical 표 없음. 2026-11-24(292·295)에 models.db 캐시·디스커버리·정규 표 이름표를 이식해 운영 사본으로 478줄 바이트 동일(`parity/discovery_local.py`·`discovery_survey.py` 차이 0, mvp.md B축) | 실행 비교 | 고침 |
| B-11 | 인자 검증 문구는 필수 누락 1종만 실측과 맞췄다. 타입 불일치·enum·범위·모르는 키 문구는 Zod 4 형식에 맞춘 추정이었다. 2026-11-25 실측(`parity/tool_details.py`의 `TOOL_DETAILS_SET=validate` 56사례)으로 다음이 드러나 고쳤다: (1) 지연 도구(find·search·write, 아직 불러오지 않음)는 원본 내장 JSON Schema 검증기 문구(`expected string, received integer`·`is required`·`must be <= 60`·`must have at least 1 items`)를 쓴다 (2) 모르는 키는 강제 변환이 지워 통과한다 (3) 선택 필드의 문자열 `"null"`은 타입과 상관없이 지운다 (4) `z.record`는 `expected record`·`Invalid key in record` (5) Anthropic이 객체가 아닌 인자를 끝내면 턴을 오류로 끝낸다. 56사례 모두 같고 넓은 대조 145호출은 알려진 2건(WebP 손실 인코더 없음·원본 ESC 청크 경쟁)만 다르다 | `gjc-agent/src/validate.rs`, `gjc-ai/src/anthropic.rs` | 고침 |
| B-12 | bash는 `/bin/sh`로 실행했다. 원본은 내장 셸(brush)이라 셸 문법·내장 명령 차이가 있을 수 있었다. `9f7fa41`·`52890ad`에서 내장 셸을 들였고 시작 환경 층(`938da64`) 뒤 brush_diff 85/85 | `appclone/brush-PROGRESS.md` | 고침 |
| B-13 | Zig 핫패스가 기본 실행 파일에 없다(선택 기능) | `architecture.md` | 설계 변경 |
| B-16 | 도구 결과 넓은 대조: 처음(호출 90개)에는 본문(`content`)이 33개, `details`가 83개에서 달랐다. 원본의 결과 마무리(산출물 내보내기·줄 상한·절단 안내, `gjc-tools/src/meta.rs`), 절단기(`trunc.rs`), 출력 싱크(`sink.rs`), 제어 문자 지우기(`gjc-core/src/sanitize.rs`)를 옮기고 read·bash·search·find를 고친 뒤 호출 127개에서 본문 1개(없는 도구 안내 문장 — 도구 탐색 도구가 없어서, B-01)만 다르고 `details`는 모두 같다 | `parity/tool_details.py --compare`, `parity/out/tool-details/` | 고침(없는 도구 1건은 B-01) |
| B-17 | 세션 이어받기(`--continue`)의 차이 셋: (1) `--model` 없이 이으면 원본은 세션에 적힌 기본 모델을 되살리는데 gjcn은 `No model selected`로 실패했다. (2) `--model`을 주고 이으면 원본은 `model_change`(role=default)를 다시 적는다. (3) 프롬프트 앞의 사용량 검사가 건너뛰거나 압축한 뒤, 어림 검사가 압축을 또 돌리지 않으면 원본은 그 프롬프트의 사용자 메시지 뒤에 `Auto-continue skipped` 알림을 낸다 | `parity/out/compaction/compare.txt`의 cross·crosscut·crossbig·endcut2, 원본 `sdk/session.ts:2312-2520`, `agent-session.ts:17070-17082`·`27468` | 고침(12개 조합 72항목 같음). thinking 수준 되살리기는 코드 근거로 옮겼고 종단 관측은 없다(미검증) |

## B-14 세션 저장소 권한 (고침)

gjcn이 세션 디렉터리와 파일을 0755/0644로 만들었다. 원본은 이런 저장소를 `-c`로 열 때 `Could not resolve managed session scope.` 미처리 예외로 끝난다(실측). `gjc-session`이 0700/0600으로 만들게 고쳤고, gjcn이 쓴 606·6,006엔트리 세션을 원본 TUI가 재개하는 것을 확인했다. 원본이 만드는 `.gjc-managed-session-internal/` 디렉터리는 gjcn이 만들지 않는다(재개에는 지장 없었음).

## B-15 긴 도구 반복의 생성 시간 (미해결)

도구 호출 3,000회짜리 세션을 gjcn으로 만드는 데 178초, 최대 RSS 167 MiB가 걸렸다(300회는 수 초). 요청마다 커지는 본문을 통째로 다시 보내는 구조라 제곱으로 늘어난다. 모의 서버(파이썬) 몫과 gjcn 몫을 나눠 재지 않았다.

# 원본(상류)의 결함

## U-01 질문 대기 중 `model.set` 뒤의 `ask.answer`가 영영 전달되지 않음 (패치 있음, 올리지 않음)

- 재현(observed): 질문(ask)이 떠 있는 동안 `model.set`을 보내고 1초 뒤 `ask.answer`를 보낸다. 둘 다 30초 안에 답이 없고 질문은 계속 대기한다. 릴리스 0.20.0(`appclone/bench/host-ask-deadlock-original.json`)과 소스 `b4127889`(`appclone/bench/host-ask-deadlock-patch-ab.txt`) 모두 같다.
- 원인: `model.set`은 턴이 끝나기를 기다리며 순서 줄을 잡는다(원본 `sdk/host/session-runtime.ts:5001-5023`의 `withSdkControlMutation`). 턴은 질문의 답을 기다리고, 답(`ask.answer`)은 그 줄 뒤에 서 있다(원본 `sdk/host/control/dispatch.ts`의 `serialize`).
- 패치 0004: `ask.answer`를 순서 줄에서 뺀다. 답은 질문 id로 지정되고 지난 id는 대기 질문 등록부가 `stale_request`로 거절한다(원본 `tools/pending-asks.ts`).
- 검증(박스, 소스 `b4127889`, observed):

  |검사|패치 없음|패치 0004|
  |---|---|---|
  |`ask.answer`|30,001ms 시간 초과|8ms 성공(`settlement: commit`)|
  |`model.set`|30,002ms 시간 초과|1,051ms 성공|
  |그 뒤 대기 질문|1개|0개|
  |새 단위 테스트(`test/sdk-control-dispatch.test.ts`)|실패|통과(파일 전체 42개 통과)|

  `tsc --noEmit`(packages/coding-agent) 오류 없음. `sdk-btw-ask-control`·`sdk-operation-matrix`·`sdk-host` 테스트 53개 통과. 재현 스크립트는 `appclone/patches/verify-0004/`.
- 돌리지 않은 것: 저장소 전체 테스트, lint. `workflow.gate_answer`도 같은 구조일 수 있으나 재현하지 않아 패치에 넣지 않았다(inferred).
- add-on 쪽 회피: 브리지는 작업 중에 `model.set`을 보내지 않는다. 다른 클라이언트(앱, 원본 데몬)가 보내면 여전히 막힌다.

## U-02 호스트가 바쁘면 bash 도구가 실행 전에 실패함: `Isolated shell worker did not become ready within 10000ms.` (패치 없음)

- 실사용 기록(pve3 `~/.gjc/agent/gjc-error-events.jsonl`, 종류와 시각만 셈, observed): 09-08부터 11-11까지 22번. 09-08 하루에 8번, 11-11에 2번(이 작업 세션에서 릴리스 빌드를 돌리던 때). 같은 기록에서 가장 자주 반복되는 gjc 자체의 실패다(나머지는 대부분 명령 자체의 종료 코드나 경로 없음).
- 원인(observed): 새 셸은 gjc 바이너리를 세 번 이어 띄운다(`--internal-bash-shell-worker` → `-supervisor` → `-runtime`, `exec/isolated-shell.ts:42-44`, `exec/bash-shell-guardian.ts:367`, `exec/bash-shell-supervisor.ts:43`). 준비 신호를 기다리는 시간은 10초로 고정이다(`exec/bash-executor.ts:409`, `:160-178`). 띄우는 일은 CPU에 묶여 있어 호스트가 바쁘면 그대로 늘어난다.
- 실측(pve3, 릴리스 바이너리 0.20.0, `bench/shell-worker/probe.py`가 원본과 같은 순서로 띄우고 init을 보낸 뒤 ready 줄까지 잼, 5회씩):

  |호스트 상태|ready까지 ms|
  |---|---|
  |평소(load 1.1)|366, 359, 361, 364, 381|
  |CPU 점유 프로세스 8개(4코어)|2359, 1232, 1337, 1130, 1099|
  |CPU 점유 프로세스 32개|3846, 3587, 3645, 2979, 4615|

  평소 약 390 ms의 내역(strace 1회): 앞 두 단계가 38 ms·36 ms, 마지막 단계가 약 310 ms다. 마지막 단계에서는 51 MB짜리 네이티브 애드온(`~/.gjc/natives/0.20.0/pi_natives.linux-x64-baseline.node`)을 `O_NOFOLLOW`로 연 뒤 실제로 올리기까지 136 ms가 비고(이 CPU는 SHA 가속이 없다. 파일 전체를 읽어 검사하는 것으로 보인다, inferred), 그 앞에 125 ms의 초기화가 있다. 세 단계 모두 이 애드온을 같은 방식으로 연다(같은 strace: 준비 전에 둘째·셋째 단계가, 닫을 때 첫 단계가).
- 10초를 넘긴 것을 직접 재현하지는 않았다. 점유 32개에서 3~4.6초였고 늘어나는 정도로 보아 실행 가능한 스레드가 수십 개 더 쌓이면 넘는다(`cargo build --release`는 rustc 넷이 각각 코드 생성 스레드를 여럿 돌린다). inferred. 메인 프로세스의 이벤트 루프가 막혀 타이머가 먼저 터지는 경우는 확인하지 않았다(unknown).
- 영향: 그 도구 호출이 실패하고 모델이 다시 부른다. 셸은 세션마다 한 번 띄워 계속 쓰므로 새 세션의 첫 명령, 셸이 죽은 뒤의 첫 명령에서 난다.
- 고칠 곳(상류): 시작 제한을 늘리는 것이 가장 작다. 대기 중에도 중단 신호는 듣고 있어(`:162-163`) 제한이 길어도 사용자가 멈출 수 있다. 같은 파일의 자체 점검은 30초를 쓴다(`exec/isolated-shell.ts:368`). 더 근본적으로는 단계마다 애드온을 다시 열어 검사하지 않게 하는 것이다. 패치는 만들지 않았다(바쁜 호스트에서의 전후 비교를 하지 않았다).
- 이 작업의 운영 메모: 앞에서 "큰 heredoc 편집이 이 오류로 실패한다"고 적은 것은 원인을 잘못 짚은 것이다. 명령의 크기가 아니라 그때 돌던 빌드의 부하다.

## U-03 print 모드: 프롬프트를 넣는 중에 압축이 일어나면 답이 나온 실행을 `empty_response` 실패로 알림 (패치 없음)

- 증상(observed, `parity/compaction_probe.py --scenario preprompt`, `gjc-real` 0.20.0): 프롬프트 둘을 주고 둘째 프롬프트 앞의 검사에서 압축이 일어나면, 둘째 실행이 글로 답하고 `agent_end.stopReason`이 `completed`인데도 마지막에 `{"type":"agent_failed","error":{"code":"empty_response","message":"Turn completed without assistant text."}}`가 나오고 종료 코드가 1이다. text 모드에서는 같은 판정으로 stderr에 그 문구가 나온다(코드상, 실행해 보지는 않음).
- 원인(observed, 코드): print 모드는 프롬프트를 넣기 직전의 이력 길이를 적어 두고(`modes/print-mode.ts:322`), 모든 프롬프트가 끝난 뒤의 이력을 그 자리부터 잘라 마지막 assistant 메시지를 찾는다(`:335`, `:73-75`). 압축은 `session.prompt()` 안에서 이력을 요약 + 남긴 메시지로 바꿔 길이를 줄인다. 적어 둔 자리가 줄어든 이력의 끝을 넘으면 자른 결과가 비어 `EMPTY_TURN_ERROR`가 된다. 실행 도중의 턴 사이 압축도 같은 식으로 자리를 어긋나게 할 수 있다(inferred, 그 경우는 재현하지 않음).
- 영향: 스크립트·CI가 `gjc -p`의 종료 코드로 성공을 판단하면 긴 세션에서 성공한 실행을 실패로 본다.
- 고칠 곳(상류): 자리 대신 그 프롬프트의 실행이 낸 메시지(`agent_end.messages`)로 판정하거나, 프롬프트 메시지의 정체로 자리를 다시 찾는다.
- gjcn: 마지막 프롬프트의 실행이 낸 메시지로 판정한다(`gjc-cli/src/print.rs` 머리 주석 "원본과 다른 점"). 그래서 이 시나리오에서 종료 코드 0, `agent_failed` 없음.

## U-04 (dev 한정, 릴리스 전) 턴을 한 번 돌린 뒤의 SDK `model.set`이 `unavailable`로 끝남 (패치 없음, 상류가 밝힌 한계)

- 증상(observed, 박스에서 dev `a047ec8e8` 소스 실행, 모의 프로바이더에 모델 `m`·`m2`, `verify-dev-20261112/gqbusy.log`·`gqdiagm.log`·`gqms020.log`):

  |`model.set mock/m2`를 보낸 때|v0.20.0 소스(`b412788`)|dev `a047ec8e8`|
  |---|---|---|
  |턴을 돌리기 전(쉬는 세션)|성공|성공(14ms, 8ms, 5ms)|
  |도구가 도는 턴 도중|3,841ms 뒤 성공(턴이 끝나기를 기다림), 상태 줄이 `m2`|3,154ms 뒤 `unavailable: Model unavailable for this session.`|
  |그 턴이 끝난 뒤(쉬는 세션)|성공(10ms)|12ms에 같은 `unavailable`|

- 원인(observed): 호스트는 오류를 삼키고 `session: model control failed`만 남긴다(`session/agent-session.ts`의 `setModelTemporaryForControl`). 삼킨 오류를 로그에 남기게 임시로 고쳐 보니 `SharedSessionMutationUnsupportedError: Shared session mutation requires transaction admission: set temporary model`이었다(`session-manager.ts`의 `assertLegacyMutationAllowed`).
  - dev는 대화형 루트 TUI 세션을 공유 append 방식으로 돌린다(`#usesSharedWorkflowIntentAppend()`, #7711 `a185537e7`). 공유 방식으로 한 번이라도 기록하면(자동 제목, 턴 기록) 그 세션 id가 `#sharedMutationSessionIds`에 들어가고, 그 뒤의 옛 방식 변이는 모두 거절된다.
  - TUI의 모델 선택기는 `cause: "temporary-operation"`으로 불러 공유 경로(`#setSharedTemporaryModel`)를 타지만, SDK 제어는 `persistAsSessionDefault: true, cause: "user-selection"`으로 불러 그 분기를 타지 못한다.
- 상류가 아는 것이다: #7711 본문의 "Explicit limits"에 "Persistent model/DEFAULT selection controls remain unsupported after shared admission"이라고 적혀 있다. 그래서 이슈·PR을 내지 않는다(같은 주제의 열린 이슈는 찾지 못했다. 조회 5개, 11-12).
- 영향: 이 상태로 릴리스되면 앱·디스코드·텔레그램의 모델 바꾸기가 첫 턴 뒤로는 항상 실패한다. v0.20.0(지금 실사용 판)에는 이 코드가 없다. 다음 릴리스를 올리기 전에 같은 탐침(`appclone/patches/verify-dev-20261112/probes/e2e-busy.sh`, `probe.ts busy`)을 다시 돌려 확인한다.
- add-on 쪽: 브리지의 `/model`은 `model.set`의 오류를 그대로 사용자에게 보여 준다(지금 동작). 상류가 고치지 않은 채 릴리스되면 오류 문구에 "이 판에서는 첫 턴 뒤 모델을 바꿀 수 없다"는 안내를 붙이는 것이 할 수 있는 전부다(미구현).
