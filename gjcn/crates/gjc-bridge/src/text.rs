//! 디스코드로 보낼 글 다듬기와 세션 프레임에서 글 꺼내기.

use serde_json::Value;

/// 디스코드 메시지 한 개의 길이 상한. 디스코드는 UTF-16 단위로 센다(이모지 등은 2로 센다).
pub const MESSAGE_LIMIT: usize = 2000;

/// 글을 UTF-16 단위로 `limit` 이하인 조각으로 나눈다. 되도록 줄 끝에서, 안 되면 공백에서, 그래도 안 되면 글자 경계에서 자른다.
/// 코드 블록(```` ``` ````) 안에서 잘리면 앞 조각을 닫고 뒤 조각을 다시 연다.
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    const FENCE: &str = "```";
    // 닫는 울타리와 다시 여는 울타리가 들어갈 자리를 남긴다.
    let budget = limit.saturating_sub(8).max(1);
    let mut out = Vec::new();
    let mut rest = text.trim_matches('\n');
    let mut reopen = false;
    while !rest.is_empty() {
        let head = if reopen { format!("{FENCE}\n") } else { String::new() };
        let room = budget.saturating_sub(head.len()).max(2);
        // 길이가 `room`을 넘기 직전의 글자 경계.
        let mut used = 0;
        let over = rest.char_indices().find(|(_, c)| {
            used += c.len_utf16();
            used > room
        });
        let cut = match over {
            None => rest.len(),
            Some((hard, _)) => {
                let window = rest.get(..hard).unwrap_or(rest);
                let floor = hard / 2;
                window.rfind('\n').filter(|i| *i >= floor).or_else(|| window.rfind(' ').filter(|i| *i >= floor)).map_or(hard, |i| i + 1)
            }
        };
        let (piece, tail) = rest.split_at(cut);
        let body = format!("{head}{}", piece.trim_end_matches('\n'));
        // 이 조각이 끝난 시점에 코드 블록이 열려 있는지: 울타리 개수가 홀수면 열려 있다.
        let open = body.matches(FENCE).count() % 2 == 1;
        out.push(if open { format!("{body}\n{FENCE}") } else { body });
        reopen = open;
        rest = tail.trim_start_matches('\n');
    }
    out
}

/// 스트림 프레임이 끝난 assistant 메시지면 그 글(텍스트 블록을 이어 붙인 것)을 돌려준다. 글이 없으면(도구 호출만 있으면) `None`.
/// 오류로 끝난 메시지는 오류 문구를 덧붙인다.
pub fn assistant_text(frame: &Value) -> Option<String> {
    if frame.get("kind").and_then(Value::as_str) != Some("message_end") {
        return None;
    }
    let message = frame.pointer("/payload/event/message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let mut text = String::new();
    for block in message.get("content").and_then(Value::as_array).into_iter().flatten() {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(t) = block.get("text").and_then(Value::as_str) {
            if !text.is_empty() && !t.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(t);
        }
    }
    if let Some(err) = message.get("errorMessage").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("오류: ");
        text.push_str(err);
    }
    let text = text.trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// 끝난 assistant 메시지가 도구를 부르는 중간 단계인지. 중간 단계의 글은 대화 창에 보내지 않고 로그에만 남긴다.
pub fn calls_tools(frame: &Value) -> bool {
    frame.pointer("/payload/event/message/content").and_then(Value::as_array).is_some_and(|blocks| blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("toolCall")))
}

/// 로그 한 줄에 넣을 미리보기: 줄바꿈을 공백으로 바꾸고 `max`자에서 자른다.
pub fn preview(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 짧은_글은_그대로_한_조각이다() {
        assert_eq!(split_message("안녕\n하세요", 2000), ["안녕\n하세요"]);
        assert!(split_message("\n\n", 2000).is_empty());
    }

    #[test]
    fn 긴_글은_상한_안에서_줄_끝을_골라_나눈다() {
        let text = (0..400).map(|i| format!("{i}번째 줄입니다 가나다라마바사")).collect::<Vec<_>>().join("\n");
        let parts = split_message(&text, 2000);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(p.encode_utf16().count() <= 2000, "조각이 {}자", p.chars().count());
            assert!(p.ends_with("가나다라마바사"), "줄 중간에서 잘렸다: {:?}", p.chars().rev().take(20).collect::<String>());
        }
        assert_eq!(parts.join("\n"), text, "이어 붙이면 원문이어야 한다");
    }

    #[test]
    fn 줄바꿈이_없어도_글자_경계에서_나눈다() {
        let text = "한".repeat(4500);
        let parts = split_message(&text, 2000);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 2000));
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn 길이는_utf16_단위로_센다() {
        let text = "😀".repeat(1500);
        let parts = split_message(&text, 2000);
        assert!(parts.len() >= 2);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 2000), "이모지는 2로 센다");
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn 코드_블록_안에서_잘리면_닫고_다시_연다() {
        let code = (0..300).map(|i| format!("let x{i} = {i};")).collect::<Vec<_>>().join("\n");
        let text = format!("설명\n```rust\n{code}\n```\n끝");
        let parts = split_message(&text, 2000);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(p.encode_utf16().count() <= 2000);
            assert_eq!(p.matches("```").count() % 2, 0, "조각마다 코드 블록이 닫혀 있어야 한다");
        }
        assert!(parts[1].starts_with("```\n"));
        assert!(parts.last().unwrap().ends_with("끝"));
    }

    #[test]
    fn 도구를_부르는_메시지는_중간_단계다() {
        let frame = |content: Value| json!({"kind":"message_end","payload":{"event":{"message":{"role":"assistant","content":content}}}});
        assert!(calls_tools(&frame(json!([{"type":"text","text":"읽어 보겠습니다"},{"type":"toolCall","id":"c","name":"read","arguments":{}}]))));
        assert!(!calls_tools(&frame(json!([{"type":"text","text":"끝났습니다"}]))));
        assert!(!calls_tools(&json!({"kind":"message_end"})));
    }

    #[test]
    fn 미리보기는_한_줄로_줄인다() {
        assert_eq!(preview("가나\n다라   마", 20), "가나 다라 마");
        assert_eq!(preview("가나다라마바사", 3), "가나다…");
    }

    #[test]
    fn 끝난_assistant_메시지에서만_글을_꺼낸다() {
        let frame = |role: &str, content: Value| json!({"type":"event","kind":"message_end","payload":{"event_type":"message_end","event":{"type":"message_end","message":{"role":role,"content":content}}}});
        assert_eq!(assistant_text(&frame("assistant", json!([{"type":"text","text":"하나"},{"type":"toolCall","id":"c","name":"read","arguments":{}},{"type":"text","text":"둘"}]))), Some("하나\n\n둘".into()));
        assert_eq!(assistant_text(&frame("assistant", json!([{"type":"toolCall","id":"c","name":"read","arguments":{}}]))), None, "도구 호출만 있으면 보낼 글이 없다");
        assert_eq!(assistant_text(&frame("user", json!([{"type":"text","text":"질문"}]))), None);
        assert_eq!(assistant_text(&json!({"type":"event","kind":"message_update","payload":{"event":{"message":{"role":"assistant","content":[{"type":"text","text":"중간"}]}}}})), None, "스트리밍 중간 프레임은 보내지 않는다");
        let failed = json!({"type":"event","kind":"message_end","payload":{"event":{"message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Connection error."}}}});
        assert_eq!(assistant_text(&failed), Some("오류: Connection error.".into()));
    }
}
