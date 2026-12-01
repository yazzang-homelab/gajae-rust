//! 허브가 쓰는 순수 함수와 상수. 원본 `bridge/src/hub.ts`의 클래스 밖 함수들(`hub.ts:30-94`, `hub.ts:237-261`, `hub.ts:1799-2063`).

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::rpc::RpcError;
use crate::state::{js_string, js_truthy};
use crate::util::utf16_len;

/// 턴이 끝났다는 버퍼 업데이트. `hub.ts:30`.
pub const TURN_END: &str = "x_gjcm_turn_end";
/// gjc ACP 프로세스가 죽었다는 버퍼 업데이트. `hub.ts:78`.
pub const AGENT_EXIT: &str = "x_gjcm_agent_exit";
/// 폰이 세션의 승인 모드를 바꿨을 때 내는 버퍼 업데이트. `hub.ts:80`.
pub const PERMISSION_MODE_UPDATE: &str = "x_gjcm_permission_mode";

/// 폰이 부를 수 있는 SDK 질의. 모두 gjc 연산 목록에서 ACP 처분이 generic_safe다. `hub.ts:38-56`.
pub const SDK_QUERIES: &[&str] = &[
    "context.get",
    "usage.get",
    "session.stats",
    "session.metadata",
    "session.last_assistant",
    "todo.list",
    "skill.list/state",
    "models.list/current",
    "queue.messages.list",
    "workflow.gates.list",
    "diff.list_files",
    "diff.list_hunks",
    "diff.read_hunk",
    "goal.list/get",
    "runtime.jobs.list",
    "extensions.list",
    "providers.list/active",
];

/// 폰이 부를 수 있는 SDK 제어. `session/prompt` 밖에서 턴을 시작하는 것(retry.*, turn.abort_and_prompt)은 뺐다: 허브가 그 턴의 끝을 보지 못한다. `hub.ts:57-77`.
pub const SDK_CONTROLS: &[&str] = &[
    "turn.steer",
    "turn.btw",
    "turn.follow_up",
    "compaction.run",
    "context.clear",
    "session.rename",
    "session.export_html",
    "mode.goal.operate",
    "model.set",
    "thinking.set",
    "service_tier.set",
    "queue.message.remove",
    "todo.replace",
    "ask.answer",
    "workflow.gate_answer",
    "workflow.plan_approve",
    "extension.set_enabled",
];

/// gjc가 죽은 attachment에 답하는 문구의 일부. `hub.ts:88`.
pub const STALE_ATTACHMENT: &str = "SDK session attachment is stale";
/// 돌기 전에 멈춘 프롬프트를 gjc가 실패시키는 문구(0.19.3, 0.20.0, 터미널이 호스트하는 세션). `hub.ts:94`.
pub const PREFLIGHT_CANCELLED: &str = "Prompt preflight was cancelled before execution";

/// 세션을 다시 열라는 오류 문구. `hub.ts:1234` 등.
pub const NOT_OPEN: &str = "Session is not open; call session.open first";

pub const CHANNEL_READS: usize = 4;
pub const CHANNEL_RETRY_MS: u64 = 1000;
/// 붙잡은 에코를 넘겨받았는지 보려고 스트리밍 중 대기열을 읽는 최소 간격. `hub.ts:282`.
pub const ECHO_LOOK_MS: u64 = 300;
/// 에코 뒤 이 시간이 지나 시작한 대기열 읽기에 프롬프트가 없어야 gjc가 이미 가져간 것으로 본다. `hub.ts:285`.
pub const ECHO_QUEUE_GRACE_MS: u64 = 1500;
pub const CONFIG_FLUSH_TIMEOUT_MS: u64 = 5000;
pub const INTERRUPT_SETTLE_TIMEOUT_MS: u64 = 10_000;
/// `session/close`는 기다리던 프롬프트를 16ms에 끝냈다(gjc 0.19.3, TUI 호스트). `hub.ts:1816`.
pub const RELEASE_SETTLE_TIMEOUT_MS: u64 = 5000;
/// 답 글 없이 끝난 턴의 답을 세션 호스트에 물을 때 기다리는 시간. 원본에 없다([`AnswerSeen`]).
pub const ANSWER_RECOVERY_TIMEOUT_MS: u64 = 3000;
pub const STUCK_TURN_CHECK_MS: u64 = 15_000;
/// 처음부터 여는 `session.open`은 버퍼 전체를 한 프레임으로 보내고, 폰은 32 MiB를 넘는 프레임에서 연결을 끊는다. `hub.ts:1824`.
pub const MAX_BUFFERED_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_BUFFERED_UPDATES: usize = 5000;
/// gjc ACP는 SDK 프레임이 256 KiB를 넘는 프롬프트를 거절한다. 여유를 두고 여기서 먼저 거절한다. `hub.ts:1833`.
pub const PROMPT_BYTES_LIMIT: usize = 256 * 1024 - 1024;
/// gjc `btw.ask`의 질문 한도. `hub.ts:1877`.
pub const BTW_ASK_QUESTION_BYTES: usize = 16 * 1024;

/// 승인 모드. `prompt`는 폰에 묻고, `allow`는 묻지 않고 돌리고, `deny`는 거절한다. `hub.ts:86-87`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Prompt,
    Allow,
    Deny,
}

impl PermissionMode {
    pub const ALL: [PermissionMode; 3] = [PermissionMode::Prompt, PermissionMode::Allow, PermissionMode::Deny];

    pub fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Prompt => "prompt",
            PermissionMode::Allow => "allow",
            PermissionMode::Deny => "deny",
        }
    }

    pub fn parse(text: &str) -> Option<PermissionMode> {
        PermissionMode::ALL.into_iter().find(|mode| mode.as_str() == text)
    }
}

/// gjc 대기열의 메시지. `hub.ts:287-291`.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    /// `steer` 또는 `followUp`.
    pub mode: String,
}

impl QueuedMessage {
    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "text": self.text, "mode": self.mode})
    }
}

/// 역할별 모델 지정 대상. gjc의 GJC_MODEL_ASSIGNMENT_TARGETS에서 `image`를 뺀 것. `hub.ts:1806-1812`.
pub const MODEL_ROLE_TARGETS: &[(&str, &str, &str)] = &[
    ("default", "기본", "modelRoles"),
    ("executor", "Executor", "task.agentModelOverrides"),
    ("architect", "Architect", "task.agentModelOverrides"),
    ("planner", "Planner", "task.agentModelOverrides"),
    ("critic", "Critic", "task.agentModelOverrides"),
];

/// 호스트가 `isStreaming` 없이 일하는 `gjcPhase`. `hub.ts:1826`.
pub fn host_busy_phase(phase: &str) -> bool {
    matches!(phase, "compacting" | "retrying")
}

/// 객체 속 값을 경로로 찾는다(`a?.b?.c`).
pub fn dig<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |at, key| at.get(key))
}

/// `page.items[0]`.
pub fn first_item(response: &Value) -> Option<&Value> {
    dig(response, &["page", "items"])?.get(0)
}

/// `permission.requests.list`의 항목. `hub.ts:226-231`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelRequest {
    pub id: String,
    pub tool_call_id: String,
    pub tool_call: Value,
    /// `optionId`·`name`·`kind`가 문자열인 것만.
    pub options: Vec<Value>,
}

/// `permission.requests.list`의 결과. `enabled`가 `false`일 때만 꺼진 것이다. `hub.ts:246-261`.
pub fn channel_requests(result: &Value) -> (bool, Vec<ChannelRequest>) {
    let enabled = result.get("enabled") != Some(&Value::Bool(false));
    let requests = result.get("requests").and_then(Value::as_array).map(|items| items.iter().filter_map(channel_request).collect()).unwrap_or_default();
    (enabled, requests)
}

fn channel_request(item: &Value) -> Option<ChannelRequest> {
    let id = item.get("id")?.as_str()?;
    let options = item.get("options")?.as_array()?;
    let tool_call = item.get("toolCall")?;
    let tool_call_id = tool_call.get("toolCallId")?.as_str()?;
    let options = options.iter().filter(|o| ["optionId", "name", "kind"].iter().all(|key| o.get(key).is_some_and(Value::is_string))).cloned().collect();
    Some(ChannelRequest { id: id.to_string(), tool_call_id: tool_call_id.to_string(), tool_call: tool_call.clone(), options })
}

/// 옵션 목록에서 `kind`가 맞는 첫 옵션의 `optionId`.
pub fn option_of_kind<'a>(options: &'a [Value], kinds: &[&str]) -> Option<&'a str> {
    options.iter().find(|o| o.get("kind").and_then(Value::as_str).is_some_and(|kind| kinds.contains(&kind)))?.get("optionId")?.as_str()
}

/// gjc 0.18은 ACP `mode` 옵션에 "plan"을 광고하지만 고르면 거절한다. 그 선택지를 빼고, 하나만 남으면 옵션째 뺀다. `hub.ts:1927-1934`.
pub fn supported_config_options(options: &[Value]) -> Vec<Value> {
    options
        .iter()
        .filter_map(|option| {
            let choices = match (option.get("id").and_then(Value::as_str), option.get("options").and_then(Value::as_array)) {
                (Some("mode"), Some(choices)) => choices,
                _ => return Some(option.clone()),
            };
            let kept: Vec<Value> = choices.iter().filter(|choice| choice.get("value").and_then(Value::as_str) != Some("plan")).cloned().collect();
            if kept.len() <= 1 {
                return None;
            }
            let mut copy = option.clone();
            if let Some(slot) = copy.get_mut("options") {
                *slot = Value::Array(kept);
            }
            Some(copy)
        })
        .collect()
}

/// gjc가 `user_message_chunk`로 되돌려 주는 프롬프트 블록. `hub.ts:279`.
#[derive(Debug, Clone, PartialEq)]
pub enum EchoBlock {
    Text(String),
    Image(String),
}

/// 프롬프트 블록 가운데 gjc가 에코하는 것(내용 있는 글, 이미지)을 순서대로. `hub.ts:1937-1944`.
pub fn echoed_blocks(prompt: &[Value]) -> Vec<EchoBlock> {
    prompt
        .iter()
        .filter_map(|block| match block.get("type").and_then(Value::as_str) {
            Some("image") => block.get("data").and_then(Value::as_str).map(|data| EchoBlock::Image(data.to_string())),
            Some("text") => block.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()).map(|text| EchoBlock::Text(text.to_string())),
            _ => None,
        })
        .collect()
}

/// 받은 `content`가 기다리던 블록인가. `hub.ts:1946-1950`.
pub fn same_block(expected: Option<&EchoBlock>, content: Option<&Value>) -> bool {
    let (Some(expected), Some(content)) = (expected, content) else { return false };
    let kind = content.get("type").and_then(Value::as_str);
    match expected {
        EchoBlock::Text(text) => kind == Some("text") && content.get("text").and_then(Value::as_str) == Some(text),
        EchoBlock::Image(data) => kind == Some("image") && content.get("data").and_then(Value::as_str) == Some(data),
    }
}

/// JS 템플릿 글에 넣은 값: 없는 값은 `undefined`.
fn interpolated(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".to_string(), js_string)
}

/// gjc 0.19.3이 대기열에 프롬프트를 올리는 글. 글 블록을 잇고, 파일 링크와 글 리소스를 글로 풀고, 글 없이 이미지만 있으면 "[Image]". `hub.ts:1956-1989`.
pub fn queue_text(prompt: &[Value]) -> String {
    let mut text: Vec<String> = Vec::new();
    let mut images = 0;
    for block in prompt {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push(t.to_string());
                }
            }
            Some("image") => images += 1,
            Some("resource_link") => {
                let mut lines = vec![format!("[Resource: {}]", interpolated(block.get("name"))), format!("URI: {}", interpolated(block.get("uri")))];
                if let Some(title) = block.get("title").filter(|v| js_truthy(v)) {
                    lines.push(format!("Title: {}", js_string(title)));
                }
                if let Some(description) = block.get("description").filter(|v| js_truthy(v)) {
                    lines.push(js_string(description));
                }
                if let Some(mime) = block.get("mimeType").filter(|v| js_truthy(v)) {
                    lines.push(format!("MIME: {}", js_string(mime)));
                }
                if let Some(size) = block.get("size").filter(|v| v.is_number()) {
                    lines.push(format!("Size: {}", js_string(size)));
                }
                text.push(lines.join("\n"));
            }
            Some("resource") => {
                let resource = block.get("resource");
                match resource.and_then(|r| r.get("text")).and_then(Value::as_str) {
                    Some(body) => {
                        let mut lines = vec![format!("[Resource: {}]", interpolated(resource.and_then(|r| r.get("uri"))))];
                        if let Some(mime) = resource.and_then(|r| r.get("mimeType")).filter(|v| js_truthy(v)) {
                            lines.push(format!("MIME: {}", js_string(mime)));
                        }
                        lines.push(body.to_string());
                        text.push(lines.join("\n"));
                    }
                    None => images += 1,
                }
            }
            _ => {}
        }
    }
    let joined = text.join("\n");
    let shown = if !joined.is_empty() {
        joined
    } else if images > 0 {
        "[Image]".to_string()
    } else {
        String::new()
    };
    shown.trim().to_string()
}

/// 프롬프트의 글 블록만 이은 것(첨부에는 글이 없다). `hub.ts:1992-1999`.
pub fn prompt_text(prompt: &[Value]) -> String {
    let parts: Vec<&str> = prompt.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect();
    parts.join("\n").trim().to_string()
}

/// 어디를 줄일지 알려 주는 한도 초과 오류. `hub.ts:1836-1847`.
pub fn prompt_too_large(prompt: &[Value], bytes: usize) -> RpcError {
    let text_bytes: usize = prompt.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).map(str::len).sum();
    let kib = |n: usize| n.div_ceil(1024);
    RpcError::with_data(
        -32602,
        format!("메시지가 {}KiB(글 {}KiB, 사진 등 {}KiB)라 gjc가 한 번에 받는 256KiB를 넘습니다. 글이나 사진을 줄이세요.", kib(bytes), kib(text_bytes), kib(bytes.saturating_sub(text_bytes))),
        json!({"code": "prompt_too_large", "bytes": bytes, "limit": PROMPT_BYTES_LIMIT}),
    )
}

/// gjc 모델 선택자(`provider/model[:thinking]`)인가. 원본 정규식 `/^[\w.@-]+(\/[\w.@:+-]+)+$/`. `hub.ts:1848`.
pub fn is_model_selector(text: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut parts = text.split('/');
    let Some(provider) = parts.next() else { return false };
    if provider.is_empty() || !provider.chars().all(|c| word(c) || ".@-".contains(c)) {
        return false;
    }
    let mut segments = 0;
    for part in parts {
        if part.is_empty() || !part.chars().all(|c| word(c) || ".@:+-".contains(c)) {
            return false;
        }
        segments += 1;
    }
    segments > 0
}

/// 에이전트의 전역 `config.yml`. 없으면 빈 객체, 객체가 아니면 빈 객체, YAML이 깨졌으면 오류(원본은 `Bun.YAML.parse`의 예외). `hub.ts:1856-1865`.
pub fn read_agent_config(agent_dir: &Path) -> Result<Map<String, Value>, RpcError> {
    let Ok(text) = std::fs::read_to_string(agent_dir.join("config.yml")) else { return Ok(Map::new()) };
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_yaml_ng::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Ok(Map::new()),
        Err(error) => Err(RpcError::plain(format!("config.yml을 읽지 못했습니다: {error}"))),
    }
}

/// 켜져 있는 모델 프로필 이름. `hub.ts:1867-1870`.
pub fn active_model_profile(config: &Map<String, Value>) -> Option<String> {
    config.get("modelProfile")?.get("default")?.as_str().filter(|name| !name.is_empty()).map(str::to_string)
}

/// 설정에서 한 역할 대상의 지정 표(`modelRoles` 또는 `task.agentModelOverrides`).
pub fn role_table<'a>(config: &'a Map<String, Value>, settings_path: &str) -> Option<&'a Map<String, Value>> {
    let table = if settings_path == "modelRoles" { config.get("modelRoles") } else { config.get("task").and_then(|task| task.get("agentModelOverrides")) };
    table?.as_object()
}

/// 폰의 `/btw` 이력 한 쌍. `hub.ts:1879-1882`.
#[derive(Debug, Clone, PartialEq)]
pub struct BtwExchange {
    pub question: String,
    pub answer: String,
}

/// 폰이 보낸 답 달린 `/btw` 이력. 모양이 틀린 항목은 뺀다. `hub.ts:1888-1893`.
pub fn btw_exchanges(value: Option<&Value>) -> Vec<BtwExchange> {
    let Some(items) = value.and_then(Value::as_array) else { return Vec::new() };
    items
        .iter()
        .filter_map(|entry| Some(BtwExchange { question: entry.get("question")?.as_str()?.to_string(), answer: entry.get("answer")?.as_str()?.to_string() }))
        .collect()
}

/// `exchanges`를 버리는 `btw.ask`에 보낼 질문: 답 달린 이력을 앞에 인용하되, 한도에 들도록 오래된 것부터 뺀다.
/// 혼자서 한도를 넘는 질문과 빈 질문은 그대로 보낸다(gjc가 `invalid_input`으로 거절한다). `hub.ts:1900-1912`.
pub fn fold_btw_exchanges(question: &str, exchanges: &[BtwExchange]) -> String {
    if question.trim().is_empty() {
        return question.to_string();
    }
    for start in 0..exchanges.len() {
        let history: Vec<String> = exchanges.iter().skip(start).map(|e| format!("Q: {}\nA: {}", e.question, e.answer)).collect();
        let folded = format!("Earlier questions and answers in this side chat, oldest first:\n\n{}\n\nCurrent question: {question}", history.join("\n\n"));
        if folded.len() <= BTW_ASK_QUESTION_BYTES {
            return folded;
        }
    }
    question.to_string()
}

/// `context.get`은 시스템 프롬프트 전체(약 40KB)를 싣는다. 폰에는 크기만 준다. `hub.ts:1915-1920`.
pub fn without_system_prompt(item: &Value) -> Value {
    let Some(object) = item.as_object().filter(|o| o.contains_key("systemPrompt")) else { return item.clone() };
    let mut rest = Map::new();
    let mut chars = 0;
    for (key, value) in object {
        if key == "systemPrompt" {
            chars = match value {
                Value::Array(parts) => parts.iter().map(|part| utf16_len(&js_string(part))).sum(),
                Value::Null => 0,
                other => utf16_len(&js_string(other)),
            };
        } else {
            rest.insert(key.clone(), value.clone());
        }
    }
    rest.insert("systemPromptChars".into(), Value::from(chars));
    Value::Object(rest)
}

/// `session.stats` 항목들의 `output` 합. 측정된 모양은 `{items:[{input, output, cacheRead, ...}]}`. `hub.ts:2015-2024`.
pub fn output_tokens(stats: &Value) -> Option<f64> {
    let items = stats.get("items")?.as_array()?;
    let mut total: Option<f64> = None;
    for item in items {
        if let Some(output) = item.get("output").and_then(Value::as_f64).filter(|n| n.is_finite()) {
            total = Some(total.unwrap_or(0.0) + output);
        }
    }
    total
}

/// `queue.messages.list` 항목들. 측정된 모양은 `{items:[{id, text, mode: "steer"|"followUp", label}]}`. `hub.ts:2037-2046`.
pub fn queued_messages(result: &Value) -> Vec<QueuedMessage> {
    let Some(items) = result.get("items").and_then(Value::as_array) else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| {
            let mode = item.get("mode")?.as_str().filter(|mode| matches!(*mode, "steer" | "followUp"))?;
            Some(QueuedMessage { id: item.get("id")?.as_str()?.to_string(), text: item.get("text")?.as_str()?.to_string(), mode: mode.to_string() })
        })
        .collect()
}

/// 터미널에서 시작한 턴(또는 그 뒤에 이어진 폰 메시지)은 앱에서 멈출 수 없다. `hub.ts:2001-2004`.
pub fn host_turn_stop(phone_turn: bool) -> RpcError {
    let what = if phone_turn { "보낸 메시지는 터미널에서 시작한 턴에 이어져 있어" } else { "터미널에서 시작한 턴은" };
    RpcError::with_data(-32004, format!("{what} 앱에서 멈출 수 없습니다. 터미널에서 Esc로 멈추세요."), json!({"code": "host_turn"}))
}

/// `hub.ts:2006-2008`.
pub fn no_pending_steer() -> RpcError {
    RpcError::with_data(-32005, "대기 중인 끼어들기 메시지가 없습니다. 이미 전달됐습니다.", json!({"code": "no_pending_steer"}))
}

/// `hub.ts:2048-2054`.
pub fn is_directory(dir: &str) -> bool {
    std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
}

/// 마지막 사용자 메시지 뒤로 세션이 낸 것. 원본에 없다(`hub`의 "원본과 다른 점").
///
/// gjc 0.20.0은 옮겨진 세션(`/move`, `session.cwd.move`)의 턴에서 답 글·생각·도구 호출을 보내지 않는다(실측,
/// `appclone/tui-sdk-findings.md` F17). 그런 턴을 알아보고([`AnswerSeen::silent`]), 세션 호스트에 물어 얻은
/// 마지막 답 글이 이 턴의 것인지 가린다([`AnswerSeen::is_new`]).
#[derive(Debug, Default)]
pub struct AnswerSeen {
    /// 마지막 사용자 메시지 뒤의 답 글.
    current: String,
    /// 그 앞의 답 글(답 글이 있던 가장 가까운 턴의 것).
    previous: String,
    /// 마지막 사용자 메시지 뒤에 답 글 말고 다른 것(생각, 도구 호출)이 왔는가.
    worked: bool,
}

impl AnswerSeen {
    /// 버퍼에 들어가는 업데이트마다 부른다(다시 올릴 때의 재생분도).
    pub fn update(&mut self, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("user_message_chunk") => {
                // 블록이 여럿인 메시지는 이 업데이트가 잇달아 온다. 답 글이 있을 때만 앞의 것으로 넘긴다.
                if !self.current.is_empty() {
                    self.previous = std::mem::take(&mut self.current);
                }
                self.worked = false;
            }
            Some("agent_message_chunk") => {
                if let Some(text) = update.get("content").and_then(|content| content.get("text")).and_then(Value::as_str) {
                    self.current.push_str(text);
                }
            }
            Some("agent_thought_chunk" | "tool_call" | "tool_call_update") => self.worked = true,
            _ => {}
        }
    }

    /// 마지막 사용자 메시지 뒤로 세션이 아무것도 내지 않았다.
    pub fn silent(&self) -> bool {
        self.current.is_empty() && !self.worked
    }

    /// 세션 호스트가 준 마지막 답 글(`session.last_assistant`)이 앞서 본 답과 다른 새 글인가.
    ///
    /// 그 조회는 글이 있는 가장 최근 assistant 메시지를 준다(`session-runtime.ts:2380-2392`). 글 없이 끝난 턴이면 앞 턴의
    /// 답이 온다. 그래서 앞서 본 답 글이 그 글로 끝나면 새 글이 아니다. 호스트는 글 블록을 줄바꿈으로 잇고 흐름으로 온 글은
    /// 그대로 이어 붙으므로 공백은 빼고 견준다. 잇단 두 턴의 답이 글자까지 같으면 뒤의 것을 놓친다.
    pub fn is_new(&self, text: &str) -> bool {
        let squeeze = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let text = squeeze(text);
        !text.is_empty() && !squeeze(&self.previous).ends_with(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(updates: &[Value]) -> AnswerSeen {
        let mut answer = AnswerSeen::default();
        for update in updates {
            answer.update(update);
        }
        answer
    }
    fn said(kind: &str, text: &str) -> Value {
        json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
    }

    #[test]
    fn 답_글_없이_끝난_턴을_알아본다() {
        assert!(seen(&[]).silent(), "아무것도 오지 않았다");
        assert!(seen(&[said("user_message_chunk", "물음")]).silent(), "사용자 메시지만 왔다");
        assert!(!seen(&[said("user_message_chunk", "물음"), said("agent_message_chunk", "답")]).silent());
        assert!(!seen(&[said("user_message_chunk", "물음"), said("agent_thought_chunk", "생각")]).silent(), "생각만 한 턴은 조용한 턴이 아니다");
        assert!(!seen(&[said("user_message_chunk", "물음"), json!({"sessionUpdate": "tool_call", "toolCallId": "t1"})]).silent(), "도구만 부른 턴도 아니다");
        // 앞 턴에 답이 있었어도 새 사용자 메시지 뒤로 온 것이 없으면 조용한 턴이다. 상태 알림은 세지 않는다.
        let quiet = [said("user_message_chunk", "하나"), said("agent_message_chunk", "답"), said("user_message_chunk", "둘"), json!({"sessionUpdate": "session_info_update"})];
        assert!(seen(&quiet).silent());
    }

    #[test]
    fn 호스트가_준_답이_앞_턴의_것이면_새_글이_아니다() {
        let turn = [said("user_message_chunk", "하나"), said("agent_message_chunk", "첫 "), said("agent_message_chunk", "답"), said("user_message_chunk", "둘")];
        let answer = seen(&turn);
        assert!(answer.is_new("둘째 답"));
        assert!(!answer.is_new("첫 답"), "앞 턴의 답이 그대로 왔다");
        assert!(!answer.is_new(" 첫\n답\n"), "공백은 빼고 견준다");
        assert!(!answer.is_new("답"), "앞 턴의 마지막 메시지만 와도 앞 턴의 것이다");
        assert!(!answer.is_new("  \n"), "빈 글은 싣지 않는다");
        assert!(seen(&[]).is_new("답"), "앞서 본 답이 없으면 새 글이다");
        // 블록이 여럿인 사용자 메시지는 앞 턴의 답을 지우지 않는다.
        let blocks = [said("user_message_chunk", "하나"), said("agent_message_chunk", "첫 답"), said("user_message_chunk", "둘"), said("user_message_chunk", "사진")];
        assert!(!seen(&blocks).is_new("첫 답"));
        // 되찾아 실은 답은 다음 턴에서 앞 턴의 답이 된다.
        let recovered = [said("user_message_chunk", "하나"), said("agent_message_chunk", "되찾은 답"), said("user_message_chunk", "둘")];
        assert!(!seen(&recovered).is_new("되찾은 답"));
    }

    #[test]
    fn 출력_토큰은_유한한_수만_더하고_없으면_없다() {
        // 원본 throughput.test.ts의 outputTokens 사례.
        assert_eq!(output_tokens(&json!({"items": [{"input": 3, "output": 120}, {"output": 30}]})), Some(150.0));
        assert_eq!(output_tokens(&json!({"items": [{"input": 3}]})), None);
        assert_eq!(output_tokens(&json!({"items": []})), None);
        assert_eq!(output_tokens(&json!({})), None);
        assert_eq!(output_tokens(&Value::Null), None);
        assert_eq!(output_tokens(&json!({"items": [{"output": "12"}, null, {"output": 0}]})), Some(0.0));
    }

    #[test]
    fn 모드_옵션에서_plan을_빼고_하나만_남으면_옵션째_뺀다() {
        let mode = |values: &[&str]| json!({"id": "mode", "name": "Mode", "options": values.iter().map(|v| json!({"value": v})).collect::<Vec<_>>(), "currentValue": "default"});
        let other = json!({"id": "model", "options": [{"value": "plan"}]});
        let kept = supported_config_options(&[mode(&["default", "plan", "auto"]), other.clone()]);
        assert_eq!(kept, vec![mode(&["default", "auto"]), other.clone()]);
        assert_eq!(serde_json::to_string(&kept[0]).unwrap(), r#"{"id":"mode","name":"Mode","options":[{"value":"default"},{"value":"auto"}],"currentValue":"default"}"#, "키 순서가 그대로다");
        assert_eq!(supported_config_options(&[mode(&["default", "plan"]), other.clone()]), vec![other]);
        let odd = json!({"id": "mode", "options": "x"});
        assert_eq!(supported_config_options(&[odd.clone(), json!(3)]), vec![odd, json!(3)], "모양이 다른 것은 그대로 둔다");
    }

    #[test]
    fn 대기열_글은_gjc가_올리는_모양을_따른다() {
        assert_eq!(queue_text(&[json!({"type": "text", "text": " 안녕 "}), json!({"type": "text", "text": "둘째"})]), "안녕 \n둘째");
        assert_eq!(queue_text(&[json!({"type": "image", "data": "AA"})]), "[Image]");
        assert_eq!(queue_text(&[json!({"type": "image", "data": "AA"}), json!({"type": "text", "text": "사진"})]), "사진");
        assert_eq!(queue_text(&[json!({"type": "resource", "resource": {"uri": "file:///a", "blob": "AA"}})]), "[Image]", "글 없는 리소스는 이미지로 센다");
        assert_eq!(
            queue_text(&[json!({"type": "resource_link", "name": "a.txt", "uri": "file:///a.txt", "title": "", "description": "설명", "mimeType": "text/plain", "size": 12})]),
            "[Resource: a.txt]\nURI: file:///a.txt\n설명\nMIME: text/plain\nSize: 12"
        );
        assert_eq!(queue_text(&[json!({"type": "resource_link"})]), "[Resource: undefined]\nURI: undefined");
        assert_eq!(queue_text(&[json!({"type": "resource", "resource": {"uri": "u", "mimeType": "text/x", "text": "본문"}})]), "[Resource: u]\nMIME: text/x\n본문");
        assert_eq!(queue_text(&[json!(null), json!({"type": "other"})]), "");
        assert_eq!(prompt_text(&[json!({"type": "image"}), json!({"type": "text", "text": "가"}), json!({"type": "text", "text": 3}), json!({"type": "text", "text": "나 "})]), "가\n나");
    }

    #[test]
    fn 에코_블록은_내용_있는_글과_이미지만_순서대로다() {
        let blocks = echoed_blocks(&[json!({"type": "text", "text": ""}), json!({"type": "image", "data": "AA"}), json!({"type": "text", "text": "글"}), json!({"type": "resource_link"})]);
        assert_eq!(blocks, vec![EchoBlock::Image("AA".into()), EchoBlock::Text("글".into())]);
        assert!(same_block(blocks.first(), Some(&json!({"type": "image", "data": "AA", "mimeType": "image/png"}))));
        assert!(!same_block(blocks.first(), Some(&json!({"type": "text", "text": "AA"}))));
        assert!(!same_block(blocks.get(1), Some(&json!({"type": "text", "text": "글 "}))));
        assert!(!same_block(None, Some(&json!({"type": "text", "text": "글"}))) && !same_block(blocks.first(), None));
    }

    #[test]
    fn btw_이력은_한도에_들_때까지_오래된_것부터_뺀다() {
        let ex = |q: &str, a: &str| BtwExchange { question: q.into(), answer: a.into() };
        assert_eq!(fold_btw_exchanges("  ", &[ex("q", "a")]), "  ", "빈 질문은 꾸미지 않는다");
        assert_eq!(fold_btw_exchanges("지금?", &[]), "지금?");
        assert_eq!(
            fold_btw_exchanges("지금?", &[ex("처음", "답1"), ex("다음", "답2")]),
            "Earlier questions and answers in this side chat, oldest first:\n\nQ: 처음\nA: 답1\n\nQ: 다음\nA: 답2\n\nCurrent question: 지금?"
        );
        let big = "가".repeat(5500); // 16500바이트: 이것만으로 한도(16384)를 넘는다
        let folded = fold_btw_exchanges("지금?", &[ex("옛", &big), ex("새", "답")]);
        assert!(!folded.contains("옛") && folded.contains("Q: 새\nA: 답"), "오래된 것부터 빠진다");
        let huge = "가".repeat(6000);
        assert_eq!(fold_btw_exchanges(&huge, &[ex("q", "a")]), huge, "혼자 한도를 넘는 질문은 그대로 보낸다");
        assert_eq!(btw_exchanges(Some(&json!([{"question": "q", "answer": "a"}, {"question": "q"}, 3, {"question": 1, "answer": "a"}]))), vec![ex("q", "a")]);
        assert_eq!(btw_exchanges(Some(&json!("x"))), vec![]);
    }

    #[test]
    fn 시스템_프롬프트는_크기만_남긴다() {
        assert_eq!(serde_json::to_string(&without_system_prompt(&json!({"a": 1, "systemPrompt": "가나😀", "b": 2}))).unwrap(), r#"{"a":1,"b":2,"systemPromptChars":4}"#);
        assert_eq!(without_system_prompt(&json!({"systemPrompt": ["ab", 12, null]})), json!({"systemPromptChars": 8}), "배열은 String(s)의 길이를 더한다");
        assert_eq!(without_system_prompt(&json!({"systemPrompt": null})), json!({"systemPromptChars": 0}));
        assert_eq!(without_system_prompt(&json!({"a": 1})), json!({"a": 1}));
        assert_eq!(without_system_prompt(&json!([1])), json!([1]));
    }

    #[test]
    fn 프롬프트_한도_오류는_글과_나머지를_나눠_알린다() {
        let error = prompt_too_large(&[json!({"type": "text", "text": "가".repeat(1000)}), json!({"type": "image", "data": "A"})], 300_000);
        assert_eq!(error.code, -32602);
        assert_eq!(error.message, "메시지가 293KiB(글 3KiB, 사진 등 291KiB)라 gjc가 한 번에 받는 256KiB를 넘습니다. 글이나 사진을 줄이세요.");
        assert_eq!(error.data, Some(json!({"code": "prompt_too_large", "bytes": 300_000, "limit": 261_120})));
    }

    #[test]
    fn 모델_선택자와_대기열과_채널_목록을_가려낸다() {
        for ok in ["openai/gpt-5", "a.b@c-d/x:high", "p/m/sub+1", "oci-opencodex/anthropic/claude"] {
            assert!(is_model_selector(ok), "{ok}");
        }
        for bad in ["gpt-5", "/x", "a/", "a//b", "a b/c", "a/b c", "a:b/c", "a/b\n", ""] {
            assert!(!is_model_selector(bad), "{bad:?}");
        }
        let queue = queued_messages(&json!({"items": [{"id": "1", "text": "가", "mode": "steer", "label": "x"}, {"id": "2", "text": "나", "mode": "other"}, {"id": 3, "text": "다", "mode": "steer"}, {"id": "4", "text": "라", "mode": "followUp"}]}));
        assert_eq!(queue.iter().map(|m| (m.id.as_str(), m.mode.as_str())).collect::<Vec<_>>(), [("1", "steer"), ("4", "followUp")]);
        assert_eq!(serde_json::to_string(&queue[0].to_json()).unwrap(), r#"{"id":"1","text":"가","mode":"steer"}"#);
        assert!(queued_messages(&json!({"items": "x"})).is_empty());

        let (enabled, requests) = channel_requests(&json!({"sessionId": "s", "requests": [
            {"id": "r1", "options": [{"optionId": "a", "name": "허용", "kind": "allow_once"}, {"optionId": 1, "name": "x", "kind": "y"}], "toolCall": {"toolCallId": "t1", "title": "bash"}},
            {"id": "r2", "options": [], "toolCall": {}},
            {"id": 3, "options": [], "toolCall": {"toolCallId": "t3"}},
            {"id": "r4", "toolCall": {"toolCallId": "t4"}}
        ]}));
        assert!(enabled, "enabled가 없으면 켜진 것이다");
        assert_eq!(requests.len(), 1);
        assert_eq!((requests[0].id.as_str(), requests[0].tool_call_id.as_str(), requests[0].options.len()), ("r1", "t1", 1));
        assert_eq!(option_of_kind(&requests[0].options, &["reject_once", "allow_once"]), Some("a"));
        assert_eq!(option_of_kind(&requests[0].options, &["reject_once"]), None);
        assert_eq!(channel_requests(&json!({"enabled": false})), (false, vec![]));
        assert_eq!(channel_requests(&Value::Null), (true, vec![]));
        assert_eq!(PermissionMode::parse("allow"), Some(PermissionMode::Allow));
        assert_eq!(PermissionMode::parse("Allow"), None);
        assert_eq!(dig(&json!({"a": {"b": [1]}}), &["a", "b"]), Some(&json!([1])));
        assert_eq!(first_item(&json!({"page": {"items": [{"x": 1}]}})), Some(&json!({"x": 1})));
    }

    #[test]
    fn 설정_파일은_없으면_비고_깨졌으면_오류다() {
        let dir = std::env::temp_dir().join(format!("gjc-mobile-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_agent_config(&dir).unwrap().is_empty());
        std::fs::write(dir.join("config.yml"), "modelRoles:\n  default: openai/gpt-5\ntask:\n  agentModelOverrides:\n    executor: a/b\nmodelProfile:\n  default: fast\n").unwrap();
        let config = read_agent_config(&dir).unwrap();
        assert_eq!(role_table(&config, "modelRoles").and_then(|t| t.get("default")), Some(&json!("openai/gpt-5")));
        assert_eq!(role_table(&config, "task.agentModelOverrides").and_then(|t| t.get("executor")), Some(&json!("a/b")));
        assert_eq!(active_model_profile(&config), Some("fast".to_string()));
        std::fs::write(dir.join("config.yml"), "- a\n- b\n").unwrap();
        assert!(read_agent_config(&dir).unwrap().is_empty(), "객체가 아니면 빈 설정이다");
        std::fs::write(dir.join("config.yml"), "a: [1, 2\nb: {").unwrap();
        assert!(!read_agent_config(&dir).unwrap_err().acp);
        std::fs::write(dir.join("config.yml"), "modelProfile:\n  default: ''\n").unwrap();
        assert_eq!(active_model_profile(&read_agent_config(&dir).unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
