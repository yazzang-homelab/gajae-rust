//! TUI에서 친 턴이 기다리는 ask를 세션 트랜스크립트에서 읽어 앱 카드로 바꾼다. 원본 `bridge/src/host-asks.ts`.
//!
//! gjc는 CLI가 맡은 턴의 도구 호출을 자기 호스트에만 둔다. TUI가 턴을 쥐고 있는 동안 브리지는 `session_info_update`(`running: true`)만
//! 받고 `ask`의 `tool_call`도 `session/request_permission`도 받지 못한다(원본 `host-asks.ts:1-11`). 대기 중인 ask는 트랜스크립트에서만
//! 보인다: `toolResult`가 아직 없는 `ask` 도구 호출을 가진 assistant 메시지. 사용자가 터미널에서 고르면 그 `toolResult`가 붙는다.
//!
//! 입력(`result: unknown`)이 기대한 모양이 아니면 원본처럼 예외 없이 건너뛴다: 모양이 틀린 질문·항목·옵션·컨트롤은 버리고, 목록 자체가
//! 없으면 빈 목록이다. 읽을 수 없는 트랜스크립트는 `None`이다.
//!
//! 미구현: 없음(원본의 내보낸 항목 전부).
//!
//! 원본과 일부러 다른 점:
//! - `terminal_ask`의 `_meta`가 객체가 아닌 값(문자열 등)이면 원본의 전개(`{...meta}`)는 문자 인덱스 키를 만들지만, 여기서는 빈 객체로 본다.
//! - 트랜스크립트 꼬리를 읽을 때 `readSync` 한 번이 아니라 끝까지(또는 요청한 바이트까지) 이어 읽는다.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::FileExt;
use std::path::Path;

use serde_json::{Map, Value, json};

/// 스캔마다 읽는 꼬리 바이트 수. `host-asks.ts:15`.
pub const TAIL_BYTES: u64 = 1024 * 1024;

/// 터미널에서 답을 기다리는 ask 하나. 원본 `TranscriptAsk`(`host-asks.ts:17-20`).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptAsk {
    /// 도구 호출 id.
    pub tool_call_id: String,
    /// 도구 호출의 `arguments`. JS에서 `undefined`(키 없음)이면 `None`이고 카드의 `rawInput`도 빠진다. JSON `null`은 `Some(Null)`.
    pub input: Option<Value>,
}

/// 답이 달린 ask의 결과. 원본 `TranscriptAskResult`(`host-asks.ts:22-25`).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptAskResult {
    /// `text` 블록들을 `"\n"`으로 이은 글.
    pub text: String,
    /// `isError === true`.
    pub is_error: bool,
}

/// 꼬리 창에서 본 ask 현황. 원본 `TranscriptAskScan`(`host-asks.ts:27-32`).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptAskScan {
    /// `toolResult`가 없는 `ask` 호출, 오래된 것부터.
    pub pending: Vec<TranscriptAsk>,
    /// 도구 호출 id별 `toolResult`.
    pub results: HashMap<String, TranscriptAskResult>,
}

/// 트랜스크립트 꼬리 `tail_bytes`를 읽어 대기 중인 ask와 결과를 모은다. 원본 `scanTranscriptAsks`(`host-asks.ts:34-86`).
///
/// 열거나 읽지 못하면 `None`. 꼬리 창의 첫 줄은 잘렸으므로 버리고(파일 앞부분이 잘렸을 때만), 마지막 줄은 개행으로 끝나지 않으면 아직
/// 쓰이는 중이라 버린다. 같은 id의 `ask` 호출이 다시 나오면 자리는 그대로 두고 인자만 바꾼다(JS `Map.set`).
pub fn scan_transcript_asks(file: &Path, tail_bytes: u64) -> Option<TranscriptAskScan> {
    let handle = fs::File::open(file).ok()?;
    let size = handle.metadata().ok()?.len();
    let start = size.saturating_sub(tail_bytes);
    let mut buffer = vec![0u8; usize::try_from(size - start).ok()?];
    let mut done = 0usize;
    while done < buffer.len() {
        let rest = buffer.get_mut(done..)?;
        match handle.read_at(rest, start + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(buffer.get(..done)?).into_owned();
    let partial_head = start > 0;
    let mut lines: Vec<&str> = text.split('\n').collect();
    if partial_head && !lines.is_empty() {
        lines.remove(0);
    }
    lines.pop();
    let mut pending: Vec<(String, Option<Value>)> = Vec::new();
    let mut results: HashMap<String, TranscriptAskResult> = HashMap::new();
    for line in lines {
        if !line.contains("\"message\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
        let message = if record.get("type").and_then(Value::as_str) == Some("message") { record.get("message") } else { None };
        let role = message.and_then(|m| m.get("role")).and_then(Value::as_str);
        let content = message.and_then(|m| m.get("content")).and_then(Value::as_array);
        if let (Some("assistant"), Some(content)) = (role, content) {
            for block in content {
                let is_ask = block.get("type").and_then(Value::as_str) == Some("toolCall") && block.get("name").and_then(Value::as_str) == Some("ask");
                let Some(id) = block.get("id").and_then(Value::as_str).filter(|_| is_ask) else { continue };
                let arguments = block.get("arguments").cloned();
                match pending.iter_mut().find(|(known, _)| known == id) {
                    Some(entry) => entry.1 = arguments,
                    None => pending.push((id.to_string(), arguments)),
                }
            }
        } else if role == Some("toolResult") {
            let Some(call_id) = message.and_then(|m| m.get("toolCallId")).and_then(Value::as_str) else { continue };
            pending.retain(|(known, _)| known != call_id);
            let texts: Vec<&str> = content
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let is_error = message.and_then(|m| m.get("isError")) == Some(&Value::Bool(true));
            results.insert(call_id.to_string(), TranscriptAskResult { text: texts.join("\n"), is_error });
        }
    }
    let pending = pending.into_iter().map(|(tool_call_id, input)| TranscriptAsk { tool_call_id, input }).collect();
    Some(TranscriptAskScan { pending, results })
}

/// 질문 한 개와 그 선택지 라벨들.
struct AskQuestion {
    question: String,
    options: Vec<String>,
}

/// `input.questions`에서 문자열 `question`이 있는 항목만, 선택지는 문자열 `label`만. 원본 `askQuestions`(`host-asks.ts:131-141`).
fn ask_questions(input: Option<&Value>) -> Vec<AskQuestion> {
    let Some(questions) = input.and_then(|v| v.get("questions")).and_then(Value::as_array) else { return Vec::new() };
    questions
        .iter()
        .filter_map(|q| {
            let question = q.get("question").and_then(Value::as_str)?.to_string();
            let options = q
                .get("options")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(|o| o.get("label").and_then(Value::as_str)).map(str::to_string).collect())
                .unwrap_or_default();
            Some(AskQuestion { question, options })
        })
        .collect()
}

/// 폰이 그리는, TUI에서 기다리는 ask의 `tool_call`. 키 순서: `sessionUpdate, toolCallId, title, kind, status, rawInput?, content, _meta`.
/// 원본 `hostAskToolCall`(`host-asks.ts:89-101`).
pub fn host_ask_tool_call(ask: &TranscriptAsk) -> Value {
    let questions = ask_questions(ask.input.as_ref());
    let title = if questions.is_empty() {
        "ask".to_string()
    } else {
        format!("ask: {}", questions.iter().map(|q| q.question.as_str()).collect::<Vec<_>>().join(" / "))
    };
    let mut map = Map::new();
    map.insert("sessionUpdate".into(), json!("tool_call"));
    map.insert("toolCallId".into(), Value::String(ask.tool_call_id.clone()));
    map.insert("title".into(), Value::String(title));
    map.insert("kind".into(), json!("other"));
    map.insert("status".into(), json!("pending"));
    if let Some(input) = &ask.input {
        map.insert("rawInput".into(), input.clone());
    }
    map.insert("content".into(), terminal_ask_content(&questions));
    map.insert("_meta".into(), json!({"gjcm": {"hostAsk": true}}));
    Value::Object(map)
}

/// 폰이 시작한 턴이 TUI가 호스트하는 세션(tmux 창)에서 낸 `ask`의 `tool_call` 갱신을, 질문·선택지·답할 곳을 담은 모양으로 바꾼다.
/// 다른 갱신은 그대로 돌려준다. 원본 `terminalAsk`(`host-asks.ts:103-117`).
///
/// 이미 끝난 ask(`status`가 `pending`이 아님)나 질문이 없는 `rawInput`은 건드리지 않는다. 원본의 전개 순서를 지킨다: 있던 키는 제자리에서
/// 바뀌고(`content`, `_meta`) 없던 키는 끝에 붙는다.
pub fn terminal_ask(update: Value) -> Value {
    let mut map = match update {
        Value::Object(map) => map,
        other => return other,
    };
    if map.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call") || map.get("status").and_then(Value::as_str) != Some("pending") {
        return Value::Object(map);
    }
    let questions = ask_questions(map.get("rawInput"));
    if questions.is_empty() {
        return Value::Object(map);
    }
    let mut meta = match map.get("_meta") {
        Some(Value::Object(meta)) => meta.clone(),
        _ => Map::new(),
    };
    meta.insert("gjcm".into(), json!({"hostAsk": true}));
    map.insert("content".into(), terminal_ask_content(&questions));
    map.insert("_meta".into(), Value::Object(meta));
    Value::Object(map)
}

/// 질문 글, 선택지(`  • 라벨`), 빈 줄, 안내문을 `"\n"`으로 이은 글 하나짜리 content. 원본 `terminalAskContent`(`host-asks.ts:119-123`).
fn terminal_ask_content(questions: &[AskQuestion]) -> Value {
    let mut lines: Vec<String> = Vec::new();
    for q in questions {
        lines.push(q.question.clone());
        lines.extend(q.options.iter().map(|o| format!("  • {o}")));
    }
    lines.push(String::new());
    lines.push("터미널(gjc TUI)에서 답을 기다리는 질문입니다. 답은 터미널에서 고르면 여기에도 표시됩니다.".to_string());
    json!([{"type": "content", "content": {"type": "text", "text": lines.join("\n")}}])
}

/// 대기하던 ask가 끝났을 때 폰에 보내는 `tool_call_update`. 키 순서: `sessionUpdate, toolCallId, status, content`.
/// 글이 비었거나 결과가 없으면 "답을 받기 전에 터미널의 턴이 끝났습니다."이고, 결과가 없거나 오류면 `failed`, 아니면 `completed`.
/// 원본 `hostAskSettled`(`host-asks.ts:125-132`).
pub fn host_ask_settled(tool_call_id: &str, result: Option<&TranscriptAskResult>) -> Value {
    let text = match result {
        Some(r) if !r.text.is_empty() => r.text.as_str(),
        _ => "답을 받기 전에 터미널의 턴이 끝났습니다.",
    };
    let status = if result.is_some_and(|r| !r.is_error) { "completed" } else { "failed" };
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": tool_call_id,
        "status": status,
        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
    })
}

/// gjc `ask.requests.list`의 대기 ask 하나(Q34, gajae-code#7611). 원본 `RemoteAskRequest`(`host-asks.ts:143-157`).
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAskRequest {
    /// 요청 id.
    pub id: String,
    /// 질문의 안정된 id(토글·선택기/편집기 전환에도 같다).
    pub question_id: Option<String>,
    /// 세션 id.
    pub session_id: Option<String>,
    /// 질문 글.
    pub question: String,
    /// 선택지 라벨들.
    pub options: Vec<String>,
    /// 상호작용 종류(`selector` 등).
    pub interaction: String,
    /// 복수 선택(`multi === true`).
    pub multi: bool,
    /// 이미 고른 선택지(문자열만).
    pub selected_options: Option<Vec<String>>,
    /// 추천 위치. JSON 숫자 그대로(정수가 아니면 추천 없음으로 취급된다).
    pub recommended_index: Option<f64>,
    /// 끝에 붙은 "Other"/명확화 항목 수. JSON 숫자 그대로.
    pub transition_count: Option<f64>,
    /// 컨트롤(다음·완료 등).
    pub controls: Vec<RemoteAskControl>,
}

/// 컨트롤 한 개. 원본 `controls` 항목.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAskControl {
    /// 컨트롤 id.
    pub id: String,
    /// 보여 줄 이름.
    pub label: String,
    /// `enabled === true`.
    pub enabled: bool,
}

/// 카드의 옵션을 골랐을 때 `ask.answer`로 보낼 답. 원본 `RemoteAskAnswer`(`host-asks.ts:159`).
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteAskAnswer {
    /// 선택지 라벨 값.
    Value(String),
    /// 컨트롤 id.
    Control(String),
}

/// 카드의 옵션 하나. 원본 `RemoteAskCard.options` 항목.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAskOption {
    /// `option:<번호>` 또는 `control:<id>`.
    pub option_id: String,
    /// 보이는 이름.
    pub name: String,
    /// 항상 `allow_once`.
    pub kind: String,
}

impl RemoteAskOption {
    /// 앱으로 나가는 JSON: `{optionId, name, kind}`.
    pub fn to_json(&self) -> Value {
        json!({"optionId": self.option_id, "name": self.name, "kind": self.kind})
    }
}

/// 한 ask의 권한 카드. 원본 `RemoteAskCard`(`host-asks.ts:161-164`).
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAskCard {
    /// 카드에 보일 옵션들(선택지 다음 컨트롤 순).
    pub options: Vec<RemoteAskOption>,
    /// 옵션 id별 답.
    pub answers: HashMap<String, RemoteAskAnswer>,
}

/// `ask.requests.list`의 결과 `{page:{items:[…]}}`에서 쓸 수 있는 항목만 뽑는다. 원본 `remoteAskRequests`(`host-asks.ts:166-190`).
///
/// 항목에 문자열 `id`·`question`·`interaction`이 없거나 `options`가 문자열만의 배열이 아니면 그 항목을 건너뛴다. 목록이 배열이 아니면 빈 목록.
/// 컨트롤은 문자열 `id`·`label`이 있는 것만. 예외는 없다.
pub fn remote_ask_requests(result: &Value) -> Vec<RemoteAskRequest> {
    let Some(items) = result.get("page").and_then(|p| p.get("items")).and_then(Value::as_array) else { return Vec::new() };
    items.iter().filter_map(remote_ask_request).collect()
}

fn remote_ask_request(item: &Value) -> Option<RemoteAskRequest> {
    let id = item.get("id").and_then(Value::as_str)?;
    let question = item.get("question").and_then(Value::as_str)?;
    let interaction = item.get("interaction").and_then(Value::as_str)?;
    let options = item
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .map(|o| o.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let controls = item
        .get("controls")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|c| {
                    let id = c.get("id").and_then(Value::as_str)?;
                    let label = c.get("label").and_then(Value::as_str)?;
                    Some(RemoteAskControl { id: id.to_string(), label: label.to_string(), enabled: c.get("enabled") == Some(&Value::Bool(true)) })
                })
                .collect()
        })
        .unwrap_or_default();
    let text = |key: &str| item.get(key).and_then(Value::as_str).map(str::to_string);
    Some(RemoteAskRequest {
        id: id.to_string(),
        question_id: text("questionId"),
        session_id: text("sessionId"),
        question: question.to_string(),
        options,
        interaction: interaction.to_string(),
        multi: item.get("multi") == Some(&Value::Bool(true)),
        selected_options: item
            .get("selectedOptions")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        recommended_index: item.get("recommendedIndex").and_then(Value::as_f64),
        transition_count: item.get("transitionCount").and_then(Value::as_f64),
        controls,
    })
}

/// 대기 ask 하나의 권한 카드. gjc가 헤드리스 세션의 ask를 ACP 클라이언트에 잇는 방식(`createSdkPermissionAskAnswerSource`)을 따른다:
/// 선택기 상호작용만 다루고, 끝의 "Other"/명확화 항목(`transition_count`)은 카드가 채울 수 없는 편집기를 열므로 뺀다. 복수 선택은 `[x]`/`[ ]`를
/// 붙이고(고르면 토글되고 다음 목록이 새 상태를 준다), 켜진 컨트롤(다음·완료)을 옵션으로 뒤에 붙인다. 텍스트 편집기이거나 고를 것이 없으면 `None`.
/// 원본 `remoteAskCard`(`host-asks.ts:192-227`).
pub fn remote_ask_card(request: &RemoteAskRequest) -> Option<RemoteAskCard> {
    if request.interaction != "selector" {
        return None;
    }
    let len = request.options.len();
    let transitions = match request.transition_count {
        Some(count) if count > 0.0 => count.min(len as f64),
        _ => 0.0,
    };
    // JS `slice(0, len - transitions)`는 끝을 0쪽으로 내림한다.
    let end = (len as f64 - transitions).trunc() as usize;
    let picks: &[String] = request.options.get(..end).unwrap_or(&[]);
    let controls: Vec<&RemoteAskControl> = request.controls.iter().filter(|c| c.enabled).collect();
    if picks.is_empty() && controls.is_empty() {
        return None;
    }
    // 복수 선택의 첫 카드부터 표시해, 고르기 전에도 토글하는 것으로 읽히게 한다(`host-asks.ts:206`).
    let marked = request.multi || request.selected_options.as_ref().is_some_and(|s| !s.is_empty());
    let recommended: Option<&String> = match request.recommended_index {
        Some(index) if index >= 0.0 && index.fract() == 0.0 && index < len as f64 => picks.get(index as usize),
        _ => None,
    };
    let mut answers: HashMap<String, RemoteAskAnswer> = HashMap::new();
    let mut options: Vec<RemoteAskOption> = Vec::new();
    for (index, label) in picks.iter().enumerate() {
        let option_id = format!("option:{index}");
        answers.insert(option_id.clone(), RemoteAskAnswer::Value(label.clone()));
        let name = if marked {
            let mark = if request.selected_options.as_ref().is_some_and(|s| s.contains(label)) { "[x] " } else { "[ ] " };
            format!("{mark}{label}")
        } else {
            label.clone()
        };
        let name = if recommended == Some(label) { format!("{name} (추천)") } else { name };
        options.push(RemoteAskOption { option_id, name, kind: "allow_once".to_string() });
    }
    for control in controls {
        let option_id = format!("control:{}", control.id);
        answers.insert(option_id.clone(), RemoteAskAnswer::Control(control.id.clone()));
        options.push(RemoteAskOption { option_id, name: control.label.clone(), kind: "allow_once".to_string() });
    }
    Some(RemoteAskCard { options, answers })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험용 임시 파일. 끝나면 지운다.
    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new(name: &str, content: &str) -> Self {
            let path = std::env::temp_dir().join(format!("gjcn-host-asks-{}-{name}.jsonl", std::process::id()));
            fs::write(&path, content).unwrap();
            Temp(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn assistant_ask(id: &str, arguments: Value) -> String {
        format!("{}\n", json!({"type":"message","message":{"role":"assistant","content":[
            {"type":"thinking","thinking":"..."},
            {"type":"toolCall","id":id,"name":"ask","arguments":arguments}]}}))
    }

    fn tool_result(id: &str, text: &str, is_error: bool) -> String {
        format!("{}\n", json!({"type":"message","message":{"role":"toolResult","toolCallId":id,"isError":is_error,"content":[
            {"type":"text","text":text},{"type":"image","data":"x"},{"type":"text","text":"둘째"}]}}))
    }

    fn question_args() -> Value {
        json!({"questions":[{"question":"어느 쪽?","options":[{"label":"가"},{"label":"나"},{"nolabel":1}]}]})
    }

    #[test]
    fn 결과가_없는_ask는_대기_중이고_답이_달린_ask는_결과로_간다() {
        let content = format!(
            "{}{}{}{}{}",
            "{\"type\":\"session\",\"id\":\"s\"}\n",
            assistant_ask("a1", question_args()),
            assistant_ask("a2", json!({"questions": []})),
            tool_result("a1", "가", false),
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n"
        );
        let file = Temp::new("pending-settled", &content);
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert_eq!(scan.pending, vec![TranscriptAsk { tool_call_id: "a2".into(), input: Some(json!({"questions": []})) }]);
        assert_eq!(scan.results.get("a1"), Some(&TranscriptAskResult { text: "가\n둘째".into(), is_error: false }));
    }

    #[test]
    fn 아직_답이_없는_ask만_있으면_결과_표는_비고_순서는_오래된_것부터다() {
        let content = format!("{}{}", assistant_ask("x", question_args()), assistant_ask("y", question_args()));
        let file = Temp::new("two-pending", &content);
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        let ids: Vec<&str> = scan.pending.iter().map(|a| a.tool_call_id.as_str()).collect();
        assert_eq!(ids, ["x", "y"]);
        assert!(scan.results.is_empty());
    }

    #[test]
    fn 같은_id의_ask가_다시_나오면_자리는_두고_인자만_바뀌고_결과_뒤_재호출은_끝으로_간다() {
        let content = format!(
            "{}{}{}{}{}",
            assistant_ask("a", json!(1)),
            assistant_ask("b", json!(2)),
            assistant_ask("a", json!(3)),
            tool_result("b", "x", false),
            assistant_ask("b", json!(4))
        );
        let file = Temp::new("reset-order", &content);
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert_eq!(
            scan.pending,
            vec![
                TranscriptAsk { tool_call_id: "a".into(), input: Some(json!(3)) },
                TranscriptAsk { tool_call_id: "b".into(), input: Some(json!(4)) },
            ]
        );
    }

    #[test]
    fn 인자가_없는_ask와_오류_결과와_ask가_아닌_호출을_가린다() {
        let no_args = format!("{}\n", json!({"type":"message","message":{"role":"assistant","content":[
            {"type":"toolCall","id":"n","name":"ask"},
            {"type":"toolCall","id":"bash1","name":"bash","arguments":{}},
            {"type":"toolCall","id":7,"name":"ask"}]}}));
        let content = format!("{no_args}{}", tool_result("e", "실패", true));
        let file = Temp::new("variants", &content);
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert_eq!(scan.pending, vec![TranscriptAsk { tool_call_id: "n".into(), input: None }]);
        assert_eq!(scan.results.get("e"), Some(&TranscriptAskResult { text: "실패\n둘째".into(), is_error: true }));
        assert!(host_ask_tool_call(&scan.pending[0]).get("rawInput").is_none());
    }

    #[test]
    fn 깨진_줄과_모양이_다른_줄은_건너뛰고_개행_없는_마지막_줄은_버린다() {
        let content = format!(
            "{}{}{}{}",
            "{\"type\":\"message\",깨짐\n",
            "{\"type\":\"other\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\",\"id\":\"z\",\"name\":\"ask\"}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"문자열\"}}\n",
            assistant_ask("late", question_args()).trim_end()
        );
        let file = Temp::new("skip-bad", &content);
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert!(scan.pending.is_empty());
        assert!(scan.results.is_empty());
    }

    #[test]
    fn 꼬리_창이_파일_앞을_자르면_잘린_첫_줄을_버린다() {
        let first = assistant_ask("cut", question_args());
        let second = assistant_ask("kept", question_args());
        let file = Temp::new("tail", &format!("{first}{second}"));
        // 창이 둘째 줄 전체와 첫 줄의 끝 일부를 덮는다.
        let scan = scan_transcript_asks(&file.0, second.len() as u64 + 5).unwrap();
        let ids: Vec<&str> = scan.pending.iter().map(|a| a.tool_call_id.as_str()).collect();
        assert_eq!(ids, ["kept"]);
        // 창이 파일 전체를 덮으면 첫 줄도 읽는다.
        let whole = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert_eq!(whole.pending.len(), 2);
    }

    #[test]
    fn 읽을_수_없거나_빈_트랜스크립트() {
        assert!(scan_transcript_asks(Path::new("/nonexistent/gjc/t.jsonl"), TAIL_BYTES).is_none());
        let file = Temp::new("empty", "");
        let scan = scan_transcript_asks(&file.0, TAIL_BYTES).unwrap();
        assert!(scan.pending.is_empty() && scan.results.is_empty());
    }

    #[test]
    fn 대기_ask_카드의_json_모양과_키_순서() {
        let ask = TranscriptAsk { tool_call_id: "a1".into(), input: Some(question_args()) };
        assert_eq!(
            host_ask_tool_call(&ask).to_string(),
            concat!(
                r#"{"sessionUpdate":"tool_call","toolCallId":"a1","title":"ask: 어느 쪽?","kind":"other","status":"pending","#,
                r#""rawInput":{"questions":[{"question":"어느 쪽?","options":[{"label":"가"},{"label":"나"},{"nolabel":1}]}]},"#,
                r#""content":[{"type":"content","content":{"type":"text","text":"어느 쪽?\n  • 가\n  • 나\n\n터미널(gjc TUI)에서 답을 기다리는 질문입니다. 답은 터미널에서 고르면 여기에도 표시됩니다."}}],"#,
                r#""_meta":{"gjcm":{"hostAsk":true}}}"#
            )
        );
    }

    #[test]
    fn 여러_질문_카드는_제목을_슬래시로_잇고_선택지_없는_질문도_싣는다() {
        let ask = TranscriptAsk {
            tool_call_id: "m".into(),
            input: Some(json!({"questions":[
                {"question":"하나","options":[{"label":"a"}]},
                {"question":"둘 (자유 입력)"},
                {"question":3},
                null,
                {"question":"셋","options":"문자열"}]})),
        };
        let card = host_ask_tool_call(&ask);
        assert_eq!(card["title"], "ask: 하나 / 둘 (자유 입력) / 셋");
        assert_eq!(
            card["content"][0]["content"]["text"],
            "하나\n  • a\n둘 (자유 입력)\n셋\n\n터미널(gjc TUI)에서 답을 기다리는 질문입니다. 답은 터미널에서 고르면 여기에도 표시됩니다."
        );
    }

    #[test]
    fn 질문을_못_읽는_입력의_카드는_제목이_ask_하나다() {
        for input in [None, Some(Value::Null), Some(json!("문자열")), Some(json!({"questions": "x"})), Some(json!({"questions": []}))] {
            let card = host_ask_tool_call(&TranscriptAsk { tool_call_id: "q".into(), input: input.clone() });
            assert_eq!(card["title"], "ask");
            assert_eq!(card["content"][0]["content"]["text"], "\n터미널(gjc TUI)에서 답을 기다리는 질문입니다. 답은 터미널에서 고르면 여기에도 표시됩니다.");
            assert_eq!(card.get("rawInput"), input.as_ref());
        }
    }

    #[test]
    fn 끝난_ask_갱신은_결과_글과_상태를_담는다() {
        let done = TranscriptAskResult { text: "가".into(), is_error: false };
        assert_eq!(
            host_ask_settled("a1", Some(&done)).to_string(),
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"a1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"가"}}]}"#
        );
        let failed = TranscriptAskResult { text: "취소".into(), is_error: true };
        let update = host_ask_settled("a1", Some(&failed));
        assert_eq!(update["status"], "failed");
        assert_eq!(update["content"][0]["content"]["text"], "취소");
        let fallback = "답을 받기 전에 터미널의 턴이 끝났습니다.";
        let none = host_ask_settled("a1", None);
        assert_eq!(none["status"], "failed");
        assert_eq!(none["content"][0]["content"]["text"], fallback);
        let empty = host_ask_settled("a1", Some(&TranscriptAskResult { text: String::new(), is_error: false }));
        assert_eq!(empty["status"], "completed");
        assert_eq!(empty["content"][0]["content"]["text"], fallback);
    }

    #[test]
    fn terminal_ask는_대기_중_tool_call만_바꾸고_나머지는_그대로_둔다() {
        let update = json!({"sessionUpdate":"tool_call","toolCallId":"t","status":"pending","rawInput":question_args(),"_meta":{"x":1}});
        let out = terminal_ask(update);
        assert_eq!(out["_meta"], json!({"x":1,"gjcm":{"hostAsk":true}}));
        assert_eq!(out["content"][0]["content"]["text"].as_str().map(|t| t.starts_with("어느 쪽?\n  • 가\n  • 나\n")), Some(true));
        let keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["sessionUpdate", "toolCallId", "status", "rawInput", "_meta", "content"]);

        let no_meta = terminal_ask(json!({"sessionUpdate":"tool_call","status":"pending","rawInput":question_args()}));
        assert_eq!(no_meta["_meta"], json!({"gjcm":{"hostAsk":true}}));

        for same in [
            json!({"sessionUpdate":"tool_call","status":"completed","rawInput":question_args()}),
            json!({"sessionUpdate":"tool_call_update","status":"pending","rawInput":question_args()}),
            json!({"sessionUpdate":"tool_call","status":"pending","rawInput":{"questions":[]}}),
            json!({"sessionUpdate":"tool_call","status":"pending"}),
            json!("문자열"),
        ] {
            assert_eq!(terminal_ask(same.clone()), same);
        }
    }

    fn selector(extra: Value) -> Value {
        let mut base = json!({"id":"r1","question":"고르세요","interaction":"selector","options":["가","나","다"]});
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        base
    }

    fn list(items: Vec<Value>) -> Value {
        json!({"page": {"items": items}})
    }

    #[test]
    fn 목록_항목에서_쓸_수_있는_것만_뽑고_모양이_틀린_것은_예외_없이_건너뛴다() {
        let items = vec![
            selector(json!({"questionId":"q1","sessionId":"s1","multi":true,"selectedOptions":["가",1,"다"],"recommendedIndex":1,"transitionCount":2,
                "controls":[{"id":"next","label":"다음","enabled":true},{"id":"x","label":"끔"},{"id":1,"label":"버림"},{"label":"버림"},null]})),
            selector(json!({"id":7})),
            selector(json!({"question":null})),
            selector(json!({"interaction":["selector"]})),
            selector(json!({"options":["가",2]})),
            selector(json!({"options":"가나다"})),
            json!(null),
            json!("문자열"),
            json!(5),
            selector(json!({"id":"r2","multi":"yes","questionId":3,"recommendedIndex":"1","controls":"없음","selectedOptions":"가"})),
        ];
        let requests = remote_ask_requests(&list(items));
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0],
            RemoteAskRequest {
                id: "r1".into(),
                question_id: Some("q1".into()),
                session_id: Some("s1".into()),
                question: "고르세요".into(),
                options: vec!["가".into(), "나".into(), "다".into()],
                interaction: "selector".into(),
                multi: true,
                selected_options: Some(vec!["가".into(), "다".into()]),
                recommended_index: Some(1.0),
                transition_count: Some(2.0),
                controls: vec![
                    RemoteAskControl { id: "next".into(), label: "다음".into(), enabled: true },
                    RemoteAskControl { id: "x".into(), label: "끔".into(), enabled: false },
                ],
            }
        );
        assert_eq!(
            requests[1],
            RemoteAskRequest {
                id: "r2".into(),
                question_id: None,
                session_id: None,
                question: "고르세요".into(),
                options: vec!["가".into(), "나".into(), "다".into()],
                interaction: "selector".into(),
                multi: false,
                selected_options: None,
                recommended_index: None,
                transition_count: None,
                controls: vec![],
            }
        );
    }

    #[test]
    fn 목록이_기대한_모양이_아니면_빈_목록이다() {
        for result in [json!(null), json!("x"), json!([]), json!({}), json!({"page": null}), json!({"page": {"items": "x"}}), json!({"page": {"items": {}}})] {
            assert!(remote_ask_requests(&result).is_empty(), "{result}");
        }
        assert!(remote_ask_requests(&list(vec![])).is_empty());
    }

    fn request(extra: Value) -> RemoteAskRequest {
        remote_ask_requests(&list(vec![selector(extra)])).remove(0)
    }

    fn names(card: &RemoteAskCard) -> Vec<&str> {
        card.options.iter().map(|o| o.name.as_str()).collect()
    }

    #[test]
    fn 단일_선택_카드는_라벨_그대로_option_번호와_값을_답으로_준다() {
        let card = remote_ask_card(&request(json!({}))).unwrap();
        assert_eq!(names(&card), ["가", "나", "다"]);
        assert_eq!(card.options[1].to_json().to_string(), r#"{"optionId":"option:1","name":"나","kind":"allow_once"}"#);
        assert_eq!(card.answers.get("option:2"), Some(&RemoteAskAnswer::Value("다".into())));
        assert_eq!(card.answers.len(), 3);
    }

    #[test]
    fn 추천_선택지에_추천이_붙고_범위_밖_추천은_무시한다() {
        let card = remote_ask_card(&request(json!({"recommendedIndex": 1}))).unwrap();
        assert_eq!(names(&card), ["가", "나 (추천)", "다"]);
        for index in [json!(-1), json!(3), json!(1.5)] {
            let card = remote_ask_card(&request(json!({"recommendedIndex": index}))).unwrap();
            assert_eq!(names(&card), ["가", "나", "다"], "{index}");
        }
        // 끝의 전환 항목으로 잘려 나간 자리는 추천이 될 수 없다.
        let card = remote_ask_card(&request(json!({"recommendedIndex": 2, "transitionCount": 1}))).unwrap();
        assert_eq!(names(&card), ["가", "나"]);
    }

    #[test]
    fn 복수_선택은_첫_카드부터_표시하고_켜진_컨트롤을_뒤에_붙인다() {
        let card = remote_ask_card(&request(json!({
            "multi": true, "selectedOptions": ["나"],
            "controls": [{"id":"next","label":"다음","enabled":true},{"id":"done","label":"완료","enabled":false},{"id":"fin","label":"끝내기","enabled":true}]
        })))
        .unwrap();
        assert_eq!(names(&card), ["[ ] 가", "[x] 나", "[ ] 다", "다음", "끝내기"]);
        assert_eq!(card.options[3].option_id, "control:next");
        assert_eq!(card.answers.get("control:fin"), Some(&RemoteAskAnswer::Control("fin".into())));
        assert!(!card.answers.contains_key("control:done"));
        // 선택 상태만 있어도(multi 없이) 표시한다.
        let only_selected = remote_ask_card(&request(json!({"selectedOptions": ["가"]}))).unwrap();
        assert_eq!(names(&only_selected), ["[x] 가", "[ ] 나", "[ ] 다"]);
        // 빈 선택 목록은 표시하지 않는다.
        let empty = remote_ask_card(&request(json!({"selectedOptions": []}))).unwrap();
        assert_eq!(names(&empty), ["가", "나", "다"]);
    }

    #[test]
    fn 전환_항목은_뒤에서_뺀다() {
        let card = remote_ask_card(&request(json!({"transitionCount": 1}))).unwrap();
        assert_eq!(names(&card), ["가", "나"]);
        assert!(!card.answers.contains_key("option:2"));
        // 선택지보다 큰 값은 선택지 수로 맞춘다: 고를 것이 없고 컨트롤도 없으면 카드가 없다.
        assert!(remote_ask_card(&request(json!({"transitionCount": 9}))).is_none());
        let with_control = remote_ask_card(&request(json!({"transitionCount": 9, "controls": [{"id":"c","label":"계속","enabled":true}]}))).unwrap();
        assert_eq!(names(&with_control), ["계속"]);
        // 0 이하는 뺄 것이 없다.
        assert_eq!(remote_ask_card(&request(json!({"transitionCount": 0}))).unwrap().options.len(), 3);
        assert_eq!(remote_ask_card(&request(json!({"transitionCount": -2}))).unwrap().options.len(), 3);
        // 소수는 JS slice처럼 끝을 내림한다: 3 - 1.5 = 1.5 → 1개.
        assert_eq!(remote_ask_card(&request(json!({"transitionCount": 1.5}))).unwrap().options.len(), 1);
    }

    #[test]
    fn 선택기가_아니거나_고를_것이_없으면_카드가_없다() {
        assert!(remote_ask_card(&request(json!({"interaction": "editor"}))).is_none());
        assert!(remote_ask_card(&request(json!({"options": []}))).is_none());
        assert!(remote_ask_card(&request(json!({"options": [], "controls": [{"id":"c","label":"끔","enabled":false}]}))).is_none());
        let only_control = remote_ask_card(&request(json!({"options": [], "controls": [{"id":"c","label":"계속","enabled":true}]}))).unwrap();
        assert_eq!(names(&only_control), ["계속"]);
    }
}
