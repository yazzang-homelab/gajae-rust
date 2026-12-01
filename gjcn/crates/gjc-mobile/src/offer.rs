//! 페어링 오퍼 `gjcm://pair?o=<base64url(JSON)>`. 원본 `bridge/src/offer.ts`와 JSON 키 순서·값 형식이 같다.
//!
//! 오퍼 JSON은 `{"v":1,"hostId","name","hostKey","endpoints","pairingId","secret","exp"}` 순서의 공백 없는 한 줄이다
//! (`JSON.stringify`와 같다). URL의 `o` 값은 그 UTF-8 바이트의 패딩 없는 base64url이다.
//!
//! 엔드포인트 탐색([`discover_endpoints`])과 데모 오퍼([`demo_offer_url`])도 여기 있다. QR은 [`crate::qr`].
//! `name`(원본은 `GJCM_HOST_NAME` 또는 호스트 이름, `offer.ts:27`. 여기서는 [`host_name`])과 엔드포인트는 호출자가 넘긴다.
//!
//! 원본과 일부러 다른 점: [`parse_offer_url`]은 필드가 빠진 오퍼를 오류로 돌려주고(원본은 검증 없이 객체를 그대로 준다),
//! 알 수 없는 필드는 버린다. base64url은 엄격하게 푼다.

use serde_json::{Value, json};

use crate::crypto::{b64url_decode, b64url_encode};
use crate::state::{Home, HostIdentity, Pairing, StateError, js_string, ms_from_iso};

/// 오퍼 URL의 접두사. `offer.ts:37`.
pub const OFFER_URL_PREFIX: &str = "gjcm://pair?o=";

/// 페어링 오퍼. 원본 `PairingOffer`(`offer.ts:11-20`). `v`는 항상 1이다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingOffer {
    /// 호스트 id.
    pub host_id: String,
    /// 앱에 보일 호스트 이름.
    pub name: String,
    /// 호스트 고정 공개키(base64url). 앱은 이것으로 호스트를 처음부터 인증한다.
    pub host_key: String,
    /// 후보 접속 주소(`ws://<주소>:<포트>/ws`).
    pub endpoints: Vec<String>,
    /// 페어링 코드 id.
    pub pairing_id: String,
    /// 페어링 비밀(base64url 32바이트).
    pub secret: String,
    /// 코드 만료 시각(ISO 8601 문자열).
    pub exp: String,
}

/// 오퍼 URL을 읽다 생긴 오류. 앞 세 개의 문구는 원본 오류 메시지와 같다(`offer.ts:41-45`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferError {
    /// 스킴이 `gjcm:`이 아니다.
    NotGjcmUrl,
    /// 쿼리에 `o`가 없거나 비었다.
    MissingOffer,
    /// `v`가 1이 아니다.
    UnsupportedVersion,
    /// `o`가 base64url이나 UTF-8이 아니다.
    BadEncoding,
    /// `o`를 푼 글이 JSON이 아니다.
    BadJson,
    /// 필수 필드가 없거나 형식이 틀리다.
    BadField(&'static str),
}

impl std::fmt::Display for OfferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OfferError::NotGjcmUrl => f.write_str("not a gjcm:// URL"),
            OfferError::MissingOffer => f.write_str("missing offer"),
            OfferError::UnsupportedVersion => f.write_str("unsupported offer version"),
            OfferError::BadEncoding => f.write_str("오퍼가 base64url UTF-8이 아닙니다"),
            OfferError::BadJson => f.write_str("오퍼가 JSON이 아닙니다"),
            OfferError::BadField(name) => write!(f, "오퍼의 `{name}` 필드가 없거나 형식이 틀립니다"),
        }
    }
}

impl std::error::Error for OfferError {}

/// 호스트와 페어링 코드와 엔드포인트로 오퍼를 만든다. `name`은 호출자가 정한다. `offer.ts:22-34`.
pub fn build_offer(host: &HostIdentity, pairing: &Pairing, endpoints: &[String], name: &str) -> PairingOffer {
    PairingOffer {
        host_id: host.host_id.clone(),
        name: name.to_string(),
        host_key: b64url_encode(&host.key_pair.public),
        endpoints: endpoints.to_vec(),
        pairing_id: pairing.id.clone(),
        secret: pairing.secret.clone(),
        exp: pairing.expires_at.clone(),
    }
}

impl PairingOffer {
    /// 원본과 같은 키 순서의 JSON 값. `offer.ts:24-33`.
    pub fn to_json(&self) -> Value {
        json!({
            "v": 1,
            "hostId": self.host_id,
            "name": self.name,
            "hostKey": self.host_key,
            "endpoints": self.endpoints,
            "pairingId": self.pairing_id,
            "secret": self.secret,
            "exp": self.exp,
        })
    }

    /// 공백 없는 JSON 글(`JSON.stringify(offer)`).
    pub fn to_json_string(&self) -> String {
        self.to_json().to_string()
    }

    fn from_json(value: &Value) -> Result<PairingOffer, OfferError> {
        if value.get("v").and_then(Value::as_f64) != Some(1.0) {
            return Err(OfferError::UnsupportedVersion);
        }
        let text = |key: &'static str| value.get(key).and_then(Value::as_str).map(str::to_string).ok_or(OfferError::BadField(key));
        let endpoints = value
            .get("endpoints")
            .and_then(Value::as_array)
            .ok_or(OfferError::BadField("endpoints"))?
            .iter()
            .map(|e| e.as_str().map(str::to_string).ok_or(OfferError::BadField("endpoints")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PairingOffer {
            host_id: text("hostId")?,
            name: text("name")?,
            host_key: text("hostKey")?,
            endpoints,
            pairing_id: text("pairingId")?,
            secret: text("secret")?,
            exp: text("exp")?,
        })
    }
}

/// `gjcm://pair?o=<base64url(JSON)>` URL. `offer.ts:36-38`.
pub fn offer_url(offer: &PairingOffer) -> String {
    format!("{OFFER_URL_PREFIX}{}", b64url_encode(offer.to_json_string().as_bytes()))
}

/// `%XX`와 `+`(공백)를 푼다(`URLSearchParams`와 같다). 잘못된 UTF-8은 대체 문자로 바꾼다.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        let hex = |at: usize| bytes.get(at).and_then(|c| (*c as char).to_digit(16));
        match byte {
            b'+' => out.push(b' '),
            b'%' => match (hex(i + 1), hex(i + 2)) {
                (Some(hi), Some(lo)) => {
                    out.push((hi * 16 + lo) as u8);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// URL에서 오퍼를 되읽는다. 스킴 `gjcm:`, 쿼리의 첫 `o`, `v == 1`을 검사한다. `offer.ts:40-48`.
pub fn parse_offer_url(url: &str) -> Result<PairingOffer, OfferError> {
    let rest = match url.get(..5) {
        Some(scheme) if scheme.eq_ignore_ascii_case("gjcm:") => url.get(5..).unwrap_or(""),
        _ => return Err(OfferError::NotGjcmUrl),
    };
    let without_fragment = rest.split('#').next().unwrap_or("");
    let (_, query) = without_fragment.split_once('?').ok_or(OfferError::MissingOffer)?;
    let encoded = query
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find(|(key, _)| percent_decode(key) == "o")
        .map(|(_, value)| percent_decode(value))
        .filter(|value| !value.is_empty())
        .ok_or(OfferError::MissingOffer)?;
    let bytes = b64url_decode(&encoded).ok_or(OfferError::BadEncoding)?;
    let text = String::from_utf8(bytes).map_err(|_| OfferError::BadEncoding)?;
    let value: Value = serde_json::from_str(&text).map_err(|_| OfferError::BadJson)?;
    PairingOffer::from_json(&value)
}

/// 오퍼와 `host.info`에 싣는 호스트 이름: `GJCM_HOST_NAME`(비어 있지 않으면) 또는 기계 이름. `offer.ts:27`.
/// `GJCM_HOST_NAME`은 기계 이름이 사용자에게 뜻이 없는 호스트(심사용 데모)에 이름을 붙인다.
pub fn host_name(configured: Option<&str>) -> String {
    match configured.filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => nix::unistd::gethostname().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
    }
}

/// 심사자는 며칠 간격으로 앱을 열 수 있다: 데모 호스트에는 다시 쓸 수 있는 코드 하나를 두고, 만료 하루 전에 새로 만든다. `offer.ts:73-74`.
const DEMO_PAIRING_TTL_MS: u64 = 30 * 24 * 60 * 60_000;
const DEMO_RENEW_BEFORE_MS: i64 = 24 * 60 * 60_000;

/// 데모 호스트의 페어링 링크. 하루 넘게 남은 다시 쓸 수 있는 코드가 있으면 그것을, 없으면 30일짜리를 새로 만들어 쓴다. `offer.ts:76-79`.
pub fn demo_offer_url(home: &Home, endpoint: &str, name: &str, now_ms: u64) -> Result<String, StateError> {
    let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
    let live = home.pending_pairings(now_ms)?.into_iter().find(|pairing| pairing.reusable && ms_from_iso(&pairing.expires_at).is_some_and(|expires| expires - now > DEMO_RENEW_BEFORE_MS));
    let pairing = match live {
        Some(pairing) => pairing,
        None => home.create_pairing(DEMO_PAIRING_TTL_MS, true, now_ms)?,
    };
    Ok(offer_url(&build_offer(&home.host()?, &pairing, &[endpoint.to_string()], name)))
}

/// `tailscale status --json`의 출력에서 엔드포인트를 뽑는다: IPv4 주소들, 그다음 DNS 이름(끝의 점은 뗀다). `offer.ts:55-58`.
pub fn tailscale_endpoints(status: &Value, port: u16) -> Vec<String> {
    let own = status.get("Self");
    let mut endpoints: Vec<String> = own
        .and_then(|own| own.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .map(|ips| ips.iter().map(js_string).filter(|ip| !ip.contains(':')).map(|ip| format!("ws://{ip}:{port}/ws")).collect())
        .unwrap_or_default();
    let dns = own.and_then(|own| own.get("DNSName")).filter(|name| !name.is_null()).map(js_string).unwrap_or_default();
    let dns = dns.strip_suffix('.').unwrap_or(&dns);
    if !dns.is_empty() {
        endpoints.push(format!("ws://{dns}:{port}/ws"));
    }
    endpoints
}

/// 이름이 가상·내부 인터페이스의 것인가(`/^(docker|veth|br-|virbr|tailscale|lo)/`). `offer.ts:63`.
fn skipped_interface(name: &str) -> bool {
    ["docker", "veth", "br-", "virbr", "tailscale", "lo"].iter().any(|prefix| name.starts_with(prefix))
}

/// 인터페이스 이름과 IPv4 주소들에서 사설망 엔드포인트를 뽑는다. `100.`으로 시작하는 주소(Tailscale)는 뺀다. `offer.ts:62-68`.
pub fn lan_endpoints(interfaces: &[(String, std::net::Ipv4Addr)], port: u16) -> Vec<String> {
    // Node의 `os.networkInterfaces()`는 이름별로 묶는다: 이름이 처음 나온 순서, 그 안에서는 주소 순서.
    let mut names: Vec<&str> = Vec::new();
    for (name, _) in interfaces {
        if !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    names
        .into_iter()
        .filter(|name| !skipped_interface(name))
        .flat_map(|name| interfaces.iter().filter(move |(owner, _)| owner == name).map(|(_, address)| address.to_string()))
        .filter(|address| !address.starts_with("100."))
        .map(|address| format!("ws://{address}:{port}/ws"))
        .collect()
}

/// 켜져 있는(UP, RUNNING) 인터페이스의 루프백이 아닌 IPv4 주소들. Node `os.networkInterfaces()`에서 `internal`이 아닌 IPv4에 해당한다.
fn ipv4_interfaces() -> Vec<(String, std::net::Ipv4Addr)> {
    use nix::net::if_::InterfaceFlags;
    let Ok(addresses) = nix::ifaddrs::getifaddrs() else { return Vec::new() };
    addresses
        .filter(|entry| entry.flags.contains(InterfaceFlags::IFF_UP | InterfaceFlags::IFF_RUNNING) && !entry.flags.contains(InterfaceFlags::IFF_LOOPBACK))
        .filter_map(|entry| {
            let address = entry.address?.as_sockaddr_in().map(|v4| v4.ip())?;
            Some((entry.interface_name, address))
        })
        .collect()
}

/// 폰이 닿을 수 있을 엔드포인트: Tailscale 먼저(LAN 밖에서도 닿는다), 그다음 사설 LAN IPv4. 겹치는 것은 처음 것만. `offer.ts:51-70`.
pub async fn discover_endpoints(port: u16) -> Vec<String> {
    let mut endpoints = Vec::new();
    // tailscale이 없거나 돌지 않으면 건너뛴다.
    let status = tokio::process::Command::new("tailscale").args(["status", "--json"]).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().await;
    if let Some(status) = status.ok().and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok()) {
        endpoints.extend(tailscale_endpoints(&status, port));
    }
    endpoints.extend(lan_endpoints(&ipv4_interfaces(), port));
    let mut unique: Vec<String> = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        if !unique.contains(&endpoint) {
            unique.push(endpoint);
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::KeyPair;
    use serde_json::Map;

    fn sample() -> PairingOffer {
        PairingOffer {
            host_id: "aG9zdC1pZC0xMg".into(),
            name: "내 서버 🙂".into(),
            host_key: "a2V5".into(),
            endpoints: vec!["ws://100.64.0.1:7787/ws".into(), "ws://host.tail.ts.net:7787/ws".into()],
            pairing_id: "AbCdEfGh".into(),
            secret: "c2VjcmV0".into(),
            exp: "2023-11-14T22:23:20.000Z".into(),
        }
    }

    #[test]
    fn url을_만들고_되읽으면_같은_오퍼가_나온다() {
        let offer = sample();
        let url = offer_url(&offer);
        assert!(url.starts_with("gjcm://pair?o="));
        assert!(!url[14..].contains(['=', '+', '/']), "base64url 패딩 없음");
        assert_eq!(parse_offer_url(&url).unwrap(), offer);
        let empty = PairingOffer { endpoints: Vec::new(), ..sample() };
        assert_eq!(parse_offer_url(&offer_url(&empty)).unwrap(), empty);
    }

    #[test]
    fn json_키_순서와_형식이_원본_json_stringify와_같다() {
        let offer = sample();
        let expected = "{\"v\":1,\"hostId\":\"aG9zdC1pZC0xMg\",\"name\":\"내 서버 🙂\",\"hostKey\":\"a2V5\",\"endpoints\":[\"ws://100.64.0.1:7787/ws\",\"ws://host.tail.ts.net:7787/ws\"],\"pairingId\":\"AbCdEfGh\",\"secret\":\"c2VjcmV0\",\"exp\":\"2023-11-14T22:23:20.000Z\"}";
        assert_eq!(offer.to_json_string(), expected, "공백 없는 한 줄, 비ASCII는 그대로");
        assert_eq!(offer_url(&offer), format!("gjcm://pair?o={}", b64url_encode(expected.as_bytes())));
        assert_eq!(offer.to_json().as_object().unwrap().keys().collect::<Vec<_>>(), ["v", "hostId", "name", "hostKey", "endpoints", "pairingId", "secret", "exp"]);
    }

    #[test]
    fn build_offer는_호스트_공개키와_페어링_필드를_그대로_담는다() {
        let host = HostIdentity { host_id: "H".into(), key_pair: KeyPair::from_secret([7; 32]) };
        let pairing = Pairing { id: "pid".into(), secret: "sec".into(), expires_at: "2023-11-14T22:23:20.000Z".into(), reusable: true, extra: Map::new() };
        let offer = build_offer(&host, &pairing, &["ws://1.2.3.4:1/ws".to_string()], "내 PC");
        assert_eq!(offer.host_key, b64url_encode(&host.key_pair.public));
        assert_eq!((offer.host_id.as_str(), offer.name.as_str(), offer.pairing_id.as_str(), offer.secret.as_str(), offer.exp.as_str()), ("H", "내 PC", "pid", "sec", "2023-11-14T22:23:20.000Z"));
        assert_eq!(offer.endpoints, ["ws://1.2.3.4:1/ws"]);
    }

    #[test]
    fn 잘못된_url은_원본_메시지로_거절한다() {
        let good = offer_url(&sample());
        let o = &good[14..];
        assert_eq!(parse_offer_url(&format!("https://pair?o={o}")), Err(OfferError::NotGjcmUrl));
        assert_eq!(parse_offer_url(""), Err(OfferError::NotGjcmUrl));
        assert_eq!(parse_offer_url("gjcm://pair"), Err(OfferError::MissingOffer));
        assert_eq!(parse_offer_url("gjcm://pair?o="), Err(OfferError::MissingOffer));
        assert_eq!(parse_offer_url("gjcm://pair?x=1"), Err(OfferError::MissingOffer));
        assert_eq!(parse_offer_url("gjcm://pair?o=*"), Err(OfferError::BadEncoding));
        assert_eq!(parse_offer_url(&format!("gjcm://pair?o={}", b64url_encode(b"{"))), Err(OfferError::BadJson));
        assert_eq!(parse_offer_url(&format!("gjcm://pair?o={}", b64url_encode(&[0xff, 0xfe]))), Err(OfferError::BadEncoding));
        let v2 = sample().to_json_string().replacen("\"v\":1", "\"v\":2", 1);
        assert_eq!(parse_offer_url(&format!("gjcm://pair?o={}", b64url_encode(v2.as_bytes()))), Err(OfferError::UnsupportedVersion));
        let no_secret = sample().to_json_string().replace("\"secret\"", "\"other\"");
        assert_eq!(parse_offer_url(&format!("gjcm://pair?o={}", b64url_encode(no_secret.as_bytes()))), Err(OfferError::BadField("secret")));
        assert_eq!(OfferError::NotGjcmUrl.to_string(), "not a gjcm:// URL");
        assert_eq!(OfferError::MissingOffer.to_string(), "missing offer");
        assert_eq!(OfferError::UnsupportedVersion.to_string(), "unsupported offer version");
    }

    #[test]
    fn 쿼리의_여러_매개변수와_대소문자_스킴과_조각과_퍼센트_부호화를_받아들인다() {
        let offer = sample();
        let o = &offer_url(&offer)[14..];
        assert_eq!(parse_offer_url(&format!("gjcm://pair?x=1&o={o}&o=ignored#frag")).unwrap(), offer);
        assert_eq!(parse_offer_url(&format!("GJCM://pair?o={o}")).unwrap(), offer);
        assert_eq!(parse_offer_url(&format!("gjcm://pair?%6F={o}")).unwrap(), offer, "키 `%6F`는 `o`");
        // 값의 첫 글자를 `%XX`로 부호화해도 같다.
        let (first, rest) = o.split_at(1);
        assert_eq!(parse_offer_url(&format!("gjcm://pair?o=%{:02X}{rest}", first.as_bytes()[0])).unwrap(), offer);
    }
}
