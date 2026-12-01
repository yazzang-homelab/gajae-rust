//! 프롬프트마다 세션에 적는 `custom:workflow-intent-diff` 엔트리의 분류기.
//!
//! 원본 `workflow/workflow-intent-diff.ts`(정규식 분류기)와 `workflow-intent-report.ts`(claimsLedger·consensusReport)를
//! 같은 패턴·차례·문구·JSON 키 차례로 옮겼다.
//!
//! JS 정규식과 Rust `regex`의 차이를 이렇게 메웠다.
//! - `\b`는 JS가 ASCII 단어 경계이므로 `(?-u:\b)`로, `\s`는 JS 공백 집합([`WS`])으로 바꿔 쓴다.
//! - 인덱스·`{0,N}` 개수가 JS 문자열 단위(UTF-16 코드 단위)와 같도록, 매칭 전에 글을 [`normalize`]한다: 보충 평면 글자는
//!   두 칸(U+FFFD 둘)으로, `/i`가 JS(`u` 없음)에서는 접히지 않으나 Rust에서는 접히는 `ſ`(U+017F)·`K`(U+212A)는
//!   U+FFFD 한 칸으로 바꾼다. 그러면 글자 번호가 곧 UTF-16 위치다.

use gjc_core::Message;
use gjc_session::SessionManager;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const WORKFLOW_INTENT_DIFF_CUSTOM_TYPE: &str = "workflow-intent-diff";
const PROMPT_PREVIEW_LIMIT: usize = 240;

/// JS `\s`(공백 + 줄 끝 문자) 집합.
const WS: &str = r"[\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// 원본 패턴 글(`/…/i`의 몸통)을 Rust 정규식으로 만든다.
fn re(source: &str) -> Regex {
    let pattern = source.replace(r"\b", r"(?-u:\b)").replace(r"\s", WS);
    Regex::new(&format!("(?i){pattern}")).unwrap_or_else(|e| panic!("workflow-intent 패턴 오류 {source}: {e}"))
}

fn res(sources: &[&str]) -> Vec<Regex> {
    sources.iter().map(|s| re(s)).collect()
}

static DURABLE_TRACKING: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    res(&[
        r"^\s*/skill:ultragoal\b",
        r"\b(?:use|run|start|create|activate|invoke|execute)\s+(?:the\s+)?ultragoal\b",
        r"\bultragoal(?:로|으로)[^.!?\n]{0,40}(?:해|진행|실행|관리|처리)",
        r"\bultragoal(?:을|를)\s+(?:(?:사용|실행|시작|활성화|호출|진행|관리|처리)(?:해줘|해주세요|하세요)|(?:써|쓰)(?:줘|주세요|세요)|해줘|해주세요|하세요)",
        r"\bdurable (?:goal|tracking|ledger|plan)\b",
        r"\b(?:goal|tracking|plan) ledger\b",
        r"\bcheckpoint(?:ed|ing)? (?:goal|plan|workflow|release|work)\b",
        r"\bcheckpoint (?:this|the) (?:goal|plan|workflow|release|work)\b",
    ])
});

static AMBIGUOUS_REQUIREMENT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    res(&[
        r"\bambiguous (?:requirement|requirements|request|requests|scope)\b",
        r"\bdeep[- ]interview\b",
        r"\binterview me\b",
        r"\bdon't assume\b",
        r"\bnot sure\b",
        r"\bunclear\b",
        r"\bvague\b",
    ])
});

static ARCHITECTURE_SEQUENCE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    res(&[
        r"\barchitecture\b",
        r"\barchitectural\b",
        r"\bsequence\b",
        r"\bmigrate\b",
        r"\bmigration\b",
        r"\bauth(?:entication|orization)? (?:migration|sequence|rollout|release|refactor|rewrite|transition)\b",
        r"\bsecurity\b",
        r"\bcompliance\b",
        r"\bPII\b",
        r"\bproduction (?:release|rollout|deployment|migration|incident|data|change|cutover)\b",
        r"\bdeploy(?:ing)? to production\b",
        r"\bbreaking change\b",
        r"\bdata loss\b",
        r"\bdestructive\b",
    ])
});

static AUTORESEARCH: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    res(&[
        r"\buse (?:a )?autoresearch\b",
        r"\b(?:research|investigate|experiment|benchmark|measure)\b[^.!?\n]{0,60}\b(?:mission|finding|evidence|verdict|dataset|against|compare|hypothesis)\b",
        r"\b(?:mission|finding|evidence|verdict|dataset|against|compare|hypothesis)\b[^.!?\n]{0,60}\b(?:research|investigate|experiment|benchmark|measure)\b",
        r"\brun (?:a |the )?(?:bounded )?research (?:mission|task|investigation)\b",
        r"\b(?:benchmark|experiment)\b[^.!?\n]{0,40}\b(?:and|then|to)\b[^.!?\n]{0,40}\b(?:report|measure|compare)\b",
    ])
});

static ROOT_CAUSE_TRIGGERS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        ("contradiction", re(r"\bcontradict(?:ion|s|ory)?\b")),
        ("regression", re(r"\bregression\b")),
        (
            "high-risk transition",
            re(r"\b(?:migrate|migration|auth(?:entication|orization)? (?:migration|sequence|rollout|release|refactor|rewrite|transition)|security|breaking change|data loss|destructive|production (?:release|rollout|deployment|migration|incident|data|change|cutover)|deploy(?:ing)? to production|compliance|PII)\b"),
        ),
    ]
});

/// 부정어 검사. 원본은 소문자로 바꾼 앞 48칸에서 이 패턴을 `$`에 붙여 찾는다(플래그 없음, 대소문자 구분).
static NEGATION: LazyLock<Regex> = LazyLock::new(|| {
    let pattern = format!(r"(?:^|{WS}|[(\[{{])(?:no|not|without|excluding|exclude|absent|absence of|avoid)(?-u:\b)[^.,!?;:\n]{{0,48}}$");
    Regex::new(&pattern).expect("부정어 패턴")
});

/// 글자 번호가 UTF-16 위치가 되도록 바꾼 글(모듈 머리 설명).
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{17f}' | '\u{212a}' => out.push('\u{fffd}'),
            c if c.len_utf16() == 2 => out.push_str("\u{fffd}\u{fffd}"),
            c => out.push(c),
        }
    }
    out
}

fn matches_any(text: &str, patterns: &[Regex]) -> bool {
    patterns.iter().any(|p| p.is_match(text))
}

/// 뒤쪽에서 `needle`이 시작하는 가장 큰 위치(JS `lastIndexOf`).
fn last_index_of(haystack: &[char], needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    if needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).rev().find(|&i| haystack[i..i + needle.len()] == needle[..])
}

/// `text`의 `index`(글자 번호 = UTF-16 위치) 앞이 부정어로 덮여 있는가(원본 `isNegatedAt`).
fn is_negated_at(chars: &[char], index: usize) -> bool {
    let start = index.saturating_sub(48);
    let prefix: Vec<char> = chars[start..index].iter().collect::<String>().to_lowercase().chars().collect();
    let boundary = [".", ",", ";", ":", "?", "!", "\n", " but ", " however ", " yet ", " then "]
        .iter()
        .filter_map(|needle| last_index_of(&prefix, needle))
        .max();
    let local: String = match boundary {
        Some(b) => prefix[b + 1..].iter().collect(),
        None => prefix.iter().collect(),
    };
    NEGATION.is_match(&local)
}

fn matches_any_non_negated(text: &str, patterns: &[&Regex]) -> bool {
    let chars: Vec<char> = text.chars().collect();
    patterns.iter().any(|pattern| {
        pattern.find_iter(text).any(|m| {
            let index = text[..m.start()].chars().count();
            !is_negated_at(&chars, index)
        })
    })
}

fn collect_root_cause_triggers(text: &str) -> Vec<&'static str> {
    ROOT_CAUSE_TRIGGERS.iter().filter(|(_, pattern)| matches_any_non_negated(text, &[pattern])).map(|(name, _)| *name).collect()
}

/// 공백 덩어리를 한 칸으로 줄이고 앞뒤를 자른 뒤 240 UTF-16 단위로 자른다(원본 `buildPromptPreview`).
fn build_prompt_preview(text: &str) -> String {
    let mut compact = String::with_capacity(text.len());
    let mut in_ws = false;
    for c in text.chars() {
        if is_js_ws(c) {
            in_ws = true;
            continue;
        }
        if in_ws {
            compact.push(' ');
            in_ws = false;
        }
        compact.push(c);
    }
    // 앞쪽 공백은 위에서 한 칸이 되었을 수 있다(`replace` 뒤 `trim`과 같게 앞의 한 칸을 뗀다).
    let compact = compact.trim_start_matches(' ');
    let units = compact.encode_utf16().count();
    if units <= PROMPT_PREVIEW_LIMIT {
        return compact.to_string();
    }
    // `slice(0, 237)`이 보충 평면 글자 가운데를 자르면 낱 서로게이트가 남는데 Rust 문자열은 담을 수 없어 그 반쪽은 뺀다.
    let mut kept = String::new();
    let mut used = 0;
    for c in compact.chars() {
        if used + c.len_utf16() > PROMPT_PREVIEW_LIMIT - 3 {
            break;
        }
        used += c.len_utf16();
        kept.push(c);
    }
    kept.push_str("...");
    kept
}

struct RouteMatch {
    route: &'static str,
    reason: &'static str,
    recommended_invocation: Option<&'static str>,
    triggers: [&'static str; 1],
}

fn classify_route(text: &str) -> RouteMatch {
    let architecture: Vec<&Regex> = ARCHITECTURE_SEQUENCE.iter().collect();
    if matches_any(text, &AMBIGUOUS_REQUIREMENT) {
        RouteMatch {
            route: "deep-interview",
            reason: "ambiguous requirements need clarification",
            recommended_invocation: Some("/skill:deep-interview"),
            triggers: ["ambiguous requirements"],
        }
    } else if matches_any(text, &DURABLE_TRACKING) {
        RouteMatch { route: "ultragoal", reason: "durable tracking requested", recommended_invocation: Some("/skill:ultragoal"), triggers: ["durable tracking"] }
    } else if matches_any_non_negated(text, &architecture) {
        RouteMatch {
            route: "ralplan",
            reason: "architecture or sequence risk requires deliberate planning",
            recommended_invocation: Some("/skill:ralplan --deliberate"),
            triggers: ["architecture/sequence risk"],
        }
    } else if matches_any(text, &AUTORESEARCH) {
        RouteMatch {
            route: "autoresearch",
            reason: "goal-directed research mission requested",
            recommended_invocation: Some("/skill:autoresearch"),
            triggers: ["research mission"],
        }
    } else {
        RouteMatch {
            route: "direct",
            reason: "clear low-risk prompt stays on direct implementation path",
            recommended_invocation: None,
            triggers: ["low-risk direct"],
        }
    }
}

/// 원본 `buildWorkflowIntentReport`의 `claimsLedger`·`consensusReport`.
fn build_report(route: &RouteMatch, direct: bool, root_cause_active: bool, root_cause_triggers: &[&str]) -> (Value, Value) {
    let invocation = route.recommended_invocation.unwrap_or(route.route);
    let mut route_evidence = vec![format!("route: {}", route.route), format!("reason: {}", route.reason)];
    route_evidence.extend(route.triggers.iter().map(|t| format!("trigger: {t}")));
    let status = if root_cause_active { "active" } else { "inactive" };
    let cause_evidence: Vec<String> = if root_cause_active {
        std::iter::once("root-cause: active".to_string()).chain(root_cause_triggers.iter().map(|t| format!("root-cause-trigger: {t}"))).collect()
    } else {
        vec!["root-cause: inactive".to_string()]
    };
    let (gate_status, gate_reason, gate_evidence) = if direct {
        ("not-required", route.reason.to_string(), vec!["escalation: not-required".to_string(), format!("reason: {}", route.reason)])
    } else {
        ("required", invocation.to_string(), vec!["escalation: required".to_string(), format!("invocation: {invocation}")])
    };
    let summary = if direct {
        "Consensus: direct implementation with CustomEntry-only workflow traceability.".to_string()
    } else {
        format!("Consensus: route through {invocation} because {}.", route.reason)
    };
    let ledger = json!({
        "version": 1,
        "claims": [
            {"id": "workflow-route", "statement": format!("Prompt should follow the {} workflow route.", route.route), "status": "confirmed", "confidence": "high", "evidence": route_evidence},
            {"id": "root-cause-phase", "statement": format!("Root-cause phase is {status}."), "status": "confirmed", "confidence": "high", "evidence": cause_evidence},
            {"id": "escalation-gate", "statement": format!("Escalation gate is {gate_status}."), "status": "confirmed", "confidence": "high", "evidence": gate_evidence},
        ],
    });
    let consensus = json!({
        "version": 1,
        "route": route.route,
        "confidence": "high",
        "summary": summary,
        "observerSignals": [
            {"observer": "intent-router", "conclusion": route.route, "evidence": route_evidence},
            {"observer": "root-cause-schema", "conclusion": status, "evidence": cause_evidence},
            {"observer": "escalation-gate", "conclusion": gate_status, "evidence": gate_evidence},
        ],
        "escalationGate": {"status": gate_status, "reason": gate_reason},
    });
    (ledger, consensus)
}

/// 원본 `buildWorkflowIntentDiff`. 미리보기가 비면 `None`.
pub fn build_workflow_intent_diff(text: &str) -> Option<Value> {
    let preview = build_prompt_preview(text);
    if preview.is_empty() {
        return None;
    }
    let normalized = normalize(text);
    let route = classify_route(&normalized);
    let root_cause_triggers = collect_root_cause_triggers(&normalized);
    let root_cause_active = !root_cause_triggers.is_empty();
    let direct = route.route == "direct";
    let (ledger, consensus) = build_report(&route, direct, root_cause_active, &root_cause_triggers);

    let mut data = serde_json::Map::new();
    data.insert("version".into(), json!(1));
    data.insert("route".into(), json!(route.route));
    data.insert("reason".into(), json!(route.reason));
    data.insert("directTracking".into(), json!(if direct { "custom-entry-only" } else { "not-direct" }));
    if !direct {
        data.insert("recommendedSkill".into(), json!(route.route));
        data.insert("recommendedInvocation".into(), json!(route.recommended_invocation));
    }
    data.insert("triggers".into(), json!(route.triggers));
    data.insert("rootCausePhase".into(), json!({"status": if root_cause_active { "active" } else { "inactive" }, "triggers": root_cause_triggers}));
    data.insert("claimsLedger".into(), ledger);
    data.insert("consensusReport".into(), consensus);
    data.insert("promptPreview".into(), json!(preview));
    Some(Value::Object(data))
}

/// 사용자 프롬프트의 분류 결과를 세션에 `custom` 엔트리로 적는다. 원본은 합성(synthetic)이 아닌 프롬프트를 에이전트가
/// 받아들일 때(`onAccepted`) 사용자 메시지 엔트리보다 먼저 적고, 글은 슬래시·스킬 확장 뒤의 `expandedText`(이미지 제외)다.
pub fn record(session: &mut SessionManager, prompt: &Message) {
    let Message::User(user) = prompt else { return };
    let Some(data) = build_workflow_intent_diff(&user.content.joined_text()) else { return };
    if let Err(e) = session.append_custom(WORKFLOW_INTENT_DIFF_CUSTOM_TYPE, Some(data)) {
        eprintln!("Warning: failed to persist session entry: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(text: &str) -> Value {
        build_workflow_intent_diff(text).expect("분류 결과가 있어야 합니다")
    }

    fn route_of(text: &str) -> String {
        diff(text)["route"].as_str().unwrap().to_string()
    }

    #[test]
    fn direct_경로는_원본이_쓴_엔트리_data와_글자까지_같다() {
        // 원본 실측(`parity/out/orig-json/.../*.jsonl`, 프롬프트 "do the thing")의 data 전체.
        let expected = r#"{"version":1,"route":"direct","reason":"clear low-risk prompt stays on direct implementation path","directTracking":"custom-entry-only","triggers":["low-risk direct"],"rootCausePhase":{"status":"inactive","triggers":[]},"claimsLedger":{"version":1,"claims":[{"id":"workflow-route","statement":"Prompt should follow the direct workflow route.","status":"confirmed","confidence":"high","evidence":["route: direct","reason: clear low-risk prompt stays on direct implementation path","trigger: low-risk direct"]},{"id":"root-cause-phase","statement":"Root-cause phase is inactive.","status":"confirmed","confidence":"high","evidence":["root-cause: inactive"]},{"id":"escalation-gate","statement":"Escalation gate is not-required.","status":"confirmed","confidence":"high","evidence":["escalation: not-required","reason: clear low-risk prompt stays on direct implementation path"]}]},"consensusReport":{"version":1,"route":"direct","confidence":"high","summary":"Consensus: direct implementation with CustomEntry-only workflow traceability.","observerSignals":[{"observer":"intent-router","conclusion":"direct","evidence":["route: direct","reason: clear low-risk prompt stays on direct implementation path","trigger: low-risk direct"]},{"observer":"root-cause-schema","conclusion":"inactive","evidence":["root-cause: inactive"]},{"observer":"escalation-gate","conclusion":"not-required","evidence":["escalation: not-required","reason: clear low-risk prompt stays on direct implementation path"]}],"escalationGate":{"status":"not-required","reason":"clear low-risk prompt stays on direct implementation path"}},"promptPreview":"do the thing"}"#;
        assert_eq!(diff("do the thing").to_string(), expected);
    }

    #[test]
    fn 빈_글이면_null이다() {
        assert!(build_workflow_intent_diff("").is_none());
        assert!(build_workflow_intent_diff(" \n\t\u{feff}\u{3000} ").is_none());
    }

    #[test]
    fn 승급_경로마다_키_차례와_문구가_원본과_같다() {
        let d = diff("I'm not sure what this product should be, don't assume the requirements");
        assert_eq!(d.as_object().unwrap().keys().collect::<Vec<_>>(), ["version", "route", "reason", "directTracking", "recommendedSkill", "recommendedInvocation", "triggers", "rootCausePhase", "claimsLedger", "consensusReport", "promptPreview"]);
        assert_eq!(d["route"], "deep-interview");
        assert_eq!(d["recommendedInvocation"], "/skill:deep-interview");
        assert_eq!(d["directTracking"], "not-direct");
        assert_eq!(d["consensusReport"]["summary"], "Consensus: route through /skill:deep-interview because ambiguous requirements need clarification.");
        assert_eq!(d["consensusReport"]["escalationGate"], json!({"status": "required", "reason": "/skill:deep-interview"}));
        assert_eq!(d["claimsLedger"]["claims"][2]["evidence"], json!(["escalation: required", "invocation: /skill:deep-interview"]));

        let d = diff("create a durable goal ledger for this production release");
        assert_eq!(d["route"], "ultragoal");
        assert_eq!(d["rootCausePhase"], json!({"status": "active", "triggers": ["high-risk transition"]}));
        assert_eq!(d["claimsLedger"]["claims"][1]["evidence"], json!(["root-cause: active", "root-cause-trigger: high-risk transition"]));

        let d = diff("plan the auth migration sequence and explain the regression risk before implementation");
        assert_eq!(d["route"], "ralplan");
        assert_eq!(d["recommendedInvocation"], "/skill:ralplan --deliberate");
        assert_eq!(d["rootCausePhase"]["triggers"], json!(["regression", "high-risk transition"]));

        let d = diff("investigate the dataset and benchmark the two approaches to report evidence");
        assert_eq!(d["route"], "autoresearch");
        assert_eq!(d["triggers"], json!(["research mission"]));
    }

    #[test]
    fn 한글_ultragoal과_슬래시_호출을_구분한다() {
        assert_eq!(route_of("ultragoal로 이 작업 처리해줘"), "ultragoal");
        assert_eq!(route_of("ultragoal을 사용해줘"), "ultragoal");
        assert_eq!(route_of("/skill:ultragoal"), "ultragoal");
        assert_eq!(route_of("How many consensus rounds does /skill:ultragoal run, and can I limit them?"), "direct");
        assert_eq!(route_of("ultragoal 같은거 쓰면 합의 몇번이나 하게 되어 있음? 끝도 없이 하는 경우도 있는거 같은데 제약 할수 있는 옵션 있음?"), "direct");
        assert_eq!(route_of("fix the production settings page typo"), "direct");
    }

    #[test]
    fn 부정어는_근본_원인과_계획_경로를_끈다() {
        let d = diff("plan the architecture sequence without migration or regression");
        assert_eq!(d["route"], "ralplan");
        assert_eq!(d["rootCausePhase"], json!({"status": "inactive", "triggers": []}));
        // `but`이 부정의 범위를 끊는다.
        let d = diff("avoid regression but migrate auth");
        assert_eq!(d["rootCausePhase"]["triggers"], json!(["high-risk transition"]));
        // 부정어가 48칸보다 멀면 덮지 못한다.
        let far = format!("no {} migration", "x".repeat(60));
        assert_eq!(route_of(&far), "ralplan");
    }

    #[test]
    fn 근본_원인_트리거는_승급_없이_켜진다() {
        let d = diff("resolve the contradiction between the intended contract and the observed behavior");
        assert_eq!(d["route"], "direct");
        assert_eq!(d["rootCausePhase"], json!({"status": "active", "triggers": ["contradiction"]}));
        assert_eq!(d["claimsLedger"]["claims"][1]["statement"], "Root-cause phase is active.");
    }

    #[test]
    fn 위치와_경계는_js_utf16_의미를_따른다() {
        // 보충 평면 글자는 JS에서 2칸이다: 48칸 창 안팎이 갈린다.
        let near = format!("no {}migration", "😀".repeat(22)); // 3 + 44 = 47칸 < 48 → 부정이 덮는다.
        let far = format!("no {}migration", "😀".repeat(23)); // 3 + 46 = 49칸 → 못 덮는다.
        assert_eq!(diff(&near)["rootCausePhase"]["status"], "inactive");
        assert_eq!(diff(&far)["rootCausePhase"]["status"], "active");
        // JS의 `\b`는 ASCII 단어 경계이고 `/i`(u 없음)는 ſ·K를 s·k로 접지 않는다.
        assert_eq!(route_of("ſecurity"), "direct");
        assert_eq!(route_of("é migrate"), "ralplan");
        assert_eq!(route_of("émigrate"), "ralplan"); // é는 비단어 문자라 그 뒤 m 앞에 경계가 선다.
        assert_eq!(route_of("SECURITY"), "ralplan");
    }

    #[test]
    fn 미리보기는_공백을_줄이고_240단위에서_자른다() {
        assert_eq!(diff("  a \n\t b  ")["promptPreview"], "a b");
        let long = "가".repeat(300);
        let preview = diff(&long)["promptPreview"].as_str().unwrap().to_string();
        assert_eq!(preview, format!("{}...", "가".repeat(237)));
        assert_eq!(preview.encode_utf16().count(), 240);
        assert_eq!(diff(&"a".repeat(240))["promptPreview"], "a".repeat(240));
        // 보충 평면 글자는 두 단위로 센다: 237단위 = 이모지 118개 + 한 단위(반쪽은 뺀다).
        let emoji = diff(&"😀".repeat(200))["promptPreview"].as_str().unwrap().to_string();
        assert_eq!(emoji, format!("{}...", "😀".repeat(118)));
    }

    #[test]
    fn 기록은_사용자_메시지_엔트리보다_먼저_적힌다() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = SessionManager::create_in(tmp.path(), tmp.path());
        let prompt = Message::user_text("do the thing");
        record(&mut session, &prompt);
        session.append_message(&prompt).unwrap();
        let kinds: Vec<&str> = session.entries().iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["custom", "message"]);
        let custom = &session.entries()[0];
        assert_eq!(custom.field("customType"), Some(&json!("workflow-intent-diff")));
        assert_eq!(custom.field("data").and_then(|d| d.get("promptPreview")), Some(&json!("do the thing")));
        // 메시지로 되살릴 때 custom 엔트리는 컨텍스트에 들지 않는다.
        assert_eq!(session.messages().len(), 1);
        // 이미지만 있는 프롬프트(글 없음)는 적지 않는다.
        let before = session.entries().len();
        record(&mut session, &Message::user_text("  "));
        assert_eq!(session.entries().len(), before);
    }
}
