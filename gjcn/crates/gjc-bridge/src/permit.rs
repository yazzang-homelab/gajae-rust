//! 도구 실행 허락(권한 요청): 조회 결과를 풀고 카드로 그린다. 여기에는 입출력이 없다.
//!
//! 세션 호스트의 외부 권한 채널을 쓴다(원본 `sdk/host/external-permissions.ts:158-332`).
//! 실측(`appclone/bench/host-permission-original.txt`, 0.20.0):
//!
//! - `permission.channel.set {"enabled":true}` 뒤로 명령 실행(bash)은 `permission.requests.list`에 요청으로 뜨고 답이 올 때까지 턴이 멈춘다.
//!   파일 읽기(read)와 파일 쓰기(write)는 묻지 않는다. 쓰기는 작업 폴더 밖이어도 묻지 않는다.
//!   원본이 묻는 도구는 셸 실행, `eval`, `python`, `recipe`, `bisect`, `delete`, `move`, 파일을 지우거나 옮기는 `edit`이다
//!   (원본 `session/agent-session.ts`의 `getPermissionIntent`, 셸 실행 말고는 돌려 보지 않았다). 켤 때 카드로 그 범위를 알린다.
//! - 요청: `{id, sessionId, toolCall:{toolName, title, kind, rawInput, …}, options:[{optionId, name, kind}], expiresAt}`.
//!   선택지의 `kind`는 `allow_once`·`allow_always`·`reject_once`·`reject_always`다.
//! - 60초 안에 답하지 않으면 도구는 돌지 않고 모델은 `Permission request cancelled`를 받는다.
//! - 요청이 떴다는 이벤트는 없다. 질문처럼 주기적으로 묻는다.
//! - 채널을 꺼도 세션의 권한 모드는 `prompt`로 남아 그 뒤의 명령이 모두 거절된다
//!   (`Tool call rejected because no permission provider is connected`). 그래서 끌 때 `permission_mode.set {"mode":"allow"}`도 같이 보낸다.
//!
//! 원본과 다른 점: 채널을 켜기 전의 권한 모드를 읽을 조회가 없어서, 끄면 TUI 세션의 기본인 `allow`로 되돌린다(켜기 전에 다른 모드였어도).
//!
//! 미구현: 거절하며 붙이는 한마디(`comment`), 명령 말고 다른 내용(`toolCall.content`·`locations`)의 표시.

use crate::card::{Card, Style, Tone};
use crate::text::preview;
use serde_json::Value;

/// 버튼 id의 머리. 버튼 id는 `permit:<요청 id>:<선택지 번호>`다.
pub const ACTION: &str = "permit";
/// 카드에 보이는 명령 글의 길이 상한(글자).
const SHOWN_LIMIT: usize = 1500;

/// `permission.requests.list`의 결과에서 채널이 켜져 있는지.
pub fn enabled(result: &Value) -> bool {
    result.get("enabled").and_then(Value::as_bool) == Some(true)
}

/// `permission.requests.list`의 결과에서 대기 중인 요청들.
pub fn requests(result: &Value) -> Vec<Value> {
    result.get("requests").and_then(Value::as_array).cloned().unwrap_or_default()
}

pub fn id_of(request: &Value) -> &str {
    request.get("id").and_then(Value::as_str).unwrap_or_default()
}

fn tool_name(request: &Value) -> &str {
    request.pointer("/toolCall/toolName").and_then(Value::as_str).unwrap_or("도구")
}

/// 무엇을 하려는지: `toolCall.title`(bash면 명령 글). 없으면 입력 원문.
fn what(request: &Value) -> String {
    let title = request.pointer("/toolCall/title").and_then(Value::as_str).unwrap_or_default().trim();
    let shown = if title.is_empty() { request.pointer("/toolCall/rawInput").map(Value::to_string).unwrap_or_default() } else { title.to_string() };
    // 카드 글의 코드 표시(`…`)가 글 안에서 닫히지 않게 한다. 여러 줄 명령은 한 줄로 보인다.
    preview(&shown.replace('`', "'"), SHOWN_LIMIT)
}

/// 선택지 종류의 버튼 글과 모양. 모르는 종류는 호스트가 준 이름을 그대로 쓴다.
fn button_of(option: &Value) -> (String, Style) {
    let name = option.get("name").and_then(Value::as_str).unwrap_or("?");
    match option.get("kind").and_then(Value::as_str) {
        Some("allow_once") => ("한 번 허락".to_string(), Style::Go),
        Some("allow_always") => ("늘 허락".to_string(), Style::Plain),
        Some("reject_once") => ("거절".to_string(), Style::Danger),
        Some("reject_always") => ("늘 거절".to_string(), Style::Plain),
        _ => (name.to_string(), Style::Plain),
    }
}

fn base(request: &Value, tone: Tone) -> Card {
    Card::new(&format!("허락을 구합니다 · {}", tool_name(request)), &format!("`{}`", what(request)), tone)
}

/// 대기 중인 요청의 카드. 선택지마다 버튼을 단다.
pub fn card(request: &Value) -> Card {
    let options = request.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
    options
        .iter()
        .enumerate()
        .fold(base(request, Tone::Warn), |card, (index, option)| {
            let (label, style) = button_of(option);
            card.button(&format!("{ACTION}:{}:{index}", id_of(request)), &label, style)
        })
        .footer("1분 안에 답하지 않으면 이 호출은 취소됩니다")
}

/// 끝난 요청의 카드(버튼 없음). `outcome`은 어떻게 끝났는지.
pub fn closed(request: &Value, outcome: &str, tone: Tone) -> Card {
    let mut card = base(request, tone);
    card.body = format!("{}\n\n{outcome}", card.body);
    card
}

/// 버튼 id의 꼬리(`<요청 id>:<선택지 번호>`)를 푼다.
pub fn target(tail: &str) -> Option<(&str, usize)> {
    let (id, index) = tail.rsplit_once(':')?;
    Some((id, index.parse().ok()?))
}

/// 요청의 `index`번째 선택지의 `(optionId, 답한 뒤 보일 글, 허락인지)`.
pub fn choice(request: &Value, index: usize) -> Option<(String, String, bool)> {
    let option = request.get("options")?.as_array()?.get(index)?;
    let option_id = option.get("optionId")?.as_str()?.to_string();
    let kind = option.get("kind").and_then(Value::as_str).unwrap_or_default();
    let done = match kind {
        "allow_once" => "한 번 허락했습니다".to_string(),
        "allow_always" => "늘 허락하기로 했습니다(이 세션에서 이 도구는 다시 묻지 않습니다)".to_string(),
        "reject_once" => "거절했습니다".to_string(),
        "reject_always" => "늘 거절하기로 했습니다".to_string(),
        _ => format!("답했습니다: {}", option.get("name").and_then(Value::as_str).unwrap_or(&option_id)),
    };
    Some((option_id, done, kind.starts_with("allow")))
}

/// `/approve`가 할 일.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    /// 지금 상태를 보여 준다.
    Show,
    On,
    Off,
    /// 모르는 말. 쓰는 법을 알려 준다.
    Unknown,
}

/// `/approve`에 붙은 글. `on`·`off`(대소문자 무시)만 받는다.
pub fn switch(arg: Option<&str>) -> Switch {
    match arg.unwrap_or_default().trim().to_lowercase().as_str() {
        "" => Switch::Show,
        "on" => Switch::On,
        "off" => Switch::Off,
        _ => Switch::Unknown,
    }
}

/// 지금 상태를 보여 주는 카드.
pub fn status(on: bool, waiting: usize) -> Card {
    if on {
        Card::new("허락 받기: 켜짐", &format!("이 세션의 명령 실행은 이 창에서 허락해야 돕니다. 기다리는 요청 {waiting}개.\n끄려면 `/approve off`."), Tone::Info)
    } else {
        Card::new("허락 받기: 꺼짐", "도구는 묻지 않고 돕니다. 켜려면 `/approve on`.", Tone::Muted)
    }
}

pub fn usage() -> Card {
    Card::new("허락 받기", "`/approve on`으로 켜고 `/approve off`로 끕니다. 비우면 지금 상태를 보여 줍니다.", Tone::Muted)
}

/// 켰을 때의 카드. 켜면 세션 전체에 영향이 간다는 것을 알린다.
pub fn turned_on() -> Card {
    Card::new(
        "허락 받기를 켰습니다",
        "이제 이 세션이 명령을 실행하려 하면 이 창에 물어봅니다. 터미널에서 시작한 작업도 같습니다.\n1분 안에 답하지 않으면 그 호출은 취소되고, 이 봇이 꺼져 있는 동안에도 그렇습니다.\n묻는 것은 명령·코드 실행과 파일 지우기·옮기기입니다. 파일 쓰기와 고치기는 묻지 않고 합니다.",
        Tone::Good,
    )
    .footer("끄려면 /approve off")
}

pub fn turned_off() -> Card {
    Card::new("허락 받기를 껐습니다", "도구는 다시 묻지 않고 돕니다.", Tone::Good)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 실측한 요청 모양(`appclone/bench/host-permission-original.txt`).
    fn request() -> Value {
        json!({
            "id": "468bfeb1-205c-485b-8d79-bb77f81d8fbf", "sessionId": "s1",
            "toolCall": {"toolCallId": "call_b1", "toolName": "bash", "title": "echo 허락됨 > allowed.txt", "kind": "execute", "status": "pending", "rawInput": {"command": "echo 허락됨 > allowed.txt", "timeout": 300}},
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}, {"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}, {"optionId": "reject_always", "name": "Always reject", "kind": "reject_always"}
            ],
            "expiresAt": "2026-11-11T15:29:03.684Z"
        })
    }

    #[test]
    fn 조회_결과를_푼다() {
        let listed = json!({"sessionId": "s1", "enabled": true, "requests": [request()]});
        assert!(enabled(&listed), "채널이 켜져 있다");
        assert_eq!(requests(&listed).len(), 1);
        assert!(!enabled(&json!({"sessionId": "s1", "enabled": false, "requests": []})));
        assert!(requests(&json!(null)).is_empty() && !enabled(&json!(null)), "모양이 다르면 꺼진 것으로 본다");
    }

    #[test]
    fn 카드에_명령과_선택지_버튼이_있다() {
        let card = card(&request());
        assert_eq!(card.title, "허락을 구합니다 · bash");
        assert_eq!(card.body, "`echo 허락됨 > allowed.txt`");
        let buttons: Vec<(&str, &str)> = card.buttons.iter().map(|b| (b.id.as_str(), b.label.as_str())).collect();
        assert_eq!(
            buttons,
            [
                ("permit:468bfeb1-205c-485b-8d79-bb77f81d8fbf:0", "한 번 허락"),
                ("permit:468bfeb1-205c-485b-8d79-bb77f81d8fbf:1", "늘 허락"),
                ("permit:468bfeb1-205c-485b-8d79-bb77f81d8fbf:2", "거절"),
                ("permit:468bfeb1-205c-485b-8d79-bb77f81d8fbf:3", "늘 거절")
            ]
        );
        assert!(card.buttons.iter().all(|b| b.id.len() <= 64), "버튼 id는 64바이트를 넘지 않는다(텔레그램 callback_data 한도)");
        let done = closed(&request(), "거절했습니다", Tone::Muted);
        assert!(done.buttons.is_empty() && done.body == "`echo 허락됨 > allowed.txt`\n\n거절했습니다", "끝난 요청에는 버튼이 없고 결과가 보인다");
    }

    #[test]
    fn 명령이_없으면_입력_원문을_보이고_코드_표시를_닫지_않는다() {
        let mut odd = request();
        odd["toolCall"]["title"] = json!("");
        assert!(card(&odd).body.contains("\"command\""), "제목이 없으면 입력 원문");
        odd["toolCall"]["title"] = json!("echo `date`\n끝");
        assert_eq!(card(&odd).body, "`echo 'date' 끝`");
    }

    #[test]
    fn 버튼을_선택지로_푼다() {
        assert_eq!(target("468bfeb1-205c-485b-8d79-bb77f81d8fbf:2"), Some(("468bfeb1-205c-485b-8d79-bb77f81d8fbf", 2)));
        assert_eq!(target("번호없음"), None);
        assert_eq!(target("id:둘"), None);
        assert_eq!(choice(&request(), 0), Some(("allow_once".into(), "한 번 허락했습니다".into(), true)));
        assert_eq!(choice(&request(), 2), Some(("reject_once".into(), "거절했습니다".into(), false)));
        assert_eq!(choice(&request(), 9), None, "없는 번호");
    }

    #[test]
    fn 켜고_끄는_말을_푼다() {
        assert_eq!((switch(None), switch(Some(" ON ")), switch(Some("off"))), (Switch::Show, Switch::On, Switch::Off));
        assert_eq!(switch(Some("켜")), Switch::Unknown, "모르는 말은 쓰는 법을 알려 준다");
    }
}
