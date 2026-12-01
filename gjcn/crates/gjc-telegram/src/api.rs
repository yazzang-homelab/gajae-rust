//! 텔레그램 Bot API 호출. 토큰은 주소 경로에만 들어가고 오류 문구에는 메서드 이름만 쓴다.

use gjc_bridge::multipart::{self, Part};
use gjc_bridge::outgoing::Outgoing;
use serde_json::{Value, json};
use std::time::Duration;

pub const API: &str = "https://api.telegram.org";
/// 새 소식을 기다리는 시간(초). 이 동안 텔레그램이 연결을 붙들고 있다.
const POLL_SECONDS: u64 = 25;

/// 올릴 수 있는 파일 한 개의 크기(Bot API `sendDocument`: 50 MB). 원본 `telegram_send` 도구의 한도는 50 MiB다(원본 `tools/telegram-send.ts:9`).
/// 텔레그램의 "MB"가 어느 쪽인지 실제 API로 확인하지 못해 작은 쪽을 쓴다.
pub const FILE_LIMIT: u64 = 50_000_000;
/// 사진으로 올릴 수 있는 크기(Bot API `sendPhoto`: 10 MB).
const PHOTO_LIMIT: usize = 10_000_000;
/// 사진·파일에 붙이는 설명의 길이 한도(글자 수).
const CAPTION_CHARS: usize = 1024;

/// 요청 본문.
enum Payload<'a> {
    Json(&'a Value),
    /// `(Content-Type, 내용)`.
    Form(&'a str, &'a [u8]),
}

/// 호출 실패. `code`는 텔레그램의 `error_code`(전송 실패면 0)다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub method: String,
    pub code: u64,
    pub description: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            0 => write!(f, "{}: {}", self.method, self.description),
            code => write!(f, "{}: {code} {}", self.method, self.description),
        }
    }
}

pub struct Api {
    agent: ureq::Agent,
    /// 긴 대기용. 기다리는 시간보다 넉넉한 제한 시간을 쓴다.
    poll_agent: ureq::Agent,
    /// 첨부 파일 받기용. 큰 파일을 받을 수 있게 제한 시간이 길고, 다른 곳으로 넘기는 답(리다이렉트)은 따르지 않는다.
    file_agent: ureq::Agent,
    root: String,
    /// 파일 내용을 받는 주소의 앞부분(`<base>/file/bot<token>`).
    file_root: String,
}

impl Api {
    pub fn new(token: &str, base: &str) -> Api {
        let build = |seconds: u64| ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(seconds)).build();
        let base = base.trim_end_matches('/');
        let file_agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(120)).redirects(0).build();
        Api { agent: build(20), poll_agent: build(POLL_SECONDS + 15), file_agent, root: format!("{base}/bot{token}"), file_root: format!("{base}/file/bot{token}") }
    }

    /// 대화에 붙어 온 파일의 내용을 받는다(`getFile`로 경로를 얻은 뒤 그 경로에서 받는다). 한도(20 MiB)를 넘으면 실패한다.
    /// 오류 문구에는 주소를 넣지 않는다(토큰이 들어 있다).
    pub fn download(&self, file_id: &str) -> Result<Vec<u8>, String> {
        let file = self.call("getFile", &json!({"file_id": file_id})).map_err(|e| e.to_string())?;
        let path = file.get("file_path").and_then(Value::as_str).filter(|p| safe_file_path(p)).ok_or("getFile: 답에 쓸 수 있는 file_path가 없습니다")?;
        match self.file_agent.get(&format!("{}/{path}", self.file_root)).call() {
            Ok(response) if response.status() == 200 => gjc_bridge::image::read_limited(response.into_reader()),
            Ok(response) => Err(format!("파일 받기: HTTP {}", response.status())),
            Err(ureq::Error::Status(code, _)) => Err(format!("파일 받기: HTTP {code}")),
            Err(ureq::Error::Transport(t)) => Err(format!("파일 받기: 전송 실패 ({})", t.kind())),
        }
    }

    /// 호출 한 번. 429면 `retry_after`만큼 쉬고 다시 한다(최대 4번).
    fn call_with(&self, agent: &ureq::Agent, method: &str, body: &Value) -> Result<Value, ApiError> {
        self.post(agent, method, &Payload::Json(body))
    }

    fn post(&self, agent: &ureq::Agent, method: &str, body: &Payload<'_>) -> Result<Value, ApiError> {
        let fail = |code: u64, description: String| ApiError { method: method.to_string(), code, description };
        for _ in 0..4 {
            let request = agent.post(&format!("{}/{method}", self.root));
            let sent = match body {
                Payload::Json(json) => request.send_json(json),
                Payload::Form(content_type, bytes) => request.set("Content-Type", content_type).send_bytes(bytes),
            };
            match sent {
                Ok(response) => {
                    let v = response.into_json::<Value>().map_err(|e| fail(0, format!("응답을 읽지 못했습니다: {e}")))?;
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(ureq::Error::Status(code, response)) => {
                    let v = response.into_json::<Value>().unwrap_or(Value::Null);
                    if code == 429 {
                        let wait = v.pointer("/parameters/retry_after").and_then(Value::as_f64).unwrap_or(1.0);
                        std::thread::sleep(Duration::from_secs_f64(wait.clamp(0.1, 30.0)));
                        continue;
                    }
                    return Err(fail(u64::from(code), v.get("description").and_then(Value::as_str).unwrap_or_default().to_string()));
                }
                Err(ureq::Error::Transport(t)) => return Err(fail(0, format!("전송 실패 ({})", t.kind()))),
            }
        }
        Err(fail(429, "속도 제한이 풀리지 않았습니다".to_string()))
    }

    fn call(&self, method: &str, body: &Value) -> Result<Value, ApiError> {
        self.call_with(&self.agent, method, body)
    }

    /// 봇의 사용자 이름.
    pub fn me(&self) -> Result<String, ApiError> {
        Ok(self.call("getMe", &json!({}))?.get("username").and_then(Value::as_str).unwrap_or("?").to_string())
    }

    /// 개인 대화에서 보이는 명령 목록을 등록한다.
    pub fn set_commands(&self, commands: &Value) -> Result<(), ApiError> {
        self.call("setMyCommands", &json!({"commands": commands, "scope": {"type": "all_private_chats"}})).map(|_| ())
    }

    /// `offset` 이후의 새 소식을 기다려 받는다(메시지와 버튼 누름만).
    pub fn updates(&self, offset: i64) -> Result<Vec<Value>, ApiError> {
        let body = json!({"offset": offset, "timeout": POLL_SECONDS, "allowed_updates": ["message", "callback_query"]});
        Ok(self.call_with(&self.poll_agent, "getUpdates", &body)?.as_array().cloned().unwrap_or_default())
    }

    /// 메시지를 보내고 그 메시지 id를 돌려준다. `body`에는 `text`와 필요하면 `parse_mode`·`reply_markup`이 있다.
    pub fn send(&self, chat: i64, body: &Value) -> Result<i64, ApiError> {
        let result = self.call("sendMessage", &with_chat(chat, body))?;
        result.get("message_id").and_then(Value::as_i64).ok_or_else(|| ApiError { method: "sendMessage".into(), code: 0, description: "응답에 message_id가 없습니다".into() })
    }

    /// 보낸 메시지를 고친다. 내용이 같아 고칠 것이 없다는 답은 성공으로 본다.
    pub fn edit(&self, chat: i64, message_id: i64, body: &Value) -> Result<(), ApiError> {
        let mut body = with_chat(chat, body);
        body["message_id"] = json!(message_id);
        match self.call("editMessageText", &body) {
            Err(e) if e.code == 400 && e.description.contains("message is not modified") => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// 버튼 누름에 답한다(누른 사람의 "불러오는 중" 표시를 끈다). `text`가 있으면 잠깐 보이는 알림으로 뜬다.
    pub fn answer_callback(&self, callback_id: &str, text: Option<&str>) -> Result<(), ApiError> {
        let mut body = json!({"callback_query_id": callback_id});
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        self.call("answerCallbackQuery", &body).map(|_| ())
    }

    /// `method`(`sendPhoto`, `sendDocument`)로 파일 하나를 올린다. 파일은 `field` 이름의 조각으로 싣는다.
    /// 큰 파일이 올라갈 시간을 주려고 제한 시간이 긴 쪽으로 보낸다.
    fn upload(&self, method: &str, field: &str, chat: i64, file: &Outgoing) -> Result<(), ApiError> {
        let chat = chat.to_string();
        let caption: Option<String> = file.caption.as_ref().map(|c| c.chars().take(CAPTION_CHARS).collect());
        let mut parts = vec![Part::field("chat_id", &chat)];
        if let Some(caption) = &caption {
            parts.push(Part::field("caption", caption));
        }
        parts.push(Part { name: field, filename: Some(&file.name), content_type: Some(file.mime.unwrap_or("application/octet-stream")), bytes: &file.bytes });
        let (content_type, body) = multipart::encode(&parts).map_err(|description| ApiError { method: method.to_string(), code: 0, description })?;
        self.post(&self.file_agent, method, &Payload::Form(&content_type, &body)).map(|_| ())
    }

    /// 파일 하나를 대화에 올린다. JPEG·PNG는 사진으로 올리고(원본 `sdk/bus/threaded-render.ts:109-113`), 그 밖의 것은 파일로 올린다.
    /// 텔레그램이 사진으로 받지 않으면(너무 크거나 길쭉한 그림) 파일로 다시 올린다.
    pub fn send_file(&self, chat: i64, file: &Outgoing) -> Result<(), ApiError> {
        if matches!(file.mime, Some("image/jpeg" | "image/png")) && file.bytes.len() <= PHOTO_LIMIT {
            match self.upload("sendPhoto", "photo", chat, file) {
                Err(e) if e.code == 400 => gjc_bridge::log("오류", &format!("사진으로 올리지 못해 파일로 올립니다: {e}")),
                other => return other,
            }
        }
        self.upload("sendDocument", "document", chat, file)
    }

    pub fn typing(&self, chat: i64) -> Result<(), ApiError> {
        self.call("sendChatAction", &json!({"chat_id": chat, "action": "typing"})).map(|_| ())
    }
}

/// `getFile`이 준 경로를 주소에 그대로 이어 붙여도 되는지. 위 폴더로 나가거나 다른 주소로 바뀔 수 있는 것은 안 된다.
fn safe_file_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(|part| part == ".." || part.is_empty()) && !path.contains(['?', '#', '\\', '\n', '\r', ' ']) && !path.contains("://")
}

fn with_chat(chat: i64, body: &Value) -> Value {
    let mut out = body.clone();
    out["chat_id"] = json!(chat);
    // 글 안의 주소마다 미리보기가 붙지 않게 한다.
    out["link_preview_options"] = json!({"is_disabled": true});
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 오류_문구에_토큰이_없다() {
        // 아무도 듣지 않는 포트로 보내 전송 실패를 만든다.
        let api = Api::new("123:SECRET", "http://127.0.0.1:9");
        let e = api.me().unwrap_err();
        let shown = e.to_string();
        assert!(shown.starts_with("getMe: 전송 실패"), "{shown}");
        assert!(!shown.contains("SECRET") && !shown.contains("127.0.0.1"), "{shown}");
    }

    #[test]
    fn 파일_경로는_아래로만_간다() {
        assert!(safe_file_path("photos/file_12.jpg"));
        assert!(safe_file_path("documents/화면.png"));
        for bad in ["", "/etc/passwd", "../bot123/getMe", "photos/../../x", "photos//x", "a?b=c", "a#b", "http://evil/x", "a b"] {
            assert!(!safe_file_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn 본문에_대화_id를_붙인다() {
        let out = with_chat(42, &json!({"text": "가"}));
        assert_eq!(out, json!({"text": "가", "chat_id": 42, "link_preview_options": {"is_disabled": true}}));
    }
}
