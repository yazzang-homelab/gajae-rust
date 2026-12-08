//! Chat Completions 스트림 글 거르개. 원본:
//! - `utils/tool-call-healing.ts`(`ToolCallHealer`·`modelMayLeakKimiToolCalls`): Kimi K2 채팅 템플릿 도구 호출 토큰 복구.
//! - `utils/tool-fence-strip.ts`(`ToolFenceStripper`): 추론 채널의 도구 펜스 토큰 지우기.
//! - `utils/stream-repetition-guard.ts`(`StreamRepetitionGuard`): 같은 줄·같은 토큰 묶음이 끝없이 되풀이되는 디코드 고리 감시.
//! - `providers/openai-completions.ts`의 MiniMax `<think>` 태그 보조 함수와 DeepSeek 템플릿 토큰 지우기.
//!
//! 원본은 UTF-16 단위로 자르지만 여기서 찾는 표지는 모두 ASCII거나 BMP 글자라 글자 경계에서 자르면 결과가 같다.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use gjc_core::UnicodeEscapeEvidence;

use crate::unicode_escape::collect_unsafe_unicode_escape_evidence;

// ── Kimi 도구 호출 복구 ─────────────────────────────────────────────────────

const TOK_SECTION_BEGIN: &str = "<|tool_calls_section_begin|>";
const TOK_SECTION_END: &str = "<|tool_calls_section_end|>";
const TOK_CALL_BEGIN: &str = "<|tool_call_begin|>";
const TOK_CALL_END: &str = "<|tool_call_end|>";
const TOK_ARG_BEGIN: &str = "<|tool_call_argument_begin|>";
const TOOL_FENCE_TOKENS: [&str; 5] = [TOK_SECTION_BEGIN, TOK_SECTION_END, TOK_CALL_BEGIN, TOK_CALL_END, TOK_ARG_BEGIN];
/// 덜 온 토큰을 붙잡아 둘 최대 길이.
const MAX_PARTIAL_HOLD: usize = 64;

/// 글에서 되살린 도구 호출.
#[derive(Debug, Clone, PartialEq)]
pub struct HealedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// 정규화 전 날 인자에 안전하지 않은 유니코드 이스케이프가 있었는지와 그 증거.
    pub escaped_unicode_argument_evidence: Option<UnicodeEscapeEvidence>,
    /// 매개변수가 열린 채 끝나거나 구문이 깨진 호출(실행하지 않고 거부해야 한다).
    pub incomplete: bool,
}

/// 원본 `modelMayLeakKimiToolCalls`.
pub fn model_may_leak_kimi_tool_calls(provider: &str, model_id: &str) -> bool {
    static KIMI_K2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)kimi[-/_.]?k2").unwrap());
    provider == "kimi-code" || provider == "moonshot" || KIMI_K2.is_match(model_id)
}

/// 원본 `ToolCallHealer`: 글 델타에서 Kimi 도구 호출 구간을 떼어 내 호출로 되살리고 표지를 지운 글만 돌려준다.
#[derive(Debug, Default)]
pub struct ToolCallHealer {
    buffer: String,
    in_section: bool,
    in_call: bool,
    in_args: bool,
    pending_id: String,
    pending_args: String,
    completed: Vec<HealedToolCall>,
}

impl ToolCallHealer {
    /// 글 조각을 먹이고 내보내도 되는 글을 돌려준다. 덜 온 토큰 꼬리는 다음 조각까지 붙잡는다.
    pub fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        self.buffer.push_str(text);
        self.consume()
    }

    /// `feed`와 같되 이 조각이 끝낸 호출은 버린다(같은 청크에 구조화 `tool_calls`가 있을 때 그쪽만 믿는다).
    pub fn consume_without_calls(&mut self, text: &str) -> String {
        let clean = self.feed(text);
        self.completed.clear();
        clean
    }

    pub fn drain_completed(&mut self) -> Vec<HealedToolCall> {
        std::mem::take(&mut self.completed)
    }

    /// 스트림 끝: 호출 도중이면 붙잡은 조각을 버리고(표지가 보이지 않게), 아니면 그대로 돌려준다.
    pub fn flush_pending(&mut self) -> String {
        let tail = std::mem::take(&mut self.buffer);
        if self.in_call || self.in_section { String::new() } else { tail }
    }

    fn consume(&mut self) -> String {
        let mut clean = String::new();
        let mut offset = 0usize;
        while offset < self.buffer.len() {
            let rest = &self.buffer[offset..];
            if rest.len() <= MAX_PARTIAL_HOLD && TOOL_FENCE_TOKENS.iter().any(|t| t.len() > rest.len() && t.starts_with(rest)) {
                break;
            }
            if rest.starts_with(TOK_SECTION_BEGIN) {
                self.in_section = true;
                offset += TOK_SECTION_BEGIN.len();
                continue;
            }
            if rest.starts_with(TOK_SECTION_END) {
                self.in_section = false;
                offset += TOK_SECTION_END.len();
                continue;
            }
            if rest.starts_with(TOK_CALL_BEGIN) {
                offset += TOK_CALL_BEGIN.len();
                if !self.in_section {
                    // 구간 밖의 언급(형식 설명 등)은 글로 둔다.
                    clean.push_str(TOK_CALL_BEGIN);
                    continue;
                }
                self.in_call = true;
                self.in_args = false;
                self.pending_id.clear();
                self.pending_args.clear();
                continue;
            }
            if rest.starts_with(TOK_ARG_BEGIN) {
                offset += TOK_ARG_BEGIN.len();
                if !self.in_section {
                    clean.push_str(TOK_ARG_BEGIN);
                    continue;
                }
                self.in_args = true;
                continue;
            }
            if rest.starts_with(TOK_CALL_END) {
                offset += TOK_CALL_END.len();
                if !self.in_section || !self.in_call {
                    clean.push_str(TOK_CALL_END);
                    continue;
                }
                self.finalize_call();
                continue;
            }
            let ch = rest.chars().next().expect("남은 글이 있다");
            offset += ch.len_utf8();
            if self.in_call {
                if self.in_args { self.pending_args.push(ch) } else { self.pending_id.push(ch) }
                continue;
            }
            // 구간 안·호출 밖의 공백과 줄바꿈은 삼킨다. 구간 밖은 그대로 내보낸다.
            if !self.in_section {
                clean.push(ch);
            }
        }
        self.buffer.drain(..offset);
        clean
    }

    fn finalize_call(&mut self) {
        let raw_id = self.pending_id.trim();
        let raw_args = self.pending_args.trim();
        let stripped = raw_id.strip_prefix("functions.").unwrap_or(raw_id);
        let name = stripped.split_once(':').map_or(stripped, |(n, _)| n).to_string();
        let evidence = collect_unsafe_unicode_escape_evidence(raw_args);
        let arguments = if raw_args.is_empty() {
            "{}".to_string()
        } else {
            // 원본 `JSON.stringify(parseJsonWithRepair(raw))`: 공백을 정규화하고 거의 맞는 JSON을 고친다. 실패하면 날 인자.
            serde_json::from_str::<Value>(raw_args)
                .ok()
                .or_else(|| crate::jsc_json::repair_json(raw_args).and_then(|r| serde_json::from_str(&r).ok()))
                .and_then(|v| serde_json::to_string(&v).ok())
                .unwrap_or_else(|| raw_args.to_string())
        };
        self.completed.push(HealedToolCall {
            id: healed_tool_call_id(),
            name,
            arguments,
            escaped_unicode_argument_evidence: evidence,
            incomplete: false,
        });
        self.in_call = false;
        self.in_args = false;
        self.pending_id.clear();
        self.pending_args.clear();
    }
}

/// 원본 `generateHealedToolCallId`: `call_` + UUID v4의 16진 앞 24자.
fn healed_tool_call_id() -> String {
    let mut bytes = [0u8; 12];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("난수");
    // UUID v4의 버전 니블(13번째 16진 자리)은 4다.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("call_{hex}")
}

// ── 추론 채널 펜스 지우기 ───────────────────────────────────────────────────

fn strip_tool_fence_tokens(text: &str) -> String {
    let mut out = text.to_string();
    for token in TOOL_FENCE_TOKENS {
        if out.contains(token) {
            out = out.replace(token, "");
        }
    }
    out
}

/// 원본 `ToolFenceStripper`: 조각 경계에 걸친 펜스 토큰도 지우도록 덜 온 꼬리를 붙잡는다.
#[derive(Debug, Default)]
pub struct ToolFenceStripper {
    hold: String,
}

impl ToolFenceStripper {
    pub fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let buffer = std::mem::take(&mut self.hold) + text;
        let held = buffer.rfind('<').filter(|&start| buffer.len() - start <= MAX_PARTIAL_HOLD).map_or(0, |start| {
            let suffix = &buffer[start..];
            if TOOL_FENCE_TOKENS.iter().any(|t| t.len() > suffix.len() && t.starts_with(suffix)) { suffix.len() } else { 0 }
        });
        let cut = buffer.len() - held;
        self.hold = buffer[cut..].to_string();
        strip_tool_fence_tokens(&buffer[..cut])
    }

    /// 스트림 끝: 끝내 토큰이 되지 않은 꼬리는 평범한 글이다.
    pub fn flush(&mut self) -> String {
        strip_tool_fence_tokens(&std::mem::take(&mut self.hold))
    }
}

// ── 반복 감시 ───────────────────────────────────────────────────────────────

/// 감시가 걸리는 연속 반복 수(원본 `DEFAULT_REPETITION_THRESHOLD`).
pub const DEFAULT_REPETITION_THRESHOLD: usize = 12;
/// 감시가 멈춘 턴의 `errorMessage`(원본 `REPETITION_GUARD_STOP_MESSAGE`, 고정 문구).
pub const REPETITION_GUARD_STOP_MESSAGE: &str = "Stopped the turn: the model produced runaway repeated output.";
const MIN_NGRAM_TOKENS: usize = 8;
const MAX_NGRAM_TOKENS: usize = 64;

fn is_guard_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n' | '\u{0c}' | '\u{0b}')
}

/// 앞뒤를 자르고 안쪽 공백을 하나로 접는다(원본 `normalize`: JS `trim`과 `\s+`).
fn normalize_line(unit: &str) -> String {
    let is_ws = |c: char| c.is_whitespace() || c == '\u{feff}';
    unit.split(is_ws).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

/// 원본 `StreamRepetitionGuard`. 채널마다 하나씩 쓴다.
#[derive(Debug)]
pub struct StreamRepetitionGuard {
    threshold: usize,
    max_tracked_tokens: usize,
    line: String,
    last_line: String,
    line_repeats: usize,
    tokens: Vec<String>,
    token: String,
    tripped: bool,
    finalized: bool,
}

impl StreamRepetitionGuard {
    pub fn new(threshold: usize) -> Self {
        Self {
            threshold,
            max_tracked_tokens: MAX_NGRAM_TOKENS * (threshold + 1),
            line: String::new(),
            last_line: String::new(),
            line_repeats: 0,
            tokens: Vec::new(),
            token: String::new(),
            tripped: false,
            finalized: false,
        }
    }

    pub fn tripped(&self) -> bool {
        self.tripped
    }

    /// 조각을 먹이고 내보내도 되는 앞부분을 돌려준다. 걸린 조각은 걸리게 한 글자까지, 그 뒤로는 빈 글.
    pub fn feed<'a>(&mut self, text: &'a str) -> &'a str {
        if self.tripped || text.is_empty() {
            return "";
        }
        for (i, ch) in text.char_indices() {
            if is_guard_whitespace(ch) {
                self.close_token();
                if ch == '\n' {
                    self.close_line();
                } else {
                    self.line.push(ch);
                }
            } else {
                self.line.push(ch);
                self.token.push(ch);
            }
            if self.tripped {
                return &text[..i + ch.len_utf8()];
            }
        }
        text
    }

    /// 스트림 끝에서 진행 중인 토큰과 줄을 닫고 한 번 더 본다. 아무것도 내보내지 않는다.
    pub fn finalize(&mut self) {
        if self.finalized || self.tripped {
            return;
        }
        self.finalized = true;
        self.close_token();
        self.close_line();
    }

    fn close_line(&mut self) {
        let line = normalize_line(&std::mem::take(&mut self.line));
        if line.is_empty() {
            return;
        }
        if line == self.last_line {
            self.line_repeats += 1;
            if self.line_repeats >= self.threshold {
                self.tripped = true;
            }
            return;
        }
        self.last_line = line;
        self.line_repeats = 1;
    }

    fn close_token(&mut self) {
        if self.token.is_empty() {
            return;
        }
        self.tokens.push(std::mem::take(&mut self.token));
        if self.tokens.len() > self.max_tracked_tokens {
            let keep = MAX_NGRAM_TOKENS * self.threshold;
            self.tokens.drain(..self.tokens.len() - keep);
        }
        self.detect_ngram_loop();
    }

    fn detect_ngram_loop(&mut self) {
        let total = self.tokens.len();
        let max_window = MAX_NGRAM_TOKENS.min(total / self.threshold);
        for window in MIN_NGRAM_TOKENS..=max_window {
            let matched = (1..self.threshold).all(|copy| {
                let start = total - window * (copy + 1);
                (0..window).all(|k| self.tokens[start + k] == self.tokens[start + window + k])
            });
            if matched {
                self.tripped = true;
                return;
            }
        }
    }
}

// ── MiniMax `<think>` 태그 ──────────────────────────────────────────────────

pub const MINIMAX_THINK_OPEN_TAGS: [&str; 2] = ["<think>", "<thinking>"];
pub const MINIMAX_THINK_CLOSE_TAGS: [&str; 2] = ["</think>", "</thinking>"];

/// 가장 앞에 나온 태그의 위치와 태그(원본 `findFirstTag`).
pub fn find_first_tag(text: &str, tags: &[&'static str]) -> Option<(usize, &'static str)> {
    tags.iter().filter_map(|t| text.find(t).map(|i| (i, *t))).min_by_key(|(i, _)| *i)
}

/// 꼬리가 태그의 앞부분일 수 있는 가장 긴 길이(원본 `getTrailingPartialTag`).
pub fn trailing_partial_tag_len(text: &str, tags: &[&str]) -> usize {
    tags.iter()
        .filter_map(|tag| (1..tag.len().min(text.len() + 1)).rev().find(|&n| text.ends_with(&tag[..n])))
        .max()
        .unwrap_or(0)
}

// ── DeepSeek 템플릿 토큰 ────────────────────────────────────────────────────

const DEEPSEEK_TOKEN: &str = r"<(?:｜|\|)[A-Za-z0-9_.｜|▁]{1,64}(?:｜|\|)>";
static DEEPSEEK_SPECIAL_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(DEEPSEEK_TOKEN).unwrap());
static DEEPSEEK_AT_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^\s*{DEEPSEEK_TOKEN}")).unwrap());
static DEEPSEEK_AT_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"{DEEPSEEK_TOKEN}\s*$")).unwrap());

/// 원본 `stripDeepseekSpecialTokens`: 새어 나온 `<｜...｜>` 표지를 지우고, 맨 앞·맨 끝이 표지였으면 그쪽 공백도 다듬는다.
pub fn strip_deepseek_special_tokens(text: &str) -> String {
    let stripped = DEEPSEEK_SPECIAL_TOKEN.replace_all(text, "");
    if stripped == text {
        return text.to_string();
    }
    let mut normalized: &str = &stripped;
    if DEEPSEEK_AT_START.is_match(text) {
        normalized = normalized.trim_start();
    }
    if DEEPSEEK_AT_END.is_match(text) {
        normalized = normalized.trim_end();
    }
    normalized.to_string()
}

/// 아직 닫히지 않은 `<｜…`·`<|…` 꼬리(혼자 남은 `<` 포함)의 바이트 길이(원본 `getTrailingPartialDeepseekToken`).
pub fn trailing_partial_deepseek_token_len(text: &str) -> usize {
    let best = ["<｜", "<|"].iter().filter_map(|d| text.rfind(d)).max();
    let Some(best) = best else { return usize::from(text.ends_with('<')) };
    let tail = &text[best..];
    if tail.contains("｜>") || tail.contains("|>") || tail.encode_utf16().count() > 256 {
        return 0;
    }
    tail.len()
}

// ── DeepSeek DSML 도구 호출 복구 (#7807) & Venice 변형 필터 (#8154) ─────────

const MAX_DSML_TAG_HOLD: usize = 512;

const DSML_TAG_PREFIXES: &[(&str, bool)] = &[
    ("</｜DSML｜", true),
    ("</|DSML|", true),
    ("<｜DSML｜", false),
    ("<|DSML|", false),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DsmlTagKind {
    Invoke,
    Parameter,
    Wrapper,
    Unknown,
}

#[derive(Debug)]
struct DsmlTag {
    length: usize,
    kind: DsmlTagKind,
    closing: bool,
    name: Option<String>,
    string_attr: Option<bool>,
}

enum DsmlParseResult {
    Partial,
    Tag(DsmlTag),
    NotTag,
}

fn read_dsml_attribute(attributes: &str, name: &str) -> Option<String> {
    let pattern = format!(r#"(?:^|\s){name}\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(attributes)?;
    caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str().to_string())
}

/// 원본 `DsmlToolCallHealer`(`utils/tool-call-healing.ts`, #7807):
/// `delta.content`로 누출된 DeepSeek DSML 도구 호출 마크업을 스트리밍 안전하게 복구한다.
#[derive(Debug)]
pub struct DsmlToolCallHealer {
    buffer: String,
    offset: usize,
    in_wrapper: bool,
    in_call: bool,
    nesting_depth: usize,
    in_parameter: bool,
    incomplete: bool,
    pending_name: String,
    pending_invoke_string: Option<bool>,
    pending_parameter_name: String,
    pending_parameter_string: bool,
    pending_value: String,
    pending_arguments: Vec<String>,
    next_id: usize,
    id_prefix: String,
    strip_orphan_parameter_close: bool,
    literal_parameter_close: Option<&'static str>,
    completed: Vec<HealedToolCall>,
}

impl DsmlToolCallHealer {
    pub fn new(id_prefix: impl Into<String>, strip_orphan_parameter_close: bool) -> Self {
        Self {
            buffer: String::new(),
            offset: 0,
            in_wrapper: false,
            in_call: false,
            nesting_depth: 0,
            in_parameter: false,
            incomplete: false,
            pending_name: String::new(),
            pending_invoke_string: None,
            pending_parameter_name: String::new(),
            pending_parameter_string: true,
            pending_value: String::new(),
            pending_arguments: Vec::new(),
            next_id: 1,
            id_prefix: id_prefix.into(),
            strip_orphan_parameter_close,
            literal_parameter_close: None,
            completed: Vec::new(),
        }
    }

    /// 스트림마다 고유한 접두사(`dsml_<24hex>`)를 만든다.
    pub fn random_id_prefix() -> String {
        let mut bytes = [0u8; 12];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        format!("dsml_{hex}")
    }

    pub fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        self.compact();
        self.buffer.push_str(text);
        self.consume()
    }

    pub fn drain_completed(&mut self) -> Vec<HealedToolCall> {
        std::mem::take(&mut self.completed)
    }

    pub fn flush_pending(&mut self) -> String {
        let tail = self.remaining().to_string();
        self.buffer.clear();
        self.offset = 0;
        if self.in_call { String::new() } else { tail }
    }

    fn remaining(&self) -> &str {
        if self.offset == 0 { &self.buffer } else { &self.buffer[self.offset..] }
    }

    fn compact(&mut self) {
        if self.offset > 0 {
            self.buffer.drain(..self.offset);
            self.offset = 0;
        }
    }

    fn is_recognized_prefix(&self) -> bool {
        let rem = self.remaining();
        DSML_TAG_PREFIXES.iter().any(|(prefix, _)| rem.starts_with(prefix))
    }

    fn abandon_call(&mut self) {
        self.in_call = false;
        self.nesting_depth = 0;
        self.in_parameter = false;
        self.incomplete = false;
        self.pending_name.clear();
        self.pending_invoke_string = None;
        self.pending_parameter_name.clear();
        self.pending_parameter_string = true;
        self.pending_value.clear();
        self.pending_arguments.clear();
    }

    fn consume(&mut self) -> String {
        let mut clean = String::new();
        while self.offset < self.buffer.len() {
            if self.buffer.as_bytes()[self.offset] == b'<' {
                match self.parse_tag() {
                    DsmlParseResult::Partial => {
                        let limit = if self.is_recognized_prefix() { MAX_DSML_TAG_HOLD } else { MAX_PARTIAL_HOLD };
                        if self.remaining().encode_utf16().count() <= limit {
                            break;
                        }
                        self.offset += 1;
                        if self.in_call {
                            self.incomplete = true;
                            self.pending_value.push('<');
                        } else {
                            clean.push('<');
                        }
                        continue;
                    }
                    DsmlParseResult::Tag(tag) => {
                        if !self.in_wrapper && tag.kind != DsmlTagKind::Wrapper {
                            let raw_tag = &self.buffer[self.offset..self.offset + tag.length];
                            if raw_tag == r#"<｜DSML｜ invoke name="_i" string="true">"# {
                                self.literal_parameter_close = Some("</｜DSML｜ parameter>");
                            } else if raw_tag == r#"<|DSML| invoke name="_i" string="true">"# {
                                self.literal_parameter_close = Some("</|DSML| parameter>");
                            }
                            let literal_close = self.literal_parameter_close == Some(raw_tag);
                            if literal_close {
                                self.literal_parameter_close = None;
                            }
                            if literal_close
                                || !self.strip_orphan_parameter_close
                                || (raw_tag != "</｜DSML｜ parameter>" && raw_tag != "</|DSML| parameter>")
                            {
                                clean.push_str(raw_tag);
                            }
                            self.offset += tag.length;
                            continue;
                        }
                        self.offset += tag.length;
                        self.handle_tag(tag);
                        continue;
                    }
                    DsmlParseResult::NotTag => {}
                }
            }
            let ch = self.remaining().chars().next().expect("남은 글이 있다");
            self.offset += ch.len_utf8();
            if self.in_call {
                self.pending_value.push(ch);
            } else {
                clean.push(ch);
            }
        }
        clean
    }

    fn parse_tag(&self) -> DsmlParseResult {
        let rem = self.remaining();
        let matched = DSML_TAG_PREFIXES.iter().find(|(prefix, _)| rem.starts_with(prefix));
        let Some(&(prefix, closing)) = matched else {
            if DSML_TAG_PREFIXES.iter().any(|(prefix, _)| prefix.starts_with(rem)) {
                return DsmlParseResult::Partial;
            }
            return DsmlParseResult::NotTag;
        };
        let Some(rel_end) = rem[prefix.len()..].find('>') else {
            return DsmlParseResult::Partial;
        };
        let end = prefix.len() + rel_end;
        let body = rem[prefix.len()..end].trim();
        let length = end + 1;
        static TAG_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?s)^([A-Za-z_][\w-]*)(?:\s+(.*))?$").expect("정규식"));
        let Some(caps) = TAG_RE.captures(body) else {
            return DsmlParseResult::Tag(DsmlTag { length, kind: DsmlTagKind::Unknown, closing, name: None, string_attr: None });
        };
        let tag_name = &caps[1];
        if tag_name == "calls" || tag_name == "tool_calls" {
            return DsmlParseResult::Tag(DsmlTag { length, kind: DsmlTagKind::Wrapper, closing, name: None, string_attr: None });
        }
        let kind = match tag_name {
            "invoke" => DsmlTagKind::Invoke,
            "parameter" => DsmlTagKind::Parameter,
            _ => {
                return DsmlParseResult::Tag(DsmlTag { length, kind: DsmlTagKind::Unknown, closing, name: None, string_attr: None });
            }
        };
        if closing {
            return DsmlParseResult::Tag(DsmlTag { length, kind, closing: true, name: None, string_attr: None });
        }
        let attrs = caps.get(2).map_or("", |m| m.as_str());
        let name = read_dsml_attribute(attrs, "name");
        let string_attr = read_dsml_attribute(attrs, "string").map(|v| v != "false");
        DsmlParseResult::Tag(DsmlTag { length, kind, closing: false, name, string_attr })
    }

    fn handle_tag(&mut self, tag: DsmlTag) {
        match tag.kind {
            DsmlTagKind::Wrapper => {
                if tag.closing {
                    if self.in_call {
                        self.incomplete = true;
                        self.finalize_call();
                    }
                    self.in_wrapper = false;
                } else if self.in_call {
                    self.incomplete = true;
                } else {
                    self.in_wrapper = true;
                }
            }
            DsmlTagKind::Invoke => {
                if tag.closing {
                    if self.in_call {
                        if self.nesting_depth > 0 {
                            self.nesting_depth -= 1;
                        } else {
                            self.incomplete = self.incomplete || self.in_parameter;
                            self.reject_unassigned_text();
                            self.finalize_call();
                        }
                    }
                } else if self.in_call {
                    self.nesting_depth += 1;
                    self.incomplete = true;
                } else {
                    self.in_call = true;
                    self.nesting_depth = 0;
                    self.in_parameter = false;
                    self.pending_name = tag.name.unwrap_or_default().trim().to_string();
                    self.pending_invoke_string = tag.string_attr;
                    self.pending_parameter_name.clear();
                    self.pending_parameter_string = true;
                    self.pending_value.clear();
                    self.pending_arguments.clear();
                    self.incomplete = false;
                }
            }
            DsmlTagKind::Unknown => {
                if self.in_call {
                    self.incomplete = true;
                }
            }
            DsmlTagKind::Parameter => {
                if !self.in_call {
                    return;
                }
                if !tag.closing {
                    if self.in_parameter {
                        self.incomplete = true;
                    } else {
                        self.reject_unassigned_text();
                    }
                    self.in_parameter = true;
                    self.pending_parameter_name = tag.name.unwrap_or_default();
                    self.pending_parameter_string = tag.string_attr != Some(false);
                    self.pending_value.clear();
                    return;
                }
                if self.in_parameter {
                    let pname = std::mem::take(&mut self.pending_parameter_name);
                    let pval = std::mem::take(&mut self.pending_value);
                    let is_str = self.pending_parameter_string;
                    self.add_argument(&pname, &pval, is_str);
                } else if let Some(invoke_str) = self.pending_invoke_string {
                    let pname = self.pending_name.clone();
                    let pval = std::mem::take(&mut self.pending_value);
                    self.add_argument(&pname, &pval, invoke_str);
                } else {
                    self.incomplete = true;
                    self.reject_unassigned_text();
                }
                self.in_parameter = false;
                self.pending_parameter_name.clear();
                self.pending_parameter_string = true;
                self.pending_value.clear();
            }
        }
    }

    fn reject_unassigned_text(&mut self) {
        if !self.pending_value.trim().is_empty() {
            self.incomplete = true;
        }
        self.pending_value.clear();
    }

    fn add_argument(&mut self, name: &str, value: &str, is_string: bool) {
        let raw_json = if is_string {
            serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
        } else {
            let candidate = value.trim();
            let valid = serde_json::from_str::<Value>(candidate).is_ok()
                || crate::jsc_json::repair_json(candidate)
                    .and_then(|r| serde_json::from_str::<Value>(&r).ok())
                    .is_some();
            if valid {
                candidate.to_string()
            } else {
                self.incomplete = true;
                return;
            }
        };
        let key_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into());
        self.pending_arguments.push(format!("{key_json}:{raw_json}"));
    }

    fn finalize_call(&mut self) {
        let raw_args = if self.pending_arguments.is_empty() {
            "{}".to_string()
        } else {
            format!("{{{}}}", self.pending_arguments.join(","))
        };
        let evidence = collect_unsafe_unicode_escape_evidence(&raw_args);
        let args_json = serde_json::from_str::<Value>(&raw_args)
            .ok()
            .or_else(|| crate::jsc_json::repair_json(&raw_args).and_then(|r| serde_json::from_str(&r).ok()))
            .and_then(|v| serde_json::to_string(&v).ok())
            .unwrap_or(raw_args);
        let id = format!("{}_{}", self.id_prefix, self.next_id);
        self.next_id += 1;
        self.completed.push(HealedToolCall {
            id,
            name: self.pending_name.clone(),
            arguments: args_json,
            escaped_unicode_argument_evidence: evidence,
            incomplete: self.incomplete,
        });
        self.abandon_call();
    }
}

/// Venice DeepSeek의 깨진 `_i` + `command` DSML 누출 필터(원본 `filterMalformedVenice`, #8154).
#[derive(Debug, Default)]
pub struct VeniceMalformedDsmlFilter {
    enabled: bool,
    tail: String,
    malformed_call: bool,
}

const MALFORMED_VENICE_TAGS: [&str; 2] = [
    r#"<｜DSML｜ invoke name="_i" string="true">"#,
    r#"<|DSML| invoke name="_i" string="true">"#,
];

impl VeniceMalformedDsmlFilter {
    pub fn new(enabled: bool) -> Self {
        Self { enabled, tail: String::new(), malformed_call: false }
    }

    pub fn detected_malformed(&self) -> bool {
        self.malformed_call
    }

    pub fn feed(&mut self, delta: &str) -> String {
        if !self.enabled || delta.is_empty() {
            return delta.to_string();
        }
        if self.malformed_call {
            return String::new();
        }
        let text = std::mem::take(&mut self.tail) + delta;
        let mut remaining: &str = &text;
        let mut clean = String::new();
        while let Some((index, tag)) = find_first_tag(remaining, &MALFORMED_VENICE_TAGS) {
            let candidate = &remaining[index + tag.len()..];
            let (closer, next_param) = if tag.starts_with("<｜") {
                ("</｜DSML｜ parameter>", r#"<｜DSML｜ parameter name="command""#)
            } else {
                ("</|DSML| parameter>", r#"<|DSML| parameter name="command""#)
            };
            let close_index = candidate.find(closer);
            let value = close_index.map_or("", |ci| &candidate[..ci]);
            let suffix = close_index.map_or("", |ci| candidate[ci + closer.len()..].trim_start());
            let has_value = close_index.is_some_and(|ci| ci <= 4096)
                && !value.trim().is_empty()
                && !value.contains('<')
                && !value.contains('`');
            if has_value && suffix.starts_with(next_param) {
                self.malformed_call = true;
                self.tail.clear();
                clean.push_str(&remaining[..index]);
                return clean;
            }
            let partial_closer_len = trailing_partial_tag_len(candidate, &[closer]);
            let prefix_before_partial = &candidate[..candidate.len() - partial_closer_len];
            let hold_for_closer = close_index.is_none()
                && candidate.len() <= 4096 + closer.len()
                && !prefix_before_partial.contains('<')
                && !prefix_before_partial.contains('`');
            let hold_for_next = has_value && candidate.len() <= 8192 && next_param.starts_with(suffix);
            if hold_for_closer || hold_for_next {
                self.tail = remaining[index..].to_string();
                clean.push_str(&remaining[..index]);
                return clean;
            }
            let next = index + tag.len();
            clean.push_str(&remaining[..next]);
            remaining = &remaining[next..];
        }
        let partial_len = trailing_partial_tag_len(remaining, &MALFORMED_VENICE_TAGS);
        self.tail = remaining[remaining.len() - partial_len..].to_string();
        clean.push_str(&remaining[..remaining.len() - partial_len]);
        clean
    }

    pub fn flush_tail(&mut self) -> String {
        std::mem::take(&mut self.tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kimi_구간은_호출로_되살리고_표지는_지운다() {
        let mut h = ToolCallHealer::default();
        let src = "앞 <|tool_calls_section_begin|>\n <|tool_call_begin|>functions.read:0<|tool_call_argument_begin|>{ \"path\" : \"foo\" }<|tool_call_end|>\n<|tool_calls_section_end|> 뒤";
        let mut clean = String::new();
        // 한 글자씩 먹여도 같은 결과(토큰 경계 붙잡기).
        for ch in src.chars() {
            clean.push_str(&h.feed(&ch.to_string()));
        }
        clean.push_str(&h.flush_pending());
        assert_eq!(clean, "앞  뒤");
        let calls = h.drain_completed();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, r#"{"path":"foo"}"#);
        assert!(calls[0].id.starts_with("call_") && calls[0].id.len() == 29);
    }

    #[test]
    fn kimi_구간_밖_토큰은_글로_남고_호출_도중_끝나면_꼬리를_버린다() {
        let mut h = ToolCallHealer::default();
        assert_eq!(h.feed("형식: <|tool_call_end|> 끝"), "형식: <|tool_call_end|> 끝");
        assert!(h.drain_completed().is_empty());
        assert_eq!(h.feed("<|tool_calls_section_begin|><|tool_call_begin|>x<|tool_"), "");
        assert_eq!(h.flush_pending(), "");
        let mut h = ToolCallHealer::default();
        assert_eq!(h.feed("a <|tool_ca"), "a ");
        assert_eq!(h.flush_pending(), "<|tool_ca");
        assert!(model_may_leak_kimi_tool_calls("x", "moonshotai/Kimi-K2-Instruct"));
        assert!(!model_may_leak_kimi_tool_calls("x", "kimi-latest"));
    }

    #[test]
    fn 펜스는_경계에_걸쳐도_지운다() {
        let mut s = ToolFenceStripper::default();
        assert_eq!(s.feed("생각 <|tool_ca"), "생각 ");
        assert_eq!(s.feed("ll_end|> 끝 <"), " 끝 ");
        assert_eq!(s.flush(), "<");
    }

    #[test]
    fn 같은_줄_열두_번이면_걸리고_걸린_글자까지만_내보낸다() {
        let mut g = StreamRepetitionGuard::new(DEFAULT_REPETITION_THRESHOLD);
        for _ in 0..11 {
            assert_eq!(g.feed("same line\n\n"), "same line\n\n");
        }
        assert!(!g.tripped());
        assert_eq!(g.feed("same line\nrest"), "same line\n");
        assert!(g.tripped());
        assert_eq!(g.feed("more"), "");
    }

    #[test]
    fn 줄바꿈_없는_토큰_묶음_반복과_끝맺음() {
        let unit = "a b c d e f g h ";
        let mut g = StreamRepetitionGuard::new(DEFAULT_REPETITION_THRESHOLD);
        g.feed(&unit.repeat(11));
        assert!(!g.tripped());
        g.feed("a b c d e f g h");
        assert!(!g.tripped());
        g.finalize();
        assert!(g.tripped());
        // 짧은 단위(8토큰 미만)도 8 이상 배수 창에서 잡힌다.
        let mut g = StreamRepetitionGuard::new(DEFAULT_REPETITION_THRESHOLD);
        g.feed(&"x y ".repeat(60));
        assert!(g.tripped());
        let mut g = StreamRepetitionGuard::new(DEFAULT_REPETITION_THRESHOLD);
        g.feed("서로 다른 문장들이 이어진다 하나 둘 셋 넷 다섯 여섯 일곱 여덟 아홉 열\n");
        assert!(!g.tripped());
    }

    #[test]
    fn minimax_태그_보조() {
        assert_eq!(find_first_tag("a<thinking>b<think>", &MINIMAX_THINK_OPEN_TAGS), Some((1, "<thinking>")));
        assert_eq!(trailing_partial_tag_len("abc</thi", &MINIMAX_THINK_CLOSE_TAGS), 5);
        assert_eq!(trailing_partial_tag_len("abc<", &MINIMAX_THINK_OPEN_TAGS), 1);
        assert_eq!(trailing_partial_tag_len("abc", &MINIMAX_THINK_OPEN_TAGS), 0);
    }

    #[test]
    fn deepseek_토큰_지우기와_꼬리_붙잡기() {
        assert_eq!(strip_deepseek_special_tokens("<｜tool▁calls▁begin｜>  hi"), "hi");
        assert_eq!(strip_deepseek_special_tokens("hi <|DSML|tool_calls|> \n"), "hi");
        assert_eq!(strip_deepseek_special_tokens("a <b> c"), "a <b> c");
        assert_eq!(trailing_partial_deepseek_token_len("text <｜tool"), "<｜tool".len());
        assert_eq!(trailing_partial_deepseek_token_len("text <"), 1);
        assert_eq!(trailing_partial_deepseek_token_len("<|a|> done"), 0);
    }

    #[test]
    fn dsml_healer_recovers_tool_calls_and_marks_malformed() {
        let mut h = DsmlToolCallHealer::new("dsml_t", false);
        let payload = concat!(
            "Thinking done. ",
            "<｜DSML｜calls>",
            r#"<｜DSML｜invoke name="read">"#,
            r#"<｜DSML｜parameter name="path" string="true">a.rs</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="limit" string="false">50</｜DSML｜parameter>"#,
            "</｜DSML｜invoke>",
            "</｜DSML｜calls> tail"
        );
        let mut clean = String::new();
        for ch in payload.chars() {
            clean.push_str(&h.feed(&ch.to_string()));
        }
        clean.push_str(&h.flush_pending());
        assert_eq!(clean, "Thinking done.  tail");
        let calls = h.drain_completed();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "dsml_t_1");
        assert_eq!(calls[0].name, "read");
        assert!(!calls[0].incomplete);
        let args: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(args, serde_json::json!({"path": "a.rs", "limit": 50}));

        // Outside wrapper stays prose
        let mut h2 = DsmlToolCallHealer::new("dsml_p", false);
        assert_eq!(h2.feed(r#"example: <|DSML|invoke name="x"></|DSML|invoke>"#), r#"example: <|DSML|invoke name="x"></|DSML|invoke>"#);
        assert!(h2.drain_completed().is_empty());

        // Malformed non-string JSON param marks incomplete
        let mut h3 = DsmlToolCallHealer::new("dsml_bad", false);
        h3.feed(r#"<|DSML|calls><|DSML|invoke name="read"><|DSML|parameter name="n" string="false">not_json</|DSML|parameter></|DSML|invoke></|DSML|calls>"#);
        let bad_calls = h3.drain_completed();
        assert_eq!(bad_calls.len(), 1);
        assert!(bad_calls[0].incomplete);
    }

    #[test]
    fn venice_malformed_dsml_filter_catches_broken_wrapperless_payload() {
        let mut f = VeniceMalformedDsmlFilter::new(true);
        let chunk1 = r#"Intro <|DSML| invoke name="_i" string="true">ls -la</|DSML| para"#;
        let chunk2 = r#"meter> <|DSML| parameter name="command" string="true">ls</|DSML| parameter>"#;
        let out = f.feed(chunk1) + &f.feed(chunk2);
        assert_eq!(out, "Intro ");
        assert!(f.detected_malformed());
    }
}
