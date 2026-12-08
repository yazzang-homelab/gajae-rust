//! 선택기 대조: 원본 hook·세션·트리·모델 선택기를 bun으로 돌려 만든 픽스처(ui_sel_*)와 바이트까지 견준다.
//! 생성: `TZ=UTC FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_selectors`

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_tui::component::Component;
use gjc_ui::components::hook_selector::{HookSelector, HookSelectorOptions};
use gjc_ui::components::tree_selector::{FilterMode, TreeNode, TreeSelectorComponent, TreeSelectorHooks};
use gjc_ui::components::session_selector::{ResumeAction, SessionRow, SessionSelection, SessionSelectorComponent, SessionSelectorEnv, SessionSelectorHooks, TailInspection};
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_state as st;
use serde_json::{Value, json};

const WIDTHS: [usize; 3] = [20, 41, 80];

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

type Log = Rc<RefCell<Vec<Value>>>;

/// 원본 `drive`: 처음 화면과 키마다의 화면을 폭별로 모은다. 기대값 행과 같은 모양의 JSON으로 돌려준다.
fn drive(comp: &mut dyn Component, keys: &[Value], events: &Log) -> Vec<Value> {
    drive_w(comp, keys, events, &WIDTHS)
}

fn drive_w(comp: &mut dyn Component, keys: &[Value], events: &Log, widths: &[usize]) -> Vec<Value> {
    let shot = |c: &mut dyn Component| Value::Array(widths.iter().map(|w| json!(c.render(*w))).collect());
    let mut rows = vec![shot(comp)];
    for k in keys {
        comp.handle_input(s(k));
        rows.push(json!([s(k), shot(comp), events.borrow().len()]));
    }
    rows
}

fn compare_rows(t: &mut Tally, ctx: &str, want: &Value, got: &[Value]) {
    compare_rows_w(t, ctx, want, got, &WIDTHS)
}

fn compare_rows_w(t: &mut Tally, ctx: &str, want: &Value, got: &[Value], widths: &[usize]) {
    let want = want.as_array().unwrap();
    t.check(|| format!("{ctx} 행 수"), want.len(), got.len());
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        if i == 0 {
            for (j, width) in widths.iter().enumerate() {
                t.check(|| format!("{ctx} 처음 w{width}"), lines(&w[j]), lines(&g[j]));
            }
        } else {
            for (j, width) in widths.iter().enumerate() {
                t.check(|| format!("{ctx} 키{i} {:?} w{width}", w[0]), lines(&w[1][j]), lines(&g[1][j]));
            }
            t.check(|| format!("{ctx} 키{i} 이벤트 수"), w[2].as_u64(), g[2].as_u64());
        }
    }
}

#[test]
fn hook_선택기가_일치한다() {
    setup();
    let fx = fixture("ui_sel_hook");
    let mut t = Tally::default();
    for c in fx.as_array().unwrap() {
        use_variant(&c[0]);
        let o = &c[3];
        let events: Log = Rc::new(RefCell::new(Vec::new()));
        let (e1, e2, e3, e4) = (events.clone(), events.clone(), events.clone(), events.clone());
        let mut opts = HookSelectorOptions {
            on_left: Some(Box::new(move || e3.borrow_mut().push(json!(["left"])))),
            on_right: Some(Box::new(move || e4.borrow_mut().push(json!(["right"])))),
            ..Default::default()
        };
        if let Some(n) = o.get("initialIndex").and_then(Value::as_u64) {
            opts.initial_index = n as usize;
        }
        if let Some(n) = o.get("maxVisible").and_then(Value::as_u64) {
            opts.max_visible = n as usize;
        }
        opts.help_text = o.get("helpText").and_then(Value::as_str).map(str::to_string);
        if let Some(m) = o.get("acceleratorMap").and_then(Value::as_object) {
            opts.accelerator_map = m.iter().map(|(k, v)| (k.clone(), s(v).to_string())).collect();
        }
        let options: Vec<String> = lines(&c[2]);
        let mut sel = HookSelector::new(
            s(&c[1]),
            options,
            Box::new(move |x| e1.borrow_mut().push(json!(["select", x]))),
            Box::new(move || e2.borrow_mut().push(json!(["cancel"]))),
            opts,
        );
        let ctx = format!("hook {} {:?} {:?}", c[0], c[1], c[4]);
        let keys = c[4].as_array().unwrap().clone();
        let rows = drive(&mut sel, &keys, &events);
        compare_rows(&mut t, &ctx, &c[5], &rows);
        t.check(|| format!("{ctx} 이벤트"), c[6].clone(), Value::Array(events.borrow().clone()));
    }
    t.finish("hook 선택기");
}

fn rows_from(fx: &Value) -> Vec<SessionRow> {
    fx["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| SessionRow {
            path: s(&r["path"]).into(),
            id: s(&r["id"]).into(),
            cwd: s(&r["cwd"]).into(),
            title: r.get("title").and_then(Value::as_str).map(str::to_string),
            first_message: s(&r["firstMessage"]).into(),
            all_messages_text: s(&r["allMessagesText"]).into(),
            modified_ms: r["modified"].as_f64().unwrap(),
            size: r["size"].as_u64().unwrap(),
            starred: r["starred"].as_bool().unwrap(),
            recap: r.get("recap").map(|x| s(&x["text"]).to_string()),
        })
        .collect()
}

/// UTC 기준 `M/D/YYYY`(원본 `toLocaleDateString()`을 `TZ=UTC`·en-US로 돌린 글).
fn utc_date(ms: f64) -> String {
    let days = (ms / 86_400_000.0).floor() as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{m}/{d}/{}", if m <= 2 { y + 1 } else { y })
}

#[test]
fn 세션_선택기가_일치한다() {
    setup();
    let fx = fixture("ui_sel_session");
    let now = fx["now"].as_f64().unwrap();
    let mut t = Tally::default();
    for c in fx["cases"].as_array().unwrap() {
        use_variant(&c[0]);
        let picker = s(&c[1]) == "picker";
        let events: Log = Rc::new(RefCell::new(Vec::new()));
        let (e_sel, e_cancel, e_exit, e_del, e_insp, e_selection, e_star) =
            (events.clone(), events.clone(), events.clone(), events.clone(), events.clone(), events.clone(), events.clone());
        let mut hooks = SessionSelectorHooks {
            on_select: Some(Box::new(move |p| {
                e_sel.borrow_mut().push(json!(["select", p]));
                if p.contains("e_eps") { Err("open failed\twith tab".to_string()) } else { Ok(()) }
            })),
            on_cancel: Some(Box::new(move || e_cancel.borrow_mut().push(json!(["cancel"])))),
            on_exit: Some(Box::new(move || e_exit.borrow_mut().push(json!(["exit"])))),
            on_delete: Some(Box::new(move |row| {
                e_del.borrow_mut().push(json!(["delete", row.path]));
                if row.path.contains("g_eta") {
                    return Err(format!("Failed to delete session: {}", "boom".repeat(70)));
                }
                Ok(!row.path.contains("e_eps"))
            })),
            on_set_starred: Some(Box::new(move |row, starred| {
                e_star.borrow_mut().push(json!(["star", row.path, starred]));
                if row.path.contains("h_theta") && !starred { Err("star failed".to_string()) } else { Ok(()) }
            })),
            ..Default::default()
        };
        if picker {
            hooks.inspector = Some(Box::new(move |p| {
                e_insp.borrow_mut().push(json!(["inspect", p]));
                if p.contains("b_beta") {
                    TailInspection::Resumable
                } else if p.contains("c_gamma") {
                    TailInspection::Error("too-large".into())
                } else {
                    TailInspection::Terminal
                }
            }));
            hooks.on_selection = Some(Box::new(move |sel| {
                let v = match sel {
                    SessionSelection::Selected { path, action } => {
                        json!({"kind": "selected", "path": path, "action": if action == ResumeAction::ContinueTail { "continue-tail" } else { "open-idle" }})
                    }
                    SessionSelection::Cancelled => json!({"kind": "cancelled"}),
                    SessionSelection::ForkHeld { path, .. } => json!({"kind": "fork", "path": path}),
                };
                e_selection.borrow_mut().push(json!(["selection", v]));
            }));
        }
        let env = SessionSelectorEnv { now_ms: Rc::new(move || now), local_date: Rc::new(utc_date) };
        let mut sel = SessionSelectorComponent::new(rows_from(&fx), env, hooks);
        let ctx = format!("session {} {} {:?}", c[0], c[1], c[2]);
        let keys = c[2].as_array().unwrap().clone();
        let rows = drive(&mut sel, &keys, &events);
        compare_rows(&mut t, &ctx, &c[3], &rows);
        t.check(|| format!("{ctx} 이벤트"), c[4].clone(), Value::Array(events.borrow().clone()));
    }
    t.finish("세션 선택기");
}

fn to_node(v: &Value) -> TreeNode {
    TreeNode { entry: v["entry"].clone(), children: v["children"].as_array().unwrap().iter().map(to_node).collect(), label: v.get("label").and_then(Value::as_str).map(str::to_string) }
}

#[test]
fn 트리_선택기가_일치한다() {
    setup();
    let fx = fixture("ui_sel_tree");
    let trees: std::collections::HashMap<String, Vec<TreeNode>> =
        fx["trees"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_array().unwrap().iter().map(to_node).collect())).collect();
    let widths = [41usize, 80];
    let mut t = Tally::default();
    for c in fx["cases"].as_array().unwrap() {
        use_variant(&c[0]);
        let events: Log = Rc::new(RefCell::new(Vec::new()));
        let (e1, e2, e3) = (events.clone(), events.clone(), events.clone());
        let hooks = TreeSelectorHooks {
            on_select: Box::new(move |id| e1.borrow_mut().push(json!(["select", id]))),
            on_cancel: Box::new(move || e2.borrow_mut().push(json!(["cancel"]))),
            on_label_change: Some(Box::new(move |id, l| e3.borrow_mut().push(json!(["label", id, l])))),
        };
        let mut sel = TreeSelectorComponent::new(&trees[s(&c[1])], c[2].as_str(), c[3].as_u64().unwrap() as usize, hooks, FilterMode::parse(s(&c[4])));
        let ctx = format!("tree {} {} leaf={} h={} {} {:?}", c[0], c[1], c[2], c[3], c[4], c[5]);
        let keys = c[5].as_array().unwrap().clone();
        let rows = drive_w(&mut sel, &keys, &events, &widths);
        compare_rows_w(&mut t, &ctx, &c[6], &rows, &widths);
        t.check(|| format!("{ctx} 이벤트"), c[7].clone(), Value::Array(events.borrow().clone()));
    }
    t.finish("트리 선택기");
}
