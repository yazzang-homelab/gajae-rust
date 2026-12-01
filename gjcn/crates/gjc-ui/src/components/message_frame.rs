//! 확장·훅 사용자 메시지 틀(원본 `components/message-frame.ts`).
//! 사용자 렌더러가 컴포넌트를 주면 그것을 쓰고, 없거나 패닉하면 `[종류]` 라벨 + 마크다운 본문으로 `box`를 채운다.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use gjc_tui::component::{ComponentRef, component_ref};
use gjc_tui::components::{Box as TuiBox, DefaultTextStyle, Markdown, Spacer, Text};

use crate::theme::Theme;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_markdown_theme;

/// 메시지 내용(문자열 또는 블록 목록; 글 블록만 쓴다).
#[derive(Clone, Debug)]
pub enum FramedContent {
    Text(String),
    /// `(type, text)` 블록들. `type == "text"`인 것만 이어 붙인다.
    Blocks(Vec<(String, Option<String>)>),
}

#[derive(Clone, Debug)]
pub struct FramedMessage {
    pub custom_type: String,
    pub content: FramedContent,
}

/// 사용자 렌더러: `(메시지, expanded, 테마)` → 컴포넌트.
pub type FramedRenderer = Box<dyn Fn(&FramedMessage, bool, &Theme) -> Option<ComponentRef>>;

pub struct RebuildFrameOptions<'a> {
    pub message: &'a FramedMessage,
    pub r#box: &'a mut TuiBox,
    pub expanded: bool,
    /// `expanded`가 아닐 때 본문을 이 줄 수로 접는다. `None`이면 접지 않는다.
    pub collapse_after_lines: Option<usize>,
    pub custom_renderer: Option<&'a FramedRenderer>,
}

/// 원본 `renderFramedMessage`.
pub fn render_framed_message(opts: RebuildFrameOptions<'_>) -> Option<ComponentRef> {
    if let Some(r) = opts.custom_renderer {
        let t = theme();
        if let Ok(Some(c)) = catch_unwind(AssertUnwindSafe(|| r(opts.message, opts.expanded, &t))) {
            return Some(c);
        }
    }
    opts.r#box.clear();
    let t = theme();
    let label = t.fg(ThemeColor::CustomMessageLabel, &t.bold(&format!("[{}]", opts.message.custom_type)));
    opts.r#box.add_child(component_ref(Text::new(label, 0, 0, None)));
    opts.r#box.add_child(component_ref(Spacer::new(1)));

    let mut text = match &opts.message.content {
        FramedContent::Text(s) => s.clone(),
        FramedContent::Blocks(b) => b.iter().filter(|(ty, _)| ty == "text").map(|(_, t)| t.clone().unwrap_or_default()).collect::<Vec<_>>().join("\n"),
    };
    if !opts.expanded
        && let Some(n) = opts.collapse_after_lines
    {
        let lines: Vec<&str> = text.split('\n').collect();
        if lines.len() > n {
            text = format!("{}\n…", lines[..n].join("\n"));
        }
    }
    let style = DefaultTextStyle { color: Some(Rc::new(|v| theme().fg(ThemeColor::CustomMessageText, v))), ..Default::default() };
    opts.r#box.add_child(component_ref(Markdown::new(&text, 0, 0, get_markdown_theme(), Some(style), 2)));
    None
}
