//! 이벤트 웹훅 설정 읽기와 검사(전달은 하지 않는다). 원본 `coordinator-mcp/event-webhook.ts` 104-197.
//!
//! 값은 신뢰 출처(프로세스 환경 + 에이전트·설정 루트·홈 `.env`)에서만 찾는다. cwd `.env`는 보지 않는다(원본 `webhookEnvValue`의 주석).

use std::collections::BTreeSet;

use crate::util::{js_trim, valid_session_id};

pub const ENV_URL: &str = "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_URL";
pub const ENV_SESSION_IDS: &str = "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_SESSION_IDS";
pub const ENV_TOKEN_FILE: &str = "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_TOKEN_FILE";
pub const ENV_TIMEOUT_MS: &str = "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_TIMEOUT_MS";
pub const ENV_MAX_ATTEMPTS: &str = "GJC_COORDINATOR_MCP_EVENT_WEBHOOK_MAX_ATTEMPTS";

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MAX_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_ATTEMPTS: u64 = 5;
const MAX_MAX_ATTEMPTS: u64 = 10;
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// 원본 `EventWebhookConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    pub url: String,
    pub token_file: Option<String>,
    pub session_ids: Option<BTreeSet<String>>,
    pub timeout_ms: u64,
    pub max_attempts: u64,
}

/// 원본 `boundedWebhookEnvInt`: 십진 숫자만 받고, 0이거나 숫자가 아니면 기본값, 넘치면 상한.
fn bounded_env_int(raw: Option<&str>, fallback: u64, max: u64) -> u64 {
    let Some(raw) = raw else { return fallback };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return fallback;
    }
    // 아주 긴 숫자 문자열도 "허용되는 만큼 크게"를 뜻하므로 상한으로 자른다.
    match raw.parse::<u64>() {
        Ok(0) => fallback,
        Ok(parsed) => parsed.min(max),
        Err(_) => max,
    }
}

/// 원본 `parseEventWebhookConfig`. `lookup`은 신뢰 출처 조회기다(값은 자르고 빈 값은 없는 것으로 본다).
pub fn parse_event_webhook_config(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Option<WebhookConfig>, String> {
    let value = |name: &str| lookup(name).map(|v| js_trim(&v).to_string()).filter(|v| !v.is_empty());
    let Some(raw_url) = value(ENV_URL) else { return Ok(None) };
    let parsed = url::Url::parse(&raw_url).map_err(|_| "coordinator_event_webhook_url_invalid".to_string())?;
    let host = parsed.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_lowercase();
    let scheme = parsed.scheme();
    if scheme != "https" && !(scheme == "http" && LOOPBACK_HOSTS.contains(&host.as_str())) {
        return Err("coordinator_event_webhook_url_not_allowed".into());
    }
    let session_ids = value(ENV_SESSION_IDS).map(|raw| raw.split(',').map(js_trim).filter(|id| valid_session_id(id)).map(str::to_string).collect::<BTreeSet<_>>());
    let token_file = value(ENV_TOKEN_FILE).unwrap_or_default();
    if !token_file.is_empty() && !token_file.starts_with('/') {
        return Err("coordinator_event_webhook_token_file_invalid".into());
    }
    Ok(Some(WebhookConfig {
        url: raw_url,
        token_file: (!token_file.is_empty()).then_some(token_file),
        session_ids,
        timeout_ms: bounded_env_int(value(ENV_TIMEOUT_MS).as_deref(), DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS),
        max_attempts: bounded_env_int(value(ENV_MAX_ATTEMPTS).as_deref(), DEFAULT_MAX_ATTEMPTS, MAX_MAX_ATTEMPTS),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(pairs: &[(&str, &str)]) -> Result<Option<WebhookConfig>, String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        parse_event_webhook_config(&|name| map.get(name).cloned())
    }

    #[test]
    fn unset_is_none_and_url_rules() {
        assert_eq!(parse(&[]), Ok(None));
        assert!(parse(&[(ENV_URL, "https://example.invalid/h")]).unwrap().is_some());
        assert!(parse(&[(ENV_URL, "http://127.0.0.1:9/x")]).unwrap().is_some());
        assert!(parse(&[(ENV_URL, "http://[::1]:9/x")]).unwrap().is_some());
        assert_eq!(parse(&[(ENV_URL, "http://example.com/x")]), Err("coordinator_event_webhook_url_not_allowed".into()));
        assert_eq!(parse(&[(ENV_URL, "::bad")]), Err("coordinator_event_webhook_url_invalid".into()));
    }

    #[test]
    fn token_file_sessions_and_bounds() {
        let base = (ENV_URL, "https://example.invalid/h");
        assert_eq!(parse(&[base, (ENV_TOKEN_FILE, "rel/t")]), Err("coordinator_event_webhook_token_file_invalid".into()));
        let config = parse(&[base, (ENV_SESSION_IDS, "a, b ,../c,a"), (ENV_TIMEOUT_MS, "99999"), (ENV_MAX_ATTEMPTS, "x")]).unwrap().unwrap();
        assert_eq!(config.session_ids.unwrap().len(), 2);
        assert_eq!((config.timeout_ms, config.max_attempts), (30_000, 5));
        let config = parse(&[base, (ENV_TIMEOUT_MS, "99999999999999999999999"), (ENV_MAX_ATTEMPTS, "0")]).unwrap().unwrap();
        assert_eq!((config.timeout_ms, config.max_attempts), (30_000, 5));
    }
}
