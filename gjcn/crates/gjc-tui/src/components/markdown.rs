//! 마크다운 렌더러(원본 `components/markdown.ts`). 토큰화는 `crate::marked`(marked 이식)가 맡는다.
//!
//! 이식 범위: 제목·문단·목록(중첩·작업 목록)·표(폭 맞춤 줄바꿈)·인용·코드 블록(강조 콜백)·mermaid ASCII·hr·html·링크(OSC 8)·
//! 취소선·스트리밍 중 미완성 블록(64ms 스로틀. 원본은 문서 전체를 매번 다시 파싱하지만, 여기서는 결과가 같도록 앞쪽 확정 블록의 줄을 재사용하고 뒤쪽만 다시 짠다: `Incremental`).
//! 이식하지 않은 것: SVG 그림 컴포넌트(`resolveSvgFigure`), 복사 주석(APC)·뷰포트 앵커 메타데이터(둘 다 최종 줄에서 제거되는
//! 렌더러 전용 메타데이터이지만, 줄바꿈 시점에는 줄에 들어 있으므로 같은 자리에 같은 모양으로 넣었다가 마지막에 지운다),
//! 모듈 수준 LRU 캐시(순수 성능 캐시).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

use regex::Regex;

mod tail;

use self::tail::Tail;
use super::StyleFn;
use crate::component::Component;
use crate::marked::{TokVec, Token, Ty, js_trim, lex};
use crate::symbols::SymbolTheme;
use crate::text::DEFAULT_TAB_WIDTH;
use crate::terminal_capabilities::{TerminalInfo, TerminalId, known_terminal};
use crate::copy_annotation::{CopyRowAnnotation, annotate_copy_origin, annotate_copy_row, copy_annotations_enabled};
use crate::utils::{apply_background_to_line, padding, replace_tabs, slice_by_column, visible_width, wrap_text_with_ansi};

/// 머메이드 소스 → ASCII 그림 콜백(그릴 수 없으면 `None`).
pub type MermaidResolveFn = Rc<dyn Fn(&str) -> Option<String>>;
/// 코드 블록 강조 콜백: `(코드, 언어) -> 줄들`.
pub type HighlightFn = Rc<dyn Fn(&str, Option<&str>) -> Vec<String>>;

/// 마크다운 요소별 테마 함수(원본 `MarkdownTheme`).
#[derive(Clone)]
pub struct MarkdownTheme {
    pub heading: StyleFn,
    pub link: StyleFn,
    pub link_url: StyleFn,
    pub code: StyleFn,
    pub code_block: StyleFn,
    pub code_block_border: StyleFn,
    pub quote: StyleFn,
    pub quote_border: StyleFn,
    pub hr: StyleFn,
    pub list_bullet: StyleFn,
    pub bold: StyleFn,
    pub italic: StyleFn,
    pub strikethrough: StyleFn,
    pub underline: StyleFn,
    pub highlight_code: Option<HighlightFn>,
    /// 원본 `resolveMermaidAscii`: 소스 → ASCII 그림(없으면 일반 코드 블록).
    pub resolve_mermaid_ascii: Option<MermaidResolveFn>,
    pub symbols: SymbolTheme,
}

/// 본문 기본 스타일(원본 `DefaultTextStyle`).
#[derive(Clone, Default)]
pub struct DefaultTextStyle {
    pub color: Option<StyleFn>,
    pub bg_color: Option<StyleFn>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

/// 상대 링크가 따르는 프로세스 작업 디렉터리와 홈(원본 `process.cwd()`·`os.homedir()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkContext {
    pub cwd: String,
    pub home: String,
}

impl LinkContext {
    pub fn from_env() -> Self {
        Self {
            cwd: std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            home: std::env::var("HOME").unwrap_or_default(),
        }
    }
}

// ── 복사 주석 표지(원본은 렌더러가 줄에 넣었다가 마지막에 지운다) ──
// 렌더러 안에서만 쓰는 폭 없는 표지다: 코드 줄(울타리·내용)·줄 내용 시작 열·표 칸 범위·인용 깊이·인용 줄바꿈 이음.
// 줄마다 붙는 최종 복사 주석([`crate::copy_annotation`])은 이 표지에서 만들고, 표지 자체는 최종 줄에 남지 않는다.
// 코드·표 줄 첫머리의 표지는 목록 항목의 "중첩 목록 줄" 판정에 영향을 준다(원본과 같다).
const NONCE: &str = "gjcn";
fn table_ranges_hint(ranges: &[(usize, usize)]) -> String {
    let body = if ranges.is_empty() { "-".to_string() } else { ranges.iter().map(|(a, b)| format!("{a}-{b}")).collect::<Vec<_>>().join(",") };
    format!("\x1b_AGJC_COPY_TABLE:{NONCE}:{body}\x1b\\")
}
fn quote_depth_hint(depth: usize) -> String {
    format!("\x1b_AGJC_COPY_QUOTE_DEPTH:{NONCE}:{depth}\x1b\\")
}
/// 이음 글은 16진수로 싣는다: 공백이 표지 안에 있으면 바깥 줄바꿈이 표지를 끊는다.
fn quote_wrap_hint(gap: &str) -> String {
    let hex: String = gap.bytes().map(|b| format!("{b:02x}")).collect();
    format!("\x1b_AGJC_COPY_QUOTE_WRAP:{NONCE}:{hex}\x1b\\")
}
/// 표지 하나의 본문(`kind`가 없으면 `None`).
/// 줄바꿈한 표 줄의 칸별 이음 글(원본 `#tableWrapHint`). JSON을 16진수로 싣는다: 공백이 표지 안에 있으면 바깥 줄바꿈이 표지를 끊는다.
/// 표 줄의 첫 물리 줄과 복사 주석이 꺼진 렌더에는 붙이지 않는다.
fn table_wrap_hint(cell_texts: &[String], cell_lines: &[Vec<String>], line_idx: usize) -> String {
    if line_idx == 0 || !copy_annotations_enabled() {
        return String::new();
    }
    let gaps: Vec<String> = cell_texts
        .iter()
        .enumerate()
        .map(|(cell, text)| {
            let logical = gjc_core::sanitize::strip_ansi(text);
            let (mut cursor, mut gap) = (0usize, String::new());
            for (index, line) in cell_lines.get(cell).map_or(&[][..], Vec::as_slice).iter().take(line_idx + 1).enumerate() {
                let fragment = gjc_core::sanitize::strip_ansi(line);
                let at = logical.get(cursor..).and_then(|rest| rest.find(&fragment)).map(|at| cursor + at);
                if index == line_idx {
                    gap = at.map_or(String::new(), |at| logical[cursor..at].to_string());
                }
                if let Some(at) = at {
                    cursor = at + fragment.len();
                }
            }
            gap
        })
        .collect();
    let hex: String = serde_json::to_string(&gaps).unwrap_or_default().bytes().map(|b| format!("{b:02x}")).collect();
    format!("\x1b_AGJC_COPY_TABLE_WRAP:{NONCE}:{hex}\x1b\\")
}
fn copy_table_wrap(text: &str) -> Option<Vec<String>> {
    let hex = hint_body(text, "TABLE_WRAP")?;
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    serde_json::from_slice(&bytes?).ok()
}
fn hint_body<'a>(text: &'a str, kind: &str) -> Option<&'a str> {
    let prefix = format!("\x1b_AGJC_COPY_{kind}:{NONCE}");
    let at = text.find(&prefix)? + prefix.len();
    let rest = &text[at..];
    let end = rest.find('\x1b')?;
    Some(rest[..end].strip_prefix(':').unwrap_or(&rest[..end]))
}
fn copy_code_row(text: &str) -> Option<&str> {
    hint_body(text, "CODE").filter(|k| matches!(*k, "open" | "content" | "close"))
}
fn copy_table_ranges(text: &str) -> Option<Vec<[usize; 2]>> {
    let body = hint_body(text, "TABLE")?;
    if body == "-" {
        return Some(Vec::new());
    }
    body.split(',')
        .map(|pair| {
            let (a, b) = pair.split_once('-')?;
            Some([a.parse().ok()?, b.parse().ok()?])
        })
        .collect()
}
fn copy_quote_depth(text: &str) -> usize {
    hint_body(text, "QUOTE_DEPTH").and_then(|d| d.parse().ok()).unwrap_or(0)
}
fn copy_quote_gap(text: &str) -> Option<String> {
    let hex = hint_body(text, "QUOTE_WRAP")?;
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect();
    bytes.and_then(|b| String::from_utf8(b).ok())
}
fn strip_quote_depth(text: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"\x1b_AGJC_COPY_QUOTE_DEPTH:{NONCE}:\d+\x1b\\")).unwrap()).replace_all(text, "").into_owned()
}
/// 줄 내용 시작 표지의 보이는 열(감싼 목록 들여쓰기·코드 들여쓰기를 컨테이너마다 따로 알리지 않아도 잴 수 있다).
fn copy_row_start_column(line: &str) -> usize {
    line.find(&copy_row_start()).map_or(0, |at| visible_width(&line[..at]))
}
fn copy_row_start() -> String {
    format!("\x1b_AGJC_COPY_ROW_START:{NONCE}\x1b\\")
}
fn code_row_hint(kind: &str) -> String {
    format!("\x1b_AGJC_COPY_CODE:{NONCE}:{kind}\x1b\\")
}
fn code_row_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"\x1b_AGJC_COPY_CODE:{NONCE}:[a-z]+\x1b\\")).unwrap())
}
fn strip_copy_code_row(text: &str) -> String {
    code_row_re().replace_all(text, "").into_owned()
}
fn hint_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"\x1b_AGJC_COPY_[A-Z_]+:{NONCE}(?::[^\x1b]*)?\x1b\\")).unwrap())
}
fn strip_copy_hints(text: &str) -> String {
    if text.contains("\x1b_AGJC_COPY_") { hint_re().replace_all(text, "").into_owned() } else { text.to_string() }
}

/// 강조 결과 기억의 상한(원본 `highlightCache`의 `maxSize` 자리).
const HIGHLIGHT_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct HighlightCache {
    map: std::collections::HashMap<(usize, String, String), (HighlightFn, Vec<String>)>,
    bytes: usize,
}

thread_local! {
    static HIGHLIGHT_CACHE: std::cell::RefCell<HighlightCache> = std::cell::RefCell::new(HighlightCache::default());
}

const MAX_HIGHLIGHT_BYTES: usize = 200_000;
const MAX_HIGHLIGHT_LINES: usize = 2000;
const MARKDOWN_STREAM_THROTTLE_MS: f64 = 64.0;

fn exceeds_highlight_cap(code: &str) -> bool {
    if code.encode_utf16().count() > MAX_HIGHLIGHT_BYTES || code.len() > MAX_HIGHLIGHT_BYTES {
        return true;
    }
    code.bytes().filter(|b| *b == b'\n').count() >= MAX_HIGHLIGHT_LINES
}

/// HTML 주석을 지운다(원본 `stripHtmlComments`).
fn strip_html_comments(raw: &str) -> String {
    let mut result = String::new();
    let mut index = 0;
    while index < raw.len() {
        let Some(start) = raw[index..].find("<!--").map(|i| i + index) else {
            result.push_str(&raw[index..]);
            break;
        };
        result.push_str(&raw[index..start]);
        let Some(end) = raw[start + 4..].find("-->").map(|i| i + start + 4) else {
            result.push_str(&raw[start..]);
            break;
        };
        index = end + 3;
    }
    result
}

/// 비신뢰 원문 정리(원본 `sanitizeMarkdownSource`): CR/CRLF → LF, 제어 문자·터미널 제어열 제거.
fn sanitize_markdown_source(text: &str) -> String {
    gjc_core::sanitize::sanitize_text(&text.replace("\r\n", "\n").replace('\r', "\n"))
}

// ── 링크(OSC 8) ──
fn decode_percent_escapes(value: &str) -> String {
    let b = value.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let is_esc = |i: usize| b[i] == b'%' && b.get(i + 1).is_some_and(u8::is_ascii_hexdigit) && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit);
    while i < b.len() {
        if is_esc(i) {
            let start = i;
            let mut bytes = Vec::new();
            while is_esc(i) {
                bytes.push(u8::from_str_radix(&value[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            match String::from_utf8(bytes) {
                Ok(s) => out.push_str(&s),
                Err(_) => out.push_str(&value[start..i]),
            }
        } else {
            let c = value[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn resolve_path(base: &str, rel: &str) -> String {
    let joined = if rel.starts_with('/') { rel.to_string() } else { format!("{base}/{rel}") };
    let mut parts: Vec<&str> = Vec::new();
    for p in joined.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn percent_encode(s: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if keep(c) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn local_file_uri(target: &str, ctx: &LinkContext) -> String {
    let suffix_start = target.find(['?', '#']);
    let path_part = suffix_start.map_or(target, |i| &target[..i]);
    let suffix = suffix_start.map_or("", |i| &target[i..]);
    let file_path = decode_percent_escapes(path_part);
    let absolute = if file_path.starts_with('/') {
        resolve_path("", &file_path)
    } else if file_path == "~" {
        resolve_path("", &ctx.home)
    } else if let Some(rest) = file_path.strip_prefix("~/") {
        resolve_path(&ctx.home, rest)
    } else {
        resolve_path(&ctx.cwd, &file_path)
    };
    let enc = percent_encode(&absolute, |c| c.is_ascii_alphanumeric() || "-._!$&'()*+,;=@:/".contains(c));
    let mut href = format!("file://{enc}");
    if let Some(q) = suffix.strip_prefix('?') {
        let (query, frag) = match q.find('#') {
            Some(i) => (&q[..i], Some(&q[i + 1..])),
            None => (q, None),
        };
        href.push('?');
        href.push_str(&percent_encode(query, |c| c.is_ascii() && !c.is_ascii_control() && c != ' ' && !"\"'<>".contains(c)));
        if let Some(f) = frag {
            href.push('#');
            href.push_str(&percent_encode(f, |c| c.is_ascii() && !c.is_ascii_control() && c != ' ' && !"\"<>`".contains(c)));
        }
    } else if let Some(f) = suffix.strip_prefix('#') {
        href.push('#');
        href.push_str(&percent_encode(f, |c| c.is_ascii() && !c.is_ascii_control() && c != ' ' && !"\"<>`".contains(c)));
    }
    href
}

fn scheme_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9+.\-]*:").unwrap())
}

fn format_hyperlink(text: &str, target: &str, hyperlinks: bool, ctx: &LinkContext) -> String {
    if !hyperlinks || target.is_empty() {
        return text.to_string();
    }
    if target.chars().any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')) {
        return text.to_string();
    }
    let destination = if !target.starts_with('#') && !target.starts_with("//") && (target.starts_with('/') || !scheme_re().is_match(target)) {
        local_file_uri(target, ctx)
    } else {
        target.to_string()
    };
    format!("\x1b]8;;{destination}\x07{text}\x1b]8;;\x07")
}

/// 인라인 스타일 맥락(원본 `InlineStyleContext`).
#[derive(Clone)]
struct InlineCtx {
    apply_text: StyleFn,
    style_prefix: String,
}

fn has_text(ty: Ty) -> bool {
    !matches!(ty, Ty::Space | Ty::Hr | Ty::Br | Ty::List | Ty::Def | Ty::Table | Ty::Checkbox | Ty::ListItem)
}

const JS_WS: &str = "\\t\\n\\x0b\\x0c\\r \\x{a0}\\x{1680}\\x{2000}-\\x{200a}\\x{2028}\\x{2029}\\x{202f}\\x{205f}\\x{3000}\\x{feff}";

fn nested_list_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&format!(r"^[{JS_WS}]+\x1b\[36m[-0-9]")).unwrap())
}

fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

struct Renderer<'a> {
    theme: &'a MarkdownTheme,
    dts: &'a Option<DefaultTextStyle>,
    code_block_indent: usize,
    terminal: &'a TerminalInfo,
    link_ctx: &'a LinkContext,
    /// 이 토큰을 그리며 코드 블록으로 낸 코드 토큰들의 주소(원본 `#emittedCode`). 복사 행이 원래 철자의 코드 글로 되짚는다.
    emitted_code: RefCell<Vec<usize>>,
}

impl Renderer<'_> {
    fn apply_default_style(&self, text: &str) -> String {
        let Some(d) = self.dts else { return text.to_string() };
        let mut styled = text.to_string();
        if let Some(c) = &d.color {
            styled = c(&styled);
        }
        if d.bold {
            styled = (self.theme.bold)(&styled);
        }
        if d.italic {
            styled = (self.theme.italic)(&styled);
        }
        if d.strikethrough {
            styled = (self.theme.strikethrough)(&styled);
        }
        if d.underline {
            styled = (self.theme.underline)(&styled);
        }
        styled
    }

    fn default_style_prefix(&self) -> String {
        if self.dts.is_none() {
            return String::new();
        }
        let styled = self.apply_default_style("\0");
        styled.find('\0').map_or(String::new(), |i| styled[..i].to_string())
    }

    fn default_ctx(&self) -> InlineCtx {
        let me = self.dts.clone();
        let theme = self.theme.clone();
        let apply: StyleFn = Rc::new(move |t: &str| {
            let Some(d) = &me else { return t.to_string() };
            let mut styled = t.to_string();
            if let Some(c) = &d.color {
                styled = c(&styled);
            }
            if d.bold {
                styled = (theme.bold)(&styled);
            }
            if d.italic {
                styled = (theme.italic)(&styled);
            }
            if d.strikethrough {
                styled = (theme.strikethrough)(&styled);
            }
            if d.underline {
                styled = (theme.underline)(&styled);
            }
            styled
        });
        InlineCtx { apply_text: apply, style_prefix: self.default_style_prefix() }
    }

    fn highlight_code_block(&self, code: &str, lang: &str) -> Option<Vec<String>> {
        let hl = self.theme.highlight_code.as_ref()?;
        if exceeds_highlight_cap(code) {
            return None;
        }
        // 폭과 무관한 결과라 창 크기를 바꿔 다시 그릴 때 재사용한다(원본 `highlightCache`: 테마·언어·코드가 키).
        let key = (Rc::as_ptr(hl) as *const () as usize, lang.to_string(), code.to_string());
        if let Some(lines) = HIGHLIGHT_CACHE.with(|c| c.borrow().map.get(&key).map(|(_, lines)| lines.clone())) {
            return Some(lines);
        }
        let lines = hl(code, if lang.is_empty() { None } else { Some(lang) });
        HIGHLIGHT_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            let size = code.len() + lines.iter().map(String::len).sum::<usize>();
            if c.bytes + size > HIGHLIGHT_CACHE_BYTES {
                c.map.clear();
                c.bytes = 0;
            }
            c.bytes += size;
            // 값에 `Rc`를 함께 쥐어 키의 주소가 다른 클로저에 다시 쓰이지 않게 한다.
            c.map.insert(key, (hl.clone(), lines.clone()));
        });
        Some(lines)
    }

    fn code_open_line(&self, lang: &str) -> String {
        format!("{}{}", (self.theme.code_block_border)(&format!("```{lang}")), code_row_hint("open"))
    }

    fn code_close_line(&self) -> String {
        format!("{}{}", (self.theme.code_block_border)("```"), code_row_hint("close"))
    }

    /// 강조된 코드 줄 하나의 표시 줄(복사 표지·들여쓰기 포함).
    fn code_highlighted_row(&self, code_indent: &str, hl_line: &str) -> String {
        format!("{}{code_indent}{hl_line}{}", copy_row_start(), code_row_hint("content"))
    }

    /// 강조 없이 코드 색만 입힌 코드 줄 하나의 표시 줄.
    fn code_plain_row(&self, code_indent: &str, code_line: &str) -> String {
        format!("{}{code_indent}{}{}", copy_row_start(), (self.theme.code_block)(code_line), code_row_hint("content"))
    }

    /// 강조 상한을 넘어 건너뛸 때 코드 줄 앞에 붙는 안내 줄.
    fn code_skipped_notice_row(&self, code_indent: &str) -> String {
        format!("{code_indent}{}", (self.theme.code_block)("[syntax highlighting skipped: code block too large]"))
    }

    fn emit_code_block(&self, lines: &mut Vec<String>, token: &Token, code: &str, lang: &str, code_indent: &str) {
        self.emitted_code.borrow_mut().push(token as *const Token as usize);
        lines.push(self.code_open_line(lang));
        if let Some(highlighted) = self.highlight_code_block(code, lang) {
            for hl_line in highlighted {
                lines.push(self.code_highlighted_row(code_indent, &hl_line));
            }
        } else {
            if self.theme.highlight_code.is_some() && exceeds_highlight_cap(code) {
                lines.push(self.code_skipped_notice_row(code_indent));
            }
            for code_line in code.split('\n') {
                lines.push(self.code_plain_row(code_indent, code_line));
            }
        }
        lines.push(self.code_close_line());
    }

    fn render_token(&self, token: &Token, width: usize, next: Option<Ty>, ctx: Option<&InlineCtx>) -> Vec<String> {
        self.render_token_inner(token, width, next, ctx, None)
    }

    /// 줄마다 원문 단위(목록 항목·표 행·인용 자식 블록) 번호를 함께 돌려준다(원본 `#renderToken`의 `units`). 단위를 안 낸 줄은 앞 줄의 단위(없으면 0)를 잇는다.
    fn render_token_units(&self, token: &Token, width: usize, next: Option<Ty>, ctx: Option<&InlineCtx>) -> (Vec<String>, Vec<usize>) {
        let mut units: Vec<usize> = Vec::new();
        let lines = self.render_token_inner(token, width, next, ctx, Some(&mut units));
        while units.len() < lines.len() {
            units.push(units.last().copied().unwrap_or(0));
        }
        (lines, units)
    }

    fn render_token_inner(&self, token: &Token, width: usize, next: Option<Ty>, ctx: Option<&InlineCtx>, units: Option<&mut Vec<usize>>) -> Vec<String> {
        let t = self.theme;
        let mut lines: Vec<String> = Vec::new();
        let next_non_space = next.is_some_and(|n| n != Ty::Space);
        match token.ty {
            Ty::Heading => {
                let prefix = format!("{} ", "#".repeat(token.depth));
                let text = self.render_inline(&token.inline_tokens(), ctx);
                let styled = match token.depth {
                    1 => (t.heading)(&(t.bold)(&(t.underline)(&text))),
                    2 => (t.heading)(&(t.bold)(&text)),
                    _ => (t.heading)(&(t.bold)(&format!("{prefix}{text}"))),
                };
                lines.push(styled);
                if next_non_space {
                    lines.push(String::new());
                }
            }
            Ty::Paragraph => {
                lines.push(self.render_inline(&token.inline_tokens(), ctx));
                if next.is_some_and(|n| n != Ty::List && n != Ty::Space) {
                    lines.push(String::new());
                }
            }
            Ty::Code => {
                if token.lang.as_deref() == Some("mermaid")
                    && let Some(resolve) = &t.resolve_mermaid_ascii
                    && let Some(ascii) = resolve(&token.text).filter(|a| !a.is_empty())
                {
                    for l in gjc_core::sanitize::strip_ansi(&ascii).split('\n') {
                        lines.push(l.to_string());
                    }
                    if next_non_space {
                        lines.push(String::new());
                    }
                    return lines;
                }
                let indent = padding(self.code_block_indent);
                self.emit_code_block(&mut lines, token, &token.text, token.lang.as_deref().unwrap_or(""), &indent);
                if next_non_space {
                    lines.push(String::new());
                }
            }
            Ty::List => lines.extend(self.render_list(token, 0, ctx, units)),
            Ty::Table => lines.extend(self.render_table(token, width, next, ctx, units)),
            Ty::Blockquote => self.render_blockquote(token, width, next, &mut lines, units),
            Ty::Hr => {
                lines.push((t.hr)(&t.symbols.hr_char.repeat(width.min(80))));
                if next_non_space {
                    lines.push(String::new());
                }
            }
            Ty::Html => {
                let visible = strip_html_comments(&token.raw);
                if !js_trim(&visible).is_empty() {
                    lines.push(self.apply_default_style(js_trim(&visible)));
                }
            }
            Ty::Space => lines.push(String::new()),
            _ => {
                if has_text(token.ty) {
                    lines.push(token.text.clone());
                }
            }
        }
        lines
    }

    fn render_blockquote(&self, token: &Token, width: usize, next: Option<Ty>, lines: &mut Vec<String>, mut units: Option<&mut Vec<usize>>) {
        let t = self.theme;
        let quote_style = |text: &str| (t.quote)(&(t.italic)(text));
        let sentinel_styled = quote_style("\0");
        let prefix = sentinel_styled.find('\0').map_or(String::new(), |i| sentinel_styled[..i].to_string());
        let apply_quote_style = |line: &str| -> String {
            if prefix.is_empty() {
                quote_style(line)
            } else {
                quote_style(&line.replace("\x1b[0m", &format!("\x1b[0m{prefix}")))
            }
        };
        let quote_ctx = InlineCtx { apply_text: Rc::new(|t: &str| t.to_string()), style_prefix: String::new() };
        let content_width = width.saturating_sub(2).max(1);
        let children = &token.children;
        let mut rendered: Vec<String> = Vec::new();
        // 렌더된 줄마다 어느 자식 블록에서 나왔는지(앵커 단위).
        let mut line_unit: Vec<usize> = Vec::new();
        for (i, child) in children.iter().enumerate() {
            let child_lines = self.render_token(child, content_width, children.get(i + 1).map(|c| c.ty), Some(&quote_ctx));
            line_unit.extend(std::iter::repeat_n(i, child_lines.len()));
            rendered.extend(child_lines);
        }
        while rendered.last().is_some_and(|l| l.is_empty()) {
            rendered.pop();
            line_unit.pop();
        }
        for (q, line) in rendered.iter().enumerate() {
            let styled = apply_quote_style(line);
            // 복사 표지: 인용 깊이(안쪽 인용 + 1)와, 줄바꿈으로 이어진 줄이면 줄바꿈이 지운 글(원본 `COPY_QUOTE_CONTINUATION`).
            let depth = copy_quote_depth(&styled) + 1;
            let logical = strip_copy_hints(&gjc_core::sanitize::strip_ansi(&styled));
            let mut cursor = 0;
            for (wrap_index, wrapped) in wrap_text_with_ansi(&strip_copy_code_row(&styled), content_width).into_iter().enumerate() {
                let fragment = strip_copy_hints(&gjc_core::sanitize::strip_ansi(&wrapped));
                let gap = match logical.get(cursor..).and_then(|rest| rest.find(&fragment)) {
                    Some(at) => {
                        let gap = logical[cursor..cursor + at].to_string();
                        cursor += at + fragment.len();
                        gap
                    }
                    None => String::new(),
                };
                let continuation = if wrap_index > 0 { quote_wrap_hint(&gap) } else { String::new() };
                lines.push(format!("{}{}{continuation}{}", (t.quote_border)(&format!("{} ", t.symbols.quote_border)), strip_quote_depth(&wrapped), quote_depth_hint(depth)));
                if let Some(u) = units.as_deref_mut() {
                    u.push(line_unit[q]);
                }
            }
        }
        if next.is_some_and(|n| n != Ty::Space) {
            lines.push(String::new());
            if let Some(u) = units {
                u.push(children.len().saturating_sub(1));
            }
        }
    }

    fn render_inline(&self, tokens: &[Token], ctx: Option<&InlineCtx>) -> String {
        let owned;
        let ctx = match ctx {
            Some(c) => c,
            None => {
                owned = self.default_ctx();
                &owned
            }
        };
        let t = self.theme;
        let apply_nl = |text: &str| text.split('\n').map(|s| (ctx.apply_text)(s)).collect::<Vec<_>>().join("\n");
        let mut result = String::new();
        for token in tokens {
            match token.ty {
                Ty::Text => {
                    let inner = token.inline_tokens();
                    if !inner.is_empty() {
                        result.push_str(&self.render_inline(&inner, Some(ctx)));
                    } else {
                        result.push_str(&apply_nl(&token.text));
                    }
                }
                Ty::Paragraph => result.push_str(&self.render_inline(&token.inline_tokens(), Some(ctx))),
                Ty::Strong => {
                    let c = self.render_inline(&token.inline_tokens(), Some(ctx));
                    result.push_str(&(t.bold)(&c));
                    result.push_str(&ctx.style_prefix);
                }
                Ty::Em => {
                    let c = self.render_inline(&token.inline_tokens(), Some(ctx));
                    result.push_str(&(t.italic)(&c));
                    result.push_str(&ctx.style_prefix);
                }
                Ty::Codespan => {
                    result.push_str(&(t.code)(&token.text));
                    result.push_str(&ctx.style_prefix);
                }
                Ty::Link => {
                    let link_text = self.render_inline(&token.inline_tokens(), Some(ctx));
                    let styled = (t.link)(&(t.underline)(&link_text));
                    let clickable = format_hyperlink(&styled, &token.href, self.terminal.hyperlinks, self.link_ctx);
                    let href_cmp = token.href.strip_prefix("mailto:").unwrap_or(&token.href);
                    if token.text == token.href || token.text == href_cmp {
                        result.push_str(&clickable);
                        result.push_str(&ctx.style_prefix);
                    } else {
                        let styled_url = (t.link_url)(&format!(" ({})", token.href));
                        result.push_str(&clickable);
                        result.push_str(&format_hyperlink(&styled_url, &token.href, self.terminal.hyperlinks, self.link_ctx));
                        result.push_str(&ctx.style_prefix);
                    }
                }
                Ty::Br => result.push('\n'),
                Ty::Del => {
                    let c = self.render_inline(&token.inline_tokens(), Some(ctx));
                    result.push_str(&(t.strikethrough)(&c));
                    result.push_str(&ctx.style_prefix);
                }
                Ty::Html => {
                    let visible = strip_html_comments(&token.raw);
                    if !js_trim(&visible).is_empty() {
                        result.push_str(&apply_nl(&visible));
                    }
                }
                _ => {
                    if has_text(token.ty) {
                        result.push_str(&apply_nl(&token.text));
                    }
                }
            }
        }
        while !ctx.style_prefix.is_empty() && result.ends_with(&ctx.style_prefix) {
            result.truncate(result.len() - ctx.style_prefix.len());
        }
        result
    }

    fn render_list(&self, token: &Token, depth: usize, ctx: Option<&InlineCtx>, mut units: Option<&mut Vec<usize>>) -> Vec<String> {
        let mut lines = Vec::new();
        let indent = "  ".repeat(depth);
        let start = token.start.unwrap_or(1);
        for (i, item) in token.items.iter().enumerate() {
            let bullet = if token.ordered { format!("{}. ", start + i as i64) } else { "- ".to_string() };
            let item_lines = self.render_list_item(&item.children, depth, ctx);
            if let Some(first) = item_lines.first() {
                if nested_list_re().is_match(first) {
                    lines.push(first.clone());
                } else {
                    lines.push(format!("{indent}{}{first}", (self.theme.list_bullet)(&bullet)));
                }
                for line in &item_lines[1..] {
                    if nested_list_re().is_match(line) {
                        lines.push(line.clone());
                    } else {
                        lines.push(format!("{indent}  {line}"));
                    }
                }
            } else {
                lines.push(format!("{indent}{}", (self.theme.list_bullet)(&bullet)));
            }
            // 앵커 단위: 이 최상위 항목이 낸 줄(중첩 목록 포함)은 모두 항목 번호다.
            if let Some(u) = units.as_deref_mut() {
                while u.len() < lines.len() {
                    u.push(i);
                }
            }
        }
        lines
    }

    fn render_list_item(&self, tokens: &[Token], parent_depth: usize, ctx: Option<&InlineCtx>) -> Vec<String> {
        let mut lines = Vec::new();
        for token in tokens {
            match token.ty {
                Ty::List => lines.extend(self.render_list(token, parent_depth + 1, ctx, None)),
                Ty::Text => {
                    let inner = token.inline_tokens();
                    let text = if !inner.is_empty() { self.render_inline(&inner, ctx) } else { token.text.clone() };
                    lines.push(text);
                }
                Ty::Paragraph => lines.push(self.render_inline(&token.inline_tokens(), ctx)),
                Ty::Code => {
                    let indent = padding(self.code_block_indent);
                    self.emit_code_block(&mut lines, token, &token.text, token.lang.as_deref().unwrap_or(""), &indent);
                }
                _ => {
                    let text = self.render_inline(std::slice::from_ref(token), ctx);
                    if !text.is_empty() {
                        lines.push(text);
                    }
                }
            }
        }
        lines
    }

    fn longest_word_width(text: &str, max_width: usize) -> usize {
        let longest = text.split(is_js_ws).filter(|w| !w.is_empty()).map(visible_width).max().unwrap_or(0);
        longest.min(max_width)
    }

    fn cell_text(&self, tokens: &TokVec, ctx: Option<&InlineCtx>) -> String {
        self.render_inline(&tokens.borrow(), ctx)
    }

    /// 표 가로 테두리 한 줄(윗·구분·아랫 테두리 공통).
    fn table_rule(&self, column_widths: &[usize], left: &str, tee: &str, right: &str) -> String {
        let h = &self.theme.symbols.table.horizontal;
        let cells: Vec<String> = column_widths.iter().map(|w| h.repeat(*w)).collect();
        format!("{left}{h}{}{h}{right}{}", cells.join(&format!("{h}{tee}{h}")), table_ranges_hint(&[]))
    }

    /// 표 줄 하나: `│ 칸 │ 칸 │`에 내용 시작 표지와 칸별 열 범위 표지를 붙인다(원본 `renderTable`).
    fn table_line(&self, parts: &[String], wrap_hint: &str) -> String {
        let v = &self.theme.symbols.table.vertical;
        let mut column = 2;
        let ranges: Vec<(usize, usize)> = parts
            .iter()
            .map(|part| {
                let start = column;
                column += visible_width(part);
                let range = (start, column);
                column += 3;
                range
            })
            .collect();
        format!("{}{v} {} {v}{}{wrap_hint}", copy_row_start(), parts.join(&format!(" {v} ")), table_ranges_hint(&ranges))
    }

    /// 데이터 행 하나(셀 줄바꿈으로 여러 줄일 수 있다)를 열 너비에 맞춰 그린다. 행 사이 구분선은 넣지 않는다.
    fn table_data_row_lines(&self, texts: &[String], column_widths: &[usize]) -> Vec<String> {
        let cell_lines: Vec<Vec<String>> = texts.iter().enumerate().map(|(i, t)| wrap_text_with_ansi(t, column_widths[i].max(1))).collect();
        let count = cell_lines.iter().map(Vec::len).max().unwrap_or(0);
        let mut lines = Vec::with_capacity(count);
        for line_idx in 0..count {
            let parts: Vec<String> = cell_lines
                .iter()
                .enumerate()
                .map(|(col, cl)| {
                    let text = cl.get(line_idx).map_or("", String::as_str);
                    format!("{text}{}", padding(column_widths[col].saturating_sub(visible_width(text))))
                })
                .collect();
            lines.push(self.table_line(&parts, &table_wrap_hint(texts, &cell_lines, line_idx)));
        }
        lines
    }

    /// 표 머리 블록: 윗 테두리·머리 줄(굵게)·머리 아래 구분선.
    fn table_head_lines(&self, header_texts: &[String], column_widths: &[usize]) -> Vec<String> {
        let sym = &self.theme.symbols.table;
        let mut lines = vec![self.table_rule(column_widths, &sym.top_left, &sym.tee_down, &sym.top_right)];
        let header_lines: Vec<Vec<String>> = header_texts.iter().enumerate().map(|(i, t)| wrap_text_with_ansi(t, column_widths[i].max(1))).collect();
        let header_count = header_lines.iter().map(Vec::len).max().unwrap_or(0);
        for line_idx in 0..header_count {
            let parts: Vec<String> = header_lines
                .iter()
                .enumerate()
                .map(|(col, cl)| {
                    let text = cl.get(line_idx).map_or("", String::as_str);
                    let padded = format!("{text}{}", padding(column_widths[col].saturating_sub(visible_width(text))));
                    (self.theme.bold)(&padded)
                })
                .collect();
            lines.push(self.table_line(&parts, &table_wrap_hint(header_texts, &header_lines, line_idx)));
        }
        lines.push(self.table_rule(column_widths, &sym.tee_right, &sym.cross, &sym.tee_left));
        lines
    }

    fn render_table(&self, token: &Token, available_width: usize, next: Option<Ty>, ctx: Option<&InlineCtx>, mut units: Option<&mut Vec<usize>>) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let num_cols = token.header.len();
        if num_cols == 0 {
            return lines;
        }
        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = available_width as isize - border_overhead as isize;
        if available_for_cells < num_cols as isize {
            let mut fallback = if token.raw.is_empty() { Vec::new() } else { wrap_text_with_ansi(&token.raw, available_width) };
            if next.is_some_and(|n| n != Ty::Space) {
                fallback.push(String::new());
            }
            return fallback;
        }
        let available_for_cells = available_for_cells as usize;
        let max_unbroken = 30;

        let mut natural: Vec<usize> = Vec::new();
        let mut min_word: Vec<usize> = Vec::new();
        for cell in &token.header {
            let text = self.cell_text(&cell.tokens, ctx);
            natural.push(visible_width(&text));
            min_word.push(Self::longest_word_width(&text, max_unbroken).max(1));
        }
        for row in &token.rows {
            for (i, cell) in row.iter().enumerate() {
                let text = self.cell_text(&cell.tokens, ctx);
                natural[i] = natural[i].max(visible_width(&text));
                min_word[i] = min_word[i].max(Self::longest_word_width(&text, max_unbroken));
            }
        }

        let column_widths = table_column_widths(&natural, &min_word, available_width, available_for_cells, border_overhead);

        let sym = &self.theme.symbols.table;
        let header_texts: Vec<String> = token.header.iter().map(|c| self.cell_text(&c.tokens, ctx)).collect();
        lines.extend(self.table_head_lines(&header_texts, &column_widths));
        let separator = self.table_rule(&column_widths, &sym.tee_right, &sym.cross, &sym.tee_left);
        let rule = |left: &str, tee: &str, right: &str| self.table_rule(&column_widths, left, tee, right);
        // 앵커 단위: 머리 블록(윗 테두리·머리 줄·구분선) 전체가 단위 0, 데이터 행마다 한 단위.
        if let Some(u) = units.as_deref_mut() {
            u.resize(lines.len(), 0);
        }

        for (row_index, row) in token.rows.iter().enumerate() {
            let texts: Vec<String> = row.iter().map(|c| self.cell_text(&c.tokens, ctx)).collect();
            lines.extend(self.table_data_row_lines(&texts, &column_widths));
            if row_index + 1 < token.rows.len() {
                lines.push(separator.clone());
            }
            if let Some(u) = units.as_deref_mut() {
                u.resize(lines.len(), row_index + 1);
            }
        }

        lines.push(rule(&sym.bottom_left, &sym.tee_up, &sym.bottom_right));
        if next.is_some_and(|n| n != Ty::Space) {
            lines.push(String::new());
        }
        if let Some(u) = units {
            u.resize(lines.len(), token.rows.len());
        }
        lines
    }
}

/// 표 열 너비 결정(원본 `renderTable`의 너비 계산): 열별 자연 폭·최소 단어 폭에서 열 너비를 구한다. `available_for_cells`는 테두리를 뺀 폭이다.
/// 행이 늘면 `natural`·`min_word`는 최댓값으로만 커지므로, 증분 렌더가 같은 계산을 행 전체 없이 되풀이할 수 있다.
fn table_column_widths(natural: &[usize], min_word: &[usize], available_width: usize, available_for_cells: usize, border_overhead: usize) -> Vec<usize> {
    let num_cols = natural.len();
    let mut min_col = min_word.to_vec();
    let mut min_cells: usize = min_col.iter().sum();
    if min_cells > available_for_cells {
        min_col = vec![1; num_cols];
        let remaining = available_for_cells as isize - num_cols as isize;
        if remaining > 0 {
            let remaining = remaining as usize;
            let total_weight: usize = min_word.iter().map(|w| w.saturating_sub(1)).sum();
            let growth: Vec<usize> = min_word
                .iter()
                .map(|w| {
                    let weight = w.saturating_sub(1);
                    if total_weight > 0 { ((weight as f64 / total_weight as f64) * remaining as f64).floor() as usize } else { 0 }
                })
                .collect();
            for i in 0..num_cols {
                min_col[i] += growth[i];
            }
            let allocated: usize = growth.iter().sum();
            let mut leftover = remaining - allocated;
            let mut i = 0;
            while leftover > 0 && i < num_cols {
                min_col[i] += 1;
                leftover -= 1;
                i += 1;
            }
        }
        min_cells = min_col.iter().sum();
    }

    let total_natural: usize = natural.iter().sum::<usize>() + border_overhead;
    let mut column_widths: Vec<usize>;
    if total_natural <= available_width {
        column_widths = natural.iter().enumerate().map(|(i, w)| (*w).max(min_col[i])).collect();
    } else {
        let total_grow: usize = natural.iter().enumerate().map(|(i, w)| w.saturating_sub(min_col[i])).sum();
        let extra = available_for_cells.saturating_sub(min_cells);
        column_widths = min_col
            .iter()
            .enumerate()
            .map(|(i, min_w)| {
                let delta = natural[i].saturating_sub(*min_w);
                let grow = if total_grow > 0 { ((delta as f64 / total_grow as f64) * extra as f64).floor() as usize } else { 0 };
                min_w + grow
            })
            .collect();
        let allocated: usize = column_widths.iter().sum();
        let mut remaining = available_for_cells as isize - allocated as isize;
        while remaining > 0 {
            let mut grew = false;
            let mut i = 0;
            while i < num_cols && remaining > 0 {
                if column_widths[i] < natural[i] {
                    column_widths[i] += 1;
                    remaining -= 1;
                    grew = true;
                }
                i += 1;
            }
            if !grew {
                break;
            }
        }
    }
    column_widths
}

/// 한 줄 인라인 마크다운(원본 `renderInlineMarkdown`): 블록 구조 없이 한 줄 스타일 문자열로 만든다.
pub fn render_inline_markdown(text: &str, theme: &MarkdownTheme, base_color: Option<StyleFn>) -> String {
    let tokens = lex(&sanitize_markdown_source(text), false);
    let apply: StyleFn = base_color.unwrap_or_else(|| Rc::new(|t: &str| t.to_string()));
    let mut result = String::new();
    for token in &tokens {
        match token.ty {
            Ty::Paragraph if token.tokens.is_some() => result.push_str(&inline_plain(&token.inline_tokens(), theme, &apply)),
            Ty::List => {
                let parts: Vec<String> = token
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let prefix = if token.ordered { format!("{}. ", token.start.filter(|s| *s != 0).unwrap_or(1) + index as i64) } else { "• ".to_string() };
                        let content = inline_plain_item(item, theme, &apply);
                        format!("{}{content}", apply(&prefix))
                    })
                    .collect();
                result.push_str(&parts.join(&apply(" ")));
            }
            Ty::Html => {
                let visible = strip_html_comments(&token.raw);
                if !js_trim(&visible).is_empty() {
                    result.push_str(&apply(&visible));
                }
            }
            _ => {
                if has_text(token.ty) {
                    result.push_str(&apply(&token.text));
                }
            }
        }
    }
    result
}

fn inline_plain_item(item: &Token, theme: &MarkdownTheme, apply: &StyleFn) -> String {
    // 원본: `item.tokens ? renderInlineTokens(item.tokens, ...) : applyText(item.text)`; 항목 토큰 배열은 항상 있다.
    inline_plain(&item.children, theme, apply)
}

fn inline_plain(tokens: &[Token], theme: &MarkdownTheme, apply: &StyleFn) -> String {
    let mut result = String::new();
    let style_reset = apply("");
    for token in tokens {
        match token.ty {
            Ty::Text => {
                let inner = token.inline_tokens();
                if !inner.is_empty() {
                    result.push_str(&inline_plain(&inner, theme, apply));
                } else {
                    result.push_str(&apply(&token.text));
                }
            }
            Ty::Strong => {
                result.push_str(&(theme.bold)(&inline_plain(&token.inline_tokens(), theme, apply)));
                result.push_str(&style_reset);
            }
            Ty::Em => {
                result.push_str(&(theme.italic)(&inline_plain(&token.inline_tokens(), theme, apply)));
                result.push_str(&style_reset);
            }
            Ty::Codespan => {
                result.push_str(&(theme.code)(&token.text));
                result.push_str(&style_reset);
            }
            Ty::Del => {
                result.push_str(&(theme.strikethrough)(&inline_plain(&token.inline_tokens(), theme, apply)));
                result.push_str(&style_reset);
            }
            Ty::Link => {
                let link_text = inline_plain(&token.inline_tokens(), theme, apply);
                result.push_str(&(theme.link)(&(theme.underline)(&link_text)));
                result.push_str(&style_reset);
            }
            Ty::Html => {
                let visible = strip_html_comments(&token.raw);
                if !js_trim(&visible).is_empty() {
                    result.push_str(&apply(&visible));
                }
            }
            _ => {
                if has_text(token.ty) {
                    result.push_str(&apply(&token.text));
                }
            }
        }
    }
    result
}

/// 마크다운 컴포넌트(원본 `Markdown`).
pub struct Markdown {
    text: String,
    padding_x: usize,
    padding_y: usize,
    theme: MarkdownTheme,
    default_text_style: Option<DefaultTextStyle>,
    code_block_indent: usize,
    terminal: TerminalInfo,
    link_ctx: LinkContext,
    streaming: bool,
    last_full_parse_at: f64,
    now: Rc<dyn Fn() -> f64>,
    cached: Option<CachedRender>,
    /// 같은 글을 다른 폭으로 그렸던 결과(최근 `MEMO_WIDTHS`개). 창 크기를 오가면 이미 그린 폭은 다시 짜지 않는다(원본 모듈 LRU 렌더 캐시의 폭별 키).
    memo: Vec<CachedRender>,
    inc: Option<Incremental>,
    /// 복사 주석의 출처 id(원본 `#copySourceId`): 같은 글을 그린 다른 컴포넌트의 줄과 섞이지 않게 한다.
    copy_source_id: String,
}

/// `cached` 말고 더 기억해 두는 폭의 수.
const MEMO_WIDTHS: usize = 4;

/// 스트리밍 증분 렌더 상태. `cached.lines`는 `[위 여백][앞쪽 확정 블록 줄 `prefix_rows`개][뒤쪽 줄][아래 여백]`이고, 원문이 이전 원문에 덧붙기만 하면
/// `anchor`(앞쪽 확정 블록이 끝난 원문 바이트 위치) 뒤만 다시 토큰화·렌더한다. 앵커는 빈 줄 토큰의 끝이라 뒤 블록의 토큰화·렌더가 앞 블록에 닿지 않고,
/// 뒤에 완결 토큰이 `INCREMENTAL_TAIL_TOKENS`개 이상 남은 것만 골라 끝 근처 되보기(목록 이어짐·setext 등)가 바뀌어도 영향이 없게 한다.
/// 링크 참조 정의(`]:`)가 원문에 있으면 앞쪽 인라인 해석이 뒤 정의에 좌우되므로 쓰지 않는다.
struct Incremental {
    source: String,
    width: usize,
    anchor: usize,
    prefix_rows: usize,
    /// `anchor`부터 원문 끝까지 이어지는 닫히지 않은 표·코드 블록의 증분 상태(`tail.rs`).
    tail: Option<Tail>,
}

const INCREMENTAL_TAIL_TOKENS: usize = 3;

struct CachedRender {
    text: String,
    width: usize,
    link_ctx: Option<LinkContext>,
    /// 복사 주석을 붙여 그린 줄인가(마우스 복사를 켜고 끄면 다시 그린다).
    copy: bool,
    lines: Vec<String>,
}

fn default_now() -> Rc<dyn Fn() -> f64> {
    let start = std::time::Instant::now();
    Rc::new(move || start.elapsed().as_secs_f64() * 1000.0 + 1.0)
}

impl Markdown {
    /// 원본 생성자(`codeBlockIndent` 기본 2).
    pub fn new(text: &str, padding_x: usize, padding_y: usize, theme: MarkdownTheme, default_text_style: Option<DefaultTextStyle>, code_block_indent: usize) -> Self {
        Self {
            text: sanitize_markdown_source(text),
            padding_x,
            padding_y,
            theme,
            default_text_style,
            code_block_indent,
            terminal: known_terminal(TerminalId::Base),
            link_ctx: LinkContext::from_env(),
            streaming: false,
            last_full_parse_at: 0.0,
            now: default_now(),
            cached: None,
            memo: Vec::new(),
            inc: None,
            copy_source_id: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                format!("md{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
            },
        }
    }

    /// 링크·이미지 줄 판정에 쓰는 터미널 기능(원본은 전역 `TERMINAL`).
    pub fn set_terminal_info(&mut self, info: TerminalInfo) {
        self.terminal = info;
        self.cached = None;
        self.memo.clear();
        self.inc = None;
    }

    /// 상대 링크가 따르는 작업 디렉터리·홈 지정(원본은 `process.cwd()`·`os.homedir()`).
    pub fn set_link_context(&mut self, ctx: LinkContext) {
        self.link_ctx = ctx;
        self.inc = None;
    }

    /// 스트리밍 스로틀 시계 주입(원본 `__setMarkdownNowForTest`). 밀리초를 돌려준다.
    pub fn set_clock(&mut self, now: Rc<dyn Fn() -> f64>) {
        self.now = now;
    }

    pub fn set_text(&mut self, text: &str) {
        let next = sanitize_markdown_source(text);
        if next != self.text {
            self.memo.clear();
        }
        self.text = next;
        if self.streaming {
            return;
        }
        // 렌더 캐시는 글·폭이 같을 때만 쓰이므로 비우지 않는다: 스트리밍이 막 끝난 마지막 글은 확정 블록 줄을 이어 쓴다.
        self.last_full_parse_at = 0.0;
    }

    pub fn set_text_streaming(&mut self, text: &str, streaming: bool) {
        self.set_streaming(streaming);
        self.set_text(text);
    }

    pub fn set_streaming(&mut self, streaming: bool) {
        if self.streaming == streaming {
            return;
        }
        self.streaming = streaming;
        if !streaming {
            // 캐시는 남겨 마지막 렌더가 스트리밍 중 확정한 앞쪽 블록 줄을 잇게 한다.
            self.last_full_parse_at = 0.0;
        }
    }

    /// 증분 렌더가 앞쪽 확정 블록으로 재사용 중인 줄 수(시험·진단용).
    pub fn incremental_prefix_rows(&self) -> usize {
        self.inc.as_ref().map_or(0, |i| i.prefix_rows)
    }

    /// 닫히지 않은 마지막 표·코드 블록을 이어 쓰는 중인가(시험·진단용).
    pub fn incremental_tail_active(&self) -> bool {
        self.inc.as_ref().is_some_and(|i| i.tail.is_some())
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    fn invalidate_cache(&mut self) {
        if crate::component::invalidating_for_resize() {
            // 창 크기만 바뀌었다: 이 폭의 결과는 다른 폭의 기억으로 옮기고, 강조 기억은 둔다.
            if !self.streaming
                && let Some(old) = self.cached.take()
            {
                self.stash(old);
            }
        } else {
            // 테마가 바뀌면 `invalidate`가 오므로 강조 기억도 비운다(색이 낡지 않게).
            HIGHLIGHT_CACHE.with(|c| *c.borrow_mut() = HighlightCache::default());
            self.memo.clear();
        }
        self.cached = None;
        self.inc = None;
        self.last_full_parse_at = 0.0;
    }

    fn link_context_for(&self) -> Option<LinkContext> {
        if self.text.contains(']') { Some(self.link_ctx.clone()) } else { None }
    }

    fn render_lines(&mut self, width: usize) -> Vec<String> {
        self.refresh_lines(width);
        self.cached.as_ref().map_or_else(Vec::new, |c| c.lines.clone())
    }

    fn stash(&mut self, old: CachedRender) {
        if old.text != self.text {
            return;
        }
        if self.memo.len() >= MEMO_WIDTHS {
            self.memo.remove(0);
        }
        self.memo.push(old);
    }

    /// `cached`를 지금 글·폭의 줄로 맞춘다(스로틀 중이면 직전 줄 그대로).
    fn refresh_lines(&mut self, width: usize) {
        let link_ctx = self.link_context_for();
        let copy = copy_annotations_enabled();
        if let Some(c) = &self.cached
            && c.text == self.text
            && c.width == width
            && c.link_ctx == link_ctx
            && c.copy == copy
        {
            return;
        }
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        if let Some(c) = &self.cached
            && self.streaming
            && c.width == width
            && c.link_ctx == link_ctx
            && c.copy == copy
            && self.last_full_parse_at > 0.0
        {
            let elapsed = (self.now)() - self.last_full_parse_at;
            if elapsed < MARKDOWN_STREAM_THROTTLE_MS {
                return;
            }
        }

        // 같은 글을 다른 폭으로 그렸던 결과가 있으면 되돌려 쓴다. 지금 결과는 다른 폭의 기억으로 옮긴다.
        if !self.streaming {
            if let Some(i) = self.memo.iter().position(|m| m.text == self.text && m.width == width && m.link_ctx == link_ctx && m.copy == copy) {
                let hit = self.memo.swap_remove(i);
                if let Some(old) = self.cached.replace(hit) {
                    self.stash(old);
                }
                self.inc = None;
                return;
            }
            if self.cached.as_ref().is_some_and(|c| c.text == self.text && c.width != width)
                && let Some(old) = self.cached.take()
            {
                self.stash(old);
            }
        }

        if self.text.is_empty() || js_trim(&self.text).is_empty() {
            self.cached = Some(CachedRender { text: self.text.clone(), width, link_ctx, copy, lines: Vec::new() });
            self.inc = None;
            return;
        }

        let normalized = replace_tabs(&self.text);
        // 이전 결과가 복사 주석 여부가 다르면 이어 붙이지 않는다.
        if self.cached.as_ref().is_some_and(|c| c.copy != copy) {
            self.cached = None;
            self.inc = None;
        }
        let lines = self.render_blocks(&normalized, content_width, width, copy);
        self.cached = Some(CachedRender { text: self.text.clone(), width, link_ctx, copy, lines });
        self.last_full_parse_at = (self.now)();
    }

    /// 토큰화·렌더·줄바꿈·여백 적용. 스트리밍 중에는 앞쪽 확정 블록의 줄을 재사용하고 뒤쪽만 다시 짠다(아래 `Incremental`).
    fn render_blocks(&mut self, normalized: &str, content_width: usize, width: usize, copy: bool) -> Vec<String> {
        // 복사 주석은 문서 전체의 토큰 번호를 쓰므로 증분 렌더(뒤쪽만 다시 토큰화)를 쓰지 않는다. 원본은 늘 문서 전체를 다시 짠다.
        let no_defs = !normalized.contains("]:") && !copy;
        let incremental = self.streaming && no_defs;
        // 이전 결과 위에 이어 붙일 수 있는 조건: 같은 폭, 이전 원문에 덧붙이기만 했을 때. 스트리밍이 끝난 마지막 렌더도 이어 붙인다.
        let mut reuse = if no_defs && self.cached.is_some() { self.inc.take().filter(|i| i.width == width && normalized.starts_with(&i.source)) } else { None };
        let mut base = if reuse.is_some() { self.cached.take() } else { None };
        self.inc = None;
        // 글 끝까지 이어지는 닫히지 않은 표·코드 블록은 토큰화 없이 새로 붙은 부분만 이어 그린다(`tail.rs`).
        if let (Some(i), Some(c)) = (reuse.as_mut(), base.as_mut())
            && let Some(mut tail) = i.tail.take()
            && let Some(rows) = tail.advance(self, normalized, content_width, width)
        {
            let mut lines = std::mem::take(&mut c.lines);
            lines.truncate(self.padding_y + i.prefix_rows);
            lines.extend(rows);
            lines.extend(self.empty_rows(width));
            if incremental {
                let have = i.source.len();
                i.source.push_str(&normalized[have..]);
                i.tail = Some(tail);
                self.inc = reuse.take();
            }
            return lines;
        }
        let (anchor0, mut lines) = match (reuse.as_ref(), base) {
            (Some(i), Some(c)) => {
                let mut lines = c.lines;
                lines.truncate(self.padding_y + i.prefix_rows);
                (i.anchor, lines)
            }
            _ => {
                let mut lines: Vec<String> = Vec::new();
                lines.extend(self.empty_rows(width));
                (0, lines)
            }
        };
        let tokens = lex(&normalized[anchor0..], true);
        // 원래 철자(특히 코드의 탭)는 그리는 토큰과 따로 둔다(원본 `#originalParse`). 복사 행의 원문 조각과 한 줄 토큰 복사에만 쓴다.
        // 복사 주석이 켜지면 증분 렌더를 쓰지 않으므로 `anchor0`은 0이다.
        let original_lexed = (copy && self.text != normalized).then(|| lex(&self.text, true));
        let original_tokens = original_lexed.as_deref().unwrap_or(&tokens);
        let mut original_code: HashMap<usize, String> = HashMap::new();
        if copy {
            pair_original_code(&tokens, original_tokens, &mut original_code);
        }
        let per_token: Vec<Vec<String>> = {
            let renderer = Renderer { theme: &self.theme, dts: &self.default_text_style, code_block_indent: self.code_block_indent, terminal: &self.terminal, link_ctx: &self.link_ctx, emitted_code: RefCell::default() };
            tokens
                .iter()
                .enumerate()
                .map(|(i, token)| {
                    renderer.emitted_code.borrow_mut().clear();
                    let rendered = renderer.render_token(token, content_width, tokens.get(i + 1).map(|t| t.ty), None);
                    if !copy {
                        return self.finish_lines(rendered, content_width, width);
                    }
                    // 토큰 하나 안에서 낸 모든 코드 블록의 줄이 차례로 원래 줄에 맞는다(원본 `codeSource`).
                    let code_texts: Vec<Option<&String>> = renderer.emitted_code.borrow().iter().map(|at| original_code.get(at)).collect();
                    let code_source = (!code_texts.is_empty() && code_texts.iter().all(Option::is_some)).then(|| code_texts.iter().flatten().map(|t| t.as_str()).collect::<Vec<_>>().join("\n"));
                    // 탭을 펴면 블록 구조가 바뀌어(들여쓴 코드의 탭이 문단이 됨) 토큰 번호가 밀릴 수 있다. 그린 토큰과 철자가 맞을 때만 믿는다(원본 `originalAt`).
                    let token_source = original_tokens.get(i).filter(|o| replace_tabs(&o.raw) == token.raw).map_or(&token.raw, |o| &o.raw);
                    self.finish_copy_lines(i, token, token_source, code_source.as_deref(), rendered, content_width, width)
                })
                .collect()
        };
        // 새 앵커: 소스와 토큰 raw가 이어 맞는 동안, 뒤에 완결 토큰이 3개 이상 남은 마지막 빈 줄 토큰의 끝.
        let (mut anchor, mut keep) = (anchor0, 0usize);
        if incremental {
            let mut off = anchor0;
            for (j, t) in tokens.iter().enumerate().take(tokens.len().saturating_sub(INCREMENTAL_TAIL_TOKENS)) {
                if normalized.get(off..off + t.raw.len()) != Some(t.raw.as_str()) {
                    break;
                }
                off += t.raw.len();
                if t.ty == Ty::Space && t.raw.len() >= 2 {
                    (anchor, keep) = (off, j + 1);
                }
            }
        }
        // 마지막 토큰이 글 끝까지 이어지는 닫히지 않은 표·코드면 그 앞을 모두 확정 줄로 두고 앵커를 그 시작에 놓는다.
        let mut tail = None;
        if incremental
            && let Some((start, t)) = Tail::detect(self, normalized, anchor0, &tokens, content_width, width)
        {
            (anchor, keep, tail) = (start, tokens.len() - 1, Some(t));
        }
        let mut prefix_rows = reuse.as_ref().map_or(0, |i| i.prefix_rows);
        for (j, rows) in per_token.into_iter().enumerate() {
            if j < keep {
                prefix_rows += rows.len();
            }
            lines.extend(rows);
        }
        lines.extend(self.empty_rows(width));
        if lines.is_empty() {
            lines.push(String::new());
        }
        if incremental {
            self.inc = Some(Incremental { source: normalized.to_string(), width, anchor, prefix_rows, tail });
        }
        lines
    }

    fn empty_rows(&self, width: usize) -> Vec<String> {
        let empty_line = padding(width);
        let bg = self.default_text_style.as_ref().and_then(|d| d.bg_color.clone());
        (0..self.padding_y)
            .map(|_| match &bg {
                Some(f) => apply_background_to_line(&empty_line, width, |s| f(s)),
                None => empty_line.clone(),
            })
            .collect()
    }

    /// 토큰 하나가 낸 줄에 폭 맞춤 줄바꿈과 좌우 여백·배경을 입힌다(줄마다 독립이라 토큰 단위로 해도 전체와 같다).
    fn finish_lines(&self, rendered: Vec<String>, content_width: usize, width: usize) -> Vec<String> {
        let (left, right) = (padding(self.padding_x), padding(self.padding_x));
        let bg = self.default_text_style.as_ref().and_then(|d| d.bg_color.clone());
        let mut content: Vec<String> = Vec::new();
        for line in &rendered {
            if self.terminal.is_image_line(line) {
                content.push(line.clone());
                continue;
            }
            for w in wrap_text_with_ansi(line, content_width) {
                if self.terminal.is_image_line(&w) {
                    content.push(w);
                    continue;
                }
                let with_margins = format!("{left}{}{right}", strip_copy_hints(&w));
                content.push(match &bg {
                    Some(f) => apply_background_to_line(&with_margins, width, |s| f(s)),
                    None => {
                        let need = width.saturating_sub(visible_width(&with_margins));
                        format!("{with_margins}{}", padding(need))
                    }
                });
            }
        }
        content
    }
}

/// 복사 주석을 만들 줄 하나(원본 `wrappedCopyRows`의 항목).
struct CopyRowDraft {
    styled: String,
    fragment: String,
    logical: String,
    continuation: bool,
    join_gap: String,
    code_row: Option<String>,
    ranges: Option<Vec<[usize; 2]>>,
    cell_gaps: Option<Vec<String>>,
    quote_depth: usize,
    row_start: usize,
}

impl Markdown {
    /// [`Markdown::finish_lines`]에 복사 주석을 더한 판(원본 `pushCopyRows`와 토큰별 행 채우기·`annotateCopyRow`): 줄바꿈한 줄마다
    /// 토큰 번호·종류·줄 원문 조각·이음 글·장식 열 수·표 칸 범위를 붙이고, 토큰의 마지막 줄에는 토큰 전체 원문(`raw`)과 줄 수를 싣는다.
    /// 코드 줄(깊이와 상관없이: 인용·목록 안도)은 원래 철자의 줄 조각(탭 그대로)을 싣는다.
    /// 칸이 줄바꿈된 표 줄은 칸별로 지운 이음 글(`cellGaps`)을 실어 복사가 한 원문 줄로 다시 잇는다.
    #[allow(clippy::too_many_arguments)]
    fn finish_copy_lines(&self, token_index: usize, token: &Token, token_source: &str, code_source: Option<&str>, rendered: Vec<String>, content_width: usize, width: usize) -> Vec<String> {
        let mut drafts: Vec<Option<CopyRowDraft>> = Vec::new();
        for line in &rendered {
            if self.terminal.is_image_line(line) {
                drafts.push(None);
                continue;
            }
            let logical = strip_copy_hints(&gjc_core::sanitize::strip_ansi(line));
            let continued = line.contains("\x1b_AGJC_COPY_QUOTE_WRAP:");
            let join_gap = copy_quote_gap(line).unwrap_or_default();
            let code_row = copy_code_row(line).map(str::to_string);
            let row_start = copy_row_start_column(line);
            let ranges = copy_table_ranges(line).map(|r| r.into_iter().map(|[a, b]| [a + row_start, b + row_start]).collect::<Vec<_>>());
            let quote_depth = copy_quote_depth(line);
            let cell_gaps = copy_table_wrap(line);
            for (wrap_index, wrapped) in wrap_text_with_ansi(line, content_width).into_iter().enumerate() {
                if self.terminal.is_image_line(&wrapped) {
                    drafts.push(None);
                    continue;
                }
                drafts.push(Some(CopyRowDraft {
                    fragment: strip_copy_hints(&gjc_core::sanitize::strip_ansi(&wrapped)),
                    styled: wrapped,
                    logical: logical.clone(),
                    continuation: wrap_index > 0 || continued,
                    join_gap: join_gap.clone(),
                    code_row: code_row.clone(),
                    ranges: ranges.clone(),
                    cell_gaps: cell_gaps.clone(),
                    quote_depth,
                    row_start,
                }));
            }
        }
        let quote_cols = visible_width(&format!("{} ", self.theme.symbols.quote_border));
        let row_count = drafts.iter().flatten().count();
        // 이 토큰이 낸 코드 블록들의 원래 줄(원본 `codeSource`): 그린 코드 줄을 차례로 원래 줄에 맞춘다.
        let code_lines: Vec<&str> = code_source.map(|c| c.split('\n').collect()).unwrap_or_default();
        let (mut logical, mut cursor) = (String::new(), 0usize);
        let (mut code_line, mut original, mut display) = (-1isize, "", String::new());
        let (mut code_original_cursor, mut code_display_cursor) = (0usize, 0usize);
        let mut annotations: Vec<Option<CopyRowAnnotation>> = Vec::with_capacity(drafts.len());
        let mut position = 0usize;
        for draft in &mut drafts {
            let Some(row) = draft.as_mut() else {
                annotations.push(None);
                continue;
            };
            if !row.continuation {
                if row.code_row.as_deref() == Some("content") {
                    code_line += 1;
                    original = code_lines.get(code_line as usize).copied().unwrap_or("");
                    display = replace_tabs(original);
                    code_original_cursor = 0;
                    code_display_cursor = 0;
                }
                logical.clone_from(&row.logical);
                cursor = 0;
                row.join_gap.clear();
            } else if row.join_gap.is_empty() {
                row.join_gap = logical.get(cursor..).and_then(|rest| rest.find(&row.fragment)).map_or(String::new(), |at| logical[cursor..cursor + at].to_string());
            }
            if let Some(at) = logical.get(cursor..).and_then(|rest| rest.find(&row.fragment)) {
                cursor += at + row.fragment.len();
            }
            let mut source = row.fragment.clone();
            let mut original_code = false;
            if row.code_row.as_deref() == Some("content") && code_source.is_some() {
                // 이어진 코드 줄은 인용 테두리를 다시 그린 뒤 코드 글이 온다.
                let skip = if row.continuation { row.quote_depth * quote_cols } else { row.row_start + self.code_block_indent };
                let visible = slice_by_column(&row.fragment, skip, visible_width(&row.fragment).saturating_sub(skip), false);
                if let Some(at) = display.get(code_display_cursor..).and_then(|rest| rest.find(&visible)) {
                    // 편 글의 자리를 원래 글의 자리로 되짚는다: 탭은 들여쓰기 폭만큼, 다른 글자는 제 길이만큼 편 글을 차지한다.
                    let start = code_display_cursor + at;
                    let advance = |from: usize, mut shown: usize, until: usize| {
                        let mut at = from;
                        for c in original[from..].chars() {
                            if shown >= until {
                                break;
                            }
                            shown += if c == '\t' { DEFAULT_TAB_WIDTH } else { c.len_utf8() };
                            at += c.len_utf8();
                        }
                        (at, shown)
                    };
                    let (original_start, shown) = advance(code_original_cursor, code_display_cursor, start);
                    let (original_end, shown) = advance(original_start, shown, start + visible.len());
                    if row.continuation {
                        row.join_gap = original[code_original_cursor..original_start].to_string();
                    }
                    source = original[original_start..original_end].to_string();
                    original_code = true;
                    code_original_cursor = original_end;
                    code_display_cursor = shown;
                }
            }
            let last = position + 1 == row_count;
            let content = strip_copy_hints(&row.styled);
            let code_content = row.code_row.as_deref() == Some("content");
            annotations.push(Some(CopyRowAnnotation {
                token: token_index,
                kind: token.ty.name().to_string(),
                source,
                token_source: last.then(|| token_source.to_string()),
                token_row: position,
                token_rows: last.then_some(row_count),
                original_code,
                join_gap: row.join_gap.clone(),
                content_start: 0,
                content_end: visible_width(&content),
                continuation: row.continuation,
                prefix_columns: if code_content && !row.continuation { row.row_start + self.code_block_indent } else { row.quote_depth * quote_cols },
                fence: matches!(row.code_row.as_deref(), Some("open" | "close")),
                quote_depth: row.quote_depth,
                ranges: row.ranges.clone(),
                cell_gaps: row.cell_gaps.clone(),
            }));
            position += 1;
        }
        let (left, right) = (padding(self.padding_x), padding(self.padding_x));
        let bg = self.default_text_style.as_ref().and_then(|d| d.bg_color.clone());
        drafts
            .into_iter()
            .zip(annotations)
            .zip(rendered.iter().flat_map(|line| if self.terminal.is_image_line(line) { vec![line.clone()] } else { wrap_text_with_ansi(line, content_width) }))
            .map(|((draft, annotation), wrapped)| {
                let (Some(_), Some(annotation)) = (draft, annotation) else { return wrapped };
                let content = strip_copy_hints(&wrapped);
                let annotated = annotate_copy_row(&annotate_copy_origin(&content), &self.copy_source_id, &annotation);
                let with_margins = format!("{left}{annotated}{right}");
                match &bg {
                    Some(f) => apply_background_to_line(&with_margins, width, |s| f(s)),
                    None => {
                        let need = width.saturating_sub(visible_width(&with_margins));
                        format!("{with_margins}{}", padding(need))
                    }
                }
            })
            .collect()
    }
}

/// 원본 `pairOriginalCode`: 그린 토큰 나무와 원래 철자 나무를 같은 자리끼리 걸어 코드 토큰마다 원래 코드 글을 짝짓는다.
/// 목록 안 코드는 탭을 편 뒤 들여쓰기 칸 수가 달라지므로, 공백·탭 덩이를 한 칸으로 줄여 비교한다.
fn pair_original_code(rendered: &[Token], original: &[Token], pairs: &mut HashMap<usize, String>) {
    for (token, source) in rendered.iter().zip(original) {
        if token.ty != source.ty {
            continue;
        }
        if token.ty == Ty::Code {
            static BLANKS: OnceLock<Regex> = OnceLock::new();
            let blanks = BLANKS.get_or_init(|| Regex::new("[\t ]+").unwrap());
            if blanks.replace_all(&source.text, " ") == blanks.replace_all(&token.text, " ") {
                pairs.insert(token as *const Token as usize, source.text.clone());
            }
            continue;
        }
        pair_original_code(&token.children, &source.children, pairs);
        pair_original_code(&token.items, &source.items, pairs);
    }
}

/// 원본 `ViewportAnchorSpan`: 줄 하나가 차지하는 원문 대역(폭에 따라 변하지 않는 수).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportAnchorSpan {
    pub grapheme_start: u64,
    pub grapheme_end: u64,
    pub cell_start: u64,
    pub cell_end: u64,
}

/// 원본 `ANCHOR_SOURCE_SCALE`.
const ANCHOR_SOURCE_SCALE: u64 = 1 << 16;

impl Markdown {
    /// 원본 `renderWithViewportAnchorSource`(앵커 판): `render`와 같은 줄에, 줄마다 폭에 무관한 원문 대역을 붙여 돌려준다. 최상위 토큰은 원문 `raw` 길이의
    /// 누적 대역을, 그 안은 단위(목록 항목·표 행·인용 자식 블록)마다 같은 몫을 갖고, 단위 안의 내용 줄이 그 몫을 고르게 나눈다. 빈 줄·장식뿐인 줄·그림 줄은 `None`이다.
    /// 그래서 폭이 바뀌어 줄바꿈이 달라져도 같은 원문 자리는 같은 대역에 있어 스크롤 위치를 다시 찾을 수 있다.
    pub fn render_with_viewport_anchors(&mut self, width: usize) -> (Vec<String>, Vec<Option<ViewportAnchorSpan>>) {
        let width = width.max(1);
        if self.text.is_empty() || js_trim(&self.text).is_empty() {
            return (Vec::new(), Vec::new());
        }
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let normalized = replace_tabs(&self.text);
        let tokens = lex(&normalized, true);
        let renderer = Renderer { theme: &self.theme, dts: &self.default_text_style, code_block_indent: self.code_block_indent, terminal: &self.terminal, link_ctx: &self.link_ctx, emitted_code: RefCell::default() };
        let mut lines: Vec<String> = self.empty_rows(width);
        let mut spans: Vec<Option<ViewportAnchorSpan>> = vec![None; lines.len()];
        let mut src_offset: u64 = 0;
        for (i, token) in tokens.iter().enumerate() {
            let (rendered, units) = renderer.render_token_units(token, content_width, tokens.get(i + 1).map(|t| t.ty), None);
            let lo = src_offset * ANCHOR_SOURCE_SCALE;
            src_offset += (token.raw.chars().map(char::len_utf16).sum::<usize>() as u64).max(1);
            let hi = src_offset * ANCHOR_SOURCE_SCALE;
            let first = lines.len();
            let mut row_unit: Vec<usize> = Vec::new();
            let mut unit_count = 1usize;
            for (line, unit) in rendered.iter().zip(&units) {
                unit_count = unit_count.max(unit + 1);
                for row in self.finish_lines(vec![line.clone()], content_width, width) {
                    lines.push(row);
                    spans.push(None);
                    row_unit.push(*unit);
                }
            }
            let mut by_unit: Vec<Vec<usize>> = vec![Vec::new(); unit_count];
            for (j, unit) in row_unit.iter().enumerate() {
                let row = &lines[first + j];
                if !self.terminal.is_image_line(row) && !gjc_core::sanitize::strip_ansi(row).trim().is_empty() {
                    by_unit[*unit].push(first + j);
                }
            }
            let n = unit_count as u64;
            for (u, rows) in by_unit.iter().enumerate() {
                let u = u as u64;
                let unit_lo = lo + u * (hi - lo) / n;
                let unit_hi = if u == n - 1 { hi } else { lo + (u + 1) * (hi - lo) / n };
                let count = rows.len() as u64;
                for (c, row) in rows.iter().enumerate() {
                    let c = c as u64;
                    let start = unit_lo + c * (unit_hi - unit_lo) / count;
                    let end = if c == count - 1 { unit_hi } else { unit_lo + (c + 1) * (unit_hi - unit_lo) / count };
                    spans[*row] = Some(ViewportAnchorSpan { grapheme_start: start, grapheme_end: end, cell_start: start, cell_end: end });
                }
            }
        }
        let tail = self.empty_rows(width);
        spans.extend(vec![None; tail.len()]);
        lines.extend(tail);
        if lines.is_empty() {
            lines.push(String::new());
            spans.push(None);
        }
        (lines, spans)
    }
}

impl Component for Markdown {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_lines(width)
    }

    fn rendered_rows(&mut self, width: usize) -> usize {
        self.refresh_lines(width);
        self.cached.as_ref().map_or(0, |c| c.lines.len())
    }

    fn invalidate(&mut self) {
        self.invalidate_cache();
    }

    fn name(&self) -> &'static str {
        "Markdown"
    }
}
