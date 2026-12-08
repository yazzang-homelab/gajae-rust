//! 통계 DB(`stats.db`) 쓰기·동기화. 원본 `packages/stats/src/db.ts`(스키마·백필·삽입)와 `aggregator.ts`(`syncAllSessions`).
//!
//! 작업공간에 SQLite 라이브러리가 없어 `gjc-session/src/auth_store.rs`처럼 **시스템 `sqlite3` 실행 파일**에 SQL을 stdin으로 넘긴다.
//! 원본은 파일마다 한 트랜잭션(`insertMessageStats`·`insertUserMessageStats`·`updateUserMessageLinks`·`setFileOffset`)으로 쓰므로
//! 여기서도 파일마다 한 스크립트로 묶는다. 원본은 워커 풀로 파싱하지만 결과 행은 같다(파일 완료 순서만 다르다).

use super::stats_parse::{self, MessageStats, ParseResult};
use gjc_session::auth_store::q;
use serde_json::{Number, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BACKFILL_COMPLETE: &str = "complete";
const BACKFILL_PENDING: &str = "pending";
/// 원본 백필 열쇠 다섯(`initDb` 호출 순서).
const BACKFILL_KEYS: [&str; 5] = ["agent_role_attribution_v1", "user_messages_v5", "user_message_links_v1", "premium_requests_priority_v1", "folder_attribution_v1"];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS messages (
	id INTEGER PRIMARY KEY AUTOINCREMENT,
	session_file TEXT NOT NULL,
	entry_id TEXT NOT NULL,
	agent TEXT NOT NULL DEFAULT 'unknown',
	folder TEXT NOT NULL,
	model TEXT NOT NULL,
	provider TEXT NOT NULL,
	api TEXT NOT NULL,
	timestamp INTEGER NOT NULL,
	duration INTEGER,
	ttft INTEGER,
	stop_reason TEXT NOT NULL,
	error_message TEXT,
	input_tokens INTEGER NOT NULL,
	output_tokens INTEGER NOT NULL,
	cache_read_tokens INTEGER NOT NULL,
	cache_write_tokens INTEGER NOT NULL,
	total_tokens INTEGER NOT NULL,
	premium_requests REAL NOT NULL,
	cost_input REAL NOT NULL,
	cost_output REAL NOT NULL,
	cost_cache_read REAL NOT NULL,
	cost_cache_write REAL NOT NULL,
	cost_total REAL NOT NULL,
	UNIQUE(session_file, entry_id)
);
CREATE INDEX IF NOT EXISTS idx_messages_timestamp ON messages(timestamp);
CREATE INDEX IF NOT EXISTS idx_messages_model ON messages(model);
CREATE INDEX IF NOT EXISTS idx_messages_folder ON messages(folder);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_file);
CREATE INDEX IF NOT EXISTS idx_messages_timestamp_model_provider ON messages(timestamp, model, provider);
CREATE INDEX IF NOT EXISTS idx_messages_timestamp_folder ON messages(timestamp, folder);
CREATE INDEX IF NOT EXISTS idx_messages_stop_reason_timestamp ON messages(stop_reason, timestamp);
CREATE TABLE IF NOT EXISTS file_offsets (
	session_file TEXT PRIMARY KEY,
	offset INTEGER NOT NULL,
	last_modified INTEGER NOT NULL
);
";

/// 두 곳(첫 생성·낡은 표 재생성)에서 쓰는 `user_messages` 정의.
const USER_MESSAGES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS user_messages (
	id INTEGER PRIMARY KEY AUTOINCREMENT,
	session_file TEXT NOT NULL,
	entry_id TEXT NOT NULL,
	folder TEXT NOT NULL,
	timestamp INTEGER NOT NULL,
	model TEXT,
	provider TEXT,
	chars INTEGER NOT NULL,
	words INTEGER NOT NULL,
	yelling INTEGER NOT NULL,
	profanity INTEGER NOT NULL,
	anguish INTEGER NOT NULL,
	negation INTEGER NOT NULL DEFAULT 0,
	repetition INTEGER NOT NULL DEFAULT 0,
	blame INTEGER NOT NULL DEFAULT 0,
	UNIQUE(session_file, entry_id)
);
CREATE INDEX IF NOT EXISTS idx_user_messages_timestamp ON user_messages(timestamp);
CREATE INDEX IF NOT EXISTS idx_user_messages_timestamp_model ON user_messages(timestamp, model, provider);
CREATE TABLE IF NOT EXISTS meta (
	key TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
";

/// How long `gjc stats` waits for another process's write before giving up
/// (upstream `packages/stats/src/db.ts` `STATS_DB_BUSY_TIMEOUT_MS`).
pub const STATS_DB_BUSY_TIMEOUT_MS: u64 = 5_000;

pub struct StatsDb {
    path: PathBuf,
}

/// SQL 숫자 글자(`serde_json::Number`는 유효한 SQL 숫자 표기로 적힌다).
fn num(n: &Number) -> String {
    n.to_string()
}

fn num_opt(n: Option<&Number>) -> String {
    n.map_or_else(|| "NULL".to_string(), num)
}

/// 원본 `ModelCost`(1M 토큰당 달러).
type ModelCost = [f64; 4];

fn has_billable(c: &ModelCost) -> bool {
    c.iter().any(|v| *v != 0.0)
}

fn bundled_cost(provider: &str, model: &str) -> Option<ModelCost> {
    if gjc_session::catalog::is_retired(provider, model) {
        return None;
    }
    let (_, raw) = gjc_session::catalog::bundled_raw(provider).into_iter().find(|(id, _)| *id == model)?;
    let cost = raw.get("cost")?;
    let f = |k: &str| cost.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    Some([f("input"), f("output"), f("cacheRead"), f("cacheWrite")])
}

/// 원본 `getCatalogCost`: 청구 가능한 항목만. `openai-codex`는 `openai`로 한 번 더 찾는다.
fn catalog_cost(cache: &mut HashMap<(String, String), Option<ModelCost>>, provider: &str, model: &str) -> Option<ModelCost> {
    let key = (provider.to_string(), model.to_string());
    if let Some(v) = cache.get(&key) {
        return *v;
    }
    let mut found = bundled_cost(provider, model).filter(has_billable);
    if found.is_none() && provider == "openai-codex" {
        found = bundled_cost("openai", model).filter(has_billable);
    }
    cache.insert(key, found);
    found
}

/// 원본 `calculateCatalogCost`: `[input, output, cacheRead, cacheWrite]`.
fn catalog_amounts(cache: &mut HashMap<(String, String), Option<ModelCost>>, provider: &str, model: &str, tokens: [f64; 4]) -> Option<[f64; 4]> {
    let cost = catalog_cost(cache, provider, model)?;
    let mut out = [0.0; 4];
    for i in 0..4 {
        out[i] = (cost[i] / 1_000_000.0) * tokens[i];
    }
    Some(out)
}

/// 원본 `resolveStoredCost`: `(input, output, cacheRead, cacheWrite, total)`.
fn resolve_stored_cost(cache: &mut HashMap<(String, String), Option<ModelCost>>, s: &MessageStats) -> [f64; 5] {
    const KEYS: [&str; 5] = ["input", "output", "cacheRead", "cacheWrite", "total"];
    let recorded = s.cost.as_object();
    let at = |k: &str| recorded.and_then(|o| o.get(k));
    let finite = |k: &str| at(k).and_then(Value::as_f64).filter(|f| f.is_finite());
    // 다섯 값이 모두 숫자 0인 완전한 0 비용은 카탈로그 가격을 요청한 것이고, 일부만 있는 payload는 유효한 기록값을 0까지 보존한다.
    let all_zero = KEYS.iter().all(|k| matches!(at(k), Some(Value::Number(n)) if n.as_f64() == Some(0.0)));
    let f = |n: &Number| n.as_f64().unwrap_or(0.0);
    let catalog = catalog_amounts(cache, &s.provider, &s.model, [f(&s.input), f(&s.output), f(&s.cache_read), f(&s.cache_write)]);
    let component = |i: usize| -> f64 {
        if !all_zero && let Some(v) = finite(KEYS[i]) {
            return v;
        }
        catalog.map(|c| c[i]).filter(|v| v.is_finite()).unwrap_or(0.0)
    };
    let (input, output, cache_read, cache_write) = (component(0), component(1), component(2), component(3));
    let sum = input + output + cache_read + cache_write;
    let total = if !all_zero && let Some(t) = finite("total") { t } else if sum.is_finite() { sum } else { 0.0 };
    [input, output, cache_read, cache_write, total]
}

/// SQL 실수 글자(JS가 바인딩하는 수와 같게 적는다).
fn real(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 { format!("{v:.1}") } else { format!("{v:?}") }
}

impl StatsDb {
    pub fn new(path: PathBuf) -> StatsDb {
        StatsDb { path }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Session ownership counter totals since `cutoff_ms` (0 for all time); `None` when none were recorded.
    pub fn session_ownership_stats(&self, cutoff_ms: i64) -> Option<gjc_session::ownership_stats::SessionOwnershipStats> {
        gjc_session::ownership_stats::read_session_ownership_stats(&self.path, cutoff_ms)
    }

    fn sqlite_python(&self, json: bool, sql: &str) -> Result<String, String> {
        const SCRIPT: &str = r#"
import json, sqlite3, sys
db_path, want_json, timeout_ms = sys.argv[1], sys.argv[2] == "1", int(sys.argv[3])
sql = sys.stdin.read()
conn = sqlite3.connect(db_path, timeout=max(0.001, timeout_ms / 1000.0), isolation_level=None)
try:
    conn.execute(f"PRAGMA busy_timeout = {timeout_ms}")
    if not want_json:
        conn.executescript(sql)
    else:
        conn.row_factory = sqlite3.Row
        cur = conn.cursor()
        rows = None
        buf = ""
        for line in sql.splitlines(True):
            buf += line
            if sqlite3.complete_statement(buf):
                stmt = buf.strip()
                buf = ""
                if stmt:
                    cur.execute(stmt)
                    if cur.description is not None:
                        rows = [dict(r) for r in cur.fetchall()]
        if buf.strip():
            cur.execute(buf.strip())
            if cur.description is not None:
                rows = [dict(r) for r in cur.fetchall()]
        if rows:
            sys.stdout.write(json.dumps(rows))
finally:
    conn.close()
"#;
        let mut cmd = Command::new("python3");
        cmd.arg("-c")
            .arg(SCRIPT)
            .arg(&self.path)
            .arg(if json { "1" } else { "0" })
            .arg(STATS_DB_BUSY_TIMEOUT_MS.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("stats.db sqlite3(python3) 실행 실패: {e}"))?;
        child.stdin.take().ok_or("python3 stdin")?.write_all(sql.as_bytes()).map_err(|e| format!("python3 입력: {e}"))?;
        let out = child.wait_with_output().map_err(|e| format!("python3 실행: {e}"))?;
        if !out.status.success() {
            return Err(format!("sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn sqlite(&self, json: bool, sql: &str) -> Result<String, String> {
        let mut cmd = Command::new("sqlite3");
        cmd.arg("-batch").arg("-bail");
        if json {
            cmd.arg("-json");
        }
        cmd.arg(&self.path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.sqlite_python(json, sql),
            Err(e) => return Err(format!("stats.db에는 sqlite3 실행 파일이 필요하다: {e}")),
        };
        // Other gjc processes write here when they exit (session ownership counters); wait for them
        // rather than fail with "database is locked".
        let script = format!(".timeout {STATS_DB_BUSY_TIMEOUT_MS}\nPRAGMA busy_timeout = {STATS_DB_BUSY_TIMEOUT_MS};\n{sql}\n");
        child.stdin.take().ok_or("sqlite3 stdin")?.write_all(script.as_bytes()).map_err(|e| format!("sqlite3 입력: {e}"))?;
        let out = child.wait_with_output().map_err(|e| format!("sqlite3 실행: {e}"))?;
        if !out.status.success() {
            return Err(format!("sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn exec(&self, sql: &str) -> Result<(), String> {
        self.sqlite(false, sql).map(|_| ())
    }

    pub fn query(&self, sql: &str) -> Result<Vec<Value>, String> {
        let out = self.sqlite(true, sql)?;
        if out.trim().is_empty() {
            return Ok(Vec::new());
        }
        match serde_json::from_str::<Value>(out.trim()).map_err(|e| format!("sqlite3 json: {e}"))? {
            Value::Array(a) => Ok(a),
            _ => Err("sqlite3 json: 배열이 아니다".into()),
        }
    }

    fn columns(&self, table: &str) -> Result<Vec<String>, String> {
        Ok(self.query(&format!("PRAGMA table_info({table})"))?.iter().filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string)).collect())
    }

    /// 원본 `initDb`: 표·색인 만들기, 낡은 열 보강, `user_messages` 낡은 정의 교체, 백필 표시, 카탈로그 비용 채우기.
    pub fn init(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        self.exec(&format!("PRAGMA journal_mode = WAL;\n{SCHEMA}{USER_MESSAGES_SCHEMA}"))?;
        let message_columns = self.columns("messages")?;
        let mut alter = String::new();
        for (col, ddl) in [
            ("premium_requests", "premium_requests REAL NOT NULL DEFAULT 0"),
            ("agent", "agent TEXT NOT NULL DEFAULT 'unknown'"),
            // 프롬프트 접두 텔레메트리(#5946): 이전 세션 행은 NULL로 남아 귀속에서 빠진다.
            ("prefix_change", "prefix_change TEXT"),
            ("prefix_diverged_role", "prefix_diverged_role TEXT"),
        ] {
            if !message_columns.iter().any(|c| c == col) {
                alter.push_str(&format!("ALTER TABLE messages ADD COLUMN {ddl};\n"));
            }
        }
        alter.push_str("CREATE INDEX IF NOT EXISTS idx_messages_agent ON messages(agent);\nUPDATE messages SET premium_requests = 0 WHERE premium_requests IS NULL;\n");
        self.exec(&alter)?;
        // 위의 `CREATE TABLE IF NOT EXISTS user_messages`가 새 정의를 이미 만들었으므로 낡은 열 검사는 만들기 전 표가 아니라 지금 표를 본다.
        // (원본은 만들기 전에 이미 있던 표의 열을 본다. 새 표는 항상 새 열을 가지므로 판정이 같다.)
        let user_columns = self.columns("user_messages")?;
        let stale = user_columns.iter().any(|c| matches!(c.as_str(), "caps_words" | "drama_runs" | "yelling_sentences"));
        let has_v4 = user_columns.iter().any(|c| c == "negation");
        if stale || (!user_columns.is_empty() && !has_v4) {
            self.exec(&format!("DROP TABLE user_messages;\n{USER_MESSAGES_SCHEMA}"))?;
        }
        self.backfill_marks()?;
        self.backfill_catalog_costs()
    }

    /// 원본 `backfill*` 다섯: 값이 `complete`·`pending`이 아니면 `file_offsets`(와 `user_messages`)를 비우고 `pending`으로 적는다.
    fn backfill_marks(&self) -> Result<(), String> {
        let rows = self.query("SELECT key, value FROM meta")?;
        let current = |key: &str| rows.iter().find(|r| r.get("key").and_then(Value::as_str) == Some(key)).and_then(|r| r.get("value")).and_then(Value::as_str).map(str::to_string);
        let mut sql = String::new();
        for key in BACKFILL_KEYS {
            let value = current(key);
            if matches!(value.as_deref(), Some(BACKFILL_COMPLETE | BACKFILL_PENDING)) {
                continue;
            }
            if key == "user_messages_v5" {
                sql.push_str("DELETE FROM user_messages;\n");
            }
            sql.push_str(&format!("DELETE FROM file_offsets;\nINSERT OR REPLACE INTO meta (key, value) VALUES ({}, {});\n", q(key), q(BACKFILL_PENDING)));
        }
        if sql.is_empty() { Ok(()) } else { self.exec(&sql) }
    }

    /// 원본 `backfillMissingCatalogCosts`.
    fn backfill_catalog_costs(&self) -> Result<(), String> {
        let rows = self.query(
            "SELECT id, provider, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens FROM messages
			WHERE cost_total = 0 AND total_tokens > 0 AND cost_input = 0 AND cost_output = 0 AND cost_cache_read = 0 AND cost_cache_write = 0",
        )?;
        if rows.is_empty() {
            return Ok(());
        }
        let mut cache = HashMap::new();
        let mut sql = String::from("BEGIN;\n");
        let mut any = false;
        for row in &rows {
            let s = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
            let n = |k: &str| row.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let Some(c) = catalog_amounts(&mut cache, s("provider"), s("model"), [n("input_tokens"), n("output_tokens"), n("cache_read_tokens"), n("cache_write_tokens")]) else { continue };
            let total = c[0] + c[1] + c[2] + c[3];
            if total == 0.0 {
                continue;
            }
            any = true;
            sql.push_str(&format!(
                "UPDATE messages SET cost_input = {}, cost_output = {}, cost_cache_read = {}, cost_cache_write = {}, cost_total = {} WHERE id = {};\n",
                real(c[0]),
                real(c[1]),
                real(c[2]),
                real(c[3]),
                real(total),
                n("id") as i64
            ));
        }
        sql.push_str("COMMIT;");
        if any { self.exec(&sql) } else { Ok(()) }
    }

    /// 저장된 파일 위치(`getFileOffset` 전부): 파일 → (offset, lastModified).
    pub fn file_offsets(&self) -> Result<HashMap<String, (usize, f64)>, String> {
        let rows = self.query("SELECT session_file, offset, last_modified FROM file_offsets")?;
        Ok(rows
            .iter()
            .filter_map(|r| Some((r.get("session_file")?.as_str()?.to_string(), (r.get("offset")?.as_u64()? as usize, r.get("last_modified")?.as_f64()?))))
            .collect())
    }

    pub fn message_count(&self) -> Result<i64, String> {
        Ok(self.query("SELECT COUNT(*) as count FROM messages")?.first().and_then(|r| r.get("count")).and_then(Value::as_i64).unwrap_or(0))
    }

    /// 파일 하나의 파싱 결과를 한 트랜잭션으로 반영한다(원본 `applyParseResult`). 돌려주는 값은 원본과 같이 `stats + userStats` 개수.
    pub fn apply(&self, session_file: &str, last_modified: f64, result: &ParseResult) -> Result<usize, String> {
        let mut sql = String::from("BEGIN;\n");
        let mut cache = HashMap::new();
        for s in &result.stats {
            let cost = resolve_stored_cost(&mut cache, s);
            let error = s.error_message.as_deref().map(crate::export_redact::redact_crash_secrets);
            sql.push_str(&format!(
                "INSERT INTO messages (session_file, entry_id, agent, folder, model, provider, api, timestamp, duration, ttft, stop_reason, error_message,
	input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens, premium_requests,
	cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, prefix_change, prefix_diverged_role)
VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {})
ON CONFLICT(session_file, entry_id) DO UPDATE SET agent = excluded.agent, folder = excluded.folder, premium_requests = MAX(messages.premium_requests, excluded.premium_requests)
WHERE messages.agent <> excluded.agent OR messages.folder <> excluded.folder OR messages.premium_requests < excluded.premium_requests;\n",
                q(&s.session_file),
                q(&s.entry_id),
                q(s.agent),
                q(&s.folder),
                q(&s.model),
                q(&s.provider),
                q(&s.api),
                num(&s.timestamp),
                num_opt(s.duration.as_ref()),
                num_opt(s.ttft.as_ref()),
                q(&s.stop_reason),
                error.as_deref().map_or_else(|| "NULL".to_string(), q),
                num(&s.input),
                num(&s.output),
                num(&s.cache_read),
                num(&s.cache_write),
                num(&s.total_tokens),
                num(&s.premium_requests),
                real(cost[0]),
                real(cost[1]),
                real(cost[2]),
                real(cost[3]),
                real(cost[4]),
                s.prefix_change.map_or_else(|| "NULL".to_string(), q),
                s.prefix_role.as_deref().map_or_else(|| "NULL".to_string(), q)
            ));
        }
        for u in &result.user_stats {
            let m = &u.metrics;
            sql.push_str(&format!(
                "INSERT OR IGNORE INTO user_messages (session_file, entry_id, folder, timestamp, model, provider, chars, words, yelling, profanity, anguish, negation, repetition, blame)
VALUES ({}, {}, {}, {}, NULL, NULL, {}, {}, {}, {}, {}, {}, {}, {});\n",
                q(&u.session_file),
                q(&u.entry_id),
                q(&u.folder),
                u.timestamp,
                m.chars,
                m.words,
                m.yelling,
                m.profanity,
                m.anguish,
                m.negation,
                m.repetition,
                m.blame
            ));
        }
        for l in &result.user_links {
            sql.push_str(&format!(
                "UPDATE user_messages SET model = {}, provider = {} WHERE session_file = {} AND entry_id = {} AND model IS NULL;\n",
                q(&l.model),
                q(&l.provider),
                q(&l.session_file),
                q(&l.entry_id)
            ));
        }
        sql.push_str(&format!("INSERT OR REPLACE INTO file_offsets (session_file, offset, last_modified) VALUES ({}, {}, {});\nCOMMIT;", q(session_file), result.new_offset, real(last_modified)));
        self.exec(&sql)?;
        Ok(result.stats.len() + result.user_stats.len())
    }
}

/// 동기화 진행 알림(원본 `SyncProgress`의 쓰이는 필드).
pub struct SyncProgress<'a> {
    pub current: usize,
    pub total: usize,
    pub session_file: &'a str,
}

/// 원본 `syncAllSessions`: `(processed, files)`.
pub fn sync_all_sessions(db: &StatsDb, sessions_dir: &Path, mut on_progress: impl FnMut(SyncProgress)) -> Result<(usize, usize), String> {
    db.init()?;
    let files = stats_parse::list_all_session_files(sessions_dir);
    if files.is_empty() {
        return Ok((0, 0));
    }
    let offsets = db.file_offsets()?;
    let (mut processed, mut files_processed) = (0usize, 0usize);
    for (i, file) in files.iter().enumerate() {
        let report = |on: &mut dyn FnMut(SyncProgress)| on(SyncProgress { current: i + 1, total: files.len(), session_file: file });
        let Ok(meta) = std::fs::metadata(file) else {
            report(&mut on_progress);
            continue;
        };
        let last_modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1e6);
        let stored = offsets.get(file);
        if stored.is_some_and(|(_, lm)| *lm >= last_modified) {
            report(&mut on_progress);
            continue;
        }
        let from = stored.map_or(0, |(o, _)| *o);
        let result = stats_parse::parse_session_file(sessions_dir, file, from).map_err(|e| format!("{file}: {e}"))?;
        let inserted = db.apply(file, last_modified, &result)?;
        if inserted > 0 {
            processed += inserted;
            files_processed += 1;
        }
        report(&mut on_progress);
    }
    Ok((processed, files_processed))
}
