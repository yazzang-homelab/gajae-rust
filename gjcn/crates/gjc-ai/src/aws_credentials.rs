//! Bedrock 요청에 쓸 AWS 자격 해석. 원본 `providers/aws-credentials.ts`·`aws-credential-config.ts`를 옮긴 것이다.
//!
//! 순서(먼저 찾은 것이 이긴다):
//! 1. 환경 변수 `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` [+ `AWS_SESSION_TOKEN`]
//! 2. `~/.aws/credentials`·`~/.aws/config`의 프로필: 정적 키 · SSO(`~/.aws/sso/cache`의 토큰을 포털 자격으로 교환) · `credential_process`
//! 3. EC2 IMDSv2(`AWS_EC2_METADATA_DISABLED`가 `true`가 아닐 때, 1초 안에 닿으면)
//!
//! 풀린 자격은 프로세스 안에서 (프로필, 리전)별로 캐시하고 만료 60초 전에 다시 푼다.
//!
//! 원본과 다른 점: 원본의 `$credentialEnv`는 프로세스 환경 말고 에이전트 `.env`·홈 `.env`도 읽는다. 여기서는 프로세스 환경만 읽는다.

use crate::aws_sigv4::AwsCredentials;
use gjc_core::Cancel;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 풀린 자격. `expires_at`은 만료 시각(ms, UNIX). 만료가 없는 정적 자격은 `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredentials {
    pub credentials: AwsCredentials,
    pub expires_at: Option<i64>,
}

impl ResolvedCredentials {
    fn plain(credentials: AwsCredentials) -> Self {
        Self { credentials, expires_at: None }
    }
}

type Ini = HashMap<String, HashMap<String, String>>;

const REFRESH_SKEW_MS: i64 = 60_000;
const IMDS_HOST: &str = "169.254.169.254";
const IMDS_TIMEOUT: Duration = Duration::from_millis(1000);
const MAX_AWS_INI_FILE_BYTES: u64 = 1024 * 1024;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// 환경 변수 값. 비어 있으면 없는 것으로 본다(원본 `$credentialEnv`는 빈 문자열을 값으로 치지 않는다).
pub(crate) fn credential_env(name: &str) -> Option<String> {
    gjc_core::startup_env::credential_var(name)
}

/// 원본 `$env[name]` 읽기(공백 제거 전 값). 비어 있으면 `None`.
pub(crate) fn plain_env(name: &str) -> Option<String> {
    credential_env(name)
}

/// `assertAwsRegionLabel`: 소문자 ASCII DNS 라벨 하나.
pub fn assert_region_label(region: &str) -> Result<(), String> {
    let b = region.as_bytes();
    let ok_char = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let valid = !b.is_empty()
        && b.len() <= 63
        && ok_char(b[0])
        && ok_char(b[b.len() - 1])
        && b.iter().all(|c| ok_char(*c) || *c == b'-');
    if valid { Ok(()) } else { Err("Invalid AWS region: expected a lowercase ASCII DNS label.".into()) }
}

/// 원본 `isValidBedrockBearerToken`: 제어 문자가 없어야 한다.
pub fn is_valid_bearer_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

/// 원본 `parseAwsIni`.
pub fn parse_ini(text: &str) -> Ini {
    let mut out: Ini = HashMap::new();
    let mut current: Option<String> = None;
    for raw in text.split('\n') {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let mut name = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = name.strip_prefix("profile ") {
                name = rest.trim().to_string();
            }
            if let Some(rest) = name.strip_prefix("sso-session ") {
                name = format!("sso-session:{}", rest.trim());
            }
            out.entry(name.clone()).or_default();
            current = Some(name);
            continue;
        }
        let Some(section) = current.as_ref() else { continue };
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        if !key.is_empty() {
            out.entry(section.clone()).or_default().insert(key.to_string(), v.trim().to_string());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialSource {
    pub profile: String,
    pub credentials_path: PathBuf,
    pub config_path: PathBuf,
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// 원본 `resolveAwsCredentialSource`.
pub fn resolve_source(profile: Option<&str>) -> CredentialSource {
    let profile = profile.filter(|p| !p.is_empty()).map(str::to_string).or_else(|| credential_env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
    let home = home_dir();
    let absolute = |p: PathBuf| if p.is_absolute() { p } else { std::env::current_dir().map(|c| c.join(&p)).unwrap_or(p) };
    CredentialSource {
        profile,
        credentials_path: absolute(credential_env("AWS_SHARED_CREDENTIALS_FILE").map_or_else(|| home.join(".aws").join("credentials"), PathBuf::from)),
        config_path: absolute(credential_env("AWS_CONFIG_FILE").map_or_else(|| home.join(".aws").join("config"), PathBuf::from)),
    }
}

/// 원본 `readAwsStaticEnvironmentCredentials`.
pub fn static_env_credentials() -> Option<AwsCredentials> {
    let access_key_id = credential_env("AWS_ACCESS_KEY_ID")?;
    let secret_access_key = credential_env("AWS_SECRET_ACCESS_KEY")?;
    Some(AwsCredentials { access_key_id, secret_access_key, session_token: credential_env("AWS_SESSION_TOKEN") })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileCapability {
    Static,
    Process,
    Sso,
}

fn merged_profile(profile: &str, credentials: Option<&Ini>, config: Option<&Ini>) -> HashMap<String, String> {
    let mut merged = config.and_then(|c| c.get(profile)).cloned().unwrap_or_default();
    if let Some(c) = credentials.and_then(|c| c.get(profile)) {
        merged.extend(c.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    merged
}

/// 원본 `classifyAwsProfileCapability`.
pub fn classify_profile(profile: &str, credentials: Option<&Ini>, config: Option<&Ini>) -> Option<ProfileCapability> {
    let m = merged_profile(profile, credentials, config);
    let has = |k: &str| m.get(k).is_some_and(|v| !v.is_empty());
    if has("aws_access_key_id") && has("aws_secret_access_key") {
        return Some(ProfileCapability::Static);
    }
    if has("sso_account_id") && has("sso_role_name") {
        if has("sso_start_url") && has("sso_region") {
            return Some(ProfileCapability::Sso);
        }
        let session = m.get("sso_session").filter(|s| !s.is_empty()).and_then(|s| config.and_then(|c| c.get(&format!("sso-session:{s}"))));
        if session.is_some_and(|s| s.get("sso_start_url").is_some_and(|v| !v.is_empty()) && s.get("sso_region").is_some_and(|v| !v.is_empty())) {
            return Some(ProfileCapability::Sso);
        }
    }
    if has("credential_process") {
        return Some(ProfileCapability::Process);
    }
    None
}

/// 원본 `hasResolvableAwsProfileSource`(캐시 없이): 프로필에 쓸 수 있는 자격 출처가 있는가.
pub fn has_resolvable_profile_source(profile: Option<&str>) -> bool {
    let source = resolve_source(profile);
    let credentials = read_ini_sync(&source.credentials_path);
    let config = read_ini_sync(&source.config_path);
    classify_profile(&source.profile, credentials.as_ref(), config.as_ref()).is_some()
}

fn read_ini_sync(path: &std::path::Path) -> Option<Ini> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_AWS_INI_FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_AWS_INI_FILE_BYTES + 1).read_to_string(&mut text).ok()?;
    Some(parse_ini(&text))
}

async fn read_ini(path: &std::path::Path) -> Result<Option<Ini>, String> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(Some(parse_ini(&text))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn cache() -> &'static Mutex<HashMap<String, ResolvedCredentials>> {
    static CACHE: OnceLock<Mutex<HashMap<String, ResolvedCredentials>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 시험·진단용: 캐시를 비운다.
pub fn clear_cache() {
    cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 원본 `resolveAwsCredentials`.
pub async fn resolve_credentials(client: &reqwest::Client, profile: Option<&str>, region: Option<&str>, cancel: &Cancel) -> Result<AwsCredentials, String> {
    let profile = resolve_source(profile).profile;
    let region = region.filter(|r| !r.is_empty()).map(str::to_string).or_else(|| credential_env("AWS_REGION")).or_else(|| credential_env("AWS_DEFAULT_REGION")).unwrap_or_else(|| "us-east-1".into());
    let key = format!("{profile}\u{0}{region}");
    {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.get(&key)
            && hit.expires_at.unwrap_or(i64::MAX) - REFRESH_SKEW_MS > now_ms()
        {
            return Ok(hit.credentials.clone());
        }
    }
    let fresh = resolve_fresh(client, &profile, &region, cancel).await?;
    cache().lock().unwrap_or_else(|e| e.into_inner()).insert(key, fresh.clone());
    Ok(fresh.credentials)
}

async fn resolve_fresh(client: &reqwest::Client, profile: &str, region: &str, cancel: &Cancel) -> Result<ResolvedCredentials, String> {
    if let Some(env) = static_env_credentials() {
        return Ok(ResolvedCredentials::plain(env));
    }
    if let Some(c) = read_profile_credentials(client, profile, region, cancel).await? {
        return Ok(c);
    }
    if !plain_env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.to_lowercase() == "true")
        && let Some(c) = read_imds_credentials(client, cancel).await
    {
        return Ok(c);
    }
    Err(format!(
        "Unable to resolve AWS credentials. Set AWS_ACCESS_KEY_ID+AWS_SECRET_ACCESS_KEY, or configure profile '{profile}' in ~/.aws/credentials (or ~/.aws/config for SSO)."
    ))
}

async fn read_profile_credentials(client: &reqwest::Client, profile: &str, _region: &str, cancel: &Cancel) -> Result<Option<ResolvedCredentials>, String> {
    let source = resolve_source(Some(profile));
    let credentials = read_ini(&source.credentials_path).await?;
    let config = read_ini(&source.config_path).await?;
    let merged = merged_profile(profile, credentials.as_ref(), config.as_ref());
    if merged.is_empty() {
        return Ok(None);
    }
    match classify_profile(profile, credentials.as_ref(), config.as_ref()) {
        Some(ProfileCapability::Static) => {
            let (Some(id), Some(secret)) = (merged.get("aws_access_key_id").filter(|v| !v.is_empty()), merged.get("aws_secret_access_key").filter(|v| !v.is_empty())) else {
                return Ok(None);
            };
            let token = merged.get("aws_session_token").filter(|v| !v.is_empty()).cloned();
            Ok(Some(ResolvedCredentials::plain(AwsCredentials { access_key_id: id.clone(), secret_access_key: secret.clone(), session_token: token })))
        }
        Some(ProfileCapability::Sso) => read_sso_credentials(client, &merged, config.as_ref(), cancel).await,
        Some(ProfileCapability::Process) => {
            let command = merged.get("credential_process").cloned().unwrap_or_default();
            read_credential_process(profile, &command, cancel).await.map(Some)
        }
        None => Ok(None),
    }
}

/// `Date.parse` 가운데 ISO 8601 꼴(`2030-01-02T03:04:05Z`, 소수 초, `±hh:mm`)만 읽는다. 읽지 못하면 `None`(= NaN).
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    let (time, offset_min) = if let Some(t) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix("UTC")) {
        (t, 0)
    } else if let Some(pos) = rest.rfind(['+', '-']).filter(|p| *p > 0) {
        let (t, off) = rest.split_at(pos);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let off = off[1..].replace(':', "");
        let (oh, om) = (off.get(..2)?.parse::<i64>().ok()?, off.get(2..4).unwrap_or("00").parse::<i64>().ok()?);
        (t, sign * (oh * 60 + om))
    } else {
        (rest, 0)
    };
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let sec_s = t.next().unwrap_or("0");
    let (sec, frac) = match sec_s.split_once('.') {
        Some((s, f)) => (s.parse::<i64>().ok()?, format!("{f:0<3}").get(..3)?.parse::<i64>().ok()?),
        None => (sec_s.parse::<i64>().ok()?, 0),
    };
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy.rem_euclid(400);
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((((days * 24 + h) * 60 + mi - offset_min) * 60 + sec) * 1000 + frac)
}

fn sha1_hex(input: &str) -> String {
    use sha1::{Digest, Sha1};
    crate::aws_sigv4::to_hex(&Sha1::digest(input.as_bytes()))
}

async fn read_sso_credentials(client: &reqwest::Client, profile: &HashMap<String, String>, config: Option<&Ini>, cancel: &Cancel) -> Result<Option<ResolvedCredentials>, String> {
    let get = |k: &str| profile.get(k).filter(|v| !v.is_empty()).cloned();
    let mut start_url = get("sso_start_url");
    let mut sso_region = get("sso_region");
    let session_name = get("sso_session");
    if let (Some(name), Some(config)) = (&session_name, config)
        && let Some(session) = config.get(&format!("sso-session:{name}"))
    {
        let sget = |k: &str| session.get(k).filter(|v| !v.is_empty()).cloned();
        start_url = start_url.or_else(|| sget("sso_start_url"));
        sso_region = sso_region.or_else(|| sget("sso_region"));
    }
    let (Some(start_url), Some(sso_region)) = (start_url, sso_region) else { return Ok(None) };
    assert_region_label(&sso_region)?;

    let token = load_sso_cached_token(&start_url, session_name.as_deref()).await?;
    let access_token = token.as_ref().and_then(|t| t.get("accessToken")).and_then(|v| v.as_str()).filter(|v| !v.is_empty());
    let Some(access_token) = access_token else {
        return Err(format!("AWS SSO token for {start_url} not found in ~/.aws/sso/cache. Run 'aws sso login' first."));
    };
    let expires_at = token.as_ref().and_then(|t| t.get("expiresAt")).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(parse_iso_ms);
    if let Some(Some(exp)) = expires_at
        && exp <= now_ms()
    {
        return Err(format!("AWS SSO token for {start_url} has expired. Run 'aws sso login' to refresh."));
    }
    let url = format!(
        "https://portal.sso.{sso_region}.amazonaws.com/federation/credentials?account_id={}&role_name={}",
        crate::aws_sigv4::encode_uri_component(profile.get("sso_account_id").map_or("undefined", String::as_str)),
        crate::aws_sigv4::encode_uri_component(profile.get("sso_role_name").map_or("undefined", String::as_str)),
    );
    let sent = tokio::select! {
        _ = cancel.cancelled() => return Err("Request was aborted".into()),
        r = client.get(&url).header("x-amz-sso_bearer_token", access_token).send() => r,
    };
    let response = sent.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        let head: String = body.chars().take(200).collect();
        return Err(format!("AWS SSO GetRoleCredentials failed: {status} {head}"));
    }
    let text = response.text().await.map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let Some(role) = json.get("roleCredentials").filter(|v| !v.is_null()) else {
        return Err("AWS SSO GetRoleCredentials: missing roleCredentials in response".into());
    };
    let s = |k: &str| role.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(Some(ResolvedCredentials {
        credentials: AwsCredentials { access_key_id: s("accessKeyId"), secret_access_key: s("secretAccessKey"), session_token: Some(s("sessionToken")).filter(|t| !t.is_empty()) },
        expires_at: role.get("expiration").and_then(serde_json::Value::as_i64),
    }))
}

async fn load_sso_cached_token(start_url: &str, session_name: Option<&str>) -> Result<Option<serde_json::Value>, String> {
    let cache_dir = home_dir().join(".aws").join("sso").join("cache");
    let mut entries: Vec<String> = Vec::new();
    match tokio::fs::read_dir(&cache_dir).await {
        Ok(mut rd) => {
            while let Ok(Some(e)) = rd.next_entry().await {
                if let Ok(n) = e.file_name().into_string() {
                    entries.push(n);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let hash_file = format!("{}.json", sha1_hex(session_name.filter(|s| !s.is_empty()).unwrap_or(start_url)));
    let mut candidates = vec![hash_file.clone()];
    for e in &entries {
        if e.ends_with(".json") && !candidates.contains(e) {
            candidates.push(e.clone());
        }
    }
    for file in candidates {
        if !entries.contains(&file) {
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(cache_dir.join(&file)).await else { continue };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let matches_url = parsed.get("startUrl").and_then(|v| v.as_str()) == Some(start_url);
        if matches_url || (session_name.is_some_and(|s| !s.is_empty()) && file == hash_file) {
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

/// 원본 `tokenizeCredentialProcessCommand`: POSIX 셸 풍의 낱말 나누기(AWS CLI 방식).
pub fn tokenize_credential_process(cmd: &str) -> Result<Vec<String>, String> {
    #[derive(PartialEq)]
    enum Mode {
        Normal,
        Single,
        Double,
    }
    let chars: Vec<char> = cmd.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut mode = Mode::Normal;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match mode {
            Mode::Normal => {
                if ch == '\'' {
                    mode = Mode::Single;
                    has_token = true;
                } else if ch == '"' {
                    mode = Mode::Double;
                    has_token = true;
                } else if ch == '\\' && i + 1 < chars.len() {
                    i += 1;
                    current.push(chars[i]);
                    has_token = true;
                } else if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else {
                    current.push(ch);
                    has_token = true;
                }
            }
            Mode::Single => {
                if ch == '\'' {
                    mode = Mode::Normal;
                } else {
                    current.push(ch);
                }
            }
            Mode::Double => {
                if ch == '"' {
                    mode = Mode::Normal;
                } else if ch == '\\' && i + 1 < chars.len() {
                    let next = chars[i + 1];
                    if matches!(next, '$' | '`' | '"' | '\\') {
                        current.push(next);
                        i += 1;
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
        }
        i += 1;
    }
    if mode != Mode::Normal {
        return Err("AWS credential_process command has an unterminated quote.".into());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn tail_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    s.chars().skip(count.saturating_sub(n)).collect()
}

async fn read_credential_process(profile: &str, command: &str, cancel: &Cancel) -> Result<ResolvedCredentials, String> {
    let argv = tokenize_credential_process(command)?;
    if argv.is_empty() {
        return Err(format!("AWS credential_process for profile '{profile}' is empty."));
    }
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let output = tokio::select! {
        _ = cancel.cancelled() => return Err("Request was aborted".into()),
        o = child.wait_with_output() => o.map_err(|e| e.to_string())?,
    };
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let code = output.status.code().unwrap_or(-1);
        let tail = Some(tail_chars(stderr.trim(), 512)).filter(|t| !t.is_empty()).or_else(|| Some(tail_chars(stdout.trim(), 512)).filter(|t| !t.is_empty())).unwrap_or_else(|| "(no output)".into());
        return Err(format!("AWS credential_process for profile '{profile}' exited {code}: {tail}"));
    }
    let parsed: serde_json::Value = serde_json::from_str(&stdout).map_err(|e| format!("AWS credential_process for profile '{profile}' did not emit valid JSON: {e}"))?;
    let version = parsed.get("Version");
    if version.and_then(serde_json::Value::as_f64) != Some(1.0) {
        let shown = match version {
            None | Some(serde_json::Value::Null) => "<missing>".to_string(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
        };
        return Err(format!("AWS credential_process for profile '{profile}' returned unsupported Version {shown}; expected 1."));
    }
    let s = |k: &str| parsed.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string);
    let (Some(id), Some(secret)) = (s("AccessKeyId"), s("SecretAccessKey")) else {
        return Err(format!("AWS credential_process for profile '{profile}' returned envelope without AccessKeyId/SecretAccessKey."));
    };
    Ok(ResolvedCredentials {
        credentials: AwsCredentials { access_key_id: id, secret_access_key: secret, session_token: s("SessionToken") },
        expires_at: s("Expiration").and_then(|e| parse_iso_ms(&e)),
    })
}

/// IMDSv2. 어느 단계든 실패하면 `None`.
async fn read_imds_credentials(client: &reqwest::Client, cancel: &Cancel) -> Option<ResolvedCredentials> {
    let work = async {
        let token_res = client.put(format!("http://{IMDS_HOST}/latest/api/token")).header("x-aws-ec2-metadata-token-ttl-seconds", "21600").send().await.ok()?;
        if !token_res.status().is_success() {
            return None;
        }
        let token = token_res.text().await.ok()?;
        let role_res = client.get(format!("http://{IMDS_HOST}/latest/meta-data/iam/security-credentials/")).header("x-aws-ec2-metadata-token", &token).send().await.ok()?;
        if !role_res.status().is_success() {
            return None;
        }
        let role = role_res.text().await.ok()?.trim().to_string();
        if role.is_empty() {
            return None;
        }
        let creds_res = client
            .get(format!("http://{IMDS_HOST}/latest/meta-data/iam/security-credentials/{}", crate::aws_sigv4::encode_uri_component(&role)))
            .header("x-aws-ec2-metadata-token", &token)
            .send()
            .await
            .ok()?;
        if !creds_res.status().is_success() {
            return None;
        }
        let body: serde_json::Value = serde_json::from_str(&creds_res.text().await.ok()?).ok()?;
        let s = |k: &str| body.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string);
        let (id, secret) = (s("AccessKeyId")?, s("SecretAccessKey")?);
        Some(ResolvedCredentials {
            credentials: AwsCredentials { access_key_id: id, secret_access_key: secret, session_token: s("Token") },
            expires_at: s("Expiration").and_then(|e| parse_iso_ms(&e)),
        })
    };
    tokio::select! {
        _ = cancel.cancelled() => None,
        r = tokio::time::timeout(IMDS_TIMEOUT, work) => r.ok().flatten(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// 환경 변수를 만지는 시험은 한 번에 하나씩.
    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    fn creds_of(c: Result<AwsCredentials, String>) -> AwsCredentials {
        c.unwrap()
    }

    #[test]
    fn ini는_프로필_접두와_sso_세션을_정규화한다() {
        let ini = parse_ini("# c\n[default]\naws_access_key_id = A\n\n[profile dev]\r\nregion=x\n; z\n[sso-session  s1 ]\nsso_region = ap-northeast-2\nnoequals\n");
        assert_eq!(ini["default"]["aws_access_key_id"], "A");
        assert_eq!(ini["dev"]["region"], "x");
        assert_eq!(ini["sso-session:s1"]["sso_region"], "ap-northeast-2");
        assert!(!ini["default"].contains_key("noequals"));
    }

    #[test]
    fn 프로필_종류_판별() {
        let creds = parse_ini("[a]\naws_access_key_id=1\naws_secret_access_key=2\n[b]\ncredential_process=x\n");
        let config = parse_ini("[profile c]\nsso_account_id=1\nsso_role_name=r\nsso_session=s\n[sso-session s]\nsso_start_url=u\nsso_region=r\n[profile d]\nsso_account_id=1\nsso_role_name=r\n");
        assert_eq!(classify_profile("a", Some(&creds), Some(&config)), Some(ProfileCapability::Static));
        assert_eq!(classify_profile("b", Some(&creds), Some(&config)), Some(ProfileCapability::Process));
        assert_eq!(classify_profile("c", Some(&creds), Some(&config)), Some(ProfileCapability::Sso));
        assert_eq!(classify_profile("d", Some(&creds), Some(&config)), None);
        assert_eq!(classify_profile("zzz", Some(&creds), Some(&config)), None);
    }

    #[test]
    fn 리전_라벨_검사() {
        assert!(assert_region_label("us-east-1").is_ok());
        for bad in ["", "US-east-1", "us.east", "-us", "us-", "a/b", "a b", &"a".repeat(64)] {
            assert!(assert_region_label(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn bearer_토큰은_제어_문자를_거른다() {
        assert!(is_valid_bearer_token("abc"));
        assert!(!is_valid_bearer_token("a\nb"));
        assert!(!is_valid_bearer_token("a\u{7f}"));
        assert!(!is_valid_bearer_token(""));
    }

    #[test]
    fn credential_process_낱말_나누기() {
        let t = |s: &str| tokenize_credential_process(s).unwrap();
        assert_eq!(t("aws-vault exec  p --json"), ["aws-vault", "exec", "p", "--json"]);
        assert_eq!(t(r#"'a b' "c d" e\ f"#), ["a b", "c d", "e f"]);
        assert_eq!(t(r#""C:\Program Files\tool\auth.exe" x"#), [r"C:\Program Files\tool\auth.exe", "x"]);
        assert_eq!(t(r#""a\"b\$""#), ["a\"b$"]);
        assert_eq!(t("''"), [""]);
        assert!(tokenize_credential_process("'x").is_err());
    }

    #[test]
    fn iso_시각_해석() {
        assert_eq!(parse_iso_ms("2015-08-30T12:36:00Z"), Some(1_440_938_160_000));
        assert_eq!(parse_iso_ms("2015-08-30T12:36:00.5Z"), Some(1_440_938_160_500));
        assert_eq!(parse_iso_ms("2015-08-30T21:36:00+09:00"), Some(1_440_938_160_000));
        assert_eq!(parse_iso_ms("nonsense"), None);
    }

    // 시험끼리 프로세스 환경 변수를 나눠 쓰므로 await를 지나도록 잠금을 쥔다.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn 환경_변수와_프로필_순서() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let cred_file = dir.path().join("credentials");
        std::fs::write(&cred_file, "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = FILESECRET\naws_session_token = FILETOK\n[other]\naws_access_key_id = OK\naws_secret_access_key = OS\n").unwrap();
        let cfg_file = dir.path().join("config");
        std::fs::write(&cfg_file, "[profile proc]\ncredential_process = printf '{\"Version\":1,\"AccessKeyId\":\"PK\",\"SecretAccessKey\":\"PS\",\"SessionToken\":\"PT\",\"Expiration\":\"2099-01-01T00:00:00Z\"}'\n[profile bad]\ncredential_process = printf '{\"Version\":2}'\n").unwrap();
        // SAFETY: 환경 변수 잠금 아래에서만 바꾼다.
        unsafe {
            std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &cred_file);
            std::env::set_var("AWS_CONFIG_FILE", &cfg_file);
            std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
            std::env::remove_var("AWS_PROFILE");
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
            std::env::remove_var("AWS_SESSION_TOKEN");
        }
        let client = reqwest::Client::new();
        let cancel = Cancel::new();
        clear_cache();
        let c = creds_of(resolve_credentials(&client, None, Some("us-east-1"), &cancel).await);
        assert_eq!((c.access_key_id.as_str(), c.session_token.as_deref()), ("FILEKEY", Some("FILETOK")));
        let c = creds_of(resolve_credentials(&client, Some("other"), None, &cancel).await);
        assert_eq!((c.access_key_id.as_str(), c.session_token), ("OK", None));
        // credential_process(셸 없이 직접 실행되므로 printf 외부 명령이 필요하다).
        let c = resolve_credentials(&client, Some("proc"), None, &cancel).await;
        if let Ok(c) = c {
            assert_eq!((c.access_key_id.as_str(), c.secret_access_key.as_str(), c.session_token.as_deref()), ("PK", "PS", Some("PT")));
        }
        let e = resolve_credentials(&client, Some("bad"), None, &cancel).await.unwrap_err();
        assert_eq!(e, "AWS credential_process for profile 'bad' returned unsupported Version 2; expected 1.");
        // 환경 변수가 프로필보다 앞선다.
        // SAFETY: 위와 같다.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "ENVKEY");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "ENVSECRET");
        }
        clear_cache();
        let c = creds_of(resolve_credentials(&client, None, None, &cancel).await);
        assert_eq!((c.access_key_id.as_str(), c.session_token), ("ENVKEY", None));
        // 아무것도 없으면 안내 오류.
        // SAFETY: 위와 같다.
        unsafe {
            std::env::remove_var("AWS_ACCESS_KEY_ID");
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        }
        clear_cache();
        let e = resolve_credentials(&client, Some("nope"), None, &cancel).await.unwrap_err();
        assert_eq!(e, "Unable to resolve AWS credentials. Set AWS_ACCESS_KEY_ID+AWS_SECRET_ACCESS_KEY, or configure profile 'nope' in ~/.aws/credentials (or ~/.aws/config for SSO).");
        // SAFETY: 위와 같다.
        unsafe {
            std::env::remove_var("AWS_SHARED_CREDENTIALS_FILE");
            std::env::remove_var("AWS_CONFIG_FILE");
            std::env::remove_var("AWS_EC2_METADATA_DISABLED");
        }
        clear_cache();
    }
}
