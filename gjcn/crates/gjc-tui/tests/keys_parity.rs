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

fn is_korean_csi_u(d: &str) -> bool {
    let Some(body) = d.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('u')) else { return false };
    let digits: String = body.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().is_ok_and(|cp| (0x3131..=0x3163).contains(&cp))
}

#[test]
fn 키_해석_매칭_출력글자() {
    let f = fixture("keys");
    let ids = list(&f["ids"]);
    let mut t = Tally::default();
    for row in f["rows"].as_array().unwrap() {
        let d = s(&row[0]);
        let kitty_true_matches = list(&row[4]);
        for (i, kitty) in [false, true].into_iter().enumerate() {
            let want_parse = opt(&row[1 + 2 * i]);
            t.check(|| format!("parseKey {d:?} kitty={kitty}"), want_parse, gjc_tui::keys::parse_key(d, kitty));
            let mut want_match = list(&row[2 + 2 * i]);
            // d0635bedbc: Korean Dubeolsik CSI-u matches even without kitty protocol negotiated
            // (idempotent: regenerated dev fixtures already populate row[2]).
            if !kitty && is_korean_csi_u(d) && want_match.is_empty() && !kitty_true_matches.is_empty() {
                want_match = kitty_true_matches.clone();
            }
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

#[test]
fn korean_csi_u_matches_without_kitty_protocol() {
    // d0635bedbc: iTerm2 CSI-u with 2-Set Korean layout sends Hangul jamo without Kitty flags pushed.
    assert!(matches_key_with("\x1b[12621;5u", "ctrl+v", false, false));
    assert!(!matches_key_with("\x1b[12621;5u", "ctrl+b", false, false));
    assert!(!matches_key_with("\x1b[12621;5:3u", "ctrl+v", false, false));
    assert!(!matches_key_with("\x1b[12621u", "v", false, false));
    assert!(!matches_key_with("\x1b[12626;2u", "shift+o", false, false));
}

#[test]
fn bare_line_feed_detection() {
    // #7812: bare LF is newline in text entry, distinct from CR and modified CSI-u.
    assert!(is_bare_line_feed("\n"));
    assert!(gjc_tui::is_bare_line_feed("\n"));
    assert!(!is_bare_line_feed("\r"));
    assert!(!is_bare_line_feed("\r\n"));
    assert!(!is_bare_line_feed("\x1b[13;2u"));
    assert!(!is_bare_line_feed(""));
    assert!(!is_bare_line_feed("\n\n"));
}

#[test]
fn fast_path_canonicalization_and_match_candidates() {
    // #8241: canonicalize_key_id and resolve_key_match_candidates_with parity.
    assert_eq!(canonicalize_key_id("return").as_deref(), Some("enter"));
    assert_eq!(canonicalize_key_id("esc").as_deref(), Some("escape"));
    assert_eq!(canonicalize_key_id("ctrl+option+shift+a").as_deref(), Some("alt+shift+ctrl+a"));
    assert_eq!(canonicalize_key_id("ctrl+plus").as_deref(), Some("ctrl++"));
    assert_eq!(canonicalize_key_id("ctrl++").as_deref(), Some("ctrl++"));
    assert_eq!(canonicalize_key_id("plus").as_deref(), Some("+"));
    assert_eq!(canonicalize_key_id("pageup").as_deref(), Some("pageUp"));
    assert_eq!(canonicalize_key_id("ctrl+ctrl+a"), None);

    let upper = resolve_key_match_candidates_with("A", false, false);
    assert_eq!(upper.primary.as_deref(), Some("shift+a"));
    assert!(!upper.use_fallback);

    let nul = resolve_key_match_candidates_with("\x00", false, false);
    assert_eq!(nul.primary.as_deref(), Some("ctrl+space"));
    assert_eq!(nul.secondary.as_deref(), Some("ctrl+@"));

    let us = resolve_key_match_candidates_with("\x1f", false, false);
    assert_eq!(us.primary.as_deref(), Some("ctrl+_"));
    assert_eq!(us.secondary.as_deref(), Some("ctrl+-"));

    let wt_bs = resolve_key_match_candidates_with("\x08", false, true);
    assert_eq!(wt_bs.primary.as_deref(), Some("ctrl+backspace"));
    let non_wt_bs = resolve_key_match_candidates_with("\x08", false, false);
    assert_eq!(non_wt_bs.primary.as_deref(), Some("backspace"));

    let esc_us = resolve_key_match_candidates_with("\x1b\x1f", false, false);
    assert_eq!(esc_us.primary.as_deref(), Some("ctrl+alt+_"));
    assert_eq!(esc_us.secondary.as_deref(), Some("ctrl+alt+-"));

    // Edge cases must request fallback to native matcher.
    assert!(resolve_key_match_candidates_with("\x1b\x1b", false, false).use_fallback);
    assert!(resolve_key_match_candidates_with("\x1b[97;1;97u", true, false).use_fallback);
    assert!(resolve_key_match_candidates_with("\x1b[49:50:51;2u", true, false).use_fallback);

    // Korean CSI-u fast path works with kitty=false.
    let kr = resolve_key_match_candidates_with("\x1b[12621;5u", false, false);
    assert_eq!(kr.primary.as_deref(), Some("ctrl+v"));
    assert!(!kr.use_fallback);
}
