//! 폰에서 올리는 파일(이미지가 아닌 첨부)의 조각 업로드. 원본 `bridge/src/uploads.ts`(전체)를 옮긴 것이다.
//!
//! 이미지는 ACP `image` 블록으로 인라인으로 가고, 나머지 파일은 `<GJCM_HOME>/uploads/<sessionId>/`에 놓인 뒤
//! 프롬프트에서 `resource_link`(`file://` URI)로 가리킨다. 조각마다 순서를 검사하고 끝에 sha256과 크기를 확인한다.
//!
//! 앱이 보낸 params는 `&Value`로 받으며, 원본 JS가 타입 검사 없이 `params.x`를 읽는 방식을 그대로 따른다.
//! - params가 `null`(또는 없음)이면 원본은 `TypeError`를 던진다 → [`RpcError::plain`](-32603). 문구는 V8 형식을 흉내 낸다.
//! - 객체가 아닌 params(문자열·숫자·배열)는 필드가 전부 `undefined`다.
//! - `SESSION_ID.test(x)`·`/^[a-f0-9]{64}$/.test(x)`는 값을 문자열로 바꿔 검사하므로 필드가 없으면 `"undefined"`로 본다.
//!
//! 미구현(원본과 다른 점):
//! - `name.normalize("NFC")`는 `unicode-normalization` 크레이트의 NFC로 한다. 그 크레이트와 JS 엔진의 유니코드 판이 다르면
//!   새로 더해진 문자에서 결과가 다를 수 있다(시험한 표본 35개는 bun 1.4.0과 같았다: `fixtures/nfc-names.json`).
//! - JS 엔진·Node가 만드는 `TypeError`·`ENOENT` 문구는 같게 만들 수 없어 뜻이 같은 문구를 쓴다(코드는 같은 -32603).
//! - `data`가 문자열·숫자 배열이 아닌 객체(`{type:"Buffer",data:[..]}` 등)면 `Buffer.from`이 받는 경우가 있으나 여기서는 오류로 본다.
//! - `pathToFileURL`은 경로의 바이트를 WHATWG 경로 퍼센트 인코딩 집합(공백, `"`, `#`, `%`, `<`, `>`, `?`, `` ` ``, `{`, `}`, `\`, 제어문자, 비ASCII)으로
//!   인코딩한다. `^`는 인코딩하지 않는다(엔진 버전에 따라 다르다). 경로는 절대 경로라고 가정한다.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::crypto::random;
use crate::rpc::{RpcError, RpcResult};
use crate::state::{js_string, js_truthy};

/// 파일 하나의 최대 크기(바이트). `uploads.ts:15`.
pub const MAX_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;
/// 조각 하나의 최대 크기(바이트). `begin`이 앱에 알려준다. `uploads.ts:16`.
pub const CHUNK_BYTES: usize = 512 * 1024;
/// 파일 이름 최대 길이(UTF-16 코드 단위). `uploads.ts:44`.
const MAX_NAME_UNITS: usize = 120;
/// JS `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// 진행 중인 업로드. `uploads.ts:19-31`.
struct ActiveUpload {
    id: String,
    name: String,
    mime_type: Value,
    size: u64,
    /// 앱이 보낸 sha256. 문자열이 아니면 원본은 `digest !== sha256`이 항상 참이라 `None`으로 두고 항상 어긋난 것으로 본다.
    sha256: Option<String>,
    received: u64,
    tmp_path: PathBuf,
    final_path: PathBuf,
    hash: Sha256,
    owner_id: String,
}

/// 업로드 저장소. 원본 `UploadStore`(`uploads.ts:48-115`). 진행 중인 업로드는 만든 순서대로 가진다(`Map`의 삽입 순서).
pub struct UploadStore {
    root: PathBuf,
    active: Vec<ActiveUpload>,
}

fn plain<T>(message: impl Into<String>) -> RpcResult<T> {
    Err(RpcError::plain(message))
}

fn io_err(action: &str, path: &Path, error: &std::io::Error) -> RpcError {
    RpcError::plain(format!("{action} 실패: {error}, '{}'", path.display()))
}

/// 객체 필드 읽기. `null`이면 JS처럼 `TypeError`, 객체가 아닌 값은 `undefined`(`None`). `uploads.ts:54`.
fn field<'a>(params: &'a Value, key: &str) -> RpcResult<Option<&'a Value>> {
    if params.is_null() {
        return plain(format!("Cannot read properties of undefined (reading '{key}')"));
    }
    Ok(params.get(key))
}

/// 정규식 `.test(x)`가 보는 문자열. 없으면 `"undefined"`.
fn coerce(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".to_string(), js_string)
}

/// `SESSION_ID = /^[A-Za-z0-9._-]{1,128}$/`. `uploads.ts:17`.
fn is_session_id(text: &str) -> bool {
    let len = text.chars().count();
    (1..=128).contains(&len) && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `/^[a-f0-9]{64}$/`. `uploads.ts:56`.
fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `Number.isSafeInteger`(숫자 값만). `uploads.ts:55`.
fn safe_integer(value: Option<&Value>) -> Option<f64> {
    let f = value?.as_f64()?;
    (f.is_finite() && f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER).then_some(f)
}

/// Node의 `ERR_INVALID_ARG_TYPE` 문구가 쓰는 "Received ..." 부분.
fn received(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(v @ Value::Number(_)) => format!("type number ({})", js_string(v)),
        Some(v @ Value::Bool(_)) => format!("type boolean ({})", js_string(v)),
        Some(Value::String(s)) => format!("type string ('{s}')"),
        Some(Value::Array(_)) => "an instance of Array".to_string(),
        Some(Value::Object(_)) => "an instance of Object".to_string(),
    }
}

/// JS `String.prototype.trim`이 자르는 공백(WhiteSpace와 LineTerminator). Rust의 `trim`과 달리 U+FEFF를 포함하고 U+0085는 제외한다.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// 올린 파일 이름을 저장에 안전한 이름으로 바꾼다. `uploads.ts:41-45`.
///
/// NFC 정규화 → `path.basename`(POSIX: 끝의 `/`를 떼고 마지막 `/` 뒤) → 제어문자와 `/ \ : * ? " < > |`를 `_`로 →
/// 앞뒤 공백 제거 → 앞의 `.` 전부 제거 → UTF-16 120단위까지만(쌍 surrogate가 잘리면 U+FFFD) → 비면 `"file"`.
pub fn safe_file_name(name: &str) -> String {
    let normalized: String = name.nfc().collect();
    let trimmed_slashes = normalized.trim_end_matches('/');
    let base = trimmed_slashes.rsplit('/').next().unwrap_or("");
    let replaced: String =
        base.chars().map(|c| if u32::from(c) <= 0x1f || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c }).collect();
    let trimmed = replaced.trim_matches(is_js_space);
    let undotted = trimmed.trim_start_matches('.');
    let mut cleaned = String::new();
    let mut units = 0usize;
    for c in undotted.chars() {
        let width = c.len_utf16();
        if units + width > MAX_NAME_UNITS {
            // 쌍 surrogate의 앞 절반만 남으면 파일 이름으로 쓸 때 U+FFFD가 된다.
            if width == 2 && units + 1 == MAX_NAME_UNITS {
                cleaned.push('\u{fffd}');
            }
            break;
        }
        units += width;
        cleaned.push(c);
    }
    if cleaned.is_empty() { "file".to_string() } else { cleaned }
}

/// 경로를 `file://` URL로. Node `pathToFileURL(path).href`에 해당한다.
fn path_to_file_url(path: &Path) -> String {
    let mut href = String::from("file://");
    for &b in path.to_string_lossy().as_bytes() {
        let escape = b <= 0x20 || b >= 0x7f || matches!(b, b'"' | b'#' | b'%' | b'<' | b'>' | b'?' | b'`' | b'{' | b'}' | b'\\');
        if escape {
            href.push_str(&format!("%{b:02X}"));
        } else {
            href.push(char::from(b));
        }
    }
    href
}

/// v4 UUID 문자열. `crypto.randomUUID()`에 해당한다.
fn random_uuid() -> RpcResult<String> {
    let mut b = random::<16>().map_err(|e| RpcError::plain(format!("난수를 얻지 못했습니다: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push_str(&format!("{byte:02x}"));
    }
    Ok(id)
}

/// `fs.rmSync(path, { force: true })`: 없으면 넘어가고 다른 오류는 낸다.
fn rm_force(path: &Path) -> RpcResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err("파일 삭제", path, &e)),
    }
}

/// JS `ToNumber`를 `Buffer.from(array)`의 요소에 맞게 단순화한 값.
fn element_number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) => {
            let t = s.trim_matches(is_js_space);
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(0.0) }
        }
        _ => 0.0,
    }
}

/// Node `Buffer.from(data, "base64")`. 문자열은 너그럽게 푼다: 표준·URL 알파벳을 모두 받고, 알파벳 밖 글자(공백 포함)는 건너뛰며, `=`에서 멈춘다.
/// 배열이면 요소를 바이트(mod 256)로 본다. 그 밖의 형은 `TypeError`. `uploads.ts:76`.
fn buffer_from_base64(data: Option<&Value>) -> RpcResult<Vec<u8>> {
    match data {
        Some(Value::String(text)) => {
            let mut out = Vec::with_capacity(text.len() / 4 * 3 + 3);
            let mut acc = 0u32;
            let mut count = 0u32;
            for c in text.chars() {
                let v = match c {
                    'A'..='Z' => u32::from(c) - u32::from('A'),
                    'a'..='z' => u32::from(c) - u32::from('a') + 26,
                    '0'..='9' => u32::from(c) - u32::from('0') + 52,
                    '+' | '-' => 62,
                    '/' | '_' => 63,
                    '=' => break,
                    _ => continue,
                };
                acc = (acc << 6) | v;
                count += 1;
                if count == 4 {
                    out.push(((acc >> 16) & 0xff) as u8);
                    out.push(((acc >> 8) & 0xff) as u8);
                    out.push((acc & 0xff) as u8);
                    acc = 0;
                    count = 0;
                }
            }
            match count {
                2 => out.push(((acc >> 4) & 0xff) as u8),
                3 => {
                    out.push(((acc >> 10) & 0xff) as u8);
                    out.push(((acc >> 2) & 0xff) as u8);
                }
                _ => {}
            }
            Ok(out)
        }
        Some(Value::Array(items)) => Ok(items
            .iter()
            .map(|item| {
                let f = element_number(item);
                if f.is_finite() { f.trunc().rem_euclid(256.0) as u8 } else { 0 }
            })
            .collect()),
        other => plain(format!(
            "The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object. Received {}",
            received(other)
        )),
    }
}

impl UploadStore {
    /// `root`(보통 `Home::uploads_dir()`) 아래에 세션별 디렉터리를 만든다. `uploads.ts:51-53`.
    pub fn new(root: impl Into<PathBuf>) -> UploadStore {
        UploadStore { root: root.into(), active: Vec::new() }
    }

    /// `owner_id` 소유이고 `upload_id`가 맞는 업로드의 위치. 없거나 남의 것이면 -32014 "unknown upload". `uploads.ts:110-114`.
    fn owned(&self, owner_id: &str, upload_id: Option<&Value>) -> RpcResult<usize> {
        let id = upload_id.and_then(Value::as_str);
        id.and_then(|id| self.active.iter().position(|u| u.id == id && u.owner_id == owner_id)).ok_or_else(|| RpcError::new(-32014, "unknown upload"))
    }

    /// `upload.begin`. 검증 순서와 오류는 `uploads.ts:55-58`: sessionId(-32602) → size 정수·양수(-32602) → 크기 한도(-32010) →
    /// sha256(-32602). 이어서 `<root>/<sessionId>/`를 0700으로 만들고(`mkdirSync recursive`), 0600 빈 임시 파일 `.<8자리>-<이름>.part`를 만든다.
    ///
    /// 반환 `{uploadId, chunkBytes}`. 동시 업로드 수 한도는 원본에 없다.
    pub fn begin(&mut self, owner_id: &str, params: &Value) -> RpcResult<Value> {
        let session_id = field(params, "sessionId")?;
        if !is_session_id(&coerce(session_id)) {
            return Err(RpcError::new(-32602, "invalid sessionId"));
        }
        let size_field = field(params, "size")?;
        let size = match safe_integer(size_field) {
            Some(f) if f > 0.0 => f,
            _ => return Err(RpcError::new(-32602, "size must be a positive integer")),
        };
        if size > MAX_UPLOAD_BYTES as f64 {
            return Err(RpcError::new(-32010, format!("file exceeds {MAX_UPLOAD_BYTES} bytes")));
        }
        let sha_field = field(params, "sha256")?;
        if !is_sha256_hex(&coerce(sha_field)) {
            return Err(RpcError::new(-32602, "sha256 must be lowercase hex"));
        }
        // `path.join(root, params.sessionId)`는 문자열이 아니면 TypeError를 던진다. 위 정규식은 "undefined"·숫자 등도 통과시킨다.
        let Some(session_id) = session_id.and_then(Value::as_str) else {
            return plain(format!("The \"path\" argument must be of type string. Received {}", received(session_id)));
        };
        let dir = self.root.join(session_id);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| io_err("디렉터리 생성", &dir, &e))?;
        let id = random_uuid()?;
        // `safeFileName(params.name)`: 문자열이 아니면 `name.normalize`에서 TypeError.
        let name = match field(params, "name")? {
            Some(Value::String(name)) => name.clone(),
            None | Some(Value::Null) => return plain("Cannot read properties of undefined (reading 'normalize')"),
            Some(_) => return plain("name.normalize is not a function"),
        };
        let file_name = format!("{}-{}", id.chars().take(8).collect::<String>(), safe_file_name(&name));
        let mime_type = match field(params, "mimeType")? {
            Some(v) if js_truthy(v) => v.clone(),
            _ => Value::String("application/octet-stream".to_string()),
        };
        let upload = ActiveUpload {
            id: id.clone(),
            owner_id: owner_id.to_string(),
            name,
            mime_type,
            size: size as u64,
            sha256: sha_field.and_then(Value::as_str).map(str::to_string),
            received: 0,
            tmp_path: dir.join(format!(".{file_name}.part")),
            final_path: dir.join(&file_name),
            hash: Sha256::new(),
        };
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&upload.tmp_path)
            .map_err(|e| io_err("임시 파일 생성", &upload.tmp_path, &e))?;
        self.active.push(upload);
        Ok(json!({ "uploadId": id, "chunkBytes": CHUNK_BYTES }))
    }

    /// `upload.chunk`. 소유자·id 검사(-32014) → `offset`이 지금까지 받은 양과 같은지(-32011 `expected offset N`) → base64 해독 →
    /// 0바이트이거나 [`CHUNK_BYTES`] 초과(-32602 `chunk size out of range`) → 선언한 크기 초과(-32012). 맞으면 임시 파일에 덧붙인다.
    /// 반환 `{received}`. `uploads.ts:73-84`.
    pub fn chunk(&mut self, owner_id: &str, params: &Value) -> RpcResult<Value> {
        let upload_id = field(params, "uploadId")?;
        let index = self.owned(owner_id, upload_id)?;
        let offset = field(params, "offset")?;
        let data = field(params, "data")?;
        let Some(upload) = self.active.get_mut(index) else { return Err(RpcError::new(-32014, "unknown upload")) };
        // `params.offset !== upload.received`: 숫자가 아니면 항상 다르다.
        if offset.and_then(Value::as_f64) != Some(upload.received as f64) {
            return Err(RpcError::new(-32011, format!("expected offset {}", upload.received)));
        }
        let bytes = buffer_from_base64(data)?;
        if bytes.is_empty() || bytes.len() > CHUNK_BYTES {
            return Err(RpcError::new(-32602, "chunk size out of range"));
        }
        if upload.received + bytes.len() as u64 > upload.size {
            return Err(RpcError::new(-32012, "chunk exceeds declared size"));
        }
        let mut file = fs::OpenOptions::new().append(true).create(true).mode(0o666).open(&upload.tmp_path).map_err(|e| io_err("임시 파일 열기", &upload.tmp_path, &e))?;
        file.write_all(&bytes).map_err(|e| io_err("임시 파일 쓰기", &upload.tmp_path, &e))?;
        upload.hash.update(&bytes);
        upload.received += bytes.len() as u64;
        Ok(json!({ "received": upload.received }))
    }

    /// `upload.commit`. 소유자·id 검사(-32014) 뒤 진행 목록에서 먼저 지운다. 크기가 다 차지 않았거나 sha256이 다르면 임시 파일을 지우고
    /// -32013 `upload incomplete or sha256 mismatch`. 맞으면 최종 이름으로 rename하고 `{uri, path, name, mimeType, size}`를 돌려준다.
    /// `uploads.ts:86-101`.
    pub fn commit(&mut self, owner_id: &str, params: &Value) -> RpcResult<Value> {
        let upload_id = field(params, "uploadId")?;
        let index = self.owned(owner_id, upload_id)?;
        let upload = self.active.remove(index);
        let digest: String = upload.hash.clone().finalize().iter().map(|b| format!("{b:02x}")).collect();
        if upload.received != upload.size || upload.sha256.as_deref() != Some(digest.as_str()) {
            rm_force(&upload.tmp_path)?;
            return Err(RpcError::new(-32013, "upload incomplete or sha256 mismatch"));
        }
        fs::rename(&upload.tmp_path, &upload.final_path).map_err(|e| io_err("이름 바꾸기", &upload.tmp_path, &e))?;
        Ok(json!({
            "uri": path_to_file_url(&upload.final_path),
            "path": upload.final_path.to_string_lossy(),
            "name": upload.name,
            "mimeType": upload.mime_type,
            "size": upload.size,
        }))
    }

    /// 연결이 닫힌 소유자의 진행 중 업로드를 모두 버리고 임시 파일을 지운다. `uploads.ts:103-108`.
    /// 원본은 삭제가 던지면 그 자리에서 멈춘다(남은 것은 그대로). 여기서도 첫 오류를 돌려주고 멈춘다.
    pub fn abort_owner(&mut self, owner_id: &str) -> RpcResult<()> {
        let mut i = 0;
        while let Some(upload) = self.active.get(i) {
            if upload.owner_id != owner_id {
                i += 1;
                continue;
            }
            rm_force(&upload.tmp_path)?;
            self.active.remove(i);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 끝나면 지워지는 시험용 디렉터리.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("gjc-mobile-uploads-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn begin_params(name: &str, data: &[u8]) -> Value {
        json!({ "sessionId": "sess-1", "name": name, "size": data.len(), "mimeType": "application/pdf", "sha256": sha_hex(data) })
    }

    fn code_of(result: RpcResult<Value>) -> (i64, bool, String) {
        match result {
            Ok(v) => panic!("오류여야 하는데 성공했다: {v}"),
            Err(e) => (e.code, e.acp, e.message),
        }
    }

    fn upload_id(v: &Value) -> String {
        v.get("uploadId").and_then(Value::as_str).unwrap_or_default().to_string()
    }

    /// 원본 시험 "files upload in verified chunks" (`bridge.test.ts:1342-1357`)의 업로드 부분.
    #[test]
    fn 조각_여러_개로_올리면_내용_경로_권한이_원본과_같다() {
        let tmp = TempDir::new("roundtrip");
        let mut store = UploadStore::new(tmp.0.join("uploads"));
        let data: Vec<u8> = (0..CHUNK_BYTES + 1234).map(|i| (i * 31 % 251) as u8).collect();
        let begun = store.begin("c1", &begin_params("../보고서 v2.pdf", &data)).unwrap();
        assert_eq!(begun.get("chunkBytes"), Some(&json!(CHUNK_BYTES)));
        assert_eq!(begun.as_object().unwrap().keys().collect::<Vec<_>>(), ["uploadId", "chunkBytes"]);
        let id = upload_id(&begun);
        assert_eq!(id.len(), 36);
        let mut offset = 0;
        let mut last = None;
        for piece in data.chunks(CHUNK_BYTES) {
            last = Some(store.chunk("c1", &json!({ "uploadId": id, "offset": offset, "data": base64_std(piece) })).unwrap());
            offset += piece.len();
        }
        assert_eq!(last, Some(json!({ "received": data.len() })));
        let session_dir = tmp.0.join("uploads").join("sess-1");
        assert_eq!(fs::metadata(&session_dir).unwrap().permissions().mode() & 0o777, 0o700);
        let tmp_name = fs::read_dir(&session_dir).unwrap().next().unwrap().unwrap().file_name().to_string_lossy().to_string();
        assert!(tmp_name.starts_with('.') && tmp_name.ends_with("-보고서 v2.pdf.part"), "임시 파일 이름: {tmp_name}");

        let stored = store.commit("c1", &json!({ "uploadId": id })).unwrap();
        assert_eq!(stored.as_object().unwrap().keys().collect::<Vec<_>>(), ["uri", "path", "name", "mimeType", "size"]);
        let path = stored["path"].as_str().unwrap();
        assert!(path.starts_with(tmp.0.join("uploads").to_str().unwrap()));
        assert!(path.ends_with("-보고서 v2.pdf"));
        assert_eq!(path, session_dir.join(format!("{}-보고서 v2.pdf", &id[..8])).to_str().unwrap());
        assert_eq!(fs::read(path).unwrap(), data);
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(stored["name"], "../보고서 v2.pdf");
        assert_eq!(stored["mimeType"], "application/pdf");
        assert_eq!(stored["size"], data.len());
        let uri = stored["uri"].as_str().unwrap();
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(uri.ends_with(&format!("{}-%EB%B3%B4%EA%B3%A0%EC%84%9C%20v2.pdf", &id[..8])), "{uri}");
        // 커밋 뒤 임시 파일은 없고 업로드 id는 더 못 쓴다.
        assert_eq!(fs::read_dir(&session_dir).unwrap().count(), 1);
        assert_eq!(code_of(store.commit("c1", &json!({ "uploadId": id }))), (-32014, true, "unknown upload".to_string()));
    }

    fn base64_std(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn mime_type이_없거나_거짓이면_기본값이고_참인_값은_그대로다() {
        let tmp = TempDir::new("mime");
        let mut store = UploadStore::new(&tmp.0);
        for (given, expected) in [(json!(null), json!("application/octet-stream")), (json!(""), json!("application/octet-stream")), (json!(7), json!(7))] {
            let mut p = begin_params("a.bin", b"x");
            p["mimeType"] = given;
            let id = upload_id(&store.begin("c", &p).unwrap());
            store.chunk("c", &json!({ "uploadId": id, "offset": 0, "data": "eA==" })).unwrap();
            assert_eq!(store.commit("c", &json!({ "uploadId": id })).unwrap()["mimeType"], expected);
        }
        let mut p = begin_params("a.bin", b"x");
        p.as_object_mut().unwrap().remove("mimeType");
        let id = upload_id(&store.begin("c", &p).unwrap());
        store.chunk("c", &json!({ "uploadId": id, "offset": 0, "data": "eA==" })).unwrap();
        assert_eq!(store.commit("c", &json!({ "uploadId": id })).unwrap()["mimeType"], "application/octet-stream");
    }

    /// 원본 시험 "uploads reject a bad hash, a wrong offset, oversize files and foreign owners" (`bridge.test.ts:1372-1386`).
    #[test]
    fn 한도_순서_소유자_해시_오류가_원본_코드로_난다() {
        let tmp = TempDir::new("errors");
        let mut store = UploadStore::new(&tmp.0);
        let zero = "0".repeat(64);
        let big = json!({ "sessionId": "s", "name": "big", "size": 26 * 1024 * 1024, "sha256": zero });
        assert_eq!(code_of(store.begin("a", &big)), (-32010, true, "file exceeds 26214400 bytes".to_string()));
        let bad_session = json!({ "sessionId": "../x", "name": "a", "size": 5, "sha256": zero });
        assert_eq!(code_of(store.begin("a", &bad_session)), (-32602, true, "invalid sessionId".to_string()));
        let ok = json!({ "sessionId": "s", "name": "a.txt", "size": 5, "sha256": zero });
        let id = upload_id(&store.begin("a", &ok).unwrap());
        let hello = base64_std(b"hello");
        assert_eq!(code_of(store.chunk("b", &json!({ "uploadId": id, "offset": 0, "data": hello }))), (-32014, true, "unknown upload".to_string()));
        assert_eq!(code_of(store.chunk("a", &json!({ "uploadId": id, "offset": 3, "data": hello }))), (-32011, true, "expected offset 0".to_string()));
        store.chunk("a", &json!({ "uploadId": id, "offset": 0, "data": hello })).unwrap();
        assert_eq!(code_of(store.commit("b", &json!({ "uploadId": id }))), (-32014, true, "unknown upload".to_string()));
        assert_eq!(code_of(store.commit("a", &json!({ "uploadId": id }))), (-32013, true, "upload incomplete or sha256 mismatch".to_string()));
        assert_eq!(fs::read_dir(tmp.0.join("s")).unwrap().count(), 0, "해시가 어긋나면 임시 파일이 지워져야 한다");
    }

    #[test]
    fn 크기가_다_차지_않은_커밋은_실패하고_업로드가_사라진다() {
        let tmp = TempDir::new("incomplete");
        let mut store = UploadStore::new(&tmp.0);
        let id = upload_id(&store.begin("a", &begin_params("a.txt", b"hello")).unwrap());
        store.chunk("a", &json!({ "uploadId": id, "offset": 0, "data": base64_std(b"hel") })).unwrap();
        assert_eq!(code_of(store.commit("a", &json!({ "uploadId": id }))).0, -32013);
        assert_eq!(code_of(store.chunk("a", &json!({ "uploadId": id, "offset": 3, "data": "bG8=" }))).0, -32014);
    }

    #[test]
    fn 크기_검증의_경계() {
        let tmp = TempDir::new("size");
        let mut store = UploadStore::new(&tmp.0);
        let zero = "0".repeat(64);
        let msg = "size must be a positive integer";
        for size in [json!(0), json!(-1), json!(1.5), json!("5"), json!(null), json!(9007199254740992u64)] {
            let p = json!({ "sessionId": "s", "name": "a", "size": size, "sha256": zero });
            assert_eq!(code_of(store.begin("a", &p)), (-32602, true, msg.to_string()), "size={size}");
        }
        let missing = json!({ "sessionId": "s", "name": "a", "sha256": zero });
        assert_eq!(code_of(store.begin("a", &missing)).0, -32602);
        // 정확히 한도면 통과하고, 1 넘으면 -32010. 5.0은 JS에서 정수 5다.
        let at_limit = json!({ "sessionId": "s", "name": "a", "size": 25 * 1024 * 1024, "sha256": zero });
        assert!(store.begin("a", &at_limit).is_ok());
        let over = json!({ "sessionId": "s", "name": "a", "size": 25 * 1024 * 1024 + 1, "sha256": zero });
        assert_eq!(code_of(store.begin("a", &over)).0, -32010);
        let float_five = serde_json::from_str::<Value>(r#"{"sessionId":"s","name":"a","size":5.0,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#).unwrap();
        assert!(store.begin("a", &float_five).is_ok());
    }

    #[test]
    fn sessionid와_sha256_형식_경계() {
        let tmp = TempDir::new("format");
        let mut store = UploadStore::new(&tmp.0);
        let zero = "0".repeat(64);
        let try_session = |store: &mut UploadStore, sid: Value| store.begin("a", &json!({ "sessionId": sid, "name": "a", "size": 1, "sha256": zero }));
        assert_eq!(code_of(try_session(&mut store, json!(""))).0, -32602);
        assert_eq!(code_of(try_session(&mut store, json!("a b"))).0, -32602);
        assert_eq!(code_of(try_session(&mut store, json!("a/b"))).0, -32602);
        assert_eq!(code_of(try_session(&mut store, json!("가"))).0, -32602);
        assert_eq!(code_of(try_session(&mut store, json!("a".repeat(129)))).0, -32602);
        assert!(try_session(&mut store, json!("a".repeat(128))).is_ok());
        assert!(try_session(&mut store, json!("A.b_c-1")).is_ok());
        // 숫자·없음은 문자열로 바뀌어 정규식은 통과하지만 path.join에서 TypeError(-32603, 일반 예외).
        let (code, acp, message) = code_of(try_session(&mut store, json!(5)));
        assert_eq!((code, acp), (-32603, false));
        assert!(message.contains("The \"path\" argument must be of type string"), "{message}");
        let no_session = json!({ "name": "a", "size": 1, "sha256": zero });
        let (code, acp, message) = code_of(store.begin("a", &no_session));
        assert_eq!((code, acp), (-32603, false));
        assert!(message.ends_with("Received undefined"), "{message}");

        let mut sha = |s: &str| store.begin("a", &json!({ "sessionId": "s", "name": "a", "size": 1, "sha256": s })).map(|_| ());
        let msg = "sha256 must be lowercase hex".to_string();
        assert_eq!(code_of(sha(&"A".repeat(64)).map(|()| Value::Null)), (-32602, true, msg.clone()));
        assert_eq!(code_of(sha(&"0".repeat(63)).map(|()| Value::Null)).0, -32602);
        assert_eq!(code_of(sha(&"0".repeat(65)).map(|()| Value::Null)).0, -32602);
        assert_eq!(code_of(sha(&format!("{}\n", "0".repeat(64))).map(|()| Value::Null)).0, -32602);
        assert_eq!(code_of(sha(&"g".repeat(64)).map(|()| Value::Null)).0, -32602);
    }

    #[test]
    fn 이름이_문자열이_아니거나_params가_null이면_일반_예외다() {
        let tmp = TempDir::new("types");
        let mut store = UploadStore::new(&tmp.0);
        let zero = "0".repeat(64);
        let (code, acp, message) = code_of(store.begin("a", &json!({ "sessionId": "s", "size": 1, "sha256": zero })));
        assert_eq!((code, acp), (-32603, false));
        assert!(message.contains("normalize"), "{message}");
        let (code, acp, _) = code_of(store.begin("a", &json!({ "sessionId": "s", "name": 5, "size": 1, "sha256": zero })));
        assert_eq!((code, acp), (-32603, false));
        for result in [store.begin("a", &Value::Null), store.chunk("a", &Value::Null), store.commit("a", &Value::Null)] {
            let (code, acp, message) = code_of(result);
            assert_eq!((code, acp), (-32603, false));
            assert!(message.starts_with("Cannot read properties of undefined"), "{message}");
        }
        // 객체가 아닌 params는 필드가 없는 것과 같다: chunk/commit은 -32014, begin은 sessionId "undefined"가 path.join에서 걸린다.
        assert_eq!(code_of(store.chunk("a", &json!([1, 2]))).0, -32014);
        assert_eq!(code_of(store.commit("a", &json!("x"))).0, -32014);
        assert_eq!(code_of(store.begin("a", &json!(7))).0, -32602); // size가 undefined
    }

    #[test]
    fn 조각_검증의_경계() {
        let tmp = TempDir::new("chunks");
        let mut store = UploadStore::new(&tmp.0);
        let data = vec![7u8; 10];
        let id = upload_id(&store.begin("a", &begin_params("a.bin", &data)).unwrap());
        let chunk = |store: &mut UploadStore, offset: Value, data: Value| store.chunk("a", &json!({ "uploadId": id, "offset": offset, "data": data }));
        // 오프셋이 숫자가 아니면 -32011.
        assert_eq!(code_of(chunk(&mut store, json!("0"), json!("Bw=="))), (-32011, true, "expected offset 0".to_string()));
        assert_eq!(code_of(chunk(&mut store, json!(null), json!("Bw=="))).0, -32011);
        // 0바이트 조각(빈 문자열, 알파벳 밖 글자뿐인 문자열)은 -32602.
        assert_eq!(code_of(chunk(&mut store, json!(0), json!(""))), (-32602, true, "chunk size out of range".to_string()));
        assert_eq!(code_of(chunk(&mut store, json!(0), json!("  \n"))).0, -32602);
        // data가 문자열도 배열도 아니면 일반 예외.
        let (code, acp, _) = code_of(chunk(&mut store, json!(0), json!(null)));
        assert_eq!((code, acp), (-32603, false));
        // 선언한 크기(10)보다 큰 조각은 -32012. 오류 뒤에도 받은 양은 그대로다.
        assert_eq!(code_of(chunk(&mut store, json!(0), json!(base64_std(&[1u8; 11])))), (-32012, true, "chunk exceeds declared size".to_string()));
        assert_eq!(chunk(&mut store, json!(0), json!(base64_std(&[1u8; 4]))).unwrap(), json!({ "received": 4 }));
        assert_eq!(code_of(chunk(&mut store, json!(0), json!("AQ=="))).2, "expected offset 4");
        assert_eq!(code_of(chunk(&mut store, json!(4), json!(base64_std(&[1u8; 7])))).0, -32012);
        // 숫자 배열은 바이트로 본다(Buffer.from(array)).
        assert_eq!(chunk(&mut store, json!(4), json!([1, 2, 257, -1, 3, 4])).unwrap(), json!({ "received": 10 }));
    }

    #[test]
    fn 조각_하나가_한도를_넘으면_거절한다() {
        let tmp = TempDir::new("bigchunk");
        let mut store = UploadStore::new(&tmp.0);
        let size = CHUNK_BYTES + 10;
        let id = upload_id(&store.begin("a", &json!({ "sessionId": "s", "name": "a", "size": size, "sha256": "0".repeat(64) })).unwrap());
        let over = base64_std(&vec![0u8; CHUNK_BYTES + 1]);
        assert_eq!(code_of(store.chunk("a", &json!({ "uploadId": id, "offset": 0, "data": over }))).0, -32602);
        let exact = base64_std(&vec![0u8; CHUNK_BYTES]);
        assert_eq!(store.chunk("a", &json!({ "uploadId": id, "offset": 0, "data": exact })).unwrap(), json!({ "received": CHUNK_BYTES }));
    }

    #[test]
    fn base64는_너그럽게_푼다() {
        let dec = |s: &str| buffer_from_base64(Some(&json!(s))).unwrap();
        assert_eq!(dec("aGVsbG8="), b"hello");
        assert_eq!(dec("aGVs\nbG8"), b"hello"); // 공백·개행과 패딩 생략
        assert_eq!(dec("-_8="), [0xfb, 0xff]); // URL 알파벳
        assert_eq!(dec("+/8="), [0xfb, 0xff]);
        assert_eq!(dec("YQ==YQ=="), b"a"); // '='에서 멈춘다
        assert_eq!(dec("Y"), b""); // 6비트만으로는 바이트가 안 된다
        assert_eq!(dec("a$b%c"), dec("abc"));
    }

    #[test]
    fn 소유자가_끊기면_임시_파일이_지워지고_남의_업로드는_남는다() {
        let tmp = TempDir::new("abort");
        let mut store = UploadStore::new(&tmp.0);
        let a1 = upload_id(&store.begin("a", &begin_params("one.txt", b"hello")).unwrap());
        let b1 = upload_id(&store.begin("b", &begin_params("two.txt", b"hello")).unwrap());
        let a2 = upload_id(&store.begin("a", &begin_params("three.txt", b"hello")).unwrap());
        store.chunk("a", &json!({ "uploadId": a1, "offset": 0, "data": base64_std(b"hel") })).unwrap();
        let dir = tmp.0.join("sess-1");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        store.abort_owner("a").unwrap();
        let left: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].ends_with("-two.txt.part"), "{left:?}");
        assert_eq!(code_of(store.chunk("a", &json!({ "uploadId": a2, "offset": 0, "data": "aA==" }))).0, -32014);
        // 남은 b의 업로드는 계속 쓸 수 있다.
        assert_eq!(store.chunk("b", &json!({ "uploadId": b1, "offset": 0, "data": base64_std(b"hello") })).unwrap(), json!({ "received": 5 }));
        assert!(store.commit("b", &json!({ "uploadId": b1 })).is_ok());
        // 이미 없는 소유자나 이미 지워진 임시 파일은 오류가 아니다.
        store.abort_owner("nobody").unwrap();
        let c1 = upload_id(&store.begin("c", &begin_params("four.txt", b"hello")).unwrap());
        let tmp_file = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_string_lossy().ends_with("-four.txt.part")).unwrap();
        fs::remove_file(tmp_file).unwrap();
        store.abort_owner("c").unwrap();
        assert_eq!(code_of(store.commit("c", &json!({ "uploadId": c1 }))).0, -32014);
    }

    #[test]
    fn 이름_정리_규칙의_경계() {
        assert_eq!(safe_file_name("../보고서 v2.pdf"), "보고서 v2.pdf");
        assert_eq!(safe_file_name("a/b/c.txt"), "c.txt");
        assert_eq!(safe_file_name("dir/sub///"), "sub");
        assert_eq!(safe_file_name("C:\\x\\y.txt"), "C__x_y.txt");
        assert_eq!(safe_file_name("a:b*c?d\"e<f>g|h"), "a_b_c_d_e_f_g_h");
        assert_eq!(safe_file_name("\tname\u{1f}"), "_name_");
        assert_eq!(safe_file_name("...hidden.txt"), "hidden.txt");
        assert_eq!(safe_file_name(".a.b"), "a.b");
        assert_eq!(safe_file_name(".."), "file");
        assert_eq!(safe_file_name(""), "file");
        assert_eq!(safe_file_name("/"), "file");
        assert_eq!(safe_file_name("   "), "file");
        assert_eq!(safe_file_name("  x y  "), "x y");
        assert_eq!(safe_file_name("\u{feff}a\u{a0}"), "a");
        assert_eq!(safe_file_name("a\u{85}"), "a\u{85}", "JS trim은 U+0085를 자르지 않는다");
        assert_eq!(safe_file_name(" .x"), "x", "공백을 자른 뒤 앞의 점을 뗀다");
        assert_eq!(safe_file_name(". x"), " x", "점을 뗀 뒤에는 다시 공백을 자르지 않는다");
    }

    /// 기대값은 원본 `safeFileName`(bun 1.4.0)이 낸 것이다(`fixtures/nfc-names.gen.ts`). NFD로 온 한글·라틴·그리스·키릴·가나,
    /// 결합 부호의 순서 바꾸기, 합성 제외 문자, 호환 문자(NFC가 건드리지 않는 것), 정규화 뒤 길이 자르기를 담는다.
    #[test]
    fn 이름의_nfc_정규화가_원본과_같다() {
        let cases: Vec<(String, String)> = serde_json::from_str(include_str!("../fixtures/nfc-names.json")).expect("픽스처");
        assert!(cases.len() >= 30, "픽스처 표본 {}개", cases.len());
        for (name, want) in &cases {
            assert_eq!(&safe_file_name(name), want, "입력 {:?}", name.escape_unicode().to_string());
        }
    }

    #[test]
    fn 이름_길이는_utf16_120단위로_자른다() {
        assert_eq!(safe_file_name(&"a".repeat(200)), "a".repeat(120));
        assert_eq!(safe_file_name(&"a".repeat(120)), "a".repeat(120));
        assert_eq!(safe_file_name(&"가".repeat(121)), "가".repeat(120));
        // 이모지는 2단위: 119 + 이모지(2)는 120을 넘어 앞 절반만 남고 U+FFFD가 된다.
        assert_eq!(safe_file_name(&format!("{}😀", "a".repeat(119))), format!("{}\u{fffd}", "a".repeat(119)));
        assert_eq!(safe_file_name(&format!("{}😀", "a".repeat(118))), format!("{}😀", "a".repeat(118)));
        assert_eq!(safe_file_name(&format!("{}😀b", "a".repeat(118))), format!("{}😀", "a".repeat(118)));
        // 앞뒤 공백은 자르기 전에 떼므로 120자 뒤의 공백은 잘려 나간다.
        assert_eq!(safe_file_name(&format!("{} z", "a".repeat(119))), format!("{} ", "a".repeat(119)));
    }

    #[test]
    fn 자모로_풀린_한글_이름은_음절로_합쳐진다() {
        // "한글.txt"를 NFD로: ᄒ ᅡ ᆫ ᄀ ᅳ ᆯ
        let nfd = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.txt";
        assert_eq!(safe_file_name(nfd), "한글.txt");
        assert_eq!(safe_file_name("\u{1100}\u{1161}"), "가");
        assert_eq!(safe_file_name("가\u{11a8}"), "각");
        assert_eq!(safe_file_name("각\u{11a8}"), "각\u{11a8}", "받침이 이미 있으면 합치지 않는다");
        assert_eq!(safe_file_name("\u{1161}"), "\u{1161}");
    }

    #[test]
    fn 파일_url은_경로를_퍼센트_인코딩한다() {
        assert_eq!(path_to_file_url(Path::new("/a/b c/d#e%f?g.txt")), "file:///a/b%20c/d%23e%25f%3Fg.txt");
        assert_eq!(path_to_file_url(Path::new("/x/한.txt")), "file:///x/%ED%95%9C.txt");
        assert_eq!(path_to_file_url(Path::new("/x/a'b[c].txt")), "file:///x/a'b[c].txt");
    }
}
