//! 세션이 사용자에게 묻는 질문(ask)을 DM 글로 바꾸고, DM 답을 `ask.answer` 입력으로 바꾼다.
//!
//! 원본 계약(`tools/pending-asks.ts`): 답은 `{kind:"value", value}`(선택형이면 선택지 중 하나, 입력형이면 공백 아닌 글)이거나
//! `{kind:"control", controlId}`(켜진 컨트롤 중 하나)다.

use crate::card::{Card, Style, Tone};
use serde_json::{Value, json};

fn options(request: &Value) -> Vec<&str> {
    request.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

/// 켜진 컨트롤의 `(id, label)`.
fn controls(request: &Value) -> Vec<(&str, &str)> {
    request
        .get("controls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
        .filter_map(|c| Some((c.get("id")?.as_str()?, c.get("label")?.as_str()?)))
        .collect()
}

fn is_selector(request: &Value) -> bool {
    request.get("interaction").and_then(Value::as_str) == Some("selector")
}

/// 질문을 DM에 보낼 글로 만든다.
pub fn render(request: &Value) -> String {
    let mut out = format!("**질문** {}", request.get("question").and_then(Value::as_str).unwrap_or_default().trim());
    if is_selector(request) {
        let selected: Vec<&str> = request.get("selectedOptions").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let recommended = request.get("recommendedIndex").and_then(Value::as_u64);
        for (i, option) in options(request).iter().enumerate() {
            let mark = if selected.contains(option) { " [선택됨]" } else { "" };
            let hint = if recommended == Some(i as u64) { " (권장)" } else { "" };
            out.push_str(&format!("\n{}. {option}{hint}{mark}", i + 1));
        }
        out.push_str(if request.get("multi").and_then(Value::as_bool) == Some(true) { "\n번호로 답하면 선택이 켜지거나 꺼집니다." } else { "\n번호로 답해 주세요." });
    } else {
        let prefill = request.pointer("/editor/prefill").and_then(Value::as_str).unwrap_or_default();
        if !prefill.is_empty() {
            out.push_str(&format!("\n미리 채워진 글: {prefill}"));
        }
        out.push_str("\n답을 글로 써 주세요.");
    }
    for (_, label) in controls(request) {
        out.push_str(&format!("\n`!{}` 로 {label}", label.to_lowercase()));
    }
    out
}

/// DM 답을 `ask.answer`의 `answer`로 바꾼다. 맞지 않으면 사용자에게 보여 줄 안내를 돌려준다.
pub fn parse_answer(request: &Value, reply: &str) -> Result<Value, String> {
    let reply = reply.trim();
    if let Some(name) = reply.strip_prefix('!') {
        return controls(request)
            .into_iter()
            .find(|(id, label)| id.eq_ignore_ascii_case(name) || label.eq_ignore_ascii_case(name))
            .map(|(id, _)| json!({"kind": "control", "controlId": id}))
            .ok_or_else(|| format!("지금 쓸 수 없는 명령입니다: !{name}"));
    }
    if !is_selector(request) {
        return if reply.is_empty() { Err("빈 답은 보낼 수 없습니다.".to_string()) } else { Ok(json!({"kind": "value", "value": reply})) };
    }
    let options = options(request);
    let chosen = match reply.trim_end_matches('.').parse::<usize>() {
        Ok(n) => n.checked_sub(1).and_then(|i| options.get(i)).copied(),
        Err(_) => options.iter().find(|o| **o == reply).copied(),
    };
    chosen.map(|value| json!({"kind": "value", "value": value})).ok_or_else(|| format!("1~{} 사이 번호로 답해 주세요.", options.len()))
}

/// 메시지 하나에 달 수 있는 버튼 수(디스코드 한도). 넘으면 버튼 없이 번호로만 답하게 한다.
const BUTTON_LIMIT: usize = 25;

fn request_id(request: &Value) -> &str {
    request.get("id").and_then(Value::as_str).unwrap_or_default()
}

/// 질문을 카드로 만든다. 선택지는 번호 버튼으로, 켜진 컨트롤은 그 이름의 버튼으로 단다.
/// 버튼 id는 `ask:<질문 id>:<선택지 순번>`과 `askctl:<질문 id>:<컨트롤 id>`다.
pub fn card(request: &Value) -> Card {
    let id = request_id(request);
    let text = render(request);
    let mut card = Card::new("질문", text.strip_prefix("**질문** ").unwrap_or(&text), Tone::Warn);
    if is_selector(request) {
        let recommended = request.get("recommendedIndex").and_then(Value::as_u64);
        for (i, option) in options(request).iter().enumerate() {
            let style = if recommended == Some(i as u64) { Style::Primary } else { Style::Plain };
            card = card.button(&format!("ask:{id}:{i}"), &format!("{}. {option}", i + 1), style);
        }
    }
    for (control, label) in controls(request) {
        card = card.button(&format!("askctl:{id}:{control}"), label, Style::Go);
    }
    if card.buttons.len() > BUTTON_LIMIT {
        card.buttons.clear();
    }
    card
}

/// 닫힌 질문의 카드: 버튼을 떼고 결과 한 줄을 붙인다.
pub fn closed(request: &Value, outcome: &str) -> Card {
    let question = request.get("question").and_then(Value::as_str).unwrap_or_default().trim();
    Card::new("질문", &format!("{question}\n\n{outcome}"), Tone::Muted)
}

/// 버튼 id가 이 질문의 것이면 `ask.answer`의 `answer`를 돌려준다. 다른 질문의 버튼이면(이미 닫힌 질문) `None`.
pub fn component_answer(request: &Value, custom_id: &str) -> Option<Value> {
    let mut parts = custom_id.splitn(3, ':');
    let (kind, id, rest) = (parts.next()?, parts.next()?, parts.next()?);
    if id != request_id(request) {
        return None;
    }
    match kind {
        "ask" => options(request).get(rest.parse::<usize>().ok()?).map(|value| json!({"kind": "value", "value": value})),
        "askctl" => controls(request).into_iter().find(|(control, _)| *control == rest).map(|(control, _)| json!({"kind": "control", "controlId": control})),
        _ => None,
    }
}

/// 답을 사람이 읽을 글로: 고른 선택지나 컨트롤 이름.
pub fn answer_label(request: &Value, answer: &Value) -> String {
    match answer.get("kind").and_then(Value::as_str) {
        Some("control") => {
            let id = answer.get("controlId").and_then(Value::as_str).unwrap_or_default();
            controls(request).into_iter().find(|(control, _)| *control == id).map_or(id, |(_, label)| label).to_string()
        }
        _ => answer.get("value").and_then(Value::as_str).unwrap_or_default().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selector() -> Value {
        json!({"id":"a1","question":"어느 쪽으로 할까요?","options":["빠르게","안전하게","Other"],"interaction":"selector","recommendedIndex":1,
               "controls":[{"id":"next","kind":"navigation","label":"Next","enabled":false},{"id":"done","kind":"navigation","label":"Done","enabled":true}]})
    }

    #[test]
    fn 선택형_질문은_번호와_권장을_보여_준다() {
        assert_eq!(render(&selector()), "**질문** 어느 쪽으로 할까요?\n1. 빠르게\n2. 안전하게 (권장)\n3. Other\n번호로 답해 주세요.\n`!done` 로 Done");
        let mut multi = selector();
        multi["multi"] = json!(true);
        multi["selectedOptions"] = json!(["빠르게"]);
        assert!(render(&multi).contains("1. 빠르게 [선택됨]\n"));
        assert!(render(&multi).contains("켜지거나 꺼집니다"));
    }

    #[test]
    fn 선택형_답은_번호나_선택지_글만_받는다() {
        let r = selector();
        assert_eq!(parse_answer(&r, " 2 "), Ok(json!({"kind":"value","value":"안전하게"})));
        assert_eq!(parse_answer(&r, "3."), Ok(json!({"kind":"value","value":"Other"})));
        assert_eq!(parse_answer(&r, "빠르게"), Ok(json!({"kind":"value","value":"빠르게"})));
        assert_eq!(parse_answer(&r, "0"), Err("1~3 사이 번호로 답해 주세요.".into()));
        assert_eq!(parse_answer(&r, "4"), Err("1~3 사이 번호로 답해 주세요.".into()));
        assert_eq!(parse_answer(&r, "아무거나"), Err("1~3 사이 번호로 답해 주세요.".into()));
    }

    #[test]
    fn 컨트롤은_켜진_것만_받는다() {
        let r = selector();
        assert_eq!(parse_answer(&r, "!done"), Ok(json!({"kind":"control","controlId":"done"})));
        assert_eq!(parse_answer(&r, "!Done"), Ok(json!({"kind":"control","controlId":"done"})));
        assert_eq!(parse_answer(&r, "!next"), Err("지금 쓸 수 없는 명령입니다: !next".into()));
    }

    #[test]
    fn 입력형_질문은_글을_그대로_보낸다() {
        let r = json!({"id":"a2","question":"이름은?","options":[],"interaction":"custom_editor","editor":{"title":"t","prefill":"초안"},"controls":[]});
        assert_eq!(render(&r), "**질문** 이름은?\n미리 채워진 글: 초안\n답을 글로 써 주세요.");
        assert_eq!(parse_answer(&r, " 2 "), Ok(json!({"kind":"value","value":"2"})), "입력형에서는 숫자도 글이다");
        assert_eq!(parse_answer(&r, "  "), Err("빈 답은 보낼 수 없습니다.".into()));
    }

    #[test]
    fn 선택지와_컨트롤을_버튼으로_단다() {
        let out = card(&selector());
        assert_eq!(out.body, "어느 쪽으로 할까요?\n1. 빠르게\n2. 안전하게 (권장)\n3. Other\n번호로 답해 주세요.\n`!done` 로 Done");
        let ids: Vec<&str> = out.buttons.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, ["ask:a1:0", "ask:a1:1", "ask:a1:2", "askctl:a1:done"], "꺼진 컨트롤은 달지 않는다");
        assert_eq!(out.buttons[1].label, "2. 안전하게");
        assert_eq!((out.buttons[0].style, out.buttons[1].style, out.buttons[3].style), (Style::Plain, Style::Primary, Style::Go), "권장 선택지만 강조한다");
        assert!(ids.iter().all(|id| id.len() <= 64), "버튼 id는 텔레그램 한도(64바이트) 안이어야 한다");
    }

    #[test]
    fn 버튼이_25개를_넘으면_달지_않는다() {
        let with = |n: usize| json!({"id":"a","question":"q","interaction":"selector","options":(0..n).map(|i| format!("선택 {i}")).collect::<Vec<_>>(),"controls":[]});
        assert_eq!(card(&with(25)).buttons.len(), 25);
        assert!(card(&with(26)).buttons.is_empty());
        let editor = json!({"id":"a2","question":"이름은?","options":[],"interaction":"custom_editor","controls":[]});
        assert!(card(&editor).buttons.is_empty(), "입력형은 글로 답한다");
    }

    #[test]
    fn 버튼_id는_지금_질문의_것만_답이_된다() {
        let r = selector();
        assert_eq!(component_answer(&r, "ask:a1:1"), Some(json!({"kind":"value","value":"안전하게"})));
        assert_eq!(component_answer(&r, "askctl:a1:done"), Some(json!({"kind":"control","controlId":"done"})));
        assert_eq!(component_answer(&r, "ask:other:1"), None, "닫힌 질문의 버튼");
        assert_eq!(component_answer(&r, "ask:a1:9"), None);
        assert_eq!(component_answer(&r, "askctl:a1:next"), None, "꺼진 컨트롤");
        assert_eq!(component_answer(&r, "exit:a1:0"), None);
        assert_eq!(answer_label(&r, &json!({"kind":"control","controlId":"done"})), "Done");
        assert_eq!(answer_label(&r, &json!({"kind":"value","value":"빠르게"})), "빠르게");
        let done = closed(&r, "선택: 빠르게");
        assert_eq!((done.body.as_str(), done.tone, done.buttons.len()), ("어느 쪽으로 할까요?\n\n선택: 빠르게", Tone::Muted, 0));
    }
}
