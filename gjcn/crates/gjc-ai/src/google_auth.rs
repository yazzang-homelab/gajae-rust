//! Vertex AI의 인증·목적지 해석. 원본 `providers/google-auth.ts`(ADC 자격 해석과 토큰 교환)와 `providers/google-vertex.ts`의
//! `resolveApiKey`·`resolveProject`·`resolveLocation`.
//!
//! 자격 출처(우선순위): `GOOGLE_APPLICATION_CREDENTIALS` 파일(`service_account`: RS256 JWT 교환, `authorized_user`: 갱신 토큰 교환,
//! `external_account`: 파일·URL·실행 파일 출처의 주제 토큰 → STS 교환 → 선택적 서비스 계정 가장) → 사용자 ADC 파일
//! (`~/.config/gcloud/application_default_credentials.json`) → GCE/Cloud Run 메타데이터 서버. 토큰은 출처별로 캐시하고
//! 만료 `GOOGLE_VERTEX_REFRESH_SKEW_MS`(기본 60초) 전에 다시 받는다.
//!
//! 원본과 다른 점: 같은 갱신의 동시 호출 합치기(`inflight`)가 없다. 환경 변수는 프로세스 환경만 읽는다(원본은 `cwd/.env`를
//! 믿지 않는 `$credentialEnv`; 이 구현은 `.env` 병합 자체가 없다).

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use gjc_core::{StreamOptions, now_ms};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use crate::google::VertexTarget;

const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
const ID_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:id_token";
const JWT_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:jwt";
const SAML_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:saml2";
const DEFAULT_IMPERSONATION_LIFETIME_SEC: u64 = 3600;
const DEFAULT_EXECUTABLE_TIMEOUT_MS: u64 = 30_000;

/// 토큰을 주고받는 주소. 운영에서는 [`Endpoints::google`]이고, 시험에서만 모의 서버를 가리킨다.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub oauth_token_url: String,
    pub sts_token_url: String,
    pub metadata_token_url: String,
}

impl Endpoints {
    pub fn google() -> Self {
        Self {
            oauth_token_url: "https://oauth2.googleapis.com/token".into(),
            sts_token_url: "https://sts.googleapis.com/v1/token".into(),
            metadata_token_url: "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token".into(),
        }
    }
}

/// 출처 키 → (토큰, 만료 시각 ms).
static TOKEN_CACHE: LazyLock<Mutex<HashMap<String, (String, u64)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn refresh_skew_ms() -> u64 {
    env_nonempty("GOOGLE_VERTEX_REFRESH_SKEW_MS").and_then(|v| v.trim().parse::<f64>().ok()).filter(|n| n.is_finite() && *n > 0.0).map_or(60_000, |n| n as u64)
}

/// `^[a-z0-9-]+$`: 지역 이름표만 호스트에 넣는다(토큰이 구글 밖으로 새지 않게).
pub fn is_valid_vertex_location(location: &str) -> bool {
    !location.is_empty() && location.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 원본 `resolveApiKey`: 에이전트 루프에서 새어 나온 `<authenticated>`·`N/A` 같은 자리표시는 키로 쓰지 않는다.
fn resolve_api_key(option_key: Option<&str>) -> Option<String> {
    option_key.filter(|k| !k.is_empty() && !k.starts_with('<') && *k != "N/A").map(str::to_string).or_else(|| gjc_core::startup_env::credential_var("GOOGLE_CLOUD_API_KEY"))
}

fn resolve_project() -> Result<String, String> {
    env_nonempty("GOOGLE_CLOUD_PROJECT")
        .or_else(|| env_nonempty("GCLOUD_PROJECT"))
        .ok_or_else(|| "Vertex AI requires a project ID. Set GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT or pass project in options.".to_string())
}

fn resolve_location() -> Result<String, String> {
    let location = env_nonempty("GOOGLE_CLOUD_LOCATION").ok_or_else(|| "Vertex AI requires a location. Set GOOGLE_CLOUD_LOCATION or pass location in options.".to_string())?;
    if !is_valid_vertex_location(&location) {
        return Err(format!(
            "Invalid Vertex AI location {}. Expected a region label such as \"us-central1\" or \"global\".",
            serde_json::to_string(&location).unwrap_or_default()
        ));
    }
    Ok(location)
}

/// 원본 `google-vertex.ts`의 `prepare`: API 키가 있으면 키로, 없으면 프로젝트·위치·ADC 토큰으로 목적지를 정한다.
pub async fn resolve_vertex_target(client: &reqwest::Client, option_key: Option<&str>, _options: &StreamOptions) -> Result<VertexTarget, String> {
    if let Some(key) = resolve_api_key(option_key) {
        return Ok(VertexTarget::ApiKey(key));
    }
    let project = resolve_project()?;
    let location = resolve_location()?;
    let token = get_access_token(client, &Endpoints::google()).await?;
    Ok(VertexTarget::Bearer { token, project, location })
}

// ---------------------------------------------------------------------------------------------------------------------
// 자격 파일

#[derive(Debug, Clone)]
enum Credentials {
    ServiceAccount { client_email: String, private_key: String, private_key_id: Option<String> },
    AuthorizedUser { client_id: String, client_secret: String, refresh_token: String },
    ExternalAccount(Box<Value>),
}

fn nonempty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn subject_format_ok(v: &Value) -> bool {
    let Some(obj) = v.as_object() else { return false };
    match obj.get("type") {
        None => {}
        Some(Value::String(t)) if t == "text" || t == "json" => {}
        _ => return false,
    }
    if obj.get("subject_token_field_name").is_some_and(|f| f.as_str().is_none_or(|s| s.trim().is_empty())) {
        return false;
    }
    obj.get("type").and_then(Value::as_str) != Some("json") || nonempty_str(v, "subject_token_field_name").is_some()
}

fn credential_source_ok(v: &Value) -> bool {
    let Some(obj) = v.as_object() else { return false };
    let format_ok = |v: &Value| v.get("format").is_none_or(subject_format_ok);
    if obj.contains_key("file") {
        return nonempty_str(v, "file").is_some() && format_ok(v);
    }
    if obj.contains_key("url") {
        if nonempty_str(v, "url").is_none() || !format_ok(v) {
            return false;
        }
        return match obj.get("headers") {
            None => true,
            Some(h) => h.as_object().is_some_and(|m| m.values().all(Value::is_string)),
        };
    }
    if let Some(exe) = obj.get("executable") {
        if !exe.is_object() || nonempty_str(exe, "command").is_none() {
            return false;
        }
        if exe.get("timeout_millis").is_some_and(|t| !t.is_number()) {
            return false;
        }
        return exe.get("output_file").is_none_or(Value::is_string);
    }
    false
}

/// 원본 `isSupportedAdcFileCredentials`.
fn parse_credentials(v: &Value) -> Option<Credentials> {
    if !v.is_object() {
        return None;
    }
    match v.get("type").and_then(Value::as_str)? {
        "service_account" => Some(Credentials::ServiceAccount {
            client_email: nonempty_str(v, "client_email")?.to_string(),
            private_key: nonempty_str(v, "private_key")?.to_string(),
            private_key_id: v.get("private_key_id").and_then(Value::as_str).map(str::to_string),
        }),
        "authorized_user" => Some(Credentials::AuthorizedUser {
            client_id: nonempty_str(v, "client_id")?.to_string(),
            client_secret: nonempty_str(v, "client_secret")?.to_string(),
            refresh_token: nonempty_str(v, "refresh_token")?.to_string(),
        }),
        "external_account" => {
            (nonempty_str(v, "audience").is_some() && nonempty_str(v, "subject_token_type").is_some() && v.get("credential_source").is_some_and(credential_source_ok))
                .then(|| Credentials::ExternalAccount(Box::new(v.clone())))
        }
        _ => None,
    }
}

fn read_json_file(path: &str) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn user_adc_path() -> String {
    let home = env_nonempty("HOME").unwrap_or_default();
    format!("{home}/.config/gcloud/application_default_credentials.json")
}

/// 원본 `loadAdcCredentials`.
fn load_credentials() -> Result<Option<(String, Credentials)>, String> {
    if let Some(path) = gjc_core::startup_env::credential_var("GOOGLE_APPLICATION_CREDENTIALS") {
        let value = read_json_file(&path)?;
        if let Some(creds) = value.as_ref().and_then(parse_credentials) {
            return Ok(Some((format!("gac:{path}"), creds)));
        }
        if let Some(kind) = value.as_ref().and_then(|v| v.get("type")).and_then(Value::as_str)
            && !matches!(kind, "service_account" | "authorized_user" | "external_account")
        {
            return Err(format!("Unsupported Google credential type \"{kind}\""));
        }
        return Err(format!("GOOGLE_APPLICATION_CREDENTIALS does not contain supported credentials: {path}"));
    }
    let path = user_adc_path();
    Ok(read_json_file(&path).ok().flatten().as_ref().and_then(parse_credentials).map(|c| (format!("user:{path}"), c)))
}

// ---------------------------------------------------------------------------------------------------------------------
// 토큰 교환

/// `application/x-www-form-urlencoded`(JS `URLSearchParams`): 영숫자와 `*-._`만 그대로, 공백은 `+`.
pub(crate) fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str, out: &mut String) {
        for b in s.bytes() {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        enc(k, &mut out);
        out.push('=');
        enc(v, &mut out);
    }
    out
}

struct Token {
    access_token: String,
    expires_in: u64,
}

fn parse_token(v: &Value) -> Result<Token, String> {
    let access_token = v.get("access_token").and_then(Value::as_str).unwrap_or_default().to_string();
    let expires_in = v.get("expires_in").and_then(Value::as_f64).filter(|n| n.is_finite()).map_or(0, |n| n.max(0.0) as u64);
    Ok(Token { access_token, expires_in })
}

async fn post_for_token(client: &reqwest::Client, url: &str, form: &[(&str, &str)]) -> Result<Token, String> {
    let resp = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(form))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("Google OAuth token exchange failed ({}): {detail}", status.as_u16()));
    }
    parse_token(&json_body(resp).await?)
}

async fn json_body(resp: reqwest::Response) -> Result<Value, String> {
    let text = resp.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 원본 `signJwtRs256`: PEM(PKCS#8) 개인 키로 RS256 서명.
fn sign_jwt_rs256(claims: &Value, private_key_pem: &str, key_id: Option<&str>) -> Result<String, String> {
    let mut header = json!({"alg": "RS256", "typ": "JWT"});
    if let Some(kid) = key_id.filter(|k| !k.is_empty()) {
        header["kid"] = json!(kid);
    }
    let payload = format!("{}.{}", b64url(header.to_string().as_bytes()), b64url(claims.to_string().as_bytes()));
    let body: String = private_key_pem
        .lines()
        .filter(|l| !l.trim_start().starts_with("-----"))
        .flat_map(|l| l.split_whitespace())
        .collect();
    if body.is_empty() {
        return Err("Invalid PEM: empty body".into());
    }
    let der = STANDARD.decode(body.as_bytes()).map_err(|e| e.to_string())?;
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|e| format!("Invalid private key: {e}"))?;
    let mut signature = vec![0u8; key.public().modulus_len()];
    key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), payload.as_bytes(), &mut signature).map_err(|e| e.to_string())?;
    Ok(format!("{payload}.{}", b64url(&signature)))
}

fn extract_subject_token(raw: &str, format: Option<&Value>, origin: &str) -> Result<String, String> {
    let token: Option<String> = if format.and_then(|f| f.get("type")).and_then(Value::as_str) == Some("json") {
        let field = format.and_then(|f| nonempty_str(f, "subject_token_field_name"));
        let Some(field) = field else {
            return Err(format!("external_account credential_source {origin}: json format requires subject_token_field_name"));
        };
        let parsed: Value = serde_json::from_str(raw).map_err(|_| format!("external_account credential_source {origin}: subject token is not valid JSON"))?;
        parsed.get(field).and_then(Value::as_str).map(str::to_string)
    } else {
        Some(raw.trim().to_string())
    };
    token.filter(|t| !t.is_empty()).ok_or_else(|| format!("external_account credential_source {origin}: subject token is empty"))
}

async fn read_subject_token_from_executable(creds: &Value, exe: &Value) -> Result<String, String> {
    if gjc_core::startup_env::credential_var("GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES").as_deref() != Some("1") {
        return Err("external_account executable credential_source requires GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1".into());
    }
    let command = exe.get("command").and_then(Value::as_str).unwrap_or_default();
    let mut argv = command.split_whitespace();
    let Some(program) = argv.next() else { return Err("external_account executable credential_source: command is empty".into()) };
    let timeout_ms = exe.get("timeout_millis").and_then(Value::as_u64).unwrap_or(DEFAULT_EXECUTABLE_TIMEOUT_MS);
    let output_file = exe.get("output_file").and_then(Value::as_str).filter(|s| !s.is_empty());
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(argv)
        .env("GOOGLE_EXTERNAL_ACCOUNT_AUDIENCE", creds.get("audience").and_then(Value::as_str).unwrap_or_default())
        .env("GOOGLE_EXTERNAL_ACCOUNT_TOKEN_TYPE", creds.get("subject_token_type").and_then(Value::as_str).unwrap_or_default())
        .env("GOOGLE_EXTERNAL_ACCOUNT_INTERACTIVE", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(email) = creds
        .get("service_account_impersonation_url")
        .and_then(Value::as_str)
        .and_then(|u| u.split_once("serviceAccounts/"))
        .map(|(_, rest)| rest.split(['/', ':']).next().unwrap_or_default())
        .filter(|e| !e.is_empty())
    {
        cmd.env("GOOGLE_EXTERNAL_ACCOUNT_IMPERSONATED_EMAIL", email);
    }
    if let Some(f) = output_file {
        cmd.env("GOOGLE_EXTERNAL_ACCOUNT_OUTPUT_FILE", f);
    }
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| "external_account executable credential_source timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("external_account executable credential_source exited with code {}", output.status.code().unwrap_or(-1)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let raw = if !stdout.is_empty() {
        stdout
    } else {
        match output_file {
            Some(f) => std::fs::read_to_string(f).map_err(|e| e.to_string())?,
            None => String::new(),
        }
    };
    let response: Value = serde_json::from_str(&raw).map_err(|_| "external_account executable credential_source returned invalid JSON".to_string())?;
    if response.get("version").and_then(Value::as_f64) != Some(1.0) {
        let shown = response.get("version").map_or("undefined".to_string(), |v| v.as_str().map_or(v.to_string(), str::to_string));
        return Err(format!("external_account executable response version {shown} is not supported"));
    }
    if response.get("success").is_none_or(|s| s.as_bool() != Some(true)) {
        let code = response.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let message = response.get("message").and_then(Value::as_str).unwrap_or("");
        return Err(format!("external_account executable credential_source failed ({code}): {message}"));
    }
    if let Some(exp) = response.get("expiration_time").and_then(Value::as_f64)
        && exp * 1000.0 <= now_ms() as f64
    {
        return Err("external_account executable credential_source returned an expired subject token".into());
    }
    let token_type = response.get("token_type").and_then(Value::as_str);
    let token = match token_type {
        Some(SAML_TOKEN_TYPE) => response.get("saml_response").and_then(Value::as_str),
        Some(ID_TOKEN_TYPE | JWT_TOKEN_TYPE) => response.get("id_token").and_then(Value::as_str),
        _ => None,
    };
    token
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("external_account executable credential_source returned unsupported token_type {}", token_type.unwrap_or("undefined")))
}

async fn read_subject_token(client: &reqwest::Client, creds: &Value) -> Result<String, String> {
    let source = creds.get("credential_source").filter(|s| s.is_object()).ok_or("external_account credentials are missing credential_source")?;
    if let Some(file) = source.get("file").and_then(Value::as_str) {
        let raw = std::fs::read_to_string(file).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { format!("external_account credential_source file is missing: {file}") } else { e.to_string() }
        })?;
        return extract_subject_token(&raw, source.get("format"), &format!("file {file}"));
    }
    if let Some(url) = source.get("url").and_then(Value::as_str) {
        let mut rb = client.get(url);
        if let Some(h) = source.get("headers").and_then(Value::as_object) {
            for (k, v) in h {
                rb = rb.header(k.as_str(), v.as_str().unwrap_or_default());
            }
        }
        let resp = rb.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("external_account credential_source url returned {}", resp.status().as_u16()));
        }
        let text = resp.text().await.map_err(|e| e.to_string())?;
        return extract_subject_token(&text, source.get("format"), "url");
    }
    if let Some(exe) = source.get("executable") {
        return read_subject_token_from_executable(creds, exe).await;
    }
    Err("external_account credential_source must be one of file, url, or executable (AWS environment_id sources are not supported)".into())
}

async fn exchange_external_account(client: &reqwest::Client, endpoints: &Endpoints, creds: &Value) -> Result<Token, String> {
    let subject = read_subject_token(client, creds).await?;
    let audience = creds.get("audience").and_then(Value::as_str).unwrap_or_default();
    let subject_type = creds.get("subject_token_type").and_then(Value::as_str).unwrap_or_default();
    let token_url = creds.get("token_url").and_then(Value::as_str).filter(|u| !u.is_empty()).unwrap_or(&endpoints.sts_token_url);
    let federated = post_for_token(
        client,
        token_url,
        &[
            ("grant_type", TOKEN_EXCHANGE_GRANT),
            ("audience", audience),
            ("scope", CLOUD_PLATFORM_SCOPE),
            ("requested_token_type", ACCESS_TOKEN_TYPE),
            ("subject_token", &subject),
            ("subject_token_type", subject_type),
        ],
    )
    .await?;
    let Some(url) = creds.get("service_account_impersonation_url").and_then(Value::as_str).filter(|u| !u.is_empty()) else { return Ok(federated) };
    let lifetime = creds.pointer("/service_account_impersonation/token_lifetime_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_IMPERSONATION_LIFETIME_SEC);
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", federated.access_token))
        .body(json!({"scope": [CLOUD_PLATFORM_SCOPE], "lifetime": format!("{lifetime}s")}).to_string())
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let detail = resp.text().await.unwrap_or_default();
        return Err(format!("Google service account impersonation failed ({status}): {detail}"));
    }
    let payload = json_body(resp).await?;
    let access_token = payload.get("accessToken").and_then(Value::as_str).filter(|t| !t.is_empty()).ok_or("Google service account impersonation returned no accessToken")?.to_string();
    let expires_in = payload
        .get("expireTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms)
        .map_or(lifetime, |at| at.saturating_sub(now_ms()) / 1000);
    Ok(Token { access_token, expires_in })
}

/// `YYYY-MM-DDTHH:MM:SS(.fff)Z` → epoch ms. `expireTime`은 항상 UTC `Z` 꼴이다. 읽을 수 없으면 None.
fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.split(':').map(|p| p.parse::<i64>().ok());
    let (h, mi, sec) = (t.next()??, t.next()??, t.next()??);
    let millis: i64 = if frac.is_empty() { 0 } else { format!("{:0<3}", frac.get(..frac.len().min(3))?).parse().ok()? };
    // 민 알고리즘(civil → days).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + millis).ok()
}

async fn fetch_metadata_token(client: &reqwest::Client, endpoints: &Endpoints) -> Option<Token> {
    let resp = client.get(&endpoints.metadata_token_url).header("Metadata-Flavor", "Google").timeout(Duration::from_secs(2)).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    parse_token(&json_body(resp).await.ok()?).ok()
}

async fn exchange_credentials(client: &reqwest::Client, endpoints: &Endpoints, creds: &Credentials) -> Result<Token, String> {
    match creds {
        Credentials::ServiceAccount { client_email, private_key, private_key_id } => {
            let now = now_ms() / 1000;
            let assertion = sign_jwt_rs256(
                &json!({"iss": client_email, "scope": CLOUD_PLATFORM_SCOPE, "aud": endpoints.oauth_token_url, "exp": now + 3600, "iat": now}),
                private_key,
                private_key_id.as_deref(),
            )?;
            post_for_token(client, &endpoints.oauth_token_url, &[("grant_type", JWT_BEARER_GRANT), ("assertion", &assertion)]).await
        }
        Credentials::AuthorizedUser { client_id, client_secret, refresh_token } => {
            post_for_token(
                client,
                &endpoints.oauth_token_url,
                &[("client_id", client_id), ("client_secret", client_secret), ("refresh_token", refresh_token), ("grant_type", "refresh_token")],
            )
            .await
        }
        Credentials::ExternalAccount(v) => exchange_external_account(client, endpoints, v).await,
    }
}

/// 원본 `getVertexAccessToken`: 캐시에서 쓸 수 있는 토큰이 있으면 그것, 없으면 ADC → 메타데이터 서버 순으로 받는다.
pub async fn get_access_token(client: &reqwest::Client, endpoints: &Endpoints) -> Result<String, String> {
    let skew = refresh_skew_ms();
    let now = now_ms();
    {
        let mut cache = TOKEN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = cache.values().find(|(_, exp)| exp.saturating_sub(skew) > now).map(|(t, _)| t.clone()) {
            return Ok(token);
        }
        cache.clear();
    }
    let (source, token) = match load_credentials()? {
        Some((source, creds)) => (source, exchange_credentials(client, endpoints, &creds).await?),
        None => match fetch_metadata_token(client, endpoints).await {
            Some(t) => ("metadata".to_string(), t),
            None => {
                return Err("Vertex AI requires Application Default Credentials. Set GOOGLE_APPLICATION_CREDENTIALS, run `gcloud auth application-default login`, or run on a GCE/Cloud Run instance with a service account.".into());
            }
        },
    };
    let expires_at = now_ms() + token.expires_in * 1000;
    TOKEN_CACHE.lock().unwrap_or_else(|e| e.into_inner()).insert(source, (token.access_token.clone(), expires_at));
    Ok(token.access_token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// 요청 하나씩 받아 미리 정한 JSON으로 답하는 모의 서버. 받은 요청(헤더+본문)을 모아 돌려준다.
    fn mock_server(replies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                        let len = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                        if rest.len() >= len {
                            break;
                        }
                    }
                }
                seen.push(String::from_utf8_lossy(&buf).to_string());
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                sock.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn 위치와_키_해석() {
        assert!(is_valid_vertex_location("us-central1") && is_valid_vertex_location("global"));
        for bad in ["", "evil.example.com/", "US", "a_b", "a b"] {
            assert!(!is_valid_vertex_location(bad), "{bad}");
        }
        assert_eq!(resolve_api_key(Some("<authenticated>")).filter(|_| env_nonempty("GOOGLE_CLOUD_API_KEY").is_none()), None);
        assert_eq!(resolve_api_key(Some("real")), Some("real".into()));
        assert_eq!(resolve_api_key(Some("N/A")).filter(|_| env_nonempty("GOOGLE_CLOUD_API_KEY").is_none()), None);
    }

    #[test]
    fn 폼_인코딩은_urlsearchparams와_같다() {
        assert_eq!(form_encode(&[("a b", "x&y=z"), ("g", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("k", "한*-._~")]), "a+b=x%26y%3Dz&g=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&k=%ED%95%9C*-._%7E");
    }

    #[test]
    fn rfc3339와_자격_검증() {
        assert_eq!(parse_rfc3339_ms("2026-11-19T00:00:00Z"), Some(1_795_046_400_000));
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(parse_rfc3339_ms("nope"), None);
        assert!(parse_credentials(&json!({"type": "service_account", "client_email": "a@b", "private_key": "k"})).is_some());
        assert!(parse_credentials(&json!({"type": "service_account", "client_email": "a@b"})).is_none());
        assert!(parse_credentials(&json!({"type": "authorized_user", "client_id": "i", "client_secret": "s", "refresh_token": "r"})).is_some());
        let ext = json!({"type": "external_account", "audience": "aud", "subject_token_type": "t", "credential_source": {"file": "/x", "format": {"type": "json"}}});
        assert!(parse_credentials(&ext).is_none(), "json 형식은 필드 이름이 필요하다");
        assert!(parse_credentials(&json!({"type": "external_account", "audience": "aud", "subject_token_type": "t", "credential_source": {"url": "http://x", "headers": {"a": "b"}}})).is_some());
    }

    #[test]
    fn 주제_토큰_추출() {
        assert_eq!(extract_subject_token(" abc \n", None, "file x").unwrap(), "abc");
        assert_eq!(extract_subject_token(r#"{"t":"v"}"#, Some(&json!({"type": "json", "subject_token_field_name": "t"})), "url").unwrap(), "v");
        assert_eq!(extract_subject_token("  ", None, "url").unwrap_err(), "external_account credential_source url: subject token is empty");
        assert!(extract_subject_token("{", Some(&json!({"type": "json", "subject_token_field_name": "t"})), "url").unwrap_err().ends_with("subject token is not valid JSON"));
    }

    /// 서비스 계정 키로 만든 JWT를 모의 토큰 서버가 받는다. 서명은 같은 공개 키로 검증한다.
    #[tokio::test]
    async fn 서비스_계정은_jwt_교환으로_토큰을_받는다() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.pem");
        let status = std::process::Command::new("openssl").args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"]).arg(&key).output().unwrap();
        assert!(status.status.success(), "openssl이 있어야 시험할 수 있다");
        let pem = std::fs::read_to_string(&key).unwrap();
        let (base, server) = mock_server(vec![(200, r#"{"access_token":"tok-sa","expires_in":3600,"token_type":"Bearer"}"#.into())]);
        let endpoints = Endpoints { oauth_token_url: format!("{base}/token"), sts_token_url: String::new(), metadata_token_url: String::new() };
        let creds = Credentials::ServiceAccount { client_email: "svc@p.iam".into(), private_key: pem, private_key_id: Some("kid1".into()) };
        let token = exchange_credentials(&reqwest::Client::new(), &endpoints, &creds).await.unwrap();
        assert_eq!((token.access_token.as_str(), token.expires_in), ("tok-sa", 3600));
        let seen = server.join().unwrap();
        let (head, body) = seen[0].split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /token "));
        assert!(head.to_lowercase().contains("content-type: application/x-www-form-urlencoded"));
        let assertion = body.split('&').find_map(|p| p.strip_prefix("assertion=")).unwrap();
        let parts: Vec<&str> = assertion.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg": "RS256", "typ": "JWT", "kid": "kid1"}));
        assert_eq!((claims["iss"].as_str(), claims["scope"].as_str(), claims["aud"].as_str()), (Some("svc@p.iam"), Some(CLOUD_PLATFORM_SCOPE), Some(format!("{base}/token").as_str())));
        assert_eq!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(), 3600);
        assert!(body.starts_with("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion="));
        // 서명 검증: openssl로 공개 키를 뽑아 서명을 확인한다.
        let pubkey = dir.path().join("pub.pem");
        assert!(std::process::Command::new("openssl").args(["pkey", "-in"]).arg(&key).args(["-pubout", "-out"]).arg(&pubkey).output().unwrap().status.success());
        let msg = dir.path().join("msg");
        let sig = dir.path().join("sig");
        std::fs::write(&msg, format!("{}.{}", parts[0], parts[1])).unwrap();
        std::fs::write(&sig, URL_SAFE_NO_PAD.decode(parts[2]).unwrap()).unwrap();
        let verify = std::process::Command::new("openssl").args(["dgst", "-sha256", "-verify"]).arg(&pubkey).arg("-signature").arg(&sig).arg(&msg).output().unwrap();
        assert!(verify.status.success(), "{}", String::from_utf8_lossy(&verify.stdout));
    }

    #[tokio::test]
    async fn 갱신_토큰_교환과_오류_문구() {
        let (base, server) = mock_server(vec![(200, r#"{"access_token":"tok-u","expires_in":10}"#.into()), (401, r#"{"error":"invalid_grant"}"#.into())]);
        let endpoints = Endpoints { oauth_token_url: format!("{base}/t"), sts_token_url: String::new(), metadata_token_url: String::new() };
        let creds = Credentials::AuthorizedUser { client_id: "id".into(), client_secret: "sec".into(), refresh_token: "ref".into() };
        let client = reqwest::Client::new();
        assert_eq!(exchange_credentials(&client, &endpoints, &creds).await.unwrap().access_token, "tok-u");
        assert_eq!(exchange_credentials(&client, &endpoints, &creds).await.err().unwrap(), r#"Google OAuth token exchange failed (401): {"error":"invalid_grant"}"#);
        let seen = server.join().unwrap();
        assert!(seen[0].ends_with("client_id=id&client_secret=sec&refresh_token=ref&grant_type=refresh_token"));
    }

    #[tokio::test]
    async fn 외부_계정은_sts_교환_뒤_가장_토큰을_받는다() {
        let dir = tempfile::tempdir().unwrap();
        let subject = dir.path().join("subject");
        std::fs::write(&subject, "subj-token\n").unwrap();
        let expire = "2099-01-01T00:00:00Z";
        let (base, server) = mock_server(vec![
            (200, r#"{"access_token":"fed","expires_in":3600}"#.into()),
            (200, json!({"accessToken": "imp", "expireTime": expire}).to_string()),
        ]);
        let creds = json!({
            "type": "external_account", "audience": "//iam/aud", "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
            "token_url": format!("{base}/sts"), "service_account_impersonation_url": format!("{base}/impersonate"),
            "credential_source": {"file": subject.to_str().unwrap()}
        });
        let endpoints = Endpoints { oauth_token_url: String::new(), sts_token_url: String::new(), metadata_token_url: String::new() };
        let token = exchange_external_account(&reqwest::Client::new(), &endpoints, &creds).await.unwrap();
        assert_eq!(token.access_token, "imp");
        assert!(token.expires_in > 1_000_000_000);
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /sts "));
        assert!(seen[0].contains("subject_token=subj-token&subject_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Ajwt"));
        assert!(seen[1].starts_with("POST /impersonate ") && seen[1].to_lowercase().contains("authorization: bearer fed"));
        assert!(seen[1].ends_with(r#"{"scope":["https://www.googleapis.com/auth/cloud-platform"],"lifetime":"3600s"}"#));
    }
}
