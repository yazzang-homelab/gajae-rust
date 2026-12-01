//! 상태줄 구분자(원본 `status-line/separators.ts`).

use crate::js::js_trim;
use crate::theme::Theme;

/// 구분자 모양 이름(원본 `StatusLineSeparatorStyle`). 모르는 값은 기본 가지와 같다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeparatorStyle {
    Powerline,
    PowerlineThin,
    Slash,
    Pipe,
    Block,
    None,
    Ascii,
    Other(String),
}

impl SeparatorStyle {
    pub fn parse(s: &str) -> Self {
        match s {
            "powerline" => Self::Powerline,
            "powerline-thin" => Self::PowerlineThin,
            "slash" => Self::Slash,
            "pipe" => Self::Pipe,
            "block" => Self::Block,
            "none" => Self::None,
            "ascii" => Self::Ascii,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndCaps {
    pub left: String,
    pub right: String,
    pub use_bg_as_fg: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeparatorDef {
    pub left: String,
    pub right: String,
    pub end_caps: Option<EndCaps>,
}

fn thin_default(theme: &Theme) -> SeparatorDef {
    let sep = theme.sep();
    SeparatorDef {
        left: sep.powerline_thin_left.into(),
        right: sep.powerline_thin_right.into(),
        end_caps: Some(EndCaps { left: sep.powerline_right.into(), right: sep.powerline_left.into(), use_bg_as_fg: true }),
    }
}

pub fn get_separator(style: &SeparatorStyle, theme: &Theme) -> SeparatorDef {
    let sep = theme.sep();
    match style {
        SeparatorStyle::Powerline => SeparatorDef {
            left: sep.powerline_left.into(),
            right: sep.powerline_right.into(),
            end_caps: Some(EndCaps { left: sep.powerline_right.into(), right: sep.powerline_left.into(), use_bg_as_fg: true }),
        },
        SeparatorStyle::PowerlineThin => SeparatorDef {
            left: sep.powerline_thin_left.into(),
            right: sep.powerline_thin_right.into(),
            end_caps: Some(EndCaps { left: sep.powerline_right.into(), right: sep.powerline_left.into(), use_bg_as_fg: true }),
        },
        SeparatorStyle::Slash => {
            let s = js_trim(sep.slash).to_string();
            SeparatorDef { left: s.clone(), right: s, end_caps: None }
        }
        SeparatorStyle::Pipe => {
            let s = js_trim(sep.pipe).to_string();
            SeparatorDef { left: s.clone(), right: s, end_caps: None }
        }
        SeparatorStyle::Block => SeparatorDef { left: sep.block.into(), right: sep.block.into(), end_caps: None },
        SeparatorStyle::None => SeparatorDef { left: sep.space.into(), right: sep.space.into(), end_caps: None },
        SeparatorStyle::Ascii => SeparatorDef { left: sep.ascii_left.into(), right: sep.ascii_right.into(), end_caps: None },
        SeparatorStyle::Other(_) => thin_default(theme),
    }
}
