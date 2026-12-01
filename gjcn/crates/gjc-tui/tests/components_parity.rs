//! components/*.ts 대조: 같은 입력에 원본 렌더 줄과 같은 줄이 나오는지 본다.
mod common;
use std::cell::RefCell;
use std::rc::Rc;

use common::{Tally, b, fixture, n, s};
use gjc_tui::component::{Component, component_ref};
use gjc_tui::components::select_list::SelectListLayout;
use gjc_tui::components::{Box as TuiBox, Input, SelectItem, SelectList, SelectListTheme, Spacer, Text, TruncatedText};
use gjc_tui::key_input::set_kitty_protocol_active;
use gjc_tui::symbols::SymbolTheme;
use serde_json::Value;

const E: &str = "\x1b";

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

fn bg() -> gjc_tui::components::StyleFn {
    Rc::new(|t: &str| format!("{E}[44m{t}{E}[49m"))
}

#[test]
fn 텍스트() {
    let mut t = Tally::default();
    for (i, c) in fixture("comp_text").as_array().unwrap().iter().enumerate() {
        let mut x = Text::new(s(&c[0]), n(&c[1]), n(&c[2]), b(&c[3]).then(bg));
        t.check(|| format!("text#{i} {:?}", c[0]), lines(&c[5]), x.render(n(&c[4])));
    }
    t.finish("Text");
}

#[test]
fn 잘리는_텍스트() {
    let mut t = Tally::default();
    for (i, c) in fixture("comp_truncated").as_array().unwrap().iter().enumerate() {
        let mut x = TruncatedText::new(s(&c[0]), n(&c[1]) as i64, n(&c[2]));
        t.check(|| format!("trunc#{i} {:?}", c[0]), lines(&c[4]), x.render(n(&c[3])));
    }
    t.finish("TruncatedText");
}

#[test]
fn 상자() {
    let mut t = Tally::default();
    for (i, c) in fixture("comp_box").as_array().unwrap().iter().enumerate() {
        let mut bx = TuiBox::new(n(&c[1]), n(&c[2]), b(&c[3]).then(bg));
        for ch in c[0].as_array().unwrap() {
            if s(&ch[0]) == "spacer" {
                bx.add_child(component_ref(Spacer::new(n(&ch[1]))));
            } else {
                bx.add_child(component_ref(Text::new(s(&ch[1]), n(&ch[2]), n(&ch[3]), None)));
            }
        }
        t.check(|| format!("box#{i} {:?}", c[0]), lines(&c[5]), bx.render(n(&c[4])));
    }
    t.finish("Box");
}

#[test]
fn 입력() {
    let mut t = Tally::default();
    for (i, sc) in fixture("comp_input").as_array().unwrap().iter().enumerate() {
        set_kitty_protocol_active(b(&sc[0]));
        let w = n(&sc[1]);
        let mut inp = Input::new();
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let e = events.clone();
        inp.on_submit = Some(Box::new(move |v| e.borrow_mut().push(format!("submit:{v}"))));
        let e = events.clone();
        inp.on_escape = Some(Box::new(move || e.borrow_mut().push("escape".into())));
        let e = events.clone();
        inp.on_edit = Some(Box::new(move || e.borrow_mut().push("edit".into())));
        for (j, st) in sc[2].as_array().unwrap().iter().enumerate() {
            events.borrow_mut().clear();
            inp.handle_input(s(&st[0]));
            inp.focused = true;
            let f = inp.render(w);
            inp.focused = false;
            let u = inp.render(w);
            let ctx = || format!("input#{i}.{j} {:?}", st[0]);
            t.check(ctx, s(&st[1]).to_string(), inp.value().to_string());
            t.check(ctx, lines(&st[2]), f);
            t.check(ctx, lines(&st[3]), u);
            t.check(ctx, lines(&st[4]), events.borrow().clone());
        }
    }
    set_kitty_protocol_active(false);
    t.finish("Input");
}

fn theme() -> Rc<dyn Fn() -> SelectListTheme> {
    Rc::new(|| SelectListTheme {
        selected_prefix: Rc::new(|t| format!("{E}[36m{t}{E}[39m")),
        selected_text: Rc::new(|t| format!("{E}[1m{t}{E}[22m")),
        description: Rc::new(|t| format!("{E}[2m{t}{E}[22m")),
        scroll_info: Rc::new(|t| format!("{E}[3m{t}{E}[23m")),
        no_match: Rc::new(|t| format!("{E}[33m{t}{E}[39m")),
        symbols: SymbolTheme { cursor: "❯".into(), ..Default::default() },
    })
}

#[test]
fn 선택_목록() {
    let mut t = Tally::default();
    for (i, sc) in fixture("comp_select").as_array().unwrap().iter().enumerate() {
        let items: Vec<SelectItem> = sc[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|it| SelectItem {
                value: s(&it["value"]).into(),
                label: s(&it["label"]).into(),
                description: it.get("description").and_then(|d| d.as_str()).map(String::from),
                hint: None,
                disabled: it["disabled"].as_bool().unwrap_or(false),
            })
            .collect();
        let lay = &sc[2];
        let layout = SelectListLayout {
            min_primary_column_width: lay.get("minPrimaryColumnWidth").and_then(|v| v.as_i64()),
            max_primary_column_width: lay.get("maxPrimaryColumnWidth").and_then(|v| v.as_i64()),
            truncate_primary: None,
        };
        let count = items.len() as i64;
        let mut sl = SelectList::new(items, n(&sc[1]), theme(), layout);
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let e = events.clone();
        sl.on_select = Some(Box::new(move |it| e.borrow_mut().push(format!("select:{}", it.value))));
        let e = events.clone();
        sl.on_cancel = Some(Box::new(move || e.borrow_mut().push("cancel".into())));
        let e = events.clone();
        sl.on_selection_change = Some(Box::new(move |it| e.borrow_mut().push(format!("change:{}", it.value))));
        let w = n(&sc[3]);
        let sel = |sl: &SelectList| sl.selected_item().map(|i| i.value.clone());
        let want_sel = |v: &Value| v.as_str().map(String::from);
        for (j, st) in sc[4].as_array().unwrap().iter().enumerate() {
            events.borrow_mut().clear();
            let op = &st[0];
            if op.is_array() {
                match s(&op[0]) {
                    "filter" => sl.set_filter(s(&op[1])),
                    "index" => sl.set_selected_index(op[1].as_i64().unwrap()),
                    _ => {
                        sl.handle_input(s(&op[1]));
                    }
                }
            }
            let ctx = || format!("select#{i}.{j} {op} count={count}");
            t.check(ctx, lines(&st[1]), sl.render(w));
            t.check(ctx, want_sel(&st[2]), sel(&sl));
            t.check(ctx, lines(&st[3]), events.borrow().clone());
        }
    }
    t.finish("SelectList");
}
