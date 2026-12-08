//! Session ownership counters in the local SQLite stats database (`stats.db`).
//!
//! Ported 1:1 from upstream `packages/stats/src/session-ownership.ts` and `cli/stats-cli.ts`.
//! Uses the system `sqlite3` CLI (matching `gjc-cli/src/subcmd/stats_db.rs`), executing writes
//! inside an `IMMEDIATE` transaction with a 1,000 ms busy timeout and reads inside one snapshot
//! transaction so concurrent exiting processes never race column/report checks.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const TABLE: &str = "session_ownership_events";
/// An exiting process waits at most this long for a concurrent `gjc stats` sync, then drops counts.
pub const SESSION_OWNERSHIP_WRITE_BUSY_TIMEOUT_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnershipVersionStats {
    pub reports: u64,
    pub counters: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnershipStats {
    pub counters: BTreeMap<String, u64>,
    pub first_at: i64,
    pub last_at: i64,
    pub reports: u64,
    pub by_version: BTreeMap<String, SessionOwnershipVersionStats>,
}

fn is_valid_counter_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn run_sqlite_python(db_path: &Path, json: bool, busy_timeout_ms: u64, sql: &str) -> Result<String, String> {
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
        .arg(db_path)
        .arg(if json { "1" } else { "0" })
        .arg(busy_timeout_ms.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("python3 sqlite3 fallback spawn failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(sql.as_bytes())
            .map_err(|e| format!("python3 sqlite3 stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("python3 sqlite3 wait: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sqlite3 (python3) failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_sqlite(db_path: &Path, json: bool, busy_timeout_ms: u64, sql: &str) -> Result<String, String> {
    let mut cmd = Command::new("sqlite3");
    cmd.arg("-batch").arg("-bail");
    if json {
        cmd.arg("-json");
    }
    cmd.arg(db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return run_sqlite_python(db_path, json, busy_timeout_ms, sql);
        }
        Err(e) => return Err(format!("sqlite3 spawn failed: {e}")),
    };
    let script = format!(".timeout {busy_timeout_ms}\n{sql}\n");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes()).map_err(|e| format!("sqlite3 stdin: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("sqlite3 wait: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sqlite3 failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn table_columns(db_path: &Path, busy_timeout_ms: u64) -> Result<HashSet<String>, String> {
    let out = run_sqlite(db_path, true, busy_timeout_ms, &format!("PRAGMA table_info({TABLE});"))?;
    if out.trim().is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<Value> = serde_json::from_str(out.trim()).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_string))
        .collect())
}

/// Append one process's ownership counts as one report (shared UUID `report_id`).
/// Zero and malformed entries are skipped; if nothing remains, the database is not opened.
/// Never creates parent directories.
pub fn record_session_ownership_counts(
    db_path: &Path,
    counts: &BTreeMap<String, u64>,
    timestamp_ms: i64,
    gjc_version: &str,
) -> Result<(), String> {
    let rows: Vec<(&str, u64)> = counts
        .iter()
        .filter_map(|(name, &count)| {
            (is_valid_counter_name(name) && count > 0 && count <= 1_000_000_000)
                .then_some((name.as_str(), count))
        })
        .collect();
    if rows.is_empty() {
        return Ok(());
    }
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(format!("stats db parent does not exist: {}", parent.display()));
    }
    let report_id = uuid::Uuid::new_v4().to_string();
    // Ensure table exists and migrate missing report_id inside an IMMEDIATE transaction.
    // Because sqlite3 CLI cannot conditionally run ALTER TABLE inside pure SQL without inspecting
    // columns first, check columns on an existing table and re-verify via immediate transaction.
    let existing_cols = if db_path.exists() {
        table_columns(db_path, SESSION_OWNERSHIP_WRITE_BUSY_TIMEOUT_MS).unwrap_or_default()
    } else {
        HashSet::new()
    };
    let needs_alter = !existing_cols.is_empty() && !existing_cols.contains("report_id");

    let mut sql = String::new();
    sql.push_str("BEGIN IMMEDIATE;\n");
    sql.push_str(&format!(
        "CREATE TABLE IF NOT EXISTS {TABLE} (\n\
         \tid INTEGER PRIMARY KEY AUTOINCREMENT,\n\
         \ttimestamp INTEGER NOT NULL,\n\
         \tname TEXT NOT NULL,\n\
         \tcount INTEGER NOT NULL,\n\
         \tgjc_version TEXT NOT NULL,\n\
         \treport_id TEXT\n\
         );\n"
    ));
    if needs_alter {
        sql.push_str(&format!("ALTER TABLE {TABLE} ADD COLUMN report_id TEXT;\n"));
    }
    let q_ver = sql_quote(gjc_version);
    let q_rid = sql_quote(&report_id);
    for (name, count) in rows {
        sql.push_str(&format!(
            "INSERT INTO {TABLE} (timestamp, name, count, gjc_version, report_id) VALUES ({timestamp_ms}, {}, {count}, {q_ver}, {q_rid});\n",
            sql_quote(name)
        ));
    }
    sql.push_str("COMMIT;\n");

    match run_sqlite(db_path, false, SESSION_OWNERSHIP_WRITE_BUSY_TIMEOUT_MS, &sql) {
        Ok(_) => Ok(()),
        Err(err) if needs_alter && err.contains("duplicate column name") => {
            // Concurrent process already added `report_id`; retry without ALTER.
            let mut retry_sql = String::from("BEGIN IMMEDIATE;\n");
            for (name, count) in counts
                .iter()
                .filter(|(n, c)| is_valid_counter_name(n) && **c > 0 && **c <= 1_000_000_000)
            {
                retry_sql.push_str(&format!(
                    "INSERT INTO {TABLE} (timestamp, name, count, gjc_version, report_id) VALUES ({timestamp_ms}, {}, {count}, {q_ver}, {q_rid});\n",
                    sql_quote(name)
                ));
            }
            retry_sql.push_str("COMMIT;\n");
            run_sqlite(db_path, false, SESSION_OWNERSHIP_WRITE_BUSY_TIMEOUT_MS, &retry_sql)
                .map(|_| ())
        }
        Err(err) => Err(err),
    }
}

/// Read all-time (or `timestamp >= cutoff`) ownership stats in one read transaction.
/// Returns `None` when the database/table is missing, has an unexpected shape, or has no valid rows.
/// Never creates or alters the database.
pub fn read_session_ownership_stats(db_path: &Path, cutoff: i64) -> Option<SessionOwnershipStats> {
    if !db_path.is_file() {
        return None;
    }
    let cols = table_columns(db_path, 5_000).ok()?;
    for required in ["timestamp", "name", "count", "gjc_version"] {
        if !cols.contains(required) {
            return None;
        }
    }
    let has_report_id = cols.contains("report_id");
    let (report_key, report_valid) = if has_report_id {
        (
            "COALESCE(report_id, 't:' || timestamp)",
            "(report_id IS NULL OR (typeof(report_id) = 'text' AND length(report_id) BETWEEN 1 AND 64))",
        )
    } else {
        ("'t:' || timestamp", "1")
    };
    let where_clause = format!(
        "typeof(timestamp) = 'integer' AND timestamp BETWEEN {cutoff} AND 8640000000000000 \
         AND typeof(count) = 'integer' AND count BETWEEN 1 AND 1000000000 \
         AND typeof(name) = 'text' AND length(name) BETWEEN 1 AND 64 AND name NOT GLOB '*[^a-z_]*' \
         AND typeof(gjc_version) = 'text' AND length(gjc_version) BETWEEN 1 AND 64 \
         AND gjc_version NOT GLOB '*[^0-9A-Za-z.+-]*' \
         AND {report_valid}"
    );

    // One read transaction returning both totals and per-version/overall report summaries as a
    // single tagged UNION query so both see the exact same snapshot!
    let sql = format!(
        "BEGIN;\n\
         SELECT 'total' AS kind, gjc_version AS version, name, SUM(count) AS total, \
                NULL AS reports, NULL AS first_at, NULL AS last_at \
         FROM {TABLE} WHERE {where_clause} \
         GROUP BY gjc_version, name \
         UNION ALL \
         SELECT 'ver' AS kind, gjc_version AS version, '' AS name, 0 AS total, \
                COUNT(DISTINCT {report_key}) AS reports, MIN(timestamp) AS first_at, MAX(timestamp) AS last_at \
         FROM {TABLE} WHERE {where_clause} \
         GROUP BY gjc_version \
         UNION ALL \
         SELECT 'all' AS kind, NULL AS version, '' AS name, 0 AS total, \
                COUNT(DISTINCT {report_key}) AS reports, MIN(timestamp) AS first_at, MAX(timestamp) AS last_at \
         FROM {TABLE} WHERE {where_clause};\n\
         COMMIT;"
    );

    let out = run_sqlite(db_path, true, 5_000, &sql).ok()?;
    if out.trim().is_empty() {
        return None;
    }
    let rows: Vec<Value> = serde_json::from_str(out.trim()).ok()?;

    let mut counters: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_version: BTreeMap<String, SessionOwnershipVersionStats> = BTreeMap::new();
    let mut all_reports: Option<(u64, i64, i64)> = None;
    let mut saw_total = false;

    for row in &rows {
        let kind = row.get("kind").and_then(Value::as_str)?;
        match kind {
            "ver" => {
                let ver = row.get("version").and_then(Value::as_str)?.to_string();
                let reps = row.get("reports").and_then(Value::as_u64)?;
                by_version.insert(ver, SessionOwnershipVersionStats { reports: reps, counters: BTreeMap::new() });
            }
            "all" => {
                let reps = row.get("reports").and_then(Value::as_u64).unwrap_or(0);
                if reps > 0 {
                    let first = row.get("first_at").and_then(Value::as_i64)?;
                    let last = row.get("last_at").and_then(Value::as_i64)?;
                    all_reports = Some((reps, first, last));
                }
            }
            _ => {}
        }
    }

    for row in &rows {
        if row.get("kind").and_then(Value::as_str) != Some("total") {
            continue;
        }
        let ver = row.get("version").and_then(Value::as_str)?;
        let name = row.get("name").and_then(Value::as_str)?;
        let total = row.get("total").and_then(Value::as_u64)?;
        saw_total = true;
        *counters.entry(name.to_string()).or_insert(0) += total;
        if let Some(v) = by_version.get_mut(ver) {
            v.counters.insert(name.to_string(), total);
        }
    }

    if !saw_total {
        return None;
    }
    let (reports, first_at, last_at) = all_reports?;
    Some(SessionOwnershipStats { counters, first_at, last_at, reports, by_version })
}

/// Format UTC YYYY-MM-DD from epoch milliseconds (matches JS `new Date(ms).toISOString().slice(0, 10)`).
fn iso_day(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

/// Render the `Session Ownership (local counters, all time):` block for `gjc stats --summary`.
/// Matches upstream `packages/coding-agent/src/cli/stats-cli.ts:215-229`.
pub fn format_session_ownership_summary(stats: &SessionOwnershipStats) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push("Session Ownership (local counters, all time):".to_string());
    lines.push(format!(
        "  Recorded: {} to {}, {} process reports",
        iso_day(stats.first_at),
        iso_day(stats.last_at),
        stats.reports
    ));
    for (name, count) in &stats.counters {
        lines.push(format!("  {name}: {count}"));
    }
    lines.push("  By version:".to_string());
    for (version, entry) in &stats.by_version {
        let pairs: Vec<String> =
            entry.counters.iter().map(|(n, c)| format!("{n}={c}")).collect();
        lines.push(format!("    {version} ({} reports): {}", entry.reports, pairs.join(", ")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_read_ownership_stats_with_distinct_report_ids_and_validation() {
        #[cfg(unix)]
        let _window = crate::file_lock::platform::tests::spawn_window();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("stats.db");
        assert!(read_session_ownership_stats(&db, 0).is_none());

        // Same timestamp, two different reports -> reports == 2.
        let ts = 1_780_000_000_000i64;
        let mut c1 = BTreeMap::new();
        c1.insert("claim_taken".into(), 2);
        c1.insert("claim_released".into(), 2);
        c1.insert("zero_skipped".into(), 0);
        c1.insert("BAD-NAME".into(), 5);
        record_session_ownership_counts(&db, &c1, ts, "0.22.5").unwrap();

        let mut c2 = BTreeMap::new();
        c2.insert("claim_taken".into(), 1);
        c2.insert("claim_conflict".into(), 1);
        record_session_ownership_counts(&db, &c2, ts, "0.22.5").unwrap();

        let mut c3 = BTreeMap::new();
        c3.insert("claim_taken".into(), 3);
        record_session_ownership_counts(&db, &c3, ts + 86_400_000, "0.22.6").unwrap();

        // Inject a malformed row directly to verify reader filters it out.
        run_sqlite(
            &db,
            false,
            1000,
            "INSERT INTO session_ownership_events (timestamp, name, count, gjc_version, report_id) VALUES (1780000000000, 'BAD!', 10, '0.22.5', 'x');",
        )
        .unwrap();

        let stats = read_session_ownership_stats(&db, 0).expect("stats");
        assert_eq!(stats.reports, 3);
        assert_eq!(stats.counters.get("claim_taken"), Some(&6));
        assert_eq!(stats.counters.get("claim_released"), Some(&2));
        assert_eq!(stats.counters.get("claim_conflict"), Some(&1));
        assert!(!stats.counters.contains_key("zero_skipped"));
        assert!(!stats.counters.contains_key("BAD!"));
        assert_eq!(stats.by_version["0.22.5"].reports, 2);
        assert_eq!(stats.by_version["0.22.6"].reports, 1);

        let summary = format_session_ownership_summary(&stats);
        assert_eq!(summary[0], "Session Ownership (local counters, all time):");
        assert!(summary[1].contains("3 process reports"), "{}", summary[1]);
    }

    #[test]
    fn legacy_table_without_report_id_migrates_on_write_and_reads_cleanly() {
        #[cfg(unix)]
        let _window = crate::file_lock::platform::tests::spawn_window();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("stats.db");
        run_sqlite(
            &db,
            false,
            1000,
            "CREATE TABLE session_ownership_events (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp INTEGER NOT NULL, name TEXT NOT NULL, count INTEGER NOT NULL, gjc_version TEXT NOT NULL);
             INSERT INTO session_ownership_events (timestamp, name, count, gjc_version) VALUES (1780000000000, 'claim_taken', 4, '0.22.1');",
        )
        .unwrap();
        let before = read_session_ownership_stats(&db, 0).expect("legacy read");
        assert_eq!(before.reports, 1);
        assert_eq!(before.counters.get("claim_taken"), Some(&4));

        let mut c = BTreeMap::new();
        c.insert("claim_taken".into(), 1);
        record_session_ownership_counts(&db, &c, 1_780_000_000_000, "0.22.5").unwrap();
        let after = read_session_ownership_stats(&db, 0).expect("post-migration read");
        assert_eq!(after.reports, 2);
        assert_eq!(after.counters.get("claim_taken"), Some(&5));
    }
}
