//! read의 SQLite 가지: 경로 해석(`#resolveSqliteReadPath`)과 실행(`#readSqlite`, `read.ts:1550`·`2267`).

use std::path::{Path, PathBuf};

use gjc_core::{ToolError, ToolResult};
use serde_json::{Map, Value, json};

use super::read_resolve::{SuffixResolution, find_unique_suffix_match, prepend_suffix_notice};
use super::read_sqlite::{Selector, TableMeta, is_sqlite_file, parse_path_candidates, parse_selector, render_row, render_schema, render_table, render_table_list};
use super::read_sqlite_db::{Db, quote_ident};
use crate::meta::{Direction as MetaDirection, ResultBuilder, TruncationOptions, WindowOptions};
use crate::path::{expand_path, resolve_path};
use crate::trunc::{DEFAULT_MAX_BYTES, WindowKind, select_read_window};
use crate::truncate::Direction;

struct Resolved {
    absolute: PathBuf,
    sub_path: String,
    query_string: String,
    suffix: Option<SuffixResolution>,
}

fn is_not_found(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::NotFound) || e.raw_os_error() == Some(20)
}

/// 원본 `#resolveSqliteReadPath`.
fn resolve(cwd: &Path, read_path: &str) -> Option<Resolved> {
    for cand in parse_path_candidates(read_path) {
        let absolute = resolve_path(cwd, &expand_path(&cand.sqlite_path));
        match std::fs::metadata(&absolute) {
            Ok(m) => {
                if m.is_dir() || !is_sqlite_file(&absolute) {
                    continue;
                }
                return Some(Resolved { absolute, sub_path: cand.sub_path, query_string: cand.query_string, suffix: None });
            }
            Err(e) if is_not_found(&e) => {
                let Some((abs, display)) = find_unique_suffix_match(&cand.sqlite_path, cwd) else { continue };
                match std::fs::metadata(&abs) {
                    Ok(m) if !m.is_dir() && is_sqlite_file(&abs) => {
                        return Some(Resolved { absolute: abs, sub_path: cand.sub_path, query_string: cand.query_string, suffix: Some(SuffixResolution { from: cand.sqlite_path, to: display }) });
                    }
                    _ => continue,
                }
            }
            Err(_) => continue,
        }
    }
    None
}

fn coerce_integer_key(key: &str, label: &str) -> Result<String, ToolError> {
    let trimmed = crate::hashline::js_trim(key);
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ToolError::new(format!("{label} must be an integer; got '{key}'")));
    }
    // `-0`은 JS 정수 0이다.
    Ok(if trimmed == "-0" { "0".into() } else { trimmed.to_string() })
}

/// 원본 `coerceLookupValue`: 열 형식에 맞춘 SQL 리터럴.
fn coerce_lookup(key: &str, ty: &str) -> Result<String, ToolError> {
    let t = ty.trim().to_uppercase();
    if t.contains("INT") {
        return coerce_integer_key(key, &format!("Primary key '{key}'"));
    }
    if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        let trimmed = crate::hashline::js_trim(key);
        let parsed = if trimmed.is_empty() { Some(0.0) } else { trimmed.parse::<f64>().ok() };
        if let Some(f) = parsed.filter(|f| f.is_finite() && !trimmed.contains(['_', 'i', 'n', 'I', 'N'])) {
            return Ok(format!("{f:e}"));
        }
    }
    Ok(format!("'{}'", key.replace('\'', "''")))
}

fn base_details(r: &Resolved) -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("resolvedPath".into(), json!(r.absolute.to_string_lossy()));
    if let Some(s) = &r.suffix {
        s.insert_into(&mut d);
    }
    d
}

fn simple(r: &Resolved, text: String) -> ToolResult {
    ResultBuilder::new(base_details(r)).text(prepend_suffix_notice(text, r.suffix.as_ref())).source_path(r.absolute.to_string_lossy().into_owned()).done()
}

/// read 도구가 아카이브 다음으로 부르는 SQLite 가지. SQLite 파일이 아니면 `None`.
pub(super) fn try_read(cwd: &Path, read_path: &str, explicit: Option<Direction>) -> Option<Result<ToolResult, ToolError>> {
    let resolved = resolve(cwd, read_path)?;
    Some(execute(&resolved, explicit.unwrap_or(Direction::Head)))
}

fn execute(r: &Resolved, direction: Direction) -> Result<ToolResult, ToolError> {
    let selector = parse_selector(&r.sub_path, &r.query_string)?;
    let db = Db::new(&r.absolute);
    match selector {
        Selector::List => {
            let tables = db.list_tables()?;
            let reached = (tables.len() >= 500).then_some(500);
            let limited: Vec<(String, i64)> = tables.into_iter().take(if reached.is_some() { 500 } else { usize::MAX }).collect();
            let body = render_table_list(&limited);
            let lines: Vec<&str> = body.split('\n').collect();
            let window = select_read_window(&body, &lines, direction, usize::MAX, DEFAULT_MAX_BYTES);
            let rendered = prepend_suffix_notice(super::render_read_window(&window, false, false, 0), r.suffix.as_ref());
            let mut details = base_details(r);
            let full = window.kind == WindowKind::Full;
            if !full {
                details.insert("truncation".into(), window.to_result(&body).to_json());
            }
            let mut b = ResultBuilder::new(details).text(rendered).source_path(r.absolute.to_string_lossy().into_owned());
            if let Some(n) = reached {
                b = b.result_limit(n);
            }
            if !full {
                b = if direction == Direction::Head {
                    b.truncation(&window.to_result(&body), MetaDirection::Head, &TruncationOptions::default())
                } else {
                    b.truncation_windows(&window, &WindowOptions { max_bytes: Some(DEFAULT_MAX_BYTES), ..Default::default() })
                };
            }
            Ok(b.done())
        }
        Selector::Schema { table, sample_limit } => {
            let (columns, rows, total) = db.query_rows(&table, sample_limit, 0, None, None)?;
            let sql = db.master_row(&table)?.ok_or_else(|| ToolError::new(format!("SQLite schema for table '{table}' is unavailable")))?;
            let mut output = render_schema(&sql, &columns, &rows);
            if rows.len() < total {
                output.push_str(&format!("\n[{} more rows; append :{table}?limit=20&offset={} to the database path to continue]", total - rows.len(), rows.len()));
            }
            Ok(simple(r, output))
        }
        Selector::Row { table, key } => {
            let info = db.table_info(&table)?;
            let mut pks: Vec<&(String, String, i64)> = info.iter().filter(|c| c.2 > 0).collect();
            pks.sort_by_key(|c| c.2);
            let row = if pks.len() == 1 {
                let pk = pks[0];
                db.master_row(&table)?;
                let lit = coerce_lookup(&key, &pk.1)?;
                db.one_row(&table, &format!("{} = {lit}", quote_ident(&pk.0)))?
            } else if pks.len() > 1 {
                return Err(ToolError::new(format!("SQLite table '{table}' has a composite primary key; use '?where=' instead")));
            } else {
                let schema = db.master_row(&table)?.ok_or_else(|| ToolError::new(format!("SQLite schema for table '{table}' is unavailable")))?;
                if regex::Regex::new(r"(?i)\bWITHOUT\s+ROWID\b").is_ok_and(|re| re.is_match(&schema)) {
                    return Err(ToolError::new(format!("SQLite table '{table}' does not expose ROWID; use '?where=' instead")));
                }
                let lit = coerce_integer_key(&key, "SQLite ROWID")?;
                db.one_row(&table, &format!("rowid = {lit}"))?
            };
            match row {
                None => Ok(simple(r, format!("No row found in table '{table}' for key '{key}'."))),
                Some((names, values)) => Ok(simple(r, render_row(&names, &values))),
            }
        }
        Selector::Query { table, limit, offset, order, filter } => {
            let (columns, rows, total) = db.query_rows(&table, limit, offset, order.as_deref(), filter.as_deref())?;
            Ok(simple(r, render_table(&columns, &rows, &TableMeta { total_count: total, offset, limit, table: &table })))
        }
        Selector::Raw { sql } => {
            let (columns, rows, truncated) = db.raw_query(&sql)?;
            let n = rows.len();
            let table = render_table(&columns, &rows, &TableMeta { total_count: n, offset: 0, limit: if n == 0 { crate::trunc::DEFAULT_MAX_LINES } else { n }, table: "query" });
            let body = if truncated { format!("{table}\n\n[Output truncated to the first {n} rows; add a LIMIT clause to the query to bound or page the result.]") } else { table };
            Ok(simple(r, body))
        }
    }
}
