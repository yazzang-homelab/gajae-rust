//! 공개 HTTP(S) URL 검사. 원본 `web/insane/url-guard.ts`(`validatePublicHttpUrl`).
//! 닫힌 쪽으로 실패한다: 공개·무자격·http/https임을 증명할 수 없으면 막는다.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

use reqwest::Url;

pub(super) enum PublicUrl {
    Ok { url: Url, addresses: Vec<IpAddr> },
    Blocked(String),
}

/// 원본 `isBlockedHostname`.
fn is_blocked_hostname(hostname: &str) -> bool {
    let lower = hostname.to_lowercase();
    let n = lower.strip_suffix('.').unwrap_or(&lower);
    matches!(n, "localhost" | "localhost.localdomain" | "0.0.0.0" | "") || n.ends_with(".localhost") || n.ends_with(".local") || n.ends_with(".internal") || n.ends_with(".home.arpa")
}

/// 원본 `isPrivateIPv4`.
fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51)
        || (a == 203 && b == 0)
        || a >= 224
}

fn v6_matches(bytes: &[u8; 16], network: [u16; 8], prefix: usize) -> bool {
    let mut net = [0u8; 16];
    for (i, w) in network.iter().enumerate() {
        net[i * 2] = (w >> 8) as u8;
        net[i * 2 + 1] = (w & 0xff) as u8;
    }
    let whole = prefix / 8;
    if bytes[..whole] != net[..whole] {
        return false;
    }
    let rem = prefix % 8;
    if rem == 0 {
        return true;
    }
    let mask = (0xffu16 << (8 - rem)) as u8;
    bytes[whole] & mask == net[whole] & mask
}

/// 원본 `isPrivateIPv6`: 전역 유니캐스트(2000::/3) 밖이거나 막은 범위면 비공개.
/// NAT64 잘 알려진 접두(`64:ff9b::/96`, RFC 6052)는 내장 IPv4의 공개 여부로 판단하고,
/// 지역용 NAT64 접두(`64:ff9b:1::/48`, RFC 8215)는 항상 막는다.
fn is_private_v6(ip: Ipv6Addr) -> bool {
    let bytes = ip.octets();
    if bytes[..10].iter().all(|&b| b == 0) && bytes[10] == 0xff && bytes[11] == 0xff {
        return is_private_v4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
    }
    // NAT64 local-use prefix (RFC 8215): always blocked.
    if v6_matches(&bytes, [0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0], 48) {
        return true;
    }
    // NAT64 well-known prefix (RFC 6052): extract embedded IPv4 and check if it is private.
    if v6_matches(&bytes, [0x0064, 0xff9b, 0, 0, 0, 0, 0, 0], 96) {
        return is_private_v4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]));
    }
    let blocked: [([u16; 8], usize); 6] = [
        ([0x2001, 0, 0, 0, 0, 0, 0, 0], 23),
        ([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32),
        ([0x2002, 0, 0, 0, 0, 0, 0, 0], 16),
        ([0x2620, 0x004f, 0x8000, 0, 0, 0, 0, 0], 48),
        ([0x3ffe, 0, 0, 0, 0, 0, 0, 0], 16),
        ([0x3fff, 0, 0, 0, 0, 0, 0, 0], 20),
    ];
    !v6_matches(&bytes, [0x2000, 0, 0, 0, 0, 0, 0, 0], 3) || blocked.iter().any(|(n, p)| v6_matches(&bytes, *n, *p))
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => is_private_v4(v),
        IpAddr::V6(v) => is_private_v6(v),
    }
}

/// 원본 `validatePublicHttpUrl`. 호스트 이름은 시스템 해석기로 풀어 하나라도 비공개면 막는다.
pub(super) fn validate_public_http_url(raw: &str) -> PublicUrl {
    let Ok(url) = Url::parse(raw) else { return PublicUrl::Blocked("invalid URL".into()) };
    if url.scheme() != "http" && url.scheme() != "https" {
        return PublicUrl::Blocked(format!("unsupported scheme {}:", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return PublicUrl::Blocked("URL credentials are not allowed".into());
    }
    let host = url.host_str().unwrap_or("");
    if is_blocked_hostname(host) {
        return PublicUrl::Blocked("localhost or internal host".into());
    }
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_private(ip) {
            return PublicUrl::Blocked("private, loopback, link-local, or reserved IP literal".into());
        }
        return PublicUrl::Ok { url, addresses: vec![ip] };
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addresses: Vec<IpAddr> = match (bare, port).to_socket_addrs() {
        Ok(it) => it.map(|a| a.ip()).collect(),
        Err(_) => return PublicUrl::Blocked("host could not be resolved".into()),
    };
    if addresses.is_empty() {
        return PublicUrl::Blocked("host resolved to no addresses".into());
    }
    if addresses.iter().any(|a| is_private(*a)) {
        return PublicUrl::Blocked("host resolves to a private or reserved address".into());
    }
    PublicUrl::Ok { url, addresses }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(raw: &str) -> Option<String> {
        match validate_public_http_url(raw) {
            PublicUrl::Blocked(r) => Some(r),
            PublicUrl::Ok { .. } => None,
        }
    }

    #[test]
    fn 비공개_대상은_원본과_같은_이유로_막는다() {
        let ip = "private, loopback, link-local, or reserved IP literal";
        assert_eq!(reason("http://127.0.0.1:1/x").as_deref(), Some(ip));
        assert_eq!(reason("https://10.0.0.1/x").as_deref(), Some(ip));
        assert_eq!(reason("http://[::1]/x").as_deref(), Some(ip));
        assert_eq!(reason("http://192.168.1.1/").as_deref(), Some(ip));
        assert_eq!(reason("http://169.254.169.254/latest").as_deref(), Some(ip));
        assert_eq!(reason("http://[::ffff:127.0.0.1]/").as_deref(), Some(ip));
        assert_eq!(reason("http://localhost:1/x").as_deref(), Some("localhost or internal host"));
        assert_eq!(reason("http://foo.internal/x").as_deref(), Some("localhost or internal host"));
        assert_eq!(reason("http://user:pw@example.com/x").as_deref(), Some("URL credentials are not allowed"));
        assert_eq!(reason("ftp://example.com/x").as_deref(), Some("unsupported scheme ftp:"));
        assert_eq!(reason("https://8.8.8.8/x"), None);
        assert_eq!(reason("https://[2606:4700::1111]/x"), None);
    }

    #[test]
    fn nat64_prefix_allows_public_ipv4_and_blocks_private_or_local_use() {
        let ip = "private, loopback, link-local, or reserved IP literal";
        // Public IPv4 embedded in well-known NAT64 prefix 64:ff9b::/96 -> allowed.
        assert_eq!(reason("https://[64:ff9b::8.8.8.8]/x"), None);
        assert_eq!(reason("https://[64:ff9b::0101:0101]/x"), None);
        // Private / loopback / link-local / metadata IPv4 embedded in 64:ff9b::/96 -> blocked.
        assert_eq!(reason("http://[64:ff9b::127.0.0.1]/x").as_deref(), Some(ip));
        assert_eq!(reason("http://[64:ff9b::10.0.0.1]/x").as_deref(), Some(ip));
        assert_eq!(reason("http://[64:ff9b::169.254.169.254]/latest").as_deref(), Some(ip));
        assert_eq!(reason("http://[64:ff9b::192.168.1.1]/x").as_deref(), Some(ip));
        assert_eq!(reason("http://[64:ff9b::100.64.0.1]/x").as_deref(), Some(ip));
        // RFC 8215 local-use NAT64 prefix 64:ff9b:1::/48 -> always blocked even with public tail.
        assert_eq!(reason("https://[64:ff9b:1::8.8.8.8]/x").as_deref(), Some(ip));
        assert_eq!(reason("https://[64:ff9b:1:ffff::0808:0808]/x").as_deref(), Some(ip));
    }
}
