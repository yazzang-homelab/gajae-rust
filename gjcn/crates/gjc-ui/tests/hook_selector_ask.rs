//! 선택창의 제한 시간·되묻기 입력·Ctrl+G·제목 스크롤 폭 앵커(ask 도구가 쓰는 부분)의 동작 시험.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_tui::components::Markdown;
use gjc_ui::components::hook_selector::{HookSelector, HookSelectorOptions, InlineInput};
use gjc_ui::theme_state as st;

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

fn plain(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| gjc_core::sanitize::strip_ansi(l)).collect()
}

#[test]
fn 폭이_바뀌어도_제목_스크롤은_같은_원문_자리를_가리킨다() {
    setup();
    let body: String = (1..=12).map(|i| format!("{i}. item{i:02} {}", "word ".repeat(12))).collect::<Vec<_>>().join("\n");
    let opts = HookSelectorOptions { scroll_title_rows: Some(5), ..Default::default() };
    let mut sel = HookSelector::new(&body, vec!["a".into()], Box::new(|_| {}), Box::new(|| {}), opts);
    let first_visible = |sel: &mut HookSelector, width: usize| -> String {
        let rows = plain(&sel.render(width));
        rows.iter().find_map(|r| r.trim().strip_prefix("▲ more").map(|_| ()).is_none().then(|| r.clone()).filter(|r| r.contains("item"))).unwrap_or_default()
    };
    sel.render(100);
    for _ in 0..1 {
        sel.handle_input("\x1b[6~");
    }
    let before = first_visible(&mut sel, 100);
    assert!(before.contains("item"), "스크롤한 뒤 항목이 보인다: {before:?}");
    let item = before.split("item").nth(1).unwrap()[..2].to_string();
    let after = first_visible(&mut sel, 40);
    assert!(after.contains(&format!("item{item}")), "좁은 폭에서도 같은 항목이 맨 위다: {after:?}");
    let all: Vec<String> = plain(&sel.render(40));
    let shown: Vec<&String> = all.iter().filter(|r| r.contains("item")).collect();
    assert!(shown.iter().any(|r| r.contains(&format!("item{item}"))), "{all:#?}");
}

#[test]
fn 앵커_줄은_폭이_달라도_같은_원문_대역을_갖는다() {
    setup();
    let text = "1. alpha beta gamma delta epsilon zeta eta theta\n2. second item here\n3. third";
    let mut md = Markdown::new(text, 1, 0, gjc_ui::theme_tui::get_markdown_theme(), None, 2);
    let (wide_lines, wide) = md.render_with_viewport_anchors(80);
    let (narrow_lines, narrow) = md.render_with_viewport_anchors(14);
    assert_eq!(wide.len(), wide_lines.len());
    assert!(narrow_lines.len() > wide_lines.len());
    let band = |spans: &[Option<gjc_tui::components::ViewportAnchorSpan>], lines: &[String], needle: &str| {
        let at = plain(lines).iter().position(|l| l.contains(needle)).unwrap();
        spans[at].unwrap()
    };
    // 2번째 항목의 대역은 어느 폭에서나 첫 항목 뒤·셋째 앞이다.
    let (w2, n2) = (band(&wide, &wide_lines, "second"), band(&narrow, &narrow_lines, "second"));
    let (w1, w3) = (band(&wide, &wide_lines, "alpha"), band(&wide, &wide_lines, "third"));
    assert!(w1.grapheme_end <= w2.grapheme_start && w2.grapheme_end <= w3.grapheme_start);
    assert!(w2.grapheme_start <= n2.grapheme_start && n2.grapheme_start < w2.grapheme_end, "{w2:?} {n2:?}");
}

#[test]
fn 제한_시간이_다_되면_지금_선택지를_고르고_입력이_있으면_처음으로_돌아간다() {
    setup();
    let picked = Rc::new(RefCell::new(Vec::<String>::new()));
    let timed = Rc::new(RefCell::new(0));
    let (p, t) = (picked.clone(), timed.clone());
    let opts = HookSelectorOptions { timeout_ms: Some(80), on_timeout: Some(Box::new(move || *t.borrow_mut() += 1)), ..Default::default() };
    let mut sel = HookSelector::new("고르세요", vec!["가".into(), "나".into()], Box::new(move |o| p.borrow_mut().push(o.to_string())), Box::new(|| {}), opts);
    assert!(plain(&sel.render(60)).iter().any(|l| l.contains("고르세요 (0s)") || l.contains("고르세요 (1s)")), "제목에 남은 초가 붙는다");
    std::thread::sleep(std::time::Duration::from_millis(50));
    sel.handle_input("\x1b[B");
    std::thread::sleep(std::time::Duration::from_millis(50));
    sel.tick();
    assert!(picked.borrow().is_empty(), "입력이 시계를 되돌렸다");
    std::thread::sleep(std::time::Duration::from_millis(60));
    sel.tick();
    assert_eq!((picked.borrow().clone(), *timed.borrow()), (vec!["나".to_string()], 1));
}

#[test]
fn 되묻기_칸은_입력창을_열고_ctrl_g는_입력글을_넘기고_되돌린_글이_들어간다() {
    setup();
    let sent = Rc::new(RefCell::new(Vec::<String>::new()));
    let asked = Rc::new(RefCell::new(Vec::<String>::new()));
    let (s2, a2) = (sent.clone(), asked.clone());
    let opts = HookSelectorOptions {
        clarification_input: Some(InlineInput { option_label: "3. Ask about these choices".into(), on_submit: Box::new(move |t| a2.borrow_mut().push(t.to_string())), allow_empty: false }),
        on_external_editor: Some(Box::new(move |t| s2.borrow_mut().push(t))),
        ..Default::default()
    };
    let mut sel = HookSelector::new("q", vec!["1. a".into(), "2. Other".into(), "3. Ask about these choices".into()], Box::new(|_| {}), Box::new(|| {}), opts);
    sel.render(60);
    sel.handle_input("\x1b[B");
    sel.handle_input("\x1b[B");
    sel.handle_input("\r");
    for c in "hi".chars() {
        sel.handle_input(&c.to_string());
    }
    sel.handle_input("\x07");
    assert_eq!(sent.borrow().clone(), vec!["hi".to_string()]);
    sel.set_inline_text("편집기에서 고친 글");
    sel.handle_input("\r");
    assert_eq!(asked.borrow().clone(), vec!["편집기에서 고친 글".to_string()]);
}
