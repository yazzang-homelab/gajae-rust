//! AWS Signature V4 서명. 원본 `packages/ai/src/providers/aws-sigv4.ts`를 옮긴 것이다.
//!
//! 헤더 서명 방식 하나만 다룬다(`@smithy/signature-v4`와 같은 결과, 페이로드 SHA-256 전체 포함).
//! 돌려주는 헤더: `host`, `x-amz-date`, `x-amz-content-sha256`, `authorization`, (세션 토큰이 있으면) `x-amz-security-token`.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const KEY_TYPE: &str = "aws4_request";

/// 서명에서 빼는 헤더(소문자). 원본 `UNSIGNABLE`.
const UNSIGNABLE: [&str; 15] = [
    "authorization",
    "cache-control",
    "connection",
    "expect",
    "from",
    "keep-alive",
    "max-forwards",
    "pragma",
    "referer",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "x-amzn-trace-id",
];

#[derive(Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials").field("access_key_id", &self.access_key_id).field("secret_access_key", &"***").finish()
    }
}

pub struct SignParams<'a> {
    pub method: &'a str,
    /// 호스트 이름만. `host` 헤더와 정규 요청에 쓴다.
    pub host: &'a str,
    /// URI 경로(이미 한 번 인코딩된 꼴). 정규 요청에서 세그먼트마다 다시 인코딩한다.
    pub path: &'a str,
    pub query: Option<&'a str>,
    /// `host`·`x-amz-*` 말고 더 서명할 헤더. 이름은 대소문자를 가리지 않는다.
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub region: &'a str,
    pub service: &'a str,
    pub credentials: &'a AwsCredentials,
    /// 시각(UNIX 초). 없으면 지금. 시험에서 고정하려고 둔다.
    pub unix_secs: Option<u64>,
}

pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 15)]));
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC은 어떤 길이의 키도 받는다. 실패 경로가 없다.
    match Hmac::<Sha256>::new_from_slice(key) {
        Ok(mut mac) => {
            mac.update(data);
            mac.finalize().into_bytes().to_vec()
        }
        Err(_) => Vec::new(),
    }
}

/// 서명 키: `kSecret → kDate → kRegion → kService → kSigning`.
pub fn signing_key(secret_access_key: &str, short_date: &str, region: &str, service: &str) -> Vec<u8> {
    let k_date = hmac(format!("AWS4{secret_access_key}").as_bytes(), short_date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    hmac(&k_service, KEY_TYPE.as_bytes())
}

/// UNIX 초 → (`YYYYMMDDTHHMMSSZ`, `YYYYMMDD`). 원본 `formatAmzDate`.
pub fn format_amz_date(unix_secs: u64) -> (String, String) {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    // 일수 → 시민력(Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let long = format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60);
    let short = long.get(..8).unwrap_or("").to_string();
    (long, short)
}

/// JS `encodeURIComponent` 뒤에 `!'()*`도 퍼센트 인코딩한다(원본 `encodeRfc3986`). 남는 것은 `A-Za-z0-9-_.~`뿐이다.
fn encode_rfc3986(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// JS `encodeURIComponent`(예약 문자 `A-Za-z0-9-_.!~*'()`는 그대로).
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 세그먼트마다 인코딩하고 `/`는 그대로 둔다(원본 `canonicalPath`).
fn canonical_path(path: &str) -> String {
    path.split('/').map(|seg| if seg.is_empty() { String::new() } else { encode_rfc3986(seg) }).collect::<Vec<_>>().join("/")
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn canonical_query(query: Option<&str>) -> String {
    let Some(query) = query.filter(|q| !q.is_empty()) else { return String::new() };
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(part), String::new()),
        })
        .collect();
    pairs.sort();
    pairs.iter().map(|(k, v)| format!("{}={}", encode_rfc3986(k), encode_rfc3986(v))).collect::<Vec<_>>().join("&")
}

/// 서명할 헤더가 정해진 뒤의 계산. 반환: (`authorization` 값, 서명 16진수).
#[allow(clippy::too_many_arguments)]
pub fn sign_canonical(
    method: &str,
    path: &str,
    query: Option<&str>,
    signed: &BTreeMap<String, String>,
    payload_hash: &str,
    region: &str,
    service: &str,
    credentials: &AwsCredentials,
    long_date: &str,
) -> (String, String) {
    let short_date = long_date.get(..8).unwrap_or("");
    let names: Vec<&str> = signed.keys().map(String::as_str).collect();
    let canonical_headers: String = signed.iter().map(|(n, v)| format!("{n}:{v}\n")).collect();
    let signed_headers = names.join(";");
    let canonical_request =
        [method.to_ascii_uppercase(), canonical_path(path), canonical_query(query), canonical_headers, signed_headers.clone(), payload_hash.to_string()]
            .join("\n");
    let scope = format!("{short_date}/{region}/{service}/{KEY_TYPE}");
    let string_to_sign = [ALGORITHM, long_date, &scope, &sha256_hex(canonical_request.as_bytes())].join("\n");
    let key = signing_key(&credentials.secret_access_key, short_date, region, service);
    let signature = to_hex(&hmac(&key, string_to_sign.as_bytes()));
    let authorization = format!("{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}", credentials.access_key_id);
    (authorization, signature)
}

/// 요청에 붙일 서명 헤더(이름 소문자). 순서는 원본과 같다: host, x-amz-date, x-amz-content-sha256, authorization, x-amz-security-token.
pub fn sign_request(params: &SignParams<'_>) -> Vec<(String, String)> {
    let unix = params.unix_secs.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    let (long_date, _) = format_amz_date(unix);
    let payload_hash = sha256_hex(params.body);

    let mut signed: BTreeMap<String, String> = BTreeMap::new();
    signed.insert("host".into(), params.host.to_string());
    signed.insert("x-amz-date".into(), long_date.clone());
    signed.insert("x-amz-content-sha256".into(), payload_hash.clone());
    if let Some(token) = params.credentials.session_token.as_deref().filter(|t| !t.is_empty()) {
        signed.insert("x-amz-security-token".into(), token.to_string());
    }
    for (k, v) in params.headers {
        let lk = k.to_ascii_lowercase();
        if UNSIGNABLE.contains(&lk.as_str()) || lk.starts_with("proxy-") || lk.starts_with("sec-") {
            continue;
        }
        // JS `trim().replace(/\s+/g, " ")`.
        signed.insert(lk, v.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let (authorization, _) = sign_canonical(
        params.method,
        params.path,
        params.query,
        &signed,
        &payload_hash,
        params.region,
        params.service,
        params.credentials,
        &long_date,
    );
    let mut out = vec![
        ("host".to_string(), params.host.to_string()),
        ("x-amz-date".to_string(), long_date),
        ("x-amz-content-sha256".to_string(), payload_hash),
        ("authorization".to_string(), authorization),
    ];
    if let Some(token) = params.credentials.session_token.as_deref().filter(|t| !t.is_empty()) {
        out.push(("x-amz-security-token".to_string(), token.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // AWS 공개 시험 벡터(Signature V4 Test Suite, `get-vanilla`와 IAM 예시).
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";

    fn creds() -> AwsCredentials {
        AwsCredentials { access_key_id: "AKIDEXAMPLE".into(), secret_access_key: SECRET.into(), session_token: None }
    }

    #[test]
    fn 서명_키는_aws_문서_벡터와_같다() {
        // https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv4-create-signed-request.html
        assert_eq!(
            to_hex(&signing_key(SECRET, "20150830", "us-east-1", "iam")),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
    }

    #[test]
    fn get_vanilla_서명이_시험_스위트와_같다() {
        let mut signed = BTreeMap::new();
        signed.insert("host".to_string(), "example.amazonaws.com".to_string());
        signed.insert("x-amz-date".to_string(), "20150830T123600Z".to_string());
        let empty = sha256_hex(b"");
        assert_eq!(empty, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        let (auth, sig) = sign_canonical("GET", "/", None, &signed, &empty, "us-east-1", "service", &creds(), "20150830T123600Z");
        assert_eq!(sig, "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31");
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn iam_list_users_서명이_문서_예시와_같다() {
        let mut signed = BTreeMap::new();
        signed.insert("content-type".to_string(), "application/x-www-form-urlencoded; charset=utf-8".to_string());
        signed.insert("host".to_string(), "iam.amazonaws.com".to_string());
        signed.insert("x-amz-date".to_string(), "20150830T123600Z".to_string());
        let (_, sig) = sign_canonical(
            "GET",
            "/",
            Some("Version=2010-05-08&Action=ListUsers"),
            &signed,
            &sha256_hex(b""),
            "us-east-1",
            "iam",
            &creds(),
            "20150830T123600Z",
        );
        assert_eq!(sig, "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7");
    }

    #[test]
    fn 시각_서식() {
        assert_eq!(format_amz_date(1_440_938_160), ("20150830T123600Z".to_string(), "20150830".to_string()));
        assert_eq!(format_amz_date(0).0, "19700101T000000Z");
        // 윤일.
        assert_eq!(format_amz_date(1_709_164_799).0, "20240228T235959Z");
        assert_eq!(format_amz_date(1_709_164_800).0, "20240229T000000Z");
    }

    #[test]
    fn 경로는_세그먼트마다_다시_인코딩한다() {
        // 모델 id의 `:`는 URL에서 `%3A`, 정규 요청에서는 `%253A`.
        assert_eq!(canonical_path("/model/anthropic.claude-3-5-haiku-20241022-v1%3A0/converse-stream"), "/model/anthropic.claude-3-5-haiku-20241022-v1%253A0/converse-stream");
        assert_eq!(canonical_path("/a b/(x)!"), "/a%20b/%28x%29%21");
        assert_eq!(encode_uri_component("a:b/c(d)!"), "a%3Ab%2Fc(d)!");
    }

    #[test]
    fn 서명_헤더_모양과_세션_토큰() {
        let c = AwsCredentials { session_token: Some("tok".into()), ..creds() };
        let extra = vec![("Content-Type".to_string(), "application/json".to_string()), ("user-agent".to_string(), "x".to_string())];
        let h = sign_request(&SignParams {
            method: "POST",
            host: "bedrock-runtime.us-east-1.amazonaws.com",
            path: "/model/m/converse-stream",
            query: None,
            headers: &extra,
            body: b"{}",
            region: "us-east-1",
            service: "bedrock",
            credentials: &c,
            unix_secs: Some(1_440_938_160),
        });
        let names: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["host", "x-amz-date", "x-amz-content-sha256", "authorization", "x-amz-security-token"]);
        let auth = &h[3].1;
        assert!(auth.contains("SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token,"), "{auth}");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request, "));
    }
}
