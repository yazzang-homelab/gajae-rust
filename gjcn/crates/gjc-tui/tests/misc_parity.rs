//! keybindings.ts · bracketed-paste.ts · kill-ring.ts 대조.
mod common;
use common::{Tally, b, fixture, n, s};
use gjc_tui::bracketed_paste::{BRACKETED_PASTE_FRAME_MAX_BYTES, BracketedPasteHandler, PasteResult};
use gjc_tui::keybindings::*;
use gjc_tui::kill_ring::KillRing;
use serde_json::Value;

fn list(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

#[test]
fn 키_바인딩() {
    const REMOVED_ID: &str = "tui.input.copy";
    let f = fixture("keybindings");
    let raw_ids = list(&f["ids"]);
    let ids: Vec<String> = raw_ids.iter().filter(|id| id.as_str() != REMOVED_ID).cloned().collect();
    let defs = tui_keybindings();
    let mut t = Tally::default();
    // 정의표 (26d626509c: undispatched tui.input.copy removed; filter idempotently for v0.20.0 fixtures)
    let want_defaults: Vec<&Value> = f["defaults"].as_array().unwrap().iter().filter(|row| s(&row[0]) != REMOVED_ID).collect();
    t.check(|| "정의 수".into(), ids.len(), defs.len());
    for (i, row) in want_defaults.iter().enumerate() {
        t.check(|| format!("정의 {i}"), (s(&row[0]).to_string(), list(&row[1]), Some(s(&row[2]).to_string())), (defs[i].id.clone(), defs[i].default_keys.clone(), defs[i].description.clone()));
    }
    let mgr = KeybindingsManager::new(defs.clone(), Vec::new());
    for row in f["rows"].as_array().unwrap() {
        let d = s(&row[0]);
        for (i, kitty) in [false, true].into_iter().enumerate() {
            let want: Vec<String> = list(&row[1 + i]).into_iter().filter(|id| id != REMOVED_ID).collect();
            let got: Vec<String> = ids.iter().filter(|id| mgr.matches_with(d, id, kitty, false)).cloned().collect();
            t.check(|| format!("matches {d:?} kitty={kitty}"), want, got);
        }
    }
    let datas = list(&f["datas"]);
    for (ci, c) in f["mgrCases"].as_array().unwrap().iter().enumerate() {
        let user: UserBindings = c["user"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let v = &e[1];
                let keys = if v.is_null() { None } else if v.is_string() { Some(vec![s(v).to_string()]) } else { Some(list(v)) };
                (s(&e[0]).to_string(), keys)
            })
            .collect();
        let m = KeybindingsManager::new(defs.clone(), user);
        for (i, id) in raw_ids.iter().enumerate() {
            if id == REMOVED_ID {
                continue;
            }
            t.check(|| format!("케이스 {ci} getKeys {id}"), list(&c["keys"][i]), m.get_keys(id));
        }
        let want_conf: Vec<(String, Vec<String>)> = c["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| {
                let kbs: Vec<String> = list(&x[1]).into_iter().filter(|id| id != REMOVED_ID).collect();
                (kbs.len() > 1).then(|| (s(&x[0]).to_string(), kbs))
            })
            .collect();
        let got_conf: Vec<(String, Vec<String>)> = m.get_conflicts().into_iter().map(|c| (c.key, c.keybindings)).collect();
        t.check(|| format!("케이스 {ci} 충돌"), want_conf, got_conf);
        let want_res: Vec<(String, ResolvedKeys)> = c["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| s(&e[0]) != REMOVED_ID)
            .map(|e| (s(&e[0]).to_string(), if e[1].is_string() { ResolvedKeys::One(s(&e[1]).to_string()) } else { ResolvedKeys::Many(list(&e[1])) }))
            .collect();
        t.check(|| format!("케이스 {ci} 해석된 바인딩"), want_res, m.get_resolved_bindings());
        for (di, d) in datas.iter().enumerate() {
            let want: Vec<String> = list(&c["matched"][di]).into_iter().filter(|id| id != REMOVED_ID).collect();
            let got: Vec<String> = ids.iter().filter(|id| m.matches_with(d, id, false, false)).cloned().collect();
            t.check(|| format!("케이스 {ci} matches {d:?}"), want, got);
        }
    }
    let want_col: Vec<(String, Vec<String>)> = f["collisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| {
            let kbs: Vec<String> = list(&x[1]).into_iter().filter(|id| id != REMOVED_ID).collect();
            (kbs.len() > 1).then(|| (s(&x[0]).to_string(), kbs))
        })
        .collect();
    let got_col: Vec<(String, Vec<String>)> = detect_default_key_collisions(&defs).into_iter().map(|c| (c.key, c.keybindings)).collect();
    t.check(|| "기본 키 충돌".into(), want_col, got_col);
    t.finish("keybindings");
}

#[test]
fn tui_input_copy_removed_and_fast_path_matches_all_input_classes() {
    let defs = tui_keybindings();
    assert!(!defs.iter().any(|d| d.id == "tui.input.copy"));

    let mut custom_defs = defs.clone();
    custom_defs.push(KeybindingDefinition {
        id: "test.shifted.underscore".into(),
        default_keys: vec!["_".into()],
        description: Some("Shifted symbol".into()),
    });
    custom_defs.push(KeybindingDefinition {
        id: "test.paste".into(),
        default_keys: vec!["ctrl+v".into()],
        description: None,
    });
    custom_defs.push(KeybindingDefinition {
        id: "test.alt.esc".into(),
        default_keys: vec!["alt+escape".into()],
        description: None,
    });
    let mgr = KeybindingsManager::new(custom_defs, Vec::new());

    // Shifted symbol fast path (binding `_` matches Kitty CSI-u `shift+_` = `\x1b[95;2u` and raw `_`).
    assert!(mgr.matches_with("_", "test.shifted.underscore", false, false));
    assert!(mgr.matches_with("\x1b[95;2u", "test.shifted.underscore", true, false));
    // Windows Terminal Ctrl+Backspace vs standard Backspace.
    assert!(mgr.matches_with("\x08", "tui.editor.deleteWordBackward", false, true));
    assert!(!mgr.matches_with("\x08", "tui.editor.deleteCharBackward", false, true));
    assert!(mgr.matches_with("\x08", "tui.editor.deleteCharBackward", false, false));
    // Korean Dubeolsik CSI-u without kitty active.
    assert!(mgr.matches_with("\x1b[12621;5u", "test.paste", false, false));
    // Double-ESC fallback path.
    assert!(mgr.matches_with("\x1b\x1b", "test.alt.esc", false, false));
    // Removed binding never matches.
    assert!(!mgr.matches_with("\x03", "tui.input.copy", false, false));
}

fn fmt(v: &Value) -> Option<String> {
    v.as_str().map(String::from)
}

fn big(text: &str) -> String {
    if text.len() > 100 { format!("LEN{}", text.encode_utf16().count()) } else { text.to_string() }
}

#[test]
fn 붙여넣기_괄호() {
    let mut t = Tally::default();
    for (si, sc) in fixture("paste").as_array().unwrap().iter().enumerate() {
        let mut h = BracketedPasteHandler::new();
        let mut now = 1000u64;
        for (i, st) in sc.as_array().unwrap().iter().enumerate() {
            now += n(&st[1]) as u64;
            let r = h.process(s(&st[0]), now);
            let (handled, leading, content, remaining) = match r {
                PasteResult::NotHandled => (false, None, None, None),
                PasteResult::Handled { leading, paste_content, remaining } => (true, Some(leading), paste_content, Some(remaining)),
            };
            let want = (b(&st[2]), fmt(&st[3]), fmt(&st[4]), fmt(&st[5]), b(&st[6]));
            t.check(|| format!("시나리오 {si} 단계 {i} {:?}", st), want, (handled, leading, content, remaining, h.has_pending_frame()));
        }
    }
    // 1MiB 한도
    let mut h = BracketedPasteHandler::new();
    let huge = "x".repeat(BRACKETED_PASTE_FRAME_MAX_BYTES);
    for (i, st) in fixture("paste_big").as_array().unwrap().iter().enumerate() {
        let input = match s(&st[0]) { x if x.starts_with("LEN") => huge.clone(), x => x.to_string() };
        let r = h.process(&input, 5);
        let (handled, leading, content, remaining) = match r {
            PasteResult::NotHandled => (false, None, None, None),
            PasteResult::Handled { leading, paste_content, remaining } => (true, Some(big(&leading)), paste_content.map(|c| big(&c)), Some(remaining)),
        };
        let want = (b(&st[1]), fmt(&st[2]), fmt(&st[3]), fmt(&st[4]), b(&st[5]));
        t.check(|| format!("큰 프레임 {i}"), want, (handled, leading, content, remaining, h.has_pending_frame()));
    }
    t.finish("BracketedPasteHandler");
}

#[test]
fn 킬_링() {
    let mut t = Tally::default();
    for (si, sc) in fixture("killring").as_array().unwrap().iter().enumerate() {
        let mut ring = KillRing::new();
        for (i, op) in sc.as_array().unwrap().iter().enumerate() {
            match s(&op[0]) {
                "push" => {
                    ring.push(s(&op[1]), b(&op[2]), b(&op[3]));
                    t.check(|| format!("{si}/{i} push"), (fmt(&op[4]), n(&op[5])), (ring.peek().map(String::from), ring.len()));
                }
                "rotate" => {
                    ring.rotate();
                    t.check(|| format!("{si}/{i} rotate"), (fmt(&op[1]), n(&op[2])), (ring.peek().map(String::from), ring.len()));
                }
                "peek" => t.check(|| format!("{si}/{i} peek"), (fmt(&op[1]), n(&op[2])), (ring.peek().map(String::from), ring.len())),
                _ => {
                    ring.clear();
                    t.check(|| format!("{si}/{i} clear"), (fmt(&op[1]), n(&op[2])), (ring.peek().map(String::from), ring.len()));
                }
            }
        }
    }
    t.finish("KillRing");
}
