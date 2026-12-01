//! `gjc quick-lane classify <text…> [--json]`. 원본 `commands/quick-lane.ts`·`quick-lane/classify.ts`(결정적 분류기, 읽기 전용).
//!
//! JS 정규식 의미를 지키려고: `\b`는 ASCII 단어 경계(룩어라운드로 구현), `\s`는 JS 공백 집합, `.`은 JS 줄 종결자 제외, 접두 `^`·`$` 다중 줄은 `\n\r\u2028\u2029` 뒤.
//! 경계 검사(`standalone`)는 정규식 없이 ASCII 소문자 비교로 한다(원본 키워드는 모두 ASCII).

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse};
use fancy_regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("quick-lane", "Classify a task into the quick lane (bounded, direct execution) or the deep path (planning/interview)");
    d.args = vec![
        ArgDef::new("action", "Action").required().options(&["classify"]),
        ArgDef::new("text", "Task text").required().multiple(),
    ];
    d.flags = vec![FlagDef::boolean("json", "Output the decision as JSON")];
    d.examples = vec![
        "$ gjc quick-lane classify \"add validation to processKeywordDetector\"",
        "$ gjc quick-lane classify --json \"fix src/hooks/bridge.ts\"",
        "$ gjc quick-lane classify \"autoresearch the caching layer\"",
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let text = js_trim(&parsed.arg_all("text").map(|v| v.join(" ")).unwrap_or_default()).to_string();
    let decision = classify(&text);
    if parsed.flag_bool("json") == Some(true) {
        io.println(&serde_json::to_string_pretty(&decision.to_json()).unwrap_or_default());
        return Ok(());
    }
    let mut lines = vec![format!("lane: {}", decision.lane)];
    if !decision.reasons.is_empty() {
        lines.push(format!("reasons:\n{}", decision.reasons.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n")));
    }
    if !decision.exclusions.is_empty() {
        lines.push(format!("exclusions:\n{}", decision.exclusions.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n")));
    }
    io.println(&lines.join("\n"));
    Ok(())
}

/// JS `String.prototype.trim` 공백 집합.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'))
}

#[derive(Debug, PartialEq)]
pub struct Decision {
    pub lane: &'static str,
    pub reasons: Vec<String>,
    pub exclusions: Vec<String>,
}

impl Decision {
    fn to_json(&self) -> Value {
        json!({"lane": self.lane, "reasons": self.reasons, "exclusions": self.exclusions})
    }
}

const FILE_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "rs", "go", "rb", "md", "markdown", "json", "jsonl", "yml", "yaml", "toml", "xml", "sql", "sh", "bash", "css", "scss", "html",
    "vue", "svelte", "java", "kt", "scala", "c", "cpp", "h", "hpp", "csv", "txt", "env", "tf",
];

fn is_seg_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '.' | '+' | '~' | '-')
}

fn is_stem_char(c: char) -> bool {
    is_seg_char(c) && c != '~'
}

/// `.EXT`의 끝 인덱스(`dot`은 점 위치), 없으면 -1. ASCII 대소문자 무시.
fn extension_end(text: &[char], dot: usize) -> i64 {
    let start = dot + 1;
    if start >= text.len() {
        return -1;
    }
    for ext in FILE_EXTENSIONS.iter() {
        let end = start + ext.len();
        if end > text.len() {
            continue;
        }
        let matched = ext.chars().enumerate().all(|(i, e)| {
            let c = text[start + i];
            let folded = if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c };
            folded == e
        });
        if !matched {
            continue;
        }
        if end < text.len() && text[end].is_ascii_alphanumeric() {
            continue;
        }
        return end as i64;
    }
    -1
}

/// 원본 `filePathAnchors`.
fn file_path_anchors(input: &str) -> Vec<String> {
    if !input.contains('.') {
        return Vec::new();
    }
    let text: Vec<char> = input.chars().collect();
    let n = text.len();
    let mut segment_after = vec![-1i64; n];
    let mut stem_end = vec![-1i64; n];
    let mut ext_end_at = vec![-1i64; n];
    let mut alt_stem = vec![-1i64; n];
    let mut alt_bare = vec![-1i64; n];

    let mut slash: i64 = -1;
    for index in (0..n).rev() {
        let c = text[index];
        if c == '/' {
            slash = index as i64;
            continue;
        }
        if !is_seg_char(c) {
            slash = -1;
            continue;
        }
        if slash > index as i64 && (slash + 1) < n as i64 {
            segment_after[index] = slash + 1;
        }
    }

    let mut best_end: i64 = -1;
    let mut best_dot: i64 = -1;
    for index in (0..n).rev() {
        let c = text[index];
        if !is_stem_char(c) {
            best_end = -1;
            best_dot = -1;
            continue;
        }
        if c == '.' {
            ext_end_at[index] = extension_end(&text, index);
        }
        if best_dot > index as i64 {
            stem_end[index] = best_end;
        }
        let ext_end = ext_end_at[index];
        if ext_end >= 0 && best_dot < 0 {
            best_dot = index as i64;
            best_end = ext_end;
        }
    }

    for index in (0..n).rev() {
        let next = segment_after[index];
        alt_stem[index] = if next >= 0 && alt_stem[next as usize] >= 0 { alt_stem[next as usize] } else { stem_end[index] };
        alt_bare[index] = if next >= 0 && alt_bare[next as usize] >= 0 { alt_bare[next as usize] } else { ext_end_at[index] };
    }

    let mut anchors = Vec::new();
    let mut index = 0usize;
    while index < n {
        let stem_match = alt_stem[index];
        let end = if stem_match >= 0 { stem_match } else { alt_bare[index] };
        if end > index as i64 {
            anchors.push(text[index..end as usize].iter().collect());
            index = end as usize;
            continue;
        }
        index += 1;
    }
    anchors
}

/// JS `\s`.
const WS: &str = r"[\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";
/// `.`의 JS 의미(줄 종결자 제외).
const DOT: &str = r"[^\n\r\u{2028}\u{2029}]";

fn rx(pattern: &str, ignore_case: bool) -> Regex {
    Regex::new(&format!("{}{}", if ignore_case { "(?i)" } else { "" }, pattern)).expect("정규식")
}

enum Signal {
    FilePath,
    Pattern(Regex),
}

static QUICK_SIGNALS: LazyLock<Vec<(&'static str, Signal)>> = LazyLock::new(|| {
    // JS `\b`는 ASCII 단어 경계다(fancy-regex는 `(?-u:\b)`를 못 받으므로 룩어라운드로 쓴다).
    let b = r"(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))";
    vec![
        ("explicit file path", Signal::FilePath),
        ("issue/PR number", Signal::Pattern(rx(&format!(r"#(?!\d{{3}}{b}|[0-9a-fA-F]*[a-fA-F][0-9a-fA-F]*{b})\d+"), false))),
        (
            "named symbol (camelCase / snake_case)",
            Signal::Pattern(rx(
                &format!(r"{b}[a-z]{{2,}}[a-zA-Z0-9]*[A-Z][a-zA-Z0-9]*{b}|{b}[a-z][a-z0-9]*(?:_[a-z0-9]+)+{b}|{b}[A-Z][A-Z]+{b}|{b}[A-Z][a-z]+[A-Z][a-zA-Z0-9]*{b}"),
                false,
            )),
        ),
        ("named symbol (PascalCase)", Signal::Pattern(rx(&format!(r"{b}[A-Z][a-z]+(?:[A-Z][a-z]*)+{b}"), false))),
        (
            "explicit test/validation request",
            Signal::Pattern(rx(
                &format!(r"{b}(?:bun test|unit test|integration test|regression(?: test)?|e2e(?: test)?|add (?:a )?(?:test|validation)|write (?:a )?(?:test|test case)|tests? for){b}"),
                true,
            )),
        ),
        (
            "test runner",
            Signal::Pattern(rx(
                &format!(r"{b}(?:run (?:pytest|vitest|jest|mocha|rspec|go test|cargo test|bun test|npm test|pnpm test|yarn test|deno test)){b}"),
                true,
            )),
        ),
        ("numbered steps", Signal::Pattern(rx(&format!(r"(?:^|[\n\r\u{{2028}}\u{{2029}}]){WS}*\d+[.)]{WS}+"), false))),
        (
            "acceptance criteria / expected behavior",
            Signal::Pattern(rx(
                &format!(r"{b}(?:acceptance criteria|expected behavior|should (?:be|work|return|pass|fail|not|throw)|must (?:be|work|return|pass|not|throw)|when {DOT}*expect){b}"),
                true,
            )),
        ),
        (
            "error/failure reference",
            Signal::Pattern(rx(&format!(r"{b}(?:error|exception|throws?|stack trace|fails? when|does not (?:work|load|start|run)|broken){b}"), true)),
        ),
        ("inline code or code fence", Signal::Pattern(rx(r"`[^`\n]+`|\n```", false))),
        ("explicit quick-lane override (force: / !)", Signal::Pattern(rx(&format!(r"^(?:force:|!){WS}*"), false))),
    ]
});

const RISK_KEYWORDS: &[&str] = &[
    "auth", "authentication", "authorization", "login", "logout", "security", "secure", "vulnerability", "migrate", "migration", "destructive", "compliance", "pii", "payment",
    "ledger", "legal", "credential", "secret", "password", "passphrase", "passwd", "privilege", "firewall", "encryption", "decrypt", "rollback", "audit", "breaking change",
    "public api", "api contract",
];

const AMBIGUITY_KEYWORDS: &[&str] = &[
    "i don't know", "i do not know", "not sure", "unsure", "vague", "explore", "brainstorm", "open-ended", "what should", "what would", "how should", "kind of", "something like",
    "a thing", "maybe",
];

const BREADTH_KEYWORDS: &[&str] = &[
    "all files", "all modules", "across modules", "across every", "everywhere", "across the board", "multiple modules", "many files", "entire", "whole codebase", "entire app",
    "whole app", "cross-cutting", "cross-contract", "the whole", "redesign", "redesigning", "rewrite", "rewriting", "from scratch",
];

fn standalone_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// 원본 `standalone(word)`: ASCII 대소문자 무시, 앞뒤가 `[A-Za-z0-9_-]`가 아닐 때만 한 낱말로 친다.
fn standalone_matches(text: &str, word: &str) -> bool {
    let hay: Vec<char> = text.chars().collect();
    let needle: Vec<char> = word.chars().collect();
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    'outer: for start in 0..=(hay.len() - needle.len()) {
        for (i, w) in needle.iter().enumerate() {
            if hay[start + i].to_ascii_lowercase() != *w {
                continue 'outer;
            }
        }
        if start > 0 && standalone_char(hay[start - 1]) {
            continue;
        }
        let end = start + needle.len();
        if end < hay.len() && standalone_char(hay[end]) {
            continue;
        }
        return true;
    }
    false
}

fn matches_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| standalone_matches(text, w))
}

/// 원본 `classifyQuickLane`.
pub fn classify(input: &str) -> Decision {
    let text = js_trim(input);
    if text.is_empty() {
        return Decision { lane: "deep", reasons: Vec::new(), exclusions: vec!["empty request".to_string()] };
    }
    let mut exclusions = Vec::new();
    for (label, id, words) in [
        ("risk/safety-sensitive scope", "risk", RISK_KEYWORDS),
        ("ambiguous or exploratory scope", "ambiguity", AMBIGUITY_KEYWORDS),
        ("multi-file / cross-contract breadth", "breadth", BREADTH_KEYWORDS),
    ] {
        if matches_any(text, words) {
            exclusions.push(format!("{label} (matched keyword group \"{id}\")"));
        }
    }
    let file_paths = file_path_anchors(text);
    let distinct: std::collections::HashSet<&String> = file_paths.iter().collect();
    if distinct.len() >= 2 {
        exclusions.push("multi-file / cross-contract breadth (matched 2 or more distinct file paths)".to_string());
    }
    if !exclusions.is_empty() {
        return Decision { lane: "deep", reasons: Vec::new(), exclusions };
    }
    let mut reasons = Vec::new();
    for (label, signal) in QUICK_SIGNALS.iter() {
        match signal {
            Signal::FilePath => {
                if !file_paths.is_empty() {
                    reasons.push((*label).to_string());
                }
            }
            Signal::Pattern(re) => {
                if re.is_match(text).unwrap_or(false) {
                    reasons.push((*label).to_string());
                }
            }
        }
    }
    if reasons.is_empty() {
        return Decision { lane: "deep", reasons: Vec::new(), exclusions: vec!["no concrete anchor — boundedness cannot be confirmed".to_string()] };
    }
    Decision { lane: "quick", reasons, exclusions: Vec::new() }
}
