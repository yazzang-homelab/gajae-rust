//! 문법 강조 대조: 원본 네이티브 `highlightCode`·`supportsLanguage`·`getSupportedLanguages` 결과와 바이트 단위로 견준다.
//! 기대값은 `parity/tui/gen_highlight.ts`가 원본 애드온으로 만든다.
mod common;
use common::{Tally, fixture, s};
use gjc_tui::highlight::{HighlightColors, get_supported_languages, highlight_code, supports_language};
use serde_json::Value;

fn palette(name: &str) -> HighlightColors {
    let full = HighlightColors {
        comment: "\x1b[38;2;106;115;125m".into(),
        keyword: "\x1b[38;2;255;123;114m".into(),
        function: "\x1b[38;2;210;168;255m".into(),
        variable: "\x1b[38;2;255;166;87m".into(),
        string: "\x1b[38;2;165;214;255m".into(),
        number: "\x1b[38;2;121;192;255m".into(),
        r#type: "\x1b[38;2;126;231;135m".into(),
        operator: "\x1b[38;2;255;123;114m".into(),
        punctuation: "\x1b[38;2;201;209;217m".into(),
        inserted: Some("\x1b[38;2;63;185;80m".into()),
        deleted: Some("\x1b[38;2;248;81;73m".into()),
    };
    if name == "full" {
        full
    } else {
        HighlightColors { comment: String::new(), variable: String::new(), inserted: None, deleted: None, ..full }
    }
}

/// 원본 `theme.highlightCode`와 같은 언어 검증: 지원하지 않는 이름은 일반 텍스트(`None`).
fn valid_lang(lang: Option<&str>) -> Option<String> {
    lang.filter(|l| !l.is_empty() && supports_language((*l).to_string())).map(str::to_string)
}

#[test]
fn highlight_cases_match_native() {
    let mut t = Tally::default();
    for (i, c) in fixture("highlight_cases").as_array().unwrap().iter().enumerate() {
        let lang = c["lang"].as_str();
        let code = s(&c["code"]);
        let got = highlight_code(code.to_string(), valid_lang(lang), &palette(s(&c["palette"])));
        t.check(|| format!("#{i} lang={lang:?} palette={}", s(&c["palette"])), s(&c["want"]).to_string(), got);
    }
    t.finish("highlight_cases");
}

/// 스트리밍: 같은 스레드에서 코드를 늘려 가며 부르면 체크포인트 캐시를 탄다. 원본의 같은 순서 결과와 같아야 한다.
#[test]
fn highlight_stream_matches_native() {
    let mut t = Tally::default();
    for c in fixture("highlight_stream").as_array().unwrap() {
        let lang = s(&c["lang"]);
        let code = s(&c["code"]);
        let p = palette(s(&c["palette"]));
        for step in c["steps"].as_array().unwrap() {
            // 픽스처의 `end`는 JS 문자열 인덱스(UTF-16 단위)다.
            let end = step["end"].as_u64().unwrap() as usize;
            let mut units = 0;
            let byte_end = code.char_indices().map(|(i, c)| (i, c.len_utf16())).find_map(|(i, w)| if units >= end { Some(i) } else { units += w; None }).unwrap_or(code.len());
            let got = highlight_code(code[..byte_end].to_string(), valid_lang(Some(lang)), &p);
            t.check(|| format!("{lang} 끝 {end}"), s(&step["want"]).to_string(), got);
        }
    }
    t.finish("highlight_stream");
}

#[test]
fn highlight_support_matches_native() {
    let f = fixture("highlight_support");
    let mut t = Tally::default();
    for e in f["names"].as_array().unwrap() {
        let name = s(&e[0]);
        t.check(|| format!("supports {name:?}"), e[1].as_bool().unwrap(), supports_language(name.to_string()));
    }
    let want: Vec<String> = f["languages"].as_array().unwrap().iter().map(|v: &Value| s(v).to_string()).collect();
    t.check(|| "문법 목록".to_string(), want, get_supported_languages());
    t.finish("highlight_support");
}
