//! `ask` 원시 인자 계약(원본 `tools/ask-contract.ts`의 `recoverRoundZeroIntentContract`).
//!
//! 스키마 강제 변환 전에 원시 인자를 본다.
//! - 자리표시 본문(`TODO`·빈 글·옛 라운드 머리글 뒤 빈 본문)과 공백뿐인 질문은 거절한다.
//! - 심화 면접 질문 단계에서는 질문이 정확히 하나여야 하고 `deepInterview` 메타가 있어야 한다.
//! - Round 0 위상 메타의 빠진 필드는 이름을 대어 거절한다.
//! - 옛 계약+검토 쌍(retired pair)은 엄격히 따져 계약만 남긴 꼴로 되살리거나 거절한다.
//!
//! 되살린 인자가 맞는지 보는 원본 `askSchema`(zod, 정제 규칙 포함)는 `ask_schema_ok`로 옮겼다.

use gjc_core::RawArgumentValidation;
use serde_json::{Map, Value};

use crate::workflow_state::AskStage;

/// 원본 `WORKFLOW_PLACEHOLDER_CORRECTION`.
const PLACEHOLDER_CORRECTION: &str = "provide a specific, non-placeholder question or objective instead of empty, whitespace, unused, TODO, TBD, N/A, N-A, NA, none, placeholder, or stub";
/// 원본 `INTENT_FIELD`.
const INTENT_FIELD: &str = "_i";

fn reject(code: &'static str, rejected_keys: Vec<String>, hint: Option<&str>) -> RawArgumentValidation {
    RawArgumentValidation::Reject { code, rejected_keys, hint: hint.map(str::to_string) }
}

/// 원본의 코드 없는 거절(`{ outcome: "reject" }`).
fn bare_reject() -> RawArgumentValidation {
    reject("", Vec::new(), None)
}

/// JS `String.prototype.trim`이 지우는 공백(유니코드 공백과 BOM).
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// 원본 `parseEncodedContainer`: 문자열이면 JSON으로 읽어 보고, 못 읽으면 그대로 둔다.
fn decode(value: Option<&Value>) -> Option<Value> {
    match value {
        Some(Value::String(s)) => Some(serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))),
        other => other.cloned(),
    }
}

/// JS의 `typeof v === "object" && v !== null`(배열 포함).
fn is_js_object(v: &Value) -> bool {
    v.is_object() || v.is_array()
}

/// 원본 `isWorkflowPlaceholderText`.
fn is_placeholder(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(gjc_ui::deep_interview::is_workflow_placeholder)
}

fn has_only_keys(m: &Map<String, Value>, allowed: &[&str]) -> bool {
    m.keys().all(|k| allowed.contains(&k.as_str()))
}

fn has_exact_keys(m: &Map<String, Value>, allowed: &[&str], required: &[&str]) -> bool {
    has_only_keys(m, allowed) && required.iter().all(|k| m.contains_key(*k))
}

/// 원본 `normalizeRoundZeroOptionalNulls`: 질문 하나에 `deepInterview`가 있으면 선택 필드의 `null` 자리표시만 지운다.
fn normalize_optional_nulls(args: &Value) -> Value {
    let Some(question) = args.get("questions").and_then(Value::as_array).filter(|q| q.len() == 1).and_then(|q| q[0].as_object()) else { return args.clone() };
    let Some(deep) = question.get("deepInterview").and_then(Value::as_object) else { return args.clone() };
    let mut q = question.clone();
    let mut changed = false;
    for key in ["multi", "recommended", "workflowGate"] {
        if q.get(key) == Some(&Value::Null) {
            q.shift_remove(key);
            changed = true;
        }
    }
    let mut d = deep.clone();
    for key in ["round_id", "confused_terms", "references"] {
        if d.get(key) == Some(&Value::Null) {
            d.shift_remove(key);
            changed = true;
        }
    }
    if let Some(Value::Array(refs)) = d.get_mut("references") {
        for r in refs.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["url", "excerpt"] {
                if r.get(key) == Some(&Value::Null) {
                    r.shift_remove(key);
                    changed = true;
                }
            }
        }
    }
    if !changed {
        return args.clone();
    }
    q.insert("deepInterview".into(), Value::Object(d));
    let mut root = args.as_object().cloned().unwrap_or_default();
    root.insert("questions".into(), Value::Array(vec![Value::Object(q)]));
    Value::Object(root)
}

/// 원본 `isLegacyDeepInterviewPlaceholder`.
fn is_legacy_placeholder(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(gjc_ui::deep_interview::is_legacy_placeholder)
}

/// 원본 `deepInterviewPlaceholderRejection`.
fn placeholder_rejection(args: &Value) -> Option<RawArgumentValidation> {
    let root = args.as_object()?;
    let questions = decode(root.get("questions"))?;
    let questions = questions.as_array()?;
    for (i, raw) in questions.iter().enumerate() {
        let Some(question) = decode(Some(raw)).and_then(|q| q.as_object().cloned()) else { continue };
        if !question.contains_key("deepInterview") {
            continue;
        }
        let meta = decode(question.get("deepInterview"));
        if meta.is_some_and(|m| !m.is_null()) && is_placeholder(question.get("question")) {
            return Some(reject("ask-deep-interview-question-body-required", vec![format!("questions[{i}].question")], Some(PLACEHOLDER_CORRECTION)));
        }
    }
    for (i, raw) in questions.iter().enumerate() {
        let Some(question) = decode(Some(raw)).and_then(|q| q.as_object().cloned()) else { continue };
        if is_legacy_placeholder(question.get("question")) {
            return Some(reject("ask-deep-interview-question-body-required", vec![format!("questions[{i}].question")], Some(PLACEHOLDER_CORRECTION)));
        }
    }
    None
}

/// 원본 `askIntegrityRejection`.
fn integrity_rejection(args: &Value, stage: Option<AskStage>) -> Option<RawArgumentValidation> {
    let root = args.as_object()?;
    let questions = decode(root.get("questions"))?;
    let questions = questions.as_array()?;
    for (i, raw) in questions.iter().enumerate() {
        if let Some(Value::Object(q)) = decode(Some(raw))
            && let Some(text) = q.get("question").and_then(Value::as_str)
            && js_trim(text).is_empty()
        {
            return Some(reject("ask-question-body-required", vec![format!("questions[{i}].question")], None));
        }
    }
    let stage = stage?;
    if questions.len() != 1 {
        return Some(reject("ask-deep-interview-single-question-required", Vec::new(), None));
    }
    if let Some(Value::Object(q)) = decode(questions.first())
        && decode(q.get("deepInterview")).is_none_or(|m| m.is_null())
    {
        let hint = match stage {
            AskStage::Topology => "Use round: 0, component: \"review-topology\", dimension: \"topology\", ambiguity, and intent_contract with displayed items and affirmative labels.",
            AskStage::PostTopology => "Use a positive round, component, dimension, and ambiguity; include intent_review only for a locked-intent reduction review.",
        };
        return Some(reject("ask-deep-interview-metadata-required", vec!["questions[0].deepInterview".into()], Some(hint)));
    }
    None
}

/// 원본 `isRoundZeroRecoveryCandidate`: 옛 계약+검토 쌍에 가까워 끝내 거절해야 하는 꼴인가.
fn is_recovery_candidate(value: &Value) -> bool {
    let Some(root) = value.as_object() else { return false };
    let Some(raw_questions) = root.get("questions") else { return false };
    let Some(questions) = decode(Some(raw_questions)) else { return false };
    let Some(questions) = questions.as_array() else { return questions.is_null() };
    let root_encoded = raw_questions.is_string();
    questions.iter().any(|raw| {
        let Some(question) = decode(Some(raw)).and_then(|q| q.as_object().cloned()) else { return false };
        let Some(raw_meta) = question.get("deepInterview") else { return false };
        let Some(meta) = decode(Some(raw_meta)).filter(is_js_object) else { return false };
        let (has_contract, has_review) = meta.as_object().map_or((false, false), |m| (m.contains_key("intent_contract"), m.contains_key("intent_review")));
        // JSON 문자열에 싸인 것은 옛 쌍일 때만 끝내 거절한다(한쪽만 있는 질문은 일반 JSON 강제 변환으로 간다).
        if root_encoded || raw.is_string() || raw_meta.is_string() { has_contract && has_review } else { has_contract || has_review }
    })
}

/// 원본 `roundZeroMetadataRejection`(#4649): Round 0 위상 메타에서 빠진 필드를 이름을 대어 거절한다.
fn round_zero_metadata_rejection(args: &Value, stage: Option<AskStage>) -> Option<RawArgumentValidation> {
    if stage != Some(AskStage::Topology) {
        return None;
    }
    let question = args.get("questions")?.as_array().filter(|q| q.len() == 1)?[0].as_object()?;
    let deep = question.get("deepInterview")?.as_object()?;
    if !(is_zero(deep.get("round")) && deep.get("component").and_then(Value::as_str) == Some("review-topology") && deep.get("dimension").and_then(Value::as_str) == Some("topology")) {
        return None;
    }
    let missing: Vec<&str> = ["ambiguity", "intent_contract"].into_iter().filter(|f| !deep.contains_key(*f)).collect();
    if missing.is_empty() {
        return None;
    }
    let mut hints = Vec::new();
    if missing.contains(&"ambiguity") {
        hints.push("ambiguity is the observed 0..1 score at ask time (1 before Round 1), never a guess");
    }
    if missing.contains(&"intent_contract") {
        hints.push("intent_contract = { items: [{ id, category, statement }], confirmation_options } of displayed items/labels");
    }
    Some(reject("ask-round-zero-metadata-requires-full-topology-fields", missing.iter().map(|f| format!("deepInterview.{f}")).collect(), Some(&hints.join("; "))))
}

/// 원본 `knownIntentRejection`.
fn known_intent_rejection(args: &Value) -> Option<RawArgumentValidation> {
    let question = args.get("questions")?.as_array().filter(|q| q.len() == 1)?[0].as_object()?;
    let meta = question.get("deepInterview")?.as_object()?;
    let has_contract = meta.contains_key("intent_contract");
    let has_review = meta.contains_key("intent_review");
    if let Some(gate) = question.get("workflowGate")
        && !gate.as_object().is_some_and(|g| g.get("stage").and_then(Value::as_str) == Some("deep-interview") && g.get("kind").and_then(Value::as_str) == Some("question"))
    {
        return Some(reject("ask-deep-interview-metadata-requires-deep-interview-gate", Vec::new(), None));
    }
    if has_review && !has_contract && meta.get("round").and_then(Value::as_f64) == Some(0.0) {
        return Some(reject("ask-intent-review-requires-positive-round", Vec::new(), None));
    }
    let contract = meta.get("intent_contract")?.as_object()?;
    let empty = |k: &str| contract.get(k).and_then(Value::as_array).is_some_and(Vec::is_empty);
    if empty("items") || empty("confirmation_options") {
        return Some(reject("ask-intent-contract-requires-non-empty-authority", Vec::new(), None));
    }
    None
}

/// 원본 `recoverRoundZeroIntentContract`.
pub fn recover_round_zero_intent_contract(args: &Value, stage: Option<AskStage>) -> RawArgumentValidation {
    let normalized = normalize_optional_nulls(args);
    if let Some(r) = placeholder_rejection(&normalized) {
        return r;
    }
    if let Some(r) = integrity_rejection(&normalized, stage) {
        return r;
    }
    if !is_recovery_candidate(&normalized) {
        return round_zero_metadata_rejection(&normalized, stage).unwrap_or(RawArgumentValidation::Passthrough);
    }
    if let Some(r) = known_intent_rejection(&normalized) {
        return r;
    }
    if let Some(r) = round_zero_metadata_rejection(&normalized, stage) {
        return r;
    }
    let Some(root) = normalized.as_object() else { return bare_reject() };
    if !has_exact_keys(root, &["questions", INTENT_FIELD], &["questions"]) {
        return bare_reject();
    }
    let Some(question) = root.get("questions").and_then(Value::as_array).filter(|q| q.len() == 1).and_then(|q| q[0].as_object()) else { return bare_reject() };
    if !has_only_keys(question, &["id", "question", "options", "multi", "recommended", "deepInterview", "workflowGate"]) {
        return bare_reject();
    }
    let (Some(_), Some(_), Some(options), Some(deep)) = (question.get("id").and_then(Value::as_str), question.get("question").and_then(Value::as_str), question.get("options").and_then(Value::as_array), question.get("deepInterview").and_then(Value::as_object)) else {
        return bare_reject();
    };
    if question.get("multi").is_some_and(|m| m != &Value::Bool(false)) || question.get("recommended").is_some_and(|r| !r.is_number()) {
        return bare_reject();
    }
    let has_contract = deep.contains_key("intent_contract");
    let has_review = deep.contains_key("intent_review");
    if has_contract && has_review && stage != Some(AskStage::Topology) {
        return bare_reject();
    }
    if has_contract != has_review && ask_schema_ok(&normalized) {
        return RawArgumentValidation::Passthrough;
    }
    if let Some(gate) = question.get("workflowGate")
        && !gate.as_object().is_some_and(|g| has_exact_keys(g, &["stage", "kind"], &["stage", "kind"]) && g.get("stage").and_then(Value::as_str) == Some("deep-interview") && g.get("kind").and_then(Value::as_str) == Some("question"))
    {
        return bare_reject();
    }
    let mut labels: Vec<&str> = Vec::new();
    for option in options {
        let Some(label) = option.as_object().filter(|o| has_exact_keys(o, &["label"], &["label"])).and_then(|o| o.get("label")).and_then(Value::as_str) else { return bare_reject() };
        labels.push(label);
    }
    if !unique(&labels) {
        return bare_reject();
    }
    if !has_only_keys(deep, &["round_id", "round", "component", "dimension", "ambiguity", "confused_terms", "references", "intent_contract", "intent_review"]) {
        return bare_reject();
    }
    let positive_round = deep.get("round").and_then(Value::as_f64).is_some_and(|r| r.fract() == 0.0 && r > 0.0);
    if stage == Some(AskStage::PostTopology) && !has_contract && has_review && positive_round {
        return RawArgumentValidation::Passthrough;
    }
    if !has_contract
        || !has_review
        || !is_zero(deep.get("round"))
        || deep.get("component").and_then(Value::as_str) != Some("review-topology")
        || deep.get("dimension").and_then(Value::as_str) != Some("topology")
        || !deep.get("ambiguity").is_some_and(Value::is_number)
        || deep.get("round_id").is_some_and(|r| !r.is_string())
    {
        return bare_reject();
    }
    let (Some(contract), Some(review)) = (deep.get("intent_contract"), deep.get("intent_review")) else { return bare_reject() };
    if !intent_contract_ok(contract) || !intent_review_ok(review) {
        return bare_reject();
    }
    let displayed = |list: &Value, key: &str| -> bool {
        let items: Vec<&str> = list.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        unique(&items) && items.iter().all(|l| labels.contains(l))
    };
    if !displayed(contract, "confirmation_options") || !displayed(review, "approval_options") {
        return bare_reject();
    }
    let mut recovered_deep = deep.clone();
    recovered_deep.shift_remove("intent_review");
    let mut recovered_question = question.clone();
    recovered_question.insert("deepInterview".into(), Value::Object(recovered_deep));
    let recovered = serde_json::json!({"questions": [Value::Object(recovered_question)]});
    if ask_schema_ok(&recovered) { RawArgumentValidation::Accept(recovered) } else { bare_reject() }
}

fn list<'a>(v: Option<&'a Value>, key: &str) -> Vec<&'a str> {
    v.and_then(|v| v.get(key)).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
}

/// JS `v === 0`.
fn is_zero(v: Option<&Value>) -> bool {
    v.and_then(Value::as_f64) == Some(0.0)
}

fn unique(items: &[&str]) -> bool {
    items.iter().enumerate().all(|(i, a)| !items[..i].contains(a))
}

// ───────────────────────────── 원본 zod 스키마(`askSchema`) ─────────────────────────────

/// 원본 `deepInterviewBoundedString(max)`(+`.min(min)`): 코드 포인트 수가 `max` 이하, UTF-16 길이가 `min` 이상.
fn bounded(v: Option<&Value>, max: usize, min: usize) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| s.chars().count() <= max && s.encode_utf16().count() >= min)
}

fn optional(m: &Map<String, Value>, key: &str, ok: impl Fn(&Value) -> bool) -> bool {
    m.get(key).is_none_or(ok)
}

fn array_of(v: Option<&Value>, min: usize, max: usize, item: impl Fn(&Value) -> bool) -> bool {
    v.and_then(Value::as_array).is_some_and(|a| a.len() >= min && a.len() <= max && a.iter().all(item))
}

fn is_int(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.fract() == 0.0)
}

fn intent_id_ok(id: &str) -> bool {
    let Some((category, rest)) = id.split_once(':') else { return false };
    let mut chars = rest.chars();
    ["artifact", "surface", "integration", "constraint"].contains(&category)
        && chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && rest.chars().count() <= 128
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-'))
}

/// 원본 `DeepInterviewIntentItem`(엄격 객체).
fn intent_item_ok(v: &Value) -> bool {
    let Some(m) = v.as_object().filter(|m| has_only_keys(m, &["id", "category", "statement"])) else { return false };
    let (Some(id), Some(category)) = (m.get("id").and_then(Value::as_str), m.get("category").and_then(Value::as_str)) else { return false };
    intent_id_ok(id) && ["artifact", "surface", "integration", "constraint"].contains(&category) && bounded(m.get("statement"), 1000, 1) && id.starts_with(&format!("{category}:"))
}

/// 원본 `DeepInterviewIntentContract`.
fn intent_contract_ok(v: &Value) -> bool {
    let Some(m) = v.as_object().filter(|m| has_only_keys(m, &["items", "confirmation_options"])) else { return false };
    array_of(m.get("items"), 1, 64, intent_item_ok) && array_of(m.get("confirmation_options"), 1, 5, |o| bounded(Some(o), 200, 1))
}

/// 원본 `DeepInterviewIntentReview`.
fn intent_review_ok(v: &Value) -> bool {
    let Some(m) = v.as_object().filter(|m| has_only_keys(m, &["observed_items", "supporting_substitutions", "approval_options"])) else { return false };
    let reference = |r: &Value| r.as_str().is_some_and(intent_id_ok);
    let substitution = |s: &Value| {
        s.as_object().is_some_and(|s| has_only_keys(s, &["removed_id", "replacement_ids", "rationale"]) && s.get("removed_id").is_some_and(reference) && array_of(s.get("replacement_ids"), 1, 64, reference) && bounded(s.get("rationale"), 500, 1))
    };
    array_of(m.get("observed_items"), 1, 64, intent_item_ok) && array_of(m.get("supporting_substitutions"), 0, 64, substitution) && array_of(m.get("approval_options"), 1, 5, |o| bounded(Some(o), 200, 1))
}

/// 원본 `DeepInterviewMetadata`의 공통 필드(`round`는 갈래마다 따로 본다).
fn metadata_common_ok(m: &Map<String, Value>) -> bool {
    let reference = |r: &Value| {
        r.as_object().is_some_and(|r| {
            has_only_keys(r, &["reference_id", "label", "origin", "url", "excerpt"])
                && ["reference_id", "label", "origin"].iter().all(|k| bounded(r.get(*k), 256, 1))
                && optional(r, "url", |u| bounded(Some(u), 2048, 1))
                && optional(r, "excerpt", |e| bounded(Some(e), 2048, 1))
        })
    };
    optional(m, "round_id", |r| bounded(Some(r), 128, 0))
        && bounded(m.get("component"), 128, 1)
        && bounded(m.get("dimension"), 128, 1)
        && m.get("ambiguity").and_then(Value::as_f64).is_some_and(|a| (0.0..=1.0).contains(&a))
        && optional(m, "confused_terms", |t| array_of(Some(t), 0, 32, |x| bounded(Some(x), 256, 1)))
        && optional(m, "references", |r| array_of(Some(r), 0, 32, reference))
}

const META_KEYS: [&str; 7] = ["round_id", "round", "component", "dimension", "ambiguity", "confused_terms", "references"];

/// 원본 `DeepInterviewMeta`(위상·라운드·검토 세 갈래의 합).
fn deep_meta_ok(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    if !metadata_common_ok(m) {
        return false;
    }
    let keys_with = |extra: &str| has_only_keys(m, &[META_KEYS.as_slice(), &[extra]].concat());
    let round = is_int(m.get("round"));
    let topology = keys_with("intent_contract") && round == Some(0.0) && m.get("component").and_then(Value::as_str) == Some("review-topology") && m.get("dimension").and_then(Value::as_str) == Some("topology") && m.get("intent_contract").is_some_and(intent_contract_ok);
    let positive = round.is_some_and(|r| r > 0.0);
    let plain_round = has_only_keys(m, &META_KEYS) && positive;
    let review = keys_with("intent_review") && positive && m.get("intent_review").is_some_and(intent_review_ok);
    topology || plain_round || review
}

/// 원본 `askSchema.safeParse(...).success`.
fn ask_schema_ok(args: &Value) -> bool {
    let Some(questions) = args.get("questions").and_then(Value::as_array).filter(|q| !q.is_empty()) else { return false };
    questions.iter().all(question_ok)
}

fn question_ok(v: &Value) -> bool {
    let Some(q) = v.as_object() else { return false };
    let Some(text) = q.get("question").and_then(Value::as_str) else { return false };
    let Some(options) = q.get("options").and_then(Value::as_array) else { return false };
    let mut labels: Vec<&str> = Vec::new();
    for option in options {
        let Some(label) = option.get("label").and_then(Value::as_str).filter(|l| !super::reserved_label(l)) else { return false };
        labels.push(label);
    }
    let gate_ok = |g: &Value| g.get("stage").and_then(Value::as_str).is_some_and(|s| ["deep-interview", "ralplan", "ultragoal"].contains(&s)) && g.get("kind").and_then(Value::as_str).is_some_and(|k| ["question", "approval", "execution"].contains(&k));
    if !q.get("id").is_some_and(Value::is_string)
        || text.is_empty()
        || js_trim(text).is_empty()
        || !optional(q, "multi", Value::is_boolean)
        || !optional(q, "recommended", Value::is_number)
        || !optional(q, "deepInterview", deep_meta_ok)
        || !optional(q, "workflowGate", gate_ok)
    {
        return false;
    }
    // 정제 규칙(`superRefine`).
    let Some(deep) = q.get("deepInterview") else { return true };
    if gjc_ui::deep_interview::is_workflow_placeholder(text) {
        return false;
    }
    if let Some(g) = q.get("workflowGate")
        && (g.get("stage").and_then(Value::as_str) != Some("deep-interview") || g.get("kind").and_then(Value::as_str) != Some("question"))
    {
        return false;
    }
    let contract = deep.get("intent_contract");
    let review = deep.get("intent_review");
    if contract.is_some() && review.is_some() {
        return false;
    }
    if contract.is_some() && (!is_zero(deep.get("round")) || deep.get("component").and_then(Value::as_str) != Some("review-topology") || deep.get("dimension").and_then(Value::as_str) != Some("topology")) {
        return false;
    }
    if review.is_some() && deep.get("round").and_then(Value::as_f64).unwrap_or(0.0) <= 0.0 {
        return false;
    }
    if (contract.is_some() || review.is_some()) && q.get("multi") == Some(&Value::Bool(true)) {
        return false;
    }
    let confirmation = list(contract, "confirmation_options");
    let approval = list(review, "approval_options");
    unique(&confirmation) && unique(&approval) && confirmation.iter().chain(&approval).all(|l| labels.contains(l))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code(r: &RawArgumentValidation) -> &'static str {
        match r {
            RawArgumentValidation::Reject { code, .. } => code,
            RawArgumentValidation::Accept(_) => "accept",
            RawArgumentValidation::Passthrough => "passthrough",
        }
    }

    fn contract() -> Value {
        json!({"items": [{"id": "artifact:cli", "category": "artifact", "statement": "CLI를 만든다"}], "confirmation_options": ["맞다"]})
    }

    #[test]
    fn 공백뿐인_질문은_단계와_상관없이_거절하고_단계에서는_하나의_질문과_메타를_요구한다() {
        let blank = json!({"questions": [{"id": "a", "question": "  ", "options": []}]});
        let r = recover_round_zero_intent_contract(&blank, None);
        assert_eq!(r, RawArgumentValidation::Reject { code: "ask-question-body-required", rejected_keys: vec!["questions[0].question".into()], hint: None });
        let two = json!({"questions": [{"id": "a", "question": "q1", "options": []}, {"id": "b", "question": "q2", "options": []}]});
        assert_eq!(code(&recover_round_zero_intent_contract(&two, None)), "passthrough");
        assert_eq!(code(&recover_round_zero_intent_contract(&two, Some(AskStage::Topology))), "ask-deep-interview-single-question-required");
        let bare = json!({"questions": [{"id": "a", "question": "q1", "options": [], "deepInterview": null}]});
        let RawArgumentValidation::Reject { code, rejected_keys, hint } = recover_round_zero_intent_contract(&bare, Some(AskStage::PostTopology)) else { panic!() };
        assert_eq!((code, rejected_keys), ("ask-deep-interview-metadata-required", vec!["questions[0].deepInterview".to_string()]));
        assert!(hint.unwrap().starts_with("Use a positive round"));
    }

    #[test]
    fn 자리표시_본문과_빠진_위상_필드는_이름을_대어_거절한다() {
        let todo = json!({"questions": [{"id": "a", "question": "TODO", "options": [], "deepInterview": {"round": 1}}]});
        assert_eq!(code(&recover_round_zero_intent_contract(&todo, None)), "ask-deep-interview-question-body-required");
        let legacy = json!({"questions": [{"id": "a", "question": "Round 2 | Targeting: x | Ambiguity: 30%\n  n/a ", "options": []}]});
        assert_eq!(code(&recover_round_zero_intent_contract(&legacy, None)), "ask-deep-interview-question-body-required");
        let partial = json!({"questions": [{"id": "a", "question": "q", "options": [], "deepInterview": {"round": 0, "component": "review-topology", "dimension": "topology"}}]});
        let RawArgumentValidation::Reject { code, rejected_keys, .. } = recover_round_zero_intent_contract(&partial, Some(AskStage::Topology)) else { panic!() };
        assert_eq!((code, rejected_keys.len()), ("ask-round-zero-metadata-requires-full-topology-fields", 2));
        assert_eq!(code_of(&partial, None), "passthrough");
    }

    fn code_of(v: &Value, stage: Option<AskStage>) -> &'static str {
        code(&recover_round_zero_intent_contract(v, stage))
    }

    #[test]
    fn 옛_계약_검토_쌍은_검토를_빼고_되살리고_어긋나면_코드_없이_거절한다() {
        let review = json!({"observed_items": contract()["items"], "supporting_substitutions": [], "approval_options": ["승인"]});
        let mut args = json!({"questions": [{"id": "a", "question": "범위가 맞나요?", "options": [{"label": "맞다"}, {"label": "승인"}], "deepInterview": {"round": 0, "component": "review-topology", "dimension": "topology", "ambiguity": 1, "intent_contract": contract(), "intent_review": review}}]});
        let RawArgumentValidation::Accept(recovered) = recover_round_zero_intent_contract(&args, Some(AskStage::Topology)) else { panic!() };
        assert!(recovered["questions"][0]["deepInterview"].get("intent_review").is_none());
        assert_eq!(recovered["questions"][0]["deepInterview"]["intent_contract"], contract());
        // 검토 단계 밖(후위상)에서는 쌍을 받지 않는다.
        assert_eq!(code_of(&args, Some(AskStage::PostTopology)), "");
        // 표시되지 않은 승인 라벨은 거절한다.
        args["questions"][0]["options"] = json!([{"label": "맞다"}]);
        assert_eq!(code_of(&args, Some(AskStage::Topology)), "");
        // 빈 권한은 코드가 있는 거절이다.
        args["questions"][0]["deepInterview"]["intent_contract"]["items"] = json!([]);
        assert_eq!(code_of(&args, Some(AskStage::Topology)), "ask-intent-contract-requires-non-empty-authority");
    }

    #[test]
    fn 검토만_있는_round_0과_다른_게이트는_코드로_거절한다() {
        let review = json!({"questions": [{"id": "a", "question": "q", "options": [], "deepInterview": {"round": 0, "component": "c", "dimension": "d", "ambiguity": 0.5, "intent_review": {}}}]});
        assert_eq!(code_of(&review, None), "ask-intent-review-requires-positive-round");
        let gate = json!({"questions": [{"id": "a", "question": "q", "options": [], "workflowGate": {"stage": "ralplan", "kind": "question"}, "deepInterview": {"round": 1, "component": "c", "dimension": "d", "ambiguity": 0.5, "intent_review": {}}}]});
        assert_eq!(code_of(&gate, None), "ask-deep-interview-metadata-requires-deep-interview-gate");
    }
}
