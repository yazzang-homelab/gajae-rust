//! 채팅 창에 올리는 구조화된 메시지("카드")의 전송 중립 모델. 디스코드는 임베드·버튼·선택 메뉴로, 텔레그램은 HTML 글과 인라인 키보드로 그린다.
//!
//! 글(`title`, `body`, 필드 값)에는 두 가지 표시만 쓴다: `**굵게**`와 `` `코드` ``. 그 밖의 글자는 그대로 보여야 한다.

/// 카드의 분위기. 전송 계층이 색이나 머리 기호로 바꾼다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Bad,
    Warn,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// 권장하는 선택.
    Primary,
    Plain,
    /// 진행·완료 계열.
    Go,
    /// 되돌릴 수 없는 일.
    Danger,
}

/// 버튼 하나. `id`는 눌렸을 때 돌아오는 값이며 64바이트를 넘지 않아야 한다(텔레그램 한도).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub id: String,
    pub label: String,
    pub style: Style,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuOption {
    pub label: String,
    pub value: String,
    pub note: String,
}

/// 여럿 중 하나를 고르는 메뉴. 고르면 `id`와 고른 `value`가 돌아온다. 메뉴가 없는 전송 계층은 `"<id>:<value>"` 버튼으로 그린다.
/// 한 카드에 같은 `id`의 메뉴가 여럿 있을 수 있다(선택지가 메뉴 하나의 한도를 넘을 때 나눠 싣는다).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub id: String,
    pub placeholder: String,
    pub options: Vec<MenuOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub value: String,
    /// 다른 필드와 한 줄에 나란히 놓아도 되는지.
    pub inline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub title: String,
    pub body: String,
    pub tone: Tone,
    pub fields: Vec<Field>,
    pub footer: Option<String>,
    pub buttons: Vec<Button>,
    pub menus: Vec<Menu>,
}

impl Card {
    pub fn new(title: &str, body: &str, tone: Tone) -> Card {
        Card { title: title.to_string(), body: body.to_string(), tone, fields: Vec::new(), footer: None, buttons: Vec::new(), menus: Vec::new() }
    }

    pub fn footer(mut self, text: &str) -> Card {
        self.footer = Some(text.to_string());
        self
    }

    pub fn field(mut self, name: &str, value: &str, inline: bool) -> Card {
        self.fields.push(Field { name: name.to_string(), value: value.to_string(), inline });
        self
    }

    pub fn menu(mut self, id: &str, placeholder: &str, options: Vec<MenuOption>) -> Card {
        if !options.is_empty() {
            self.menus.push(Menu { id: id.to_string(), placeholder: placeholder.to_string(), options });
        }
        self
    }

    pub fn button(mut self, id: &str, label: &str, style: Style) -> Card {
        self.buttons.push(Button { id: id.to_string(), label: label.to_string(), style });
        self
    }
}
