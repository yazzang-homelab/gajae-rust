//! OAuth 토큰 갱신(원본 `packages/ai/src/utils/oauth/index.ts`의 `refreshOAuthToken`과 프로바이더별 `refresh*Token`).
//!
//! 결과는 원본 `OAuthCredentials` 객체를 **키 차례까지** 그대로 옮긴 `(키, 값)` 목록이다. 값이 `undefined`인 키는 `None`으로 두어
//! 자리를 지키고(원본은 스프레드 뒤 `JSON.stringify`가 `undefined`를 건너뛴다) `credentials_map`이 걸러 낸다. 이 차례가 `agent.db`
//! `data` 열의 키 차례가 되므로 원본 행과 같은 글자열을 만들려면 맞춰야 한다.
//!
//! 토큰 주소는 원본처럼 고정 호스트다(모의 서버 시험은 `HTTPS_PROXY`+`NODE_TLS_REJECT_UNAUTHORIZED=0`). `*_at` 함수는 주소를 받아 시험이 쓴다.
//!
//! # 미구현(원본에 있음)
//! - 갱신: `glm-zcode`(Z.AI 키 재발급 4단 흐름), `kiro`(AWS SSO OIDC/IdC 갱신), MCP 바인딩된 자격(`refreshBoundMCPOAuthCredential`).
//! - 로그인: 이 모듈의 `login` 하위 부분을 보라.
//! - 원본이 `$pickCredentialEnv`로 읽는 `KIMI_*_OAUTH_HOST`는 프로세스 환경만 본다(사용자 `.env` 파일은 안 읽는다).

use base64::Engine;
use serde_json::{Map, Value, json};
use std::time::Duration;

use crate::google_auth::form_encode;

pub mod login;

/// 원본 `OAUTH_REFRESH_SKEW_MS`: 만료 60초 전부터 갱신한다.
pub const REFRESH_SKEW_MS: i64 = 60_000;
/// 원본 `DEFAULT_OAUTH_REFRESH_TIMEOUT_MS`.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);

const FIVE_MIN_MS: i64 = 5 * 60 * 1000;

/// 원본 `OAuthCredentials`(키 차례 보존). 값이 없는 키는 `None`.
pub type Refreshed = Vec<(&'static str, Option<Value>)>;

/// 소유 키 버전(공급자 분기 결과·`credentials_map` 입력).
pub type RefreshedOwned = Vec<(String, Option<Value>)>;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// `None` 값을 거른 JSON 객체(원본 `JSON.stringify`).
pub fn credentials_map(r: RefreshedOwned) -> Map<String, Value> {
    r.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect()
}

fn s(v: &str) -> Option<Value> {
    Some(Value::String(v.to_string()))
}

fn opt_s(v: Option<String>) -> Option<Value> {
    v.map(Value::String)
}

fn num(v: i64) -> Option<Value> {
    Some(Value::from(v))
}

fn b64(s: &str) -> String {
    String::from_utf8(base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default()).unwrap_or_default()
}

/// 원본 JWT 본문 해석. `Buffer.from(payload, "base64")`는 표준·url-safe 알파벳과 빠진 패딩을 모두 받는다.
fn jwt_payload(token: &str) -> Option<Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let norm: String = parts[1].chars().filter(|c| *c != '=').map(|c| match c { '-' => '+', '_' => '/', c => c }).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(norm).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn client() -> reqwest::Client {
    crate::default_client()
}

async fn read_body(resp: reqwest::Response) -> (u16, String) {
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap_or_default())
}

fn non_empty(v: Option<&Value>) -> Option<String> {
    let t = v?.as_str()?.trim();
    (!t.is_empty()).then(|| t.to_string())
}

// ───────────────────────── Anthropic ─────────────────────────

pub const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const ANTHROPIC_TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";

/// 원본 `refreshAnthropicToken`(`anthropic.ts:216`): JSON 본문, 30초 제한.
pub async fn refresh_anthropic_at(url: &str, refresh: &str) -> Result<Refreshed, String> {
    let body = json!({"grant_type": "refresh_token", "client_id": ANTHROPIC_CLIENT_ID, "refresh_token": refresh}).to_string();
    let resp = client()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(30))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("Anthropic token refresh request failed. url={url}; details=Error: {e}"))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("Anthropic token refresh request failed. url={url}; details=Error: HTTP request failed. status={status}; url={url}; body={text}"));
    }
    anthropic_credentials(&text, refresh, now_ms(), url)
}

/// 토큰 응답 → 자격. 원본은 `account`/`organization` 블록에서 신원을 올린다(`extractIdentityFromTokenResponse`).
pub fn anthropic_credentials(body: &str, refresh: &str, now: i64, url: &str) -> Result<Refreshed, String> {
    let data: Value = serde_json::from_str(body).map_err(|e| format!("Anthropic token refresh returned invalid JSON. url={url}; body={body}; details=Error: {e}"))?;
    let access = data.get("access_token").and_then(Value::as_str).ok_or("Anthropic token refresh response missing access_token")?;
    let expires_in = data.get("expires_in").and_then(Value::as_f64).ok_or("Anthropic token refresh response missing expires_in")?;
    let new_refresh = data.get("refresh_token").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or(refresh);
    Ok(vec![
        ("refresh", s(new_refresh)),
        ("access", s(access)),
        ("expires", num(now + (expires_in * 1000.0) as i64 - FIVE_MIN_MS)),
        ("accountId", opt_s(non_empty(data.pointer("/account/uuid")))),
        ("email", opt_s(non_empty(data.pointer("/account/email_address")))),
        ("organizationId", opt_s(non_empty(data.pointer("/organization/uuid")))),
        ("organizationName", opt_s(non_empty(data.pointer("/organization/name")))),
    ])
}

// ───────────────────────── OpenAI Codex ─────────────────────────

pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// 원본 `extractOpenAIErrorMessage`(`openai-codex.ts:70`).
pub fn openai_error_message(body: &Value) -> String {
    let Some(obj) = body.as_object() else { return String::new() };
    match obj.get("error") {
        Some(Value::String(e)) => {
            let desc = obj.get("error_description").and_then(Value::as_str).filter(|d| !d.is_empty());
            [Some(e.as_str()), desc].into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(": ")
        }
        Some(Value::Object(err)) => {
            let code = err.get("code").and_then(Value::as_str).filter(|c| !c.is_empty()).or_else(|| err.get("type").and_then(Value::as_str));
            let msg = err.get("message").and_then(Value::as_str);
            [code, msg].into_iter().flatten().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(": ")
        }
        _ => String::new(),
    }
}

/// 원본 `getTokenProfile`: 액세스 토큰 JWT의 계정 ID와 이메일(소문자·공백 제거).
pub fn codex_token_profile(access: &str) -> (Option<String>, Option<String>) {
    let payload = jwt_payload(access);
    let account = payload.as_ref().and_then(|p| p.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")).and_then(Value::as_str).filter(|a| !a.is_empty()).map(str::to_string);
    let email = payload.as_ref().and_then(|p| p.pointer("/https:~1~1api.openai.com~1profile/email")).and_then(Value::as_str).map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty());
    (account, email)
}

/// 원본 `refreshOpenAICodexToken`(`openai-codex.ts:293`): 폼 본문, 15초 제한.
pub async fn refresh_codex_at(url: &str, refresh: &str) -> Result<Refreshed, String> {
    let body = form_encode(&[("grant_type", "refresh_token"), ("refresh_token", refresh), ("client_id", CODEX_CLIENT_ID)]);
    let resp = client()
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(15))
        .body(body)
        .send()
        .await
        .map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        let mut detail = status.to_string();
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let m = openai_error_message(&v);
            if !m.is_empty() {
                detail = format!("{status} {m}");
            }
        }
        return Err(format!("OpenAI Codex token refresh failed: {detail}"));
    }
    codex_credentials(&text, now_ms())
}

pub fn codex_credentials(body: &str, now: i64) -> Result<Refreshed, String> {
    let data: Value = serde_json::from_str(body).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = data.get("access_token").and_then(Value::as_str).filter(|a| !a.is_empty());
    let new_refresh = data.get("refresh_token").and_then(Value::as_str).filter(|a| !a.is_empty());
    let expires_in = data.get("expires_in").and_then(Value::as_f64);
    let (Some(access), Some(new_refresh), Some(expires_in)) = (access, new_refresh, expires_in) else {
        return Err("Token response missing required fields".into());
    };
    let (account, email) = codex_token_profile(access);
    Ok(vec![("access", s(access)), ("refresh", s(new_refresh)), ("expires", num(now + (expires_in * 1000.0) as i64)), ("accountId", opt_s(account)), ("email", opt_s(email))])
}

// ───────────────────────── GitHub Copilot ─────────────────────────

/// 원본 `refreshGitHubCopilotToken`(`github-copilot.ts:231`): opencode OAuth 앱의 GitHub 토큰은 만료가 없어
/// 갱신 토큰을 그대로 액세스 토큰으로 쓰고 만료만 10년 뒤로 미룬다(`FAR_FUTURE_MS`는 원본이 모듈 로드 시점에 한 번 계산).
pub fn refresh_copilot(refresh: &str, enterprise_url: Option<&str>, now: i64) -> Refreshed {
    let far_future = now + (10.0 * 365.25 * 24.0 * 60.0 * 60.0 * 1000.0) as i64;
    vec![("refresh", s(refresh)), ("access", s(refresh)), ("expires", num(far_future)), ("enterpriseUrl", enterprise_url.map(|e| Value::String(e.to_string())))]
}

// ───────────────────────── Google Cloud Code Assist · Antigravity ─────────────────────────

pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const GEMINI_CLIENT_ID_B64: &str = "NjgxMjU1ODA5Mzk1LW9vOGZ0Mm9wcmRybnA5ZTNhcWY2YXYzaG1kaWIxMzVqLmFwcHMuZ29vZ2xldXNlcmNvbnRlbnQuY29t";
const GEMINI_CLIENT_SECRET_B64: &str = "R09DU1BYLTR1SGdNUG0tMW83U2stZ2VWNkN1NWNsWEZzeGw=";
const ANTIGRAVITY_CLIENT_ID_B64: &str = "MTA3MTAwNjA2MDU5MS10bWhzc2luMmgyMWxjcmUyMzV2dG9sb2poNGc0MDNlcC5hcHBzLmdvb2dsZXVzZXJjb250ZW50LmNvbQ==";
const ANTIGRAVITY_CLIENT_SECRET_B64: &str = "R09DU1BYLUs1OEZXUjQ4NkxkTEoxbUxCOHNYQzR6NnFEQWY=";

/// 원본 `refreshGoogleCloudToken`/`refreshAntigravityToken`: 폼 본문, 제한 시간 없음, 만료는 5분 앞당긴다.
/// `label`은 오류 문구 머리(`Google Cloud`/`Antigravity`).
pub async fn refresh_google_at(url: &str, label: &str, antigravity: bool, refresh: &str, project_id: &str) -> Result<Refreshed, String> {
    let (id, secret) = if antigravity { (b64(ANTIGRAVITY_CLIENT_ID_B64), b64(ANTIGRAVITY_CLIENT_SECRET_B64)) } else { (b64(GEMINI_CLIENT_ID_B64), b64(GEMINI_CLIENT_SECRET_B64)) };
    let body = form_encode(&[("client_id", &id), ("client_secret", &secret), ("refresh_token", refresh), ("grant_type", "refresh_token")]);
    let resp = client().post(url).header("Content-Type", "application/x-www-form-urlencoded").body(body).send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("{label} token refresh failed: {text}"));
    }
    google_credentials(&text, refresh, project_id, now_ms())
}

pub fn google_credentials(body: &str, refresh: &str, project_id: &str, now: i64) -> Result<Refreshed, String> {
    let data: Value = serde_json::from_str(body).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = data.get("access_token").and_then(Value::as_str).ok_or("token response missing access_token")?;
    let expires_in = data.get("expires_in").and_then(Value::as_f64).ok_or("token response missing expires_in")?;
    let new_refresh = data.get("refresh_token").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or(refresh);
    Ok(vec![("refresh", s(new_refresh)), ("access", s(access)), ("expires", num(now + (expires_in * 1000.0) as i64 - FIVE_MIN_MS)), ("projectId", s(project_id))])
}

// ───────────────────────── GitLab Duo ─────────────────────────

pub const GITLAB_CLIENT_ID: &str = "da4edff2e6ebd2bc3208611e2768bc1c1dd7be791dc5ff26ca34ca9ee44f7d4b";
pub const GITLAB_TOKEN_URL: &str = "https://gitlab.com/oauth/token";

/// 원본 `refreshGitLabDuoToken`(`gitlab-duo.ts:100`).
pub async fn refresh_gitlab_at(url: &str, refresh: &str) -> Result<Refreshed, String> {
    let body = form_encode(&[("client_id", GITLAB_CLIENT_ID), ("grant_type", "refresh_token"), ("refresh_token", refresh)]);
    let resp = client().post(url).header("Content-Type", "application/x-www-form-urlencoded").body(body).send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("GitLab OAuth refresh failed: {status} {text}"));
    }
    gitlab_credentials(&text, now_ms())
}

pub fn gitlab_credentials(body: &str, now: i64) -> Result<Refreshed, String> {
    let p: Value = serde_json::from_str(body).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = p.get("access_token").and_then(Value::as_str).filter(|a| !a.is_empty());
    let refresh = p.get("refresh_token").and_then(Value::as_str).filter(|a| !a.is_empty());
    let expires_in = p.get("expires_in").and_then(Value::as_f64);
    let (Some(access), Some(refresh), Some(expires_in)) = (access, refresh, expires_in) else {
        return Err("GitLab OAuth token response missing required fields".into());
    };
    let created_ms = p.get("created_at").and_then(Value::as_f64).filter(|c| c.is_finite()).map_or(now, |c| (c * 1000.0) as i64);
    Ok(vec![("access", s(access)), ("refresh", s(refresh)), ("expires", num(created_ms + (expires_in * 1000.0) as i64 - FIVE_MIN_MS))])
}

// ───────────────────────── Cursor ─────────────────────────

pub const CURSOR_REFRESH_URL: &str = "https://api2.cursor.sh/auth/exchange_user_api_key";

/// 원본 `getTokenExpiry`(`cursor.ts:130`): JWT `exp`에서 5분 뺀다. 못 읽으면 지금+1시간.
pub fn cursor_token_expiry(token: &str, now: i64) -> i64 {
    jwt_payload(token).and_then(|p| p.get("exp").and_then(Value::as_f64)).map_or(now + 3_600_000, |e| (e * 1000.0) as i64 - FIVE_MIN_MS)
}

/// 원본 `refreshCursorToken`: 갱신 토큰을 Bearer로, 본문은 `{}`.
pub async fn refresh_cursor_at(url: &str, refresh: &str) -> Result<Refreshed, String> {
    let resp = client().post(url).header("Authorization", format!("Bearer {refresh}")).header("Content-Type", "application/json").body("{}").send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("Cursor token refresh failed: {text}"));
    }
    let data: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = data.get("accessToken").and_then(Value::as_str).ok_or("Cursor token response missing accessToken")?;
    let new_refresh = data.get("refreshToken").and_then(Value::as_str).filter(|r| !r.is_empty()).unwrap_or(refresh);
    Ok(vec![("access", s(access)), ("refresh", s(new_refresh)), ("expires", num(cursor_token_expiry(access, now_ms())))])
}

// ───────────────────────── xAI ─────────────────────────

pub const XAI_DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
pub const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
/// 원본 `XAI_OAUTH_SCOPE`(`xai.ts:8`).
pub const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_REFRESH_SKEW_MS: i64 = 2 * 60 * 1000;

/// 원본 `validateXaiEndpoint`: https이고 호스트가 `x.ai`나 `*.x.ai`여야 한다.
fn validate_xai_endpoint(raw: &str) -> Result<String, String> {
    let bad = || format!("xAI OAuth discovery returned an unexpected endpoint: {raw}");
    let rest = raw.strip_prefix("https://").ok_or_else(bad)?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("").to_lowercase();
    if host == "x.ai" || host.ends_with(".x.ai") { Ok(raw.to_string()) } else { Err(bad()) }
}

/// 원본 `refreshXaiToken`(`xai.ts:229`): 발견 문서 GET → 토큰 엔드포인트 폼 POST. 각 요청 30초 제한.
/// 시험이 `discovery_url`을 바꿔 쓸 수 있도록 엔드포인트 검증은 `validate`로 끌 수 있다.
/// `extra_token_params`는 원본 `extraTokenParams`(`addNonOverridingParams`): 이미 있는 키·빈 키·빈 값은 건너뛰고 본문 끝에 더한다.
pub async fn refresh_xai_at(discovery_url: &str, validate: bool, refresh: &str, extra_token_params: &[(&str, &str)]) -> Result<Refreshed, String> {
    if refresh.is_empty() {
        return Err("xAI credentials are expired and do not include a refresh token".into());
    }
    let resp = client().get(discovery_url).header("Accept", "application/json").timeout(Duration::from_secs(30)).send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("xAI OAuth discovery failed: {status} {text}"));
    }
    let disc: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected discovery response: {e}"))?;
    let (Some(_), Some(token_ep)) = (disc.get("authorization_endpoint").and_then(Value::as_str), disc.get("token_endpoint").and_then(Value::as_str)) else {
        return Err("xAI OAuth discovery response missing authorization/token endpoints".into());
    };
    let token_ep = if validate { validate_xai_endpoint(token_ep)? } else { token_ep.to_string() };
    let mut pairs: Vec<(&str, &str)> = vec![("grant_type", "refresh_token"), ("client_id", XAI_CLIENT_ID), ("refresh_token", refresh)];
    for (k, v) in extra_token_params {
        if !k.is_empty() && !v.is_empty() && !pairs.iter().any(|(pk, _)| pk == k) {
            pairs.push((k, v));
        }
    }
    let body = form_encode(&pairs);
    let resp = client()
        .post(&token_ep)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(30))
        .body(body)
        .send()
        .await
        .map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("xAI token request failed: {status} {text}"));
    }
    xai_credentials(&text, refresh, now_ms())
}

pub const XAI_CALLBACK_PORT: u16 = 56121;
pub const XAI_CALLBACK_PATH: &str = "/callback";
/// 원본 `XaiOAuthFlow`의 고정 리다이렉트(`xai.ts` 생성자): 로컬 콜백 서버는 127.0.0.1에 바인드한다.
pub const XAI_REDIRECT_URI: &str = "http://127.0.0.1:56121/callback";
pub const XAI_LOGIN_INSTRUCTIONS: &str = "Complete xAI/Grok login in your browser. If the browser cannot reach this machine, paste the final redirect URL or authorization code when prompted.";

/// 원본 `discoverXaiOAuthEndpoints`: (인증 엔드포인트, 토큰 엔드포인트). 둘 다 `validate`면 `x.ai` 계열 https여야 한다.
pub async fn discover_xai_at(discovery_url: &str, validate: bool) -> Result<(String, String), String> {
    let resp = client().get(discovery_url).header("Accept", "application/json").timeout(Duration::from_secs(30)).send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("xAI OAuth discovery failed: {status} {text}"));
    }
    let disc: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected discovery response: {e}"))?;
    let (Some(auth), Some(token)) = (disc.get("authorization_endpoint").and_then(Value::as_str), disc.get("token_endpoint").and_then(Value::as_str)) else {
        return Err("xAI OAuth discovery response missing authorization/token endpoints".into());
    };
    if validate { Ok((validate_xai_endpoint(auth)?, validate_xai_endpoint(token)?)) } else { Ok((auth.to_string(), token.to_string())) }
}

/// 원본 `XaiOAuthFlow.generateAuthUrl`: 쿼리 키 차례까지 같다. `extra`는 `addNonOverridingParams`(이미 있는 키·빈 키·빈 값은 건너뜀).
pub fn xai_auth_url(authorization_endpoint: &str, redirect_uri: &str, challenge: &str, state: &str, nonce: &str, extra: &[(&str, &str)]) -> String {
    let mut pairs: Vec<(&str, &str)> = vec![
        ("response_type", "code"),
        ("client_id", XAI_CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("scope", XAI_SCOPE),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("nonce", nonce),
    ];
    for (k, v) in extra {
        if !k.is_empty() && !v.is_empty() && !pairs.iter().any(|(pk, _)| pk == k) {
            pairs.push((k, v));
        }
    }
    format!("{authorization_endpoint}?{}", form_encode(&pairs))
}

/// `crypto.randomUUID()`(v4).
pub fn random_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// 원본 `XaiOAuthFlow.exchangeToken`: 토큰 엔드포인트에 인가 코드 교환 폼을 보낸다(30초 제한).
pub async fn xai_exchange_at(token_endpoint: &str, code: &str, redirect_uri: &str, verifier: &str) -> Result<Refreshed, String> {
    let body = form_encode(&[("grant_type", "authorization_code"), ("client_id", XAI_CLIENT_ID), ("code", code), ("redirect_uri", redirect_uri), ("code_verifier", verifier)]);
    let resp = client()
        .post(token_endpoint)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(30))
        .body(body)
        .send()
        .await
        .map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("xAI token request failed: {status} {text}"));
    }
    xai_credentials(&text, "", now_ms())
}

/// 원본 `credentialsFromTokenPayload`(`xai.ts:176`).
pub fn xai_credentials(body: &str, refresh_fallback: &str, now: i64) -> Result<Refreshed, String> {
    let p: Value = serde_json::from_str(body).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = p.get("access_token").and_then(Value::as_str).filter(|a| !a.is_empty()).ok_or("xAI token response did not include an access token")?;
    let refresh = p.get("refresh_token").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or(refresh_fallback);
    if refresh.is_empty() {
        return Err("xAI token response did not include a refresh token".into());
    }
    let expires_in = p.get("expires_in").and_then(Value::as_f64).filter(|e| e.is_finite()).unwrap_or(3600.0);
    let payload = p.get("id_token").and_then(Value::as_str).and_then(jwt_payload).or_else(|| jwt_payload(access));
    let account = payload.as_ref().and_then(|j| j.get("sub")?.as_str()).filter(|a| !a.is_empty()).map(str::to_string);
    let email = payload.as_ref().and_then(|j| j.get("email")?.as_str()).filter(|a| !a.is_empty()).map(str::to_lowercase);
    Ok(vec![("refresh", s(refresh)), ("access", s(access)), ("expires", num(now + (expires_in * 1000.0) as i64 - XAI_REFRESH_SKEW_MS)), ("accountId", opt_s(account)), ("email", opt_s(email))])
}

// ───────────────────────── Kimi Code ─────────────────────────

pub const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const KIMI_DEFAULT_HOST: &str = "https://auth.kimi.com";
/// 원본 `packageJson.version`(`packages/ai/package.json`).
const KIMI_VERSION: &str = "0.20.0";

/// 원본 `resolveOAuthHost`: `KIMI_CODE_OAUTH_HOST` → `KIMI_OAUTH_HOST` → 기본값.
pub fn kimi_host() -> String {
    ["KIMI_CODE_OAUTH_HOST", "KIMI_OAUTH_HOST"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_else(|| KIMI_DEFAULT_HOST.to_string())
}

fn printable_ascii(s: &str) -> String {
    s.chars().filter(|c| (' '..='~').contains(c)).collect()
}

/// 원본 `buildKimiCommonHeaders`(`kimi.ts:100`): `getAgentDir()/kimi-device-id`가 없으면 만들어 0600으로 쓴다.
pub fn kimi_common_headers(agent_dir: &std::path::Path) -> Vec<(&'static str, String)> {
    // SAFETY: `uname`은 0으로 채운 구조체를 채울 뿐이다.
    let (hostname, release, version, machine) = unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        libc::uname(&mut u);
        let f = |p: &[libc::c_char]| std::ffi::CStr::from_ptr(p.as_ptr()).to_string_lossy().into_owned();
        (f(&u.nodename), f(&u.release), f(&u.version), f(&u.machine))
    };
    let arch = match machine.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        o => o,
    };
    let label = if cfg!(target_os = "macos") { "macOS" } else { "Linux" };
    let model = [label, &release, arch].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join(" ");
    let id_path = agent_dir.join("kimi-device-id");
    let device_id = std::fs::read_to_string(&id_path).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| {
        let id = uuid_hex();
        let _ = std::fs::create_dir_all(agent_dir);
        if std::fs::write(&id_path, format!("{id}\n")).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600));
            }
        }
        id
    });
    vec![
        ("User-Agent", format!("KimiCLI/{KIMI_VERSION}")),
        ("X-Msh-Platform", "kimi_cli".into()),
        ("X-Msh-Version", KIMI_VERSION.into()),
        ("X-Msh-Device-Name", printable_ascii(&hostname)),
        ("X-Msh-Device-Model", printable_ascii(&model)),
        ("X-Msh-Os-Version", printable_ascii(&version)),
        ("X-Msh-Device-Id", device_id),
    ]
}

/// `crypto.randomUUID().replace(/-/g, "")`.
fn uuid_hex() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 원본 `refreshKimiToken`(`kimi.ts:249`): 폼 본문 + Kimi 공통 헤더.
pub async fn refresh_kimi_at(host: &str, agent_dir: &std::path::Path, refresh: &str) -> Result<Refreshed, String> {
    let body = form_encode(&[("grant_type", "refresh_token"), ("refresh_token", refresh), ("client_id", KIMI_CLIENT_ID)]);
    let mut req = client().post(format!("{host}/api/oauth/token")).header("Content-Type", "application/x-www-form-urlencoded");
    for (k, v) in kimi_common_headers(agent_dir) {
        req = req.header(k, v);
    }
    let resp = req.body(body).send().await.map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        let desc = serde_json::from_str::<Value>(&text).ok().and_then(|p| p.get("error_description")?.as_str().filter(|d| !d.is_empty()).map(|d| format!(": {d}"))).unwrap_or_default();
        return Err(format!("Kimi token refresh failed: {status}{desc}"));
    }
    kimi_credentials(&text, refresh, now_ms())
}

pub fn kimi_credentials(body: &str, refresh_fallback: &str, now: i64) -> Result<Refreshed, String> {
    let p: Value = serde_json::from_str(body).map_err(|e| format!("Unexpected token response: {e}"))?;
    let access = p.get("access_token").and_then(Value::as_str).filter(|a| !a.is_empty());
    let expires_in = p.get("expires_in").and_then(Value::as_f64);
    let (Some(access), Some(expires_in)) = (access, expires_in) else { return Err("Kimi token response missing required fields".into()) };
    let refresh = p.get("refresh_token").and_then(Value::as_str).unwrap_or(refresh_fallback);
    if refresh.is_empty() {
        return Err("Kimi token response missing refresh token".into());
    }
    Ok(vec![("access", s(access)), ("refresh", s(refresh)), ("expires", num(now + (expires_in * 1000.0) as i64 - FIVE_MIN_MS))])
}

// ───────────────────────── 공급자 분기 ─────────────────────────

/// 원본 `refreshOAuthToken`(`index.ts:304`)의 공급자 분기. `cred`는 저장된 자격(`type` 제외)의 JSON 객체.
/// 만료가 없는 API 키·정적 베어러 공급자는 자격을 그대로 돌려준다(원본 마지막 `case` 묶음).
pub async fn refresh_token(provider: &str, cred: &Map<String, Value>, agent_dir: &std::path::Path) -> Result<RefreshedOwned, String> {
    let own = |r: Refreshed| -> RefreshedOwned { r.into_iter().map(|(k, v)| (k.to_string(), v)).collect() };
    let refresh = cred.get("refresh").and_then(Value::as_str).unwrap_or("");
    let get = |k: &str| cred.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    match provider {
        "anthropic" => refresh_anthropic_at(ANTHROPIC_TOKEN_URL, refresh).await.map(own),
        "github-copilot" => Ok(own(refresh_copilot(refresh, get("enterpriseUrl"), now_ms()))),
        "google-gemini-cli" => refresh_google_at(GOOGLE_TOKEN_URL, "Google Cloud", false, refresh, get("projectId").ok_or("Google Cloud credentials missing projectId")?).await.map(own),
        "google-antigravity" => refresh_google_at(GOOGLE_TOKEN_URL, "Antigravity", true, refresh, get("projectId").ok_or("Antigravity credentials missing projectId")?).await.map(own),
        "openai-codex" | "openai-codex-device" => refresh_codex_at(CODEX_TOKEN_URL, refresh).await.map(own),
        "kimi-code" => refresh_kimi_at(&kimi_host(), agent_dir, refresh).await.map(own),
        "gitlab-duo" => refresh_gitlab_at(GITLAB_TOKEN_URL, refresh).await.map(own),
        "cursor" => refresh_cursor_at(CURSOR_REFRESH_URL, refresh).await.map(own),
        "xai" => refresh_xai_at(XAI_DISCOVERY_URL, true, refresh, &[]).await.map(own),
        // 번들 확장 `grok-build`(`register.ts:27`): 갱신 본문에 `scope`와 로그인 추가 인자(`plan`·`referrer`)를 더한다.
        "grok-build" => refresh_xai_at(XAI_DISCOVERY_URL, true, refresh, &[("scope", XAI_SCOPE), ("plan", "generic"), ("referrer", "gjc-grok-cli")]).await.map(own),
        "glm-zcode" | "kiro" => Err(format!("OAuth token refresh for provider \"{provider}\" is not implemented in this build")),
        p if STATIC_PROVIDERS.contains(&p) => Ok(cred.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect()),
        p => Err(format!("Unknown OAuth provider: {p}")),
    }
}

/// 만료 없는 공급자(원본 `refreshOAuthToken`의 마지막 `case` 묶음).
const STATIC_PROVIDERS: &[&str] = &[
    "kilo", "perplexity", "huggingface", "opencode-zen", "opencode-go", "commandcode-goat", "cerebras", "deepinfra", "fireworks", "firepass", "fugu", "nvidia", "nanogpt", "synthetic", "together", "litellm",
    "lm-studio", "alibaba-token-plan", "ollama", "ollama-cloud", "xiaomi", "zai", "qianfan", "venice", "openrouter", "minimax-code", "minimax-code-cn", "moonshot", "kagi", "cloudflare-ai-gateway", "mara",
    "vercel-ai-gateway", "qwen-portal", "zenmux", "bizrouter", "opengateway", "vllm", "sglang",
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 받은 요청 한 건: 요청줄, 소문자 헤더, 본문.
    #[derive(Debug, Clone)]
    pub(crate) struct Req {
        pub line: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Req {
        pub fn header(&self, k: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
        }
    }

    /// 응답을 차례로 내주는 모의 HTTP 서버. 주소와 받은 요청 목록을 돌려준다.
    pub(crate) async fn serve(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<Req>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Req>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            let mut it = responses.into_iter();
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head_end, content_len) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break (buf.len(), 0);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let cl = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        break (p + 4, cl);
                    }
                };
                while buf.len() < head_end + content_len {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end.min(buf.len())]).into_owned();
                let mut lines = head.lines();
                let line = lines.next().unwrap_or("").to_string();
                let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
                let body = String::from_utf8_lossy(&buf[head_end.min(buf.len())..]).into_owned();
                log.lock().unwrap().push(Req { line, headers, body });
                let (status, text) = it.next().unwrap_or((500, "{}".into()));
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (base, seen)
    }

    fn jwt(payload: Value) -> String {
        format!("h.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string()))
    }

    fn keys(r: &Refreshed) -> Vec<&str> {
        r.iter().map(|(k, _)| *k).collect()
    }

    fn get<'a>(r: &'a Refreshed, k: &str) -> Option<&'a Value> {
        r.iter().find(|(n, _)| *n == k).and_then(|(_, v)| v.as_ref())
    }

    #[tokio::test]
    async fn anthropic_갱신은_json_본문과_신원_필드를_원본_차례로_돌려준다() {
        let body = r#"{"access_token":"A2","refresh_token":"R2","expires_in":3600,"account":{"uuid":"acc","email_address":" me@x.io "},"organization":{"uuid":"org","name":"Org"}}"#;
        let (base, seen) = serve(vec![(200, body.into())]).await;
        let before = now_ms();
        let r = refresh_anthropic_at(&format!("{base}/v1/oauth/token"), "R1").await.unwrap();
        let req = seen.lock().unwrap()[0].clone();
        assert_eq!(req.line, "POST /v1/oauth/token HTTP/1.1");
        assert_eq!(req.header("content-type"), Some("application/json"));
        assert_eq!(req.header("accept"), Some("application/json"));
        assert_eq!(req.body, r#"{"grant_type":"refresh_token","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","refresh_token":"R1"}"#);
        assert_eq!(keys(&r), ["refresh", "access", "expires", "accountId", "email", "organizationId", "organizationName"]);
        assert_eq!(get(&r, "refresh"), Some(&json!("R2")));
        assert_eq!(get(&r, "email"), Some(&json!("me@x.io")));
        let exp = get(&r, "expires").unwrap().as_i64().unwrap();
        assert!((before + 3_600_000 - 300_000..=now_ms() + 3_600_000 - 300_000).contains(&exp));
    }

    #[tokio::test]
    async fn anthropic_갱신_실패는_상태와_본문을_오류에_싣는다() {
        let (base, _) = serve(vec![(400, r#"{"error":"invalid_grant"}"#.into())]).await;
        let e = refresh_anthropic_at(&format!("{base}/t"), "R1").await.unwrap_err();
        assert!(e.contains("status=400") && e.contains("invalid_grant") && e.starts_with("Anthropic token refresh request failed. url="), "{e}");
        assert!(crate::oauth::anthropic_credentials("not json", "R", 0, "u").unwrap_err().contains("returned invalid JSON"));
    }

    #[tokio::test]
    async fn codex_갱신은_폼_본문을_보내고_jwt에서_계정과_이메일을_뽑는다() {
        let access = jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "cg-1"}, "https://api.openai.com/profile": {"email": " Me@X.io "}}));
        let (base, seen) = serve(vec![(200, json!({"access_token": access, "refresh_token": "R2", "expires_in": 100}).to_string())]).await;
        let r = refresh_codex_at(&format!("{base}/oauth/token"), "R 1&").await.unwrap();
        let req = seen.lock().unwrap()[0].clone();
        assert_eq!(req.header("content-type"), Some("application/x-www-form-urlencoded"));
        assert_eq!(req.body, "grant_type=refresh_token&refresh_token=R+1%26&client_id=app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(keys(&r), ["access", "refresh", "expires", "accountId", "email"]);
        assert_eq!(get(&r, "accountId"), Some(&json!("cg-1")));
        assert_eq!(get(&r, "email"), Some(&json!("me@x.io")));
    }

    #[tokio::test]
    async fn codex_갱신_실패는_오류_본문의_종류와_설명을_붙인다() {
        let (base, _) = serve(vec![(400, r#"{"error":"invalid_grant","error_description":"Token reused"}"#.into()), (401, r#"{"error":{"code":"token_expired","message":"gone"}}"#.into()), (500, "oops".into())]).await;
        assert_eq!(refresh_codex_at(&base, "r").await.unwrap_err(), "OpenAI Codex token refresh failed: 400 invalid_grant: Token reused");
        assert_eq!(refresh_codex_at(&base, "r").await.unwrap_err(), "OpenAI Codex token refresh failed: 401 token_expired: gone");
        assert_eq!(refresh_codex_at(&base, "r").await.unwrap_err(), "OpenAI Codex token refresh failed: 500");
        assert_eq!(codex_credentials(r#"{"access_token":"a","expires_in":1}"#, 0).unwrap_err(), "Token response missing required fields");
    }

    #[tokio::test]
    async fn google_갱신은_클라이언트_자격을_폼으로_보내고_프로젝트를_이어받는다() {
        let (base, seen) = serve(vec![(200, r#"{"access_token":"A2","expires_in":3599}"#.into())]).await;
        let r = refresh_google_at(&base, "Google Cloud", false, "R1", "proj-1").await.unwrap();
        let req = seen.lock().unwrap()[0].clone();
        let want = format!("client_id={}&client_secret={}&refresh_token=R1&grant_type=refresh_token", b64(GEMINI_CLIENT_ID_B64), b64(GEMINI_CLIENT_SECRET_B64));
        assert!(req.body.starts_with(&want), "{}", req.body);
        assert_eq!(keys(&r), ["refresh", "access", "expires", "projectId"]);
        assert_eq!(get(&r, "refresh"), Some(&json!("R1")));
        let (base, _) = serve(vec![(400, "bad".into())]).await;
        assert_eq!(refresh_google_at(&base, "Antigravity", true, "R", "p").await.unwrap_err(), "Antigravity token refresh failed: bad");
    }

    #[tokio::test]
    async fn xai_갱신은_발견_문서를_읽고_토큰_엔드포인트에_폼을_보낸다() {
        let id = jwt(json!({"sub": "u-1", "email": "A@B.io"}));
        let (tok, tok_seen) = serve(vec![(200, json!({"access_token": "AX", "id_token": id, "expires_in": 600}).to_string())]).await;
        let (disc, _) = serve(vec![(200, json!({"authorization_endpoint": "https://auth.x.ai/a", "token_endpoint": format!("{tok}/oauth/token")}).to_string())]).await;
        let r = refresh_xai_at(&format!("{disc}/.well-known/openid-configuration"), false, "R1", &[]).await.unwrap();
        assert_eq!(tok_seen.lock().unwrap()[0].body, "grant_type=refresh_token&client_id=b1a00492-073a-47ea-816f-4c329264a828&refresh_token=R1");
        assert_eq!(tok_seen.lock().unwrap()[0].header("accept"), Some("application/json"));
        assert_eq!(keys(&r), ["refresh", "access", "expires", "accountId", "email"]);
        assert_eq!((get(&r, "accountId"), get(&r, "email")), (Some(&json!("u-1")), Some(&json!("a@b.io"))));
        let exp = get(&r, "expires").unwrap().as_i64().unwrap();
        assert!((now_ms() + 480_000 - 5_000..=now_ms() + 480_000).contains(&exp));
        assert!(validate_xai_endpoint("https://evil.example/x").is_err());
        assert!(validate_xai_endpoint("http://auth.x.ai/x").is_err());
        assert!(validate_xai_endpoint("https://auth.x.ai/oauth/token").is_ok());
        assert!(refresh_xai_at("http://127.0.0.1:1/", true, "", &[]).await.unwrap_err().contains("do not include a refresh token"));
    }

    #[tokio::test]
    async fn xai_로그인은_발견_문서로_인증_주소를_만들고_코드를_교환한다() {
        let (tok, seen) = serve(vec![(200, json!({"access_token": "AX", "refresh_token": "RX", "expires_in": 600}).to_string())]).await;
        let (disc, _) = serve(vec![(200, json!({"authorization_endpoint": "https://auth.x.ai/oauth2/auth", "token_endpoint": format!("{tok}/oauth/token")}).to_string())]).await;
        let (auth, token) = discover_xai_at(&format!("{disc}/.well-known/openid-configuration"), false).await.unwrap();
        let url = xai_auth_url(&auth, XAI_REDIRECT_URI, "CH", "ST", "NO", &[("plan", "generic"), ("referrer", "gjc-grok-cli"), ("state", "x"), ("e", "")]);
        assert_eq!(
            url,
            "https://auth.x.ai/oauth2/auth?response_type=code&client_id=b1a00492-073a-47ea-816f-4c329264a828&redirect_uri=http%3A%2F%2F127.0.0.1%3A56121%2Fcallback&scope=openid+profile+email+offline_access+grok-cli%3Aaccess+api%3Aaccess&code_challenge=CH&code_challenge_method=S256&state=ST&nonce=NO&plan=generic&referrer=gjc-grok-cli"
        );
        let r = xai_exchange_at(&token, "CODE", XAI_REDIRECT_URI, "VER").await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].body, "grant_type=authorization_code&client_id=b1a00492-073a-47ea-816f-4c329264a828&code=CODE&redirect_uri=http%3A%2F%2F127.0.0.1%3A56121%2Fcallback&code_verifier=VER");
        assert_eq!(get(&r, "refresh"), Some(&json!("RX")));
        assert!(discover_xai_at(&format!("{disc}/.well-known/openid-configuration"), true).await.is_err());
        assert_eq!(random_uuid().len(), 36);
    }

    #[tokio::test]
    async fn grok_build_갱신은_scope와_추가_인자를_본문_끝에_더하고_기존_키는_덮지_않는다() {
        let (tok, seen) = serve(vec![(200, json!({"access_token": "AX", "expires_in": 600}).to_string())]).await;
        let (disc, _) = serve(vec![(200, json!({"authorization_endpoint": "https://auth.x.ai/a", "token_endpoint": format!("{tok}/oauth/token")}).to_string())]).await;
        let extra = [("scope", XAI_SCOPE), ("plan", "generic"), ("referrer", "gjc-grok-cli"), ("client_id", "x"), ("", "v"), ("empty", "")];
        refresh_xai_at(&format!("{disc}/.well-known/openid-configuration"), false, "R1", &extra).await.unwrap();
        assert_eq!(
            seen.lock().unwrap()[0].body,
            "grant_type=refresh_token&client_id=b1a00492-073a-47ea-816f-4c329264a828&refresh_token=R1&scope=openid+profile+email+offline_access+grok-cli%3Aaccess+api%3Aaccess&plan=generic&referrer=gjc-grok-cli"
        );
    }

    #[test]
    fn 나머지_공급자_응답_해석은_원본_규칙을_따른다() {
        // GitHub Copilot: 갱신 토큰이 곧 액세스 토큰, 만료 10년.
        let c = refresh_copilot("gho_x", Some("corp.ghe.com"), 1_000);
        assert_eq!(keys(&c), ["refresh", "access", "expires", "enterpriseUrl"]);
        assert_eq!(get(&c, "expires"), Some(&json!(1_000 + 315_576_000_000i64)));
        // GitLab: created_at 기준.
        let g = gitlab_credentials(r#"{"access_token":"a","refresh_token":"r","expires_in":7200,"created_at":1000}"#, 5).unwrap();
        assert_eq!(get(&g, "expires"), Some(&json!(1_000_000 + 7_200_000 - 300_000)));
        assert!(gitlab_credentials(r#"{"access_token":"a"}"#, 0).unwrap_err().contains("missing required fields"));
        // Cursor: JWT exp(없으면 지금+1시간).
        assert_eq!(cursor_token_expiry(&jwt(json!({"exp": 2000})), 0), 2_000_000 - 300_000);
        assert_eq!(cursor_token_expiry("opaque", 10), 10 + 3_600_000);
        // Kimi: 갱신 토큰 응답 생략 시 이전 토큰 유지.
        let k = kimi_credentials(r#"{"access_token":"a","expires_in":60}"#, "old", 0).unwrap();
        assert_eq!((get(&k, "refresh"), get(&k, "expires")), (Some(&json!("old")), Some(&json!(60_000 - 300_000))));
        assert!(kimi_credentials(r#"{"expires_in":60}"#, "old", 0).is_err());
    }

    #[tokio::test]
    async fn kimi_갱신은_호스트_환경변수로_가고_공통_헤더를_단다() {
        let (base, seen) = serve(vec![(200, r#"{"access_token":"KA","refresh_token":"KR","expires_in":900}"#.into()), (400, r#"{"error_description":"The provided authorization grant is invalid"}"#.into())]).await;
        let dir = tempfile::tempdir().unwrap();
        let r = refresh_kimi_at(&base, dir.path(), "R1").await.unwrap();
        let req = seen.lock().unwrap()[0].clone();
        assert_eq!(req.line, "POST /api/oauth/token HTTP/1.1");
        assert_eq!(req.body, "grant_type=refresh_token&refresh_token=R1&client_id=17e5f671-d194-4dfb-9706-5516cb48c098");
        assert_eq!(req.header("user-agent"), Some("KimiCLI/0.20.0"));
        assert_eq!(req.header("x-msh-platform"), Some("kimi_cli"));
        let id = std::fs::read_to_string(dir.path().join("kimi-device-id")).unwrap();
        assert_eq!(req.header("x-msh-device-id"), Some(id.trim()));
        assert_eq!(id.trim().len(), 32);
        assert_eq!(keys(&r), ["access", "refresh", "expires"]);
        let e = refresh_kimi_at(&base, dir.path(), "R1").await.unwrap_err();
        assert_eq!(e, "Kimi token refresh failed: 400: The provided authorization grant is invalid");
    }

    #[tokio::test]
    async fn 공급자_분기는_만료_없는_공급자를_그대로_돌려주고_미구현을_알린다() {
        let cred: Map<String, Value> = serde_json::from_value(json!({"access": "k", "refresh": "k", "expires": 1})).unwrap();
        let r = refresh_token("openrouter", &cred, std::path::Path::new("/nonexistent")).await.unwrap();
        assert_eq!(credentials_map(r), cred);
        assert!(refresh_token("kiro", &cred, std::path::Path::new("/x")).await.unwrap_err().contains("not implemented"));
        assert_eq!(refresh_token("nope", &cred, std::path::Path::new("/x")).await.unwrap_err(), "Unknown OAuth provider: nope");
        assert_eq!(refresh_token("google-gemini-cli", &cred, std::path::Path::new("/x")).await.unwrap_err(), "Google Cloud credentials missing projectId");
    }
}
