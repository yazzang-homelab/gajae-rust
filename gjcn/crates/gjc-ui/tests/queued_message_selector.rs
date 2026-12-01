//! 대기 메시지 선택기 동작 시험: 원본 `queued-message-selector.ts`의 키(Alt+Up/Down 순환·Ctrl+Up/Down 순서·Delete·Enter·Esc)가 콜백을 부른다.
//! 화면 모양은 원본 실행 파일과 tmux로 견준다(`parity/tui_queue_probe.py`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_ui::components::queued_message_selector::{QueuedMessageEditEntry, QueuedMessageSelector, QueuedMessageSelectorOptions};
use gjc_ui::theme_state as st;

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

/// SGR 꾸밈(`ESC [ … m`)을 지운 글.
fn strip(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for n in chars.by_ref() {
                if n == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn entries() -> Vec<QueuedMessageEditEntry> {
    [("steer:1", "A", "Steer"), ("steer:2", "B", "Steer"), ("followUp:3", "C", "Queued")].iter().map(|(id, text, label)| QueuedMessageEditEntry { id: id.to_string(), text: text.to_string(), label: label.to_string() }).collect()
}

fn selector(selected: usize, log: &Rc<RefCell<Vec<String>>>) -> QueuedMessageSelector {
    let (a, b, c, d) = (log.clone(), log.clone(), log.clone(), log.clone());
    QueuedMessageSelector::new(
        entries(),
        QueuedMessageSelectorOptions {
            selected_index: selected,
            confirm_key: "Enter".into(),
            cancel_key: "Esc/Ctrl+C".into(),
            on_select: Box::new(move |e| a.borrow_mut().push(format!("select {}", e.id))),
            on_delete: Box::new(move |e, i| b.borrow_mut().push(format!("delete {} {i}", e.id))),
            on_move: Box::new(move |e, i, up| c.borrow_mut().push(format!("move {} {i} {}", e.id, if up { "up" } else { "down" }))),
            on_cancel: Box::new(move || d.borrow_mut().push("cancel".into())),
        },
    )
}

#[test]
fn 키마다_콜백이_선택_위치와_함께_불린다() {
    setup();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut s = selector(2, &log);
    s.handle_input("\x1b[1;3B"); // Alt+Down: 끝에서 처음으로 감김
    s.handle_input("\x1b[1;5B"); // Ctrl+Down
    s.handle_input("\x1b[1;3A"); // Alt+Up: 맨 앞에서 끝으로 감김
    s.handle_input("\x1b[3~"); // Delete
    s.handle_input("\x1b[1;5A"); // Ctrl+Up
    s.handle_input("\r"); // Enter
    s.handle_input("\x1b"); // Esc
    assert_eq!(*log.borrow(), ["move steer:1 0 down", "delete followUp:3 2", "move followUp:3 2 up", "select followUp:3", "cancel"]);
}

#[test]
fn 화살표는_목록_선택을_옮긴다() {
    setup();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut s = selector(0, &log);
    s.handle_input("\x1b[B"); // Down
    s.handle_input("\r");
    s.handle_input("\x03"); // Ctrl+C도 취소다
    assert_eq!(*log.borrow(), ["select steer:2", "cancel"]);
}

#[test]
fn 화면은_제목_안내_줄과_번호_붙은_목록을_낸다() {
    setup();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut s = selector(1, &log);
    let plain: Vec<String> = s.render(100).iter().map(|l| strip(l)).collect();
    let text = plain.join("\n");
    assert!(text.contains("Queued messages"), "제목");
    assert!(text.contains("Alt+Up/Alt+Down select · Enter edit · Delete remove · Ctrl+Up/Ctrl+Down move · Esc/Ctrl+C cancel"), "안내 줄");
    assert!(plain.iter().any(|l| l.starts_with('❯') && l.contains("Steer 2") && l.ends_with('B')), "고른 항목은 ❯로 표시: {text}");
    assert!(text.contains("Queued 3"), "번호는 목록 순서다");
}
