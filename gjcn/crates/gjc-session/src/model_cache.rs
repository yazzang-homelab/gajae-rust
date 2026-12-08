//! `models.db` 모델 캐시. 원본 `ai/src/model-cache.ts`(스키마 버전 6)와 같은 표·같은 행 형식.
//!
//! 읽기는 `sqlite_ro`(외부 의존 없음), 쓰기는 `auth_store.rs`와 같은 이유로 시스템 `sqlite3` 실행 파일이 맡는다(WAL·잠금은 진짜
//! SQLite가). `sqlite3`가 없으면 쓰기는 조용히 실패한다 — 원본도 캐시 쓰기는 "최선 노력"이다(`model-cache.ts:151`).
//!
//! 원본과 같은 점: 표 정의, `version 2~5 → 6` 이행, 신선도(`0 <= now - updated_at <= ttl`), 디스커버리 User-Agent가 바뀌면 행을 무시,
//! `INSERT OR REPLACE`·`INSERT … ON CONFLICT DO NOTHING`·`UPDATE … WHERE (낙관적 비교)` 세 가지 쓰기.

use crate::auth_store::q;
use crate::model_json::{ModelObj, js_stringify};
use crate::sqlite_ro::{Db, Val};
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

/// 원본 `CACHE_SCHEMA_VERSION`.
pub const CACHE_SCHEMA_VERSION: i64 = 6;

/// 읽어 낸 행(원본 `CacheEntry`). `models`는 파싱한 JSON(낙관적 갱신은 이를 다시 직렬화해 비교한다, `model-cache.ts:updateModelCacheIfUnchanged`).
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub models: Vec<Value>,
    pub fresh: bool,
    pub authoritative: bool,
    pub updated_at: i64,
    /// 병합 때 쓴 정적 카탈로그 조각의 지문. 같으면 캐시 행이 곧 병합 결과다.
    pub static_fingerprint: String,
    pub dynamic_model_ids: Option<Vec<String>>,
    pub dynamic_model_provenance: Option<String>,
    pub discovery_user_agent: Option<String>,
}

/// 쓸 행의 내용(원본 `writeModelCache`의 인자들).
pub struct CacheWrite<'a> {
    pub provider_id: &'a str,
    pub updated_at: i64,
    pub models: &'a [ModelObj],
    pub authoritative: bool,
    pub static_fingerprint: &'a str,
    pub dynamic_model_ids: Option<&'a [String]>,
    pub dynamic_model_provenance: Option<&'a str>,
    pub discovery_user_agent: Option<&'a str>,
}

/// 원본 `readModelCache`. 표·행이 없거나 버전이 다르거나 User-Agent가 맞지 않거나 깨졌으면 `None`.
pub fn read_model_cache(provider_id: &str, ttl_ms: i64, now_ms: i64, db_path: &Path, expected_ua: Option<&str>) -> Option<CacheEntry> {
    let db = Db::open(db_path)?;
    let rows = db.table_rows("model_cache")?;
    // 열 순서는 표를 만든 쪽마다 다르다(원본은 `discovery_user_agent`를 `ALTER`로 끝에 붙여 `models`가 앞선다): 이름으로 찾는다.
    let columns = db.table_columns("model_cache")?;
    let at = |name: &str| columns.iter().position(|c| c == name);
    let row = rows.into_iter().find(|r| r.cols.first().and_then(Val::as_text) == Some(provider_id))?;
    let c = &row.cols;
    let version = c.get(at("version")?)?.as_int()?;
    // 원본은 표를 열 때 2~5를 6으로 올린다(`migrateCacheSchema`). 읽기만 하는 우리는 같은 효과로 받아들인다.
    if !(2..=CACHE_SCHEMA_VERSION).contains(&version) {
        return None;
    }
    let updated_at = c.get(at("updated_at")?)?.as_int()?;
    let authoritative = c.get(at("authoritative")?)?.as_int()? == 1;
    let static_fingerprint = c.get(at("static_fingerprint")?).and_then(Val::as_text).unwrap_or("").to_string();
    let ids = match c.get(at("dynamic_model_ids")?)? {
        Val::Null => None,
        v => Some(serde_json::from_str::<Vec<String>>(v.as_text()?).ok()?),
    };
    let provenance = c.get(at("dynamic_model_provenance")?)?.as_text().map(str::to_string);
    let ua = c.get(at("discovery_user_agent")?)?.as_text().map(str::to_string);
    let models_raw = c.get(at("models")?)?.as_text()?.to_string();
    if let Some(expected) = expected_ua
        && ua.as_deref() != Some(expected)
    {
        return None;
    }
    let models = match serde_json::from_str::<Value>(&models_raw).ok()? {
        Value::Array(a) => a,
        _ => return None,
    };
    let age = now_ms - updated_at;
    Some(CacheEntry { models, fresh: age >= 0 && age <= ttl_ms, authoritative, updated_at, static_fingerprint, dynamic_model_ids: ids, dynamic_model_provenance: provenance, discovery_user_agent: ua })
}

fn initialized() -> &'static Mutex<HashSet<PathBuf>> {
    static SET: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 쓰기·DDL은 프로세스 안에서 한 번에 하나만 보낸다(원본은 같은 프로세스에서 순차로 쓴다;
/// 병렬 새로 고침이 서로의 sqlite3와 WAL 전환·쓰기를 두고 `database is locked`으로 행을 잃는 것을 막는다).
fn write_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

fn sqlite_python(db_path: &Path, json: bool, sql: &str) -> Result<String, String> {
    const PY_SCRIPT: &str = r#"
import json, sqlite3, sys
db_path, want_json = sys.argv[1], sys.argv[2] == "1"
sql = sys.stdin.read()
conn = sqlite3.connect(db_path, timeout=3.0)
try:
    conn.execute("PRAGMA busy_timeout = 3000")
    if want_json:
        cur = conn.execute(sql)
        cols = [d[0] for d in (cur.description or [])]
        print(json.dumps([dict(zip(cols, row)) for row in cur.fetchall()]))
    else:
        marker = "\nSELECT changes();"
        stripped = sql.rstrip()
        if stripped.endswith(marker):
            stmt = stripped[:-len(marker)]
            conn.execute(stmt)
            changes = conn.execute("SELECT changes()").fetchone()[0]
            conn.commit()
            print(changes)
        else:
            conn.executescript(sql)
            conn.commit()
finally:
    conn.close()
"#;
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(PY_SCRIPT)
        .arg(db_path)
        .arg(if json { "1" } else { "0" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("models.db 쓰기에 sqlite3/python3 실행 파일이 필요하다: {e}"))?;
    child.stdin.take().ok_or("python3 stdin")?.write_all(sql.as_bytes()).map_err(|e| format!("python3 입력: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("python3 실행: {e}"))?;
    if !out.status.success() {
        return Err(format!("python3 sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sqlite(db_path: &Path, json: bool, sql: &str) -> Result<String, String> {
    let _guard = write_lock().lock().map_err(|_| "models.db 잠금")?;
    let mut cmd = Command::new("sqlite3");
    cmd.arg("-batch");
    if json {
        cmd.arg("-json");
    }
    cmd.arg(db_path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return sqlite_python(db_path, json, sql),
        Err(e) => return Err(format!("models.db 쓰기에 sqlite3 실행 파일이 필요하다: {e}")),
    };
    let script = format!(".timeout 3000\n{sql}\n");
    child.stdin.take().ok_or("sqlite3 stdin")?.write_all(script.as_bytes()).map_err(|e| format!("sqlite3 입력: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("sqlite3 실행: {e}"))?;
    if !out.status.success() {
        return Err(format!("sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 원본 `getDb`: WAL·busy_timeout, 표 만들기, 모자란 열 보태기, 버전 2~5 → 6. 경로마다 한 번만 한다.
fn ensure_db(db_path: &Path) -> Result<(), String> {
    if initialized().lock().map(|s| s.contains(db_path)).unwrap_or(false) && db_path.exists() {
        return Ok(());
    }
    if let Some(dir) = db_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    sqlite(
        db_path,
        false,
        "PRAGMA journal_mode = WAL;\n\
         CREATE TABLE IF NOT EXISTS model_cache (\n\
         \t\t\tprovider_id TEXT PRIMARY KEY,\n\
         \t\t\tversion INTEGER NOT NULL,\n\
         \t\t\tupdated_at INTEGER NOT NULL,\n\
         \t\t\tauthoritative INTEGER NOT NULL DEFAULT 0,\n\
         \t\t\tstatic_fingerprint TEXT NOT NULL DEFAULT '',\n\
         \t\t\tdynamic_model_ids TEXT,\n\
         \t\t\tdynamic_model_provenance TEXT,\n\
         \t\t\tdiscovery_user_agent TEXT,\n\
         \t\t\tmodels TEXT NOT NULL\n\
         \t\t);",
    )?;
    let info = sqlite(db_path, true, "PRAGMA table_info(model_cache);")?;
    let columns: Vec<String> = serde_json::from_str::<Vec<Value>>(info.trim()).unwrap_or_default().iter().filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string)).collect();
    let mut migrate = String::new();
    for (name, ddl) in [
        ("static_fingerprint", "ALTER TABLE model_cache ADD COLUMN static_fingerprint TEXT NOT NULL DEFAULT ''"),
        ("dynamic_model_ids", "ALTER TABLE model_cache ADD COLUMN dynamic_model_ids TEXT"),
        ("dynamic_model_provenance", "ALTER TABLE model_cache ADD COLUMN dynamic_model_provenance TEXT"),
        ("discovery_user_agent", "ALTER TABLE model_cache ADD COLUMN discovery_user_agent TEXT"),
    ] {
        if !columns.iter().any(|c| c == name) {
            migrate.push_str(ddl);
            migrate.push_str(";\n");
        }
    }
    migrate.push_str(&format!("UPDATE model_cache SET version = {CACHE_SCHEMA_VERSION} WHERE version IN (2, 3, 4, 5);"));
    sqlite(db_path, false, &migrate)?;
    if let Ok(mut s) = initialized().lock() {
        s.insert(db_path.to_path_buf());
    }
    Ok(())
}

fn opt_text(v: Option<&str>) -> String {
    v.map_or_else(|| "NULL".to_string(), q)
}

fn ids_json(ids: Option<&[String]>) -> Option<String> {
    ids.map(|i| js_stringify(&Value::Array(i.iter().map(|s| Value::from(s.as_str())).collect())))
}

fn models_json(models: &[ModelObj]) -> String {
    js_stringify(&Value::Array(models.iter().map(|m| Value::Object(m.clone())).collect()))
}

fn changes(out: &str) -> bool {
    out.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim) == Some("1")
}

/// 원본 `writeModelCache`(`INSERT OR REPLACE`).
pub fn write_model_cache(db_path: &Path, w: &CacheWrite<'_>) {
    if ensure_db(db_path).is_err() {
        return;
    }
    let ids = ids_json(w.dynamic_model_ids);
    let sql = format!(
        "INSERT OR REPLACE INTO model_cache (provider_id, version, updated_at, authoritative, static_fingerprint, dynamic_model_ids, dynamic_model_provenance, discovery_user_agent, models)\n\
         VALUES ({}, {CACHE_SCHEMA_VERSION}, {}, {}, {}, {}, {}, {}, {});",
        q(w.provider_id),
        w.updated_at,
        i32::from(w.authoritative),
        q(w.static_fingerprint),
        opt_text(ids.as_deref()),
        opt_text(w.dynamic_model_provenance),
        opt_text(w.discovery_user_agent),
        q(&models_json(w.models)),
    );
    let _ = sqlite(db_path, false, &sql);
}

/// 원본 `insertModelCacheIfAbsent`. 새 행을 넣었으면 `true`.
pub fn insert_model_cache_if_absent(db_path: &Path, w: &CacheWrite<'_>) -> bool {
    if ensure_db(db_path).is_err() {
        return false;
    }
    let ids = ids_json(w.dynamic_model_ids);
    let sql = format!(
        "INSERT INTO model_cache (provider_id, version, updated_at, authoritative, static_fingerprint, dynamic_model_ids, dynamic_model_provenance, discovery_user_agent, models)\n\
         VALUES ({}, {CACHE_SCHEMA_VERSION}, {}, {}, {}, {}, {}, {}, {})\n\
         ON CONFLICT(provider_id) DO NOTHING;\nSELECT changes();",
        q(w.provider_id),
        w.updated_at,
        i32::from(w.authoritative),
        q(w.static_fingerprint),
        opt_text(ids.as_deref()),
        opt_text(w.dynamic_model_provenance),
        opt_text(w.discovery_user_agent),
        q(&models_json(w.models)),
    );
    sqlite(db_path, false, &sql).is_ok_and(|o| changes(&o))
}

/// 원본 `updateModelCacheIfUnchanged`: 읽어 둔 행(`expected`)과 그대로일 때만 갱신한다. 갱신했으면 `true`.
pub fn update_model_cache_if_unchanged(db_path: &Path, expected: &CacheEntry, w: &CacheWrite<'_>) -> bool {
    if ensure_db(db_path).is_err() {
        return false;
    }
    let expected_ids = ids_json(expected.dynamic_model_ids.as_deref().map(|v| v as &[String]));
    let next_ids = ids_json(w.dynamic_model_ids);
    let sql = format!(
        "UPDATE model_cache\n\
         SET updated_at = {}, authoritative = {}, static_fingerprint = {}, dynamic_model_ids = {},\n\
             dynamic_model_provenance = {}, discovery_user_agent = {}, models = {}\n\
         WHERE provider_id = {} AND updated_at = {}\n\
           AND dynamic_model_ids IS {} AND dynamic_model_provenance IS {}\n\
           AND discovery_user_agent IS {} AND models = {};\nSELECT changes();",
        w.updated_at,
        i32::from(w.authoritative),
        q(w.static_fingerprint),
        opt_text(next_ids.as_deref()),
        opt_text(w.dynamic_model_provenance),
        opt_text(w.discovery_user_agent),
        q(&models_json(w.models)),
        q(w.provider_id),
        expected.updated_at,
        opt_text(expected_ids.as_deref()),
        opt_text(expected.dynamic_model_provenance.as_deref()),
        opt_text(expected.discovery_user_agent.as_deref()),
        q(&js_stringify(&Value::Array(expected.models.clone()))),
    );
    sqlite(db_path, false, &sql).is_ok_and(|o| changes(&o))
}

/// 원본 `#7748/#7754`: 초기 스냅샷(`initial`)과 재조회 행(`latest`)을 비교해
/// 동시 작성자가 행을 수정·삽입했는지 판정한다.
pub fn modified_by_concurrent_writer(initial: Option<&CacheEntry>, latest: Option<&CacheEntry>) -> bool {
    let Some(latest) = latest else {
        return false;
    };
    let Some(initial) = initial else {
        return true;
    };
    initial.updated_at != latest.updated_at
        || initial.authoritative != latest.authoritative
        || initial.static_fingerprint != latest.static_fingerprint
        || initial.dynamic_model_ids != latest.dynamic_model_ids
        || initial.dynamic_model_provenance != latest.dynamic_model_provenance
        || initial.discovery_user_agent != latest.discovery_user_agent
        || js_stringify(&Value::Array(initial.models.clone())) != js_stringify(&Value::Array(latest.models.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn have_sqlite() -> bool {
        Command::new("sqlite3").arg("--version").output().is_ok()
    }

    fn model(id: &str) -> ModelObj {
        json!({"id": id, "name": "N", "cost": {"input": 3.0}}).as_object().unwrap().clone()
    }

    #[test]
    fn 쓴_행을_읽고_신선도와_낙관적_갱신을_지킨다() {
        if !have_sqlite() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("models.db");
        let models = [model("a")];
        let ids = vec!["a".to_string()];
        let w = CacheWrite { provider_id: "anthropic", updated_at: 1000, models: &models, authoritative: true, static_fingerprint: "fp", dynamic_model_ids: Some(&ids), dynamic_model_provenance: Some("prov"), discovery_user_agent: None };
        write_model_cache(&db, &w);
        let e = read_model_cache("anthropic", 500, 1400, &db, None).unwrap();
        assert!(e.fresh && e.authoritative);
        assert_eq!((e.static_fingerprint.as_str(), e.dynamic_model_ids.clone(), e.dynamic_model_provenance.clone()), ("fp", Some(ids.clone()), Some("prov".to_string())));
        // 모델 JSON은 정수값 실수를 정수로 쓴다(JS와 같은 바이트).
        assert_eq!(js_stringify(&Value::Array(e.models.clone())), r#"[{"id":"a","name":"N","cost":{"input":3}}]"#);
        assert!(!read_model_cache("anthropic", 500, 1501, &db, None).unwrap().fresh);
        assert!(read_model_cache("anthropic", 500, 1400, &db, Some("ua")).is_none());
        assert!(read_model_cache("openai", 500, 1400, &db, None).is_none());
        // 없을 때만 넣기.
        assert!(!insert_model_cache_if_absent(&db, &w));
        // 낙관적 갱신: 읽은 그대로면 성공하고, 그 뒤 같은 기대값으로는 실패한다.
        let next = CacheWrite { updated_at: 2000, authoritative: false, dynamic_model_ids: None, ..w };
        assert!(update_model_cache_if_unchanged(&db, &e, &next));
        assert!(!update_model_cache_if_unchanged(&db, &e, &next));
        let after = read_model_cache("anthropic", 10_000, 2000, &db, None).unwrap();
        assert!(!after.authoritative && after.dynamic_model_ids.is_none());
    }

    #[test]
    fn 원본처럼_alter로_열이_늘어난_표도_이름으로_읽는다() {
        if !have_sqlite() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("models.db");
        // 원본이 만든 운영 `models.db`의 열 순서: `models` 뒤에 `discovery_user_agent`가 붙는다.
        let sql = "CREATE TABLE model_cache (provider_id TEXT PRIMARY KEY, version INTEGER NOT NULL, updated_at INTEGER NOT NULL, authoritative INTEGER NOT NULL DEFAULT 0, static_fingerprint TEXT NOT NULL DEFAULT '', dynamic_model_ids TEXT, dynamic_model_provenance TEXT, models TEXT NOT NULL); ALTER TABLE model_cache ADD COLUMN discovery_user_agent TEXT; INSERT INTO model_cache (provider_id, version, updated_at, authoritative, static_fingerprint, dynamic_model_ids, dynamic_model_provenance, models, discovery_user_agent) VALUES ('hub', 6, 1000, 1, 'empty', '[\"a\"]', 'prov', '[{\"id\":\"a\"}]', 'ua-1');";
        assert!(Command::new("sqlite3").arg(&db).arg(sql).status().unwrap().success());
        let e = read_model_cache("hub", 500, 1400, &db, Some("ua-1")).unwrap();
        assert_eq!((e.models.len(), e.dynamic_model_provenance.as_deref(), e.discovery_user_agent.as_deref(), e.authoritative), (1, Some("prov"), Some("ua-1"), true));
        assert!(read_model_cache("hub", 500, 1400, &db, Some("ua-2")).is_none(), "다른 User-Agent의 행은 무시한다");
        assert_eq!(Db::open(&db).unwrap().table_columns("model_cache").unwrap().last().map(String::as_str), Some("discovery_user_agent"));
    }

    #[test]
    fn 동시_작성자_변경_판정은_모든_필드를_비교한다() {
        let base = CacheEntry {
            models: vec![json!({"id": "a", "cost": {"input": 3.0}})],
            fresh: true,
            authoritative: false,
            updated_at: 1000,
            static_fingerprint: "fp1".into(),
            dynamic_model_ids: Some(vec!["a".into()]),
            dynamic_model_provenance: Some("prov1".into()),
            discovery_user_agent: None,
        };
        assert!(!modified_by_concurrent_writer(None, None));
        assert!(modified_by_concurrent_writer(None, Some(&base)));
        assert!(!modified_by_concurrent_writer(Some(&base), None));
        assert!(!modified_by_concurrent_writer(Some(&base), Some(&base)));
        let mut changed = base.clone();
        changed.authoritative = true;
        assert!(modified_by_concurrent_writer(Some(&base), Some(&changed)));
        let mut changed_prov = base.clone();
        changed_prov.dynamic_model_provenance = Some("prov2".into());
        assert!(modified_by_concurrent_writer(Some(&base), Some(&changed_prov)));
        let mut changed_models = base.clone();
        changed_models.models = vec![json!({"id": "b"})];
        assert!(modified_by_concurrent_writer(Some(&base), Some(&changed_models)));
    }
}
