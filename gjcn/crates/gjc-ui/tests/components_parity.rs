//! 화면 구성 요소 대조: 원본 modes/components를 bun으로 돌려 만든 픽스처(ui_comp_*)와 바이트까지 견준다.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_components`

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_tui::animation_scheduler::AnimationScheduler;
use gjc_tui::component::{Component, component_ref};
use gjc_tui::components::{Box as TuiBox, SelectItem, Text};
use gjc_ui::components::bordered_loader::BorderedLoader;
use gjc_ui::components::chrome::{FramedSelectOptions, framed_select};
use gjc_ui::components::countdown_timer::CountdownTimer;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::dynamic_theme_text::DynamicThemeText;
use gjc_ui::components::keybinding_hints::*;
use gjc_ui::components::message_frame::*;
use gjc_ui::components::two_column_body::TwoColumnBody;
use gjc_ui::components::user_message::UserMessageComponent;
use gjc_ui::components::visual_truncate::truncate_to_visual_lines;
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_keys::{ThemeBg, ThemeColor};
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

#[test]
fn 테두리와_동적_텍스트가_일치한다() {
    setup();
    let fx = fixture("ui_comp_border");
    let mut t = Tally::default();
    for r in fx["borders"].as_array().unwrap() {
        use_variant(&r[0]);
        let w = r[1].as_u64().unwrap() as usize;
        t.check(|| format!("border {} {w}", r[0]), lines(&r[2]), DynamicBorder::new(None).render(w));
        t.check(|| format!("border custom {} {w}", r[0]), lines(&r[3]), DynamicBorder::new(Some(Rc::new(|x| format!("<{x}>")))).render(w));
    }
    for r in fx["dyn"].as_array().unwrap() {
        use_variant(&r[0]);
        let (w, text) = (r[1].as_u64().unwrap() as usize, s(&r[2]).to_string());
        let mut c = DynamicThemeText::new(move || st::theme().fg(ThemeColor::Accent, &text));
        t.check(|| format!("dyn {} {w} {:?}", r[0], r[2]), lines(&r[3]), c.render(w));
    }
    // 같은 인스턴스에서 글이 바뀜 · 테마 전환
    use_variant(&serde_json::json!(["red-claw", "unicode"]));
    let n = Rc::new(RefCell::new(0));
    let n2 = n.clone();
    let mut c = DynamicThemeText::new(move || st::theme().fg(ThemeColor::Accent, &format!("v{}", n2.borrow())));
    let seq = fx["dtSeq"].as_array().unwrap();
    for (i, r) in seq.iter().take(4).enumerate() {
        *n.borrow_mut() = i;
        t.check(|| format!("dtSeq {i}"), lines(&r[1]), c.render(20));
    }
    use_variant(&serde_json::json!(["blue-crab", "ascii"]));
    t.check(|| "dtSeq theme-switch".into(), lines(&seq[4][1]), c.render(20));
    t.finish("ui_comp_border");
}

fn item_of(v: &Value) -> SelectItem {
    SelectItem { value: s(&v["value"]).into(), label: s(&v["label"]).into(), description: v["description"].as_str().map(str::to_string), hint: v["hint"].as_str().map(str::to_string), disabled: false }
}

#[test]
fn 틀_선택기가_일치한다() {
    setup();
    let fx = fixture("ui_comp_framed");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let cfg = &r[1];
        let w = r[2].as_u64().unwrap() as usize;
        let items: Vec<SelectItem> = cfg["items"].as_array().unwrap().iter().map(item_of).collect();
        let events: Rc<RefCell<Vec<String>>> = Rc::default();
        let (e1, e2, e3) = (events.clone(), events.clone(), events.clone());
        let opts = FramedSelectOptions {
            max_visible: cfg["opts"]["maxVisible"].as_u64().map(|v| v as usize),
            selected_value: cfg["opts"]["selectedValue"].as_str().map(str::to_string),
            on_select: Some(Box::new(move |i| e1.borrow_mut().push(format!("select {}", i.value)))),
            on_cancel: Some(Box::new(move || e2.borrow_mut().push("cancel".into()))),
            on_selection_change: Some(Box::new(move |i| e3.borrow_mut().push(format!("change {}", i.value)))),
        };
        let mut fs = framed_select(cfg["title"].as_str(), &items, opts);
        let steps = r[3].as_array().unwrap();
        t.check(|| format!("framed {} {cfg} {w} 초기", r[0]), lines(&steps[0]), fs.container.render(w));
        for st_ in &steps[1..] {
            fs.select_list.borrow_mut().handle_input(s(&st_[0]));
            t.check(|| format!("framed {} {cfg} {w} 키 {:?}", r[0], st_[0]), lines(&st_[1]), fs.container.render(w));
        }
        let want: Vec<String> = r[4]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| match s(&e[0]) {
                "cancel" => "cancel".to_string(),
                kind => format!("{kind} {}", s(&e[1])),
            })
            .collect();
        t.check(|| format!("framed {} {cfg} {w} 이벤트", r[0]), want, events.borrow().clone());
    }
    t.finish("ui_comp_framed");
}

#[test]
fn 키_안내가_일치한다() {
    setup();
    use_variant(&serde_json::json!(["red-claw", "unicode"]));
    let fx = fixture("ui_comp_hints");
    let mut t = Tally::default();
    for r in fx["editor"].as_array().unwrap() {
        t.check(|| format!("editorKey {}", r[0]), s(&r[1]).to_string(), editor_key(s(&r[0])));
        t.check(|| format!("keyHint {}", r[0]), s(&r[2]).to_string(), key_hint(s(&r[0]), "to do"));
    }
    for r in fx["app"].as_array().unwrap() {
        let keys = lines(&r[0]);
        t.check(|| format!("appKey {keys:?}"), s(&r[1]).to_string(), app_key(&keys));
        t.check(|| format!("appKeyHint {keys:?}"), s(&r[2]).to_string(), app_key_hint(&keys, "cancel"));
    }
    for r in fx["raw"].as_array().unwrap() {
        t.check(|| format!("rawKeyHint {}", r[0]), s(&r[2]).to_string(), raw_key_hint(s(&r[0]), s(&r[1])));
    }
    t.finish("ui_comp_hints");
}

fn framed_content(v: &Value) -> FramedContent {
    match v {
        Value::String(x) => FramedContent::Text(x.clone()),
        Value::Array(a) => FramedContent::Blocks(a.iter().map(|b| (s(&b["type"]).to_string(), b["text"].as_str().map(str::to_string))).collect()),
        other => panic!("내용 형식 {other}"),
    }
}

#[test]
fn 메시지_틀이_일치한다() {
    setup();
    let fx = fixture("ui_comp_frame");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let w = r[4].as_u64().unwrap() as usize;
        let kind = r[1].as_str().filter(|k| k.starts_with("custom-"));
        let mut bx = TuiBox::new(1, 1, if kind.is_some() { None } else { Some(Rc::new(|x| st::theme().bg(ThemeBg::CustomMessageBg, x))) });
        let (message, expanded, collapse, renderer): (FramedMessage, bool, Option<usize>, Option<FramedRenderer>) = match kind {
            Some(k) => {
                let k = k.to_string();
                let rend: FramedRenderer = Box::new(move |_, expanded, _| match k.as_str() {
                    "custom-throw" => panic!("x"),
                    "custom-component" => Some(component_ref(Text::new(format!("custom expanded={expanded}"), 0, 0, None))),
                    _ => None,
                });
                (FramedMessage { custom_type: "k".into(), content: FramedContent::Text("body".into()) }, true, None, Some(rend))
            }
            None => (FramedMessage { custom_type: "note".into(), content: framed_content(&r[1]) }, r[2].as_bool().unwrap(), r[3].as_u64().map(|v| v as usize), None),
        };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_framed_message(RebuildFrameOptions { message: &message, r#box: &mut bx, expanded, collapse_after_lines: collapse, custom_renderer: renderer.as_ref() })));
        let comp = res.expect("렌더러 패닉은 안에서 잡힌다");
        t.check(|| format!("frame {r:?} 반환"), r[5].as_bool().unwrap(), comp.is_none());
        let got = match comp {
            Some(c) => c.borrow_mut().render(w),
            None => bx.render(w),
        };
        t.check(|| format!("frame {} {} {} {w}", r[0], r[1], r[2]), lines(&r[6]), got);
    }
    t.finish("ui_comp_frame");
}

#[test]
fn 사용자_메시지가_일치한다() {
    setup();
    let fx = fixture("ui_comp_user");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let w = r[3].as_u64().unwrap() as usize;
        // #7881: UserMessageComponent no longer emits OSC 133 prompt-zone sequences.
        // Strip them from v0.20.0 fixtures idempotently and assert our output has none.
        let want: Vec<String> = lines(&r[4])
            .into_iter()
            .map(|l| l.replace("\x1b]133;A\x07", "").replace("\x1b]133;B\x07", "").replace("\x1b]133;C\x07", ""))
            .collect();
        let got = UserMessageComponent::new(s(&r[1]), r[2].as_bool().unwrap(), None).render(w);
        assert!(
            got.iter().all(|l| !l.contains("\x1b]133;")),
            "UserMessageComponent must not emit OSC 133: {got:?}"
        );
        t.check(|| format!("user {} {:?} syn={} {w}", r[0], r[1], r[2]), want, got);
    }
    t.finish("ui_comp_user");
}

#[test]
fn 두_칸_본문이_일치한다() {
    setup();
    let fx = fixture("ui_comp_two_column");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let (w, h) = (r[3].as_u64().unwrap() as usize, r[4].as_u64().unwrap() as usize);
        let mut c = TwoColumnBody::new(component_ref(Text::new(s(&r[1]), 0, 0, None)), component_ref(Text::new(s(&r[2]), 1, 0, None)), h);
        t.check(|| format!("twoCol {} {:?} {:?} {w} {h}", r[0], r[1], r[2]), lines(&r[5]), c.render(w));
    }
    t.finish("ui_comp_two_column");
}

#[test]
fn 시각_줄_자르기가_일치한다() {
    setup();
    let fx = fixture("ui_comp_visual");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        let (max, w, px) = (r[1].as_u64().unwrap() as usize, r[2].as_u64().unwrap() as usize, r[3].as_u64().unwrap() as usize);
        let got = truncate_to_visual_lines(s(&r[0]), max, w, px);
        t.check(|| format!("visual {:?} {max} {w} {px} 줄", r[0]), lines(&r[4]["visualLines"]), got.visual_lines);
        t.check(|| format!("visual {:?} {max} {w} {px} 건너뜀", r[0]), r[4]["skippedCount"].as_u64().unwrap() as usize, got.skipped_count);
    }
    t.finish("ui_comp_visual");
}

#[test]
fn 테두리_로더가_일치한다() {
    setup();
    let fx = fixture("ui_comp_bordered_loader");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        use_variant(&r[0]);
        let w = r[2].as_u64().unwrap() as usize;
        let scheduler = Rc::new(RefCell::new(AnimationScheduler::new()));
        let mut loader = BorderedLoader::new(scheduler, Rc::new(|| {}), st::theme(), s(&r[1]), &|_| None, 0);
        let aborts = Rc::new(RefCell::new(0));
        let a2 = aborts.clone();
        loader.set_on_abort(Some(Box::new(move || *a2.borrow_mut() += 1)));
        t.check(|| format!("loader {} {:?} {w}", r[0], r[1]), lines(&r[3]), loader.render(w));
        loader.handle_input("a");
        t.check(|| format!("loader {} 다른 키", r[0]), (r[4][0].as_bool().unwrap(), r[4][1].as_i64().unwrap()), (loader.aborted(), *aborts.borrow() as i64));
        loader.handle_input("\x1b");
        t.check(|| format!("loader {} esc", r[0]), (r[5][0].as_bool().unwrap(), r[5][1].as_i64().unwrap()), (loader.aborted(), *aborts.borrow() as i64));
        loader.dispose();
    }
    t.finish("ui_comp_bordered_loader");
}

#[test]
fn 카운트다운이_일치한다() {
    let fx = fixture("ui_comp_countdown");
    let mut t = Tally::default();
    for r in fx.as_array().unwrap() {
        let sc = &r[0];
        let want_log: Vec<String> = r[1].as_array().unwrap().iter().map(|e| e.to_string()).collect();
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        let renders = Rc::new(RefCell::new(0usize));
        let t0 = 1_000_000.0;
        let (l1, l2) = (log.clone(), log.clone());
        let clock = Rc::new(RefCell::new(t0));
        let (c1, c2) = (clock.clone(), clock.clone());
        let rr = renders.clone();
        let mut timer = CountdownTimer::new(
            sc["timeout"].as_f64().unwrap(),
            t0,
            Some(Rc::new(move || *rr.borrow_mut() += 1)),
            Box::new(move |secs| l1.borrow_mut().push(serde_json::json!(["tick", *c1.borrow() - t0, secs]).to_string())),
            Box::new(move || l2.borrow_mut().push(serde_json::json!(["expire", *c2.borrow() - t0]).to_string())),
        );
        // 원본 로그는 `now`를 이벤트 시각으로 적는다. 여기서는 advance가 이벤트 시각을 시계에 반영하지 못하므로
        // 시각 필드를 제외하고 종류와 값만 견주고, 시각은 아래 단계별 개수로 간접 확인한다.
        let strip = |v: &str| -> String {
            let a: Value = serde_json::from_str(v).unwrap();
            match s(&a[0]) {
                "tick" => format!("tick {}", a[2].as_f64().unwrap()),
                _ => "expire".into(),
            }
        };
        let mut steps = r[2].as_array().unwrap().iter();
        for step in sc["steps"].as_array().unwrap() {
            let (kind, at) = (s(&step[0]), step[1].as_f64().unwrap());
            let now = t0 + at;
            match kind {
                "adv" => timer.advance(now),
                "reset" => {
                    timer.advance(now);
                    timer.reset(now);
                }
                _ => {
                    timer.advance(now);
                    timer.dispose();
                }
            }
            *clock.borrow_mut() = now;
            let want = steps.next().unwrap();
            t.check(|| format!("카운트다운 {sc} {kind}@{at} 로그 개수"), want[2].as_u64().unwrap() as usize, log.borrow().len());
            t.check(|| format!("카운트다운 {sc} {kind}@{at} 렌더 요청"), want[3].as_u64().unwrap() as usize, *renders.borrow());
        }
        timer.dispose();
        let got: Vec<String> = log.borrow().iter().map(|v| strip(v)).collect();
        t.check(|| format!("카운트다운 {sc} 로그"), want_log.iter().map(|v| strip(v)).collect::<Vec<_>>(), got);
    }
    t.finish("ui_comp_countdown");
}
