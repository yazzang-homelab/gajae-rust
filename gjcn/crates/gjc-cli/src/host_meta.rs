//! 세션 호스트의 모델·도구·기록 조회와 제어(`host.rs`의 자식 모듈).
//!
//! 구현한 연산과 원본 근거(0.20.0, `upstream/packages/coding-agent/src`)
//! - 모델: `models.list`·`models.current`(= Q10 `models.list/current`)는 `sdk/models.ts` `projectQ10Models`의 모양으로 낸다.
//!   현재 모델에만 `current:true`가 붙고, 현재 사고 단계가 정해졌을 때만 `currentThinkingLevel`이 붙는다(실측).
//!   `model.cycle`은 `agent-session.ts` `#cycleAvailableModel`(23676)이다: 레지스트리의 모델을 차례로 돌고, 결과는
//!   `{model, thinkingLevel, isScoped:false}`, 세션에는 `model_change(temporary)` → `thinking_level_change` → `configured_model_chain`
//!   → `model_change(default)` 넷을 적는다(`setDefaultModelSelection`, 실측). 후보가 하나뿐이면 `result` 칸 없이 ok다.
//!   `thinking.cycle`은 `cycleThinkingLevel`(23997): `reasoning`이 거짓인 모델은 `{}`, 아니면 `{level}`이고 단계가 바뀔 때만
//!   `thinking_level_change(operatorIntent)`를 적는다. `service_tier.set`은 `setServiceTier`(24115): 같은 값이면 적지 않는다.
//! - 도구: `tools.list`(`getAllToolNames`: 활성 + 숨은 도구), `tools.active.set`(`setActiveTools`: 문자열 아닌 원소는 거르고 배열이
//!   아니면 빈 목록, 늘 `{changed:true}`, 다음 요청의 도구와 시스템 프롬프트를 새로 만든다).
//! - `todo.replace`·`todo.list`: `todo_write` 도구와 같은 단계 목록을 쓴다(`runtime-init.ts` 293).
//! - 세션 수명 8종(`session.new|fork|resume|close|switch|branch|handoff|delete`)은 원본 호스트에서도 브로커 수명 서비스로만 들어가
//!   `operation_prohibited`로 거절된다(`control/dispatch.ts` 검사 차례: 알 수 없는 연산 → 수명 금지 → 객체 검사). 같은 응답을 낸다.
//! - 기록: `transcript.list`(Q01, `agent-session.ts` `getTranscript` 15464)·`transcript.body`(Q02)·`session.checkpoint`(Q30)·
//!   `session.branch_candidates`(Q16, `SessionManager.getTree`). 큰 응답은 원본처럼 256 KiB 쪽으로 나누고 HMAC-SHA256으로 서명한
//!   커서(`query/cursor.ts`)를 낸다. 커서는 15분 뒤에 만료되고 한 번 쓰면 풀린다.
//! - `resource.body`(Q23)·`artifact.read`(Q24)·`diff.list_hunks`·`diff.read_hunk`(원본도 `diff.list_files`와 같은 응답이다, 실측)·
//!   `runtime.capabilities`·`config.list/get`·`extensions.list`·`workflow.gates.list`.
//!
//! 이 호스트와 다른 점(미구현은 원본의 "설치되지 않음" 응답을 그대로 둔다)
//! - `providers.list/active`(Q29)는 `getActiveProviders`의 정적 근사다: 쓸 수 있는 모델이 있는 공급자(끈 공급자 제외, 자격 확인은 `ModelRegistry::has_auth`).
//!   원본이 `models.db` 캐시의 디스커버리 모델까지 세는 것(llama.cpp·omlx 등)은 따르지 않는다.
//! - 모델 목록은 `models.yml`의 모델뿐이다. 원본은 번들 카탈로그(4800여 개)와 자동 디스커버리 모델을 더한다.
//! - `skill.list/state`(Q11)는 시작 때 한 번 찾은 세션 스킬 `{name, description}`이다(`getSkillState`, 원본 TUI·브로커 호스트 모두 설치).
//!   `models.profiles.list`(Q27)는 내장 63종 표(`data/model-profiles.json`)와 `models.yml`의 `profiles`다(`host_profiles.rs`). 원본이 네트워크로 받아
//!   서명을 확인해 더하는 모델 프리셋 레지스트리(`config/model-preset-registry.ts`)의 프로필은 없다.
//! - 호스트 형태: `--host-form broker`(ACP가 띄우는 자식)는 원본 브로커가 띄우는 헤드리스 호스트처럼 `session.progress`(Q32, `progress.rs`)를 설치하고
//!   `runtime.capabilities`의 `primaryControlSurface`가 `sdk`다. 기본(`--mode host`)은 TUI 호스트처럼 `session.progress`가 설치되지 않는다
//!   (원본 `getProjectProgress`는 `modes/runtime-init.ts` 206의 헤드리스 경로에만 있다).
//! - `config.patch`(`host_config.rs`)·`extension.set_enabled`·`runtime.reload`는 원본 `session-runtime.ts` `patchConfig`·`runtime-init.ts` 433·`session.reload()`를 따른다.
//!   `config.patch`는 스키마 검증(`data/settings-schema.json`) 뒤 전역 `config.yml`에 쓰고 `config.list/get`이 얹은 값을 덮어 낸다. 실행 중인 세션의 설정 값
//!   (압축·재시도 따위 라이브 설정)에는 반영하지 않는다(원본의 `settings.set`은 라이브 설정을 바로 바꾼다). `runtime.reload`는 응답 없이 연결을 모두 끊고
//!   새 endpoint(포트·토큰)·새 세대로 호스트를 다시 연다(스킬을 다시 찾는다; 원본은 같은 세션 파일로 `switchSession`해 SDK 호스트 확장이 런타임을 다시 세운다).
//! - `model.profile.set`: 세션 범위 프로필 선택(`host_profiles::pick`의 자격 사전 점검 + `RuntimeOp::SetProfile`). 영구 설정 `modelProfile.default`·역할 배정(`modelRoles`·`task.agentModelOverrides`)은 쓰지 않는다 — 이식본의 task 자식은 역할별 모델을 풀지 않아 읽는 곳이 없다.
//! - `bash.execute`·`bash.abort`는 `host_bash.rs`가 처리해 `runtime.capabilities`에 그대로 실린다. `tools.list`와 도구 찾기는 이 구현이 가진 도구(활성 12종 + `ask`·`todo_write`)만 본다: 원본 숨은 도구(task·ssh·bisect·recipe·
//!   telegram_send·monitor·browser·python·debug…)는 이식되지 않았다.
//! - `session.checkpoint`로 받은 토큰의 스냅샷은 읽을 때의 기록이 아니라 지금의 기록이다(커서는 처음의 스냅샷을 쥐고 있다).

use std::borrow::Borrow;
use super::*;
use sha2::{Digest, Sha256};

/// 커서 소비 실패: (오류 코드, 처음부터 다시 조회해야 하는가, 문구).
type CursorError = (&'static str, bool, String);

/// 원본 `TARGET_PAGE_BYTES`·`RESPONSE_CEILING_BYTES`·`CURSOR_TTL_MS`.
const TARGET_PAGE_BYTES: usize = 256 * 1024;
const RESPONSE_CEILING_BYTES: usize = 1024 * 1024;
const CURSOR_TTL_MS: u64 = 15 * 60 * 1000;
const MAX_CURSORS_PER_CONNECTION: usize = 32;
const MAX_CURSORS_PER_SESSION: usize = 128;
const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
const LIFECYCLE: [&str; 8] = ["session.new", "session.fork", "session.resume", "session.close", "session.switch", "session.branch", "session.handoff", "session.delete"];

/// 이 모듈이 맡는 제어.
pub(super) const CONTROLS: &[&str] = &[
    "session.new", "session.fork", "session.resume", "session.close", "session.switch", "session.branch", "session.handoff", "session.delete",
    "model.cycle", "thinking.cycle", "service_tier.set", "tools.active.set", "todo.replace", "retry.last", "config.patch", "extension.set_enabled", "runtime.reload",
];

/// 이 모듈이 맡는 조회 번호.
const QUERIES: &[&str] = &["Q01", "Q02", "Q04", "Q05", "Q06", "Q07", "Q08", "Q10", "Q11", "Q12", "Q13", "Q16", "Q18", "Q19", "Q20", "Q22", "Q23", "Q24", "Q27", "Q29", "Q30"];
/// 브로커가 띄운 헤드리스 호스트에만 설치되는 조회(원본 `runtime-init.ts` 206의 `getProjectProgress`는 헤드리스 경로에만 있다).
const BROKER_QUERIES: &[&str] = &["Q32"];

/// 원본 `QueryHandlers.dispatch`의 조회 이름 → `Q##` 번호(`models.list`·`models.current`는 Q10, Q01–Q56 전체 지원).
pub(super) fn query_id(name: &str) -> Option<String> {
    if name == "models.list" || name == "models.current" {
        return Some("Q10".into());
    }
    if let Some(op) = gjc_sdk::protocol::find_operation(gjc_sdk::protocol::OperationKind::Query, name) {
        return Some(op.id.to_string());
    }
    if name.starts_with('Q') {
        return Some(name.to_string());
    }
    None
}

/// 원본 연산 표(`protocol/operation-registry.ts` `queries`·`queryAliases`)에 있는 조회 이름인가. ACP 어댑터가 모르는 이름을 `unknown_operation`으로 거절하는 데 쓴다.
pub(crate) fn is_sdk_query(name: &str) -> bool {
    matches!(name, "models.list" | "models.current" | "turn.prompt_status" | "skill.invoke_status")
        || gjc_sdk::protocol::find_operation(gjc_sdk::protocol::OperationKind::Query, name).is_some()
}

/// 이 모듈이 처리하는 조회인가. `broker`는 브로커가 띄운 호스트(`--host-form broker`)인가.
pub(super) fn owns_query(name: &str, broker: bool) -> bool {
    query_id(name).is_some_and(|q| QUERIES.contains(&q.as_str()) || (broker && BROKER_QUERIES.contains(&q.as_str())))
}

/// 원본 `runtime.capabilities`의 기본 제어 연산(C01..C60, 47종).
/// 워크플로 게이트 저장소가 있는 브로커 호스트는 `ask.answer` 뒤에 `workflow.gate_answer`·`workflow.plan_approve`를 더한다.
const CAPABILITY_CONTROLS: [&str; 47] = [
    "turn.prompt", "turn.steer", "turn.follow_up", "turn.abort", "turn.abort_and_prompt", "ask.answer", "skill.invoke", "mode.plan.set",
    "mode.goal.operate", "todo.replace", "model.set", "model.cycle", "thinking.set", "thinking.cycle", "permission_mode.set",
    "queue.steering_mode.set", "queue.follow_up_mode.set", "queue.tool_interrupt_policy.set", "compaction.run", "compaction.auto.set",
    "retry.auto.set", "retry.abort", "bash.execute", "bash.abort", "session.rename", "session.export_html", "config.patch", "runtime.reload",
    "service_tier.set", "tools.active.set", "queue.message.remove", "queue.message.move", "queue.message.update", "extension.set_enabled",
    "context.clear", "session.cwd.move", "retry.last", "retry.now", "bash.background", "model.profile.set", "turn.image.begin",
    "turn.image.append", "turn.image.finish", "turn.image.discard", "permission.channel.set", "permission.respond", "btw.ask",
];

/// Wave 2 확장 일반(비보안-로컬) 제어 연산(C61..C83, `mcp.*`는 `mcp_manager_bound`일 때만 게시).
const WAVE2_CAPABILITY_CONTROLS: &[&str] = &[
    "model.role.set",
    "model.select",
    "model.profile.select",
    "config.write",
    "operator.execute",
    "operator.cancel",
    "activity.cancel",
    "activity.pause",
    "activity.resume",
    "activity.delete",
    "activity.acknowledge",
    "mcp.suspend",
    "mcp.resume",
    "mcp.reconnect",
    "btw.open",
    "btw.submit",
    "btw.cancel",
    "btw.close",
];

/// 원본 `runtime.capabilities`의 기본 조회 연산(Q01..Q34, 32종).
/// 브로커 호스트는 `turn.steer_status` 뒤에 `session.progress`를 더한다.
const CAPABILITY_QUERIES: [&str; 32] = [
    "transcript.list", "transcript.body", "context.get", "goal.list/get", "todo.list", "diff.list_files", "diff.list_hunks", "diff.read_hunk",
    "usage.get", "models.list/current", "skill.list/state", "workflow.gates.list", "config.list/get", "session.metadata", "session.stats",
    "session.branch_candidates", "session.last_assistant", "runtime.capabilities", "auth.providers", "tools.list", "queue.messages.list",
    "extensions.list", "resource.body", "artifact.read", "runtime.jobs.list", "turn.result", "models.profiles.list", "providers.list/active",
    "session.checkpoint", "turn.steer_status", "permission.requests.list", "ask.requests.list",
];

/// Wave 2 확장 일반(비보안-로컬) 조회 연산(Q35..Q49, `mcp.snapshot`은 `mcp_manager_bound`일 때만 게시).
const WAVE2_CAPABILITY_QUERIES: &[&str] = &[
    "model.roles.get",
    "operator.read",
    "activity.snapshot",
    "activity.detail",
    "mcp.snapshot",
    "composer.catalog",
    "composer.complete",
    "session.info",
    "btw.read",
    "diff.scopes",
    "diff.summary",
    "diff.file",
];

/// 발급해 둔 커서: 쥔 연결, 만료 시각, 처음의 스냅샷.
pub(super) struct ActiveCursor {
    conn: String,
    expires: u64,
    snapshot: Arc<Vec<Value>>,
    /// 이 커서가 붙든 디스크 스냅샷 판(자원, 판 번호). 커서가 풀리면 핀도 푼다.
    pin: Option<(String, String)>,
}

/// 호스트가 이 모듈에 맡기는 상태.
#[derive(Default)]
pub(super) struct Meta {
    pub toolset: Option<Arc<crate::toolset::ToolSet>>,
    pub todo: Option<Arc<gjc_tools::TodoWriteTool>>,
    /// endpoint 토큰(커서 서명 열쇠).
    pub token: String,
    /// 세션 엔트리 거울(`SessionManager::set_mirror`).
    pub entries: Arc<Mutex<Vec<Arc<Value>>>>,
    pub artifacts_dir: Option<PathBuf>,
    /// 브로커가 띄운 헤드리스 호스트인가(`--host-form broker`). 조회 면과 `runtime.capabilities`가 TUI 호스트와 다르다.
    pub broker: bool,
    /// 세션이 쥔 스킬(원본 `session.skills`, `skill.list/state`·`skill.invoke`).
    pub skills: Vec<gjc_tools::skill::discovery::LoadedSkill>,
    /// 지금 모델(`provider`, `id`).
    pub model: Option<(String, String)>,
    /// 정해진 사고 단계. `None`이면 원본의 `#thinkingLevel`이 `undefined`다.
    pub thinking: Option<String>,
    /// 서비스 단계: `None`은 원본의 `undefined`(아직 정한 적 없음), `Some(Null)`은 `null`.
    pub service_tier: Option<Value>,
    /// 지금 질의를 보낸 연결(커서의 주인).
    pub conn: String,
    /// 도는 실행이 쉴 때까지 미룬 순서 있는 제어(연결, 요청 id, 프레임). 원본 `dispatch`의 세션별 직렬 사슬(`serialize`)이
    /// 실행 중에는 모델 선택 같은 변이(`withSdkControlMutation`은 `waitForIdle`)에서 막혀, 뒤의 순서 있는 제어도 같이 기다린다.
    pub deferred: Vec<(String, String, Map<String, Value>)>,
    /// 전역 설정 파일을 쓰는 경로(`config.patch`·`extension.set_enabled`).
    pub paths: Option<Paths>,
    /// `config.patch`가 이 세션에 얹은 값(원본 `configOverrides`): `config.list/get`이 항목 위에 덮어 낸다.
    pub overrides: Map<String, Value>,
    /// `config.patch`를 받아들인 횟수(원본 `configRevision`).
    pub config_revision: u64,
    /// `runtime.reload`를 받았다: 실행기가 쉬는 곳에서 호스트 런타임을 다시 세운다(`State::restart`).
    pub reload: bool,
    /// 브로커가 보낸 `session.close`(닫기 권한 일치)를 받았다: 실행기가 응답을 보낸 뒤 호스트를 끝낸다(원본 `afterControlResponse`의 `ctx.shutdown()`).
    pub close_requested: bool,
    /// 이 호스트의 닫기 권한(`GJC_LIFECYCLE_REQUEST_ID` 또는 owner 런타임 닫기 표지).
    pub close_capability: Option<String>,
    /// 이 호스트의 수정 권한(`GJC_LIFECYCLE_REQUEST_ID`; 브로커 수명 호스트 전용).
    pub revise_capability: Option<String>,
    /// 운영자 terminal abort가 내밀어야 하는 표지(원본 `EXPECTED_BROKER_RUNTIME_ABORT_CAPABILITY || publishedRuntimeAbortCapability()`).
    pub abort_capability: Option<String>,
    /// `turn.abort` terminal의 멱등 키 장부(키 → (입력 지문, 결과; 도는 중이면 `None`)). `host_abort.rs`.
    pub(super) abort_keys: HashMap<String, (String, Option<Value>)>,
    /// 운영자 terminal abort 공지 중복 방지 창(`4096 + 256` 키).
    pub(super) abort_attributions: HashSet<String>,
    pub(super) abort_attribution_order: VecDeque<String>,
    /// `mcp_tool_selection`을 이 호스트가 이미 적기로 했는가(세션 거울이 따라오기 전의 중복 방지).
    pub mcp_selection_written: bool,
    /// 세션에 MCP 관리자가 바인딩되어 있는가(원본 `bound?.mcpManager !== undefined`, `session-client-controls.ts:78`).
    pub mcp_manager_bound: bool,
    pub(super) cursors: HashMap<String, ActiveCursor>,
    /// 조회 판의 디스크 스냅샷(`host_snapshots.rs`).
    pub(super) snaps: super::snapshots::Snapshots,
    /// 도는 사용자 bash 명령의 장부(`host_bash.rs`).
    pub(super) bash: super::bash::BashHost,
}

/// JS `localeCompare`에 가까운 키 정렬: 대소문자를 무시하고 비교하고, 같으면 소문자가 먼저다.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

/// 원본 `canonicalise`: 객체 키를 정렬한다.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| locale_cmp(a, b));
            Value::Object(keys.into_iter().map(|k| (k.clone(), canonical(&map[k]))).collect())
        }
        other => other.clone(),
    }
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn mac_of(envelope: &Value, token: &str) -> String {
    hmac_sha256_hex(token.as_bytes(), serde_json::to_string(&canonical(envelope)).unwrap_or_default().as_bytes())
}

/// 서명을 확인하고 봉투를 꺼낸다(원본 `verifyCursor`).
fn verify(cursor: &str, token: &str) -> Option<Value> {
    let signed: Value = serde_json::from_str(cursor).ok()?;
    let envelope = signed.get("envelope")?;
    let mac = signed.get("mac")?.as_str()?;
    if mac != mac_of(envelope, token) {
        return None;
    }
    (envelope.get("cursorVersion") == Some(&json!(1)) && envelope.get("protocolMajor") == Some(&json!(3))).then(|| envelope.clone())
}

fn failure(id: &str, code: &str, restart: bool, message: &str) -> Value {
    let mut error = object(json!({"code": code, "message": message}));
    if restart {
        error.insert("restartQuery".into(), json!(true));
    }
    json!({"type": "query_response", "id": id, "ok": false, "error": error})
}

/// 모델 하나를 원본 `Model` 객체처럼 적는다(비밀이 실릴 수 있는 `headers`는 뺀다).
fn model_json(m: &gjc_core::Model) -> Value {
    let mut out = object(json!({"id": m.id, "name": m.name, "api": m.api.as_str(), "provider": m.provider, "baseUrl": m.base_url, "reasoning": m.reasoning}));
    if let Some(t) = &m.thinking {
        let mut thinking = Map::new();
        if let Some(mode) = &t.mode {
            thinking.insert("mode".into(), json!(mode));
        }
        let canon: Vec<&str> = EFFORTS.iter().copied().filter(|e| t.levels.iter().any(|l| l == e)).collect();
        if let (Some(lo), Some(hi)) = (canon.first(), canon.last()) {
            thinking.insert("minLevel".into(), json!(lo));
            thinking.insert("maxLevel".into(), json!(hi));
        }
        if let Some(d) = &t.default_level {
            thinking.insert("defaultLevel".into(), json!(d));
        }
        out.insert("thinking".into(), Value::Object(thinking));
    }
    out.insert("input".into(), json!(m.input));
    let c = &m.cost;
    out.insert("cost".into(), json!({"input": js_number(c.input), "output": js_number(c.output), "cacheRead": js_number(c.cache_read), "cacheWrite": js_number(c.cache_write)}));
    out.insert("contextWindow".into(), json!(m.context_window));
    out.insert("maxTokens".into(), json!(m.max_tokens));
    if m.max_tokens_configured {
        out.insert("maxTokensSource".into(), json!("configured"));
    }
    if m.compat.as_object().is_some_and(|o| !o.is_empty()) {
        out.insert("compat".into(), m.compat.clone());
    }
    Value::Object(out)
}

/// 이 모델이 받는 사고 단계(원본 `getSupportedEfforts`): 제어를 받지 않는 모델은 비어 있다. 메타데이터가 틀렸으면 오류 사유.
pub(crate) fn supported_efforts(m: &gjc_core::Model) -> Result<Vec<&'static str>, &'static str> {
    if !gjc_ai::accepts_thinking_level(m) {
        return Ok(Vec::new());
    }
    let t = m.thinking.as_ref().ok_or("missing_thinking")?;
    if t.mode.is_none() {
        return Err("unknown_mode");
    }
    let levels: Vec<&'static str> = EFFORTS.iter().copied().filter(|e| t.levels.iter().any(|l| l == e)).collect();
    if levels.is_empty() { Err("unknown_min_level") } else { Ok(levels) }
}

/// 원본 `resolveThinkingLevelForModel`: 제어를 받지 않는 모델은 `off`만 남고, 받는 모델은 지원하는 단계로 맞춘다.
pub(crate) fn resolve_thinking(model: Option<&gjc_core::Model>, level: &str) -> Option<String> {
    if level == "off" {
        return Some("off".into());
    }
    let model = model?;
    let supported = supported_efforts(model).ok()?;
    if supported.is_empty() || level == "inherit" {
        return None;
    }
    if supported.contains(&level) {
        return Some(level.into());
    }
    let wanted = EFFORTS.iter().position(|e| *e == level)?;
    // 가장 가까운 아래 단계, 없으면 가장 낮은 지원 단계.
    let below = supported.iter().rev().find(|s| EFFORTS.iter().position(|e| e == *s).is_some_and(|p| p <= wanted));
    Some(below.or(supported.first())?.to_string())
}

/// JS `String.prototype.slice(0, 500)`(UTF-16 단위)에 맞춘 앞부분.
fn slice_utf16(text: &str, units: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for ch in text.chars() {
        used += ch.len_utf16();
        if used > units {
            break;
        }
        out.push(ch);
    }
    out
}

/// 원본 `AgentSession.getTranscript`: 메시지 엔트리마다 하나.
fn transcript_entries<V: Borrow<Value>>(entries: &[V]) -> Vec<Value> {
    entries
        .iter()
        .map(Borrow::borrow)
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|e| {
            let message = e.get("message")?;
            let role = message.get("role").and_then(Value::as_str).unwrap_or("unknown");
            let content: Option<Vec<Value>> = message.get("content").and_then(Value::as_array).map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| match part.get("type").and_then(Value::as_str)? {
                        "text" => Some(json!({"type": "text", "text": part.get("text")?.as_str()?})),
                        "thinking" => Some(json!({"type": "thinking", "thinking": part.get("thinking")?.as_str()?})),
                        "toolCall" => Some(json!({"type": "toolCall", "id": part.get("id")?.as_str()?, "name": part.get("name")?.as_str()?, "arguments": part.get("arguments").cloned().unwrap_or_else(|| json!({}))})),
                        _ => None,
                    })
                    .collect()
            });
            let body = match (message.get("content"), &content) {
                (Some(Value::String(text)), _) => text.clone(),
                (_, Some(blocks)) => blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            };
            let mut item = object(json!({"id": e.get("id")?, "role": role, "textSummary": slice_utf16(&body, 500), "ts": e.get("timestamp")?, "body": body}));
            if role == "assistant"
                && let Some(reason) = message.get("stopReason")
            {
                item.insert("stopReason".into(), reason.clone());
            }
            if let Some(blocks) = content {
                item.insert("content".into(), Value::Array(blocks));
            }
            for key in ["toolCallId", "toolName"] {
                if let Some(v) = message.get(key).filter(|v| v.is_string()) {
                    item.insert(key.into(), v.clone());
                }
            }
            if let Some(v) = message.get("isError").filter(|v| v.is_boolean()) {
                item.insert("isError".into(), v.clone());
            }
            Some(Value::Object(item))
        })
        .collect()
}

/// 원본 `SessionManager.getTree`: 엔트리를 부모 아래로 모은 나무(자식은 시각순).
fn session_tree<V: Borrow<Value>>(entries: &[V]) -> Vec<Value> {
    let entries: Vec<&Value> = entries.iter().map(Borrow::borrow).collect();
    let index: HashMap<&str, usize> = entries.iter().enumerate().filter_map(|(i, e)| Some((e.get("id")?.as_str()?, i))).collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    let mut roots = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        match entry.get("parentId").and_then(Value::as_str).and_then(|p| index.get(p)) {
            Some(&parent) if parent != i => children[parent].push(i),
            _ => roots.push(i),
        }
    }
    let stamp = |i: &usize| entries[*i].get("timestamp").and_then(Value::as_str).map(str::to_string).unwrap_or_default();
    for list in children.iter_mut().chain(std::iter::once(&mut roots)) {
        list.sort_by_key(stamp);
    }
    // 부모가 앞에 있으므로 뒤에서부터 만들면 자식이 먼저 만들어져 있다.
    let mut built: Vec<Option<Value>> = vec![None; entries.len()];
    for i in (0..entries.len()).rev() {
        let kids: Vec<Value> = children[i].iter().filter_map(|c| built[*c].take()).collect();
        built[i] = Some(json!({"entry": entries[i], "children": kids}));
    }
    roots.into_iter().filter_map(|r| built[r].take()).collect()
}

/// UTF-8 경계에 맞춘 본문 조각(원본 `readTranscriptBodyRange`): 시작이 글자 중간이면 건너뛰고, 끝은 경계로 물린다.
fn body_range(body: &str, offset: usize) -> (String, usize, bool) {
    let bytes = body.as_bytes();
    let mut start = offset.min(bytes.len());
    while start < bytes.len() && !body.is_char_boundary(start) {
        start += 1;
    }
    let mut end = (start + TARGET_PAGE_BYTES).min(bytes.len());
    while end > start && !body.is_char_boundary(end) {
        end -= 1;
    }
    (body[start..end].to_string(), start, end >= bytes.len())
}

fn last_id(items: &[Value]) -> Option<String> {
    items.last().map(|v| v.get("id").map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| i.to_string())).unwrap_or_default())
}

impl Meta {
    fn sweep(&mut self) {
        let now = now_ms();
        let expired: Vec<String> = self.cursors.iter().filter(|(_, c)| c.expires <= now).map(|(k, _)| k.clone()).collect();
        for cursor in expired {
            self.forget(&cursor);
        }
    }

    /// 커서를 풀고 붙든 판의 핀도 푼다(원본 `release`의 `unpin`).
    pub(super) fn forget(&mut self, cursor: &str) {
        if let Some(gone) = self.cursors.remove(cursor)
            && let Some((resource, revision)) = gone.pin
        {
            self.snaps.unpin(&resource, "default", &revision);
        }
    }

    /// 커서를 서명해 내준다(원본 `CursorRegistry.grant`). 한도를 넘으면 `snapshot_capacity_exceeded`.
    fn grant(&mut self, conn: &str, mut envelope: Map<String, Value>, snapshot: Arc<Vec<Value>>) -> Result<String, &'static str> {
        self.sweep();
        if self.cursors.len() >= MAX_CURSORS_PER_SESSION || self.cursors.values().filter(|c| c.conn == conn).count() >= MAX_CURSORS_PER_CONNECTION {
            return Err("snapshot_capacity_exceeded");
        }
        let issued = now_ms();
        envelope.insert("issuedAt".into(), json!(issued));
        envelope.insert("expiresAt".into(), json!(issued + CURSOR_TTL_MS));
        let envelope = Value::Object(envelope);
        let cursor = json!({"envelope": envelope, "mac": mac_of(&envelope, &self.token)}).to_string();
        let pin = envelope.get("resource").and_then(Value::as_str).zip(envelope.get("revision").and_then(Value::as_str)).map(|(r, v)| (r.to_string(), v.to_string()));
        if let Some((resource, revision)) = &pin {
            self.snaps.pin(resource, "default", revision);
        }
        self.cursors.insert(cursor.clone(), ActiveCursor { conn: conn.to_string(), expires: issued + CURSOR_TTL_MS, snapshot, pin });
        Ok(cursor)
    }

    /// 원본 `CursorRegistry.consume`: 서명 → 소유·만료 → 맞는 조회인가. 한 번 쓰면 풀린다.
    fn consume(&mut self, cursor: &str, conn: &str, session_id: &str, resource: Option<&str>) -> Result<(Value, Arc<Vec<Value>>), CursorError> {
        let Some(envelope) = verify(cursor, &self.token) else { return Err(("invalid_cursor", false, "invalid_cursor".into())) };
        let now = now_ms();
        let live = self.cursors.get(cursor).filter(|c| c.conn == conn && c.expires > now && envelope.get("expiresAt").and_then(Value::as_u64).is_none_or(|e| e > now));
        let Some(live) = live else {
            self.forget(cursor);
            return Err(("cursor_expired", true, "cursor_expired".into()));
        };
        let snapshot = live.snapshot.clone();
        let matches = envelope.get("sessionId").and_then(Value::as_str) == Some(session_id)
            && resource.is_none_or(|r| envelope.get("resource").and_then(Value::as_str) == Some(r))
            && envelope.get("direction") == Some(&json!("forward"))
            && envelope.get("pageShape") == Some(&json!({"targetBytes": TARGET_PAGE_BYTES}));
        if !matches {
            return Err(("invalid_input", false, "cursor does not match query".into()));
        }
        self.forget(cursor);
        Ok((envelope, snapshot))
    }
}

/// 원본 `selectorFor`: 입력의 선택 칸을 문자열로 모은다.
fn selector_for(query_id: &str, input: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut selector = object(json!({"queryId": query_id}));
    for key in ["entryId", "field", "fileId", "hunkId", "resourceKind", "resourceId", "itemId", "kind", "clientRef", "commandId", "turnId"] {
        if let Some(v) = input.and_then(|i| i.get(key)) {
            selector.insert(key.into(), json!(js_string(Some(v))));
        }
    }
    selector
}

impl State {
    /// 모델 하나를 질의 행(Q10 DTO)으로.
    /// models.yml 모델은 thinking 메타데이터가 틀리면 오류로 두고, 번들 카탈로그 항목은 원본이 `enrichModelThinking`으로 다시 계산하는 값을
    /// 이 재구현이 계산하지 않으므로 틀린 항목을 추론 없는 행으로 낮춘다(조회 전체가 실패하지 않게).
    fn model_row_or_plain(&self, lm: &gjc_session::ListedModel) -> Result<Value, String> {
        match self.model_row(lm) {
            Err(_) if !self.registry.is_configured(&lm.provider, &lm.id) => {
                let plain = gjc_session::ListedModel { reasoning: false, thinking: None, model: lm.model.clone().map(|mut m| { m.reasoning = false; m }), ..lm.clone() };
                self.model_row(&plain)
            }
            other => other,
        }
    }

    fn model_row(&self, lm: &gjc_session::ListedModel) -> Result<Value, String> {
        let current = self.meta.model.as_ref().is_some_and(|(p, i)| *p == lm.provider && *i == lm.id);
        // 전송 API가 3종 밖인 항목(bedrock·google 등)은 원본 `modelSupportsReasoningControl`의 마지막 갈래(`reasoning` 그대로)를 따른다.
        let reasoning = lm.model.as_ref().map_or(lm.reasoning, gjc_ai::supports_reasoning_control);
        let thinking = if reasoning {
            let invalid = |reason: &str| format!("Invalid thinking metadata for {}/{}: {reason}", lm.provider, lm.id);
            let t = lm.thinking.as_ref().ok_or_else(|| invalid("missing_thinking"))?;
            let supported = match &lm.model {
                Some(m) => supported_efforts(m).map_err(invalid)?,
                None => {
                    if t.mode.is_none() {
                        return Err(invalid("unknown_mode"));
                    }
                    let levels: Vec<&'static str> = EFFORTS.iter().copied().filter(|e| t.levels.iter().any(|l| l == e)).collect();
                    if levels.is_empty() {
                        return Err(invalid("unknown_min_level"));
                    }
                    levels
                }
            };
            let mut out = object(json!({"validLevels": std::iter::once("off").chain(supported.iter().copied()).collect::<Vec<_>>()}));
            out.insert("minLevel".into(), json!(supported[0]));
            out.insert("maxLevel".into(), json!(supported[supported.len() - 1]));
            out.insert("mode".into(), json!(t.mode));
            if let Some(d) = &t.default_level {
                out.insert("defaultLevel".into(), json!(d));
            }
            if lm.explicit_levels {
                out.insert("levels".into(), json!(t.levels));
            }
            Value::Object(out)
        } else {
            json!({"validLevels": ["off"]})
        };
        let mut row = object(json!({
            "provider": lm.provider, "id": lm.id, "name": lm.name, "contextWindow": lm.context_window, "maxTokens": lm.max_tokens,
            "reasoning": reasoning, "thinking": thinking, "current": current,
        }));
        if current && let Some(level) = &self.meta.thinking {
            row.insert("currentThinkingLevel".into(), json!(if reasoning { level.as_str() } else { "off" }));
        }
        Ok(Value::Object(row))
    }

    pub(super) fn current_model(&self) -> Option<&gjc_core::Model> {
        let (provider, id) = self.meta.model.as_ref()?;
        self.registry.find(provider, id)
    }

    /// 조회의 판 번호: 내용이 바뀔 때만 오른다(`page()`와 같은 계수).
    fn revision_of(&mut self, resource: &'static str, items: &[Value]) -> String {
        let value = Value::Array(items.to_vec());
        self.meta.snaps.create(resource, "default", super::snapshots::payload_of(resource, &value));
        let entry = self.revisions.entry(resource).or_insert((0, Value::Null));
        if entry.1 != value {
            entry.0 += 1;
            entry.1 = value;
        }
        entry.0.to_string()
    }

    /// 목록 조회의 앞 검사(원본 `dispatch` 252–270): 빈 커서 → `checkpointToken`(Q01·Q30만) → 커서와 동시 사용.
    fn query_prelude(&self, id: &str, frame: &Map<String, Value>, q: &str) -> Option<Value> {
        let cursor = frame.get("cursor");
        if cursor.and_then(Value::as_str) == Some("") {
            return Some(failure(id, "invalid_input", false, "cursor must be a non-empty string"));
        }
        let token = frame.get("input").and_then(Value::as_object).and_then(|i| i.get("checkpointToken"))?;
        if token.as_str().is_none_or(|t| t.trim().is_empty()) {
            return Some(failure(id, "invalid_input", false, "checkpointToken must be a non-empty string"));
        }
        if q != "Q01" && q != "Q30" {
            return Some(failure(id, "invalid_input", false, "checkpointToken is only supported on transcript.list and session.checkpoint"));
        }
        cursor.is_some().then(|| failure(id, "invalid_input", false, "checkpointToken and cursor are mutually exclusive"))
    }

    /// 조회 하나를 처리한다(원본 `QueryHandlers`의 `#pageSource`·`#checkpoint`·`#transcriptBody`·`#resourceBody`·`#artifact`).
    pub(super) fn meta_query(&mut self, id: &str, frame: &Map<String, Value>, name: &str) -> Value {
        let q = query_id(name).unwrap_or_default();
        if let Some(rejected) = self.query_prelude(id, frame, &q) {
            return rejected;
        }
        match q.as_str() {
            "Q02" => self.transcript_body(id, frame),
            "Q23" => self.resource_body(id, frame),
            "Q24" => self.artifact_read(id, frame),
            "Q30" => self.checkpoint(id, frame),
            "Q10" => match self.registry.host_listing().iter().map(|m| self.model_row_or_plain(m)).collect::<Result<Vec<_>, _>>() {
                Ok(rows) => self.paged(id, frame, "Q10", "models", rows, Map::new()),
                Err(message) => failure(id, "internal", false, &message),
            },
            "Q01" => {
                let entries = transcript_entries(&self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                let mark = last_id(&entries);
                let mut extra = Map::new();
                if let Some(mark) = mark {
                    extra.insert("highWatermark".into(), json!(mark));
                }
                self.paged(id, frame, "Q01", "transcript", entries, extra)
            }
            "Q16" => {
                let tree = session_tree(&self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                self.paged(id, frame, "Q16", "branches", tree, Map::new())
            }
            "Q20" => {
                let names = self.meta.toolset.as_ref().map(|t| t.all_names()).unwrap_or_default();
                self.page(id, "tools", json!(names))
            }
            "Q05" => {
                let phases = self.meta.todo.as_ref().map_or_else(|| json!([]), |t| t.phases_value());
                self.page(id, "todo", phases)
            }
            "Q06" | "Q07" | "Q08" => self.diff_files_query(id),
            // 쓸 수 있는 공급자(원본 `getActiveProviders`, `handlers.ts` Q29): 입력 칸을 받지 않는다. 브리지가 Q10 카탈로그를 이것으로 거른다.
            "Q29" => {
                if frame.get("input").and_then(Value::as_object).is_some_and(|i| !i.is_empty()) {
                    return failure(id, "invalid_request", false, "providers.list/active does not accept input fields.");
                }
                let rows: Vec<Value> = self.registry.active_providers().into_iter().map(|(provider, kind)| json!({"provider": provider, "connectionKind": kind})).collect();
                self.page(id, "providers", json!(rows))
            }
            // 세션이 쥔 스킬(원본 `getSkillState`: `session.skills.map(({name, description}) => …)`, 입력 칸 검사는 없다).
            "Q11" => {
                let items: Vec<Value> = self.meta.skills.iter().map(|s| json!({"name": s.name, "description": s.description})).collect();
                self.paged(id, frame, "Q11", "skills", items, Map::new())
            }
            // 모델 프로필 카탈로그(원본 Q27, `handlers.ts` 281·295): 입력 칸을 받지 않는다.
            "Q27" => {
                if frame.get("input").and_then(Value::as_object).is_some_and(|i| !i.is_empty()) {
                    return failure(id, "invalid_request", false, "models.profiles.list does not accept input fields.");
                }
                let mut items = match crate::host_profiles::catalog(&self.registry) {
                    Ok(items) => items,
                    // 원본 `ModelProfileRegistryError`(`isTypedError` → 코드·문구·세부 그대로).
                    Err(message) => {
                        let mut frame = failure(id, "model_profile_registry_error", false, message);
                        frame["error"]["details"] = json!({"availableProfiles": [], "discoveryQuery": "models.profiles.list"});
                        return frame;
                    }
                };
                items.sort_by(|a, b| locale_cmp(a["id"].as_str().unwrap_or(""), b["id"].as_str().unwrap_or("")));
                self.paged(id, frame, "Q27", "modelProfiles", items, Map::new())
            }
            // 프로젝트 진행 스냅숏(원본 Q32, `handlers.ts` 306): 브로커 호스트에만 설치된다. 입력 칸을 받지 않는다.
            "Q32" => {
                if frame.get("input").and_then(Value::as_object).is_some_and(|i| !i.is_empty()) {
                    return failure(id, "invalid_request", false, "session.progress does not accept input fields.");
                }
                let goal = self.goal.state().map(|mode| crate::progress::GoalIn {
                    objective: mode.goal.objective.clone(),
                    status: mode.goal.status.as_str().to_string(),
                    time_used_seconds: mode.goal.time_used_seconds,
                });
                let phases = self.meta.todo.as_ref().map_or_else(|| json!([]), |t| t.phases_value());
                let todos = phases
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|phase| phase["tasks"].as_array().cloned().unwrap_or_default())
                    .map(|task| crate::progress::TodoIn { content: task["content"].as_str().unwrap_or("").to_string(), status: task["status"].as_str().unwrap_or("pending").to_string() })
                    .collect();
                let cwd = std::path::PathBuf::from(&self.session_cwd);
                let snapshot = crate::progress::snapshot(&crate::progress::View { cwd: &cwd, session_id: &self.session_id, goal, todos });
                self.paged(id, frame, "Q32", "progress", vec![snapshot], Map::new())
            }
            // 원본 `getGates` → `listWorkflowGateQueryRecords`(게이트 저장소가 없는 TUI 호스트는 늘 빈 목록).
            "Q12" => {
                let items = Value::Array(self.asks.gates().map(|g| g.query_records()).unwrap_or_default());
                self.page(id, "gates", items)
            }
            // 브로커(ACP)가 띄운 세션의 인라인 확장은 하나다(원본 ACP 실측). 터미널 화면 호스트는 둘.
            "Q22" if self.meta.broker => self.page(id, "extensions", json!(["bundled:grok-build", "<inline-0>"])),
            "Q22" => self.page(id, "extensions", json!(["bundled:grok-build", "<inline-0>", "<inline-1>"])),
            // 원본 `getGoalState`: 목표가 없으면 안내 글이 든 한 항목.
            "Q04" => {
                let item = match self.goal.state() {
                    Some(state) => state.to_json(),
                    None => json!({"enabled": false, "goal": null, "reason": "no_active_goal", "message": "No goal is active in this session: goal mode has not created or resumed a goal, so no goal snapshot exists yet."}),
                };
                self.page(id, "goal", json!([item]))
            }
            // 원본 `getAuthProviders`: 모델 목록의 공급자(중복 없이 처음 나온 차례).
            "Q19" => {
                let mut seen = std::collections::HashSet::new();
                let providers: Vec<Value> = self.registry.host_listing().iter().filter(|m| seen.insert(m.provider.clone())).map(|m| json!(m.provider)).collect();
                self.page(id, "auth", json!(providers))
            }
            "Q13" => {
                let steer = lock(&self.steer);
                let (steering, follow) = steer.modes();
                drop(steer);
                let interrupt = if self.flow.finish_tools.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)) { "finish_tools" } else { "abort_tools" };
                let mut item = object(json!({"mode": if self.plan.state_json().is_some_and(|s| s["enabled"] == json!(true)) { "plan" } else { "default" }}));
                if let Some((provider, model)) = &self.meta.model {
                    item.insert("model".into(), json!(format!("{provider}/{model}")));
                }
                item.insert("thinking".into(), json!(self.meta.thinking.as_deref().unwrap_or("off")));
                item.insert("steeringMode".into(), json!(steering));
                item.insert("followUpMode".into(), json!(follow));
                item.insert("toolInterruptPolicy".into(), json!(interrupt));
                // 원본 `getConfigItems`: 항목 위에 `config.patch`로 얹은 값을 덮어 낸다.
                for (key, value) in &self.meta.overrides {
                    item.insert(key.clone(), value.clone());
                }
                self.page(id, "config", json!([item]))
            }
            "Q18" => {
                let broker = self.meta.broker;
                let mcp_bound = self.meta.mcp_manager_bound;
                let mut operations: Vec<&str> = Vec::new();
                // 원본 `createSdkCapabilities`: 설치된 제어(C01..C92) 먼저, 이어서 설치된 조회(Q01..Q56).
                for operation in CAPABILITY_CONTROLS.iter().copied() {
                    operations.push(operation);
                    // 워크플로 게이트 저장소가 있으면(브로커가 띄운 헤드리스 호스트) 원본 연산 표 차례(`ask.answer` 다음)로 두 제어가 더해진다.
                    if self.asks.gates().is_some() && operation == "ask.answer" {
                        operations.extend(["workflow.gate_answer", "workflow.plan_approve"]);
                    }
                }
                for operation in WAVE2_CAPABILITY_CONTROLS.iter().copied() {
                    if operation.starts_with("mcp.") && !mcp_bound {
                        continue;
                    }
                    if !gjc_sdk::protocol::is_secure_local_operation(operation) {
                        operations.push(operation);
                    }
                }
                for operation in CAPABILITY_QUERIES.iter().copied() {
                    operations.push(operation);
                    if broker && operation == "turn.steer_status" {
                        operations.push("session.progress");
                    }
                }
                for operation in WAVE2_CAPABILITY_QUERIES.iter().copied() {
                    if operation.starts_with("mcp.") && !mcp_bound {
                        continue;
                    }
                    if !gjc_sdk::protocol::is_secure_local_operation(operation) {
                        operations.push(operation);
                    }
                }
                // 주 제어면: 터미널 화면이 돌면 `cli`, 브로커가 띄운 헤드리스 호스트는 `sdk`(`main.ts` 2580의 `setPrimaryControlSurface`).
                let surface = if broker { "sdk" } else { "cli" };
                let mut caps = object(json!({
                    "operations": operations,
                    "hostTools": false,
                    "promptTerminalOutcomeVersion": 1,
                    "btwAskExchangesVersion": 1,
                    "primaryControlSurface": surface,
                }));
                if self.secure_local_authority.is_some() {
                    let secure_local: Vec<&str> = gjc_sdk::protocol::OPERATIONS
                        .iter()
                        .filter(|op| {
                            matches!(
                                op.kind,
                                gjc_sdk::protocol::OperationKind::Control | gjc_sdk::protocol::OperationKind::Query
                            ) && gjc_sdk::protocol::is_secure_local_operation(op.sdk_id)
                        })
                        .map(|op| op.sdk_id)
                        .collect();
                    caps.insert("secureLocalOperations".into(), json!(secure_local));
                }
                self.page(id, "capabilities", json!([Value::Object(caps)]))
            }
            _ => failure(id, "invalid_request", false, "invalid_request"),
        }
    }

    /// 쪽 나누기와 커서(원본 `#pageSource`·`#paginateIndexed`): 새 질의는 스냅샷을 만들고, 커서나 `checkpointToken`이 오면 그 스냅샷에서 잇는다.
    fn paged(&mut self, id: &str, frame: &Map<String, Value>, q: &str, resource: &'static str, items: Vec<Value>, extra: Map<String, Value>) -> Value {
        let conn = self.meta.conn.clone();
        let input = frame.get("input").and_then(Value::as_object);
        let token = (q == "Q01").then(|| input.and_then(|i| i.get("checkpointToken"))).flatten();
        let raw = frame.get("cursor").or(token);
        let selector = selector_for(q, input);
        let (revision, snapshot, mut offset, mut extra) = match raw {
            Some(Value::String(cursor)) => {
                let session_id = self.session_id.clone();
                let (envelope, snapshot) = match self.meta.consume(cursor, &conn, &session_id, Some(resource)) {
                    Ok(done) => done,
                    Err((code, restart, message)) => return failure(id, code, restart, &message),
                };
                if token.is_some() && envelope.get("purpose") != Some(&json!("checkpoint")) {
                    return failure(id, "invalid_input", false, "checkpointToken does not carry checkpoint purpose");
                }
                let position = envelope.get("position").cloned().unwrap_or(Value::Null);
                let wanted = position.pointer("/selector").cloned().unwrap_or(Value::Null);
                if wanted.get("queryId").and_then(Value::as_str) != Some(q) || selector.iter().any(|(k, v)| wanted.get(k) != Some(v)) {
                    return failure(id, "invalid_input", false, "cursor does not match query");
                }
                let mut carried = Map::new();
                if let Some(mark) = envelope.get("highWatermark") {
                    carried.insert("highWatermark".into(), mark.clone());
                }
                (envelope["revision"].as_str().unwrap_or("1").to_string(), snapshot, position["offset"].as_u64().unwrap_or(0) as usize, carried)
            }
            Some(_) => return failure(id, "invalid_request", false, "checkpointToken must be a non-empty string."),
            None => {
                let revision = self.revision_of(resource, &items);
                (revision, Arc::new(items), 0, extra)
            }
        };
        if q == "Q01" && extra.is_empty() && let Some(mark) = last_id(&snapshot) {
            extra.insert("highWatermark".into(), json!(mark));
        }
        // 한 쪽에 담을 만큼(원본 `readPage`): 한 항목이 쪽 크기를 넘으면 `item_too_large`.
        let mut count = 0;
        let mut bytes = 2usize;
        for item in snapshot.iter().skip(offset) {
            let size = serde_json::to_string(item).map_or(0, |s| s.len());
            if size > TARGET_PAGE_BYTES {
                break;
            }
            let candidate = bytes + size + usize::from(count > 0);
            if (candidate > TARGET_PAGE_BYTES && count > 0) || candidate > RESPONSE_CEILING_BYTES {
                break;
            }
            count += 1;
            bytes = candidate;
        }
        let page_items: Vec<Value> = snapshot.iter().skip(offset).take(count).cloned().collect();
        if count == 0 && offset < snapshot.len() {
            return failure(id, "item_too_large", false, "item_too_large");
        }
        offset += count;
        let complete = offset >= snapshot.len();
        let mut page = object(json!({"items": page_items, "complete": complete, "revision": revision}));
        if !complete {
            let mut envelope = object(json!({"cursorVersion": 1, "protocolMajor": 3, "sessionId": self.session_id, "resource": resource, "revision": revision}));
            envelope.insert("position".into(), json!({"offset": offset, "selector": selector}));
            envelope.insert("direction".into(), json!("forward"));
            envelope.insert("pageShape".into(), json!({"targetBytes": TARGET_PAGE_BYTES}));
            envelope.append(&mut extra);
            match self.meta.grant(&conn, envelope, snapshot) {
                Ok(cursor) => {
                    page.insert("continuationCursor".into(), json!(cursor));
                    page.insert("preview".into(), json!(true));
                }
                Err(code) => return failure(id, code, false, code),
            }
        }
        json!({"type": "query_response", "id": id, "ok": true, "page": page})
    }

    /// 본문 조각 한 쪽(원본 `#chunkRange`). `chunk`는 `body_range`의 (본문, 시작 바이트, 끝까지 왔는가)다.
    fn chunk_page(&mut self, id: &str, resource: &str, revision: &str, chunk: (String, usize, bool), selector: Map<String, Value>, mut extra: Map<String, Value>) -> Value {
        let (body, start, complete) = chunk;
        let end = start + body.len();
        let mut item = extra.clone();
        item.insert("byteOffset".into(), json!(start));
        item.insert("body".into(), json!(body));
        item.insert("complete".into(), json!(complete));
        let mut page = object(json!({"items": [item], "complete": complete, "revision": revision}));
        if !complete {
            let mut envelope = object(json!({"cursorVersion": 1, "protocolMajor": 3, "sessionId": self.session_id, "resource": resource, "revision": revision}));
            envelope.insert("position".into(), json!({"byteOffset": end, "selector": selector}));
            envelope.insert("direction".into(), json!("forward"));
            envelope.insert("pageShape".into(), json!({"targetBytes": TARGET_PAGE_BYTES}));
            envelope.append(&mut extra);
            let conn = self.meta.conn.clone();
            match self.meta.grant(&conn, envelope, Arc::new(Vec::new())) {
                Ok(cursor) => {
                    page.insert("continuationCursor".into(), json!(cursor));
                    page.insert("preview".into(), json!(true));
                }
                Err(code) => return failure(id, code, false, code),
            }
        }
        json!({"type": "query_response", "id": id, "ok": true, "page": page})
    }

    /// `transcript.body`(원본 `#transcriptBody`): 항목의 본문을 쪽으로 나눠 낸다. 없으면 `resource_gone`.
    fn transcript_body(&mut self, id: &str, frame: &Map<String, Value>) -> Value {
        let conn = self.meta.conn.clone();
        let input = frame.get("input").and_then(Value::as_object);
        let selector = selector_for("Q02", input);
        let (mut entry_id, mut offset, mut mark, mut entries) = (selector.get("entryId").and_then(Value::as_str).unwrap_or("").to_string(), 0usize, None, None);
        let mut revision = None;
        if let Some(cursor) = frame.get("cursor").and_then(Value::as_str) {
            let session_id = self.session_id.clone();
            let (envelope, snapshot) = match self.meta.consume(cursor, &conn, &session_id, Some("transcript")) {
                Ok(done) => done,
                Err((code, restart, message)) => return failure(id, code, restart, &message),
            };
            let wanted = envelope.pointer("/position/selector").cloned().unwrap_or(Value::Null);
            if wanted.get("queryId").and_then(Value::as_str) != Some("Q02") || selector.iter().any(|(k, v)| wanted.get(k) != Some(v)) {
                return failure(id, "invalid_input", false, "cursor does not match query");
            }
            entry_id = wanted.get("entryId").and_then(Value::as_str).unwrap_or("").to_string();
            offset = envelope.pointer("/position/byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
            mark = envelope.get("highWatermark").cloned();
            revision = envelope["revision"].as_str().map(str::to_string);
            entries = Some(snapshot);
        }
        let entries = entries.unwrap_or_else(|| Arc::new(transcript_entries(&self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner))));
        let revision = revision.unwrap_or_else(|| self.revision_of("transcript", &entries));
        if mark.is_none() {
            mark = last_id(&entries).map(Value::from);
        }
        let Some(entry) = entries.iter().find(|e| e["id"].as_str() == Some(entry_id.as_str())) else { return failure(id, "resource_gone", false, "resource_gone") };
        let chunk = body_range(entry["body"].as_str().unwrap_or(""), offset);
        let mut extra = object(json!({"entryId": entry_id}));
        if let Some(mark) = mark {
            extra.insert("highWatermark".into(), mark);
        }
        self.chunk_page(id, "transcript", &revision, chunk, selector, extra)
    }

    /// `resource.body`(원본 `#resourceBody`): 이 호스트가 판을 쥔 자원은 기록(transcript)의 현재 판뿐이다. 그 밖에는 `resource_gone`.
    fn resource_body(&mut self, id: &str, frame: &Map<String, Value>) -> Value {
        let input = frame.get("input").and_then(Value::as_object);
        let selector = selector_for("Q23", input);
        let text = |key: &str| selector.get(key).and_then(Value::as_str).map(str::to_string);
        let (kind, item, field) = (text("resourceKind").unwrap_or_default(), text("itemId"), text("field").unwrap_or_else(|| "body".into()));
        let gone = || failure(id, "resource_gone", false, "resource_gone");
        if frame.get("cursor").is_some() || kind != "transcript" || text("resourceId").is_some_and(|r| r != "default") {
            return gone();
        }
        let entries = transcript_entries(&self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let revision = self.revision_of("transcript", &entries);
        if input.and_then(|i| i.get("revision")).map(|r| js_string(Some(r))).as_deref() != Some(revision.as_str()) {
            return gone();
        }
        let Some(value) = item.as_deref().and_then(|item| entries.iter().find(|e| e["id"].as_str() == Some(item))).and_then(|e| e.get(&field)).and_then(Value::as_str) else { return gone() };
        let offset = input.and_then(|i| i.get("byteOffset")).map_or(0, |v| js_string(Some(v)).parse::<f64>().unwrap_or(0.0).max(0.0) as usize);
        let chunk = body_range(value, offset);
        let mut extra = object(json!({"field": field}));
        extra.insert("itemId".into(), json!(item));
        self.chunk_page(id, "transcript", &revision, chunk, selector, extra)
    }

    /// `artifact.read`(원본 `#artifact`): 세션 산출물 폴더의 파일을 바이트 범위로 읽어 base64로 낸다.
    fn artifact_read(&mut self, id: &str, frame: &Map<String, Value>) -> Value {
        let input = frame.get("input").and_then(Value::as_object);
        let number = |key: &str| input.and_then(|i| i.get(key)).map(|v| js_string(Some(v)).parse::<f64>().unwrap_or(f64::NAN));
        let artifact_id = input.and_then(|i| i.get("artifactId")).map_or_else(String::new, |v| js_string(Some(v)));
        let start = number("offset").map_or(0.0, |n| if n.is_nan() { 0.0 } else { n.max(0.0) }) as u64;
        let empty = json!({"id": id, "ok": true, "result": {"artifactId": artifact_id, "offset": start, "bytes": "", "complete": false}}).to_string().len();
        let max_raw = (RESPONSE_CEILING_BYTES.saturating_sub(empty) / 4) * 3;
        let requested = number("length").map_or(TARGET_PAGE_BYTES as f64, |n| if n.is_nan() { 0.0 } else { n }).clamp(0.0, max_raw as f64) as usize;
        let gone = || failure(id, "resource_gone", false, "resource_gone");
        let Some(dir) = self.meta.artifacts_dir.clone().filter(|_| !artifact_id.is_empty()) else { return gone() };
        let candidate = dir.join(&artifact_id);
        // 원본은 `path.resolve` 결과가 폴더 밖이면 `invalid_input`으로 거절한다.
        let mut folded = PathBuf::new();
        for part in candidate.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    folded.pop();
                }
                other => folded.push(other.as_os_str()),
            }
        }
        if !folded.starts_with(&dir) || folded == dir {
            return failure(id, "invalid_input", false, "Artifact path escapes the session artifact directory.");
        }
        let Ok(data) = std::fs::read(&folded) else { return gone() };
        let total = data.len() as u64;
        let from = start.min(total) as usize;
        let to = (from + requested).min(data.len());
        let bytes = &data[from..to];
        if bytes.is_empty() && start < total {
            return failure(id, "item_too_large", false, "item_too_large");
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        json!({"type": "query_response", "id": id, "ok": true, "result": {"artifactId": artifact_id, "offset": start, "bytes": encoded, "complete": start + bytes.len() as u64 >= total}})
    }

    /// `session.checkpoint`(원본 `#checkpoint`): 기록의 스냅샷과 이벤트 위치를 한 번에 잡아 서명한 토큰을 낸다. 토큰을 주면 새 토큰으로 바꿔 준다.
    fn checkpoint(&mut self, id: &str, frame: &Map<String, Value>) -> Value {
        if frame.get("cursor").is_some_and(|c| !c.is_null() && c != &json!("") && c != &json!(false) && c != &json!(0)) {
            return failure(id, "invalid_request", false, "session.checkpoint does not accept a cursor; issue a fresh checkpoint on reconnect.");
        }
        let input = frame.get("input").and_then(Value::as_object);
        if input.is_some_and(|i| i.keys().any(|k| k != "checkpointToken")) {
            return failure(id, "invalid_request", false, "session.checkpoint accepts only checkpointToken.");
        }
        let conn = self.meta.conn.clone();
        self.meta.sweep();
        if let Some(Value::String(old)) = input.and_then(|i| i.get("checkpointToken")) {
            // 원본 `exchange`: 서명이 틀리거나 발급한 적이 없으면 `invalid_cursor`(다시 시작하라), 만료면 `cursor_expired`.
            let Some(envelope) = verify(old, &self.meta.token) else { return failure(id, "invalid_cursor", true, "invalid_cursor") };
            let Some(live) = self.meta.cursors.get(old).map(|c| (c.conn.clone(), c.snapshot.clone())) else { return failure(id, "invalid_cursor", true, "invalid_cursor") };
            if envelope.get("sessionId").and_then(Value::as_str) != Some(self.session_id.as_str()) || envelope.get("purpose") != Some(&json!("checkpoint")) {
                return failure(id, "invalid_input", false, "cursor does not match query");
            }
            let mut fresh = envelope.as_object().cloned().unwrap_or_default();
            fresh.remove("issuedAt");
            fresh.remove("expiresAt");
            fresh.insert("nonce".into(), json!(uuid::Uuid::new_v4().to_string()));
            self.meta.forget(old);
            return match self.meta.grant(&conn, fresh, live.1) {
                Ok(token) => self.checkpoint_result(id, &token),
                Err(code) => failure(id, code, false, code),
            };
        }
        let entries = transcript_entries(&self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let revision = self.revision_of("transcript", &entries);
        let head = json!({"revision": self.revision, "generation": self.ring.generation, "seq": self.ring.seq, "idle": self.active.is_none()});
        let mut envelope = object(json!({"cursorVersion": 1, "protocolMajor": 3, "sessionId": self.session_id, "resource": "transcript", "revision": revision}));
        envelope.insert("highWatermark".into(), head);
        envelope.insert("nonce".into(), json!(uuid::Uuid::new_v4().to_string()));
        envelope.insert("position".into(), json!({"offset": 0, "selector": {"queryId": "Q01"}}));
        envelope.insert("purpose".into(), json!("checkpoint"));
        envelope.insert("direction".into(), json!("forward"));
        envelope.insert("pageShape".into(), json!({"targetBytes": TARGET_PAGE_BYTES}));
        match self.meta.grant(&conn, envelope, Arc::new(entries)) {
            Ok(token) => self.checkpoint_result(id, &token),
            Err(code) => failure(id, code, false, code),
        }
    }

    fn checkpoint_result(&self, id: &str, token: &str) -> Value {
        let envelope = verify(token, &self.meta.token).unwrap_or(Value::Null);
        json!({"type": "query_response", "id": id, "ok": true, "result": {
            "checkpointToken": token, "checkpoint": envelope["highWatermark"], "revisionId": envelope["revision"],
            "issuedAt": envelope["issuedAt"], "expiresAt": envelope["expiresAt"],
        }})
    }

    /// 제어 하나를 처리한다(원본 `control/dispatch.ts`·`session-runtime.ts`·`modes/runtime-init.ts`).
    pub(super) fn meta_control(&mut self, conn: &str, id: &str, operation: &str, frame: &Map<String, Value>) {
        // 원본 검사 차례: 수명 금지 → 객체 검사 → 연산.
        if operation == "session.close" && super::host_lifecycle::close_authorized(self.meta.close_capability.as_deref(), frame.get("input").and_then(Value::as_object)) {
            let if_idle = frame
                .get("input")
                .and_then(Value::as_object)
                .and_then(|i| i.get("ifIdle"))
                .and_then(Value::as_bool)
                == Some(true);
            if if_idle && (self.active.is_some() || !self.queue.is_empty() || self.controls.operator.is_running() || self.meta.bash.is_running()) {
                return self.send(conn, &control_err(id, "busy", "Session is busy and cannot be closed while active."));
            }
            self.meta.close_requested = true;
            return self.send(conn, &control_ok(id, json!({"closing": true})));
        }
        if LIFECYCLE.contains(&operation) {
            return self.send(conn, &control_err(id, "operation_prohibited", &format!("{operation} is available only through the Broker lifecycle service.")));
        }
        if let Some(refusal) = self.check_live_session_refusal(id, operation) {
            return self.send(conn, &refusal);
        }
        let Some(input) = frame.get("input").and_then(Value::as_object) else {
            return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
        };
        match operation {
            "model.cycle" => self.cycle_model(conn, id),
            "thinking.cycle" => {
                let model = self.current_model();
                // `cycleThinkingLevel`은 모델의 `reasoning` 칸이 거짓이면 아무것도 하지 않는다(`undefined` → 빈 결과).
                if !model.is_some_and(|m| m.reasoning) {
                    return self.send(conn, &control_ok(id, json!({})));
                }
                let mut levels = vec!["off"];
                levels.extend(model.and_then(|m| supported_efforts(m).ok()).unwrap_or_default());
                let current = self.meta.thinking.as_deref().map(|l| if l == "inherit" { "off" } else { l });
                let next = levels[current.and_then(|c| levels.iter().position(|l| *l == c)).map_or(0, |i| (i + 1) % levels.len())].to_string();
                if self.meta.thinking.as_deref() != Some(next.as_str()) {
                    self.runtime_ops.push(RuntimeOp::SetThinking(next.clone()));
                    self.meta.thinking = Some(next.clone());
                }
                self.send(conn, &control_ok(id, json!({"level": next})));
            }
            "service_tier.set" => {
                // 같은 값(JS `===`)이면 적지 않는다. `undefined`(칸 없음)와 `null`은 다르다.
                let tier = input.get("tier").cloned();
                if self.meta.service_tier != tier {
                    self.runtime_ops.push(RuntimeOp::ServiceTier(tier.clone().unwrap_or(Value::Null)));
                    self.meta.service_tier = tier;
                }
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            "tools.active.set" => {
                let names: Vec<String> = input.get("names").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
                if let Some(toolset) = &self.meta.toolset {
                    toolset.set_active(&names);
                    // 원본 `setActiveToolsByName`(`agent-session.ts` 14561): 찾기가 켜져 있고 세션에 `mcp_tool_selection`이 아직 없으면 지금의 MCP 선택(없음)을 적는다.
                    let persisted = self.meta.mcp_selection_written || self.meta.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|e| e.get("type").and_then(Value::as_str) == Some("mcp_tool_selection"));
                    if toolset.mode() != crate::toolset::DiscoveryMode::Off && !persisted {
                        self.meta.mcp_selection_written = true;
                        self.runtime_ops.push(RuntimeOp::McpToolSelection);
                    }
                }
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            // 원본 `session.reload()`(= 같은 세션 파일로 `switchSession`)는 SDK 호스트 확장의 `session_switch`가 런타임을 멈추고 다시 세운다:
            // 요청에는 답하지 않고 연결이 모두 끊기며 endpoint가 새로 난다.
            "runtime.reload" => self.meta.reload = true,
            "config.patch" => self.config_patch(conn, id, input),
            "extension.set_enabled" => self.set_extension_enabled(conn, id, input),
            "todo.replace" => {
                let replaced = self.meta.todo.as_ref().and_then(|t| t.replace_phases(input.get("items").unwrap_or(&Value::Null)));
                match replaced {
                    Some(phases) => self.send(conn, &control_ok(id, json!({"replaced": phases}))),
                    None => self.send(conn, &control_err(id, "invalid_input", "todo.replace requires TodoPhase items.")),
                }
            }
            // 원본 `AgentSession.retry`(`agent-session.ts` 30209): 도는 중이거나 이미 다시 돌기로 했으면, 또 다시 돌 꼬리가 없으면 거절하고,
            // 아니면 `{retried:true}`로 바로 답한 뒤 실행기가 쉴 때 실패한 응답을 빼고 다시 돈다(상관 id 없는 실행).
            _ => {
                if self.active.is_some() || !self.queue.is_empty() || self.flow.retry || !self.flow.retryable {
                    self.send(conn, &control_err(id, "nothing_to_retry", "There is no failed or interrupted turn to retry."));
                } else {
                    self.flow.retry = true;
                    self.send(conn, &control_ok(id, json!({"retried": true})));
                }
            }
        }
    }

    /// 호스트 런타임을 다시 세운다(원본 `session_switch`의 `stopActive` 뒤 `startRuntime`): 연결을 모두 끊고, 링·조회 판·커서를 새로 시작하며,
    /// 새 토큰을 서명 열쇠로 삼고, `session_ready`를 `generation`(호출한 쪽이 색인 권한에서 할당)으로 낸다. 호출한 쪽이 새 endpoint를 연다.
    pub(super) fn restart(&mut self, token: String, generation: u64) {
        for conn in self.conns.keys().cloned().collect::<Vec<_>>() {
            self.on_incoming(Incoming::Closed { conn });
        }
        self.ring = Ring { generation, seq: 0, frames: VecDeque::new() };
        self.revisions.clear();
        // 원본 `revisions.close()` 뒤 새 `RevisionStore`: 디스크 판과 커서(핀)를 비운다.
        self.meta.cursors.clear();
        self.meta.snaps.close();
        self.meta.token = token;
        self.meta.reload = false;
        let session_id = self.session_id.clone();
        self.publish(object(json!({"name": "session_ready", "sessionId": session_id, "generation": generation})));
    }

    /// `config.patch`(원본 `patchConfig`, `session-runtime.ts` 5057): 객체 → 비밀 키 → 스키마 검증 순으로 거르고, 통과하면 설정마다 전역 `config.yml`에
    /// 쓰고 이 세션의 덮어쓰기 표에 넣은 뒤 판 번호를 올린다. 결과는 `{patched: [키…], revision: "<판>"}`.
    fn config_patch(&mut self, conn: &str, id: &str, input: &Map<String, Value>) {
        let Some(patch) = input.get("patch").and_then(Value::as_object) else {
            return self.send(conn, &control_err(id, "invalid_input", "config.patch requires an object."));
        };
        if config::contains_secret_key(&Value::Object(patch.clone())) {
            return self.send(conn, &control_err(id, "invalid_input", "config.patch rejects secret fields at the SDK host."));
        }
        let issues = config::patch_issues(patch);
        if !issues.is_empty() {
            return self.send(conn, &control_err(id, "invalid_input", &config::issues_message(&issues)));
        }
        let Some(paths) = self.meta.paths.clone() else {
            return self.send(conn, &control_err(id, "operation_not_session_owned", "config.patch is not installed for this session."));
        };
        for (key, value) in patch {
            if let Err(e) = gjc_session::settings_write::set_global(&paths, key, value.clone()) {
                eprintln!("config.patch: {e}");
                return self.send(conn, &control_err(id, "internal", "Control operation failed."));
            }
            self.meta.overrides.insert(key.clone(), value.clone());
        }
        self.meta.config_revision += 1;
        let patched: Vec<&String> = patch.keys().collect();
        self.send(conn, &control_ok(id, json!({"patched": patched, "revision": self.meta.config_revision.to_string()})));
    }

    /// `extension.set_enabled`(원본 `runtime-init.ts` 433): 전역 `disabledExtensions`에서 `id`를 빼거나(켬) 더한다(끔). 켬은 `on === true`일 때만이다.
    fn set_extension_enabled(&mut self, conn: &str, id: &str, input: &Map<String, Value>) {
        let Some(paths) = self.meta.paths.clone() else {
            return self.send(conn, &control_err(id, "operation_not_session_owned", "extension.set_enabled is not installed for this session."));
        };
        let extension = match input.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "undefined".into(),
        };
        let on = input.get("on") == Some(&Value::Bool(true));
        let settings = Settings::load(&paths, Path::new(&self.cwd));
        let disabled: Vec<String> = settings.get("disabledExtensions").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let next: Vec<String> = if on {
            disabled.into_iter().filter(|d| *d != extension).collect()
        } else {
            let mut next = disabled;
            if !next.contains(&extension) {
                next.push(extension);
            }
            next
        };
        match gjc_session::settings_write::set_global(&paths, "disabledExtensions", json!(next)) {
            Ok(()) => self.send(conn, &control_ok(id, json!({"changed": true, "enabled": on}))),
            Err(e) => self.send(conn, &control_err(id, "invalid_request", &e)),
        }
    }

    /// `model.cycle`(원본 `#cycleAvailableModel`): 모델이 둘 이상일 때 다음 모델로 옮긴다.
    fn cycle_model(&mut self, conn: &str, id: &str) {
        let all = self.registry.all();
        if all.len() <= 1 {
            // 바꿀 모델이 없으면 TUI 호스트는 결과 없이, 브로커 호스트는 `{changed:false}`로 답한다(원본 0.20.0 실측).
            if self.meta.broker {
                return self.send(conn, &control_ok(id, json!({"changed": false})));
            }
            return self.send(conn, &json!({"type": "control_response", "id": id, "ok": true}));
        }
        let at = self.meta.model.as_ref().and_then(|(p, i)| all.iter().position(|m| m.provider == *p && m.id == *i)).unwrap_or(0);
        let next = all[(at + 1) % all.len()].clone();
        // 새 모델의 기본 단계, 없으면 지금 단계를 새 모델에 맞춘 값(`setDefaultModelSelection`).
        let wanted = next.thinking.as_ref().and_then(|t| t.default_level.clone()).or_else(|| self.meta.thinking.clone()).unwrap_or_else(|| "off".into());
        let level = resolve_thinking(Some(&next), &wanted).unwrap_or_else(|| "off".into());
        let result = json!({"model": model_json(&next), "thinkingLevel": level, "isScoped": false});
        self.meta.model = Some((next.provider.clone(), next.id.clone()));
        self.meta.thinking = Some(level.clone());
        self.runtime_ops.push(RuntimeOp::CycleModel(Box::new(next), level));
        self.send(conn, &control_ok(id, result));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac은_알려진_벡터와_같다() {
        // RFC 4231 시험 사례 2.
        assert_eq!(hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn 정규화는_키를_정렬한다() {
        let text = serde_json::to_string(&canonical(&json!({"b": 1, "A": {"z": 1, "y": 2}, "a": 3}))).unwrap();
        assert_eq!(text, r#"{"a":3,"A":{"y":2,"z":1},"b":1}"#);
    }

    #[test]
    fn 서명된_커서는_왕복하고_바뀌면_거절된다() {
        let mut meta = Meta { token: "열쇠".into(), ..Meta::default() };
        let envelope = object(json!({"cursorVersion": 1, "protocolMajor": 3, "sessionId": "s", "resource": "transcript", "revision": "1"}));
        let cursor = meta.grant("c1", envelope, Arc::new(vec![json!(1)])).unwrap();
        assert!(verify(&cursor, "열쇠").is_some());
        assert!(verify(&cursor.replace("transcript", "branches"), "열쇠").is_none());
        assert!(verify(&cursor, "다른").is_none());
        assert_eq!(meta.consume(&cursor, "c2", "s", None).unwrap_err().0, "cursor_expired");
    }

    #[test]
    fn 커서는_한_번만_쓰이고_연결이_맞아야_한다() {
        let mut meta = Meta { token: "k".into(), ..Meta::default() };
        let envelope = object(json!({"cursorVersion": 1, "protocolMajor": 3, "sessionId": "s", "resource": "transcript", "revision": "1", "direction": "forward", "pageShape": {"targetBytes": TARGET_PAGE_BYTES}}));
        let cursor = meta.grant("c1", envelope, Arc::new(Vec::new())).unwrap();
        assert!(meta.consume(&cursor, "c1", "s", Some("transcript")).is_ok());
        assert_eq!(meta.consume(&cursor, "c1", "s", Some("transcript")).unwrap_err().0, "cursor_expired");
    }

    #[test]
    fn 본문_조각은_글자_경계를_지킨다() {
        let (body, start, complete) = body_range("안녕", 1);
        assert_eq!((body.as_str(), start, complete), ("녕", 3, true));
        let big = "가".repeat(TARGET_PAGE_BYTES);
        let (head, _, done) = body_range(&big, 0);
        assert!(head.len() <= TARGET_PAGE_BYTES && head.len() % 3 == 0 && !done);
    }

    #[test]
    fn 기록은_메시지만_추리고_나무는_부모_아래로_모인다() {
        let entries = vec![
            json!({"type": "message", "id": "a", "parentId": null, "timestamp": "2026-01-01T00:00:00Z", "message": {"role": "user", "content": "안녕"}}),
            json!({"type": "model_change", "id": "b", "parentId": "a", "timestamp": "2026-01-01T00:00:01Z"}),
            json!({"type": "message", "id": "c", "parentId": "b", "timestamp": "2026-01-01T00:00:02Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "응"}], "stopReason": "stop"}}),
        ];
        let items = transcript_entries(&entries);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["body"], "안녕");
        assert_eq!(items[1]["stopReason"], "stop");
        let tree = session_tree(&entries);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0]["children"][0]["children"][0]["entry"]["id"], "c");
    }

    #[test]
    fn 조회_이름은_번호로_바뀐다() {
        assert_eq!(query_id("models.current").as_deref(), Some("Q10"));
        assert_eq!(query_id("transcript.body").as_deref(), Some("Q02"));
        assert_eq!(query_id("session.checkpoint").as_deref(), Some("Q30"));
        assert!(owns_query("diff.read_hunk", false) && !owns_query("usage.get", false));
    }
}
