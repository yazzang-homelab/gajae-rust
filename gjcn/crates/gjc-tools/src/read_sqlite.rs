//! read의 SQLite 입력 가운데 순수한 부분: 경로 후보, 선택자 해석, where·질의 검증, 표 그리기.
//! 원본 `tools/sqlite-reader.ts`. DB 접근(시스템 `sqlite3` 실행 파일)은 `read_sqlite_db.rs`가 맡는다.

use gjc_core::ToolError;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{replace_tabs, truncate_to_width, visible_width};

use crate::truncate::format_bytes;

pub(super) const DEFAULT_QUERY_LIMIT: usize = 20;
pub(super) const DEFAULT_SCHEMA_SAMPLE_LIMIT: usize = 5;
const MAX_QUERY_LIMIT: usize = 500;
const MAX_RENDER_WIDTH: usize = 120;
const MAX_COLUMN_WIDTH: usize = 40;
const MIN_COLUMN_WIDTH: usize = 1;

const RAW_QUERY_ERROR: &str = "SQLite raw queries must contain exactly one explicit SELECT statement";
const COMMENT_OR_TERMINATOR_ERROR: &str = "SQLite 'where' clause must not contain comments or statement terminators; use '?q=SELECT ...' for raw SQL";
const FORBIDDEN_KEYWORD_ERROR: &str = "SQLite 'where' clause must not contain LIMIT/OFFSET/UNION/INTERSECT/EXCEPT/ATTACH/DETACH/PRAGMA; use '?q=SELECT ...' for raw SQL";

/// 원본 `SqlitePathCandidate`.
pub(super) struct Candidate {
    pub sqlite_path: String,
    pub sub_path: String,
    pub query_string: String,
}

/// 원본 `SqliteSelector`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Selector {
    List,
    Schema { table: String, sample_limit: usize },
    Row { table: String, key: String },
    Query { table: String, limit: usize, offset: usize, order: Option<String>, filter: Option<String> },
    Raw { sql: String },
}

/// 원본 `parseSqlitePathCandidates`: `.sqlite`·`.sqlite3`·`.db`·`.db3` 뒤가 `:`·`?`·끝인 자리마다 후보를 만든다. 경로가 긴 쪽이 먼저.
pub(super) fn parse_path_candidates(file_path: &str) -> Vec<Candidate> {
    let normalized = file_path.replace('\\', "/");
    let pattern = regex::Regex::new(r"(?i)\.(?:sqlite3?|db3?)(?:$|[:?])").expect("정적 정규식");
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<Candidate> = Vec::new();
    let mut from = 0;
    while let Some(m) = pattern.find_at(&normalized, from) {
        // 뒤따르는 `:`·`?`는 먹지 않는다(원본 lookahead).
        let matched = m.as_str();
        let len = if matched.ends_with([':', '?']) { matched.len() - 1 } else { matched.len() };
        let end = m.start() + len;
        from = m.start() + 1;
        // 원본은 UTF-16 인덱스로 같은 위치를 `filePath`에서 자른다. 정규화는 길이를 바꾸지 않으므로 바이트 위치가 같다.
        let sqlite_path = file_path[..end].to_string();
        let remainder = &normalized[end..];
        let (sub, query) = match remainder.find('?') {
            None => (remainder, ""),
            Some(i) => (&remainder[..i], &remainder[i + 1..]),
        };
        let sub_path = sub.trim_start_matches(':').to_string();
        let key = format!("{sqlite_path}\0{sub_path}\0{query}");
        if !seen.insert(key) {
            continue;
        }
        out.push(Candidate { sqlite_path, sub_path, query_string: query.to_string() });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.sqlite_path.encode_utf16().count()));
    out
}

/// 원본 `isSqliteFile`: 앞 16바이트가 SQLite 머리글인가.
pub(super) fn is_sqlite_file(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut head = [0u8; 16];
    f.read_exact(&mut head).is_ok() && &head == b"SQLite format 3\0"
}

/// JS `URLSearchParams`: `&`로 나눠 `=` 앞뒤를 퍼센트 해독(`+`는 공백)한다. 빈 조각은 건너뛴다.
fn parse_search_params(query: &str) -> Vec<(String, String)> {
    fn decode(s: &str) -> String {
        let s = s.replace('+', " ");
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
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (decode(k), decode(v)),
            None => (decode(p), String::new()),
        })
        .collect()
}

/// 앞뒤 공백을 JS `trim`처럼 자른다.
fn js_trim(s: &str) -> &str {
    crate::hashline::js_trim(s)
}

fn parse_limit(value: Option<&str>, fallback: usize) -> Result<usize, ToolError> {
    let Some(raw) = value else { return Ok(fallback) };
    if js_trim(raw).is_empty() {
        return Ok(fallback);
    }
    let normalized = js_trim(raw);
    let digits = normalized.strip_prefix(['+', '-']).unwrap_or(normalized);
    let valid = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    let parsed = if valid { normalized.parse::<f64>().ok() } else { None };
    match parsed {
        Some(n) if n.is_finite() && n >= 1.0 => Ok((n.min(MAX_QUERY_LIMIT as f64)) as usize),
        _ => Err(ToolError::new(format!("SQLite limit must be a positive integer; got '{raw}'"))),
    }
}

fn parse_offset(value: Option<&str>) -> Result<usize, ToolError> {
    let Some(raw) = value else { return Ok(0) };
    if js_trim(raw).is_empty() {
        return Ok(0);
    }
    let normalized = js_trim(raw);
    let digits = normalized.strip_prefix(['+', '-']).unwrap_or(normalized);
    let valid = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    let parsed = if valid { normalized.parse::<f64>().ok() } else { None };
    match parsed {
        Some(n) if n.is_finite() && n >= 0.0 => Ok(n as usize),
        _ => Err(ToolError::new(format!("SQLite offset must be a non-negative integer; got '{raw}'"))),
    }
}

/// 원본 `findWhereClauseViolation`: 따옴표 밖의 주석·종결자·금지 키워드를 찾는다.
fn find_where_violation(sql: &str) -> Option<&'static str> {
    let chars: Vec<char> = sql.chars().collect();
    let (mut in_single, mut in_double) = (false, false);
    let mut token_start: Option<usize> = None;
    let mut keyword_violation: Option<&'static str> = None;
    let forbidden = ["limit", "offset", "union", "intersect", "except", "attach", "detach", "pragma"];
    let flush = |token_start: &mut Option<usize>, end: usize, violation: &mut Option<&'static str>| {
        let Some(start) = token_start.take() else { return };
        if violation.is_some() {
            return;
        }
        let token: String = chars[start..end].iter().collect::<String>().to_lowercase();
        if forbidden.contains(&token.as_str()) {
            *violation = Some(FORBIDDEN_KEYWORD_ERROR);
        }
    };
    let mut index = 0;
    while index <= chars.len() {
        let ch = chars.get(index).copied();
        let next = chars.get(index + 1).copied();
        if in_single {
            if ch == Some('\'') && next == Some('\'') {
                index += 2;
                continue;
            }
            if ch == Some('\'') {
                in_single = false;
            }
            index += 1;
            continue;
        }
        if in_double {
            if ch == Some('"') && next == Some('"') {
                index += 2;
                continue;
            }
            if ch == Some('"') {
                in_double = false;
            }
            index += 1;
            continue;
        }
        if ch.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            if token_start.is_none() {
                token_start = Some(index);
            }
            index += 1;
            continue;
        }
        flush(&mut token_start, index, &mut keyword_violation);
        let Some(c) = ch else { break };
        if c == '\'' {
            in_single = true;
        } else if c == '"' {
            in_double = true;
        } else if c == ';' || (c == '-' && next == Some('-')) || (c == '/' && next == Some('*')) || (c == '*' && next == Some('/')) {
            return Some(COMMENT_OR_TERMINATOR_ERROR);
        }
        index += 1;
    }
    keyword_violation
}

/// 원본 `validateWhereClause`.
pub(super) fn validate_where(filter: Option<&str>) -> Result<Option<String>, ToolError> {
    let Some(raw) = filter else { return Ok(None) };
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return Ok(None);
    }
    match find_where_violation(trimmed) {
        Some(v) => Err(ToolError::new(v)),
        None => Ok(Some(trimmed.to_string())),
    }
}

/// 원본 `validateSqliteReadQuery`: 주석 없이 `SELECT` 하나(끝 `;`는 허용).
pub(super) fn validate_read_query(sql: &str) -> Result<String, ToolError> {
    let trimmed = js_trim(sql);
    let err = || ToolError::new(RAW_QUERY_ERROR);
    let head: String = trimmed.chars().take(6).collect();
    let after = trimmed.chars().nth(6);
    if !head.eq_ignore_ascii_case("select") || after.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return Err(err());
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut quote_end: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let next = chars.get(index + 1).copied();
        if c == '\0' {
            return Err(err());
        }
        if let Some(q) = quote_end {
            if c == q {
                if q != ']' && next == Some(q) {
                    index += 1;
                } else {
                    quote_end = None;
                }
            }
            index += 1;
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            quote_end = Some(c);
        } else if c == '[' {
            quote_end = Some(']');
        } else if (c == '-' && next == Some('-')) || (c == '/' && next == Some('*')) || (c == '*' && next == Some('/')) || (c == ';' && !js_trim(&chars[index + 1..].iter().collect::<String>()).is_empty()) {
            return Err(err());
        }
        index += 1;
    }
    if quote_end.is_some() {
        return Err(err());
    }
    Ok(trimmed.to_string())
}

/// 원본 `parseSqliteSelector`.
pub(super) fn parse_selector(sub_path: &str, query_string: &str) -> Result<Selector, ToolError> {
    let normalized_sub = js_trim(sub_path.trim_start_matches(':'));
    let params = parse_search_params(query_string);
    let get = |name: &str| params.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    if let Some(raw_query) = get("q") {
        let other_keys = params.iter().any(|(k, _)| k != "q");
        if !normalized_sub.is_empty() || other_keys {
            return Err(ToolError::new("SQLite raw queries cannot be combined with table selectors or pagination"));
        }
        return Ok(Selector::Raw { sql: validate_read_query(raw_query)? });
    }
    if normalized_sub.is_empty() {
        if !params.is_empty() {
            return Err(ToolError::new("SQLite query parameters require a table selector or q=SELECT..."));
        }
        return Ok(Selector::List);
    }
    let (table, key) = match normalized_sub.find(':') {
        None => (normalized_sub, None),
        Some(i) => (&normalized_sub[..i], Some(&normalized_sub[i + 1..])),
    };
    if table.is_empty() {
        return Err(ToolError::new("SQLite selectors must include a table name"));
    }
    if let Some(key) = key
        && !key.is_empty()
    {
        if !params.is_empty() {
            return Err(ToolError::new("SQLite row lookups cannot be combined with query parameters"));
        }
        return Ok(Selector::Row { table: table.to_string(), key: key.to_string() });
    }
    let filter = validate_where(get("where"))?;
    let order = get("order").map(js_trim).filter(|s| !s.is_empty()).map(str::to_string);
    let has_query_params = get("limit").is_some() || get("offset").is_some() || order.is_some() || filter.is_some();
    if has_query_params {
        for (name, _) in &params {
            if !["limit", "offset", "order", "where"].contains(&name.as_str()) {
                return Err(ToolError::new(format!("Unsupported SQLite query parameter '{name}'")));
            }
        }
        return Ok(Selector::Query { table: table.to_string(), limit: parse_limit(get("limit"), DEFAULT_QUERY_LIMIT)?, offset: parse_offset(get("offset"))?, order, filter });
    }
    if let Some((name, _)) = params.first() {
        return Err(ToolError::new(format!("Unsupported SQLite query parameter '{name}'")));
    }
    Ok(Selector::Schema { table: table.to_string(), sample_limit: DEFAULT_SCHEMA_SAMPLE_LIMIT })
}

// ─── 값과 표 그리기 ──────────────────────────────────────────────────────

/// 한 칸의 값.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    /// 바이트 길이만 쓴다.
    Blob(usize),
}

/// JS `String(number)`.
pub(super) fn js_number(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Infinity".into() } else { "Infinity".into() };
    }
    if f == 0.0 {
        return "0".into();
    }
    let sign = if f < 0.0 { "-" } else { "" };
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let n = exp.parse::<i32>().unwrap_or(0) + 1;
    let k = digits.len() as i32;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let es = format!("{}{}", if e < 0 { "-" } else { "+" }, e.abs());
        if k == 1 { format!("{digits}e{es}") } else { format!("{}.{}e{es}", &digits[..1], &digits[1..]) }
    };
    format!("{sign}{body}")
}

/// 원본 `stringifySqliteValue`.
pub(super) fn stringify(v: &Val) -> String {
    match v {
        Val::Null => "NULL".into(),
        Val::Text(s) => s.clone(),
        // bun은 정수를 JS 수로 돌려주므로 2^53을 넘으면 정밀도를 잃는다.
        Val::Int(i) => if i.unsigned_abs() > (1u64 << 53) { js_number(*i as f64) } else { i.to_string() },
        Val::Real(f) => js_number(*f),
        Val::Blob(n) => format!("<BLOB {}>", format_bytes(*n)),
    }
}

fn sanitize_cell(value: &str) -> String {
    replace_tabs(value).replace("\r\n", "\\n").replace('\n', "\\n")
}

fn pad_cell(value: &str, width: usize) -> String {
    let truncated = truncate_to_width(&sanitize_cell(value), width.max(MIN_COLUMN_WIDTH), Ellipsis::Unicode, false);
    let visible = visible_width(&truncated);
    if visible >= width { truncated } else { format!("{truncated}{}", " ".repeat(width - visible)) }
}

/// JS 객체 `row[column]`: 같은 이름의 열이 여럿이면 마지막 값이 이긴다.
pub(super) fn cell<'a>(columns: &[String], row: &'a [Val], name: &str) -> Option<&'a Val> {
    columns.iter().rposition(|c| c == name).and_then(|i| row.get(i))
}

/// 원본 `buildAsciiTable`.
pub(super) fn build_ascii_table(columns: &[String], rows: &[Vec<Val>]) -> String {
    if columns.is_empty() {
        return if rows.is_empty() { "(no rows)".into() } else { "(rows returned without named columns)".into() };
    }
    let mut widths: Vec<usize> = columns.iter().map(|c| visible_width(&sanitize_cell(c)).clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH)).collect();
    for row in rows {
        for (i, column) in columns.iter().enumerate() {
            let text = cell(columns, row, column).map_or(String::new(), stringify);
            let w = visible_width(&sanitize_cell(&text)).min(MAX_COLUMN_WIDTH);
            widths[i] = widths[i].max(w);
        }
    }
    let total = |w: &[usize]| w.iter().sum::<usize>() + columns.len() * 3 + 1;
    while total(&widths) > MAX_RENDER_WIDTH {
        let mut widest: Option<usize> = None;
        let mut widest_width = MIN_COLUMN_WIDTH;
        for (i, w) in widths.iter().enumerate() {
            if *w > widest_width {
                widest = Some(i);
                widest_width = *w;
            }
        }
        let Some(i) = widest else { break };
        widths[i] = MIN_COLUMN_WIDTH.max(widths[i] - 1);
    }
    let header = format!("| {} |", columns.iter().enumerate().map(|(i, c)| pad_cell(c, widths[i])).collect::<Vec<_>>().join(" | "));
    let divider = format!("| {} |", widths.iter().map(|w| "-".repeat((*w).max(MIN_COLUMN_WIDTH))).collect::<Vec<_>>().join(" | "));
    let mut lines = vec![header, divider];
    if rows.is_empty() {
        lines.push("(no rows)".into());
    }
    for row in rows {
        let cells: Vec<String> = columns.iter().enumerate().map(|(i, c)| pad_cell(&cell(columns, row, c).map_or(String::new(), stringify), widths[i])).collect();
        lines.push(format!("| {} |", cells.join(" | ")));
    }
    lines.iter().map(|l| truncate_to_width(&replace_tabs(l), MAX_RENDER_WIDTH, Ellipsis::Unicode, false)).collect::<Vec<_>>().join("\n")
}

fn clip(line: &str) -> String {
    truncate_to_width(&replace_tabs(line), MAX_RENDER_WIDTH, Ellipsis::Unicode, false)
}

/// 원본 `renderTableList`.
pub(super) fn render_table_list(tables: &[(String, i64)]) -> String {
    if tables.is_empty() {
        return "(no tables)".into();
    }
    tables.iter().map(|(name, count)| clip(&format!("{name} ({count} rows)"))).collect::<Vec<_>>().join("\n")
}

/// 원본 `renderSchema`.
pub(super) fn render_schema(create_sql: &str, columns: &[String], rows: &[Vec<Val>]) -> String {
    let schema = replace_tabs(create_sql).split('\n').map(|l| truncate_to_width(l, MAX_RENDER_WIDTH, Ellipsis::Unicode, false)).collect::<Vec<_>>().join("\n");
    [schema, String::new(), "Sample rows:".into(), build_ascii_table(columns, rows)].join("\n")
}

/// 원본 `renderRow`: 객체 항목(중복 열은 첫 자리, 마지막 값).
pub(super) fn render_row(columns: &[String], row: &[Val]) -> String {
    let mut names: Vec<&String> = Vec::new();
    for c in columns {
        if !names.contains(&c) {
            names.push(c);
        }
    }
    if names.is_empty() {
        return "(no columns)".into();
    }
    names.iter().map(|c| clip(&format!("{c}: {}", cell(columns, row, c).map_or(String::new(), stringify)))).collect::<Vec<_>>().join("\n")
}

/// 원본 `renderTable`의 메타.
pub(super) struct TableMeta<'a> {
    pub total_count: usize,
    pub offset: usize,
    pub limit: usize,
    pub table: &'a str,
}

/// 원본 `renderTable`.
pub(super) fn render_table(columns: &[String], rows: &[Vec<Val>], meta: &TableMeta<'_>) -> String {
    let mut parts = vec![build_ascii_table(columns, rows)];
    let shown = meta.total_count.min(meta.offset + rows.len());
    if shown < meta.total_count {
        let remaining = meta.total_count - shown;
        let next_offset = meta.offset + rows.len();
        parts.push(clip(&format!("[{remaining} more rows; append :{}?limit={}&offset={next_offset} to the database path to continue]", meta.table, meta.limit)));
    }
    parts.join("\n")
}
