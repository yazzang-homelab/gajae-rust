//! read의 `rule://<이름>` 가지. 원본 `internal-urls/rule-protocol.ts`(해석)와 `read.ts`의 `#handleInternalUrl`(결과 만들기).
//!
//! 활성 규칙(`rulebook` + `alwaysApply`; TTSR 규칙과 설명 없는 규칙은 빠진다)의 본문을 앞머리를 뗀 채 읽는다.

use gjc_core::{ToolError, ToolResult};
use serde_json::{Map, Value, json};

use super::read_mem::{MemOpts, Source, build_multi, build_text};
use super::{DisplayMode, ParsedSel, parse_sel};
use crate::path::split_path_and_sel;
use crate::truncate::Direction;

const SCHEME: &str = "rule://";

/// 주소가 `rule://`로 시작하는가(스킴은 대소문자 무시).
pub(super) fn is_rule_url(path: &str) -> bool {
    path.as_bytes().get(..SCHEME.len()).is_some_and(|head| head.eq_ignore_ascii_case(SCHEME.as_bytes()))
}

/// 원본 `splitInternalUrlSel`의 `rule` 가지: 권한 부분만 있는 주소(`rule://이름:50-80`)에서 선택자를 뗀다.
/// 권한 뒤에 경로·질의·조각이 있거나 콜론이 맨 앞이면 주소 전체를 그대로 둔다.
fn split_rule_sel(raw: &str) -> (&str, &str) {
    let rest = &raw[SCHEME.len()..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(end);
    match authority.find(':') {
        Some(colon) if colon > 0 && suffix.is_empty() => {
            let (path, sel) = split_path_and_sel(authority);
            if sel.is_empty() { (raw, "") } else { (&raw[..SCHEME.len() + path.len()], sel) }
        }
        _ => (raw, ""),
    }
}

/// `rule://` 읽기. 규칙이 없으면 `Unknown rule: …\nAvailable: …` 오류.
pub(super) fn read_rule(url_arg: &str, explicit_direction: Option<Direction>, display: DisplayMode) -> Result<ToolResult, ToolError> {
    let (url, sel) = split_rule_sel(url_arg);
    let parsed = parse_sel(sel)?;
    if !sel.is_empty() && parsed == ParsedSel::None {
        return Err(ToolError::new(format!("Invalid internal URL selector \"{sel}\".")));
    }
    let (content, source_path) = crate::rules::resolve_rule_url(url).map_err(ToolError::new)?;
    let mut details = Map::new();
    details.insert("resolvedPath".into(), Value::String(source_path));
    details.insert("contentType".into(), json!("text/markdown"));
    // 원본 `resolveEffectiveDirection(truncationParam, "converted")`: 명시하지 않으면 머리.
    let direction = explicit_direction.unwrap_or(Direction::Head);
    let mut opts = MemOpts::new("resource");
    opts.details = details;
    opts.source = Source::Internal(url.to_string());
    opts.immutable = true;
    opts.raw = parsed.is_raw();
    opts.direction = direction;
    if let ParsedSel::Lines { ranges, .. } = &parsed
        && ranges.len() > 1
    {
        return Ok(build_multi(&content, ranges, opts, display));
    }
    let (offset, limit) = parsed.offset_limit();
    if parsed == ParsedSel::None {
        opts.body_footer_path = Some(url);
    }
    Ok(build_text(&content, offset, limit, opts, display))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 권한_뒤_선택자만_뗀다() {
        assert_eq!(split_rule_sel("rule://a"), ("rule://a", ""));
        assert_eq!(split_rule_sel("rule://a:2-3"), ("rule://a", "2-3"));
        assert_eq!(split_rule_sel("rule://a:raw"), ("rule://a", "raw"));
        assert_eq!(split_rule_sel("rule://a:zzz"), ("rule://a:zzz", ""));
        assert_eq!(split_rule_sel("rule://a/b:2-3"), ("rule://a/b:2-3", ""));
        assert_eq!(split_rule_sel("rule://:2"), ("rule://:2", ""));
    }

    #[test]
    fn 스킴은_대소문자를_가리지_않는다() {
        assert!(is_rule_url("RULE://x") && is_rule_url("rule://x") && !is_rule_url("rule:/x"));
    }
}
