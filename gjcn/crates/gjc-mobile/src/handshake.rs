//! hello 한 통을 판정하는 순수 로직(소켓 없음). 원본 `bridge/src/server.ts`의 `onHello`(`server.ts:155-220`)와
//! 프레임마다의 기기 확인(`server.ts:232-244`)을 옮겼다.
//!
//! 판정 순서(원본과 같다):
//! 1. JSON이 아니면 `bad_hello`("hello must be JSON").
//! 2. `t != "hello"` 또는 `v != 1`이면 `bad_hello`("expected hello v1").
//! 3. `deviceKey`·`eph`는 32바이트, `nonce`는 16바이트 base64url이 아니면 `bad_hello`("malformed keys").
//! 4. `pairing`이 참(truthy)이면: 증명이 맞을 때만 코드를 소비하고(틀린 증명은 코드를 태우지 않는다) 기기를 등록한다.
//!    코드가 없거나 틀렸거나 만료됐으면 `pairing_invalid`. 그렇지 않고 `devices.json`에 기기가 없으면 `unknown_device`.
//! 5. 키를 유도해 `welcome`을 만든다.
//!
//! 기기 등록은 코드 소비 직후, 키 유도 전에 일어난다(`server.ts:187-191`). 키 유도가 실패하면 등록은 이미 끝난 뒤다(원본과 같다).
//! 서버 일회용 키와 서버 nonce는 호출자가 만들어 넘긴다(원본은 판정 중간에 만들지만 상태에 영향이 없다, `server.ts:196-197`).
//!
//! 미구현(범위 밖): WebSocket 단계 관리(`hello`→`confirming`→`open`), 바이너리/텍스트 프레임 종류 검사
//! (`server.ts:294-303`; 상수와 오류 JSON만 여기 있다), 15초 타임아웃 타이머(상수만), 로그.
//!
//! 원본과 일부러 다른 점:
//! - base64url은 엄격하게 푼다. 원본(Node)은 잘못된 글자를 건너뛰고 끝 비트도 무시하므로, 그런 비정규 표기는 여기서 `bad_hello`이다.
//!   `pairing.proof`가 비정규이면 원본은 건너뛰고 비교할 수도 있지만 여기서는 불일치(`pairing_invalid`)이다.
//! - 저장소 오류나 키 유도 실패는 `Err(HandshakeError)`로 알린다(원본은 예외가 처리기 밖으로 나간다).

use serde_json::{Value, json};

use crate::crypto::{FrameCipher, KeyPair, SessionKeys, Transcript, b64url_decode, b64url_encode, b64url_fixed, pairing_proof_matches, server_keys};
use crate::state::{Device, HostIdentity, Home, StateError, iso_from_ms, js_string, js_truthy, normalize_device_name};

/// 프로토콜 위반으로 닫는다: 복호화 실패, 바이너리가 아닌 프레임. `server.ts:229`, `server.ts:301`.
pub const CLOSE_PROTOCOL: u16 = 4400;
/// hello가 거절되어 닫는다. reason은 오류 코드. `server.ts:99`.
pub const CLOSE_HELLO_REJECTED: u16 = 4401;
/// 기기가 해제되어 닫는다. `server.ts:235`.
pub const CLOSE_DEVICE_REVOKED: u16 = 4403;
/// 핸드셰이크 시간 초과로 닫는다. `server.ts:289`.
pub const CLOSE_HANDSHAKE_TIMEOUT: u16 = 4408;

/// 복호화 실패의 close reason. `server.ts:229`.
pub const REASON_DECRYPT_FAILED: &str = "decrypt_failed";
/// open 이후 텍스트 프레임이 왔을 때의 close reason. `server.ts:301`.
pub const REASON_BINARY_REQUIRED: &str = "binary_frames_required";
/// 기기 해제의 close reason. `server.ts:235`.
pub const REASON_DEVICE_REVOKED: &str = "device_revoked";
/// 핸드셰이크 시간 초과의 close reason. `server.ts:289`.
pub const REASON_HANDSHAKE_TIMEOUT: &str = "handshake_timeout";

/// 업그레이드 후 첫 봉인 프레임이 열릴 때까지 주는 시간(ms). `server.ts:49`.
pub const HANDSHAKE_TIMEOUT_MS: u64 = 15_000;

/// 오류 코드: hello가 형식에 맞지 않는다. `server.ts:160-174`, `server.ts:295`.
pub const CODE_BAD_HELLO: &str = "bad_hello";
/// 오류 코드: 페어링 코드가 틀렸거나 이미 쓰였거나 만료됐다. `server.ts:185`.
pub const CODE_PAIRING_INVALID: &str = "pairing_invalid";
/// 오류 코드: 페어링되지 않은 기기다. `server.ts:194`.
pub const CODE_UNKNOWN_DEVICE: &str = "unknown_device";

/// hello 거절. 호출자는 [`Rejection::error_json`]을 텍스트로 보내고 [`CLOSE_HELLO_REJECTED`]로 닫는다(reason = [`Rejection::code`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// `bad_hello` / `pairing_invalid` / `unknown_device`.
    pub code: &'static str,
    /// 원본과 같은 영어 메시지.
    pub message: &'static str,
}

impl Rejection {
    /// 앱에 보낼 `{t:"error",code,message}`. `server.ts:97`.
    pub fn error_json(&self) -> String {
        error_json(self.code, self.message)
    }
}

/// `{"t":"error","code":...,"message":...}` 글. `server.ts:97`.
pub fn error_json(code: &str, message: &str) -> String {
    json!({"t": "error", "code": code, "message": message}).to_string()
}

/// hello 수락 결과.
#[derive(Debug)]
pub struct Accepted {
    /// 앱에 보낼 `{t:"welcome",v:1,hostId,eph,nonce}`. `server.ts:211-219`.
    pub welcome: String,
    /// 방향별 세션 키.
    pub keys: SessionKeys,
    /// 정규화한 기기 키(base64url). 프레임마다의 확인에 쓴다. `server.ts:176`.
    pub device_key: String,
    /// `devices.json`에 있는 이름. `server.ts:209`.
    pub device_name: Option<String>,
}

impl Accepted {
    /// 브리지 쪽 프레임 봉인기(`s2c`로 보내고 `c2s`로 받는다). `server.ts:207`.
    pub fn cipher(&self) -> FrameCipher {
        FrameCipher::server(&self.keys)
    }
}

/// hello 판정.
#[derive(Debug)]
pub enum Verdict {
    /// 수락. `welcome`을 보내고 `confirming` 단계로 간다.
    Accepted(Accepted),
    /// 거절. 오류 JSON을 보내고 닫는다.
    Rejected(Rejection),
}

/// 판정을 끝내지 못한 내부 오류(원본에서는 처리기 밖으로 나가는 예외).
#[derive(Debug)]
pub enum HandshakeError {
    /// 상태 파일을 읽거나 쓰지 못했다.
    State(StateError),
    /// 세션 키 유도에 실패했다.
    KeyDerivation,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandshakeError::State(e) => write!(f, "상태 파일 오류: {e}"),
            HandshakeError::KeyDerivation => f.write_str("세션 키를 유도하지 못했습니다"),
        }
    }
}

impl std::error::Error for HandshakeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            HandshakeError::State(e) => Some(e),
            HandshakeError::KeyDerivation => None,
        }
    }
}

impl From<StateError> for HandshakeError {
    fn from(e: StateError) -> HandshakeError {
        HandshakeError::State(e)
    }
}

fn reject(code: &'static str, message: &'static str) -> Verdict {
    Verdict::Rejected(Rejection { code, message })
}

/// 앱이 보낸 hello 텍스트 한 통을 판정한다. `server.ts:155-220`.
///
/// - `home`/`host`: 상태 디렉터리와 호스트 신원.
/// - `now_ms`: 현재 시각(에포크 ms). 페어링 만료 판정과 `pairedAt`에 쓴다.
/// - `server_eph`/`server_nonce`: 브리지의 일회용 키 쌍과 서버 nonce(16바이트).
///
/// 수락이면 페어링 코드가 소비되고(reusable 제외) 기기가 등록된 상태다. 거절은 `Ok(Verdict::Rejected)`다.
pub fn judge_hello(text: &str, home: &Home, host: &HostIdentity, now_ms: u64, server_eph: &KeyPair, server_nonce: &[u8; 16]) -> Result<Verdict, HandshakeError> {
    let Ok(hello) = serde_json::from_str::<Value>(text) else { return Ok(reject(CODE_BAD_HELLO, "hello must be JSON")) };
    if hello.get("t").and_then(Value::as_str) != Some("hello") || hello.get("v").and_then(Value::as_f64) != Some(1.0) {
        return Ok(reject(CODE_BAD_HELLO, "expected hello v1"));
    }
    // 문자열이 아닌 값은 Node의 `Buffer.from`이 던지고, 길이가 틀려도 같은 오류다(`server.ts:163-175`).
    let key_field = |name: &str| hello.get(name).and_then(Value::as_str);
    let (Some(device), Some(client_eph), Some(client_nonce)) = (
        key_field("deviceKey").and_then(b64url_fixed::<32>),
        key_field("eph").and_then(b64url_fixed::<32>),
        key_field("nonce").and_then(b64url_fixed::<16>),
    ) else {
        return Ok(reject(CODE_BAD_HELLO, "malformed keys"));
    };
    let device_key = b64url_encode(&device);

    match hello.get("pairing").filter(|p| js_truthy(p)) {
        Some(pairing) => {
            // `String(hello.pairing.id ?? "")`: 객체가 아니면 `.id`는 undefined라 빈 글자다(`server.ts:178-179`).
            let text_of = |name: &str| match pairing.get(name) {
                None | Some(Value::Null) => String::new(),
                Some(value) => js_string(value),
            };
            let id = text_of("id");
            let proof = b64url_decode(&text_of("proof")).unwrap_or_default();
            let consumed = home.consume_pairing(&id, now_ms, |candidate| {
                // 비밀을 풀지 못하는 행은 맞는 증명이 있을 수 없다(원본은 이때 예외, `server.ts:180`).
                b64url_decode(&candidate.secret).is_some_and(|secret| pairing_proof_matches(&secret, &device, &client_eph, &proof))
            })?;
            if consumed.is_none() {
                return Ok(reject(CODE_PAIRING_INVALID, "pairing code is invalid, used, or expired"));
            }
            home.upsert_device(Device::new(device_key.clone(), normalize_device_name(hello.get("name")), iso_from_ms(now_ms)))?;
        }
        None => {
            if home.find_device(&device_key)?.is_none() {
                return Ok(reject(CODE_UNKNOWN_DEVICE, "this device is not paired with the host"));
            }
        }
    }

    let transcript = Transcript { device: &device, host: &host.key_pair.public, client_eph: &client_eph, server_eph: &server_eph.public, client_nonce: &client_nonce, server_nonce };
    let keys = server_keys(&host.key_pair, server_eph, &transcript).ok_or(HandshakeError::KeyDerivation)?;
    let device_name = home.find_device(&device_key)?.map(|d| d.name);
    let welcome = json!({
        "t": "welcome",
        "v": 1,
        "hostId": host.host_id,
        "eph": b64url_encode(&server_eph.public),
        "nonce": b64url_encode(server_nonce),
    })
    .to_string();
    Ok(Verdict::Accepted(Accepted { welcome, keys, device_key, device_name }))
}

/// 프레임마다 하는 해제 확인: `devices.json`에 기기가 아직 있는가. 없으면 호출자는
/// [`CLOSE_DEVICE_REVOKED`]/[`REASON_DEVICE_REVOKED`]로 닫는다. 다른 프로세스가 해제해도 다음 프레임에 반영된다. `server.ts:232-237`.
pub fn device_still_paired(home: &Home, device_key: &str) -> Result<bool, StateError> {
    Ok(home.find_device(device_key)?.is_some())
}

/// `confirming` → `open`으로 바뀔 때 `lastSeenAt`을 갱신한다. 기기가 없으면 아무것도 하지 않고 `false`. `server.ts:241`.
pub fn mark_open(home: &Home, device_key: &str, now_ms: u64) -> Result<bool, StateError> {
    home.touch_device(device_key, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{client_keys, pairing_proof};
    use std::fs;
    use std::path::PathBuf;

    const NOW: u64 = 1_700_000_000_000;
    const TTL: u64 = 600_000;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let dir = std::env::temp_dir().join(format!("gjc-mobile-hs-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Tmp(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 시험용 앱 쪽 흉내: 기기 키와 일회용 키와 nonce.
    struct Phone {
        device: KeyPair,
        eph: KeyPair,
        nonce: [u8; 16],
    }

    impl Phone {
        fn new(seed: u8) -> Phone {
            Phone { device: KeyPair::from_secret([seed; 32]), eph: KeyPair::from_secret([seed.wrapping_add(100); 32]), nonce: [seed; 16] }
        }

        /// `client.ts:65-78`과 같은 키 순서의 hello. `name`이 없으면 필드도 없다(JS의 `undefined`).
        fn hello(&self, pairing: Option<(&str, &str)>, name: Option<&str>) -> String {
            let mut hello = json!({"t": "hello", "v": 1, "deviceKey": b64url_encode(&self.device.public), "eph": b64url_encode(&self.eph.public), "nonce": b64url_encode(&self.nonce)});
            if let (Some(name), Some(obj)) = (name, hello.as_object_mut()) {
                obj.insert("name".into(), json!(name));
            }
            if let (Some((id, secret)), Some(obj)) = (pairing, hello.as_object_mut()) {
                let proof = pairing_proof(&b64url_decode(secret).unwrap(), &self.device.public, &self.eph.public).unwrap();
                obj.insert("pairing".into(), json!({"id": id, "proof": b64url_encode(&proof)}));
            }
            hello.to_string()
        }

        /// welcome을 받아 `client_keys`로 앱 쪽 봉인기를 만든다. `client.ts:94-104`.
        fn finish(&self, host_public: &[u8; 32], welcome: &str) -> FrameCipher {
            let welcome: Value = serde_json::from_str(welcome).unwrap();
            assert_eq!(welcome["t"], "welcome");
            let server_eph: [u8; 32] = b64url_fixed(welcome["eph"].as_str().unwrap()).unwrap();
            let server_nonce: [u8; 16] = b64url_fixed(welcome["nonce"].as_str().unwrap()).unwrap();
            let t = Transcript { device: &self.device.public, host: host_public, client_eph: &self.eph.public, server_eph: &server_eph, client_nonce: &self.nonce, server_nonce: &server_nonce };
            FrameCipher::client(&client_keys(&self.device, &self.eph, &t).unwrap())
        }
    }

    struct Fixture {
        _tmp: Tmp,
        home: Home,
        host: HostIdentity,
        server_eph: KeyPair,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let tmp = Tmp::new(tag);
            let home = Home::open(tmp.0.join("home")).unwrap();
            let host = home.host().unwrap();
            Fixture { _tmp: tmp, home, host, server_eph: KeyPair::from_secret([77; 32]) }
        }

        fn judge(&self, text: &str, now_ms: u64) -> Verdict {
            judge_hello(text, &self.home, &self.host, now_ms, &self.server_eph, &[9; 16]).unwrap()
        }

        fn accepted(&self, text: &str) -> Accepted {
            match self.judge(text, NOW) {
                Verdict::Accepted(a) => a,
                Verdict::Rejected(r) => panic!("거절됨: {r:?}"),
            }
        }

        fn rejected(&self, text: &str, now_ms: u64) -> Rejection {
            match self.judge(text, now_ms) {
                Verdict::Rejected(r) => r,
                Verdict::Accepted(_) => panic!("수락되면 안 된다: {text}"),
            }
        }
    }

    #[test]
    fn 페어링으로_처음_붙는_기기는_수락되고_등록되고_코드가_소비되고_양쪽_키가_통한다() {
        let fx = Fixture::new("first");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let phone = Phone::new(1);
        let accepted = fx.accepted(&phone.hello(Some((pairing.id.as_str(), pairing.secret.as_str())), Some("내 아이폰")));

        let key = b64url_encode(&phone.device.public);
        assert_eq!(accepted.device_key, key);
        assert_eq!(accepted.device_name.as_deref(), Some("내 아이폰"));
        let device = fx.home.find_device(&key).unwrap().unwrap();
        assert_eq!((device.name.as_str(), device.paired_at.as_str(), device.last_seen_at.as_deref()), ("내 아이폰", "2023-11-14T22:13:20.000Z", None), "등록은 되고 lastSeen은 open 때까지 없다");
        assert!(fx.home.pending_pairings(NOW).unwrap().is_empty(), "코드가 소비되었다");

        let welcome: Value = serde_json::from_str(&accepted.welcome).unwrap();
        assert_eq!(welcome.as_object().unwrap().keys().collect::<Vec<_>>(), ["t", "v", "hostId", "eph", "nonce"]);
        assert_eq!((welcome["v"].clone(), welcome["hostId"].as_str().unwrap()), (json!(1), fx.host.host_id.as_str()));
        assert_eq!(welcome["eph"], b64url_encode(&fx.server_eph.public));
        assert_eq!(welcome["nonce"], b64url_encode(&[9u8; 16]));

        // 앱은 호스트 공개키로 키를 유도해 서로의 프레임을 연다.
        let (mut bridge, mut app) = (accepted.cipher(), phone.finish(&fx.host.key_pair.public, &accepted.welcome));
        assert_eq!(bridge.open(&app.seal("안녕 🙂".as_bytes()).unwrap()).unwrap(), "안녕 🙂".as_bytes());
        assert_eq!(app.open(&bridge.seal(b"{\"id\":1,\"r\":null}").unwrap()).unwrap(), b"{\"id\":1,\"r\":null}");

        // 다른 호스트 키를 믿는 앱은 브리지의 프레임을 열지 못한다.
        let mut fooled = phone.finish(&KeyPair::from_secret([1; 32]).public, &accepted.welcome);
        assert!(fooled.open(&bridge.seal(b"x").unwrap()).is_err());
    }

    #[test]
    fn 같은_코드를_다시_쓰면_pairing_invalid이고_틀린_증명은_코드를_태우지_않는다() {
        let fx = Fixture::new("reuse");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let wrong_secret = b64url_encode(&[3u8; 32]);

        let r = fx.rejected(&Phone::new(1).hello(Some((pairing.id.as_str(), wrong_secret.as_str())), None), NOW);
        assert_eq!((r.code, r.message), ("pairing_invalid", "pairing code is invalid, used, or expired"));
        assert_eq!(fx.home.pending_pairings(NOW).unwrap().len(), 1, "틀린 증명은 코드를 태우지 않는다");
        assert!(fx.home.devices().unwrap().is_empty(), "기기도 등록되지 않는다");

        fx.accepted(&Phone::new(1).hello(Some((pairing.id.as_str(), pairing.secret.as_str())), None));
        let again = fx.rejected(&Phone::new(2).hello(Some((pairing.id.as_str(), pairing.secret.as_str())), None), NOW);
        assert_eq!(again.code, "pairing_invalid");
        assert_eq!(fx.home.devices().unwrap().len(), 1, "두 번째 기기는 등록되지 않았다");

        let value: Value = serde_json::from_str(&again.error_json()).unwrap();
        assert_eq!(value, json!({"t": "error", "code": "pairing_invalid", "message": "pairing code is invalid, used, or expired"}));
        assert_eq!(value.as_object().unwrap().keys().collect::<Vec<_>>(), ["t", "code", "message"]);
    }

    #[test]
    fn 만료됐거나_모르는_코드나_엉뚱한_pairing_값은_pairing_invalid이다() {
        let fx = Fixture::new("expired");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let phone = Phone::new(1);
        let late = NOW + TTL;
        assert_eq!(fx.rejected(&phone.hello(Some((pairing.id.as_str(), pairing.secret.as_str())), None), late).code, "pairing_invalid");
        assert!(fx.home.pending_pairings(late).unwrap().is_empty());
        assert_eq!(fx.rejected(&phone.hello(Some(("모르는id", pairing.secret.as_str())), None), NOW).code, "pairing_invalid");

        // `pairing`이 참인 값이면 객체가 아니어도 페어링 경로다(`if (hello.pairing)`): 거짓인 값은 기기 확인 경로다.
        let base = |extra: &str| phone.hello(None, None).replacen('}', &format!(",{extra}}}"), 1);
        for truthy in ["\"pairing\":\"x\"", "\"pairing\":1", "\"pairing\":true", "\"pairing\":[]", "\"pairing\":{}", "\"pairing\":{\"id\":5,\"proof\":7}"] {
            assert_eq!(fx.rejected(&base(truthy), NOW).code, "pairing_invalid", "{truthy}");
        }
        for falsy in ["\"pairing\":\"\"", "\"pairing\":0", "\"pairing\":false", "\"pairing\":null"] {
            assert_eq!(fx.rejected(&base(falsy), NOW).code, "unknown_device", "{falsy}");
        }
    }

    #[test]
    fn 등록된_기기는_페어링_없이_붙고_모르는_기기는_unknown_device이다() {
        let fx = Fixture::new("known");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let phone = Phone::new(1);
        let r = fx.rejected(&phone.hello(None, None), NOW);
        assert_eq!((r.code, r.message), ("unknown_device", "this device is not paired with the host"));
        assert!(!fx.home.dir().join("devices.json").exists(), "거절은 상태를 만들지 않는다");

        fx.accepted(&phone.hello(Some((pairing.id.as_str(), pairing.secret.as_str())), Some("폰")));
        let accepted = fx.accepted(&phone.hello(None, None));
        assert_eq!(accepted.device_name.as_deref(), Some("폰"));
        let (mut bridge, mut app) = (accepted.cipher(), phone.finish(&fx.host.key_pair.public, &accepted.welcome));
        assert_eq!(bridge.open(&app.seal(b"again").unwrap()).unwrap(), b"again");
        assert_eq!(fx.rejected(&Phone::new(2).hello(None, None), NOW).code, "unknown_device", "다른 기기는 여전히 모른다");
    }

    #[test]
    fn 재페어링은_이름과_pairedat을_갱신하고_reusable_코드는_여러_기기가_쓴다() {
        let fx = Fixture::new("repair");
        let demo = fx.home.create_pairing(TTL, true, NOW).unwrap();
        let (a, b) = (Phone::new(1), Phone::new(2));
        fx.accepted(&a.hello(Some((demo.id.as_str(), demo.secret.as_str())), Some("처음")));
        fx.accepted(&b.hello(Some((demo.id.as_str(), demo.secret.as_str())), None));
        assert_eq!(fx.home.devices().unwrap().len(), 2);
        assert_eq!(fx.home.find_device(&b64url_encode(&b.device.public)).unwrap().unwrap().name, "iPhone", "이름이 없으면 기본값");
        assert!(fx.home.touch_device(&b64url_encode(&a.device.public), NOW).unwrap());

        let later = NOW + 1000;
        let long_name = "가".repeat(80);
        match fx.judge(&a.hello(Some((demo.id.as_str(), demo.secret.as_str())), Some(long_name.as_str())), later) {
            Verdict::Accepted(acc) => assert_eq!(acc.device_name, Some("가".repeat(64)), "이름은 64자로 자른다"),
            Verdict::Rejected(r) => panic!("{r:?}"),
        }
        let devices = fx.home.devices().unwrap();
        assert_eq!(devices.len(), 2);
        let again = devices.last().unwrap();
        assert_eq!((again.paired_at.as_str(), again.last_seen_at.as_deref()), ("2023-11-14T22:13:21.000Z", None), "행이 새로 만들어져 lastSeen이 사라진다");
    }

    #[test]
    fn 깨진_json과_틀린_길이와_다른_버전의_hello는_bad_hello이고_상태를_바꾸지_않는다() {
        let fx = Fixture::new("bad");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let phone = Phone::new(1);
        let good = phone.hello(Some((pairing.id.as_str(), pairing.secret.as_str())), None);
        let patched = |from: &str, to: &str| {
            assert!(good.contains(from), "{from}");
            good.replacen(from, to, 1)
        };
        let short32 = b64url_encode(&[1u8; 31]);
        let long32 = b64url_encode(&[1u8; 33]);
        let device = b64url_encode(&phone.device.public);
        let nonce = b64url_encode(&phone.nonce);
        let cases: Vec<(String, &str)> = vec![
            ("not json".into(), "hello must be JSON"),
            ("".into(), "hello must be JSON"),
            ("{\"t\":\"hello\"".into(), "hello must be JSON"),
            ("null".into(), "expected hello v1"),
            ("[]".into(), "expected hello v1"),
            ("{}".into(), "expected hello v1"),
            (patched("\"v\":1", "\"v\":2"), "expected hello v1"),
            (patched("\"v\":1", "\"v\":\"1\""), "expected hello v1"),
            (patched("\"v\":1", "\"v\":null"), "expected hello v1"),
            (patched("\"t\":\"hello\"", "\"t\":\"Hello\""), "expected hello v1"),
            (patched("\"t\":\"hello\"", "\"t\":\"welcome\""), "expected hello v1"),
            (patched(&format!("\"deviceKey\":\"{device}\""), &format!("\"deviceKey\":\"{short32}\"")), "malformed keys"),
            (patched(&format!("\"deviceKey\":\"{device}\""), &format!("\"deviceKey\":\"{long32}\"")), "malformed keys"),
            (patched(&format!("\"deviceKey\":\"{device}\""), "\"deviceKey\":5"), "malformed keys"),
            (patched(&format!("\"deviceKey\":\"{device}\","), ""), "malformed keys"),
            (patched(&format!("\"nonce\":\"{nonce}\""), &format!("\"nonce\":\"{}\"", b64url_encode(&[1u8; 15]))), "malformed keys"),
            (patched(&format!("\"nonce\":\"{nonce}\""), &format!("\"nonce\":\"{}\"", b64url_encode(&[1u8; 17]))), "malformed keys"),
            (patched(&format!("\"nonce\":\"{nonce}\""), "\"nonce\":\"!!!!\""), "malformed keys"),
            (patched(&format!("\"eph\":\"{}\"", b64url_encode(&phone.eph.public)), "\"eph\":null"), "malformed keys"),
        ];
        for (text, message) in cases {
            let r = fx.rejected(&text, NOW);
            assert_eq!((r.code, r.message), ("bad_hello", message), "{text}");
        }
        assert_eq!(fx.home.pending_pairings(NOW).unwrap().len(), 1, "bad_hello는 코드를 태우지 않는다");
        assert!(fx.home.devices().unwrap().is_empty());
        fx.accepted(&good);
    }

    #[test]
    fn 기기를_해제하면_프레임마다_하는_확인이_실패하고_open_때_lastseen이_갱신된다() {
        let fx = Fixture::new("revoke");
        let pairing = fx.home.create_pairing(TTL, false, NOW).unwrap();
        let phone = Phone::new(1);
        let accepted = fx.accepted(&phone.hello(Some((pairing.id.as_str(), pairing.secret.as_str())), Some("폰")));
        assert!(device_still_paired(&fx.home, &accepted.device_key).unwrap());

        assert!(mark_open(&fx.home, &accepted.device_key, NOW + 5000).unwrap());
        assert_eq!(fx.home.find_device(&accepted.device_key).unwrap().unwrap().last_seen_at.as_deref(), Some("2023-11-14T22:13:25.000Z"));
        assert!(device_still_paired(&fx.home, &accepted.device_key).unwrap());

        // 다른 프로세스(CLI)가 접두사로 해제해도 다음 확인에 반영된다.
        let removed = fx.home.revoke_device(&accepted.device_key[..8]).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!device_still_paired(&fx.home, &accepted.device_key).unwrap());
        assert!(!mark_open(&fx.home, &accepted.device_key, NOW + 6000).unwrap(), "없는 기기는 touch하지 않는다");
        assert_eq!(fx.rejected(&phone.hello(None, None), NOW).code, "unknown_device", "해제된 기기는 다시 붙지 못한다");
        assert_eq!((CLOSE_PROTOCOL, CLOSE_HELLO_REJECTED, CLOSE_DEVICE_REVOKED, CLOSE_HANDSHAKE_TIMEOUT), (4400, 4401, 4403, 4408));
        assert_eq!((REASON_DEVICE_REVOKED, REASON_DECRYPT_FAILED, REASON_BINARY_REQUIRED, REASON_HANDSHAKE_TIMEOUT), ("device_revoked", "decrypt_failed", "binary_frames_required", "handshake_timeout"));
    }

    #[test]
    fn 저장소가_깨지면_거절이_아니라_오류로_알린다() {
        let fx = Fixture::new("storeerr");
        fs::write(fx.home.dir().join("devices.json"), "{broken").unwrap();
        let phone = Phone::new(1);
        let result = judge_hello(&phone.hello(None, None), &fx.home, &fx.host, NOW, &fx.server_eph, &[9; 16]);
        assert!(matches!(result, Err(HandshakeError::State(StateError::Json { .. }))));
        assert!(device_still_paired(&fx.home, "x").is_err());
    }
}
