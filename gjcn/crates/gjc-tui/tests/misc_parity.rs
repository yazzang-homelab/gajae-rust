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
    let f = fixture("keybindings");
    let ids = list(&f["ids"]);
    let defs = tui_keybindings();
    let mut t = Tally::default();
    // 정의표
    for (i, row) in f["defaults"].as_array().unwrap().iter().enumerate() {
        t.check(|| format!("정의 {i}"), (s(&row[0]).to_string(), list(&row[1]), Some(s(&row[2]).to_string())), (defs[i].id.clone(), defs[i].default_keys.clone(), defs[i].description.clone()));
    }
    t.check(|| "정의 수".into(), ids.len(), defs.len());
    let mgr = KeybindingsManager::new(defs.clone(), Vec::new());
    for row in f["rows"].as_array().unwrap() {
        let d = s(&row[0]);
        for (i, kitty) in [false, true].into_iter().enumerate() {
            let got: Vec<String> = ids.iter().filter(|id| mgr.matches_with(d, id, kitty, false)).cloned().collect();
            t.check(|| format!("matches {d:?} kitty={kitty}"), list(&row[1 + i]), got);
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
        for (i, id) in ids.iter().enumerate() {
            t.check(|| format!("케이스 {ci} getKeys {id}"), list(&c["keys"][i]), m.get_keys(id));
        }
        let want_conf: Vec<(String, Vec<String>)> = c["conflicts"].as_array().unwrap().iter().map(|x| (s(&x[0]).to_string(), list(&x[1]))).collect();
        let got_conf: Vec<(String, Vec<String>)> = m.get_conflicts().into_iter().map(|c| (c.key, c.keybindings)).collect();
        t.check(|| format!("케이스 {ci} 충돌"), want_conf, got_conf);
        let want_res: Vec<(String, ResolvedKeys)> = c["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (s(&e[0]).to_string(), if e[1].is_string() { ResolvedKeys::One(s(&e[1]).to_string()) } else { ResolvedKeys::Many(list(&e[1])) }))
            .collect();
        t.check(|| format!("케이스 {ci} 해석된 바인딩"), want_res, m.get_resolved_bindings());
        for (di, d) in datas.iter().enumerate() {
            let got: Vec<String> = ids.iter().filter(|id| m.matches_with(d, id, false, false)).cloned().collect();
            t.check(|| format!("케이스 {ci} matches {d:?}"), list(&c["matched"][di]), got);
        }
    }
    let want_col: Vec<(String, Vec<String>)> = f["collisions"].as_array().unwrap().iter().map(|x| (s(&x[0]).to_string(), list(&x[1]))).collect();
    let got_col: Vec<(String, Vec<String>)> = detect_default_key_collisions(&defs).into_iter().map(|c| (c.key, c.keybindings)).collect();
    t.check(|| "기본 키 충돌".into(), want_col, got_col);
    t.finish("keybindings");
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
