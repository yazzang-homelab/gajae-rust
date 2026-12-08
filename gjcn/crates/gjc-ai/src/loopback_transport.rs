//! 루프백 직접 전송(프록시 우회·리다이렉트 차단) 판정 및 HTTP 클라이언트(원본 `utils/loopback-transport.ts`, #7882, #8208).

use std::net::IpAddr;
use std::time::Duration;

/// 루프백 호스트인지 판정한다(원본 `isLoopbackHost`: `localhost`, `localhost.`, `127.*`, `::1`, `::ffff:127.*`).
pub fn is_loopback_host(hostname: &str) -> bool {
    let host = hostname
        .trim()
        .to_ascii_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host)
        .trim_end_matches('.');
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.octets()[0] == 127,
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.octets()[0] == 127)
            }
        };
    }
    false
}

/// 원본 `isLoopbackEndpointUrl`: `http:`/`https:`이면서 호스트가 루프백 리터럴 또는 `localhost`.
pub fn is_loopback_endpoint_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(is_loopback_host)
}

/// 원본 `isDirectLoopbackHost`: `is_loopback_host` 또는 `*.localhost`(`*.localhost.`).
pub fn is_direct_loopback_host(hostname: &str) -> bool {
    if is_loopback_host(hostname) {
        return true;
    }
    let host = hostname.trim().to_ascii_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host)
        .trim_end_matches('.');
    host.ends_with(".localhost")
}

/// 원본 `isDirectLoopbackEndpointUrl`: 모델 발견(discovery) 및 direct-loopback 프로바이더가 직접 소켓으로 연결할 URL인지 판정한다.
pub fn is_direct_loopback_endpoint_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(is_direct_loopback_host)
}

/// 추론 요청에 루프백 직접 전송을 강제하는 프로바이더인지 판정한다(원본 `usesLoopbackDirectTransport`, #7882).
/// 오직 `"rapid-mlx"`만 프록시 격리 루프백 소켓 계약을 갖는다.
pub fn uses_loopback_direct_transport(provider: &str) -> bool {
    provider == "rapid-mlx"
}

/// 프록시를 무시하고 리다이렉트를 따라가지 않는 루프백 직접 HTTP 클라이언트.
pub fn loopback_direct_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("gjcn/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .gzip(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(std::env::var("NODE_TLS_REJECT_UNAUTHORIZED").is_ok_and(|v| v == "0"))
        .build()
        .unwrap_or_default()
}

/// 추론용 HTTP 클라이언트 선택(원본 `resolveProviderFetch`).
/// `rapid-mlx`의 루프백 목적지만 직접 전송을 쓰고, 나머지 프로바이더는 기본 클라이언트를 유지한다.
pub fn client_for_provider(provider: &str, url: &str) -> reqwest::Client {
    if uses_loopback_direct_transport(provider) && is_direct_loopback_endpoint_url(url) {
        loopback_direct_client()
    } else {
        crate::default_client()
    }
}

/// 모델 발견(catalog discovery)용 HTTP 클라이언트 선택(원본 `fetchDiscovery`, #8208).
/// 프로바이더에 관계없이 모든 루프백 목적지는 프록시 없이 직접 연결한다.
pub fn discovery_client_for_url(url: &str) -> reqwest::Client {
    if is_direct_loopback_endpoint_url(url) {
        loopback_direct_client()
    } else {
        crate::default_client()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_host_variants() {
        for h in ["localhost", "localhost.", "LOCALHOST.", "127.0.0.1", "127.42.0.9", "::1", "[::1]", "::ffff:127.0.0.1", "[::ffff:127.0.0.1]"] {
            assert!(is_loopback_host(h), "{h} should be loopback");
            assert!(is_direct_loopback_host(h), "{h} should be direct loopback");
        }
        assert!(!is_loopback_host("api.localhost"));
        assert!(is_direct_loopback_host("api.localhost"));
        assert!(is_direct_loopback_host("sub.api.localhost."));
        for h in ["example.com", "10.0.0.1", "192.168.1.1", "0.0.0.0", "127.0.0.1.evil.com", "localhost.evil.com"] {
            assert!(!is_loopback_host(h), "{h} should not be loopback");
            assert!(!is_direct_loopback_host(h), "{h} should not be direct loopback");
        }
    }

    #[test]
    fn endpoint_url_and_provider_scope() {
        assert!(is_loopback_endpoint_url("http://127.0.0.1:8000/v1/models"));
        assert!(is_direct_loopback_endpoint_url("http://mlx.localhost:8000/v1"));
        assert!(!is_direct_loopback_endpoint_url("file:///localhost/v1"));
        assert!(!is_direct_loopback_endpoint_url("https://api.openai.com/v1"));
        assert!(uses_loopback_direct_transport("rapid-mlx"));
        assert!(!uses_loopback_direct_transport("vllm"));
        assert!(!uses_loopback_direct_transport("ollama"));
    }
}
