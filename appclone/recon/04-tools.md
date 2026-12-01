# 04. 도구(Tools) 동작 계약: read / bash / edit / write / find / search / todo_write

- 대상: gajae-code 0.20.0 (TypeScript/Bun). 원본 루트 `/root/tmp/gjc-native/upstream`.
- 표기: 경로는 별도 표기가 없으면 `packages/coding-agent/src/` 기준. `crates/…`는 저장소 루트 기준.
- 판단 표기: **[O]** observed(소스에서 직접 확인), **[I]** inferred(추정), **[U]** unknown.
- 소스 읽기만으로 작성했고 빌드·실행·테스트는 하지 않았다. 줄번호는 조사 시점 기준이며 일부 구간은 인접 범위(±수 줄)일 수 있다. 오류 문구·상수·스키마는 grep으로 재확인했다.

---

## 0. 공통 골격

### 0.1 도구 계약 타입 (agent loop 쪽)

- `AgentTool` 선택 필드: `loadMode?: "essential"|"discoverable"`, `summary?`, `nonAbortable?`, `concurrency?: "shared"|"exclusive"`, `lenientArgValidation?`. [O] `packages/agent/src/types.ts:750-762`
- `concurrency` 기본값은 `"shared"`. `exclusive` 도구는 앞서 시작된 모든 shared 작업과 직전 exclusive 작업이 끝난 뒤에야 시작하고, 이후 도구는 이 exclusive가 끝날 때까지 `lastExclusive`를 기다린다. shared끼리는 병렬. [O] `packages/agent/src/agent-loop.ts:5841-5895` (`start = exclusive ? Promise.all([lastExclusive, ...sharedTasks]) : lastExclusive`)
- 한 턴에 여러 tool call이 오면 위 규칙으로 스케줄된다(선언 순서대로 시작).

### 0.2 도구별 동시성/로드 모드 요약

| 도구 | 모델에 노출되는 name | loadMode | concurrency | nonAbortable | 근거 |
|---|---|---|---|---|---|
| read | `read` | essential | 미선언 → shared | true | [O] `tools/read.ts:1471,1485-1486` |
| bash | `bash` | essential | exclusive | (미확인) | [O] `tools/bash.ts:936-941` |
| edit | `edit` | essential | exclusive | true | [O] `edit/index.ts:402-405` |
| write | `write` | discoverable | exclusive | true | [O] `tools/write.ts:216-219` |
| find | `find` | discoverable | 미선언 → shared | false | [O] `tools/find.ts:146-150` |
| search | `search` | discoverable | 미선언 → shared | false | [O] `tools/search.ts:260-266` |
| todo | `todo_write` | discoverable | exclusive | false | [O] `tools/todo-write.ts:569-571` |

- 주의: 파일 이름은 `todo-write.ts`, 모델 name은 `todo_write`.
- write/find/search는 `loadMode: "discoverable"`이지만 기본 essential 목록(0.3)에 포함되어 기본 세션에서 즉시 활성이다. [O] `tools/index.ts:454-461`. `loadMode` 선언과 essential 목록이 충돌할 때 어느 쪽이 우선하는지의 최종 결과는 `sdk/session.ts:5322-5369`를 근거로 한 [I].
- 모든 도구는 `strict = true`. [O] 위 표 근거 줄.

### 0.3 등록·활성화 규칙

1. 기본 essential 목록: `["read","bash","edit","write","search","find"]`. `tools.essentialOverride`(배열, 기본 `[]`)가 비어 있지 않으면 그 목록(알려진 builtin만, trim)으로 대체. [O] `tools/index.ts:451-475`, `config/settings-schema.ts:3623-3632`
2. `todo_write`는 essential이 아님 → `tools.discoveryMode`가 활성이면 숨김 상태로 시작하고 `search_tool_bm25`로 활성화해야 한다. [O] `config/settings-schema.ts:3612-3621`, `tools/index.ts:682-690`; 세부 전환은 [I].
3. `tools.discoveryMode` 설정 enum `["off","all"]`, 기본 `"all"` (`config/settings-schema.ts:3612-3615`) [O]; `resolveEffectiveDiscoveryMode`는 mcp-only도 반환 가능 (`tools/descriptors.ts:270`).
4. 가용성 게이트(`availableFor`): `todo_write` = `!includeYield && todo.enabled`; `find` = `find.enabled`; `search` = `search.enabled`; `ast_edit` = `astEdit.enabled`; `web_search` = `web_search.enabled`; `search_tool_bm25`는 discovery에 의존. read/bash/edit/write는 별도 게이트 없음. [O] `tools/descriptors.ts:299-316`
   - 설정 기본값: `todo.enabled`, `find.enabled`, `search.enabled`는 `settings-schema.ts:2951, 2990, 2996`에 정의(기본값 true로 추정 [I]).
5. `createTools(session, toolNames?, automationTools)`: 이름은 소문자화·중복 제거. `goal.enabled`면 `goal` 자동 추가. 요청 목록이 있을 때 `search` 요청 → `astGrep.enabled`면 `ast_grep` 자동 추가, `edit` → `astEdit.enabled`면 `ast_edit`, `bash` → `recipe.enabled`면 `recipe`. [O] `tools/index.ts:578-601`
6. 지연 로딩: 로더 매핑 read→`./read` `ReadTool`, bash→`./bash` `BashTool`, edit→`../edit` `EditTool`, find→`./find` `FindTool`, search→`./search` `SearchTool`, todo_write→`./todo-write` `TodoWriteTool`, write→`./write` `WriteTool`. `LazyAgentTool` facade가 `concurrency` getter 등을 노출. [O] `tools/descriptors.ts:100-265, 364-428`
7. 각 도구는 `wrapToolWithMetaNotice`로 감싸 결과 후처리를 받는다(§0.4). [O] `tools/output-meta.ts:1294-1347`

### 0.4 공통 결과 후처리 (`wrapToolWithMetaNotice`)

도구 `execute` 결과는 아래 순서로 후처리된다. [O] `tools/output-meta.ts:1294-1347`

1. 비밀 마스킹 설정이 있으면 출력 리댁션 컨텍스트로 실행.
2. `spillLargeResultToArtifact`: 결과 텍스트가 임계값을 넘으면 전체를 아티팩트로 저장하고 tail(또는 head+tail 중간 생략)로 대체. `read`는 `details.spillEligible === true`일 때만 대상. [O] `output-meta.ts:1002-1120`
3. `enforceInlineResultBackstop`: 모든 도구의 절대 인라인 상한 백스톱. [O] `output-meta.ts:1145-1275`
4. `details.meta`가 있으면 `appendOutputNotice`로 알림 문자열을 마지막 text 블록 끝에 덧붙임. [O] `output-meta.ts:778-796`
5. 예외: `ToolError`는 메시지를 렌더해 재던짐, 그 외는 그대로/`renderError`. [O] `output-meta.ts:1330-1346`, `tools/tool-errors.ts`

#### 0.4.1 설정 기본값(스필/백스톱)

| 키 | 기본 | 의미 | 근거 |
|---|---|---|---|
| `tools.artifactSpillThreshold` | 50 (KB) | 초과 시 아티팩트 스필 | [O] `settings-schema.ts:1058` |
| `tools.readArtifactSpillThreshold` | 256 (KB) | read 전용(0이면 비활성) | [O] `:1092` |
| `tools.artifactTailBytes` | 20 (KB) | 스필 후 tail 예산 | [O] `settings-schema.ts:1127-1129` |
| `tools.artifactHeadBytes` | 20 (KB) | 0보다 크면 head+tail 중간 생략 | [O] `settings-schema.ts:1146-1148` |
| `tools.artifactTailLines` | 500 | tail 줄 한도 | [O] `:1186` |
| `tools.maxInlineResultBytes` | 12 (KB) | 스필 후에도 적용되는 인라인 상한, 0이면 비활성 | [O] `:1205` |
| `tools.outputMaxColumns` | 768 | 줄당 최대 문자 | [O] `settings-schema.ts:1167-1169` |
| `tools.preAdmissionArtifactSpill` | false | | [O] `:1081` |
| `tools.maxTimeout` | 0 | | [O] `:3544` |

- `getSpillConfig`는 KB 값에 `*1024`를 곱해 쓴다. [O] `output-meta.ts:927-944`
- 스필 시: `headBytes > 0`이면 `truncateMiddle({maxBytes: headBytes+tailBytes, maxLines: tailLines*2, maxHeadBytes: headBytes, maxHeadLines: tailLines})`, 아니면 tail-only `{maxBytes: tailBytes, maxLines: tailLines}`. [O] `output-meta.ts:1041-1053`
- 백스톱: 마커 예약 256바이트(`budget = maxInlineBytes - 256`), 결과가 상한 초과 시 절단 강제. 아티팩트를 저장할 수 없으면 절단하지 않고 원본 유지. [O] `output-meta.ts:1177-1196`
- 스트리밍 상수: `DEFAULT_MAX_LINES=3000`, `DEFAULT_MAX_BYTES=50*1024`, `DEFAULT_MAX_COLUMN=1024`, `DEFAULT_ARTIFACT_MAX_BYTES=10*1024*1024`. [O] `session/streaming-output.ts:26-29`

#### 0.4.2 알림(notice) 원문

알림은 `"\n\n[" + parts.join(". ") + "]"` 형태로 본문 뒤에 붙고, 진단이 있으면 `"\n\nLSP Diagnostics (<summary>):\n<messages>"`가 그 뒤에 붙는다. [O] `tools/output-meta.ts:680-716`

- 한계 알림: `{reached} matches limit reached. Use limit={suggestion} for more`, `{reached} results limit reached. Use limit={suggestion} for more`, `Some lines truncated to {maxColumn} chars`. `suggestion = reached * 2`. [O] `output-meta.ts:691-705`, `tools/list-limit.ts:27-33`
- 절단 알림(`formatTruncationMetaNotice`) 패턴: `Showing last {bytes} of line {n} of {rangeTotal}`; `Showing head and tail of line {n} …; {bytes} middle bytes elided`; `Showing lines {a}-{b} and {c}-{d} of {rangeTotal}; …middle line(s) ({bytes}) elided`; `Showing lines {start}-{end} of {total}` / `Showing {outputLines} of {total} lines`; 바이트 제한이면 ` ({bytes} limit)`; `nextOffset`이 있으면 `. Use :{nextOffset} to continue`; 아티팩트가 있으면 `. Read artifact://{id} for full output`. 아티팩트 상한/실패: `Read artifact://{id} for retained output (at least {bytes} omitted by the artifact storage cap)`, `Artifact storage failed: {diagnostic}`, `Artifact storage omitted at least {bytes}; no artifact reference is available`. [O] `output-meta.ts:606-666` (정확한 문장 조합 순서는 해당 함수 재확인 권장 [I])
- 스트리밍 중간 생략 마커: `[… {N} line(s) elided ({bytes}) …]` 계열. [O] `session/streaming-output.ts:703-706` (정확 문구 재확인 권장 [I])
- `OutputMeta { truncation?, source?, diagnostics?, limits?, eviction? }`; `TruncationMeta`는 `direction("head"|"tail"|"middle")`, `truncatedBy("lines"|"bytes"|"middle")`, `totalLines`, `totalBytes`, `outputLines`, `outputBytes`, `shownRange?`, `artifactId?`, `nextOffset?`, `noticeOwner?:"body"` 등. `noticeOwner:"body"`이면 본문이 자체 푸터를 가지므로 알림을 덧붙이지 않음. [O] `output-meta.ts:35-117, 686`

---

## 1. read

### 1.1 이름·설명·스키마 [O]
- name `read`, label `Read`, essential, `nonAbortable`, `strict`. 설명은 `prompts/tools/read.md`를 Handlebars 렌더(`DEFAULT_LIMIT`, `DEFAULT_MAX_LINES`, `TRUNCATION_DEFAULT`, `RECEIPT_LINES`, `RECEIPT_KIB`, `IS_HL_MODE`, `IS_LINE_NUMBER_MODE`). `tools/read.ts:1468-1490`
- 입력 스키마(zod `.strict()`): `tools/read.ts:1222-1232`
  - `path`: string, 필수. 설명 `path or url; append :<sel> for line ranges or raw mode (e.g. "src/foo.ts:50-100")`
  - `truncation`: enum `head|last|both`, 선택.
- 예: `{"path":"src/foo.ts:50-100"}` / `{"path":"src/foo.ts","truncation":"head"}`.

### 1.2 경로 해석 [O]
- `expandPath`: `@`접두 제거(뒤가 `/`, `~`, Windows 절대경로, `agent://`, `artifact://`, `rule://`, `local:`일 때만) → 유니코드 공백 정규화 → `file://` 제거 → `~`·`~/`·`~\`·`~name` 홈 확장. `tools/path-utils.ts:143`
- 상대경로는 세션 cwd 기준 `resolveReadPath(path, cwd)`. `tools/read.ts:2781`
- 선택자 분리: 마지막 `:` 뒤가 선택자 형식이면 `splitPathAndSel`이 분리, `path:1-50:raw`, `path:raw:1-50` 합성 허용. `tools/path-utils.ts:148`
- 존재하지 않는 경로: (1) ACP bridge 읽기 시도, (2) 원격 마운트가 아니면 `findUniqueSuffixMatch`(네이티브 `glob`, 패턴 `**/<정규화 경로>`, `hidden:true`, 타임아웃 `GLOB_TIMEOUT_MS=5000`)로 **정확히 1개**일 때만 자동 해석, (3) 그 외 `Path '{p}' not found`. `tools/read.ts:1151, 2791-2818`
- 자동 해석되면 본문 앞에 `[Path '{from}' not found; resolved to '{to}' via suffix match]`가 붙고 `details.suffixResolution = {from,to}`. `tools/read.ts:1218`

### 1.3 선택자 문법 [O]
- `ParsedSelector = none | raw | conflicts | lines{ranges, raw?}`. 범위 정규식 `^L?(\d+)(?:([-+])L?(\d+)?)?$`(대소문자 무시). `tools/read.ts:1297-1345`
- 의미: `:50`/`:50-` = 50행부터; `:50-200` 포함 범위; `:50+150` = 50행부터 150줄; `:5-16,960-973` 다중 범위(정렬·겹침 병합); `:raw`; `:2-4:raw`/`:raw:2-4`; `:conflicts`. `prompts/tools/read.md`
- 오류 원문 `tools/read.ts:1320-1334`:
  - `Line selector 0 is invalid; lines are 1-indexed. Use :1.`
  - `Invalid range {start}+{count}: count must be >= 1.`
  - `Invalid range {start}-{end}: end must be >= start.`
- `Multi-range line selectors are not supported for directory listings.` (아카이브 디렉터리: `…for archive directory listings.`) `read.ts:2206, 2826`

### 1.4 처리 분기 순서 [O]
`file://` 확장 → `conflict://` → URL(`fetch.enabled`로 게이트; 꺼져 있으면 `URL reads are disabled by settings.`) → 내부 URL(`agent://`,`artifact://`,`rule://`,`local://`,`memory://`; `#handleInternalUrl` `read.ts:3519`) → 아카이브(`#readArchive` `read.ts:2175`) → SQLite(`#readSqlite` `:2267`) → 로컬 stat → 디렉터리 → `:conflicts` → 이미지 → 노트북 → 문서 변환 → 텍스트. (`tools/read.ts:2671-3450`, 정확한 상호 순서는 일부 [I])

1. **디렉터리**: `#readDirectory`(`read.ts:3602`). `READ_DIRECTORY_MAX_DEPTH=2`, `READ_DIRECTORY_CHILD_LIMIT=12`(`:3608-3609`). 빈 디렉터리 `(empty directory)`. 잘림: `[Listing truncated at {shownLines} lines / {KiB} KiB[; retained last|first and last lines]; read a deeper subpath (e.g. {absolutePath}/<subdir>) to narrow the view]`(`:443-452`). 읽기 실패: `Cannot read directory: {message}`. 방향 route `dir-local` 기본 head.
2. **이미지**: MIME 판정 후 `truncation` 명시 시 `Explicit truncation for image reads is not yet supported.`; 크기 > `MAX_IMAGE_INPUT_BYTES`(20 MiB, `utils/image-limits.ts:2`) → `Image file too large: {size} exceeds {max} limit.`. 성공 content = `[{type:"text",text:"Read image file [{mime}]\n{dimensionNote?}"}, {type:"image", data, mimeType}]`. `read.ts:2872-2904`, `utils/image-loading.ts:123-129`
3. **노트북**: `:raw`가 아니면 `# %% [type] cell:N` 편집 가능 텍스트로 변환. `prompts/tools/read.md`
4. **문서 변환**: `.pdf .doc .docx .ppt .pptx .xls .xlsx .rtf .epub` markit 변환. 실패 본문 `[Cannot read {ext} file: {error|"conversion failed"}]`. `read.ts:114, 2954`
5. **구조 요약**: 선택자 없음 + `read.summarize.enabled` → 네이티브 `summarizeCode`. 푸터 `[NN lines across MM elided regions; read <path>:raw or a line range like <path>:1-9999 for verbatim content]`. 상한 `MAX_SUMMARY_BYTES=2MiB`, `MAX_SUMMARY_LINES=20_000`. `read.ts:2468-2501`; 관련 설정 `read.summarize.*` `settings-schema.ts:2780-2810`(기본값 세부 [U]).
6. **텍스트**: 스트리밍 라인 수집(`streamLinesFromFile`) 후 접두 부착.

### 1.5 라인번호·해시 앵커 출력 형식 [O]
- 표시 모드: `hashLines = !raw && !immutable && hasEditTool && editMode==="hashline" && readHashLines!==false`; `lineNumbers = !raw && (hashLines || readLineNumbers===true)`. `utils/file-display-mode.ts:25-45`
- 설정 기본: `readLineNumbers=false`, `readHashLines=true`. `settings-schema.ts:2681-2697`
- 형식: hash 모드 `{N}{hh}|{line}` (예 `41th|def alpha():`); 라인번호 모드 `{N}|{line}`(`read.ts:140-152`); raw는 접두 없음. 내부 URL(artifact/agent/memory)은 hash 모드 끔.
- 범위 읽기 컨텍스트: 시작 > 1이면 앞 `RANGE_LEADING_CONTEXT_LINES=1`, limit가 있으면 뒤 `RANGE_TRAILING_CONTEXT_LINES=3`. `read.ts:500-501, 3063-3068`
- 한도 계산 `read.ts:3070-3091`: raw → 줄 무한, 바이트 `max(RAW_COLLECTOR_MAX_BYTES(2MiB), readArtifactSpillThreshold*1024)`; 선택자 없는 receipt → 줄 `read.receiptBudgetLines`(기본 50), 바이트 `read.receiptBudgetBytes`(기본 10KB); 그 외 줄 `min(limit+leading+trailing, 3000)`, 바이트 `max(50KB, maxLines*512)`. 기본 limit = `clamp(read.defaultLimit(기본 300), 1..3000)`. (`settings-schema.ts:2701-2735`)
- 방향: `read.truncation`(기본 `last`) — 로컬 bare/아카이브 멤버 bare에만 적용, 나머지 route는 `head`. 명시 `truncation` 인자가 우선. `read.ts:1222-1232` 주석, `tools/read-internals.ts` [I].
- 범위 초과: `Line {requestedStart+1} is beyond end of file ({total} lines total). {suggestion}` (`read.ts:3121`); 다중 범위: `[Range {bound} is beyond end of file ({N} lines total); skipped]` (`:2096`).
- 더 있을 때 푸터: `\n\n[{remaining} more lines in file. Use :{next} to continue]` (`:3198, 3353`).
- 방향성 윈도우 푸터(`read.ts:418-430`): `[Showing last {n} of {total} lines …; omitted lines 1-{start-1}; re-read {path}:1-{total} or {path}:raw for the full file]` 등. Raw 상한: `[Raw read capped at {max} of {size}[; retained …]; re-read a line range …]`(`:454-457`) — 문장 전문은 해당 줄 재확인 권장.
- 일반 바이너리 파일 텍스트 읽기 가드 [U]. 아카이브 내 바이너리: `Explicit truncation for binary archive entries is not yet supported.`(`read.ts:2223`).
- 기타 오류 원문: `Path '{readPath}' not found inside archive`(`read.ts:2193`), `Unsupported SQLite selector`(`:2401`), `Explicit truncation for conflict:// regions is not yet supported.`, ``Reading `conflict://*` is not supported — wildcards are write-only. Use the `<path>:conflicts` read selector for the full list of conflicts in a file, or read `conflict://<N>` to inspect a single block.``

### 1.6 details 구조 [O] `tools/read.ts:1268-1290`
`ReadToolDetails { kind?: "file"|"url", truncation?, isDirectory?, resolvedPath?, suffixResolution?{from,to}, url?, finalUrl?, contentType?, method?, notes?[], meta?, spillEligible?, displayContent?{text,startLine}, summary?{lines,elidedSpans,elidedLines}, conflictCount? }` (필드 목록은 근거 범위 내 확인, 세부 타입은 재확인 권장)

### 1.7 부가
- read/search가 보여준 줄은 세션 `FileReadCache`에 기록(`recordContiguous`/`recordSparse`) → hashline stale-앵커 복구에 사용. `read.ts:1824, 1977, 2112, 3214, 3297`, `edit/file-read-cache.ts`

---

## 2. bash

### 2.1 이름·스키마 [O]
- name `bash`, label `Bash`, essential, exclusive, strict. 설명은 `prompts/tools/bash.md` 렌더. `tools/bash.ts:935-970`
- 입력 스키마 `tools/bash.ts:553-564`:
  - `command`: string, 필수 (`command to execute`)
  - `env`: record(key `^[A-Za-z_][A-Za-z0-9_]*$`, value string), 선택 (`extra env vars`)
  - `timeout`: number, `.default(300)`, 선택 (`timeout in seconds, NOT milliseconds (30 = 30s)`)
  - `cwd`: string, 선택 (`working directory`)
  - `pty`: boolean, 선택 (`run in pty mode`)
  - `activity`: 선택, 엄격 `{kind:"browser", provider:"aside", mode:"repl"|"exec"}`; 어긋나면 조용히 버려짐
  - `async`: boolean, 선택 — `async.enabled`일 때만 스키마에 추가(`async.enabled` 기본 false, `settings-schema.ts:3563`)
- 예: `{"command":"ls -la","timeout":30}`, `{"command":"npm test","cwd":"packages/app","env":{"CI":"1"}}`

### 2.2 타임아웃 [O]
- `TOOL_TIMEOUTS.bash = {default:300, min:1, max:3600}`, `clampTimeout`. `tools/tool-timeouts.ts`
- 클램프되면 알림 `Timeout clamped to {eff}s (requested {req}s; allowed range 1-3600s).` `bash.ts:909`
- 타임아웃 발생: `Command timed out after {N} seconds` (`bash.ts:985, 1664, 2157, 2959`); 취소 `Command cancelled`/`Command aborted`(`formatBashFailureMessage` 부근 `bash.ts:304-356`).
- `tools.maxTimeout` 기본 0(`settings-schema.ts:3544`); bash 클램프와의 결합 위치 [U].
- 긴 sleep 어드바이저(`tools/bash-sleep-advisory.ts`): 120초 이상 sleep 요청 시 비차단 알림 부착(세부 문구는 해당 파일 참조 [U]).

### 2.3 실행 준비 (`#prepareBashExecution`, `bash.ts:1363-1634`) [O]
1. env 키 검증: `Invalid bash env name: {key}` (`bash.ts:704`).
2. `bash.stripTrailingHeadTail` 설정(`settings-schema.ts:2875`) 시 네이티브 `applyBashFixups`로 끝의 `| head …`/`| tail …` 등 제거 (`bash-command-fixup.ts`).
3. `cwd` 미지정이면 선두 `cd <한 단어> &&`를 cwd로 승격(`bash.ts:239-255`).
4. 제한 프로필(read-only/allowlist) 검사 — 메시지 예 `Read-only bash command could not be normalized safely.`, `Command blocked by restricted role-agent bash allowlist.` (`bash.ts:1406-1448`).
5. `bashInterceptor.enabled`(`settings-schema.ts:2868`) 시 `checkBashInterception`, 차단 메시지 `interception.message ?? "Command blocked"`.
6. 내부 URL 확장: 명령에 `artifact://` 등이 있으면 확장 불가 오류(`artifact:// URLs cannot be expanded in bash commands; read them through the internal reader instead.` — 본 문서 작성 중 bash 도구가 실제로 이 문구를 반환했음; 소스 위치 `bash.ts:1474-1554` 부근 [I]).
7. cwd 해석: ENOENT면 ``Working directory does not exist: {commandCwd}. Pass an existing directory as `cwd` (relative paths resolve against {session.cwd}); the command was not run.`` (`bash.ts:1563`); 디렉터리가 아니면 `Working directory is not a directory: {commandCwd}` [I].
8. 타임아웃 클램프와 알림 수집.

### 2.4 `execute` 선검사 오류 [O] `bash.ts:1841-1870`
- `Async bash execution is disabled. Enable async.enabled to use async mode.`
- `Read-only bash does not allow PTY mode.`
- `Async job manager unavailable for this session.`
- `Background job limit reached. Wait for running jobs to finish or cancel one.`

분기: `async:true` → 백그라운드 잡; ACP 터미널 능력 있음 → 브리지; 비-PTY + 잡 매니저 → 관리형 잡(포그라운드 대기, 폴드/자동 백그라운드); `pty:true` + UI → PTY; 아니면 `executeBash`. [O] `docs/bash-tool-runtime.md`, `bash.ts:1957-` (PTY 세부 [U])

### 2.5 셸 실행기 (`exec/bash-executor.ts`) [O]
- 셸 설정 `settings.getShellConfig()` → `{shell, env, prefix}`. 프로젝트 훅 환경변수 제거. 영속 셸 세션 재사용(`oneShot !== true`) 또는 일회성 셸. `exec/bash-executor.ts:524-612`
- 비대화형 환경 기본값(`exec/non-interactive-env.ts`): `PAGER`/`GIT_PAGER`/… `=cat`, `TERM=dumb`, `NO_COLOR=1`, `GIT_TERMINAL_PROMPT=0`, `GIT_EDITOR=true`, `DEBIAN_FRONTEND=noninteractive` 등(전체 목록은 해당 파일 직접 복사 권장). `CI`는 설정하지 않음(`docs/bash-tool-runtime.md`).
- stdout/stderr는 단일 스트림으로 `OutputSink`에 합쳐진다. 스트리밍 프리뷰 스로틀 50ms [I].
- `BashResult {output, exitCode: number|undefined, cancelled, truncated, totalLines, totalBytes, outputLines, outputBytes, artifactId?, …}`.
- bash 출력 tail 윈도우: 기본 **1024 바이트**(`BASH_DEFAULT_OUTPUT_TAIL_BYTES`), `tools.artifactTailBytes`가 **명시 설정**된 때만 해당 값(KB) 사용. `tools/output-meta.ts:955-968`

### 2.6 결과 텍스트 / 실패 형식 [O]
- 성공: 본문 + 알림. 출력이 비면 `(no output)`. `bash.ts:417, 974`
- 실패는 `ToolError` throw. `formatBashFailureMessage`(`bash.ts:304-356`): exit code 미상 `Command failed: missing exit status`; 비제로 `Command exited with code {N}`; 본문 앞에 출력(꼬리 절단), 전체 `BASH_ERROR_MAX_BYTES = 4096` 바이트 이내(`bash.ts:115`).
- `details`: `{timeoutSeconds, requestedTimeoutSeconds?, terminalId?, activity?, async?: {state:"running", jobId, type:"bash"}, foldReason?, meta?}` (`bash.ts:1024-1068`, 필드 완전성 재확인 권장 [I]).

### 2.7 백그라운드/폴드
- 시작 결과: `Background job {jobId} started: {label}` + 완료 시 자동 전달 안내 (`bash.ts:1077`). 문구 전체는 `bash.ts:1044-1087` 직접 확인 필요.
- `DEFAULT_AUTO_BACKGROUND_THRESHOLD_MS = 60_000`(`bash.ts:156`); 대기 시간 `min(threshold, timeoutMs-1000)`(`:1345`). `bash.autoBackground.enabled` 기본 false [O] (`settings-schema.ts:3596-3598`), `thresholdMs` `:3606`.
- 사용자 폴드(Alt+Shift+B 두 번 / steer)는 도구 설명 기준 동작. 상태 머신 [U].

---

## 3. edit

### 3.1 이름·모드 선택 [O]
- name `edit`, label `Edit`, essential, `nonAbortable`, exclusive, strict. 파라미터·설명은 **모드에 따라 달라진다**. `edit/index.ts:400-470`
- 모드: `replace | patch | hashline | vim | apply_patch`. `edit.mode` enum `auto|apply_patch|hashline|patch|replace|vim`, 기본 `auto`. `utils/edit-mode.ts:3-24`, `settings-schema.ts:2609`
- 결정 우선순위(`resolveEditModeDetails`, `utils/edit-mode.ts:149-213`): ① 환경 `GJC_EDIT_VARIANT`/`PI_EDIT_VARIANT`(`auto`/빈값=미강제, 잘못된 값 `Invalid GJC_EDIT_VARIANT: {raw}`) ② `edit.modelVariants` 매칭 규칙 ③ `edit.mode`가 `auto` 아님 ④ 모델 카탈로그 추천 ⑤ 내장 패밀리 매핑 ⑥ `hashline`.
- 패밀리: gpt·codex→`apply_patch`; claude·deepseek·qwen→`replace`; minimax·glm·kimi→`hashline`; unknown→`hashline`(모델 id 마지막 `/` 세그먼트). `edit-mode.ts:45-70`
- 설정: `edit.fuzzyMatch=true`, `edit.fuzzyThreshold=0.95`, `edit.blockAutoGenerated=true`, `edit.streamingAbort=false`, `edit.hashlineAutoDropPureInsertDuplicates=false`, `edit.modelVariants={}`. `settings-schema.ts:2609-2671`
- 환경 오버라이드: `PI_EDIT_FUZZY`, `PI_EDIT_FUZZY_THRESHOLD`(잘못된 값 `Invalid PI_EDIT_FUZZY: {raw}` / `Invalid PI_EDIT_FUZZY_THRESHOLD: {raw}`; `edit/index.ts:152-179` 부근 [I]).
- 설명 소스: replace→`prompts/tools/replace.md`, patch→`patch.md`, hashline→`hashline.md`, apply_patch→`apply-patch.md`, vim→`prompts/tools/vim.md`. `edit/index.ts:22-25, 602-695`

### 3.2 모드별 입력 스키마 [O]
| 모드 | 스키마 | 근거 |
|---|---|---|
| replace | `{path: string, edits: [{old_text: string, new_text: string, all?: boolean}] (min 1)}` | `edit/modes/replace.ts:587-600` |
| patch | `{path: string, edits: [{op?: "create"\|"delete"\|"update", rename?: string, diff?: string}] (min 1)}` | `edit/modes/patch.ts:526-539` |
| hashline | `{input: string, path?: string}` | `hashline/types.ts:29` |
| apply_patch | `{input: string}` | `edit/modes/apply-patch.ts:20-22` |
| vim | `tools/vim.ts` 별도 스키마 | [U] |

- `old_text must not be empty.`, `edits must not be empty.` 류 검증 (`replace.ts:635-637, 761-767`).
- OpenAI 호환 커스텀 도구: apply_patch 모드는 `customFormat={syntax:"lark", definition: edit/modes/apply-patch.lark}`, `customWireName="apply_patch"`; hashline 모드는 `hashline/grammar.lark` 사용. `edit/index.ts:455-478`
- apply-patch Lark 문법 핵심: `*** Begin Patch`, `*** End Patch`, `*** Add File: `, `*** Delete File: `, `*** Update File: `, `*** Move to: `, `*** End of File`, `@@`, 변경줄 접두 ` `/`+`/`-`. hashline 문법 핵심: `§` 파일 헤더, `«` 앞 삽입, `»` 뒤 삽입, `≔` 교체, 앵커 `[1-9]\d*[a-z]{2}`, `EOF`/`BOF`, 범위 `A..B`. [O] `edit/modes/apply-patch.lark`, `hashline/grammar.lark`

### 3.3 replace 모드 매칭 알고리즘 [O]
흐름(`edit/modes/replace.ts:617-887`):
1. 플랜 모드 가드 → `old_text` 비어있음 검사 → 경로 해석 → 자동생성 파일 가드(`assertEditableFile`) → 경로 뮤텍스.
2. 파일 읽기(8 MiB 상한), BOM 분리, 줄바꿈 감지, LF 정규화; `old_text`/`new_text`도 LF 정규화.
3. `replaceText(content, old, new, {fuzzy, all, threshold})` (`edit/diff.ts:673-751`):
   - `all:true`: 정확 일치 개수 > 0이면 전부 치환; 0이면 퍼지로 반복 치환.
   - 단일: `findMatch`의 `occurrences > 1`이면 `ToolError(formatOccurrenceMatchError)`; 일치 없으면 count 0; 있으면 들여쓰기 보정(`adjustIndentation`) 후 1회 치환.
4. 0건이면 진단: `occurrences > 1`이면 occurrence 오류, 아니면 closest 정보로 `EditMatchError`.
5. 변경 없음: `Edits to {path} resulted in no changes being made.` (`replace.ts:716`)
6. 직렬화(BOM·원 줄바꿈 복원) → `writethrough` → fs 스캔 캐시 무효화 → diff 생성.
- 복수 편집: 한 파일 락 안에서 **순차 적용**; 하나라도 실패하면 전체 중단, 파일 미기록. (`replace.ts:758-887`, 정확한 isError 본문 형식은 재확인 권장 [I])

**매처는 Rust**: JS는 `@gajae-code/natives`의 `editFindMatch(content, target, allowFuzzy, threshold?)`/`editSeekSequence(lines, pattern, start, eof, allowFuzzy)`를 호출. `replace.ts:27-76`, `crates/pi-natives/src/edit.rs`. 코어는 `crates/pi-edit/src/fuzzy.rs`.

`find_match` 단계 (`crates/pi-edit/src/fuzzy.rs:666-704`):
1. 빈 target은 빈 결과.
2. **정확 일치**: 겹치지 않게 반복 탐색. 2개 이상이면 `occurrences`, `occurrence_lines`(최대 5), `occurrence_previews`(각 줄 ±5줄, 줄 80 UTF-16 단위 초과 시 잘림+`…`, 형식 `  {줄번호} | {텍스트}`). 1개면 confidence 1.0.
3. **퍼지 블록 슬라이딩 윈도우**: 줄 단위, 줄 trim + 정규화(따옴표/대시/공백 접기) 후 줄별 `similarity = 1 - levenshtein/maxLen`의 평균. 1차 점수는 들여쓰기 깊이 포함, best `< threshold`이고 `>= 0.8`이면 깊이 무시 2차를 돌려 더 높으면 채택. (`fuzzy.rs:366-662`)
4. 판정: `allow_fuzzy && best >= threshold`일 때 임계 이상 후보가 1개면 matched; 여러 개여도 `best >= 0.97` 이고 `best - second >= 0.08`이면 matched(dominant). 그 외 `closest`/`fuzzy_matches`만 기록. (`fuzzy.rs:673-703`)
- 상수 (`fuzzy.rs:17-39`): `DEFAULT_FUZZY_THRESHOLD=0.95`, `SEQUENCE_FUZZY_THRESHOLD=0.92`, `FALLBACK_THRESHOLD=0.8`, `CONTEXT_FUZZY_THRESHOLD=0.8`, `PARTIAL_MATCH_MIN_LENGTH=6`, `PARTIAL_MATCH_MIN_RATIO=0.3`, `OCCURRENCE_PREVIEW_CONTEXT=5`, `OCCURRENCE_PREVIEW_MAX_LEN=80`, `MAX_RECORDED_MATCHES=5`, `DOMINANT_FUZZY_MIN_CONFIDENCE=0.97`, `DOMINANT_FUZZY_DELTA=0.08`, `CHARACTER_MATCH_THRESHOLD=0.92`.
- 매처 입력 상한 `PI_NATIVE_MAX_FUZZY_UNITS`(기본 16M UTF-16 단위, 초과 시 빈 결과) — `crates/pi-natives/src/edit.rs` 상단 [I].
- 시퀀스 매처(patch 모드 컨텍스트): exact → trim-trailing → trim → comment-prefix → unicode → (퍼지 허용 시) prefix → substring → fuzzy → fuzzy-dominant → character. 전략 문자열 enum: `exact|trim-trailing|trim|comment-prefix|unicode|prefix|substring|fuzzy|fuzzy-dominant|character`. `replace.ts:99-109`; 각 단계의 정확한 신뢰도 값은 `fuzzy.rs:790-1020` 직접 확인 필요 [U].

**오류 원문** (`edit/modes/replace.ts:129-198`, `edit/diff.ts:290`, `crates/pi-edit/src/fuzzy.rs:1213-1259`):
- 후보 없음(퍼지 허용): `Could not find a close enough match in {path}.`; 퍼지 끔: `Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.` (문구는 재확인 권장 [I])
- closest 있음: 위 첫 줄 + `Closest match ({round(conf*100)}% similar) at line {startLine}:` + `  - {검색 텍스트 첫 상이 줄}` / `  + {실제 줄}` + 힌트(`Found {N} high-confidence matches. Provide more context to make it unique.` / `Closest match was below the {round(threshold*100)}% similarity threshold.` / `Fuzzy matching is disabled. Enable 'Edit fuzzy match' in settings to accept high-confidence matches.`) [I]
- 다중 일치(확인): `Found {N} occurrences in {path}{ (showing first 5 of N)}:\n\n{previews}\n\nAdd more context lines to disambiguate.` (path 없는 변형 `Found {N} occurrences{…}:`)
- 큰 파일(확인): ``File too large to edit safely: {path} is {size} bytes (limit 8388608). …`` (`MAX_EDIT_FILE_BYTES = 8*1024*1024`, `edit/read-file.ts:15-33`)
- 파일 없음: `File not found: {path}` (`edit/read-file.ts:42`)
- 자동 생성 파일 가드: `edit.blockAutoGenerated`(기본 true)일 때 `tools/auto-generated-guard.ts`가 헤더 마커를 검사하고 `Cannot modify auto-generated file: {path}` 로 시작하는 오류를 낸다(전체 문구·패턴 목록은 해당 파일 직접 확인 필요 [U]).
- 플랜 모드: `tools/plan-mode-guard.ts` (예 `Plan mode: only the plan file may be modified ({planFilePath}).` — 정확 문구 재확인 권장 [I]).

**성공 출력**: 단일 `Successfully replaced text in {path}.`, `all`로 N>1회면 `Successfully replaced {N} occurrences in {path}.` (`replace.ts:737-738, 851-852`). `details = {diff, path, firstChangedLine, diagnostics, meta, oldText, newText}` (`edit/renderer.ts:47-80`).

### 3.4 hashline 모드 [O]
- 앵커 해시: `computeLineHash(idx, line)` = `HL_BIGRAMS[Bun.hash.xxHash32(line, 0) % 647]`, 줄 정규화는 `\r` 제거 후 trimEnd, `idx` 무시. 소스 주석: "xxHash32 mod 647 over HL_BIGRAMS". `HL_BIGRAMS`는 `hashline/bigrams.json`(647개, 순서 고정)을 그대로 복사해야 한다. `hashline/hash.ts:24-26, 122-138`. 문자열 인코딩(UTF-8 추정)은 [I].
- 앵커 문자열 `{N}{hh}`, 표시 `{N}{hh}|{text}`(`HL_BODY_SEP="|"`, `HL_HASH_WIDTH=2`). 연산 기호 `«`(앞 삽입), `»`(뒤 삽입), `≔`(교체/삭제), `§`(파일 헤더). `hash.ts:105-116`
- 입력 파싱: `hashline/input.ts`(헤더 `§PATH`, `*** Begin Patch` 등 제거, 같은 경로 섹션 병합), `hashline/parser.ts`(연산 파싱). 입력 오류 예: `input must begin with "§PATH" on the first non-blank line …`(`input.ts:39-44` 부근 [I]).
- 앵커 불일치 오류(`hashline/anchors.ts:81-153`): 첫 줄 `Edit rejected: {N} anchor(s) do not match the current file (marked *).` 이어서 최신 내용을 `{marker}{N}{hash}|{text}` 형식으로 ±2줄 컨텍스트와 함께 제시, 이동 후보 탐색창 20줄(`hashline/constants.ts`). **주의**: Rust 구현(`crates/pi-edit/src/modes/hashline/mismatch.rs:79-90`)에는 `Edit rejected{path}: file changed between read and edit.` / `hash #N is not from this session.` 등 다른 문구가 있다 — TS 경로가 실사용인지 Rust 경로가 실사용인지 [U].
- `File not found: {path}` — 앵커 있는 편집인데 파일이 없을 때 (`hashline/execute.ts:228, 261`). BOF/EOF 삽입만이면 새 파일 생성.
- 변경 없음: `Edits to {path} resulted in no changes being made.` (`hashline/execute.ts:53`).
- stale 앵커 복구: `FileReadCache`의 read/search 스냅샷에 편집을 재생해 3-way 병합(`hashline/recovery.ts`, `edit/file-read-cache.ts`). 성공 경고 문구 및 캐시 크기 상수 세부는 [U].
- 성공 본문/미리보기: 컴팩트 diff 미리보기(`hashline/diff-preview.ts`) 형식 및 `Updated {path}`/`Created {path}` 류는 `hashline/execute.ts:306-326` 참조 [I]. 결과는 untrusted 래핑될 수 있음 [I].
- 접두 복사 방지: 페이로드 줄의 `123ab|` 접두 자동 제거 (`hashline/prefixes.ts`).

### 3.5 patch 모드
- 엔트리 `op` 기본 `update`; `update`는 hunk(`@@`/`@@ <앵커>`, 본문 ` `/`+`/`-`), `create`는 전체 내용, `delete`, `update+rename`. `prompts/tools/patch.md`, `edit/modes/patch.ts:526-539`
- 가드 실패는 쓰기 전 거부(`collectPatchGuardFailures`, `edit/index.ts:70-133`). 경로 뮤텍스: 프로세스 내 async mutex + `<path>.lock` 교차 프로세스 락(`edit/path-mutation-lock.ts`, 상수 세부 [U]).
- 결과 본문 `Created|Deleted|Updated {path}` / `Updated and moved {path} to {rename}` [I] (`patch.ts:756-799`).
- `applyPatch`(`edit/diff.ts`) 내부 hunk 매칭 순서·오류 문구 [U]. 

### 3.6 apply_patch 모드
- 입력 `{input}` = `*** Begin Patch … *** End Patch`. hunk를 `{path, op, rename, diff}`로 낮춰 `executePatchSingle` 재사용. hunk 없으면 `No files were modified.` [I]. 멀티 파일은 순차 실행, 실패 파일은 `Error editing {path}: {message}`. `edit/modes/apply-patch.ts`, `edit/index.ts:228-306, 602-648`

### 3.7 edit 공통
- `EditToolDetails { diff, firstChangedLine?, diagnostics?, op?, move?, meta?, perFileResults?[], oldText?, newText?, path? }` (`edit/renderer.ts:47-80`).
- diff 생성 `generateDiffString(old, new, contextLines)` — 네이티브 `diffLines`, 형식 `{+|-| }{줄번호}|{내용}`, 생략 `...` (`edit/diff.ts:61-140`, `crates/pi-natives/src/diff.rs`; 컨텍스트 줄 수 4는 [I]).
- LSP 지연 진단은 `queueDeferredMessage`로 주입 (`edit/index.ts:745-759` 부근 [I]).

---

## 4. write

### 4.1 이름·스키마 [O]
- name `write`, label `Write`, discoverable(기본 essential 포함), exclusive, nonAbortable, strict. 설명 `prompts/tools/write.md`. `tools/write.ts:211-239`
- 스키마(zod, `.strict()` 아님): `{path: string("file path"), content: string("file content")}` 둘 다 필수. `tools/write.ts:62-65`
- 예: `{"path":"src/new.ts","content":"export {}\n"}`

### 4.2 실행 분기 (`execute`, `write.ts:691-832`) [O]
1. hash 표시 모드일 때 `content`의 모든 비공백 줄이 `{N}{hh}|` 접두면 접두 제거하고 결과에 `\nNote: auto-stripped hashline display prefixes from content before writing.` 추가 (`write.ts:526, 710`).
2. 내부 URL이고 `handler.write`가 있으면 위임, 성공 `Successfully wrote {cleanContent.length} bytes to {path}` (`write.ts:708`).
3. `conflict://` URI: 스코프가 붙으면 ``Conflict URI scope '/{scope}' is read-only — read `conflict://{id}/{scope}` to inspect that side. To write, drop the scope (`conflict://{id}`) and put the chosen content (or shorthand like `@{scope}`) in `content`.`` (`write.ts:723`).
4. 아카이브 멤버 쓰기(`archive.ext:path/inside`): 오류 `Archive write path must target a file inside the archive`, `Archive write path must target a file, not a directory` (`write.ts:135-152`); 성공 `Successfully wrote {content.length} bytes to {outputPath}` (`:348`).
5. SQLite 행 쓰기: 오류 `SQLite write paths do not support query parameters`, `SQLite write path must target a table`, `SQLite write target resolves outside the workspace: {absolutePath}`, `SQLite deletes require a row key in the path`, `SQLite write content must be valid JSON5: {error}`, `SQLite write content must be a JSON object` (`write.ts:160-201, 429-452`). content는 JSON5 파싱(키 지정 시 UPDATE, 없으면 INSERT, 빈 content는 DELETE) [I].
6. 일반 파일: 플랜 모드 가드 → 기존 파일이면 자동생성 가드 → ACP 브리지 쓰기 가능하면 브리지 → 아니면 LSP writethrough로 쓰기 → fs 스캔 캐시 무효화·`fileReadCache.invalidate` (`write.ts:774-831` [I]).

### 4.3 덮어쓰기 규칙·원자성 [O] (`tools/atomic-file-write.ts`)
- 존재 파일은 확인 없이 **덮어씀**. 부모 디렉터리는 `mkdir -p`로 자동 생성(`atomic-file-write.ts:573` 부근 [I]).
- 원자적 게시: 같은 디렉터리의 임시 파일(`.{basename}.{pid}.….tmp`)에 배타 생성(`wx`) 후 쓰고 `rename`. 임시 이름 충돌 재시도 8회. 심볼릭 링크는 따라가 referent 교체, 게시 직전 대상 신원 재검증(예: `destination '{dest}' was retargeted while staging; refusing to overwrite a different file`). 신뢰 경계 밖이면 `write target '{path}' resolves outside trust boundary '{boundary}'`. [I/O 혼재 — 세부 상수(재시도 백오프 등)는 파일 직접 확인 필요]
- 오류 문구: 디렉터리면 `Cannot write '{dest}': path is a directory.`; 권한 오류면 `Permission denied writing '{dest}' ({code}). …`(문구 전체 `atomic-file-write.ts:98-111`). `ToolError`.

### 4.4 출력
- 성공: `Successfully wrote {cleanContent.length} bytes to {displayPath}` — `length`는 JS 문자열 길이(UTF-16 코드 유닛), 바이트 수가 아니다. `write.ts:794, 811`
- 진단이 있으면 `details = {diagnostics, meta…}`, 없으면 `{}` [I].

---

## 5. find

### 5.1 이름·스키마 [O] `tools/find.ts:46-57, 143-160`
- name `find`, label `Find`, discoverable(기본 essential 포함), shared, strict, summary `Find files and directories matching a glob pattern`. 설명 `prompts/tools/find.md`.
- 스키마(zod `.strict()`):
  - `paths`: string[] (원소 설명 `glob including search path`), **min 1**, 필수 (`globs including search paths`)
  - `hidden`: boolean, 기본 true, 선택 (`include hidden files`)
  - `gitignore`: boolean, 기본 true, 선택 (`respect gitignore`)
  - `limit`: number, 기본 1000(`DEFAULT_LIMIT`), 선택 (`max results`)
  - `timeout`: number, min 0.5, max 60, 기본 5, 선택 (`timeout in seconds (0.5–60)`)
- 상수: `DEFAULT_GLOB_TIMEOUT_MS=5000`, `MIN_GLOB_TIMEOUT_MS=500`, `MAX_GLOB_TIMEOUT_MS=60_000` (`find.ts:57-60`).

### 5.2 실행 [O] `find.ts:162-440`
1. `validateFindPathInputs`: 중괄호 밖 `,` 포함 원소 거부(문구 ``paths is an array — pass ["a", "b"] not ["a,b"]`` 계열 [I]).
2. 각 패턴은 trim/따옴표 제거 후 `\`→`/`. 내부 URL: glob 문자 포함 시 `Glob patterns are not supported for internal URLs: {pattern}`, 백킹 파일 없으면 `Cannot find internal URL without a backing file: {pattern}`.
3. 빈 패턴: ``\`paths\` must contain non-empty globs or paths``.
4. 다중 경로에서 존재하지 않는 항목은 건너뛰고 노트 `Skipped missing paths: {…}`(`find.ts:246`), 전부 없으면 `Path not found: {a, b}`(`:209`).
5. 베이스/글롭 분리 `parseFindPattern`(`tools/path-utils.ts:420-448`): glob 문자 세그먼트 기준. glob 없음 → `{basePath: pattern, globPattern: "**/*"}`; 첫 세그먼트부터 glob이면 base `"."`, `**/`로 시작하지 않으면 `**/` 접두; 그 외 앞부분 base/뒷부분 glob.
6. `Searching from root directory '/' is not allowed`(`find.ts:223`); `Limit must be a positive number`(`:228`); 타임아웃 = clamp(round(timeout*1000), 500, 60000).
7. `Path not found: {scopePath}`(`:302, 326`), `Path is not a directory: {searchPath}`(`:335`).
8. 네이티브 `glob({pattern, path, fileType: File, hidden, maxResults: limit, sortByMtime: true, gitignore, signal, timeoutMs}, onMatch)`; mtime 내림차순 정렬. 진행 스트림 200ms [I].
9. 타임아웃: 부분 결과 + 알림 `find timed out after {N}s; returning {M} partial matches — increase timeout or narrow pattern` (`find.ts:423-424`).
10. 결과 경로는 cwd 상대, 디렉터리는 끝에 `/` [I].

### 5.3 출력 [O]
- 결과 없음: `No files found matching pattern` (+ 노트), `details.fileCount=0` (`find.ts:263`).
- 있음: 경로를 `\n`으로 연결; limit 도달 시 `meta.limits.resultLimit={reached: limit, suggestion: limit*2}` → `[{limit} results limit reached. Use limit={2*limit} for more]`; 이후 50 KB 바이트 상한 head 절단 [I].
- `FindToolDetails { truncation?, resultLimitReached?, meta?, scopePath?, fileCount?, files?, truncated?, error?, cwd?, missingPaths? }` [I]. 커스텀 `FindOperations{exists, stat?, glob}` 백엔드 지원 [O] `find.ts` 상단.

### 5.4 네이티브 glob 시그니처 (구현 제외) [O]
`crates/pi-natives/src/glob.rs`: `#[napi] glob(options: GlobOptions, on_match?: ThreadsafeFunction<GlobMatch>) -> Promise<GlobResult>`
- `GlobOptions { pattern, path, file_type?(File|Dir|Symlink), recursive?, hidden?, max_results?, gitignore?, cache?, sort_by_mtime?, include_node_modules?, signal?, timeout_ms? }`(JS는 camelCase)
- `GlobResult { matches: GlobMatch[], total_matches }`, `GlobMatch { path, file_type, mtime?, size? }` (`crates/pi-natives/src/iofs.rs`; 정확한 줄번호·기본값 재확인 권장)
- 캐시 `fs_cache.rs`, `invalidate_path`/`invalidate_all`로 쓰기 후 무효화. 세부 [U].

---

## 6. search (모델 name `search`; 구현 내부 "grep")

### 6.1 이름·스키마 [O] `tools/search.ts:59-77, 257-266`
- name `search`, label `Search`, discoverable(기본 essential 포함), shared, strict. 설명 `prompts/tools/search.md`를 표시 모드로 렌더.
- 스키마(`.strict()`): `pattern`(string 필수, `regex pattern`), `paths`(string[] min 1, 선택, 생략 시 `["."]`), `i`(boolean, `case-insensitive search`), `gitignore`(boolean, `respect gitignore`), `skip`(number, `files to skip before collecting results — use to paginate when the prior call hit the file limit`), `timeout`(number 0.5–60, 기본 5). 스키마 세부는 `search.ts:59-77` 직접 재확인 권장.

### 6.2 상수 [O] `search.ts:81-97`
`DEFAULT_FILE_LIMIT = 20`, `MULTI_FILE_PER_FILE_MATCHES = 20`, `SINGLE_FILE_MATCHES = 200`, `INTERNAL_TOTAL_CAP = 2000`(값은 직접 재확인 권장 [I]), 타임아웃 기본 5000ms/최소 500/최대 60000. 컨텍스트 줄: `search.contextBefore` 기본 1, `search.contextAfter` 기본 3 [O] (`settings-schema.ts:3002-3004, 3019-3021`).

### 6.3 실행 [O] `search.ts:273-700`
1. 오류: `Pattern must not be empty`(`:299`), `Skip must be a non-negative number`(`:304`), ``paths is an array — pass ["a", "b"] not ["a,b"]``.
2. 아카이브 멤버 경로는 텍스트 멤버를 임시 파일로 풀어 검색 후 결과 경로 복원(`resolveArchiveSearchPaths`, `search.ts:135`), 호출자가 `finally`에서 cleanup.
3. 스코프 해석 `resolveToolSearchScope` 세부 [U].
4. 패턴에 `\n` 또는 `\\n`이 있으면 `multiline: true`.
5. 네이티브 `grep({pattern, path, glob, ignoreCase, multiline, hidden, gitignore, cache, maxCount, contextBefore, contextAfter, maxColumns, mode, signal, timeoutMs})`. 정규식 오류는 `regex parse error`로 시작하면 `ToolError`로 전달 [I].
6. JS 후처리: 파일별 그룹 → 파일당 상한 → 다중 스코프에서만 `skip`/파일 20개 윈도우 → 라운드 로빈 인터리브 [I].
7. 시간 초과: `Search timed out after {N}s; increase timeout or narrow paths/pattern` (`search.ts:698`).

### 6.4 출력 형식 [O]
- 매치 없음: `No matches found` (경고 노트가 있으면 `No matches found\n{note}`) (`search.ts:556`), 결과는 untrusted 펜스로 감싸짐 [I].
- 줄 형식: hash 모드 매치 `*{N}{hh}|{line}`, 컨텍스트 ` {N}{hh}|{line}`; 라인번호 모드 `*{N}|{line}`; 비연속 구간 `...` (`tools/match-line-format.ts`, `prompts/tools/search.md`).
- 파일 제한 안내: `Showing files {a}-{b} of {total}. Use skip={b} for the next page, or narrow paths/pattern.` (`search.ts:530`).
- `SearchToolDetails { truncation?, fileLimitReached?, perFileLimitReached?, linesTruncated?, meta?, scopePath?, matchCount?, fileCount?, files?, fileMatches?, truncated?, error?, displayContent?, searchPath?, missingPaths? }` [I].
- 줄 컬럼 절단 알림 `Some lines truncated to {N} chars` (output-meta.ts:703).

### 6.5 네이티브 grep 시그니처 (구현 제외)
`crates/pi-natives/src/grep.rs`: `#[napi] grep(options: GrepOptions, on_match?: ThreadsafeFunction<GrepMatch>) -> Promise<GrepResult>`
- `GrepOptions { pattern, path, glob?, type?, ignore_case?, multiline?, hidden?, gitignore?, cache?, max_count?, offset?, context_before?, context_after?, context?, max_columns?, mode?: content|count|filesWithMatches, max_count_per_file?, signal?, timeout_ms? }`
- `GrepMatch { path, line_number, line, context_before?, context_after?, truncated?, match_count? }`, `GrepResult { matches, total_matches, files_with_matches, files_searched, limit_reached? }`
- 정규식 방언은 프롬프트상 Rust regex(룩어라운드/역참조 없음) `prompts/tools/search.md`. 정확한 줄번호는 재확인 권장 [I].

---

## 7. todo_write

### 7.1 이름·스키마 [O] `tools/todo-write.ts:49-90, 562-574`
- name `todo_write`, discoverable, **exclusive**, strict. 설명 `prompts/tools/todo-write.md`.
- 스키마: `{ops: OpEntry[] (min 1)}`; `OpEntry = {op: "init"|"start"|"done"|"rm"|"drop"|"append"|"note", list?, task?, phase?, items?, text?}`. `TODO_OPS = ["init","start","done","rm","drop","append","note"]` (`tools/todo-contract.ts:30`). `"complete"`/`"completed"`는 `"done"`으로 별칭 변환(`isDoneAlias`, `todo-write.ts:50`).
- `content`가 있고 `task`가 없으면 `content → task`로 매핑 [I] (`todo-write.ts:65-72`).
- 원시 인자 검증 `validateRawTodoArguments`(`todo-contract.ts:48-196`): 알 수 없는 키/op 거부, 힌트 `op must be one of: init, start, done, rm, drop, append, note`, 최대 거부 키 8개 [I]. 세부 문구는 해당 파일 직접 확인.

### 7.2 상태 모델 [O]
- `TodoStatus = pending | in_progress | completed | abandoned`, `TodoItem {content, status, notes?}`, `TodoPhase {name, tasks[]}`. 태스크·페이즈는 이름/내용 문자열로 식별(ID 없음). `todo-write.ts:20-37`
- 영속화: 도구 결과 `details.phases`에서 복원(`findLatestTodoPhasesFromEntries`, `todo-write.ts:137-167`). `storage: "session"|"memory"`(세션 파일 유무).

### 7.3 연산 의미 [O] `todo-write.ts:203-344`
- `init`: 전체 교체(`Missing list for init operation`, `:217`).
- `start`: task를 `in_progress`로(다른 in_progress는 pending으로).
- `done`/`drop`: task 또는 phase 대상을 `completed`/`abandoned`로.
- `rm`: task/phase 제거 또는 비움.
- `append`: `Missing phase name for append operation`, `Missing items for append operation`, 중복은 `Task "{content}" already exists` (`:228-244`).
- `note`: `Missing text for note operation` (`:325`).
- 기타 오류: `Missing task content`(`:175`), `Task "{content}" not found. Tasks are referenced by content, not by IDs — pass the task's full text from the previous result.`(`:182`) / `Task "{content}" not found{hint}`(`:187`), `Missing phase name`(`:195`), `Phase "{name}" not found`(`:199`).
- 정규화: in_progress가 여럿이면 하나만, 하나도 없고 pending이 있으면 첫 pending 승격 [I] (`todo-write.ts:118-133, 342`).

### 7.4 출력 [O] `todo-write.ts:496-556, 576-619`
- 요약(`formatSummary`): 태스크 없으면 `Todo list cleared.`(`:498`); 있으면 `Remaining items: none.` 또는 `Remaining items ({N}):` 목록, 이어서 페이즈별 목록 `✓`(completed) 등 기호(`:518-533`). 기호 전체 매핑과 정확한 줄 형식은 `:496-556` 직접 확인 필요 [I].
- 오류가 있으면 전체 거부: 상태 미변경, 본문 = `formatSummary(이전 상태, errors)` + `\nTodo update was not applied.`(`:555`), `isError: true`, `details = {phases(이전), storage, failureKind: "payload_rejected"}` (`:600`).
- `done`/`drop` 대상 누락: ``Missing task or phase for {op} operation. …`` (`:594`).
- `TodoWriteToolDetails { phases, storage: "session"|"memory", failureKind?: "payload_rejected"|"persistence" }` (`:42`).
- 설정 `todo.reminders`, `todo.reminders.max`, `todo.eager`는 루프 측 기능이며 본 도구에서 사용 여부 [U] (`settings-schema.ts:2957-2979`).

---

## 8. 성능 핫패스

1. **대용량 read**: 전체 로드 대신 `streamLinesFromFile` 스트리밍으로 필요한 줄만 수집(줄·바이트 예산). raw는 2 MiB 또는 `readArtifactSpillThreshold` 중 큰 값. 구조 요약 2 MiB/20,000줄. [O] `read.ts:116-118, 3070-3102`
2. **출력 누적**: `OutputSink`가 tail 버퍼만 유지하고 나머지는 아티팩트로 스필(`DEFAULT_ARTIFACT_MAX_BYTES` 10 MiB). [O] `streaming-output.ts:26-29`
3. **search**: 네이티브 grep(워커풀), 총 매치 상한과 파일 20개 × 파일당 20 매치 제한. [O/I] `search.ts:81-97`
4. **find**: 네이티브 walker, mtime 정렬, `maxResults`. [O] `find.ts` 네이티브 호출부
5. **edit**: 파일 8 MiB 상한(`edit/read-file.ts:15`), 퍼지 매칭은 Rust, diff는 네이티브 `diffLines` (`edit/diff.ts`), 같은 경로 편집은 락으로 직렬화(`edit/path-mutation-lock.ts`). [O]
6. **hashline 해시**: JS `Bun.hash.xxHash32` 경로(주석상 bootstrap 동안 네이티브 미사용) — 줄마다 해시 호출. [O] `hashline/hash.ts` 상단 주석 [I]
7. **지연 로딩**: discoverable 도구는 `LazyAgentTool`, 네이티브는 첫 사용 시 `require`. [O] `tools/descriptors.ts:100-265`
8. 수치 측정은 하지 않음. 위는 코드 구조 근거의 정성 평가.

---

## 9. 재구현 우선순위

| 항목 | 우선순위 | 이유 |
|---|---|---|
| 도구 계약 + 스케줄러(`concurrency` shared/exclusive) | must | 호출 순서 보장 (§0.1) |
| 결과 후처리(스필→백스톱→notice) 및 상수/알림 문구 | must | 모델에 보이는 출력 형식 (§0.4) |
| read: 경로 해석, 선택자 파서, 라인/해시 앵커 출력, receipt/푸터 | must | 편집 입력 (§1) |
| edit: hashline 모드(앵커 해시·파서·적용·불일치 오류) | must | 기본 폴백 모드 (§3.4) |
| edit: replace 모드 + 정확/퍼지 매처(0.95/0.97/0.08), 오류 원문 | must | Claude 계열 기본 (§3.3) |
| bash: 실행·타임아웃 클램프·tail·실패 메시지·4096 바이트 상한 | must | (§2) |
| write: 원자적 게시, 부모 디렉터리 생성, 성공 문구 | must | (§4) |
| find / search + 네이티브 glob/grep 시그니처 | must | (§5, §6) |
| 가용성 게이트·essential 목록·discoveryMode | must | (§0.3) |
| todo_write 연산·정규화·출력 | should | (§7) |
| patch / apply_patch 모드(+Lark 문법) | should | GPT 계열 기본 (§3.5-3.6) |
| hashline stale-앵커 복구 | should | 견고성 (§3.4) |
| 자동 생성 파일 가드, 플랜 모드 가드 | should | 안전장치 |
| bash 백그라운드/폴드/인터셉터/제한 프로필 | should | (§2.7) |
| read: 아카이브/SQLite/이미지/문서 변환/노트북/URL/conflict | should | (§1.4) |
| read 구조 요약(`summarizeCode`) | could | 네이티브 의존 |
| search 아카이브 멤버 검색, 라운드로빈 페이지네이션 | could | (§6.3) |
| bash PTY, 클라이언트 터미널 브리지 | could | UI/ACP 의존 |
| vim 모드 | could | 범위 외 |
| write: `conflict://`, SQLite 행, 아카이브 멤버 쓰기 | could | (§4.2) |

---

## 10. 미확인 항목 [U]

1. `tools/tool-result.ts` 빌더 내부, `OutputMeta` 매핑 세부.
2. read의 일반 바이너리 파일 가드, `streamLinesFromFile` 내부, 구조 요약 출력 세부, URL 경로(`tools/fetch.ts`), SQLite 선택자 전체 문법.
3. bash PTY 경로, 클라이언트 터미널 실패 문구, 잡 라벨 절단 규칙, 폴드 상태 머신, `tools.maxTimeout` 적용 위치, 인터셉터 기본 규칙, 허용 접두 검사.
4. `Bun.hash.xxHash32` 문자열 인코딩 가정(UTF-8) 검증 필요. `hashline/bigrams.json` 파일은 그대로 복사해야 함(본문 미수록).
5. TS 경로(`hashline/*.ts`)와 Rust 경로(`crates/pi-edit/src/modes/hashline/*.rs`) 중 실사용 경로 및 오류 문구 차이.
6. patch 모드 `applyPatch` 내부와 오류 문구, `seek_sequence`의 fuzzy/character 단계 세부(`crates/pi-edit/src/fuzzy.rs:790-1020`).
7. vim 모드(`tools/vim.ts`).
8. `resolveToolSearchScope`, `formatGroupedFiles` 헤더 형식, search 내부 URL 처리.
9. todo 리마인더 주입 로직.
10. 네이티브 grep/glob/fs-scan 내부 알고리즘(요청에 따라 시그니처만 수록).
11. `lsp/index.ts` writethrough 포맷/진단 병합, 아티팩트 작성기 알림 전체 분기.
12. `tools.discoveryMode` 정확한 enum/기본, `tools.artifactTailBytes`/`artifactHeadBytes`/`outputMaxColumns` 기본값, `search.contextBefore/After`·`INTERNAL_TOTAL_CAP` 정확한 값, `bash.autoBackground.enabled` 기본.
13. `LazyAgentTool` 전체 동작과 `search_tool_bm25` 활성화 규칙 상세.
14. 본 문서의 [I] 표기 항목 다수(특히 오류 문구 전문, 줄번호 ±)는 구현 전 해당 줄 재확인이 필요하다.
