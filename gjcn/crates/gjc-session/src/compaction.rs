//! 컨텍스트 압축(compaction)의 계산 부분. 원본 `packages/agent/src/compaction/{compaction,utils,messages}.ts`.
//!
//! 여기 있는 것은 순수 계산이다: 임계 판단, 토큰 어림, 자를 곳 찾기, 요약 요청 글 만들기, 요약 뒤처리.
//! 모델 호출과 세션 기록은 부르는 쪽(`gjc-cli`)이 한다.
//!
//! 글자 수는 원본처럼 UTF-16 단위로 센다(JS `String.length`·`slice`).
//!
//! # 원본과 다른 점
//! - UTF-16 단위로 자른 자리가 대리 문자 쌍의 가운데면 원본은 짝 없는 앞쪽을 남긴다. 여기서는 그 글자를 넣지 않는다.
//! - 도구 인자의 JSON 글은 `serde_json`이 만든다. 소수부가 없는 실수(`1.0`)는 JS(`1`)와 다르게 적힌다.
//!
//! # 미구현
//! - 적응형 임계(`compaction.adaptive.*`, 원본 기본 꺼짐), 확장 훅(`session.compacting`, `session_before_compact`),
//!   메모리·대화록 크기에 따른 비상 압축. `handoff` 전략의 자동 인계는 `gjc-cli`의 `maintain`이 한다.
//! - 요약 요청의 `<additional-context>`에는 최근 파일 변경만 넣는다. 원본은 목표·활성 스킬·열린 할 일·워크플로 복구 정보도 넣는다.
//! - 추론 단계가 `minLevel`~`maxLevel` 범위로만 적힌 모델(`levels` 없음)은 유지보수 호출에 추론 강도를 싣지 않는다.
//! - 더 큰 모델로 올리기(context promotion). 원본은 압축보다 먼저 해 본다(도구 출력 가지치기는 `pruning`, 덜어 내기는 `evict`).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeSet;

use gjc_core::{AssistantContent, Effort, Message, Model, StopReason, ToolSpec, Usage, UserContent, UserContentBlock};
use serde_json::{Value, json};

use crate::session::SessionEntry;

/// 원본 `SUMMARIZATION_SYSTEM_PROMPT`.
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = include_str!("../prompts/summarization-system.md");
const SUMMARIZATION_PROMPT: &str = include_str!("../prompts/compaction-summary.md");
const UPDATE_SUMMARIZATION_PROMPT: &str = include_str!("../prompts/compaction-update-summary.md");
const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = include_str!("../prompts/compaction-turn-prefix.md");

/// 기본 임계의 상한(원본 `DEFAULT_AUTO_THRESHOLD_CEILING_TOKENS`).
pub const DEFAULT_AUTO_THRESHOLD_CEILING_TOKENS: u64 = 300_000;
/// 이미지 한 장의 토큰 어림값(원본 `IMAGE_TOKEN_ESTIMATE`).
pub const IMAGE_TOKEN_ESTIMATE: u64 = 1200;
const TOKEN_CORRECTION_MIN_RATIO: f64 = 0.5;
const TOKEN_CORRECTION_MAX_RATIO: f64 = 2.0;
const TOOL_RESULT_MAX_CHARS: usize = 2000;
const FILE_OPERATION_SUMMARY_LIMIT: usize = 20;
const SUMMARY_FENCE_OPEN: &str = "<untrusted-content>\n";
const SUMMARY_FENCE_CLOSE: &str = "\n</untrusted-content>";

/// 요약 시스템 프롬프트(렌더 결과: 끝 공백 없음).
pub fn summarization_system_prompt() -> &'static str {
    SUMMARIZATION_SYSTEM_PROMPT.trim_end()
}

// ───────────────────────── 설정과 임계 ─────────────────────────

/// 원본 `compaction.strategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    ContextFull,
    Handoff,
    Off,
}

/// 원본 `compaction.adaptive.*`(`AdaptiveCompactionOptions`): 호출 빈도가 높으면 임계를 낮춘다.
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptiveOptions {
    pub enabled: bool,
    pub base_threshold_percent: f64,
    pub aggression: f64,
    /// 분 단위 창(원본 `turnWindow`).
    pub turn_window: f64,
    pub min_threshold_percent: f64,
}

impl Default for AdaptiveOptions {
    fn default() -> Self {
        Self { enabled: false, base_threshold_percent: 85.0, aggression: 0.15, turn_window: 15.0, min_threshold_percent: 50.0 }
    }
}

/// 원본 `AdaptiveCompactionDecisionState`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptiveDecisionState {
    pub turns_since_compact: u64,
    pub calls_in_window: u64,
    pub last_context_tokens: u64,
}

/// 원본 `AdaptiveCompactionTracker`(`agent/src/compaction/adaptive.ts`): 마지막 압축 뒤 호출 수와 창 안의 호출 수.
#[derive(Debug, Clone)]
pub struct AdaptiveTracker {
    window_ms: u64,
    turns_since_compact: u64,
    calls_in_window: u64,
    window_start: u64,
    last_context_tokens: u64,
}

impl AdaptiveTracker {
    pub fn new(now_ms: u64) -> Self {
        Self { window_ms: 60_000, turns_since_compact: 0, calls_in_window: 0, window_start: now_ms, last_context_tokens: 0 }
    }

    /// 원본 `setWindowMs`: 창이 바뀌면 창 안 호출 수를 새로 센다.
    pub fn set_window_ms(&mut self, window_ms: f64, now_ms: u64) {
        if !window_ms.is_finite() {
            return;
        }
        let next = window_ms.max(1.0) as u64;
        if next == self.window_ms {
            return;
        }
        self.window_ms = next;
        self.window_start = now_ms;
        self.calls_in_window = 0;
    }

    /// 원본 `reset`(창 길이는 그대로 둔다).
    pub fn reset(&mut self, now_ms: u64) {
        let window_ms = self.window_ms;
        *self = Self::new(now_ms);
        self.window_ms = window_ms;
    }

    /// 원본 `recordCall`.
    pub fn record_call(&mut self, context_tokens: u64, now_ms: u64) {
        self.turns_since_compact += 1;
        if now_ms.saturating_sub(self.window_start) >= self.window_ms {
            self.window_start = now_ms;
            self.calls_in_window = 0;
        }
        self.calls_in_window += 1;
        self.last_context_tokens = context_tokens;
    }

    /// 원본 `recordCompact`.
    pub fn record_compact(&mut self, context_tokens: u64, now_ms: u64) {
        self.turns_since_compact = 0;
        self.calls_in_window = 0;
        self.window_start = now_ms;
        self.last_context_tokens = context_tokens;
    }

    pub fn decision_state(&self) -> AdaptiveDecisionState {
        AdaptiveDecisionState { turns_since_compact: self.turns_since_compact, calls_in_window: self.calls_in_window, last_context_tokens: self.last_context_tokens }
    }
}

/// 원본 `computeAdaptiveThresholdPercent`.
pub fn compute_adaptive_threshold_percent(base_percent: f64, context_tokens: u64, context_window: u64, state: Option<&AdaptiveDecisionState>, options: &AdaptiveOptions) -> f64 {
    let clamped_base = if base_percent.is_finite() { base_percent.clamp(1.0, 99.0) } else { 85.0 };
    if !options.enabled {
        return base_percent;
    }
    let Some(state) = state else { return clamped_base };
    if context_window == 0 || !options.turn_window.is_finite() || options.turn_window <= 0.0 {
        return clamped_base;
    }
    let fill_ratio = context_tokens as f64 / context_window as f64;
    if fill_ratio < clamped_base / 100.0 * 0.7 {
        return clamped_base;
    }
    if state.turns_since_compact <= 3 {
        return clamped_base;
    }
    let window_turns = (options.turn_window * 4.0).max(1.0);
    let intensity = (state.calls_in_window as f64 / window_turns).min(1.0);
    let aggression = if options.aggression.is_finite() { options.aggression.clamp(0.0, 1.0) } else { 0.0 };
    let configured_min = if options.min_threshold_percent.is_finite() { options.min_threshold_percent.max(1.0) } else { clamped_base * 0.5 };
    let min_percent = clamped_base.min(configured_min);
    let lowered = clamped_base - (clamped_base - min_percent) * aggression * intensity;
    js_round(lowered).clamp(1.0, 99.0)
}

/// 원본 `CompactionSettings`. 기본값은 `DEFAULT_COMPACTION_SETTINGS`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionSettings {
    pub enabled: bool,
    pub strategy: Strategy,
    /// 0 이하면 쓰지 않는다.
    pub threshold_percent: f64,
    /// 0 이하면 쓰지 않는다.
    pub threshold_tokens: f64,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
    pub auto_continue: bool,
    /// 원본 `compaction.maintenancePruningEnabled`(기본 꺼짐): 임계 아래에서도 증거 게이트를 넘으면 도구 출력을 가지친다.
    pub maintenance_pruning_enabled: bool,
    /// 원본 `compaction.maintenancePruningMinSavingsTokens`(기본 8000).
    pub maintenance_pruning_min_savings_tokens: u64,
    /// 원본 `compaction.remoteEnabled`(기본 참): OpenAI·Codex 모델의 원격 압축과 일반 원격 끝점을 켠다.
    pub remote_enabled: bool,
    /// 원본 `compaction.remoteEndpoint`(전역 설정만): `{systemPrompt, prompt}`를 받는 자체 호스트 요약 끝점.
    pub remote_endpoint: Option<String>,
    /// 원본 `compaction.handoffPromptExtension`: 인계 문서 요청에 덧붙이는 글(빈 글은 없음).
    pub handoff_prompt_extension: Option<String>,
    /// 원본 `compaction.adaptive.*`.
    pub adaptive: AdaptiveOptions,
    /// 원본 `adaptiveState`: 임계 검사 때만 싣는다(`prepareCompaction`에는 싣지 않는다).
    pub adaptive_state: Option<AdaptiveDecisionState>,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self { enabled: true, strategy: Strategy::ContextFull, threshold_percent: -1.0, threshold_tokens: -1.0, reserve_tokens: 16384, keep_recent_tokens: 20000, auto_continue: true, maintenance_pruning_enabled: false, maintenance_pruning_min_savings_tokens: 8000, remote_enabled: true, remote_endpoint: None, handoff_prompt_extension: None, adaptive: AdaptiveOptions::default(), adaptive_state: None }
    }
}

impl CompactionSettings {
    /// 병합된 설정의 `compaction` 묶음에서 읽는다. 없는 키는 원본 기본값이다.
    pub fn from_settings(settings: &crate::Settings) -> Self {
        let d = Self::default();
        let number = |key: &str| settings.get(key).and_then(Value::as_f64).filter(|v| v.is_finite());
        let tokens = |key: &str, fallback: u64| number(key).filter(|v| *v >= 0.0).map_or(fallback, |v| v as u64);
        Self {
            enabled: settings.get_bool("compaction.enabled").unwrap_or(d.enabled),
            strategy: match settings.get_str("compaction.strategy") {
                Some("handoff") => Strategy::Handoff,
                Some("off") => Strategy::Off,
                _ => Strategy::ContextFull,
            },
            threshold_percent: number("compaction.thresholdPercent").unwrap_or(d.threshold_percent),
            threshold_tokens: number("compaction.thresholdTokens").unwrap_or(d.threshold_tokens),
            reserve_tokens: tokens("compaction.reserveTokens", d.reserve_tokens),
            keep_recent_tokens: tokens("compaction.keepRecentTokens", d.keep_recent_tokens),
            auto_continue: settings.get_bool("compaction.autoContinue").unwrap_or(d.auto_continue),
            maintenance_pruning_enabled: settings.get_bool("compaction.maintenancePruningEnabled").unwrap_or(d.maintenance_pruning_enabled),
            maintenance_pruning_min_savings_tokens: tokens("compaction.maintenancePruningMinSavingsTokens", d.maintenance_pruning_min_savings_tokens),
            remote_enabled: settings.get_bool("compaction.remoteEnabled").unwrap_or(d.remote_enabled),
            remote_endpoint: settings.get_str("compaction.remoteEndpoint").map(str::to_string),
            handoff_prompt_extension: settings.get_str("compaction.handoffPromptExtension").filter(|t| !t.is_empty()).map(str::to_string),
            adaptive: AdaptiveOptions {
                enabled: settings.get_bool("compaction.adaptive.enabled").unwrap_or(false),
                base_threshold_percent: number("compaction.adaptive.baseThresholdPercent").unwrap_or(d.adaptive.base_threshold_percent),
                aggression: number("compaction.adaptive.aggression").unwrap_or(d.adaptive.aggression),
                turn_window: number("compaction.adaptive.turnWindow").unwrap_or(d.adaptive.turn_window),
                min_threshold_percent: number("compaction.adaptive.minThresholdPercent").unwrap_or(d.adaptive.min_threshold_percent),
            },
            adaptive_state: None,
        }
    }
}

/// 원본 `effectiveReserveTokens`: 창의 15%, 설정한 예약, 모델의 출력 예약 가운데 가장 큰 값.
pub fn effective_reserve_tokens(context_window: u64, settings: &CompactionSettings, max_output_tokens: u64) -> u64 {
    let fifteen = (context_window as f64 * 0.15).floor() as u64;
    fifteen.max(settings.reserve_tokens).max(max_output_tokens)
}

/// 원본 `isDefaultAutoThresholdCeilingApplied`.
pub fn is_default_ceiling_applied(context_window: u64, settings: &CompactionSettings) -> bool {
    if settings.threshold_tokens > 0.0 || settings.threshold_percent > 0.0 || settings.adaptive.enabled {
        return false;
    }
    context_window.saturating_sub(effective_reserve_tokens(context_window, settings, 0)) > DEFAULT_AUTO_THRESHOLD_CEILING_TOKENS
}

/// 원본 `resolveThresholdTokens`. 예약이 창보다 크면 음수가 될 수 있어 부호 있는 수로 돌려준다.
/// `context_tokens`가 없으면 적응형 판정은 상태의 마지막 컨텍스트 토큰을 쓴다(원본 `adaptiveContextTokens`).
pub fn resolve_threshold_tokens(context_window: u64, settings: &CompactionSettings, max_output_tokens: u64, context_tokens: Option<u64>) -> i64 {
    let window = context_window as i64;
    if settings.threshold_tokens > 0.0 {
        return (window - 1).min((settings.threshold_tokens.max(1.0)) as i64);
    }
    let adaptive = &settings.adaptive;
    let state = settings.adaptive_state.as_ref();
    let tokens = context_tokens.or(state.map(|s| s.last_context_tokens)).unwrap_or(0);
    if settings.threshold_percent <= 0.0 {
        if !adaptive.enabled {
            let reserve = effective_reserve_tokens(context_window, settings, max_output_tokens) as i64;
            return (window - reserve).min(DEFAULT_AUTO_THRESHOLD_CEILING_TOKENS as i64);
        }
        let base = if adaptive.base_threshold_percent.is_finite() { adaptive.base_threshold_percent.clamp(1.0, 99.0) } else { 85.0 };
        let percent = compute_adaptive_threshold_percent(base, tokens, context_window, state, adaptive);
        return (context_window as f64 * (percent / 100.0)).floor() as i64;
    }
    let clamped = settings.threshold_percent.clamp(1.0, 99.0);
    let percent = if adaptive.enabled { compute_adaptive_threshold_percent(adaptive.base_threshold_percent, tokens, context_window, state, adaptive) } else { clamped };
    (context_window as f64 * (percent / 100.0)).floor() as i64
}

/// 원본 `shouldCompact`.
pub fn should_compact(context_tokens: u64, context_window: u64, settings: &CompactionSettings, max_output_tokens: u64) -> bool {
    if !settings.enabled || settings.strategy == Strategy::Off || context_window == 0 {
        return false;
    }
    context_tokens as i64 > resolve_threshold_tokens(context_window, settings, max_output_tokens, Some(context_tokens))
}

/// 원본 `calculateContextTokens`: `totalTokens`가 0이면 구성 요소의 합.
pub fn context_tokens_of_usage(usage: &Value) -> u64 {
    let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    match n("totalTokens") {
        0 => n("input") + n("output") + n("cacheRead") + n("cacheWrite"),
        total => total,
    }
}

// ───────────────────────── 토큰 어림 ─────────────────────────

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// 앞에서 UTF-16 단위 `n`개까지.
fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        if units + c.len_utf16() > n {
            return s.get(..i).unwrap_or(s);
        }
        units += c.len_utf16();
    }
    s
}

/// 뒤에서 UTF-16 단위 `n`개까지.
fn utf16_suffix(s: &str, n: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in s.char_indices().rev() {
        if units + c.len_utf16() > n {
            return s.get(i + c.len_utf8()..).unwrap_or("");
        }
        units += c.len_utf16();
    }
    s
}

/// 원본 `tokenDenseCharWeight`의 범위: 한 글자가 토큰 하나쯤 되는 CJK 블록.
fn is_token_dense(c: u32) -> bool {
    matches!(c,
        0x1100..=0x11ff | 0x3000..=0x303f | 0x3040..=0x30ff | 0x3130..=0x318f | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef)
}

/// 원본 `estimateTextTokensHeuristic`: 조밀한 글자는 1토큰, 나머지는 UTF-16 단위 4개당 1토큰. 조각 전체를 더한 뒤 올림한다.
pub fn estimate_text_tokens<S: AsRef<str>>(fragments: &[S]) -> u64 {
    let mut dense = 0u64;
    let mut other = 0u64;
    for fragment in fragments {
        for c in fragment.as_ref().chars() {
            if c.len_utf16() == 2 {
                // 대리 문자 반쪽마다 0.5: 보충 평면 글자 하나가 1토큰이고, UTF-16 단위 2개는 나머지에서 빠진다.
                dense += 1;
            } else if is_token_dense(c as u32) {
                dense += 1;
            } else {
                other += 1;
            }
        }
    }
    dense + other.div_ceil(4)
}

/// 원본 `collectMessageFragments`: 메시지에서 토큰을 셀 글 조각과 고정 추가분(이미지)을 모은다.
fn collect_fragments(message: &Value) -> (Vec<String>, u64) {
    let mut fragments = Vec::new();
    let mut extra = 0u64;
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let push_text_blocks = |content: Option<&Value>, fragments: &mut Vec<String>, extra: &mut u64, images: bool| match content {
        Some(Value::String(s)) => fragments.push(s.clone()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            fragments.push(t.to_string());
                        }
                    }
                    Some("image") if images => *extra += IMAGE_TOKEN_ESTIMATE,
                    _ => {}
                }
            }
        }
        _ => {}
    };
    match role {
        "bashExecution" => {
            for key in ["command", "output"] {
                if let Some(s) = message.get(key).and_then(Value::as_str) {
                    fragments.push(s.to_string());
                }
            }
        }
        "user" | "custom" => push_text_blocks(message.get("content"), &mut fragments, &mut extra, false),
        "assistant" => {
            for block in message.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => fragments.push(block.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                    Some("thinking") => fragments.push(block.get("thinking").and_then(Value::as_str).unwrap_or("").to_string()),
                    Some("toolCall") => {
                        fragments.push(block.get("name").and_then(Value::as_str).unwrap_or("").to_string());
                        fragments.push(block.get("arguments").map_or_else(|| "null".to_string(), Value::to_string));
                    }
                    _ => {}
                }
            }
        }
        "hookMessage" | "toolResult" => push_text_blocks(message.get("content"), &mut fragments, &mut extra, true),
        "branchSummary" | "compactionSummary" => {
            if let Some(s) = message.get("summary").and_then(Value::as_str) {
                fragments.push(s.to_string());
            }
        }
        _ => {}
    }
    (fragments, extra)
}

/// 원본 `estimateMessageTokensHeuristic`(세션에 적힌 모양의 메시지).
pub fn estimate_message_tokens(message: &Value) -> u64 {
    let (fragments, extra) = collect_fragments(message);
    extra + estimate_text_tokens(&fragments)
}

/// 원본 `getMessageFromEntry`: 엔트리가 컨텍스트에 내는 메시지(세션에 적힌 모양).
fn message_of_entry(entry: &SessionEntry) -> Option<Value> {
    match entry.kind.as_str() {
        "message" => entry.field("message").cloned(),
        "custom_message" => Some(json!({"role": "custom", "content": entry.field("content").cloned().unwrap_or(Value::Null)})),
        "branch_summary" => Some(json!({"role": "branchSummary", "summary": entry.field("summary").cloned().unwrap_or(Value::Null)})),
        _ => None,
    }
}

/// 원본 `estimateEntryTokens`.
pub fn estimate_entry_tokens(entry: &SessionEntry) -> u64 {
    message_of_entry(entry).map_or(0, |m| estimate_message_tokens(&m))
}

fn entry_role(entry: &SessionEntry) -> Option<&str> {
    if entry.kind != "message" {
        return None;
    }
    entry.field("message").and_then(|m| m.get("role")).and_then(Value::as_str)
}

// ───────────────────────── 자를 곳 ─────────────────────────

/// 원본 `CutPointResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CutPoint {
    pub first_kept_entry_index: usize,
    /// 턴 가운데를 자를 때 그 턴을 연 엔트리.
    pub turn_start_index: Option<usize>,
    pub is_split_turn: bool,
}

/// 원본 `findValidCutPoints`: 도구 결과 앞에서는 자르지 않는다.
fn valid_cut_points(entries: &[&SessionEntry], start: usize, end: usize) -> Vec<usize> {
    (start..end)
        .filter(|i| {
            entries.get(*i).is_some_and(|e| {
                matches!(entry_role(e), Some("bashExecution" | "hookMessage" | "branchSummary" | "compactionSummary" | "user" | "assistant"))
                    || matches!(e.kind.as_str(), "branch_summary" | "custom_message")
            })
        })
        .collect()
}

/// 원본 `findTurnStartIndex`.
fn turn_start_index(entries: &[&SessionEntry], entry_index: usize, start: usize) -> Option<usize> {
    (start..=entry_index).rev().find(|i| {
        entries
            .get(*i)
            .is_some_and(|e| matches!(e.kind.as_str(), "branch_summary" | "custom_message") || matches!(entry_role(e), Some("user" | "bashExecution")))
    })
}

/// 원본 `findCutPoint`: 뒤에서부터 어림 토큰을 더해 `keep_recent_tokens`에 닿은 자리의, 같거나 뒤에 있는 첫 유효 지점에서 자른다.
pub fn find_cut_point(entries: &[&SessionEntry], start: usize, end: usize, keep_recent_tokens: u64) -> CutPoint {
    let cut_points = valid_cut_points(entries, start, end);
    let Some(&first_cut) = cut_points.first() else {
        return CutPoint { first_kept_entry_index: start, turn_start_index: None, is_split_turn: false };
    };
    let mut cut_index = first_cut;
    let mut accumulated = 0u64;
    for i in (start..end).rev() {
        accumulated += entries.get(i).map_or(0, |e| estimate_entry_tokens(e));
        if accumulated >= keep_recent_tokens {
            cut_index = cut_points.iter().copied().find(|c| *c >= i).or(cut_points.last().copied()).unwrap_or(first_cut);
            break;
        }
    }
    // 자를 곳 바로 앞의 메시지 아닌 엔트리(설정 변경 등)는 남기는 쪽에 넣는다.
    while cut_index > start {
        match entries.get(cut_index - 1) {
            Some(prev) if prev.kind != "compaction" && prev.kind != "message" => cut_index -= 1,
            _ => break,
        }
    }
    let is_user = entries.get(cut_index).is_some_and(|e| entry_role(e) == Some("user"));
    let turn_start = if is_user { None } else { turn_start_index(entries, cut_index, start) };
    CutPoint { first_kept_entry_index: cut_index, turn_start_index: turn_start, is_split_turn: !is_user && turn_start.is_some() }
}

// ───────────────────────── 파일 연산 ─────────────────────────

/// 원본 `FileOperations`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileOps {
    pub read: BTreeSet<String>,
    pub written: BTreeSet<String>,
    pub edited: BTreeSet<String>,
}

/// 원본 `extractFileOpsFromMessage`: assistant 메시지의 read·write·edit 호출에서 `path`를 모은다.
pub(crate) fn extract_file_ops(message: &Value, ops: &mut FileOps) {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    for block in message.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
        if block.get("type").and_then(Value::as_str) != Some("toolCall") {
            continue;
        }
        let Some(path) = block.get("arguments").and_then(|a| a.get("path")).and_then(Value::as_str).filter(|p| !p.is_empty()) else { continue };
        match block.get("name").and_then(Value::as_str) {
            Some("read") => ops.read.insert(path.to_string()),
            Some("write") => ops.written.insert(path.to_string()),
            Some("edit") => ops.edited.insert(path.to_string()),
            _ => false,
        };
    }
}

/// JS `Array.prototype.sort()`의 기본 순서(UTF-16 단위 비교).
fn js_string_order(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// 원본 `computeFileLists`: `(읽기만 한 파일, 고친 파일)`.
pub fn compute_file_lists(ops: &FileOps) -> (Vec<String>, Vec<String>) {
    let modified: BTreeSet<&String> = ops.edited.iter().chain(ops.written.iter()).collect();
    let mut read_only: Vec<String> = ops.read.iter().filter(|f| !modified.contains(f)).cloned().collect();
    let mut modified_files: Vec<String> = modified.into_iter().cloned().collect();
    read_only.sort_by(|a, b| js_string_order(a, b));
    modified_files.sort_by(|a, b| js_string_order(a, b));
    (read_only, modified_files)
}

fn truncate_file_list(files: &[String]) -> Vec<String> {
    if files.len() <= FILE_OPERATION_SUMMARY_LIMIT {
        return files.to_vec();
    }
    let mut out: Vec<String> = files.iter().take(FILE_OPERATION_SUMMARY_LIMIT).cloned().collect();
    out.push(format!("… ({} more files omitted)", files.len() - FILE_OPERATION_SUMMARY_LIMIT));
    out
}

/// 원본 `formatFileOperations`(`prompts/file-operations.md`). 목록은 글자 그대로의 `\n`(역슬래시와 n)으로 잇는다:
/// 원본 템플릿의 `{{join readFiles "\n"}}`에서 따옴표 안의 `\n`이 풀리지 않기 때문이다(실측).
pub fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    let block = |tag: &str, files: &[String]| format!("<{tag}>\n{}\n</{tag}>", truncate_file_list(files).join("\\n"));
    let mut blocks = Vec::new();
    if !read_files.is_empty() {
        blocks.push(block("read-files", read_files));
    }
    if !modified_files.is_empty() {
        blocks.push(block("modified-files", modified_files));
    }
    blocks.join("\n")
}

/// `<tag>…</tag>`와 뒤따르는 공백을 지운다(원본 `/<tag>[\s\S]*?<\/tag>\s*/g`).
fn strip_tag_blocks(text: &str, tag: &str) -> String {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let Some(end) = rest.get(start..).and_then(|r| r.find(&close)).map(|e| start + e + close.len()) else { break };
        out.push_str(rest.get(..start).unwrap_or(""));
        rest = rest.get(end..).unwrap_or("").trim_start_matches(is_js_whitespace);
    }
    out.push_str(rest);
    out
}

/// JS 정규식 `\s`와 `String.prototype.trim`이 공백으로 보는 글자.
fn is_js_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// 원본 `upsertFileOperations`: 요약에 있던 파일 목록 블록을 지우고 새 목록을 붙인다.
pub fn upsert_file_operations(summary: &str, read_files: &[String], modified_files: &[String]) -> String {
    let stripped = strip_tag_blocks(&strip_tag_blocks(summary, "read-files"), "modified-files");
    let base = stripped.trim_end_matches(is_js_whitespace);
    let operations = format_file_operations(read_files, modified_files);
    match (base.is_empty(), operations.is_empty()) {
        (_, true) => base.to_string(),
        (true, false) => operations,
        (false, false) => format!("{base}\n\n{operations}"),
    }
}

/// 원본 `deriveShortSummary`: 첫 문단. 2000자를 넘으면 1999자에서 자르고 `…`을 붙인다.
pub fn derive_short_summary(summary: &str) -> String {
    let trimmed = summary.trim_matches(is_js_whitespace);
    // `/\n\s*\n/`의 첫 일치 앞까지.
    let mut end = trimmed.len();
    for (i, _) in trimmed.match_indices('\n') {
        let after = trimmed.get(i + 1..).unwrap_or("");
        let gap = after.trim_start_matches(is_js_whitespace);
        if after.get(..after.len() - gap.len()).is_some_and(|ws| ws.contains('\n')) {
            end = i;
            break;
        }
    }
    let first = trimmed.get(..end).unwrap_or(trimmed);
    if utf16_len(first) <= 2000 { first.to_string() } else { format!("{}…", utf16_prefix(first, 1999)) }
}

// ───────────────────────── 준비 ─────────────────────────

/// 원본 `CompactionPreparation`. 메시지 대신 경로 엔트리의 구간을 돌려준다(부르는 쪽이 LLM 메시지로 바꾼다).
#[derive(Debug, Clone, PartialEq)]
pub struct Preparation {
    pub first_kept_entry_id: String,
    /// 요약하고 버릴 엔트리 구간(경로 색인).
    pub summarize: std::ops::Range<usize>,
    /// 턴 가운데를 자를 때 그 턴의 앞부분 구간. 아니면 빈 구간.
    pub turn_prefix: std::ops::Range<usize>,
    pub is_split_turn: bool,
    pub tokens_before: u64,
    pub previous_summary: Option<String>,
    pub previous_preserve_data: Option<Value>,
    pub file_ops: FileOps,
    /// 자를 곳을 찾을 때 실제로 쓴 남길 토큰 수(보정 뒤).
    pub keep_recent_tokens_corrected: u64,
}

/// 원본 `PrepareCompactionOptions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrepareOptions {
    pub context_window: Option<u64>,
    /// 어림과 실제 토큰의 비(실제 ÷ 어림). 0.5~2로 묶어 쓴다.
    pub token_correction_ratio: Option<f64>,
}

fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// 원본 `resolveThresholdSafeKeepRecentTokens`.
fn threshold_safe_keep_recent_tokens(context_window: u64, settings: &CompactionSettings) -> i64 {
    let threshold = resolve_threshold_tokens(context_window, settings, 0, None);
    let reserve = effective_reserve_tokens(context_window, settings, 0) as i64;
    let headroom = if is_default_ceiling_applied(context_window, settings) { reserve.min((threshold as f64 * 0.5).floor() as i64) } else { reserve };
    (threshold - headroom).max(1)
}

/// 원본 `prepareCompaction`. 줄일 것이 없으면 `None`.
pub fn prepare_compaction(path: &[&SessionEntry], settings: &CompactionSettings, options: PrepareOptions) -> Option<Preparation> {
    if path.last().is_some_and(|e| e.kind == "compaction") {
        return None;
    }
    let prev_compaction = path.iter().rposition(|e| e.kind == "compaction");
    let boundary_start = prev_compaction.map_or(0, |i| i + 1);
    let boundary_end = path.len();

    // 원본 `getLastAssistantUsage`: 중단·오류가 아닌 마지막 assistant의 사용량.
    let tokens_before = path
        .iter()
        .rev()
        .filter(|e| entry_role(e) == Some("assistant"))
        .filter_map(|e| e.field("message"))
        .find(|m| !matches!(m.get("stopReason").and_then(Value::as_str), Some("aborted" | "error")) && m.get("usage").is_some_and(Value::is_object))
        .and_then(|m| m.get("usage"))
        .map_or(0, context_tokens_of_usage);

    let configured = settings.keep_recent_tokens as i64;
    let window = options.context_window.filter(|w| *w > 1);
    let threshold_safe = window.map_or(configured, |w| threshold_safe_keep_recent_tokens(w, settings));
    let keep_recent = configured.min(threshold_safe);
    // 66k 이상의 창은 창의 30%까지 남긴다. 그보다 작은 창은 고정 값이다.
    let scaled = match window {
        Some(w) if w >= 66_000 => threshold_safe.min(keep_recent.max((w as f64 * 0.3).floor() as i64)),
        _ => keep_recent,
    };
    let ratio = options.token_correction_ratio.filter(|r| r.is_finite() && *r > 0.0).map_or(1.0, |r| r.clamp(TOKEN_CORRECTION_MIN_RATIO, TOKEN_CORRECTION_MAX_RATIO));
    let history_tokens: i64 = path.get(boundary_start..boundary_end).unwrap_or_default().iter().map(|e| estimate_entry_tokens(e) as i64).sum();
    let ceiling = window.is_some_and(|w| is_default_ceiling_applied(w, settings));
    let keep_floor = if ceiling { keep_recent } else { configured };
    let effective = if keep_floor > history_tokens {
        keep_floor
    } else if scaled > keep_recent && scaled > history_tokens {
        keep_recent
    } else {
        scaled
    };
    let corrected = js_round(effective as f64 / ratio).max(1.0) as i64;
    let corrected = match window {
        Some(w) if ceiling => corrected.min(resolve_threshold_tokens(w, settings, 0, None) - 1),
        _ => corrected,
    };
    let keep_recent_tokens_corrected = corrected.max(0) as u64;

    let cut = find_cut_point(path, boundary_start, boundary_end, keep_recent_tokens_corrected);
    let first_kept_entry_id = path.get(cut.first_kept_entry_index).map(|e| e.id.clone()).filter(|id| !id.is_empty())?;
    let history_end = match (cut.is_split_turn, cut.turn_start_index) {
        (true, Some(turn_start)) => turn_start,
        _ => cut.first_kept_entry_index,
    };
    let has_message = |range: std::ops::Range<usize>| path.get(range).unwrap_or_default().iter().any(|e| message_of_entry(e).is_some());
    let summarize = boundary_start..history_end.max(boundary_start);
    let turn_prefix = match (cut.is_split_turn, cut.turn_start_index) {
        (true, Some(turn_start)) => turn_start..cut.first_kept_entry_index,
        _ => 0..0,
    };
    if !has_message(summarize.clone()) && !has_message(turn_prefix.clone()) {
        return None;
    }

    let previous = prev_compaction.and_then(|i| path.get(i));
    let mut file_ops = FileOps::default();
    // 앞선 압축이 남긴 파일 목록을 이어받는다(확장이 만든 압축은 제외).
    if let Some(prev) = previous
        && prev.field("fromExtension").and_then(Value::as_bool) != Some(true)
        && let Some(details) = prev.field("details")
    {
        let list = |key: &str| details.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
        file_ops.read.extend(list("readFiles"));
        file_ops.edited.extend(list("modifiedFiles"));
    }
    for range in [summarize.clone(), turn_prefix.clone()] {
        for entry in path.get(range).unwrap_or_default() {
            if let Some(message) = message_of_entry(entry) {
                extract_file_ops(&message, &mut file_ops);
            }
        }
    }

    Some(Preparation {
        first_kept_entry_id,
        summarize,
        turn_prefix,
        is_split_turn: cut.is_split_turn,
        tokens_before,
        previous_summary: previous.and_then(|p| p.field("summary")).and_then(Value::as_str).map(str::to_string),
        previous_preserve_data: previous.and_then(|p| p.field("preserveData")).cloned(),
        file_ops,
        keep_recent_tokens_corrected,
    })
}

// ───────────────────────── 요약 요청 글 ─────────────────────────

fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let len = utf16_len(text);
    if len <= max_chars {
        return text.to_string();
    }
    format!("{}\n\n[... {} more characters truncated]", utf16_prefix(text, max_chars), len - max_chars)
}

fn user_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(s) => s.clone(),
        UserContent::Blocks(blocks) => blocks_text(blocks),
    }
}

fn blocks_text(blocks: &[UserContentBlock]) -> String {
    blocks.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect()
}

/// 원본 `serializeConversation`: 모델이 대화를 이어 쓰지 않도록 메시지를 글로 푼다. 도구 결과는 2000자에서 자른다.
pub fn serialize_conversation(messages: &[Message]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in messages {
        match message {
            Message::User(user) => {
                let content = user_text(&user.content);
                if !content.is_empty() {
                    parts.push(format!("[User]: {content}"));
                }
            }
            Message::Assistant(assistant) => {
                let (mut reasoning_summary, mut text, mut calls) = (Vec::new(), Vec::new(), Vec::new());
                // #8205/#8253: 사고 원문과 redactedThinking은 요약 요청에 넣지 않는다(Anthropic reasoning_extraction 거절 방지).
                // OpenAI Responses 프로토콜의 공급자 게시 추론 요약(`provenance: "summary" | "mixed"`)만 유지한다.
                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(t) => {
                            if let Some(summary) = gjc_ai::remote_compaction::provider_reasoning_summary(t, &assistant.api) {
                                reasoning_summary.push(summary);
                            }
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                        AssistantContent::Text(t) => text.push(t.text.as_str()),
                        AssistantContent::ToolCall(call) => {
                            let args = call.arguments.as_object().map(|o| o.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                            calls.push(format!("{}({args})", call.name));
                        }
                    }
                }
                if !reasoning_summary.is_empty() {
                    parts.push(format!("[Assistant reasoning summary]: {}", reasoning_summary.join("\n")));
                }
                if !text.is_empty() {
                    parts.push(format!("[Assistant]: {}", text.join("\n")));
                }
                if !calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
            Message::ToolResult(result) => {
                let content = blocks_text(&result.content);
                if !content.is_empty() {
                    parts.push(format!("[Tool result]: {}", truncate_for_summary(&content, TOOL_RESULT_MAX_CHARS)));
                }
            }
            Message::Developer(_) => {}
        }
    }
    parts.join("\n\n")
}

/// 원본 `boundConversationTextForSummary`: 요약 요청이 모델 창에 들어가도록 대화 글의 가운데를 덜어 낸다.
pub fn bound_conversation_text_for_summary(text: &str, context_window: u64, output_max_tokens: u64) -> String {
    if context_window == 0 {
        return text.to_string();
    }
    const OVERHEAD_TOKENS: f64 = 4096.0;
    const SAFETY_FACTOR: f64 = 0.6;
    let budget = ((context_window as f64 - output_max_tokens as f64 - OVERHEAD_TOKENS) * SAFETY_FACTOR).floor();
    if budget <= 0.0 {
        return String::new();
    }
    let budget = budget as u64;
    let total_tokens = estimate_text_tokens(&[text]);
    if total_tokens <= budget {
        return text.to_string();
    }
    let total_len = utf16_len(text);
    let assemble = |head: &str, tail: &str| {
        let elided = total_len - utf16_len(head) - utf16_len(tail);
        format!("{head}\n\n[... {elided} characters of older conversation elided so this summarization request fits within the model context window ...]\n\n{tail}")
    };
    let fits = |candidate: &str| estimate_text_tokens(&[candidate]) <= budget;
    // 글의 실제 토큰 밀도로 글자 예산을 잡고, 조립한 글이 예산에 들 때까지 줄인다.
    let chars_per_token = total_len as f64 / total_tokens as f64;
    let mut budget_chars = (budget as f64 * chars_per_token).floor() as usize;
    for _ in 0..12 {
        if budget_chars == 0 {
            break;
        }
        let head_chars = (budget_chars as f64 * 0.35).floor() as usize;
        let tail_chars = budget_chars - head_chars;
        let assembled = assemble(utf16_prefix(text, head_chars), utf16_suffix(text, tail_chars));
        if fits(&assembled) {
            return assembled;
        }
        budget_chars = (budget_chars as f64 * 0.8).floor() as usize;
    }
    let bare = assemble("", "");
    if fits(&bare) { bare } else { String::new() }
}

/// 대소문자를 가리지 않고 `</tag>`와 `</tag  >`를 `<\u{200b}/tag>`로 바꾼다.
fn break_closing_tag(text: &str, tag: &str) -> String {
    let needle = format!("</{tag}");
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    while let Some(found) = lower.get(at..).and_then(|rest| rest.find(&needle)).map(|p| at + p) {
        let after = found + needle.len();
        let rest = text.get(after..).unwrap_or("");
        let spaces = rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r', '\u{c}']).len();
        if rest.get(spaces..).is_some_and(|r| r.starts_with('>')) {
            out.push_str(text.get(at..found).unwrap_or(""));
            out.push_str(&format!("<\u{200b}/{tag}>"));
            at = after + spaces + 1;
        } else {
            out.push_str(text.get(at..after).unwrap_or(""));
            at = after;
        }
    }
    out.push_str(text.get(at..).unwrap_or(""));
    out
}

/// 원본 `escapeSummaryFenceClosers`: 요약 요청에 쓰는 감싸는 태그를 닫아 버릴 글을 무력화한다.
fn escape_summary_fence_closers(text: &str) -> String {
    ["untrusted-content", "conversation", "previous-summary", "summary"].iter().fold(text.to_string(), |acc, tag| break_closing_tag(&acc, tag))
}

fn clipped_summary_conversation(serialized: &str, context_window: u64, output_max_tokens: u64) -> String {
    let bounded = bound_conversation_text_for_summary(serialized, context_window, output_max_tokens);
    format!("{SUMMARY_FENCE_OPEN}{}{SUMMARY_FENCE_CLOSE}", escape_summary_fence_closers(&bounded))
}

/// 이력 요약의 출력 상한(원본 `Math.floor(0.8 * reserveTokens)`).
pub fn summary_max_tokens(settings: &CompactionSettings) -> u64 {
    (0.8 * settings.reserve_tokens as f64).floor() as u64
}

/// 턴 앞부분 요약의 출력 상한(원본 `Math.floor(0.5 * reserveTokens)`).
pub fn turn_prefix_max_tokens(settings: &CompactionSettings) -> u64 {
    (0.5 * settings.reserve_tokens as f64).floor() as u64
}

/// 원본 `generateSummary`가 보내는 사용자 글. `previous_summary`가 있으면 갱신 프롬프트를 쓴다.
pub fn summary_prompt(
    messages: &[Message],
    context_window: u64,
    settings: &CompactionSettings,
    previous_summary: Option<&str>,
    extra_context: &[String],
    custom_instructions: Option<&str>,
) -> String {
    let conversation = clipped_summary_conversation(&serialize_conversation(messages), context_window, summary_max_tokens(settings));
    let mut text = format!("<conversation>\n{conversation}\n</conversation>\n\n");
    if let Some(previous) = previous_summary.filter(|p| !p.is_empty()) {
        // #8253: 예전 직렬화기가 남긴 `[Assistant thinking]:` 이후 조각을 송신본에서만 걷어 낸다.
        let scrubbed = gjc_ai::remote_compaction::strip_legacy_thinking_parts(previous);
        let framed = format!("{SUMMARY_FENCE_OPEN}{}{SUMMARY_FENCE_CLOSE}", escape_summary_fence_closers(&scrubbed));
        text.push_str(&format!("<previous-summary>\n{framed}\n</previous-summary>\n\n"));
    }
    if !extra_context.is_empty() {
        let lines: Vec<String> = extra_context.iter().map(|line| format!("- {line}")).collect();
        text.push_str(&format!("<additional-context>\n{}\n</additional-context>\n\n", lines.join("\n")));
    }
    text.push_str(if previous_summary.is_some_and(|p| !p.is_empty()) { UPDATE_SUMMARIZATION_PROMPT.trim_end() } else { SUMMARIZATION_PROMPT.trim_end() });
    if let Some(focus) = custom_instructions.filter(|f| !f.is_empty()) {
        text.push_str(&format!("\n\nAdditional focus: {focus}"));
    }
    text
}

/// 원본 `generateTurnPrefixSummary`가 보내는 사용자 글.
pub fn turn_prefix_prompt(messages: &[Message], context_window: u64, settings: &CompactionSettings) -> String {
    let conversation = clipped_summary_conversation(&serialize_conversation(messages), context_window, turn_prefix_max_tokens(settings));
    format!("<conversation>\n{conversation}\n</conversation>\n\n{}", TURN_PREFIX_SUMMARIZATION_PROMPT.trim_end())
}

/// 턴 가운데를 잘랐을 때 두 요약을 합친다(원본 `compact`).
pub fn merge_split_turn_summary(history: &str, turn_prefix: &str) -> String {
    format!("{history}\n\n---\n\n**Turn Context (split turn):**\n\n{turn_prefix}")
}

/// 이력에 요약할 메시지가 없을 때의 요약 글(원본 `"No prior history."`).
pub const NO_PRIOR_HISTORY: &str = "No prior history.";

// ───────────────────────── 요약을 컨텍스트에 넣을 때 ─────────────────────────

/// 원본 `escapeSummaryMarkup`(`messages.ts`): 제어 문자·양방향 표시를 `\uXXXX` 글로 바꾸고,
/// `<summary`·`<untrusted-content` 태그(여닫이 모두)를 폭 없는 공백으로 끊는다.
fn escape_summary_markup(value: &str) -> String {
    let mut neutral = String::with_capacity(value.len());
    for c in value.chars() {
        let code = c as u32;
        let control = matches!(code, 0x00..=0x1f | 0x7f..=0x9f | 0x061c | 0x200e..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069);
        if control && c != '\n' && c != '\t' {
            neutral.push_str(&format!("\\u{code:04x}"));
        } else {
            neutral.push(c);
        }
    }
    let lower = neutral.to_ascii_lowercase();
    let mut out = String::with_capacity(neutral.len());
    let mut at = 0usize;
    while let Some(lt) = lower.get(at..).and_then(|rest| rest.find('<')).map(|p| at + p) {
        out.push_str(neutral.get(at..=lt).unwrap_or(""));
        at = lt + 1;
        let rest = lower.get(at..).unwrap_or("");
        let name = rest.strip_prefix('/').unwrap_or(rest);
        let tag = ["summary", "untrusted-content"].into_iter().find(|t| name.starts_with(t));
        if let Some(tag) = tag {
            // `(?=[\s/>]|$)`: 태그 이름 바로 뒤가 공백·`/`·`>`이거나 글의 끝.
            let next = name.get(tag.len()..).and_then(|r| r.chars().next());
            if next.is_none_or(|n| is_js_whitespace(n) || n == '/' || n == '>') {
                out.push('\u{200b}');
            }
        }
    }
    out.push_str(neutral.get(at..).unwrap_or(""));
    out
}

/// 원본 `renderFencedSummary`의 `summary` 값(#8253): 예전 `[Assistant thinking]:` 조각을 떼어 내고 무력화한 요약을 `<untrusted-content>`로 감싼 글.
pub fn fenced_summary(summary: &str) -> String {
    let scrubbed = gjc_ai::remote_compaction::strip_legacy_thinking_parts(summary);
    format!("<untrusted-content>\n{}\n</untrusted-content>", escape_summary_markup(&scrubbed))
}

/// 원본 `markKeptTurnThinking`(#8258): 압축 뒤에 남긴 Anthropic assistant 턴에 서명된 사고 블록이 있으면
/// 메모리 복사본에만 `thinking_prefix_invalidated` 표지를 달아 다음 요청에서 서명 불일치 400을 피한다.
pub fn mark_kept_turn_thinking(message: &mut Message) {
    if let Message::Assistant(assistant) = message
        && assistant.api == "anthropic-messages"
        && assistant.content.iter().any(|b| matches!(b, AssistantContent::Thinking(_) | AssistantContent::RedactedThinking { .. }))
    {
        assistant.mark_thinking_prefix_invalidated();
    }
}

// ───────────────────────── 핸드오프 문서 ─────────────────────────

const HANDOFF_DOCUMENT_PROMPT: &str = include_str!("../prompts/handoff-document.md");
/// 원본 `HANDOFF_UNTRUSTED_FIELD_MAX_CHARS`(UTF-16 단위).
const HANDOFF_UNTRUSTED_FIELD_MAX_CHARS: usize = 4_000;

/// 원본 `clipHandoffField`: 꼬리 4000 UTF-16 단위만 남긴다. 잘린 자리가 서로게이트 쌍의 뒤쪽이면 그 반쪽도 버린다(문자 단위로 자르면 같다).
fn clip_handoff_field(text: &str) -> &str {
    if text.encode_utf16().count() <= HANDOFF_UNTRUSTED_FIELD_MAX_CHARS {
        return text;
    }
    let mut kept = 0;
    let mut start = text.len();
    for (i, c) in text.char_indices().rev() {
        if kept + c.len_utf16() > HANDOFF_UNTRUSTED_FIELD_MAX_CHARS {
            break;
        }
        kept += c.len_utf16();
        start = i;
    }
    &text[start..]
}

/// 원본 `frameHandoffField`: 자른 뒤 `untrusted-content` 여닫는 꼴과 `</instruction>` 꼴의 `<`를 `&lt;`로 바꾸고 감싼다.
/// 원본 정규식의 뒤따름 조건(`(?=[\s>/]|$)`)은 맞은 자리 다음 글자를 직접 본다.
fn frame_handoff_field(text: &str) -> String {
    use std::sync::LazyLock;
    static UNTRUSTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)<\s*/?\s*untrusted-content").expect("정규식"));
    static INSTRUCTION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)<\s*/\s*instruction").expect("정규식"));
    let escape = |text: &str, re: &regex::Regex| -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for m in re.find_iter(text) {
            let next = text[m.end()..].chars().next();
            if !next.is_none_or(|c| c.is_whitespace() || c == '>' || c == '/') {
                continue;
            }
            out.push_str(&text[at..m.start()]);
            out.push_str(&m.as_str().replace('<', "&lt;"));
            at = m.end();
        }
        out.push_str(&text[at..]);
        out
    };
    let escaped = escape(&escape(clip_handoff_field(text), &UNTRUSTED), &INSTRUCTION);
    format!("<untrusted-content>\n{escaped}\n</untrusted-content>")
}

/// 원본 `renderHandoffPrompt`: 핸드오프 문서를 요청하는 사용자 글. 초점·확장 지침은 비신뢰 울타리로 감싸 템플릿에 넣는다.
pub fn handoff_prompt(custom_instructions: Option<&str>, prompt_extension: Option<&str>) -> String {
    let focus = custom_instructions.filter(|s| !s.is_empty());
    let extension = prompt_extension.filter(|s| !s.is_empty());
    let ctx = json!({
        "additionalFocus": focus.map(frame_handoff_field),
        "promptExtension": extension.map(frame_handoff_field),
    });
    crate::template::render(HANDOFF_DOCUMENT_PROMPT, &ctx).unwrap_or_else(|_| HANDOFF_DOCUMENT_PROMPT.trim().to_string())
}

/// 원본 `createHandoffContext`: 새 세션 첫 `handoff` 메시지의 본문.
pub fn handoff_context(document: &str) -> String {
    format!("<handoff-context>\n{document}\n</handoff-context>\n\nThe above is a handoff document from a previous session. Use this context to continue the work seamlessly.")
}

// ───────────────────────── 턴 사이 검사와 보정 ─────────────────────────

/// 원본 `calculateContextTokens`(메시지에 붙은 사용량).
pub fn context_tokens(usage: &Usage) -> u64 {
    match usage.total_tokens {
        0 => usage.input + usage.output + usage.cache_read + usage.cache_write,
        total => total,
    }
}

/// 원본 `calculatePromptTokens`: 요청에 든 토큰. 0이면 전체 사용량.
pub fn prompt_tokens(usage: &Usage) -> u64 {
    match usage.input + usage.cache_read + usage.cache_write {
        0 => context_tokens(usage),
        prompt => prompt,
    }
}

/// LLM 메시지의 토큰 어림(원본 `estimateMessageTokensHeuristic`에 `convertToLlm`을 거친 메시지를 준 것).
/// developer 메시지와 user 메시지의 이미지는 세지 않는다(원본이 그렇다).
pub fn estimate_llm_message_tokens(message: &Message) -> u64 {
    let mut fragments: Vec<Cow<'_, str>> = Vec::new();
    let mut extra = 0u64;
    match message {
        Message::User(user) => match &user.content {
            UserContent::Text(text) => fragments.push(Cow::Borrowed(text)),
            UserContent::Blocks(blocks) => {
                for block in blocks {
                    if let UserContentBlock::Text(t) = block
                        && !t.text.is_empty()
                    {
                        fragments.push(Cow::Borrowed(&t.text));
                    }
                }
            }
        },
        Message::Assistant(assistant) => {
            for block in &assistant.content {
                match block {
                    AssistantContent::Text(t) => fragments.push(Cow::Borrowed(&t.text)),
                    AssistantContent::Thinking(t) => fragments.push(Cow::Borrowed(&t.thinking)),
                    AssistantContent::ToolCall(call) => {
                        fragments.push(Cow::Borrowed(&call.name));
                        fragments.push(Cow::Owned(call.arguments.to_string()));
                    }
                    AssistantContent::RedactedThinking { .. } => {}
                }
            }
        }
        Message::ToolResult(result) => {
            for block in &result.content {
                match block {
                    UserContentBlock::Text(t) if !t.text.is_empty() => fragments.push(Cow::Borrowed(&t.text)),
                    UserContentBlock::Text(_) => {}
                    UserContentBlock::Image(_) => extra += IMAGE_TOKEN_ESTIMATE,
                }
            }
        }
        Message::Developer(_) => {}
    }
    extra + estimate_text_tokens(&fragments)
}

/// 정상으로 끝난 assistant 메시지인가(중단·오류는 사용량이 없거나 일부뿐이라 닻으로 쓰지 않는다).
fn settled_assistant(message: &Message) -> Option<&gjc_core::AssistantMessage> {
    match message {
        Message::Assistant(a) if !matches!(a.stop_reason, StopReason::Aborted | StopReason::Error) => Some(a),
        _ => None,
    }
}

/// 턴 사이 검사의 닻(원본 `#findMidRunUsageAnchor`): 마지막으로 정상 종료한 assistant 메시지.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageAnchor {
    pub index: usize,
    /// 같은 응답으로 유지보수를 두 번 하지 않게 하는 표식(원본 `anchorSignature`).
    pub signature: String,
}

/// 원본 `#estimateMidRunContextTokens`: 닻의 사용량에, 그 뒤에 붙은 메시지의 어림(메시지마다 `inflation`을 곱해 올림)을 더한다.
/// 닻이 없으면 모든 메시지의 어림.
pub fn mid_run_context_tokens(messages: &[Message], inflation: f64) -> (u64, Option<UsageAnchor>) {
    let inflated = |m: &Message| (estimate_llm_message_tokens(m) as f64 * inflation).ceil() as u64;
    let anchor = messages.iter().enumerate().rev().find_map(|(i, m)| settled_assistant(m).map(|a| (i, a)));
    match anchor {
        None => (messages.iter().map(inflated).sum(), None),
        Some((index, a)) => {
            let used = context_tokens(&a.usage);
            let trailing: u64 = messages.iter().skip(index + 1).map(inflated).sum();
            let signature = format!("{}/{}#{}#{used}", a.provider, a.model, a.timestamp);
            (used + trailing, Some(UsageAnchor { index, signature }))
        }
    }
}

/// 원본 `computeNonMessageTokens`: 메시지가 아닌 고정 몫(시스템 프롬프트와 도구 정의)의 어림. 스킬 몫은 없다(스킬 미구현).
///
/// 원본과 다른 점: 도구 몫은 이 구현이 싣는 도구와 그 `parameters`로 센다. 원본은 자기 도구 목록의 전송용 스키마로 센다.
pub fn non_message_tokens(system_prompt: &[String], tools: &[ToolSpec]) -> u64 {
    // `<rules>…</rules>` 구간은 따로 세고 첫 블록에서 뺀다. 합은 같지만 원본의 올림 자리를 따른다.
    let mut rules: Vec<&str> = Vec::new();
    for part in system_prompt {
        let mut rest = part.as_str();
        while let Some(open) = rest.find("<rules>") {
            let from = rest.get(open..).unwrap_or("");
            let Some(close) = from.find("</rules>") else { break };
            let end = close + "</rules>".len();
            rules.push(from.get(..end).unwrap_or(""));
            rest = from.get(end..).unwrap_or("");
        }
    }
    let rules_tokens = if rules.is_empty() { 0 } else { estimate_text_tokens(&rules) };
    let first = system_prompt.first().map_or(0, |part| estimate_text_tokens(&[part.as_str()]));
    let rest = estimate_text_tokens(system_prompt.get(1..).unwrap_or_default());
    let mut fragments: Vec<String> = Vec::new();
    for tool in tools {
        fragments.push(tool.name.clone());
        fragments.push(tool.description.clone());
        fragments.push(tool.parameters.to_string());
    }
    first.saturating_sub(rules_tokens) + rest + rules_tokens + estimate_text_tokens(&fragments)
}

/// 원본 `#estimateContextTokensForCompaction`: 프롬프트를 넣기 전의 컨텍스트 어림.
/// 마지막 압축(`boundary_ts`, 없으면 0) 뒤에 사용량을 남긴 assistant가 있으면 그 사용량 + 뒤에 붙은 메시지의 어림,
/// 없으면 고정 몫 + 모든 메시지의 어림. 거기에 넣으려는 메시지(`pending`)의 어림을 더한다.
pub fn pre_prompt_context_tokens(messages: &[Message], pending: &[Message], boundary_ts: u64, inflation: f64, fixed_tokens: impl FnOnce() -> u64) -> u64 {
    let inflated = |m: &Message| (estimate_llm_message_tokens(m) as f64 * inflation).ceil() as u64;
    let anchor = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, m)| settled_assistant(m).filter(|a| context_tokens(&a.usage) > 0 && (boundary_ts == 0 || a.timestamp > boundary_ts)).map(|a| (i, a)));
    let sent = match anchor {
        None => fixed_tokens() + messages.iter().map(inflated).sum::<u64>(),
        Some((index, a)) => context_tokens(&a.usage) + messages.iter().skip(index + 1).map(inflated).sum::<u64>(),
    };
    sent + pending.iter().map(inflated).sum::<u64>()
}

/// 원본 `#computeCompactionTokenCorrectionRatio`: 프로바이더가 센 요청 토큰 ÷ 같은 내용의 어림.
/// 어림에는 시스템 프롬프트 블록과, 사용량이 있는 마지막 assistant 앞의 메시지가 든다. 이미지 몫은 양쪽에서 뺀다.
/// 자료가 모자라면 `None`.
pub fn token_correction_ratio(system_prompt: &[String], messages: &[Message]) -> Option<f64> {
    let (last, usage) = messages.iter().enumerate().rev().find_map(|(i, m)| settled_assistant(m).filter(|a| context_tokens(&a.usage) > 0).map(|a| (i, &a.usage)))?;
    let actual = prompt_tokens(usage);
    let mut heuristic: u64 = system_prompt.iter().map(|block| estimate_text_tokens(&[block.as_str()])).sum();
    let mut image_blocks = 0u64;
    for message in messages.iter().take(last) {
        heuristic += estimate_llm_message_tokens(message);
        let blocks: &[UserContentBlock] = match message {
            Message::User(u) => if let UserContent::Blocks(b) = &u.content { b } else { &[] },
            Message::Developer(d) => if let UserContent::Blocks(b) = &d.content { b } else { &[] },
            Message::ToolResult(r) => &r.content,
            Message::Assistant(_) => &[],
        };
        image_blocks += blocks.iter().filter(|b| matches!(b, UserContentBlock::Image(_))).count() as u64;
    }
    let adjust = image_blocks * IMAGE_TOKEN_ESTIMATE;
    if actual <= adjust || heuristic <= adjust {
        return None;
    }
    Some((actual - adjust) as f64 / (heuristic - adjust) as f64)
}

/// 원본 `#compactionDeltaInflation`의 갱신 규칙: 관측한 비를 1~1.3으로 묶는다.
pub fn delta_inflation(observed_ratio: f64) -> f64 {
    observed_ratio.clamp(1.0, 1.3)
}

/// 아직 관측이 없을 때의 `#compactionDeltaInflation`.
pub const DEFAULT_DELTA_INFLATION: f64 = 1.2;

const FILE_MUTATION_TOOLS: [&str; 4] = ["write", "edit", "apply_patch", "ast_edit"];
const MAX_RECENT_FILE_MUTATIONS: usize = 12;

/// 원본 `collectFileMutationPaths`: `path`·`file_path`·`paths`·`edits[].rename`, 그리고 `apply_patch` 봉투(`input`)를 실제 파서로 푼 경로와 이름 바꾸기 대상.
/// 봉투가 아니거나 파서가 실패하면(원본은 예외를 삼킨다) 직접 경로만 남긴다.
fn file_mutation_paths(args: &Value) -> Vec<String> {
    let Some(record) = args.as_object() else { return Vec::new() };
    let first = record.get("path").filter(|v| v.is_string()).or_else(|| record.get("file_path"));
    let listed = record.get("paths").and_then(Value::as_array).into_iter().flatten();
    let renamed = record.get("edits").and_then(Value::as_array).into_iter().flatten().filter_map(|edit| edit.get("rename"));
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: &str| {
        if !path.is_empty() && !paths.iter().any(|p| p == path) {
            paths.push(path.to_string());
        }
    };
    for path in first.into_iter().chain(listed).chain(renamed).filter_map(Value::as_str) {
        add(path);
    }
    if let Some(input) = record.get("input").and_then(Value::as_str).filter(|i| !i.is_empty())
        && let Ok(entries) = gjc_tools::patch::envelope::parse_apply_patch(input)
    {
        for entry in &entries {
            add(&entry.path);
            if let Some(rename) = &entry.rename {
                add(rename);
            }
        }
    }
    paths
}

/// 원본 `collectRecentFileMutations`: 성공한 파일 변경 도구 호출의 경로를 최근 것부터 12개까지.
pub fn recent_file_mutations(messages: &[Message]) -> Vec<String> {
    let mut calls: Vec<(&str, Vec<String>)> = Vec::new();
    for message in messages {
        if let Message::Assistant(a) = message {
            for call in a.tool_calls().filter(|c| FILE_MUTATION_TOOLS.contains(&c.name.as_str())) {
                let paths = file_mutation_paths(&call.arguments);
                if !paths.is_empty() {
                    calls.retain(|(id, _)| *id != call.id);
                    calls.push((&call.id, paths));
                }
            }
        }
    }
    let mut out: Vec<String> = Vec::new();
    for message in messages.iter().rev() {
        let Message::ToolResult(result) = message else { continue };
        if result.is_error || !FILE_MUTATION_TOOLS.contains(&result.tool_name.as_str()) {
            continue;
        }
        let Some((_, paths)) = calls.iter().find(|(id, _)| *id == result.tool_call_id) else { continue };
        for path in paths.iter().rev() {
            if !out.iter().any(|seen| seen == path) {
                out.push(path.clone());
                if out.len() >= MAX_RECENT_FILE_MUTATIONS {
                    return out;
                }
            }
        }
    }
    out
}

/// 원본 `sanitizeCompactionStateText`: 요약 요청의 틀을 깨지 못하게 `&<>`를 바꾸고 줄바꿈을 공백으로 편 뒤 자른다.
pub fn sanitize_state_text(value: &str, max_units: usize) -> String {
    let escaped = value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace("\r\n", " ").replace(['\r', '\n'], " ");
    utf16_prefix(&escaped, max_units).to_string()
}

/// 원본 `#compactionStateContext`의 최근 파일 변경 줄. 목표·스킬·할 일·워크플로 계약 줄은 `gjc-cli`의 유지보수가 앞뒤에 붙인다.
pub fn state_context(messages: &[Message]) -> Vec<String> {
    let files: Vec<String> = recent_file_mutations(messages).iter().map(|p| sanitize_state_text(p, 120)).collect();
    if files.is_empty() { Vec::new() } else { vec![format!("Recent file mutations: {}", files.join("; "))] }
}

/// 유지보수 호출의 추론 강도(원본 `maintenanceReasoning` = `clampThinkingLevelForModel(model, High)`):
/// 모델이 받는 단계 가운데 `high` 이하의 가장 높은 것, 없으면 첫 단계. 추론을 조절할 수 없는 모델은 `None`.
pub fn maintenance_reasoning(model: &Model) -> Option<Effort> {
    if !model.reasoning || !gjc_ai::reasoning_endpoint_allowed(model) {
        return None;
    }
    let levels: Vec<Effort> = model.thinking.as_ref()?.levels.iter().filter_map(|l| Effort::parse(l)).collect();
    levels.iter().copied().take_while(|l| *l <= Effort::High).last().or(levels.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::{AssistantMessage, StopReason, TextContent, ToolCall, ToolResultMessage, UserMessage};

    fn entry(kind: &str, id: &str, raw: Value) -> SessionEntry {
        SessionEntry { id: id.to_string(), parent_id: None, kind: kind.to_string(), raw: std::sync::Arc::new(raw) }
    }

    fn msg(id: &str, message: Value) -> SessionEntry {
        entry("message", id, json!({"type": "message", "id": id, "message": message}))
    }

    fn user(id: &str, text: &str) -> SessionEntry {
        msg(id, json!({"role": "user", "content": [{"type": "text", "text": text}]}))
    }

    fn assistant_call(id: &str, tool: &str, path: &str, total: u64) -> SessionEntry {
        msg(
            id,
            json!({"role": "assistant", "content": [{"type": "toolCall", "id": format!("c{id}"), "name": tool, "arguments": {"path": path}}], "stopReason": "toolUse",
                   "usage": {"input": total, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": total}}),
        )
    }

    fn tool_result(id: &str, chars: usize) -> SessionEntry {
        msg(id, json!({"role": "toolResult", "content": [{"type": "text", "text": "x".repeat(chars)}]}))
    }

    fn llm(value: Value) -> Message {
        serde_json::from_value(value).unwrap()
    }

    fn llm_user(text: &str) -> Message {
        llm(json!({"role": "user", "content": text, "timestamp": 1}))
    }

    fn llm_assistant(total: u64, stop: &str, timestamp: u64) -> Message {
        llm(json!({"role": "assistant", "content": [{"type": "text", "text": "abcdefgh"}], "api": "anthropic-messages", "provider": "p", "model": "m",
                   "usage": {"input": total, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": total,
                             "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}},
                   "stopReason": stop, "timestamp": timestamp}))
    }

    #[test]
    fn 고정_몫은_시스템_프롬프트와_도구를_센다() {
        // 첫 블록 40자(10토큰) 가운데 규칙 구간 20자(5토큰), 둘째 블록 8자(2토큰).
        let first = format!("{}<rules>{}</rules>", "a".repeat(20), "b".repeat(5));
        let prompt = vec![first, "c".repeat(8)];
        assert_eq!(non_message_tokens(&prompt, &[]), 10 + 2);
        // 도구: 이름 4자 + 설명 8자 + 스키마 `{"type":"object"}` 17자 = 29자 → 8토큰.
        let tool = ToolSpec { name: "read".into(), description: "d".repeat(8), parameters: json!({"type": "object"}), ..Default::default() };
        assert_eq!(non_message_tokens(&prompt, &[tool]), 12 + 8);
        assert_eq!(non_message_tokens(&[], &[]), 0);
    }

    #[test]
    fn 프롬프트_앞의_어림은_마지막_사용량에_뒤따른_메시지를_더한다() {
        let fixed = || 1000;
        let pending = [llm_user(&"p".repeat(40))];
        // 사용량이 없으면 고정 몫 + 모든 메시지.
        let plain = [llm_user(&"u".repeat(80))];
        assert_eq!(pre_prompt_context_tokens(&plain, &pending, 0, 1.0, fixed), 1000 + 20 + 10);
        // 사용량이 있으면 그 값 + 뒤따른 메시지. 고정 몫은 세지 않는다.
        let anchored = [llm_user(&"u".repeat(80)), llm_assistant(5000, "stop", 100), llm_user(&"t".repeat(16))];
        assert_eq!(pre_prompt_context_tokens(&anchored, &pending, 0, 1.0, || panic!("닻이 있으면 고정 몫을 세지 않는다")), 5000 + 4 + 10);
        // 마지막 압축보다 먼저 적힌 사용량, 오류로 끝난 응답의 사용량은 닻이 아니다.
        let stale = pre_prompt_context_tokens(&anchored, &pending, 100, 1.0, fixed);
        assert_eq!(stale, 1000 + 20 + estimate_llm_message_tokens(&anchored[1]) + 4 + 10);
        let failed = [llm_user(&"u".repeat(80)), llm_assistant(5000, "error", 100)];
        assert_eq!(pre_prompt_context_tokens(&failed, &[], 0, 1.0, fixed), 1000 + 20 + estimate_llm_message_tokens(&failed[1]));
        // 보정 비율은 메시지마다 곱해 올린다.
        assert_eq!(pre_prompt_context_tokens(&anchored, &pending, 0, 1.3, fixed), 5000 + 6 + 13);
    }

    #[test]
    fn 임계는_예약과_상한과_설정을_따른다() {
        let d = CompactionSettings::default();
        // 창 60000: 예약 max(9000, 16384) → 임계 43616.
        assert_eq!(resolve_threshold_tokens(60_000, &d, 0, None), 43_616);
        assert!(should_compact(43_617, 60_000, &d, 0) && !should_compact(43_616, 60_000, &d, 0));
        // 창 200000: 예약 30000 → 170000. 창 1000000: 850000이지만 상한 300000.
        assert_eq!(resolve_threshold_tokens(200_000, &d, 0, None), 170_000);
        assert_eq!(resolve_threshold_tokens(1_000_000, &d, 0, None), 300_000);
        assert!(is_default_ceiling_applied(1_000_000, &d) && !is_default_ceiling_applied(200_000, &d));
        // 예약이 창보다 크면 임계가 음수라서 무엇이든 넘는다.
        assert_eq!(resolve_threshold_tokens(10_000, &d, 0, None), -6_384);
        assert!(should_compact(0, 10_000, &d, 0));
        let tokens = CompactionSettings { threshold_tokens: 500_000.0, ..d.clone() };
        assert_eq!(resolve_threshold_tokens(60_000, &tokens, 0, None), 59_999);
        let percent = CompactionSettings { threshold_percent: 150.0, ..d.clone() };
        assert_eq!(resolve_threshold_tokens(60_000, &percent, 0, None), 59_400);
        assert!(!should_compact(999_999, 60_000, &CompactionSettings { enabled: false, ..d.clone() }, 0));
        assert!(!should_compact(999_999, 60_000, &CompactionSettings { strategy: Strategy::Off, ..d.clone() }, 0));
        assert!(!should_compact(999_999, 0, &d, 0));
    }

    #[test]
    fn 적응형_임계는_호출_빈도가_높으면_낮아진다() {
        let on = AdaptiveOptions { enabled: true, ..AdaptiveOptions::default() };
        let state = |turns, calls| AdaptiveDecisionState { turns_since_compact: turns, calls_in_window: calls, last_context_tokens: 0 };
        let d = CompactionSettings { adaptive: on.clone(), ..CompactionSettings::default() };
        let with = |s: AdaptiveDecisionState| CompactionSettings { adaptive_state: Some(s), ..d.clone() };
        // 85 - (85-50) * 0.15 * (30/60) = 82.375 → 82%.
        assert_eq!(resolve_threshold_tokens(100_000, &with(state(10, 30)), 0, Some(70_000)), 82_000);
        // 공격성 1·창이 가득 찼으면 바닥(50%)까지.
        let full = CompactionSettings { adaptive: AdaptiveOptions { aggression: 1.0, ..on.clone() }, adaptive_state: Some(state(10, 60)), ..d.clone() };
        assert_eq!(resolve_threshold_tokens(100_000, &full, 0, Some(70_000)), 50_000);
        // 압축 뒤 호출이 3번 이하이거나, 채운 비율이 기준의 70% 아래이거나, 상태가 없으면 기준(85%)이다.
        assert_eq!(resolve_threshold_tokens(100_000, &with(state(3, 60)), 0, Some(70_000)), 85_000);
        assert_eq!(resolve_threshold_tokens(100_000, &with(state(10, 60)), 0, Some(50_000)), 85_000);
        assert_eq!(resolve_threshold_tokens(100_000, &d, 0, Some(70_000)), 85_000);
        // 토큰을 주지 않으면 상태의 마지막 컨텍스트 토큰으로 채운 비율을 본다.
        let last = CompactionSettings { adaptive_state: Some(AdaptiveDecisionState { last_context_tokens: 70_000, ..state(10, 30) }), ..d.clone() };
        assert_eq!(resolve_threshold_tokens(100_000, &last, 0, None), 82_000);
        // 비율 임계를 정해 두어도 적응형이면 적응형 기준(85%)을 쓴다(원본 `adaptive.baseThresholdPercent ?? thresholdPercent`).
        assert_eq!(resolve_threshold_tokens(100_000, &CompactionSettings { threshold_percent: 60.0, ..d.clone() }, 0, Some(1)), 85_000);
        // 바닥이 기준보다 높으면 기준에 멈춘다. 적응형이면 300K 천장은 걸리지 않는다.
        let high_floor = CompactionSettings { adaptive: AdaptiveOptions { min_threshold_percent: 90.0, aggression: 1.0, ..on.clone() }, adaptive_state: Some(state(10, 60)), ..d.clone() };
        assert_eq!(resolve_threshold_tokens(100_000, &high_floor, 0, Some(70_000)), 85_000);
        assert!(!is_default_ceiling_applied(1_000_000, &d));
        assert_eq!(resolve_threshold_tokens(1_000_000, &d, 0, None), 850_000);
    }

    #[test]
    fn 적응형_추적기는_창이_지나면_창_안_호출을_새로_센다() {
        let mut t = AdaptiveTracker::new(0);
        t.set_window_ms(1_000.0, 0);
        t.record_call(10, 100);
        t.record_call(20, 500);
        assert_eq!(t.decision_state(), AdaptiveDecisionState { turns_since_compact: 2, calls_in_window: 2, last_context_tokens: 20 });
        t.record_call(30, 1_000);
        assert_eq!(t.decision_state(), AdaptiveDecisionState { turns_since_compact: 3, calls_in_window: 1, last_context_tokens: 30 });
        t.record_compact(5, 1_200);
        assert_eq!(t.decision_state(), AdaptiveDecisionState { turns_since_compact: 0, calls_in_window: 0, last_context_tokens: 5 });
        // 창 길이가 바뀌면 창 안 호출 수를 새로 센다.
        t.record_call(7, 1_300);
        t.set_window_ms(2_000.0, 1_400);
        assert_eq!(t.decision_state().calls_in_window, 0);
        assert_eq!(t.decision_state().turns_since_compact, 1);
    }

    #[test]
    fn 토큰_어림은_글자_종류를_가린다() {
        assert_eq!(estimate_text_tokens(&["abcd"]), 1);
        assert_eq!(estimate_text_tokens(&["abcde"]), 2);
        assert_eq!(estimate_text_tokens(&["한글"]), 2);
        // 조각을 다 더한 뒤 올림한다: 한 글자씩 다섯 조각은 2토큰(조각마다 올리면 5).
        assert_eq!(estimate_text_tokens(&["abc", "abc"]), 2);
        assert_eq!(estimate_text_tokens(&["a", "a", "a", "a", "a"]), 2);
        // 보충 평면 글자는 1토큰이고 나머지 글자 수에 들지 않는다.
        assert_eq!(estimate_text_tokens(&["😀"]), 1);
        assert_eq!(estimate_text_tokens(&["😀abcd"]), 2);
        assert_eq!(estimate_text_tokens::<&str>(&[]), 0);
        let call = json!({"role": "assistant", "content": [{"type": "text", "text": "hi"}, {"type": "thinking", "thinking": "hmm"}, {"type": "toolCall", "name": "read", "arguments": {"path": "a"}}]});
        // "hi"(2) + "hmm"(3) + "read"(4) + {"path":"a"}(12) = 21글자 → 6토큰.
        assert_eq!(estimate_message_tokens(&call), 6);
        let result = json!({"role": "toolResult", "content": [{"type": "text", "text": "abcdefgh"}, {"type": "image", "data": "…"}, {"type": "text", "text": ""}]});
        assert_eq!(estimate_message_tokens(&result), 2 + IMAGE_TOKEN_ESTIMATE);
        // user의 이미지는 세지 않는다(원본이 그렇다).
        assert_eq!(estimate_message_tokens(&json!({"role": "user", "content": [{"type": "image"}, {"type": "text", "text": "abcd"}]})), 1);
        assert_eq!(estimate_message_tokens(&json!({"role": "user", "content": "abcdefgh"})), 2);
        assert_eq!(estimate_message_tokens(&json!({"role": "bashExecution", "command": "ls -la", "output": "ab"})), 2);
        assert_eq!(estimate_message_tokens(&json!({"role": "developer", "content": "abcdefgh"})), 0);
    }

    #[test]
    fn 턴_가운데를_자르면_턴_앞부분만_요약한다() {
        // user → (assistant, toolResult 8000자=2000토큰) × 4. 남길 토큰 4500이면 뒤에서 세 번째 결과에서 닿는다.
        let mut entries = vec![entry("model_change", "m0", json!({})), user("u1", "do it")];
        for i in 0..4 {
            entries.push(assistant_call(&format!("a{i}"), "read", &format!("f{i}.txt"), 9000));
            entries.push(tool_result(&format!("r{i}"), 8000));
        }
        let path: Vec<&SessionEntry> = entries.iter().collect();
        let settings = CompactionSettings { keep_recent_tokens: 4500, ..Default::default() };
        let prep = prepare_compaction(&path, &settings, PrepareOptions::default()).unwrap();
        // 뒤에서: r3 2000, a3 +4, r2 4004, a2 4008, r1 6008 ≥ 4500 → r1 뒤의 첫 유효 지점은 a2.
        assert_eq!(prep.first_kept_entry_id, "a2");
        assert!(prep.is_split_turn);
        assert_eq!(prep.summarize, 0..1, "user 앞에는 메시지가 없다");
        assert_eq!(prep.turn_prefix, 1..6);
        assert_eq!(prep.tokens_before, 9000);
        assert_eq!(compute_file_lists(&prep.file_ops), (vec!["f0.txt".to_string(), "f1.txt".to_string()], vec![]));
        assert_eq!(prep.previous_summary, None);
        // 보정 비 2: 남길 토큰이 절반이 되어 한 단계 뒤에서 자른다.
        let prep = prepare_compaction(&path, &settings, PrepareOptions { token_correction_ratio: Some(2.0), ..Default::default() }).unwrap();
        assert_eq!((prep.keep_recent_tokens_corrected, prep.first_kept_entry_id.as_str()), (2250, "a3"));
        // 비 0.6: 남길 토큰 7500. r0에서 닿아 a1에서 자른다.
        let prep = prepare_compaction(&path, &settings, PrepareOptions { token_correction_ratio: Some(0.6), ..Default::default() }).unwrap();
        assert_eq!((prep.keep_recent_tokens_corrected, prep.first_kept_entry_id.as_str()), (7500, "a1"));
        // 비는 0.5~2로 묶인다: 0.1은 0.5로 보아 9000을 남기려 하고, 이력(8026)이 다 들어가므로 줄일 것이 없다.
        assert_eq!(prepare_compaction(&path, &settings, PrepareOptions { token_correction_ratio: Some(0.1), ..Default::default() }), None);
    }

    #[test]
    fn 턴_경계에서_자르면_이력만_요약하고_앞선_압축을_이어받는다() {
        let entries = vec![
            user("u1", "first"),
            assistant_call("a1", "edit", "old.rs", 100),
            tool_result("r1", 400),
            entry("compaction", "c1", json!({"type": "compaction", "summary": "이전 요약", "firstKeptEntryId": "u1", "details": {"readFiles": ["seen.rs"], "modifiedFiles": ["old.rs"]}, "preserveData": {"k": 1}})),
            user("u2", "second"),
            assistant_call("a2", "read", "new.rs", 5000),
            tool_result("r2", 8000),
            entry("thinking_level_change", "t1", json!({})),
            user("u3", "third"),
            assistant_call("a3", "write", "out.rs", 7000),
            tool_result("r3", 8000),
        ];
        let path: Vec<&SessionEntry> = entries.iter().collect();
        let settings = CompactionSettings { keep_recent_tokens: 2000, ..Default::default() };
        let prep = prepare_compaction(&path, &settings, PrepareOptions::default()).unwrap();
        // r3 2000 ≥ 2000 → r3 뒤에는 유효 지점이 없어 마지막 유효 지점 a3. a3은 user가 아니므로 턴(u3)을 가른다.
        assert_eq!(prep.first_kept_entry_id, "a3");
        assert_eq!((prep.summarize.clone(), prep.turn_prefix.clone(), prep.is_split_turn), (4..8, 8..9, true));
        assert_eq!(prep.previous_summary.as_deref(), Some("이전 요약"));
        assert_eq!(prep.previous_preserve_data, Some(json!({"k": 1})));
        assert_eq!(prep.tokens_before, 7000);
        assert_eq!(compute_file_lists(&prep.file_ops), (vec!["new.rs".to_string(), "seen.rs".to_string()], vec!["old.rs".to_string()]));

        // 남길 토큰을 늘리면 u3에서 닿는다. 그 앞의 메시지 아닌 엔트리(t1)까지 물러나는데,
        // 원본은 물러난 자리(t1)가 user 메시지가 아니라서 앞 턴(u2)을 가른 것으로 본다(`findCutPoint`의 `isUserMessage`).
        let settings = CompactionSettings { keep_recent_tokens: 2010, ..Default::default() };
        let prep = prepare_compaction(&path, &settings, PrepareOptions::default()).unwrap();
        assert_eq!(prep.first_kept_entry_id, "t1");
        assert_eq!((prep.summarize.clone(), prep.turn_prefix.clone(), prep.is_split_turn), (4..4, 4..7, true));
        // 메시지 아닌 엔트리가 사이에 없으면 턴 경계에서 자르고 이력만 요약한다.
        let plain: Vec<&SessionEntry> = path.iter().copied().filter(|e| e.id != "t1").collect();
        let prep = prepare_compaction(&plain, &settings, PrepareOptions::default()).unwrap();
        assert_eq!(prep.first_kept_entry_id, "u3");
        assert_eq!((prep.summarize.clone(), prep.turn_prefix.clone(), prep.is_split_turn), (4..7, 0..0, false));

        // 줄일 것이 없으면 None: 남길 토큰이 이력보다 크다 / 마지막이 압축이다.
        assert_eq!(prepare_compaction(&path, &CompactionSettings::default(), PrepareOptions::default()), None);
        assert_eq!(prepare_compaction(path.get(..4).unwrap(), &settings, PrepareOptions::default()), None);
    }

    #[test]
    fn 큰_창은_창의_삼할까지_남긴다() {
        // 창 100000: 임계 83616, 임계에 안전한 값 67232, 30% = 30000. 이력이 30000 토큰을 넘으면 30000을 남긴다.
        let mut entries = vec![user("u1", "go")];
        for i in 0..5 {
            entries.push(assistant_call(&format!("a{i}"), "read", "f", 1000));
            entries.push(tool_result(&format!("r{i}"), 40_000));
        }
        let path: Vec<&SessionEntry> = entries.iter().collect();
        let d = CompactionSettings::default();
        let prep = prepare_compaction(&path, &d, PrepareOptions { context_window: Some(100_000), ..Default::default() }).unwrap();
        assert_eq!(prep.keep_recent_tokens_corrected, 30_000);
        // 창이 66000보다 작으면 설정 값 그대로.
        let prep = prepare_compaction(&path, &d, PrepareOptions { context_window: Some(60_000), ..Default::default() }).unwrap();
        assert_eq!(prep.keep_recent_tokens_corrected, 20_000);
        // 이력이 20000~30000 토큰이면 30%가 이력을 다 덮으므로 설정 값으로 돌아간다.
        let short = path.get(..5).unwrap();
        let prep = prepare_compaction(short, &d, PrepareOptions { context_window: Some(100_000), ..Default::default() }).unwrap();
        assert_eq!(prep.keep_recent_tokens_corrected, 20_000);
    }

    #[test]
    fn 대화_직렬화와_도구_결과_자르기() {
        let mut assistant = AssistantMessage::empty("anthropic-messages", "p", "m");
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![
            AssistantContent::Thinking(gjc_core::ThinkingContent { thinking: "생각".into(), ..Default::default() }),
            AssistantContent::Text(TextContent { text: "답".into(), text_signature: None }),
            AssistantContent::ToolCall(ToolCall { id: "1".into(), name: "read".into(), arguments: json!({"path": "a.rs", "n": 3, "deep": {"k": [1, "둘"]}}), ..Default::default() }),
            AssistantContent::ToolCall(ToolCall { id: "2".into(), name: "bash".into(), arguments: Value::Null, ..Default::default() }),
        ];
        let messages = vec![
            Message::User(UserMessage { provider_payload: None, content: UserContent::Blocks(vec![UserContentBlock::text("해 "), UserContentBlock::text("줘")]), synthetic: None, custom: None, attribution: None, timestamp: 0 }),
            Message::User(UserMessage { provider_payload: None, content: UserContent::Text(String::new()), synthetic: None, custom: None, attribution: None, timestamp: 0 }),
            Message::Assistant(assistant),
            Message::ToolResult(ToolResultMessage { tool_call_id: "1".into(), tool_name: "read".into(), content: vec![UserContentBlock::text("가".repeat(2003))], details: None, is_error: false, timestamp: 0 }),
        ];
        let expected = format!(
            "[User]: 해 줘\n\n[Assistant]: 답\n\n[Assistant tool calls]: read(path=\"a.rs\", n=3, deep={{\"k\":[1,\"둘\"]}}); bash()\n\n[Tool result]: {}\n\n[... 3 more characters truncated]",
            "가".repeat(2000)
        );
        assert_eq!(serialize_conversation(&messages), expected);
        // #8253: OpenAI Responses summary provenance thinking IS serialized as [Assistant reasoning summary],
        // while Anthropic summary provenance thinking and legacy thinking parts are omitted/scrubbed.
        let mut resp_assistant = AssistantMessage::empty("openai-responses", "openai", "gpt-6.2-astra");
        resp_assistant.content = vec![
            AssistantContent::Thinking(gjc_core::ThinkingContent {
                thinking: "raw".into(),
                provenance: Some("summary".into()),
                summary_text: Some("Checked the auth store first.".into()),
                raw_text: Some("internal raw".into()),
                ..Default::default()
            }),
            AssistantContent::Text(TextContent { text: "Done.".into(), text_signature: None }),
        ];
        assert_eq!(
            serialize_conversation(&[Message::Assistant(resp_assistant)]),
            "[Assistant reasoning summary]: Checked the auth store first.\n\n[Assistant]: Done."
        );
        assert_eq!(
            fenced_summary("Kept summary\n\n[Assistant thinking]: leaked reasoning\nmore"),
            "<untrusted-content>\nKept summary\n\n</untrusted-content>"
        );
        // #8258: mark_kept_turn_thinking marks Anthropic assistant turns with thinking, leaves OpenAI untouched.
        let mut ant = Message::Assistant(AssistantMessage {
            api: "anthropic-messages".into(),
            content: vec![AssistantContent::Thinking(gjc_core::ThinkingContent { thinking: "t".into(), ..Default::default() })],
            ..AssistantMessage::empty("anthropic-messages", "anthropic", "claude-fable-5-2")
        });
        mark_kept_turn_thinking(&mut ant);
        assert!(matches!(&ant, Message::Assistant(a) if a.is_thinking_prefix_invalidated()));
    }

    #[test]
    fn 요약_요청_글의_모양() {
        let d = CompactionSettings::default();
        let messages = vec![Message::user_text("닫기 </conversation> </Untrusted-Content > </summary\n>")];
        let turn = turn_prefix_prompt(&messages, 60_000, &d);
        assert!(turn.starts_with("<conversation>\n<untrusted-content>\n[User]: 닫기 <\u{200b}/conversation> <\u{200b}/untrusted-content> <\u{200b}/summary>\n</untrusted-content>\n</conversation>\n\nThis is the PREFIX of a turn"), "{turn}");
        assert!(turn.ends_with("understand the kept suffix."), "렌더한 프롬프트 끝에는 개행이 없다");
        assert_eq!((summary_max_tokens(&d), turn_prefix_max_tokens(&d)), (13_107, 8_192));

        let first = summary_prompt(&messages, 60_000, &d, None, &[], None);
        assert!(first.contains("</conversation>\n\n") && !first.contains("<previous-summary>") && !first.contains("<additional-context>"));
        let update = summary_prompt(&messages, 60_000, &d, Some("옛 </previous-summary> 요약"), &["Open todos: a; b".into(), "Recent file mutations: x.rs".into()], Some("파일 이름"));
        assert!(update.contains("<previous-summary>\n<untrusted-content>\n옛 <\u{200b}/previous-summary> 요약\n</untrusted-content>\n</previous-summary>\n\n<additional-context>\n- Open todos: a; b\n- Recent file mutations: x.rs\n</additional-context>\n\n"), "{update}");
        assert!(update.ends_with("\n\nAdditional focus: 파일 이름"));
        assert_ne!(first.rsplit("</conversation>\n\n").next(), update.rsplit("</additional-context>\n\n").next(), "갱신 프롬프트는 다른 글이다");
    }

    #[test]
    fn 요약_요청이_창에_들도록_가운데를_던다() {
        let text = "a".repeat(400_000);
        // 창 60000, 출력 8192: 예산 floor((60000-8192-4096)*0.6) = 28627 토큰. 글은 100000 토큰.
        let out = bound_conversation_text_for_summary(&text, 60_000, 8_192);
        assert!(estimate_text_tokens(&[out.as_str()]) <= 28_627);
        let marker = out.find("\n\n[... ").unwrap();
        assert!(out.contains(" characters of older conversation elided so this summarization request fits within the model context window ...]\n\n"));
        // 앞 35%, 뒤 65%.
        let tail = out.len() - out.rfind("...]\n\n").unwrap() - 6;
        assert!((marker as f64 / (marker + tail) as f64 - 0.35).abs() < 0.01, "{marker} {tail}");
        assert_eq!(bound_conversation_text_for_summary("short", 60_000, 8_192), "short");
        assert_eq!(bound_conversation_text_for_summary(&text, 10_000, 8_192), "", "예산이 0 이하면 빈 글");
        assert_eq!(bound_conversation_text_for_summary(&text, 0, 8_192), text, "창을 모르면 그대로");
        // 한글은 글자당 1토큰이라 글자 예산이 그만큼 줄어든다.
        let dense = "가".repeat(100_000);
        let out = bound_conversation_text_for_summary(&dense, 60_000, 8_192);
        assert!(estimate_text_tokens(&[out.as_str()]) <= 28_627 && out.chars().count() > 20_000);
    }

    #[test]
    fn 파일_목록과_짧은_요약() {
        let r = vec!["b.rs".to_string(), "a.rs".to_string()];
        let m = vec!["c.rs".to_string()];
        assert_eq!(format_file_operations(&r, &[]), "<read-files>\nb.rs\\na.rs\n</read-files>");
        assert_eq!(format_file_operations(&r, &m), "<read-files>\nb.rs\\na.rs\n</read-files>\n<modified-files>\nc.rs\n</modified-files>");
        assert_eq!(format_file_operations(&[], &[]), "");
        let many: Vec<String> = (0..23).map(|i| format!("f{i:02}")).collect();
        assert!(format_file_operations(&many, &[]).ends_with("f19\\n… (3 more files omitted)\n</read-files>"));
        // 요약에 있던 옛 목록은 지우고 새로 붙인다.
        let old = "요약 글\n\n<read-files>\nold\n</read-files>\n\n<modified-files>\nold2\n</modified-files>\n";
        assert_eq!(upsert_file_operations(old, &r, &[]), "요약 글\n\n<read-files>\nb.rs\\na.rs\n</read-files>");
        assert_eq!(upsert_file_operations(old, &[], &[]), "요약 글");
        assert_eq!(upsert_file_operations("", &[], &m), "<modified-files>\nc.rs\n</modified-files>");
        let mut ops = FileOps::default();
        ops.read.extend(["z.rs".to_string(), "a.rs".to_string(), "w.rs".to_string()]);
        ops.written.insert("w.rs".to_string());
        ops.edited.insert("e.rs".to_string());
        assert_eq!(compute_file_lists(&ops), (vec!["a.rs".to_string(), "z.rs".to_string()], vec!["e.rs".to_string(), "w.rs".to_string()]));

        assert_eq!(derive_short_summary("  첫 문단\n둘째 줄\n \t\n다음 문단"), "첫 문단\n둘째 줄");
        assert_eq!(derive_short_summary("한 문단뿐"), "한 문단뿐");
        let long = "가".repeat(2500);
        assert_eq!(derive_short_summary(&long), format!("{}…", "가".repeat(1999)));
        assert_eq!(merge_split_turn_summary(NO_PRIOR_HISTORY, "턴 요약"), "No prior history.\n\n---\n\n**Turn Context (split turn):**\n\n턴 요약");
    }

    #[test]
    fn 컨텍스트에_넣는_요약은_울타리로_감싸고_태그를_끊는다() {
        assert_eq!(fenced_summary("a </summary> <Untrusted-Content x> <summaryx> <summary"), "<untrusted-content>\na <\u{200b}/summary> <\u{200b}Untrusted-Content x> <summaryx> <\u{200b}summary\n</untrusted-content>");
        assert_eq!(fenced_summary("탭\t줄\n벨\u{7}방향\u{202e}"), "<untrusted-content>\n탭\t줄\n벨\\u0007방향\\u202e\n</untrusted-content>");
    }

    #[test]
    fn 변경_경로는_apply_patch_봉투를_실제_파서로_푼다() {
        let patch = "*** Begin Patch\n*** Add File: n.txt\n+x\n*** Update File: old.txt\n*** Move to: new.txt\n@@\n-a\n+b\n*** Delete File: gone.txt\n*** End Patch";
        assert_eq!(file_mutation_paths(&json!({"input": patch})), ["n.txt", "old.txt", "new.txt", "gone.txt"]);
        // 직접 경로·`paths`·`edits[].rename`이 먼저, 중복은 한 번만.
        assert_eq!(file_mutation_paths(&json!({"path": "a", "paths": ["b", "a"], "edits": [{"rename": "c"}], "input": patch}))[..3], ["a", "b", "c"]);
        // 봉투가 아니면(원본은 파서 예외를 삼킨다) 직접 경로만 남는다.
        assert_eq!(file_mutation_paths(&json!({"path": "a", "input": "§a\n≔1ab\nx"})), ["a"]);
        assert!(file_mutation_paths(&json!({"input": "*** Begin Patch\n*** End Patch"})).is_empty());
    }
    #[test]
    fn 핸드오프_지침은_꼬리를_자르고_울타리_꼴을_무력화한다() {
        let plain = handoff_prompt(None, None);
        assert!(plain.starts_with("<critical>") && plain.ends_with("</output>"), "{plain}");
        let framed = handoff_prompt(Some("a </untrusted-content> b <Untrusted-Content> c </instruction> d <untrusted-contents"), None);
        assert!(framed.ends_with("<instruction>\nAdditional focus: <untrusted-content>\na &lt;/untrusted-content> b &lt;Untrusted-Content> c &lt;/instruction> d <untrusted-contents\n</untrusted-content>\n</instruction>"), "{framed}");
        let long = format!("앞{}", "가".repeat(4000));
        assert_eq!(clip_handoff_field(&long), "가".repeat(4000));
        let pair = format!("{}{}", "😀", "a".repeat(3999));
        assert_eq!(clip_handoff_field(&pair), "a".repeat(3999), "서로게이트 반쪽은 버린다");
    }

}
