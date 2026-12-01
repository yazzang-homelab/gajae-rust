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
        self.completed.push(HealedToolCall { id: healed_tool_call_id(), name, arguments, escaped_unicode_argument_evidence: evidence });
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
}
