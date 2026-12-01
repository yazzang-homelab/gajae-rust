//! 디스코드 REST 호출. 토큰은 Authorization 헤더로만 나가고 오류 문구에 넣지 않는다.

use gjc_bridge::multipart::{self, Part};
use gjc_bridge::outgoing::Outgoing;
use serde_json::{Value, json};
use std::time::Duration;

pub const API: &str = "https://discord.com/api/v10";
const USER_AGENT: &str = "DiscordBot (https://github.com/yazzang-homelab/gajae-rust, 0.1)";

/// 올릴 수 있는 파일 한 개의 크기. 문서의 기본 한도이고(discord-api-docs `developers/reference.mdx`의 "Uploading Files": `20 MiB`),
/// 실제 DM에서 11 MiB는 올라가고 21 MiB는 413(`40005 Request entity too large`)으로 거절됐다(2026-11-11 실측).
pub const FILE_LIMIT: u64 = 20 * 1024 * 1024;
/// 메시지 하나에 붙일 수 있는 파일 수.
pub const FILES_PER_MESSAGE: usize = 10;
/// 첨부 설명(`description`)의 길이 한도(글자 수).
const DESCRIPTION_CHARS: usize = 1024;

/// 요청 본문.
enum Body<'a> {
    None,
    Json(&'a Value),
    /// `(Content-Type, 내용)`.
    Raw(&'a str, &'a [u8]),
}

/// 첨부 파일을 받아도 되는 주소의 앞부분(디스코드 CDN).
const CDN: [&str; 2] = ["https://cdn.discordapp.com/", "https://media.discordapp.net/"];

pub struct Rest {
    agent: ureq::Agent,
    /// 첨부 파일 받기용. 큰 파일을 받을 수 있게 제한 시간이 길고, 다른 곳으로 넘기는 답(리다이렉트)은 따르지 않는다.
    files: ureq::Agent,
    auth: String,
    base: String,
}

/// `url`이 받아도 되는 첨부 주소인지. 디스코드 CDN이거나, API 주소를 바꿨으면(시험) 그 주소와 같은 출처여야 한다.
fn allowed_source(url: &str, base: &str) -> bool {
    if CDN.iter().any(|prefix| url.starts_with(prefix)) {
        return true;
    }
    if base == API {
        return false;
    }
    // 출처 = `scheme://host[:port]`. 그 뒤에 `/`가 와야 같은 출처다(`http://a.b`와 `http://a.b.evil` 구분).
    let origin = base.split_once("://").map(|(scheme, rest)| format!("{scheme}://{}", rest.split('/').next().unwrap_or(rest)));
    origin.is_some_and(|origin| url.strip_prefix(origin.as_str()).is_some_and(|rest| rest.starts_with('/')))
}

/// 메시지 조회 한 쪽의 크기(디스코드의 상한).
pub const PAGE: usize = 100;

impl Rest {
    pub fn new(token: &str, base: &str) -> Rest {
        let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(20)).user_agent(USER_AGENT).build();
        let files = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(120)).redirects(0).user_agent(USER_AGENT).build();
        Rest { agent, files, auth: format!("Bot {token}"), base: base.trim_end_matches('/').to_string() }
    }

    /// DM에 붙어 온 파일의 내용을 받는다. 한도(20 MiB)를 넘으면 실패한다. 봇 토큰은 보내지 않는다(주소에 서명이 들어 있다).
    /// 오류 문구에는 주소를 넣지 않는다(서명이 들어 있다).
    pub fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        if !allowed_source(url, &self.base) {
            return Err("디스코드의 첨부 주소가 아님".into());
        }
        match self.files.get(url).call() {
            Ok(response) if response.status() == 200 => gjc_bridge::image::read_limited(response.into_reader()),
            Ok(response) => Err(format!("HTTP {}", response.status())),
            Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
            Err(ureq::Error::Transport(t)) => Err(format!("전송 실패 ({})", t.kind())),
        }
    }

    /// 요청 한 번. 429면 `retry_after`만큼 쉬고 다시 한다(최대 4번). 그 밖의 실패는 상태 코드와 디스코드의 `message`만 담아 돌려준다.
    /// 오류 문구에는 경로 대신 `label`을 쓴다(인터랙션 경로에는 일회용 토큰이 들어 있다).
    fn call_as(&self, label: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        self.request(&self.agent, label, method, path, &body.map_or(Body::None, Body::Json))
    }

    fn request(&self, agent: &ureq::Agent, label: &str, method: &str, path: &str, body: &Body<'_>) -> Result<Value, String> {
        for _ in 0..4 {
            let request = agent.request(method, &format!("{}{path}", self.base)).set("Authorization", &self.auth);
            let result = match body {
                Body::Json(b) => request.send_json(b),
                Body::Raw(content_type, bytes) => request.set("Content-Type", content_type).send_bytes(bytes),
                Body::None => request.call(),
            };
            match result {
                Ok(response) => {
                    if response.status() == 204 {
                        return Ok(Value::Null);
                    }
                    return response.into_json::<Value>().map_err(|e| format!("{label}: 응답을 읽지 못했습니다: {e}"));
                }
                Err(ureq::Error::Status(429, response)) => {
                    let wait = response.into_json::<Value>().ok().and_then(|v| v.get("retry_after").and_then(Value::as_f64)).unwrap_or(1.0);
                    std::thread::sleep(Duration::from_secs_f64(wait.clamp(0.1, 30.0)));
                }
                Err(ureq::Error::Status(code, response)) => {
                    let detail = response.into_json::<Value>().ok().map(|v| {
                        let message = v.get("message").and_then(Value::as_str).unwrap_or_default().to_string();
                        // 본문 검증 실패는 어느 필드가 틀렸는지가 `errors`에 있다.
                        match v.get("errors") {
                            Some(errors) => format!("{message} {}", errors.to_string().chars().take(300).collect::<String>()),
                            None => message,
                        }
                    });
                    return Err(format!("{label}: HTTP {code} {}", detail.unwrap_or_default()));
                }
                Err(ureq::Error::Transport(t)) => return Err(format!("{label}: 전송 실패 ({})", t.kind())),
            }
        }
        Err(format!("{label}: 속도 제한이 풀리지 않았습니다"))
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        self.call_as(&format!("{method} {path}"), method, path, body)
    }

    /// 봇 자신의 사용자 id.
    pub fn bot_user_id(&self) -> Result<String, String> {
        let me = self.call("GET", "/users/@me", None)?;
        me.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "GET /users/@me: id가 없습니다".to_string())
    }

    /// 사용자와의 DM 채널 id(없으면 만든다).
    pub fn dm_channel(&self, user_id: &str) -> Result<String, String> {
        let channel = self.call("POST", "/users/@me/channels", Some(&json!({"recipient_id": user_id})))?;
        channel.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "DM 채널 id가 없습니다".to_string())
    }

    /// 채널에서 `after` 뒤에 온 메시지를 한 쪽(가장 가까운 것부터 [`PAGE`]개까지) 받는다. `after`가 없으면 가장 최근 것 하나만 받는다.
    /// 오류 문구에는 채널 id를 넣지 않는다.
    pub fn messages_after(&self, channel_id: &str, after: Option<u64>) -> Result<Vec<Value>, String> {
        let query = match after {
            Some(id) => format!("after={id}&limit={PAGE}"),
            None => "limit=1".to_string(),
        };
        let page = self.call_as("DM 채널의 메시지 조회", "GET", &format!("/channels/{channel_id}/messages?{query}"), None)?;
        page.as_array().cloned().ok_or_else(|| "DM 채널의 메시지 조회: 목록이 아닙니다".to_string())
    }

    /// 메시지를 보낸다. 멘션은 모두 막는다(모델이 쓴 `@everyone` 등이 알림을 울리지 않게).
    pub fn send(&self, channel_id: &str, content: &str) -> Result<(), String> {
        self.call("POST", &format!("/channels/{channel_id}/messages"), Some(&json!({"content": content, "allowed_mentions": {"parse": []}}))).map(|_| ())
    }

    /// 파일을 붙인 메시지 하나를 보낸다([`FILES_PER_MESSAGE`]개까지). 본문은 `multipart/form-data`이고 멘션은 막는다.
    /// 파일 이름에 한글 등이 있으면 디스코드가 이름을 바꾸고 원래 이름을 제목(`title`)으로 보여 준다(실측).
    /// 큰 파일이 올라갈 시간을 주려고 제한 시간이 긴 쪽으로 보낸다.
    pub fn send_files(&self, channel_id: &str, files: &[Outgoing]) -> Result<(), String> {
        let attachments: Vec<Value> = files
            .iter()
            .enumerate()
            .map(|(id, file)| match &file.caption {
                Some(caption) => json!({"id": id, "filename": file.name, "description": caption.chars().take(DESCRIPTION_CHARS).collect::<String>()}),
                None => json!({"id": id, "filename": file.name}),
            })
            .collect();
        let payload = json!({"allowed_mentions": {"parse": []}, "attachments": attachments}).to_string();
        let names: Vec<String> = (0..files.len()).map(|id| format!("files[{id}]")).collect();
        let mut parts = vec![Part { name: "payload_json", filename: None, content_type: Some("application/json"), bytes: payload.as_bytes() }];
        for (name, file) in names.iter().zip(files) {
            parts.push(Part { name, filename: Some(&file.name), content_type: Some(file.mime.unwrap_or("application/octet-stream")), bytes: &file.bytes });
        }
        let (content_type, body) = multipart::encode(&parts)?;
        let path = format!("/channels/{channel_id}/messages");
        self.request(&self.files, &format!("POST {path}"), "POST", &path, &Body::Raw(&content_type, &body)).map(|_| ())
    }

    /// 임베드·컴포넌트가 있는 메시지를 보내고 메시지 id를 돌려준다. 멘션은 막는다.
    pub fn send_body(&self, channel_id: &str, body: &Value) -> Result<String, String> {
        let mut body = body.clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert("allowed_mentions".into(), json!({"parse": []}));
        }
        let sent = self.call("POST", &format!("/channels/{channel_id}/messages"), Some(&body))?;
        sent.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "보낸 메시지의 id가 없습니다".to_string())
    }

    /// 보낸 메시지를 고친다.
    pub fn edit_message(&self, channel_id: &str, message_id: &str, body: &Value) -> Result<(), String> {
        self.call("PATCH", &format!("/channels/{channel_id}/messages/{message_id}"), Some(body)).map(|_| ())
    }

    /// 이 봇의 애플리케이션 id.
    pub fn application_id(&self) -> Result<String, String> {
        let app = self.call("GET", "/applications/@me", None)?;
        app.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "GET /applications/@me: id가 없습니다".to_string())
    }

    /// 전역 슬래시 명령 목록을 통째로 바꾼다. 등록된 명령 수를 돌려준다.
    pub fn put_commands(&self, application_id: &str, definitions: &Value) -> Result<usize, String> {
        let registered = self.call("PUT", &format!("/applications/{application_id}/commands"), Some(definitions))?;
        Ok(registered.as_array().map_or(0, Vec::len))
    }

    /// 인터랙션에 답한다(3초 안에 해야 한다).
    pub fn interaction_respond(&self, interaction_id: &str, interaction_token: &str, body: &Value) -> Result<(), String> {
        self.call_as("인터랙션 응답", "POST", &format!("/interactions/{interaction_id}/{interaction_token}/callback"), Some(body)).map(|_| ())
    }

    /// 미뤄 둔 인터랙션 답(또는 컴포넌트가 달린 원래 메시지)을 고친다.
    pub fn interaction_edit(&self, application_id: &str, interaction_token: &str, body: &Value) -> Result<(), String> {
        self.call_as("인터랙션 답 고치기", "PATCH", &format!("/webhooks/{application_id}/{interaction_token}/messages/@original"), Some(body)).map(|_| ())
    }

    /// "입력 중" 표시(약 10초 유지).
    pub fn typing(&self, channel_id: &str) -> Result<(), String> {
        self.call("POST", &format!("/channels/{channel_id}/typing"), None).map(|_| ())
    }

    /// 게이트웨이 주소.
    pub fn gateway_url(&self) -> Result<String, String> {
        let v = self.call("GET", "/gateway/bot", None)?;
        v.get("url").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "게이트웨이 주소가 없습니다".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 첨부는_디스코드_주소에서만_받는다() {
        assert!(allowed_source("https://cdn.discordapp.com/attachments/1/2/a.png?ex=1&hm=2", API));
        assert!(allowed_source("https://media.discordapp.net/attachments/1/2/a.png", API));
        assert!(!allowed_source("http://cdn.discordapp.com/attachments/1/2/a.png", API), "https만");
        assert!(!allowed_source("https://cdn.discordapp.com.evil.example/a.png", API));
        assert!(!allowed_source("http://169.254.169.254/latest/meta-data", API));
        assert!(!allowed_source("http://127.0.0.1:9000/files/a.png", API), "API 주소를 바꾸지 않았으면 다른 곳은 안 된다");
        // 시험에서 API 주소를 바꾸면 그 출처도 받는다.
        assert!(allowed_source("http://127.0.0.1:9000/files/a.png", "http://127.0.0.1:9000/api/v10"));
        assert!(allowed_source("http://127.0.0.1:9000/files/a.png", "http://127.0.0.1:9000"));
        assert!(!allowed_source("http://127.0.0.1:90001/files/a.png", "http://127.0.0.1:9000/api/v10"), "포트가 다르면 다른 출처");
        assert!(!allowed_source("http://127.0.0.1:9000", "http://127.0.0.1:9000/api/v10"));
    }
}
