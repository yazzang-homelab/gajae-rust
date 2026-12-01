//! 마우스 선택 복사의 복사 주석(원본 `retainCopyAnnotations`·`#extractMouseSelection`).
//! 복사 주석은 프로세스 전역 상태라 마크다운 렌더 대조와 섞이지 않게 따로 시험 바이너리로 둔다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::components::{Markdown, MarkdownTheme, StyleFn};
use gjc_tui::symbols::{BoxRoundSymbols, BoxSymbols, SymbolTheme};
use gjc_tui::terminal::VirtualTerminal;
use gjc_tui::tui::{Tui, TuiOptions};

fn plain() -> StyleFn {
    Rc::new(|t: &str| t.to_string())
}

fn theme() -> MarkdownTheme {
    let b = |s: &str| s.to_string();
    let sharp = BoxSymbols {
        top_left: b("┌"),
        top_right: b("┐"),
        bottom_left: b("└"),
        bottom_right: b("┘"),
        horizontal: b("─"),
        vertical: b("│"),
        tee_down: b("┬"),
        tee_up: b("┴"),
        tee_left: b("┤"),
        tee_right: b("├"),
        cross: b("┼"),
    };
    MarkdownTheme {
        heading: plain(),
        link: plain(),
        link_url: plain(),
        code: plain(),
        code_block: plain(),
        code_block_border: plain(),
        quote: plain(),
        quote_border: plain(),
        hr: plain(),
        list_bullet: plain(),
        bold: plain(),
        italic: plain(),
        strikethrough: plain(),
        underline: plain(),
        highlight_code: None,
        resolve_mermaid_ascii: None,
        symbols: SymbolTheme {
            cursor: b(">"),
            input_cursor: b("|"),
            box_round: BoxRoundSymbols { top_left: b("╭"), top_right: b("╮"), bottom_left: b("╰"), bottom_right: b("╯"), horizontal: b("─"), vertical: b("│") },
            box_sharp: sharp.clone(),
            table: sharp,
            quote_border: b("│"),
            hr_char: b("─"),
            spinner_frames: vec![b("-")],
        },
    }
}

const DOC: &str = "첫 **굵은** 문단.\n\n| 이름 | 값 |\n| --- | --- |\n| 가 | 1 |\n\n> 인용한 아주 긴 줄이 화면 폭을 넘어 접힌다 둘째 조각까지\n\n```rs\nlet a = 1;\n```";

fn sgr(button: u32, x: usize, y: usize, release: bool) -> String {
    format!("\x1b[<{button};{x};{y}{}", if release { 'm' } else { 'M' })
}

fn tui() -> Tui {
    let mut tui = Tui::new(Box::new(VirtualTerminal::new(40, 30)), TuiOptions { width_settle_ms: Some(0), enable_mouse: true, copy_selection: true, ..Default::default() });
    tui.add_child(Rc::new(RefCell::new(Markdown::new(DOC, 0, 0, theme(), None, 2))));
    tui.start();
    tui.render_now();
    tui
}

/// 1부터 센 화면 좌표로 끌어 고른 글.
fn drag(tui: &mut Tui, from: (usize, usize), to: (usize, usize)) -> Option<String> {
    tui.handle_input(&sgr(0, from.0, from.1, false));
    tui.handle_input(&sgr(32, to.0, to.1, false));
    // 끌기 중 반전으로 칠한 화면에서도 주석을 읽어야 한다.
    tui.render_now();
    tui.handle_input(&sgr(0, to.0, to.1, true));
    tui.take_selection_copy()
}

fn screen_row(tui: &Tui, needle: &str) -> usize {
    (0..30).find(|&i| tui.rendered_line(i).is_some_and(|l| gjc_core::sanitize::strip_ansi(&l).contains(needle))).unwrap_or_else(|| panic!("{needle} 줄이 없다")) + 1
}

#[test]
fn whole_document_copies_markdown_source() {
    let mut tui = tui();
    let last = screen_row(&tui, "let a = 1;") + 1;
    assert_eq!(drag(&mut tui, (1, 1), (40, last)).as_deref(), Some(DOC));
}

#[test]
fn whole_code_block_copies_code_without_fence() {
    let mut tui = tui();
    let code = screen_row(&tui, "let a = 1;");
    assert_eq!(drag(&mut tui, (1, code - 1), (40, code + 1)).as_deref(), Some("let a = 1;"));
}

#[test]
fn partial_table_joins_cells_with_tab_and_skips_borders() {
    let mut tui = tui();
    let head = screen_row(&tui, "이름");
    let row = screen_row(&tui, "가");
    // 표 머리부터 데이터 줄까지(아래 테두리는 빼서 토큰을 통째로 고르지 않는다).
    assert_eq!(drag(&mut tui, (1, head), (40, row)).as_deref(), Some("이름\t값\n가\t1"));
}

#[test]
fn partial_quote_keeps_marker_and_rejoins_wrapped_rows() {
    let mut tui = tui();
    let first = screen_row(&tui, "인용한");
    // 접힌 인용 두 줄만 고른다: 테두리는 빼고, 줄바꿈 자리는 원래 공백으로, 앞에 `> `.
    let copied = drag(&mut tui, (1, first), (40, first + 1)).unwrap();
    assert_eq!(copied, "> 인용한 아주 긴 줄이 화면 폭을 넘어 접힌다 둘째 조각까지");
}

#[test]
fn partial_code_rows_restore_original_tabs() {
    let doc = "```go\nfunc f() {\n\tif x {\n\t\treturn 1\n\t}\n}\n```";
    let mut tui = Tui::new(Box::new(VirtualTerminal::new(40, 30)), TuiOptions { width_settle_ms: Some(0), enable_mouse: true, copy_selection: true, ..Default::default() });
    tui.add_child(Rc::new(RefCell::new(Markdown::new(doc, 0, 0, theme(), None, 2))));
    tui.start();
    tui.render_now();
    let first = screen_row(&tui, "func f()");
    // 코드 줄 일부만(펜스와 마지막 줄 제외): 줄마다 원래 철자 조각이라 편 공백 대신 탭이 돌아온다(원본 mouse_probe copy-tab 실측).
    assert_eq!(drag(&mut tui, (1, first), (40, first + 3)).as_deref(), Some("func f() {\n\tif x {\n\t\treturn 1\n\t}"));
}

#[test]
fn wrapped_table_row_rejoins_cells_with_removed_gaps() {
    let long = "one two three four five six seven eight nine ten eleven twelve";
    let doc = format!("| a | b |\n| --- | --- |\n| 가 | {long} |\n| 나 | x |");
    let mut tui = Tui::new(Box::new(VirtualTerminal::new(40, 30)), TuiOptions { width_settle_ms: Some(0), enable_mouse: true, copy_selection: true, ..Default::default() });
    tui.add_child(Rc::new(RefCell::new(Markdown::new(&doc, 0, 0, theme(), None, 2))));
    tui.start();
    tui.render_now();
    let first = screen_row(&tui, "가");
    let last = screen_row(&tui, "나");
    assert!(last > first + 2, "칸이 여러 줄로 접혀야 시험이 된다");
    // 접힌 줄들의 칸을 원래 한 줄로(지운 공백으로) 다시 잇는다(원본 mouse_probe copy-wrap 실측과 같은 규칙).
    assert_eq!(drag(&mut tui, (1, first), (40, last)).as_deref(), Some(format!("가\t{long}\n나\tx").as_str()));
}
