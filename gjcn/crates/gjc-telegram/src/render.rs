//! 텔레그램 모양으로 바꾸기: 글을 HTML로, 카드를 글과 인라인 키보드로, 받은 소식을 풀기. 여기에는 입출력이 없다.

use gjc_bridge::card::Card;
use gjc_bridge::commands::SPECS;
use gjc_bridge::image::Attachment;
use serde_json::{Value, json};

/// 텔레그램 한도: 버튼 값은 64바이트, 메시지 하나에 버튼 100개.
pub const CALLBACK_LIMIT: usize = 64;
const BUTTON_LIMIT: usize = 100;
const BUTTON_TEXT_LIMIT: usize = 60;

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// 코드가 아닌 글 조각: 이스케이프하고 짝이 맞는 `**굵게**`만 태그로 바꾼다.
fn inline_plain(text: &str) -> String {
    let parts: Vec<&str> = text.split("**").collect();
    // 조각 수가 짝수면 `**`가 홀수 개다: 마지막 것은 짝이 없으니 글자 그대로 둔다.
    let paired = if parts.len().is_multiple_of(2) { parts.len().saturating_sub(2) } else { parts.len().saturating_sub(1) };
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push_str(if i > paired { "**" } else if i % 2 == 1 { "<b>" } else { "</b>" });
        }
        out.push_str(&escape(part));
    }
    out
}

/// 한 줄 안의 표시를 바꾼다: `` `코드` ``와 `**굵게**`. 짝이 없는 표시는 글자 그대로 둔다.
fn inline(line: &str) -> String {
    let parts: Vec<&str> = line.split('`').collect();
    let paired = if parts.len().is_multiple_of(2) { parts.len().saturating_sub(2) } else { parts.len().saturating_sub(1) };
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > paired {
            out.push('`');
            out.push_str(&inline_plain(part));
        } else if i % 2 == 1 {
            out.push_str(&format!("<code>{}</code>", escape(part)));
        } else {
            out.push_str(&inline_plain(part));
        }
    }
    out
}

/// 마크다운 글을 텔레그램 HTML로 바꾼다. 다루는 것은 코드 울타리, `` `코드` ``, `**굵게**`, `#` 제목뿐이고 나머지는 글자 그대로 보인다.
/// 태그는 항상 짝을 맞춰 내므로 텔레그램이 구문 오류로 거절하지 않는다.
pub fn html(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut code: Option<Vec<&str>> = None;
    for line in text.split('\n') {
        if line.trim_start().starts_with("```") {
            match code.take() {
                Some(lines) => out.push(format!("<pre>{}</pre>", escape(&lines.join("\n")))),
                None => code = Some(Vec::new()),
            }
            continue;
        }
        match &mut code {
            Some(lines) => lines.push(line),
            None => {
                let heading = line.trim_start_matches('#');
                if heading.len() < line.len() && line.len() - heading.len() <= 6 && heading.starts_with(' ') {
                    out.push(format!("<b>{}</b>", inline(heading.trim()).replace("<b>", "").replace("</b>", "")));
                } else {
                    out.push(inline(line));
                }
            }
        }
    }
    // 닫히지 않은 울타리는 끝까지 코드로 본다.
    if let Some(lines) = code {
        out.push(format!("<pre>{}</pre>", escape(&lines.join("\n"))));
    }
    out.join("\n")
}

/// 보낼 글 한 통의 본문.
pub fn text_body(text: &str) -> Value {
    json!({"text": html(text), "parse_mode": "HTML"})
}

/// 서식 없이 보내는 본문. HTML로 보낸 것이 거절됐을 때 쓴다.
pub fn plain_body(text: &str) -> Value {
    json!({"text": text})
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

/// 카드를 메시지 본문으로 그린다. 메뉴는 선택지마다 한 줄짜리 버튼으로, 버튼은 글 길이에 따라 한 줄에 1~3개씩 놓는다.
/// 버튼 값이 64바이트를 넘으면 `shorten`이 준 짧은 값을 대신 싣는다. 버튼이 없으면 빈 키보드를 실어 옛 버튼을 뗀다.
pub fn message(card: &Card, shorten: &mut dyn FnMut(&str) -> String) -> Value {
    let mut text = format!("<b>{}</b>", escape(&card.title));
    if !card.body.is_empty() {
        text.push_str(&format!("\n\n{}", html(&card.body)));
    }
    if !card.fields.is_empty() {
        text.push('\n');
        for field in &card.fields {
            text.push_str(&format!("\n<b>{}</b>  {}", escape(&field.name), inline(&field.value)));
        }
    }
    if let Some(footer) = &card.footer {
        text.push_str(&format!("\n\n<i>{}</i>", escape(footer)));
    }
    let mut data = |id: &str| if id.len() <= CALLBACK_LIMIT { id.to_string() } else { shorten(id) };
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for menu in &card.menus {
        for option in &menu.options {
            let label = if option.note.is_empty() { option.label.clone() } else { format!("{} · {}", option.label, option.note) };
            rows.push(vec![json!({"text": clip(&label, BUTTON_TEXT_LIMIT), "callback_data": data(&format!("{}:{}", menu.id, option.value))})]);
        }
    }
    let longest = card.buttons.iter().map(|b| b.label.chars().count()).max().unwrap_or(0);
    let per_row = if longest <= 12 { 3 } else if longest <= 22 { 2 } else { 1 };
    for chunk in card.buttons.chunks(per_row) {
        rows.push(chunk.iter().map(|b| json!({"text": clip(&b.label, BUTTON_TEXT_LIMIT), "callback_data": data(&b.id)})).collect());
    }
    // 메시지 하나의 버튼 한도를 넘는 줄은 싣지 않는다.
    let mut used = 0;
    rows.retain(|row| {
        used += row.len();
        used <= BUTTON_LIMIT
    });
    json!({"text": text, "parse_mode": "HTML", "reply_markup": {"inline_keyboard": rows}})
}

/// 등록할 명령 목록.
pub fn command_list() -> Value {
    SPECS.iter().map(|s| json!({"command": s.name, "description": s.description})).collect()
}

/// `/start`·`/help` 답에 넣을 명령 안내 글.
pub fn help_text() -> String {
    let lines: Vec<String> = SPECS.iter().map(|s| format!("/{} — {}", s.name, s.description)).collect();
    format!("여기에 쓰는 글은 연결된 gjc 세션에 전달합니다.\n\n{}", lines.join("\n"))
}

/// 받은 소식 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// 개인 대화의 글. `attachments`는 붙어 온 사진·파일이다(내용은 필요할 때 `source`의 file_id로 받는다).
    /// `album`은 여러 장을 한 번에 보냈을 때 그 묶음의 id(`media_group_id`)다. 묶음은 한 장씩 메시지 여러 통으로 온다.
    /// `sent`는 보낸 시각(`date`, 유닉스 초)이다.
    Text { message_id: i64, chat: i64, from: i64, text: String, attachments: Vec<Attachment>, album: Option<String>, sent: Option<i64> },
    /// 버튼 누름. `message_id`는 버튼이 달린 메시지다.
    Button { callback_id: String, chat: i64, from: i64, message_id: i64, data: String },
    /// 다루지 않는 소식(개인 대화가 아닌 곳의 글, 수정된 글 등).
    Other,
}

/// 메시지에 붙어 온 사진·파일을 푼다. 텔레그램이 형식을 알려 주지 않는 것(영상·소리 등)에는 종류에 맞는 형식을 적어 둔다.
fn attachments(message: &Value) -> Vec<Attachment> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let one = |v: &Value, name: &str, mime: Option<String>| Some(Attachment { name: text(v, "file_name").unwrap_or_else(|| name.to_string()), mime, size: v.get("file_size").and_then(Value::as_u64), source: text(v, "file_id")? });
    let mut out = Vec::new();
    // 사진은 같은 그림의 여러 크기가 작은 것부터 온다. 가장 큰 것(마지막)만 쓴다. 텔레그램은 형식을 알려 주지 않는다(JPEG).
    if let Some(largest) = message.get("photo").and_then(Value::as_array).and_then(|sizes| sizes.last()) {
        out.extend(one(largest, "사진", None));
    }
    // 움직이는 그림(animation)에는 옛 클라이언트용으로 같은 파일이 document로도 들어 있다. 한 번만 센다.
    if let Some(v) = message.get("animation") {
        out.extend(one(v, "움직이는 그림", Some(text(v, "mime_type").unwrap_or_else(|| "video/mp4".into()))));
    } else if let Some(v) = message.get("document") {
        out.extend(one(v, "파일", text(v, "mime_type")));
    }
    if let Some(v) = message.get("sticker") {
        let flag = |key: &str| v.get(key).and_then(Value::as_bool) == Some(true);
        // 움직이지 않는 스티커는 WebP다. 형식을 알려 주지 않으므로 받아 보고 정한다.
        let mime = if flag("is_video") { Some("video/webm".to_string()) } else if flag("is_animated") { Some("application/x-tgsticker".to_string()) } else { None };
        out.extend(one(v, "스티커", mime));
    }
    for (key, name, fallback) in [("video", "영상", "video/mp4"), ("video_note", "영상 쪽지", "video/mp4"), ("audio", "소리", "audio/mpeg"), ("voice", "음성", "audio/ogg")] {
        if let Some(v) = message.get(key) {
            out.extend(one(v, name, Some(text(v, "mime_type").unwrap_or_else(|| fallback.into()))));
        }
    }
    out
}

/// `getUpdates` 원소를 푼다. 돌려주는 첫 값은 `update_id`다.
pub fn parse_update(update: &Value) -> Option<(i64, Update)> {
    let id = update.get("update_id")?.as_i64()?;
    let int = |p: &str| update.pointer(p).and_then(Value::as_i64);
    let parsed = if let Some(message) = update.get("message") {
        let private = message.pointer("/chat/type").and_then(Value::as_str) == Some("private");
        match (private, int("/message/message_id"), int("/message/chat/id"), int("/message/from/id")) {
            (true, Some(message_id), Some(chat), Some(from)) => {
                let text = message.get("text").or_else(|| message.get("caption")).and_then(Value::as_str).unwrap_or_default().to_string();
                let album = message.get("media_group_id").and_then(Value::as_str).map(str::to_string);
                Update::Text { message_id, chat, from, text, attachments: attachments(message), album, sent: int("/message/date") }
            }
            _ => Update::Other,
        }
    } else if let Some(callback) = update.get("callback_query") {
        match (callback.get("id").and_then(Value::as_str), int("/callback_query/message/chat/id"), int("/callback_query/from/id"), int("/callback_query/message/message_id"), callback.get("data").and_then(Value::as_str)) {
            (Some(callback_id), Some(chat), Some(from), Some(message_id), Some(data)) => Update::Button { callback_id: callback_id.to_string(), chat, from, message_id, data: data.to_string() },
            _ => Update::Other,
        }
    } else {
        Update::Other
    };
    Some((id, parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_bridge::card::{MenuOption, Style, Tone};
    use gjc_bridge::commands;

    #[test]
    fn 글을_html로_바꾼다() {
        assert_eq!(html("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(html("**굵게** 와 `코드 <x>` 와 **또**"), "<b>굵게</b> 와 <code>코드 &lt;x&gt;</code> 와 <b>또</b>");
        assert_eq!(html("`a**b**c`"), "<code>a**b**c</code>", "코드 안의 표시는 그대로 둔다");
        assert_eq!(html("## 제목 **강조**\n본문"), "<b>제목 강조</b>\n본문");
        assert_eq!(html("#해시태그 는 제목이 아니다"), "#해시태그 는 제목이 아니다");
        assert_eq!(html("앞\n```rust\nlet a = 1 < 2;\n**x**\n```\n뒤"), "앞\n<pre>let a = 1 &lt; 2;\n**x**</pre>\n뒤");
    }

    #[test]
    fn 짝이_없는_표시는_글자_그대로_둔다() {
        assert_eq!(html("값은 `열린 채"), "값은 `열린 채");
        assert_eq!(html("`a` 와 `b"), "<code>a</code> 와 `b");
        assert_eq!(html("2 ** 3 = 8"), "2 ** 3 = 8");
        assert_eq!(html("**a** ** b"), "<b>a</b> ** b");
        assert_eq!(html("```\n닫히지 않은 <코드>"), "<pre>닫히지 않은 &lt;코드&gt;</pre>");
        // 어떤 입력이든 여는 태그와 닫는 태그 수가 같다.
        for sample in ["**", "`", "** ` ** `", "``` ` **", "a**b`c**d`e", "# `x", "****", "```\n```\n```"] {
            let out = html(sample);
            for tag in ["b", "code", "pre"] {
                assert_eq!(out.matches(&format!("<{tag}>")).count(), out.matches(&format!("</{tag}>")).count(), "{sample:?} → {out:?}");
            }
        }
    }

    fn keys(body: &Value) -> Vec<Vec<(String, String)>> {
        body["reply_markup"]["inline_keyboard"].as_array().unwrap().iter().map(|row| row.as_array().unwrap().iter().map(|b| (b["text"].as_str().unwrap().to_string(), b["callback_data"].as_str().unwrap().to_string())).collect()).collect()
    }

    fn no_shorten(id: &str) -> String {
        panic!("줄일 일이 없어야 한다: {id}")
    }

    #[test]
    fn 카드를_글과_키보드로_그린다() {
        let plain = message(&Card::new("제목 <1>", "본문 `x`", Tone::Good), &mut no_shorten);
        assert_eq!(plain, json!({"text":"<b>제목 &lt;1&gt;</b>\n\n본문 <code>x</code>","parse_mode":"HTML","reply_markup":{"inline_keyboard":[]}}), "버튼이 없으면 빈 키보드로 옛 버튼을 뗀다");

        let status = message(&Card::new("세션 상태", "", Tone::Warn).field("상태", "작업 중", true).field("모델", "`mock/m`", true).footer("세션 s1"), &mut no_shorten);
        assert_eq!(status["text"], "<b>세션 상태</b>\n\n<b>상태</b>  작업 중\n<b>모델</b>  <code>mock/m</code>\n\n<i>세션 s1</i>");

        let confirm = message(&commands::confirm("exit", "s1", "세션 끝내기", "끝낼까요?", "끝내기"), &mut no_shorten);
        assert_eq!(keys(&confirm), [[("끝내기".to_string(), "exit:s1".to_string()), ("취소".to_string(), "cancel".to_string())]]);
    }

    #[test]
    fn 메뉴는_선택지마다_한_줄_버튼으로_그린다() {
        let card = Card::new("모델", "", Tone::Info).menu("model", "고르세요", vec![MenuOption { label: "m0".into(), value: "oci/m0".into(), note: "Model 0".into() }, MenuOption { label: "m1".into(), value: "oci/m1".into(), note: String::new() }]).button("ask:a:0", "1. 아주 긴 선택지 글이라서 한 줄에 하나만 놓는다", Style::Plain).button("ask:a:1", "2. 짧게", Style::Primary);
        let out = message(&card, &mut no_shorten);
        assert_eq!(keys(&out), [vec![("m0 · Model 0".to_string(), "model:oci/m0".to_string())], vec![("m1".to_string(), "model:oci/m1".to_string())], vec![("1. 아주 긴 선택지 글이라서 한 줄에 하나만 놓는다".to_string(), "ask:a:0".to_string())], vec![("2. 짧게".to_string(), "ask:a:1".to_string())]]);
    }

    #[test]
    fn 긴_버튼_값은_줄이고_버튼은_100개까지만_싣는다() {
        let long = format!("oci-opencodex/openrouter/{}", "x".repeat(60));
        let card = Card::new("모델", "", Tone::Info).menu("model", "", vec![MenuOption { label: "긴 것".into(), value: long.clone(), note: String::new() }]);
        let mut asked = Vec::new();
        let out = message(&card, &mut |id| {
            asked.push(id.to_string());
            "~7".to_string()
        });
        assert_eq!(keys(&out), [[("긴 것".to_string(), "~7".to_string())]]);
        assert_eq!(asked, [format!("model:{long}")]);

        let mut many = Card::new("많다", "", Tone::Info);
        for group in 0..5 {
            many = many.menu("model", "", (0..25).map(|i| MenuOption { label: format!("m{group}-{i}"), value: format!("p/m{group}-{i}"), note: String::new() }).collect());
        }
        assert_eq!(keys(&message(&many, &mut no_shorten)).len(), 100);
        let wide = (0..9).fold(Card::new("강도", "", Tone::Info), |c, i| c.button(&format!("effort:l{i}"), &format!("l{i}"), Style::Plain));
        assert_eq!(keys(&message(&wide, &mut no_shorten)).iter().map(Vec::len).collect::<Vec<_>>(), [3, 3, 3], "짧은 버튼은 한 줄에 셋");
    }

    #[test]
    fn 명령_목록은_텔레그램_제약을_지킨다() {
        let list = command_list();
        assert_eq!(list.as_array().unwrap().len(), 25);
        assert_eq!(list[0], json!({"command":"status","description":"세션 상태: 모델, 추론 강도, 진행 여부, 컨텍스트 사용량"}));
        assert!(help_text().contains("/resume — 지난 세션을 이어서 합니다"));
    }

    #[test]
    fn 붙어_온_파일을_푼다() {
        let file = |name: &str, mime: Option<&str>, size: Option<u64>, id: &str| Attachment { name: name.into(), mime: mime.map(str::to_string), size, source: id.into() };
        let document = json!({"document":{"file_id":"d1","file_name":"화면.png","mime_type":"image/png","file_size":1234}});
        assert_eq!(attachments(&document), [file("화면.png", Some("image/png"), Some(1234), "d1")]);
        // 움직이는 그림은 animation과 document 둘 다에 들어 온다. 한 번만 세고, 이미지가 아닌 것으로 표시한다.
        let animation = json!({"animation":{"file_id":"a1","mime_type":"video/mp4","file_size":10},"document":{"file_id":"a1","mime_type":"video/mp4"}});
        assert_eq!(attachments(&animation), [file("움직이는 그림", Some("video/mp4"), Some(10), "a1")]);
        assert_eq!(attachments(&json!({"sticker":{"file_id":"s1","is_animated":false,"is_video":false}})), [file("스티커", None, None, "s1")], "움직이지 않는 스티커는 받아 보고 정한다");
        assert_eq!(attachments(&json!({"sticker":{"file_id":"s2","is_video":true}})), [file("스티커", Some("video/webm"), None, "s2")]);
        assert_eq!(attachments(&json!({"voice":{"file_id":"v1","file_size":5}})), [file("음성", Some("audio/ogg"), Some(5), "v1")]);
        assert_eq!(attachments(&json!({"photo":[{"width":1}]})), [], "file_id가 없으면 받을 수 없다");
        assert_eq!(attachments(&json!({"text":"글만"})), []);
    }

    #[test]
    fn 받은_소식을_푼다() {
        let text = json!({"update_id":10,"message":{"message_id":5,"from":{"id":42},"chat":{"id":42,"type":"private"},"date":1800000000,"text":"안녕"}});
        assert_eq!(parse_update(&text), Some((10, Update::Text { message_id: 5, chat: 42, from: 42, text: "안녕".into(), attachments: vec![], album: None, sent: Some(1_800_000_000) })));
        let photo = json!({"update_id":11,"message":{"message_id":6,"from":{"id":42},"chat":{"id":42,"type":"private"},"caption":"이거 봐","media_group_id":"g1",
            "photo":[{"file_id":"작은것","file_size":900,"width":90,"height":90},{"file_id":"큰것","file_size":52000,"width":1280,"height":720}]}});
        let largest = Attachment { name: "사진".into(), mime: None, size: Some(52000), source: "큰것".into() };
        assert_eq!(parse_update(&photo), Some((11, Update::Text { message_id: 6, chat: 42, from: 42, text: "이거 봐".into(), attachments: vec![largest], album: Some("g1".into()), sent: None })), "사진은 가장 큰 크기 하나만");
        let group = json!({"update_id":12,"message":{"message_id":7,"from":{"id":42},"chat":{"id":-100,"type":"supergroup"},"text":"x"}});
        assert_eq!(parse_update(&group), Some((12, Update::Other)), "개인 대화가 아니면 다루지 않는다");
        let button = json!({"update_id":13,"callback_query":{"id":"cb1","from":{"id":42},"message":{"message_id":9,"chat":{"id":42,"type":"private"}},"data":"exit:s1"}});
        assert_eq!(parse_update(&button), Some((13, Update::Button { callback_id: "cb1".into(), chat: 42, from: 42, message_id: 9, data: "exit:s1".into() })));
        assert_eq!(parse_update(&json!({"update_id":14,"edited_message":{}})), Some((14, Update::Other)));
        assert_eq!(parse_update(&json!({"message":{}})), None);
    }
}
