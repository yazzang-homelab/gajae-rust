//! TUI 컴포넌트용 테마 생성 함수(원본 theme.ts 끝부분의 `getSymbolTheme`·`getSelectListTheme` 등).
//! 전역 테마(`theme_state::theme()`)를 호출 시점마다 읽는다.

use std::rc::Rc;

use gjc_tui::components::SelectListTheme;
use gjc_tui::highlight::{HighlightColors, highlight_code as native_highlight_code, supports_language};
use gjc_tui::symbols::{BoxRoundSymbols, BoxSymbols, SymbolTheme};

use crate::theme::{SpinnerType, Theme};
use crate::theme_json::SymbolPreset;
use crate::theme_keys::ThemeColor;
use crate::theme_state::{syntax_highlighting_enabled, theme};

/// 테마의 상자 기호를 gjc-tui 형태로 옮긴다.
fn box_sharp(t: &Theme) -> BoxSymbols {
    let b = t.box_sharp();
    BoxSymbols {
        top_left: b.top_left.into(),
        top_right: b.top_right.into(),
        bottom_left: b.bottom_left.into(),
        bottom_right: b.bottom_right.into(),
        horizontal: b.horizontal.into(),
        vertical: b.vertical.into(),
        tee_down: b.tee_down.into(),
        tee_up: b.tee_up.into(),
        tee_left: b.tee_left.into(),
        tee_right: b.tee_right.into(),
        cross: b.cross.into(),
    }
}

/// 원본 `getSymbolTheme`.
pub fn symbol_theme_of(t: &Theme) -> SymbolTheme {
    let r = t.box_round();
    SymbolTheme {
        cursor: t.nav().cursor.into(),
        input_cursor: if t.get_symbol_preset() == SymbolPreset::Ascii { "|".into() } else { "▏".into() },
        box_round: BoxRoundSymbols {
            top_left: r.top_left.into(),
            top_right: r.top_right.into(),
            bottom_left: r.bottom_left.into(),
            bottom_right: r.bottom_right.into(),
            horizontal: r.horizontal.into(),
            vertical: r.vertical.into(),
        },
        box_sharp: box_sharp(t),
        table: box_sharp(t),
        quote_border: t.md().quote_border.into(),
        hr_char: t.md().hr_char.into(),
        spinner_frames: t.get_spinner_frames(SpinnerType::Activity),
    }
}

pub fn get_symbol_theme() -> SymbolTheme {
    symbol_theme_of(&theme())
}

/// 전경색 함수 하나: 호출될 때마다 전역 테마를 읽는다.
pub fn fg_fn(color: ThemeColor) -> Rc<dyn Fn(&str) -> String> {
    Rc::new(move |text| theme().fg(color, text))
}

/// 원본 `getSelectListTheme`.
pub fn get_select_list_theme() -> SelectListTheme {
    SelectListTheme {
        selected_prefix: fg_fn(ThemeColor::Accent),
        selected_text: fg_fn(ThemeColor::Accent),
        description: fg_fn(ThemeColor::Muted),
        scroll_info: fg_fn(ThemeColor::Muted),
        no_match: fg_fn(ThemeColor::Muted),
        symbols: get_symbol_theme(),
    }
}

/// 원본 `getHighlightColors`: 테마의 구문 색 9개와 diff 추가·삭제 색을 네이티브 강조기에 넘길 형태로 모은다.
fn highlight_colors(t: &Theme) -> HighlightColors {
    HighlightColors {
        comment: t.get_fg_ansi(ThemeColor::SyntaxComment).to_string(),
        keyword: t.get_fg_ansi(ThemeColor::SyntaxKeyword).to_string(),
        function: t.get_fg_ansi(ThemeColor::SyntaxFunction).to_string(),
        variable: t.get_fg_ansi(ThemeColor::SyntaxVariable).to_string(),
        string: t.get_fg_ansi(ThemeColor::SyntaxString).to_string(),
        number: t.get_fg_ansi(ThemeColor::SyntaxNumber).to_string(),
        r#type: t.get_fg_ansi(ThemeColor::SyntaxType).to_string(),
        operator: t.get_fg_ansi(ThemeColor::SyntaxOperator).to_string(),
        punctuation: t.get_fg_ansi(ThemeColor::SyntaxPunctuation).to_string(),
        inserted: Some(t.get_fg_ansi(ThemeColor::ToolDiffAdded).to_string()),
        deleted: Some(t.get_fg_ansi(ThemeColor::ToolDiffRemoved).to_string()),
    }
}

/// 네이티브 강조 호출(원본 `bindings.highlightCode(code, validLang, colors).split("\n")`): 모르는 언어는 `None`(일반 텍스트 문법).
fn native_highlight(code: &str, lang: Option<&str>, t: &Theme) -> Vec<String> {
    let valid = lang.filter(|l| !l.is_empty() && supports_language((*l).to_string())).map(str::to_string);
    native_highlight_code(code.to_string(), valid, &highlight_colors(t)).split('\n').map(str::to_string).collect()
}

/// 원본 `highlightCode`. 강조를 끈 설정이면 줄 나누기만 한다.
pub fn highlight_code(code: &str, lang: Option<&str>) -> Vec<String> {
    if !syntax_highlighting_enabled() {
        return code.split('\n').map(str::to_string).collect();
    }
    native_highlight(code, lang, &theme())
}

/// 마크다운 코드 블록 강조(원본 `getMarkdownTheme().highlightCode`): 강조가 꺼지면 줄마다 `mdCodeBlock` 색.
pub fn markdown_highlight_code(code: &str, lang: Option<&str>) -> Vec<String> {
    let t = theme();
    if !syntax_highlighting_enabled() {
        return code.split('\n').map(|line| t.fg(ThemeColor::MdCodeBlock, line)).collect();
    }
    native_highlight(code, lang, &t)
}

/// 원본 `getMarkdownTheme`: 요소별 색을 호출 시점의 전역 테마에서 읽는다.
/// mermaid 그림 변환기(`resolveMermaidAscii`)는 이 층에 없어 `None`이다 — mermaid 코드 블록은 일반 코드 블록으로 그려진다.
pub fn get_markdown_theme() -> gjc_tui::components::MarkdownTheme {
    use gjc_tui::components::HighlightFn;
    let highlight: HighlightFn = Rc::new(markdown_highlight_code);
    gjc_tui::components::MarkdownTheme {
        heading: fg_fn(ThemeColor::MdHeading),
        link: fg_fn(ThemeColor::MdLink),
        link_url: fg_fn(ThemeColor::MdLinkUrl),
        code: fg_fn(ThemeColor::MdCode),
        code_block: fg_fn(ThemeColor::MdCodeBlock),
        code_block_border: fg_fn(ThemeColor::MdCodeBlockBorder),
        quote: fg_fn(ThemeColor::MdQuote),
        quote_border: fg_fn(ThemeColor::MdQuoteBorder),
        hr: fg_fn(ThemeColor::MdHr),
        list_bullet: fg_fn(ThemeColor::MdListBullet),
        bold: Rc::new(|t| theme().bold(t)),
        italic: Rc::new(|t| theme().italic(t)),
        underline: Rc::new(|t| theme().underline(t)),
        strikethrough: Rc::new(crate::chalk::strikethrough),
        highlight_code: Some(highlight),
        resolve_mermaid_ascii: None,
        symbols: get_symbol_theme(),
    }
}
