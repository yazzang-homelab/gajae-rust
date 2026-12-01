//! SQLite 읽기: 시스템 `sqlite3` 실행 파일에 SQL을 stdin으로 넘기고 `.mode quote` 출력(SQL 리터럴 모양)을 해석한다.
//! 원본은 `bun:sqlite`를 `readonly: true` + `PRAGMA query_only = ON`으로 열고 SELECT만 돌린다. 여기서도 같은 두 겹(`-readonly`, `query_only`)을 건다.
//! 값 종류(NULL·정수·실수·글·BLOB)를 `quote` 형식이 그대로 보존하므로 BLOB 길이와 실수 정밀도(JS 수 표기)를 원본처럼 되살릴 수 있다.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gjc_core::ToolError;

/// 열 이름과 한 행의 값.
type OneRow = (Vec<String>, Vec<Val>);
/// 열 이름·행·보조 값 묶음.
type Table<T> = (Vec<String>, Vec<Vec<Val>>, T);

use super::read_sqlite::{Val, validate_read_query, validate_where};

const MARKER: &str = "----gjc----";
const USER_TABLES: &str = "type = 'table' AND name NOT LIKE 'sqlite!_%' ESCAPE '!'";
pub(super) const MAX_RAW_QUERY_ROWS: usize = 1000;

pub(super) struct Db {
    pub path: PathBuf,
}

/// 식별자 따옴표(원본 `quoteSqliteIdentifier`).
pub(super) fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn quote_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `sqlite3` 오류 글에서 원본(bun)이 주는 메시지만 뽑는다.
fn clean_error(stderr: &str) -> String {
    let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("SQLite error").trim();
    let mut msg = first;
    for prefix in ["Parse error near line ", "Runtime error near line ", "Error: "] {
        if let Some(rest) = msg.strip_prefix(prefix) {
            msg = if prefix.ends_with("line ") { rest.split_once(": ").map_or(rest, |(_, m)| m) } else { rest };
            break;
        }
    }
    // `Error: in prepare, near ...` 꼴.
    let msg = msg.strip_prefix("in prepare, ").unwrap_or(msg);
    let msg = msg.strip_suffix(" (1)").unwrap_or(msg);
    // 마지막의 `(N)` 오류 코드는 bun 메시지에 없다.
    regex::Regex::new(r" \(\d+\)$").map_or(msg.to_string(), |re| re.replace(msg, "").into_owned())
}

/// `quote` 형식 한 값.
fn parse_value(s: &str, i: &mut usize) -> Val {
    let b = s.as_bytes();
    if b[*i] == b'\'' {
        let mut out = String::new();
        *i += 1;
        let mut start = *i;
        loop {
            match s[*i..].find('\'') {
                None => {
                    out.push_str(&s[start..]);
                    *i = s.len();
                    break;
                }
                Some(p) => {
                    *i += p;
                    out.push_str(&s[start..*i]);
                    if b.get(*i + 1) == Some(&b'\'') {
                        out.push('\'');
                        *i += 2;
                        start = *i;
                    } else {
                        *i += 1;
                        break;
                    }
                }
            }
        }
        return Val::Text(out);
    }
    if b[*i] == b'X' && b.get(*i + 1) == Some(&b'\'') {
        let end = s[*i + 2..].find('\'').map_or(s.len(), |p| *i + 2 + p);
        let n = (end - (*i + 2)) / 2;
        *i = (end + 1).min(s.len());
        return Val::Blob(n);
    }
    let end = s[*i..].find([',', '\n']).map_or(s.len(), |p| *i + p);
    let tok = &s[*i..end];
    *i = end;
    if tok == "NULL" {
        return Val::Null;
    }
    if tok.bytes().any(|c| matches!(c, b'.' | b'e' | b'E' | b'n' | b'N')) {
        return Val::Real(tok.parse::<f64>().unwrap_or(f64::NAN));
    }
    tok.parse::<i64>().map_or_else(|_| Val::Real(tok.parse::<f64>().unwrap_or(f64::NAN)), Val::Int)
}

/// 완성된 줄들을 값 행으로 푼다.
pub(super) fn parse_rows(s: &str) -> Vec<Vec<Val>> {
    let mut rows = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let mut row = Vec::new();
        loop {
            row.push(parse_value(s, &mut i));
            match s.as_bytes().get(i) {
                Some(b',') => i += 1,
                _ => break,
            }
        }
        if s.as_bytes().get(i) == Some(&b'\n') {
            i += 1;
        }
        rows.push(row);
    }
    rows
}

/// 한 번 실행한 결과: 표식 앞(`before`)과 뒤(`after`) 행, 행 상한으로 끊었는지.
pub(super) struct RunOut {
    pub before: Vec<Vec<Val>>,
    pub after: Vec<Vec<Val>>,
}

impl Db {
    pub fn new(path: &Path) -> Self {
        Self { path: path.to_path_buf() }
    }

    /// `script`를 돌린다. `row_cap`이 있으면 표식 뒤 행이 `row_cap + 1`(머리글 포함 `+1`)을 넘는 순간 프로세스를 끊는다(원본이 행을 흘려 읽다 멈추는 것과 같다).
    pub fn run(&self, pre: &str, script: &str, row_cap: Option<usize>) -> Result<RunOut, ToolError> {
        // 임시 뷰 만들기(`pre`)는 query_only 앞에 둔다: query_only는 임시 DB 쓰기도 막는다. 본문은 모두 query_only 아래서 돈다.
        let full = format!(".timeout 3000\n{pre}PRAGMA query_only=ON;\n{script}");
        let mut cmd = Command::new("sqlite3");
        cmd.args(["-init", "/dev/null", "-readonly", "-bail", "-batch"]).arg(&self.path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| ToolError::new(format!("SQLite reads need the sqlite3 executable: {e}")))?;
        let mut stdin = child.stdin.take().ok_or_else(|| ToolError::new("sqlite3 stdin unavailable"))?;
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(full.as_bytes());
        });
        let mut stderr = child.stderr.take().ok_or_else(|| ToolError::new("sqlite3 stderr unavailable"))?;
        let err_reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        let mut stdout = child.stdout.take().ok_or_else(|| ToolError::new("sqlite3 stdout unavailable"))?;
        let mut buf: Vec<u8> = Vec::new();
        let (mut in_quote, mut seen_marker, mut after_rows) = (false, false, 0usize);
        let marker_line = format!("{MARKER}\n");
        let mut scanned = 0usize;
        let mut truncated = false;
        let mut chunk = [0u8; 65536];
        loop {
            let n = stdout.read(&mut chunk).map_err(|e| ToolError::new(format!("sqlite3 read: {e}")))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(cap) = row_cap {
                // 표식 뒤의 행 수를 따옴표 상태를 따라가며 센다.
                while scanned < buf.len() {
                    let c = buf[scanned];
                    scanned += 1;
                    if !seen_marker {
                        if c == b'\n' && buf[..scanned].ends_with(marker_line.as_bytes()) && (scanned == marker_line.len() || buf[scanned - marker_line.len() - 1] == b'\n') {
                            seen_marker = true;
                            in_quote = false;
                        }
                        continue;
                    }
                    if c == b'\'' {
                        in_quote = !in_quote;
                    } else if c == b'\n' && !in_quote {
                        after_rows += 1;
                    }
                }
                if seen_marker && after_rows > cap + 1 {
                    truncated = true;
                    let _ = child.kill();
                    break;
                }
            }
        }
        let status = child.wait().map_err(|e| ToolError::new(format!("sqlite3 wait: {e}")))?;
        let _ = writer.join();
        let err = err_reader.join().unwrap_or_default();
        if !truncated && (!status.success() || !err.trim().is_empty()) {
            return Err(ToolError::new(clean_error(&err)));
        }
        let mut text = String::from_utf8_lossy(&buf).into_owned();
        if truncated && let Some(p) = text.rfind('\n') {
            text.truncate(p + 1);
        }
        let (before, after) = match text.find(&marker_line) {
            Some(p) if p == 0 || text.as_bytes()[p - 1] == b'\n' => (&text[..p], &text[p + marker_line.len()..]),
            _ => (text.as_str(), ""),
        };
        let (before_rows, after_rows) = (parse_rows(before), parse_rows(after));
        // 행 상한을 넘겨 끊었으면(머리글 1줄 + `cap + 1`줄) 넘친 줄은 `truncated` 판정에만 쓰고 `cap`행에서 자른다.
        Ok(RunOut { before: before_rows, after: after_rows })
    }

    /// `name`이 있는 사용자 표의 `(name, sql)`. 없으면 오류(원본 `getTableMasterRow`).
    pub fn master_row(&self, table: &str) -> Result<Option<String>, ToolError> {
        let sql = format!(".headers off\n.mode quote\nSELECT sql FROM sqlite_master WHERE {USER_TABLES} AND name = {};\n", quote_text(table));
        let out = self.run("", &sql, None)?;
        match out.before.first() {
            None => Err(ToolError::new(format!("SQLite table '{table}' not found"))),
            Some(row) => Ok(match row.first() {
                Some(Val::Text(s)) => Some(s.clone()),
                _ => None,
            }),
        }
    }

    /// 원본 `getTableInfoRows`: `(name, type, pk)`.
    pub fn table_info(&self, table: &str) -> Result<Vec<(String, String, i64)>, ToolError> {
        self.master_row(table)?;
        let out = self.run("", &format!(".headers off\n.mode quote\nPRAGMA table_info({});\n", quote_ident(table)), None)?;
        Ok(out
            .before
            .iter()
            .map(|r| {
                let text = |i: usize| match r.get(i) {
                    Some(Val::Text(s)) => s.clone(),
                    _ => String::new(),
                };
                (text(1), text(2), if let Some(Val::Int(n)) = r.get(5) { *n } else { 0 })
            })
            .collect())
    }

    /// 원본 `listTables`.
    pub fn list_tables(&self) -> Result<Vec<(String, i64)>, ToolError> {
        let out = self.run("", &format!(".headers off\n.mode quote\nSELECT name FROM sqlite_master WHERE {USER_TABLES} ORDER BY name COLLATE NOCASE;\n"), None)?;
        let names: Vec<String> = out.before.iter().filter_map(|r| if let Some(Val::Text(s)) = r.first() { Some(s.clone()) } else { None }).collect();
        let mut counts: Vec<i64> = Vec::new();
        for group in names.chunks(200) {
            let sql = group.iter().map(|n| format!("SELECT COUNT(*) AS count FROM {}", quote_ident(n))).collect::<Vec<_>>().join(" UNION ALL ");
            let out = self.run("", &format!(".headers off\n.mode quote\n{sql};\n"), None)?;
            counts.extend(out.before.iter().map(|r| if let Some(Val::Int(n)) = r.first() { *n } else { 0 }));
        }
        Ok(names.into_iter().zip(counts).collect())
    }

    /// 원본 `queryRows`: `(열 이름, 행, 전체 수)`.
    pub fn query_rows(&self, table: &str, limit: usize, offset: usize, order: Option<&str>, filter: Option<&str>) -> Result<Table<usize>, ToolError> {
        let columns: Vec<String> = self.table_info(table)?.into_iter().map(|c| c.0).collect();
        let validated = validate_where(filter)?;
        let where_clause = validated.map(|w| format!(" WHERE {w}")).unwrap_or_default();
        let order_clause = resolve_order(order, &columns)?;
        let ident = quote_ident(table);
        let select = format!("SELECT * FROM {ident}{where_clause}{order_clause}");
        // 임시 뷰는 where절이 바인딩 매개변수(`?`)를 끌어들였는지 알아내는 데 쓴다(원본 `statement.paramsCount !== 2`).
        let pre = format!("CREATE TEMP VIEW gjc_probe AS {select};\n");
        let script = format!(".headers off\n.mode quote\nSELECT COUNT(*) AS count FROM {ident}{where_clause};\n.print {MARKER}\n.headers on\n{select} LIMIT {limit} OFFSET {offset};\n");
        let out = match self.run(&pre, &script, None) {
            Ok(o) => o,
            Err(e) if e.to_string().contains("parameters are not allowed in views") => {
                return Err(ToolError::new("SQLite where clause changed the expected pagination parameters; use q=SELECT ... for raw SQL"));
            }
            Err(e) => return Err(e),
        };
        let total = match out.before.first().and_then(|r| r.first()) {
            Some(Val::Int(n)) => usize::try_from(*n).unwrap_or(0),
            _ => 0,
        };
        // 첫 줄은 머리글이다(행이 없으면 아예 없다).
        let rows = out.after.into_iter().skip(1).collect();
        Ok((columns, rows, total))
    }

    /// 한 줄 조회(`SELECT * … LIMIT 1`): `(열 이름, 행)`.
    pub fn one_row(&self, table: &str, where_sql: &str) -> Result<Option<OneRow>, ToolError> {
        let out = self.run("", &format!(".headers on\n.mode quote\nSELECT * FROM {} WHERE {where_sql} LIMIT 1;\n", quote_ident(table)), None)?;
        let mut it = out.before.into_iter();
        let (Some(head), Some(row)) = (it.next(), it.next()) else { return Ok(None) };
        let names = head.into_iter().map(|v| if let Val::Text(s) = v { s } else { String::new() }).collect();
        Ok(Some((names, row)))
    }

    /// 원본 `executeReadQuery`: `(열, 행, 상한에서 끊었는가)`.
    pub fn raw_query(&self, sql: &str) -> Result<Table<bool>, ToolError> {
        let validated = validate_read_query(sql)?;
        let stmt = validated.trim_end().strip_suffix(';').unwrap_or(&validated).trim_end().to_string();
        let pre = format!("CREATE TEMP VIEW gjc_probe AS {stmt};\n");
        let script = format!(".headers off\n.mode quote\nSELECT name FROM pragma_table_info('gjc_probe');\n.print {MARKER}\n.headers on\n{stmt};\n");
        let out = match self.run(&pre, &script, Some(MAX_RAW_QUERY_ROWS)) {
            Ok(o) => o,
            Err(e) if e.to_string().contains("parameters are not allowed in views") => return Err(ToolError::new("SQLite raw queries do not support bound parameters")),
            // 우리가 붙인 `;` 때문에 생긴 문법 오류는 원본(`prepare`)에서는 "incomplete input"이다.
            Err(e) if e.to_string() == "near \";\": syntax error" && !stmt.contains(';') => return Err(ToolError::new("incomplete input")),
            Err(e) => return Err(e),
        };
        let mut after = out.after.into_iter();
        let columns: Vec<String> = match after.next() {
            Some(head) => head.into_iter().map(|v| if let Val::Text(s) = v { s } else { String::new() }).collect(),
            None => out.before.iter().filter_map(|r| if let Some(Val::Text(s)) = r.first() { Some(s.clone()) } else { None }).collect(),
        };
        let mut rows: Vec<Vec<Val>> = after.collect();
        let truncated = rows.len() > MAX_RAW_QUERY_ROWS;
        rows.truncate(MAX_RAW_QUERY_ROWS);
        Ok((columns, rows, truncated))
    }
}

/// 원본 `resolveOrderClause`.
fn resolve_order(order: Option<&str>, columns: &[String]) -> Result<String, ToolError> {
    let Some(order) = order else { return Ok(String::new()) };
    let trimmed = crate::hashline::js_trim(order);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let (column, direction) = match trimmed.rfind(':') {
        None => (trimmed, "asc".to_string()),
        Some(i) => (&trimmed[..i], crate::hashline::js_trim(&trimmed[i + 1..]).to_lowercase()),
    };
    if !columns.iter().any(|c| c == column) {
        return Err(ToolError::new(format!("SQLite order column '{column}' not found in table schema")));
    }
    if direction != "asc" && direction != "desc" {
        return Err(ToolError::new(format!("SQLite order direction must be 'asc' or 'desc'; got '{direction}'")));
    }
    Ok(format!(" ORDER BY {} {}", quote_ident(column), direction.to_uppercase()))
}
