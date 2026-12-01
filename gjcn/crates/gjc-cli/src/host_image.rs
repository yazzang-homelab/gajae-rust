//! 세션 호스트의 이미지 업로드 저장소(`turn.image.begin|append|finish|discard`)와 `stagedImages` 교환.
//!
//! 원본 `sdk/host/prompt-image-upload.ts`의 `PromptImageUploadStore`를 같은 수치·같은 오류 코드·같은 문구로 옮겼다.
//! 업로드는 연결이 소유하고(다른 연결은 쓸 수 없다), 리스는 120초다(`begin`·`append`·`finish`가 같은 `batchId`의 리스를 함께 늘린다).
//!
//! 원본과 다른 점
//! - 만료 타이머가 없다. 리스가 지난 업로드는 다음에 저장소를 건드릴 때(`begin`의 청소, 조회) 버린다.
//! - 호스트 프로세스당 저장소 하나이므로 원본의 프로세스 전체·세션별 예산(`WeakMap`)은 한 저장소의 같은 수치(256 MiB·64 MiB)로 둔다.
//!   `finish`는 동기로 끝나서 원본의 동시 `finish` 한 칸과 비동기 중 임시 예약은 없다.
//! - 연결이 열려 있는지는 프레임이 그 연결에서 왔다는 것으로 갈음한다(원본 `isConnectionOpen`). 닫힌 연결의 업로드는 `disconnect`가 버린다.
//! - 풀어 보기는 `image` 크레이트다(원본은 `Bun.Image`). 한 장을 끝까지 풀어 헤더의 가로·세로와 맞는지 본다.
//! - 호스트의 `turn.image.finish`는 원본에서도 `autoResize` 없이 부르므로 크기를 줄이지 않는다. 여기서도 줄이지 않는다.
//! - 직접 이미지(`images`)는 원본처럼 풀어 보거나 줄이지 않고 글 블록 뒤에 그대로 붙인다(`normalizePromptImages`).

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{ImageFormat, ImageReader, Limits};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Cursor;
use std::time::{Duration, Instant};

/// 조각 하나의 디코드 바이트 상한(원본 `MAX_PROMPT_IMAGE_CHUNK_BYTES`).
pub const MAX_CHUNK_BYTES: usize = 96 * 1024;
/// 한 프롬프트에 붙일 수 있는 업로드 수이자 동시에 열 수 있는 업로드 수(원본 `MAX_STAGED_PROMPT_IMAGES`).
pub const MAX_STAGED_IMAGES: usize = 16;
/// 한 장의 상한(원본 `MAX_IMAGE_INPUT_BYTES`).
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIMENSION: u32 = 20_000;
const MAX_PIXELS: u64 = 40_000_000;
const MIN_RETAINED_BYTES: usize = 4 * 1024;
const MAX_ACCEPTED_BYTES: usize = 64 * 1024 * 1024;
const MAX_PROCESS_BYTES: usize = 256 * 1024 * 1024;
const LEASE: Duration = Duration::from_millis(120_000);
const MAX_BATCH_ID_LENGTH: usize = 128;
const MIME_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// 풀 때 메모리 한도(4천만 화소를 풀 수 있는 크기).
const DECODE_LIMIT_BYTES: u64 = 512 * 1024 * 1024;

/// 제어 오류(코드, 문구). 원본 `TypedControlError`.
pub type ImageError = (&'static str, String);

fn err<T>(code: &'static str, message: &str) -> Result<T, ImageError> {
    Err((code, message.to_string()))
}

fn invalid<T>(message: &str) -> Result<T, ImageError> {
    err("invalid_input", message)
}

fn busy<T>(message: &str) -> Result<T, ImageError> {
    err("busy", message)
}

struct Upload {
    owner: String,
    batch_id: Option<String>,
    mime: String,
    byte_length: usize,
    sha256: String,
    data: Vec<u8>,
    reserved: usize,
    sequence: u64,
    finished: bool,
    expires: Instant,
}

/// 교환해 받은 이미지가 예산에서 잡고 있는 몫. 프롬프트가 끝나면 `release`로 돌려준다(원본 `release`).
#[derive(Debug, PartialEq, Eq)]
pub struct Hold {
    source: usize,
    held: usize,
}

/// 교환한 이미지 블록(base64 데이터, MIME)과 그 예산 몫.
#[derive(Debug)]
pub struct Redeemed {
    pub images: Vec<(String, String)>,
    pub hold: Hold,
}

#[derive(Default)]
pub struct ImageStore {
    uploads: HashMap<String, Upload>,
    upload_bytes: usize,
    accepted_bytes: usize,
    process_bytes: usize,
}

/// 원본 `object()`: 객체이고 허용한 칸만 있어야 한다.
fn object<'a>(value: &'a Value, fields: &[&str]) -> Result<&'a Map<String, Value>, ImageError> {
    let Some(input) = value.as_object() else { return invalid("Image input must be an object.") };
    if input.keys().any(|key| !fields.contains(&key.as_str())) {
        return invalid("Unknown image input field.");
    }
    Ok(input)
}

/// JS `Number.isSafeInteger`.
fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let n = value?.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).then_some(n as i64)
}

/// 원본 `CANONICAL_BASE64`와 재인코딩 비교를 합친 검사. 정규형(패딩 포함, 남는 비트 0)만 받는다.
fn decode_canonical(data: &str) -> Option<Vec<u8>> {
    let bytes = STANDARD.decode(data).ok()?;
    (STANDARD.encode(&bytes) == data).then_some(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl ImageStore {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.uploads.len()
    }

    /// 원본 `begin`.
    pub fn begin(&mut self, owner: &str, value: &Value) -> Result<Value, ImageError> {
        let input = object(value, &["mimeType", "byteLength", "sha256", "batchId"])?;
        let Some(mime) = input.get("mimeType").and_then(Value::as_str).filter(|m| MIME_TYPES.contains(m)) else {
            return invalid("Unsupported image MIME type.");
        };
        let byte_length = match safe_integer(input.get("byteLength")) {
            Some(n) if n > 0 && n as u64 <= MAX_IMAGE_BYTES as u64 => n as usize,
            _ => return invalid("Image byteLength exceeds the 20 MiB limit."),
        };
        let Some(sha256) = input.get("sha256").and_then(Value::as_str).filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) else {
            return invalid("Invalid image SHA-256 digest.");
        };
        let batch_id = match input.get("batchId") {
            None => None,
            Some(Value::String(id)) if !id.is_empty() && id.encode_utf16().count() <= MAX_BATCH_ID_LENGTH => Some(id.clone()),
            Some(_) => return invalid("Image batchId must be a nonempty string of at most 128 characters."),
        };
        let now = Instant::now();
        self.sweep(now);
        if self.uploads.len() >= MAX_STAGED_IMAGES {
            return busy("Too many concurrent image uploads.");
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.uploads.insert(
            id.clone(),
            Upload {
                owner: owner.to_string(),
                batch_id,
                mime: mime.to_string(),
                byte_length,
                sha256: sha256.to_string(),
                data: Vec::new(),
                reserved: 0,
                sequence: 0,
                finished: false,
                expires: now + LEASE,
            },
        );
        self.renew_batch(owner, &id)?;
        Ok(json!({"id": id, "nextSequence": 0}))
    }

    /// 원본 `append`.
    pub fn append(&mut self, owner: &str, value: &Value) -> Result<Value, ImageError> {
        let input = object(value, &["id", "sequence", "data"])?;
        let id = self.owned(owner, input.get("id"))?;
        const FRAME: &str = "Image chunk must be canonical base64 within the frame limit.";
        let Some(data) = input.get("data").and_then(Value::as_str).filter(|d| d.len() <= MAX_CHUNK_BYTES * 4 / 3) else {
            return invalid(FRAME);
        };
        let reservation = data.len() + data.len().div_ceil(4) * 3;
        if self.process_bytes + reservation > MAX_PROCESS_BYTES {
            return busy("Image chunk decoding capacity exceeded.");
        }
        let upload = &self.uploads[&id];
        if upload.finished {
            return invalid("Image upload is already finishing or finished.");
        }
        if safe_integer(input.get("sequence")) != Some(upload.sequence as i64) {
            return invalid("Image chunk sequence is out of order.");
        }
        if data.is_empty() {
            return invalid(FRAME);
        }
        let bytes = match decode_canonical(data) {
            Some(bytes) if !bytes.is_empty() && bytes.len() <= MAX_CHUNK_BYTES => bytes,
            _ => return invalid(FRAME),
        };
        if upload.data.len() + bytes.len() > upload.byte_length {
            return invalid("Image upload exceeds its declared size.");
        }
        let next_length = upload.data.len() + bytes.len();
        let allocation_limit = upload.byte_length.max(MIN_RETAINED_BYTES);
        let required = (next_length.div_ceil(MAX_CHUNK_BYTES) * MAX_CHUNK_BYTES).min(allocation_limit);
        let added = required - upload.reserved;
        if self.upload_bytes + added > MAX_SOURCE_BYTES || self.process_bytes + added > MAX_PROCESS_BYTES {
            return busy("Image staging capacity exceeded.");
        }
        self.upload_bytes += added;
        self.process_bytes += added;
        let upload = self.uploads.get_mut(&id).expect("owned가 확인한 업로드");
        upload.data.extend_from_slice(&bytes);
        upload.reserved = required;
        upload.sequence += 1;
        let (sequence, received) = (upload.sequence, upload.data.len());
        self.renew_batch(owner, &id)?;
        Ok(json!({"id": id, "nextSequence": sequence, "receivedBytes": received}))
    }

    /// 원본 `finish`(`autoResize` 없이): sha256, 구조·크기, 움직이는 그림, 풀어 보기를 차례로 검사한다.
    pub fn finish(&mut self, owner: &str, value: &Value) -> Result<Value, ImageError> {
        let input = object(value, &["id"])?;
        let id = self.owned(owner, input.get("id"))?;
        let upload = &self.uploads[&id];
        if upload.finished {
            return invalid("Image upload is already finishing or finished.");
        }
        if upload.data.len() != upload.byte_length {
            return invalid("Image upload is incomplete.");
        }
        if self.process_bytes + upload.data.len() > MAX_PROCESS_BYTES {
            return busy("Image finalization capacity exceeded.");
        }
        if sha256_hex(&upload.data) != upload.sha256 {
            return invalid("Image SHA-256 digest mismatch.");
        }
        let meta = parse_metadata(&upload.data);
        let (width, height) = match &meta {
            Some(m) if m.mime == upload.mime => match (m.width, m.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 && w <= MAX_DIMENSION && h <= MAX_DIMENSION && u64::from(w) * u64::from(h) <= MAX_PIXELS => (w, h),
                _ => return invalid("Image MIME type, structure or dimensions are invalid."),
            },
            _ => return invalid("Image MIME type, structure or dimensions are invalid."),
        };
        if is_animated(&upload.data, &upload.mime) != Some(false) {
            return invalid("Animated or malformed images are not supported.");
        }
        let decoded_bytes = width as usize * height as usize * 4;
        if self.process_bytes + decoded_bytes > MAX_PROCESS_BYTES {
            return busy("Image decoding capacity exceeded.");
        }
        match decoded_size(&upload.data, &upload.mime) {
            Some(size) if size == (width, height) => {}
            Some(_) => return invalid("Image dimensions do not match decoded data."),
            None => return invalid("Image cannot be decoded."),
        }
        let upload = self.uploads.get_mut(&id).expect("owned가 확인한 업로드");
        upload.finished = true;
        let result = json!({"id": id, "byteLength": upload.data.len(), "sha256": upload.sha256, "mimeType": upload.mime});
        self.renew_batch(owner, &id)?;
        Ok(result)
    }

    /// 원본 `discard`.
    pub fn discard(&mut self, owner: &str, value: &Value) -> Result<Value, ImageError> {
        let input = object(value, &["id"])?;
        let id = self.owned(owner, input.get("id"))?;
        self.remove(&id);
        Ok(json!({"discarded": true}))
    }

    /// 원본 `redeem`: 끝난 업로드를 한꺼번에 이미지로 바꾸고 업로드를 없앤다. 틀리면 아무것도 없애지 않는다.
    pub fn redeem(&mut self, owner: &str, value: &Value) -> Result<Redeemed, ImageError> {
        let items = match value.as_array() {
            Some(items) if !items.is_empty() && items.len() <= MAX_STAGED_IMAGES => items,
            _ => return invalid(&format!("stagedImages must contain 1–{MAX_STAGED_IMAGES} image IDs.")),
        };
        let mut ids: Vec<String> = Vec::new();
        let (mut bytes, mut source_bytes) = (0usize, 0usize);
        for descriptor in items {
            let input = object(descriptor, &["id"])?;
            let id = match input.get("id").and_then(Value::as_str) {
                Some(id) if !id.is_empty() && !ids.iter().any(|seen| seen == id) => id.to_string(),
                _ => return invalid("stagedImages contains an invalid or duplicate ID."),
            };
            self.expire(&id, Instant::now());
            let unavailable = || err("image_upload_unavailable", "Image upload is unavailable or already consumed.");
            let Some(entry) = self.uploads.get(&id).filter(|e| e.owner == owner) else { return unavailable() };
            if !entry.finished {
                return invalid("Image upload is not finished.");
            }
            bytes += entry.data.len();
            // 줄이지 않으므로 원본 `sourceByteLength`는 선언한 길이와 같다.
            source_bytes += entry.byte_length;
            ids.push(id);
        }
        let encoded: usize = ids.iter().map(|id| self.uploads[id].data.len().div_ceil(3) * 4).sum();
        if bytes > MAX_SOURCE_BYTES || self.accepted_bytes + source_bytes > MAX_ACCEPTED_BYTES || self.process_bytes + bytes + encoded > MAX_PROCESS_BYTES {
            return busy("Accepted image capacity exceeded.");
        }
        self.accepted_bytes += source_bytes;
        self.process_bytes += bytes + encoded;
        let images = ids.iter().map(|id| (STANDARD.encode(&self.uploads[id].data), self.uploads[id].mime.clone())).collect();
        for id in &ids {
            self.remove(id);
        }
        Ok(Redeemed { images, hold: Hold { source: source_bytes, held: bytes + encoded } })
    }

    /// 받아들인 이미지가 쥔 예산을 돌려준다.
    pub fn release(&mut self, hold: Hold) {
        self.accepted_bytes = self.accepted_bytes.saturating_sub(hold.source);
        self.process_bytes = self.process_bytes.saturating_sub(hold.held);
    }

    /// 연결이 닫혔다: 그 연결의 업로드를 모두 버린다.
    pub fn disconnect(&mut self, owner: &str) {
        let ids: Vec<String> = self.uploads.iter().filter(|(_, u)| u.owner == owner).map(|(id, _)| id.clone()).collect();
        for id in ids {
            self.remove(&id);
        }
    }

    /// 원본 `#owned`.
    fn owned(&mut self, owner: &str, id: Option<&Value>) -> Result<String, ImageError> {
        let Some(id) = id.and_then(Value::as_str).filter(|id| !id.is_empty()) else { return invalid("Image upload ID is required.") };
        self.expire(id, Instant::now());
        match self.uploads.get(id) {
            Some(upload) if upload.owner == owner => Ok(id.to_string()),
            _ => err("resource_gone", "Image upload is unavailable."),
        }
    }

    fn expire(&mut self, id: &str, now: Instant) -> bool {
        if self.uploads.get(id).is_none_or(|u| now < u.expires) {
            return false;
        }
        self.remove(id);
        true
    }

    fn sweep(&mut self, now: Instant) {
        let ids: Vec<String> = self.uploads.keys().cloned().collect();
        for id in ids {
            self.expire(&id, now);
        }
    }

    /// 원본 `#renewBatch`: 같은 연결·같은 `batchId`의 업로드가 리스를 함께 늘린다. `batchId`가 없으면 그 업로드만.
    fn renew_batch(&mut self, owner: &str, id: &str) -> Result<(), ImageError> {
        let now = Instant::now();
        if !self.uploads.contains_key(id) || self.expire(id, now) {
            return err("resource_gone", "Image upload expired.");
        }
        let batch = self.uploads[id].batch_id.clone();
        let Some(batch) = batch else {
            self.uploads.get_mut(id).expect("방금 확인").expires = now + LEASE;
            return Ok(());
        };
        let members: Vec<String> = self.uploads.iter().filter(|(_, u)| u.owner == owner && u.batch_id.as_deref() == Some(batch.as_str())).map(|(id, _)| id.clone()).collect();
        for member in members {
            if !self.expire(&member, now)
                && let Some(upload) = self.uploads.get_mut(&member)
            {
                upload.expires = now + LEASE;
            }
        }
        Ok(())
    }

    fn remove(&mut self, id: &str) {
        if let Some(upload) = self.uploads.remove(id) {
            self.upload_bytes = self.upload_bytes.saturating_sub(upload.reserved);
            self.process_bytes = self.process_bytes.saturating_sub(upload.reserved);
        }
    }
}

/// 원본 `parseImageMetadata`의 결과.
#[derive(Debug, PartialEq, Eq)]
struct Meta {
    mime: &'static str,
    width: Option<u32>,
    height: Option<u32>,
}

fn only(mime: &'static str) -> Option<Meta> {
    Some(Meta { mime, width: None, height: None })
}

fn sized(mime: &'static str, width: u32, height: u32) -> Option<Meta> {
    Some(Meta { mime, width: Some(width), height: Some(height) })
}

fn be16(b: &[u8], at: usize) -> u32 {
    u32::from(u16::from_be_bytes([b[at], b[at + 1]]))
}

fn le16(b: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// 원본 `parseImageMetadata`(`utils/src/mime.ts`)를 그대로 옮긴 헤더 읽기.
fn parse_metadata(b: &[u8]) -> Option<Meta> {
    if b.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        if b.len() < 16 || &b[12..16] != b"IHDR" || b.len() < 26 {
            return only("image/png");
        }
        return sized("image/png", u32::from_be_bytes([b[16], b[17], b[18], b[19]]), u32::from_be_bytes([b[20], b[21], b[22], b[23]]));
    }
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        return parse_jpeg(b);
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        if b.len() < 10 {
            return only("image/gif");
        }
        return sized("image/gif", le16(b, 6), le16(b, 8));
    }
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        if b.len() < 30 {
            return only("image/webp");
        }
        if &b[12..16] == b"VP8X" {
            let w = u32::from(b[24]) | u32::from(b[25]) << 8 | u32::from(b[26]) << 16;
            let h = u32::from(b[27]) | u32::from(b[28]) << 8 | u32::from(b[29]) << 16;
            return sized("image/webp", w + 1, h + 1);
        }
        if &b[12..16] == b"VP8L" {
            let bits = le32(b, 21);
            return sized("image/webp", (bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1);
        }
        if &b[12..16] == b"VP8 " {
            return sized("image/webp", le16(b, 26) & 0x3fff, le16(b, 28) & 0x3fff);
        }
        return only("image/webp");
    }
    None
}

fn parse_jpeg(b: &[u8]) -> Option<Meta> {
    if b.len() < 4 {
        return only("image/jpeg");
    }
    let mut offset = 2usize;
    while offset + 9 < b.len() {
        if b[offset] != 0xff {
            offset += 1;
            continue;
        }
        let mut marker_at = offset + 1;
        while marker_at < b.len() && b[marker_at] == 0xff {
            marker_at += 1;
        }
        if marker_at >= b.len() {
            break;
        }
        let marker = b[marker_at];
        let segment = marker_at + 1;
        if marker == 0xd8 || marker == 0xd9 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            offset = segment;
            continue;
        }
        if segment + 1 >= b.len() {
            break;
        }
        let length = be16(b, segment) as usize;
        if length < 2 {
            break;
        }
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            if segment + 7 >= b.len() {
                break;
            }
            return sized("image/jpeg", be16(b, segment + 5), be16(b, segment + 3));
        }
        offset = segment + length;
    }
    only("image/jpeg")
}

/// 원본 `skipGifSubBlocks`.
fn skip_gif_sub_blocks(b: &[u8], start: usize) -> Option<usize> {
    let mut offset = start;
    while offset < b.len() {
        let length = b[offset] as usize;
        offset += 1;
        if length == 0 {
            return Some(offset);
        }
        if offset + length > b.len() {
            return None;
        }
        offset += length;
    }
    None
}

/// 원본 `gifFrameCount`: 끝까지 읽지 못하면 `None`.
fn gif_frame_count(b: &[u8]) -> Option<usize> {
    if b.len() < 13 || !(b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) {
        return None;
    }
    let mut offset = 13usize;
    if b[10] & 0x80 != 0 {
        offset += 3 * (1usize << ((b[10] & 0x07) + 1));
    }
    let mut frames = 0;
    while offset < b.len() {
        match b[offset] {
            0x3b => return Some(frames),
            0x21 => {
                if offset + 2 > b.len() {
                    return None;
                }
                offset = skip_gif_sub_blocks(b, offset + 2)?;
            }
            0x2c if offset + 10 <= b.len() => {
                frames += 1;
                let local = b[offset + 9];
                offset += 10;
                if local & 0x80 != 0 {
                    offset += 3 * (1usize << ((local & 0x07) + 1));
                }
                if offset >= b.len() {
                    return None;
                }
                offset = skip_gif_sub_blocks(b, offset + 1)?;
            }
            _ => return None,
        }
    }
    None
}

fn has_png_animation(b: &[u8]) -> bool {
    let mut offset = 8usize;
    while offset + 12 <= b.len() {
        let length = u32::from_be_bytes([b[offset], b[offset + 1], b[offset + 2], b[offset + 3]]) as usize;
        let end = offset + 12 + length;
        if end > b.len() {
            return false;
        }
        if &b[offset + 4..offset + 8] == b"acTL" {
            return true;
        }
        offset = end;
    }
    false
}

fn has_webp_animation(b: &[u8]) -> bool {
    let mut offset = 12usize;
    while offset + 8 <= b.len() {
        let kind = &b[offset..offset + 4];
        let length = le32(b, offset + 4) as usize;
        if kind == b"ANIM" || kind == b"ANMF" {
            return true;
        }
        offset += 8 + length + length % 2;
    }
    false
}

/// 원본 `isAnimatedImage`: 움직이면 `Some(true)`, 아니면 `Some(false)`, 알 수 없으면(깨진 GIF) `None`.
fn is_animated(b: &[u8], mime: &str) -> Option<bool> {
    match mime {
        "image/gif" => gif_frame_count(b).map(|frames| frames > 1),
        "image/png" => Some(has_png_animation(b)),
        "image/webp" => Some(has_webp_animation(b)),
        _ => Some(false),
    }
}

/// 끝까지 풀어 본 그림의 (가로, 세로). 풀 수 없으면 `None`.
fn decoded_size(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
    let format = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        "image/webp" => ImageFormat::WebP,
        _ => return None,
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(DECODE_LIMIT_BYTES);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    Some((image.width(), image.height()))
}

/// 원본 `hasUsablePromptImage`.
fn usable_image(value: &Value) -> bool {
    let Some(image) = value.as_object() else { return false };
    image.get("data").and_then(Value::as_str).is_some_and(|d| !d.trim().is_empty())
        && match image.get("mimeType") {
            None => true,
            Some(Value::String(mime)) => !mime.is_empty(),
            Some(_) => false,
        }
}

/// 원본 `hasValidStagedPromptImages`.
fn valid_staged(value: Option<&Value>) -> bool {
    let Some(items) = value.and_then(Value::as_array) else { return false };
    if items.is_empty() || items.len() > MAX_STAGED_IMAGES {
        return false;
    }
    let mut seen: Vec<&str> = Vec::new();
    items.iter().all(|descriptor| {
        let Some(image) = descriptor.as_object() else { return false };
        if image.keys().any(|k| k != "id") {
            return false;
        }
        match image.get("id").and_then(Value::as_str) {
            Some(id) if !id.trim().is_empty() && !seen.contains(&id) => {
                seen.push(id);
                true
            }
            _ => false,
        }
    })
}

/// 원본 `validateRequiredPromptText("turn.prompt", …)`. 값이 있으면 (코드, 문구). `images`·`stagedImages`는 칸이 있으면(null 포함) 준 것으로 본다.
pub fn validate_prompt(text: Option<&str>, images: Option<&Value>, staged: Option<&Value>) -> Option<ImageError> {
    if staged.is_some() {
        if images.is_some() {
            return Some(("invalid_input", "Direct and staged images cannot be mixed.".into()));
        }
        if !valid_staged(staged) {
            return Some(("invalid_input", format!("stagedImages must contain 1–{MAX_STAGED_IMAGES} valid image IDs.")));
        }
    }
    let usable = images.and_then(Value::as_array).is_some_and(|items| items.iter().any(usable_image)) || valid_staged(staged);
    match text {
        Some(text) if !text.trim().is_empty() || usable => None,
        _ => Some(("invalid_input", "Prompt must not be empty.".into())),
    }
}

/// 원본 `normalizePromptImages`: 쓸 수 있는 것만 (base64 데이터, MIME)으로. MIME이 없거나 비면 `image/png`.
pub fn normalize_direct(images: Option<&Value>) -> Vec<(String, String)> {
    let Some(items) = images.and_then(Value::as_array) else { return Vec::new() };
    items
        .iter()
        .filter_map(|candidate| {
            let image = candidate.as_object()?;
            let data = image.get("data").and_then(Value::as_str).filter(|d| !d.trim().is_empty())?;
            let mime = match image.get("mimeType") {
                None => "image/png",
                Some(Value::String(m)) if !m.is_empty() => m.as_str(),
                Some(Value::String(_)) => "image/png",
                Some(_) => return None,
            };
            Some((data.to_string(), mime.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, RgbImage};

    /// 코드로 만든 작은 PNG.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| image::Rgb([(x * 7) as u8, (y * 5) as u8, 90])));
        image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }

    fn declare(bytes: &[u8], mime: &str) -> Value {
        json!({"mimeType": mime, "byteLength": bytes.len(), "sha256": sha256_hex(bytes)})
    }

    fn upload(store: &mut ImageStore, owner: &str, bytes: &[u8]) -> String {
        let id = store.begin(owner, &declare(bytes, "image/png")).unwrap()["id"].as_str().unwrap().to_string();
        for (sequence, chunk) in bytes.chunks(MAX_CHUNK_BYTES).enumerate() {
            store.append(owner, &json!({"id": id, "sequence": sequence, "data": STANDARD.encode(chunk)})).unwrap();
        }
        id
    }

    fn code(result: Result<impl std::fmt::Debug, ImageError>) -> (&'static str, String) {
        result.unwrap_err()
    }

    #[test]
    fn 올리고_끝내고_교환하면_이미지가_되고_업로드는_없어진다() {
        let mut store = ImageStore::default();
        let bytes = png(40, 30);
        let begun = store.begin("c1", &declare(&bytes, "image/png")).unwrap();
        assert_eq!(begun["nextSequence"], json!(0), "begin은 nextSequence 0을 돌려줘야 합니다");
        let id = begun["id"].as_str().unwrap().to_string();
        let half = bytes.len() / 2;
        let first = store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&bytes[..half])})).unwrap();
        assert_eq!(first, json!({"id": id, "nextSequence": 1, "receivedBytes": half}), "append 응답 모양이 원본과 다릅니다");
        store.append("c1", &json!({"id": id, "sequence": 1, "data": STANDARD.encode(&bytes[half..])})).unwrap();
        let done = store.finish("c1", &json!({"id": id})).unwrap();
        assert_eq!(done, json!({"id": id, "byteLength": bytes.len(), "sha256": sha256_hex(&bytes), "mimeType": "image/png"}), "finish 응답 모양이 원본과 다릅니다");
        let redeemed = store.redeem("c1", &json!([{"id": id}])).unwrap();
        assert_eq!(redeemed.images, vec![(STANDARD.encode(&bytes), "image/png".to_string())], "교환한 이미지가 올린 바이트와 달라졌습니다");
        assert_eq!(store.len(), 0, "교환한 업로드는 없어져야 합니다");
        assert_eq!(code(store.redeem("c1", &json!([{"id": id}]))), ("image_upload_unavailable", "Image upload is unavailable or already consumed.".into()), "두 번 교환할 수 없습니다");
        store.release(redeemed.hold);
        assert_eq!((store.accepted_bytes, store.process_bytes, store.upload_bytes), (0, 0, 0), "release 뒤에는 예산이 모두 돌아와야 합니다");
    }

    #[test]
    fn 조각이_96kib를_넘으면_거절하고_넘지_않는_여러_조각은_받는다() {
        let mut store = ImageStore::default();
        let big = vec![7u8; MAX_CHUNK_BYTES + 1];
        let id = store.begin("c1", &declare(&big, "image/png")).unwrap()["id"].as_str().unwrap().to_string();
        let too_big = json!({"id": id, "sequence": 0, "data": STANDARD.encode(&big)});
        assert_eq!(code(store.append("c1", &too_big)), ("invalid_input", "Image chunk must be canonical base64 within the frame limit.".into()), "96 KiB를 넘는 조각을 받았습니다");
        let ok = store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&big[..MAX_CHUNK_BYTES])})).unwrap();
        assert_eq!(ok["receivedBytes"], json!(MAX_CHUNK_BYTES), "상한 크기의 조각은 받아야 합니다");
        assert_eq!(code(store.append("c1", &json!({"id": id, "sequence": 5, "data": "AAAA"}))).1, "Image chunk sequence is out of order.", "순서가 틀린 조각을 받았습니다");
        assert_eq!(code(store.append("c1", &json!({"id": id, "sequence": 1, "data": "AAB="}))).0, "invalid_input", "정규형이 아닌 base64를 받았습니다");
        assert_eq!(code(store.append("c1", &json!({"id": id, "sequence": 1, "data": STANDARD.encode([1u8; 2])}))).1, "Image upload exceeds its declared size.", "선언한 크기를 넘는 조각을 받았습니다");
    }

    #[test]
    fn 선언한_sha256과_다르면_끝낼_때_거절한다() {
        let mut store = ImageStore::default();
        let bytes = png(8, 8);
        let mut declared = declare(&bytes, "image/png");
        declared["sha256"] = json!("0".repeat(64));
        let id = store.begin("c1", &declared).unwrap()["id"].as_str().unwrap().to_string();
        store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&bytes)})).unwrap();
        assert_eq!(code(store.finish("c1", &json!({"id": id}))), ("invalid_input", "Image SHA-256 digest mismatch.".into()), "sha256이 다른데 끝났습니다");
        let short = store.begin("c1", &declare(&bytes, "image/png")).unwrap()["id"].as_str().unwrap().to_string();
        assert_eq!(code(store.finish("c1", &json!({"id": short}))).1, "Image upload is incomplete.", "덜 올린 것을 끝냈습니다");
    }

    #[test]
    fn 시작_입력의_틀린_값은_원본_문구로_거절한다() {
        let mut store = ImageStore::default();
        let sha = "a".repeat(64);
        let cases = [
            (json!({"mimeType": "image/bmp", "byteLength": 1, "sha256": sha}), "Unsupported image MIME type."),
            (json!({"mimeType": "image/png", "byteLength": 0, "sha256": sha}), "Image byteLength exceeds the 20 MiB limit."),
            (json!({"mimeType": "image/png", "byteLength": 20 * 1024 * 1024 + 1, "sha256": sha}), "Image byteLength exceeds the 20 MiB limit."),
            (json!({"mimeType": "image/png", "byteLength": 1, "sha256": "A".repeat(64)}), "Invalid image SHA-256 digest."),
            (json!({"mimeType": "image/png", "byteLength": 1, "sha256": sha, "batchId": ""}), "Image batchId must be a nonempty string of at most 128 characters."),
            (json!({"mimeType": "image/png", "byteLength": 1, "sha256": sha, "extra": 1}), "Unknown image input field."),
            (json!([]), "Image input must be an object."),
        ];
        for (input, message) in cases {
            assert_eq!(code(store.begin("c1", &input)), ("invalid_input", message.into()), "입력 {input}의 오류가 원본과 다릅니다");
        }
        for _ in 0..MAX_STAGED_IMAGES {
            store.begin("c1", &json!({"mimeType": "image/png", "byteLength": 1, "sha256": sha})).unwrap();
        }
        assert_eq!(code(store.begin("c1", &json!({"mimeType": "image/png", "byteLength": 1, "sha256": sha}))), ("busy", "Too many concurrent image uploads.".into()), "열린 업로드가 17개가 됐습니다");
    }

    #[test]
    fn 다른_연결의_업로드는_쓸_수_없다() {
        let mut store = ImageStore::default();
        let bytes = png(8, 8);
        let id = upload(&mut store, "c1", &bytes);
        let gone = ("resource_gone", "Image upload is unavailable.".to_string());
        assert_eq!(code(store.append("c2", &json!({"id": id, "sequence": 0, "data": "AAAA"}))), gone, "다른 연결이 append했습니다");
        assert_eq!(code(store.finish("c2", &json!({"id": id}))), gone, "다른 연결이 finish했습니다");
        assert_eq!(code(store.discard("c2", &json!({"id": id}))), gone, "다른 연결이 discard했습니다");
        store.finish("c1", &json!({"id": id})).unwrap();
        assert_eq!(code(store.redeem("c2", &json!([{"id": id}]))).0, "image_upload_unavailable", "다른 연결이 교환했습니다");
        assert_eq!(store.len(), 1, "거절된 시도가 업로드를 없애면 안 됩니다");
    }

    #[test]
    fn 버린_업로드는_교환할_수_없다() {
        let mut store = ImageStore::default();
        let id = upload(&mut store, "c1", &png(8, 8));
        store.finish("c1", &json!({"id": id})).unwrap();
        assert_eq!(store.discard("c1", &json!({"id": id})).unwrap(), json!({"discarded": true}), "discard 응답이 원본과 다릅니다");
        assert_eq!(code(store.redeem("c1", &json!([{"id": id}]))), ("image_upload_unavailable", "Image upload is unavailable or already consumed.".into()), "버린 업로드를 교환했습니다");
        assert_eq!(code(store.discard("c1", &json!({"id": id}))).0, "resource_gone", "이미 버린 것을 또 버릴 수 없습니다");
        assert_eq!((store.upload_bytes, store.process_bytes), (0, 0), "버리면 예약이 돌아와야 합니다");
    }

    #[test]
    fn 연결이_닫히면_그_연결의_업로드가_없어진다() {
        let mut store = ImageStore::default();
        let mine = upload(&mut store, "c1", &png(8, 8));
        let other = upload(&mut store, "c2", &png(8, 8));
        store.finish("c1", &json!({"id": mine})).unwrap();
        store.disconnect("c1");
        assert_eq!(store.len(), 1, "닫힌 연결의 업로드만 없어져야 합니다");
        assert_eq!(code(store.redeem("c1", &json!([{"id": mine}]))).0, "image_upload_unavailable", "닫힌 연결의 업로드를 교환했습니다");
        store.finish("c2", &json!({"id": other})).unwrap();
    }

    #[test]
    fn 리스가_지나면_없어지고_같은_배치는_함께_늘어난다() {
        let mut store = ImageStore::default();
        let bytes = png(8, 8);
        let mut declared = declare(&bytes, "image/png");
        declared["batchId"] = json!("b");
        let first = store.begin("c1", &declared).unwrap()["id"].as_str().unwrap().to_string();
        let second = store.begin("c1", &declared).unwrap()["id"].as_str().unwrap().to_string();
        let soon = Instant::now() + Duration::from_secs(100);
        store.uploads.get_mut(&first).unwrap().expires = soon;
        store.append("c1", &json!({"id": second, "sequence": 0, "data": STANDARD.encode(&bytes)})).unwrap();
        assert!(store.uploads[&first].expires > soon, "같은 배치의 다른 업로드도 리스가 늘어야 합니다");
        store.uploads.get_mut(&first).unwrap().expires = Instant::now() - Duration::from_secs(1);
        assert_eq!(code(store.append("c1", &json!({"id": first, "sequence": 0, "data": "AAAA"}))), ("resource_gone", "Image upload is unavailable.".into()), "리스가 지난 업로드를 썼습니다");
    }

    #[test]
    fn 구조가_틀리거나_움직이는_그림은_끝낼_때_거절한다() {
        let mut store = ImageStore::default();
        let bytes = png(8, 8);
        let jpeg_declared = declare(&bytes, "image/jpeg");
        let id = store.begin("c1", &jpeg_declared).unwrap()["id"].as_str().unwrap().to_string();
        store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&bytes)})).unwrap();
        assert_eq!(code(store.finish("c1", &json!({"id": id}))), ("invalid_input", "Image MIME type, structure or dimensions are invalid.".into()), "선언한 MIME과 내용이 다른데 끝났습니다");
        // 머리말만 맞고 내용이 없는 PNG는 풀 수 없다.
        let mut broken = bytes[..33].to_vec();
        broken.extend_from_slice(&[0; 16]);
        let id = store.begin("c1", &declare(&broken, "image/png")).unwrap()["id"].as_str().unwrap().to_string();
        store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&broken)})).unwrap();
        assert_eq!(code(store.finish("c1", &json!({"id": id}))), ("invalid_input", "Image cannot be decoded.".into()), "풀 수 없는 그림이 끝났습니다");
        // 두 장면의 GIF.
        let mut gif = Vec::new();
        {
            let frame = |shade: u8| image::Frame::new(image::RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255])));
            image::codecs::gif::GifEncoder::new(&mut gif).encode_frames([frame(0), frame(200)]).unwrap();
        }
        let id = store.begin("c1", &declare(&gif, "image/gif")).unwrap()["id"].as_str().unwrap().to_string();
        store.append("c1", &json!({"id": id, "sequence": 0, "data": STANDARD.encode(&gif)})).unwrap();
        assert_eq!(code(store.finish("c1", &json!({"id": id}))), ("invalid_input", "Animated or malformed images are not supported.".into()), "움직이는 GIF가 끝났습니다");
    }

    #[test]
    fn 교환은_끝나지_않았거나_겹치거나_너무_많은_목록을_거절한다() {
        let mut store = ImageStore::default();
        let id = upload(&mut store, "c1", &png(8, 8));
        assert_eq!(code(store.redeem("c1", &json!([{"id": id}]))), ("invalid_input", "Image upload is not finished.".into()), "끝나지 않은 업로드를 교환했습니다");
        store.finish("c1", &json!({"id": id})).unwrap();
        assert_eq!(code(store.redeem("c1", &json!([{"id": id}, {"id": id}]))), ("invalid_input", "stagedImages contains an invalid or duplicate ID.".into()), "중복 id를 받았습니다");
        assert_eq!(code(store.redeem("c1", &json!([]))), ("invalid_input", "stagedImages must contain 1–16 image IDs.".into()), "빈 목록을 받았습니다");
        assert_eq!(store.len(), 1, "거절된 교환이 업로드를 없애면 안 됩니다");
    }

    #[test]
    fn 직접_이미지와_교환_이미지를_섞으면_거절하고_빈_글은_이미지가_있으면_받는다() {
        let staged = json!([{"id": "x"}]);
        let images = json!([{"data": "AAAA", "mimeType": "image/png"}]);
        assert_eq!(validate_prompt(Some("글"), Some(&images), Some(&staged)), Some(("invalid_input", "Direct and staged images cannot be mixed.".into())), "섞은 입력을 받았습니다");
        assert_eq!(validate_prompt(Some("글"), None, Some(&json!([]))), Some(("invalid_input", "stagedImages must contain 1–16 valid image IDs.".into())), "빈 stagedImages를 받았습니다");
        assert_eq!(validate_prompt(Some("글"), None, Some(&json!([{"id": " "}]))).map(|e| e.0), Some("invalid_input"), "공백 id를 받았습니다");
        assert_eq!(validate_prompt(Some(" "), None, None), Some(("invalid_input", "Prompt must not be empty.".into())), "빈 글을 받았습니다");
        assert_eq!(validate_prompt(None, Some(&images), None).map(|e| e.1), Some("Prompt must not be empty.".into()), "글이 문자열이 아니면 거절해야 합니다");
        assert_eq!(validate_prompt(Some(" "), Some(&images), None), None, "쓸 수 있는 이미지가 있으면 빈 글도 받습니다");
        assert_eq!(validate_prompt(Some(" "), Some(&json!([{"data": " "}])), None).map(|e| e.0), Some("invalid_input"), "데이터가 빈 이미지는 쓸 수 없습니다");
        assert_eq!(validate_prompt(Some(" "), None, Some(&staged)), None, "유효한 stagedImages가 있으면 빈 글도 받습니다");
    }

    #[test]
    fn 직접_이미지는_쓸_수_있는_것만_기본_mime으로_정리한다() {
        let images = json!([{"data": "AAAA"}, {"data": "BBBB", "mimeType": "image/jpeg"}, {"data": " "}, {"data": "CCCC", "mimeType": 5}, "x", {"data": "DDDD", "mimeType": ""}]);
        assert_eq!(
            normalize_direct(Some(&images)),
            vec![("AAAA".into(), "image/png".into()), ("BBBB".into(), "image/jpeg".into()), ("DDDD".into(), "image/png".into())],
            "직접 이미지 정리가 원본 normalizePromptImages와 다릅니다"
        );
    }
}
