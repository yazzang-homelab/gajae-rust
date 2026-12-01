//! utils.ts·fuzzy.ts 함수 단위 대조(원본 bun 출력과 바이트까지 비교).
mod common;
use common::{Tally, b, fixture, n, s};
use gjc_tui::fuzzy::{fuzzy_filter, fuzzy_match};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::*;

#[test]
fn 폭과_터미널_정규화() {
    let mut t = Tally::default();
    for row in fixture("width").as_array().unwrap() {
        let text = s(&row[0]);
        t.check(|| format!("width {text:?}"), n(&row[1]), visible_width(text));
        t.check(|| format!("norm {text:?}"), s(&row[2]).to_string(), normalize_terminal_output(text));
    }
    t.finish("visibleWidth+normalizeTerminalOutput");
}

#[test]
fn 줄바꿈() {
    let mut t = Tally::default();
    for row in fixture("wrap").as_array().unwrap() {
        let want: Vec<String> = row[2].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
        t.check(|| format!("wrap {:?} {}", s(&row[0]), n(&row[1])), want, wrap_text_with_ansi(s(&row[0]), n(&row[1])));
    }
    t.finish("wrapTextWithAnsi");
}

#[test]
fn 자르기() {
    let mut t = Tally::default();
    for row in fixture("truncate").as_array().unwrap() {
        let e = match n(&row[2]) { 0 => Ellipsis::Unicode, 1 => Ellipsis::Ascii, _ => Ellipsis::Omit };
        t.check(
            || format!("truncate {:?} {} {} {}", s(&row[0]), n(&row[1]), n(&row[2]), b(&row[3])),
            s(&row[4]).to_string(),
            truncate_to_width(s(&row[0]), n(&row[1]), e, b(&row[3])),
        );
    }
    t.finish("truncateToWidth");
}

#[test]
fn 열_조각과_구간_추출() {
    let mut t = Tally::default();
    for row in fixture("slice").as_array().unwrap() {
        let r = slice_with_width(s(&row[0]), n(&row[1]), n(&row[2]), b(&row[3]));
        t.check(|| format!("slice {:?} {} {} {}", s(&row[0]), n(&row[1]), n(&row[2]), b(&row[3])), (s(&row[4]).to_string(), n(&row[5])), (r.text, r.width as usize));
    }
    for row in fixture("segments").as_array().unwrap() {
        let r = extract_segments(s(&row[0]), n(&row[1]), n(&row[2]), n(&row[3]), b(&row[4]));
        t.check(
            || format!("segments {:?} {} {} {} {}", s(&row[0]), n(&row[1]), n(&row[2]), n(&row[3]), b(&row[4])),
            (s(&row[5]).to_string(), n(&row[6]), s(&row[7]).to_string(), n(&row[8])),
            (r.before, r.before_width as usize, r.after, r.after_width as usize),
        );
    }
    t.finish("sliceWithWidth+extractSegments");
}

fn utf16_to_byte(text: &str, idx: usize) -> Option<usize> {
    let mut u = 0;
    for (b, c) in text.char_indices() {
        if u == idx {
            return Some(b);
        }
        u += c.len_utf16();
        if u > idx {
            return None;
        }
    }
    (u == idx).then_some(text.len())
}

fn byte_to_utf16(text: &str, byte: usize) -> usize {
    text[..byte].encode_utf16().count()
}

#[test]
fn 단어_이동과_분류() {
    let mut t = Tally::default();
    for row in fixture("wordnav").as_array().unwrap() {
        let text = s(&row[0]);
        let Some(c) = utf16_to_byte(text, n(&row[1])) else { continue };
        t.check(|| format!("left {text:?} {c}"), n(&row[2]), byte_to_utf16(text, move_word_left(text, c)));
        t.check(|| format!("right {text:?} {c}"), n(&row[3]), byte_to_utf16(text, move_word_right(text, c)));
    }
    for row in fixture("wordkind").as_array().unwrap() {
        let ch = s(&row[0]);
        let kind = match get_word_nav_kind(ch) {
            WordNavKind::Whitespace => "whitespace",
            WordNavKind::Delimiter => "delimiter",
            WordNavKind::Cjk => "cjk",
            WordNavKind::Word => "word",
            WordNavKind::Other => "other",
        };
        t.check(|| format!("kind {ch:?}"), s(&row[1]), kind);
        t.check(|| format!("joiner {ch:?}"), b(&row[2]), is_word_nav_joiner(ch));
    }
    t.finish("wordNav");
}

#[test]
fn 퍼지() {
    let mut t = Tally::default();
    for row in fixture("fuzzy_match").as_array().unwrap() {
        let r = fuzzy_match(s(&row[0]), s(&row[1]));
        // JS 엔진은 JIT 단계에 따라 1e-15 단위로 달라지므로(`mod`/`model`이 -39.7과 -39.699999999999996 둘 다 나온다) 점수는 오차 허용으로 견준다.
        let want = row[3].as_f64().unwrap();
        t.check(|| format!("fuzzy {:?} {:?} {want} {}", s(&row[0]), s(&row[1]), r.score), b(&row[2]), r.matches);
        t.check(|| format!("fuzzy 점수 {:?} {:?}", s(&row[0]), s(&row[1])), true, (want - r.score).abs() < 1e-9);
    }
    let f = fixture("fuzzy_filter");
    let items: Vec<String> = f["items"].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
    for row in f["cases"].as_array().unwrap() {
        let want: Vec<String> = row[1].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
        t.check(|| format!("filter {:?}", s(&row[0])), want, fuzzy_filter(&items, s(&row[0]), |x| x.clone()));
    }
    t.finish("fuzzy");
}
