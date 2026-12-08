//! ACP 프롬프트 블록 → 호스트 `turn.prompt` 입력. 원본 `acpPromptPayload`(`acp-agent.ts` 1557)·`acpSkillInvocation`(1533)·
//! `isAcpProgressCommand`(1544)·`isAcpUnavailableSlashCommand`(433)의 이식.

use serde_json::Value;

/// 글과 직접 실을 이미지(`{data, mimeType}`).
pub struct Payload {
    pub text: String,
    pub images: Vec<(String, String)>,
}

/// 코드가 붙은 거절(원본 `AcpSdkAdapterError`).
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal { code, message: message.into() })
}

/// 원본 `acpPromptPayload`: 모든 블록을 버리지 않고 글·이미지로 바꾼다.
pub fn payload(blocks: &[Value]) -> Result<Payload, Refusal> {
    let mut text: Vec<String> = Vec::new();
    let mut images: Vec<(String, String)> = Vec::new();
    for block in blocks {
        let field = |key: &str| block.get(key).and_then(Value::as_str);
        match field("type").unwrap_or("") {
            "text" => text.push(field("text").unwrap_or("").to_string()),
            "image" => images.push((field("data").unwrap_or("").to_string(), field("mimeType").unwrap_or("").to_string())),
            "resource_link" => {
                let mut lines = vec![format!("[Resource: {}]", field("name").unwrap_or("")), format!("URI: {}", field("uri").unwrap_or(""))];
                if let Some(title) = field("title").filter(|t| !t.is_empty()) {
                    lines.push(format!("Title: {title}"));
                }
                if let Some(description) = field("description").filter(|d| !d.is_empty()) {
                    lines.push(description.to_string());
                }
                if let Some(mime) = field("mimeType").filter(|m| !m.is_empty()) {
                    lines.push(format!("MIME: {mime}"));
                }
                if let Some(size) = block.get("size").and_then(Value::as_f64) {
                    lines.push(format!("Size: {}", number_text(size)));
                }
                text.push(lines.join("\n"));
            }
            "resource" => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                let rf = |key: &str| resource.get(key).and_then(Value::as_str);
                if let Some(body) = rf("text") {
                    let mut lines = vec![format!("[Resource: {}]", rf("uri").unwrap_or(""))];
                    if let Some(mime) = rf("mimeType").filter(|m| !m.is_empty()) {
                        lines.push(format!("MIME: {mime}"));
                    }
                    lines.push(body.to_string());
                    text.push(lines.join("\n"));
                    continue;
                }
                let mime = rf("mimeType").unwrap_or("application/octet-stream");
                if !mime.starts_with("image/") {
                    return refuse("unsupported_content", format!("Unsupported embedded resource MIME type: {mime}"));
                }
                images.push((rf("blob").unwrap_or("").to_string(), mime.to_string()));
            }
            "audio" => return refuse("unsupported_content", "ACP audio prompts are not supported."),
            _ => return refuse("unsupported_content", "Unsupported ACP prompt content."),
        }
    }
    if text.is_empty() && images.is_empty() {
        return refuse("invalid_input", "Prompt must not be empty.");
    }
    Ok(Payload { text: text.join("\n"), images })
}

/// JS의 숫자 문자열 모양(정수는 소수점 없이).
fn number_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { n.to_string() }
}

fn single_text(blocks: &[Value]) -> Option<&str> {
    match blocks {
        [only] if only.get("type").and_then(Value::as_str) == Some("text") => only.get("text").and_then(Value::as_str),
        _ => None,
    }
}

/// 완전한 한 글 블록이 `/skill:<이름> [인자]`일 때만 스킬 호출이다.
pub fn skill_invocation(blocks: &[Value]) -> Option<(String, String)> {
    let text = single_text(blocks)?.trim();
    let rest = text.strip_prefix("/skill:")?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, args) = rest.split_at_checked(name_end)?;
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), args.trim().to_string()))
}

/// 원본 `isAcpProgressCommand`: `/progress`가 글 전체일 때만(인자가 붙으면 아니다).
pub fn is_progress(blocks: &[Value]) -> bool {
    single_text(blocks).is_some_and(|t| t.trim() == "/progress")
}

/// 원본 `isAcpUnavailableSlashCommand`: `/import-session`은 ACP에서 쓸 수 없다.
pub fn is_unavailable_slash(text: &str) -> bool {
    match text.strip_prefix("/import-session") {
        Some(rest) => rest.chars().next().is_none_or(|c| c.is_whitespace() || c == ':'),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 글_이미지_리소스를_원본_모양으로_합친다() {
        let blocks = vec![
            json!({"type": "text", "text": "본문"}),
            json!({"type": "image", "data": "QUJD", "mimeType": "image/png"}),
            json!({"type": "resource_link", "uri": "file:///x", "name": "x", "size": 12}),
            json!({"type": "resource", "resource": {"uri": "file:///y", "text": "내용", "mimeType": "text/plain"}}),
        ];
        let p = payload(&blocks).ok().unwrap();
        assert_eq!(p.text, "본문\n[Resource: x]\nURI: file:///x\nSize: 12\n[Resource: file:///y]\nMIME: text/plain\n내용");
        assert_eq!(p.images, vec![("QUJD".to_string(), "image/png".to_string())]);
    }

    #[test]
    fn 오디오와_빈_프롬프트와_이미지_아닌_바이너리는_거절한다() {
        assert_eq!(payload(&[json!({"type": "audio"})]).err().unwrap().code, "unsupported_content");
        assert_eq!(payload(&[]).err().unwrap().message, "Prompt must not be empty.");
        let blob = json!({"type": "resource", "resource": {"uri": "u", "blob": "AA", "mimeType": "application/pdf"}});
        assert_eq!(payload(&[blob]).err().unwrap().message, "Unsupported embedded resource MIME type: application/pdf");
    }

    #[test]
    fn 슬래시_명령_판별() {
        let one = |t: &str| vec![json!({"type": "text", "text": t})];
        assert_eq!(skill_invocation(&one("/skill:ralplan  계획 세워\n줘")), Some(("ralplan".into(), "계획 세워\n줘".into())));
        assert_eq!(skill_invocation(&one("/skill:")), None);
        assert_eq!(skill_invocation(&[json!({"type": "text", "text": "/skill:a"}), json!({"type": "text", "text": "b"})]), None);
        assert!(is_progress(&one(" /progress ")));
        assert!(!is_progress(&one("/progress x")));
        assert!(is_unavailable_slash("/import-session"));
        assert!(is_unavailable_slash("/import-session:x"));
        assert!(!is_unavailable_slash("/import-sessions"));
    }
}
