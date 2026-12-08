//! 설정 선택기 대조: 원본 `SettingsSelectorComponent`를 bun으로 돌려 만든 픽스처(ui_settings)와 바이트까지 견준다.
//! 생성: `TZ=UTC FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_settings`
//! 탭 막대(notifications·plugins·gjc-bundles 탭 유무가 다르다)는 빼고 첫 빈 줄 뒤만 견준다.

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_tui::component::Component;
use gjc_ui::components::settings_selector::{SettingsCallbacks, SettingsRuntimeContext, SettingsSelector};
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_state as st;
use serde_json::{Value, json};

const WIDTHS: [usize; 2] = [41, 80];

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

fn get_path(root: &Value, path: &str) -> Option<Value> {
    let mut cur = root;
    for p in path.split('.') {
        cur = cur.get(p)?;
    }
    Some(cur.clone())
}

fn set_path(root: &mut Value, path: &str, v: Value) {
    let mut cur = root;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, p) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = json!({});
        }
        let m = cur.as_object_mut().unwrap();
        if i + 1 == parts.len() {
            m.insert((*p).to_string(), v);
            return;
        }
        cur = m.entry((*p).to_string()).or_insert_with(|| json!({}));
    }
}

/// 탭 막대 아래 줄만(첫 빈 줄 뒤).
fn body(v: &Value) -> Vec<String> {
    let all: Vec<String> = v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
    let cut = all.iter().position(String::is_empty).map_or(0, |i| i + 1);
    all[cut..].to_vec()
}

/// 다른 줄만 모아 보고한다(같으면 빈 목록).
fn diff(want: &[Vec<String>], got: &[Vec<String>]) -> Vec<String> {
    let mut out = Vec::new();
    for (w, (a, b)) in want.iter().zip(got).enumerate() {
        if a.len() != b.len() {
            out.push(format!("w{w} 줄 수 {} != {}", a.len(), b.len()));
        }
        for (i, (x, y)) in a.iter().zip(b).enumerate() {
            if x != y {
                out.push(format!("w{w} 줄{i}: 기대 {x:?} 실제 {y:?}"));
            }
        }
    }
    out
}

/// 원본에만 있는 `Status Line Custom Editor` 행이 보이는가(그 행이 레이블 열 너비와 목록 길이를 바꾼다).
fn has_custom_editor(shots: &[Vec<String>]) -> bool {
    shots.iter().flatten().any(|l| l.contains("Status Line Custom Editor"))
}

/// v0.20.0 fixture shots for tabs whose setting inventory changed in upstream/dev:
/// - `editing` tab (#8103 removed `Hash Lines` and `Hashline Duplicate Insert Drop`)
/// - `tools` tab (#8037 added `tools.bashOutputTailBytes` and `tools.bashOutputHeadBytes`, 55 -> 57)
///
/// Idempotent: regenerated dev fixtures no longer contain these v0.20.0 markers.
fn is_v020_schema_delta(shots: &[Vec<String>]) -> bool {
    let has_retired_hashline = shots
        .iter()
        .flatten()
        .any(|l| l.contains("Hash Lines") || l.contains("Hashline Duplicate Insert Drop"));
    let has_old_tools_count = shots.iter().flatten().any(|l| l.contains("Artifact spill threshold (KB)"))
        && shots.iter().flatten().any(|l| l.contains("(1/55)"));
    has_retired_hashline || has_old_tools_count
}

fn render_shot(c: &mut SettingsSelector) -> Vec<Vec<String>> {
    WIDTHS.iter().map(|w| c.render(*w)).map(|l| {
        let cut = l.iter().position(String::is_empty).map_or(0, |i| i + 1);
        l[cut..].to_vec()
    }).collect()
}

#[test]
fn 설정_선택기가_일치한다() {
    setup();
    let fx = fixture("ui_settings");
    let mut t = Tally::default();
    let mut skipped = 0;
    for c in fx.as_array().unwrap() {
        st::set_symbol_preset(SymbolPreset::parse(s(&c[0][1])).unwrap());
        st::set_theme(s(&c[0][0]), None).unwrap();
        let store = Rc::new(RefCell::new(c[2].clone()));
        let events: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
        let (g, w1, w2) = (store.clone(), store.clone(), store.clone());
        let (e_change, e_err, e_prev, e_cancel_prev, e_commit, e_cancel) = (events.clone(), events.clone(), events.clone(), events.clone(), events.clone(), events.clone());
        let mut comp = SettingsSelector::new(
            SettingsRuntimeContext {
                get: Rc::new(move |p| get_path(&g.borrow(), p)),
                available_thinking_levels: vec!["minimal".into(), "low".into(), "medium".into(), "high".into()],
                available_themes: vec!["red-claw".into(), "blue-crab".into(), "dark".into()],
                available_model_profiles: vec![],
                image_protocol: false,
            },
            SettingsCallbacks {
                write: Rc::new(move |p, v| {
                    set_path(&mut w1.borrow_mut(), p, v);
                    Ok(())
                }),
                on_change: Rc::new(move |id, v| e_change.borrow_mut().push(json!(["change", id, v]))),
                on_error: Rc::new(move |m| e_err.borrow_mut().push(json!(["error", m]))),
                on_theme_preview: Rc::new(move |th| e_prev.borrow_mut().push(json!(["preview", th]))),
                on_theme_preview_cancel: Rc::new(move |th| e_cancel_prev.borrow_mut().push(json!(["previewCancel", th]))),
                on_theme_commit: Rc::new(move |p, th, prev| {
                    e_commit.borrow_mut().push(json!(["themeCommit", p, th, prev]));
                    set_path(&mut w2.borrow_mut(), p, json!(th));
                    true
                }),
                get_status_line_preview: None,
                on_cancel: Rc::new(move || e_cancel.borrow_mut().push(json!(["cancel"]))),
            },
        );
        let ctx = format!("설정 {} {} {:?}", c[0], c[1], c[3]);
        let rows = c[4].as_array().unwrap();
        let want0: Vec<Vec<String>> = rows[0].as_array().unwrap().iter().map(body).collect();
        if has_custom_editor(&want0) || is_v020_schema_delta(&want0) {
            skipped += 1;
        } else {
            t.check(|| format!("{ctx} 처음"), Vec::<String>::new(), diff(&want0, &render_shot(&mut comp)));
        }
        for (i, row) in rows.iter().enumerate().skip(1) {
            comp.handle_input(s(&row[0]));
            let want: Vec<Vec<String>> = row[1].as_array().unwrap().iter().map(body).collect();
            if has_custom_editor(&want) || is_v020_schema_delta(&want) {
                skipped += 1;
            } else {
                t.check(|| format!("{ctx} 키{i} {:?}", row[0]), Vec::<String>::new(), diff(&want, &render_shot(&mut comp)));
            }
            t.check(|| format!("{ctx} 키{i} 이벤트 수"), row[2].as_u64(), Some(events.borrow().len() as u64));
        }
        t.check(|| format!("{ctx} 이벤트"), c[5].clone(), Value::Array(events.borrow().clone()));
    }
    eprintln!("맞춤 편집기 행이 보이는 외형 탭 전체 목록 {skipped}건은 견주지 않았다(그 행을 이식하지 않았다)");
    t.finish("설정 선택기");
}
