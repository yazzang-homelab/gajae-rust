//! LSP 도구의 순수 서식·변환 함수(원본 `lsp/utils.ts`, `utils/lang-from-path.ts`, `tools/grouped-file-output.ts`).
//!
//! 원본은 테마 기호(`theme.status.*`·`theme.icon.*`)를 글에 섞는다. 이 재구현은 기본 `unicode` 프리셋 값을 고정으로 쓴다.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use crate::path::format_path_relative_to_cwd;

pub const STATUS_SUCCESS: &str = "✔";
pub const STATUS_ERROR: &str = "✘";
pub const STATUS_WARNING: &str = "⚠";
pub const STATUS_INFO: &str = "ⓘ";
pub const NAV_CURSOR: &str = "❯";
const BULLET: &str = "•";

/// 원본 `Position`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub line: i64,
    pub character: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

impl Position {
    pub fn from_value(v: &Value) -> Option<Self> {
        Some(Self { line: v.get("line")?.as_i64()?, character: v.get("character")?.as_i64()? })
    }
    pub fn to_value(self) -> Value {
        serde_json::json!({"line": self.line, "character": self.character})
    }
}

impl Range {
    pub fn from_value(v: &Value) -> Option<Self> {
        Some(Self { start: Position::from_value(v.get("start")?)?, end: Position::from_value(v.get("end")?)? })
    }
}

pub fn compare_position(a: Position, b: Position) -> Ordering {
    a.line.cmp(&b.line).then(a.character.cmp(&b.character))
}

/// 두 범위가 닿는 경계 말고 겹치는가(원본 `rangesOverlap`).
pub fn ranges_overlap(a: &Range, b: &Range) -> bool {
    compare_position(a.start, b.end) == Ordering::Less && compare_position(b.start, a.end) == Ordering::Less
}

/// 파일 경로 → `file://` URI(원본 `fileToUri`, 유닉스 방식).
pub fn file_to_uri(p: &Path) -> String {
    let abs = if p.is_absolute() { crate::path::lexical_normalize(p) } else { crate::path::lexical_normalize(&std::env::current_dir().unwrap_or_default().join(p)) };
    format!("file://{}", abs.to_string_lossy())
}

/// `file://` URI → 경로(원본 `uriToFile`: 퍼센트 디코딩).
pub fn uri_to_file(uri: &str) -> PathBuf {
    let Some(rest) = uri.strip_prefix("file://") else { return PathBuf::from(uri) };
    PathBuf::from(percent_decode(rest))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 진단 하나. 서버가 준 원문(`raw`)을 남겨 코드 액션 문맥에 그대로 돌려보낸다.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub range: Range,
    pub severity: Option<u8>,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
    pub raw: Value,
}

impl Diagnostic {
    pub fn from_value(v: &Value) -> Option<Self> {
        let code = match v.get("code") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f != 0.0) => Some(n.to_string()),
            _ => None,
        };
        Some(Self {
            range: Range::from_value(v.get("range")?)?,
            severity: v.get("severity").and_then(Value::as_u64).map(|s| s as u8),
            code,
            source: v.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
            message: v.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
            raw: v.clone(),
        })
    }
}

pub fn severity_to_string(sev: Option<u8>) -> &'static str {
    match sev.unwrap_or(1) {
        1 => "error",
        2 => "warning",
        3 => "info",
        4 => "hint",
        _ => "unknown",
    }
}

/// `String.prototype.localeCompare`(ICU)의 근사: 대소문자를 무시한 비교를 먼저, 같으면 소문자가 먼저.
fn locale_compare(a: &str, b: &str) -> Ordering {
    let (la, lb) = (a.to_lowercase(), b.to_lowercase());
    la.cmp(&lb).then_with(|| b.cmp(a))
}

/// 심각도 → 줄 → 열 → 메시지 순(원본 `sortDiagnostics`).
pub fn sort_diagnostics(d: &mut [Diagnostic]) {
    d.sort_by(|a, b| {
        a.severity
            .unwrap_or(1)
            .cmp(&b.severity.unwrap_or(1))
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
            .then_with(|| locale_compare(&a.message, &b.message))
    });
}

fn strip_diagnostic_noise(message: &str) -> String {
    message
        .split('\n')
        .filter(|line| {
            let t = line.trim();
            !t.starts_with("for further information visit") && !(t.starts_with("http://") || t.starts_with("https://"))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub fn format_diagnostic(d: &Diagnostic, file_path: &str) -> String {
    let severity = severity_to_string(d.severity);
    let source = d.source.as_ref().map(|s| format!("[{s}] ")).unwrap_or_default();
    let code = d.code.as_ref().map(|c| format!(" ({c})")).unwrap_or_default();
    format!("{file_path}:{}:{} [{severity}] {source}{}{code}", d.range.start.line + 1, d.range.start.character + 1, strip_diagnostic_noise(&d.message))
}

fn dirname(p: &str) -> String {
    match p.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
    }
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// 원본 `formatGroupedFiles`: 디렉터리별(첫 등장 순서)로 묶는다. `render`가 파일의 본문 줄을 준다.
pub fn format_grouped_files(files: &[String], render: impl Fn(&str) -> Vec<String>) -> Vec<String> {
    let mut by_dir: Vec<(String, Vec<&String>)> = Vec::new();
    for f in files {
        let dir = dirname(f).replace('\\', "/");
        match by_dir.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, v)) => v.push(f),
            None => by_dir.push((dir, vec![f])),
        }
    }
    let mut model: Vec<String> = Vec::new();
    for (dir, dir_files) in by_dir {
        if dir == "." {
            for f in dir_files {
                if !model.is_empty() {
                    model.push(String::new());
                }
                model.push(format!("# {}", basename(f)));
                model.extend(render(f));
            }
            continue;
        }
        if !model.is_empty() {
            model.push(String::new());
        }
        model.push(format!("# {dir}/"));
        for f in dir_files {
            model.push(format!("## {}", basename(f)));
            model.extend(render(f));
        }
    }
    model
}

/// 원본 `formatGroupedDiagnosticMessages`.
pub fn format_grouped_diagnostic_messages(messages: &[String]) -> String {
    let re = Regex::new(r"^(.+?):(\d+:\d+\s+.*)$").expect("정규식");
    let mut by_file: Vec<(String, Vec<String>)> = Vec::new();
    let mut ungrouped: Vec<&String> = Vec::new();
    for msg in messages {
        // 메시지에 줄바꿈이 있으면 `.`이 줄바꿈을 넘지 못하므로 JS와 같게 첫 줄에서만 맞춘다(JS 정규식도 `.`은 개행을 안 넘는다).
        let Some(c) = re.captures(msg) else {
            ungrouped.push(msg);
            continue;
        };
        let path = c[1].replace('\\', "/");
        let rest = c[2].to_string();
        match by_file.iter_mut().find(|(p, _)| *p == path) {
            Some((_, v)) => v.push(rest),
            None => by_file.push((path, vec![rest])),
        }
    }
    if by_file.is_empty() {
        return ungrouped.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
    }
    let order: Vec<String> = by_file.iter().map(|(p, _)| p.clone()).collect();
    let mut lines = format_grouped_files(&order, |f| by_file.iter().find(|(p, _)| p == f).map(|(_, v)| v.iter().map(|d| format!("  {d}")).collect()).unwrap_or_default());
    if !ungrouped.is_empty() {
        lines.push(String::new());
        lines.extend(ungrouped.into_iter().cloned());
    }
    lines.join("\n")
}

pub fn format_diagnostics_summary(d: &[Diagnostic]) -> String {
    let mut counts = [0usize; 4];
    for x in d {
        match severity_to_string(x.severity) {
            "error" => counts[0] += 1,
            "warning" => counts[1] += 1,
            "info" => counts[2] += 1,
            "hint" => counts[3] += 1,
            _ => {}
        }
    }
    let names = ["error(s)", "warning(s)", "info(s)", "hint(s)"];
    let parts: Vec<String> = counts.iter().zip(names).filter(|(c, _)| **c > 0).map(|(c, n)| format!("{c} {n}")).collect();
    if parts.is_empty() { "no issues".to_string() } else { parts.join(", ") }
}

/// 같은 범위·메시지 진단을 한 번만 남긴다(원본이 서버별 결과를 합칠 때 쓰는 키).
pub fn dedupe_diagnostics(all: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    all.into_iter()
        .filter(|d| seen.insert(format!("{}:{}:{}:{}:{}", d.range.start.line, d.range.start.character, d.range.end.line, d.range.end.character, d.message)))
        .collect()
}

pub fn format_location(loc: &Value, cwd: &Path) -> String {
    let uri = loc.get("uri").and_then(Value::as_str).unwrap_or_default();
    let range = loc.get("range").and_then(Range::from_value);
    let (l, c) = range.map_or((0, 0), |r| (r.start.line, r.start.character));
    format!("{}:{}:{}", format_path_relative_to_cwd(cwd, &uri_to_file(uri).to_string_lossy(), false), l + 1, c + 1)
}

fn plural_edits(n: usize) -> String {
    format!("{n} edit{}", if n > 1 { "s" } else { "" })
}

/// 원본 `formatWorkspaceEdit`.
pub fn format_workspace_edit(edit: &Value, cwd: &Path) -> Vec<String> {
    let rel = |uri: &str| format_path_relative_to_cwd(cwd, &uri_to_file(uri).to_string_lossy(), false);
    let mut out = Vec::new();
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            out.push(format!("{}: {}", rel(uri), plural_edits(edits.as_array().map_or(0, Vec::len))));
        }
    }
    if let Some(dc) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in dc {
            let uri_of = |k: &str| change.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
            if let (Some(edits), Some(td)) = (change.get("edits").and_then(Value::as_array), change.get("textDocument").filter(|v| !v.is_null())) {
                out.push(format!("{}: {}", rel(td.get("uri").and_then(Value::as_str).unwrap_or_default()), plural_edits(edits.len())));
            } else if let Some(kind) = change.get("kind").and_then(Value::as_str) {
                match kind {
                    "create" => out.push(format!("CREATE: {}", rel(&uri_of("uri")))),
                    "rename" => out.push(format!("RENAME: {} {NAV_CURSOR} {}", rel(&uri_of("oldUri")), rel(&uri_of("newUri")))),
                    "delete" => out.push(format!("DELETE: {}", rel(&uri_of("uri")))),
                    _ => {}
                }
            }
        }
    }
    out
}

fn symbol_kind_icon(kind: i64) -> &'static str {
    match kind {
        1 => "📄",
        2 | 3 | 23 => "📁",
        4 => "📦",
        5 | 11 => "⬢",
        6 | 9 | 12 => "⟲",
        7..=8 | 10 | 13..=22 | 24..=26 => BULLET,
        _ => BULLET,
    }
}

/// 원본 `formatDocumentSymbol`.
pub fn format_document_symbol(sym: &Value, indent: usize) -> Vec<String> {
    let prefix = "  ".repeat(indent);
    let icon = symbol_kind_icon(sym.get("kind").and_then(Value::as_i64).unwrap_or(0));
    let line = sym.pointer("/range/start/line").and_then(Value::as_i64).unwrap_or(0) + 1;
    let detail = sym.get("detail").and_then(Value::as_str).filter(|d| !d.is_empty()).map(|d| format!(" {d}")).unwrap_or_default();
    let name = sym.get("name").and_then(Value::as_str).unwrap_or_default();
    let mut out = vec![format!("{prefix}{icon} {name}{detail} @ line {line}")];
    if let Some(children) = sym.get("children").and_then(Value::as_array) {
        for c in children {
            out.extend(format_document_symbol(c, indent + 1));
        }
    }
    out
}

/// 평면 `SymbolInformation`의 한 줄(문서 심볼 목록용 `name @ line N`).
pub fn format_flat_symbol_line(sym: &Value) -> String {
    let line = sym.pointer("/location/range/start/line").and_then(Value::as_i64).unwrap_or(0) + 1;
    let icon = symbol_kind_icon(sym.get("kind").and_then(Value::as_i64).unwrap_or(0));
    format!("{icon} {} @ line {line}", sym.get("name").and_then(Value::as_str).unwrap_or_default())
}

pub fn format_symbol_information(sym: &Value, cwd: &Path) -> String {
    let icon = symbol_kind_icon(sym.get("kind").and_then(Value::as_i64).unwrap_or(0));
    let loc = sym.get("location").map(|l| format_location(l, cwd)).unwrap_or_default();
    let container = sym.get("containerName").and_then(Value::as_str).filter(|c| !c.is_empty()).map(|c| format!(" ({c})")).unwrap_or_default();
    format!("{icon} {}{container} @ {loc}", sym.get("name").and_then(Value::as_str).unwrap_or_default())
}

pub fn filter_workspace_symbols(symbols: Vec<Value>, query: &str) -> Vec<Value> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return symbols;
    }
    symbols
        .into_iter()
        .filter(|s| {
            let uri = s.pointer("/location/uri").and_then(Value::as_str).unwrap_or_default();
            [s.get("name").and_then(Value::as_str).unwrap_or_default().to_string(), s.get("containerName").and_then(Value::as_str).unwrap_or_default().to_string(), uri_to_file(uri).to_string_lossy().into_owned()]
                .iter()
                .any(|f| f.to_lowercase().contains(&needle))
        })
        .collect()
}

pub fn dedupe_workspace_symbols(symbols: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    symbols
        .into_iter()
        .filter(|s| {
            let key = format!(
                "{}:{}:{}:{}:{}:{}",
                s.get("name").and_then(Value::as_str).unwrap_or_default(),
                s.get("containerName").and_then(Value::as_str).unwrap_or_default(),
                s.get("kind").map(|k| k.to_string()).unwrap_or_default(),
                s.pointer("/location/uri").and_then(Value::as_str).unwrap_or_default(),
                s.pointer("/location/range/start/line").map(|k| k.to_string()).unwrap_or_default(),
                s.pointer("/location/range/start/character").map(|k| k.to_string()).unwrap_or_default(),
            );
            seen.insert(key)
        })
        .collect()
}

/// 원본 `formatCodeAction`.
pub fn format_code_action(action: &Value, index: usize) -> String {
    let kind = action.get("kind").and_then(Value::as_str).filter(|k| !k.is_empty()).unwrap_or("action");
    let preferred = if action.get("isPreferred").is_some_and(js_truthy) { " (preferred)" } else { "" };
    let disabled = match action.get("disabled") {
        Some(d) if js_truthy(d) => format!(" (disabled: {})", d.get("reason").map(js_string).unwrap_or_else(|| "undefined".into())),
        _ => String::new(),
    };
    format!("{index}: [{kind}] {}{preferred}{disabled}", action.get("title").map(js_string).unwrap_or_else(|| "undefined".into()))
}

pub fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// 템플릿 리터럴에 들어갈 때의 JS 문자열 변환(문자열은 그대로, 나머지는 JSON 모양).
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// 원본 `extractHoverText`.
pub fn extract_hover_text(contents: &Value) -> String {
    match contents {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(extract_hover_text).collect::<Vec<_>>().join("\n\n"),
        Value::Object(o) => match o.get("value") {
            Some(Value::String(s)) => s.clone(),
            _ => "[object Object]".to_string(),
        },
        other => js_string(other),
    }
}

/// LSP 언어 식별자(원본 `detectLanguageId`).
pub fn detect_language_id(file_path: &Path) -> String {
    let base = file_path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if base == "dockerfile" || base.starts_with("dockerfile.") || base == "containerfile" {
        return "dockerfile".into();
    }
    if base == "makefile" || base == "gnumakefile" {
        return "makefile".into();
    }
    if base == "justfile" {
        return "just".into();
    }
    let ext = match base.rfind('.') {
        Some(i) if i > 0 => base[i + 1..].to_string(),
        _ => String::new(),
    };
    if base == "cmakelists.txt" || ext == "cmake" {
        return "cmake".into();
    }
    lsp_language(&ext).to_string()
}

fn lsp_language(ext: &str) -> &'static str {
    match ext {
        "ts" | "cts" | "mts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "rs" => "rust",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hh" | "hpp" | "hxx" | "cu" | "ino" => "cpp",
        "zig" => "zig",
        "py" | "pyi" => "python",
        "rb" | "rbw" | "gemspec" => "ruby",
        "lua" => "lua",
        "sh" | "bash" | "zsh" | "ksh" | "bats" | "tmux" | "cgi" | "fcgi" | "command" | "tool" => "shellscript",
        "fish" => "fish",
        "pl" | "pm" | "perl" => "perl",
        "php" => "php",
        "java" => "java",
        "kt" | "ktm" | "kts" => "kotlin",
        "scala" | "sc" | "sbt" => "scala",
        "groovy" => "groovy",
        "clj" | "cljc" | "cljs" | "edn" => "clojure",
        "cs" => "csharp",
        "fs" => "fsharp",
        "vb" => "vb",
        "html" | "htm" | "xhtml" => "html",
        "css" => "css",
        "scss" => "scss",
        "sass" => "sass",
        "less" => "less",
        "vue" => "vue",
        "svelte" => "svelte",
        "astro" => "astro",
        "json" => "json",
        "jsonc" => "jsonc",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" | "xsl" | "xslt" | "svg" | "plist" => "xml",
        "ini" => "ini",
        "md" | "markdown" | "mdx" => "markdown",
        "rst" => "restructuredtext",
        "adoc" => "asciidoc",
        "tex" => "latex",
        "sql" => "sql",
        "graphql" | "gql" => "graphql",
        "proto" => "protobuf",
        "dockerfile" | "containerfile" => "dockerfile",
        "tf" => "terraform",
        "hcl" | "tfvars" => "hcl",
        "nix" => "nix",
        "ex" | "exs" => "elixir",
        "erl" | "hrl" => "erlang",
        "hs" => "haskell",
        "ml" | "mli" => "ocaml",
        "swift" => "swift",
        "r" => "r",
        "jl" => "julia",
        "dart" => "dart",
        "elm" => "elm",
        "v" => "v",
        "nim" => "nim",
        "cr" => "crystal",
        "d" => "d",
        "pas" | "pp" => "pascal",
        "lisp" | "lsp" => "lisp",
        "rkt" => "racket",
        "scm" => "scheme",
        "ps1" | "psm1" => "powershell",
        "bat" | "cmd" => "bat",
        "tla" | "tlaplus" => "tlaplus",
        "cmake" => "cmake",
        _ => "plaintext",
    }
}

fn first_non_whitespace_column(line: &str) -> usize {
    // JS 문자열 인덱스는 UTF-16 코드 유닛이다.
    let mut units = 0;
    for ch in line.chars() {
        if !ch.is_whitespace() {
            return units;
        }
        units += ch.len_utf16();
    }
    0
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

fn find_symbol_match_indexes(line: &str, symbol: &str, case_insensitive: bool) -> Vec<usize> {
    if symbol.is_empty() {
        return Vec::new();
    }
    let hay: Vec<char> = if case_insensitive { line.to_lowercase().chars().collect() } else { line.chars().collect() };
    let needle: Vec<char> = if case_insensitive { symbol.to_lowercase().chars().collect() } else { symbol.chars().collect() };
    let bare = {
        let mut cs = symbol.chars();
        cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && symbol.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let mut out = Vec::new();
    let mut from = 0usize;
    while from + needle.len() <= hay.len() {
        let Some(pos) = (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == needle[..]) else { break };
        if bare {
            let before = pos.checked_sub(1).map(|i| hay[i]);
            let after = hay.get(pos + needle.len()).copied();
            if before.is_some_and(is_ident_char) || after.is_some_and(is_ident_char) {
                from = pos + 1;
                continue;
            }
        }
        out.push(hay[..pos].iter().map(|c| c.len_utf16()).sum());
        from = pos + needle.len();
    }
    out
}

fn parse_symbol_spec(spec: &str) -> (String, usize) {
    if let Some(i) = spec.rfind('#')
        && i > 0
        && !spec[i + 1..].is_empty()
        && spec[i + 1..].chars().all(|c| c.is_ascii_digit())
    {
        let n: usize = spec[i + 1..].parse().unwrap_or(1);
        return (spec[..i].to_string(), n.max(1));
    }
    (spec.to_string(), 1)
}

/// 원본 `resolveSymbolColumn`: `symbol`(과 `#N`)로 열을 정한다(UTF-16 단위).
pub fn resolve_symbol_column(file_path: &Path, line: i64, symbol_spec: Option<&str>) -> Result<usize, String> {
    let line_number = line.max(1) as usize;
    let text = match std::fs::read_to_string(file_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(format!("File not found: {}", file_path.display())),
        Err(e) => return Err(e.to_string()),
    };
    let target = text.split('\n').nth(line_number - 1).unwrap_or("");
    let Some(spec) = symbol_spec.filter(|s| !s.is_empty()) else { return Ok(first_non_whitespace_column(target)) };
    let (symbol, occurrence) = parse_symbol_spec(spec);
    let exact = find_symbol_match_indexes(target, &symbol, false);
    let found = if exact.is_empty() { find_symbol_match_indexes(target, &symbol, true) } else { exact };
    if found.is_empty() {
        return Err(format!("Symbol \"{symbol}\" not found on line {line_number}"));
    }
    if occurrence > found.len() {
        return Err(format!("Symbol \"{symbol}\" occurrence {occurrence} is out of bounds on line {line_number} (found {})", found.len()));
    }
    Ok(found[occurrence - 1])
}

/// 원본 `readLocationContext`: 위치 앞뒤 `context_lines`줄을 `번호: 내용`으로.
pub fn read_location_context(file_path: &Path, line: i64, context_lines: i64) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(file_path) else { return Vec::new() };
    let lines: Vec<&str> = text.split('\n').collect();
    let target = line.max(1);
    let around = context_lines.max(0);
    let start = (target - around).max(1);
    let end = (target + around).min(lines.len() as i64);
    (start..=end).map(|n| format!("{n}: {}", lines.get((n - 1) as usize).copied().unwrap_or(""))).collect()
}

pub fn has_glob_pattern(v: &str) -> bool {
    v.chars().any(|c| matches!(c, '*' | '?' | '[' | '{'))
}
