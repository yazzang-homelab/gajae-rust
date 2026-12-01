//! 긴 턴의 진행 카드. 채팅에서 시작한 턴이 오래 돌면 카드 하나를 올리고, 턴이 끝날 때까지 그 카드를 고쳐 간다.
//!
//! 스트림을 받지 않고도 알 수 있는 것만 쓴다([`crate::engine::Feed`]):
//!
//! - 세션 이벤트 `turn_start`·`turn_end`: 이 턴에서 모델을 부른 횟수(끝난 호출 수에 도는 호출을 더한다).
//! - `todo.list`(Q05): 할 일 가운데 끝난 수와 지금 하고 있는 일.
//! - `session.last_assistant`(Q17): 턴 도중에는 모델이 도구를 부르기 전에 쓴 가장 최근 글이 온다
//!   (원본 0.20.0 실측 `appclone/bench/host-ops-original.txt`: bash가 도는 동안 조회하면 그 도구를 부른 메시지의 글).
//! - 세션 파일: 원본은 도구를 부른 모델 메시지를 도구가 돌기 전에 적고, 도구가 끝나면 그 결과를 덧붙인다
//!   (실측 `appclone/bench/host-midturn-original.txt`). 마지막 모델 메시지가 부른 도구 가운데 결과가 아직 없는 것이 지금 도는 도구다([`running_tools`]).
//!   도는 도구만 알려 주는 조회 조작은 없다.
//!
//! 턴이 끝나면 카드를 걸린 시간만 남긴 한 줄로 고친다. 답은 따로 온다.
//!
//! # 원본과 다른 점
//!
//! 원본 텔레그램 데몬은 스트림(`turn_stream`의 `live` 단계)을 받아 답 글을 고쳐 가며 보여 준다(`appclone/recon/07-sdk-bus.md:160`).
//! 스트림은 TUI에 부담을 주므로 여기서는 받지 않고, 일정한 간격으로 조회해 요약만 보여 준다.

use crate::card::{Card, Tone};
use crate::text::preview;
use serde_json::Value;
use std::time::Duration;

/// 카드에 보여 주는 "하고 있는 일"의 수.
const SHOWN_TASKS: usize = 3;
/// 가장 최근 글에서 보여 주는 글자 수.
const LAST_CHARS: usize = 300;
/// 카드에 보여 주는 "도는 도구"의 수.
const SHOWN_TOOLS: usize = 3;
/// 도구 이름과 그 도구가 받은 것에서 보여 주는 글자 수.
const TOOL_NAME_CHARS: usize = 40;
const TOOL_DETAIL_CHARS: usize = 120;
/// 도구가 받은 것 가운데 보여 줄 것을 찾는 차례. 도구가 무엇을 하는지 가장 잘 드러내는 인자부터다
/// (원본 도구의 인자 이름: `bash`의 `command`, `read`·`write`·`edit`의 `path`, `search`의 `pattern`, `find`의 `paths`, `task`의 `agent`).
const DETAIL_KEYS: [&str; 9] = ["command", "path", "pattern", "paths", "query", "url", "agent", "name", "description"];

/// 지금 도는 도구 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    /// 그 도구가 받은 것 가운데 하나(명령, 경로 등). 보여 줄 만한 것이 없으면 `None`.
    pub detail: Option<String>,
}

/// 턴의 메시지들(세션 파일에 적힌 차례)에서 지금 도는 도구를 찾는다: 마지막 모델 메시지가 부른 도구 가운데 결과가 아직 없는 것.
pub fn running_tools(messages: &[Value]) -> Vec<Tool> {
    let role = |m: &Value| m.get("role").and_then(Value::as_str).map(str::to_string);
    let Some(at) = messages.iter().rposition(|m| role(m).as_deref() == Some("assistant")) else { return Vec::new() };
    let (Some(calling), after) = (messages.get(at), messages.get(at + 1..).unwrap_or_default()) else { return Vec::new() };
    let done: Vec<&str> = after.iter().filter(|m| role(m).as_deref() == Some("toolResult")).filter_map(|m| m.get("toolCallId").and_then(Value::as_str)).collect();
    let blocks = calling.get("content").and_then(Value::as_array).into_iter().flatten();
    blocks
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
        .filter(|block| block.get("id").and_then(Value::as_str).is_none_or(|id| !done.contains(&id)))
        .filter_map(|block| {
            let name: String = block.get("name").and_then(Value::as_str)?.chars().filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')).take(TOOL_NAME_CHARS).collect();
            let arguments = block.get("arguments");
            let detail = DETAIL_KEYS.iter().find_map(|key| match arguments.and_then(|a| a.get(key)) {
                Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
                Some(Value::Array(items)) => Some(items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).filter(|joined| !joined.trim().is_empty()),
                _ => None,
            });
            (!name.is_empty()).then_some(Tool { name, detail })
        })
        .collect()
}

/// 턴 도중에 세션 호스트에서 얻은 것. 조회가 실패한 항목은 `None`이고 카드에서 빠진다(실패는 호출자가 로그에 남긴다).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// `todo.list`의 단계들.
    pub todos: Option<Vec<Value>>,
    /// `session.last_assistant`의 글.
    pub last: Option<String>,
    /// 지금 도는 도구. 세션 파일을 읽지 못했으면 비어 있다.
    pub tools: Vec<Tool>,
}

/// 걸린 시간을 사람이 읽는 글로: `45초`, `3분 12초`, `1시간 5분`.
pub fn elapsed(spent: Duration) -> String {
    let total = spent.as_secs();
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    if hours > 0 {
        format!("{hours}시간 {minutes}분")
    } else if minutes > 0 {
        format!("{minutes}분 {seconds}초")
    } else {
        format!("{seconds}초")
    }
}

/// 도는 턴의 진행 카드. `rounds`는 이 턴에서 모델을 부른 횟수다.
pub fn running(spent: Duration, rounds: u32, snapshot: &Snapshot) -> Card {
    let mut card = Card::new(&format!("작업 중 · {}", elapsed(spent)), "", Tone::Warn).field("모델 호출", &format!("{rounds}번"), true);
    let mut lines: Vec<String> = Vec::new();
    let tasks: Vec<&Value> = snapshot.todos.iter().flatten().filter_map(|phase| phase.get("tasks").and_then(Value::as_array)).flatten().collect();
    let status_of = |task: &Value| task.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    // 버린 일은 세지 않는다([`crate::commands::todos`]와 같다).
    let live = tasks.iter().filter(|t| status_of(t) != "abandoned").count();
    if live > 0 {
        let done = tasks.iter().filter(|t| status_of(t) == "completed").count();
        card = card.field("할 일", &format!("{done}/{live}"), true);
        let doing: Vec<&&Value> = tasks.iter().filter(|t| status_of(t) == "in_progress").collect();
        lines.extend(doing.iter().take(SHOWN_TASKS).map(|task| format!("▶️ {}", preview(task.get("content").and_then(Value::as_str).unwrap_or_default(), 160))));
        if doing.len() > SHOWN_TASKS {
            lines.push(format!("… 외 {}개", doing.len() - SHOWN_TASKS));
        }
    }
    // 카드 글의 백틱은 코드 표시와 섞이지 않게 바꾼다([`crate::permit`]와 같다).
    lines.extend(snapshot.tools.iter().take(SHOWN_TOOLS).map(|tool| match tool.detail.as_deref().map(|d| preview(d, TOOL_DETAIL_CHARS).replace('`', "'")) {
        Some(detail) => format!("🔧 **{}** `{detail}`", tool.name),
        None => format!("🔧 **{}**", tool.name),
    }));
    if snapshot.tools.len() > SHOWN_TOOLS {
        lines.push(format!("… 외 도구 {}개", snapshot.tools.len() - SHOWN_TOOLS));
    }
    if let Some(last) = snapshot.last.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        lines.push(format!("**최근** {}", preview(last, LAST_CHARS)));
    }
    card.body = lines.join("\n");
    card.footer("/stop 으로 멈출 수 있습니다")
}

/// 턴이 끝난 뒤의 카드. `how`는 끝난 모양이다(`작업 끝`, `연결 끊김` 등).
pub fn closed(how: &str, spent: Duration, rounds: u32) -> Card {
    Card::new(&format!("{how} · {}", elapsed(spent)), &format!("모델 호출 {rounds}번"), Tone::Muted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 걸린_시간을_읽기_쉽게_적는다() {
        let text = |secs: u64| elapsed(Duration::from_secs(secs));
        assert_eq!([text(0), text(59), text(60), text(192), text(3599), text(3600), text(3900), text(90_000)], ["0초", "59초", "1분 0초", "3분 12초", "59분 59초", "1시간 0분", "1시간 5분", "25시간 0분"]);
        assert_eq!(elapsed(Duration::from_millis(1999)), "1초", "초 아래는 버린다");
    }

    #[test]
    fn 진행_카드는_모델_호출_수와_할_일과_최근_글을_보여_준다() {
        // 원본 0.20.0의 `todo.list` 결과 모양(실측 `appclone/bench/host-ops-original.txt`).
        let todos = vec![
            json!({"name":"준비","tasks":[{"content":"자료 모으기","status":"completed"},{"content":"환경 만들기","status":"in_progress","notes":["적어 둔 것"]}]}),
            json!({"name":"구현","tasks":[{"content":"코드 쓰기","status":"pending"},{"content":"안 하기로 한 것","status":"abandoned"}]}),
        ];
        let card = running(Duration::from_secs(192), 7, &Snapshot { todos: Some(todos), last: Some("  테스트를\n돌려 보겠습니다.  ".into()), tools: Vec::new() });
        assert_eq!((card.title.as_str(), card.tone), ("작업 중 · 3분 12초", Tone::Warn));
        assert_eq!(card.fields.iter().map(|f| (f.name.as_str(), f.value.as_str())).collect::<Vec<_>>(), [("모델 호출", "7번"), ("할 일", "1/3")]);
        assert_eq!(card.body, "▶️ 환경 만들기\n**최근** 테스트를 돌려 보겠습니다.");
        assert_eq!(card.footer.as_deref(), Some("/stop 으로 멈출 수 있습니다"));
    }

    #[test]
    fn 얻지_못한_것은_카드에서_뺀다() {
        let bare = running(Duration::from_secs(61), 1, &Snapshot::default());
        assert_eq!((bare.title.as_str(), bare.body.as_str()), ("작업 중 · 1분 1초", ""));
        assert_eq!(bare.fields.len(), 1, "할 일을 모르면 그 칸이 없다");
        // 할 일이 없거나 버린 일뿐이면 그 칸을 두지 않는다. 빈 글도 보여 주지 않는다.
        let empty = running(Duration::from_secs(61), 1, &Snapshot { todos: Some(vec![json!({"name":"x","tasks":[{"content":"y","status":"abandoned"}]})]), last: Some(" \n ".into()), tools: Vec::new() });
        assert_eq!((empty.fields.len(), empty.body.as_str()), (1, ""));
    }

    #[test]
    fn 하고_있는_일이_많으면_셋만_보여_준다() {
        let tasks: Vec<Value> = (0..5).map(|i| json!({"content": format!("일 {i}"), "status": "in_progress"})).collect();
        let card = running(Duration::from_secs(70), 2, &Snapshot { todos: Some(vec![json!({"name":"동시에","tasks":tasks})]), last: None, tools: Vec::new() });
        assert_eq!(card.body, "▶️ 일 0\n▶️ 일 1\n▶️ 일 2\n… 외 2개");
        // 긴 글은 잘라 보여 준다.
        let long = running(Duration::from_secs(70), 2, &Snapshot { todos: None, last: Some("가".repeat(1000)), tools: Vec::new() });
        assert!(long.body.chars().count() <= LAST_CHARS + 10, "{}", long.body.chars().count());
    }

    #[test]
    fn 마지막_모델_메시지가_부른_도구_가운데_결과가_없는_것이_도는_도구다() {
        // 원본 0.20.0의 세션 파일 메시지 모양(실측 `appclone/bench/host-midturn-original.txt`).
        let call = |id: &str, name: &str, arguments: Value| json!({"type": "toolCall", "id": id, "name": name, "arguments": arguments});
        let result = |id: &str| json!({"role": "toolResult", "toolCallId": id, "toolName": "x", "content": [{"type": "text", "text": "끝"}]});
        let user = json!({"role": "user", "content": [{"type": "text", "text": "해 줘"}]});
        let first = json!({"role": "assistant", "content": [{"type": "text", "text": "먼저"}, call("a1", "bash", json!({"command": "sleep 6", "timeout": 300}))], "stopReason": "toolUse"});
        let tool = |name: &str, detail: Option<&str>| Tool { name: name.into(), detail: detail.map(str::to_string) };
        assert_eq!(running_tools(&[user.clone(), first.clone()]), [tool("bash", Some("sleep 6"))]);
        assert!(running_tools(&[user.clone(), first.clone(), result("a1")]).is_empty(), "결과가 적혔으면 끝난 도구다(모델을 다시 부르는 중)");
        assert!(running_tools(std::slice::from_ref(&user)).is_empty() && running_tools(&[]).is_empty());

        // 여러 도구를 한꺼번에 불렀고 일부만 끝났다. 앞선 메시지의 도구는 보지 않는다.
        let second = json!({"role": "assistant", "content": [
            call("b1", "read", json!({"path": "src/main.rs"})),
            call("b2", "find", json!({"paths": ["src/**/*.rs", "tests"]})),
            call("b3", "todo", json!({"ops": [{"op": "done"}]})),
            call("b4", "나쁜`이름*", json!({"command": "  "})),
            json!({"type": "toolCall", "id": "b5", "arguments": {}}),
        ]});
        let found = running_tools(&[user, first, result("a1"), second, result("b1")]);
        assert_eq!(found, [tool("find", Some("src/**/*.rs tests")), tool("todo", None), tool("나쁜이름", None)], "이름 없는 호출은 빼고, 이름에서 표시 글자를 뺀다");
    }

    #[test]
    fn 도는_도구를_카드에_보여_준다() {
        let tool = |name: &str, detail: Option<&str>| Tool { name: name.into(), detail: detail.map(str::to_string) };
        let tools = vec![tool("bash", Some("cargo test\n  -p `x`")), tool("todo", None)];
        let card = running(Duration::from_secs(70), 2, &Snapshot { todos: None, last: Some("돌려 보겠습니다.".into()), tools });
        assert_eq!(card.body, "🔧 **bash** `cargo test -p 'x'`\n🔧 **todo**\n**최근** 돌려 보겠습니다.");
        let many: Vec<Tool> = (0..5).map(|i| tool("read", Some(&format!("f{i}")))).collect();
        let card = running(Duration::from_secs(70), 2, &Snapshot { tools: many, ..Snapshot::default() });
        assert_eq!(card.body, "🔧 **read** `f0`\n🔧 **read** `f1`\n🔧 **read** `f2`\n… 외 도구 2개");
        let long = running(Duration::from_secs(70), 2, &Snapshot { tools: vec![tool("bash", Some(&"가".repeat(500)))], ..Snapshot::default() });
        assert!(long.body.chars().count() <= TOOL_DETAIL_CHARS + 20, "{}", long.body.chars().count());
    }

    #[test]
    fn 끝난_카드는_걸린_시간과_모델_호출_수만_남긴다() {
        let card = closed("작업 끝", Duration::from_secs(754), 23);
        assert_eq!((card.title.as_str(), card.body.as_str(), card.tone), ("작업 끝 · 12분 34초", "모델 호출 23번", Tone::Muted));
        assert!(card.fields.is_empty() && card.footer.is_none() && card.buttons.is_empty());
    }
}
