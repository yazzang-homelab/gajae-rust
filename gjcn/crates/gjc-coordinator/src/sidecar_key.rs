//! 사이드카 서명 키 발급. 원본 `server.ts` `mintSidecarVerifier`(3632-3639).
//! Node `generateKeyPairSync("ed25519")`의 DER 내보내기와 같은 바이트를 만든다: 공개키는 SPKI, 개인키는 PKCS8 v1(씨앗 32바이트).
//! `key_id`는 공개키 **base64 글자**의 sha256 16진수다.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

use crate::errors::Failure;
use crate::public::sha256_hex;

const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
const PKCS8_PREFIX: [u8; 16] = [0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];

/// 새 키 쌍. `(검증자 {key_id, public_key}, 개인키 PKCS8 DER의 base64)`.
pub fn mint_sidecar_verifier() -> Result<(Value, String), Failure> {
    let mut seed = [0u8; 32];
    SystemRandom::new().fill(&mut seed).map_err(|_| Failure::message("sidecar_signing_key_unavailable"))?;
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| Failure::message("sidecar_signing_key_unavailable"))?;
    let mut spki = SPKI_PREFIX.to_vec();
    spki.extend_from_slice(pair.public_key().as_ref());
    let public_key = STANDARD.encode(spki);
    let key_id = sha256_hex(&public_key);
    let mut pkcs8 = PKCS8_PREFIX.to_vec();
    pkcs8.extend_from_slice(&seed);
    Ok((json!({"key_id": key_id, "public_key": public_key}), STANDARD.encode(pkcs8)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ED25519, UnparsedPublicKey};

    #[test]
    fn minted_key_signs_and_verifies_with_its_published_spki() {
        let (verifier, private) = mint_sidecar_verifier().unwrap();
        let der = STANDARD.decode(private).unwrap();
        assert_eq!(der.len(), 48);
        let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der).unwrap();
        let spki = STANDARD.decode(verifier["public_key"].as_str().unwrap()).unwrap();
        assert_eq!(spki.len(), 44);
        assert_eq!(&spki[12..], pair.public_key().as_ref());
        let signature = pair.sign(b"payload");
        UnparsedPublicKey::new(&ED25519, &spki[12..]).verify(b"payload", signature.as_ref()).unwrap();
        assert_eq!(verifier["key_id"].as_str().unwrap(), sha256_hex(verifier["public_key"].as_str().unwrap()));
        assert_eq!(verifier["key_id"].as_str().unwrap().len(), 64);
    }
}
