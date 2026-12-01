//! `multipart/form-data` 본문 만들기(채팅 창에 파일을 올릴 때)와 풀기(시험용 가짜 서버가 쓴다).
//!
//! 필드 이름과 파일 이름은 따옴표 안에 그대로 쓰되 `"`·줄바꿈만 `%22`·`%0D`·`%0A`로 바꾼다(브라우저가 폼을 보낼 때와 같은 방식).
//! 한글 파일 이름은 UTF-8 그대로 나간다.

/// 본문의 한 조각. `filename`이 있으면 파일이다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part<'a> {
    pub name: &'a str,
    pub filename: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub bytes: &'a [u8],
}

impl<'a> Part<'a> {
    /// 글 필드.
    pub fn field(name: &'a str, value: &'a str) -> Part<'a> {
        Part { name, filename: None, content_type: None, bytes: value.as_bytes() }
    }
}

/// [`decode`]가 돌려주는 조각.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

fn quoted(value: &str) -> String {
    value.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A")
}

fn unquoted(value: &str) -> String {
    value.replace("%22", "\"").replace("%0D", "\r").replace("%0A", "\n")
}

/// 본문을 만든다. `(Content-Type 헤더 값, 본문)`을 돌려준다.
pub fn encode(parts: &[Part<'_>]) -> Result<(String, Vec<u8>), String> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| format!("난수를 얻지 못했습니다: {e}"))?;
    let boundary = format!("gjc-bridge-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let mut body = Vec::with_capacity(parts.iter().map(|p| p.bytes.len() + 256).sum());
    for part in parts {
        let mut head = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"", quoted(part.name));
        if let Some(filename) = part.filename {
            head.push_str(&format!("; filename=\"{}\"", quoted(filename)));
        }
        if let Some(content_type) = part.content_type {
            head.push_str(&format!("\r\nContent-Type: {content_type}"));
        }
        head.push_str("\r\n\r\n");
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(part.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

/// `Content-Disposition` 값에서 `key="…"`의 값을 꺼낸다.
fn parameter(disposition: &str, key: &str) -> Option<String> {
    let marker = format!("{key}=\"");
    // `name=`이 `filename=`의 뒷부분과 겹치지 않게 앞이 `;`이나 공백인 것만 본다.
    let mut from = 0;
    while let Some(found) = disposition.get(from..)?.find(&marker).map(|i| i + from) {
        let at_edge = found == 0 || disposition.get(..found)?.ends_with([';', ' ']);
        let start = found + marker.len();
        if at_edge {
            let rest = disposition.get(start..)?;
            return Some(unquoted(rest.get(..rest.find('"')?)?));
        }
        from = start;
    }
    None
}

/// [`encode`]가 만든 모양의 본문을 푼다. `Content-Type` 헤더 값이 `multipart/form-data`가 아니거나 본문이 깨졌으면 `None`.
pub fn decode(content_type: &str, body: &[u8]) -> Option<Vec<Decoded>> {
    if !content_type.trim_start().to_ascii_lowercase().starts_with("multipart/form-data") {
        return None;
    }
    let boundary = content_type.split(';').filter_map(|p| p.trim().strip_prefix("boundary=")).next()?.trim_matches('"');
    let open = format!("--{boundary}");
    let next = format!("\r\n--{boundary}");
    let mut at = find(body, open.as_bytes(), 0)? + open.len();
    let mut parts = Vec::new();
    loop {
        if body.get(at..at + 2)? == b"--" {
            return Some(parts);
        }
        let head_start = at + 2;
        let head_end = find(body, b"\r\n\r\n", head_start)?;
        let head = std::str::from_utf8(body.get(head_start..head_end)?).ok()?;
        let content_start = head_end + 4;
        let content_end = find(body, next.as_bytes(), content_start)?;
        let header = |name: &str| head.split("\r\n").filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string());
        let disposition = header("content-disposition")?;
        parts.push(Decoded {
            name: parameter(&disposition, "name")?,
            filename: parameter(&disposition, "filename"),
            content_type: header("content-type"),
            bytes: body.get(content_start..content_end)?.to_vec(),
        });
        at = content_end + next.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 만든_본문을_풀면_그대로_나온다() {
        let binary: Vec<u8> = (0..=255u8).chain(*b"\r\n--gjc-bridge-").collect();
        let parts = [
            Part::field("payload_json", "{\"content\":\"가\"}"),
            Part { name: "files[0]", filename: Some("보고서 \"최종\".pdf"), content_type: Some("application/octet-stream"), bytes: &binary },
            Part { name: "files[1]", filename: Some("빈 파일.txt"), content_type: None, bytes: b"" },
        ];
        let (content_type, body) = encode(&parts).unwrap();
        let decoded = decode(&content_type, &body).expect("풀려야 한다");
        assert_eq!(decoded.len(), 3);
        for (want, got) in parts.iter().zip(&decoded) {
            assert_eq!((want.name, want.filename, want.content_type, want.bytes), (got.name.as_str(), got.filename.as_deref(), got.content_type.as_deref(), got.bytes.as_slice()));
        }
    }

    #[test]
    fn 이름의_따옴표와_줄바꿈은_헤더를_깨지_않는다() {
        let (_, body) = encode(&[Part { name: "f", filename: Some("a\"\r\nX-Evil: 1.txt"), content_type: None, bytes: b"x" }]).unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"a%22%0D%0AX-Evil: 1.txt\""), "{text}");
        assert!(!text.contains("\r\nX-Evil"));
    }

    #[test]
    fn 다른_형식의_본문은_풀지_않는다() {
        assert_eq!(decode("application/json", b"{}"), None);
        assert_eq!(decode("multipart/form-data; boundary=x", "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n잘린 본문".as_bytes()), None);
    }
}
