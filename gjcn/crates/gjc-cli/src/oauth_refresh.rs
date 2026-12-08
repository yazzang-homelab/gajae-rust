//! 저장된 OAuth 자격의 갱신 조율(원본 `AuthStorage.#refreshOAuthCredential` + `#tryOAuthCredential`의 실패 처리).
//!
//! 원본 대응:
//! - 만료 60초 전부터 갱신(`OAUTH_REFRESH_SKEW_MS`), 갱신 호출 10초 제한(`DEFAULT_OAUTH_REFRESH_TIMEOUT_MS`).
//! - 갱신 임대(`claimOAuthRefreshLease`, `agent.db` `oauth_refresh_leases`)로 같은 행을 여러 프로세스가 동시에 돌리지 않게 한다.
//!   다른 프로세스가 이미 새 토큰을 써 뒀고 아직 신선하면 그것을 받아들인다(`adopted`). 임대가 15초(`OAUTH_REFRESH_LEASE_MS`) 안에
//!   풀리지 않으면 포기한다.
//! - 성공: 갱신 결과에 이전 자격의 신원 필드를 합쳐(`authority`) 임대를 쥔 채 행을 갱신한다(`completeOAuthRefreshLease`).
//! - 실패: 30초 재생 방지 기억(`OAUTH_REFRESH_FAILURE_REPLAY_GUARD_MS`)을 남기고 임대를 풀고, 행을 다시 읽어 다른 프로세스가 돌렸거나
//!   행이 사라졌으면 처음부터 다시 풀고(최대 3번), 확정 실패(`invalid_grant` 등 정규식)면 CAS로 행을 비활성화한다. 일시 실패는 행을 건드리지 않는다.
//!
//! 원본과 다른 점: 일시 실패 뒤의 5분 임시 차단(`#markCredentialBlocked`)은 메모리 상태라 실행이 짧은 이 프로세스에서는 두지 않는다
//! (같은 프로세스가 같은 토큰으로 30초 안에 다시 두드리는 것은 재생 방지 기억이 막는다). MCP 바인딩된 자격·사용량 확인·세션 자격 선택은 없다.

use gjc_ai::oauth::{self, REFRESH_SKEW_MS, REFRESH_TIMEOUT, RefreshedOwned};
use gjc_session::auth_store::{AuthDb, AuthRow, LeaseClaim, identity_key, oauth_api_key};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 원본 `OAUTH_REFRESH_LEASE_MS`(= 갱신 제한 10초 + 5초).
const LEASE_MS: i64 = 15_000;
/// 원본 `MAX_OAUTH_RESOLUTION_RELOADS`.
const MAX_RELOADS: u32 = 3;
/// 원본 `OAUTH_REFRESH_FAILURE_REPLAY_GUARD_MS`.
const REPLAY_GUARD_MS: i64 = 30_000;
/// 갱신 결과에 이전 자격에서 이어 붙이는 신원 필드와 그 차례(원본 `authority` 객체 리터럴).
const IDENTITY_KEYS: [&str; 7] = ["accountId", "email", "projectId", "enterpriseUrl", "profileArn", "organizationId", "organizationName"];

fn owner() -> &'static str {
    static OWNER: OnceLock<String> = OnceLock::new();
    OWNER.get_or_init(|| format!("gjcn-{}-{:08x}", std::process::id(), rand_u32()))
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish() as u32
}

/// 세션에 고정한 계정(원본 `setCredentialPin`의 `{kind:"id"}`): 공급자 → 행 id. 대화형 `/login`의 계정 선택기와 `--credential`이 채운다.
pub fn pins() -> &'static Mutex<HashMap<String, i64>> {
    gjc_session::auth_store::pins()
}

/// `(행 id:갱신 토큰) → (만료 ms, 오류)`. 방금 실패한 토큰을 다시 두드리면 공급자의 재사용 탐지가 가족 전체를 폐기할 수 있다.
fn replay_memo() -> &'static Mutex<HashMap<String, (i64, String)>> {
    static MEMO: OnceLock<Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();
    MEMO.get_or_init(Default::default)
}

enum Outcome {
    Key(String),
    /// 행이 사라졌거나 다른 프로세스가 돌렸다. 저장소를 다시 읽고 처음부터.
    Reload,
    /// 이 행은 쓸 수 없다. 다음 행으로.
    Skip,
}

/// 원본 확정 실패 판정(`auth-storage.ts:7044`).
pub fn is_definitive_failure(msg: &str) -> bool {
    use regex::Regex;
    static A: OnceLock<Regex> = OnceLock::new();
    static B: OnceLock<Regex> = OnceLock::new();
    static C: OnceLock<Regex> = OnceLock::new();
    let a = A.get_or_init(|| Regex::new(r"(?i)invalid_grant|grant is invalid|invalid_token|revoked|unauthorized|expired.*refresh|refresh.*expired").unwrap());
    let b = B.get_or_init(|| Regex::new(r"\b(401|403)\b").unwrap());
    let c = C.get_or_init(|| Regex::new(r"(?i)timeout|network|fetch failed|ECONNREFUSED").unwrap());
    a.is_match(msg) || (b.is_match(msg) && !c.is_match(msg))
}

fn parse_cred(data: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(data).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn is_fresh(cred: &Map<String, Value>, now: i64) -> bool {
    cred.get("expires").and_then(Value::as_f64).is_some_and(|e| ((now + REFRESH_SKEW_MS) as f64) < e)
}

/// 갱신 결과에 이전 자격의 신원 필드를 합친다(원본 `authority`: 스프레드 뒤 `x ?? prev.x`). 키 차례를 지킨다.
pub fn merge_authority(mut refreshed: RefreshedOwned, prev: &Map<String, Value>) -> Map<String, Value> {
    for key in IDENTITY_KEYS {
        let prev_v = prev.get(key).filter(|v| !v.is_null()).cloned();
        match refreshed.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => {
                if v.is_none() {
                    *v = prev_v;
                }
            }
            None => refreshed.push((key.to_string(), prev_v)),
        }
    }
    oauth::credentials_map(refreshed)
}

/// 공급자의 저장 OAuth 자격 중 쓸 수 있는 것을 `id` 순으로 찾아 API 키를 돌려준다. 만료된 것은 갱신해 `agent.db`에 다시 쓴다.
/// 동기 훅(`gjc_session::set_oauth_refresh_hook`)이라 별도 스레드의 현재 스레드 런타임에서 돌린다(호스트의 async 문맥에서도 안전).
/// `order`가 있으면 그 행들만 그 차례로 시도한다(키 해석이 사용량 순위·막힘 거르기를 마친 후보). 비어 있으면 기본 차례다.
pub fn refresh_api_key(agent_db: &Path, provider: &str, order: &[i64]) -> Option<String> {
    let agent_dir = gjc_session::Paths::from_env().ok()?.agent_dir().to_path_buf();
    let db = AuthDb::new(agent_db);
    let provider = provider.to_string();
    let order = order.to_vec();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
        rt.block_on(resolve_in_order(&db, &agent_dir, &provider, &order))
    })
    .join()
    .ok()
    .flatten()
}

/// 사용량 조회 전의 선갱신(원본 `#fetchUsageUncached`): 행 하나를 만료가 가까우면 갱신하고 저장된 자격 JSON을 돌려준다.
/// 요청용 키 해석과 달리 세션 자격 포인터는 건드리지 않는다. 갱신하지 못하면 그 오류 문구(재생 방지 기억에 남은 것).
pub fn refresh_row_data(agent_db: &Path, provider: &str, id: i64, force: bool) -> Result<String, String> {
    const FAILED: &str = "OAuth token refresh failed";
    let agent_dir = gjc_session::Paths::from_env().map_err(|e| e.to_string())?.agent_dir().to_path_buf();
    let db = AuthDb::new(agent_db);
    let provider = provider.to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        rt.block_on(async {
            let row = db.get_active(id)?.ok_or_else(|| FAILED.to_string())?;
            let tried = parse_cred(&row.data).and_then(|c| c.get("refresh").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
            match refresh_row(&db, &agent_dir, &provider, &row, force).await {
                Outcome::Key(_) => db.get_active(id)?.map(|r| r.data).ok_or_else(|| FAILED.to_string()),
                _ => Err(replay_memo().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&format!("{id}:{tried}")).map_or_else(|| FAILED.to_string(), |(_, m)| m.clone())),
            }
        })
    })
    .join()
    .map_err(|_| FAILED.to_string())?
}

async fn resolve_in_order(db: &AuthDb, agent_dir: &Path, provider: &str, order: &[i64]) -> Option<String> {
    let mut reloads = 0;
    'reload: loop {
        let pin = pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(provider).copied();
        let mut rows: Vec<AuthRow> = db.list_active(provider).ok()?.into_iter().filter(|r| r.kind == "oauth" && pin.is_none_or(|p| r.id == p)).collect();
        // 세션 id 해시 순서에서 시작하고(원본 `#getCredentialOrder`) 세션 포인터 행·`--prefer-credential` 행을 먼저 시도한다.
        // 못 쓰이면 같은 공급자의 나머지 행으로 넘어간다.
        if order.is_empty() {
            gjc_session::auth_store::order_oauth_candidates(&mut rows, provider, |r| r.id);
        } else {
            rows.retain(|r| order.contains(&r.id));
            rows.sort_by_key(|r| order.iter().position(|id| *id == r.id));
        }
        for row in rows {
            match refresh_row(db, agent_dir, provider, &row, false).await {
                Outcome::Key(k) => {
                    gjc_session::auth_store::record_session_row(provider, row.id);
                    return Some(k);
                }
                Outcome::Reload => {
                    reloads += 1;
                    if reloads > MAX_RELOADS {
                        return None;
                    }
                    continue 'reload;
                }
                Outcome::Skip => {}
            }
        }
        return None;
    }
}

/// `force`면 아직 신선한 토큰도 갱신한다(원본 사용량 401 복구의 `expires: 0`; 임대 채택·재생 방지는 그대로).
async fn refresh_row(db: &AuthDb, agent_dir: &Path, provider: &str, row: &AuthRow, force: bool) -> Outcome {
    let Some(cred) = parse_cred(&row.data) else { return Outcome::Skip };
    let key_of = |c: &Map<String, Value>| oauth_api_key(provider, &Value::Object(c.clone()));
    if !force && is_fresh(&cred, oauth::now_ms()) {
        return key_of(&cred).map_or(Outcome::Skip, Outcome::Key);
    }
    if cred.contains_key("mcpBinding") {
        return Outcome::Skip;
    }
    let tried = cred.get("refresh").and_then(Value::as_str).unwrap_or("").to_string();
    let memo_key = format!("{}:{tried}", row.id);
    if replay_memo().lock().unwrap().get(&memo_key).is_some_and(|(exp, _)| *exp > oauth::now_ms()) {
        return Outcome::Skip;
    }
    // 임대 신청.
    let deadline = oauth::now_ms() + LEASE_MS;
    let (claimed_row, lease) = loop {
        match db.claim_lease(row.id, &tried, false, owner(), oauth::now_ms(), LEASE_MS, None, REFRESH_SKEW_MS) {
            Err(_) => return Outcome::Skip,
            Ok(LeaseClaim::Missing) => return Outcome::Reload,
            Ok(LeaseClaim::Adopted(r)) => return parse_cred(&r.data).and_then(|c| key_of(&c)).map_or(Outcome::Skip, Outcome::Key),
            Ok(LeaseClaim::Busy(exp)) => {
                let now = oauth::now_ms();
                if now >= deadline {
                    return Outcome::Skip;
                }
                tokio::time::sleep(Duration::from_millis((exp - now).clamp(1, 50) as u64)).await;
            }
            Ok(LeaseClaim::Claimed { row, lease }) => break (row, lease),
        }
    };
    let Some(cred) = parse_cred(&claimed_row.data) else {
        let _ = db.release_lease(&lease);
        return Outcome::Skip;
    };
    let tried = cred.get("refresh").and_then(Value::as_str).unwrap_or("").to_string();
    let result = match tokio::time::timeout(REFRESH_TIMEOUT, oauth::refresh_token(provider, &cred, agent_dir)).await {
        Ok(r) => r,
        Err(_) => Err(format!("OAuth token refresh timed out for provider: {provider}")),
    };
    match result {
        Ok(refreshed) => {
            let mut merged = merge_authority(refreshed, &cred);
            let data = Value::Object(merged.clone()).to_string();
            let ik = identity_key(&row.provider, &merged);
            match db.complete_lease(&lease, &tried, &data, ik.as_deref()) {
                Ok(true) => {
                    // #8011 (`077c4674f6`/`9f14f1b213`/`80a472b306`): 레거시 Codex 행이 갱신으로 `organizationId`를
                    // 얻었지만 `organizationName`이 없을 때, 같은 신원 키의 이름 있는 중복 행에서 워크스페이스 이름을
                    // 토큰을 덮어쓰지 않는 이름 전용 트랜잭션으로 이어받는다. 쓰기 실패가 나도 이미 커밋된 토큰 갱신은 성공한다.
                    if let Some(org_id) = merged.get("organizationId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                        && let Ok(active_rows) = db.list_active(&row.provider)
                        && let Some(carried_name) = gjc_session::auth_store::find_duplicate_organization_name(&row.provider, &active_rows, row.id, &merged)
                    {
                        match db.set_oauth_organization_name_if_unset(row.id, org_id, &carried_name) {
                            Ok(true) => {
                                merged.insert("organizationName".into(), Value::String(carried_name));
                            }
                            Ok(false) => {
                                // 조건이 어긋난 경우 현재 행의 실제 이름으로 맞춘다.
                                if let Ok(Some(current)) = db.get_active(row.id)
                                    && let Some(curr_map) = parse_cred(&current.data)
                                    && curr_map.get("organizationId").and_then(Value::as_str).map(str::trim) == Some(org_id)
                                    && let Some(curr_name) = curr_map.get("organizationName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                                {
                                    merged.insert("organizationName".into(), Value::String(curr_name.to_string()));
                                }
                            }
                            Err(_) => {
                                // 쓰기 실패: 커밋된 갱신 토큰은 유지하고 중복 행은 건드리지 않는다.
                            }
                        }
                    }
                    key_of(&merged).map_or(Outcome::Skip, Outcome::Key)
                }
                _ => {
                    let _ = db.release_lease(&lease);
                    Outcome::Reload
                }
            }
        }
        Err(msg) => {
            replay_memo().lock().unwrap().insert(memo_key, (oauth::now_ms() + REPLAY_GUARD_MS, msg.clone()));
            let _ = db.release_lease(&lease);
            on_failure(db, row, &claimed_row, &tried, &format!("Error: {msg}"))
        }
    }
}

/// 원본 `#tryOAuthCredential`의 catch: 다른 프로세스의 회전·행 소멸이면 다시 풀고, 확정 실패면 CAS로 비활성화한다.
fn on_failure(db: &AuthDb, row: &AuthRow, claimed: &AuthRow, tried: &str, error_msg: &str) -> Outcome {
    match db.get_active(row.id) {
        Ok(None) => return Outcome::Reload,
        Ok(Some(latest)) => {
            let latest_refresh = parse_cred(&latest.data).and_then(|c| c.get("refresh").and_then(Value::as_str).map(str::to_string));
            if latest.kind == "oauth" && latest_refresh.is_some_and(|r| r != tried) {
                return Outcome::Reload;
            }
        }
        Err(_) => return Outcome::Skip,
    }
    if !is_definitive_failure(error_msg) {
        return Outcome::Skip;
    }
    let cause = format!("oauth refresh failed: {error_msg}");
    let block_on_disable_failure = || {
        // #8095 (`7b1cb74080`): 확정 실패 뒤 디스크 비활성화 쓰기가 실패하면 프로세스 안에서 5분간 막아
        // 다른 세션이 폐기된 행을 피하게 하고, 디스크 행은 건드리지 않은 채 다음 시도로 넘긴다.
        let until = (oauth::now_ms().max(0) as u64).saturating_add(gjc_session::auth_store::DEFINITIVE_DISABLE_FAILURE_BLOCK_MS);
        gjc_session::auth_store::mark_blocked(&row.provider, "oauth", row.id, until, None);
    };
    match db.disable_if_matches(row.id, &claimed.data, &cause) {
        Ok(true) => Outcome::Skip,
        // CAS가 어긋났지만 행이 여전히 시도한 토큰을 쥐고 있으면 회전이 없었던 것이므로 id로 비활성화한다.
        Ok(false) => match db.get_active(row.id) {
            Ok(Some(l)) if parse_cred(&l.data).and_then(|c| c.get("refresh").and_then(Value::as_str).map(str::to_string)).as_deref() == Some(tried) => {
                if db.disable_by_id(row.id, &cause).is_err() {
                    block_on_disable_failure();
                }
                Outcome::Skip
            }
            _ => Outcome::Reload,
        },
        Err(_) => {
            block_on_disable_failure();
            Outcome::Skip
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    /// 응답을 차례로 내주는 모의 HTTP 서버(받은 본문 기록). 주소와 본문 목록.
    fn serve(responses: Vec<(u16, String)>) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let bodies: std::sync::Arc<Mutex<Vec<String>>> = Default::default();
        let log = bodies.clone();
        std::thread::spawn(move || {
            for (status, text) in responses {
                let Ok((mut s, _)) = listener.accept() else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { if n == 0 { break } else { continue } };
                    let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                    let cl = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= p + 4 + cl {
                        log.lock().unwrap().push(String::from_utf8_lossy(&buf[p + 4..p + 4 + cl]).into_owned());
                        break;
                    }
                }
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
            }
        });
        (base, bodies)
    }

    /// `KIMI_CODE_OAUTH_HOST`는 프로세스 전역이라 이를 쓰는 시험을 한 줄로 세운다.
    static HOST_LOCK: Mutex<()> = Mutex::new(());

    fn sqlite_ok() -> bool {
        std::process::Command::new("sqlite3").arg("--version").output().is_ok()
            || std::process::Command::new("python3").args(["-c", "import sqlite3"]).status().is_ok_and(|s| s.success())
    }

    fn seed(db: &AuthDb, provider: &str, cred: Value) -> i64 {
        db.upsert(provider, "oauth", &cred.to_string(), None).unwrap()
    }

    #[test]
    fn 확정_실패_판정은_원본_정규식과_같다() {
        for m in ["Error: Kimi token refresh failed: 400: The provided authorization grant is invalid", "invalid_grant", "token was revoked", "Refresh token expired", "refresh failed: 401", "HTTP 403 forbidden"] {
            assert!(is_definitive_failure(m), "{m}");
        }
        for m in ["Error: fetch failed: connection refused", "OAuth token refresh timed out for provider: x", "status 500", "401 network unreachable", "ECONNREFUSED 403"] {
            assert!(!is_definitive_failure(m), "{m}");
        }
    }

    #[test]
    fn 합치기는_신원_필드를_이어붙이고_키_차례를_지킨다() {
        let prev: Map<String, Value> = serde_json::from_value(json!({"refresh": "r0", "access": "a0", "expires": 1, "email": "e@x.io", "projectId": "p", "organizationName": "O"})).unwrap();
        // anthropic처럼 신원 키가 응답에 자리만 있고 값이 없는 경우: 이전 값을 채우되 자리는 그대로.
        let refreshed: RefreshedOwned = vec![("refresh".into(), Some(json!("r1"))), ("access".into(), Some(json!("a1"))), ("expires".into(), Some(json!(2))), ("accountId".into(), Some(json!("acc"))), ("email".into(), None), ("organizationId".into(), None), ("organizationName".into(), None)];
        let m = merge_authority(refreshed, &prev);
        assert_eq!(Value::Object(m).to_string(), r#"{"refresh":"r1","access":"a1","expires":2,"accountId":"acc","email":"e@x.io","organizationName":"O","projectId":"p"}"#);
    }

    // 환경 변수를 나눠 쓰는 시험끼리 await를 지나도록 잠금을 쥔다.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn 만료된_자격은_갱신해_행을_같은_모양으로_다시_쓰고_신선하면_그대로_쓴다() {
        assert!(sqlite_ok(), "agent.db 쓰기에는 sqlite3 CLI가 필요하다");
        let _host = HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let db = AuthDb::new(&d.path().join("agent.db"));
        let (base, bodies) = serve(vec![(200, r#"{"access_token":"NEW","refresh_token":"R2","expires_in":3600}"#.into())]);
        // SAFETY: `HOST_LOCK`으로 이 환경변수를 쓰는 시험을 한 번에 하나만 돌린다.
        unsafe { std::env::set_var("KIMI_CODE_OAUTH_HOST", &base) };
        let id = seed(&db, "kimi-code", json!({"access": "OLD", "refresh": "R1", "expires": 1000}));
        let key = resolve_in_order(&db, d.path(), "kimi-code", &[]).await;
        assert_eq!(key.as_deref(), Some("NEW"));
        assert_eq!(bodies.lock().unwrap().len(), 1);
        assert!(bodies.lock().unwrap()[0].contains("refresh_token=R1"));
        let row = db.get_active(id).unwrap().unwrap();
        let v: Value = serde_json::from_str(&row.data).unwrap();
        assert_eq!((v["access"].as_str(), v["refresh"].as_str(), row.revision), (Some("NEW"), Some("R2"), 2));
        assert!(row.data.find("\"access\"").unwrap() < row.data.find("\"refresh\"").unwrap(), "키 차례 access, refresh, expires");
        // 이제 신선하므로 서버를 부르지 않고 같은 키를 쓴다.
        assert_eq!(resolve_in_order(&db, d.path(), "kimi-code", &[]).await.as_deref(), Some("NEW"));
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    // 환경 변수를 나눠 쓰는 시험끼리 await를 지나도록 잠금을 쥔다.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn 확정_실패는_행을_비활성화하고_일시_실패는_건드리지_않는다() {
        assert!(sqlite_ok(), "agent.db 쓰기에는 sqlite3 CLI가 필요하다");
        let _host = HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let db = AuthDb::new(&d.path().join("agent.db"));
        let (base, bodies) = serve(vec![(400, r#"{"error_description":"The provided authorization grant is invalid"}"#.into()), (500, "boom".into())]);
        // SAFETY: `HOST_LOCK`으로 이 환경변수를 쓰는 시험을 한 번에 하나만 돌린다.
        unsafe { std::env::set_var("KIMI_CODE_OAUTH_HOST", &base) };
        let bad = seed(&db, "kimi-code", json!({"access": "A", "refresh": "BAD", "expires": 1000}));
        assert_eq!(resolve_in_order(&db, d.path(), "kimi-code", &[]).await, None);
        assert!(db.get_active(bad).unwrap().is_none(), "invalid grant는 행을 비활성화한다");
        let cause = db.query_cause(bad);
        assert_eq!(cause.as_deref(), Some("oauth refresh failed: Error: Kimi token refresh failed: 400: The provided authorization grant is invalid"));
        let ok = seed(&db, "kimi-code", json!({"access": "A", "refresh": "TRANSIENT", "expires": 1000}));
        assert_eq!(resolve_in_order(&db, d.path(), "kimi-code", &[]).await, None);
        assert!(db.get_active(ok).unwrap().is_some(), "500은 일시 실패라 행을 둔다");
        // 같은 토큰으로 곧바로 다시 두드리지 않는다(재생 방지 기억): 서버는 두 번만 받았다.
        assert_eq!(resolve_in_order(&db, d.path(), "kimi-code", &[]).await, None);
        assert_eq!(bodies.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn 신선한_자격은_서버를_부르지_않고_저장된_키를_쓴다() {
        assert!(sqlite_ok(), "agent.db 쓰기에는 sqlite3 CLI가 필요하다");
        let d = tempfile::tempdir().unwrap();
        let db = AuthDb::new(&d.path().join("agent.db"));
        // 다른 프로세스가 이미 돌려 둔 행처럼 신선하면 서버 호출 없이 키를 돌려준다(임대 인수는 `auth_store` 시험이 본다).
        let far = oauth::now_ms() + 3_600_000;
        seed(&db, "kimi-code", json!({"access": "PEER", "refresh": "RP", "expires": far}));
        assert_eq!(resolve_in_order(&db, d.path(), "kimi-code", &[]).await.as_deref(), Some("PEER"));
    }
}
