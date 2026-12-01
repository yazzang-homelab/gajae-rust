//! 모델 id에서 가장 알아보기 쉬운 짧은 이름을 뽑는다(원본 `status-line/model-name.ts`).
//! `anthropic/claude-sonnet-4-5-20250929` → `sonnet-4.5`, `openai/gpt-4o-2024-05-13` → `gpt-4o`.

use regex::Regex;
use std::sync::OnceLock;

use crate::js::js_trim;

pub const NO_MODEL_LABEL: &str = "no-model";

fn date_or_build_suffix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"-(?:[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{8}|[0-9]{6}|v[0-9]+(?:\.[0-9]+)*)$").unwrap())
}

/// `(\d)-(\d)` 전역 치환. 겹치는 숫자(`1-2-3`)는 자바스크립트처럼 비겹침 매치라 `1.2-3`이 된다.
fn join_split_versions(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i].is_ascii_digit() && chars[i + 1] == '-' && chars[i + 2].is_ascii_digit() {
            out.push(chars[i]);
            out.push('.');
            out.push(chars[i + 2]);
            i += 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 원본 `shortenModelId`. 빈 문자열을 돌려주는 일은 없다.
pub fn shorten_model_id(raw_id: Option<&str>) -> String {
    let raw = js_trim(raw_id.unwrap_or(""));
    if raw.is_empty() {
        return NO_MODEL_LABEL.to_string();
    }
    let after_slash = &raw[raw.rfind('/').map(|i| i + 1).unwrap_or(0)..];
    let after_provider = {
        let t = js_trim(after_slash);
        if t.is_empty() { raw } else { t }
    };
    let stripped = date_or_build_suffix().replace(after_provider, "").to_string();
    let without_date = if stripped.is_empty() { after_provider.to_string() } else { stripped };

    let mut name = without_date.clone();
    if let Some(dash) = name.find('-')
        && dash > 0
    {
        let head = name[..dash].to_lowercase();
        let rest = &name[dash + 1..];
        if !rest.is_empty() && head == "claude" {
            name = rest.to_string();
        }
    }
    let name = join_split_versions(&name);
    if name.is_empty() { if without_date.is_empty() { after_provider.to_string() } else { without_date } } else { name }
}
