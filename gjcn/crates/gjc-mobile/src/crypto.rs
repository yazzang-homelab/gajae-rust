//! 종단 간 암호화 `gjcm-e2ee-v1`. 원본 `bridge/src/crypto.ts`와 바이트 단위로 같다(`fixtures/e2ee-vector.json`으로 확인).
//!
//! - 키는 X25519 raw 32바이트이고 JSON에서는 패딩 없는 base64url이다.
//! - 세션 키: `HKDF-SHA256(ikm, salt = Nc ‖ Ns, info = "gjcm-e2ee-v1" ‖ D ‖ H ‖ Ec ‖ Es)`로 64바이트를 뽑아 앞 32바이트가 앱→브리지(`c2s`),
//!   뒤 32바이트가 브리지→앱(`s2c`)이다. `ikm`은 DH 세 개를 이은 96바이트다(일회용×일회용, 호스트×일회용, 호스트×기기).
//! - 프레임: `카운터(u64 BE) ‖ AES-256-GCM 암호문 ‖ 태그 16바이트`. nonce는 `00 00 00 00 ‖ 카운터`, AAD는 `"gjcm1"`.
//! - 키 확인 메시지는 따로 없다. 처음 복호화에 성공한 프레임이 곧 확인이다.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

const INFO: &[u8] = b"gjcm-e2ee-v1";
const AAD: &[u8] = b"gjcm1";
const PAIR_LABEL: &[u8] = b"gjcm-pair-v1";
pub const KEY_BYTES: usize = 32;
pub const NONCE_BYTES: usize = 16;
const COUNTER_BYTES: usize = 8;
const TAG_BYTES: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub enum CryptoError {
    /// 프레임이 카운터와 태그를 담기에도 짧다.
    TooShort,
    /// 이미 받은 카운터보다 작은 카운터가 왔다(재전송이거나 순서가 뒤집혔다).
    Replayed,
    /// 태그가 맞지 않는다(키가 다르거나 변조됐다).
    Tampered,
    /// 봉인할 글이 AES-GCM의 한도를 넘는다.
    TooLong,
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CryptoError::TooShort => "프레임이 너무 짧습니다",
            CryptoError::Replayed => "이미 받은 프레임이거나 순서가 뒤집혔습니다",
            CryptoError::Tampered => "프레임을 풀지 못했습니다",
            CryptoError::TooLong => "봉인할 글이 너무 깁니다",
        })
    }
}

pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 패딩 없는 base64url을 푼다. 원본(Node `Buffer.from(s, "base64url")`)은 잘못된 글자를 건너뛰지만 여기서는 거절한다.
pub fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

/// 정확히 `N`바이트인 base64url 값.
pub fn b64url_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    b64url_decode(text)?.try_into().ok()
}

/// 운영체제 난수 `N`바이트.
pub fn random<const N: usize>() -> Result<[u8; N], getrandom::Error> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out)?;
    Ok(out)
}

/// X25519 키 쌍.
pub struct KeyPair {
    secret: StaticSecret,
    pub public: [u8; KEY_BYTES],
}

impl KeyPair {
    pub fn from_secret(secret: [u8; KEY_BYTES]) -> KeyPair {
        let secret = StaticSecret::from(secret);
        let public = PublicKey::from(&secret).to_bytes();
        KeyPair { secret, public }
    }

    pub fn generate() -> Result<KeyPair, getrandom::Error> {
        Ok(KeyPair::from_secret(random()?))
    }

    pub fn secret_bytes(&self) -> [u8; KEY_BYTES] {
        self.secret.to_bytes()
    }

    fn dh(&self, peer: &[u8; KEY_BYTES]) -> [u8; KEY_BYTES] {
        self.secret.diffie_hellman(&PublicKey::from(*peer)).to_bytes()
    }
}

/// 방향별 세션 키.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionKeys {
    /// 앱 → 브리지.
    pub c2s: [u8; KEY_BYTES],
    /// 브리지 → 앱.
    pub s2c: [u8; KEY_BYTES],
}

/// 핸드셰이크에서 오간 공개값.
pub struct Transcript<'a> {
    pub device: &'a [u8; KEY_BYTES],
    pub host: &'a [u8; KEY_BYTES],
    pub client_eph: &'a [u8; KEY_BYTES],
    pub server_eph: &'a [u8; KEY_BYTES],
    pub client_nonce: &'a [u8; NONCE_BYTES],
    pub server_nonce: &'a [u8; NONCE_BYTES],
}

fn expand(ikm: &[u8], t: &Transcript<'_>) -> Option<SessionKeys> {
    let salt = [t.client_nonce.as_slice(), t.server_nonce.as_slice()].concat();
    let info = [INFO, t.device.as_slice(), t.host.as_slice(), t.client_eph.as_slice(), t.server_eph.as_slice()].concat();
    let mut okm = [0u8; KEY_BYTES * 2];
    // 64바이트는 HKDF-SHA256의 한도(255 x 32) 안이라 실제로는 실패하지 않는다. 실패를 0으로 찬 키로 바꾸지 않는다.
    Hkdf::<Sha256>::new(Some(&salt), ikm).expand(&info, &mut okm).ok()?;
    let (c2s, s2c) = okm.split_at(KEY_BYTES);
    let mut keys = SessionKeys { c2s: [0; KEY_BYTES], s2c: [0; KEY_BYTES] };
    keys.c2s.copy_from_slice(c2s);
    keys.s2c.copy_from_slice(s2c);
    Some(keys)
}

/// 브리지 쪽 키 유도: 호스트 키와 브리지의 일회용 키로.
pub fn server_keys(host: &KeyPair, server_eph: &KeyPair, t: &Transcript<'_>) -> Option<SessionKeys> {
    let ikm = [server_eph.dh(t.client_eph), host.dh(t.client_eph), host.dh(t.device)].concat();
    expand(&ikm, t)
}

/// 앱 쪽 키 유도: 기기 키와 앱의 일회용 키로. 브리지 쪽과 같은 키가 나온다.
pub fn client_keys(device: &KeyPair, client_eph: &KeyPair, t: &Transcript<'_>) -> Option<SessionKeys> {
    let ikm = [client_eph.dh(t.server_eph), client_eph.dh(t.host), device.dh(t.host)].concat();
    expand(&ikm, t)
}

/// 페어링 증명: `HMAC-SHA256(secret, "gjcm-pair-v1" ‖ 기기 공개키 ‖ 앱 일회용 공개키)`.
pub fn pairing_proof(secret: &[u8], device: &[u8; KEY_BYTES], client_eph: &[u8; KEY_BYTES]) -> Option<[u8; 32]> {
    // HMAC은 어떤 길이의 키도 받으므로 실제로는 실패하지 않는다. 실패를 값으로 바꾸지 않고 그대로 알린다(호출자는 불일치로 다룬다).
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret).ok()?;
    mac.update(PAIR_LABEL);
    mac.update(device);
    mac.update(client_eph);
    Some(mac.finalize().into_bytes().into())
}

/// 받은 증명이 맞는지 일정 시간에 견준다.
pub fn pairing_proof_matches(secret: &[u8], device: &[u8; KEY_BYTES], client_eph: &[u8; KEY_BYTES], proof: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    let Some(expected) = pairing_proof(secret, device, client_eph) else { return false };
    proof.len() == expected.len() && bool::from(expected.ct_eq(proof))
}

fn nonce_for(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// 한 연결의 프레임 봉인과 열기. 보내는 카운터는 0부터 1씩 늘고, 받는 쪽은 이미 받은 카운터보다 작은 것을 거절한다(건너뛴 것은 받는다).
pub struct FrameCipher {
    send: Aes256Gcm,
    recv: Aes256Gcm,
    send_next: u64,
    recv_next: u64,
}

impl FrameCipher {
    pub fn new(send_key: &[u8; KEY_BYTES], recv_key: &[u8; KEY_BYTES]) -> FrameCipher {
        FrameCipher { send: Aes256Gcm::new(send_key.into()), recv: Aes256Gcm::new(recv_key.into()), send_next: 0, recv_next: 0 }
    }

    /// 브리지 쪽: `s2c`로 보내고 `c2s`로 받는다.
    pub fn server(keys: &SessionKeys) -> FrameCipher {
        FrameCipher::new(&keys.s2c, &keys.c2s)
    }

    /// 앱 쪽: `c2s`로 보내고 `s2c`로 받는다.
    pub fn client(keys: &SessionKeys) -> FrameCipher {
        FrameCipher::new(&keys.c2s, &keys.s2c)
    }

    /// 봉인에 실패하면(평문이 2^36바이트를 넘을 때뿐이다) 카운터를 쓰지 않는다.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let counter = self.send_next;
        let sealed = self.send.encrypt(Nonce::from_slice(&nonce_for(counter)), Payload { msg: plaintext, aad: AAD }).map_err(|_| CryptoError::TooLong)?;
        self.send_next = counter.wrapping_add(1);
        let mut frame = counter.to_be_bytes().to_vec();
        frame.extend_from_slice(&sealed);
        Ok(frame)
    }

    pub fn open(&mut self, frame: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if frame.len() < COUNTER_BYTES + TAG_BYTES {
            return Err(CryptoError::TooShort);
        }
        let (header, body) = frame.split_at(COUNTER_BYTES);
        let mut counter = [0u8; COUNTER_BYTES];
        counter.copy_from_slice(header);
        let counter = u64::from_be_bytes(counter);
        if counter < self.recv_next {
            return Err(CryptoError::Replayed);
        }
        let plain = self.recv.decrypt(Nonce::from_slice(&nonce_for(counter)), Payload { msg: body, aad: AAD }).map_err(|_| CryptoError::Tampered)?;
        self.recv_next = counter.wrapping_add(1);
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn vector() -> Value {
        serde_json::from_str(include_str!("../fixtures/e2ee-vector.json")).unwrap()
    }

    fn key(v: &Value, name: &str) -> [u8; 32] {
        b64url_fixed(v[name].as_str().unwrap()).unwrap()
    }

    #[test]
    fn 원본의_고정_벡터와_키와_프레임과_증명이_같다() {
        let v = vector();
        let host = KeyPair::from_secret(key(&v, "hostPrivate"));
        assert_eq!(host.public, key(&v, "hostPublic"), "X25519 공개키 계산이 원본과 같다");
        let device = KeyPair::from_secret(key(&v, "devicePrivate"));
        let client_eph = KeyPair::from_secret(key(&v, "clientEphPrivate"));
        let server_eph = key(&v, "serverEphPublic");
        let (nc, ns): ([u8; 16], [u8; 16]) = (b64url_fixed(v["clientNonce"].as_str().unwrap()).unwrap(), b64url_fixed(v["serverNonce"].as_str().unwrap()).unwrap());
        let t = Transcript { device: &device.public, host: &host.public, client_eph: &client_eph.public, server_eph: &server_eph, client_nonce: &nc, server_nonce: &ns };
        let keys = client_keys(&device, &client_eph, &t).unwrap();
        assert_eq!(keys, SessionKeys { c2s: key(&v, "c2s"), s2c: key(&v, "s2c") });

        // 원본 브리지가 봉인한 프레임을 앱 쪽 키로 연다.
        let mut app = FrameCipher::client(&keys);
        let frames: Vec<Vec<u8>> = v["serverFrames"].as_array().unwrap().iter().map(|f| b64url_decode(f.as_str().unwrap()).unwrap()).collect();
        assert_eq!(String::from_utf8(app.open(&frames[0]).unwrap()).unwrap(), v["plaintext"].as_str().unwrap());
        assert_eq!(app.open(&frames[1]).unwrap(), b"{}");

        // 같은 키와 카운터로 봉인하면 원본과 같은 바이트가 나온다.
        let mut bridge = FrameCipher::new(&keys.s2c, &keys.c2s);
        assert_eq!(bridge.seal(v["plaintext"].as_str().unwrap().as_bytes()).unwrap(), frames[0]);
        assert_eq!(bridge.seal(b"{}").unwrap(), frames[1]);

        let proof = pairing_proof(&b64url_decode(v["pairingSecret"].as_str().unwrap()).unwrap(), &device.public, &client_eph.public).unwrap();
        assert_eq!(b64url_encode(&proof), v["pairingProof"].as_str().unwrap());
    }

    #[test]
    fn 브리지와_앱이_같은_키를_얻고_서로의_프레임을_연다() {
        let (host, device, client_eph, server_eph) = (KeyPair::generate().unwrap(), KeyPair::generate().unwrap(), KeyPair::generate().unwrap(), KeyPair::generate().unwrap());
        let (nc, ns): ([u8; 16], [u8; 16]) = (random().unwrap(), random().unwrap());
        let t = Transcript { device: &device.public, host: &host.public, client_eph: &client_eph.public, server_eph: &server_eph.public, client_nonce: &nc, server_nonce: &ns };
        let keys = server_keys(&host, &server_eph, &t).unwrap();
        assert_eq!(keys, client_keys(&device, &client_eph, &t).unwrap());
        assert_ne!(keys.c2s, keys.s2c);

        let (mut bridge, mut app) = (FrameCipher::server(&keys), FrameCipher::client(&keys));
        let hello = app.seal("안녕 🙂".as_bytes()).unwrap();
        assert_eq!(bridge.open(&hello).unwrap(), "안녕 🙂".as_bytes());
        assert_eq!(app.open(&bridge.seal(b"").unwrap()).unwrap(), b"");

        // 호스트 키가 다르면 앱은 브리지의 프레임을 열지 못한다(묵시적 호스트 인증).
        let wrong = KeyPair::generate().unwrap();
        let t2 = Transcript { host: &wrong.public, ..t };
        let mut fooled = FrameCipher::client(&client_keys(&device, &client_eph, &t2).unwrap());
        assert_eq!(fooled.open(&bridge.seal(b"x").unwrap()), Err(CryptoError::Tampered));
    }

    #[test]
    fn 변조와_재전송과_짧은_프레임을_거절하고_건너뛴_카운터는_받는다() {
        let keys = SessionKeys { c2s: [1; 32], s2c: [2; 32] };
        let (mut bridge, mut app) = (FrameCipher::server(&keys), FrameCipher::client(&keys));
        let (first, second, third) = (app.seal(b"1").unwrap(), app.seal(b"2").unwrap(), app.seal(b"3").unwrap());
        assert_eq!(bridge.open(&first).unwrap(), b"1");
        assert_eq!(bridge.open(&first), Err(CryptoError::Replayed));
        assert_eq!(bridge.open(&third).unwrap(), b"3", "건너뛴 카운터는 받는다");
        assert_eq!(bridge.open(&second), Err(CryptoError::Replayed), "늦게 온 앞 카운터는 거절한다");

        let mut bad = app.seal(b"4").unwrap();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert_eq!(bridge.open(&bad), Err(CryptoError::Tampered));
        // 실패한 프레임은 받은 것으로 치지 않는다: 같은 카운터의 온전한 프레임은 열린다.
        bad[last] ^= 1;
        assert_eq!(bridge.open(&bad).unwrap(), b"4");
        assert_eq!(bridge.open(&[0u8; 23]), Err(CryptoError::TooShort));
        // 카운터 머리를 바꾸면 nonce가 달라져 태그가 맞지 않는다.
        let mut moved = app.seal(b"5").unwrap();
        moved[7] = 9;
        assert_eq!(bridge.open(&moved), Err(CryptoError::Tampered));
    }

    #[test]
    fn 증명은_길이와_값이_모두_맞아야_한다() {
        let (device, eph) = ([3u8; 32], [4u8; 32]);
        let proof = pairing_proof(b"secret", &device, &eph).unwrap();
        assert!(pairing_proof_matches(b"secret", &device, &eph, &proof));
        assert!(!pairing_proof_matches(b"secret", &device, &eph, &proof[..31]));
        assert!(!pairing_proof_matches(b"other", &device, &eph, &proof));
        assert!(!pairing_proof_matches(b"secret", &eph, &device, &proof));
        assert_eq!(b64url_decode("AQID").unwrap(), [1, 2, 3]);
        assert_eq!(b64url_decode("AQ==").unwrap(), [1], "패딩이 붙어 와도 받는다");
        assert!(b64url_decode("A*ID").is_none());
        assert!(b64url_fixed::<16>("AQID").is_none());
    }
}
