# 08. TUI 렌더 파이프라인과 프리징 조사

표기: **[O]** 소스에서 직접 확인 / **[I]** 추정 / **[U]** 미확인. 경로는 upstream 기준 상대 경로(`packages/…`). 줄 번호는 이번에 읽은 판 기준.
실행·측정은 하지 않았다(읽기 전용). "이미 측정된 사실"(키 2~3ms, 델타→표시 39/80ms, 6000토큰 CPU 90%·입력 p95 79ms, 시작 1.4~2.0초·RSS 420MiB)은 `MEASUREMENT.md` 인용이며 이 문서의 원인 분석은 그 숫자와 소스를 맞대 본 추정이다.

## 1. 범위와 읽은 파일

| 파일 | 줄 수 | 역할 | 읽은 범위 |
|---|---|---|---|
| `packages/tui/src/tui.ts` | 6674 | TUI 본체: 렌더 요청·프레임 조립·차분·쓰기 | 렌더 요청/예약/`#doRender`/차분/쓰기/리사이즈/캐시 부분(전수는 아님) |
| `packages/tui/src/components/markdown.ts` | 2184 | 마크다운 렌더, 3단 캐시, 스트리밍 스로틀 | 캐시·`setText`·`#render` 전반, 토큰→줄 변환 본문은 일부만 |
| `packages/tui/src/terminal.ts` | 1251 | `ProcessTerminal`, stdin/resize, `write` | `write`/`#safeWrite`/start 부분 |
| `packages/tui/src/terminal-writer.ts` | 52 | Unix에서 네이티브 `TtyWriter` 사용 | 전체 |
| `crates/pi-natives/src/tty_writer.rs` | 583 | 전용 쓰기 스레드, 역압 계수 | 구조체·pump·write·pending·flush·stop |
| `packages/tui/src/animation-scheduler.ts` | 138 | 16/80ms 애니메이션 틱, 혼잡 시 틱 건너뜀 | 전체 |
| `packages/tui/src/components/{text,box,loader}.ts`, `utils.ts` | 141/173/116/801 | 컴포넌트 캐시, 폭 계산·줄바꿈 래퍼 | 캐시 필드·핵심 함수 |
| `packages/coding-agent/src/modes/interactive-mode.ts` | 3055 | 대화형 모드 본체, `rebuildChatFromMessages` | 1655-1665, 2343-2378 |
| `…/modes/utils/ui-helpers.ts` | 1424 | 세션 재개 때 과거 메시지→컴포넌트 | 755-1013 |
| `…/modes/controllers/event-controller.ts` | 1418 | 에이전트 이벤트→UI(스트리밍 갱신) | 200-340, 734-860, 1136-1170 |
| `…/modes/components/{assistant-message,tool-execution,bash-execution,tool-status-header}.ts` | 688/1483/279/1759 | 메시지·도구·bash 출력·상태줄 | 핵심 메서드 |
| `…/modes/controllers/input-controller.ts` | 2613 | 입력 처리, 도구 펼침/생각 토글 | 2460-2535 |
| `packages/coding-agent/src/session/session-manager.ts` | 25068 | 세션 JSONL 쓰기/읽기/재개 | `_persist`·`#appendEntry…`·`#rewriteFileSync`·`open`·`inspectResumeSessionFile`·`buildSessionContext`만 |
| `…/session/session-storage.ts` | 3950 | 저장 백엔드(쓰기 라인, 동기 읽기) | 시그니처 위주 |
| `…/session/agent-session.ts` | 33570 | `message_end`에서 `appendMessage` | 8820-8870, 호출처 검색 |
| `…/session/blob-store.ts` | 1898 | 이미지 외부화(동기 쓰기·fsync) | 검색만 |

미독파: `editor.ts`(3220), `stdin-buffer.ts`, `keys.ts`, 개별 도구 렌더러(`tools/renderers`), `session-manager.ts` 대부분, 마크다운 토큰→ANSI 변환 본문(`markdown.ts` 970-1250).

## 2. 구조

### 2.1 프로세스·스레드 경계
- 단일 JS 메인 스레드가 입력 파싱·상태 갱신·프레임 조립·차분·세션 JSONL 동기 쓰기를 모두 수행 [O: `session-manager.ts:19794-19990` 동기 경로, `tui.ts:3269`].
- Unix의 터미널 쓰기는 네이티브 `TtyWriter` 전용 스레드(fd를 `dup`, 16KiB 청크 `write(2)`)로 분리 [O: `terminal-writer.ts:23-35`, `tty_writer.rs:130,140-215`]. Windows/Bun 테스트는 `process.stdout.write` [O: `terminal-writer.ts:35-38`].
- 폭 계산·줄바꿈·자르기는 이미 Rust 네이티브(`nativeTuiUtils()`) [O: `utils.ts:59-135,513-560`].
- 마크다운 구문 강조는 Rust FFI 동기 호출(`theme.highlightCode`), 상한 200,000바이트/2000줄 [O: `markdown.ts:318-322`("F18"), `:762-775`].

### 2.2 렌더 데이터 흐름 (1단계 요구 항목)

| 단계 | 함수:줄 | 내용·조절 상수 |
|---|---|---|
| ① 상태 변경 | 컴포넌트 `setText`/`updateContent` 등 → `ui.requestRender()` | 스트리밍: `event-controller.ts:734-855`, 텍스트 델타는 `enqueueBeforeRender`로 프레임 직전에 묶어 반영 `:280-312`(`#queueAssistantText`/`#flushAssistantText`) |
| ② 렌더 요청 | `tui.ts:3160`→`:3335`→`#requestRenderCore :3354` | 세대 번호 증가·합치기. `source`가 `input`/`editor.input`이면 `process.nextTick`로 즉시 렌더 `:3427-3434`; `force`면 타이머 취소하고 nextTick `:3395-3417`; 그 외는 `nextTick→#scheduleRender :3438` |
| ③ 예약 | `#scheduleRender :3443` | `MIN_RENDER_INTERVAL_MS = 16` `:1154`; `delay = max(0, 16 − 마지막렌더 이후 경과)` `:3445-3447`. 렌더 중 새 요청이 있으면 재예약 `:3454` |
| ④ 사전 준비 | `#renderPreparedFrame :3269` | `enqueueBeforeRender` 콜백(스트리밍 텍스트 반영)을 프레임 시작 때 일괄 실행 `:3279-3300` |
| ⑤ 프레임 조립 | `#doRender :5163`, 자식 순회 `:5221` | 각 최상위 자식 `render(width)` 호출 `:5233`(캐시는 자식 안에만), `rendered.lines.map(stripTerminalEraseControls)` `:5238`, 고정 하단·오버레이·커서 추출·마우스 선택 `:5365-5409` |
| ⑥ 정규화·가상 뷰포트 | `#normalizeLinesForEmit :4552`, 가상 뷰포트 `:5419-5455` | `PI_TUI_VIRTUAL_VIEWPORT` 기본 켜짐 `:1196`; 오버스캔 `#viewportNormalizeOverscan = 8` `:1068`; 화면 밖 접두부는 원문 문자열 `===` 비교 후 재사용 `:5430-5446`; 아니면 전체 `rawLines.slice()` 정규화 `:5454` |
| ⑦ 차분 | `:5995-6003` | `previousLines[i] !== newLines[i]`로 firstChanged/lastChanged 계산(`diffStart`부터 끝까지 선형) |
| ⑧ 분기 | `:5946-6300` | 폭/높이 변화·축소·스크롤백 이탈이면 `fullRender`(`:5642`)/`viewportRepaint`; 아니면 변경 구간만 |
| ⑨ 버퍼 구성 | `:6381-6445` | 줄마다 `ESC[2K`+줄+`padLineToWidth`(폭 재계산, 캐시 `#lineEmitWidthCache`) |
| ⑩ 동기화 출력 | `#frameSynchronizedOutput :2740` | `ESC[?2026h … ESC[?2026l`, `GJC_TUI_SYNCHRONIZED_OUTPUT`(기본 켜짐) `:1406-1408` |
| ⑪ 터미널 쓰기 | `#writeTerminal :2736`→`#emit :2732`→`terminal.write`→`writeTerminalOutput` | `stripCopyApcs`(전체 버퍼 `includes` 후 정규식) `utils.ts:269`, 네이티브 큐에 넣고 즉시 반환 `tty_writer.rs:267` |

그 외 조절 상수:

| 상수 | 값 | 근거 |
|---|---|---|
| 마크다운 스트리밍 스로틀 | 64ms | `markdown.ts:256`(이미 알려짐) |
| 최소 렌더 간격 | 16ms | `tui.ts:1154`(이미 알려짐) |
| 폭 안정화 재그리기 | 1000ms 뒤 1회, 전체 재생 | `tui.ts:1145`, `:3146-3157` |
| 마우스 자동 스크롤 | 50ms | `tui.ts:143` |
| 휠 한 칸 | 3줄 | `tui.ts:141` |
| 로더 스피너/부드러운 색 | 80ms / 16ms | `loader.ts:6,23` |
| 애니메이션 틱 혼잡 임계 | 64KiB | `animation-scheduler.ts:20` |
| bash 출력 청크 게이트 | 50ms, 미리보기 20줄, 스트리밍 보관 100줄 | `bash-execution.ts:35,36,40,103-123` |
| stdin 이스케이프 플러시 | 10ms | `stdin-buffer.ts:476` |
| 상태줄 git/브랜치/스킬 HUD TTL | 1초, 사용량 5분 | `tool-status-header.ts:554,594,697,724` |
| 줄 정규화 캐시 한도 | `줄수×2` | `tui.ts:4515-4533` |
| 가상 뷰포트 오버스캔 | 8줄 | `tui.ts:1068` |

## 3. 외부 계약

| 항목 | 값 | 근거 |
|---|---|---|
| 환경 변수(렌더) | `GJC_TUI_SYNCHRONIZED_OUTPUT`, `PI_TUI_VIRTUAL_VIEWPORT`, `GJC_TUI_WIDTH_SETTLE_MS`/`PI_TUI_WIDTH_SETTLE_MS`, `GJC_CLEAR_ON_SHRINK`/`PI_CLEAR_ON_SHRINK`, `PI_TUI_LEGACY_MULTIPLEXER_FULL_RENDER`, `GJC_TUI_DEBUG`/`PI_TUI_DEBUG`, `GJC_TUI_WRITE_LOG`, `GJC_TUI_IME_CURSOR`, `GJC_TUI_KEYBOARD_PROTOCOL`, `GJC_TUI_DISABLE_OSC11_POLL` | [O] `tui.ts:548,1144-1151,1186-1196,1405-1408,6447`, `terminal.ts:81,329,485` |
| 컴포넌트 계약 | `render(width): string[]`, 선택적 `getRenderRevision()`·`invalidate()`·`handleInput` | [O] `tui.ts:291-297,3226` |
| 줄 종결자 | 모든 비이미지 줄 끝에 `ESC[0m`(+OSC8 닫기 `ESC]8;;BEL`) | [O] `tui.ts:109-116` |
| 커서 마커 | `ESC_pi:c BEL` | [O] `tui.ts:350` |
| 동기화 출력 예외 | 커서 이동 시퀀스는 `?2026` 래퍼 없음(macOS IME 조합 보호) | [O] `tui.ts:6667` |
| 세션 JSONL | 줄당 `JSON.stringify(entry)+"\n"`, 최초 assistant 메시지 전에는 디스크에 쓰지 않음 | [O] `session-manager.ts:6787-6796, 19805-19817` |
| 세션 쓰기 문자열 상한 | `MAX_PERSIST_CHARS = 500_000` | [O] `session-manager.ts:5322` |
| 세션 파일 상한 | 관리형 128MiB(`MANAGED_ARTIFACT_MAX_FILE_BYTES`), 경계 재개 ~2GiB | [O] `internal/managed-session-storage.ts:52`, `session-manager.ts:2478-2485` |
| 세션 컨텍스트 캐시 | `MATERIALIZED_CACHE_MAX_BYTES = 32MiB` | [O] `session-manager.ts:8070` |

## 4. 비용 증가 지점, 동기 작업, 재개, 역압, 실패 경로

### 4.1 프레임당 비용이 길이에 비례하는 지점 (2단계 요구 항목)

| # | 지점 | 캐시 | 무효화 조건 | 비례 대상 | 근거 |
|---|---|---|---|---|---|
| A | 최상위 자식 라인 `strip` | **없음**(전체 범위 렌더). 재사용 경로는 `renderScope==="layout"`+앵커 자식 한정 | 로더 등 `requestLayoutRender` 외 모든 요청은 `full` | 매 프레임 전체 줄×문자 수 JS 루프(`charCodeAt`) | [O] `tui.ts:5230-5238`, `:3345-3348`, 함수 본문 `:184-218` |
| B | `Container.render`가 자식 줄을 새 배열로 복사+앵커 배열 | 없음(자식 개별 캐시만) | 항상 | 줄 수 | [O] `tui.ts:747-768` |
| C | 가상 뷰포트 접두부 비교 | 직전 프레임 raw와 `===` | 폭 변화, 접두부 한 줄이라도 다름 → 전체 정규화로 후퇴 | 화면 밖 줄 수(포인터 동일이면 O(1)/줄) | [O] `tui.ts:5430-5455` |
| D | 줄 정규화(`normalizeTerminalOutput`+종결자) | `#lineNormalizationCache` Map(키=줄 문자열) | 강제 렌더에서 한도 0 후 다음 프레임에 `줄수×2`로 정리, 탭폭 변경 시 전체 삭제 | 캐시 미스 줄 | [O] `tui.ts:4499-4533, 3396-3397, 1423-1428` |
| E | 폭 계산 | `#lineEmitWidthCache`, ASCII 빠른 경로, 나머지는 네이티브 일괄 `visibleWidths` | 폭 변경 시 비움 `:5315` | 캐시 미스 줄 | [O] `tui.ts:4552-4612`, `utils.ts:544-573` |
| F | 차분 비교 | 없음 | — | `diffStart`부터 끝까지 선형 | [O] `tui.ts:5995` |
| G | 마크다운 L1(인스턴스) | 텍스트·폭·이미지프로토콜·링크컨텍스트·복사주석 일치 시 반환 | `invalidate()`, 폭 변경, 텍스트 변경 | 메시지 1개 | [O] `markdown.ts:812-830` |
| H | 마크다운 L2(전역 LRU) | `RENDER_CACHE_MAX=256`, 총 8MiB, 항목 1MiB | 테마 변경 `clearRenderCache`, **스트리밍 중에는 저장 안 함** `:1337` | 메시지×폭 조합 | [O] `markdown.ts:165-167,1335-1343` |
| I | 마크다운 파싱 캐시 | `PARSE_CACHE_MAX=128`, 8MiB | LRU 밀림, 스트리밍 중에는 `#currentParse`만 | 메시지 수 > 128이면 리사이즈 때마다 재파싱 | [O] `markdown.ts:249-255,919-935,1305-1316` |
| J | 스트리밍 마크다운 | 64ms마다 **전체 텍스트** `marked.lexer`+전체 토큰 렌더(증분 아님) | 텍스트 변경 후 64ms 경과 | 메시지 길이(매 64ms) | [O] `markdown.ts:838-852,933-946`; 증분 파싱 코드 없음(검색 결과) |
| K | 구문 강조 | 코드블록별 LRU(`512`개, 4MiB) 키=테마+언어+코드 | 코드 변경(스트리밍 중 마지막 블록은 매번 미스) | 마지막 코드블록 크기 | [O] `markdown.ts:277-286,762-775` |
| L | `AssistantMessage` 가시 시그니처 | 없음, `text:${전체 트림 텍스트}` 문자열 조립 | `updateContent`/`setUsageInfo` 등 호출마다 | 메시지 길이(델타당) | [O] `assistant-message.ts:190-250` |
| M | 상태줄 | 줄 캐시(`#renderedRowsCache`), 키 `JSON.stringify({...})`를 **매 렌더** 생성 | 설정·세그먼트 변경 | 상수(작음) | [O] `tool-status-header.ts:1419-1440,971-973` |
| N | `Box`(도구 카드) | 자식 줄 전체를 `Bun.hash`로 매 렌더 해시 후 캐시 키 비교 | 해시 변화 | 카드 줄 수 | [O] `box.ts:84-98,132-158` |
| O | `fullRender`/`viewportRepaint` | 없음 | 폭·높이 변화, 축소, `force` | **전체 대화**를 한 문자열로 합쳐 씀 | [O] `tui.ts:5642-5678, 5994-6000` |

핵심 해석 [I]: 대화가 길수록 A·B·C가 매 프레임 O(전체 줄)이고, 델타 스트리밍 중 J가 O(현재 메시지)이다. 측정된 "6000토큰 한 메시지에서 CPU 90%"는 J(+K)가 주 원인일 가능성이 높고, "대화가 길 때 입력 지연"은 A·B가 주 원인일 가능성이 높다. 프로파일링 전이므로 비중은 **[U]**.

### 4.2 이벤트 루프를 막을 수 있는 동기 작업 (3단계 요구 항목)

| # | 호출 | 실행 시점 | 비용 형태 | 근거 |
|---|---|---|---|---|
| S1 | `writer.writeSync`→`JSON.stringify(entry)`+`fs.writeSync` | **매 이벤트**(`message_end` 마다 user/assistant/toolResult/fileMention) | 엔트리 크기 비례(문자열당 최대 500k자 절단) | [O] `agent-session.ts:8860`, `session-manager.ts:6787-6796,5322` |
| S2 | `truncateForPersistenceSync`/`prepareEntryForPersistenceSync`/`materializeResidentEntryForPersistenceSync` (객체 전체 순회) | 매 이벤트 | 엔트리 크기 | [O] `session-manager.ts:19851,19865-19877,6602-6623` |
| S3 | 관리형 대상은 `appendManagedRecordsSync`(레코드 `JSON.stringify` 후 `store.appendSync`, 커밋 마커 `#publishSessionCommitMarkerSync`) | 매 이벤트 | I/O 종류·fsync 여부는 **[U]**(`internal/managed-session-storage.ts` 미독파) | [O] `session-manager.ts:19655-19682` |
| S4 | `#rewriteFileSync`(전체 엔트리 재직렬화 후 원자적 쓰기, 사이드카 재구성) | 첫 assistant 메시지 직후(`!flushed`), 마이그레이션·재개 후 변경, 쓰기 오류 복구, 파일 상한 근접 등 `needsFullRewriteOnNextPersist=true`가 되는 경로 | **세션 전체 크기**, 동기 | [O] `session-manager.ts:19820-19836,17598-17620`; 설정 지점 `16688,18238,19510,19861,19924,19935,19948,20050,20817,20842,20911,21159,23638` |
| S5 | 압축(compaction) 엔트리·사이드카 활성 때 `writer.fsyncSync()` | compaction 엔트리 추가, 사이드카 모드 | fsync 지연(디스크 의존) | [O] `session-manager.ts:20088-20103` |
| S6 | `buildSessionContext()`: 리비전 키 캐시 미스 시 활성 경로 엔트리 전체 `cloneSessionEntry`+`fileEntries.some(containsResidentSentinel)`+`jsonLikeValueExceedsCacheLimit` 순회+`cloneSessionContext` | **매 프롬프트 제출**(`#promptWithMessage` 17220), 도구 선택 변경 14589, compaction 후 19532, 세션 전환 31721·31841, 브랜치 32527, 트리 이동 32763, `rebuildChatFromMessages` 마다 `buildDisplaySessionContext` | 세션 길이(엔트리 추가마다 리비전이 바뀌어 캐시가 매번 무효) | [O] `session-manager.ts:21662-21730`, `agent-session.ts:15144-15147,17220` |
| S7 | `inspectResumeSessionFile`: 파일 통째 `readSnapshotSync`+UTF-8 디코드+`split`+**줄마다 `JSON.parse`**+`parseSessionEntries`가 **다시 파싱**+`hasStrictSessionSchema`+`buildSessionContext`+`sha256` | **세션 재개 때**(`SessionManager.open`) | 파일 크기(최대 128MiB), JSON 이중 파싱 | [O] `session-manager.ts:4321-4400, 3142-3145, 23420-23447` |
| S8 | `#hydrateExistingSession`→`#buildDisposableSidecars`(해시 다수, 사이드카 생성) | 재개 후, `#rewriteFileSync` 후(`sessionMemoryMode!=="off"`) | 세션 크기 | [O] `session-manager.ts:17615-17619, 14361`; 본문 **[U]** |
| S9 | `putSync`/`putImmutableSync`: `fs.writeFileSync`+`fsyncSync`(파일·디렉터리) | 이미지 데이터 URL이 든 메시지를 저장할 때 | 이미지 크기+fsync | [O] `blob-store.ts:1081-1130, 855-890`, `session-manager.ts:6600-6603` |
| S10 | `resolveCurrentBranch`→`git.head.resolveSync` | 상태줄 렌더 중 1초 TTL마다, `fs.watch`로 `.git/HEAD` 변경 때, `Footer` 렌더 | 작은 파일 읽기 | [O] `tool-status-header.ts:548-575,350`, `status-line/git-utils.ts:52-66`, `footer.ts:113` |
| S11 | `Bun.spawnSync(["tmux", …])` 2~3회 | 사용자가 "이전 입력으로 스크롤" 키를 누를 때 | 프로세스 기동(수십 ms 이상) | [O] `tmux-scroll.ts:26,73-89`, `input-controller.ts:2466-2467` |
| S12 | `Bun.spawnSync(["ps",…])`, `machine-identity` `Bun.spawnSync` | 파일 락 경합·머신 ID 해석 시 | 프로세스 기동 | [O] `config/file-lock.ts:593`, `config/machine-identity.ts:138`; 호출 빈도는 **[U]** |
| S13 | `readFileSync`(사용자 정의 테마), `existsSync` | 테마 로드·변경 | 작음 | [O] `theme/theme.ts:2128,2145,2379` |
| S14 | `workflow-gate-broker` `readFileSync`/`writeFileSync`+`fsyncSync`+`renameSync` | 워크플로 게이트 상태 변경 | 작음 | [O] `shared/agent-wire/workflow-gate-broker.ts:14,1073,1113` |
| S15 | `Bun.hash`·`JSON.stringify`(상태줄 키, 가시 시그니처, 이벤트 로그 환경변수 8000자) | 프레임마다/델타마다 | 작음~중간 | [O] 4.1의 L·M·N, `event-controller.ts:109` |
| S16 | 큰 배열 정렬 | `#hookStatuses` 정렬만 확인(작음) | 매 상태줄 렌더 | [O] `tool-status-header.ts:1744-1747`; 그 외 큰 정렬은 **[U]** |
| S17 | 동기 SQLite | TUI·modes·session 읽은 범위에서는 발견 못 함(`Database(`/`.query(` 검색) | — | [O 부정 확인: modes 하위 검색] |
| S18 | 동기 압축(gzip/deflate) | 읽은 범위에서 발견 못 함 | — | [U] 전체 코드베이스 검색은 안 함 |

`tui` 패키지 안에는 `readFileSync`/`execSync`/`spawnSync`가 없다(디버그 덤프 `writeFileSync` 제외) [O: `tui.ts:1348`]. `appendFileSync`는 `GJC_TUI_WRITE_LOG` 설정 시 모든 쓰기마다 [O: `terminal.ts:1113-1121`].

### 4.3 세션 재개 때 과거 엔트리 그리기 (4단계 요구 항목)

- 방식: **전부 한 번에, 동기, 가상화·지연 그리기 없음** [O]. `renderInitialMessages`→`renderSessionContext`가 `sessionContext.messages` 전체를 `for`로 돌며 `addMessageToChat`/`ToolExecutionComponent`/`ReadToolGroupComponent` 생성 `ui-helpers.ts:755-945, 964-993`. 압축 요약만 맨 뒤로 미룸 `:772-775,:947-949`.
- 첫 프레임: 컴포넌트를 모두 만든 뒤 `requestRender()` 한 번 `:961`. 이후 `#doRender`가 모든 자식의 `render()`를 처음 호출 → 모든 마크다운 L1/L2/parse 미스, 모든 도구 카드 첫 렌더. 가상 뷰포트는 **정규화만** 화면 근처로 줄일 뿐 컴포넌트 렌더는 줄이지 못함 `tui.ts:5419-5455`.
- 재개 진행 표시: `acquireResumeProgressLease`가 로더를 올리고 렌더 커밋을 최대 250ms 기다림 `ui-helpers.ts:91-111`. 이후의 동기 `open`/재구성 중에는 이벤트 루프가 멈춰 로더도 움직이지 않음 [I].
- 같은 "전체 재구성"이 다음에서도 반복: 생각 토글 `input-controller.ts:2525`, 도구 펼침/기타 설정 `selector-controller.ts:1451`, compaction 종료 `event-controller.ts:1143,1163`, 핸드오프 `command-controller.ts:1697,1764`, 확장 UI `extension-ui-controller.ts:1606`. 모두 `chatContainer.clear()`+전체 재생성 `interactive-mode.ts:1658-1665` [O].
- 상한: 컨텍스트 재구성의 "재료화 예산"(`SESSION_CONTEXT_MATERIALIZATION_BUDGET_BYTES`)은 존재 `session-manager.ts:2719`, 값·UI에 가하는 제한은 **[U]**. UI 쪽 메시지 수 상한은 발견 못 함 [O 부정 확인: `MAX_*MESSAGES` 검색].

### 4.4 stdout 역압과 동기화 출력 (5단계 요구 항목)

| 항목 | 관찰 | 근거 |
|---|---|---|
| Unix 쓰기 경로 | JS는 큐에 넣고 즉시 복귀, 전용 스레드가 16KiB씩 블로킹 `write(2)` | [O] `tty_writer.rs:130-215,267-298` |
| 큐 상한 | **없음**. `back: Vec<u8>` 무제한 증가, 느린 터미널이면 메모리에 쌓임 | [O] `tty_writer.rs:114,280-297` |
| JS 쪽 역압 | `pending()`이 있고 주석은 "JS가 폴링해 프레임 건너뜀"이라 하지만, **TS에서 `.pending`을 읽는 곳이 없다** | [O] `tty_writer.rs:19,305`; `terminal-writer.ts` 전체, `terminal.ts`/`tui.ts` 검색 결과 없음 |
| 장식 애니메이션 혼잡 판정 | `process.stdout.writableLength`>64KiB일 때만 건너뜀. 네이티브 쓰기 경로에서는 stdout을 쓰지 않으므로 항상 0 → 사실상 **비활성**. `setBufferedOutputBytesProbe` 호출처는 테스트뿐 | [O] `animation-scheduler.ts:20-33,126-136`; 호출처 검색 |
| 컨텐츠 프레임 | 건너뛰지 않고 모두 순서대로 전송(설계 의도) | [O] `animation-scheduler.ts:11-15` |
| 죽은 터미널 | 쓰기 오류 시 `dead` 표시, 큐 폐기, JS가 `writer-dead`로 teardown | [O] `tty_writer.rs:21-22,175-200`, `terminal.ts:1140` |
| 종료 | `flushSync(250ms)`로 대기 후 스레드 분리 | [O] `terminal-writer.ts:47-51`, `tty_writer.rs:333-352` |
| 동기화 출력 | 차분·전체·뷰포트 repaint 버퍼를 `ESC[?2026h`…`l`로 한 번에 감쌈(`#frameSynchronizedOutput`). 꺼짐 옵션 `GJC_TUI_SYNCHRONIZED_OUTPUT=0`. 래스터(이미지) 보존 경로는 별도로 `?2026h` 직접 사용. 커서 이동은 래핑 안 함 | [O] `tui.ts:2740,4980,5678,6162,6445,4935,6559,6667` |
| `?2026` 지원 확인 | 질의(`?2026$p`) 없이 항상 방출(미지원 터미널은 무시) | [I] 검색에서 질의 코드 못 찾음 |
| 큰 한 방 쓰기 | `fullRender`는 전체 대화를 한 버퍼로(청크는 네이티브가 16KiB로 분할). Terminal.app이 큰 재생 쓰기를 못 비우는 사례를 주석이 언급 | [O] `tty_writer.rs:123-129`, `tui.ts:5666-5678` |

### 4.5 실패·복구 경로와 알려진 취약점 (공통 4절)

| # | 취약점 | 증상 | 근거 |
|---|---|---|---|
| V1 | 쓰기 큐 무제한+JS가 역압 안 읽음 | 느린 SSH·멀티플렉서에서 렌더가 앞서 달려 입력 반응은 되지만 화면이 뒤늦게 따라옴, 메모리 증가 | [O] 4.4 |
| V2 | 입력 우선 렌더가 16ms 예산을 우회(`nextTick`) | 키 입력마다 풀 `#doRender`(O(전체 줄)) 실행, 연타 시 매번 | [O] `tui.ts:3427-3435,3464-3476` |
| V3 | 렌더 루프에 try/catch 없음 | 자식 `render` 예외는 격리하지만 그 외 예외는 프로세스 종료 | [O] `tui.ts:772-776` |
| V4 | 렌더 대기 `setTimeout` 타이머 | 커밋 대기 만료 시 정리 | [O] `tui.ts:2631` |
| V5 | 폭 안정화 1초 뒤 **전체 재생**(스크롤백 `3J` 포함 가능) | 창 크기를 끌다 놓으면 대화 전체를 한 번에 재렌더·재전송 | [O] `tui.ts:3125-3157,5642-5680` |
| V6 | 마크다운 L2 256·parse 128 한도 | 메시지가 수백 개면 폭이 바뀔 때마다 L2/parse 미스 → 전부 재파싱 | [O] `markdown.ts:165,250-255` |
| V7 | 세션 전체 재작성이 동기 | 상한 근접·복구 때 수백 ms~초 멈춤 | [O] `session-manager.ts:19820-19836` |
| V8 | 재개가 JSON을 두 번 파싱 | 큰 세션 재개 시간 2배 가까이 | [O] `session-manager.ts:4375-4380`+`:3142-3145` |
| V9 | bash 출력은 청크를 버리며 보호하나 일반 도구 출력은 미확인 | 큰 도구 출력(2만 줄) 렌더 비용 | bash: [O] `bash-execution.ts:98-124`; 일반 도구: **[U]** |
| V10 | `Markdown` 정지된 스트리밍 타이머 | `unref` 처리됨 | [O] `markdown.ts:687` |
| V11 | 해시 충돌 방지는 원문 비교로 방어 | 안전 | [O] `markdown.ts:344-350` |

## 5. 프리징 후보와 재현·측정 시나리오 (6단계 요구 항목)

가능성 순(가능성은 소스 추정이며 실측 전 **[I]**):

| 순위 | 후보 | 메커니즘 | 재현·측정 시나리오 | 측정 지표 |
|---|---|---|---|---|
| 1 | 긴 단일 메시지 스트리밍(이미 관측) | J: 64ms마다 전체 `lexer`+토큰 렌더+K 강조. 렌더가 64ms 이상 걸리면 입력이 렌더 뒤에 줄 섬 | 6000·20000토큰 어시스턴트 메시지 스트리밍(가짜 프로바이더), 코드블록 포함/미포함 | 렌더 1회 시간(`renderMetrics` 사용 가능 `tui.ts:3293,3303`), 입력→표시 p95/p99, CPU |
| 2 | 대화 길이에 비례하는 프레임 | A+B+F가 매 프레임 전체 줄 순회 | 엔트리 1천/5천/1만 개 세션에서 마지막 메시지만 스트리밍·키 입력 | 줄 수 대비 프레임 시간 기울기, `getLineRenderCacheStats` `tui.ts:4538` |
| 3 | 세션 재개 | S7(이중 파싱+해시+컨텍스트)+4.3(전체 컴포넌트 생성+첫 프레임 전체 렌더) | 엔트리 1만 개(도구 결과 다수) JSONL을 `--resume`/`/resume`, 128MiB 근처 파일도 | 시작→첫 입력 가능까지, 동기 구간 최장 이벤트 루프 지연 |
| 4 | 창 크기 변경 연타 | resize는 합쳐 렌더되나 폭 변경마다 모든 컴포넌트 재래핑·L2 미스, 1초 뒤 전체 재생 V5 | 엔트리 1만 개 세션에서 `SIGWINCH`를 10Hz로 5초, 이후 1초 정지 | 정지 후 재생 프레임 시간·전송 바이트, 입력 지연 |
| 5 | 큰 도구 출력 | 도구 렌더러(`tools/renderers`)가 미확인, 확장 모드(`Ctrl+O`)는 전체 재구성 | 2만 줄 `bash`/`read` 결과를 접힘·펼침 | 펼침 토글 지연(S6+4.3 재구성), 프레임 시간 |
| 6 | 생각 토글·도구 펼침·설정 변경 | 전체 `rebuildChatFromMessages` | 1만 엔트리에서 토글 | 토글→다음 입력 가능 시간 |
| 7 | compaction 종료 | 사이드카 fsync S5+전체 재구성+`buildSessionContext` | 큰 세션에서 자동 compaction 유도 | 이벤트 루프 지연 최대값 |
| 8 | 느린 터미널·SSH | V1 무제한 큐 | `tc`로 지연·대역 제한한 pty에서 스트리밍 | 네이티브 큐 `pending` 최대·메모리, 입력→표시 지연 |
| 9 | 첫 assistant 응답 직후 | S4 전체 재작성 | 큰 컨텍스트로 시작한 새 세션의 첫 턴 | 해당 턴의 루프 지연 |
| 10 | 이미지 첨부 메시지 저장 | S9 `fsync` 포함 동기 쓰기 | 수 MiB 이미지 5장 연속 | `message_end` 처리 시간 |
| 11 | tmux 스크롤 키 | S11 `spawnSync` | tmux 안에서 키 연타 | 키→반응 |

측정 도구 제안(읽기만 한 결과 제안): 외부에서 PTY로 구동하고 stdin 타임스탬프 vs 화면 출력 타임스탬프 차이를 기록, 메인 스레드 지연은 `performance.eventLoopUtilization`/타이머 드리프트(별도 프로브 필요, 소스에는 `renderMetrics`가 이미 있음 `tui.ts:3293`).

## 6. 개편 제안 (우선순위순)

| 순위 | 문제 | 바꿀 것 | 기대 효과 | 위험 |
|---|---|---|---|---|
| P1 | 스트리밍 중 전체 재파싱·재렌더(J) | 증분 렌더: 이전에 확정된 최상위 블록(문단·코드펜스 닫힘)의 렌더 줄을 재사용하고 마지막 열린 블록만 다시 렌더. 구문 강조는 닫히지 않은 마지막 블록만 | 델타당 비용을 메시지 길이→마지막 블록 크기로. CPU 90%·입력 p95 79ms 직접 개선 | 마크다운 의미 경계 오류(리스트·인용·표 중간), 복사 주석·앵커 스팬 정합 |
| P2 | 프레임당 전체 줄 순회(A·B·C·F) | 자식별 `getRenderRevision` 활용 범위를 `full` 스코프까지 확대해 `strip`/복사를 리비전 단위 캐시. 변경된 꼬리 구간만 조립·차분 | 긴 대화에서도 프레임 비용 일정 | 앵커·고정 하단·오버레이 로직과의 상호작용(`tui.ts` 6674줄 복잡도) |
| P3 | 입력 우선 렌더가 매 키마다 풀 프레임(V2) | 입력 렌더는 에디터 영역만 부분 렌더(트랜스크립트는 직전 프레임 재사용) | 키 입력 지연을 대화 길이와 무관하게 | 일관성 검증 필요 |
| P4 | 세션 재개 전체 동기 생성 | 최근 N개 메시지만 컴포넌트화, 위쪽은 스크롤 시 지연 생성(자리표시 높이), `inspectResumeSessionFile`의 이중 `JSON.parse` 제거(1회 파싱 재사용), `sha256`·사이드카는 유휴 시점으로 | 재개 후 즉시 입력 가능 | 스크롤백·앵커 정확도, 높이 추정, 검증 의미 변화 |
| P5 | 쓰기 역압 미사용(V1) | JS가 `pending()`을 읽어 상한(예: 수 MiB) 초과 시 장식 틱 건너뜀+연속 프레임 합치기. `setBufferedOutputBytesProbe`에 네이티브 `pending` 연결 | 느린 터미널에서 지연 누적·메모리 방지 | 합치기 때 순서·커서 상태 |
| P6 | 폭 안정화 전체 재생 V5 | 재생 크기가 클 때 화면 근처만 우선 재생 후 나머지는 유휴 때, 또는 재생 상한 | 리사이즈 연타 후 멈춤 제거 | 스크롤백 아티팩트 재발(이 코드가 방어하는 문제) |
| P7 | L2 256·parse 128 한도(V6) | 한도를 메시지 수·폭 수에 맞게 키우거나 폭 무관 토큰 캐시를 크게 | 리사이즈·재구성 속도 | 메모리 증가(8MiB 총량 상한과 조정) |
| P8 | 동기 세션 쓰기(S1·S2·S4·S5) | 엔트리 직렬화·쓰기를 워커/네이티브 스레드로 옮기고 내구성 보증(커널 페이지 캐시 도달 즉시성)을 유지할 방법 확정. `#rewriteFileSync`는 비동기 | 큰 엔트리·전체 재작성 때 루프 정지 제거 | **현재 설계가 "동기 쓰기 = SIGKILL에도 보존"을 의도** `session-manager.ts:6599-6603,19841-19846` — 보증을 깨지 않는 설계 필요 |
| P9 | `buildSessionContext` 매 프롬프트 O(N) 복제(S6) | 엔트리 추가 시 증분 갱신 | 긴 세션 프롬프트 제출 지연 감소 | 불변 스냅샷 계약(`freezeInternalReadSnapshot`) |
| P10 | 전체 재구성 남용(4.3 목록) | 생각 토글·도구 펼침은 해당 컴포넌트만 `invalidate` | 토글 지연 제거 | 상태 불일치 |
| P11 | 소소한 매 프레임 비용 | 상태줄 키 `JSON.stringify`→입력 리비전 비교(M), `Box` 해시→자식 리비전(N), 가시 시그니처 조립 제거(L) | CPU 소폭 | 낮음 |

### 6.1 네이티브로 옮길 가치가 있는 순수 함수 후보

| 후보 | 현재 | 순수 함수 근거 | 비고 |
|---|---|---|---|
| `stripTerminalEraseControls`(+`csiEnd`) | JS 문자 루프 `tui.ts:184-218` | 문자열→문자열 | 매 프레임 전 줄에 적용(A). 네이티브 배치 호출 또는 리비전 캐시로 대체 가능 |
| 줄 정규화 `normalizeTerminalOutput`+종결자 부착 | JS `utils.ts:575-585`, `tui.ts:4499-4510` | 순수, 정규식/NFC | 일괄 처리형으로 이동 시 이득 |
| 라인 배열 차분(firstChanged/lastChanged) | JS 선형 `!==` | 순수 | 문자열 비교는 JS가 이미 빠름(포인터 동일 단축), 이득 제한적 **[I]** |
| 마크다운 렌더(토큰→ANSI 줄, 줄바꿈 포함) | JS(`marked`) + 네이티브 `wrapTextWithAnsi` | 순수 `(text,width,theme)→lines` | P1과 결합하면 최대 효과. 복사 주석·앵커 스팬까지 이식하려면 범위 큼 **[I]** |
| `marked.lexer` 대체 파서 | JS 의존성 | 순수 | 블록 단위 증분 지원 파서로 대체 |
| `sha256`·JSONL 파싱·`buildSessionContext` 구성 | Node crypto/JSON | 순수(입력 바이트→엔트리/해시) | 재개 시간. 경계 검증 의미는 유지 |
| `visibleWidth`·`wrapTextWithAnsi`·`truncateToWidth`·`sliceByColumn` | **이미 네이티브** `utils.ts:59-135,513-560` | — | 추가 이식 불필요, 호출 횟수 줄이기가 과제 |

## 7. 미확인 목록

| # | 항목 | 이유 |
|---|---|---|
| U1 | `markdown.ts` 토큰→ANSI 변환 본문(970-1250)의 줄당 비용 | 읽지 않음 |
| U2 | `tools/renderers` 도구별 출력 렌더 비용(2만 줄 출력) | 읽지 않음 |
| U3 | `editor.ts` 렌더·자동완성 비용 | 읽지 않음(입력 2~3ms는 측정 인용) |
| U4 | 관리형 대상 `appendSync`의 fsync 여부·락 비용 | `internal/managed-session-storage.ts` 미독파 |
| U5 | `#hydrateExistingSession`·`#buildDisposableSidecars`·`#retireColdEntries` 비용 | 본문 미독파 |
| U6 | `SESSION_CONTEXT_MATERIALIZATION_BUDGET_BYTES` 실제 값과 초과 시 UI 동작 | 정의만 확인 |
| U7 | 각 비용의 실측 비중(J vs A·B) | 실행 금지 |
| U8 | `renderMetrics`가 기본 켜짐인지, 노출 경로 | `tui.ts:3293` 사용만 확인 |
| U9 | `tui.ts` 6000줄 중 읽지 않은 구간(오버레이·Kitty/Sixel 래스터·선택·IME) 비용 | 범위 밖 |
| U10 | 동기 압축(gzip) 및 코드베이스 전역 `execSync` 목록 | 지정 범위만 검색 |
| U11 | `?2026` 지원 여부 질의 존재 여부 | 검색에서 못 찾음, 부정 증명 아님 |
| U12 | 스트리밍 중 `requestLayoutRender`(layout 스코프)를 쓰는 호출처의 범위 | 로더만 확인 `loader.ts:112` |
