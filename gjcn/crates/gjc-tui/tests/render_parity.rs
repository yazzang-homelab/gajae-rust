//! 차등 렌더 대조: 원본 `TUI`에 기록용 터미널을 붙여 낸 단계별 출력 바이트와 Rust `Tui` 출력을 비교한다.
//! 장면은 `parity/tui/gen_render.ts`가 만든다(크기 변경·강제 재그리기·오버레이·정지/재시작 포함).
mod common;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use common::{Tally, fixture, n, s};
use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::overlay::{OverlayAnchor, OverlayMargin, OverlayOptions, SizeValue};
use gjc_tui::terminal::VirtualTerminal;
use gjc_tui::tui::{OverlayId, Tui, TuiOptions};
use serde_json::Value;

struct Lines(Rc<RefCell<Vec<String>>>);
impl Component for Lines {
    fn render(&mut self, _w: usize) -> Vec<String> {
        self.0.borrow().clone()
    }
}

/// 오버레이 하나의 줄 목록(시나리오가 바꾼다).
type SharedLines = Rc<RefCell<Vec<String>>>;

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

fn size(v: &Value) -> SizeValue {
    match v {
        Value::Number(x) => SizeValue::Abs(x.as_f64().unwrap()),
        Value::String(t) => SizeValue::parse_str(t),
        _ => panic!("크기 값"),
    }
}

fn options(v: &Value) -> Option<OverlayOptions> {
    let o = v.as_object()?;
    let mut r = OverlayOptions::default();
    for (k, x) in o {
        match k.as_str() {
            "width" => r.width = Some(size(x)),
            "minWidth" => r.min_width = x.as_f64(),
            "maxHeight" => r.max_height = Some(size(x)),
            "anchor" => {
                r.anchor = Some(match s(x) {
                    "center" => OverlayAnchor::Center,
                    "top-left" => OverlayAnchor::TopLeft,
                    "top-right" => OverlayAnchor::TopRight,
                    "bottom-left" => OverlayAnchor::BottomLeft,
                    "bottom-right" => OverlayAnchor::BottomRight,
                    "top-center" => OverlayAnchor::TopCenter,
                    "bottom-center" => OverlayAnchor::BottomCenter,
                    "left-center" => OverlayAnchor::LeftCenter,
                    "right-center" => OverlayAnchor::RightCenter,
                    other => panic!("anchor {other}"),
                })
            }
            "offsetX" => r.offset_x = x.as_f64(),
            "offsetY" => r.offset_y = x.as_f64(),
            "row" => r.row = Some(size(x)),
            "col" => r.col = Some(size(x)),
            "margin" => {
                r.margin = Some(match x {
                    Value::Number(m) => OverlayMargin::all(m.as_f64().unwrap()),
                    Value::Object(m) => OverlayMargin { top: m.get("top").and_then(Value::as_f64), right: m.get("right").and_then(Value::as_f64), bottom: m.get("bottom").and_then(Value::as_f64), left: m.get("left").and_then(Value::as_f64) },
                    _ => panic!("margin"),
                })
            }
            other => panic!("옵션 {other}"),
        }
    }
    Some(r)
}

fn run_mode(name: &str, env: &[(&str, &str)]) {
    let f = fixture(name);
    let env: HashMap<String, String> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let mut t = Tally::default();
    for (si, sc) in f.as_array().unwrap().iter().enumerate() {
        let vt = VirtualTerminal::new(n(&sc["cols"]), n(&sc["rows"]));
        let env2 = env.clone();
        let mut tui = Tui::new(
            Box::new(vt.clone()),
            TuiOptions { show_hardware_cursor: Some(false), width_settle_ms: Some(0), env: Some(Rc::new(move |k: &str| env2.get(k).cloned())), stdout_is_tty: false, ..Default::default() },
        );
        let body = Rc::new(RefCell::new(Vec::new()));
        let body_ref: ComponentRef = Rc::new(RefCell::new(Lines(Rc::clone(&body))));
        tui.add_child(body_ref);
        // pinned 장면: [대화, 상태줄(고정), 입력창] 직계 자식, 입력창이 포커스를 갖는다.
        let status = Rc::new(RefCell::new(Vec::new()));
        let editor = Rc::new(RefCell::new(Vec::new()));
        if sc.get("pinned").and_then(Value::as_bool) == Some(true) {
            let status_ref: ComponentRef = Rc::new(RefCell::new(Lines(Rc::clone(&status))));
            let editor_ref: ComponentRef = Rc::new(RefCell::new(Lines(Rc::clone(&editor))));
            tui.add_child(status_ref.clone());
            tui.add_child(editor_ref.clone());
            tui.set_bottom_pinned_component(Some(status_ref));
            tui.set_focus(Some(editor_ref));
        }
        let mut overlays: HashMap<u64, (OverlayId, SharedLines)> = HashMap::new();
        let want = sc["out"].as_array().unwrap();
        let mut clock = 0u64;
        for (i, step) in sc["steps"].as_array().unwrap().iter().enumerate() {
            let a = step.as_array().unwrap();
            match s(&a[0]) {
                "start" => tui.start(),
                "stop" => tui.stop(),
                "suspend" => tui.suspend(),
                "set" => {
                    *body.borrow_mut() = lines(&a[1]);
                    tui.request_render(false, "unknown");
                }
                "resize" => {
                    vt.resize(n(&a[1]), n(&a[2]));
                    tui.handle_resize();
                }
                "force" => tui.request_render(true, "unknown"),
                "set_status" => {
                    *status.borrow_mut() = lines(&a[1]);
                    tui.request_render(false, "unknown");
                }
                "set_editor" => {
                    *editor.borrow_mut() = lines(&a[1]);
                    tui.request_render(false, "unknown");
                }
                "show" => {
                    let l = Rc::new(RefCell::new(lines(&a[3])));
                    let comp: ComponentRef = Rc::new(RefCell::new(Lines(Rc::clone(&l))));
                    let id = tui.show_overlay(comp, options(&a[2]));
                    overlays.insert(a[1].as_u64().unwrap(), (id, l));
                }
                "hide" => {
                    if let Some((id, _)) = overlays.remove(&a[1].as_u64().unwrap()) {
                        tui.hide_overlay_by_id(id);
                    }
                }
                "hidden" => {
                    if let Some((id, _)) = overlays.get(&a[1].as_u64().unwrap()) {
                        tui.set_overlay_hidden(*id, a[2].as_bool().unwrap());
                    }
                }
                "clear_on_shrink" => tui.set_clear_on_shrink(a[1].as_bool().unwrap()),
                other => panic!("단계 {other}"),
            }
            clock += 100;
            tui.tick_at(clock);
            t.check(|| format!("{name} 장면 {si} 단계 {i} {step}"), s(&want[i]).to_string(), vt.take_output());
        }
        tui.stop();
        t.check(|| format!("{name} 장면 {si} 종료"), s(&want[want.len() - 1]).to_string(), vt.take_output());
    }
    t.finish(name);
}

#[test]
fn 차등_렌더_일반_터미널() {
    run_mode("render_plain", &[("TERM", "xterm-256color")]);
}

#[test]
fn 차등_렌더_멀티플렉서() {
    run_mode("render_tmux", &[("TERM", "screen-256color"), ("TMUX", "/tmp/tmux-0/default,1,0")]);
}

#[test]
fn 차등_렌더_고정_하단_일반_터미널() {
    run_mode("render_pinned_plain", &[("TERM", "xterm-256color")]);
}

#[test]
fn 차등_렌더_고정_하단_멀티플렉서() {
    run_mode("render_pinned_tmux", &[("TERM", "screen-256color"), ("TMUX", "/tmp/tmux-0/default,1,0")]);
}
