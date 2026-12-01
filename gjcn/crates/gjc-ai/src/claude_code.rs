//! Anthropic OAuth(Claude 구독) 요청을 Claude Code처럼 보이게 하는 값들. 원본 `providers/anthropic.ts`의 "Stealth mode" 묶음과
//! `providers/claude-code-version.ts`의 버전 해석기.
//!
//! - 버전: `GJC_CLAUDE_CODE_VERSION`(정확한 x.y.z)이 있으면 그것. 없으면 캐시(`<루트>/cache/claude-code-version.json`)와 내장 바닥값 중 높은 것.
//!   캐시가 6시간보다 오래됐으면 배경에서 배포 채널·npm 태그를 물어 갱신한다(실패해도 확인 시각은 남겨 매 요청마다 다시 묻지 않는다).
//! - 도구 이름 접두 `proxy_`, 청구 머리말(`x-anthropic-billing-header`), 시스템 지시문, 가린 `metadata.user_id`.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// 원본 `CLAUDE_CODE_BASELINE_VERSION`.
pub const BASELINE_VERSION: &str = "2.1.284";
const VERSION_ENV: &str = "GJC_CLAUDE_CODE_VERSION";
const RELEASE_CHANNEL_URL: &str =
    "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/latest";
const NPM_DIST_TAG_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-code/latest";
const REFRESH_INTERVAL_MS: u64 = 6 * 60 * 60 * 1000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

pub const ENTRYPOINT: &str = "sdk-cli";
pub const TOOL_PREFIX: &str = "proxy_";
pub const SYSTEM_INSTRUCTION: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
pub const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const BUILTIN_TOOL_NAMES: [&str; 4] = ["web_search", "code_execution", "text_editor", "computer"];

/// 원본 `applyClaudeToolPrefix`: Anthropic 내장 도구 이름(대소문자 무시)은 그대로 둔다.
pub fn apply_tool_prefix(name: &str) -> String {
    if BUILTIN_TOOL_NAMES.contains(&name.to_lowercase().as_str()) {
        return name.to_string();
    }
    format!("{TOOL_PREFIX}{name}")
}

/// 원본 `stripClaudeToolPrefix`.
pub fn strip_tool_prefix(name: &str) -> String {
    name.strip_prefix(TOOL_PREFIX).unwrap_or(name).to_string()
}

/// 원본 `mapStainlessArch(process.arch)`.
fn stainless_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64".into(),
        "aarch64" => "arm64".into(),
        "x86" => "x86".into(),
        other => format!("other::{other}"),
    }
}

/// 원본 `mapStainlessOs(process.platform)`.
fn stainless_os() -> String {
    match std::env::consts::OS {
        "macos" => "MacOS".into(),
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        "freebsd" => "FreeBSD".into(),
        other => format!("Other::{other}"),
    }
}

/// 원본 `claudeCodeHeaders`(OAuth 요청에만 붙는다).
pub fn stainless_headers() -> Vec<(&'static str, String)> {
    vec![
        ("X-Stainless-Retry-Count", "0".into()),
        ("X-Stainless-Runtime-Version", "v24.3.0".into()),
        ("X-Stainless-Package-Version", "0.74.0".into()),
        ("X-Stainless-Runtime", "node".into()),
        ("X-Stainless-Lang", "js".into()),
        ("X-Stainless-Arch", stainless_arch()),
        ("X-Stainless-Os", stainless_os()),
        ("X-Stainless-Timeout", "600".into()),
    ]
}

/// 원본 `enforcedHeaderKeys`: 모델·호출자 머리글이 덮어쓰지 못하는 키(소문자).
pub fn is_enforced_header(key: &str) -> bool {
    const KEYS: [&str; 12] = [
        "accept",
        "accept-encoding",
        "connection",
        "content-type",
        "anthropic-version",
        "anthropic-dangerous-direct-browser-access",
        "anthropic-beta",
        "user-agent",
        "x-app",
        "authorization",
        "x-api-key",
        "cf-aig-authorization",
    ];
    let k = key.to_ascii_lowercase();
    KEYS.contains(&k.as_str()) || stainless_headers().iter().any(|(name, _)| name.eq_ignore_ascii_case(&k))
}

/// 원본 `createClaudeBillingHeader`: `cch`는 청구 본문 JSON의 SHA-256 앞 5자, 빌드 꼬리는 무작위 2바이트 16진의 앞 3자.
pub fn billing_header(payload: &Value) -> String {
    let json = serde_json::to_string(payload).unwrap_or_default();
    let digest = Sha256::digest(json.as_bytes());
    let cch: String = digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..5].to_string();
    let bytes: [u8; 2] = rand::random();
    let build: String = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()[..3].to_string();
    format!("{BILLING_HEADER_PREFIX} cc_version={}.{build}; cc_entrypoint={ENTRYPOINT}; cch={cch};", version())
}

fn random_hex(n: usize) -> String {
    (0..n).map(|_| format!("{:02x}", rand::random::<u8>())).collect()
}

fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// 원본 `generateClaudeCloakingUserId`.
pub fn cloaking_user_id() -> String {
    format!("user_{}_account_{}_session_{}", random_hex(32), random_uuid(), random_uuid())
}

/// 원본 `isClaudeCloakingUserId`.
fn is_cloaking_user_id(id: &str) -> bool {
    let parts: Vec<&str> = id.splitn(2, "_account_").collect();
    let [user, rest] = parts.as_slice() else { return false };
    let Some(hash) = user.strip_prefix("user_") else { return false };
    let Some((account, session)) = rest.split_once("_session_") else { return false };
    let is_uuid = |s: &str| {
        let segs: Vec<&str> = s.split('-').collect();
        segs.len() == 5
            && segs.iter().zip([8, 4, 4, 4, 12]).all(|(seg, len)| seg.len() == len && seg.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
    };
    hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()) && is_uuid(account) && is_uuid(session)
}

/// 원본 `isClaudeJsonUserId`: `{…"session_id":"<비지 않은 문자열>"…}` 꼴.
fn is_json_user_id(id: &str) -> bool {
    if !id.starts_with('{') {
        return false;
    }
    serde_json::from_str::<Value>(id)
        .ok()
        .and_then(|v| v.as_object().and_then(|o| o.get("session_id")).and_then(Value::as_str).map(|s| !s.is_empty()))
        .unwrap_or(false)
}

/// 원본 `resolveAnthropicMetadataUserId`.
pub fn metadata_user_id(user_id: Option<&str>, oauth: bool) -> Option<String> {
    if let Some(id) = user_id
        && (!oauth || is_cloaking_user_id(id) || is_json_user_id(id))
    {
        return Some(id.to_string());
    }
    oauth.then(cloaking_user_id)
}

// ───────────────────────────── 버전 해석 ─────────────────────────────

fn parse_semver(v: &str) -> Option<[u64; 3]> {
    let mut it = v.split('.');
    let mut out = [0u64; 3];
    for slot in &mut out {
        let part = it.next()?;
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    it.next().is_none().then_some(out)
}

fn embedded_semver(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"(\d+\.\d+\.\d+)").ok()?;
    re.captures(text).map(|c| c[1].to_string())
}

struct Resolver {
    loaded: bool,
    resolved: Option<String>,
    checked_at: u64,
    inflight: bool,
}

static RESOLVER: Mutex<Resolver> = Mutex::new(Resolver { loaded: false, resolved: None, checked_at: 0, inflight: false });

/// 원본 `getClaudeCodeVersionCachePath`: `rootSubdir("cache/claude-code-version.json", "cache")`.
/// `$XDG_CACHE_HOME/gjc`가 있으면 그 아래, 아니면 설정 뿌리(`~/.gjc`) 아래.
fn cache_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok().filter(|h| h.starts_with('/'))?;
    if let Some(xdg) = std::env::var("XDG_CACHE_HOME").ok().filter(|v| !v.is_empty()) {
        let joined = PathBuf::from(xdg).join("gjc");
        if joined.exists() {
            return Some(joined.join("cache").join("claude-code-version.json"));
        }
    }
    let dir = ["GJC_CONFIG_DIR", "PI_CONFIG_DIR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && !v.split(['/', '\\']).any(|s| s == "..")))
        .unwrap_or_else(|| ".gjc".into());
    Some(PathBuf::from(home).join(dir).join("cache").join("claude-code-version.json"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn current(resolved: Option<&str>) -> String {
    let base = parse_semver(BASELINE_VERSION).unwrap_or_default();
    match resolved.and_then(|r| parse_semver(r).map(|p| (r, p))) {
        Some((r, p)) if p > base => r.to_string(),
        _ => BASELINE_VERSION.to_string(),
    }
}

/// 원본 `getClaudeCodeVersion()`.
pub fn version() -> String {
    if let Some(pinned) = std::env::var(VERSION_ENV).ok().map(|v| v.trim().to_string()).filter(|v| parse_semver(v).is_some()) {
        return pinned;
    }
    let Some(path) = cache_path() else { return BASELINE_VERSION.to_string() };
    let mut r = RESOLVER.lock().unwrap_or_else(|e| e.into_inner());
    if !r.loaded {
        r.loaded = true;
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(data) = serde_json::from_str::<Value>(&text)
            && let (Some(v), Some(at)) = (data.get("version").and_then(Value::as_str), data.get("checkedAt").and_then(Value::as_f64))
            && parse_semver(v).is_some()
            && at.is_finite()
        {
            r.resolved = Some(v.to_string());
            r.checked_at = at as u64;
        }
    }
    if !r.inflight
        && now_ms().saturating_sub(r.checked_at) >= REFRESH_INTERVAL_MS
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        r.inflight = true;
        handle.spawn(refresh(path));
    }
    current(r.resolved.as_deref())
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Option<String> {
    let resp = client.get(url).header("User-Agent", "gajae-code/claude-code-version").timeout(FETCH_TIMEOUT).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

/// 원본 `fetchLatestClaudeCodeVersion`: 배포 채널과 npm 태그 중 높은 것.
async fn latest(client: &reqwest::Client) -> Option<String> {
    let (channel, npm) = tokio::join!(fetch_text(client, RELEASE_CHANNEL_URL), fetch_text(client, NPM_DIST_TAG_URL));
    let channel = channel.and_then(|t| embedded_semver(t.trim()));
    let npm = npm
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("version").and_then(Value::as_str).and_then(embedded_semver));
    [channel, npm].into_iter().flatten().filter(|v| parse_semver(v).is_some()).max_by_key(|v| parse_semver(v).unwrap_or_default())
}

async fn refresh(path: PathBuf) {
    let found = match reqwest::Client::builder().build() {
        Ok(client) => latest(&client).await,
        Err(_) => None,
    };
    let record = {
        let mut r = RESOLVER.lock().unwrap_or_else(|e| e.into_inner());
        r.checked_at = now_ms();
        if let Some(v) = found
            && r.resolved.as_deref().and_then(parse_semver).is_none_or(|cur| parse_semver(&v).is_some_and(|n| n > cur))
        {
            r.resolved = Some(v);
        }
        r.inflight = false;
        r.resolved.clone().map(|v| serde_json::json!({"version": v, "checkedAt": r.checked_at}))
    };
    if let Some(record) = record {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, format!("{record}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 접두는_내장_도구를_건너뛰고_되돌릴_수_있다() {
        assert_eq!(apply_tool_prefix("read"), "proxy_read");
        assert_eq!(apply_tool_prefix("Web_Search"), "Web_Search");
        assert_eq!(strip_tool_prefix("proxy_read"), "read");
        assert_eq!(strip_tool_prefix("read"), "read");
    }

    #[test]
    fn 사용자_id는_oauth에서_세션_json이나_가린_꼴만_통과한다() {
        let json = r#"{"session_id":"abc"}"#;
        assert_eq!(metadata_user_id(Some(json), true).as_deref(), Some(json));
        assert_eq!(metadata_user_id(Some("plain"), false).as_deref(), Some("plain"));
        let generated = metadata_user_id(Some("plain"), true).unwrap();
        assert!(is_cloaking_user_id(&generated), "{generated}");
        assert_eq!(metadata_user_id(Some(&generated), true).as_deref(), Some(generated.as_str()));
        assert_eq!(metadata_user_id(None, false), None);
        assert!(metadata_user_id(None, true).is_some());
    }

    #[test]
    fn 청구_머리말의_cch는_본문_해시다() {
        let payload = serde_json::json!({"model": "m", "system": ["a"]});
        let header = billing_header(&payload);
        let digest = Sha256::digest(serde_json::to_string(&payload).unwrap().as_bytes());
        let cch = format!("{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2]);
        assert!(header.starts_with("x-anthropic-billing-header: cc_version="), "{header}");
        assert!(header.ends_with(&format!("; cc_entrypoint=sdk-cli; cch={};", &cch[..5])), "{header}");
    }

    #[test]
    fn 버전은_바닥값보다_낮으면_바닥값이다() {
        assert_eq!(current(Some("2.0.1")), BASELINE_VERSION);
        assert_eq!(current(Some("9.0.0")), "9.0.0");
        assert_eq!(current(Some("garbage")), BASELINE_VERSION);
        assert_eq!(parse_semver("1.2.3"), Some([1, 2, 3]));
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);
    }
}
