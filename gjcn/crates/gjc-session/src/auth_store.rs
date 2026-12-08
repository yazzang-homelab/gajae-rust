//! `agent.db` 자격 저장소 쓰기(원본 `auth-storage.ts`의 `SqliteAuthCredentialStore`).
//!
//! 작업공간에 SQLite 라이브러리(rusqlite·libsqlite3-sys)가 lock에 없고 `sqlite_ro.rs`는 읽기 전용이다.
//! 원본은 `bun:sqlite`로 WAL 모드 파일을 다른 gjc 프로세스들과 함께 쓰므로, 파일 형식을 직접 쓰면 `-shm` 색인과 잠금을 깨뜨린다.
//! 그래서 쓰기는 **시스템 `sqlite3` 실행 파일**에 한 번에 한 트랜잭션씩 SQL을 stdin으로 넘겨 처리한다(잠금·WAL은 진짜 SQLite가 맡는다).
//! `sqlite3`가 PATH에 없으면 쓰기는 오류를 돌려준다(읽기는 `sqlite_ro`가 그대로 한다).
//!
//! 원본과 같은 점: 표 모양(`AUTH_SCHEMA_VERSION` 5), 갱신 임대(`oauth_refresh_leases`) 규칙, CAS 비활성화, 같은 신원 키 행 갱신,
//! `disabled_cause` 정리, `revision`·`updated_at` 갱신.
//! 다른 점: 스키마 버전 5가 아닌 기존 DB의 이행(`#migrateAuthSchema`)은 하지 않고 오류로 알린다. `identity_key`가 비어 있는 옛 행의
//! 신원 되채움(`#backfillCredentialIdentityKeys`)도 하지 않는다.

use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 원본 `AUTH_SCHEMA_VERSION`.
const SCHEMA_VERSION: i64 = 5;
const NOW_EPOCH: &str = "CAST(strftime('%s','now') AS INTEGER)";

/// `auth_credentials` 한 줄(원본 `AuthRow`).
#[derive(Debug, Clone, PartialEq)]
pub struct AuthRow {
    pub id: i64,
    pub provider: String,
    pub kind: String,
    pub data: String,
    pub identity_key: Option<String>,
    pub revision: i64,
}

/// 비활성 행을 포함한 한 줄(원본 `CredentialInventoryRecord`의 바탕). `data`는 해석한 JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct InventoryRow {
    pub id: i64,
    pub provider: String,
    pub kind: String,
    pub data: Value,
    pub disabled_cause: Option<String>,
    pub revision: i64,
}

/// 갱신 임대(원본 `OAuthRefreshLease`).
#[derive(Debug, Clone, PartialEq)]
pub struct Lease {
    pub credential_id: i64,
    pub owner: String,
    pub token_fingerprint: String,
}

/// 임대 신청 결과(원본 `OAuthRefreshLeaseClaim`).
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseClaim {
    /// 임대를 잡았다. `row`는 그 시점의 행.
    Claimed { row: AuthRow, lease: Lease },
    /// 다른 프로세스가 이미 새로 갱신해 둔 행.
    Adopted(AuthRow),
    /// 다른 소유자가 임대 중. 값은 만료 시각(ms).
    Busy(i64),
    Missing,
}

pub struct AuthDb {
    path: PathBuf,
}

/// 이 프로세스가 세션에 고정한 자격 증명 행(원본 `AuthStorage`의 세션 `credentialSelector`/`setCredentialPin({kind:"id"})`):
/// 저장 공급자 이름 → `auth_credentials.id`. `--credential`·대화형 `/login` 계정 선택기가 채우고, 키 해석(`ModelRegistry::api_key`·OAuth 갱신)이 읽는다.
pub fn pins() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static PINS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> = std::sync::OnceLock::new();
    PINS.get_or_init(Default::default)
}

/// `--prefer-credential`이 정한 소프트 선호 행(원본 `setRuntimePreferredCredentialSelector`): 저장 공급자 → 행 id.
/// 고정(`pins`)과 달리 그 행이 못 쓰이면(만료 갱신 실패 등) 같은 공급자의 다른 행으로 넘어간다.
pub fn preferences() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static PREFS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> = std::sync::OnceLock::new();
    PREFS.get_or_init(Default::default)
}

/// 전역 `auth.credentialPreferences`(원본 `#configuredCredentialPreferences`): 저장 공급자 → 순서 있는 소프트 선호 목록.
/// 시작할 때 한 번 채우고, 요청 시점의 OAuth 후보 차례(`usage_rank::order_for_request`)가 읽는다.
pub fn configured_preferences() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<crate::startup_auth::Preference>>> {
    static PREFS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<crate::startup_auth::Preference>>>> = std::sync::OnceLock::new();
    PREFS.get_or_init(Default::default)
}

/// 이 세션이 붙어 있는 OAuth 행(원본 `#recordSessionCredential`의 세션 포인터): 저장 공급자 → 행 id.
/// 키를 풀 때 실제로 쓴 행이 기록되고 `/credential <선택자>`가 바꾼다. 다음 해석은 이 행을 먼저 시도하되(못 쓰이면 넘어간다)
/// `--prefer-credential` 행이 쓰일 수 있으면 그쪽이 앞선다.
pub fn session_rows() -> &'static std::sync::Mutex<std::collections::HashMap<String, i64>> {
    static ROWS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, i64>>> = std::sync::OnceLock::new();
    ROWS.get_or_init(Default::default)
}

/// OAuth 후보 순서(원본 `#resolveOAuthSelection`): 세션 해시 회전 → 세션 포인터 행 → `--prefer-credential` 행이 맨 앞.
pub fn order_oauth_candidates<T>(rows: &mut [T], storage: &str, id_of: impl Fn(&T) -> i64) {
    rotate_for_session(rows);
    let session = session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied();
    prefer_first(rows, session, &id_of);
    let preferred = preferences().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied();
    prefer_first(rows, preferred, &id_of);
}

/// 키 해석에 쓴 행을 세션 포인터로 남긴다.
pub fn record_session_row(storage: &str, id: i64) {
    session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(storage.to_string(), id);
}

/// 세션 포인터 행(없으면 `None`).
pub fn session_row(storage: &str) -> Option<i64> {
    session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied()
}

/// 원본 `AuthStorage.#sessionCredentialUnavailable`(#8012/#8013, `e4fcb26802`):
/// 전역 `auth.credentialPins`의 대상이 없거나 비활성일 때 세션 시작을 중단하지 않고
/// 그 공급자만 fail-closed(선택된 자격 사용 불가)로 표시한다. 저장 공급자 이름 → 서식화된 선택자.
pub fn unavailable_pins() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static UNAVAILABLE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();
    UNAVAILABLE.get_or_init(Default::default)
}

/// 공급자의 고정 자격을 사용 불가(fail-closed)로 표시한다(#8013).
pub fn mark_pin_unavailable(storage: &str, selector: &str) {
    unavailable_pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(storage.to_string(), selector.to_string());
}

/// 공급자에 사용 불가로 표시된 고정 선택자가 있으면 돌려준다(#8013, `e4fcb26802`).
pub fn unavailable_pin(storage: &str) -> Option<String> {
    unavailable_pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(storage)
        .cloned()
}

/// 공급자의 사용 불가 고정 표시를 지운다.
pub fn clear_unavailable_pin(storage: &str) {
    unavailable_pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(storage);
}

/// 원본 `7b1cb74080`: 확정 OAuth 갱신 실패 뒤 디스크 비활성화 쓰기가 실패했을 때
/// 다른 세션이 폐기된 자격을 피하도록 프로세스 안에서 5분간 막는 시간.
pub const DEFINITIVE_DISABLE_FAILURE_BLOCK_MS: u64 = 5 * 60 * 1000;

/// `--api-key`가 키를 정한 공급자(원본 `AuthStorage.hasRuntimeApiKey`, 저장 공급자 이름). 자격 회전이 건드리지 않는 고정이다.
pub fn runtime_key_providers() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static KEYS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    KEYS.get_or_init(Default::default)
}

/// 사용 한도로 막힌 행 하나(원본 `CredentialBackoffEntry`): 풀리는 시각(ms)과, 있으면 그 막힘이 걸린 모델.
#[derive(Debug, Clone, PartialEq)]
struct Backoff {
    until_ms: u64,
    model: Option<String>,
}

/// (저장 공급자, 자격 종류, 행 id) → 막힘 목록.
type BackoffMap = std::collections::HashMap<(String, String, i64), Vec<Backoff>>;

/// 원본 `#credentialBackoff`. 프로세스 메모리에만 있다.
fn backoffs() -> &'static std::sync::Mutex<BackoffMap> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<BackoffMap>> = std::sync::OnceLock::new();
    MAP.get_or_init(Default::default)
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 원본 `#markCredentialBlocked`: 행을 `until_ms`까지 막는다. `model`이 있으면 그 모델에만 걸린다. 같은 범위의 막힘은 더 늦은 시각으로 늘린다.
pub fn mark_blocked(storage: &str, kind: &str, row: i64, until_ms: u64, model: Option<&str>) {
    let model = model.map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
    let mut map = backoffs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entries = map.entry((storage.to_string(), kind.to_string(), row)).or_default();
    match entries.iter_mut().find(|e| e.model == model) {
        Some(e) => e.until_ms = e.until_ms.max(until_ms),
        None => entries.push(Backoff { until_ms, model }),
    }
}

/// 원본 `#getCredentialBlockedUntil`: 지금 살아 있는 막힘 가운데 `model`에 걸리는 것의 가장 늦은 시각. 지난 막힘은 지운다.
/// `model`이 `None`이면 모델 범위 막힘까지 모두 센다(원본: 모델을 모르면 보수적으로 본다).
pub fn blocked_until(storage: &str, kind: &str, row: i64, model: Option<&str>) -> Option<u64> {
    let now = now_epoch_ms();
    let mut map = backoffs().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (storage.to_string(), kind.to_string(), row);
    let entries = map.get_mut(&key)?;
    entries.retain(|e| e.until_ms > now);
    if entries.is_empty() {
        map.remove(&key);
        return None;
    }
    let Some(wanted) = model.map(|m| m.trim().to_lowercase()) else { return entries.iter().map(|e| e.until_ms).max() };
    // 막힘 범위는 모델 id나 모델 계열(`opus`·`sonnet`·`haiku`)이다.
    let applies = |m: &str| {
        let scope = m.to_lowercase();
        scope == wanted || (matches!(scope.as_str(), "opus" | "sonnet" | "haiku") && wanted.contains(&scope))
    };
    entries.iter().filter(|e| e.model.as_deref().is_none_or(applies)).map(|e| e.until_ms).max()
}

/// `rows`를 선호 행이 앞으로 오게 다시 세운다(나머지는 `id` 순 유지).
pub fn prefer_first<T>(rows: &mut [T], preferred: Option<i64>, id_of: impl Fn(&T) -> i64) {
    if let Some(p) = preferred
        && let Some(at) = rows.iter().position(|r| id_of(r) == p)
    {
        rows[..=at].rotate_right(1);
    }
}

/// 이 프로세스의 자격 증명 세션 id(원본 `credentialSessionId` = `--provider-session-id` 또는 논리 세션 id, `sdk/session.ts` 2061).
/// 저장 행이 여럿이고 고정이 없을 때 세션마다 시작 행이 해시로 정해진다(`rotate_for_session`).
pub fn credential_session() -> &'static std::sync::Mutex<Option<String>> {
    static SESSION: std::sync::OnceLock<std::sync::Mutex<Option<String>>> = std::sync::OnceLock::new();
    SESSION.get_or_init(Default::default)
}

/// `xxHash32`(시드 0): Bun `Bun.hash.xxHash32`와 같은 값. 원본 `#getHashedIndex`가 세션 id의 UTF-8 바이트에 쓴다.
fn xxh32(data: &[u8]) -> u32 {
    const P1: u32 = 0x9E37_79B1;
    const P2: u32 = 0x85EB_CA77;
    const P3: u32 = 0xC2B2_AE3D;
    const P4: u32 = 0x27D4_EB2F;
    const P5: u32 = 0x1656_67B1;
    let word = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let round = |acc: u32, input: u32| acc.wrapping_add(input.wrapping_mul(P2)).rotate_left(13).wrapping_mul(P1);
    let mut rest = data;
    let mut h = if data.len() >= 16 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u32.wrapping_sub(P1)];
        while rest.len() >= 16 {
            for (i, acc) in v.iter_mut().enumerate() {
                *acc = round(*acc, word(&rest[i * 4..]));
            }
            rest = &rest[16..];
        }
        v[0].rotate_left(1).wrapping_add(v[1].rotate_left(7)).wrapping_add(v[2].rotate_left(12)).wrapping_add(v[3].rotate_left(18))
    } else {
        P5
    };
    h = h.wrapping_add(data.len() as u32);
    while rest.len() >= 4 {
        h = h.wrapping_add(word(rest).wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
        rest = &rest[4..];
    }
    for &b in rest {
        h = h.wrapping_add(u32::from(b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
    }
    h ^= h >> 15;
    h = h.wrapping_mul(P2);
    h ^= h >> 13;
    h = h.wrapping_mul(P3);
    h ^ (h >> 16)
}

/// 원본 `#getCredentialOrder`(세션 id가 있을 때): 같은 종류의 행들을 `xxHash32(세션 id) % 행 수`번째부터 돌려 세운다.
/// 세션 id가 없거나 비어 있으면(원본은 라운드 로빈 카운터, 첫 호출은 0번째) 그대로 둔다.
pub fn rotate_for_session<T>(rows: &mut [T]) {
    let session = credential_session().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(id) = session.filter(|id| !id.is_empty())
        && rows.len() > 1
    {
        let start = xxh32(id.as_bytes()) as usize % rows.len();
        rows.rotate_left(start);
    }
}

/// SQL 문자열 리터럴.
pub fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn q_opt(s: Option<&str>) -> String {
    s.map_or_else(|| "NULL".to_string(), q)
}

impl AuthDb {
    pub fn new(path: &Path) -> AuthDb {
        AuthDb { path: path.to_path_buf() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn sqlite_python(&self, json: bool, sql: &str) -> Result<String, String> {
        const PY_SCRIPT: &str = r#"
import json, sqlite3, sys
db_path, want_json = sys.argv[1], sys.argv[2] == "1"
sql = sys.stdin.read()
conn = sqlite3.connect(db_path, timeout=5.0, isolation_level=None)
try:
    conn.execute("PRAGMA busy_timeout = 5000")
    rows = None
    buf = []
    for line in sql.splitlines(True):
        buf.append(line)
        stmt = "".join(buf)
        if sqlite3.complete_statement(stmt):
            s = stmt.strip()
            buf = []
            if s:
                cur = conn.execute(s)
                if want_json and cur.description is not None:
                    cols = [d[0] for d in cur.description]
                    rows = [dict(zip(cols, r)) for r in cur.fetchall()]
    rem = "".join(buf).strip()
    if rem:
        cur = conn.execute(rem)
        if want_json and cur.description is not None:
            cols = [d[0] for d in cur.description]
            rows = [dict(zip(cols, r)) for r in cur.fetchall()]
    if want_json and rows is not None:
        print(json.dumps(rows))
finally:
    conn.close()
"#;
        let mut cmd = Command::new("python3");
        cmd.arg("-c")
            .arg(PY_SCRIPT)
            .arg(&self.path)
            .arg(if json { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("agent.db 쓰기에 sqlite3/python3 실행 파일이 필요하다: {e}"))?;
        child.stdin.take().ok_or("python3 stdin")?.write_all(sql.as_bytes()).map_err(|e| format!("python3 입력: {e}"))?;
        let out = child.wait_with_output().map_err(|e| format!("python3 실행: {e}"))?;
        if !out.status.success() {
            return Err(format!("python3 sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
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
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.sqlite_python(json, sql),
            Err(e) => return Err(format!("agent.db 쓰기에 sqlite3 실행 파일이 필요하다: {e}")),
        };
        let script = format!(".timeout 5000\n{sql}\n");
        child.stdin.take().ok_or("sqlite3 stdin")?.write_all(script.as_bytes()).map_err(|e| format!("sqlite3 입력: {e}"))?;
        let out = child.wait_with_output().map_err(|e| format!("sqlite3 실행: {e}"))?;
        if !out.status.success() {
            return Err(format!("sqlite3 실패: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn query(&self, sql: &str) -> Result<Vec<Value>, String> {
        let out = self.sqlite(true, sql)?;
        if out.trim().is_empty() {
            return Ok(Vec::new());
        }
        match serde_json::from_str::<Value>(out.trim()).map_err(|e| format!("sqlite3 json: {e}"))? {
            Value::Array(a) => Ok(a),
            _ => Err("sqlite3 json: 배열이 아니다".into()),
        }
    }

    /// 원본 `#initializeSchema`(스키마 버전 5). 파일·표가 없으면 만들고 0600 권한을 준다.
    pub fn ensure_schema(&self) -> Result<(), String> {
        if let Some(dir) = self.path.parent()
            && !dir.is_dir()
        {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
        }
        self.sqlite(
            false,
            "PRAGMA journal_mode=WAL;\nPRAGMA synchronous=NORMAL;\n\
             CREATE TABLE IF NOT EXISTS auth_schema_version (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL);\n\
             CREATE TABLE IF NOT EXISTS cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, expires_at INTEGER NOT NULL);\n\
             CREATE INDEX IF NOT EXISTS idx_cache_expires ON cache(expires_at);\n\
             CREATE TABLE IF NOT EXISTS oauth_refresh_leases (credential_id INTEGER PRIMARY KEY, owner TEXT NOT NULL, token_fingerprint TEXT NOT NULL, expires_at INTEGER NOT NULL);\n\
             CREATE INDEX IF NOT EXISTS idx_oauth_refresh_leases_expires ON oauth_refresh_leases(expires_at);",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        let table = self.query("SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = 'auth_credentials';")?;
        if table.is_empty() {
            self.sqlite(
                false,
                &format!(
                    "BEGIN IMMEDIATE;\nCREATE TABLE IF NOT EXISTS auth_credentials (id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT DEFAULT NULL, identity_key TEXT DEFAULT NULL, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT ({NOW_EPOCH}), updated_at INTEGER NOT NULL DEFAULT ({NOW_EPOCH}));\n\
                     CREATE INDEX IF NOT EXISTS idx_auth_provider ON auth_credentials(provider);\n\
                     CREATE INDEX IF NOT EXISTS idx_auth_provider_identity ON auth_credentials(provider, identity_key) WHERE identity_key IS NOT NULL;\n\
                     INSERT OR REPLACE INTO auth_schema_version(id, version) VALUES (1, {SCHEMA_VERSION});\nCOMMIT;"
                ),
            )?;
            return Ok(());
        }
        let version = self.query("SELECT version FROM auth_schema_version WHERE id = 1;")?.first().and_then(|r| r.get("version")?.as_i64());
        match version {
            Some(SCHEMA_VERSION) => Ok(()),
            other => Err(format!("agent.db 스키마 버전 {other:?}: 이 재구현은 버전 {SCHEMA_VERSION}만 쓴다(원본 gjc로 먼저 이행)")),
        }
    }

    /// 원본 `setCache`의 `INSERT … ON CONFLICT(key)`(`auth-storage.ts:8170`). 한 트랜잭션으로 여러 행을 올린다.
    /// (key, JSON 값, 만료 시각 초) — `/usage check`의 건강 캐시(`account_health:`) 기록에 쓴다.
    pub fn set_cache(&self, rows: &[(String, String, i64)]) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        let body = rows
            .iter()
            .map(|(k, v, exp)| {
                format!(
                    "INSERT INTO cache (key, value, expires_at) VALUES ({}, {}, {}) ON CONFLICT(key) DO UPDATE SET value = excluded.value, expires_at = excluded.expires_at;",
                    q(k),
                    q(v),
                    exp
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.sqlite(false, &format!("BEGIN IMMEDIATE;\n{body}\nCOMMIT;"))?;
        Ok(())
    }

    /// 원본 `getCache`(`includeExpired`면 만료 행도). 읽기 실패는 없음으로 본다.
    pub fn get_cache(&self, key: &str, include_expired: bool) -> Option<String> {
        let cond = if include_expired { String::new() } else { format!(" AND expires_at > {NOW_EPOCH}") };
        let rows = self.query(&format!("SELECT value FROM cache WHERE key = {}{cond};", q(key))).ok()?;
        rows.first()?.get("value")?.as_str().map(str::to_string)
    }

    /// 원본 `tryAcquireUsageFetchLease`: `cache` 표의 `usage_fetch_lease:<키>` 행을 만료됐을 때만 차지한다. 실패하면 `None`(임대 없이 진행).
    pub fn try_claim_cache_lease(&self, key: &str, owner: &str, now_ms: i64, lease_ms: i64) -> Option<bool> {
        let k = q(&format!("usage_fetch_lease:{key}"));
        let now_sec = now_ms.div_euclid(1000);
        let exp = (now_ms + lease_ms + 999).div_euclid(1000);
        let rows = self
            .query(&format!(
                "BEGIN IMMEDIATE;\nINSERT INTO cache (key, value, expires_at) VALUES ({k}, {}, {exp}) ON CONFLICT(key) DO UPDATE SET value = excluded.value, expires_at = excluded.expires_at WHERE cache.expires_at <= {now_sec};\nSELECT changes() AS n;\nCOMMIT;",
                q(owner)
            ))
            .ok()?;
        Some(rows.first().and_then(|r| r.get("n")?.as_i64()) == Some(1))
    }

    /// 원본 `releaseUsageFetchLease`.
    pub fn release_cache_lease(&self, key: &str, owner: &str) {
        let _ = self.sqlite(false, &format!("DELETE FROM cache WHERE key = {} AND value = {};", q(&format!("usage_fetch_lease:{key}")), q(owner)));
    }

    fn rows(&self, sql: &str) -> Result<Vec<AuthRow>, String> {
        Ok(self
            .query(sql)?
            .into_iter()
            .filter_map(|r| {
                Some(AuthRow {
                    id: r.get("id")?.as_i64()?,
                    provider: r.get("provider")?.as_str()?.to_string(),
                    kind: r.get("credential_type")?.as_str()?.to_string(),
                    data: r.get("data")?.as_str()?.to_string(),
                    identity_key: r.get("identity_key").and_then(|v| v.as_str()).map(str::to_string),
                    revision: r.get("revision")?.as_i64()?,
                })
            })
            .collect())
    }

    const COLS: &'static str = "id, provider, credential_type, data, identity_key, revision";

    /// 비활성이 아닌 행(원본 `listAuthCredentials`).
    pub fn list_active(&self, provider: &str) -> Result<Vec<AuthRow>, String> {
        self.rows(&format!("SELECT {} FROM auth_credentials WHERE provider = {} AND disabled_cause IS NULL ORDER BY id ASC;", Self::COLS, q(provider)))
    }

    /// 비활성이 아닌 행 전체(원본 `listAuthCredentials()`), `id` 순.
    pub fn list_active_all(&self) -> Result<Vec<AuthRow>, String> {
        self.rows(&format!("SELECT {} FROM auth_credentials WHERE disabled_cause IS NULL ORDER BY id ASC;", Self::COLS))
    }

    /// 비활성 행까지 모든 행(원본 `listCredentialInventory`·`listCredentialRemovalTargets`의 바탕). `id` 순.
    pub fn list_all(&self, provider: &str) -> Result<Vec<InventoryRow>, String> {
        Ok(self
            .query(&format!("SELECT id, provider, credential_type, data, disabled_cause, revision FROM auth_credentials WHERE provider = {} ORDER BY id ASC;", q(provider)))?
            .into_iter()
            .filter_map(|r| {
                Some(InventoryRow {
                    id: r.get("id")?.as_i64()?,
                    provider: r.get("provider")?.as_str()?.to_string(),
                    kind: r.get("credential_type")?.as_str()?.to_string(),
                    data: serde_json::from_str(r.get("data")?.as_str()?).ok()?,
                    disabled_cause: r.get("disabled_cause").and_then(|v| v.as_str()).map(str::to_string),
                    revision: r.get("revision")?.as_i64()?,
                })
            })
            .collect())
    }

    /// 원본 `removeAuthCredentialsHard(provider, targets)`: 모든 대상의 행이 아직 그 공급자·그 `revision`일 때만 한 트랜잭션으로 지운다
    /// (임대·상태 캐시·사용량 캐시 포함). 하나라도 바뀌었으면 아무것도 지우지 않고 `Ok(None)`(원본 `conflict`).
    pub fn remove_hard(&self, provider: &str, targets: &[(i64, i64)]) -> Result<Option<Vec<i64>>, String> {
        let mut unique: Vec<(i64, i64)> = Vec::new();
        for t in targets {
            if !unique.iter().any(|u| u.0 == t.0) {
                unique.push(*t);
            }
        }
        let p = q(provider);
        let ids = unique.iter().map(|t| t.0.to_string()).collect::<Vec<_>>().join(",");
        let current = self.query(&format!("SELECT id, revision FROM auth_credentials WHERE provider = {p} AND id IN ({});", if ids.is_empty() { "NULL".to_string() } else { ids.clone() }))?;
        let ok = unique.iter().all(|(id, rev)| current.iter().any(|r| r.get("id").and_then(Value::as_i64) == Some(*id) && r.get("revision").and_then(Value::as_i64) == Some(*rev)));
        if !ok {
            return Ok(None);
        }
        let usage_prefix = format!("usage_cache:report:{provider}:");
        let sql = format!(
            "BEGIN IMMEDIATE;\n\
             DELETE FROM oauth_refresh_leases WHERE credential_id IN ({ids});\n\
             DELETE FROM cache WHERE key IN (SELECT 'account_health:v1:local:row:' || id FROM auth_credentials WHERE id IN ({ids}));\n\
             DELETE FROM auth_credentials WHERE id IN ({ids});\n\
             DELETE FROM cache WHERE substr(key, 1, {}) = {};\n\
             COMMIT;",
            usage_prefix.chars().count(),
            q(&usage_prefix)
        );
        self.sqlite(false, &sql)?;
        Ok(Some(unique.iter().map(|t| t.0).collect()))
    }

    /// 한 행의 `disabled_cause`(시험·진단용).
    pub fn query_cause(&self, id: i64) -> Option<String> {
        self.query(&format!("SELECT disabled_cause FROM auth_credentials WHERE id = {id};")).ok()?.first()?.get("disabled_cause")?.as_str().map(str::to_string)
    }

    /// 비활성이 아닌 한 행.
    pub fn get_active(&self, id: i64) -> Result<Option<AuthRow>, String> {
        Ok(self.rows(&format!("SELECT {} FROM auth_credentials WHERE id = {id} AND disabled_cause IS NULL;", Self::COLS))?.into_iter().next())
    }
}

impl AuthDb {
    /// 원본 `claimOAuthRefreshLease`(`auth-storage.ts:8560`). 행 읽기로 인수·부재를 가리고, 임대 잡기는 한 트랜잭션에서 행의 갱신 토큰이
    /// 읽은 값과 같을 때만 한다(그 사이 다른 프로세스가 돌렸으면 `Busy`로 돌려 호출자가 다시 읽게 한다).
    #[allow(clippy::too_many_arguments)]
    pub fn claim_lease(&self, id: i64, expected_refresh: &str, force: bool, owner: &str, now_ms: i64, lease_ms: i64, expected_revision: Option<i64>, skew_ms: i64) -> Result<LeaseClaim, String> {
        let Some(row) = self.get_active(id)? else { return Ok(LeaseClaim::Missing) };
        let cred: Value = serde_json::from_str(&row.data).unwrap_or(Value::Null);
        if row.kind != "oauth" || !cred.is_object() {
            return Ok(LeaseClaim::Missing);
        }
        let refresh = cred.get("refresh").and_then(Value::as_str).unwrap_or("").to_string();
        let fresh = cred.get("expires").and_then(Value::as_f64).is_some_and(|e| ((now_ms + skew_ms) as f64) < e);
        if expected_revision.is_some_and(|r| row.revision != r) && fresh {
            return Ok(LeaseClaim::Adopted(row));
        }
        if !force && refresh != expected_refresh && fresh {
            return Ok(LeaseClaim::Adopted(row));
        }
        let fp = fingerprint(&refresh);
        // 원본은 저장소를 열 때마다 `#initializeSchema`로 임대 표를 보장한다: 다른 도구가 만든 `agent.db`에도 없을 수 있다.
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS oauth_refresh_leases (credential_id INTEGER PRIMARY KEY, owner TEXT NOT NULL, token_fingerprint TEXT NOT NULL, expires_at INTEGER NOT NULL);\n\
             CREATE INDEX IF NOT EXISTS idx_oauth_refresh_leases_expires ON oauth_refresh_leases(expires_at);\n\
             BEGIN IMMEDIATE;\n\
             DELETE FROM oauth_refresh_leases WHERE credential_id = {id} AND expires_at <= {now_ms};\n\
             UPDATE oauth_refresh_leases SET expires_at = {exp}, token_fingerprint = {fpq} WHERE credential_id = {id} AND owner = {oq};\n\
             INSERT OR IGNORE INTO oauth_refresh_leases (credential_id, owner, token_fingerprint, expires_at) SELECT {id}, {oq}, {fpq}, {exp} WHERE EXISTS (SELECT 1 FROM auth_credentials WHERE id = {id} AND disabled_cause IS NULL AND json_extract(data, '$.refresh') = {rq});\n\
             SELECT owner, token_fingerprint, expires_at FROM oauth_refresh_leases WHERE credential_id = {id};\n\
             COMMIT;",
            exp = now_ms + lease_ms,
            fpq = q(&fp),
            oq = q(owner),
            rq = q(&refresh),
        );
        let held = self.query(&sql)?;
        let Some(h) = held.first() else { return Ok(LeaseClaim::Busy(now_ms)) };
        if h.get("owner").and_then(Value::as_str) == Some(owner) && h.get("token_fingerprint").and_then(Value::as_str) == Some(fp.as_str()) {
            return Ok(LeaseClaim::Claimed { row, lease: Lease { credential_id: id, owner: owner.to_string(), token_fingerprint: fp } });
        }
        Ok(LeaseClaim::Busy(h.get("expires_at").and_then(Value::as_i64).unwrap_or(now_ms)))
    }

    /// 원본 `completeOAuthRefreshLease`: 임대 소유와 행의 옛 갱신 토큰이 그대로일 때만 새 자격을 쓰고 임대를 지운다.
    pub fn complete_lease(&self, lease: &Lease, old_refresh: &str, data: &str, identity_key: Option<&str>) -> Result<bool, String> {
        let id = lease.credential_id;
        let sql = format!(
            "BEGIN IMMEDIATE;\n\
             UPDATE auth_credentials SET credential_type = 'oauth', data = {d}, identity_key = {ik}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE id = {id} AND disabled_cause IS NULL AND json_extract(data, '$.refresh') = {rq} AND EXISTS (SELECT 1 FROM oauth_refresh_leases WHERE credential_id = {id} AND owner = {oq} AND token_fingerprint = {fq});\n\
             SELECT changes() AS n;\n\
             DELETE FROM oauth_refresh_leases WHERE credential_id = {id} AND owner = {oq};\n\
             COMMIT;",
            d = q(data),
            ik = q_opt(identity_key),
            rq = q(old_refresh),
            oq = q(&lease.owner),
            fq = q(&lease.token_fingerprint),
        );
        Ok(self.query(&sql)?.first().and_then(|r| r.get("n")?.as_i64()) == Some(1))
    }

    /// 원본 `releaseOAuthRefreshLease`.
    pub fn release_lease(&self, lease: &Lease) -> Result<(), String> {
        self.sqlite(false, &format!("DELETE FROM oauth_refresh_leases WHERE credential_id = {} AND owner = {};", lease.credential_id, q(&lease.owner))).map(|_| ())
    }

    /// 원본 `tryDisableAuthCredentialIfMatches`(CAS 비활성화). `cause`는 `normalize_disabled_cause`를 거친다.
    pub fn disable_if_matches(&self, id: i64, expected_data: &str, cause: &str) -> Result<bool, String> {
        let sql = format!(
            "UPDATE auth_credentials SET disabled_cause = {}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE id = {id} AND data = {} AND disabled_cause IS NULL;\nSELECT changes() AS n;",
            q(&normalize_disabled_cause(cause)),
            q(expected_data)
        );
        Ok(self.query(&sql)?.first().and_then(|r| r.get("n")?.as_i64()) == Some(1))
    }

    /// 원본 `tryDisableAuthCredentialIfRevision`(#8095): 기대 `revision`이 일치하는 활성 행만 비활성화한다.
    /// 행이 일치하지 않으면 `Ok(false)`, 디스크 쓰기 실패는 `Err`로 돌려준다(삼키지 않는다).
    pub fn disable_if_revision(&self, id: i64, expected_revision: i64, cause: &str) -> Result<bool, String> {
        let sql = format!(
            "UPDATE auth_credentials SET disabled_cause = {}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE id = {id} AND revision = {expected_revision} AND disabled_cause IS NULL;\nSELECT changes() AS n;",
            q(&normalize_disabled_cause(cause)),
        );
        Ok(self.query(&sql)?.first().and_then(|r| r.get("n")?.as_i64()) == Some(1))
    }

    /// 원본 `deleteAuthCredential`(#8095): 이미 비활성인 행은 건드리지 않고(`disabled_cause IS NULL`),
    /// 쓰기 실패는 반드시 `Err`로 올린다.
    pub fn disable_by_id(&self, id: i64, cause: &str) -> Result<(), String> {
        let sql = format!("UPDATE auth_credentials SET disabled_cause = {}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE id = {id} AND disabled_cause IS NULL;", q(&normalize_disabled_cause(cause)));
        self.sqlite(false, &sql).map(|_| ())
    }

    /// 원본 `deleteAuthCredentialsForProvider`(#8095): 공급자의 모든 활성 행을 비활성화한다. 쓰기 실패는 `Err`.
    pub fn disable_provider(&self, provider: &str, cause: &str) -> Result<(), String> {
        let sql = format!(
            "UPDATE auth_credentials SET disabled_cause = {}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE provider = {} AND disabled_cause IS NULL;",
            q(&normalize_disabled_cause(cause)),
            q(provider),
        );
        self.sqlite(false, &sql).map(|_| ())
    }

    /// 원본 `setOAuthOrganizationNameIfUnset`(`9f14f1b213`, #8011):
    /// 갱신 임대가 이미 토큰을 커밋한 뒤, 다른 프로세스의 토큰 회전을 덮어쓰지 않고 한 트랜잭션 안에서
    /// 현재 활성 OAuth 행이 같은 `organizationId`를 갖고 `organizationName`이 비어 있을 때만 이름을 채운다.
    pub fn set_oauth_organization_name_if_unset(&self, id: i64, organization_id: &str, organization_name: &str) -> Result<bool, String> {
        let name_trimmed = organization_name.trim();
        let org_trimmed = organization_id.trim();
        if name_trimmed.is_empty() || org_trimmed.is_empty() {
            return Ok(false);
        }
        let sql = format!(
            "BEGIN IMMEDIATE;\n\
             UPDATE auth_credentials \
             SET data = json_set(data, '$.organizationName', {name}), revision = revision + 1, updated_at = {NOW_EPOCH} \
             WHERE id = {id} \
               AND disabled_cause IS NULL \
               AND credential_type = 'oauth' \
               AND json_extract(data, '$.organizationId') = {org} \
               AND COALESCE(TRIM(CAST(json_extract(data, '$.organizationName') AS TEXT)), '') = '';\n\
             SELECT changes() AS n;\n\
             COMMIT;",
            name = q(name_trimmed),
            org = q(org_trimmed),
        );
        Ok(self.query(&sql)?.first().and_then(|r| r.get("n")?.as_i64()) == Some(1))
    }

    /// 원본 `removeAuthCredentialsHard`(`/logout <공급자>`, `auth-storage.ts:8524`): 그 공급자의 행을 비활성 행까지 모두 지우고
    /// 임대·상태 캐시·사용량 캐시도 지운다. 지운 행 id.
    pub fn hard_remove_provider(&self, provider: &str) -> Result<Vec<i64>, String> {
        let p = q(provider);
        let usage_prefix = format!("usage_cache:report:{provider}:");
        let sql = format!(
            "BEGIN IMMEDIATE;\n\
             SELECT id FROM auth_credentials WHERE provider = {p} ORDER BY id ASC;\n\
             DELETE FROM oauth_refresh_leases WHERE credential_id IN (SELECT id FROM auth_credentials WHERE provider = {p});\n\
             DELETE FROM cache WHERE key IN (SELECT 'account_health:v1:local:row:' || id FROM auth_credentials WHERE provider = {p});\n\
             DELETE FROM auth_credentials WHERE provider = {p};\n\
             DELETE FROM cache WHERE substr(key, 1, {}) = {};\n\
             COMMIT;",
            usage_prefix.chars().count(),
            q(&usage_prefix)
        );
        Ok(self.query(&sql)?.into_iter().filter_map(|r| r.get("id")?.as_i64()).collect())
    }

    /// 원본 `upsertAuthCredentialForProvider`: 같은 신원(OAuth)·같은 키(API 키)의 활성 행을 갱신하고, 중복은 `replaced by newer credential`로
    /// 비활성화하고, 없으면 넣는다. 같은 신원의 비활성 행은 지운다(`#purgeSupersededDisabledRows`). 쓴 행의 id.
    pub fn upsert(&self, provider: &str, kind: &str, data: &str, identity_key: Option<&str>) -> Result<i64, String> {
        self.ensure_schema()?;
        let cond = match (kind, identity_key) {
            ("oauth", Some(ik)) => format!("credential_type = 'oauth' AND identity_key = {}", q(ik)),
            ("api_key", _) => {
                let key = serde_json::from_str::<Value>(data).ok().and_then(|v| v.get("key")?.as_str().map(str::to_string)).unwrap_or_default();
                format!("credential_type = 'api_key' AND json_extract(data, '$.key') = {}", q(&key))
            }
            _ => "0".to_string(),
        };
        let p = q(provider);
        let active = format!("provider = {p} AND disabled_cause IS NULL AND ({cond})");
        let sql = format!(
            "BEGIN IMMEDIATE;\n\
             UPDATE auth_credentials SET disabled_cause = 'replaced by newer credential', revision = revision + 1, updated_at = {NOW_EPOCH} WHERE {active} AND id <> (SELECT MIN(id) FROM auth_credentials WHERE {active});\n\
             UPDATE auth_credentials SET credential_type = {t}, data = {d}, identity_key = {ik}, revision = revision + 1, updated_at = {NOW_EPOCH} WHERE id = (SELECT MIN(id) FROM auth_credentials WHERE {active});\n\
             INSERT INTO auth_credentials (provider, credential_type, data, identity_key, revision, created_at, updated_at) SELECT {p}, {t}, {d}, {ik}, 1, {NOW_EPOCH}, {NOW_EPOCH} WHERE NOT EXISTS (SELECT 1 FROM auth_credentials WHERE {active});\n\
             DELETE FROM auth_credentials WHERE provider = {p} AND disabled_cause IS NOT NULL AND identity_key IS NOT NULL AND identity_key IN (SELECT identity_key FROM auth_credentials WHERE provider = {p} AND disabled_cause IS NULL AND identity_key IS NOT NULL);\n\
             SELECT id FROM auth_credentials WHERE {active} ORDER BY id LIMIT 1;\n\
             COMMIT;",
            t = q(kind),
            d = q(data),
            ik = q_opt(identity_key),
        );
        // 신원 없는 OAuth는 `cond`가 0이라 새로 넣은 행을 위 SELECT로 찾을 수 없다. 마지막 행을 돌려준다.
        let found = self.query(&sql)?.first().and_then(|r| r.get("id")?.as_i64());
        match found {
            Some(id) => Ok(id),
            None => Ok(self.query(&format!("SELECT id FROM auth_credentials WHERE provider = {p} AND disabled_cause IS NULL ORDER BY id DESC LIMIT 1;"))?.first().and_then(|r| r.get("id")?.as_i64()).unwrap_or(0)),
        }
    }
}

/// 원본 `AuthStorage.#withDuplicateOrganizationName`(`077c4674f6`, #8011):
/// 레거시 Codex 행이 갱신으로 `organizationId`를 얻었을 때, 같은 신원 키의 다른 활성 행이 가진
/// `organizationName`을 찾아 이어받는다(이름이 이미 있거나 `organizationId`가 없으면 `None`).
pub fn find_duplicate_organization_name(provider: &str, entries: &[AuthRow], target_id: i64, updated: &Map<String, Value>) -> Option<String> {
    if non_empty_trim(updated.get("organizationName")).is_some() {
        return None;
    }
    non_empty_trim(updated.get("organizationId"))?;
    let target_key = identity_key(provider, updated)?;
    for entry in entries {
        if entry.id == target_id || entry.kind != "oauth" {
            continue;
        }
        let Ok(Value::Object(other)) = serde_json::from_str::<Value>(&entry.data) else { continue };
        let Some(org_name) = non_empty_trim(other.get("organizationName")) else { continue };
        if identity_key(provider, &other).as_deref() == Some(target_key.as_str()) {
            return Some(org_name);
        }
    }
    None
}

/// 저장 OAuth 자격 → 요청에 쓰는 API 키 글자열(원본 `getOAuthApiKey`, `oauth/index.ts:528`, #8197).
/// GitHub Copilot·Kiro는 요청 시점에 메타데이터가 필요해 JSON, 나머지는 액세스 토큰 그대로.
pub fn oauth_api_key(provider: &str, cred: &Value) -> Option<String> {
    let access = cred.get("access")?.as_str()?;
    if !matches!(provider, "github-copilot" | "kiro") {
        return Some(access.to_string());
    }
    let mut m = Map::new();
    let mut put = |k: &str, v: Option<&Value>| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            m.insert(k.to_string(), v.clone());
        }
    };
    put("token", cred.get("access"));
    put("enterpriseUrl", cred.get("enterpriseUrl"));
    put("projectId", cred.get("projectId"));
    put("refreshToken", cred.get("refresh"));
    put("expiresAt", cred.get("expires"));
    put("email", cred.get("email"));
    put("accountId", cred.get("accountId"));
    put("profileArn", cred.get("profileArn"));
    Some(Value::Object(m).to_string())
}

/// 원본 `crypto.createHash("sha256").update(refresh).digest("hex")`.
pub fn fingerprint(refresh: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(refresh.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `normalizeDisabledCause`(`auth-storage.ts:7968`).
pub fn normalize_disabled_cause(cause: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RES: OnceLock<[Regex; 5]> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            Regex::new(r"(?i)bearer\s+[^\s,;]+").unwrap(),
            Regex::new(r"(?i)(api[_-]?key|token|secret|authorization)[=:]\s*[^\s,;]+").unwrap(),
            Regex::new(r"(?i)https?://[^\s?#]+\?[^\s]+").unwrap(),
            Regex::new(r"[\x00-\x1f\x7f]").unwrap(),
            Regex::new(r"\s+").unwrap(),
        ]
    });
    let s = res[0].replace_all(cause, "Bearer [redacted]").into_owned();
    let s = res[1].replace_all(&s, "$1=[redacted]").into_owned();
    let s = res[2].replace_all(&s, |c: &regex::Captures| c[0].split('?').next().unwrap_or("[redacted URL]").to_string()).into_owned();
    let s = res[3].replace_all(&s, " ").into_owned();
    let s = res[4].replace_all(&s, " ").into_owned();
    let s: String = s.trim().chars().take(240).collect();
    if s.is_empty() { "disabled".into() } else { s }
}

fn non_empty_trim(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// JWT 본문의 신원 식별자(원본 `extractOAuthTokenIdentifiers`, `auth-storage.ts:8054`).
fn token_identifiers(token: Option<&str>) -> Vec<String> {
    use base64::Engine;
    let mut out: Vec<String> = Vec::new();
    let Some(token) = token else { return out };
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return out;
    }
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1].trim_end_matches('=')) else { return out };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&bytes) else { return out };
    let mut push = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some(e) = payload.get("email").and_then(Value::as_str).map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()) {
        push(format!("email:{e}"));
    }
    if let Some(e) = payload.get("https://api.openai.com/profile").and_then(Value::as_object).and_then(|o| o.get("email")?.as_str()).map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()) {
        push(format!("email:{e}"));
    }
    let auth = payload.get("https://api.openai.com/auth").and_then(Value::as_object);
    let account = ["account_id", "accountId", "user_id", "sub"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .or_else(|| auth.and_then(|a| a.get("chatgpt_account_id")?.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(a) = account {
        push(format!("account:{a}"));
    }
    out
}

/// 원본 `resolveCredentialIdentityKey`(OAuth 자격): 같은 사람·조직의 로그인이 한 행으로 모이게 하는 열쇠.
pub fn identity_key(provider: &str, cred: &Map<String, Value>) -> Option<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |s: String| {
        if !ids.contains(&s) {
            ids.push(s);
        }
    };
    if let Some(a) = non_empty_trim(cred.get("accountId")) {
        add(format!("account:{a}"));
    }
    if let Some(e) = non_empty_trim(cred.get("email")).map(|e| e.to_lowercase()) {
        add(format!("email:{e}"));
    }
    if let Some(p) = non_empty_trim(cred.get("profileArn")) {
        add(format!("profile:{p}"));
    }
    for t in [cred.get("access").and_then(Value::as_str), cred.get("refresh").and_then(Value::as_str)] {
        for i in token_identifiers(t) {
            add(i);
        }
    }
    let email = ids.iter().find(|i| i.starts_with("email:")).cloned();
    let account = ids.iter().find(|i| i.starts_with("account:")).cloned();
    let key = if matches!(provider, "openai-codex" | "anthropic") && email.is_some() { email } else { account.or(email) }?;
    Some(match non_empty_trim(cred.get("organizationId")) {
        Some(org) => format!("{key}|org:{org}"),
        None => key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jwt(payload: Value) -> String {
        use base64::Engine;
        format!("h.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string()))
    }

    fn sqlite_ok() -> bool {
        Command::new("sqlite3").arg("--version").output().is_ok()
            || Command::new("python3").args(["-c", "import sqlite3"]).status().is_ok_and(|s| s.success())
    }

    fn cred(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn 신원_키는_공급자별_이메일_계정_조직_차례를_따른다() {
        let c = cred(json!({"access": "a", "refresh": "r", "expires": 1, "accountId": "acc-1", "email": "A@B.com", "organizationId": "org-9"}));
        assert_eq!(identity_key("anthropic", &c).as_deref(), Some("email:a@b.com|org:org-9"));
        assert_eq!(identity_key("github-copilot", &c).as_deref(), Some("account:acc-1|org:org-9"));
        let tok = jwt(json!({"sub": "u1", "email": "X@Y.z"}));
        let c = cred(json!({"access": tok, "refresh": "r", "expires": 1}));
        assert_eq!(identity_key("xai", &c).as_deref(), Some("account:u1"));
        assert_eq!(identity_key("kimi-code", &cred(json!({"access": "plain", "refresh": "r", "expires": 1}))), None);
        let codex = jwt(json!({"https://api.openai.com/profile": {"email": "Me@x.io"}, "https://api.openai.com/auth": {"chatgpt_account_id": "cg"}}));
        assert_eq!(identity_key("openai-codex", &cred(json!({"access": codex, "refresh": "r", "expires": 1}))).as_deref(), Some("email:me@x.io"));
        // #8007: Codex workspace rows carry organizationId = accountId and get distinct identity keys per workspace.
        assert_eq!(
            identity_key("openai-codex", &cred(json!({"access": codex, "refresh": "r", "expires": 1, "accountId": "ws-1", "organizationId": "ws-1"}))).as_deref(),
            Some("email:me@x.io|org:ws-1")
        );
        // #8011: refreshed legacy Codex row carries workspace name from duplicate named row of the same identity.
        let named_row = AuthRow {
            id: 2,
            provider: "openai-codex".into(),
            kind: "oauth".into(),
            data: json!({"access": codex, "refresh": "r2", "expires": 2, "accountId": "ws-1", "organizationId": "ws-1", "organizationName": "Acme Team"}).to_string(),
            identity_key: Some("email:me@x.io|org:ws-1".into()),
            revision: 1,
        };
        let refreshed_legacy = cred(json!({"access": codex, "refresh": "r1", "expires": 3, "accountId": "ws-1", "organizationId": "ws-1"}));
        assert_eq!(
            find_duplicate_organization_name("openai-codex", &[named_row], 1, &refreshed_legacy).as_deref(),
            Some("Acme Team")
        );
        // #8013: unavailable pin markers store and clear per storage provider.
        mark_pin_unavailable("codex-test-pin", "id:99");
        assert_eq!(unavailable_pin("codex-test-pin").as_deref(), Some("id:99"));
        clear_unavailable_pin("codex-test-pin");
        assert_eq!(unavailable_pin("codex-test-pin"), None);
    }

    #[test]
    fn 비활성_사유는_비밀을_가리고_240자로_자른다() {
        assert_eq!(normalize_disabled_cause("failed Bearer abc.def, token=xyz http://h/p?q=1&r=2 end"), "failed Bearer [redacted], token=[redacted] http://h/p end");
        assert_eq!(normalize_disabled_cause("  \n\t "), "disabled");
        assert_eq!(normalize_disabled_cause(&"가".repeat(300)).chars().count(), 240);
    }

    #[test]
    fn 새_파일에_표를_만들고_갱신_임대와_완료가_원본_규칙대로_돈다() {
        assert!(sqlite_ok(), "agent.db 쓰기에는 sqlite3 CLI가 필요하다");
        let d = tempfile::tempdir().unwrap();
        let db = AuthDb::new(&d.path().join("agent.db"));
        let c = json!({"refresh": "r1", "access": "a1", "expires": 1000, "email": "u@x.io"}).to_string();
        let id = db.upsert("anthropic", "oauth", &c, Some("email:u@x.io")).unwrap();
        assert_eq!(id, 1);
        let row = db.get_active(id).unwrap().unwrap();
        assert_eq!((row.revision, row.identity_key.as_deref()), (1, Some("email:u@x.io")));

        let now = 5_000_000;
        // 소유자 A가 잡으면 B는 busy, 임대가 만료되면 B가 잡는다.
        let LeaseClaim::Claimed { lease, .. } = db.claim_lease(id, "r1", false, "A", now, 15_000, None, 60_000).unwrap() else { panic!("claim") };
        assert_eq!(db.claim_lease(id, "r1", false, "B", now + 1, 15_000, None, 60_000).unwrap(), LeaseClaim::Busy(now + 15_000));
        let LeaseClaim::Claimed { lease: lb, .. } = db.claim_lease(id, "r1", false, "B", now + 15_001, 15_000, None, 60_000).unwrap() else { panic!("expired claim") };
        // A의 임대는 빼앗겼으므로 완료하지 못한다.
        let new = json!({"refresh": "r2", "access": "a2", "expires": 9999999999999i64, "email": "u@x.io"}).to_string();
        assert!(!db.complete_lease(&lease, "r1", &new, Some("email:u@x.io")).unwrap());
        assert!(db.complete_lease(&lb, "r1", &new, Some("email:u@x.io")).unwrap());
        let row = db.get_active(id).unwrap().unwrap();
        assert_eq!((row.revision, row.data.as_str()), (2, new.as_str()));
        assert_eq!(db.query("SELECT COUNT(*) AS n FROM oauth_refresh_leases;").unwrap()[0]["n"], 0);
        // 다른 프로세스가 이미 돌렸고 아직 신선하면 인수한다.
        assert!(matches!(db.claim_lease(id, "r1", false, "C", now, 15_000, None, 60_000).unwrap(), LeaseClaim::Adopted(_)));
        // CAS 비활성화는 옛 데이터로는 실패하고 현재 데이터로는 성공한다.
        assert!(!db.disable_if_matches(id, &c, "x").unwrap());
        assert!(db.disable_if_matches(id, &new, "oauth refresh failed: invalid_grant").unwrap());
        assert!(db.get_active(id).unwrap().is_none());
    }

    #[test]
    fn upsert는_같은_신원을_갱신하고_중복은_비활성화하며_로그아웃은_전부_끈다() {
        assert!(sqlite_ok(), "agent.db 쓰기에는 sqlite3 CLI가 필요하다");
        let d = tempfile::tempdir().unwrap();
        let db = AuthDb::new(&d.path().join("agent.db"));
        let a = json!({"refresh": "r1", "access": "a1", "expires": 1, "email": "u@x.io"}).to_string();
        let id1 = db.upsert("anthropic", "oauth", &a, Some("email:u@x.io")).unwrap();
        let b = json!({"refresh": "r2", "access": "a2", "expires": 2, "email": "u@x.io"}).to_string();
        assert_eq!(db.upsert("anthropic", "oauth", &b, Some("email:u@x.io")).unwrap(), id1);
        let other = db.upsert("anthropic", "oauth", &a, Some("email:other@x.io")).unwrap();
        assert_ne!(other, id1);
        let rows = db.list_active("anthropic").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].data.as_str(), rows[0].revision), (b.as_str(), 2));
        // 신원 없는 OAuth는 매번 새 행, API 키는 같은 키면 갱신.
        let n1 = db.upsert("kimi-code", "oauth", &a, None).unwrap();
        let n2 = db.upsert("kimi-code", "oauth", &a, None).unwrap();
        assert_ne!(n1, n2);
        let k1 = db.upsert("openrouter", "api_key", r#"{"key":"sk-1"}"#, None).unwrap();
        assert_eq!(db.upsert("openrouter", "api_key", r#"{"key":"sk-1"}"#, None).unwrap(), k1);
        assert_ne!(db.upsert("openrouter", "api_key", r#"{"key":"sk-2"}"#, None).unwrap(), k1);
        // 같은 신원으로 다시 로그인하면 비활성(교체된) 행은 지워진다.
        db.sqlite(false, &format!("UPDATE auth_credentials SET disabled_cause = 'x' WHERE id = {other};")).unwrap();
        db.upsert("anthropic", "oauth", &a, Some("email:other@x.io")).unwrap();
        assert_eq!(db.query("SELECT COUNT(*) AS n FROM auth_credentials WHERE provider = 'anthropic' AND identity_key = 'email:other@x.io';").unwrap()[0]["n"], 1);
        // 로그아웃은 비활성 행까지 모두 지우고 다른 공급자는 건드리지 않는다.
        db.sqlite(false, "INSERT INTO auth_credentials (provider, credential_type, data, disabled_cause) VALUES ('anthropic','oauth','{}','gone');").unwrap();
        let removed = db.hard_remove_provider("anthropic").unwrap();
        assert_eq!(removed.len(), 3);
        assert_eq!(db.query("SELECT COUNT(*) AS n FROM auth_credentials WHERE provider = 'anthropic';").unwrap()[0]["n"], 0);
        assert_eq!(db.list_active("openrouter").unwrap().len(), 2);
    }

    #[test]
    fn xxhash32는_bun의_값과_같다() {
        // `Bun.hash.xxHash32`로 뽑은 값: 빈 문자열, 4바이트 미만·정확히 4바이트, 16바이트 이상(블록 경로), 한글(UTF-8).
        for (text, expected) in [("", 46_947_589), ("a", 1_426_945_110), ("abcd", 2_741_253_893), ("my-session-xyz", 2_311_736_491), ("0123456789abcdefghij", 895_486_230), ("안녕하세요 한글 세션 아이디 길게길게길게", 2_762_666_269)] {
            assert_eq!(xxh32(text.as_bytes()), expected, "{text:?}");
        }
    }
}
