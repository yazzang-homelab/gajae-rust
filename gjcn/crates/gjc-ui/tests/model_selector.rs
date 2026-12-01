//! 모델 선택기 동작 시험: 탭·검색·역할 메뉴·추론 수준 메뉴·임시 전용 선택이 원본 `model-selector.ts`의 흐름대로 선택 결과를 낸다.
//! 화면 모양은 원본 실행 파일과 tmux로 견준다(`parity/tui_selector_probe.py --flow model|model2`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::Component;
use gjc_ui::components::model_selector::{ModelItem, ModelSelection, ModelSelector, ModelSelectorData, RoleAssign, ROLES};
use gjc_ui::theme_state as st;

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

fn item(provider: &str, id: &str, reasoning: bool) -> ModelItem {
    ModelItem {
        provider: provider.into(),
        id: id.into(),
        model_id: id.into(),
        name: format!("{id} name"),
        selector: format!("{provider}/{id}"),
        reasoning_control: reasoning,
        levels: if reasoning { ["off", "minimal", "low"].map(String::from).to_vec() } else { vec!["off".to_string()] },
        ..Default::default()
    }
}

fn data(items: Vec<ModelItem>, default: Option<(&str, &str)>) -> ModelSelectorData {
    let mut providers: Vec<String> = items.iter().map(|i| i.provider.clone()).collect();
    providers.dedup();
    let mut roles: Vec<Option<RoleAssign>> = vec![None; ROLES.len()];
    roles[0] = default.map(|(p, m)| RoleAssign { provider: p.into(), model_id: m.into(), level: "inherit".into() });
    ModelSelectorData {
        items,
        canonical: Vec::new(),
        providers,
        roles,
        role_bindings: vec!["unset".into(); ROLES.len()],
        mru: Vec::new(),
        top_hint: "hint".into(),
        onboarding_hint: "onboard".into(),
        error: None,
        empty_state: Default::default(),
        current: None,
        locale_compare: |a, b| a.cmp(b),
        thinking_meta: Rc::new(|_, level| (level.to_string(), format!("{level} desc"))),
    }
}

type Picked = Rc<RefCell<Vec<ModelSelection>>>;

fn open(items: Vec<ModelItem>, default: Option<(&str, &str)>, temporary: bool) -> (ModelSelector, Picked, Rc<RefCell<u32>>) {
    setup();
    let picked: Picked = Rc::default();
    let cancels = Rc::new(RefCell::new(0));
    let (p, c) = (picked.clone(), cancels.clone());
    let sel = ModelSelector::new(data(items, default), temporary, None, Box::new(move |s| p.borrow_mut().push(s)), Box::new(move || *c.borrow_mut() += 1));
    (sel, picked, cancels)
}

fn plain(sel: &mut ModelSelector) -> String {
    let text = sel.render(100).join("\n");
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn keys(sel: &mut ModelSelector, ks: &[&str]) {
    for k in ks {
        sel.handle_input(k);
    }
}

#[test]
fn 기본_역할_모델이_맨_앞에_오고_배지가_붙는다() {
    let (mut sel, _, _) = open(vec![item("a", "alpha", false), item("a", "beta", false), item("b", "gamma", false)], Some(("b", "gamma")), false);
    let text = plain(&mut sel);
    let rows: Vec<&str> = text.lines().filter(|l| l.contains('/')).collect();
    assert!(rows[0].contains("b/gamma") && rows[0].contains("DEFAULT"), "{rows:?}");
}

#[test]
fn 공급자_탭에서_검색하면_전체_탭으로_옮겨_다른_공급자도_찾는다() {
    let (mut sel, _, _) = open(vec![item("a", "alpha", false), item("b", "gamma", false)], None, false);
    // ALL → CANONICAL → a 탭.
    keys(&mut sel, &["\t", "\t"]);
    assert!(!plain(&mut sel).contains("b/gamma"));
    keys(&mut sel, &["g", "a", "m"]);
    assert!(plain(&mut sel).contains("b/gamma"), "{}", plain(&mut sel));
}

#[test]
fn 임시_전용은_메뉴_없이_바로_선택한다() {
    let (mut sel, picked, _) = open(vec![item("a", "alpha", false)], None, true);
    keys(&mut sel, &["\r"]);
    let got = picked.borrow();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].role, got[0].selector.as_str()), (None, "a/alpha"));
}

#[test]
fn 역할_메뉴에서_추론_모델은_수준_메뉴를_거쳐_선택한다() {
    let (mut sel, picked, _) = open(vec![item("a", "alpha", true)], None, false);
    keys(&mut sel, &["\r"]);
    assert!(plain(&mut sel).contains("Action for: alpha"));
    keys(&mut sel, &["\r"]);
    assert!(plain(&mut sel).contains("Reasoning for Default: off"), "{}", plain(&mut sel));
    keys(&mut sel, &["\x1b[B", "\r"]);
    let got = picked.borrow();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].role, got[0].thinking_level.as_deref(), got[0].selector.as_str()), (Some("default"), Some("minimal"), "a/alpha"));
}

#[test]
fn 수준_메뉴에서_취소하면_역할_메뉴의_같은_줄로_돌아간다() {
    let (mut sel, picked, _) = open(vec![item("a", "alpha", true)], None, false);
    keys(&mut sel, &["\r", "\x1b[B", "\x1b[B", "\r"]);
    assert!(plain(&mut sel).contains("Reasoning for Architect"));
    keys(&mut sel, &["\x1b"]);
    let text = plain(&mut sel);
    assert!(text.contains("❯ Set as ARCHITECT") || text.contains("> Set as ARCHITECT") || text.contains("Set as ARCHITECT"), "{text}");
    assert!(picked.borrow().is_empty());
}

#[test]
fn 수준을_묻지_않는_모델의_역할_에이전트_선택은_수준_접미_없이_선택자를_낸다() {
    let (mut sel, picked, _) = open(vec![item("a", "alpha", false)], None, false);
    // 두 번째 역할(Executor): 추론 제어가 없으면 수준을 묻지 않고 곧바로 선택된다.
    keys(&mut sel, &["\r", "\x1b[B", "\r"]);
    let got = picked.borrow();
    assert_eq!((got[0].role, got[0].selector.as_str(), got[0].thinking_level.as_deref()), (Some("executor"), "a/alpha", Some("inherit")));
}

#[test]
fn 모든_대상_선택은_역할_전체를_낸다() {
    let (mut sel, picked, _) = open(vec![item("a", "alpha", true)], None, false);
    // 메뉴 8줄 중 마지막("Set for all targets")으로 위로 한 칸 감아 가서 고른다.
    keys(&mut sel, &["\r", "\x1b[A", "\r", "\x1b[B", "\x1b[B", "\r"]);
    let got = picked.borrow();
    assert_eq!(got.len(), 1);
    let roles = got[0].roles.clone().unwrap();
    assert_eq!(roles.len(), ROLES.len());
    assert_eq!((got[0].role, got[0].thinking_level.as_deref(), got[0].selector.as_str()), (Some("default"), Some("low"), "a/alpha:low"));
}

#[test]
fn 취소_키는_닫기_콜백을_부른다() {
    let (mut sel, _, cancels) = open(vec![item("a", "alpha", false)], None, false);
    keys(&mut sel, &["\x1b"]);
    assert_eq!(*cancels.borrow(), 1);
}

#[test]
fn 일치가_없으면_안내_글을_보인다() {
    let (mut sel, _, _) = open(vec![item("a", "alpha", false)], None, false);
    keys(&mut sel, &["z", "z", "z"]);
    assert!(plain(&mut sel).contains("No matching models. onboard"));
}
