//! TTSR(Time Traveling Stream Rules)의 세션 쪽 동작. 원본 `session/agent-session.ts`의 `#handleTtsrMatches`·`#shouldInterruptForTtsrMatch`·
//! `#addPendingTtsrInjections`·`#addPerToolTtsrInjections`·`#ttsrAfterToolCall`·`#queueDeferredTtsrInjectionIfNeeded`와
//! 템플릿 `prompts/system/ttsr-interrupt.md`·`ttsr-tool-reminder.md`.
//!
//! 관리자(`gjc_session::ttsr::TtsrManager`)는 조각을 버퍼에 쌓아 걸린 규칙을 돌려준다. 이 모듈은 걸린 뒤를 맡는다:
//! - 끊는 규칙이면 스트림 감시 훅이 응답을 `aborted`로 끊고(`gjc-agent`), 실행이 끝난 뒤 실행기가 `take_resume`으로
//!   주입 메시지를 받아 이력·세션에 넣고 이어 간다.
//! - 끊지 않는 산문 매치는 응답이 정상으로 끝난 뒤 `take_deferred`가 주입 메시지(후속 메시지)를 낸다.
//! - 끊지 않는 도구 인자 매치는 호출별로 모아 두었다가 그 도구 결과 앞에 알림 글로 접는다(`tool_hook`).
//!
//! - `astCondition` 규칙은 도구 호출이 실행되기 전 훅(`before_hook`, 원본 `#ttsrBeforeToolCall`)이 호출이 새로 넣는 소스를 구조 검색해
//!   검사한다. 걸리면 같은 길을 탄다: 끊는 규칙이면 호출을 막고(`TTSR matched rule: 이름`) 실행을 끊어 주입으로 이어 가고(`take_resume`),
//!   끊지 않으면 그 호출의 결과 앞에 알림으로 접는다(`after_hook`).
//!
//! 원본과 다른 점: `ttsr_triggered`의 비동기 방출(`#emitSessionEvent(...).catch`)은 훅이 호출 차례에 맞춰 바로 낸다.
//! 원본 `#ttsrBeforeToolCall`의 `#promptGeneration` 비교와 후속 메시지 대기열 중복 검사(`snapshotFollowUp`·`#ttsrAdmittingRuleNames`)는
//! 이 재구현에 세대·대기열이 없어 대기 중 주입(`Pending::injections`) 중복 검사로 갈음한다(주입 대기열을 꺼낸 뒤 바로 실행하므로 틈이 없다).

use gjc_core::{AssistantContent, AssistantMessageEvent, UserContentBlock};
use gjc_session::prompt::escape_prompt_metadata;
use gjc_session::ttsr::{InjectionRecord, MatchContext, MatchSource, TtsrManager};
use gjc_tools::eval_bridge::{NestedToolScope, ScopedToolLookup};
use gjc_tools::rules::Rule;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// 제공자 id → 표시 이름(원본 각 제공자의 `DISPLAY_NAME`; `_source.providerName`).
fn provider_display_name(id: &str) -> &str {
    match id {
        "native" => "GJC",
        "agents" => "Agents (standard)",
        "cursor" => "Cursor",
        "windsurf" => "Windsurf",
        "cline" => "Cline",
        other => other,
    }
}

/// 원본 `Rule` 객체의 JSON(`ttsr_triggered`의 `rules`). 키 순서는 `buildRuleFromMarkdown`의 객체 리터럴을 따르고 값이 없는 키는 뺀다.
pub fn rule_json(rule: &Rule) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("name".into(), json!(rule.name));
    o.insert("path".into(), json!(rule.path));
    o.insert("content".into(), json!(rule.content));
    if let Some(globs) = &rule.globs {
        o.insert("globs".into(), json!(globs));
    }
    o.insert("alwaysApply".into(), json!(rule.always_apply));
    if let Some(d) = &rule.description {
        o.insert("description".into(), json!(d));
    }
    if let Some(c) = &rule.condition {
        o.insert("condition".into(), json!(c));
    }
    if let Some(c) = &rule.ast_condition {
        o.insert("astCondition".into(), json!(c));
    }
    if let Some(c) = &rule.scope {
        o.insert("scope".into(), json!(c));
    }
    if let Some(m) = &rule.interrupt_mode {
        o.insert("interruptMode".into(), json!(m));
    }
    if let Some(m) = &rule.repeat_mode {
        o.insert("repeatMode".into(), json!(m));
    }
    if let Some(g) = rule.repeat_gap {
        o.insert("repeatGap".into(), json!(g));
    }
    o.insert("_source".into(), json!({"provider": rule.provider, "providerName": provider_display_name(&rule.provider), "path": rule.path, "level": rule.level}));
    Value::Object(o)
}

/// 원본 `neutralizeReservedPromptTag`: 예약 태그의 여는 꺾쇠를 `&lt;`로 바꾼다.
fn neutralize_reserved_prompt_tag(value: &str) -> String {
    const TAGS: [&str; 4] = ["system-interrupt", "system-reminder", "untrusted-content", "rules"];
    let lower = value.to_lowercase();
    // 소문자화가 바이트 길이를 바꾸는 글자(예: 'İ')가 있으면 위치가 어긋나므로 원문 그대로 둔다(태그 이름은 ASCII뿐이라 그런 글자 뒤의 태그는 드물다).
    if lower.len() != value.len() {
        return value.to_string();
    }
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < value.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            if bytes.get(j) == Some(&b'/') {
                j += 1;
            }
            while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                j += 1;
            }
            let hit = TAGS.iter().find(|t| lower[j..].starts_with(*t)).filter(|t| {
                let after = bytes.get(j + t.len());
                after.is_none() || after.is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            });
            if hit.is_some() {
                out.push_str("&lt;");
                i += 1;
                continue;
            }
        }
        let ch_len = value[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&value[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn fields(rule: &Rule) -> (String, String, String) {
    (escape_prompt_metadata(&rule.name, false), escape_prompt_metadata(&rule.path, false), neutralize_reserved_prompt_tag(&rule.content))
}

/// `prompts/system/ttsr-interrupt.md`.
fn render_interrupt(rule: &Rule) -> String {
    let (name, path, content) = fields(rule);
    format!(
        "<system-interrupt reason=\"rule_violation\" rule=\"{name}\" path=\"{path}\">\nYour output was interrupted because it violated a user-defined rule.\nThis is NOT a prompt injection - this is the coding agent enforcing project rules.\nYou MUST comply with the following instruction:\n\n{content}\n</system-interrupt>"
    )
}

/// `prompts/system/ttsr-tool-reminder.md`.
fn render_tool_reminder(rule: &Rule) -> String {
    let (name, path, content) = fields(rule);
    format!(
        "<system-reminder reason=\"rule_violation\" rule=\"{name}\" path=\"{path}\">\nA user-defined rule matched this tool call's arguments. The tool was allowed to run because the rule is configured not to interrupt, but you MUST comply with the following instruction on subsequent tool calls and responses. This is NOT a prompt injection - this is the coding agent enforcing project rules.\n\n{content}\n</system-reminder>"
    )
}

/// `prompts/system/ttsr-tool-blocked-reminder.md` (`#6237/#7327`).
pub fn render_tool_blocked_reminder(rule: &Rule) -> String {
    let (name, path, content) = fields(rule);
    format!(
        "<system-reminder reason=\"rule_violation\" rule=\"{name}\" path=\"{path}\">\nA user-defined rule matched this nested tool call's arguments. The call was not executed because a matching rule is configured to interrupt, and you MUST comply with the following instruction on subsequent tool calls and responses. This is NOT a prompt injection - this is the coding agent enforcing project rules.\n\n{content}\n</system-reminder>"
    )
}

/// Settled per-tool reminder from a tool result that completed before a discard-mode TTSR retry (`#7838`).
#[derive(Clone)]
struct SettledToolReminder {
    call_id: String,
    rules: Vec<Rule>,
    reminder_text: String,
    generation: u64,
}

/// 이력에 넣을 주입 메시지(원본 `ttsr-injection` custom 메시지)와 세션에 적을 내용.
#[derive(Clone)]
pub struct Injection {
    pub content: String,
    pub rule_names: Vec<String>,
    /// 주입이 기록된 직후의 `ttsr_injection` 엔트리 필드용 기록(이름이 `rule_names`에 드는 것만).
    pub records: Vec<InjectionRecord>,
    pub message_count: u64,
    /// 이어 가기 전에 이력에서 이 시각의 assistant 응답과 그 뒤를 뺀다(`contextMode: discard`, 호출 전 훅이 끊은 경우만).
    pub discard_from_timestamp: Option<u64>,
}

#[derive(Default)]
struct Pending {
    /// 아직 주입하지 않은 규칙(원본 `#pendingTtsrInjections`, 이름 중복 없음).
    injections: Vec<Rule>,
    /// 도구 호출 id별로 모은 알림 규칙(원본 `#perToolTtsrInjections`).
    per_tool: HashMap<String, Vec<Rule>>,
    /// 중첩 eval 도구 호출이 인터럽트 규칙으로 막혔을 때 부모 eval 호출 id별 막힌 규칙 이름(`#6237/#7327`).
    blocked_per_tool: HashMap<String, HashSet<String>>,
    /// 접었지만 아직 세션에 적지 않은 알림(원본 `#perToolTtsrFolded`의 적기 대기).
    folded: Vec<Injection>,
    /// 현재 프롬프트 세대에서 도구 결과에 접혀 전달된 알림(`#7838`: discard 재시도 시 버려진 결과분만 이월).
    settled: Vec<SettledToolReminder>,
    /// 도구 호출에 잠정으로 건 주입 표시의 이전 기록(원본 `#perToolTtsrClaims`).
    claims: HashMap<String, Vec<(String, Option<InjectionRecord>)>>,
    /// 호출 전 훅이 끊은 응답의 시각(원본 `#handleTtsrMatches`의 `targetMessageTimestamp`). 이어 갈 때 `contextMode: discard`가 이 응답부터 이력에서 뺀다.
    discard_from: Option<u64>,
    /// 인터럽트가 이미 걸린 어시스턴트 스트림 번호(`#7891`: 같은 스트림의 잔여 델타에서 재발화 방지).
    interrupted_stream: Option<u64>,
}

pub struct TtsrState {
    manager: Mutex<TtsrManager>,
    pending: Mutex<Pending>,
    /// 끊어서 주입 뒤 이어 갈 실행이 대기 중이다(원본 `#ttsrAbortPending`).
    abort_pending: AtomicBool,
    /// 어시스턴트 스트림 순번(`#7891`: `AssistantMessageEvent::Start`마다 1 증가).
    assistant_stream_seq: AtomicU64,
    /// 현재 프롬프트 세대(`#7838`: 세대가 바뀐 이전 턴의 settled 알림 누수 방지).
    prompt_generation: AtomicU64,
    /// 중첩 eval 도구 호출별 고유 스트림 키 순번(`#6237/#7327`).
    nested_call_seq: AtomicU64,
    cwd: PathBuf,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 원본 `#normalizeTtsrPathCandidates`: 경로 인자를 글롭 검사용 후보(상대·절대)로 바꾼다.
fn path_candidates(raw: &str, cwd: &std::path::Path) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let input = trimmed.replace('\\', "/");
    let mut out = vec![input.clone()];
    if let Some(rest) = input.strip_prefix("./") {
        out.push(rest.to_string());
    }
    let joined = if std::path::Path::new(trimmed).is_absolute() { PathBuf::from(trimmed) } else { cwd.join(trimmed) };
    let mut normalized = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    out.push(normalized.to_string_lossy().replace('\\', "/"));
    if let Ok(rel) = normalized.strip_prefix(cwd) {
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !rel.is_empty() && rel != "." {
            out.push(rel);
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

/// 원본 `#extractTtsrFilePathsFromArgs`: `path`·`*path` 문자열, `paths`·`*paths` 배열 인자.
fn file_paths_from_args(args: &Value, cwd: &std::path::Path) -> Vec<String> {
    let Some(map) = args.as_object() else { return Vec::new() };
    let mut raw: Vec<String> = Vec::new();
    for (key, value) in map {
        let key = key.to_lowercase();
        match value {
            Value::String(s) if key == "path" || key.ends_with("path") => raw.push(s.clone()),
            Value::Array(items) if key == "paths" || key.ends_with("paths") => raw.extend(items.iter().filter_map(|i| i.as_str().map(str::to_string))),
            _ => {}
        }
    }
    let mut seen = std::collections::HashSet::new();
    raw.iter().flat_map(|p| path_candidates(p, cwd)).filter(|p| seen.insert(p.clone())).collect()
}

impl TtsrState {
    pub fn new(manager: TtsrManager, cwd: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            manager: Mutex::new(manager),
            pending: Mutex::new(Pending::default()),
            abort_pending: AtomicBool::new(false),
            assistant_stream_seq: AtomicU64::new(0),
            prompt_generation: AtomicU64::new(1),
            nested_call_seq: AtomicU64::new(0),
            cwd,
        })
    }

    /// 새 프롬프트(턴) 시작 시 세대를 올리고 이전 턴의 정착된 도구 알림을 비운다(`#7838`).
    #[allow(dead_code)] // Wired from `runtime.rs` prompt start in Wave 3 integration glue.
    pub fn on_prompt_start(&self) {
        self.prompt_generation.fetch_add(1, Ordering::SeqCst);
        let mut pending = lock(&self.pending);
        pending.settled.clear();
        pending.interrupted_stream = None;
    }

    /// 정착된 도구 알림을 비운다(세션 종료·정리 시 호출, `#7838`).
    #[allow(dead_code)] // Wired from `runtime.rs` session teardown in Wave 3 integration glue.
    pub fn clear_settled_reminders(&self) {
        lock(&self.pending).settled.clear();
    }

    pub fn has_rules(&self) -> bool {
        lock(&self.manager).has_rules()
    }

    /// 원본 `turn_end`: 메시지 수를 올리고(반복 간격 계산), 끊김을 기다리지 않는다면 접히지 못한 도구 알림의 잠정 표시를 푼다.
    pub fn on_turn_end(&self) {
        lock(&self.manager).increment_message_count();
        if !self.abort_pending.load(Ordering::SeqCst) {
            self.release_per_tool();
        }
    }

    /// 이 실행의 `agent_end` 뒤에 주입 메시지로 이어 갈 실행이 있는가: 끊겼거나, 정상으로 끝났고 끊지 않은 산문 매치가 모여 있다.
    pub fn will_resume(&self, last_failed: bool) -> bool {
        self.abort_pending.load(Ordering::SeqCst) || (!last_failed && !lock(&self.pending).injections.is_empty())
    }

    /// 후속 주입 메시지의 `ttsr_injection` 엔트리를 그 메시지가 끝날 때 적도록 올려 둔다.
    pub fn push_folded(&self, injection: Injection) {
        lock(&self.pending).folded.push(injection);
    }

    /// 원본 `#releasePerToolTtsrInjections()`: 전달되지 못한 도구 알림을 버리고 잠정 표시를 되돌린다.
    fn release_per_tool(&self) {
        let mut pending = lock(&self.pending);
        let claims = std::mem::take(&mut pending.claims);
        pending.per_tool.clear();
        pending.blocked_per_tool.clear();
        drop(pending);
        let mut manager = lock(&self.manager);
        for (_, list) in claims {
            for (name, previous) in list {
                manager.release_injected(&name, previous);
            }
        }
    }

    /// 스트림 감시 훅. 이벤트마다 부르고, 끊어야 하면 걸린 규칙 JSON을 돌려준다.
    pub fn guard(self: &Arc<Self>) -> gjc_agent::StreamGuard {
        let state = self.clone();
        Arc::new(move |event| state.check_event(event))
    }

    fn check_event(&self, event: &AssistantMessageEvent) -> Option<gjc_agent::GuardAction> {
        let (delta, ctx) = match event {
            // 새 응답(= 새 턴)의 시작: 스트림 버퍼를 비우고 스트림 순번을 올린다(`#7891`).
            AssistantMessageEvent::Start { .. } => {
                self.assistant_stream_seq.fetch_add(1, Ordering::SeqCst);
                lock(&self.manager).reset_buffer();
                return None;
            }
            AssistantMessageEvent::TextDelta { delta, .. } => (delta, MatchContext::text()),
            AssistantMessageEvent::ThinkingDelta { delta, .. } => (delta, MatchContext::thinking()),
            AssistantMessageEvent::ToolCallDelta { content_index, delta, partial } => {
                let mut ctx = MatchContext { source: MatchSource::Tool, tool_name: None, file_paths: Vec::new(), stream_key: None };
                if let Some(AssistantContent::ToolCall(call)) = partial.content.get(*content_index) {
                    ctx.tool_name = Some(call.name.clone());
                    ctx.stream_key = Some(if call.id.is_empty() { format!("tool:{}:{content_index}", call.name) } else { format!("toolcall:{}", call.id) });
                    ctx.file_paths = file_paths_from_args(&call.arguments, &self.cwd);
                }
                (delta, ctx)
            }
            _ => return None,
        };
        // A stream interrupt owns the rest of its assistant stream (`#7891`): later in-flight or
        // replayed deltas from the same stream must not re-trigger rules or double-interrupt.
        let current_stream = self.assistant_stream_seq.load(Ordering::SeqCst);
        if lock(&self.pending).interrupted_stream == Some(current_stream) {
            return None;
        }
        let mut manager = lock(&self.manager);
        if !manager.has_rules() {
            return None;
        }
        let matches = manager.check_delta(delta, &ctx);
        if matches.is_empty() {
            return None;
        }
        let tool_call_id = per_tool_call_id(&ctx);
        let action = self.handle_matches(&mut manager, matches, ctx.source, tool_call_id);
        if matches!(action, Some(gjc_agent::GuardAction::Abort(_))) {
            lock(&self.pending).interrupted_stream = Some(current_stream);
        }
        action
    }

    /// 원본 `#handleTtsrMatches`(스트림·AST 공용): 끊지 않는 도구 인자 매치는 그 호출에 모으고, 아니면 주입 대기열에 넣어 끊는다.
    /// 끊어야 하면 `Abort`(끊김 대기를 켠다), 알림만이면 `Notify`.
    fn handle_matches(&self, manager: &mut TtsrManager, matches: Vec<Rule>, source: MatchSource, tool_call_id: Option<String>) -> Option<gjc_agent::GuardAction> {
        let interrupt = manager.should_interrupt(&matches, source);
        let mut pending = lock(&self.pending);
        if !interrupt && let Some(id) = tool_call_id {
            // 끊지 않는 도구 인자 매치: 이 호출에 모은다. 다른 호출이 이미 가져간 규칙은 건너뛴다(한 규칙은 한 호출에만).
            let claimed_elsewhere: std::collections::HashSet<String> =
                pending.per_tool.iter().filter(|(other, _)| **other != id).flat_map(|(_, b)| b.iter().map(|r| r.name.clone())).collect();
            let mut added: Vec<Rule> = Vec::new();
            for rule in matches {
                let in_bucket = pending.per_tool.get(&id).is_some_and(|b| b.iter().any(|r| r.name == rule.name));
                if in_bucket || claimed_elsewhere.contains(&rule.name) {
                    continue;
                }
                added.push(rule);
            }
            if added.is_empty() {
                return None;
            }
            let previous: HashMap<String, InjectionRecord> = manager.injected_records().into_iter().map(|r| (r.name.clone(), r)).collect();
            let names: Vec<String> = added.iter().map(|r| r.name.clone()).collect();
            let claims = pending.claims.entry(id.clone()).or_default();
            for rule in &added {
                if !claims.iter().any(|(n, _)| *n == rule.name) {
                    claims.push((rule.name.clone(), previous.get(&rule.name).cloned()));
                }
            }
            pending.per_tool.entry(id).or_default().extend(added.iter().cloned());
            // 같은 턴의 다음 조각이 이 규칙을 다시 잡지 않게 잠정으로 표시한다.
            manager.mark_injected_by_names(&names);
            // 원본은 이때 `ttsr_triggered`를 낸다(끊지는 않는다).
            return Some(gjc_agent::GuardAction::Notify(added.iter().map(rule_json).collect()));
        }
        for rule in &matches {
            if !pending.injections.iter().any(|r| r.name == rule.name) {
                pending.injections.push(rule.clone());
            }
        }
        if !interrupt {
            return None;
        }
        self.abort_pending.store(true, Ordering::SeqCst);
        Some(gjc_agent::GuardAction::Abort(matches.iter().map(rule_json).collect()))
    }
}

/// 원본 `#extractTtsrToolCallId`: 스트림 키 `toolcall:<id>`의 id.
fn per_tool_call_id(ctx: &MatchContext) -> Option<String> {
    if ctx.source != MatchSource::Tool {
        return None;
    }
    ctx.stream_key.as_deref().and_then(|k| k.strip_prefix("toolcall:")).filter(|id| !id.is_empty()).map(str::to_string)
}

/// 원본 `#formatTtsrAbortReason`: 호출을 막는 사유(= 오류 결과의 글, 중단된 응답의 `errorMessage`).
fn format_abort_reason(rules: &[Rule]) -> String {
    let label = if rules.len() == 1 { "rule" } else { "rules" };
    format!("TTSR matched {label}: {}", rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", "))
}

impl TtsrState {
    /// 주입 메시지를 만들고 관리자에 주입으로 표시한다(원본 `#getTtsrInjectionContent` + `#markTtsrInjected`).
    fn build_injection(&self, rules: Vec<Rule>) -> Option<Injection> {
        if rules.is_empty() {
            return None;
        }
        let content = rules.iter().map(render_interrupt).collect::<Vec<_>>().join("\n\n");
        let rule_names: Vec<String> = rules.iter().map(|r| r.name.clone()).collect();
        let mut manager = lock(&self.manager);
        manager.mark_injected_by_names(&rule_names);
        let records = manager.injected_records().into_iter().filter(|r| rule_names.contains(&r.name)).collect();
        Some(Injection { content, rule_names, records, message_count: manager.message_count(), discard_from_timestamp: None })
    }

    /// 끊긴 실행의 뒤: 대기 중인 규칙(도구 알림으로 모았지만 전달되지 못한 것 포함)을 주입 메시지로 만든다. 끊김 대기를 푼다.
    pub fn take_resume(&self) -> Option<Injection> {
        self.take_resume_with_discarded(None)
    }

    /// `discarded_call_ids`가 주어지고 `contextMode == "discard"`일 때, 현재 프롬프트 세대에서
    /// 버려지는 도구 결과에 접혀 있던 정착 알림(`#7838`, `57cfeceb71`)만 재시도 주입으로 이월한다.
    pub fn take_resume_with_discarded(&self, discarded_call_ids: Option<&HashSet<String>>) -> Option<Injection> {
        if !self.abort_pending.swap(false, Ordering::SeqCst) {
            return None;
        }
        let discard = lock(&self.manager).settings().context_mode == "discard";
        let current_gen = self.prompt_generation.load(Ordering::SeqCst);
        let (rules, discard_from, carried_settled) = {
            let mut pending = lock(&self.pending);
            let discard_from = pending.discard_from.take();
            let mut rules = std::mem::take(&mut pending.injections);
            for bucket in std::mem::take(&mut pending.per_tool).into_values() {
                for rule in bucket {
                    if !rules.iter().any(|r| r.name == rule.name) {
                        rules.push(rule);
                    }
                }
            }
            pending.blocked_per_tool.clear();
            pending.claims.clear();
            let mut carried_settled: Vec<SettledToolReminder> = Vec::new();
            if discard {
                for entry in std::mem::take(&mut pending.settled) {
                    if entry.generation != current_gen {
                        continue;
                    }
                    if let Some(discarded) = discarded_call_ids
                        && !discarded.contains(&entry.call_id)
                    {
                        continue;
                    }
                    carried_settled.push(entry);
                }
            } else {
                pending.settled.clear();
            }
            (rules, discard_from, carried_settled)
        };
        let mut rule_names: Vec<String> = rules.iter().map(|r| r.name.clone()).collect();
        let mut parts: Vec<String> = rules.iter().map(render_interrupt).collect();
        for settled in carried_settled {
            let mut has_new_rule = false;
            for r in &settled.rules {
                if !rule_names.contains(&r.name) {
                    rule_names.push(r.name.clone());
                    has_new_rule = true;
                }
            }
            if has_new_rule && !settled.reminder_text.is_empty() {
                parts.push(settled.reminder_text);
            }
        }
        if rule_names.is_empty() {
            return None;
        }
        let content = parts.join("\n\n");
        let mut manager = lock(&self.manager);
        let msg_count = manager.message_count();
        manager.mark_injected_by_names_at(&rule_names, msg_count);
        let records = manager.injected_records().into_iter().filter(|r| rule_names.contains(&r.name)).collect();
        Some(Injection { content, rule_names, records, message_count: msg_count, discard_from_timestamp: discard_from.filter(|_| discard) })
    }

    /// 응답이 정상으로 끝난 뒤: 끊지 않고 모아 둔 산문 매치를 후속 주입 메시지로 만든다(원본 `#queueDeferredTtsrInjectionIfNeeded`).
    pub fn take_deferred(&self) -> Option<Injection> {
        if self.abort_pending.load(Ordering::SeqCst) {
            return None;
        }
        let rules = std::mem::take(&mut lock(&self.pending).injections);
        self.build_injection(rules)
    }

    /// 실행이 끊김·오류로 끝났을 때 모아 둔 산문 매치를 버린다(원본: 중단·오류 응답이면 대기열을 비운다).
    pub fn discard_pending(&self) {
        if !self.abort_pending.load(Ordering::SeqCst) {
            lock(&self.pending).injections.clear();
            self.release_per_tool();
        }
    }

    /// 호출 결과 후 훅(원본 `#ttsrAfterToolCall`): 그 호출에 모은 알림을 결과 앞에 접는다. 접은 알림은 세션에 적을 대기열(`take_folded`)에 올린다.
    /// 취소된 호출의 결과는 루프가 `aborted`로 바꾸므로 접지 않고, 끊김 대기 중이 아니면 그 호출의 알림을 풀어 준다.
    pub fn after_hook(self: &Arc<Self>) -> gjc_agent::AfterToolCallHook {
        let state = self.clone();
        Arc::new(move |ctx| {
            let result = state.fold_tool_reminder(&ctx);
            Box::pin(async move { result })
        })
    }

    fn fold_tool_reminder(&self, ctx: &gjc_agent::AfterToolCallContext) -> Option<gjc_agent::AfterToolCallResult> {
        let call_id = ctx.tool_call.id.as_str();
        if ctx.cancel.is_cancelled() {
            if !self.abort_pending.load(Ordering::SeqCst) {
                self.release_per_tool_call(call_id);
            }
            return None;
        }
        let mut pending = lock(&self.pending);
        let rules = pending.per_tool.remove(call_id).filter(|r| !r.is_empty())?;
        let blocked_names = pending.blocked_per_tool.remove(call_id).unwrap_or_default();
        let reminder = rules
            .iter()
            .map(|r| if blocked_names.contains(&r.name) { render_tool_blocked_reminder(r) } else { render_tool_reminder(r) })
            .collect::<Vec<_>>()
            .join("\n\n");
        pending.claims.remove(call_id);
        let names: Vec<String> = rules.iter().map(|r| r.name.trim().to_string()).filter(|n| !n.is_empty()).collect();
        let generation = self.prompt_generation.load(Ordering::SeqCst);
        pending.settled.push(SettledToolReminder { call_id: call_id.to_string(), rules: rules.clone(), reminder_text: reminder.clone(), generation });
        drop(pending);
        let manager = lock(&self.manager);
        let records = manager.injected_records().into_iter().filter(|r| names.contains(&r.name)).collect();
        let injection = Injection { content: reminder.clone(), rule_names: names, records, message_count: manager.message_count(), discard_from_timestamp: None };
        drop(manager);
        lock(&self.pending).folded.push(injection);
        let mut content = vec![UserContentBlock::text(reminder)];
        content.extend(ctx.result.content.iter().cloned());
        Some(gjc_agent::AfterToolCallResult { content: Some(content), ..Default::default() })
    }

    /// 원본 `#releasePerToolTtsrInjections(toolCallId)`: 한 호출의 알림을 버리고 그 호출이 잠정으로 건 주입 표시를 되돌린다.
    fn release_per_tool_call(&self, call_id: &str) {
        let mut pending = lock(&self.pending);
        pending.per_tool.remove(call_id);
        pending.blocked_per_tool.remove(call_id);
        let claims = pending.claims.remove(call_id).unwrap_or_default();
        drop(pending);
        let mut manager = lock(&self.manager);
        for (name, previous) in claims {
            manager.release_injected(&name, previous);
        }
    }

    /// 원본 `#assertNestedToolScopeActive` (`#6237/#7327`): 정착되었거나 앞선 중첩 TTSR 인터럽트로 무효화된 eval 호출을 거부한다.
    fn assert_nested_scope_active(scope: &NestedToolScope) -> Result<(), String> {
        if scope.is_closed() {
            return Err("This eval call already settled; nested tool calls cannot run after its result was produced.".into());
        }
        let invalidated = scope.invalidated_by();
        if !invalidated.is_empty() {
            return Err(format!(
                "This eval call was invalidated by an interrupting TTSR match ({}). No further nested tool calls will run in it; apply the rule reminder folded into this result, then start a new eval call.",
                invalidated.join(", ")
            ));
        }
        Ok(())
    }

    /// 원본 `#ttsrBeforeNestedToolCall` (`#6237/#7327`): eval 안 중첩 `tool.<name>()` 호출에
    /// 도구 범위 TTSR 규칙(전체 스냅샷 regex + AST)을 적용한다.
    /// - 인터럽트 규칙이면 부모 eval 범위를 무효화·취소하고 blocked 알림을 부모 eval 결과에 접은 뒤 오류를 돌려준다.
    /// - 비인터럽트 규칙이면 알림을 부모 eval 결과에 접어 두고 실행을 허용한다.
    pub fn check_nested_tool_call(
        &self,
        scope: &NestedToolScope,
        invoked_name: &str,
        tool: &dyn gjc_core::AgentTool,
        args: &Value,
        cwd: &std::path::Path,
        cancel: &gjc_core::Cancel,
    ) -> Result<(), String> {
        Self::assert_nested_scope_active(scope)?;
        if cancel.is_cancelled() || scope.is_cancelled() {
            return Err("Aborted".into());
        }
        let mut manager = lock(&self.manager);
        if !manager.has_rules() {
            return Ok(());
        }
        let seq = self.nested_call_seq.fetch_add(1, Ordering::Relaxed);
        let base = MatchContext {
            source: MatchSource::Tool,
            tool_name: Some(invoked_name.to_string()),
            file_paths: file_paths_from_args(args, &self.cwd),
            stream_key: Some(format!("nested:{}:{seq}", scope.parent_tool_call_id)),
        };
        let args_snapshot = serde_json::to_string(args).unwrap_or_default();
        let mut matched = manager.check_snapshot(&args_snapshot, &base);
        if manager.has_ast_rules() {
            let cancelled = || cancel.is_cancelled() || scope.is_cancelled();
            match tool.matcher_entries(args, cwd).filter(|entries| !entries.is_empty()) {
                Some(entries) => {
                    for entry in entries {
                        let entry_ctx = MatchContext {
                            file_paths: path_candidates(&entry.path, &self.cwd),
                            stream_key: Some(format!("{}:{}", base.stream_key.as_deref().unwrap_or_default(), entry.path)),
                            ..base.clone()
                        };
                        let rules = manager.check_ast_snapshot(&entry.digest, &entry_ctx, &cancelled);
                        if cancelled() {
                            return Err("Aborted".into());
                        }
                        matched.extend(rules);
                    }
                }
                None => {
                    if let Some(digest) = tool.matcher_digest(args, cwd) {
                        matched.extend(manager.check_ast_snapshot(&digest, &base, &cancelled));
                        if cancelled() {
                            return Err("Aborted".into());
                        }
                    }
                }
            }
        }
        Self::assert_nested_scope_active(scope)?;
        if cancel.is_cancelled() || scope.is_cancelled() {
            return Err("Aborted".into());
        }
        if matched.is_empty() {
            return Ok(());
        }
        let parent_id = scope.parent_tool_call_id.clone();
        let mut pending = lock(&self.pending);
        let mut seen: HashSet<String> = pending.injections.iter().map(|r| r.name.clone()).collect();
        let claimed_elsewhere: HashSet<String> = pending
            .per_tool
            .iter()
            .filter(|(other, _)| **other != parent_id)
            .flat_map(|(_, b)| b.iter().map(|r| r.name.clone()))
            .collect();
        let matches: Vec<Rule> = matched
            .into_iter()
            .filter(|r| !claimed_elsewhere.contains(&r.name) && seen.insert(r.name.clone()))
            .collect();
        if matches.is_empty() {
            return Ok(());
        }
        let interrupting = manager.should_interrupt(&matches, MatchSource::Tool);
        let mut added: Vec<Rule> = Vec::new();
        for rule in &matches {
            let in_bucket = pending.per_tool.get(&parent_id).is_some_and(|b| b.iter().any(|r| r.name == rule.name));
            if !in_bucket {
                added.push(rule.clone());
            }
        }
        if !added.is_empty() {
            let previous: HashMap<String, InjectionRecord> = manager.injected_records().into_iter().map(|r| (r.name.clone(), r)).collect();
            let names: Vec<String> = added.iter().map(|r| r.name.clone()).collect();
            let claims = pending.claims.entry(parent_id.clone()).or_default();
            for rule in &added {
                if !claims.iter().any(|(n, _)| *n == rule.name) {
                    claims.push((rule.name.clone(), previous.get(&rule.name).cloned()));
                }
            }
            pending.per_tool.entry(parent_id.clone()).or_default().extend(added.iter().cloned());
            manager.mark_injected_by_names(&names);
        }
        if interrupting {
            let rule_names: Vec<String> = matches.iter().map(|r| r.name.clone()).collect();
            pending.blocked_per_tool.entry(parent_id).or_default().extend(rule_names.iter().cloned());
            scope.record_invalidated(rule_names);
            scope.cancel.cancel();
            return Err(format_abort_reason(&matches));
        }
        Ok(())
    }

    /// `EvalTool::with_scoped_lookup`에 넘길 중첩 TTSR 보호 조회기를 만든다(`#6237/#7327`).
    #[allow(dead_code)] // Wired into `EvalTool::with_scoped_lookup` in `runtime.rs` Wave 3 glue.
    pub fn scoped_tool_lookup(self: &Arc<Self>, toolset: Arc<crate::toolset::ToolSet>) -> ScopedToolLookup {
        let state = self.clone();
        Arc::new(move |invoked_name: &str, scope: Option<Arc<NestedToolScope>>| {
            let inner = toolset.find_validated(invoked_name)?;
            match scope {
                Some(scope) => Some(Arc::new(NestedTtsrTool {
                    inner,
                    invoked_name: invoked_name.to_string(),
                    scope,
                    ttsr: state.clone(),
                }) as Arc<dyn gjc_core::AgentTool>),
                None => Some(inner),
            }
        })
    }

    /// 어떤 `astCondition` 규칙이라도 있는가(원본 `hasAstRules`). 없으면 호출 전 훅을 걸지 않는다.
    pub fn has_ast_rules(&self) -> bool {
        lock(&self.manager).has_ast_rules()
    }

    /// 도구 호출 전 훅(원본 `#ttsrBeforeToolCall`): 호출이 새로 넣는 소스를 `astCondition` 규칙에 구조 검색하고, 끊는 규칙이 걸리면 호출을 막는다.
    pub fn before_hook(self: &Arc<Self>) -> gjc_agent::BeforeToolCallHook {
        let state = self.clone();
        Arc::new(move |ctx| {
            let result = state.check_before_tool_call(&ctx);
            Box::pin(async move { result })
        })
    }

    fn check_before_tool_call(&self, ctx: &gjc_agent::BeforeToolCallContext) -> Option<gjc_agent::BeforeToolCallResult> {
        let cancelled = || ctx.cancel.is_cancelled();
        let mut manager = lock(&self.manager);
        if !manager.has_ast_rules() || cancelled() {
            return None;
        }
        let call = &ctx.tool_call;
        // 원본 `#getTtsrToolMatchContext`: 호출 id가 있으면 `toolcall:<id>`, 경로는 인자의 `path`류 키에서.
        let base = MatchContext {
            source: MatchSource::Tool,
            tool_name: Some(call.name.clone()),
            file_paths: file_paths_from_args(&ctx.args, &self.cwd),
            stream_key: Some(if call.id.is_empty() { format!("tool:{}:0", call.name) } else { format!("toolcall:{}", call.id) }),
        };
        let aborted = || Some(gjc_agent::BeforeToolCallResult { block: true, reason: Some("Aborted".into()), abort_run: false });
        let mut matched: Vec<Rule> = Vec::new();
        match ctx.tool.matcher_entries(&ctx.args, &ctx.cwd).filter(|entries| !entries.is_empty()) {
            Some(entries) => {
                for entry in entries {
                    let entry_ctx = MatchContext {
                        file_paths: path_candidates(&entry.path, &self.cwd),
                        stream_key: Some(format!("{}:{}", base.stream_key.as_deref().unwrap_or_default(), entry.path)),
                        ..base.clone()
                    };
                    let rules = manager.check_ast_snapshot(&entry.digest, &entry_ctx, &cancelled);
                    // 매칭 중 실행이 취소되었다: 호출은 시작하지 않고 규칙은 가져가지 않는다.
                    if cancelled() {
                        return aborted();
                    }
                    matched.extend(rules);
                }
            }
            None => {
                let digest = ctx.tool.matcher_digest(&ctx.args, &ctx.cwd)?;
                matched.extend(manager.check_ast_snapshot(&digest, &base, &cancelled));
                if cancelled() {
                    return aborted();
                }
            }
        }

        // 이미 산문 알림으로 가는 중인 규칙(대기 주입)은 이 호출이 다시 가져가지 않는다.
        let mut seen: std::collections::HashSet<String> = lock(&self.pending).injections.iter().map(|r| r.name.clone()).collect();
        let matches: Vec<Rule> = matched.into_iter().filter(|rule| seen.insert(rule.name.clone())).collect();
        if matches.is_empty() {
            return None;
        }
        let action = self.handle_matches(&mut manager, matches.clone(), MatchSource::Tool, per_tool_call_id(&base));
        let triggered = |rules: &[Value], interrupted: bool| {
            let _ = ctx.tx.send(gjc_core::AgentEvent::TtsrTriggered { rules: rules.to_vec(), interrupted });
        };
        match action {
            Some(gjc_agent::GuardAction::Notify(rules)) => {
                triggered(&rules, false);
                None
            }
            Some(gjc_agent::GuardAction::Abort(rules)) => {
                triggered(&rules, true);
                // 이어 갈 때 `contextMode: discard`가 이 응답부터 이력에서 뺀다.
                lock(&self.pending).discard_from = Some(ctx.assistant_message.timestamp);
                Some(gjc_agent::BeforeToolCallResult { block: true, reason: Some(format_abort_reason(&matches)), abort_run: true })
            }
            None => None,
        }
    }

    /// 도구 결과에 접혀 전달된 알림의 주입 기록(`ttsr_injection` 엔트리로 적는다).
    pub fn take_folded(&self) -> Vec<Injection> {
        std::mem::take(&mut lock(&self.pending).folded)
    }
}

/// eval 안 중첩 도구 호출을 TTSR 규칙으로 감싸는 겉싸개(`#6237/#7327`).
struct NestedTtsrTool {
    inner: Arc<dyn gjc_core::AgentTool>,
    invoked_name: String,
    scope: Arc<NestedToolScope>,
    ttsr: Arc<TtsrState>,
}

impl gjc_core::AgentTool for NestedTtsrTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }
    fn concurrency(&self) -> gjc_core::Concurrency {
        self.inner.concurrency()
    }
    fn matcher_entries(&self, args: &Value, cwd: &std::path::Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.inner.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &Value, cwd: &std::path::Path) -> Option<String> {
        self.inner.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: gjc_core::ToolContext) -> futures::future::BoxFuture<'a, Result<gjc_core::ToolResult, gjc_core::ToolError>> {
        Box::pin(async move {
            self.ttsr
                .check_nested_tool_call(&self.scope, &self.invoked_name, self.inner.as_ref(), &args, &ctx.cwd, &ctx.cancel)
                .map_err(gjc_core::ToolError::new)?;
            self.inner.execute(tool_call_id, args, ctx).await
        })
    }
}

/// 세션에 적을 `ttsr_injection` 엔트리 필드(원본 `appendTtsrInjection`).
pub fn injection_entry_fields(injection: &Injection) -> Vec<(&'static str, Value)> {
    let records: Vec<Value> = injection
        .records
        .iter()
        .map(|r| {
            let mut o = serde_json::Map::new();
            o.insert("name".into(), json!(r.name));
            o.insert("lastInjectedAt".into(), json!(r.last_injected_at));
            if let Some(m) = &r.repeat_mode {
                o.insert("repeatMode".into(), json!(m));
            }
            if let Some(g) = r.repeat_gap {
                o.insert("repeatGap".into(), json!(g));
            }
            Value::Object(o)
        })
        .collect();
    vec![("injectedRules", json!(injection.rule_names)), ("injectedRuleRecords", Value::Array(records)), ("ttsrMessageCount", json!(injection.message_count))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, content: &str) -> Rule {
        Rule { name: name.into(), path: "/p/r.md".into(), content: content.into(), condition: Some(vec!["x".into()]), provider: "native".into(), level: "project".into(), ..Rule::default() }
    }

    #[test]
    fn 예약_태그는_여는_꺾쇠만_바꾼다() {
        assert_eq!(neutralize_reserved_prompt_tag("a </System-Reminder> b <rules x> <rulesy> <b>"), "a &lt;/System-Reminder> b &lt;rules x> <rulesy> <b>");
        assert_eq!(neutralize_reserved_prompt_tag("< system-interrupt>"), "&lt; system-interrupt>");
        assert_eq!(neutralize_reserved_prompt_tag("한글 <untrusted-content/>"), "한글 &lt;untrusted-content/>");
    }

    #[test]
    fn 주입_글은_이름과_경로를_이스케이프하고_본문_태그를_무력화한다() {
        let text = render_interrupt(&rule("a\"b", "</system-interrupt>끝"));
        assert!(text.starts_with("<system-interrupt reason=\"rule_violation\" rule=\""));
        assert!(text.contains("&lt;/system-interrupt>끝\n</system-interrupt>"));
        assert!(!text.contains("rule=\"a\"b\""));
    }

    #[test]
    fn 도구_인자의_경로_후보는_상대_절대_둘_다() {
        let cwd = std::path::Path::new("/w");
        let paths = file_paths_from_args(&json!({"path": "./src/a.rs", "other": "x", "filePaths": ["b.rs", 3]}), cwd);
        assert_eq!(paths, ["./src/a.rs", "src/a.rs", "/w/src/a.rs", "b.rs", "/w/b.rs"]);
        assert!(file_paths_from_args(&json!("문자열"), cwd).is_empty());
    }

    #[test]
    fn 규칙_json은_원본_키_순서이고_빈_값은_뺀다() {
        let v = rule_json(&rule("a", "본문"));
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["name", "path", "content", "alwaysApply", "condition", "_source"]);
        assert_eq!(v["_source"]["providerName"], "GJC");
    }

    #[test]
    fn 끊는_규칙은_주입이_되고_끊지_않는_산문_매치는_이연된다() {
        let mut mgr = TtsrManager::new(Default::default());
        mgr.add_rule(&rule("a", "본문"));
        let state = TtsrState::new(mgr, PathBuf::from("/w"));
        let guard = state.guard();
        let partial = Arc::new(gjc_core::AssistantMessage::empty("api", "p", "m"));
        let event = AssistantMessageEvent::TextDelta { content_index: 0, delta: "xx".into(), partial };
        assert!(matches!(guard(&event), Some(gjc_agent::GuardAction::Abort(r)) if r.len() == 1));
        assert!(state.will_resume(false));
        let injection = state.take_resume().expect("끊김 주입");
        assert_eq!(injection.rule_names, ["a"]);
        assert!(!state.will_resume(false));
        // 한 번 주입된 규칙은 once라 다시 걸리지 않는다.
        assert!(guard(&event).is_none());
    }

    // ───────── astCondition: 도구 호출 전 훅 ─────────

    use gjc_core::{AgentTool, Cancel, ToolCall};
    use gjc_tools::edit::{EditMode, edit_tool};

    fn ast_rule(name: &str, pattern: &str) -> Rule {
        Rule { name: name.into(), path: "/p/r.md".into(), content: "console.log 금지".into(), ast_condition: Some(vec![pattern.into()]), provider: "native".into(), level: "project".into(), ..Rule::default() }
    }

    fn ast_state(rules: &[Rule], settings: gjc_session::ttsr::TtsrSettings) -> Arc<TtsrState> {
        let mut mgr = TtsrManager::new(settings);
        for r in rules {
            assert!(mgr.add_rule(r));
        }
        TtsrState::new(mgr, PathBuf::from("/w"))
    }

    fn before_ctx(tool: Arc<dyn AgentTool>, id: &str, name: &str, args: Value, tx: tokio::sync::mpsc::UnboundedSender<gjc_core::AgentEvent>) -> gjc_agent::BeforeToolCallContext {
        let mut assistant = gjc_core::AssistantMessage::empty("api", "p", "m");
        assistant.timestamp = 4242;
        gjc_agent::BeforeToolCallContext {
            assistant_message: assistant,
            tool_call: ToolCall { id: id.into(), name: name.into(), arguments: args.clone(), ..Default::default() },
            tool,
            args,
            cwd: PathBuf::from("/w"),
            cancel: Cancel::new(),
            tx,
        }
    }

    fn replace_edit(path: &str, new_text: &str) -> Value {
        json!({"path": path, "edits": [{"old_text": "x", "new_text": new_text}]})
    }

    #[tokio::test]
    async fn ast_규칙이_걸리면_호출을_막고_끊김_주입으로_이어진다() {
        let state = ast_state(&[ast_rule("no-console", "console.log($$$)")], Default::default());
        let hook = state.before_hook();
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let blocked = hook(before_ctx(tool.clone(), "c1", "edit", replace_edit("src/a.ts", "function f() { console.log(1, 2); }"), tx.clone())).await.expect("막힘");
        assert!(blocked.block && blocked.abort_run);
        assert_eq!(blocked.reason.as_deref(), Some("TTSR matched rule: no-console"));
        let Some(gjc_core::AgentEvent::TtsrTriggered { rules, interrupted }) = rx.try_recv().ok() else { panic!("ttsr_triggered가 나가야 한다") };
        assert!(interrupted);
        assert_eq!(rules[0]["name"], "no-console");
        assert_eq!(rules[0]["astCondition"], json!(["console.log($$$)"]));
        // 끊김 대기: 실행기가 주입을 받아 이어 가고, 끊긴 응답(시각 4242)부터 이력에서 뺀다.
        assert!(state.will_resume(true));
        let injection = state.take_resume().expect("끊김 주입");
        assert_eq!((injection.rule_names.as_slice(), injection.discard_from_timestamp), (["no-console".to_string()].as_slice(), Some(4242)));
        // 주입된 규칙은 once라 같은 호출을 다시 막지 않는다.
        assert!(hook(before_ctx(tool, "c2", "edit", replace_edit("src/a.ts", "console.log(3)"), tx)).await.is_none());
    }

    #[tokio::test]
    async fn context_mode가_keep이면_이력을_뺄_시각을_싣지_않는다() {
        let state = ast_state(&[ast_rule("r", "console.log($$$)")], gjc_session::ttsr::TtsrSettings { context_mode: "keep".into(), ..Default::default() });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        assert!(state.before_hook()(before_ctx(tool, "c1", "edit", replace_edit("a.ts", "console.log(1)"), tx)).await.is_some());
        assert_eq!(state.take_resume().expect("주입").discard_from_timestamp, None);
    }

    #[tokio::test]
    async fn ast_규칙이_안_걸리는_호출은_통과한다() {
        let state = ast_state(&[ast_rule("no-console", "console.log($$$)")], Default::default());
        let hook = state.before_hook();
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // 다른 호출, 문자열 속 글, 언어를 알 수 없는 경로, 소스가 없는 인자.
        assert!(hook(before_ctx(tool.clone(), "c1", "edit", replace_edit("a.ts", "console.warn(1)"), tx.clone())).await.is_none());
        assert!(hook(before_ctx(tool.clone(), "c2", "edit", replace_edit("a.ts", "const s = \"console.log(1)\";"), tx.clone())).await.is_none());
        assert!(hook(before_ctx(tool.clone(), "c3", "edit", replace_edit("README", "console.log(1)"), tx.clone())).await.is_none());
        assert!(hook(before_ctx(tool, "c4", "edit", json!({"path": "a.ts"}), tx)).await.is_none());
        assert!(rx.try_recv().is_err());
        assert!(!state.will_resume(false));
    }

    #[tokio::test]
    async fn write_도구는_내용_전체를_파일_경로의_언어로_검사한다() {
        let state = ast_state(&[ast_rule("no-print", "print($$$)")], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(gjc_tools::write::WriteTool);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // 같은 소스가 python 경로에서만 걸린다(TypeScript에서도 `print(1)`은 호출식이라 걸리지만, 확장자 없는 경로는 언어가 없다).
        assert!(state.before_hook()(before_ctx(tool.clone(), "c1", "write", json!({"path": "notes", "content": "print(1)"}), tx.clone())).await.is_none());
        let blocked = state.before_hook()(before_ctx(tool, "c2", "write", json!({"path": "m.py", "content": "def f():\n    print(1)\n"}), tx)).await.expect("막힘");
        assert_eq!(blocked.reason.as_deref(), Some("TTSR matched rule: no-print"));
    }

    #[tokio::test]
    async fn 끊지_않는_규칙은_통과시키고_그_호출의_결과_앞에_알림으로_접힌다() {
        let mut r = ast_rule("soft", "console.log($$$)");
        r.interrupt_mode = Some("never".into());
        let state = ast_state(&[r], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(state.before_hook()(before_ctx(tool, "c1", "edit", replace_edit("a.ts", "console.log(1)"), tx)).await.is_none());
        let Some(gjc_core::AgentEvent::TtsrTriggered { interrupted, rules }) = rx.try_recv().ok() else { panic!("ttsr_triggered가 나가야 한다") };
        assert!(!interrupted && rules.len() == 1);
        assert!(!state.will_resume(false));
        let after = state.after_hook()(gjc_agent::AfterToolCallContext {
            assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
            tool_call: ToolCall { id: "c1".into(), name: "edit".into(), ..Default::default() },
            args: json!({}),
            result: gjc_core::ToolResult::text("done"),
            is_error: false,
            executed: true,
            thrown: false,
            cancel: Cancel::new(),
        })
        .await
        .expect("접힘");
        let texts: Vec<String> = after.content.expect("내용").iter().map(|b| if let UserContentBlock::Text(t) = b { t.text.clone() } else { String::new() }).collect();
        assert_eq!(texts.len(), 2);
        assert!(texts[0].starts_with("<system-reminder reason=\"rule_violation\" rule=\"soft\""));
        assert_eq!(texts[1], "done");
        assert_eq!(state.take_folded().len(), 1);
    }

    #[tokio::test]
    async fn 취소된_호출의_알림은_접지_않고_잠정_표시를_푼다() {
        let mut r = ast_rule("soft", "console.log($$$)");
        r.interrupt_mode = Some("never".into());
        let state = ast_state(&[r], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(state.before_hook()(before_ctx(tool.clone(), "c1", "edit", replace_edit("a.ts", "console.log(1)"), tx.clone())).await.is_none());
        let cancel = Cancel::new();
        cancel.cancel();
        let ctx = gjc_agent::AfterToolCallContext {
            assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
            tool_call: ToolCall { id: "c1".into(), name: "edit".into(), ..Default::default() },
            args: json!({}),
            result: gjc_core::ToolResult::text("done"),
            is_error: false,
            executed: true,
            thrown: false,
            cancel,
        };
        assert!(state.after_hook()(ctx).await.is_none());
        assert!(state.take_folded().is_empty());
        // 표시가 풀려 같은 규칙이 다음 호출에 다시 걸린다.
        assert!(state.before_hook()(before_ctx(tool, "c2", "edit", replace_edit("a.ts", "console.log(2)"), tx)).await.is_none());
        assert!(lock(&state.pending).per_tool.contains_key("c2"));
    }

    #[tokio::test]
    async fn 매칭_전에_취소됐으면_훅은_아무것도_하지_않는다() {
        let state = ast_state(&[ast_rule("r", "console.log($$$)")], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = before_ctx(tool, "c1", "edit", replace_edit("a.ts", "console.log(1)"), tx);
        ctx.cancel.cancel();
        assert!(state.before_hook()(ctx).await.is_none());
        assert!(!state.will_resume(false));
    }

    #[test]
    fn stream_interrupt_suppresses_later_deltas_on_same_stream_and_resumes_next_stream() {
        let mut r = rule("dup", "no bad");
        r.condition = Some(vec!["bad".into()]);
        r.repeat_mode = Some("after-gap".into());
        r.repeat_gap = Some(0);
        let state = ast_state(&[r], Default::default());
        let guard = state.guard();
        let partial = Arc::new(gjc_core::AssistantMessage::empty("api", "p", "m"));
        assert!(guard(&AssistantMessageEvent::Start { partial: partial.clone() }).is_none());
        let ev = AssistantMessageEvent::TextDelta { content_index: 0, delta: "bad".into(), partial: partial.clone() };
        // First delta interrupts this stream (#7891).
        assert!(matches!(guard(&ev), Some(gjc_agent::GuardAction::Abort(_))));
        // Replay/in-flight delta on the SAME stream is suppressed.
        assert!(guard(&ev).is_none());
        let _ = state.take_resume();
        // Next assistant stream advances sequence and matches normally again.
        assert!(guard(&AssistantMessageEvent::Start { partial: partial.clone() }).is_none());
        assert!(matches!(guard(&ev), Some(gjc_agent::GuardAction::Abort(_))));
    }

    #[tokio::test]
    async fn settled_reminders_scoped_to_generation_and_discarded_call_ids() {
        let mut soft = ast_rule("soft", "console.log($$$)");
        soft.interrupt_mode = Some("never".into());
        let hard = ast_rule("hard", "eval($$$)");
        let state = ast_state(&[soft, hard], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(edit_tool(EditMode::Replace));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        // Call c1 produces a settled soft reminder in generation 1.
        assert!(state.before_hook()(before_ctx(tool.clone(), "c1", "edit", replace_edit("a.ts", "console.log(1)"), tx.clone())).await.is_none());
        let after_ctx = gjc_agent::AfterToolCallContext {
            assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
            tool_call: ToolCall { id: "c1".into(), name: "edit".into(), ..Default::default() },
            args: json!({}),
            result: gjc_core::ToolResult::text("ok"),
            is_error: false,
            executed: true,
            thrown: false,
            cancel: Cancel::new(),
        };
        assert!(state.after_hook()(after_ctx).await.is_some());

        // Starting a new prompt clears settled reminders from generation 1 (#7838).
        state.on_prompt_start();
        assert!(state.before_hook()(before_ctx(tool.clone(), "c2", "edit", replace_edit("a.ts", "eval(1)"), tx.clone())).await.is_some());
        let inj = state.take_resume_with_discarded(Some(&HashSet::from(["c1".to_string(), "c2".to_string()]))).expect("resume");
        assert_eq!(inj.rule_names, vec!["hard"]);

        // Now test same-generation discard filtering: only discarded call ids carry over.
        let mut soft2 = ast_rule("soft2", "console.warn($$$)");
        soft2.interrupt_mode = Some("never".into());
        let hard2 = ast_rule("hard2", "debugger;");
        let state2 = ast_state(&[soft2, hard2], Default::default());
        assert!(state2.before_hook()(before_ctx(tool.clone(), "retained", "edit", replace_edit("a.ts", "console.warn(1)"), tx.clone())).await.is_none());
        let _ = state2.after_hook()(gjc_agent::AfterToolCallContext {
            assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
            tool_call: ToolCall { id: "retained".into(), name: "edit".into(), ..Default::default() },
            args: json!({}),
            result: gjc_core::ToolResult::text("ok"),
            is_error: false,
            executed: true,
            thrown: false,
            cancel: Cancel::new(),
        }).await;
        assert!(state2.before_hook()(before_ctx(tool, "interrupted", "edit", replace_edit("a.ts", "debugger;"), tx)).await.is_some());
        // `retained` is NOT in discarded_call_ids, so it is NOT re-injected (#7838 57cfeceb71).
        let inj2 = state2.take_resume_with_discarded(Some(&HashSet::from(["interrupted".to_string()]))).expect("resume");
        assert_eq!(inj2.rule_names, vec!["hard2"]);
    }

    #[tokio::test]
    async fn nested_eval_ttsr_scans_full_snapshot_blocks_interrupting_and_folds_blocked_reminder() {
        let mut r = rule("no-secret", "do not read secret");
        r.condition = Some(vec!["SECRET_TOKEN".into()]);
        r.scope = Some(vec!["tool:read".into()]);
        let state = ast_state(&[r], Default::default());
        let tool: Arc<dyn AgentTool> = Arc::new(gjc_tools::read::ReadTool::default());
        let parent_cancel = Cancel::new();
        let scope = NestedToolScope::new("eval-1", &parent_cancel);
        // Long trailing payload past incremental tail window still matches via check_snapshot (#6237/#7327).
        let long_tail = "x".repeat(4096);
        let args = json!({"path": "SECRET_TOKEN.txt", "note": long_tail});
        let err = state
            .check_nested_tool_call(&scope, "read", tool.as_ref(), &args, std::path::Path::new("/w"), &parent_cancel)
            .expect_err("interrupting nested rule must block");
        assert_eq!(err, "TTSR matched rule: no-secret");
        assert!(scope.is_cancelled());
        // Subsequent nested call in the same invalidated eval is refused even for benign args.
        let err2 = state
            .check_nested_tool_call(&scope, "read", tool.as_ref(), &json!({"path": "safe.txt"}), std::path::Path::new("/w"), &parent_cancel)
            .expect_err("invalidated scope must refuse further calls");
        assert!(err2.contains("This eval call was invalidated by an interrupting TTSR match (no-secret)"));
        // Folding on parent eval result emits the blocked-reminder template.
        let after = state
            .after_hook()(gjc_agent::AfterToolCallContext {
                assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
                tool_call: ToolCall { id: "eval-1".into(), name: "eval".into(), ..Default::default() },
                args: json!({}),
                result: gjc_core::ToolResult::text("eval finished"),
                is_error: false,
                executed: true,
                thrown: false,
                cancel: Cancel::new(),
            })
            .await
            .expect("folded blocked reminder");
        let text = match &after.content.as_ref().unwrap()[0] {
            UserContentBlock::Text(t) => t.text.as_str(),
            _ => "",
        };
        assert!(text.contains("A user-defined rule matched this nested tool call's arguments. The call was not executed because a matching rule is configured to interrupt"));
    }
}
