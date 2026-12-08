//! OAuth 로그인의 요청 쪽(권한 부여 URL 만들기, 코드 교환, 기기 코드 흐름). 터미널 입출력·콜백 서버는 `gjc-cli/src/oauth_login.rs`.
//! 원본: `anthropic.ts`·`openai-codex.ts`·`github-copilot.ts`.
//!
//! 결과 자격은 갱신과 같은 `Refreshed`(키 차례 보존)다. 로그인 결과의 키 차례가 `agent.db` `data`의 키 차례가 된다.

use serde_json::{Value, json};
use std::time::Duration;

use super::{ANTHROPIC_CLIENT_ID, ANTHROPIC_TOKEN_URL, CODEX_CLIENT_ID, CODEX_TOKEN_URL, Refreshed, anthropic_credentials, client, codex_credentials, now_ms, openai_error_message, read_body};
use crate::google_auth::form_encode;

pub const ANTHROPIC_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
/// 원본 `ANTHROPIC_MANUAL_REDIRECT_URI`: 코드를 화면에 보여 주는 페이지. 환경으로 바꿀 수 없게 상수로 둔다(코드 유출 경로가 되므로).
pub const ANTHROPIC_MANUAL_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
pub const ANTHROPIC_CALLBACK_PORT: u16 = 54545;
pub const ANTHROPIC_CALLBACK_PATH: &str = "/callback";
const ANTHROPIC_SCOPES: &str = "org:create_api_key user:profile user:inference";

pub const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const CODEX_CALLBACK_PORT: u16 = 1455;
pub const CODEX_CALLBACK_PATH: &str = "/auth/callback";
const CODEX_SCOPE: &str = "openid profile email offline_access";
/// 원본 `OPENAI_HEADER_VALUES.ORIGINATOR_CODEX`.
pub const CODEX_ORIGINATOR: &str = "codex_cli_rs";
pub const CODEX_DEVICE_USERCODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
pub const CODEX_DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
pub const CODEX_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
pub const CODEX_DEVICE_AUTH_URL: &str = "https://auth.openai.com/codex/device";
pub const CODEX_WORKSPACE_LOOKUP_URL: &str = "https://chatgpt.com/backend-api/wham/accounts/check";
const CODEX_WORKSPACE_LOOKUP_TIMEOUT_MS: u64 = 5_000;
const DEVICE_POLL_SAFETY_MARGIN_MS: u64 = 3_000;
const DEVICE_MAX_POLLS: u32 = 120;

/// `?`로 이어 붙이는 `URLSearchParams` 쿼리.
fn query(pairs: &[(&str, &str)]) -> String {
    form_encode(pairs)
}

/// 원본 `AnthropicOAuthFlow.generateAuthUrl`(`anthropic.ts:131`): 쿼리 키 차례까지 같다.
pub fn anthropic_auth_url(state: &str, redirect_uri: &str, challenge: &str) -> String {
    let q = query(&[
        ("code", "true"),
        ("client_id", ANTHROPIC_CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("scope", ANTHROPIC_SCOPES),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
    ]);
    format!("{ANTHROPIC_AUTHORIZE_URL}?{q}")
}

pub fn anthropic_instructions(manual: bool) -> &'static str {
    if manual {
        "Complete login in your browser. Anthropic will show an authorization code — paste it here."
    } else {
        "Complete login in your browser. If the browser cannot reach this machine, paste the final redirect URL or authorization code when prompted. To pair by code instead, cancel this login and run /login anthropic --manual."
    }
}

/// 원본 `exchangeToken`(`anthropic.ts:158`): 코드에 `#상태`가 붙어 있으면 갈라 쓴다. JSON 본문, 30초 제한.
pub async fn anthropic_exchange_at(url: &str, code: &str, state: &str, redirect_uri: &str, verifier: &str) -> Result<Refreshed, String> {
    let (mut ex_code, mut ex_state) = (code, state);
    if let Some(i) = code.find('#') {
        ex_code = &code[..i];
        if code.len() > i + 1 {
            ex_state = &code[i + 1..];
        }
    }
    let body = json!({"grant_type": "authorization_code", "client_id": ANTHROPIC_CLIENT_ID, "code": ex_code, "state": ex_state, "redirect_uri": redirect_uri, "code_verifier": verifier}).to_string();
    let fail = |details: String| format!("Token exchange request failed. url={url}; redirect_uri={redirect_uri}; response_type=authorization_code; details={details}");
    let resp = client()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(30))
        .body(body)
        .send()
        .await
        .map_err(|e| fail(format!("Error: {e}")))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(fail(format!("Error: HTTP request failed. status={status}; url={url}; body={text}")));
    }
    anthropic_credentials(&text, "", now_ms(), url)
}

pub async fn anthropic_exchange(code: &str, state: &str, redirect_uri: &str, verifier: &str) -> Result<Refreshed, String> {
    anthropic_exchange_at(ANTHROPIC_TOKEN_URL, code, state, redirect_uri, verifier).await
}

/// 원본 `OpenAICodexOAuthFlow.generateAuthUrl`(`openai-codex.ts:113`).
pub fn codex_auth_url(state: &str, redirect_uri: &str, challenge: &str, originator: &str) -> String {
    let q = query(&[
        ("response_type", "code"),
        ("client_id", CODEX_CLIENT_ID),
        ("redirect_uri", redirect_uri),
        ("scope", CODEX_SCOPE),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", originator),
    ]);
    format!("{CODEX_AUTHORIZE_URL}?{q}")
}

/// 원본 `fetchWorkspaceName`(#8007/#8011): ChatGPT 워크스페이스 표시 이름 조회(최선 노력, 실패 시 None).
/// 개인 플랜(`structure == "personal"`)이고 이름이 비어 있으면 `"Personal"`을 돌려준다.
pub async fn fetch_codex_workspace_name_at(url: &str, access_token: &str, workspace_id: &str) -> Option<String> {
    let resp = client()
        .get(url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("ChatGPT-Account-Id", workspace_id)
        .header("originator", CODEX_ORIGINATOR)
        .timeout(Duration::from_millis(CODEX_WORKSPACE_LOOKUP_TIMEOUT_MS))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    let body: Value = serde_json::from_str(&text).ok()?;
    let accounts = body.get("accounts")?.as_array()?;
    let workspace = accounts
        .iter()
        .find(|a| a.get("id").and_then(Value::as_str) == Some(workspace_id))?;
    if let Some(name) = workspace.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(name.to_string());
    }
    (workspace.get("structure").and_then(Value::as_str) == Some("personal")).then(|| "Personal".to_string())
}

pub async fn fetch_codex_workspace_name(access_token: &str, workspace_id: &str) -> Option<String> {
    fetch_codex_workspace_name_at(CODEX_WORKSPACE_LOOKUP_URL, access_token, workspace_id).await
}

/// 원본 `exchangeCodeForToken`(`openai-codex.ts:137`): 폼 본문, 15초 제한, 액세스 토큰 JWT에서 계정 ID가 나와야 한다.
/// `workspace_lookup_url`이 주어지면 로그인 시점의 워크스페이스 이름(`organizationName`)을 함께 채운다.
pub async fn codex_exchange_with_workspace_url(
    url: &str,
    workspace_lookup_url: Option<&str>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Refreshed, String> {
    let body = form_encode(&[("grant_type", "authorization_code"), ("client_id", CODEX_CLIENT_ID), ("code", code), ("code_verifier", verifier), ("redirect_uri", redirect_uri)]);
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
        return Err(format!("Token exchange failed: {detail}"));
    }
    let mut creds = codex_credentials(&text, now_ms())?;
    let account_id = creds
        .iter()
        .find_map(|(k, v)| (*k == "accountId").then(|| v.as_ref().and_then(Value::as_str).map(str::to_string)).flatten());
    let Some(account_id) = account_id else {
        return Err("Failed to extract accountId from token".into());
    };
    let access_token = creds
        .iter()
        .find_map(|(k, v)| (*k == "access").then(|| v.as_ref().and_then(Value::as_str).map(str::to_string)).flatten());
    if let (Some(lookup_url), Some(access)) = (workspace_lookup_url, access_token)
        && let Some(org_name) = fetch_codex_workspace_name_at(lookup_url, &access, &account_id).await
    {
        creds.push(("organizationName", Some(Value::String(org_name))));
    }
    Ok(creds)
}

pub async fn codex_exchange_at(url: &str, code: &str, verifier: &str, redirect_uri: &str) -> Result<Refreshed, String> {
    codex_exchange_with_workspace_url(url, None, code, verifier, redirect_uri).await
}

pub async fn codex_exchange(code: &str, verifier: &str, redirect_uri: &str) -> Result<Refreshed, String> {
    codex_exchange_with_workspace_url(CODEX_TOKEN_URL, Some(CODEX_WORKSPACE_LOOKUP_URL), code, verifier, redirect_uri).await
}

/// 기기 코드 흐름의 시작 응답(원본 `loginOpenAICodexDevice`).
pub struct CodexDevice {
    pub device_auth_id: String,
    pub user_code: String,
    pub poll_interval_ms: u64,
}

pub async fn codex_device_start_at(url: &str) -> Result<CodexDevice, String> {
    let resp = client()
        .post(url)
        .header("Content-Type", "application/json")
        .timeout(Duration::from_secs(15))
        .body(json!({"client_id": CODEX_CLIENT_ID}).to_string())
        .send()
        .await
        .map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        return Err(format!("Device authorization initiation failed: {status}"));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected device response: {e}"))?;
    let id = v.get("device_auth_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let user = v.get("user_code").and_then(Value::as_str).filter(|s| !s.is_empty());
    let (Some(id), Some(user)) = (id, user) else { return Err("Device authorization response missing required fields".into()) };
    // `interval`은 숫자나 숫자 문자열. 못 읽거나 0이면 5초.
    let secs = match v.get("interval") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(5.0),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|n| *n != 0).map_or(5.0, |n| n as f64),
        _ => 5.0,
    };
    Ok(CodexDevice { device_auth_id: id.to_string(), user_code: user.to_string(), poll_interval_ms: (secs * 1000.0) as u64 + DEVICE_POLL_SAFETY_MARGIN_MS })
}

/// 기기 코드 폴링(원본 `openai-codex.ts:240`). 첫 대기는 `min(간격, 5초)`, 이후 간격. 403·404는 승인 대기. 최대 120번.
/// 승인되면 코드 교환까지 한다. `sleep_scale`은 시험이 대기를 줄이는 데 쓴다(1.0이 원본).
pub async fn codex_device_poll_at(token_url: &str, exchange_url: &str, dev: &CodexDevice, sleep_scale: f64, cancelled: &dyn Fn() -> bool) -> Result<Refreshed, String> {
    for poll in 0..DEVICE_MAX_POLLS {
        let wait = if poll == 0 { dev.poll_interval_ms.min(5_000) } else { dev.poll_interval_ms };
        tokio::time::sleep(Duration::from_millis((wait as f64 * sleep_scale) as u64)).await;
        if cancelled() {
            return Err("Device authorization cancelled".into());
        }
        let resp = client()
            .post(token_url)
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(15))
            .body(json!({"device_auth_id": dev.device_auth_id, "user_code": dev.user_code}).to_string())
            .send()
            .await
            .map_err(|e| crate::bedrock::network_message(&e))?;
        let (status, text) = read_body(resp).await;
        if status == 403 || status == 404 {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("Device token polling failed: {status}"));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected device token response: {e}"))?;
        let code = v.get("authorization_code").and_then(Value::as_str).filter(|s| !s.is_empty());
        let verifier = v.get("code_verifier").and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(code), Some(verifier)) = (code, verifier) else { return Err("Device token response missing authorization_code or code_verifier".into()) };
        return codex_exchange_at(exchange_url, code, verifier, CODEX_DEVICE_REDIRECT_URI).await;
    }
    Err("Device authorization timed out — user did not complete login in time".into())
}

// ───────────────────────── GitHub Copilot(기기 코드) ─────────────────────────

pub const COPILOT_CLIENT_ID: &str = "Ov23li8tweQw6odWQebz";
/// 원본 `COPILOT_USER_AGENT`.
pub const COPILOT_USER_AGENT: &str = "opencode/1.3.15";

/// 원본 `normalizeDomain`: URL이든 호스트든 호스트 이름만 뽑는다. 못 읽으면 `None`.
pub fn normalize_domain(input: &str) -> Option<String> {
    let t = input.trim();
    if t.is_empty() {
        return None;
    }
    let rest = t.split_once("://").map_or(t, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(stripped) = host_port.strip_prefix('[') { stripped.split(']').next().unwrap_or("") } else { host_port.split(':').next().unwrap_or("") };
    (!host.is_empty() && !host.contains(char::is_whitespace)).then(|| host.to_lowercase())
}

fn is_public_github_host(h: &str) -> bool {
    matches!(h.trim().to_lowercase().as_str(), "api.github.com" | "github.com" | "www.github.com")
}

/// 원본 `normalizeGitHubCopilotEnterpriseDomain`: 공개 GitHub 호스트는 엔터프라이즈가 아니다.
pub fn normalize_enterprise_domain(input: Option<&str>) -> Option<String> {
    let t = input?.trim();
    if t.is_empty() {
        return None;
    }
    let n = normalize_domain(t).unwrap_or_else(|| t.to_lowercase());
    (!n.is_empty() && !is_public_github_host(&n)).then_some(n)
}

/// 원본 `getGitHubCopilotBaseUrl`.
pub fn copilot_base_url(enterprise: Option<&str>) -> String {
    match normalize_enterprise_domain(enterprise) {
        None => "https://api.githubcopilot.com".into(),
        Some(d) if d.starts_with("copilot-api.") => format!("https://{d}"),
        Some(d) => format!("https://copilot-api.{d}"),
    }
}

pub struct CopilotDevice {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: f64,
    pub expires_in: f64,
}

async fn copilot_post_json(url: &str, body: Value) -> Result<Value, String> {
    let resp = client()
        .post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", COPILOT_USER_AGENT)
        .body(body.to_string())
        .send()
        .await
        .map_err(|e| crate::bedrock::network_message(&e))?;
    let (status, text) = read_body(resp).await;
    if !(200..300).contains(&status) {
        let reason = reqwest::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
        return Err(format!("{status} {reason}: {text}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("Unexpected response: {e}"))
}

/// 원본 `startDeviceFlow`(`github-copilot.ts:119`). `domain`은 `github.com`이나 엔터프라이즈 호스트.
pub async fn copilot_device_start_at(base: &str) -> Result<CopilotDevice, String> {
    let data = copilot_post_json(&format!("{base}/login/device/code"), json!({"client_id": COPILOT_CLIENT_ID, "scope": "read:user"})).await?;
    let Some(obj) = data.as_object() else { return Err("Invalid device code response".into()) };
    let s = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
    let n = |k: &str| obj.get(k).and_then(Value::as_f64);
    match (s("device_code"), s("user_code"), s("verification_uri"), n("interval"), n("expires_in")) {
        (Some(device_code), Some(user_code), Some(verification_uri), Some(interval), Some(expires_in)) => Ok(CopilotDevice { device_code, user_code, verification_uri, interval, expires_in }),
        _ => Err("Invalid device code response fields".into()),
    }
}

/// 원본 `pollForGitHubAccessToken`(`github-copilot.ts:153`): 간격 × 1.2(`slow_down` 뒤 1.4)만큼 기다리며 승인을 폴링한다.
/// `floor_ms`·`scale_ms`는 원본의 `pollIntervalFloorMs`(1000)·`pollIntervalScaleMs`(1000)로, 시험이 줄여 쓴다.
pub async fn copilot_poll_at(base: &str, dev: &CopilotDevice, floor_ms: f64, scale_ms: f64, cancelled: &dyn Fn() -> bool) -> Result<String, String> {
    let url = format!("{base}/login/oauth/access_token");
    let deadline = std::time::Instant::now() + Duration::from_millis((dev.expires_in * 1000.0) as u64);
    let mut interval_ms = floor_ms.max((dev.interval * scale_ms).floor());
    let mut multiplier = 1.2_f64;
    let mut slow_downs = 0;
    while std::time::Instant::now() < deadline {
        if cancelled() {
            return Err("Login cancelled".into());
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as f64;
        let wait = (interval_ms * multiplier).ceil().min(remaining);
        tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        let raw = copilot_post_json(&url, json!({"client_id": COPILOT_CLIENT_ID, "device_code": dev.device_code, "grant_type": "urn:ietf:params:oauth:grant-type:device_code"})).await?;
        if let Some(tok) = raw.get("access_token").and_then(Value::as_str) {
            return Ok(tok.to_string());
        }
        if let Some(err) = raw.get("error").and_then(Value::as_str) {
            match err {
                "authorization_pending" => continue,
                "slow_down" => {
                    slow_downs += 1;
                    interval_ms = match raw.get("interval").and_then(Value::as_f64) {
                        Some(i) if i > 0.0 => floor_ms.max(i * scale_ms),
                        _ => floor_ms.max(interval_ms + 5.0 * scale_ms),
                    };
                    multiplier = 1.4;
                    continue;
                }
                _ => {
                    let suffix = raw.get("error_description").and_then(Value::as_str).filter(|d| !d.is_empty()).map(|d| format!(": {d}")).unwrap_or_default();
                    return Err(format!("Device flow failed: {err}{suffix}"));
                }
            }
        }
    }
    if slow_downs > 0 {
        return Err("Device flow timed out after one or more slow_down responses. This is often caused by clock drift in WSL or VM environments. Please sync or restart the VM clock and try again.".into());
    }
    Err("Device flow timed out".into())
}

/// 로그인 결과 자격(원본 `loginGitHubCopilot`): GitHub 토큰을 그대로 쓰고 만료는 10년 뒤.
pub fn copilot_credentials(token: &str, enterprise: Option<&str>) -> Refreshed {
    super::refresh_copilot(token, enterprise, now_ms())
}

/// 원본 `enableGitHubCopilotModel`: 모델 정책을 켠다. 성공 여부만 돌려준다.
pub async fn copilot_enable_model(token: &str, model_id: &str, enterprise: Option<&str>) -> bool {
    let url = format!("{}/models/{model_id}/policy", copilot_base_url(enterprise));
    let resp = client()
        .post(url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", COPILOT_USER_AGENT)
        .header("openai-intent", "chat-policy")
        .header("x-interaction-type", "chat-policy")
        .body(json!({"state": "enabled"}).to_string())
        .send()
        .await;
    resp.is_ok_and(|r| r.status().is_success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::tests::serve;

    #[test]
    fn 권한_부여_url은_원본_쿼리_차례와_인코딩을_따른다() {
        assert_eq!(
            anthropic_auth_url("st", "http://localhost:54545/callback", "CH"),
            "https://claude.ai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference&code_challenge=CH&code_challenge_method=S256&state=st"
        );
        assert_eq!(
            codex_auth_url("st", "http://localhost:1455/auth/callback", "CH", "codex_cli_rs"),
            "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&scope=openid+profile+email+offline_access&code_challenge=CH&code_challenge_method=S256&state=st&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codex_cli_rs"
        );
    }

    #[tokio::test]
    async fn anthropic_코드_교환은_코드의_상태_조각을_갈라_보낸다() {
        let (base, seen) = serve(vec![(200, r#"{"access_token":"A","refresh_token":"R","expires_in":28800,"account":{"uuid":"u"}}"#.into())]).await;
        let r = anthropic_exchange_at(&format!("{base}/v1/oauth/token"), "CODE#STATE2", "st", "https://platform.claude.com/oauth/code/callback", "VER").await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].body, r#"{"grant_type":"authorization_code","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","code":"CODE","state":"STATE2","redirect_uri":"https://platform.claude.com/oauth/code/callback","code_verifier":"VER"}"#);
        assert_eq!(r.iter().map(|(k, _)| *k).collect::<Vec<_>>(), ["refresh", "access", "expires", "accountId", "email", "organizationId", "organizationName"]);
        let (base, _) = serve(vec![(400, "nope".into())]).await;
        let e = anthropic_exchange_at(&base, "C", "s", "http://r", "V").await.unwrap_err();
        assert!(e.starts_with("Token exchange request failed. url=") && e.contains("redirect_uri=http://r; response_type=authorization_code") && e.contains("status=400"), "{e}");
    }

    #[tokio::test]
    async fn codex_코드_교환은_폼을_보내고_계정_id가_없으면_실패한다() {
        let ok = format!("h.{}.s", base64_url(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"cg"}}"#));
        let (base, seen) = serve(vec![(200, serde_json::json!({"access_token": ok, "refresh_token": "R", "expires_in": 10}).to_string()), (200, r#"{"access_token":"x.y.z","refresh_token":"R","expires_in":10}"#.into())]).await;
        let r = codex_exchange_at(&base, "CODE", "VER", "http://localhost:1455/auth/callback").await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].body, "grant_type=authorization_code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&code=CODE&code_verifier=VER&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback");
        assert_eq!(r.iter().map(|(k, _)| *k).collect::<Vec<_>>(), ["access", "refresh", "expires", "accountId", "email", "organizationId"]);
        assert_eq!(codex_exchange_at(&base, "C", "V", "r").await.unwrap_err(), "Failed to extract accountId from token");
    }

    #[tokio::test]
    async fn codex_워크스페이스_이름은_팀명_또는_personal로_채운다() {
        let ok = format!("h.{}.s", base64_url(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"ws-team"}}"#));
        let (tok, _) = serve(vec![(200, serde_json::json!({"access_token": ok, "refresh_token": "R", "expires_in": 10}).to_string())]).await;
        let (ws, seen) = serve(vec![(200, r#"{"accounts":[{"id":"ws-team","name":"Acme Eng","structure":"workspace"}]}"#.into())]).await;
        let r = codex_exchange_with_workspace_url(&tok, Some(&ws), "C", "V", "http://r").await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].header("chatgpt-account-id"), Some("ws-team"));
        assert_eq!(r.iter().find(|(k, _)| *k == "organizationName").and_then(|(_, v)| v.as_ref()), Some(&json!("Acme Eng")));

        let (ws_p, _) = serve(vec![(200, r#"{"accounts":[{"id":"ws-p","name":"","structure":"personal"}]}"#.into())]).await;
        assert_eq!(fetch_codex_workspace_name_at(&ws_p, "tok", "ws-p").await.as_deref(), Some("Personal"));
    }

    fn base64_url(s: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s)
    }

    #[tokio::test]
    async fn codex_기기_코드는_시작_응답을_읽고_승인_대기_뒤_코드를_교환한다() {
        let (base, _) = serve(vec![(200, r#"{"device_auth_id":"D1","user_code":"AB-CD","interval":"7"}"#.into())]).await;
        let dev = codex_device_start_at(&base).await.unwrap();
        assert_eq!((dev.device_auth_id.as_str(), dev.user_code.as_str(), dev.poll_interval_ms), ("D1", "AB-CD", 10_000));
        let ok = format!("h.{}.s", base64_url(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"cg"}}"#));
        let (poll, seen) = serve(vec![(403, "{}".into()), (404, "{}".into()), (200, r#"{"authorization_code":"AC","code_verifier":"CV"}"#.into())]).await;
        let (exch, eseen) = serve(vec![(200, serde_json::json!({"access_token": ok, "refresh_token": "R", "expires_in": 5}).to_string())]).await;
        let r = codex_device_poll_at(&poll, &exch, &dev, 0.0, &|| false).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert_eq!(seen.lock().unwrap()[0].body, r#"{"device_auth_id":"D1","user_code":"AB-CD"}"#);
        assert!(eseen.lock().unwrap()[0].body.contains("redirect_uri=https%3A%2F%2Fauth.openai.com%2Fdeviceauth%2Fcallback") && eseen.lock().unwrap()[0].body.contains("code_verifier=CV"));
        assert_eq!(r.len(), 6);
        let (bad, _) = serve(vec![(500, "{}".into())]).await;
        assert_eq!(codex_device_poll_at(&bad, &exch, &dev, 0.0, &|| false).await.unwrap_err(), "Device token polling failed: 500");
        assert_eq!(codex_device_poll_at(&bad, &exch, &dev, 0.0, &|| true).await.unwrap_err(), "Device authorization cancelled");
    }

    #[test]
    fn copilot_도메인_정규화는_공개_호스트를_엔터프라이즈로_치지_않는다() {
        assert_eq!(normalize_domain("https://Corp.GHE.com/path"), Some("corp.ghe.com".into()));
        assert_eq!(normalize_domain("corp.ghe.com:8443"), Some("corp.ghe.com".into()));
        assert_eq!(normalize_domain("  "), None);
        assert_eq!(normalize_enterprise_domain(Some("github.com")), None);
        assert_eq!(normalize_enterprise_domain(Some("https://api.github.com")), None);
        assert_eq!(normalize_enterprise_domain(Some("corp.ghe.com")), Some("corp.ghe.com".into()));
        assert_eq!(copilot_base_url(None), "https://api.githubcopilot.com");
        assert_eq!(copilot_base_url(Some("corp.ghe.com")), "https://copilot-api.corp.ghe.com");
        assert_eq!(copilot_base_url(Some("copilot-api.corp.ghe.com")), "https://copilot-api.corp.ghe.com");
    }

    #[tokio::test]
    async fn copilot_기기_코드는_대기_응답과_느림_응답을_거쳐_토큰을_받는다() {
        let (base, seen) = serve(vec![
            (200, r#"{"device_code":"DC","user_code":"UC-1","verification_uri":"https://github.com/login/device","interval":5,"expires_in":900}"#.into()),
            (200, r#"{"error":"authorization_pending"}"#.into()),
            (200, r#"{"error":"slow_down","interval":10}"#.into()),
            (200, r#"{"access_token":"gho_tok","token_type":"bearer"}"#.into()),
        ])
        .await;
        let dev = copilot_device_start_at(&base).await.unwrap();
        let req = seen.lock().unwrap()[0].clone();
        assert_eq!(req.line, "POST /login/device/code HTTP/1.1");
        assert_eq!(req.body, r#"{"client_id":"Ov23li8tweQw6odWQebz","scope":"read:user"}"#);
        assert_eq!(req.header("user-agent"), Some("opencode/1.3.15"));
        // 간격 단위를 0.001로 줄여 시험이 빨리 끝나게 한다.
        let tok = copilot_poll_at(&base, &dev, 1.0, 1.0, &|| false).await.unwrap();
        assert_eq!(tok, "gho_tok");
        let polls = seen.lock().unwrap().iter().skip(1).map(|r| (r.line.clone(), r.body.clone())).collect::<Vec<_>>();
        assert_eq!(polls.len(), 3);
        assert_eq!(polls[0], ("POST /login/oauth/access_token HTTP/1.1".into(), r#"{"client_id":"Ov23li8tweQw6odWQebz","device_code":"DC","grant_type":"urn:ietf:params:oauth:grant-type:device_code"}"#.into()));
        let (bad, _) = serve(vec![(200, r#"{"error":"access_denied","error_description":"no"}"#.into())]).await;
        let dev2 = CopilotDevice { device_code: "d".into(), user_code: "u".into(), verification_uri: "v".into(), interval: 0.0, expires_in: 5.0 };
        assert_eq!(copilot_poll_at(&bad, &dev2, 1.0, 1.0, &|| false).await.unwrap_err(), "Device flow failed: access_denied: no");
    }
}
