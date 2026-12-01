//! 채팅 창에서 온 첨부를 세션에 넣는다. 이미지는 이미지로 올리고, 그 밖의 파일은 저장한 뒤 경로를 글에 적는다([`crate::files`]).
//!
//! 원본 호스트의 올리기 절차를 그대로 쓴다(원본 `sdk/acp/adapter.ts:489-530`이 같은 일을 하는 클라이언트다):
//!
//! 1. `turn.image.begin {mimeType, byteLength, sha256, batchId}` → `{id}`
//! 2. `turn.image.append {id, sequence, data}`: 96 KiB 이하 조각의 표준 base64(원본 `utils/image-limits.ts:5`)
//! 3. `turn.image.finish {id}`: 호스트가 해시·형식·크기를 검사하고 풀어 본다(원본 `sdk/host/prompt-image-upload.ts:279-382`)
//! 4. `turn.prompt {text, stagedImages: [{id}]}`
//!
//! 올린 이미지는 올린 연결에 묶인다(원본 `sdk/host/session-runtime.ts:7533-7541`). 그래서 모든 단계를 턴 제어용 연결
//! ([`Host::turn_control`])로 보낸다. 중간에 그 연결이 끊겨 다시 맺어지면 올린 것은 못 쓰게 되고 `turn.prompt`가 거절된다.
//!
//! 올리기 전에 큰 이미지는 원본 TUI가 붙여 넣은 이미지에 하듯이 줄인다([`crate::resize`]). 호스트의 올리기 절차는 줄여 주지 않는다.
//!
//! 이미지로 올리는 형식은 호스트가 받는 것과 같다: PNG, JPEG, WebP, GIF, 한 번에 16장
//! (원본 `sdk/host/prompt-image-upload.ts:143,149`, `utils/image-limits.ts:2-3`). 형식은 채팅 서비스가 알려 준 값을 믿지 않고 내용의 앞머리로 정한다.
//! 그 밖의 것(다른 형식의 그림, 움직이는 그림, 문서, 소리, 영상)은 파일로 저장한다. 어느 쪽이든 한 개에 20 MiB까지 받는다.
//!
//! 작업 중인 턴에 넣는 글(`turn.steer`)에는 이미지를 실을 수 없다(원본 `sdk/host/session-runtime.ts:4867-4870`). 그때는 파일만 넣는다.
//!
//! 미구현: 세션이 만든 이미지·파일을 채팅 창으로 보내기.

use crate::files::{self, Store};
use crate::host::{Host, HostError};
use crate::resize::{self, Fit};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read as _;
use std::sync::Arc;

/// 첨부 한 개의 크기 한도(원본 `MAX_IMAGE_INPUT_BYTES`, 텔레그램 데몬의 `TELEGRAM_ATTACHMENT_MAX_BYTES`와 같은 값).
pub const MAX_BYTES: usize = 20 * 1024 * 1024;
/// 한 번에 넣는 이미지 수 한도(원본 `MAX_STAGED_PROMPT_IMAGES`).
pub const MAX_IMAGES: usize = 16;
/// 올리기 조각 크기(원본 `MAX_PROMPT_IMAGE_CHUNK_BYTES`).
const CHUNK: usize = 96 * 1024;

/// 채팅 창 메시지에 붙어 온 파일 하나. 내용은 아직 받지 않았다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// 사람에게 보여 줄 이름.
    pub name: String,
    /// 채팅 서비스가 알려 준 형식(없을 수 있다).
    pub mime: Option<String>,
    /// 채팅 서비스가 알려 준 크기(없을 수 있다).
    pub size: Option<u64>,
    /// 전송 계층이 내용을 받을 때 쓰는 값(디스코드: 주소, 텔레그램: file_id).
    pub source: String,
}

/// 붙어 온 파일의 내용을 받는 함수. 전송 계층이 준다. 크기 한도([`MAX_BYTES`])를 넘으면 실패해야 한다.
pub type Fetch = Arc<dyn Fn(&Attachment) -> Result<Vec<u8>, String> + Send + Sync>;

/// 붙어 온 파일의 내용을 한도([`MAX_BYTES`])까지만 읽는다. 넘으면 실패한다. 전송 계층의 받기 함수가 쓴다.
pub fn read_limited(reader: impl std::io::Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    // 한도보다 1바이트 더 읽어 보고 넘었는지 안다.
    reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|e| format!("읽다가 끊김 ({})", e.kind()))?;
    if bytes.len() > MAX_BYTES {
        return Err("20 MiB를 넘음".into());
    }
    Ok(bytes)
}

/// 내용의 앞머리로 본 이미지 형식. 호스트가 받는 네 가지만 안다.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 이미지 한 장을 올리고 그 id를 돌려준다. 중간에 실패하면 올리던 것을 버리게 한다.
fn stage(host: &Host, bytes: &[u8], mime: &str, batch: &str) -> Result<String, HostError> {
    let begin = json!({"mimeType": mime, "byteLength": bytes.len(), "sha256": hex(&Sha256::digest(bytes)), "batchId": batch});
    let begun = host.turn_control("turn.image.begin", begin, None)?;
    let Some(id) = begun.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string) else {
        return Err(HostError::Rejected { code: "invalid_response".into(), message: "turn.image.begin의 답에 id가 없습니다".into() });
    };
    let rest = || -> Result<(), HostError> {
        for (sequence, chunk) in bytes.chunks(CHUNK).enumerate() {
            host.turn_control("turn.image.append", json!({"id": id, "sequence": sequence, "data": STANDARD.encode(chunk)}), None)?;
        }
        host.turn_control("turn.image.finish", json!({"id": id}), None).map(|_| ())
    };
    match rest() {
        Ok(()) => Ok(id),
        Err(e) => {
            discard(host, std::slice::from_ref(&id));
            Err(e)
        }
    }
}

/// 올려 둔 이미지를 버리게 한다. 이미 쓰였거나 없어진 것은 호스트가 그냥 넘긴다. 실패해도 호스트가 2분 뒤에 스스로 버린다
/// (원본 `sdk/host/prompt-image-upload.ts:23,163`).
pub fn discard(host: &Host, ids: &[String]) {
    for id in ids {
        if let Err(e) = host.turn_control("turn.image.discard", json!({"id": id}), None) {
            crate::log("오류", &format!("올린 이미지를 버리지 못했습니다: {e}"));
        }
    }
}

/// 첨부를 세션에 넣을 준비를 한 결과.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Prepared {
    /// 올린 이미지의 id(붙어 온 순서대로). `turn.prompt`의 `stagedImages`에 싣는다.
    pub ids: Vec<String>,
    /// 저장한 파일을 모델에게 알리는 글(붙어 온 순서대로). 사용자 글 뒤에 줄을 바꿔 붙인다.
    pub notes: Vec<String>,
    /// 넣지 못한 파일: `이름 (이유)`.
    pub skipped: Vec<String>,
}

/// 붙어 온 파일을 받아, 이미지는 세션에 올리고 그 밖의 것은 `store`에 저장한다. 넣지 못한 것은 이유와 함께 돌려준다.
/// 하나가 실패해도 나머지는 계속한다. `images`가 거짓이면(작업 중인 턴에 넣을 때) 이미지는 넣지 않는다.
pub fn prepare(host: &Host, store: &Result<Store, String>, fetch: &Fetch, attached: &[Attachment], batch: &str, images: bool) -> Prepared {
    const BUSY: &str = "작업 중에는 이미지를 넣을 수 없음. 끝난 뒤 다시 보내 주세요";
    let mut out = Prepared::default();
    for file in attached {
        let mut skip = |why: &str| out.skipped.push(format!("{} ({why})", file.name));
        if file.size.is_some_and(|s| s > MAX_BYTES as u64) {
            skip("20 MiB를 넘음");
            continue;
        }
        // 넣지 않을 것이 뻔하면 받지 않는다.
        if !images && file.mime.as_deref().is_some_and(|m| m.starts_with("image/")) {
            skip(BUSY);
            continue;
        }
        let bytes = match fetch(file) {
            Ok(bytes) => bytes,
            Err(e) => {
                skip(&format!("받지 못함: {e}"));
                continue;
            }
        };
        if bytes.len() > MAX_BYTES {
            skip("20 MiB를 넘음");
            continue;
        }
        // 이미지로 올릴 수 있으면 올린다. 올릴 수 없는 그림(움직이는 그림)은 파일로 넘긴다.
        let bytes = match sniff(&bytes) {
            Some(_) if !images => {
                skip(BUSY);
                continue;
            }
            Some(_) if out.ids.len() >= MAX_IMAGES => {
                skip("이미지는 한 번에 16장까지");
                continue;
            }
            Some(mime) => match resize::fit(bytes, mime) {
                Fit::Image(fitted) => {
                    if let Some((from_w, from_h, w, h)) = fitted.resized {
                        crate::log("이미지", &format!("{}: {from_w}×{from_h} → {w}×{h} {} KiB {}", file.name, fitted.bytes.len().div_ceil(1024), fitted.mime));
                    }
                    match stage(host, &fitted.bytes, fitted.mime, batch) {
                        Ok(id) => out.ids.push(id),
                        Err(HostError::Rejected { message, .. }) => skip(&format!("세션이 받지 않음: {message}")),
                        Err(e) => skip(&format!("세션에 올리지 못함: {e}")),
                    }
                    continue;
                }
                Fit::Animated(bytes) => bytes,
            },
            None => bytes,
        };
        let saved = match store {
            Ok(store) => store.save(&file.name, &bytes),
            Err(why) => Err(format!("파일을 둘 곳이 없음: {why}")),
        };
        match saved {
            Ok(path) => {
                crate::log("파일", &format!("{} → {} ({} KiB)", file.name, path.display(), bytes.len().div_ceil(1024)));
                out.notes.push(files::note(&path, file.mime.as_deref()));
            }
            Err(why) => skip(&why),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::testing::{Serve, fake_host, reply};
    use std::sync::Mutex;

    /// 올리기 요청을 기록하고 원본 호스트처럼 답하는 가짜 호스트. `refuse`와 같은 operation은 거절한다.
    fn recording(refuse: Option<&'static str>) -> (Arc<Serve>, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let serve: Arc<Serve> = Arc::new(move |request, ws, _| {
            let mut log = log.lock().unwrap();
            let n = log.iter().filter(|r: &&Value| r["operation"] == "turn.image.begin").count();
            log.push(request.clone());
            let operation = request["operation"].as_str().unwrap_or_default();
            if refuse == Some(operation) {
                reply(ws, request, json!({"ok": false, "error": {"code": "invalid_input", "message": "Image bytes do not match the declared SHA-256."}}));
                return true;
            }
            let result = match operation {
                "turn.image.begin" => json!({"id": format!("img-{n}"), "nextSequence": 0}),
                "turn.image.append" => json!({"nextSequence": request["input"]["sequence"].as_u64().unwrap() + 1}),
                "turn.image.finish" => json!({"id": request["input"]["id"], "mimeType": "image/png"}),
                _ => json!({"discarded": true}),
            };
            reply(ws, request, json!({"ok": true, "result": result}));
            true
        });
        (serve, seen)
    }

    fn png(len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend((0..len.saturating_sub(8)).map(|i| (i % 251) as u8));
        bytes
    }

    fn fetch_from(files: Vec<(&'static str, Result<Vec<u8>, String>)>) -> Fetch {
        Arc::new(move |file: &Attachment| files.iter().find(|(name, _)| *name == file.source).map(|(_, r)| r.clone()).unwrap_or_else(|| Err("없음".into())))
    }

    fn file(name: &str, mime: Option<&str>, size: Option<u64>) -> Attachment {
        Attachment { name: name.into(), mime: mime.map(str::to_string), size, source: name.into() }
    }

    /// 시험마다 따로 쓰는 저장 폴더.
    fn store(name: &str) -> Result<Store, String> {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-image-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::open(&dir)
    }

    #[test]
    fn 조각으로_나눠_올리고_순서와_해시를_지킨다() {
        let (serve, seen) = recording(None);
        let (host, accepted) = fake_host("img-chunks", serve);
        // 풀 수 없는 내용이라 줄이지 않고 그대로 올린다.
        let bytes = png(CHUNK * 2 + 10);
        let prepared = prepare(&host, &store("chunks"), &fetch_from(vec![("a.png", Ok(bytes.clone()))]), &[file("a.png", Some("image/png"), None)], "discord-1", true);
        assert_eq!(prepared, Prepared { ids: vec!["img-0".into()], notes: vec![], skipped: vec![] });
        let seen = seen.lock().unwrap();
        let operations: Vec<&str> = seen.iter().map(|r| r["operation"].as_str().unwrap()).collect();
        assert_eq!(operations, ["turn.image.begin", "turn.image.append", "turn.image.append", "turn.image.append", "turn.image.finish"]);
        assert_eq!(seen[0]["input"], json!({"mimeType": "image/png", "byteLength": bytes.len(), "sha256": hex(&Sha256::digest(&bytes)), "batchId": "discord-1"}));
        let mut joined = Vec::new();
        for (i, request) in seen[1..4].iter().enumerate() {
            assert_eq!(request["input"]["sequence"], i, "조각 번호는 0부터 차례대로");
            assert_eq!(request["input"]["id"], "img-0");
            let chunk = STANDARD.decode(request["input"]["data"].as_str().unwrap()).unwrap();
            assert!(chunk.len() <= CHUNK, "조각은 96 KiB 이하");
            joined.extend(chunk);
        }
        assert_eq!(joined, bytes, "조각을 이으면 원래 내용");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1, "올린 이미지는 올린 연결에 묶이므로 모든 단계가 한 연결이어야 한다");
    }

    #[test]
    fn 이미지는_올리고_그_밖의_것은_저장하며_못_넣은_것은_이유를_남긴다() {
        let (serve, seen) = recording(None);
        let (host, _) = fake_host("img-mixed", serve);
        let fetch = fetch_from(vec![("a.png", Ok(png(100))), ("b.jpg", Err("HTTP 404".into())), ("c.pdf", Ok(b"%PDF-1.7".to_vec())), ("d.png", Ok(b"<html>".to_vec())), ("e.gif", Ok(b"GIF89a....".to_vec()))]);
        let attached = [
            file("a.png", Some("image/png"), Some(100)),
            file("b.jpg", Some("image/jpeg"), None),
            file("c.pdf", Some("application/pdf"), Some(8)),
            file("d.png", Some("image/png"), None),
            file("e.gif", None, None),
            file("f.png", Some("image/png"), Some(MAX_BYTES as u64 + 1)),
        ];
        let store = store("mixed");
        let prepared = prepare(&host, &store, &fetch, &attached, "t-1", true);
        assert_eq!(prepared.ids, ["img-0", "img-1"]);
        assert_eq!(prepared.skipped, ["b.jpg (받지 못함: HTTP 404)", "f.png (20 MiB를 넘음)"]);
        let begins: Vec<Value> = seen.lock().unwrap().iter().filter(|r| r["operation"] == "turn.image.begin").map(|r| r["input"]["mimeType"].clone()).collect();
        assert_eq!(begins, [json!("image/png"), json!("image/gif")], "형식은 알려 준 값이 아니라 내용으로 정한다");
        // 이미지가 아닌 것은 저장하고 그 경로를 모델에게 알린다. 이름만 그림인 것도 내용으로 보아 파일로 다룬다.
        assert_eq!(prepared.notes.len(), 2);
        let saved: Vec<(String, Vec<u8>)> = prepared.notes.iter().map(|note| {
            let path = note.strip_prefix("[user attached a file, saved to ").and_then(|rest| rest.split(" (").next()).unwrap();
            (note.rsplit(' ').next().unwrap().to_string(), std::fs::read(path).unwrap())
        }).collect();
        assert_eq!(saved, [("(application/pdf)]".to_string(), b"%PDF-1.7".to_vec()), ("(image/png)]".to_string(), b"<html>".to_vec())]);
        assert!(prepared.notes[0].ends_with("-c.pdf (application/pdf)]"), "{}", prepared.notes[0]);
    }

    #[test]
    fn 작업_중에는_이미지를_빼고_파일만_넣는다() {
        let (serve, seen) = recording(None);
        let (host, _) = fake_host("img-busy", serve);
        let fetch = fetch_from(vec![("a.png", Ok(png(100))), ("사진", Ok(png(100))), ("c.txt", Ok(b"hello".to_vec()))]);
        let attached = [file("a.png", Some("image/png"), None), file("사진", None, None), file("c.txt", Some("text/plain"), None)];
        let prepared = prepare(&host, &store("busy"), &fetch, &attached, "t-4", false);
        assert_eq!(prepared.ids, Vec::<String>::new());
        assert_eq!(prepared.skipped, ["a.png (작업 중에는 이미지를 넣을 수 없음. 끝난 뒤 다시 보내 주세요)", "사진 (작업 중에는 이미지를 넣을 수 없음. 끝난 뒤 다시 보내 주세요)"]);
        assert_eq!(prepared.notes.len(), 1);
        assert!(seen.lock().unwrap().is_empty(), "세션에 아무것도 올리지 않는다");
    }

    #[test]
    fn 저장할_곳이_없으면_이유를_남긴다() {
        let (serve, _) = recording(None);
        let (host, _) = fake_host("img-nostore", serve);
        let prepared = prepare(&host, &Err("HOME이 없습니다".into()), &fetch_from(vec![("c.txt", Ok(b"hello".to_vec()))]), &[file("c.txt", None, None)], "t-5", true);
        assert_eq!(prepared, Prepared { ids: vec![], notes: vec![], skipped: vec!["c.txt (파일을 둘 곳이 없음: HOME이 없습니다)".into()] });
    }

    #[test]
    fn 세션이_거절하면_올리던_것을_버리고_이유를_남긴다() {
        let (serve, seen) = recording(Some("turn.image.finish"));
        let (host, _) = fake_host("img-refuse", serve);
        let prepared = prepare(&host, &store("refuse"), &fetch_from(vec![("a.png", Ok(png(100)))]), &[file("a.png", None, None)], "t-2", true);
        assert_eq!(prepared, Prepared { ids: vec![], notes: vec![], skipped: vec!["a.png (세션이 받지 않음: Image bytes do not match the declared SHA-256.)".into()] });
        let seen = seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!((last["operation"].as_str(), last["input"]["id"].as_str()), (Some("turn.image.discard"), Some("img-0")));
    }

    #[test]
    fn 이미지는_열여섯_장까지만_올린다() {
        let (serve, _) = recording(None);
        let (host, _) = fake_host("img-many", serve);
        let attached: Vec<Attachment> = (0..MAX_IMAGES + 1).map(|_| file("a.png", None, None)).collect();
        let prepared = prepare(&host, &store("many"), &fetch_from(vec![("a.png", Ok(png(50)))]), &attached, "t-3", true);
        assert_eq!(prepared.ids.len(), MAX_IMAGES);
        assert_eq!(prepared.skipped, ["a.png (이미지는 한 번에 16장까지)"]);
    }

    #[test]
    fn 한도를_넘는_내용은_다_읽지_않고_실패한다() {
        assert_eq!(read_limited(std::io::repeat(0).take(MAX_BYTES as u64)).map(|b| b.len()), Ok(MAX_BYTES));
        assert_eq!(read_limited(std::io::repeat(0)), Err("20 MiB를 넘음".into()), "끝없는 입력도 한도에서 멈춘다");
    }

    #[test]
    fn 앞머리로_형식을_안다() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0...."), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\x10\x00\x00\x00WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"RIFF\x10\x00\x00\x00WAVEfmt "), None, "RIFF여도 WebP가 아니면 모른다");
        assert_eq!(sniff(b"%PDF-1.7"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn 해시는_소문자_16진수다() {
        assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
