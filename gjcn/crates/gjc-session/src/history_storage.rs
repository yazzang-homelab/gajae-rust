//! 입력 기록 저장소(원본 `session/history-storage.ts`의 `HistoryStorage`): `<data>/history.db`에 보낸 입력을 쌓고
//! 최근 목록·검색을 돌려준다. 입력창의 위/아래 기록(프로젝트 폴더별 최근 100개)과 Ctrl+R 기록 검색이 쓴다.
//!
//! 표·색인·FTS5 가상 표·삽입 트리거는 원본과 같은 SQL이다(원본이 만든 파일을 그대로 쓰고, 이 빌드가 만든 파일도 원본이 쓴다).
//! 쓰기와 FTS5 질의는 `agent.db`처럼 `sqlite3` CLI로 한다(이 저장소는 SQLite 바인딩을 들이지 않는다).
//!
//! 원본과 다른 점(이유): 원본은 삽입을 100ms 모아 한 트랜잭션으로 쓴다(`AsyncDrain`). 여기서는 보낼 때 바로 한 줄을 쓴다
//! (CLI 한 번에 몇 ms라 모을 까닭이 없고, 곧바로 끝나는 프로세스에서도 기록이 남는다).

use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// 원본 `SQLITE_NOW_EPOCH`.
const SQLITE_NOW_EPOCH: &str = "CAST(strftime('%s','now') AS INTEGER)";
/// 원본 `HISTORY_SUFFIXES`: 데이터베이스와 WAL 곁 파일.
const HISTORY_SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: i64,
    pub prompt: String,
    pub created_at: i64,
    pub cwd: Option<String>,
}

/// 열린 기록 저장소. 복제해도 같은 파일·같은 마지막 입력 캐시를 본다.
#[derive(Clone)]
pub struct HistoryStorage {
    path: PathBuf,
    /// 원본 `#lastPromptCache`: 바로 앞 입력과 같은 입력은 다시 쓰지 않는다.
    last_prompt: Arc<Mutex<Option<String>>>,
}

fn quote_text(s: &str) -> String {
    // 어떤 글이든(따옴표·줄바꿈·제어 문자) 안전하게 넘기도록 UTF-8 바이트를 16진 BLOB으로 적고 TEXT로 바꾼다.
    let hex: String = s.bytes().map(|b| format!("{b:02X}")).collect();
    format!("CAST(X'{hex}' AS TEXT)")
}

fn quote_opt(s: Option<&str>) -> String {
    s.map_or_else(|| "NULL".to_string(), quote_text)
}

/// 원본 `escapeLikePattern`: LIKE의 `\`·`%`·`_`를 `\`로 막는다.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// 원본 `#tokenize`: 소문자로 바꾸고 글자·숫자가 아닌 곳에서 자른다(FTS5 `unicode61` 토크나이저와 같은 단위).
pub fn tokenize(query: &str) -> Vec<String> {
    query.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

/// 원본 `#normalizeLimit`: 0~1000.
fn normalize_limit(limit: usize) -> usize {
    limit.min(1000)
}

fn leaf(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// 원본 `assertRegularHistoryLeaf`: 있으면 심볼릭 링크가 아닌 보통 파일이어야 한다.
fn assert_regular_leaves(db: &Path) -> Result<(), String> {
    for suffix in HISTORY_SUFFIXES {
        match std::fs::symlink_metadata(leaf(db, suffix)) {
            Ok(m) if !m.file_type().is_file() => return Err("history database path is not a regular file".into()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// 원본 `tightenHistoryDirectory`: 폴더가 없으면 0700으로 만들고, 그룹·남에게 열려 있으면(끈끈이 폴더 제외) 0700으로 좁힌다.
fn tighten_directory(dir: &Path) -> Result<(), String> {
    let read = |dir: &Path| -> Result<Option<std::fs::Metadata>, String> {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => Err("history database directory is not a real directory".into()),
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    };
    let existing = match read(dir)? {
        Some(m) => m,
        None => {
            if let Err(e) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e.to_string());
            }
            read(dir)?.ok_or("history database directory is not a real directory")?
        }
    };
    let mode = existing.mode();
    if mode & 0o077 == 0 || mode & 0o1000 != 0 {
        return Ok(());
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    match read(dir)? {
        Some(m) if m.mode() & 0o077 == 0 => Ok(()),
        _ => Err("history database directory could not be tightened to mode 0700".into()),
    }
}

/// 원본 `restrictHistoryFiles`: 있는 곁 파일을 0600으로 좁힌다.
fn restrict_files(db: &Path) -> Result<(), String> {
    for suffix in HISTORY_SUFFIXES {
        let path = leaf(db, suffix);
        let Ok(m) = std::fs::symlink_metadata(&path) else { continue };
        if !m.file_type().is_file() {
            return Err("history database path is not a regular file".into());
        }
        if m.mode() & 0o077 != 0 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

impl HistoryStorage {
    /// 원본 `HistoryStorage.#openNew`: 폴더·파일 권한을 확인하고 표를 만든다(없으면). 예전 `unixepoch(` 기본값 스키마는 옮기고,
    /// FTS 표를 새로 만들었으면 색인을 다시 짓는다.
    pub fn open(path: &Path) -> Result<Self, String> {
        assert_regular_leaves(path)?;
        if let Some(dir) = path.parent() {
            tighten_directory(dir)?;
        }
        assert_regular_leaves(path)?;
        let storage = Self { path: path.to_path_buf(), last_prompt: Arc::new(Mutex::new(None)) };
        let has_fts = !storage.query("SELECT 1 AS x FROM sqlite_master WHERE type='table' AND name='history_fts';")?.is_empty();
        storage.exec(&format!(
            "PRAGMA journal_mode=WAL;\nPRAGMA synchronous=NORMAL;\n\
             CREATE TABLE IF NOT EXISTS history (\n\tid INTEGER PRIMARY KEY AUTOINCREMENT,\n\tprompt TEXT NOT NULL,\n\tcreated_at INTEGER NOT NULL DEFAULT ({SQLITE_NOW_EPOCH}),\n\tcwd TEXT\n);\n\
             CREATE INDEX IF NOT EXISTS idx_history_created_at ON history(created_at DESC);\n\
             CREATE INDEX IF NOT EXISTS idx_history_cwd_created_at ON history(cwd, created_at DESC);\n\
             CREATE VIRTUAL TABLE IF NOT EXISTS history_fts USING fts5(prompt, content='history', content_rowid='id');\n\
             CREATE TRIGGER IF NOT EXISTS history_ai AFTER INSERT ON history BEGIN\n\tINSERT INTO history_fts(rowid, prompt) VALUES (new.id, new.prompt);\n\tEND;"
        ))?;
        let schema = storage.query("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'history';")?;
        if schema.first().and_then(|r| r.get("sql")).and_then(Value::as_str).is_some_and(|s| s.contains("unixepoch(")) {
            storage.migrate_schema()?;
        }
        if !has_fts {
            // 원본: 실패해도 경고만 남기고 연다.
            let _ = storage.exec("INSERT INTO history_fts(history_fts) VALUES('rebuild');");
        }
        let last = storage.query("SELECT prompt FROM history ORDER BY id DESC LIMIT 1;")?;
        *storage.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = last.first().and_then(|r| r.get("prompt")).and_then(Value::as_str).map(str::to_string);
        restrict_files(path)?;
        Ok(storage)
    }

    /// 원본 `#migrateHistorySchema`: `unixepoch(` 기본값 스키마를 `strftime` 기본값으로 옮긴다.
    fn migrate_schema(&self) -> Result<(), String> {
        self.exec(&format!(
            "BEGIN IMMEDIATE;\n\
             ALTER TABLE history RENAME TO history_legacy;\n\
             DROP INDEX IF EXISTS idx_history_created_at;\n\
             DROP TRIGGER IF EXISTS history_ai;\n\
             DROP TABLE IF EXISTS history_fts;\n\
             CREATE TABLE history (\n\tid INTEGER PRIMARY KEY AUTOINCREMENT,\n\tprompt TEXT NOT NULL,\n\tcreated_at INTEGER NOT NULL DEFAULT ({SQLITE_NOW_EPOCH}),\n\tcwd TEXT\n);\n\
             CREATE INDEX IF NOT EXISTS idx_history_created_at ON history(created_at DESC);\n\
             CREATE INDEX IF NOT EXISTS idx_history_cwd_created_at ON history(cwd, created_at DESC);\n\
             INSERT INTO history (id, prompt, created_at, cwd)\nSELECT id, prompt, created_at, cwd\nFROM history_legacy;\n\
             DROP TABLE history_legacy;\n\
             CREATE VIRTUAL TABLE history_fts USING fts5(prompt, content='history', content_rowid='id');\n\
             CREATE TRIGGER history_ai AFTER INSERT ON history BEGIN\n\tINSERT INTO history_fts(rowid, prompt) VALUES (new.id, new.prompt);\nEND;\n\
             INSERT INTO history_fts(history_fts) VALUES('rebuild');\n\
             COMMIT;"
        ))
    }

    fn run(&self, json: bool, sql: &str) -> Result<String, String> {
        use std::io::Write;
        let mut cmd = Command::new("sqlite3");
        cmd.arg("-batch").arg("-bail");
        if json {
            cmd.arg("-json");
        }
        cmd.arg(&self.path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("history.db에 sqlite3 실행 파일이 필요하다: {e}"))?;
        let script = format!(".timeout 5000\n{sql}\n");
        child.stdin.take().ok_or("sqlite3 stdin")?.write_all(script.as_bytes()).map_err(|e| format!("sqlite3 입력: {e}"))?;
        let out = child.wait_with_output().map_err(|e| format!("sqlite3 실행: {e}"))?;
        if !out.status.success() {
            return Err(format!("sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn exec(&self, sql: &str) -> Result<(), String> {
        self.run(false, sql).map(|_| ())
    }

    fn query(&self, sql: &str) -> Result<Vec<Value>, String> {
        let out = self.run(true, sql)?;
        if out.trim().is_empty() {
            return Ok(Vec::new());
        }
        match serde_json::from_str::<Value>(out.trim()).map_err(|e| format!("sqlite3 json: {e}"))? {
            Value::Array(a) => Ok(a),
            _ => Err("sqlite3 json: 배열이 아니다".into()),
        }
    }

    fn rows(&self, sql: &str) -> Result<Vec<HistoryEntry>, String> {
        Ok(self
            .query(sql)?
            .iter()
            .filter_map(|r| {
                Some(HistoryEntry {
                    id: r.get("id")?.as_i64()?,
                    prompt: r.get("prompt")?.as_str()?.to_string(),
                    created_at: r.get("created_at").and_then(Value::as_i64).unwrap_or(0),
                    cwd: r.get("cwd").and_then(Value::as_str).map(str::to_string),
                })
            })
            .collect())
    }

    /// 원본 `add`: 앞뒤 공백을 떼고, 비었거나 바로 앞 입력과 같으면 쓰지 않는다.
    pub fn add(&self, prompt: &str, cwd: Option<&str>) -> Result<(), String> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        {
            let mut last = self.last_prompt.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(trimmed) {
                return Ok(());
            }
            *last = Some(trimmed.to_string());
        }
        self.exec(&format!("INSERT INTO history (prompt, cwd) VALUES ({}, {});", quote_text(trimmed), quote_opt(cwd)))
    }

    /// 원본 `getRecent`: 최근 것부터(`created_at`, 같으면 id 내림차순). `cwd`가 있으면 그 폴더의 입력만.
    pub fn get_recent(&self, limit: usize, cwd: Option<&str>) -> Vec<HistoryEntry> {
        let limit = normalize_limit(limit);
        if limit == 0 {
            return Vec::new();
        }
        let filter = cwd.map_or(String::new(), |c| format!(" WHERE cwd = {}", quote_text(c)));
        self.rows(&format!("SELECT id, prompt, created_at, cwd FROM history{filter} ORDER BY created_at DESC, id DESC LIMIT {limit};")).unwrap_or_default()
    }

    /// 원본 `search`: 낱말마다 앞부분 일치하는 FTS5 질의(모두 들어 있어야 한다)를 먼저 하고, 모자라면 낱말별 부분 문자열 LIKE로
    /// 채운다(앞부분 일치가 못 잡는 낱말 중간 일치). 둘 다 최근 것부터이고 겹치는 줄은 한 번만 낸다.
    pub fn search(&self, query: &str, limit: usize, cwd: Option<&str>) -> Vec<HistoryEntry> {
        let limit = normalize_limit(limit);
        if limit == 0 {
            return Vec::new();
        }
        let tokens = tokenize(query);
        if tokens.is_empty() {
            return Vec::new();
        }
        let fts_query = tokens.iter().map(|t| format!("\"{}\"*", t.replace('"', "\"\""))).collect::<Vec<_>>().join(" ");
        let cwd_clause = cwd.map_or(String::new(), |c| format!(" AND h.cwd = {}", quote_text(c)));
        let fts_rows = self
            .rows(&format!(
                "SELECT h.id, h.prompt, h.created_at, h.cwd FROM history_fts f JOIN history h ON h.id = f.rowid WHERE history_fts MATCH {}{cwd_clause} ORDER BY h.created_at DESC, h.id DESC LIMIT {limit};",
                quote_text(&fts_query)
            ))
            .unwrap_or_default();
        if fts_rows.len() >= limit {
            return fts_rows;
        }
        let where_clause = tokens.iter().map(|t| format!("prompt LIKE {} ESCAPE '\\' COLLATE NOCASE", quote_text(&format!("%{}%", escape_like(t))))).collect::<Vec<_>>().join(" AND ");
        let cwd_clause = cwd.map_or(String::new(), |c| format!(" AND cwd = {}", quote_text(c)));
        let sub_rows = self.rows(&format!("SELECT id, prompt, created_at, cwd FROM history WHERE {where_clause}{cwd_clause} ORDER BY created_at DESC, id DESC LIMIT {limit};")).unwrap_or_default();
        if fts_rows.is_empty() {
            return sub_rows;
        }
        let mut seen = std::collections::HashSet::new();
        let mut merged = Vec::new();
        for row in fts_rows {
            if seen.insert(row.id) {
                merged.push(row);
            }
        }
        for row in sub_rows {
            if merged.len() >= limit {
                break;
            }
            if seen.insert(row.id) {
                merged.push(row);
            }
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite_ok() -> bool {
        Command::new("sqlite3").arg("--version").output().is_ok()
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gjcn-history-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("data").join("history.db")
    }

    #[test]
    fn 낱말은_글자_숫자가_아닌_곳에서_자르고_소문자로_바꾼다() {
        assert_eq!(tokenize("Git-Commit  메시지_고침!"), ["git", "commit", "메시지", "고침"]);
        assert!(tokenize(" -- ").is_empty());
        assert_eq!(escape_like(r"50%_a\b"), r"50\%\_a\\b");
    }

    #[test]
    fn 쓰고_최근목록과_검색이_원본_규칙대로_돈다() {
        assert!(sqlite_ok(), "history.db에는 sqlite3 CLI가 필요하다");
        let db = temp_db("basic");
        let h = HistoryStorage::open(&db).unwrap();
        let dir_mode = std::fs::metadata(db.parent().unwrap()).unwrap().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        h.add("  git commit -m 'it''s'  ", Some("/w")).unwrap();
        h.add("git commit -m 'it''s'", Some("/w")).unwrap(); // 바로 앞과 같아 건너뛴다
        h.add("다른 폴더 입력", Some("/other")).unwrap();
        h.add("submit the\nmultiline", Some("/w")).unwrap();
        h.add("   ", Some("/w")).unwrap();
        let recent: Vec<String> = h.get_recent(10, Some("/w")).into_iter().map(|e| e.prompt).collect();
        assert_eq!(recent, ["submit the\nmultiline", "git commit -m 'it''s'"]);
        assert_eq!(h.get_recent(10, None).len(), 3);
        // 앞부분 일치(FTS5)와 낱말 중간 일치(LIKE).
        let hits: Vec<String> = h.search("com", 10, Some("/w")).into_iter().map(|e| e.prompt).collect();
        assert_eq!(hits, ["git commit -m 'it''s'"]);
        let hits: Vec<String> = h.search("mit", 10, None).into_iter().map(|e| e.prompt).collect();
        assert_eq!(hits, ["submit the\nmultiline", "git commit -m 'it''s'"]);
        // FTS 결과가 앞이고, 모자란 몫을 LIKE 결과로 채운다(겹침은 한 번).
        let hits: Vec<String> = h.search("git", 10, None).into_iter().map(|e| e.prompt).collect();
        assert_eq!(hits, ["git commit -m 'it''s'"]);
        assert_eq!(h.search("폴더", 10, None).len(), 1);
        assert!(h.search("폴더", 10, Some("/w")).is_empty());
        // 다시 열면 마지막 입력 캐시가 파일에서 온다.
        let again = HistoryStorage::open(&db).unwrap();
        again.add("submit the\nmultiline", Some("/w")).unwrap();
        assert_eq!(again.get_recent(10, None).len(), 3);
        let file_mode = std::fs::metadata(&db).unwrap().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let _ = std::fs::remove_dir_all(db.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn 심볼릭_링크_파일은_거절한다() {
        assert!(sqlite_ok());
        let db = temp_db("symlink");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/tmp/nowhere-history", &db).unwrap();
        assert_eq!(HistoryStorage::open(&db).err().as_deref(), Some("history database path is not a regular file"));
        let _ = std::fs::remove_dir_all(db.parent().unwrap().parent().unwrap());
    }
}
