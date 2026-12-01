//! 디스코드 모양으로 바꾸기: 명령 등록 정의, 받은 인터랙션 풀기, 카드를 임베드와 컴포넌트로 그리기. 여기에는 입출력이 없다.

use gjc_bridge::card::{Card, Style, Tone};
use gjc_bridge::commands::{self, Command, SPECS};
use serde_json::{Value, json};

/// 디스코드 한도.
const CHOICE_LIMIT: usize = 25;
const CHOICE_TEXT_LIMIT: usize = 100;
const BUTTONS_PER_ROW: usize = 5;
const BUTTON_LABEL_LIMIT: usize = 80;

fn color(tone: Tone) -> u32 {
    match tone {
        Tone::Info => 0x5865F2,
        Tone::Good => 0x57F287,
        Tone::Bad => 0xED4245,
        Tone::Warn => 0xFEE75C,
        Tone::Muted => 0x99AAB5,
    }
}

/// 등록할 전역 명령. DM에서만 보이게 한다(`contexts: [1]` = BOT_DM).
pub fn definitions() -> Value {
    let commands: Vec<Value> = SPECS
        .iter()
        .map(|spec| {
            let options: Vec<Value> = spec.options.iter().map(|o| json!({"type": 3, "name": o.name, "description": o.description, "required": o.required, "autocomplete": o.suggest})).collect();
            json!({"name": spec.name, "description": spec.description, "type": 1, "integration_types": [0], "contexts": [1], "options": options})
        })
        .collect();
    Value::Array(commands)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Command(Command),
    /// 입력 중인 옵션의 자동 완성. `command`의 `option`에 `typed`까지 쳤다.
    Autocomplete { command: String, option: String, typed: String },
    /// 버튼이나 선택 메뉴. `values`는 선택 메뉴에서 고른 값이다.
    Component { custom_id: String, values: Vec<String> },
    /// 모르는 명령이나 인터랙션 종류.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interaction {
    pub id: String,
    pub token: String,
    pub user_id: String,
    pub kind: Kind,
}

fn options(data: &Value) -> Vec<&Value> {
    data.get("options").and_then(Value::as_array).into_iter().flatten().collect()
}

/// INTERACTION_CREATE의 `d`를 푼다. 필수 필드가 없으면 `None`.
pub fn parse(d: &Value) -> Option<Interaction> {
    let text = |p: &str| d.pointer(p).and_then(Value::as_str).map(str::to_string);
    // DM에서는 `user`, 서버에서는 `member.user`에 보낸 사람이 있다.
    let user_id = text("/user/id").or_else(|| text("/member/user/id"))?;
    let data = d.get("data").unwrap_or(&Value::Null);
    let kind = match d.get("type").and_then(Value::as_u64) {
        Some(2) => {
            let option = |name: &str| options(data).into_iter().find(|o| o.get("name").and_then(Value::as_str) == Some(name)).and_then(|o| o.get("value")).and_then(Value::as_str).map(str::to_string);
            commands::from_options(data.get("name").and_then(Value::as_str).unwrap_or_default(), option).map_or(Kind::Unknown, Kind::Command)
        }
        Some(4) => {
            let focused = options(data).into_iter().find(|o| o.get("focused").and_then(Value::as_bool) == Some(true));
            match (data.get("name").and_then(Value::as_str), focused) {
                (Some(name), Some(o)) => Kind::Autocomplete {
                    command: name.to_string(),
                    option: o.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                    typed: o.get("value").and_then(Value::as_str).unwrap_or_default().to_string(),
                },
                _ => Kind::Unknown,
            }
        }
        Some(3) => Kind::Component {
            custom_id: data.get("custom_id").and_then(Value::as_str).unwrap_or_default().to_string(),
            values: data.get("values").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect(),
        },
        _ => Kind::Unknown,
    };
    Some(Interaction { id: text("/id")?, token: text("/token")?, user_id, kind })
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

/// 카드를 메시지 본문(임베드 하나 + 컴포넌트)으로 그린다. 버튼과 메뉴가 없으면 `components`는 빈 배열이다(고칠 때 옛 버튼을 뗀다).
pub fn message(card: &Card) -> Value {
    let mut embed = json!({"title": clip(&card.title, 256)});
    if !card.body.is_empty() {
        embed["description"] = json!(clip(&card.body, 4096));
    }
    embed["color"] = json!(color(card.tone));
    if !card.fields.is_empty() {
        embed["fields"] = card.fields.iter().map(|f| json!({"name": f.name, "value": clip(&f.value, 1024), "inline": f.inline})).collect();
    }
    if let Some(footer) = &card.footer {
        embed["footer"] = json!({"text": footer});
    }
    let mut rows: Vec<Value> = Vec::new();
    for (index, menu) in card.menus.iter().enumerate() {
        let options: Vec<Value> = menu.options.iter().filter(|o| o.value.chars().count() <= CHOICE_TEXT_LIMIT).take(CHOICE_LIMIT).map(|o| json!({"label": clip(&o.label, 100), "value": o.value, "description": clip(&o.note, 100)})).collect();
        // 한 메시지 안의 컴포넌트 id는 서로 달라야 한다. 같은 id의 메뉴가 또 나오면 `:#순번`을 붙인다(고른 값은 `values`로 오므로 엔진은 뒤를 보지 않는다).
        let custom_id = if card.menus.iter().take(index).any(|m| m.id == menu.id) { format!("{}:#{index}", menu.id) } else { menu.id.clone() };
        let mut select = json!({"type": 3, "custom_id": custom_id, "placeholder": menu.placeholder, "min_values": 1, "max_values": 1, "options": options});
        if let Some(options) = select["options"].as_array_mut() {
            // 설명이 빈 선택지는 그 키를 뺀다(디스코드는 빈 문자열 설명을 받지 않는다).
            for option in options {
                if option["description"] == "" && let Some(map) = option.as_object_mut() {
                    map.remove("description");
                }
            }
        }
        rows.push(json!({"type": 1, "components": [select]}));
    }
    let buttons: Vec<Value> = card
        .buttons
        .iter()
        .map(|b| {
            let style = match b.style {
                Style::Primary => 1,
                Style::Plain => 2,
                Style::Go => 3,
                Style::Danger => 4,
            };
            json!({"type": 2, "style": style, "label": clip(&b.label, BUTTON_LABEL_LIMIT), "custom_id": b.id})
        })
        .collect();
    rows.extend(buttons.chunks(BUTTONS_PER_ROW).map(|row| json!({"type": 1, "components": row})));
    json!({"embeds": [embed], "components": rows})
}

/// 자동 완성 답. 후보 `(보이는 글, 값)` 가운데 값이 한도 안인 것을 최대 25개 싣는다.
pub fn choices(candidates: &[(String, String)]) -> Value {
    let picked: Vec<Value> = candidates.iter().filter(|(_, value)| value.chars().count() <= CHOICE_TEXT_LIMIT).take(CHOICE_LIMIT).map(|(name, value)| json!({"name": clip(name, CHOICE_TEXT_LIMIT), "value": value})).collect();
    json!({"type": 8, "data": {"choices": picked}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_bridge::card::MenuOption;

    #[test]
    fn 등록_정의는_디스코드_제약을_지킨다() {
        let defs = definitions();
        let list = defs.as_array().unwrap();
        let names: Vec<&str> = list.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["status", "model", "effort", "skills", "skill", "usage", "todo", "diff", "last", "jobs", "export", "rename", "btw", "goal", "approve", "plan", "retry", "stop", "compact", "clear", "cd", "move", "new", "resume", "exit"]);
        for c in list {
            assert_eq!((&c["type"], &c["contexts"], &c["integration_types"]), (&json!(1), &json!([1]), &json!([0])), "DM 전용 전역 명령");
        }
        assert_eq!(defs[4]["options"], json!([{"type":3,"name":"name","description":"스킬 이름","required":true,"autocomplete":true},{"type":3,"name":"args","description":"스킬에 넘길 글","required":false,"autocomplete":false}]));
        assert_eq!(defs[0]["options"], json!([]));
    }

    fn interaction(kind: u64, data: Value) -> Value {
        json!({"id":"i1","token":"tok","type":kind,"user":{"id":"u1"},"data":data})
    }

    #[test]
    fn 슬래시_명령을_푼다() {
        let parsed = parse(&interaction(2, json!({"name":"model","options":[{"name":"name","type":3,"value":" mock/m "}]}))).unwrap();
        assert_eq!((parsed.id.as_str(), parsed.token.as_str(), parsed.user_id.as_str()), ("i1", "tok", "u1"));
        assert_eq!(parsed.kind, Kind::Command(Command::Model(Some("mock/m".into()))));
        assert_eq!(parse(&interaction(2, json!({"name":"model"}))).unwrap().kind, Kind::Command(Command::Model(None)));
        assert_eq!(parse(&interaction(2, json!({"name":"skill","options":[{"name":"args","value":"해 줘"},{"name":"name","value":"ralplan"}]}))).unwrap().kind, Kind::Command(Command::Skill { name: "ralplan".into(), args: Some("해 줘".into()) }));
        assert_eq!(parse(&interaction(2, json!({"name":"skill"}))).unwrap().kind, Kind::Unknown, "필수 옵션이 없다");
        assert_eq!(parse(&interaction(2, json!({"name":"nope"}))).unwrap().kind, Kind::Unknown);
        assert_eq!(parse(&interaction(9, json!({}))).unwrap().kind, Kind::Unknown);
    }

    #[test]
    fn 자동_완성과_컴포넌트를_푼다() {
        let auto = parse(&interaction(4, json!({"name":"skill","options":[{"name":"name","value":"ra","focused":true},{"name":"args","value":"x"}]}))).unwrap();
        assert_eq!(auto.kind, Kind::Autocomplete { command: "skill".into(), option: "name".into(), typed: "ra".into() });
        let menu = parse(&interaction(3, json!({"custom_id":"resume","component_type":3,"values":["01a1"]}))).unwrap();
        assert_eq!(menu.kind, Kind::Component { custom_id: "resume".into(), values: vec!["01a1".into()] });
        // 서버에서 온 인터랙션은 보낸 사람이 `member.user`에 있다.
        let guild = json!({"id":"i","token":"t","type":3,"member":{"user":{"id":"u9"}},"data":{"custom_id":"cancel"}});
        assert_eq!(parse(&guild).unwrap().user_id, "u9");
        assert_eq!(parse(&json!({"id":"i","type":3})), None, "보낸 사람을 모르면 버린다");
    }

    #[test]
    fn 카드를_임베드와_컴포넌트로_그린다() {
        let plain = message(&Card::new("제목", "본문", Tone::Good));
        assert_eq!(plain, json!({"embeds":[{"title":"제목","description":"본문","color":0x57F287}],"components":[]}), "버튼이 없으면 빈 배열로 옛 버튼을 뗀다");

        let status = message(&Card::new("세션 상태", "", Tone::Warn).field("상태", "작업 중", true).footer("세션 s1"));
        assert_eq!(status, json!({"embeds":[{"title":"세션 상태","color":0xFEE75C,"fields":[{"name":"상태","value":"작업 중","inline":true}],"footer":{"text":"세션 s1"}}],"components":[]}));

        let confirm = message(&commands::confirm("exit", "s1", "세션 끝내기", "끝낼까요?", "끝내기"));
        assert_eq!(confirm["components"], json!([{"type":1,"components":[{"type":2,"style":4,"label":"끝내기","custom_id":"exit:s1"},{"type":2,"style":2,"label":"취소","custom_id":"cancel"}]}]));
        assert_eq!(confirm["embeds"][0]["color"], 0xFEE75C);
    }

    #[test]
    fn 버튼은_다섯_개씩_줄을_나누고_메뉴는_맨_위에_둔다() {
        let mut card = Card::new("질문", "q", Tone::Warn);
        for i in 0..7 {
            card = card.button(&format!("ask:a:{i}"), &format!("{}. {}", i + 1, "가".repeat(100)), if i == 1 { Style::Primary } else { Style::Plain });
        }
        card = card.button("askctl:a:done", "Done", Style::Go);
        card = card.menu("resume", "고르세요", vec![MenuOption { label: "가".repeat(120), value: "s1".into(), note: "11-11".into() }]);
        card = card.menu("resume", "더 고르세요", vec![MenuOption { label: "나".into(), value: "s2".into(), note: String::new() }]);
        let out = message(&card);
        let rows = out["components"].as_array().unwrap();
        assert_eq!(rows.iter().map(|r| r["components"].as_array().unwrap().len()).collect::<Vec<_>>(), [1, 1, 5, 3]);
        assert_eq!(rows[1]["components"][0], json!({"type":3,"custom_id":"resume:#1","placeholder":"더 고르세요","min_values":1,"max_values":1,"options":[{"label":"나","value":"s2"}]}), "같은 id의 둘째 메뉴는 id를 달리하고, 빈 설명은 싣지 않는다");
        assert_eq!(rows[0]["components"][0], json!({"type":3,"custom_id":"resume","placeholder":"고르세요","min_values":1,"max_values":1,"options":[{"label":format!("{}…", "가".repeat(99)),"value":"s1","description":"11-11"}]}));
        assert_eq!((&rows[2]["components"][1]["style"], &rows[3]["components"][2]["style"]), (&json!(1), &json!(3)));
        assert_eq!(rows[2]["components"][0]["label"].as_str().unwrap().chars().count(), 80, "버튼 글은 80자 한도");
    }

    #[test]
    fn 자동_완성은_25개와_100자_한도를_지킨다() {
        let all: Vec<(String, String)> = (0..40).map(|i| (format!("Model {i}"), format!("prov/m{i}"))).collect();
        assert_eq!(choices(&all)["data"]["choices"].as_array().unwrap().len(), 25);
        let long = [("가".repeat(150), "v".to_string()), ("n".to_string(), "v".repeat(101))];
        let out = choices(&long);
        assert_eq!(out["type"], 8);
        assert_eq!(out["data"]["choices"].as_array().unwrap().len(), 1, "값이 100자를 넘는 후보는 뺀다");
        assert_eq!(out["data"]["choices"][0]["name"].as_str().unwrap().chars().count(), 100);
    }
}
