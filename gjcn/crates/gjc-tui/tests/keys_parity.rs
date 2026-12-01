//! keys.ts(+네이티브 키 매처) 함수 단위 대조.
mod common;
use common::{Tally, b, fixture, n, s};
use gjc_tui::key_input::*;
use serde_json::Value;

fn opt(v: &Value) -> Option<String> {
    v.as_str().map(String::from)
}

fn list(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

#[test]
fn 키_해석_매칭_출력글자() {
    let f = fixture("keys");
    let ids = list(&f["ids"]);
    let mut t = Tally::default();
    for row in f["rows"].as_array().unwrap() {
        let d = s(&row[0]);
        for (i, kitty) in [false, true].into_iter().enumerate() {
            let want_parse = opt(&row[1 + 2 * i]);
            t.check(|| format!("parseKey {d:?} kitty={kitty}"), want_parse, gjc_tui::keys::parse_key(d, kitty));
            let want_match = list(&row[2 + 2 * i]);
            let got: Vec<String> = ids.iter().filter(|id| matches_key_with(d, id, kitty, false)).cloned().collect();
            t.check(|| format!("matchesKey {d:?} kitty={kitty}"), want_match, got);
        }
        t.check(|| format!("decodePrintableKey {d:?}"), opt(&row[5]), decode_printable_key(d));
        t.check(|| format!("extractPrintableText {d:?}"), opt(&row[6]), extract_printable_text(d));
        let pk = gjc_tui::keys::parse_kitty_sequence(d).map(|p| {
            (
                p.codepoint as i64,
                p.shifted_key.map(i64::from),
                p.base_layout_key.map(i64::from),
                p.modifier as i64,
                p.event_type.map(|e| e as i64),
            )
        });
        let want_pk = if row[7].is_null() {
            None
        } else {
            let a = row[7].as_array().unwrap();
            Some((a[0].as_i64().unwrap(), a[1].as_i64(), a[2].as_i64(), a[3].as_i64().unwrap(), a[4].as_i64()))
        };
        t.check(|| format!("parseKittySequence {d:?}"), want_pk, pk);
        t.check(|| format!("isKeyRelease(kitty) {d:?}"), b(&row[8]), is_key_release_with(d, true));
        t.check(|| format!("isKeyRepeat(kitty) {d:?}"), b(&row[9]), is_key_repeat_with(d, true));
        t.check(|| format!("isKeyRelease {d:?}"), b(&row[10]), is_key_release_with(d, false));
        t.check(|| format!("isKeyRepeat {d:?}"), b(&row[11]), is_key_repeat_with(d, false));
    }
    t.finish("keys");
}

#[test]
fn 키_id_파싱() {
    let mut t = Tally::default();
    for row in fixture("key_ids").as_array().unwrap() {
        let input = s(&row[0]);
        let got = parse_key_id(input).map(|p| {
            (p.key_id, p.modifiers.iter().map(|m| format!("{m:?}").to_lowercase()).collect::<Vec<_>>(), p.base_key)
        });
        let want = if row[1].is_null() {
            None
        } else {
            let a = row[1].as_array().unwrap();
            Some((s(&a[0]).to_string(), list(&a[1]), s(&a[2]).to_string()))
        };
        t.check(|| format!("parseKeyId {input:?}"), want, got);
        t.check(|| format!("isKeyId {input:?}"), b(&row[2]), is_key_id(input));
    }
    let _ = n;
    t.finish("parseKeyId");
}

#[test]
fn 원시_백스페이스_창_터미널_보정() {
    assert!(matches_key_with("\x08", "ctrl+backspace", false, true));
    assert!(!matches_key_with("\x08", "backspace", false, true));
    assert!(matches_key_with("\x08", "backspace", false, false));
    assert!(!matches_key_with("\x08", "ctrl+backspace", false, false));
    assert!(matches_key_with("\x7f", "backspace", false, true));
}
