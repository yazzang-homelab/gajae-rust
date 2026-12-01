//! 프롬프트에 붙일 이미지 올리기(`turn.image.begin|append|finish|discard`)와 올린 이미지로 프롬프트 보내기.
//!
//! 원본 호스트의 올리기 절차를 클라이언트 쪽에서 그대로 밟는다(원본 `sdk/host/prompt-image-upload.ts`, 같은 일을 하는 원본 클라이언트는
//! `sdk/acp/adapter.ts:489-530`):
//!
//! 1. `turn.image.begin {mimeType, byteLength, sha256, batchId?}` → `{id, nextSequence: 0}`
//! 2. `turn.image.append {id, sequence, data}`: 96 KiB 이하 조각의 표준 base64, `sequence`는 0부터 차례로
//! 3. `turn.image.finish {id}`: 호스트가 해시·형식·크기를 검사하고 풀어 본다
//! 4. `turn.prompt {text, stagedImages: [{id}]}`
//!
//! 올린 이미지는 올린 연결의 것이다(다른 연결의 `turn.prompt`는 쓰지 못한다). 리스는 120초이고 `batchId`가 같으면 한 업로드의 `begin`·`append`·`finish`가
//! 같은 `batchId` 업로드들의 리스를 함께 늘린다. 호스트의 `finish`는 이미지를 줄이지 않으므로 큰 그림을 줄이는 일은 호출하는 쪽이 한다.
//!
//! 한도는 호스트와 같다(원본 `utils/image-limits.ts`): 한 장 20 MiB, 조각 96 KiB, 한 프롬프트에 16장, 형식은 PNG·JPEG·WebP·GIF(움직이는 그림은 호스트가 거절).
//! 보내기 전에 알 수 있는 위반(빈 이미지, 한도 초과, 모르는 형식, 형식 불일치, 장수 초과, 잘못된 `batchId`)은 네트워크에 내보내지 않고 되돌려 준다.

use crate::{Client, SdkError};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration;

/// 조각 하나의 디코드 바이트 상한(원본 `MAX_PROMPT_IMAGE_CHUNK_BYTES`).
pub const MAX_CHUNK_BYTES: usize = 96 * 1024;
/// 한 장의 상한(원본 `MAX_IMAGE_INPUT_BYTES`).
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// 한 프롬프트에 붙일 수 있는 이미지 수(원본 `MAX_STAGED_PROMPT_IMAGES`).
pub const MAX_STAGED_IMAGES: usize = 16;
/// `batchId` 길이 상한(UTF-16 단위, 원본 `MAX_BATCH_ID_LENGTH`).
pub const MAX_BATCH_ID_LENGTH: usize = 128;
/// 호스트가 받는 이미지 형식.
pub const MIME_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// 올리기 오류.
#[derive(Debug)]
pub enum ImageError {
    /// 이미지가 비었다.
    Empty,
    /// 한 장의 상한(20 MiB)을 넘는다.
    TooLarge { bytes: usize },
    /// 호스트가 받지 않는 형식이거나, 형식을 주지 않았는데 내용으로 알아내지 못했다.
    UnsupportedMime(String),
    /// 준 형식과 내용의 앞머리로 본 형식이 다르다.
    MimeMismatch { declared: String, sniffed: String },
    /// 한 프롬프트에 붙일 수 있는 장수(16)를 넘는다.
    TooMany { count: usize },
    /// `batchId`가 비었거나 128자(UTF-16 단위)를 넘는다.
    InvalidBatchId,
    /// 호스트와 주고받다 실패했다(거절은 [`SdkError::Rejected`]).
    Host(SdkError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImageError::Empty => write!(f, "이미지가 비었습니다"),
            ImageError::TooLarge { bytes } => write!(f, "이미지 {bytes}바이트가 한 장의 상한 {MAX_IMAGE_BYTES}바이트(20 MiB)를 넘습니다"),
            ImageError::UnsupportedMime(m) => write!(f, "지원하지 않는 이미지 형식입니다: {m}"),
            ImageError::MimeMismatch { declared, sniffed } => write!(f, "이미지 형식이 맞지 않습니다: 준 값 {declared}, 내용은 {sniffed}"),
            ImageError::TooMany { count } => write!(f, "이미지 {count}장은 한 프롬프트의 상한 {MAX_STAGED_IMAGES}장을 넘습니다"),
            ImageError::InvalidBatchId => write!(f, "batchId는 비어 있지 않고 {MAX_BATCH_ID_LENGTH}자 이하여야 합니다"),
            ImageError::Host(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ImageError {}

impl From<SdkError> for ImageError {
    fn from(e: SdkError) -> Self {
        ImageError::Host(e)
    }
}

/// 호스트에 올려 둔 이미지 하나. `id`를 `turn.prompt`의 `stagedImages`에 싣는다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedImage {
    pub id: String,
    pub mime: String,
    pub byte_length: usize,
    pub sha256: String,
}

/// 내용의 앞머리로 본 이미지 형식. 호스트가 받는 네 가지만 안다.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.get(..4) == Some(b"RIFF".as_slice()) && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

fn check_batch(batch_id: Option<&str>) -> Result<(), ImageError> {
    match batch_id {
        Some(id) if id.is_empty() || id.encode_utf16().count() > MAX_BATCH_ID_LENGTH => Err(ImageError::InvalidBatchId),
        _ => Ok(()),
    }
}

/// 보내기 전에 알 수 있는 위반을 검사하고 형식을 정한다. `mime`이 없으면 내용으로 알아낸다.
fn check_image(bytes: &[u8], mime: Option<&str>) -> Result<&'static str, ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::Empty);
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge { bytes: bytes.len() });
    }
    let sniffed = sniff_mime(bytes);
    match mime {
        Some(declared) => {
            let Some(known) = MIME_TYPES.iter().copied().find(|m| *m == declared) else {
                return Err(ImageError::UnsupportedMime(declared.to_string()));
            };
            match sniffed {
                Some(s) if s != known => Err(ImageError::MimeMismatch { declared: declared.to_string(), sniffed: s.to_string() }),
                _ => Ok(known),
            }
        }
        None => sniffed.ok_or_else(|| ImageError::UnsupportedMime("내용으로 알아내지 못함".into())),
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn bad_reply(what: &str) -> ImageError {
    ImageError::Host(SdkError::Protocol(what.to_string()))
}

impl Client {
    /// 이미지 한 장을 올리고 호스트가 정한 id를 돌려준다. `mime`이 없으면 내용으로 정한다. 올린 것은 이 연결의 것이다.
    ///
    /// `begin` 이후 어느 단계가 실패하면 올리던 것을 버리게 한다(`turn.image.discard`, 실패해도 호스트가 리스 120초 뒤에 스스로 버린다).
    /// `timeout`은 요청 하나(`begin`, 조각 하나, `finish`)의 응답 제한이다.
    pub fn upload_image(&mut self, bytes: &[u8], mime: Option<&str>, batch_id: Option<&str>, timeout: Duration) -> Result<StagedImage, ImageError> {
        check_batch(batch_id)?;
        let mime = check_image(bytes, mime)?;
        let sha256 = hex_sha256(bytes);
        let mut begin = json!({"mimeType": mime, "byteLength": bytes.len(), "sha256": sha256});
        if let (Some(obj), Some(batch)) = (begin.as_object_mut(), batch_id) {
            obj.insert("batchId".into(), json!(batch));
        }
        let begun = self.control("turn.image.begin", begin, None, timeout)?;
        let Some(id) = begun.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string) else {
            return Err(bad_reply("turn.image.begin의 답에 id가 없습니다"));
        };
        match self.send_chunks(&id, bytes, &sha256, timeout) {
            Ok(()) => Ok(StagedImage { id, mime: mime.to_string(), byte_length: bytes.len(), sha256 }),
            Err(e) => {
                // 연결이 이미 죽었으면 이 요청도 실패한다. 버리지 못해도 리스가 지나면 호스트가 버린다.
                let _ = self.discard_image(&id, timeout);
                Err(e)
            }
        }
    }

    fn send_chunks(&mut self, id: &str, bytes: &[u8], sha256: &str, timeout: Duration) -> Result<(), ImageError> {
        for (sequence, chunk) in bytes.chunks(MAX_CHUNK_BYTES).enumerate() {
            let reply = self.control("turn.image.append", json!({"id": id, "sequence": sequence, "data": STANDARD.encode(chunk)}), None, timeout)?;
            if reply.get("nextSequence").and_then(Value::as_u64) != Some(sequence as u64 + 1) {
                return Err(bad_reply("turn.image.append의 nextSequence가 맞지 않습니다"));
            }
        }
        let done = self.control("turn.image.finish", json!({"id": id}), None, timeout)?;
        if done.get("byteLength").and_then(Value::as_u64) != Some(bytes.len() as u64) || done.get("sha256").and_then(Value::as_str) != Some(sha256) {
            return Err(bad_reply("turn.image.finish의 답이 올린 내용과 맞지 않습니다"));
        }
        Ok(())
    }

    /// 올려 둔 이미지를 버린다. 없어졌거나 이 연결의 것이 아니면 호스트가 `resource_gone`으로 거절한다.
    pub fn discard_image(&mut self, id: &str, timeout: Duration) -> Result<(), SdkError> {
        self.control("turn.image.discard", json!({"id": id}), None, timeout).map(|_| ())
    }

    /// 이미지 여러 장을 차례로 올린다. 장수가 16을 넘으면 아무것도 올리지 않는다. `batch_id`가 없으면 새로 만든다
    /// (같은 `batchId`의 업로드는 리스를 함께 늘리므로, 앞서 올린 것이 뒤의 것을 올리는 동안 만료되지 않는다).
    /// 하나라도 실패하면 앞서 올린 것을 모두 버리게 한다.
    pub fn upload_images(&mut self, images: &[&[u8]], batch_id: Option<&str>, timeout: Duration) -> Result<Vec<StagedImage>, ImageError> {
        if images.len() > MAX_STAGED_IMAGES {
            return Err(ImageError::TooMany { count: images.len() });
        }
        check_batch(batch_id)?;
        // 한 장도 올리기 전에 모두 검사한다.
        for image in images {
            check_image(image, None)?;
        }
        let batch = batch_id.map_or_else(fresh_batch_id, str::to_string);
        let mut staged: Vec<StagedImage> = Vec::new();
        for image in images {
            match self.upload_image(image, None, Some(&batch), timeout) {
                Ok(one) => staged.push(one),
                Err(e) => {
                    for done in &staged {
                        let _ = self.discard_image(&done.id, timeout);
                    }
                    return Err(e);
                }
            }
        }
        Ok(staged)
    }

    /// 올려 둔 이미지로 프롬프트를 보낸다(`turn.prompt {text, stagedImages, clientRef?}`). 호스트가 이미지를 한 번에 가져가므로 같은 업로드는 다시 쓸 수 없다.
    pub fn prompt_staged(&mut self, text: &str, images: &[StagedImage], client_ref: Option<&str>, timeout: Duration) -> Result<Value, SdkError> {
        let staged: Vec<Value> = images.iter().map(|i| json!({"id": i.id})).collect();
        let mut input = json!({"text": text, "stagedImages": staged});
        if let (Some(obj), Some(r)) = (input.as_object_mut(), client_ref) {
            obj.insert("clientRef".into(), json!(r));
        }
        self.control("turn.prompt", input, None, timeout)
    }
}

fn fresh_batch_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("sdk-{}-{nanos}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Respond, scripted_host};
    use serde_json::Value;

    const T: Duration = Duration::from_secs(5);

    /// 앞머리만 PNG인 바이트(올리기 절차 시험에는 내용이 유효할 필요가 없다).
    fn fake_png(len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend((0..len.saturating_sub(8)).map(|i| (i % 251) as u8));
        bytes
    }

    fn ok(frame: &Value, result: Value) -> Value {
        json!({"type":"control_response","id":frame["id"],"ok":true,"result":result})
    }

    fn rejected(frame: &Value, code: &str, message: &str) -> Value {
        json!({"type":"control_response","id":frame["id"],"ok":false,"error":{"code":code,"message":message}})
    }

    /// 원본 호스트처럼 답하되 `finish`는 올린 내용과 맞지 않는 값을 돌려주는 가짜 호스트. `refuse`와 같은 연산은 `invalid_input`으로 거절한다.
    fn host(refuse: Option<&'static str>) -> Respond {
        let (mut begun, mut received): (usize, usize) = (0, 0);
        Box::new(move |f| {
            if f["type"] != "control_request" {
                return Some(vec![]);
            }
            let op = f["operation"].as_str().unwrap_or_default();
            if refuse == Some(op) {
                return Some(vec![rejected(f, "invalid_input", "거절")]);
            }
            Some(vec![match op {
                "turn.image.begin" => {
                    begun += 1;
                    ok(f, json!({"id": format!("img-{begun}"), "nextSequence": 0}))
                }
                "turn.image.append" => {
                    received += 1;
                    ok(f, json!({"id": f["input"]["id"], "nextSequence": f["input"]["sequence"].as_u64().unwrap() + 1, "receivedBytes": received}))
                }
                "turn.image.finish" => ok(f, json!({"id": f["input"]["id"], "byteLength": 0, "sha256": "", "mimeType": "image/png"})),
                "turn.image.discard" => ok(f, json!({"discarded": true})),
                _ => ok(f, json!({"accepted": true})),
            }])
        })
    }

    /// `finish` 답에 올린 내용의 길이와 해시를 되돌려 주는 가짜 호스트(정상 호스트). 마지막으로 받은 begin의 값을 기억한다.
    /// `refuse_begin_at`이면 그 번째(0부터) begin을 `busy`로 거절한다.
    fn honest_host(refuse_begin_at: Option<usize>) -> Respond {
        let mut declared = (0u64, String::new());
        let mut next = 0;
        Box::new(move |f| {
            if f["type"] != "control_request" {
                return Some(vec![]);
            }
            Some(vec![match f["operation"].as_str().unwrap_or_default() {
                "turn.image.begin" => {
                    next += 1;
                    if refuse_begin_at == Some(next - 1) {
                        rejected(f, "busy", "Too many concurrent image uploads.")
                    } else {
                        declared = (f["input"]["byteLength"].as_u64().unwrap(), f["input"]["sha256"].as_str().unwrap().to_string());
                        ok(f, json!({"id": format!("img-{next}"), "nextSequence": 0}))
                    }
                }
                "turn.image.append" => ok(f, json!({"id": f["input"]["id"], "nextSequence": f["input"]["sequence"].as_u64().unwrap() + 1})),
                "turn.image.finish" => ok(f, json!({"id": f["input"]["id"], "byteLength": declared.0, "sha256": declared.1, "mimeType": "image/png"})),
                _ => ok(f, json!({"discarded": true, "accepted": true})),
            }])
        })
    }

    fn operations(frames: &[Value]) -> Vec<String> {
        frames.iter().filter(|f| f["type"] == "control_request").map(|f| f["operation"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn 이미지를_begin_append_finish_순서로_조각내어_올린다() {
        let (ep, hostd) = scripted_host("t", honest_host(None));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let bytes = fake_png(MAX_CHUNK_BYTES * 2 + 5);
        let staged = c.upload_image(&bytes, None, Some("b1"), T).unwrap();
        assert_eq!((staged.id.as_str(), staged.mime.as_str(), staged.byte_length), ("img-1", "image/png", bytes.len()));
        assert_eq!(staged.sha256, hex_sha256(&bytes));
        c.close();
        let got = hostd.join().unwrap();
        assert_eq!(operations(&got), ["turn.image.begin", "turn.image.append", "turn.image.append", "turn.image.append", "turn.image.finish"]);
        let begin = &got[1]["input"];
        assert_eq!(*begin, json!({"mimeType":"image/png","byteLength":bytes.len(),"sha256":staged.sha256,"batchId":"b1"}));
        let mut joined = Vec::new();
        for (n, frame) in got[2..5].iter().enumerate() {
            assert_eq!((frame["input"]["id"].as_str(), frame["input"]["sequence"].as_u64()), (Some("img-1"), Some(n as u64)));
            let chunk = STANDARD.decode(frame["input"]["data"].as_str().unwrap()).unwrap();
            assert!(chunk.len() <= MAX_CHUNK_BYTES, "조각은 96 KiB 이하");
            joined.extend(chunk);
        }
        assert_eq!(joined, bytes, "조각을 이으면 원본이어야 한다");
        assert_eq!(got[5]["input"], json!({"id":"img-1"}));
    }

    #[test]
    fn 조각_경계는_96kib_딱_맞으면_하나_1바이트_넘으면_둘이다() {
        for (len, chunks) in [(MAX_CHUNK_BYTES - 1, 1), (MAX_CHUNK_BYTES, 1), (MAX_CHUNK_BYTES + 1, 2), (MAX_CHUNK_BYTES * 2, 2)] {
            let (ep, hostd) = scripted_host("t", honest_host(None));
            let mut c = Client::connect(&ep, &[], T).unwrap();
            c.upload_image(&fake_png(len), Some("image/png"), None, T).unwrap();
            c.close();
            let got = hostd.join().unwrap();
            assert_eq!(operations(&got).iter().filter(|o| *o == "turn.image.append").count(), chunks, "{len}바이트");
            assert!(got.iter().all(|f| f["input"].get("batchId").is_none()), "batchId를 안 줬으면 보내지 않는다");
        }
    }

    #[test]
    fn 형식은_내용으로_알아내고_네_가지만_안다() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\nxx"), Some("image/png"));
        assert_eq!(sniff_mime(b"\xff\xd8\xff\xe0xx"), Some("image/jpeg"));
        assert_eq!(sniff_mime(b"GIF87a.."), Some("image/gif"));
        assert_eq!(sniff_mime(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_mime(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_mime(b"RIFF\x00\x00\x00\x00WAVEfmt "), None);
        assert_eq!(sniff_mime(b"BM......"), None);
        assert_eq!(sniff_mime(b""), None);
    }

    #[test]
    fn 보내기_전에_알_수_있는_위반은_네트워크에_내보내지_않는다() {
        let (ep, hostd) = scripted_host("t", honest_host(None));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let png = fake_png(100);
        assert!(matches!(c.upload_image(&[], Some("image/png"), None, T), Err(ImageError::Empty)));
        assert!(matches!(c.upload_image(&vec![0u8; MAX_IMAGE_BYTES + 1], Some("image/png"), None, T), Err(ImageError::TooLarge { bytes }) if bytes == MAX_IMAGE_BYTES + 1));
        assert!(matches!(c.upload_image(&png, Some("image/bmp"), None, T), Err(ImageError::UnsupportedMime(m)) if m == "image/bmp"));
        assert!(matches!(c.upload_image(b"nothing", None, None, T), Err(ImageError::UnsupportedMime(_))), "내용으로 알아내지 못하면 거부");
        assert!(matches!(c.upload_image(&png, Some("image/jpeg"), None, T), Err(ImageError::MimeMismatch { declared, sniffed }) if declared == "image/jpeg" && sniffed == "image/png"));
        assert!(matches!(c.upload_image(&png, None, Some(""), T), Err(ImageError::InvalidBatchId)));
        assert!(matches!(c.upload_image(&png, None, Some(&"a".repeat(129)), T), Err(ImageError::InvalidBatchId)));
        // 128자는 된다. UTF-16 단위로 센다: 이모지(2단위) 65개는 130단위라 거부.
        assert!(c.upload_image(&png, None, Some(&"a".repeat(128)), T).is_ok());
        assert!(matches!(c.upload_image(&png, None, Some(&"😀".repeat(65)), T), Err(ImageError::InvalidBatchId)));
        let one: &[u8] = &png;
        assert!(matches!(c.upload_images(&vec![one; MAX_STAGED_IMAGES + 1], None, T), Err(ImageError::TooMany { count: 17 })));
        assert!(matches!(c.upload_images(&[one, b"bad"], None, T), Err(ImageError::UnsupportedMime(_))), "뒤의 한 장이 틀려도 하나도 올리지 않는다");
        c.close();
        let got = hostd.join().unwrap();
        assert_eq!(operations(&got), ["turn.image.begin", "turn.image.append", "turn.image.finish"], "128자 batchId 업로드 하나만 나갔다: {got:?}");
    }

    #[test]
    fn 올리다_실패하면_올리던_것을_버리게_한다() {
        let (ep, hostd) = scripted_host("t", host(Some("turn.image.finish")));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let err = c.upload_image(&fake_png(MAX_CHUNK_BYTES + 10), None, None, T).unwrap_err();
        assert!(matches!(&err, ImageError::Host(SdkError::Rejected { code, message }) if code == "invalid_input" && message == "거절"), "{err:?}");
        c.close();
        let got = hostd.join().unwrap();
        assert_eq!(operations(&got), ["turn.image.begin", "turn.image.append", "turn.image.append", "turn.image.finish", "turn.image.discard"]);
        assert_eq!(got.last().unwrap()["input"], json!({"id":"img-1"}));
    }

    #[test]
    fn begin이_거절되면_버릴_것이_없다() {
        let (ep, hostd) = scripted_host("t", host(Some("turn.image.begin")));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        assert!(matches!(c.upload_image(&fake_png(50), None, None, T), Err(ImageError::Host(SdkError::Rejected { .. }))));
        c.close();
        assert_eq!(operations(&hostd.join().unwrap()), ["turn.image.begin"]);
    }

    #[test]
    fn 호스트_답이_올린_내용과_맞지_않으면_프로토콜_오류로_알리고_버린다() {
        // host(): finish가 길이 0·빈 해시를 돌려준다.
        let (ep, hostd) = scripted_host("t", host(None));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let err = c.upload_image(&fake_png(50), None, None, T).unwrap_err();
        assert!(matches!(&err, ImageError::Host(SdkError::Protocol(m)) if m.contains("finish")), "{err:?}");
        c.close();
        assert_eq!(operations(&hostd.join().unwrap()).last().map(String::as_str), Some("turn.image.discard"));
        // append가 nextSequence를 엉뚱하게 돌려준다.
        let wrong: Respond = Box::new(|f| {
            Some(vec![match f["operation"].as_str() {
                Some("turn.image.begin") => ok(f, json!({"id":"x","nextSequence":0})),
                Some("turn.image.append") => ok(f, json!({"id":"x","nextSequence":9})),
                Some(_) => ok(f, json!({})),
                None => return Some(vec![]),
            }])
        });
        let (ep, _h) = scripted_host("t", wrong);
        let mut c = Client::connect(&ep, &[], T).unwrap();
        assert!(matches!(c.upload_image(&fake_png(50), None, None, T), Err(ImageError::Host(SdkError::Protocol(m))) if m.contains("nextSequence")));
        // begin 답에 id가 없다.
        let no_id: Respond = Box::new(|f| Some(if f["operation"] == "turn.image.begin" { vec![ok(f, json!({}))] } else { vec![] }));
        let (ep, _h) = scripted_host("t", no_id);
        let mut c = Client::connect(&ep, &[], T).unwrap();
        assert!(matches!(c.upload_image(&fake_png(50), None, None, T), Err(ImageError::Host(SdkError::Protocol(_)))));
    }

    #[test]
    fn 여러_장은_같은_batch_id로_올리고_하나라도_실패하면_앞의_것을_모두_버린다() {
        let (ep, hostd) = scripted_host("t", honest_host(None));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let (a, b) = (fake_png(60), fake_png(70));
        let staged = c.upload_images(&[a.as_slice(), b.as_slice()], None, T).unwrap();
        assert_eq!(staged.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["img-1", "img-2"]);
        c.close();
        let got = hostd.join().unwrap();
        let batches: Vec<&str> = got.iter().filter(|f| f["operation"] == "turn.image.begin").map(|f| f["input"]["batchId"].as_str().unwrap()).collect();
        assert_eq!(batches.len(), 2);
        assert!(batches[0] == batches[1] && batches[0].starts_with("sdk-"), "한 배치로 묶여야 한다: {batches:?}");

        // 둘째 장의 begin이 거절된다: 첫 장이 버려져야 한다.
        let (ep, hostd) = scripted_host("t", honest_host(Some(1)));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let err = c.upload_images(&[a.as_slice(), b.as_slice()], Some("mine"), T).unwrap_err();
        assert!(matches!(&err, ImageError::Host(SdkError::Rejected { code, .. }) if code == "busy"), "{err:?}");
        c.close();
        let got = hostd.join().unwrap();
        assert_eq!(operations(&got), ["turn.image.begin", "turn.image.append", "turn.image.finish", "turn.image.begin", "turn.image.discard"]);
        assert_eq!(got.last().unwrap()["input"], json!({"id":"img-1"}), "올려 둔 첫 장을 버린다");
        assert_eq!(got[1]["input"]["batchId"], "mine", "준 batchId를 그대로 쓴다");
    }

    #[test]
    fn 올린_이미지로_프롬프트를_보낸다() {
        let (ep, hostd) = scripted_host("t", honest_host(None));
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let images = vec![
            StagedImage { id: "i1".into(), mime: "image/png".into(), byte_length: 1, sha256: "a".repeat(64) },
            StagedImage { id: "i2".into(), mime: "image/png".into(), byte_length: 1, sha256: "b".repeat(64) },
        ];
        let result = c.prompt_staged("이 그림들 봐", &images, Some("ref-1"), T).unwrap();
        assert_eq!(result["accepted"], json!(true));
        c.prompt_staged("글만", &[], None, T).unwrap();
        c.close();
        let got = hostd.join().unwrap();
        assert_eq!(got[1]["operation"], "turn.prompt");
        assert_eq!(got[1]["input"], json!({"text":"이 그림들 봐","stagedImages":[{"id":"i1"},{"id":"i2"}],"clientRef":"ref-1"}));
        assert_eq!(got[2]["input"], json!({"text":"글만","stagedImages":[]}), "clientRef를 안 주면 칸을 보내지 않는다");
    }

    #[test]
    fn 이미지_discard는_호스트의_거절을_그대로_돌려준다() {
        let responder: Respond = Box::new(|f| Some(if f["type"] == "control_request" { vec![rejected(f, "resource_gone", "Image upload is unavailable.")] } else { vec![] }));
        let (ep, _h) = scripted_host("t", responder);
        let mut c = Client::connect(&ep, &[], T).unwrap();
        let err = c.discard_image("gone", T).unwrap_err();
        assert_eq!(err.code(), Some("resource_gone"));
        assert!(ImageError::Host(err).to_string().contains("resource_gone"));
    }
}
