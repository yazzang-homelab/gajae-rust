//! 원본 `utils/tool-choice-capability.ts`: 모델이 받는 도구 선택 등급(`none`<`auto`<`required`<`named`)과
//! 실행 중 알아낸 상한(강제 선택을 400으로 거절한 모델은 `auto`로 낮춘다).
//!
//! 미구현: 알아낸 상한의 디스크 캐시(`~/.gjc/cache/tool-choice-capabilities.db`, 30일). 여기서는 프로세스 안에서만 기억하므로
//! 새 프로세스는 강제 선택을 한 번 더 보내 거절당한 뒤 낮춘다.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use gjc_core::{Model, ToolChoice};
use regex::Regex;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Support {
    None,
    Auto,
    Required,
    Named,
}

/// 원본 `isClaudeForcedToolChoiceIncapableModelId`(#7778):
/// Claude Mythos와 Claude Fable 5.1+는 강제 도구 선택(`tool_choice: any/tool`)을 거절한다(Fable 5.0은 허용).
pub fn is_claude_forced_tool_choice_incapable(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    for (idx, _) in lower.match_indices("claude-") {
        if idx > 0 && !matches!(lower.as_bytes()[idx - 1], b'/' | b'.') {
            continue;
        }
        let rest = &lower[idx + "claude-".len()..];
        if rest == "mythos" || rest.starts_with("mythos-") {
            return true;
        }
        if let Some(after_5) = rest.strip_prefix("fable-5") {
            let mut chars = after_5.chars();
            if matches!(chars.next(), Some('-' | '.'))
                && matches!(chars.next(), Some('1'..='9'))
                && !chars.next().is_some_and(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
    }
    false
}

/// 원본 `requestedToolChoiceLevel`: 논리적 요청 `ToolChoice`의 등급과 지정 도구 이름.
pub fn requested_tool_choice_level(requested: Option<&ToolChoice>) -> (Support, Option<&'static str>) {
    match requested {
        None => (Support::Auto, None),
        Some(ToolChoice::None) => (Support::None, None),
        Some(ToolChoice::Auto) => (Support::Auto, None),
        Some(ToolChoice::Required) => (Support::Required, None),
        Some(ToolChoice::Named(name)) => (Support::Named, Some(*name)),
    }
}

/// 원본 `deriveToolChoiceSupport`: `toolChoiceSupport`가 먼저, 다음 `supportsToolChoice: false`→none, `supportsForcedToolChoice: false`→auto.
pub fn derive_support(tool_choice_support: Option<&str>, supports_tool_choice: Option<bool>, supports_forced: Option<bool>) -> Support {
    if let Some(s) = tool_choice_support.filter(|s| !s.is_empty()) {
        return match s {
            "none" => Support::None,
            "auto" => Support::Auto,
            "required" => Support::Required,
            _ => Support::Named,
        };
    }
    if supports_tool_choice == Some(false) {
        return Support::None;
    }
    if supports_forced == Some(false) {
        return Support::Auto;
    }
    Support::Named
}

/// 모델의 `compat` 그대로(원본 `resolveToolChoice(model, choice)`의 `model.compat`).
pub fn derive_from_model(model: &Model) -> Support {
    let c = &model.compat;
    derive_support(c.get("toolChoiceSupport").and_then(Value::as_str), c.get("supportsToolChoice").and_then(Value::as_bool), c.get("supportsForcedToolChoice").and_then(Value::as_bool))
}

/// 실행 중 알아낸 도구 선택 상한(`markToolChoiceIncapability`의 메모리 부분). 키: `api|provider|baseUrl|wireModelId ?? id`.
fn runtime_registry() -> &'static Mutex<HashMap<String, Support>> {
    static R: LazyLock<Mutex<HashMap<String, Support>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    &R
}

fn registry_key(model: &Model) -> String {
    [model.api.as_str(), &model.provider, &model.base_url, model.wire_id()].join("|")
}

/// 강제 도구 선택이 거절된 모델의 상한을 `auto`로 낮춰 둔다(`markToolChoiceIncapability(model, "auto", …)`). 이미 더 낮으면 그대로 둔다.
pub fn mark_auto(model: &Model) {
    let mut r = runtime_registry().lock().unwrap_or_else(|e| e.into_inner());
    let e = r.entry(registry_key(model)).or_insert(Support::Auto);
    *e = (*e).min(Support::Auto);
}

/// 원본 `resolveToolChoice`의 `resolvedChoice`. 요청이 없으면 없다. `derived`는 고정 등급(공급자 호환 설정에서 끌어낸 값).
pub fn resolve_with(model: &Model, requested: Option<ToolChoice>, derived: Support) -> Option<ToolChoice> {
    let requested = requested?;
    let runtime = runtime_registry().lock().unwrap_or_else(|e| e.into_inner()).get(&registry_key(model)).copied();
    let support = match runtime {
        Some(r) if r < derived => r,
        _ => derived,
    };
    if support == Support::None {
        return None;
    }
    // `none` 요청은 `auto` 등급으로 견준다.
    let level = match requested {
        ToolChoice::Auto | ToolChoice::None => Support::Auto,
        ToolChoice::Required => Support::Required,
        ToolChoice::Named(_) => Support::Named,
    };
    if support >= level {
        Some(requested)
    } else if matches!(requested, ToolChoice::Named(_)) && support == Support::Required {
        // 이름 지정을 못 받는 모델은 `required`로 낮춘다.
        Some(ToolChoice::Required)
    } else {
        None
    }
}

/// `resolveToolChoice(model, requested)`: 모델 `compat`의 등급.
pub fn resolve_tool_choice(model: &Model, requested: Option<ToolChoice>) -> Option<ToolChoice> {
    resolve_with(model, requested, derive_from_model(model))
}

/// 원본 `isForcedToolChoice`: 도구를 반드시 부르게 하는 선택(`required`·이름 지정).
pub fn is_forced(choice: Option<&ToolChoice>) -> bool {
    matches!(choice, Some(ToolChoice::Required | ToolChoice::Named(_)))
}

/// `isForcedToolChoiceUnsupportedError(error, true)`.
pub fn is_forced_tool_choice_unsupported(message: &str, status: Option<u16>) -> bool {
    if status != Some(400) {
        return false;
    }
    static RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"(?is)forces?\s+tool\s+use.*?(?:not\s+compatible|incompatible|not\s+supported)",
            r"(?is)does\s+not\s+support\s+forced\s+tool[_\s-]?choices?",
            r#"(?is)tool[_\s-]?choices?\s+['"`][^'"`\r\n]+['"`]\s+not\s+found\s+in\s+['"`]tools['"`]\s+parameter\b"#,
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    });
    if RES.iter().any(|re| re.is_match(message)) {
        return true;
    }
    // `tool[_\s-]?choices?\b.*?(not compatible|incompatible|not supported)(?!\s+by\s+(?!(?:this|the)\s+model\b|model\b))` — 뒤보기는 직접 푼다.
    static PREFIX: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?is)tool[_\s-]?choices?\b").ok());
    static ALT: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?is)not\s+compatible|incompatible|not\s+supported").ok());
    static BY: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?is)^\s+by\s+").ok());
    static SELF_REF: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?is)^(?:(?:this|the)\s+model\b|model\b)").ok());
    let (Some(prefix), Some(alt), Some(by), Some(self_ref)) = (PREFIX.as_ref(), ALT.as_ref(), BY.as_ref(), SELF_REF.as_ref()) else { return false };
    let Some(p) = prefix.find(message) else { return false };
    let mut pos = p.end();
    while let Some(m) = alt.find_at(message, pos) {
        let rest = message.get(m.end()..).unwrap_or("");
        let blocked = by.find(rest).is_some_and(|b| !rest.get(b.end()..).is_some_and(|after| self_ref.is_match(after)));
        if !blocked {
            return true;
        }
        pos = m.start() + message[m.start()..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::Api;

    #[test]
    fn 등급과_실행_중_상한() {
        let mut m = crate::testutil::model(Api::OpenAiCompletions, "p", "tool-choice-test-model");
        m.base_url = "https://tc.example/v1".into();
        assert_eq!(resolve_tool_choice(&m, Some(ToolChoice::Named("x"))), Some(ToolChoice::Named("x")));
        assert_eq!(resolve_with(&m, Some(ToolChoice::Named("x")), Support::Required), Some(ToolChoice::Required));
        assert_eq!(resolve_with(&m, Some(ToolChoice::Required), Support::Auto), None);
        assert_eq!(resolve_with(&m, Some(ToolChoice::None), Support::Auto), Some(ToolChoice::None));
        assert_eq!(resolve_with(&m, Some(ToolChoice::Auto), Support::None), None);
        assert_eq!(derive_support(Some("required"), Some(false), None), Support::Required, "toolChoiceSupport가 먼저");
        mark_auto(&m);
        assert_eq!(resolve_tool_choice(&m, Some(ToolChoice::Named("x"))), None);
        assert_eq!(resolve_tool_choice(&m, Some(ToolChoice::Auto)), Some(ToolChoice::Auto));
        assert_eq!(resolve_with(&m, Some(ToolChoice::Auto), Support::None), None, "고정 등급이 더 낮으면 그것을 쓴다");
        assert!(is_forced(Some(&ToolChoice::Required)) && !is_forced(Some(&ToolChoice::Auto)) && !is_forced(None));
        // Fable 5.1+ & Mythos forced tool_choice incapability (#7778)
        assert!(is_claude_forced_tool_choice_incapable("claude-mythos"));
        assert!(is_claude_forced_tool_choice_incapable("anthropic/claude-mythos-1"));
        assert!(is_claude_forced_tool_choice_incapable("claude-fable-5-1"));
        assert!(is_claude_forced_tool_choice_incapable("claude-fable-5-2"));
        assert!(is_claude_forced_tool_choice_incapable("anthropic/claude-fable-5.2"));
        assert!(is_claude_forced_tool_choice_incapable("us.anthropic.claude-fable-5-2"));
        assert!(!is_claude_forced_tool_choice_incapable("claude-fable-5"));
        assert!(!is_claude_forced_tool_choice_incapable("claude-fable-5-0"));
        assert!(!is_claude_forced_tool_choice_incapable("claude-fable-5-10"));
    }
}
