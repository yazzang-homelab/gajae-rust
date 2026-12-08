//! 에이전트 이벤트 → ACP `session/update` 변환. 원본 `modes/acp/acp-event-mapper.ts`(1233줄)의 이식이다.
//!
//! 입력은 세션 호스트가 흘려보내는 이벤트(`message_update`·`message_end`·`tool_execution_*`)와 수명 주기 프레임의 `agent_failed`다.
//! 반환은 `session/update`의 `update` 객체 목록(알림의 `sessionId`는 호출자가 붙인다).
//!
//! 원본과 다른 점: 호스트가 흘려보내지 않는 이벤트(`todo_reminder`·`notice`·`goal_updated`·`auto_retry_*` 등)는 이 호스트가
//! 내지 않으므로 변환하지 않는다. 원본 `resolveToCwd`의 내부 주소 거절은 이식하지 않았다(내부 주소 읽기가 없다).

use gjc_core::sanitize_text;
use gjc_tools::path::{expand_path, lexical_normalize};
use serde_json::{Map, Value, json};
use std::path::Path;

/// 원본 `ACP_TEXT_LIMIT` (도구 미리보기 상한).
const TEXT_LIMIT: usize = 4_000;
/// 원본 `ACP_FINAL_TEXT_LIMIT` (`sdk/acp/final-text.ts`): 어시스턴트 응답 글 상한(100,000 UTF-16 단위).
pub const FINAL_TEXT_LIMIT: usize = 100_000;

/// 원본 `boundAcpFinalText`: UTF-16 단위 100,000자까지 보존한다(서로게이트 쌍 가운데서는 끊지 않는다).
pub fn bound_final_text(value: &str) -> (String, bool) {
    if utf16_len(value) <= FINAL_TEXT_LIMIT {
        return (value.to_string(), false);
    }
    let mut out = String::new();
    let mut units = 0;
    for c in value.chars() {
        let next = units + c.len_utf16();
        if next > FINAL_TEXT_LIMIT {
            break;
        }
        units = next;
        out.push(c);
    }
    (out, true)
}

/// 원본 `normalizeReplayToolArguments` (#8243): 재생 중 문자열로 직렬화된 도구 인자를 JSON으로 푼다.
pub fn normalize_replay_tool_arguments(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.clone())),
        Some(other) => other.clone(),
    }
}

/// 한 메시지에서 글·생각을 이미 내보냈는가(원본 `MessageProgress`).
#[derive(Default, Debug, Clone, Copy)]
pub struct Progress {
    pub text_emitted: bool,
    pub thought_emitted: bool,
}

/// 변환기가 쓰는 바깥 상태.
pub struct Ctx<'a> {
    pub cwd: &'a Path,
    /// 도구 호출 id → 인자. 끝 이벤트에는 인자가 없어 시작 때 적어 둔다(원본 `record.toolArgs`).
    pub tool_args: &'a dyn Fn(&str) -> Option<Value>,
    pub progress: &'a mut Progress,
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 원본 `limitText`: 4000 UTF-16 단위를 넘으면 3999단위 + `…`.
fn limit_text(text: &str) -> String {
    if utf16_len(text) <= TEXT_LIMIT {
        return text.to_string();
    }
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        units += c.len_utf16();
        if units > TEXT_LIMIT - 1 {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// 원본 `mapToolKind`.
pub fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "read" => "read",
        "write" | "edit" => "edit",
        "delete" => "delete",
        "move" => "move",
        "bash" | "shell" | "exec" | "eval" => "execute",
        "search" | "find" | "ast_grep" => "search",
        "web_search" => "fetch",
        "todo_write" => "think",
        _ => "other",
    }
}

fn string_prop<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// 원본 `sanitizeClientValue`: 도구 인자 속 글의 제어 문자를 지운다.
fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize_text(s)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_value).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), sanitize_value(v))).collect()),
        other => other.clone(),
    }
}

fn is_command_tool(tool: &str) -> bool {
    matches!(tool, "bash" | "shell" | "exec")
}

fn text_content(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

/// 원본 `buildToolStartContent`: 명령 도구는 `$ <명령>` 글을 낸다.
fn start_content(tool: &str, args: &Value) -> Vec<Value> {
    if !is_command_tool(tool) {
        return Vec::new();
    }
    let Some(command) = string_prop(args, "command") else { return Vec::new() };
    let safe = sanitize_text(command);
    if safe.is_empty() { Vec::new() } else { vec![text_content(&format!("$ {safe}"))] }
}

fn has_equivalent_text(content: &[Value], text: &str) -> bool {
    content.iter().any(|item| item["type"] == "content" && item["content"]["type"] == "text" && item["content"]["text"] == text)
}

/// 원본 `mergeToolUpdateContent`.
fn merge_content(start: Vec<Value>, result: Vec<Value>) -> Vec<Value> {
    if start.is_empty() {
        return result;
    }
    let mut merged = start;
    for item in result {
        if item["type"] == "content" && item["content"]["type"] == "text" && has_equivalent_text(&merged, item["content"]["text"].as_str().unwrap_or("")) {
            continue;
        }
        merged.push(item);
    }
    merged
}

/// 원본 `buildToolTitle`.
fn tool_title(tool: &str, args: &Value, intent: Option<&str>) -> String {
    if let Some(intent) = intent.map(str::trim).filter(|s| !s.is_empty()) {
        let safe = sanitize_text(intent);
        let safe = safe.trim();
        if !safe.is_empty() {
            return safe.to_string();
        }
    }
    let subject = ["path", "command", "pattern", "query"].iter().find_map(|key| string_prop(args, key));
    if let Some(subject) = subject {
        let safe = sanitize_text(subject);
        if !safe.is_empty() {
            return sanitize_text(&format!("{tool}: {safe}"));
        }
    }
    sanitize_text(tool)
}

/// 원본 `toAcpLocationPath`(`resolveToCwd`): `~`·`file://`를 풀고, `/`만 있으면 cwd, 절대 경로는 그대로, 상대 경로는 cwd 기준.
fn location_path(raw: &str, cwd: &Path) -> String {
    let expanded = expand_path(raw);
    if !expanded.is_empty() && expanded.chars().all(|c| c == '/') {
        return cwd.to_string_lossy().into_owned();
    }
    if expanded.starts_with('/') {
        return expanded;
    }
    lexical_normalize(&cwd.join(&expanded)).to_string_lossy().into_owned()
}

/// 원본 `extractToolLocations`: `path`·`oldPath`·`newPath`를 중복 없이.
fn tool_locations(args: &Value, cwd: &Path) -> Vec<Value> {
    let mut paths: Vec<String> = Vec::new();
    for key in ["path", "oldPath", "newPath"] {
        if let Some(raw) = string_prop(args, key) {
            let path = location_path(raw, cwd);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths.into_iter().map(|path| json!({"path": path})).collect()
}

/// 원본 `extractToolLocationsFromResult`: 결과 `details`와 `details.perFileResults[].path`.
fn result_locations(result: &Value, cwd: &Path) -> Vec<Value> {
    let Some(details) = result.get("details").filter(|d| d.is_object()) else { return Vec::new() };
    let mut locations = tool_locations(details, cwd);
    if let Some(per_file) = details.get("perFileResults").and_then(Value::as_array) {
        for entry in per_file {
            let Some(raw) = string_prop(entry, "path") else { continue };
            let path = location_path(raw, cwd);
            if !locations.iter().any(|l| l["path"] == path) {
                locations.push(json!({"path": path}));
            }
        }
    }
    locations
}

fn merge_locations(groups: Vec<Vec<Value>>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for location in groups.into_iter().flatten() {
        if !out.iter().any(|l| l["path"] == location["path"]) {
            out.push(location);
        }
    }
    out
}

/// 원본 `buildDiffContent`.
fn diff_content(entry: &Value, cwd: &Path) -> Option<Value> {
    if !entry.is_object() || entry.get("isError") == Some(&Value::Bool(true)) {
        return None;
    }
    let path = string_prop(entry, "path")?;
    let old = entry.get("oldText").and_then(Value::as_str);
    let new = entry.get("newText").and_then(Value::as_str);
    if old.is_none() && new.is_none() {
        return None;
    }
    Some(json!({"type": "diff", "path": location_path(path, cwd), "oldText": old.map_or(Value::Null, |t| json!(t)), "newText": new.unwrap_or("")}))
}

/// 원본 `extractDiffToolCallContent`.
fn diff_blocks(result: &Value, cwd: &Path) -> Vec<Value> {
    let Some(details) = result.get("details").filter(|d| d.is_object()) else { return Vec::new() };
    match details.get("perFileResults").and_then(Value::as_array) {
        Some(entries) => entries.iter().filter_map(|e| diff_content(e, cwd)).collect(),
        None => diff_content(details, cwd).into_iter().collect(),
    }
}

fn content_blocks(value: &Value) -> Option<&Vec<Value>> {
    match value {
        Value::Array(items) => Some(items),
        Value::Object(map) => map.get("content").and_then(Value::as_array),
        _ => None,
    }
}

fn structured_text(value: &Value) -> Option<String> {
    string_prop(value, "text").map(limit_text)
}

/// 원본 `toToolCallContent`.
fn to_content(block: &Value) -> Option<Value> {
    match block.get("type").and_then(Value::as_str)? {
        "text" => structured_text(block).map(|t| text_content(&t)),
        kind @ ("image" | "audio") => {
            let data = string_prop(block, "data")?;
            let mime = string_prop(block, "mimeType")?;
            Some(json!({"type": "content", "content": {"type": kind, "data": data, "mimeType": mime}}))
        }
        "resource_link" => {
            let uri = string_prop(block, "uri")?;
            let name = string_prop(block, "name")?;
            let mut link = json!({"type": "resource_link", "uri": uri, "name": name});
            for key in ["title", "description", "mimeType"] {
                if let Some(v) = string_prop(block, key) {
                    link[key] = json!(v);
                }
            }
            // `size`는 바이트 수(int64)라 소수·음수는 버린다.
            if let Some(size) = block.get("size").and_then(Value::as_u64) {
                link["size"] = json!(size);
            }
            Some(json!({"type": "content", "content": link}))
        }
        "resource" => {
            let resource = block.get("resource").filter(|r| r.is_object())?;
            let uri = string_prop(resource, "uri")?;
            let mime = string_prop(resource, "mimeType");
            let mut out = json!({"uri": uri});
            if let Some(text) = string_prop(resource, "text") {
                out["text"] = json!(text);
            } else {
                out["blob"] = json!(string_prop(resource, "blob")?);
            }
            if let Some(mime) = mime {
                out["mimeType"] = json!(mime);
            }
            Some(json!({"type": "content", "content": {"type": "resource", "resource": out}}))
        }
        _ => None,
    }
}

fn terminal_id(value: &Value) -> Option<&str> {
    string_prop(value, "terminalId").or_else(|| value.get("details").and_then(|d| string_prop(d, "terminalId")))
}

fn normalize_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| limit_text(trimmed))
}

/// 원본 `extractReadableText`.
fn readable_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => return normalize_text(s),
        Value::Object(_) => {}
        _ => return None,
    }
    if let Some(direct) = string_prop(value, "text").or_else(|| string_prop(value, "errorMessage")).or_else(|| string_prop(value, "message")) {
        return normalize_text(direct);
    }
    if let Some(blocks) = content_blocks(value) {
        let text = blocks.iter().filter_map(structured_text).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
        if !text.is_empty() {
            return normalize_text(&text);
        }
    }
    // 터미널 id만 있고 내용이 비면 글은 없다.
    if terminal_id(value).is_some() && value.get("content").is_none_or(|c| c.as_array().is_some_and(Vec::is_empty)) {
        return None;
    }
    normalize_text(&value.to_string())
}

/// 원본 `extractToolCallContent` (#8243).
fn tool_call_content(value: &Value) -> Vec<Value> {
    let rich: Vec<Value> = content_blocks(value).map(|blocks| blocks.iter().filter_map(to_content).collect()).unwrap_or_default();
    let mut content = rich.clone();
    if let Some(id) = terminal_id(value)
        && !content.iter().any(|c| c["type"] == "terminal" && c["terminalId"] == id)
    {
        content.push(json!({"type": "terminal", "terminalId": id}));
    }
    // 구조화된 블록이 이미 결과를 담고 있으면 JSON/텍스트 폴백을 덧붙이지 않는다(이미지 base64 덤프·중복 방지).
    if !rich.is_empty() {
        return content;
    }
    match readable_text(value) {
        Some(text) if !has_equivalent_text(&content, &text) => content.push(text_content(&text)),
        _ => {}
    }
    content
}

/// 원본 `buildToolCallStartUpdate`. `status`는 `pending`(기본) 또는 `completed`(재생).
pub fn tool_call_start(tool_call_id: &str, tool: &str, args: &Value, intent: Option<&str>, cwd: &Path, status: &str) -> Value {
    let mut update = Map::new();
    update.insert("sessionUpdate".into(), json!("tool_call"));
    update.insert("toolCallId".into(), json!(tool_call_id));
    update.insert("title".into(), json!(tool_title(tool, args, intent)));
    update.insert("kind".into(), json!(tool_kind(tool)));
    update.insert("status".into(), json!(status));
    update.insert("rawInput".into(), sanitize_value(args));
    let content = start_content(tool, args);
    if !content.is_empty() {
        update.insert("content".into(), Value::Array(content));
    }
    let locations = tool_locations(args, cwd);
    if !locations.is_empty() {
        update.insert("locations".into(), Value::Array(locations));
    }
    Value::Object(update)
}

fn assistant_text(message: &Value) -> String {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else { return String::new() };
    // 어시스턴트 응답 글은 도구 미리보기(4000자)로 자르지 않고 `bound_final_text`(100,000자)로 묶는다(#8243).
    let joined = blocks.iter().filter_map(|b| string_prop(b, "text")).collect::<Vec<_>>().join("\n");
    bound_final_text(&joined).0
}

fn message_chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

fn is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

/// 원본 `mapAssistantMessageUpdate`.
fn assistant_update(event: &Value, ctx: &mut Ctx) -> Vec<Value> {
    let message = &event["message"];
    if !is_assistant(message) {
        return Vec::new();
    }
    let inner = &event["assistantMessageEvent"];
    let (kind, text) = match inner.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            let text = inner["delta"].as_str().unwrap_or("").to_string();
            if !text.is_empty() {
                ctx.progress.text_emitted = true;
            }
            ("agent_message_chunk", text)
        }
        // 요약된 추론을 `reasoning_summary_delta`로 보내는 공급자도 같은 생각 조각으로 낸다.
        Some("thinking_delta" | "reasoning_summary_delta") => {
            let text = inner["delta"].as_str().unwrap_or("").to_string();
            if !text.is_empty() {
                ctx.progress.thought_emitted = true;
            }
            ("agent_thought_chunk", text)
        }
        // 델타 없이 끝에서만 도착한 추론 요약(`reasoning_summary_end`)을 놓치지 않는다(#8243).
        Some("reasoning_summary_end") => {
            if ctx.progress.thought_emitted {
                return Vec::new();
            }
            let Some(summary) = inner.get("content").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
                return Vec::new();
            };
            ctx.progress.thought_emitted = true;
            ("agent_thought_chunk", summary.to_string())
        }
        Some("done") => {
            if ctx.progress.text_emitted {
                return Vec::new();
            }
            let text = assistant_text(&inner["message"]);
            if !text.is_empty() {
                ctx.progress.text_emitted = true;
            }
            ("agent_message_chunk", text)
        }
        Some("error") => ("agent_message_chunk", inner["error"]["errorMessage"].as_str().unwrap_or("Unknown error").to_string()),
        _ => return Vec::new(),
    };
    if text.is_empty() {
        return Vec::new();
    }
    vec![message_chunk(kind, &text)]
}

/// 원본 `mapAssistantMessageEnd`: 스트림으로 글을 못 냈으면 끝 메시지의 글을 낸다.
fn assistant_end(event: &Value, ctx: &mut Ctx) -> Vec<Value> {
    let message = &event["message"];
    if !is_assistant(message) || ctx.progress.text_emitted {
        return Vec::new();
    }
    let text = assistant_text(message);
    if text.is_empty() {
        return Vec::new();
    }
    ctx.progress.text_emitted = true;
    vec![message_chunk("agent_message_chunk", &text)]
}

/// 원본 `mapTodoWriteResultToPlanUpdate`.
fn todo_plan(event: &Value) -> Option<Value> {
    if event["toolName"] != "todo_write" || event["isError"] == true {
        return None;
    }
    let result = &event["result"];
    let phases = result.get("details").and_then(|d| d.get("phases")).or_else(|| result.get("phases"))?.as_array()?;
    let mut entries = Vec::new();
    for phase in phases {
        let Some(tasks) = phase.get("tasks").and_then(Value::as_array) else { continue };
        for task in tasks {
            let Some(content) = task.get("content").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
            let status = task.get("status").and_then(Value::as_str).filter(|s| matches!(*s, "pending" | "in_progress" | "completed" | "abandoned")).unwrap_or("pending");
            // ACP 상태는 셋뿐이라 `abandoned`는 `completed`로 보이고, 진짜 상태는 `_meta.gjcTodoStatus`에 둔다.
            let shown = if status == "abandoned" { "completed" } else { status };
            entries.push(json!({"content": content, "priority": "medium", "status": shown, "_meta": {"gjcTodoStatus": status}}));
        }
    }
    Some(json!({"sessionUpdate": "plan", "entries": entries}))
}

/// 원본 `mapAgentSessionEventToAcpSessionUpdates` 가운데 이 호스트가 내는 이벤트.
pub fn map_event(event: &Value, ctx: &mut Ctx) -> Vec<Value> {
    let cwd = ctx.cwd;
    match event.get("type").and_then(Value::as_str).unwrap_or("") {
        "message_update" => assistant_update(event, ctx),
        "message_end" => assistant_end(event, ctx),
        "tool_execution_start" => {
            let args = event.get("args").cloned().unwrap_or(Value::Null);
            vec![tool_call_start(event["toolCallId"].as_str().unwrap_or(""), event["toolName"].as_str().unwrap_or(""), &args, event.get("intent").and_then(Value::as_str), cwd, "pending")]
        }
        "tool_execution_update" => {
            let tool = event["toolName"].as_str().unwrap_or("");
            let args = event.get("args").cloned().unwrap_or(Value::Null);
            let partial = event.get("partialResult").cloned().unwrap_or(Value::Null);
            let content = merge_content(start_content(tool, &args), tool_call_content(&partial));
            let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": event["toolCallId"], "status": "in_progress", "rawOutput": partial});
            if !content.is_empty() {
                update["content"] = Value::Array(content);
            }
            let locations = tool_locations(&args, cwd);
            if !locations.is_empty() {
                update["locations"] = Value::Array(locations);
            }
            vec![update]
        }
        "tool_execution_end" => {
            let tool = event["toolName"].as_str().unwrap_or("");
            let id = event["toolCallId"].as_str().unwrap_or("");
            // 끝 이벤트에 `args`가 있으면 그것을, 없으면 시작 때 적어 둔 것을 쓴다.
            let args = event.get("args").cloned().or_else(|| (ctx.tool_args)(id)).unwrap_or(Value::Null);
            let result = event.get("result").cloned().unwrap_or(Value::Null);
            let is_error = event["isError"] == true;
            let mut result_content = diff_blocks(&result, cwd);
            result_content.extend(tool_call_content(&result));
            let content = merge_content(start_content(tool, &args), result_content);
            let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": if is_error { "failed" } else { "completed" }, "rawOutput": result});
            if is_error {
                // 실패는 `status`가 나르고 `kind`는 처음 `tool_call`의 것을 그대로 둔다.
                update["title"] = json!(format!("Failed: {}", tool_title(tool, &args, None)));
            }
            if !content.is_empty() {
                update["content"] = Value::Array(content);
            }
            let locations = merge_locations(vec![tool_locations(&args, cwd), result_locations(&result, cwd)]);
            if !locations.is_empty() {
                update["locations"] = Value::Array(locations);
            }
            let mut out = vec![update];
            out.extend(todo_plan(event));
            out
        }
        "agent_failed" => {
            let Some(error) = event.get("error").filter(|e| e.is_object()) else { return Vec::new() };
            let mut meta = json!({"gjcPhase": "error", "running": true, "gjcRunning": true, "gjcAgentFailed": true, "gjcAgentFailedCode": error["code"], "gjcAgentFailedMessage": error["message"]});
            if let Some(scope) = event.get("scope") {
                meta["gjcAgentFailedScope"] = scope.clone();
            }
            vec![json!({"sessionUpdate": "session_info_update", "_meta": meta})]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(event: Value) -> Vec<Value> {
        let mut progress = Progress::default();
        let none = |_: &str| None;
        map_event(&event, &mut Ctx { cwd: Path::new("/w"), tool_args: &none, progress: &mut progress })
    }

    #[test]
    fn 글_조각은_메시지_조각으로_나가고_빈_조각은_버린다() {
        let msg = json!({"role": "assistant", "content": []});
        let out = run(json!({"type": "message_update", "message": msg, "assistantMessageEvent": {"type": "text_delta", "delta": "안녕"}}));
        assert_eq!(out, vec![json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "안녕"}})]);
        assert!(run(json!({"type": "message_update", "message": msg, "assistantMessageEvent": {"type": "text_delta", "delta": ""}})).is_empty());
        assert!(run(json!({"type": "message_update", "message": {"role": "user"}, "assistantMessageEvent": {"type": "text_delta", "delta": "x"}})).is_empty());
    }

    #[test]
    fn 생각_조각은_생각_조각으로_나간다() {
        let msg = json!({"role": "assistant"});
        let out = run(json!({"type": "message_update", "message": msg, "assistantMessageEvent": {"type": "thinking_delta", "delta": "음"}}));
        assert_eq!(out[0]["sessionUpdate"], "agent_thought_chunk");
    }

    #[test]
    fn 글을_이미_냈으면_끝_메시지는_다시_내지_않는다() {
        let mut progress = Progress::default();
        let none = |_: &str| None;
        let msg = json!({"role": "assistant", "content": [{"type": "text", "text": "끝"}]});
        let mut ctx = Ctx { cwd: Path::new("/w"), tool_args: &none, progress: &mut progress };
        assert_eq!(map_event(&json!({"type": "message_end", "message": msg}), &mut ctx).len(), 1);
        assert!(map_event(&json!({"type": "message_end", "message": msg}), &mut ctx).is_empty());
    }

    #[test]
    fn 명령_도구는_시작_글을_달고_제목은_도구_이름과_명령이다() {
        let out = run(json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "bash", "args": {"command": "echo hi", "timeout": 300}}));
        assert_eq!(out[0]["title"], "bash: echo hi");
        assert_eq!(out[0]["kind"], "execute");
        assert_eq!(out[0]["status"], "pending");
        assert_eq!(out[0]["content"], json!([{"type": "content", "content": {"type": "text", "text": "$ echo hi"}}]));
    }

    #[test]
    fn 끝_이벤트는_시작_글과_결과_글을_합치고_실패면_제목에_표시한다() {
        let none = |_: &str| Some(json!({"command": "false"}));
        let mut progress = Progress::default();
        let mut ctx = Ctx { cwd: Path::new("/w"), tool_args: &none, progress: &mut progress };
        let out = map_event(&json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "bash", "isError": true, "result": {"content": [{"type": "text", "text": "boom"}]}}), &mut ctx);
        assert_eq!(out[0]["status"], "failed");
        assert_eq!(out[0]["title"], "Failed: bash: false");
        let texts: Vec<&str> = out[0]["content"].as_array().unwrap().iter().map(|c| c["content"]["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["$ false", "boom"]);
    }

    #[test]
    fn 경로는_cwd_기준_절대_경로로_바뀌고_중복은_하나다() {
        let out = run(json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "read", "args": {"path": "a/../b.txt", "oldPath": "/w/b.txt"}}));
        assert_eq!(out[0]["locations"], json!([{"path": "/w/b.txt"}]));
    }

    #[test]
    fn 편집_결과는_diff_내용과_위치를_낸다() {
        let none = |_: &str| None;
        let mut progress = Progress::default();
        let mut ctx = Ctx { cwd: Path::new("/w"), tool_args: &none, progress: &mut progress };
        let result = json!({"content": [{"type": "text", "text": "ok"}], "details": {"perFileResults": [{"path": "x.rs", "oldText": "a", "newText": "b"}]}});
        let out = map_event(&json!({"type": "tool_execution_end", "toolCallId": "c", "toolName": "edit", "args": {"path": "x.rs"}, "result": result}), &mut ctx);
        assert_eq!(out[0]["content"][0], json!({"type": "diff", "path": "/w/x.rs", "oldText": "a", "newText": "b"}));
        assert_eq!(out[0]["locations"], json!([{"path": "/w/x.rs"}]));
    }

    #[test]
    fn 긴_글은_자르고_할일_도구는_계획을_낸다() {
        assert_eq!(utf16_len(&limit_text(&"가".repeat(5000))), 4000);
        let result = json!({"details": {"phases": [{"tasks": [{"content": "a", "status": "abandoned"}, {"content": "b"}]}]}});
        let out = run(json!({"type": "tool_execution_end", "toolCallId": "c", "toolName": "todo_write", "args": {}, "result": result}));
        assert_eq!(out[1]["sessionUpdate"], "plan");
        assert_eq!(out[1]["entries"][0]["status"], "completed");
        assert_eq!(out[1]["entries"][0]["_meta"]["gjcTodoStatus"], "abandoned");
        assert_eq!(out[1]["entries"][1]["status"], "pending");
    }

    #[test]
    fn tool_result_structured_blocks_do_not_dump_fallback_json() {
        // #8243: structured image block must not trigger JSON fallback dumping base64 as text.
        let result = json!({"content": [{"type": "image", "data": "QUJDRA==", "mimeType": "image/png"}]});
        let out = run(json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "read", "args": {}, "result": result}));
        let content = out[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["content"]["type"], "image");
        assert_eq!(content[0]["content"]["data"], "QUJDRA==");
    }

    #[test]
    fn non_streamed_assistant_text_is_not_truncated_at_tool_preview_limit() {
        // #8243: 6000-char non-streamed reply must not be cut at 4000-char tool preview limit.
        let long_text = "a".repeat(6_000);
        let msg = json!({"role": "assistant", "content": [{"type": "text", "text": long_text}]});
        let out = run(json!({"type": "message_end", "message": msg}));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["content"]["text"].as_str().unwrap().len(), 6_000);
        // Bound at 100_000 UTF-16 code units without splitting surrogate pairs.
        let huge = "😀".repeat(60_000); // 120_000 UTF-16 code units
        let (bounded, truncated) = bound_final_text(&huge);
        assert!(truncated);
        assert_eq!(utf16_len(&bounded), FINAL_TEXT_LIMIT);
    }

    #[test]
    fn reasoning_summary_end_emits_thought_only_when_no_delta_was_emitted() {
        // #8243: reasoning_summary_end without prior deltas emits agent_thought_chunk.
        let mut progress = Progress::default();
        let none = |_: &str| None;
        let msg = json!({"role": "assistant"});
        let mut ctx = Ctx { cwd: Path::new("/w"), tool_args: &none, progress: &mut progress };
        let out = map_event(&json!({"type": "message_update", "message": msg, "assistantMessageEvent": {"type": "reasoning_summary_end", "content": "final summary"}}), &mut ctx);
        assert_eq!(out, vec![json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "final summary"}})]);
        assert!(ctx.progress.thought_emitted);
        // Second summary end is suppressed because thought was already emitted.
        let again = map_event(&json!({"type": "message_update", "message": msg, "assistantMessageEvent": {"type": "reasoning_summary_end", "content": "duplicate"}}), &mut ctx);
        assert!(again.is_empty());
    }

    #[test]
    fn normalize_replay_tool_arguments_parses_json_strings() {
        assert_eq!(normalize_replay_tool_arguments(Some(&json!(r#"{"path":"a.rs"}"#))), json!({"path": "a.rs"}));
        assert_eq!(normalize_replay_tool_arguments(Some(&json!("not-json"))), json!("not-json"));
        assert_eq!(normalize_replay_tool_arguments(None), json!({}));
    }
}
