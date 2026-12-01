//! 결정화(`deep-interview --crystallize`)의 글 분석 도구. 원본 `deep-interview-crystallize.ts`의 낱말 나누기
//! (`Intl.Segmenter("en", {granularity: "word"})`)·근거 낱말(`evidenceTerms`)·의미 윤곽(`semanticProfile`)·
//! 인용 경계(`anchoredClause`)·뒤따르는 정정(`hasLaterSupersedingCorrection`) 같은 판정을 옮긴다.
//!
//! - JS 정규식은 [`js_pattern`]으로 옮겨 쓴다: `\b`는 ASCII 낱말 경계, `\d`는 `[0-9]`, `\s`는 JS 공백, `\w`는 ASCII,
//!   `.`은 줄 끝 글자를 뺀 글자다. 뒤를 엿보는(lookaround) 식은 `fancy_regex`로 돌린다.
//! - 글 위치는 JS의 UTF-16 대신 바이트 위치를 쓴다. 원본은 위치를 서로 비교하거나 잘라 내는 데만 쓰므로 결과가 같다.
//! - 낱말 나누기는 UAX #29 규칙에 ICU 고유 처리(한글 음절·가나·한자는 사전 구간, 홀로 선 `_`는 낱말 아님)를 더했다.
//!   한자·가나 구간은 ICU가 사전으로 더 잘게 나누지만 여기서는 같은 문자 무리끼리 한 낱말로 둔다(알려진 차이).

use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;

pub(super) use gjc_tui::autocomplete::js_trim;

const JS_SPACE: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
const ASCII_WORD_BOUNDARY_FANCY: &str = "(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))";

/// JS 정규식 글을 Rust 정규식 글로 옮긴다(`fancy`면 `fancy_regex`용 `\b`).
pub(super) fn js_pattern(pattern: &str, ignore_case: bool, fancy: bool) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    if ignore_case {
        out.push_str("(?i)");
    }
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let Some(next) = chars.next() else { break };
                match next {
                    'b' if !in_class => out.push_str(if fancy { ASCII_WORD_BOUNDARY_FANCY } else { r"(?-u:\b)" }),
                    'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                    's' => {
                        if in_class {
                            out.push_str(JS_SPACE);
                        } else {
                            out.push('[');
                            out.push_str(JS_SPACE);
                            out.push(']');
                        }
                    }
                    'w' => out.push_str(if in_class { "A-Za-z0-9_" } else { "[A-Za-z0-9_]" }),
                    'u' => {
                        let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                        out.push_str(&format!("\\x{{{hex}}}"));
                    }
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            '[' if !in_class => {
                in_class = true;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.push('^');
                    chars.next();
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            '.' if !in_class => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
            other => out.push(other),
        }
    }
    out
}

/// JS 정규식(뒤를 엿보지 않는 것). `re!("식")`, 대소문자 무시는 `re!("식", i)`.
macro_rules! re {
    ($p:expr) => {{
        static R: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(&$crate::workflow_state::di_crystal_text::js_pattern($p, false, false)).expect("정규식"));
        &*R
    }};
    ($p:expr, i) => {{
        static R: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(&$crate::workflow_state::di_crystal_text::js_pattern($p, true, false)).expect("정규식"));
        &*R
    }};
}

/// 뒤를 엿보는 JS 정규식(`fancy_regex`).
macro_rules! fre {
    ($p:expr) => {{
        static R: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| fancy_regex::Regex::new(&$crate::workflow_state::di_crystal_text::js_pattern($p, false, true)).expect("정규식"));
        &*R
    }};
    ($p:expr, i) => {{
        static R: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| fancy_regex::Regex::new(&$crate::workflow_state::di_crystal_text::js_pattern($p, true, true)).expect("정규식"));
        &*R
    }};
}

pub(super) use {fre, re};

/// `fancy_regex` 찾기(실패는 못 찾음으로).
pub(super) fn f_match(re: &fancy_regex::Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}

/// `fancy_regex` 맞은 자리들(바이트 시작·끝).
pub(super) fn f_find_all(re: &fancy_regex::Regex, text: &str) -> Vec<(usize, usize)> {
    re.find_iter(text).filter_map(Result::ok).map(|m| (m.start(), m.end())).collect()
}

/// JS `String.prototype.split(정규식)`(잡는 무리 없음).
pub(super) fn f_split<'a>(re: &fancy_regex::Regex, text: &'a str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut last = 0;
    for (start, end) in f_find_all(re, text) {
        if end == start {
            continue;
        }
        out.push(&text[last..start]);
        last = end;
    }
    out.push(&text[last..]);
    out
}

pub(super) fn nfc(value: &str) -> String {
    value.nfc().collect()
}

pub(super) fn code_points(value: &str) -> usize {
    value.chars().count()
}

/// JS 줄 끝 글자(`.`이 맞지 않는 글자).
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

// ───────────────────────────── 낱말 나누기 ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wb {
    Cr,
    Lf,
    Newline,
    Extend,
    Zwj,
    Ri,
    Format,
    Hebrew,
    ALetter,
    SingleQuote,
    DoubleQuote,
    MidNumLet,
    MidLetter,
    MidNum,
    Numeric,
    ExtendNumLet,
    WSegSpace,
    Han,
    Hiragana,
    Katakana,
    Hangul,
    Other,
}

static WB_CLASSES: LazyLock<Vec<(regex::Regex, Wb)>> = LazyLock::new(|| {
    [
        (r"\p{Script=Han}", Wb::Han),
        (r"\p{Script=Hiragana}", Wb::Hiragana),
        (r"[\x{AC00}-\x{D7A3}]", Wb::Hangul),
        (r"\p{WB=Katakana}", Wb::Katakana),
        (r"\p{WB=CR}", Wb::Cr),
        (r"\p{WB=LF}", Wb::Lf),
        (r"\p{WB=Newline}", Wb::Newline),
        (r"\p{WB=Extend}", Wb::Extend),
        (r"\p{WB=ZWJ}", Wb::Zwj),
        (r"\p{WB=Regional_Indicator}", Wb::Ri),
        (r"\p{WB=Format}", Wb::Format),
        (r"\p{WB=Hebrew_Letter}", Wb::Hebrew),
        (r"\p{WB=ALetter}", Wb::ALetter),
        (r"\p{WB=Single_Quote}", Wb::SingleQuote),
        (r"\p{WB=Double_Quote}", Wb::DoubleQuote),
        (r"\p{WB=MidNumLet}", Wb::MidNumLet),
        (r"\p{WB=MidLetter}", Wb::MidLetter),
        (r"\p{WB=MidNum}", Wb::MidNum),
        (r"\p{WB=Numeric}", Wb::Numeric),
        (r"\p{WB=ExtendNumLet}", Wb::ExtendNumLet),
        (r"\p{WB=WSegSpace}", Wb::WSegSpace),
    ]
    .into_iter()
    .map(|(p, c)| (regex::Regex::new(&format!("^{p}$")).expect("정규식"), c))
    .collect()
});

static EXT_PICT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\p{Extended_Pictographic}$").expect("정규식"));

fn wb_class(c: char) -> Wb {
    if c.is_ascii() {
        return match c {
            '\r' => Wb::Cr,
            '\n' => Wb::Lf,
            '\x0B' | '\x0C' => Wb::Newline,
            'A'..='Z' | 'a'..='z' => Wb::ALetter,
            '0'..='9' => Wb::Numeric,
            '\'' => Wb::SingleQuote,
            '"' => Wb::DoubleQuote,
            '.' => Wb::MidNumLet,
            ':' => Wb::MidLetter,
            ',' | ';' => Wb::MidNum,
            '_' => Wb::ExtendNumLet,
            ' ' => Wb::WSegSpace,
            _ => Wb::Other,
        };
    }
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    WB_CLASSES.iter().find(|(re, _)| re.is_match(s)).map_or(Wb::Other, |(_, class)| *class)
}

fn is_dictionary(class: Wb) -> bool {
    matches!(class, Wb::Han | Wb::Hiragana | Wb::Katakana | Wb::Hangul)
}

fn is_ahletter(class: Wb) -> bool {
    matches!(class, Wb::ALetter | Wb::Hebrew)
}

/// 낱말 덩어리(바탕 글자 + 붙는 글자).
struct Unit {
    class: Wb,
    start: usize,
    end: usize,
    base: char,
    last: char,
    pict: bool,
}

/// 원본 `Intl.Segmenter("en", {granularity: "word"})`: `(조각, isWordLike)` 목록.
pub(super) fn word_segments(text: &str) -> Vec<(&str, bool)> {
    let mut units: Vec<Unit> = Vec::new();
    for (i, c) in text.char_indices() {
        let class = wb_class(c);
        let attaches = matches!(class, Wb::Extend | Wb::Format | Wb::Zwj) && units.last().is_some_and(|u| !matches!(u.class, Wb::Cr | Wb::Lf | Wb::Newline));
        if attaches {
            let u = units.last_mut().expect("앞 덩어리");
            u.end = i + c.len_utf8();
            u.last = c;
            continue;
        }
        let mut buf = [0u8; 4];
        let pict = EXT_PICT.is_match(c.encode_utf8(&mut buf));
        units.push(Unit { class, start: i, end: i + c.len_utf8(), base: c, last: c, pict });
    }
    let mut out = Vec::new();
    let mut seg_start = 0usize;
    for i in 1..units.len() {
        if breaks_between(&units, i) {
            out.push(&units[seg_start..i]);
            seg_start = i;
        }
    }
    if !units.is_empty() {
        out.push(&units[seg_start..]);
    }
    out.into_iter()
        .map(|seg| {
            let s = &text[seg[0].start..seg[seg.len() - 1].end];
            let word = seg.iter().any(|u| is_ahletter(u.class) || u.class == Wb::Numeric || is_dictionary(u.class)) || seg.iter().filter(|u| u.class == Wb::ExtendNumLet).count() >= 2;
            (s, word)
        })
        .collect()
}

fn breaks_between(units: &[Unit], i: usize) -> bool {
    let prev = units[i - 1].class;
    let cur = units[i].class;
    let next = units.get(i + 1).map(|u| u.class);
    let prev2 = if i >= 2 { Some(units[i - 2].class) } else { None };
    if prev == Wb::Cr && cur == Wb::Lf {
        return false;
    }
    if matches!(prev, Wb::Cr | Wb::Lf | Wb::Newline) || matches!(cur, Wb::Cr | Wb::Lf | Wb::Newline) {
        return true;
    }
    if units[i - 1].last == '\u{200D}' && units[i].pict {
        return false;
    }
    if prev == Wb::WSegSpace && cur == Wb::WSegSpace {
        return false;
    }
    let mid_letter = |c: Wb| matches!(c, Wb::MidLetter | Wb::MidNumLet | Wb::SingleQuote);
    let mid_num = |c: Wb| matches!(c, Wb::MidNum | Wb::MidNumLet | Wb::SingleQuote);
    if is_ahletter(prev) && is_ahletter(cur) {
        return false;
    }
    if is_ahletter(prev) && mid_letter(cur) && next.is_some_and(is_ahletter) {
        return false;
    }
    if prev2.is_some_and(is_ahletter) && mid_letter(prev) && is_ahletter(cur) {
        return false;
    }
    if prev == Wb::Hebrew && cur == Wb::SingleQuote {
        return false;
    }
    if prev == Wb::Hebrew && cur == Wb::DoubleQuote && next == Some(Wb::Hebrew) {
        return false;
    }
    if prev2 == Some(Wb::Hebrew) && prev == Wb::DoubleQuote && cur == Wb::Hebrew {
        return false;
    }
    let alnum = |c: Wb| is_ahletter(c) || c == Wb::Numeric;
    if alnum(prev) && cur == Wb::Numeric || prev == Wb::Numeric && is_ahletter(cur) {
        return false;
    }
    if prev2 == Some(Wb::Numeric) && mid_num(prev) && cur == Wb::Numeric {
        return false;
    }
    if prev == Wb::Numeric && mid_num(cur) && next == Some(Wb::Numeric) {
        return false;
    }
    if (alnum(prev) || prev == Wb::ExtendNumLet) && cur == Wb::ExtendNumLet {
        return false;
    }
    if prev == Wb::ExtendNumLet && alnum(cur) {
        return false;
    }
    if prev == Wb::Ri && cur == Wb::Ri && units[..i].iter().rev().take_while(|u| u.class == Wb::Ri).count() % 2 == 1 {
        return false;
    }
    // ICU 사전 구간: 같은 문자 무리(가나의 장음 부호는 앞 가나에 붙는다)끼리 잇는다.
    if is_dictionary(prev) && is_dictionary(cur) && (prev == cur || (prev == Wb::Hiragana && units[i].base == '\u{30FC}')) {
        return false;
    }
    true
}

// ───────────────────────────── 근거 낱말 ─────────────────────────────

/// 넣은 차례를 지키는 낱말 모음(JS `Set<string>`).
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Terms(Vec<String>);

impl Terms {
    pub(super) fn insert(&mut self, term: impl Into<String>) {
        let term = term.into();
        if !self.0.contains(&term) {
            self.0.push(term);
        }
    }
    pub(super) fn has(&self, term: &str) -> bool {
        self.0.iter().any(|t| t == term)
    }
    pub(super) fn remove(&mut self, term: &str) {
        self.0.retain(|t| t != term);
    }
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter()
    }
    /// 모든 낱말이 `other`에 있는가.
    pub(super) fn all_in(&self, other: &Terms) -> bool {
        self.0.iter().all(|t| other.has(t))
    }
    pub(super) fn any_in(&self, other: &Terms) -> bool {
        self.0.iter().any(|t| other.has(t))
    }
    /// 같은 모음인가(크기와 원소).
    pub(super) fn same_set(&self, other: &Terms) -> bool {
        self.len() == other.len() && self.all_in(other)
    }
}

pub(super) const CJK_NEGATOR_TERMS: [&str; 12] = ["不", "無", "无", "没", "沒", "未", "否", "勿", "毋", "别", "別", "莫"];

pub(super) const SEMANTIC_EVIDENCE_TERMS: &[&str] = &[
    "no", "not", "never", "neither", "without", "cannot", "can't", "won't", "don't", "doesn't", "isn't", "aren't", "wasn't", "weren't", "shouldn't", "mustn't", "needn't", "must", "should", "need", "needs", "required", "require", "shall", "ought", "may",
    "might", "could", "would", "if", "unless", "provided", "assuming", "maybe", "perhaps", "possibly", "probably", "likely", "unlikely", "seems", "seem", "apparently", "or", "either", "alternatively", "instead", "rather", "but", "however", "although",
    "though", "except", "refuse", "refused", "reject", "rejected", "defer", "deferred", "pending", "uncertain", "unknown", "undecided", "unresolved", "unclear",
];

pub(super) const RESOLUTION_GENERIC_TERMS: &[&str] = &[
    "ok", "yes", "done", "resolved", "confirmed", "accepted", "fine", "selected", "select", "chosen", "choose", "set", "sets", "follow", "follows", "remain", "remains", "stays", "stay", "unchanged", "same", "different", "fixed", "defined", "available",
    "possible", "valid", "invalid", "answer", "answers", "decision", "decisions", "choice", "choices", "selection", "selections", "resolution", "resolutions", "determined", "specified",
];

const RESOLUTION_META_TERMS: &[&str] = &["answer", "answers", "decision", "decisions", "choice", "choices", "selection", "selections", "resolution", "resolutions", "determination", "determinations", "still", "decide"];

const RESOLUTION_QUESTION_TERMS: &[&str] = &[
    "what", "which", "when", "where", "why", "how", "whether", "is", "are", "does", "do", "can", "could", "should", "would", "will", "얼마", "몇", "무엇", "무엇을", "어떤", "언제", "어디", "왜", "어떻게", "인지", "인가", "多少", "幾", "什么", "什麼", "哪个", "哪個",
    "为何", "為何", "怎么", "怎麼", "如何", "何时", "何時", "哪里", "哪裡", "是否", "いくら", "何", "なに", "どの", "いつ", "どこ", "なぜ", "どう", "ですか",
];

pub(super) const CONFLICT_STATUS_TERMS: &[&str] = &[
    "dispute", "disputed", "disputes", "conflict", "conflicts", "contradiction", "contradictory", "uncertain", "unknown", "unresolved", "unclear", "undecided", "pending", "contested", "disagreement", "争议", "爭議", "冲突", "衝突", "분쟁", "충돌", "모순",
];

const SHORT_EVIDENCE_STOPWORDS: &[&str] = &["a", "an", "as", "at", "be", "by", "do", "he", "i", "if", "in", "is", "it", "me", "my", "of", "on", "or", "so", "to", "up", "us", "we"];
const LOWERCASE_SHORT_TECHNICAL_TERMS: &[&str] = &["ai", "cd", "ci", "db", "gb", "go", "id", "io", "ip", "js", "kb", "mb", "ml", "ms", "ns", "os", "s", "tb", "ts", "ui", "us", "vm"];
pub(super) const LONG_TECHNICAL_TERMS: &[&str] = &["rust", "python", "java", "swift", "kotlin", "ruby", "scala", "elixir", "erlang"];
const EVIDENCE_IGNORED: &[&str] = &["and", "are", "can", "does", "for", "how", "needs", "requirement", "requirements", "that", "the", "this", "was", "were", "what", "when", "where", "which", "why", "will", "with", "want", "use", "using"];

pub(super) fn in_list(list: &[&str], value: &str) -> bool {
    list.contains(&value)
}

fn has_kanji_kana(value: &str) -> bool {
    re!(r"[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}]").is_match(value)
}

/// 원본 `isMeaningfulEvidenceWord`.
fn is_meaningful_evidence_word(value: &str) -> bool {
    let n = code_points(value);
    n >= 3 || (n >= 2 && has_kanji_kana(value)) || in_list(SEMANTIC_EVIDENCE_TERMS, &value.to_lowercase()) || value.chars().any(|c| CJK_NEGATOR_TERMS.iter().any(|t| t.starts_with(c) && t.chars().count() == 1))
}

/// 원본 `isShortTechnicalIdentifier`.
pub(super) fn is_short_technical_identifier(value: &str) -> bool {
    let n = code_points(value);
    let uppercase = re!(r"^[A-Z0-9]").is_match(value) && value != "A" && value != "I";
    (1..=2).contains(&n)
        && re!(r"^[A-Za-z0-9][A-Za-z0-9+#.-]*$").is_match(value)
        && (uppercase || (!in_list(SHORT_EVIDENCE_STOPWORDS, &value.to_lowercase()) && in_list(LOWERCASE_SHORT_TECHNICAL_TERMS, &value.to_lowercase())))
}

/// 원본 `evidenceTerms`.
pub(super) fn evidence_terms(value: &str) -> Terms {
    let canonical = nfc(value);
    let normalized = canonical.to_lowercase();
    let mut terms = Terms::default();
    for (segment, word) in word_segments(&canonical) {
        if !word || !(is_meaningful_evidence_word(segment) || is_short_technical_identifier(segment)) {
            continue;
        }
        let lower = segment.to_lowercase();
        if !in_list(EVIDENCE_IGNORED, &lower) || in_list(SEMANTIC_EVIDENCE_TERMS, &lower) {
            terms.insert(lower);
        }
    }
    for m in re!(r"(?:\b[A-Za-z][A-Za-z0-9]*\.[A-Za-z0-9.]+\b|\b[A-Za-z][+#]{1,2})").find_iter(&canonical) {
        terms.insert(m.as_str().to_lowercase());
    }
    for m in re!(r"\p{Sc}").find_iter(&canonical) {
        terms.insert(m.as_str());
    }
    for c in re!(r"\b\d+(?:\.\d+)?\s*([A-Za-z]{1,3})\b").captures_iter(&canonical) {
        terms.insert(c[1].to_lowercase());
    }
    for negator in CJK_NEGATOR_TERMS {
        if normalized.contains(negator) {
            terms.insert(negator);
        }
    }
    terms
}

/// 원본 `quantitativeEvidenceTerms`.
pub(super) fn quantitative_evidence_terms(value: &str) -> Terms {
    let canonical = nfc(value);
    let mut terms = Terms::default();
    for m in re!(r"\p{Sc}|%|>=|<=|>|<").find_iter(&canonical) {
        terms.insert(m.as_str());
    }
    for m in re!(r"\b(?:zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|hundred|thousand|million|billion)\b").find_iter(&canonical.to_lowercase()) {
        terms.insert(m.as_str());
    }
    if re!(r"\d\s*:\s*\d").is_match(&canonical) {
        terms.insert(":");
    }
    for c in re!(r"\b(\d+(?:\.\d+)?)\s*([A-Za-z]+)?\b").captures_iter(&canonical) {
        terms.insert(&c[1]);
        if let Some(unit) = c.get(2) {
            let unit = unit.as_str();
            terms.insert(if unit.chars().count() <= 3 && re!("[A-Z]").is_match(unit) { unit.to_string() } else { unit.to_lowercase() });
        }
    }
    terms
}

/// 원본 `quantitativeEvidenceSequence`.
pub(super) fn quantitative_evidence_sequence(value: &str) -> Vec<String> {
    re!(r"\p{Sc}|%|>=|<=|>|<|:|\d+(?:\.\d+)?|[A-Za-z]+")
        .find_iter(&nfc(value))
        .map(|m| {
            let token = m.as_str();
            if token.chars().count() <= 3 && re!("[A-Z]").is_match(token) { token.to_string() } else { token.to_lowercase() }
        })
        .collect()
}

/// 원본 `caseSensitiveIdentifierTerms`.
pub(super) fn case_sensitive_identifier_terms(value: &str) -> Terms {
    let mut terms = Terms::default();
    for m in re!(r"\b[A-Za-z][A-Za-z0-9_]*\b").find_iter(&nfc(value)) {
        let term = m.as_str();
        let uppercase_count = term.chars().filter(char::is_ascii_uppercase).count();
        if term.contains('_') || (term.len() > 1 && term == term.to_uppercase()) || re!(r"[a-z0-9][A-Z]").is_match(term) || uppercase_count >= 2 {
            terms.insert(term);
        }
    }
    terms
}

/// 원본 `evidenceTermSequence`.
pub(super) fn evidence_term_sequence(value: &str) -> Vec<String> {
    let terms = evidence_terms(value);
    let canonical = nfc(value);
    let mut technical: Vec<(usize, usize, String)> = re!(r"(?:\b[A-Za-z][A-Za-z0-9]*\.[A-Za-z0-9.]+\b|\b[A-Za-z][+#]{1,2})").find_iter(&canonical).map(|m| (m.start(), m.end(), m.as_str().to_lowercase())).collect();
    for m in re!(r"\p{Sc}").find_iter(&canonical) {
        technical.push((m.start(), m.end(), m.as_str().to_string()));
    }
    for c in re!(r"\b\d+(?:\.\d+)?\s*([A-Za-z]{1,3})\b").captures_iter(&canonical) {
        let unit = c.get(1).expect("단위");
        technical.push((unit.start(), unit.end(), unit.as_str().to_lowercase()));
    }
    let mut parts: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for (segment, word) in word_segments(&canonical) {
        let index = offset;
        offset += segment.len();
        let lower = segment.to_lowercase();
        if word && !technical.iter().any(|(s, e, _)| index >= *s && index < *e) && terms.has(&lower) {
            parts.push((index, lower));
        }
    }
    parts.extend(technical.into_iter().map(|(s, _, t)| (s, t)));
    let mut parts: Vec<(usize, String)> = parts.into_iter().filter(|(_, t)| terms.has(t)).collect();
    parts.sort_by_key(|(i, _)| *i);
    parts.into_iter().map(|(_, t)| t).collect()
}

/// 원본 `preservesEvidenceOrder`.
pub(super) fn preserves_evidence_order(statement: &str, quote: &str) -> bool {
    evidence_term_sequence(statement) == evidence_term_sequence(quote)
}

/// 원본 `topicTerms`.
pub(super) fn topic_terms(value: &str, conflict: bool) -> Terms {
    let mut terms = evidence_terms(value);
    let remove: Vec<String> = terms
        .iter()
        .filter(|t| in_list(SEMANTIC_EVIDENCE_TERMS, t) || in_list(&CJK_NEGATOR_TERMS, t) || in_list(RESOLUTION_QUESTION_TERMS, t) || in_list(RESOLUTION_META_TERMS, t) || (conflict && in_list(CONFLICT_STATUS_TERMS, t)))
        .cloned()
        .collect();
    for t in remove {
        terms.remove(&t);
    }
    terms
}

// ───────────────────────────── 인용 경계 ─────────────────────────────

/// 원본 `containsNonTextMarker`.
pub(super) fn contains_non_text_marker(value: &str) -> bool {
    let trimmed = js_trim(value);
    re!(r"(?:\[(?:image|audio|video|file|content|toolCall|thinking|sticker|attachment|document)\]?|(?:image|audio|video|file|content|toolCall|thinking|sticker|attachment|document)\])", i).is_match(value)
        || re!(r"^(?:\[?(?:image|audio|video|file|content|toolCall|thinking|sticker|attachment|document)\]?)+$", i).is_match(trimmed)
        || re!(r"^(?:\[[^\]]+\])+$").is_match(trimmed)
}

/// 원본 `authoredTextSpans`: 투영 표지 사이의 글과 그 시작 위치.
pub(super) fn authored_text_spans(content: &str) -> Vec<(&str, usize)> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for m in re!(r"\[(?:image|audio|video|file|content|toolCall|thinking|redactedThinking|sticker|attachment|document)\]", i).find_iter(content) {
        spans.push((&content[offset..m.start()], offset));
        offset = m.end();
    }
    spans.push((&content[offset..], offset));
    spans.into_iter().filter(|(t, _)| !js_trim(t).is_empty()).collect()
}

/// 원본 `anchoredTextSpan`.
pub(super) fn anchored_text_span<'a>(content: &'a str, quote: &str) -> Option<&'a str> {
    if contains_non_text_marker(quote) {
        return None;
    }
    authored_text_spans(content).into_iter().find(|(t, _)| !contains_non_text_marker(t) && t.contains(quote)).map(|(t, _)| t)
}

/// 원본 `anchoredClause`: 인용이 든 문장(앞뒤 문장 경계까지).
pub(super) fn anchored_clause(content: &str, quote: &str) -> String {
    let Some(content) = anchored_text_span(content, quote) else { return content.to_string() };
    let quote_index = content.find(quote).unwrap_or(0);
    let before = &content[..quote_index];
    if re!(r#"[.!?。！？]["'”’]?$"#).is_match(js_trim(quote)) && (quote_index == 0 || re!(r#"[.!?。！？]["'”’]?\s*$"#).is_match(before)) {
        return js_trim(quote).to_string();
    }
    let start = f_find_all(fre!(r#"(?:[!?]["'”’]?\s+|\.["'”’]?\s+(?=[\p{Lu}"'])|\n+)"#), before).last().map_or(0, |(_, e)| *e);
    let after_start = quote_index + quote.len();
    let after = &content[after_start..];
    let end = fre!(r#"(?:[!?]["'”’]?(?:\s|$)|\.["'”’]?(?=\s+[\p{Lu}"']|$)|\n)"#).find(after).ok().flatten().map_or(content.len(), |m| after_start + m.start() + 1);
    js_trim(&content[start..end.max(start)]).to_string()
}

fn is_token_char(c: char) -> bool {
    let mut buf = [0u8; 4];
    re!(r"[\p{L}\p{M}\p{N}_\x{200C}\x{200D}]").is_match(c.encode_utf8(&mut buf))
}

/// 원본 `hasVerbatimTokenBoundaries`: 인용이 낱말 가운데서 시작하거나 끝나지 않는가.
pub(super) fn has_verbatim_token_boundaries(content: &str, quote: &str) -> bool {
    let Some(content) = anchored_text_span(content, quote) else { return false };
    let quote_index = content.find(quote).unwrap_or(0);
    let first = quote.chars().next();
    let last = quote.chars().last();
    let before = content[..quote_index].chars().last().filter(|c| !is_line_terminator(*c));
    let after = content[quote_index + quote.len()..].chars().next().filter(|c| !is_line_terminator(*c));
    let joined = |a: Option<char>, b: Option<char>| matches!((a, b), (Some(a), Some(b)) if is_token_char(a) && is_token_char(b));
    !(joined(first, before) || joined(last, after))
}

fn technical_target(term: &str) -> bool {
    is_short_technical_identifier(term) || re!(r"^(?:C\+\+|C#|F#)$", i).is_match(term) || re!(r"(?:[a-z][A-Z]|[A-Z].*[A-Z])").is_match(term)
}

/// 원본 `hasLaterSupersedingCorrection`: 인용 뒤에 그것을 뒤집는 정정이 붙었는가.
pub(super) fn has_later_superseding_correction(content: &str, quote: &str, statement: &str) -> bool {
    let Some(quote_index) = content.find(quote) else { return false };
    let later = authored_text_spans(&content[quote_index + quote.len()..]).into_iter().map(|(t, _)| t).collect::<Vec<_>>().join("\n");
    let following = re!(r"^\s*[.!?。！？]+\s*").replace(&later, "").into_owned();
    let following_clause = match fre!(r"(?:[!?。！？;]|\.(?=\s|$)|\n)").find(&following).ok().flatten() {
        Some(m) => following[..m.start() + m.as_str().len()].to_string(),
        None => following.clone(),
    };
    let statement_topics = topic_terms(statement, false);
    let topic_overlap = statement_topics.any_in(&evidence_terms(&following_clause));
    let direct_negative_replacement = re!(r"^\s*[.!?。！？]*\s*(?:no|not)\s*[,;:.!?。！？]?\s*(?:use|make|choose|select|switch|change|replace)\b", i).is_match(&later);
    let following_clauses: Vec<&str> = f_split(fre!(r"(?:[!?。！？;]|\.(?=\s|$)|\n)+\s*"), &following).into_iter().filter(|c| !js_trim(c).is_empty()).collect();
    let negative_correction = re!(r"\b(?:no|not|never|cannot|can['’]t|won['’]t|don['’]t|doesn['’]t|isn['’]t|aren['’]t|wasn['’]t|weren['’]t|shouldn['’]t|mustn['’]t|needn['’]t|do\s+not)\b", i);
    let explicit_negative_replacement = direct_negative_replacement
        || following_clauses.iter().enumerate().any(|(index, clause)| {
            if !negative_correction.is_match(clause) {
                return false;
            }
            if statement_topics.any_in(&evidence_terms(clause)) {
                return true;
            }
            let previous = if index > 0 { following_clauses[index - 1] } else { "" };
            re!(r"\b(?:it|this|that|them|these|those)\b", i).is_match(clause) && statement_topics.any_in(&evidence_terms(previous))
        });
    let direct_positive_replacement = re!(r"(?:(?:switch|change)\s+to\s+([A-Za-z0-9][A-Za-z0-9+#.-]*)|replace\b[^.!?。！？]*\bwith\s+([A-Za-z0-9][A-Za-z0-9+#.-]*))", i).captures(&following_clause).is_some_and(|c| {
        topic_overlap
            || [c.get(1), c.get(2)].into_iter().flatten().map(|m| re!(r"[.!?。！？]+$").replace(m.as_str(), "").into_owned()).any(|term| {
                is_short_technical_identifier(&term) || re!(r"^(?:C\+\+|C#|F#)$", i).is_match(&term) || re!(r"(?:[a-z][A-Z]|[A-Z].*[A-Z])").is_match(&term)
            })
    });
    let standalone_conditional_qualifier = re!(r"^\s*[.!?。！？]*\s*(?:only\s+)?(?:if|unless|until|when|assuming|in\s+case|contingent|provided(?:\s+that)?|depending\s+on)\b[^,;.!?。！？]*[.!?。！？]?\s*$", i).is_match(&later);
    let statement_has_short_technical = re!(r"[A-Za-z0-9][A-Za-z0-9+#.-]*").find_iter(statement).any(|m| is_short_technical_identifier(m.as_str()));
    let use_target = |text: &str| re!(r"\buse\s+([A-Za-z0-9][A-Za-z0-9+#.-]*)", i).captures(text).map(|c| c[1].to_string());
    let substitution_target = |term: &str| technical_target(term) || in_list(LONG_TECHNICAL_TERMS, &term.to_lowercase());
    let statement_use_target = use_target(statement);
    let generic_correction = following_clauses.iter().any(|clause| {
        let marker = re!(r"\b(?:actually|instead|rather|correction|on\s+second\s+thought|make\s+that)\b", i).is_match(clause) || re!(r"(?:사실|대신|정정|다시\s+생각|実際|代わり|訂正|やはり|实际上|實際上|改为|改為|更正)").is_match(clause);
        if !marker || re!(r"\b(?:also|too|additionally|as\s+well|in\s+addition)\b", i).is_match(clause) {
            return false;
        }
        let clause_terms = evidence_terms(clause);
        statement_topics.iter().any(|t| !re!(r"^(?:build|make|create|implement|support|actually|please)$").is_match(t) && clause_terms.has(t))
            || (statement_has_short_technical && re!(r"[A-Za-z0-9][A-Za-z0-9+#.-]*").find_iter(clause).any(|m| is_short_technical_identifier(m.as_str())))
            || statement_use_target.as_deref().is_some_and(|target| substitution_target(target) && use_target(clause).is_some_and(|t| substitution_target(&t)))
    });
    generic_correction || standalone_conditional_qualifier || explicit_negative_replacement || direct_positive_replacement
}

// ───────────────────────────── 의미 윤곽 ─────────────────────────────

/// 원본 `CrystalSemanticProfile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Profile {
    pub negative: bool,
    pub interrogative: bool,
    pub conditional: bool,
    pub hedged: bool,
    pub alternative: bool,
    pub contradictory: bool,
    pub refusal: bool,
    pub unresolved: bool,
    pub obligation: String,
    pub comparison: String,
    pub exclusive: bool,
    pub state_value: String,
}

fn sorted_unique_join(mut items: Vec<String>) -> String {
    items.sort();
    items.dedup();
    items.join(",")
}

/// 원본 `semanticProfile`.
pub(super) fn semantic_profile(value: &str) -> Profile {
    let normalized = nfc(value).replace('’', "'").to_lowercase();
    let n = normalized.as_str();
    let mut obligation: Vec<String> = Vec::new();
    if re!(r"\b(?:must|have\s+to|required|required\s+to|require|shall)\b", i).is_match(n) || re!(r"(?:반드시|필수|해야|필요|必須|必要|なければなら|必须|必須|需要|应当|應當)").is_match(n) {
        obligation.push("required".into());
    }
    if re!(r"\b(?:should|ought\s+to|recommended|recommend)\b", i).is_match(n) || re!(r"(?:권장|하는\s+것이\s+좋|べき|推荐|推薦|应该|應該)").is_match(n) {
        obligation.push("recommended".into());
    }
    if re!(r"\bneed(?:s|ed)?\b", i).is_match(n) || re!(r"(?:필요하다|필요한|必要だ|需要)").is_match(n) {
        obligation.push("need".into());
    }
    if re!(r"\b(?:can|may|might|could|would)\b", i).is_match(n) || re!(r"(?:할\s+수|가능|てもよい|かもしれ|可以|可能)").is_match(n) {
        obligation.push("permissive".into());
    }
    let negative = re!(r"\b(?:no|not|never|neither|without|cannot|can't|won't|don['’]t|doesn't|isn't|aren't|wasn't|weren't|shouldn't|mustn't|needn't|avoid|prohibit(?:s|ed)?|forbid(?:s|den)?|ban(?:s|ned)?)\b", i).is_match(n)
        || re!(r"(?:안|않|못|없|아니|하지\s*마|마세요|말자|금지|禁止|ない|ません|ぬ|ず|たくない|不|無|无|没|沒|未|否|勿|毋|别|別|莫)").is_match(n);
    let interrogative = re!(r"[?？]").is_match(n)
        || re!(r"\b(?:whether|wonder(?:s|ing)?|question(?:s|ed|ing)?)\b", i).is_match(n)
        || f_match(fre!(r#"(?:^|[.!?。！？;\n]\s*)\s*["'“‘]?(?:can|could|should|would|will|shall|must|may|do|does|did|is|are|was|were|has|have|had)\s+(?!not\b|never\b)[\p{L}][\p{L}\p{N}_'-]*"#, i), n)
        || re!(r"(?:吗|嗎|呢|나요|습니까|습니까|인가요|인가|ㄹ까요|을까요|까요|궁금|어떻게|무엇|무엇을|왜|언제|어디|얼마|몇|多少|什么|什麼|哪个|哪個|为何|為何|怎么|怎麼|如何|何时|何時|哪里|哪裡|是否|疑問|かどうか)").is_match(n)
        || re!(r"(?:か|かな)(?:[?？。.!！]|$)").is_match(n);
    let conditional = re!(r"\b(?:if|unless|until|before|after|once|provided(?:\s+that)?|assuming|in\s+case|contingent|when|depending\s+on)\b", i).is_match(n)
        || re!(r"(?:만약|하면|라면|다면|으면|이면|경우|조건|경우에\s+따라|もし|なら|れば|たら|場合|条件|次第|如果|若|假如|倘若|除非|只要|情况下|取决于|取決於)").is_match(n);
    let without_permissions = re!(r"\b(?:(?:the\s+)?(?:admins?|administrators?|users?|operators?|owners?|members?|guests?|clients?|customers?|editors?|viewers?)|we|you|they)\s+may\s+(?:not\s+)?(?:export|import|read|write|create|delete|update|view|access|manage|edit|download|upload|share|use|run|configure|approve|submit|invite)\b").replace_all(n, "");
    let hedged = re!(r"\b(?:maybe|perhaps|possibly|probably|might|may|could|would|likely|unlikely|seems?|apparently|approximately|around|roughly|tentative(?:ly)?|prefer(?:ably)?|i\s+think|i\s+guess|i\s+believe|believe(?:s|d)?)\b", i).is_match(&without_permissions)
        || re!(r"(?:아마|어쩌면|가능성|수도|것\s+같|같습니다|추정|대략|たぶん|おそらく|かもしれ|可能性|と思|思われ|だろう|でしょう|也许|也許|可能|或许|大概|似乎|大約|估计|估計|据说|據說)").is_match(n);
    let alternative = re!(r"\b(?:or|either|alternatively|one\s+of|option(?:s)?|versus|vs)\b", i).is_match(n)
        || re!(r"\s/\s").is_match(n)
        || re!(r"[\p{L}\p{N}]/[\p{L}\p{N}]").is_match(n)
        || re!(r"(?:또는|혹은|아니면|대안|または|もしくは|いずれか|或者|或是|或|还是|替代)").is_match(n);
    let contradictory = re!(r"\b(?:but|however|instead|rather\s+than|although|though|except|contradict(?:s|ed|ion)?|disagree(?:s|d)?|versus|vs)\b", i).is_match(n)
        || re!(r"(?:하지만|그러나|반면|대신|모순|矛盾|但是|不过|不過|然而|しかし|だが|ところが|代わりに)").is_match(n);
    let refusal = re!(r"\b(?:refus(?:e|ed|es|ing)|declin(?:e|ed|es|ing)|won't|can't|cannot|unable\s+to|not\s+able\s+to)\b", i).is_match(n)
        || re!(r"(?:답변할\s+수\s+없|대답할\s+수\s+없|말할\s+수\s+없|하지\s+않|않겠|거부|回答できない|答えられない|答えない|したくない|拒否|无法回答|不能回答|不愿回答|不願回答|不愿|不願|拒绝|拒絕|无法决定|不能决定)").is_match(n);
    let comparison = sorted_unique_join(re!(r"(?:>=|<=|>|<)|\b(?:at\s+least|at\s+most|no\s+less\s+than|no\s+more\s+than|less\s+than|more\s+than|under|over|below|above|exactly)\b").find_iter(n).map(|m| m.as_str().to_string()).collect());
    let exclusive = re!(r"\b(?:only|exclusively|solely)\b", i).is_match(n);
    let state_value = sorted_unique_join(re!(r"\b(?:on|off|up|down)\b").find_iter(n).map(|m| m.as_str().to_string()).collect());
    Profile { negative, interrogative, conditional, hedged, alternative, contradictory, refusal, unresolved: is_explicitly_unresolved(&normalized), obligation: sorted_unique_join(obligation), comparison, exclusive, state_value }
}

/// 원본 `isUnsafeConfirmedStatement`.
pub(super) fn is_unsafe_confirmed_statement(p: &Profile) -> bool {
    p.interrogative || p.conditional || p.hedged || p.alternative || p.refusal || p.unresolved
}

/// 원본 `isContextFreeAcknowledgement`.
pub(super) fn is_context_free_acknowledgement(value: &str) -> bool {
    let stripped = re!(r"[\p{P}\s]+$").replace(value, "");
    re!(r"^(?:yes|no|yep|yeah|yup|sure|okay|ok|affirmative|true|false|correct|incorrect|agreed|absolutely|done|finished|confirmed|confirm|acknowledged|understood|got\s+it|sounds\s+good|looks\s+good|great|fine|thanks|thank\s+you|네|예|맞아|맞습니다|是|对|對|はい|ええ)$", i).is_match(js_trim(&stripped))
}

/// 원본 `isExplicitlyUnresolved`.
pub(super) fn is_explicitly_unresolved(value: &str) -> bool {
    let normalized = nfc(value).to_lowercase();
    let n = normalized.as_str();
    re!(r"\b(?:undecided|undetermined|unresolved|unclear|unknown|tbd|pending|defer(?:red|ring)?|uncertain|disputed|contested|conflict(?:s|ing)?|disagreement(?:s)?)\b", i).is_match(n)
        || re!(r"\b(?:still\s+(?:deciding|undecided|unresolved|unknown)|not\s+(?:yet\s+)?(?:decided|determined|settled|made|chosen|selected|specified|known)|to\s+be\s+decided)\b", i).is_match(n)
        || re!(r"\b(?:will\s+be\s+decided|decide\s+(?:later|eventually)|to\s+decide\s+later|follow[- ]?up|not\s+sure|unsure|later|eventually|afterwards|in\s+the\s+future|next\s+(?:week|month|time))\b", i).is_match(n)
        || re!(r"\b(?:no|not|never)\s+(?:\w+\s+){0,3}(?:decision|choice|answer|selection|determination|resolution|agreement)\b", i).is_match(n)
        || re!(r"(?:미정|미결정|미해결|보류|불확실|아직\s*(?:결정|정해|선택)|결정되지|결정\s*안\s*(?:됨|됐|되었습니다|안됨)|정해지지|나중에\s*결정|답(?:변)?이\s*없|모르겠|알\s*수\s*없|미합의|분쟁|충돌|모순|未定|未決定|未解決|保留|不明|不確定|まだ\s*(?:決ま|決め)|決まっていない|決まっていません|決定していない|決定していません|答えがない|回答がない|後で\s*決め|わからない|分からない|争議|矛盾|尚未决定|尚未确定|还没决定|還沒決定|没有答案|沒有答案|没有决定|沒有決定|以后决定|以後決定|未解决|未解決|不明确|不明確|不清楚|不知道|待定|暂缓|暫緩|争议|爭議|冲突|衝突|矛盾)").is_match(n)
}

/// 원본 `hasCjkTopicOverlap`: 한중일 글자 4자 이상이 겹치는가.
pub(super) fn has_cjk_topic_overlap(item: &str, resolution: &str) -> bool {
    let cjk = |c: &char| {
        let mut buf = [0u8; 4];
        re!(r"[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]").is_match(c.encode_utf8(&mut buf))
    };
    let item_chars: Vec<char> = nfc(item).to_lowercase().chars().filter(cjk).collect();
    let resolution_text: String = nfc(resolution).to_lowercase().chars().filter(cjk).collect();
    if item_chars.len() < 4 || resolution_text.encode_utf16().count() < 4 {
        return false;
    }
    for length in (4..=item_chars.len()).rev() {
        for start in 0..=item_chars.len() - length {
            let needle: String = item_chars[start..start + length].iter().collect();
            if resolution_text.contains(&needle) {
                return true;
            }
        }
    }
    false
}

/// ICU 기본 정렬(`localeCompare`)을 항목 id 글자(`[A-Za-z0-9._:-]`)에 맞춰 흉내 낸다: 문장 부호 < 숫자 < 글자(대소문자는 마지막에).
pub(super) fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    fn primary(c: char) -> (u32, u32) {
        match c {
            '_' => (1, 0),
            '-' => (2, 0),
            ',' => (3, 0),
            ';' => (4, 0),
            ':' => (5, 0),
            '!' => (6, 0),
            '?' => (7, 0),
            '.' => (8, 0),
            '0'..='9' => (100 + c as u32 - '0' as u32, 0),
            'a'..='z' => (200 + c as u32 - 'a' as u32, 0),
            'A'..='Z' => (200 + c as u32 - 'A' as u32, 1),
            other => (1000 + other as u32, 0),
        }
    }
    let pa: Vec<(u32, u32)> = a.chars().map(primary).collect();
    let pb: Vec<(u32, u32)> = b.chars().map(primary).collect();
    let first = pa.iter().map(|p| p.0).cmp(pb.iter().map(|p| p.0));
    first.then_with(|| pa.iter().map(|p| p.1).cmp(pb.iter().map(|p| p.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(s: &str) -> Vec<(String, bool)> {
        word_segments(s).into_iter().map(|(a, b)| (a.to_string(), b)).collect()
    }

    #[test]
    fn 낱말_나누기는_icu와_같다() {
        let words = |s: &str| segs(s).into_iter().filter(|(_, w)| *w).map(|(s, _)| s).collect::<Vec<_>>();
        assert_eq!(words("a:b don't v1.2. e.g. foo __ _"), ["a:b", "don't", "v1.2", "e.g", "foo", "__"]);
        assert_eq!(words("Rust로 만든다 가1 1,2 1:2 3,000.5"), ["Rust", "로", "만든다", "가", "1", "1,2", "1", "2", "3,000.5"]);
        assert_eq!(words("日本語のテキストです ﾃｽﾄ a\u{200d}b"), ["日本語", "の", "テキスト", "です", "ﾃｽﾄ", "a\u{200d}b"]);
        assert_eq!(segs("  \t\r\nx"), [("  ".into(), false), ("\t".into(), false), ("\r\n".into(), false), ("x".into(), true)]);
    }

    #[test]
    fn js_정규식_옮김은_ascii_경계를_쓴다() {
        assert!(re!(r"\brust\b", i).is_match("Rust로"));
        assert!(!re!(r"\d").is_match("١"));
        assert!(f_match(fre!(r"(?:can)\s+(?!not\b)[\p{L}]+", i), "can do"));
        assert!(!f_match(fre!(r"^(?:can)\s+(?!not\b)[\p{L}]+$", i), "can not"));
    }

    #[test]
    fn 근거_낱말과_의미_윤곽() {
        let t = evidence_terms("Use PostgreSQL 15 with 10ms latency for the DB.");
        for term in ["postgresql", "latency", "ms", "db"] {
            assert!(t.has(term), "{term}: {t:?}");
        }
        assert!(!t.has("use") && !t.has("the"));
        let p = semantic_profile("Maybe we should use Rust?");
        assert!(p.hedged && p.interrogative && !p.negative);
        assert_eq!(p.obligation, "recommended");
        assert!(semantic_profile("Do not export reports.").negative);
        assert!(!semantic_profile("Do not export reports.").interrogative);
    }

    #[test]
    fn 인용_문장_경계() {
        // 앞 문장 경계의 대문자 엿보기는 인용 앞 글만 보므로 앞 문장이 남는다(원본과 같다).
        assert_eq!(anchored_clause("First thing. Build a CLI in Rust. Thanks!", "Build a CLI"), "First thing. Build a CLI in Rust.");
        assert_eq!(anchored_clause("Why? Build a CLI in Rust! Thanks", "Build a CLI"), "Build a CLI in Rust!");
        assert!(has_verbatim_token_boundaries("Build a CLI", "Build"));
        assert!(!has_verbatim_token_boundaries("Rebuild a CLI", "build"));
        assert!(has_later_superseding_correction("Use Rust. No, use Go.", "Use Rust.", "Use Rust."));
        assert!(!has_later_superseding_correction("Use Postgres. Actually, use MySQL instead.", "Use Postgres.", "Use Postgres."));
    }

    /// 원본 함수 출력과 맞대어 본다: `GJCN_CRYSTAL_EXPECT=<expect.json> cargo test … di_crystal_text::tests::원본_대조 -- --ignored`.
    #[test]
    #[ignore]
    fn 원본_대조() {
        let path = std::env::var("GJCN_CRYSTAL_EXPECT").expect("GJCN_CRYSTAL_EXPECT");
        let expect: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let terms = |t: Terms| serde_json::json!(t.0);
        let mut bad = 0;
        let mut report = |kind: &str, input: &serde_json::Value, want: &serde_json::Value, got: serde_json::Value| {
            if *want != got {
                bad += 1;
                if bad <= 40 {
                    eprintln!("다름 {kind} {input}\n  원본 {want}\n  우리 {got}");
                }
            }
        };
        for e in expect["strings"].as_array().unwrap() {
            let s = e["s"].as_str().unwrap();
            let p = semantic_profile(s);
            report("seg", &e["s"], &e["seg"], serde_json::json!(word_segments(s)));
            report("ev", &e["s"], &e["ev"], terms(evidence_terms(s)));
            report("seq", &e["s"], &e["seq"], serde_json::json!(evidence_term_sequence(s)));
            report("qt", &e["s"], &e["qt"], terms(quantitative_evidence_terms(s)));
            report("qs", &e["s"], &e["qs"], serde_json::json!(quantitative_evidence_sequence(s)));
            report("ci", &e["s"], &e["ci"], terms(case_sensitive_identifier_terms(s)));
            report("tt", &e["s"], &e["tt"], terms(topic_terms(s, false)));
            report("tc", &e["s"], &e["tc"], terms(topic_terms(s, true)));
            report("sp", &e["s"], &e["sp"], serde_json::json!([p.negative, p.interrogative, p.conditional, p.hedged, p.alternative, p.contradictory, p.refusal, p.unresolved, p.obligation, p.comparison, p.exclusive, p.state_value]));
            report("ack", &e["s"], &e["ack"], serde_json::json!(is_context_free_acknowledgement(s)));
            report("unr", &e["s"], &e["unr"], serde_json::json!(is_explicitly_unresolved(s)));
            report("ntm", &e["s"], &e["ntm"], serde_json::json!(contains_non_text_marker(s)));
            report("spans", &e["s"], &e["spans"], serde_json::json!(authored_text_spans(s).into_iter().map(|(t, o)| serde_json::json!([t, s[..o].encode_utf16().count()])).collect::<Vec<_>>()));
        }
        for e in expect["pairs"].as_array().unwrap() {
            let (c, q, st) = (e["content"].as_str().unwrap(), e["quote"].as_str().unwrap(), e["statement"].as_str().unwrap());
            let input = serde_json::json!([c, q, st]);
            report("ac", &input, &e["ac"], serde_json::json!(anchored_clause(c, q)));
            report("vb", &input, &e["vb"], serde_json::json!(has_verbatim_token_boundaries(c, q)));
            report("lc", &input, &e["lc"], serde_json::json!(has_later_superseding_correction(c, q, st)));
            report("cjk", &input, &e["cjk"], serde_json::json!(has_cjk_topic_overlap(st, c)));
            report("ats", &input, &e["ats"], serde_json::json!(anchored_text_span(c, q)));
            report("peo", &input, &e["peo"], serde_json::json!(preserves_evidence_order(st, q)));
        }
        assert_eq!(bad, 0, "원본과 다른 결과 {bad}건");
    }

    #[test]
    fn 정렬은_icu_순서를_따른다() {
        use std::cmp::Ordering::*;
        assert_eq!(locale_compare("a-2", "a.1"), Less);
        assert_eq!(locale_compare("B", "a"), Greater);
        assert_eq!(locale_compare("a", "A"), Less);
        assert_eq!(locale_compare("g10", "g2"), Less);
    }
}
