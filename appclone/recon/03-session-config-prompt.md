# 03. 세션 · 설정 · 모델 · 인증 · 시스템 프롬프트 동작 계약

대상: gajae-code 0.20.0 (TypeScript/Bun). 원본 루트 `/root/tmp/gjc-native/upstream` (이하 `upstream/` 생략, 경로는 `packages/...` 또는 `docs/...`).
표기: **[O]**=observed(소스에서 직접 확인), **[I]**=inferred(추정), **[U]**=unknown(확인 못함).
근거 표기: `경로:줄` (줄 번호는 읽은 시점의 원본 기준). 비밀 값은 기록하지 않는다.

---

## 1. 디스크 레이아웃

### 1.1 디렉터리 이름 / 루트

| 항목 | 값 | 근거 |
|---|---|---|
| 설정 디렉터리 이름 상수 | `CONFIG_DIR_NAME = ".gjc"` [O] | `packages/utils/src/dirs.ts:37` |
| 이름 재정의 환경변수 | `GJC_CONFIG_DIR`, 없으면 레거시 `PI_CONFIG_DIR` [O]; `..` 포함 값은 `sanitizeConfigDirName`이 거부 [O] | `packages/utils/src/dirs.ts:174-175` |
| 에이전트 디렉터리 재정의 | `GJC_CODING_AGENT_DIR`, 없으면 레거시 `PI_CODING_AGENT_DIR`; 둘 다 없으면 `<trustedHome>/.gjc/agent` [O] | `packages/utils/src/dirs.ts:563-564,627` |
| `setAgentDir()` | 호출 시 `GJC_CODING_AGENT_DIR`를 process.env에 export (자식 프로세스 상속용) [O] | `packages/utils/src/dirs.ts:614-616` |
| 프로젝트 에이전트 디렉터리 | `<cwd>/.gjc` (`getProjectAgentDir(cwd)`) [O] | `packages/utils/src/dirs.ts:663` |
| 프로젝트 설정 루트 | 항상 `.gjc` 고정. `GJC_CONFIG_DIR`는 사용자 프로필만 바꾸고 프로젝트 경로는 바꾸지 않는다 [O] | `packages/coding-agent/src/discovery/builtin.ts:87-92` |
| 설정 루트(configRoot) | `<trustedHome>/<configDirName>` (기본 `~/.gjc`) [O] | `packages/utils/src/dirs.ts:386-388` |
| 에이전트 디렉터리 기본값 | `<configRoot>/agent` = `~/.gjc/agent` [O] | `packages/utils/src/dirs.ts:386-390` |
| 신뢰 홈(trustedHome) | env 값이 프로젝트 `.env` 스냅샷에서 온 것이면 무시(`trustedValue`)하고 `resolveTrustedHome`으로 계정 홈 해석. 신뢰할 홈이 없으면 `Unable to determine a trustworthy account home directory` 예외 [O] | `packages/utils/src/dirs.ts:~340` |

### 1.2 XDG 규칙 (Linux/macOS만)

- `$XDG_DATA_HOME`, `$XDG_STATE_HOME`, `$XDG_CACHE_HOME`가 신뢰 가능한 값이고 **`<값>/gjc` 디렉터리가 이미 존재할 때만** 해당 카테고리가 `<값>/gjc`로 리다이렉트된다 (존재하지 않으면 무시) [O] `packages/utils/src/dirs.ts:430-446`.
- 리다이렉트는 **에이전트 디렉터리가 기본 프로필(`<configRoot>/agent`와 동일)일 때만** 적용. 구성 시점에 결정되어 이후 불변(sticky) [O] `packages/utils/src/dirs.ts:382-398,447-465`. 사용자 지정 `GJC_CODING_AGENT_DIR`이면 XDG 무시.
- `agentSubdir(userAgentDir, subdir, xdg)`: `userAgentDir`가 없거나 현재 agentDir와 같으면 `xdg` 카테고리 베이스 + subdir, 다르면 `userAgentDir/subdir` [O] `packages/utils/src/dirs.ts:518-530`.

### 1.3 파일 · 디렉터리 일람

| 경로(기본) | 용도 | 근거 |
|---|---|---|
| `~/.gjc/agent/config.yml` | 전역 설정(YAML) | `packages/coding-agent/src/config/settings.ts:789` |
| `~/.gjc/agent/models.yml` | 모델/프로바이더 설정(YAML) | `docs/models.md:19-21`, `packages/coding-agent/src/config/model-registry.ts:960` |
| `~/.gjc/agent/agent.db` (data 카테고리) | SQLite: 인증 자격증명, 레거시 설정 행 | `packages/utils/src/dirs.ts:885-888` |
| `~/.gjc/agent/models.db` (data) | SQLite: 모델 카탈로그 캐시(`model_cache`) | `packages/utils/src/dirs.ts:895-898`, `packages/ai/src/model-cache.ts:61-71` |
| `~/.gjc/agent/history.db` (data) | 입력 이력 SQLite | `packages/utils/src/dirs.ts:890-893` |
| `~/.gjc/agent/sessions/` (data) | 세션 JSONL 루트 | `packages/utils/src/dirs.ts:900-903` |
| `~/.gjc/agent/blobs/` (data) | 콘텐츠 주소 블롭 저장소 | `packages/utils/src/dirs.ts:905-908` |
| `~/.gjc/agent/AGENTS.md` | 사용자 전역 컨텍스트 파일 | `packages/coding-agent/src/discovery/builtin.ts:1042+` |
| `~/.gjc/agent/SYSTEM.md` | 사용자 시스템 프롬프트 커스터마이즈 | `packages/coding-agent/src/discovery/builtin.ts:295` |
| `~/.gjc/agent/APPEND_SYSTEM.md` | 사용자 append 프롬프트 | `packages/coding-agent/src/main.ts:1571-1577` |
| `~/.gjc/agent/.env`, `~/.gjc/.env`, `~/.env` | 자격증명/환경 소스(신뢰 파일) | `docs/environment-variables.md:25-37` |
| `~/.gjc/agent/model-presets/` | 서명된 프리셋 레지스트리 캐시 | `docs/models.md` (프리셋 절) |
| `~/.gjc/plugins`, `package.json`, `node_modules`, `gjc-plugins.lock.json` | 플러그인 | `packages/utils/src/dirs.ts` (`getPluginsDir`) |
| `<cwd>/.gjc/settings.json`, `<cwd>/.gjc/config.yml` | 프로젝트 설정 | `packages/coding-agent/src/discovery/builtin.ts:981-1031` |
| `<cwd>/.gjc/AGENTS.md`, `<cwd>/.gjc/SYSTEM.md` | 프로젝트 컨텍스트(SYSTEM.md는 프롬프트에 **쓰이지 않음**, §7) | `packages/coding-agent/src/discovery/builtin.ts:1042+,310` |
| `~/.gemini/` | 사용자/프로젝트 `.gemini` 설정 폴백 베이스(`USER_CONFIG_PRIORITY`, `PROJECT_CONFIG_PRIORITY`) | `packages/coding-agent/src/config.ts:8-10` |

`USER_CONFIG_PRIORITY=[{dir:".gjc", globalAgentDir:getConfigAgentDirName},{dir:".gemini"}]`, `PROJECT_CONFIG_PRIORITY=[{dir:".gjc"},{dir:".gemini"}]` [O] `packages/coding-agent/src/config.ts:8-10`. `getConfigDirs(subpath, {user,project,cwd,existingOnly})`는 사용자 → 프로젝트 순으로 후보 반환 [O] `packages/coding-agent/src/config.ts:95-120`.

### 1.4 `.env` 로딩 순서 (`$env`)

1. 프로세스 환경 → 2. 프로젝트 `$PWD/.env`(미설정 키만) → 3. 에이전트 `.env` → 4. 설정 루트 `.env` → 5. `~/.env` → 6. 로그인 셸 rc(`~/.zshenv`,`~/.zprofile`,`~/.zshrc`,`~/.bash_profile`,`~/.bashrc`)의 리터럴 `export NAME=value`/`NAME=value` 줄 [O] `docs/environment-variables.md:27-35`. `NODE_TLS_REJECT_UNAUTHORIZED`는 프로젝트 `.env`에서 가져오지 않음 [O] `docs/environment-variables.md:37`.
- **모델 인증용은 `$credentialEnv`**: 프로젝트 `.env`를 참조하지 않는다. 순서: `$inheritedEnv` → `resolveLiveCredentialEnvValue` → `agentEnv` → `piEnv` → `homeEnv` → `homeShellEnv` [O] `packages/utils/src/env.ts:485-494`.

### 1.5 경로를 바꾸는 환경변수 요약

| 변수 | 효과 | 근거 |
|---|---|---|
| `GJC_CONFIG_DIR`(`PI_CONFIG_DIR`) | `.gjc` 이름 변경(사용자 프로필만) | `dirs.ts:174-175` |
| `GJC_CODING_AGENT_DIR`(`PI_CODING_AGENT_DIR`) | 에이전트 디렉터리 변경, XDG 비활성 | `dirs.ts:563-564,627` |
| `XDG_DATA_HOME`/`XDG_STATE_HOME`/`XDG_CACHE_HOME` | 기본 프로필에서 `<값>/gjc` 존재 시 카테고리 리다이렉트 | `dirs.ts:430-465` |
| `GJC_PACKAGE_DIR`(`PI_PACKAGE_DIR`) | 패키지(문서/예제) 디렉터리 | `packages/coding-agent/src/config.ts:20-24` |
| `GJC_SESSION_ID` + `GJC_LIFECYCLE_REQUEST_ID` | 세션 ID 선할당(`/^[A-Za-z0-9._-]{1,128}$/`) | `packages/coding-agent/src/main.ts:1481-1486` |
| `GJC_MODEL_PRESET_REGISTRY_URL`, `GJC_MODEL_PRESET_REGISTRY_DISABLED=1` | 프리셋 레지스트리 | `docs/models.md` |

---

## 2. 세션 파일 형식

### 2.1 파일 이름 · 위치

- 파일명: `${timestamp.replace(/[:.]/g, "-")}_${sessionId}.jsonl`. `timestamp`는 ISO(`new Date().toISOString()`), `sessionId`는 `Bun.randomUUIDv7()` 기반 [O] `packages/coding-agent/src/session/session-manager.ts:11332,22031`. 예: `2026-05-31T12-34-56-789Z_0198a1b2-....jsonl`.
- 아티팩트 디렉터리 = 파일 경로에서 `.jsonl` 제거한 경로 [O] (`#managedSidecarRoot`/`sessionFile.slice(0,-6)`) `session-manager.ts:9965-9969`.
- 기본 세션 디렉터리: `SessionManager.getDefaultSessionDir` → `computeDefaultSessionDir(cwd, storage, getSessionsDir(agentDir))` [O] `session-manager.ts:22148`.
- **관리형(managed) 스코프 디렉터리**: `<sessionsRoot>/v2-<digest>` [O] `packages/coding-agent/src/session/internal/managed-session-scope.ts:806`.
  - `digest = base32(sha256("gjc-managed-session-scope\0identity-v1\0" + platform + "\0" + canonicalCwd))`, 알파벳 `abcdefghijklmnopqrstuvwxyz234567`, 패딩 없음(비트 잔여분은 `<< (5-bits)`로 마지막 문자 채움) [O] `managed-session-scope.ts:553-575`. `platform`은 `"posix"|"win32"`.
  - 바인딩 파일 `.gjc-managed-session-scope.v2.json` (no-replace 발행), 스키마 `{schemaVersion:1, layoutVersion:2, identityVersion:1, platform, canonicalPath, identityDigest}` [O] `managed-session-scope.ts:106,540-548`. 내부 디렉터리 `.gjc-managed-session-internal`, 접두 `.gjc-delete-`, `.gjc-migrate-` [O] `managed-session-scope.ts:2062` 외.
  - 레거시 인코딩: `--<선행 슬래시 제거, [/\\:]를 "-"로 치환>--` [O] `managed-session-scope.ts:957-958`. 설정 `session.directoryMigration`(`copy-retain`|`disabled`, 기본 `copy-retain`)로 레거시→v2 복사 정책 [O] `packages/coding-agent/src/config/settings-schema.ts:477-481`.
  - `canonicalCwd`는 네이티브 `canonicalExistingDirectoryIdentity(cwd)`가 계산(심볼릭 링크 해소 등) — 세부 알고리즘 **[U]** (네이티브 코드).
- 명시 디렉터리: `--session-dir <dir>` → `SessionManager.explicitDestination(dir)` [O] `main.ts:1388-1389`.

### 2.2 JSONL 레코드 개요

한 줄 = 하나의 JSON 객체, 줄 끝 `\n`. 첫 줄은 헤더, 나머지는 엔트리 또는 패치 레코드. 읽기는 `parseJsonlLenient`로 **파손된 줄은 건너뜀** [O] `packages/utils/src/stream.ts:509`, `session-manager.ts:3142-3145`.

공통 베이스(헤더 제외): `{ type, id: string, parentId: string|null, timestamp: ISO문자열 }` [O] `session-manager.ts:627`.
엔트리 id: `crypto.randomUUID()` 마지막 8 hex, 충돌 검사, 실패 시 Snowflake 폴백 [O] `session-manager.ts:~3030`.

### 2.3 헤더 (1번째 줄)

`SessionHeader` [O] `session-manager.ts:280`:

```json
{"type":"session","version":5,"starredPatchVersion":1,"id":"0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b","timestamp":"2026-05-31T12:34:56.789Z","cwd":"/work/proj"}
```
- 선택 필드: `title`, `titleSource:"auto"|"user"`, `starred`, `parentSession`.
- `version`: 현재 `CURRENT_SESSION_VERSION = 5` [O] `session-manager.ts:268`. v5는 MCP/발견된 빌트인 도구 선택 권한 분리 도입, 구버전 작성기는 v5 세션을 편집하면 안 됨 [O] 주석 `session-manager.ts:~255-268`.
- `newSession`/`fork`/`createBranchedSession` 모두 `version:5, starredPatchVersion:1`로 작성 [O] `session-manager.ts:11332-11340,11934+,22020-22030`.
- 헤더 검증: 첫 줄이 `type==="session"`이고 `id`가 문자열이 아니면 빈 배열 반환(세션 없음 취급) [O] `session-manager.ts:4048-4054`.
- `parentSession`: `fork()`는 **이전 세션 id**를 넣고(`session-manager.ts:11934-12010`), `createBranchedSession`은 **이전 세션 파일 경로**(persist일 때)를 넣는다 [O] `session-manager.ts:22020-22030`. 두 값의 의미가 불일치 — 재구현은 둘 다 문자열로만 저장하고 해석하지 말 것 [I].

### 2.4 엔트리 종류와 필드 (`type`별)

`SessionEntry` 합집합 [O] `session-manager.ts:1020-1036`. 각 항목은 베이스 4필드 + 아래 필드.

| type | 추가 필드 | 근거 |
|---|---|---|
| `message` | `message: AgentMessage`, 선택 `evictedContent` | `session-manager.ts:792-796` |
| `thinking_level_change` | `thinkingLevel?: string|null`, `operatorIntent?: boolean` | `session-manager.ts:857,20563-20574` |
| `model_change` | `model: string`("provider/modelId"), `role?`, `cleared?`, `previousModel?`, `reason?`, `thinkingLevel?: string|null` | `session-manager.ts:870,20607-20645` |
| `configured_model_chain` | `role`, `entries: string[]`, `origin`, `identity?`, `explicitHead: boolean`, `cleared?` | `packages/agent/src/compaction/entries.ts:124-133`, `session-manager.ts:20184` |
| `service_tier_change` | `serviceTier: ServiceTier|null` | `session-manager.ts:20576-20585` |
| `compaction` | `summary`, `shortSummary?`, `firstKeptEntryId`, `tokensBefore: number`, `details?`, `preserveData?: Record`, `fromExtension?` | `session-manager.ts:20662-20686` |
| `branch_summary` | `fromId`, `summary`, `details?`, `fromExtension?` | `session-manager.ts:21985-22000` |
| `custom` | `customType`, `data?` | `session-manager.ts:20689-20700` |
| `custom_message` | `customType`, `content: string|(TextContent|ImageContent)[]`, `display: boolean`, `details?`, `attribution?`, `evictedContent?` | `session-manager.ts:1010-1018,20924-20960` |
| `label` | `targetId`, `label: string|undefined` | `session-manager.ts:21611-21630` |
| `ttsr_injection` | `injectedRules: string[]`, `injectedRuleRecords?: {name,lastInjectedAt}[]`, `ttsrMessageCount?` | `session-manager.ts:20994+, 3395-3408` |
| `mcp_tool_selection` | `selectedToolNames: string[]`, `selectedDiscoveredBuiltinToolNames?`, `mutationCorrelationId?` | `session-manager.ts:20962` |
| `discovered_builtin_tool_selection` | `selectedToolNames: string[]`, `mutationCorrelationId?` | `session-manager.ts:20976` |
| `session_init` | `systemPrompt`, `task`, `tools: string[]`, `outputSchema?`, `forkContext?` | `session-manager.ts:20643-20658` |
| `mode_change` | `mode: string`("none"=해제), `data?: Record` | `session-manager.ts:20589-20600` |
| `session_cold_ref` | `ordinal`, `seq`, `byteOffset`, `byteLength` (콜드 스필 인덱스; 내부용) | `session-manager.ts:~1065` |

패치 레코드(엔트리 아님, 읽을 때 적용): `{"type":"header_patch","patch":{cwd?,title?,titleSource?,starred?}}`, `{"type":"entry_patch","entryId":"…","patch":{"message":{…}}}` — 키 집합이 정확히 일치하지 않으면 무시 [O] `session-manager.ts:3147-3181`, `buildFileEntriesFromRecords` 4722. `starred`는 헤더 `starredPatchVersion===1`일 때만 적용 [O] `session-manager.ts:3169`.

#### 한 줄 예시 (모두 직렬화 형식 그대로)

```json
{"type":"session","version":5,"starredPatchVersion":1,"id":"0198a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b","timestamp":"2026-05-31T12:34:56.789Z","cwd":"/work/proj"}
{"type":"model_change","id":"a1b2c3d4","parentId":null,"timestamp":"2026-05-31T12:34:56.800Z","model":"anthropic/claude-sonnet-4-5"}
{"type":"thinking_level_change","id":"b2c3d4e5","parentId":"a1b2c3d4","timestamp":"2026-05-31T12:34:56.801Z","thinkingLevel":"inherit"}
{"type":"message","id":"c3d4e5f6","parentId":"b2c3d4e5","timestamp":"2026-05-31T12:35:01.000Z","message":{"role":"user","content":"안녕","attribution":"user","timestamp":1780230901000}}
{"type":"message","id":"d4e5f6a7","parentId":"c3d4e5f6","timestamp":"2026-05-31T12:35:05.000Z","message":{"role":"assistant","content":[{"type":"text","text":"안녕하세요"}],"api":"anthropic-messages","provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15},"stopReason":"stop","timestamp":1780230905000}}
{"type":"compaction","id":"e5f6a7b8","parentId":"d4e5f6a7","timestamp":"2026-05-31T13:00:00.000Z","summary":"…","shortSummary":"…","firstKeptEntryId":"c3d4e5f6","tokensBefore":180000}
{"type":"branch_summary","id":"f6a7b8c9","parentId":"b2c3d4e5","timestamp":"2026-05-31T13:10:00.000Z","fromId":"d4e5f6a7","summary":"…"}
{"type":"custom_message","id":"a7b8c9d0","parentId":"e5f6a7b8","timestamp":"2026-05-31T13:11:00.000Z","customType":"volatile-project-context","content":"…","display":false,"attribution":"agent"}
{"type":"label","id":"b8c9d0e1","parentId":"a7b8c9d0","timestamp":"2026-05-31T13:12:00.000Z","targetId":"c3d4e5f6","label":"체크포인트"}
{"type":"header_patch","patch":{"title":"제목","titleSource":"user"}}
```
(`thinkingLevel` 값 `"inherit"`는 `ThinkingLevel.Inherit` 문자열이라는 점이 **[I]** — `appendThinkingLevelChange(options.thinkingLevel ?? ThinkingLevel.Inherit)` `packages/coding-agent/src/sdk/session.ts:5683`, 문자열 값 정의는 `packages/agent`의 thinking 모듈 **[U]**.)

#### `message.message` (AgentMessage) 역할별 필드

- `user`: `{role:"user", content: string|(TextContent|ImageContent)[], synthetic?, attribution?, providerPayload?, timestamp:number(ms)}` [O] `packages/ai/src/types.ts:878-888`.
- `developer`: 동일 구조에 `role:"developer"` [O] `types.ts:890-898`.
- `assistant`: `{role, content:(text|thinking|redactedThinking|toolCall)[], api, provider, model, responseId?, serviceTier?, usage{input,output,cacheRead,cacheWrite,totalTokens,premiumRequests?,reasoningTokens?,cttl?}, stopReason, errorMessage?, errorCode?, errorKind?, timestamp}` [O] `types.ts:931-960,795-823`. `StopReason = "stop"|"length"|"toolUse"|"error"|"aborted"` [O] `types.ts:842`.
- `toolResult`: `{role, toolCallId, toolName, content:(text|image)[], details?, isError, attribution?, prunedAt?, timestamp}` [O] `types.ts:1007-1019`.
- 콘텐츠 블록: `{"type":"text","text","textSignature?"}`, `{"type":"thinking","thinking","thinkingSignature?","itemId?"}`, `{"type":"redactedThinking","data"}`, `{"type":"image","data":base64,"mimeType"}`, `{"type":"toolCall","id","name","arguments":{},"thoughtSignature?","intent?"}` [O] `types.ts:710-745`.
- 커스텀 역할(coding-agent 전용): `bashExecution{command,output,exitCode,signal?,cancelled,truncated,meta?,timestamp,excludeFromContext?}`, `pythonExecution`, `custom{customType,content,display,details?,attribution?,timestamp}`, `hookMessage`(레거시), `branchSummary`, `compactionSummary`, `fileMention` [O] `packages/coding-agent/src/session/messages.ts:251-303`.
- `EvictedContentMarker`: `{evictedAt, reason:"compacted_history", compactionEntryId, firstKeptEntryId, payloads: Record<string, ColdSpillRef>, pathEncoding?:"v1"}`, `ColdSpillRef = {kind:"cold_spill", ref, encoding:"utf8"|"json", originalChars, sha256, bytes}` [O] `session-manager.ts:634-643`. 콜드 스필 실제 파일 레이아웃은 **[U]**.

### 2.5 트리 구조 (parentId / leaf)

- 모든 엔트리는 `parentId`로 부모를 가리키며 `null`이면 루트. 새 엔트리는 항상 **현재 leaf의 자식**(`parentId = #leafId`)으로 붙고 leaf가 그 엔트리로 이동 [O] `session-manager.ts:20207-20228` (`appendMessage`), 20563 등 모든 append.
- `getBranch(fromId?)`: leaf(또는 fromId)에서 parentId를 따라 루트까지 걸은 뒤 뒤집어 **루트→leaf 경로** 반환 [O] `session-manager.ts:21637`. 순환 방지 `visited` 집합 [O] `session-manager.ts:3314-3323`.
- `branch(id)`는 leaf 포인터만 이동(파일 변경 없음) [O] `session-manager.ts:21957`; `resetLeaf()`는 leaf=null(다음 append는 루트 자식) [O]; `branchWithSummary(branchFromId, summary, details, fromExtension)`는 `parentId=branchFromId`로 `branch_summary` 추가(`fromId: branchFromId ?? "root"`) [O] `session-manager.ts:21985-22000`.
- 파일을 읽을 때 leaf 복원: 마지막 엔트리 id가 leaf(`leafId: entryIds.at(-1) ?? null`) [O] `session-manager.ts:20290`(`captureCommittedSnapshot`).

### 2.6 버전 · 마이그레이션

`migrateToCurrentVersion`이 헤더 `version`을 5로 설정 [O] `session-manager.ts:~3000-3060`:
- v1→v2: 각 엔트리에 `id`/`parentId`(선형 체인) 부여, `compaction.firstKeptEntryIndex` → `firstKeptEntryId` 변환 [O].
- v2→v3: 메시지 role `hookMessage` → `custom` 이름 변경 [O].
- v3→v4→v5: v4 패치 레코드는 계속 읽힘, v5는 MCP/빌트인 선택 권한 분리 — 변환 세부 **[U]**.

### 2.7 쓰기 방식 (append / fsync / lock)

- 라이터: `NdjsonFileWriter`가 `JSON.stringify(entry)+"\n"`를 `#pendingWrites` 큐로 직렬화 [O] `session-manager.ts:6719`. 파일은 플래그 `"a"`(`O_APPEND|O_NOFOLLOW`)로 열림 [O] `session-storage.ts:1220`.
- 핫패스(`_persist`): 이미 디스크에 존재하면 `fs.writeSync` 동기 append [O] `session-manager.ts:19794+`.
- 콜드패스(최초 기록, `#flushed=false`, `#needsFullRewriteOnNextPersist`): **전체 재작성** — 임시 파일 쓰기 + fsync + 원자적 rename + 디렉터리 fsync [O] `session-manager.ts:17552`(`#rewriteFileContents`), `session-storage.ts:1041-1150`.
- 지연 영속화: **첫 assistant 메시지가 생기기 전에는 디스크에 쓰지 않음**(`ensureOnDisk()` 호출 시 예외) [O] `session-manager.ts:19794+`.
- `flush()`: `writer.flush()` 후 `fsync()` [O] `session-manager.ts:17960`.
- 관리형 스토리지 락(`acquireExclusiveLockSync(lockPath)`): `lockPath.<uuid>.owner.tmp`를 `O_CREAT|O_EXCL|O_WRONLY|O_NOFOLLOW`, 모드 `0o600`으로 생성 → 내용 `{"pid":<pid>,"incarnation":"…","token":"<uuid>"}\n` 기록 + fsync → 네이티브 `renameNoReplacePath`(실패 시 `linkNoReplacePath`)로 `lockPath`에 no-replace 발행. 이미 점유 중이면 `undefined`. 죽은 프로세스(PID 부재/incarnation 불일치) 락은 `reclaimStaleSessionStorageLockSync`로 회수, 재시도 2회 [O] `session-storage.ts:1722-1760,1848-1910,1914-2085`. 레거시 소유자 형식 `^(\d+):(.+)$`도 파싱 [O] `session-storage.ts:1760-1765`.
- 세션 파일 자체의 락 사용처(세션 JSONL 쓰기 락)는 **[U]**; 확인된 락 사용 예: 최초 오픈 스필 빌드 `…/.session-memory.spill.build-lock` + `.session-memory.spill.commit`, 최대 3000회 시도 [O] `session-manager.ts:9960-9985`.
- 복구: `<primary>.jsonl.<snowflake>.bak` 스캔 [O] `session-manager.ts:~5051-5075`. 공유 append 전용 모드 `#sharedAppendOnly` 존재 [O], 세부 **[U]**.

---

## 3. 이어하기 / 계속 / 포크: 메시지 복원 알고리즘

### 3.1 CLI 진입 분기 (`createSessionManager`)

[O] `packages/coding-agent/src/main.ts:1381-1527` — 우선순위 순:
1. `--resume`(값 없음) → `undefined` 반환(피커 UI에서 별도 처리) `main.ts:1391-1393`.
2. `--fork <src>`: `--no-session`과 병용 시 `Error("--fork requires session persistence")`. `src`에 `/`, `\`, 또는 `.jsonl` 접미 포함 → 경로로 간주해 `SessionManager.forkFrom(path, cwd, dest, …)`; 아니면 `resolveResumableSession`으로 해석 후 포크, 없으면 `SessionNotFoundError(src)` `main.ts:1394-1426`.
3. `--no-session` → `SessionManager.inMemory()` `main.ts:1429-1431`.
4. `--resume <arg>`: 경로형이면 `SessionManager.open(arg, dest)`(dest = `--session-dir` 또는 `dirname(arg)`); 아니면 `resolveResumableSession`; 전역(global) 스코프 일치이고 cwd가 다르면 `promptForkSession` → 거부 시 `SessionForkDeclinedError`, 승인 시 `forkFrom` `main.ts:1432-1475`.
5. `--continue` → `SessionManager.continueRecent(cwd, dest, …)` `main.ts:1476-1486`.
6. `--session-dir`만 → `SessionManager.create(cwd, explicitDestination)`.
7. `GJC_LIFECYCLE_REQUEST_ID` 설정 + 유효한 `GJC_SESSION_ID` → `undefined`(새 세션이 선할당 id 채택, 자동 이어하기 금지) `main.ts:1498-1503`.
8. 설정 `autoResume`(기본 `false`)이 true면 `continueRecent`; 이력이 있으면 `parsed.continue = true` `main.ts:1511-1520`.
9. 그 외 `SessionManager.create(cwd, managedDestination(cwd, agentDir))`.

### 3.2 세션 해석 (`resolveResumableSession`, `pickResumableSession`)

- 정확히 `id ===` 일치 먼저; 그다음 id 접두, 파일 basename 접두, 마지막 `_` 뒤 id 접두 일치 [O] `session-manager.ts:~5197`.
- 검색 범위: 로컬 cwd 스코프 → 없으면 `SessionManager.listAll` 전역 [O].
- `continueRecent`(24661): mtime 기준 정렬(`getSortedSessions`)로 가장 최근 세션 선택; 대용량 파일은 `inspectSessionTailReadOnly`로 꼬리만 읽어 판단; `canContinuePersistedHistory`(마지막 메시지가 assistant가 아님)가 true인 세션만 이어감 [O] `session-manager.ts:24661`, `packages/agent/src/agent.ts:236`.
- 정적 메서드 위치: `create` 22217, `open` 23263, `forkFrom` 22751, `list` 24793, `listAll` 24816, `inMemory` 24779, `openExistingStrict` 24589 [O].

### 3.3 컨텍스트 복원: `buildSessionContext` (`session-manager.ts:3300-3560`)

입력: 현재 leaf에서 루트까지의 `path`. leaf가 없으면 `{messages:[], thinkingLevel:"off", models:{}, mode:"none", …}` 반환 [O] `session-manager.ts:3300-3318`.

1. **경로 구성**: leaf→루트 walk, `visited`로 순환 차단, `reverse()` [O] 3314-3323.
2. **상태 스캔**(경로 순서, 뒤가 앞을 덮어씀) [O] `session-manager.ts:3359-3412`:
   - `thinking_level_change` → `thinkingLevel = entry.thinkingLevel ?? "off"` (초기값 `"off"`).
   - `model_change`: `role = entry.role ?? "default"`; `cleared`면 `delete models[role]`; `entry.model`이 truthy면 `models[role] = model`; role이 default면 `hasExplicitDefaultModel=true`.
   - `configured_model_chain` → 정규화 후 `cleared`면 삭제, 아니면 `configuredModelChains[role]` 설정.
   - `custom`+`customType===MODEL_PROFILE_OWNERSHIP_ENTRY` → 검증 실패 시 `InvalidModelProfileOwnershipError`.
   - `service_tier_change` → `serviceTier = entry.serviceTier ?? undefined`.
   - assistant `message`: 명시적 default `model_change`가 없을 때만 `models.default = "${provider}/${model}"` (레거시 추론; 이슈 #849 주석).
   - `compaction` → 마지막 것이 `compaction`으로 남음(경로 상 가장 늦은 compaction).
   - `ttsr_injection`, `mcp_tool_selection`, `discovered_builtin_tool_selection`, `mode_change` 누적.
   - 이후 `models`에 있으나 `configuredModelChains`에 없는 role은 `{role, entries:[model], origin:"legacy_session", explicitHead:true}`로 보강 [O] 3422-3433.
3. **메시지 생성**(`appendMessage(entry)`) [O] 3441-3475:
   - `message` → `entry.message` 그대로.
   - `custom_message` → `createCustomMessage(customType, content, display, details, timestamp, attribution)` (role `"custom"`).
   - `branch_summary`(summary가 truthy) → `createBranchSummaryMessage(summary, fromId, timestamp)`.
   - 그 외 타입(label, model_change 등)은 메시지로 방출하지 않음.
4. **compaction이 있는 경우** [O] 3477-3520:
   - 먼저 `createCompactionSummaryMessage(summary, tokensBefore, timestamp, shortSummary, providerPayload)` 방출.
   - `preserveData.openaiRemoteCompaction = {provider:string(비어있지 않음), replacementHistory:array}`이면 `providerPayload = {type:"openaiResponsesHistory", provider, items: replacementHistory}`, 이 경우 **보존 메시지(kept)는 방출하지 않음**.
   - 아니면 path에서 `compactionIdx` 이전 엔트리 중 `entry.id === firstKeptEntryId`를 만난 시점부터 compaction 직전까지 방출(`foundFirstKept` 플래그).
   - 이어서 `compactionIdx+1`부터 끝까지 모든 엔트리 방출.
5. **compaction이 없는 경우**: path 전체를 순서대로 `appendMessage` [O] 3521-3525.
6. 마지막에 `assertSessionContextWithinBudget` — 초과 시 `SessionContextTooLargeError` [O] 3527, 한도 수치 **[U]**.
7. 반환 필드: `messages, thinkingLevel, serviceTier, models, configuredModelChains, modelProfileOwnershipMarker?, injectedTtsrRules, injectedTtsrRuleRecords, ttsrMessageCount, selectedMCPToolNames, selectedDiscoveredBuiltinToolNames, hasPersistedMCPToolSelection, hasPersistedDiscoveredBuiltinToolSelection, mode, modeData` [O] 3529-3548.

`getLatestCompactionEntry`는 경로 끝에서부터 스캔 [O].

### 3.4 LLM 변환 (`convertToLlm`, `messages.ts:~470-600`)

- `compactionSummary` → `role:"user"`, `attribution:"agent"`, 본문은 `agent/src/compaction/prompts/compaction-summary-context.md` 렌더: `Another language model started to solve this problem and produced a summary of its thinking process. … <summary>{{summary}}</summary>` [O].
- `branchSummary` → `branch-summary-context.md`: `The following is a summary of a branch that this conversation came back from: <summary>…</summary>` [O].
- `bashExecution`/`pythonExecution` 텍스트는 `wrapUntrustedContent`로 감쌈; `excludeFromContext`면 제외 [O].

### 3.5 resume 시 에이전트 상태 복원 (`sdk/session.ts`)

- 메시지: `agent.replaceMessages(reconcileTrailingToolCalls(existingSession.messages))` [O] `packages/coding-agent/src/sdk/session.ts:5680`.
- `reconcileTrailingToolCalls`: 마지막 assistant 메시지의 `toolCall` 중 이후 `toolResult`가 없는 것마다 합성 결과를 추가:
  `{"role":"toolResult","toolCallId":<id>,"toolName":<name>,"content":[{"type":"text","text":"Tool result was not persisted before the previous turn ended; synthesized on resume to keep tool_use/tool_result pairing valid."}],"details":{},"isError":false,"timestamp":<now>}` [O] `sdk/session.ts:403-440`.
- 새 세션이면 초기 `model_change`(`"provider/id"`), `thinking_level_change`(`options.thinkingLevel ?? Inherit`), 있으면 `service_tier_change`를 기록 [O] `sdk/session.ts:5682-5700`.
- 모델 복원: `session.resumeModelBehavior`(`keepSessionModel` 기본 | `useCurrentDefault` | `ask`) [O] `settings-schema.ts:803-815`. `useCurrentDefault`면 저장 체인 무시. 아니면 `configuredModelChains.default.entries`(없으면 `models.default` 단건)를 `resolveModelChainWithAuth`로 해석. 실패 시 메시지 `Could not restore model <a -> b>`, 자격증명 핀 불가 시 `Saved session credential is unavailable. Re-pin a credential or select AUTO explicitly.`, 레지스트리 제거 시 `Saved session model is no longer registered; restored the durable default preset instead.` [O] `sdk/session.ts:2316-2440`.
- thinking 복원 우선순위(앞이 이김) [O] `sdk/session.ts:2487-2535`:
  1. `options.thinkingLevel`(CLI `--thinking`)
  2. 세션에 저장된 thinking 엔트리(`inherit`가 아닐 때)
  3. 복구된 세션 기본 프리셋의 명시 thinking
  4. 설정 role 값의 명시 `:level` 접미(명시적 모델 지정이 없을 때)
  5. `settings.has("defaultThinkingLevel")`이면 그 값
  6. `model.thinking.defaultLevel`
  7. 스키마 기본 `defaultThinkingLevel`(= `"high"`, §4.3)
  이후 `resolveThinkingLevelForModel(model, level)`로 모델 범위에 클램프.

### 3.6 fork / branch / 새 세션

- **`fork()`**(`session-manager.ts:11934-12010`): 같은 세션 디렉터리에 새 id·파일, 헤더 `{type:"session",version:5,starredPatchVersion:1,id,title,titleSource,timestamp,cwd,parentSession:<이전 세션 id>}`; 헤더를 제외한 **모든 엔트리 복사** + 아티팩트 디렉터리 복사 [O].
- **`createBranchedSession(leafId)`**(`session-manager.ts:22012-22090`): leafId까지의 경로만 새 파일로 추출. `label` 엔트리는 경로에서 제외하고 경로에 속한 라벨만 끝에 새로 기록(`parentId`는 마지막 경로 엔트리 id) [O]. 없으면 `Error("Entry <id> not found")`.
- **`newSession`**(`11299-11345`): 헤더 `{type, version:5, starredPatchVersion:1, id, timestamp, cwd, parentSession?: options.parentSession}`; 선할당 id가 있으면(`lifecyclePreallocatedSessionId`) 채택 [O].
- 세션 id: `createSessionId()`(UUIDv7) [O]; 선할당 검증 정규식 `/^[A-Za-z0-9._-]{1,128}$/` [O] `main.ts:1481-1486`.

---

## 4. 설정 (Settings)

### 4.1 파일 위치 · 병합 우선순위

| 레이어 | 위치 | 비고 | 근거 |
|---|---|---|---|
| 기본값 | `SETTINGS_SCHEMA` 내 `default` | 스키마가 단일 진실원 | `packages/coding-agent/src/config/settings-schema.ts:441+` |
| 전역 | `<agentDir>/config.yml` | YAML. `configSchemaVersion` 키 보유, 현재 `CONFIG_SCHEMA_VERSION = 2` | `settings.ts:789`, `config/config-schema-version.ts:10` |
| 프로젝트 | `<cwd>/.gjc/settings.json`(JSON) → `<cwd>/.gjc/config.yml`(YAML) 순으로 병합(뒤가 이김) | 프로젝트는 **cwd 직하의 `.gjc`만**(조상 탐색 없음). 파싱 실패 시 경고 `Failed to parse <path>` 후 해당 파일 건너뜀 | `discovery/builtin.ts:981-1031,104-119` |
| 런타임 오버라이드 | `Settings.init({overrides})`, `overrideModelRoles` 등(비영속) | 알림 설정 키는 오버라이드 불가(`NotificationSettingsOverrideError`) | `settings.ts:789-800` |

**병합 순서**: `merged = deepMerge(deepMerge({}, global), project)` 후 `deepMerge(merged, overrides)` → **기본 < 전역 < 프로젝트 < 런타임 오버라이드** [O] `settings.ts:6910-6945`.
- `deepMerge`: 양쪽이 모두 비배열 객체면 재귀 병합, 그 외(배열 포함)는 오버라이드 값이 통째 교체, `undefined`는 무시 [O] `settings.ts:7004-7025`.
- **전역 전용(GLOBAL_ONLY_SETTINGS)**: 프로젝트·오버라이드 레이어에서 삭제됨 — `crashReport.upstream`, `crashReport.upstreamDsn`, `paseo.autoImport`, `ui.language`, `telemetry.enabled`, `hindsight.apiUrl`, `compaction.remoteEndpoint`, `searxng.endpoint`, `skills.trustProjectSkills`, `skills.enablePiProject`, `edit.blockAutoGenerated`, `plan.enabled` [O] `settings.ts:510-531`.
- **프로젝트 거부(PROJECT_LAYER_DENIED)**: `task.agentModelOverrides`, `clipboard.transport`, `clipboard.sshHost`, `disabledExtensions` [O] `settings.ts:535-541`.
- 프로젝트에서 `auth.credentialPins`, `auth.credentialPinStoreIdentity`, `auth.credentialPreferences` 제거(경고 `Settings: ignoring project auth credential pins/preferences; credential selection is global-only`); `notifications.*`는 `terminalBell, bellOnComplete, bellOnApproval, bellOnAsk`만 허용(나머지 제거 + 경고 `Settings: ignoring project notification settings`) [O] `settings.ts:339-343,6963-6990,2412-2420`.
- 프로젝트 `clipboard`/`searxng` 값이 객체가 아니면 부모째 삭제 [O] `settings.ts:6920-6935`.
- 경로 접두 범위 배열(`enabledModels`, `disabledProviders`): 항목이 `{path|paths|pathPrefix|pathPrefixes, values|items|models|providers}` 객체일 수 있고 cwd가 접두에 속할 때만 적용(`~` 확장) [O] `settings.ts:~600-700`.
- 일회성 마이그레이션: 레거시 `settings.json`(에이전트 디렉터리) → `config.yml`(`.bak`로 개명), `agent.db` 설정 행 → `config.yml`(병합 후 행 삭제), 설정 루트 `settings.json`의 workflow 키 → 전역 `config.yml`, 프로젝트 workflow 키 → `<cwd>/.gjc/config.yml` [O] `settings.ts:2762-3020,3079-3140,4263-4700`. 마커 `<project>/state/settings.json.migrated-keys` 등 세부 **[U]**.
- config.yml 구문 오류: 로드된 기본값은 읽기 전용, `Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.` [O] `settings.ts:6762`.
- 저장: 변경은 디바운스 저장(`#saveTimer`), 경로 단위 패치(`SettingsPatch`: `{path,value}` 또는 `{modelRole,value}`), `value===undefined`면 키 삭제 [O] `settings.ts:700-712`.

### 4.2 모델 관련 키

| 키 | 타입 | 기본값 | 근거 |
|---|---|---|---|
| `modelRoles` | record<role, selector 또는 selector[]> | `{}` | `settings-schema.ts:742` |
| `enabledModels` | string[] (또는 경로 범위 객체) | `[]` | `settings-schema.ts:736` |
| `disabledProviders` | string[] | `[]` | `settings-schema.ts:738` |
| `disabledExtensions` | string[] | `DEFAULT_DISABLED_EXTENSIONS`(값 **[U]**) | `settings-schema.ts:740` |
| `modelProfile.default` / `.ownership` / `.proxyProvider` / `.proxyMode`(`fallback` 기본) | string / object | undefined | `settings-schema.ts:743-780` |
| `session.resumeModelBehavior` | enum `keepSessionModel`\|`useCurrentDefault`\|`ask` | `keepSessionModel` | `settings-schema.ts:803-806` |
| `modelTags`, `modelProviderOrder`, `cycleOrder` | record/array/array | `{}`/`[]`/`DEFAULT_CYCLE_ORDER` | `settings-schema.ts:830-843` |
| `contextPromotion.enabled` | boolean | `false` | `settings-schema.ts:2079` |
| `autoResume` | boolean | `false` | `settings-schema.ts:679` |

`MODEL_ROLE_IDS = ["default"]` (role 별칭은 `pi/default`만) [O] `config/model-registry.ts:293`. models.yml의 프리셋/바인딩 role 키는 `default, executor, architect, planner, critic, image` [O] `config/models-config-schema.ts:77-84`.

### 4.3 thinking · 샘플링 · 재시도

| 키 | 기본값 | 근거 |
|---|---|---|
| `defaultThinkingLevel` enum `off,minimal,low,medium,high,xhigh,max` | `"high"` (`THINKING_EFFORTS[3]`) | `settings-schema.ts:25-26,1357-1366` |
| `reasoningLanguage` `off`\|`english` | `off` | `settings-schema.ts:1369` |
| `hideThinkingBlock` | `false` | `settings-schema.ts:1389` |
| `repeatToolDescriptions` | `false` | `settings-schema.ts:1395` |
| `temperature`/`topP`/`topK`/`minP`/`presencePenalty`/`repetitionPenalty` | 모두 `-1`(미설정 의미) | `settings-schema.ts:1406-1512` |
| `serviceTier` `none`…; `task.serviceTier` `inherit` | `none` / `inherit` | `settings-schema.ts:1534,1579` |
| `thinkingBudgets.{minimal,low,medium,high,xhigh,max}` | 1024 / 2048 / 8192 / 16384 / 32768 / 65536 | `settings-schema.ts:4321-4331` |
| `retry.enabled` / `maxRetries` / `baseDelayMs` / `maxDelayMs` | `true` / 3 / 2000 / 300000 | `settings-schema.ts:1650-1670` |
| `retry.requestMaxRetries` / `streamMaxRetries` / `streamFirstEventTimeoutMs` | 5 / 5 / 100000 | `settings-schema.ts:1680-1700` |
| `fallback.maxAttempts` / `circuitCooldownMs` / `circuitMaxCooldownMs` | 3 / 60000 / 1800000 | `settings-schema.ts:1630-1643` |

thinking 효력 값: `parseThinkingLevel`은 `inherit`, `off`, `minimal|low|medium|high|xhigh|max`만 허용 [O] `packages/coding-agent/src/thinking.ts:33-36`. 제공자 effort로 변환 시 `off`/`inherit`은 `undefined` [O] `thinking.ts:44-49`. 모델별 클램프는 `clampThinkingLevelForModel`(`ai/model-thinking`) — 알고리즘 **[U]**.

### 4.4 도구 · 컨텍스트(압축) 키

도구 관련:
| 키 | 기본값 |
|---|---|
| `tools.discoveryMode` enum `off`\|`all` | `all` (비필수 빌트인을 검색 도구 뒤로 숨김) |
| `tools.essentialOverride` | `[]` (비면 기본 필수: read, bash, edit, write, search, find) |
| `tools.artifactSpillThreshold` / `readArtifactSpillThreshold` | 50 / 256 (단위 KB로 추정 **[I]**) |
| `tools.artifactTailBytes` / `artifactHeadBytes` / `fileMentionInlineBytes` / `maxInlineResultBytes` | 20 / 20 / 10 / 12 (단위 KB **[I]**) |
| `tools.outputMaxColumns` / `artifactTailLines` | 768 / 500 |
| `tools.maxTimeout` / `tools.intentTracing` | 0 / `true` |
| `read.defaultLimit` / `read.receiptBudgetLines` / `read.receiptBudgetBytes` / `read.truncation` | 300 / 50 / 10(KB) / `last` |
| `edit.mode`, `edit.fuzzyMatch` / `fuzzyThreshold` | `DEFAULT_EDIT_MODE_SETTING`(**[U]**) / `true` / `0.95` |
| `bash.autoBackground.enabled` / `thresholdMs`, `async.enabled` / `maxJobs` | `false` / 60000, `false` / 100 |
| `task.maxConcurrency` / `task.maxRecursionDepth` / `task.maxRuntimeMs` | 8 / 2 / 0 |
| `plan.enabled`(전역 전용) / `goal.enabled` / `todo.enabled` / `lsp.enabled` / `irc.enabled` | `true` 전부 |
(근거: `settings-schema.ts:1058-1205,2612-2833,3544-3612,3684,3694,3860-3935`.) 도구 활성/비활성 실제 연결 로직은 `createTools`(여기서 미조사) **[U]**.

압축(compaction) [O] `settings-schema.ts:2089-2320`:
| 키 | 기본값 |
|---|---|
| `compaction.enabled` | `true` |
| `compaction.strategy` `context-full`\|`handoff`\|`off` | `context-full` |
| `compaction.thresholdPercent` / `thresholdTokens` | `-1` / `-1` (양수일 때만 오버라이드) |
| `compaction.adaptive.enabled` / `baseThresholdPercent` / `aggression` / `turnWindow` / `minThresholdPercent` | `false` / 85 / 0.15 / 15 / 50 |
| `compaction.reserveTokens` / `keepRecentTokens` | 16384 / 20000 |
| `compaction.autoContinue` | `true` |
| `compaction.remoteEnabled` / `remoteEndpoint`(전역 전용) | `true` / undefined |
| `compaction.handoffSaveToDisk` / `handoffPromptExtension` | `false` / `""` |
| `compaction.maintenancePruningEnabled` / `…MinSavingsTokens` | `false` / 8000 |
| `compaction.idleEnabled` / `idleThresholdTokens` / `idleTimeoutSeconds` | `false` / 200000 / 300 |
| `branchSummary.enabled` / `reserveTokens` | `false` / 16384 |
기본 자동 압축 임계: 양수 오버라이드·적응형 모두 없을 때 `min(contextWindow - max(15% of contextWindow, reserveTokens), 300000)` [O] `docs/compaction.md:383`. 압축 실행 알고리즘 본체(요약 프롬프트, firstKept 선택)는 `packages/agent/src/compaction`로 본 문서 범위 밖 **[U]**.

세션/기타: `session.directoryMigration` `copy-retain`; `sessionMemory.mode` `auto`; `sessionMemory.contextOverflowRecovery` `true`; `gc.sessions.maxAgeDays` 60; `gc.sessions.maxTotalBytes` 0; `gc.backups.maxAgeDays` 30; `history.enabled` `true` [O] `settings-schema.ts:477,2598-2602,3371-3387,1734`. 세션 GC 실제 동작은 **[U]**.

---

## 5. models.yml 스키마

### 5.1 로딩 · 검증

- 경로 `~/.gjc/agent/models.yml`(= `<agentDir>/models.yml`). 없고 `models.json`이 있으면 `models.yml`로 마이그레이션(내용 `YAML.stringify(parsed,null,2)`, 모드 `0600`, 임시파일 `.<name>.<pid>.<hex16>.tmp` → `link` 또는 no-replace rename) [O] `config/config-file.ts:92-140,203-216`, `docs/models.md:23-28`.
- 확장자 `.yml`/`.yaml` → `YAML.parse`, `.json`/`.jsonc` → `JSONC.parse`, 그 외 `Invalid config file path: <path>` [O] `config/config-file.ts:236-244`.
- zod 스키마 위반: `ConfigError("models", schemaErrors)` — 최대 50개 이슈, 경로 `/a/b` 형식(루트는 `root`). 메시지 `Failed to load config file models, Schema error: <path>: <msg>` (다건은 `\n  - ` 목록) [O] `config-file.ts:149-190,243-256`.
- 추가 검증 `validateModelsConfig`(`model-registry.ts:960`), 프로바이더별 규칙(아래) [O] `model-registry.ts:620-760`.
- `ModelsConfigSchema`(strict): `{providers?, modelBindings?, equivalence?, profiles?}` [O] `models-config-schema.ts:171-178`. 알 수 없는 키는 오류(strict).
- Linux 대화형 세션은 `config.yml`/`models.yml` 변경을 감시해 검증 후 핫 리로드, 잘못되면 거부하고 기존 설정 유지 [O] `docs/models.md:30-58`.

### 5.2 프로바이더(`providers.<id>`) 필드 — strict

| 필드 | 타입 | 비고 |
|---|---|---|
| `baseUrl` | string(min 1) | 커스텀 `models`가 있으면 필수 |
| `apiKey` | string(min 1) | §5.4 해석 규칙 |
| `apiKeyEnv` | string(min 1) | 환경변수 이름 간접 참조 |
| `api` | enum 13종(아래) | |
| `headers` | record<string,string> | 값도 `resolveConfigValue` 해석 |
| `compat` | `ModelCompatSchema` | §5.6 |
| `webSearch` | `on`\|`off`\|`auto` | |
| `authHeader` | boolean | |
| `auth` | `apiKey`\|`none`\|`oauth` (기본 `apiKey`) | |
| `discovery` | `{type, apiByModelPrefix?, modelsDevProvider?, outputModalities?, inputModalities?}` | `type` ∈ `ollama, llama.cpp, lm-studio, omlx, vllm, sglang, openai-models-list, models-dev` |
| `requestTransform` | `{profile?:"openai-proxy", stripHeaders?, setHeaders?(값 string\|null), extraBody?}` strict | |
| `models` | `ModelDefinition[]` | §5.3 |
| `modelOverrides` | record<modelId, ModelOverride> | |
| `disableStrictTools` | boolean | 호환 compat에 `{disableStrictTools:true}` 병합 |
| `transport` | `"pi-native"` | auth-gateway `POST /v1/pi/stream` 경유 |
| `cacheRetention` | `none`\|`short`\|`long` | |
| `streamIdleTimeoutMs` | 정수 0..2^31-1 | `pi-native`와 병용 불가 |
| `openaiCompat` | `{baseUrl(필수), apiKey?, apiKeyEnv?}` strict | api=openai-completions, compat `{supportsStore:false,supportsDeveloperRole:false,supportsReasoningEffort:false}`, `openai-models-list` 디스커버리 자동 |
근거: `models-config-schema.ts:134-170`, `model-registry.ts:4075-4270`.

`api` 허용값: `openai-completions, openai-responses, openai-codex-responses, azure-openai-responses, anthropic-messages, bedrock-converse-stream, google-generative-ai, google-vertex, google-gemini-cli, ollama-chat, cursor-agent, devin-acp, kiro-codewhisperer-stream` [O] `models-config-schema.ts:104-119`.

**검증 오류 메시지 원문(`validateProviderConfiguration`)** [O] `model-registry.ts:626-700`:
- `Provider <name>: "streamIdleTimeoutMs" is not supported with "transport: pi-native"; configure it on the auth-gateway's upstream model.`
- (모델·재정의·키·헤더 등 모두 없음) `Provider <name>: must specify "baseUrl", "headers", "apiKey", "compat", "requestTransform", "cacheRetention", "streamIdleTimeoutMs", "disableStrictTools", "modelOverrides", "discovery", "openaiCompat", or "models"`
- `Provider <name>: "baseUrl" is required when defining custom models.`
- 자격 소스 없음(비 bedrock, `auth`≠none): `Provider <name>: custom models need a credential source, but none is configured. "auth" only selects the scheme ("auth: apiKey" does not supply a key). Fix by adding "apiKeyEnv: <ENV_VAR>" (recommended) or "apiKey: <literal-key>", or set "auth: none" if the endpoint is genuinely unauthenticated.`
- `Provider <name>: "api" is required when discovery is enabled at provider level.`
- 세션 어피니티: `Provider <p>: <src> is only supported for the openai provider or unknown user-defined provider IDs.` / `… is only supported with the openai-responses API.` / `… requires a genuinely custom base URL for unknown provider IDs.`

자동 디스커버리: `discovery`가 없고 `openaiCompat`가 아니며 provider가 `vllm`/`sglang`이 아니고, OpenAI 계열 `api`(프로바이더 api 또는 모델 api 중 다수)와 `baseUrl`(또는 환경변수 base URL)이 있으면 `{type:"openai-models-list"}`를 optional로 자동 적용 [O] `model-registry.ts:4160-4200`.

### 5.3 모델 정의(`providers.<id>.models[]`) — strict

`id`(필수, min 1), `name`, `api`, `baseUrl`, `reasoning`(bool), `thinking`, `input`(`["text","image"]`), `output`(`["text","image"]`), `cost{input,output,cacheRead,cacheWrite}`(전부 number 필수), `premiumMultiplier`, `contextWindow`(number), `maxTokens`(양의 정수 ≤ MAX_SAFE_INTEGER), `headers`, `compat`, `contextPromotionTarget`, `wireModelId`, `requestTransform`, `cacheRetention`, `streamIdleTimeoutMs` [O] `models-config-schema.ts:94-132`.
`modelOverrides.<id>`는 동일하되 `id`/`api`/`baseUrl` 없고 `cost` 하위가 모두 optional [O] `models-config-schema.ts:134-160`.

`thinking`: `{minLevel, maxLevel, mode, defaultLevel?, levels?}`, 레벨 ∈ `minimal|low|medium|high|xhigh|max`, `mode` ∈ `effort, budget, google-level, anthropic-adaptive, anthropic-budget-effort` [O] `models-config-schema.ts:67-83`.

### 5.4 apiKey / 헤더 값 해석

`resolveConfigValue(config, cacheScope?)` [O] `config/resolve-config-value.ts:25-34`:
1. `config`가 `!`로 시작 → 나머지를 셸 명령으로 실행, stdout trim, 비어있지 않으면 성공. 제한시간 **10_000ms**, 종료코드≠0 또는 타임아웃이면 `undefined`. 성공 결과만 프로세스 수명 동안 캐시(키 = `cacheScope + "\0" + config`), 동시 호출은 in-flight 합침 [O] `resolve-config-value.ts:36-75`.
2. 아니면 `process.env[config]`가 truthy면 그 값, 아니면 **`config` 문자열 자체(리터럴)** 반환. 즉 `apiKey: MY_PROVIDER_API_KEY`는 환경변수 이름이자 리터럴 폴백.
3. `resolveHeaders`는 각 헤더 값에 같은 규칙 적용, 해석 결과가 falsy면 해당 헤더 생략, 모두 비면 `undefined` [O] `resolve-config-value.ts:78-90`.
- 모델 레지스트리 내부 구현: `resolveApiKeyConfig(keyConfig)` = `Bun.env[keyConfig] || keyConfig` [O] `model-registry.ts:1408-1412`; `resolveApiKeyEnvConfig(envKey)` = `$rotatingCredentialEnv(envKey)` (에이전트 `.env`가 소유한 키는 프로세스 중 회전 반영, 프로젝트 `.env` 무시) [O] `model-registry.ts:1414-1417`, `packages/utils/src/env.ts:508-516`.
- `apiKey`가 있으면 `apiKeyEnv`보다 우선(`providerConfig.apiKey ? resolveApiKeyConfig : resolveApiKeyEnvConfig(apiKeyEnv)`) [O] `model-registry.ts:4097-4104`. 자격증명 핀이 활성이면 설정 키 억제 [O] `model-registry.ts:4083`.
- `apiKeyEnv`는 `#customProviderApiKeyEnvNames`로 "회전 가능" 표시(apiKey 리터럴이 없을 때) [O] `model-registry.ts:4105-4108`.

### 5.5 modelBindings / profiles / equivalence

- `modelBindings`: `{modelRoles?: record<string, selector|selector[]>, agentModelOverrides?: record<…>}` (선택자는 trim 후 min 1) [O] `models-config-schema.ts:90-93`.
- `profiles.<name>`(strict): `{required_providers: string[](필수), display_name?, model_mapping: partial record<role, selector|selector[]>}`; 선택자 패턴 `^(?:[^,/]+/[^,]*[^,:]|[^/,]*[^/,:])$`, 오류 메시지 `Expected modelId or provider/modelId with optional :effort suffix` [O] `models-config-schema.ts:96-120`.
- `equivalence`: `{overrides?: record<"provider/model", canonicalId>, exclude?: string[]}` [O] `models-config-schema.ts:163-166`, `docs/models.md:85-94`.

예시 YAML:
```yaml
providers:
  my-provider:
    baseUrl: https://api.example.com/v1
    apiKey: MY_PROVIDER_API_KEY
    api: openai-completions
    headers: { X-Team: platform }
    models:
      - id: some-model-id
        reasoning: true
        contextWindow: 128000
        maxTokens: 16384
        thinking: { minLevel: low, maxLevel: xhigh, mode: effort, defaultLevel: high }
modelBindings:
  modelRoles:
    default: my-provider/some-model-id:high
```
(`docs/models.md:96-150` 기반 예시.)

### 5.6 compat 플래그 (`ModelCompatSchema`, 전부 optional) [O] `models-config-schema.ts:15-49`

불리언: `supportsStore, supportsDeveloperRole, sendSessionHeaders, supportsResponsesSessionAffinity, supportsServiceTier, supportsUltrafastTier, supportsMultipleSystemMessages, supportsReasoningEffort, supportsUsageInStreaming, requiresToolResultName, requiresMistralToolIds, requiresAssistantAfterToolResult, requiresThinkingAsText, requiresReasoningContentForToolCalls, allowsSyntheticReasoningContentForToolCalls, requiresAssistantContentForToolCalls, supportsToolChoice, supportsForcedToolChoice, disableReasoningOnForcedToolChoice, disableReasoningOnToolChoice, supportsStrictMode, supportsLongCacheRetention`.
열거: `maxTokensField` ∈ `max_completion_tokens|max_tokens`; `reasoningContentField` ∈ `reasoning_content|reasoning|reasoning_text`; `toolChoiceSupport` ∈ `none|auto|required|named`; `thinkingFormat` ∈ `openai|openrouter|zai|qwen|qwen-chat-template`; `toolStrictMode` ∈ `all_strict|none`; `promptCacheMode` ∈ `none|explicit|automatic`.
객체: `reasoningEffortMap{minimal..max: string}`, `openRouterRouting{only?,order?}`, `vercelGatewayRouting{only?,order?}`, `extraBody: record<string,unknown>`.

### 5.7 모델 카탈로그 소스 (`model-manager.ts`)

- 병합 우선순위(뒤가 앞을 덮어씀, id 기준): **static(번들 `models.json`) → models.dev → cache(`models.db`) → dynamic(프로바이더 엔드포인트)** [O] `packages/ai/src/model-manager.ts:130-135`.
- `ModelRefreshStrategy`: `"online"|"offline"|"online-if-uncached"`(기본). 캐시 TTL 기본 2시간(`DEFAULT_CACHE_TTL_MS = 2*60*60*1000`; 옵션 주석의 "24h"와 불일치 — 코드값 우선) [O] `model-manager.ts:10,57`. 비권위 재시도 간격 5분 [O] `model-manager.ts:11`.
- 캐시 테이블: `model_cache(provider_id PK, version, updated_at, authoritative, static_fingerprint, dynamic_model_ids, dynamic_model_provenance, discovery_user_agent, models)` [O] `packages/ai/src/model-cache.ts:61-71`.

---

## 6. 모델 선택자 문자열 규칙

### 6.1 문법

- 기본: `provider/modelId`, 선택적 `:thinking` 접미: `provider/modelId:high`. 접미는 **마지막 `:` 뒤**만 한 번 분리. 유효 접미 = `inherit, off, minimal, low, medium, high, xhigh, max`; 아니면 `invalidSuffix` [O] `packages/coding-agent/src/thinking.ts:85-95`.
- `parseModelString`: 첫 `/` 위치가 0 이하면 `undefined`; `provider` = 첫 `/` 앞, `id` = 나머지(thinking 접미 제거) [O] `config/model-resolver.ts:55-65`. 모델 id에 `/`나 `:`가 있을 수 있음(예: OpenRouter `openai/gpt-4o:extended`).
- 쉼표 구분 문자열 = 폴백 체인: `normalizeModelSelectorValue`는 문자열이면 `,`로 분할·trim·빈 항목 제거, 배열이면 각 항목도 `,` 분할 후 평탄화 [O] `config/model-selector-value.ts:23-37`. `selectorHead` = 첫 항목.
- `ModelSelectorValue = string | readonly string[]`; 유효성: 비공백 문자열 또는 비어있지 않은 문자열 배열 [O] `model-selector-value.ts:3,15-22`.
- role 별칭: `pi/default`(및 `default`)는 `settings.getModelRole("default")`로 확장; `:level` 접미가 있으면 확장된 각 패턴 뒤에 붙임 [O] `model-resolver.ts:826-880`. `getModelRoleAlias`는 `pi/` 접두 + `MODEL_ROLE_IDS` 일치만 [O].

### 6.2 해석 단계 (`resolveSelector`, `model-resolver.ts:649-730`)

순서(첫 성공 반환):
1. `findStrictExactModelMatch`: (a) 정확한 `provider/model` 참조 → (b) 정확한 정규(canonical) id → (c) 정확한 동등(equivalent) id → (d) 슬래시 없는 선택자 또는 라우트 접미 id(provider 구간에 `:` 없고 id 구간에 `:` 있고 thinking 접미 아님)에 대해 **대소문자 무시 id 정확 일치** → (e) `provider/id`이면 provider·id 대소문자 무시 정확 일치(없으면 `undefined`; provider 핀은 다른 provider로 넘어가지 않음) [O] `model-resolver.ts:481-563`.
2. `aliasIntent==="preset-equivalent"`이면 마지막 슬래시 구간 별칭 조회; 알려졌으나 사용 불가면 **실패 닫힘**(glob 미시도) [O] `model-resolver.ts:671-685`.
3. `findFuzzyModelMatch`(선택자에 `/`가 있으면 건너뜀): id 또는 name에 대소문자 무시 부분 문자열 일치. 후보 중 별칭(`-latest` 끝이거나 `-\d{8}$` 날짜 접미 없음)이 있으면 별칭 중 선호 모델, 없으면 날짜 버전 1개면 그것, 여러 개면 id 역순 사전순 최상 id의 선호 모델 [O] `model-resolver.ts:386-402,565-600`.
4. `findGlobMatch`: 선택자에 `*`,`?`,`[` 중 하나가 있을 때 `Bun.Glob(selector.toLowerCase())`가 `formatModelString(model).toLowerCase()`("provider/id") 또는 `model.id.toLowerCase()`와 매치 [O] `model-resolver.ts:794-810`.
5. 선택자에서 `:`가 `/`보다 앞에 있으면 실패(`provider` 구간 오염 방지).
6. thinking 접미 분리 후(접미 없으면 실패; `invalidSuffix`이고 `allowInvalidThinkingSelectorFallback===false`이면 실패) 잔여 선택자로 1→3→4 재시도. 성공 시 유효 접미면 `{model, thinkingLevel, explicitThinkingLevel:true}`, 유효하지 않으면 경고 `Invalid thinking level "<suffix>" in pattern "<selector>". Using default instead.` [O] `model-resolver.ts:686-731`.
- 동일 점수 후보 선택(`pickPreferredModel`)은 `usageOrder`(모델 사용 순서) 등 선호 컨텍스트 사용 — 세부 **[U]** (`model-resolver.ts:300-390`).
- 결과 `thinkingLevel`은 `resolveThinkingLevelForModel`로 모델 범위에 클램프(명시 접미일 때) [O] `model-resolver.ts:960-969`.

### 6.3 CLI `--model` / `--provider`

`resolveCliModel` [O] `model-resolver.ts:1605-1712`:
- 모델 없음(`getAll()` 비어있음): `No models available. Check your installation or add models to models.json.`
- 알 수 없는 provider: `Unknown provider "<p>". Use --list-models to see available providers/models.`
- 미발견: `Model "<selectorInput>" not found. Use --list-models to see available models.`
- 이미지 전용 모델이면 `IMAGE_ONLY_CHAT_MESSAGE` 오류(문구 **[U]**).
- `--provider`가 주어지면 후보를 해당 provider로 제한하고 `provider/pattern` 정확 해석을 먼저 시도.
- `main.ts`: 해석 오류 시 `--provider`가 없고 `--model`에 `:`가 없으면 확장 로드 후로 해석 지연(`options.modelPattern`), 아니면 빨간 오류 출력 후 `exit(1)` [O] `main.ts:1648-1668`. 성공 시 `settings.overrideModelRoles({default: selector})`, `--thinking`이 없으면 선택자의 thinking 사용 [O].

### 6.4 초기 모델 선택 (`findInitialModel`, 우선순위) [O] `model-resolver.ts:1713-1808`

1. CLI `provider`+`model` → 미발견 시 `Model <p>/<m> not found` 출력 후 `exit(1)`.
2. 스코프 모델(`--models`) 첫 항목(이어하기 중이면 건너뜀); thinking이 `inherit`이면 기본 thinking 사용.
3. 저장된 기본 provider/model → 미발견 시 `fallbackMessage: "Model <p>/<m> not found"`.
4. 사용 가능 모델 중 `defaultModelPerProvider` 순서의 첫 일치(표 **[U]**), 없으면 첫 사용 가능 모델.
5. 없음 → `{model: undefined}`.

---

## 7. 인증 해석

### 7.1 해석 우선순위 (`AuthStorage.getApiKey`, `packages/ai/src/auth-storage.ts:7310-7454`)

1. 런타임 오버라이드(CLI `--api-key`) — `#runtimeOverrides`
2. 설정 오버라이드: models.yml `providers.<name>.apiKey` **리터럴 핀**(env 간접 아님)
3. `apiKeyEnv` 간접 참조인 경우, 저장된 `api_key` 자격증명(로그인으로 저장)이 있으면 그것을 우선, 없으면 4
4. models.yml `apiKeyEnv` 해석값
5. 세션이 선택한 OAuth 자격증명
6. 저장소의 사용 가능한/미해석 `api_key` 행(`!command` 키는 해석 시도)
7. 저장소 OAuth 토큰(자동 갱신)
8. 이전에 쓸 수 없던 명령형 API 키 재시도
9. **환경변수**(`getEnvApiKey(provider)`, §7.2)
10. 폴백 리졸버(models.yml 커스텀 프로바이더 키, 최후 수단)
- 세션 자격증명 선택자 사용 불가 시 오류 `Selected credential for <provider> (<selector>) is unavailable` [O] `auth-storage.ts:7385-7390`; 선택 행 해석 실패 `Selected credential for <provider> (id:<n>) is unavailable` [O] `auth-storage.ts:7477`.
- 저장된 `api_key`의 키가 `!`로 시작하면 `resolveConfigValue`(셸 명령)로 해석 [O] `auth-storage.ts:7189-7200,7540`. 주입되는 리졸버는 `packages/coding-agent/src/config/resolve-config-value.ts` [O] `sdk/session.ts:829,838`.
- 프로젝트 설정의 `auth.credentialPins/PinStoreIdentity/Preferences`는 무시(전역 전용) [O] §4.1.
- 설정 `auth.credentialRankingMode` 기본 `balanced`, `auth.broker.url`/`auth.broker.token` 기본 undefined(브로커 사용 시 `RemoteAuthCredentialStore`) [O] `settings-schema.ts:452-472`, `sdk/session.ts:817-828`. 브로커 초기 스냅샷 `status!==200`이면 `Error("Auth broker returned no initial snapshot")` [O] `sdk/session.ts:822`.

### 7.2 환경변수 표 (`serviceProviderMap`, `packages/ai/src/stream.ts:130-227`) — 값 아닌 이름만

단순(provider → 변수):
`alibaba-token-plan`→`ALIBABA_TOKEN_PLAN_API_KEY`; `google`→`GEMINI_API_KEY`; `groq`→`GROQ_API_KEY`; `cerebras`→`CEREBRAS_API_KEY`; `xai`→`XAI_API_KEY`; `fireworks`→`FIREWORKS_API_KEY`; `firepass`→`FIREPASS_API_KEY`; `fugu`→`FUGU_API_KEY`; `openrouter`→`OPENROUTER_API_KEY`; `kilo`→`KILO_API_KEY`; `vercel-ai-gateway`→`AI_GATEWAY_API_KEY`; `zai`→`ZAI_API_KEY`; `glm-zcode`→`GLM_ZCODE_API_KEY`; `jetbrains-junie`→`JUNIE_API_KEY`; `mistral`→`MISTRAL_API_KEY`; `minimax`→`MINIMAX_API_KEY`; `minimax-code`→`MINIMAX_CODE_API_KEY`; `minimax-code-cn`→`MINIMAX_CODE_CN_API_KEY`; `commandcode-goat`→`CMD_API_KEY`; `opencode-go`/`opencode-zen`→`OPENCODE_API_KEY`; `cursor`→`CURSOR_ACCESS_TOKEN`; `deepseek`→`DEEPSEEK_API_KEY`; `deepinfra`→`DEEPINFRA_API_KEY`; `openai-codex`→`OPENAI_CODEX_OAUTH_TOKEN`; `azure-openai`/`azure-openai-responses`→`AZURE_OPENAI_API_KEY`; `exa`→`EXA_API_KEY`; `jina`→`JINA_API_KEY`; `brave`→`BRAVE_API_KEY`; `perplexity`→`PERPLEXITY_API_KEY`; `tavily`→`TAVILY_API_KEY`; `parallel`→`PARALLEL_API_KEY`; `kagi`→`KAGI_API_KEY`; `gitlab-duo`→`GITLAB_TOKEN`; `synthetic`→`SYNTHETIC_API_KEY`; `cloudflare-ai-gateway`→`CLOUDFLARE_AI_GATEWAY_API_KEY`; `litellm`→`LITELLM_API_KEY`; `moonshot`→`MOONSHOT_API_KEY`; `nvidia`→`NVIDIA_API_KEY`; `nanogpt`→`NANO_GPT_API_KEY`; `lm-studio`→`LM_STUDIO_API_KEY`; `omlx`→`OMLX_API_KEY`; `ollama`→`OLLAMA_API_KEY`; `ollama-cloud`→`OLLAMA_CLOUD_API_KEY`; `llama.cpp`→`LLAMA_CPP_API_KEY`; `qianfan`→`QIANFAN_API_KEY`; `together`→`TOGETHER_API_KEY`; `zenmux`→`ZENMUX_API_KEY`; `opengateway`→`OPENGATEWAY_API_KEY`; `bizrouter`→`BIZROUTER_API_KEY`; `mara`→`MARA_API_KEY`; `venice`→`VENICE_API_KEY`; `vllm`→`VLLM_API_KEY`; `sglang`→`SGLANG_API_KEY`; `xiaomi`→`XIAOMI_API_KEY`.

함수형(우선순위 순서) [O] `stream.ts:132-204`:
- `openai`: `OPENAI_API_KEY`.
- `anthropic`: Foundry 비활성 `ANTHROPIC_OAUTH_TOKEN` → `ANTHROPIC_API_KEY`; Foundry 활성(`CLAUDE_CODE_USE_FOUNDRY`) `ANTHROPIC_FOUNDRY_API_KEY` → `ANTHROPIC_OAUTH_TOKEN` → `ANTHROPIC_API_KEY`.
- `github-copilot`: `COPILOT_GITHUB_TOKEN` → `GH_TOKEN` → `GITHUB_TOKEN`.
- `kiro`: `KIRO_API_KEY`(값이 `ksk_`로 시작하고 제어문자 없을 때) 아니면 `AWS_BEARER_TOKEN_KIRO`.
- `huggingface`: `HUGGINGFACE_HUB_TOKEN` → `HF_TOKEN`.
- `qwen-portal`: `QWEN_OAUTH_TOKEN` → `QWEN_PORTAL_API_KEY`.
- `google-vertex`: `GOOGLE_CLOUD_API_KEY`; 없으면 ADC 파일(`GOOGLE_APPLICATION_CREDENTIALS` 존재 확인, 없으면 `~/.config/gcloud/application_default_credentials.json`) + `GOOGLE_CLOUD_PROJECT`/`GCLOUD_PROJECT` + `GOOGLE_CLOUD_LOCATION`이 모두 있으면 센티널 문자열 `"<authenticated>"`.
- `amazon-bedrock`: `AWS_BEARER_TOKEN_BEDROCK`(유효한 토큰이면 `"<authenticated>"`, 무효면 `undefined`); 아니면 정적 AWS 환경 자격증명 또는 해석 가능한 AWS 프로필이면 `"<authenticated>"`. (ECS/IRSA 미지원 주석.)
- 모든 변수는 `$credentialEnv`로 읽음(프로젝트 `.env` 제외) [O] `stream.ts:253-260`. 엔드포인트 라우팅 변수 `AZURE_OPENAI_RESOURCE_NAME`, `AZURE_OPENAI_DEPLOYMENT_NAME_MAP`, `AZURE_OPENAI_API_VERSION`, `GOOGLE_CLOUD_PROJECT`, `GCLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `CLAUDE_CODE_USE_FOUNDRY`, `*_BASE_URL` [O] `packages/utils/src/env.ts:536-545`.

### 7.3 저장 형식 (`agent.db`, SQLite)

테이블(`SqliteAuthCredentialStore#initializeSchema`) [O] `packages/ai/src/auth-storage.ts:8225-8360`:
```sql
PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
CREATE TABLE auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL);
CREATE TABLE cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);
CREATE TABLE oauth_refresh_leases (credential_id INTEGER PRIMARY KEY, owner TEXT NOT NULL, token_fingerprint TEXT NOT NULL, expires_at INTEGER NOT NULL);
CREATE TABLE auth_credentials (
  id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL,
  data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL,
  revision INTEGER NOT NULL DEFAULT 1,
  created_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER)),
  updated_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER)));
CREATE INDEX idx_auth_provider ON auth_credentials(provider);
CREATE INDEX idx_auth_provider_identity ON auth_credentials(provider, identity_key) WHERE identity_key IS NOT NULL;
```
- `AUTH_SCHEMA_VERSION = 5`; v0→v5 마이그레이션(v0: `disabled` 열 → `disabled_cause='disabled'`; v3→v4 재구성; v4→v5 `revision` 열 추가) [O] `auth-storage.ts:7910,8301-8445`. 스키마 버전이 더 크면 경고만 하고 쓰지 않음 [O].
- 디렉터리 `mkdir -p` 모드 `0o700`, DB 파일 `chmod 0o600` [O] `auth-storage.ts:8225-8235`.
- `data` 직렬화: `api_key` → `{"key":"<value>"}`, `identity_key=null`; `oauth` → `type`을 뺀 나머지 객체 JSON, `identity_key`는 계정/이메일 식별(`account:…`/`email:…`; `openai-codex`·`anthropic`은 email 우선) [O] `auth-storage.ts:7928-7945,8010-8020`.
- OAuth 필드: `{refresh, access, expires, enterpriseUrl?, projectId?, email?, accountId?, profileArn?, organizationId?, organizationName?, mcpBinding?}` [O] `packages/ai/src/utils/oauth/types.ts:1-19`, `auth-storage.ts:120-124`. 브로커로 내보낼 때 `refresh`는 센티널 `"__remote__"` [O] `auth-storage.ts:395`.
- `disabled_cause`는 저장 전 정리: `bearer <x>`→`Bearer [redacted]`, `api_key|token|secret|authorization[=:]값`→`…=[redacted]`, URL 쿼리 제거, 제어문자 공백화, 240자 절단, 빈 문자열이면 `"disabled"` [O] `auth-storage.ts:7968-7980`.
- 조회 SQL: 활성 행만 `WHERE disabled_cause IS NULL ORDER BY id ASC` [O] `auth-storage.ts:8133-8145`.
- OAuth 토큰 위치 = 위 `auth_credentials`(`credential_type='oauth'`) 행. 별도 파일 없음 [O]. OAuth 제공자 ID 목록(`OAuthProvider`) 약 60종 [O] `packages/ai/src/utils/oauth/types.ts:21-80`; 각 제공자 로그인 흐름은 **[U]**.
- 공개 로그인/키 검증 흐름, 갱신 리스 TTL 값은 **[U]**.

---

## 8. 시스템 프롬프트 조립

### 8.1 입력 소스와 조립 순서

`buildSystemPrompt(options)` (`packages/coding-agent/src/system-prompt.ts:~620-884`):
0. `NULL_PROMPT === "true"`면 `{systemPrompt: [], warnings: []}` 즉시 반환 [O].
1. 병렬 준비(마감 `SYSTEM_PROMPT_PREP_TIMEOUT_MS = 5000`, 틱 `100`ms; 타임아웃/실패 단계는 최소 폴백 사용 + 경고 `Warning: system prompt preparation steps timed out after 5000ms (<steps>); using minimal fallback for those steps.`) [O] `system-prompt.ts:140-141,700-770`:
   - `customPrompt`(CLI `--system-prompt`) 해석, `appendSystemPrompt` 해석, `loadSystemPromptFiles`(SYSTEM.md), `loadProjectContextFilesResult`(AGENTS.md 등), `buildWorkspaceTree`.
2. `resolvePromptInput(input)`: 비어있으면 `undefined`; **개행 포함이면 리터럴**; 아니면 `Bun.file(input).text()` 파일로 읽고 실패(`ENOENT`/`ENAMETOOLONG` 제외 시 경고 `Could not read <description> file`) 시 입력 문자열 자체를 리터럴로 사용 [O] `system-prompt.ts:297-312`.
3. append 소스: `--append-system-prompt` 또는 **사용자 `~/.gjc/agent/APPEND_SYSTEM.md`만**(레포 복사본은 사용 안 함; `selectAppendSystemPromptFile`은 `level==="user"` 첫 후보) [O] `main.ts:1571-1597`, `cli/append-system-prompt.ts:7-12`.
4. SYSTEM.md: **사용자 수준 항목만** `systemPromptCustomization`으로 사용; 프로젝트 SYSTEM.md는 신뢰하지 않아 무시 [O] `system-prompt.ts:370-385`.
5. 중복 제거: `dedupePromptSource(systemPromptCustomization, [customPrompt, appendPrompt])` — 다른 소스가 같은 규칙 텍스트를 이미 포함하면 빈 문자열 [O] `system-prompt.ts:67-72,786`. always-apply 규칙도 `dedupeAlwaysApplyRules`.
6. 컨텍스트 파일 완전 동일 내용 중복 제거: 같은 내용이면 **마지막(가장 가까운) 항목 유지** [O] `system-prompt.ts:314-325`.
7. 이스케이프: 모든 메타데이터는 `escapePromptMetadata`, 파일 본문은 `sanitizeEmbeddedPromptContent`(개행 보존 이스케이프)로 태그 위조 방지; 도구 설명은 `escapeInventoryDescription`; 환경값은 `frameWorkstationValue` [O] `system-prompt.ts:74-77,800-850`.
8. 렌더: `customPrompt`가 있으면 `custom-system-prompt.md`, 없으면 `system-prompt.md` 템플릿. `systemPrompt` 배열은 **블록 단위로 분리**되어 제공자 프롬프트 캐시를 위해 연결하지 않음 [O] `system-prompt.ts:870-884`, `sdk/session.ts:949-955`:
   - `systemPrompt[0]` = 렌더된 본 템플릿
   - `systemPrompt[1]` = `project-prompt.md` 렌더 `.trim()` (**customPrompt가 없을 때만**, 비어있지 않으면)
   - 그다음 `pluginAppendices.trim()`(있으면, 가장 낮은 권한, 마지막)
9. 날짜/시간은 정적 접두에 **넣지 않음**: 턴마다 `custom` 메시지 `customType:"volatile-project-context"`로 주입(§8.4) [O] `system-prompt.ts:765-770`.

### 8.2 템플릿 구조 (`packages/coding-agent/src/prompts/system/`)

- `system-prompt.md`(약 270줄): 전체를 `<gajae-code-system-prompt>…</gajae-code-system-prompt>`로 감쌈; 섹션 순서 identity, authority, (`{{#if systemPromptCustomization}}<system-prompt-customization>…`), gjc-runtime/routing, communication, reasoning-language(`reasoningLanguageEnglish`일 때), completion-contract, repo-safety, engineering, tools(policy, inventory, tool-discovery, inputs, redacted-content, lsp, ast-tools, delegation, detached-subagents, images, exploration, tool-priority), workflow, soul [O]. 본문 문구 전체는 원본 파일 참조(재구현 시 그대로 복사 필요).
- `custom-system-prompt.md`(customPrompt 모드) 순서: `{{systemPromptCustomization}}` → `{{customPrompt}}` → `{{appendPrompt}}` → 컨텍스트 파일 `<project>\n## Context\n<instructions>\n<file path="{{path}}">\n{{content}}\n</file>…</instructions>\n</project>` → always-apply 규칙 본문 → 규칙 목록 `Rules are local constraints. You MUST read `rule://<name>` when working in that domain.\n<rules><rule name="…">설명<glob>…</glob></rule></rules>` → `secretsEnabled`면 `<redacted-content>…#GJC1_…#…</redacted-content>` [O] `prompts/system/custom-system-prompt.md:1-60`.
- `project-prompt.md`(기본 모드의 두 번째 블록): `[PROJECT]` / `<workstation>`(`- 라벨: 값` 줄) / `<context>Follow the context files below for all tasks:` + `<file path="…">본문</file>` / `<dir-context>Some directories may have their own rules. Deeper rules override higher ones.\nMUST read before making changes within:` + `- <AGENTS.md 경로>` / always-apply 규칙 / `<rules>` 블록 / `<critical>` 3줄(`Each response MUST advance the task. There is no stopping condition other than completion.` 등) / `{{appendPrompt}}` / `[/PROJECT]` [O] `prompts/system/project-prompt.md`.
- `<workstation>` 라벨(값이 있는 것만, 순서): `OS`(`platform release`), `Distro`(`os.type()`), `Kernel`(`os.version()`), `Arch`, `CPU`(`cpus()[0].model`), `GPU`(캐시된 `getGpuModel`), `Terminal`(`getTerminalName()`) [O] `system-prompt.ts:276-296`.
- `<dir-context>` 목록 = `workspaceTree.agentsMdFiles`를 `Set`→정렬→앞 `AGENTS_MD_LIMIT = 200`개 [O] `system-prompt.ts:746`, `workspace-tree.ts`.

### 8.3 컨텍스트 파일 탐색 규칙

`loadProjectContextFilesResult({cwd, agentDir, profileAuthority})` → `loadCapability(contextFileCapability)` [O] `system-prompt.ts:333-377`.
- `ContextFile = {path, content, level:"user"|"project", depth?, _source}` [O] `capability/context-file.ts`.
- 능력(capability) 내 **프로바이더 우선순위**(숫자 큼=우선): `native` 100 (`builtin.ts:46`), `agents` 70 (`agents.ts:30`), `gemini` 60, `opencode` 55, `github` 30, `agents-md` 10 (`agents-md.ts:188`) [O]. 중복 키(`user` 또는 `project:<max(0,depth??0)>`)에서는 우선순위 높은 프로바이더가 이김 [O] `capability/context-file.ts`(키 규칙).
- 최종 구성: **네이티브 사용자 파일**(`level==="user"` 이면서 `_source.provider==="native"`, 곧 `~/.gjc/agent/AGENTS.md`)이 가장 앞 → 프로젝트 파일을 `depth` **내림차순**(깊이 클수록 cwd에서 멀다; 가까운 것이 뒤) 정렬(`depth ?? -1`) → 내용 동일 중복 제거 [O] `system-prompt.ts:339-377`. 다른 프로바이더의 사용자 홈 파일(`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` 등)은 **제외** [O].
- `native` 프로바이더 `loadContextFiles`: `<userAgentDir>/AGENTS.md`(user) + `findNearestProjectConfigDir`가 찾은 가장 가까운 `<ancestor>/.gjc/AGENTS.md`(project, 해당 조상의 depth) [O] `builtin.ts:1042-1075`, `121-129`. `getAncestorDirs(cwd, stop)`은 cwd에서 위로 depth 0,1,2…로 나열 [O] `discovery/helpers.ts:117`.
- `agents-md` 프로바이더: 독립 `AGENTS.md` 조상 탐색. 상수 `MAX_ANCESTOR_DIRECTORIES = 32`, `MAX_FILE_BYTES = 64 KiB`, `MAX_AGGREGATE_BYTES = 256 KiB`; no-follow 읽기 + 단일 링크 + 신원(dev/ino) 검사; 초과 시 경고 상수(`AGGREGATE_LIMIT_WARNING`, 문구 **[U]**) [O] `discovery/agents-md.ts`.
- 기타: `agents`(`.agent`/`.agents` 의 `AGENTS.md`, 프로젝트 상향 + 사용자 홈), `gemini`(`GEMINI.md`), `github`(`.github/copilot-instructions.md`), `opencode` — 세부 파일 탐색 순서 **[U]**.
- `providedContextFiles`(SDK `contextFiles` 옵션)가 있으면 탐색을 건너뛰고 그대로 사용(경고 `[]`) [O] `system-prompt.ts:722-728`.

### 8.4 턴별 휘발 컨텍스트 (`volatile-project-context`)

`#buildVolatileProjectContextMessage`가 매 턴 `{role:"custom", customType:"volatile-project-context", content, display:false, attribution:"agent", timestamp}` 생성 후 `agent.appendMessage` (최신 보존 복사본과 같으면 생략) [O] `session/agent-session.ts:16320-16367,15088-15092`.
- 템플릿 `volatile-project-context.md`: `<system-reminder>` 안에 (워크스페이스 트리가 있으면 `<workspace-tree>Working directory layout (sorted by mtime, recent first; depth ≤ 3):\n…`) + `Today is {{date}}, the local time is {{localTime}}, and the current working directory is '{{cwd}}'.` + UTC→로컬 변환 안내문 [O] `prompts/system/volatile-project-context.md`.
- 트리는 `VOLATILE_TREE_TTL_MS = 30_000` 이내에는 재스캔하지 않고, 재스캔한 턴에만 포함. 스캔 타임아웃 `5000`ms [O] `agent-session.ts:1978,16330-16355`.
- 날짜/시간 오버라이드 값은 형식 검증(`isValidLocalDateOverride/TimeOverride`) 후에만 사용 [O] `system-prompt.ts:~590-603`.
- MCP 서버 지침 등 신뢰되지 않는 컨텍스트는 별도 메시지로 추가(`#buildUntrustedMcpServerInstructionsMessage`) [O] `agent-session.ts:15093+`.

### 8.5 SDK 진입점

`sdk/session.ts`의 `buildSystemPrompt({tools, skills, contextFiles, cwd, agentDir, profileAuthority, appendPrompt, repeatToolDescriptions})`는 내부 `buildSystemPromptInternal`에 `appendSystemPrompt: appendPrompt`로 위임 [O] `sdk/session.ts:949-968`; 실제 세션 생성 시 호출은 `5146` 근처 [O]. 도구 목록/`toolDiscoveryActive`/`rules` 등 나머지 옵션 연결은 **[U]**.

---

## 9. 우선순위(precedence) 표 (요약)

| 대상 | 우선순위 (앞이 이김) | 근거 |
|---|---|---|
| 설정 값 | 런타임 오버라이드 > 프로젝트(`.gjc/config.yml` > `.gjc/settings.json`) > 전역 `config.yml` > 스키마 기본값 (단, GLOBAL_ONLY/DENIED 키는 프로젝트·오버라이드 무시) | `settings.ts:6910-6945`, `builtin.ts:996-1028` |
| API 키 | `--api-key` > models.yml 리터럴 `apiKey` > (저장 api_key > `apiKeyEnv`) > 세션 OAuth > 저장 api_key/OAuth > 환경변수 > 폴백 리졸버 | `auth-storage.ts:7310-7454` |
| 환경 소스(credential) | 상속 환경 > 라이브 > 에이전트 `.env` > pi env > 홈 `.env` > 홈 셸 rc (프로젝트 `.env` 제외) | `utils/src/env.ts:485-494` |
| 모델(시작) | CLI `--provider/--model` > 스코프 모델 > 저장 기본 > 번들 기본 > 첫 사용 가능 | `model-resolver.ts:1713-1808` |
| 모델(이어하기) | `--model` > 세션 저장 체인(`keepSessionModel`) > 설정 default role | `sdk/session.ts:2316-2470` |
| thinking | `--thinking` > 세션 저장 > role 접미 > `defaultThinkingLevel`(명시 설정) > 모델 기본 > 스키마 기본 `high` | `sdk/session.ts:2487-2535` |
| 컨텍스트 파일 | 프로바이더 우선순위(native 100 > agents 70 > gemini 60 > opencode 55 > github 30 > agents-md 10), 같은 키 내 | `discovery/*.ts` PRIORITY |
| 컨텍스트 렌더 순서 | 사용자 AGENTS.md → 프로젝트(멀리→가까이), 동일 내용은 가까운 것만 | `system-prompt.ts:339-377` |
| 모델 카탈로그 | static < models.dev < cache < dynamic | `model-manager.ts:130-135` |
| 시스템 프롬프트 권한 | 본 템플릿 > (SYSTEM.md 사용자) > customPrompt > append > 컨텍스트 > 플러그인 부록(최저) | `system-prompt.ts:870-884` |

---

## 10. 재구현 우선순위 (must / should / could)

| 항목 | 등급 | 이유 |
|---|---|---|
| 세션 JSONL 헤더 + 엔트리 읽기/쓰기(append, 파손 줄 건너뜀), parentId 트리, `buildSessionContext`(compaction 처리 포함) | must | resume/continue의 핵심 계약 |
| 세션 파일명/디렉터리(`v2-<base32 digest>`) 호환 | must | 기존 세션 열기·공존 |
| 헤더 v5 필드, 엔트리 타입 전체 직렬화 | must | 상호 운용성 |
| `reconcileTrailingToolCalls` 합성 toolResult | must | 재개 시 프로바이더 오류 방지 |
| 설정 4계층 병합 + GLOBAL_ONLY/DENIED 규칙 | must | 보안 경계 |
| `config.yml`/`models.yml` YAML 로딩, strict 스키마 오류 메시지 | must | 사용자 설정 호환 |
| 선택자 파서(`provider/id:thinking`, 쉼표 체인, strict-exact → fuzzy → glob) | must | 모델 선택 호환 |
| `resolveConfigValue`(`!cmd` 10초, env→리터럴) | must | 키 해석 계약 |
| 환경변수 표 + `$credentialEnv` 규칙(프로젝트 `.env` 제외) | must | 보안·호환 |
| 시스템 프롬프트 블록 분리(본문 / project / 부록) + 컨텍스트 파일 순서·중복 제거 | must | 프롬프트 캐시·동작 호환 |
| `agent.db` auth_credentials 스키마 v5 읽기/쓰기 | should | 기존 로그인 재사용 |
| 관리형 스코프 바인딩 파일/락(`acquireExclusiveLockSync`) | should | 다중 프로세스 안전 |
| 원자적 전체 재작성 + 디렉터리 fsync | should | 크래시 내구성 |
| 설정 마이그레이션(settings.json→config.yml, agent.db 행) | should | 레거시 사용자 |
| volatile-project-context 턴 주입 + 30초 트리 TTL | should | 프롬프트 동등성 |
| compat 플래그 전체, discovery 8종 | should | 커스텀 프로바이더 |
| 핫 리로드(파일 감시) | could | 편의 기능 |
| 콜드 스필/`session_cold_ref`/`evictedContent` | could | 대용량 최적화 |
| 서명된 프리셋 레지스트리(Ed25519) | could | 선택 기능 |
| 인증 브로커/게이트웨이(`RemoteAuthCredentialStore`) | could | 별도 서브시스템 |

---

## 11. 미확인 항목 (unknown)

1. `canonicalExistingDirectoryIdentity(cwd)`(네이티브)의 정확한 정규화/신원 알고리즘, `identityDigest` 계산식.
2. 세션 JSONL 자체의 쓰기 락 사용 지점(확인된 락은 스필 빌드 락뿐). `#sharedAppendOnly` 모드의 상세 의미.
3. 콜드 스필(`ColdSpillRef.ref`) 파일의 실제 경로/인코딩, `session_cold_ref`의 사용 규칙, `assertSessionContextWithinBudget`의 한도 수치.
4. v3→v4→v5 마이그레이션 변환 세부, `ThinkingLevel.Inherit`의 문자열 값(`"inherit"`로 추정).
5. `pickPreferredModel`/`usageOrder` 선호 정렬 세부, `defaultModelPerProvider` 표, `IMAGE_ONLY_CHAT_MESSAGE` 문구.
6. `clampThinkingLevelForModel` 알고리즘, 압축(`packages/agent/src/compaction`) 실행 로직(요약 프롬프트·firstKept 선택).
7. `tools.*Bytes` 계열 설정 단위(KB로 추정), `DEFAULT_EDIT_MODE_SETTING`, `DEFAULT_DISABLED_EXTENSIONS` 값, 도구 활성화(`createTools`) 연결.
8. OAuth 각 제공자 로그인 흐름, 토큰 갱신 리스 TTL, 계정 식별 키 정규화 세부, 브로커/게이트웨이 프로토콜.
9. `agents`/`gemini`/`github`/`opencode` 컨텍스트 프로바이더의 정확한 탐색 경로·순서, `AGGREGATE_LIMIT_WARNING` 등 경고 문구.
10. `system-prompt.md` 본문 전체 문구(약 270줄) — 재구현 시 원본 파일을 그대로 자산으로 복사해야 함. 도구 인벤토리 템플릿 헬퍼(`{{#list}}`, `{{#has}}`) 문법 명세.
11. `buildSystemPromptInternal`(sdk/session.ts)에서 `tools/rules/alwaysApplyRules/toolDiscoveryActive/subagent` 옵션을 채우는 호출부.
12. 설정 마이그레이션 마커 파일(`state/settings.json.migrated-keys`, `.strict-invalid`)의 정확한 포맷.
13. `trustedHome` 판별(`resolveTrustedHome`)의 세부 규칙, `DirResolver`의 `rootSubdir` 전체 규칙.
