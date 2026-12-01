//! 세션 제목 생성(원본 `utils/title-generator.ts`, 자동 제목은 `input-controller.ts:maybeGenerateSessionTitle`, `/rename`은
//! `command-controller.ts:handleRenameCommand`).
//!
//! 대화형 모드만 부른다(원본의 호스트·print에는 호출처가 없다). 첫 프롬프트를 낼 때 숨은 모델 호출 하나로 제목을 받아 세션 헤더의
//! `title`/`titleSource: "auto"`에 적는다. 결과는 실행기의 `title` 채널로 돌아와 이벤트 루프(`runtime.rs`)가 첫 어시스턴트 메시지를
//! 적기 전이면 헤더에, 뒤면 `header_patch`로 적는다. 사용자가 정한 이름(`titleSource: "user"`)이 자동 제목을 이긴다.
//!
//! 원본과 다른 점: 비밀값 가리기(`secrets.enabled`)·cmux/herdr 창 제목 연동·`metadataResolver`(계정 메타데이터)는 옮기지 않았다.
//! 제목 모델은 `--model` 또는 `modelRoles.default`를 레지스트리에서 풀어 키가 있으면 쓰고, 없으면 현재 모델이다.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use gjc_agent::StreamFn;
use gjc_core::message::{AssistantContent, Message, UserContent, UserContentBlock};
use gjc_core::model::{Context, StreamOptions, ToolChoice, ToolSpec};
use gjc_core::{Cancel, Model, StopReason};
use gjc_session::{ModelRegistry, SessionManager, Settings};
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::runtime::Runtime;

/// `prompts/system/title-system.md`(끝 줄바꿈은 원본 `prompt.render`가 다듬는다).
const TITLE_SYSTEM_PROMPT: &str = "Generate a 3-6 word title for a coding session from the supplied user message or conversation digest. If multiple messages are supplied, identify the primary/current task from the digest, weighting the newest substantive message highest; do not assume the first message is the task. If one message is supplied, capture its main task or topic.\nOutput ONLY the title. No quotes or trailing punctuation.";
const MAX_TITLE_CONVERSATION_MESSAGES: usize = 6;
const MAX_TITLE_MESSAGE_CHARS: usize = 400;
const MAX_INPUT_CHARS: usize = 2000;
const TITLE_MAX_TOKENS: u64 = 30;
const REASONING_SAFE_MAX_TOKENS: u64 = 1024;
const SET_TITLE_TOOL_NAME: &str = "set_title";
const MAX_TITLE_CHARS: usize = 80;
const MAX_TITLE_WORDS: usize = 12;
const DEFAULT_TERMINAL_TITLE: &str = "GJC";

/// 제목 요청 하나의 결과(`title`이 없으면 실패).
pub struct TitleReply {
    pub session_id: String,
    pub title: Option<String>,
}

/// 실행기가 들고 있는 제목 생성 상태.
pub struct TitleState {
    /// `--model`(없으면 `modelRoles.default`가 제목 모델).
    pub model_override: Option<String>,
    pub tx: UnboundedSender<TitleReply>,
    pub rx: UnboundedReceiver<TitleReply>,
    /// 적용된 이름을 화면 쪽(`App::pump`)이 가져가는 칸.
    pub slot: Arc<Mutex<Option<String>>>,
    /// 요청이 떠 있는 세션 id(원본 `#autoTitleInFlightSessionId`).
    pub inflight: Option<String>,
}

impl TitleState {
    pub fn new(model_override: Option<String>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self { model_override, tx, rx, slot: Arc::default(), inflight: None }
    }

    /// 결과를 세션에 적는다(원본 `.then`: 세션이 바뀌었으면 버리고, 사용자 이름이 있으면 자동 제목은 적용되지 않는다).
    pub fn apply(&mut self, session: &mut Option<SessionManager>, reply: TitleReply) {
        if self.inflight.as_deref() == Some(reply.session_id.as_str()) {
            self.inflight = None;
        }
        let (Some(title), Some(s)) = (reply.title, session.as_mut()) else { return };
        if s.session_id() != reply.session_id || s.header().get("titleSource").and_then(serde_json::Value::as_str) == Some("user") {
            return;
        }
        let name = crate::host::sanitize_name(&title);
        if name.is_empty() {
            return;
        }
        match s.set_title(&name, "auto") {
            Ok(()) => *self.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name),
            Err(e) => eprintln!("Warning: failed to persist session title: {e}"),
        }
    }
}

/// 제목 요청에 필요한 값(실행기를 빌리지 않고 다른 작업으로 넘길 수 있게 복사해 둔다).
pub struct TitleJob {
    model: Model,
    api_key: Option<String>,
    stream_fn: StreamFn,
    paths: gjc_session::Paths,
    cwd: PathBuf,
    model_override: Option<String>,
}

impl Runtime {
    /// 원본 `maybeGenerateSessionTitle`의 조건을 모두 따진 뒤 첫 입력으로 제목 요청을 띄운다.
    /// 이름이 있거나, 같은 세션의 요청이 떠 있거나, `GJC_NO_TITLE`/`PI_NO_TITLE`이거나, 이미 사용자 메시지가 있으면 아무것도 하지 않는다.
    pub fn maybe_generate_title(&mut self, paths: &gjc_session::Paths, text: &str) {
        let Some(session_id) = self.session.as_ref().map(|s| s.session_id().to_string()) else { return };
        if self.session.as_ref().is_some_and(|s| s.title().is_some_and(|t| !t.is_empty())) || self.title.inflight.as_deref() == Some(session_id.as_str()) {
            return;
        }
        if ["GJC_NO_TITLE", "PI_NO_TITLE"].iter().any(|k| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0" && v != "false")) {
            return;
        }
        if self.history().iter().any(is_user_role) {
            return;
        }
        self.title.inflight = Some(session_id.clone());
        let job = self.title_job(paths);
        let tx = self.title.tx.clone();
        let input = prepare_outbound_text(text);
        tokio::spawn(async move {
            let title = job.generate(input).await;
            let _ = tx.send(TitleReply { session_id, title });
        });
    }

    pub fn title_job(&self, paths: &gjc_session::Paths) -> TitleJob {
        TitleJob {
            model: self.cfg.model.clone(),
            api_key: self.cfg.options.api_key.clone(),
            stream_fn: self.cfg.stream_fn.clone(),
            paths: paths.clone(),
            cwd: self.cwd().to_path_buf(),
            model_override: self.title.model_override.clone(),
        }
    }

    /// 쉴 때 도착한 제목 결과를 적용한다.
    pub fn drain_titles(&mut self) {
        while let Ok(reply) = self.title.rx.try_recv() {
            self.title.apply(&mut self.session, reply);
        }
    }

    /// 지금 세션 이름(원본 `getSessionName`).
    pub fn session_name(&self) -> Option<String> {
        self.session.as_ref().and_then(|s| s.title()).filter(|t| !t.is_empty()).map(str::to_string)
    }
}

impl TitleJob {
    /// 원본 `getTitleModel`: `default` 역할 모델(키가 있을 때), 없으면 현재 모델.
    fn pick(&self) -> (Model, Option<String>) {
        let settings = Settings::load(&self.paths, &self.cwd);
        let registry = ModelRegistry::load(&self.paths).ok();
        let picked = registry.as_ref().and_then(|r| {
            let pattern = self.model_override.as_deref().or_else(|| settings.default_model())?;
            let (model, _) = r.resolve(pattern).ok()?;
            let same = model.provider == self.model.provider && model.id == self.model.id;
            let key = if same { self.api_key.clone().or_else(|| r.api_key(&model)) } else { r.api_key(&model) };
            key.map(|k| (model, Some(k)))
        });
        picked.unwrap_or_else(|| (self.model.clone(), self.api_key.clone()))
    }

    /// `input`(이미 `<user-message>`로 감싼 글)으로 제목 하나를 받는다. 실패는 `None`.
    pub async fn generate(self, input: String) -> Option<String> {
        let this = Arc::new(self);
        let picker = this.clone();
        let (model, api_key) = tokio::task::spawn_blocking(move || picker.pick()).await.ok()?;
        api_key.as_ref()?;
        let max_tokens = if model.reasoning { TITLE_MAX_TOKENS.max(REASONING_SAFE_MAX_TOKENS) } else { TITLE_MAX_TOKENS };
        let context = Context {
            system_prompt: vec![TITLE_SYSTEM_PROMPT.to_string()],
            messages: vec![Message::user_text(input)],
            tools: Some(vec![set_title_tool()]),
        };
        let options = StreamOptions { api_key, max_tokens: Some(max_tokens), tool_choice: Some(ToolChoice::Named(SET_TITLE_TOOL_NAME)), ..StreamOptions::default() };
        let mut stream = (this.stream_fn)(&model, &context, &options, Cancel::new());
        let mut last = None;
        while let Some(event) = stream.next().await {
            if event.is_terminal() {
                last = event.into_final();
                break;
            }
        }
        let response = last?;
        if response.stop_reason == StopReason::Error {
            return None;
        }
        let title = extract_generated_title(&response.content);
        if title.is_empty() {
            return None;
        }
        Some(trim_title(&title))
    }
}

/// 원본 `message.role === "user"`: 이 구현에서 `attribution: "agent"`이거나 `custom`인 사용자 메시지는 원본에서는 custom 역할이다.
fn is_user_role(m: &Message) -> bool {
    matches!(m, Message::User(u) if u.custom.is_none() && u.attribution.as_deref() != Some("agent"))
}

fn set_title_tool() -> ToolSpec {
    ToolSpec {
        name: SET_TITLE_TOOL_NAME.to_string(),
        description: "Set the generated session title.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {"title": {"type": "string", "description": "A concise 3-6 word title for the session."}},
            "required": ["title"],
            "additionalProperties": false,
        }),
        custom_wire_name: None,
        custom_format: None,
    }
}

/// 원본 `.replace(/^["']|["']$/g, "").replace(/[.!?]$/, "")`.
fn trim_title(title: &str) -> String {
    let t = title.strip_prefix(['"', '\'']).unwrap_or(title);
    let t = t.strip_suffix(['"', '\'']).unwrap_or(t);
    t.strip_suffix(['.', '!', '?']).unwrap_or(t).to_string()
}

/// 원본 `extractGeneratedTitle`: `set_title` 호출의 인자, 없으면 제목처럼 보이는 글(80자·12단어 이하).
fn extract_generated_title(blocks: &[AssistantContent]) -> String {
    let mut text = String::new();
    for block in blocks {
        match block {
            AssistantContent::ToolCall(c) if c.name == SET_TITLE_TOOL_NAME => {
                return c.arguments.get("title").and_then(serde_json::Value::as_str).map(|t| t.trim().to_string()).unwrap_or_default();
            }
            AssistantContent::Text(t) => text.push_str(&t.text),
            _ => {}
        }
    }
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > MAX_TITLE_CHARS || trimmed.split_whitespace().count().max(1) > MAX_TITLE_WORDS {
        return String::new();
    }
    trimmed.to_string()
}

/// JS `String.slice(0, n)`은 UTF-16 단위다.
fn slice_utf16(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        used += ch.len_utf16();
        if used > n {
            break;
        }
        out.push(ch);
    }
    out
}

fn len_utf16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `prepareTitleOutboundText`: 2000자로 자르고(`…`) `<user-message>`로 감싼다.
pub fn prepare_outbound_text(first_message: &str) -> String {
    let body = if len_utf16(first_message) > MAX_INPUT_CHARS { format!("{}…", slice_utf16(first_message, MAX_INPUT_CHARS)) } else { first_message.to_string() };
    format!("<user-message>\n{body}\n</user-message>")
}

/// 원본 `buildConversationTitleInput`: 사용자 메시지 글만 추려(최대 6개, 첫 것 + 마지막 5개) 메시지당 400자로 자른 줄 모음.
pub fn build_conversation_input(messages: &[Message]) -> Option<String> {
    let mut texts: Vec<String> = Vec::new();
    for m in messages {
        if !is_user_role(m) {
            continue;
        }
        let Message::User(u) = m else { continue };
        let text = match &u.content {
            UserContent::Text(t) => t.clone(),
            UserContent::Blocks(blocks) => blocks.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n"),
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            texts.push(trimmed.to_string());
        }
    }
    if texts.is_empty() {
        return None;
    }
    let kept: Vec<String> = if texts.len() > MAX_TITLE_CONVERSATION_MESSAGES {
        let mut k = vec![texts[0].clone()];
        k.extend_from_slice(&texts[texts.len() - (MAX_TITLE_CONVERSATION_MESSAGES - 1)..]);
        k
    } else {
        texts
    };
    let n = kept.len();
    let max_chars = MAX_TITLE_MESSAGE_CHARS.min((MAX_INPUT_CHARS - (n - 1) - n) / n);
    Some(kept.iter().map(|m| if len_utf16(m) > max_chars { format!("{}…", slice_utf16(m, max_chars)) } else { m.clone() }).collect::<Vec<_>>().join("\n"))
}

/// 원본 `formatSessionTerminalTitle`: `GJC: <이름 또는 cwd 마지막 폴더>`.
pub fn terminal_title(session_name: Option<&str>, cwd: &Path) -> String {
    fn clean(v: &str) -> Option<String> {
        let s: String = v.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f..=0x9f)).collect();
        let s = s.trim().to_string();
        (!s.is_empty()).then_some(s)
    }
    let label = session_name.and_then(clean).or_else(|| cwd.file_name().and_then(|n| n.to_str()).and_then(clean));
    label.map_or_else(|| DEFAULT_TERMINAL_TITLE.to_string(), |l| format!("{DEFAULT_TERMINAL_TITLE}: {l}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 첫_입력은_user_message로_감싸고_2000자에서_자른다() {
        assert_eq!(prepare_outbound_text("안녕"), "<user-message>\n안녕\n</user-message>");
        let long = "a".repeat(2500);
        let out = prepare_outbound_text(&long);
        assert!(out.contains(&format!("{}…\n</user-message>", "a".repeat(2000))));
    }

    #[test]
    fn 제목_다듬기는_앞뒤_따옴표와_끝_문장부호_하나만_뺀다() {
        assert_eq!(trim_title("\"Fix the bug.\""), "Fix the bug");
        assert_eq!(trim_title("'Fix the bug'"), "Fix the bug");
        assert_eq!(trim_title("Fix the bug?"), "Fix the bug");
    }

    #[test]
    fn 도구_호출_없는_긴_글은_제목으로_받지_않는다() {
        let text = |s: &str| vec![AssistantContent::Text(gjc_core::TextContent { text: s.into(), text_signature: None })];
        assert_eq!(extract_generated_title(&text("  Short Title \n")), "Short Title");
        assert_eq!(extract_generated_title(&text(&"word ".repeat(13))), "");
        assert_eq!(extract_generated_title(&text(&"x".repeat(81))), "");
    }

    #[test]
    fn 대화_요약_입력은_사용자_글만_첫것과_마지막_다섯을_고른다() {
        assert_eq!(build_conversation_input(&[]), None);
        let msgs: Vec<Message> = (1..=8).map(|i| Message::user_text(format!("m{i}"))).collect();
        assert_eq!(build_conversation_input(&msgs).as_deref(), Some("m1\nm4\nm5\nm6\nm7\nm8"));
        let one = [Message::user_text("x".repeat(500))];
        assert_eq!(build_conversation_input(&one).unwrap().chars().count(), 401);
    }

    #[test]
    fn 터미널_제목은_이름_없으면_폴더_이름이다() {
        assert_eq!(terminal_title(Some("Hello"), Path::new("/a/b")), "GJC: Hello");
        assert_eq!(terminal_title(None, Path::new("/a/b")), "GJC: b");
        assert_eq!(terminal_title(None, Path::new("/")), "GJC");
    }
}
