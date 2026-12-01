//! 세션 호스트의 곁질문 `btw.ask`(`host.rs`의 자식 모듈).
//!
//! 원본 근거
//! - 입력 검사·단일 비행: `sdk/host/control/btw-ask.ts`. 입력은 `{question, exchanges?}`만 받고, 질문은 비어 있으면 안 되며 16 KiB(UTF-8)
//!   이하여야 하고, `exchanges`는 `{question, reply}` 객체의 배열이어야 한다. 둘째 질문이 도는 중에 오면 `busy`다.
//! - 실행: `sdk/session.ts` `askEphemeralQuestion` → `AgentSession.runEphemeralTurn({purpose:"btw"})`(`agent-session.ts` 31211 `#runOwnedBtwTurn`,
//!   31252 `#runBtwTurn`의 projected 경로). 모델에는 시스템 프롬프트 + `btw-user.md`, 본 대화의 보이는 글(`session/btw-projection.ts`),
//!   앞선 곁대화, 질문이 간다. 도구는 0개이고 도구 호출·생각은 버린다. 세션에는 아무것도 적지 않는다. 한가할 때는 본 대화가 비어 있어도 된다.
//! - 한도: 유휴 30초·전체 120초(`BTW_STREAM_*`), 답 32 KiB, 이어 붙이는 곁대화는 12턴·64 KiB(`boundBtwExchanges`).
//!
//! 이 호스트와 다른 점: 접두사 재사용 경로(`runPrefix`, 본 대화의 요청 접두사를 그대로 재사용하는 최적화)는 없다. 항상 projected 경로다.
//! 비밀 가리개(`createBtwStatusSanitizer`)는 걸지 않는다. 본 대화는 세션 엔트리 거울(`SessionManager::set_mirror`)에서 읽는다.

use super::*;
use gjc_agent::StreamFn;
use gjc_core::{Context, Model, StreamOptions};

/// 원본 `prompts/system/btw-user.md`.
const BTW_USER_PROMPT: &str = "You are answering inside an ephemeral multi-turn side chat for the interactive session.\nTreat the conversation so far as read-only context and answer the side-chat question directly.\nDo not use tools or request hidden session state. Any tool call you emit is discarded without being run.\nEarlier side-chat exchanges, when present, follow this instruction; answer only the latest side-chat question.\n";

const MAX_CONTEXT_TURNS: usize = 12;
const MAX_CONTEXT_BYTES: usize = 64 * 1024;
const MAX_QUESTION_BYTES: usize = 16 * 1024;
const MAX_ANSWER_BYTES: usize = 32 * 1024;
const MAX_TOOL_LINE_BYTES: usize = 192;
const MAX_TOOL_TOTAL_BYTES: usize = 2048;
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// 곁질문을 모델에 보내는 데 필요한 것. 실행기가 쉴 때마다 새로 맞춘다.
#[derive(Clone)]
pub(crate) struct BtwSeam {
    pub model: Model,
    pub options: StreamOptions,
    pub system_prompt: Vec<String>,
    pub stream_fn: StreamFn,
}

/// 원본 `truncateUtf8`: 글자 경계를 지키며 `max` 바이트까지만 남긴다.
pub(crate) fn truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// 원본 `boundBtwExchanges`: 뒤에서부터 12턴·64 KiB까지만 남긴다.
pub(crate) fn bound_exchanges(exchanges: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut bounded: Vec<(String, String)> = Vec::new();
    let mut total = 0usize;
    for (question, answer) in exchanges.into_iter().rev() {
        if bounded.len() >= MAX_CONTEXT_TURNS {
            break;
        }
        let question = truncate_utf8(&question, MAX_QUESTION_BYTES).to_string();
        let answer = truncate_utf8(&answer, MAX_ANSWER_BYTES).to_string();
        let bytes = question.len() + answer.len();
        if bytes > MAX_CONTEXT_BYTES - total {
            break;
        }
        total += bytes;
        bounded.push((question, answer));
    }
    bounded.reverse();
    bounded
}

fn single_line(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}') { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 도구 줄에 적을 대상(원본 `resolveTarget`): 경로를 가리키는 인자 하나, bash는 첫 명령어만.
fn tool_target(name: &str, args: &Value) -> Option<String> {
    let path_like = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.trim().is_empty() && s.len() <= 1024 && !s.contains("://")).map(str::to_string);
    match name {
        "read" | "write" => path_like(args.get("path")),
        "edit" => path_like(args.get(if args.get("path").is_none() { "file" } else { "path" })),
        "find" | "search" => match args.get("paths").and_then(Value::as_array) {
            Some(paths) if paths.len() == 1 => path_like(paths.first()),
            _ => None,
        },
        "bash" => {
            let command = args.get("command").and_then(Value::as_str)?.trim_start();
            let word: String = command.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-')).collect();
            let follows = command[word.len()..].chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|'));
            let reserved = ["if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "select", "function", "time", "coproc", "in"];
            (word.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && word.len() <= 64 && follows && !reserved.contains(&word.as_str())).then_some(word)
        }
        _ => None,
    }
}

/// 원본 `projectBtwVisibleText`: 본 대화의 user·assistant 글만 싣고, 도구 활동은 `[tool] 이름 대상: 상태` 줄로 줄여 그 도구를 부른 assistant 글 뒤에 붙인다.
/// 상태는 결과 메시지(`ok`·`error`)와 중단(`aborted`)에서만 정하고, 결과가 없는 마지막 도구 호출은 도는 실행이 있을 때만 `running`이다.
pub(crate) fn project_visible_text<V: std::borrow::Borrow<Value>>(entries: &[V], run_active: bool) -> Vec<(String, String)> {
    let messages: Vec<&Value> = entries.iter().map(std::borrow::Borrow::borrow).filter(|e: &&Value| e.get("type").and_then(Value::as_str) == Some("message")).filter_map(|e| e.get("message")).collect();
    let role = |m: &Value| m.get("role").and_then(Value::as_str).unwrap_or("").to_string();
    let last_assistant = messages.iter().rposition(|m| role(m) == "assistant");
    let mut id_counts: HashMap<&str, usize> = HashMap::new();
    let mut results: HashMap<&str, Vec<&Value>> = HashMap::new();
    for m in &messages {
        match role(m).as_str() {
            "assistant" => {
                for block in m.get("content").and_then(Value::as_array).into_iter().flatten().filter(|b| b.get("type").and_then(Value::as_str) == Some("toolCall")) {
                    if let Some(call_id) = block.get("id").and_then(Value::as_str) {
                        *id_counts.entry(call_id).or_default() += 1;
                    }
                }
            }
            "toolResult" => {
                if let Some(call_id) = m.get("toolCallId").and_then(Value::as_str) {
                    results.entry(call_id).or_default().push(m);
                }
            }
            _ => {}
        }
    }
    // (소유 assistant 위치, 줄)
    let mut lines: Vec<(usize, String)> = Vec::new();
    for (index, m) in messages.iter().enumerate().filter(|(_, m)| role(m) == "assistant") {
        let stop = m.get("stopReason").and_then(Value::as_str).unwrap_or("");
        for block in m.get("content").and_then(Value::as_array).into_iter().flatten().filter(|b| b.get("type").and_then(Value::as_str) == Some("toolCall")) {
            let (Some(call_id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty())) else { continue };
            if id_counts.get(call_id) != Some(&1) {
                continue;
            }
            let found = results.get(call_id);
            if found.is_some_and(|r| r.len() != 1) {
                continue;
            }
            let status = match found.and_then(|r| r.first()) {
                Some(result) if result.get("isError").and_then(Value::as_bool) != Some(true) => "ok",
                Some(_) => if stop == "aborted" { "aborted" } else { "error" },
                None if stop == "aborted" => "aborted",
                None if run_active && last_assistant == Some(index) && stop == "toolUse" => "running",
                None => continue,
            };
            let target = if block.get("incompleteArguments").and_then(Value::as_bool) == Some(true) { None } else { tool_target(name, block.get("arguments").unwrap_or(&Value::Null)) };
            let head = single_line(&format!("[tool] {name}{}", target.map(|t| format!(" {t}")).unwrap_or_default()));
            if head.is_empty() {
                continue;
            }
            let suffix = format!(": {status}");
            lines.push((index, format!("{}{suffix}", truncate_utf8(&head, MAX_TOOL_LINE_BYTES - suffix.len()).trim_end())));
        }
    }
    // 새것부터 총량 안에 드는 만큼만 남긴다(오래된 것부터 버린다).
    let mut total = 0usize;
    let mut start = lines.len();
    for (i, (_, line)) in lines.iter().enumerate().rev() {
        if total + line.len() + 1 > MAX_TOOL_TOTAL_BYTES {
            break;
        }
        total += line.len() + 1;
        start = i;
    }
    let kept = &lines[start..];
    let mut projected = Vec::new();
    for (index, m) in messages.iter().enumerate() {
        let who = role(m);
        if who != "user" && who != "assistant" {
            continue;
        }
        let text = match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<String>(),
            _ => String::new(),
        };
        let text = text.trim().to_string();
        let mine: Vec<&str> = if who == "assistant" { kept.iter().filter(|(owner, _)| *owner == index).map(|(_, l)| l.as_str()).collect() } else { Vec::new() };
        let combined = if text.is_empty() { mine.join("\n") } else { std::iter::once(text.as_str()).chain(mine).collect::<Vec<_>>().join("\n") };
        if !combined.is_empty() {
            projected.push((who, combined));
        }
    }
    projected
}

/// 입력 검사(원본 `createBtwAskHandler`): `(질문, 앞선 곁대화)` 또는 `invalid_input` 메시지.
fn parse_input(input: Option<&Map<String, Value>>) -> Result<(String, Vec<(String, String)>), String> {
    let Some(input) = input else { return Err("btw.ask input must be an object.".into()) };
    if let Some(key) = input.keys().find(|k| *k != "question" && *k != "exchanges") {
        return Err(format!("Unknown btw.ask input field: {key}"));
    }
    let question = match input.get("question") {
        Some(Value::String(q)) if !q.trim().is_empty() => q,
        _ => return Err("btw.ask requires a nonempty question.".into()),
    };
    if question.len() > MAX_QUESTION_BYTES {
        return Err(format!("btw.ask questions are limited to {MAX_QUESTION_BYTES} UTF-8 bytes."));
    }
    let mut exchanges = Vec::new();
    match input.get("exchanges") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, entry) in items.iter().enumerate() {
                let Some(entry) = entry.as_object() else { return Err(format!("btw.ask exchanges[{i}] must be a {{ question, reply }} object.")) };
                if let Some(key) = entry.keys().find(|k| *k != "question" && *k != "reply") {
                    return Err(format!("Unknown btw.ask exchanges[{i}] field: {key}"));
                }
                let Some(q) = entry.get("question").and_then(Value::as_str).filter(|q| !q.trim().is_empty()) else {
                    return Err(format!("btw.ask exchanges[{i}].question must be a nonempty string."));
                };
                let Some(reply) = entry.get("reply").and_then(Value::as_str) else { return Err(format!("btw.ask exchanges[{i}].reply must be a string.")) };
                exchanges.push((q.to_string(), reply.to_string()));
            }
        }
        Some(_) => return Err("btw.ask exchanges must be an array of { question, reply } objects.".into()),
    }
    Ok((question.trim().to_string(), bound_exchanges(exchanges)))
}

/// 곁질문 하나를 모델에 보내고 답 글을 모은다. 글 조각만 모으고 도구 호출·생각은 버린다.
pub(crate) async fn ask(seam: BtwSeam, context: Context, cancel: Cancel, mut on_delta: impl FnMut(&str)) -> Result<String, String> {
    let mut stream = (seam.stream_fn)(&seam.model, &context, &seam.options, cancel.clone());
    let mut reply = String::new();
    let run = async {
        loop {
            let event = match tokio::time::timeout(IDLE_TIMEOUT, stream.next()).await {
                Ok(Some(event)) => event,
                Ok(None) => return Err("Ephemeral turn ended without a final message".to_string()),
                Err(_) => return Err(format!("/btw provider was idle for {} seconds", IDLE_TIMEOUT.as_secs())),
            };
            match event {
                gjc_core::AssistantMessageEvent::TextDelta { delta, .. } => {
                    let bounded = truncate_utf8(&format!("{reply}{delta}"), MAX_ANSWER_BYTES).to_string();
                    reply = bounded;
                    on_delta(&delta);
                }
                gjc_core::AssistantMessageEvent::Done { message, .. } => {
                    // 글 조각 없이 끝글만 주는 프로바이더도 답한다.
                    if reply.is_empty() {
                        let whole: String = message.content.iter().filter_map(|b| if let AssistantContent::Text(t) = b { Some(t.text.as_str()) } else { None }).collect();
                        reply = truncate_utf8(&whole, MAX_ANSWER_BYTES).to_string();
                    }
                    return Ok(());
                }
                gjc_core::AssistantMessageEvent::Error { error, .. } => {
                    return Err(error.error_message.filter(|m| !m.is_empty()).unwrap_or_else(|| "Ephemeral turn failed".to_string()));
                }
                _ => {}
            }
        }
    };
    let outcome = match tokio::time::timeout(TOTAL_TIMEOUT, run).await {
        Ok(outcome) => outcome,
        Err(_) => Err(format!("/btw provider exceeded {} seconds", TOTAL_TIMEOUT.as_secs())),
    };
    cancel.cancel();
    outcome.map(|()| reply.trim().to_string())
}

/// 곁질문 요청: 시스템 프롬프트 + `btw-user.md`, 얼린 본 대화 글, 앞선 곁대화, 질문. 도구는 없고 재시도도 하지 않는다.
pub(crate) fn build_request(seam: BtwSeam, history: &[(String, String)], exchanges: &[(String, String)], question: &str, session_id: &str) -> (BtwSeam, Context) {
    let mut messages = Vec::with_capacity(history.len() + exchanges.len() * 2 + 1);
    let text_message = |role: &str, text: &str| -> Message {
        let blocks = json!([{"type": "text", "text": text}]);
        let mut value = json!({"role": role, "content": blocks, "timestamp": now_ms()});
        if role == "assistant" {
            value = json!({"role": "assistant", "content": blocks, "api": "btw", "provider": "btw", "model": "btw", "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}, "stopReason": "stop", "timestamp": now_ms()});
        }
        serde_json::from_value(value).unwrap_or_else(|_| Message::user_text(text))
    };
    for (role, text) in history {
        messages.push(text_message(role, text));
    }
    for (earlier_question, answer) in exchanges {
        messages.push(text_message("user", earlier_question));
        messages.push(text_message("assistant", answer));
    }
    messages.push(text_message("user", question));
    let mut system_prompt = seam.system_prompt.clone();
    system_prompt.push(BTW_USER_PROMPT.to_string());
    // 원본 `runEphemeralTurn`: `context.tools = []`(일부러 도구 없음).
    let context = Context { system_prompt, messages, tools: Some(Vec::new()) };
    let mut seam = seam;
    seam.options.tool_choice = Some(gjc_core::ToolChoice::None);
    seam.options.request_max_retries = Some(0);
    seam.options.fallback_managed = false;
    seam.options.session_id = Some(format!("{session_id}:btw:{}", uuid::Uuid::new_v4()));
    (seam, context)
}

/// 한 번에 한 질문만 받는 칸을 비우는 손잡이.
struct Release(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl State {
    /// `btw.ask`: 검사 → 단일 비행 확인 → 본 대화를 얼려 모델에 보낸다. 응답은 답이 오면 그 연결로 나간다(도는 턴을 막지 않는다).
    pub(super) fn btw_ask(&mut self, conn: &str, id: &str, frame: &Map<String, Value>) {
        let (question, exchanges) = match parse_input(frame.get("input").and_then(Value::as_object)) {
            Ok(parsed) => parsed,
            Err(message) => return self.send(conn, &control_err(id, "invalid_input", &message)),
        };
        let Some(seam) = self.flow.btw.clone() else {
            return self.send(conn, &control_err(id, "unavailable", "btw.ask is unavailable without an installed session seam."));
        };
        if self.flow.btw_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return self.send(conn, &control_err(id, "busy", "A /btw question is already running. Wait for it to finish."));
        }
        let release = Release(self.flow.btw_busy.clone());
        let entries = lock_entries(&self.meta.entries);
        let history = project_visible_text(&entries, self.active.is_some());
        let (seam, context) = build_request(seam, &history, &exchanges, &question, &self.session_id);
        let Some(tx) = self.conns.get(conn).map(|c| c.tx.clone()) else { return };
        let request_id = id.to_string();
        tokio::spawn(async move {
            let _release = release;
            let frame = match ask(seam, context, Cancel::new(), |_| {}).await {
                Ok(reply) => control_ok(&request_id, json!({"reply": reply})),
                Err(_) => control_err(&request_id, "internal", "Control operation failed."),
            };
            let _ = tx.send(frame.to_string());
        });
    }
}

/// 엔트리 거울의 사본(잠금을 오래 쥐지 않는다).
fn lock_entries(entries: &Arc<Mutex<Vec<Arc<Value>>>>) -> Vec<Arc<Value>> {
    entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(value: Value) -> Value {
        json!({"type": "message", "message": value})
    }

    #[test]
    fn 곁질문_입력은_원본_검사를_따른다() {
        let bad = |input: Value| parse_input(input.as_object()).unwrap_err();
        assert_eq!(bad(json!({"question": "  "})), "btw.ask requires a nonempty question.", "빈 질문은 거절합니다");
        assert_eq!(bad(json!({"question": "x", "text": "y"})), "Unknown btw.ask input field: text", "모르는 칸은 거절합니다");
        assert_eq!(bad(json!({"question": "x", "exchanges": [{"question": "q"}]})), "btw.ask exchanges[0].reply must be a string.", "reply가 없는 곁대화는 거절합니다");
        assert_eq!(bad(json!({"question": "x", "exchanges": 1})), "btw.ask exchanges must be an array of { question, reply } objects.");
        assert!(bad(json!({"question": "가".repeat(6000)})).contains("limited to 16384 UTF-8 bytes"), "16 KiB를 넘는 질문은 거절합니다");
        let (q, ex) = parse_input(json!({"question": " 물음 ", "exchanges": [{"question": "앞", "reply": ""}]}).as_object()).unwrap();
        assert_eq!((q.as_str(), ex), ("물음", vec![("앞".to_string(), String::new())]), "질문은 다듬고 빈 reply는 받아들입니다");
    }

    #[test]
    fn 앞선_곁대화는_열두_턴까지만_남긴다() {
        let many: Vec<(String, String)> = (0..20).map(|i| (format!("q{i}"), format!("a{i}"))).collect();
        let bounded = bound_exchanges(many);
        assert_eq!((bounded.len(), bounded[0].0.as_str(), bounded[11].0.as_str()), (12, "q8", "q19"), "가장 최근 12턴이 순서대로 남아야 합니다");
    }

    #[test]
    fn 본_대화는_글과_도구_상태_줄만_싣는다() {
        let entries = vec![
            message(json!({"role": "user", "content": "실행: sleep 8"})),
            message(json!({"role": "assistant", "stopReason": "toolUse", "content": [{"type": "thinking", "thinking": "숨김"}, {"type": "text", "text": "먼저 돌립니다"}, {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "sleep 8 && echo x"}}, {"type": "toolCall", "id": "c2", "name": "read", "arguments": {"path": "a.txt"}}]})),
            message(json!({"role": "toolResult", "toolCallId": "c2", "toolName": "read", "isError": false, "content": [{"type": "text", "text": "비밀 내용"}]})),
            json!({"type": "model_change", "model": "x"}),
        ];
        let idle = project_visible_text(&entries, false);
        assert_eq!(idle[1].1, "먼저 돌립니다\n[tool] read a.txt: ok", "결과 없는 호출은 도는 실행이 없으면 줄을 내지 않고, 결과 본문은 싣지 않습니다");
        let running = project_visible_text(&entries, true);
        assert_eq!(running[1].1, "먼저 돌립니다\n[tool] bash sleep: running\n[tool] read a.txt: ok", "도는 실행의 마지막 도구 호출은 running입니다");
        assert_eq!(running.len(), 2, "user·assistant 글만 싣습니다");
    }
}
