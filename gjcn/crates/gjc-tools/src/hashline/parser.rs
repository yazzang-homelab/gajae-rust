//! hashline 패치 언어 파서. 원본 `hashline/parser.ts`.
//!
//! 원본은 정규식을 쓰지만 일부(`BARE_LINE_REF_RE`의 부정 선행 탐색)는 `regex` 크레이트로 표현할 수 없고,
//! 정적 정규식의 컴파일 실패 경로를 만들지 않기 위해 같은 문법을 직접 구현했다.

use super::input::split_lines;
use super::{
    ABORT_MARKER, ABORT_WARNING, Anchor, BEGIN_PATCH_MARKER, Cursor, END_PATCH_MARKER, HL_BODY_SEP, HL_FILE_PREFIX, HL_OP_INSERT_AFTER, HL_OP_INSERT_BEFORE,
    HL_OP_REPLACE, HashlineEdit, RANGE_INTERIOR_HASH, compute_line_hash, describe_anchor_examples, is_js_whitespace, js_trim, js_trim_end, js_trim_start, json_string,
};

/// 파싱 오류. 줄 번호만 있고 해시가 없거나(해시 누락) 해시만 있는(줄 번호 누락) 참조는 실행기가 현재 앵커를 알려 주도록 따로 구분한다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Message(String),
    /// 연산이 줄 번호만으로 줄을 가리켰다.
    MissingHash { message: String, start: usize, end: usize, op_sigil: char, range_raw: Option<(String, String)> },
    /// 연산이 해시만으로 줄을 가리켰다.
    MissingLine { hash: String, line_num: Option<usize>, op_sigil: char, range_raw: Option<(String, String)> },
}

impl ParseError {
    /// 원본 `Error.message`.
    pub fn message(&self) -> String {
        match self {
            Self::Message(m) | Self::MissingHash { message: m, .. } => m.clone(),
            Self::MissingLine { hash, line_num: None, .. } => format!("Anchor \"{hash}\" lacks its line number."),
            Self::MissingLine { hash, line_num: Some(n), op_sigil, .. } => format!("Anchor \"{hash}\" lacks its line number. Did you mean {op_sigil}{n}{hash}?"),
        }
    }
}

fn msg(s: impl Into<String>) -> ParseError {
    ParseError::Message(s.into())
}

fn is_decor(c: char) -> bool {
    matches!(c, '>' | '+' | '-' | '*')
}

/// `^\s*[>+\-*]*\s*` 뒤의 나머지.
fn skip_lead(raw: &str) -> &str {
    js_trim_start(js_trim_start(raw).trim_start_matches(is_decor))
}

/// `[1-9]\d*`를 읽는다. `(숫자, 나머지)`.
fn take_line_number(s: &str) -> Option<(usize, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let digits = s.get(..end)?;
    if digits.is_empty() || digits.starts_with('0') {
        return None;
    }
    Some((digits.parse::<usize>().unwrap_or(usize::MAX), s.get(end..)?))
}

/// `[a-z]{2}`를 읽는다.
fn take_hash(s: &str) -> Option<(&str, &str)> {
    let mut it = s.char_indices();
    let (_, a) = it.next()?;
    let (_, b) = it.next()?;
    if a.is_ascii_lowercase() && b.is_ascii_lowercase() {
        Some((s.get(..2)?, s.get(2..)?))
    } else {
        None
    }
}

/// `(?:\|.*)?\s*$`.
fn tail_after_ref(rest: &str) -> bool {
    rest.starts_with('|') || js_trim(rest).is_empty()
}

/// `LID_CAPTURE_RE`: `^\s*[>+\-*]*\s*([1-9]\d*)([a-z]{2})(?:\|.*)?\s*$`.
fn match_lid(raw: &str) -> Option<(usize, String)> {
    let (line, rest) = take_line_number(skip_lead(raw))?;
    let (hash, rest) = take_hash(rest)?;
    tail_after_ref(rest).then(|| (line, hash.to_string()))
}

/// `HASH_ONLY_REF_RE`: `^\s*[>+\-*]*\s*([a-z]{2})(?:\|.*)?\s*$`.
fn match_hash_only(raw: &str) -> Option<String> {
    let (hash, rest) = take_hash(skip_lead(raw))?;
    tail_after_ref(rest).then(|| hash.to_string())
}

/// `..` 뒤에 범위 끝점 후보가 오는지(복사한 텍스트의 `..`는 범위 끝점이 아니면 문자 그대로다).
fn dots_start_range_endpoint(after_dots: &str) -> bool {
    let t = skip_lead(after_dots);
    if t.starts_with(|c: char| ('1'..='9').contains(&c)) {
        return true;
    }
    match take_hash(t) {
        Some((_, rest)) => rest.starts_with('|') || js_trim(rest).is_empty(),
        None => false,
    }
}

/// `BARE_LINE_REF_RE`: 줄 번호(범위)만 있고 해시가 없는 참조. `(시작, 끝?)`.
fn match_bare(raw: &str) -> Option<(usize, Option<usize>)> {
    let (start, rest) = take_line_number(skip_lead(raw))?;
    let mut end = None;
    let mut rest = rest;
    let t = js_trim_start(rest);
    let after_sep = t.strip_prefix('-').or_else(|| t.strip_prefix(".."));
    if let Some(after) = after_sep
        && let Some((n, r)) = take_line_number(js_trim_start(after))
    {
        end = Some(n);
        rest = r;
    }
    if let Some(body) = rest.strip_prefix('|') {
        for (i, _) in body.char_indices() {
            if let Some(tail) = body.get(i..).and_then(|b| b.strip_prefix(".."))
                && dots_start_range_endpoint(tail)
            {
                return None;
            }
        }
        return Some((start, end));
    }
    js_trim(rest).is_empty().then_some((start, end))
}

type OpMatch<'a> = (&'a str, Option<&'a str>);

/// `^«\s*([^|\s]+)(?:\|(.*))?\s*$`(또는 `»`). `(앵커 토큰, |뒤 본문?)`.
fn match_insert_op(line: &str, sigil: char) -> Option<OpMatch<'_>> {
    let rest = js_trim_start(line.strip_prefix(sigil)?);
    let end = rest.find(|c: char| c == '|' || is_js_whitespace(c)).unwrap_or(rest.len());
    let token = rest.get(..end)?;
    if token.is_empty() {
        return None;
    }
    let after = rest.get(end..)?;
    if let Some(body) = after.strip_prefix('|') {
        return Some((token, Some(body)));
    }
    js_trim(after).is_empty().then_some((token, None))
}

/// `^≔\s*([^\s+<\-=]\S*(?:\|.*)?)\s*$`. 범위 문자열을 돌려준다.
fn match_replace_op(line: &str) -> Option<&str> {
    let rem = js_trim_start(line.strip_prefix(HL_OP_REPLACE)?);
    let first = rem.chars().next()?;
    if is_js_whitespace(first) || matches!(first, '+' | '<' | '-' | '=') {
        return None;
    }
    let trimmed = js_trim_end(rem);
    let first_ws = trimmed.find(is_js_whitespace);
    match first_ws {
        None => Some(trimmed),
        Some(ws) => {
            let token_tail = trimmed.get(first.len_utf8()..ws).unwrap_or("");
            token_tail.contains('|').then_some(trimmed)
        }
    }
}

fn parse_lid(raw: &str, line_num: usize, op_sigil: char) -> Result<Anchor, ParseError> {
    if let Some((line, hash)) = match_lid(raw) {
        return Ok(Anchor { line, hash });
    }
    if let Some(hash) = match_hash_only(raw) {
        return Err(ParseError::MissingLine { hash, line_num: None, op_sigil, range_raw: None });
    }
    if let Some((start, end)) = match_bare(raw) {
        let end = end.unwrap_or(start);
        return Err(ParseError::MissingHash {
            message: format!("line {line_num}: anchor {} is missing its hash.", json_string(js_trim(raw))),
            start: start.min(end),
            end: start.max(end),
            op_sigil,
            range_raw: None,
        });
    }
    Err(msg(format!("line {line_num}: expected a full anchor such as {}; got {}.", describe_anchor_examples("119"), json_string(raw))))
}

struct ParsedRange {
    start: Anchor,
    end: Anchor,
}

/// 범위 끝점 파싱 오류에 `start..end` 원문을 붙인다.
fn with_range_raw(err: ParseError, start_raw: &str, end_raw: &str) -> ParseError {
    let range_raw = Some((start_raw.to_string(), end_raw.to_string()));
    match err {
        ParseError::MissingHash { message, start, end, op_sigil, .. } => ParseError::MissingHash { message, start, end, op_sigil, range_raw },
        ParseError::MissingLine { hash, line_num, op_sigil, .. } => ParseError::MissingLine { hash, line_num, op_sigil, range_raw },
        other => other,
    }
}

fn parse_range(raw: &str, line_num: usize, op_sigil: char) -> Result<ParsedRange, ParseError> {
    // 숫자만 있는 범위(`16..18`, `16-18`)는 끝점 하나가 아니라 구간 전체로 거절한다.
    if match_bare(raw).is_some() {
        parse_lid(raw, line_num, op_sigil)?;
    }
    if !raw.contains("..") {
        let start = parse_lid(raw, line_num, op_sigil)?;
        return Ok(ParsedRange { end: start.clone(), start });
    }
    let parts: Vec<&str> = raw.split("..").collect();
    let start_raw = parts.first().copied().unwrap_or("");
    let end_raw = parts.get(1).copied().unwrap_or("");
    if parts.get(2).is_some() || start_raw.is_empty() || end_raw.is_empty() {
        return Err(msg(format!(
            "line {line_num}: range must include exactly two full anchors separated by \"..\". For a one-line edit, repeat the same anchor on both sides."
        )));
    }
    let start = parse_lid(start_raw, line_num, op_sigil).map_err(|e| with_range_raw(e, start_raw, end_raw))?;
    let end = parse_lid(end_raw, line_num, op_sigil).map_err(|e| with_range_raw(e, start_raw, end_raw))?;
    if end.line < start.line {
        return Err(msg(format!("line {line_num}: range {start_raw}..{end_raw} ends before it starts.")));
    }
    if end.line == start.line && end.hash != start.hash {
        return Err(msg(format!("line {line_num}: range {start_raw}..{end_raw} uses two different hashes for the same line.")));
    }
    Ok(ParsedRange { start, end })
}

fn expand_range(range: &ParsedRange) -> Vec<Anchor> {
    (range.start.line..=range.end.line)
        .map(|line| {
            let hash = if line == range.start.line {
                range.start.hash.clone()
            } else if line == range.end.line {
                range.end.hash.clone()
            } else {
                RANGE_INTERIOR_HASH.to_string()
            };
            Anchor { line, hash }
        })
        .collect()
}

fn parse_insert_target(raw: &str, line_num: usize, before: bool) -> Result<Cursor, ParseError> {
    if raw == "BOF" {
        return Ok(Cursor::Bof);
    }
    if raw == "EOF" {
        return Ok(Cursor::Eof);
    }
    if before {
        Ok(Cursor::BeforeAnchor(parse_lid(raw, line_num, HL_OP_INSERT_BEFORE)?))
    } else {
        Ok(Cursor::AfterAnchor(parse_lid(raw, line_num, HL_OP_INSERT_AFTER)?))
    }
}

/// 삽입 연산 줄의 `|TEXT`를 해석한다. 앵커 해시와 같은 해시를 가진 본문은 앵커 복사(`»5ab|원문`)로 보고 버린다.
fn resolve_inline_insert_body<'a>(cursor: &Cursor, body: Option<&'a str>) -> Option<&'a str> {
    let body = body?;
    match cursor {
        Cursor::BeforeAnchor(a) | Cursor::AfterAnchor(a) => (compute_line_hash(body) != a.hash).then_some(body),
        Cursor::Bof | Cursor::Eof => Some(body),
    }
}

fn is_envelope_or_abort_marker_line(line: &str) -> bool {
    let t = js_trim_end(line);
    t == BEGIN_PATCH_MARKER || t == END_PATCH_MARKER || t == ABORT_MARKER
}

fn is_payload_terminator_line(line: &str) -> bool {
    line.starts_with([HL_FILE_PREFIX, HL_OP_INSERT_BEFORE, HL_OP_INSERT_AFTER, HL_OP_REPLACE]) || is_envelope_or_abort_marker_line(line)
}

struct EmptyInsertContext {
    /// `|TEXT` 없는 연산 토큰(예: `»300rk`).
    op: String,
    /// 연산 줄의 `|TEXT`가 앵커 줄의 복사일 뿐이었는지.
    echoed_anchor_text: bool,
}

fn format_empty_insert_error(op_line_num: usize, ctx: &EmptyInsertContext) -> String {
    let base = format!("line {op_line_num}: {HL_OP_INSERT_BEFORE} and {HL_OP_INSERT_AFTER} operations require at least one verbatim payload line.");
    if ctx.echoed_anchor_text {
        return format!(
            "{base} The text after \"{HL_BODY_SEP}\" on \"{op}{HL_BODY_SEP}…\" matches the supplied anchor hash, so it was read as an anchor echo, not as new content. Put the lines to insert on the lines after \"{op}\".",
            op = ctx.op
        );
    }
    format!("{base} To insert a single blank line, put one empty line after \"{}\" (when it is the last op, the edit input ends with two newlines).", ctx.op)
}

fn collect_payload(lines: &[&str], start: usize, op_line_num: usize, empty_insert: Option<EmptyInsertContext>) -> Result<(Vec<String>, usize), ParseError> {
    let mut payload: Vec<String> = Vec::new();
    let mut index = start;
    while let Some(line) = lines.get(index) {
        if is_payload_terminator_line(line) {
            break;
        }
        payload.push((*line).to_string());
        index += 1;
    }
    if payload.is_empty()
        && let Some(ctx) = empty_insert
    {
        return Err(msg(format_empty_insert_error(op_line_num, &ctx)));
    }
    Ok((payload, index))
}

/// 패치 본문을 파싱한다(원본 `parseHashlineWithWarnings`). `(편집 목록, 경고)`.
pub fn parse_hashline_with_warnings(diff: &str) -> Result<(Vec<HashlineEdit>, Vec<String>), ParseError> {
    let mut edits: Vec<HashlineEdit> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut lines = split_lines(diff);
    if diff.ends_with('\n') && lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }

    let mut i = 0usize;
    while let Some(&line) = lines.get(i) {
        let line_num = i + 1;
        if js_trim(line).is_empty() {
            i += 1;
            continue;
        }
        if line == END_PATCH_MARKER {
            break;
        }
        if line == ABORT_MARKER {
            warnings.push(ABORT_WARNING.to_string());
            break;
        }
        if line == BEGIN_PATCH_MARKER {
            i += 1;
            continue;
        }

        let mut handled = false;
        for (sigil, before) in [(HL_OP_INSERT_BEFORE, true), (HL_OP_INSERT_AFTER, false)] {
            let Some((token, body)) = match_insert_op(line, sigil) else { continue };
            let cursor = parse_insert_target(token, line_num, before)?;
            let inline_body = resolve_inline_insert_body(&cursor, body);
            let empty_ctx = if inline_body.is_some() { None } else { Some(EmptyInsertContext { op: format!("{sigil}{token}"), echoed_anchor_text: body.is_some() }) };
            let (payload, next) = collect_payload(&lines, i + 1, line_num, empty_ctx)?;
            if let Some(text) = inline_body {
                edits.push(HashlineEdit::Insert { cursor: cursor.clone(), text: text.to_string(), line_num });
            }
            for text in payload {
                edits.push(HashlineEdit::Insert { cursor: cursor.clone(), text, line_num });
            }
            i = next;
            handled = true;
            break;
        }
        if handled {
            continue;
        }

        if let Some(range_raw) = match_replace_op(line) {
            let range = parse_range(range_raw, line_num, HL_OP_REPLACE)?;
            let (payload, next) = collect_payload(&lines, i + 1, line_num, None)?;
            for text in payload {
                edits.push(HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(range.start.clone()), text, line_num });
            }
            for anchor in expand_range(&range) {
                edits.push(HashlineEdit::Delete { anchor, line_num });
            }
            i = next;
            continue;
        }

        if is_payload_terminator_line(line) || line.starts_with(['-', '@', '\u{b6}']) {
            return Err(msg(format!(
                "line {line_num}: unrecognized op. Use {HL_OP_INSERT_BEFORE}ANCHOR (insert before), {HL_OP_INSERT_AFTER}ANCHOR (insert after), or {HL_OP_REPLACE}A..B (replace/delete). Got {}.",
                json_string(line)
            )));
        }
        return Err(msg(format!(
            "line {line_num}: payload line has no preceding {HL_OP_INSERT_BEFORE}, {HL_OP_INSERT_AFTER}, or {HL_OP_REPLACE} operation. Got {}.",
            json_string(line)
        )));
    }
    Ok((edits, warnings))
}

/// 경고 없이 편집만(원본 `parseHashline`).
pub fn parse_hashline(diff: &str) -> Result<Vec<HashlineEdit>, ParseError> {
    parse_hashline_with_warnings(diff).map(|(e, _)| e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anchor(line: usize, text: &str) -> String {
        format!("{line}{}", compute_line_hash(text))
    }

    #[test]
    fn replace_range_becomes_inserts_then_deletes() {
        let a = anchor(3, "c");
        let b = anchor(4, "d");
        let (edits, warnings) = parse_hashline_with_warnings(&format!("≔{a}..{b}\nX\nY\n")).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(edits.len(), 4);
        assert!(matches!(&edits[0], HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(an), text, .. } if an.line == 3 && text == "X"));
        assert!(matches!(&edits[2], HashlineEdit::Delete { anchor, .. } if anchor.line == 3));
        assert!(matches!(&edits[3], HashlineEdit::Delete { anchor, .. } if anchor.line == 4));
    }

    #[test]
    fn interior_range_lines_use_wildcard_hash() {
        let (edits, _) = parse_hashline_with_warnings(&format!("≔{}..{}\n", anchor(1, "a"), anchor(3, "c"))).unwrap();
        assert!(matches!(&edits[1], HashlineEdit::Delete { anchor, .. } if anchor.line == 2 && anchor.hash == "**"));
    }

    #[test]
    fn insert_ops_collect_payload_until_next_op() {
        let a = anchor(2, "b");
        let (edits, _) = parse_hashline_with_warnings(&format!("»{a}\nfoo\n\nbar\n«BOF\nbaz")).unwrap();
        let texts: Vec<&str> = edits.iter().map(|e| if let HashlineEdit::Insert { text, .. } = e { text.as_str() } else { "?" }).collect();
        assert_eq!(texts, ["foo", "", "bar", "baz"]);
        assert!(matches!(&edits[3], HashlineEdit::Insert { cursor: Cursor::Bof, .. }));
    }

    #[test]
    fn inline_body_equal_to_anchor_text_is_an_echo() {
        let a = anchor(2, "b");
        let err = parse_hashline_with_warnings(&format!("»{a}|b\n")).unwrap_err();
        assert!(err.message().contains("matches the supplied anchor hash"), "{}", err.message());
        // 다른 내용이면 첫 페이로드 줄.
        let (edits, _) = parse_hashline_with_warnings(&format!("»{a}|zzz\n")).unwrap();
        assert!(matches!(&edits[0], HashlineEdit::Insert { text, .. } if text == "zzz"));
    }

    #[test]
    fn empty_insert_and_unknown_lines_error() {
        let a = anchor(1, "a");
        let e = parse_hashline_with_warnings(&format!("»{a}\n")).unwrap_err().message();
        assert_eq!(
            e,
            format!("line 1: « and » operations require at least one verbatim payload line. To insert a single blank line, put one empty line after \"»{a}\" (when it is the last op, the edit input ends with two newlines).")
        );
        let e = parse_hashline_with_warnings("hello\n").unwrap_err().message();
        assert_eq!(e, "line 1: payload line has no preceding «, », or ≔ operation. Got \"hello\".");
        let e = parse_hashline_with_warnings("-foo\n").unwrap_err().message();
        assert_eq!(e, "line 1: unrecognized op. Use «ANCHOR (insert before), »ANCHOR (insert after), or ≔A..B (replace/delete). Got \"-foo\".");
    }

    #[test]
    fn anchor_without_hash_or_line_is_reported_distinctly() {
        match parse_hashline_with_warnings("≔5\n").unwrap_err() {
            ParseError::MissingHash { start, end, op_sigil, range_raw, message } => {
                assert_eq!((start, end, op_sigil, range_raw), (5, 5, '≔', None));
                assert_eq!(message, "line 1: anchor \"5\" is missing its hash.");
            }
            other => panic!("MissingHash여야 한다: {other:?}"),
        }
        match parse_hashline_with_warnings("≔ab\n").unwrap_err() {
            ParseError::MissingLine { hash, line_num, .. } => assert_eq!((hash.as_str(), line_num), ("ab", None)),
            other => panic!("MissingLine이어야 한다: {other:?}"),
        }
        let e = parse_hashline_with_warnings("≔5..7\n").unwrap_err();
        assert!(matches!(e, ParseError::MissingHash { start: 5, end: 7, .. }), "{e:?}");
        let e = parse_hashline_with_warnings("≔!!!\n").unwrap_err().message();
        assert_eq!(e, "line 1: expected a full anchor such as \"119sr\", \"119ab\", \"119th\"; got \"!!!\".");
    }

    #[test]
    fn range_validation_messages() {
        let e = parse_hashline_with_warnings("≔5ab..3cd\n").unwrap_err().message();
        assert_eq!(e, "line 1: range 5ab..3cd ends before it starts.");
        let e = parse_hashline_with_warnings("≔5ab..5cd\n").unwrap_err().message();
        assert_eq!(e, "line 1: range 5ab..5cd uses two different hashes for the same line.");
        let e = parse_hashline_with_warnings("≔5ab..6cd..7ef\n").unwrap_err().message();
        assert!(e.starts_with("line 1: range must include exactly two full anchors separated by \"..\"."), "{e}");
    }

    #[test]
    fn decorated_and_body_suffixed_anchors_are_accepted() {
        let (edits, _) = parse_hashline_with_warnings("≔*12ab|some text\n").unwrap();
        assert!(matches!(&edits[0], HashlineEdit::Delete { anchor, .. } if anchor.line == 12 && anchor.hash == "ab"));
    }

    #[test]
    fn abort_marker_warns_and_end_marker_stops() {
        let a = anchor(1, "a");
        let (edits, w) = parse_hashline_with_warnings(&format!("≔{a}\n*** Abort\n≔{a}\n")).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(w, vec![ABORT_WARNING.to_string()]);
        let (edits, w) = parse_hashline_with_warnings(&format!("*** Begin Patch\n≔{a}\n*** End Patch\ngarbage\n")).unwrap();
        assert_eq!((edits.len(), w.len()), (1, 0));
    }

    #[test]
    fn bare_ref_with_dotdot_in_body() {
        assert!(match_bare("5|a..b").is_some());
        assert!(match_bare("5|a..12").is_none());
        assert!(match_bare("5|a..ab|x").is_none());
        assert_eq!(match_bare("12-14"), Some((12, Some(14))));
        assert_eq!(match_bare("12..14"), Some((12, Some(14))));
        assert_eq!(match_bare("12ab"), None);
    }
}
