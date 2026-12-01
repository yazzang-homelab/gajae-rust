//! 대화 화면 컴포넌트 대조: 원본 modes/components를 bun으로 돌려 만든 픽스처(ui_convo_*)와 바이트까지 견준다.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_convo`

mod common;

use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_tui::component::{Component, component_ref};
use gjc_tui::components::Text;
use gjc_ui::components::custom_message::{CustomMessageComponent, HookMessageComponent};
use gjc_ui::components::message_frame::{FramedContent, FramedMessage, FramedRenderer};
use gjc_ui::components::summary_message::*;
use gjc_ui::components::todo_reminder::TodoReminderComponent;
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_state as st;
use serde_json::Value;

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

fn use_variant(v: &Value) {
    st::set_symbol_preset(SymbolPreset::parse(s(&v[1])).unwrap());
    st::set_theme(s(&v[0]), None).unwrap();
}

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

fn w_of(v: &Value) -> usize {
    v.as_u64().unwrap() as usize
}

#[test]
fn 요약_메시지가_일치한다() {
    setup();
    let fx = fixture("ui_convo_summary");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let steps = r[5].as_array().unwrap();
        let ctx = format!("{} {} {:?} {:?} {}", r[0], r[1], r[2], r[3], r[4]);
        if s(&r[1]) == "compaction" {
            let mut c = CompactionSummaryMessageComponent::new(CompactionSummaryMessage { summary: s(&r[2]).into(), short_summary: r[3].as_str().map(str::to_string), tokens_before: r[4].as_u64().unwrap() });
            for (i, st_) in steps.iter().enumerate() {
                if i == 5 {
                    c.set_expanded(true);
                }
                if i == 10 {
                    c.set_expanded(false);
                    c.invalidate();
                }
                t.check(|| format!("compaction {ctx} #{i}"), lines(&st_[2]), c.render(w_of(&st_[1])));
            }
        } else {
            let mut c = BranchSummaryMessageComponent::new(BranchSummaryMessage { summary: s(&r[2]).into() });
            for (i, st_) in steps.iter().enumerate() {
                if i == 5 {
                    c.set_expanded(true);
                }
                t.check(|| format!("branch {ctx} #{i}"), lines(&st_[2]), c.render(w_of(&st_[1])));
            }
        }
    }
    t.finish("ui_convo_summary");
}

#[test]
fn 커스텀_훅_메시지가_일치한다() {
    setup();
    let fx = fixture("ui_convo_custom");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let content = match &r[2] {
            Value::String(x) => FramedContent::Text(x.clone()),
            Value::Array(a) => FramedContent::Blocks(a.iter().map(|b| (s(&b["type"]).to_string(), b["text"].as_str().map(str::to_string))).collect()),
            o => panic!("{o}"),
        };
        let message = FramedMessage { custom_type: "note".into(), content };
        let rk = s(&r[3]).to_string();
        let renderer: Option<FramedRenderer> = (rk != "none").then(|| -> FramedRenderer {
            Box::new(move |_, expanded, _| match rk.as_str() {
                "throw" => panic!("x"),
                "null" => None,
                _ => Some(component_ref(Text::new(format!("custom expanded={expanded}"), 0, 0, None))),
            })
        });
        let steps = r[4].as_array().unwrap();
        let hook = s(&r[1]) == "hook";
        let mut comp: Box<dyn FnMut(usize) -> Vec<String>>;
        let mut actions: Box<dyn FnMut(&str)>;
        if hook {
            let c = Rc::new(std::cell::RefCell::new(HookMessageComponent::new(message, renderer)));
            let (a, b) = (c.clone(), c.clone());
            comp = Box::new(move |w| a.borrow_mut().render(w));
            actions = Box::new(move |act| match act {
                "expand" => b.borrow_mut().set_expanded(true),
                "collapse" => b.borrow_mut().set_expanded(false),
                _ => b.borrow_mut().invalidate(),
            });
        } else {
            let c = Rc::new(std::cell::RefCell::new(CustomMessageComponent::new(message, renderer)));
            let (a, b) = (c.clone(), c.clone());
            comp = Box::new(move |w| a.borrow_mut().render(w));
            actions = Box::new(move |act| match act {
                "expand" => b.borrow_mut().set_expanded(true),
                "collapse" => b.borrow_mut().set_expanded(false),
                _ => b.borrow_mut().invalidate(),
            });
        }
        for (i, st_) in steps.iter().enumerate() {
            match i {
                5 => actions("expand"),
                10 => actions("invalidate"),
                11 => actions("collapse"),
                _ => {}
            }
            t.check(|| format!("msg {} {} {:?} {} #{i}", r[0], r[1], r[2], r[3]), lines(&st_[2]), comp(w_of(&st_[1])));
        }
    }
    t.finish("ui_convo_custom");
}

#[test]
fn todo_알림이_일치한다() {
    setup();
    let fx = fixture("ui_convo_todo");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let todos = lines(&r[1]);
        let mut c = TodoReminderComponent::new(&todos, r[2].as_u64().unwrap() as usize, r[3].as_u64().unwrap() as usize);
        for st_ in r[4].as_array().unwrap() {
            t.check(|| format!("todo {} {:?} {} {}", r[0], r[1], r[2], st_[0]), lines(&st_[1]), c.render(w_of(&st_[0])));
        }
    }
    t.finish("ui_convo_todo");
}

#[test]
fn 어시스턴트_메시지가_일치한다() {
    use gjc_core::message::{AssistantMessage, ImageContent};
    use gjc_tui::terminal_capabilities::{TerminalId, known_terminal};
    use gjc_ui::components::assistant_message::{AssistantMessageComponent, AssistantMessageOptions};
    use std::cell::Cell;

    setup();
    let fx = fixture("ui_convo_assistant");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let opts = AssistantMessageOptions { hide_thinking_block: r[2].as_bool().unwrap(), terminal: known_terminal(TerminalId::Base), ..Default::default() };
        let mut comp = AssistantMessageComponent::new(None, opts);
        let now = Rc::new(Cell::new(1_000_000.0));
        let n2 = now.clone();
        comp.set_markdown_clock(Rc::new(move || n2.get()));
        let mut step_i = 0;
        for op in r[3].as_array().unwrap() {
            match s(&op[0]) {
                "update" => {
                    let m: AssistantMessage = serde_json::from_value(op[1].clone()).unwrap();
                    comp.update_content(&m, op[2].as_bool().unwrap());
                }
                "hide" => comp.set_hide_thinking_block(op[1].as_bool().unwrap()),
                "usage" => {
                    comp.set_show_token_usage(true);
                    comp.set_usage_info(serde_json::from_value(op[1].clone()).unwrap());
                }
                "tokenUsage" => {
                    comp.set_show_token_usage(op[1].as_bool().unwrap());
                    comp.invalidate();
                }
                "img" => {
                    let imgs: Vec<ImageContent> = op[2].as_array().unwrap().iter().map(|i| serde_json::from_value(i.clone()).unwrap()).collect();
                    comp.set_tool_result_images(s(&op[1]), &imgs);
                }
                "invalidate" => comp.invalidate(),
                "tick" => {
                    now.set(now.get() + op[1].as_f64().unwrap());
                    continue;
                }
                o => panic!("op {o}"),
            }
            let want = r[4][step_i][1].as_array().unwrap();
            for (wi, w) in want.iter().enumerate() {
                let width = [1usize, 8, 20, 41, 80][wi];
                t.check(|| format!("assistant {} {} op#{step_i} {op} w={width}", r[0], r[1]), lines(w), comp.render(width));
            }
            step_i += 1;
        }
    }
    t.finish("ui_convo_assistant");
}
