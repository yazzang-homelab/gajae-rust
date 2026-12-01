//! 질문 게이트 코덱. 원본 `question-gate-codec.ts`와 그것이 기대는 `workflow-gate-schema.ts`·`workflow-gate-types.ts`
//! (`schemaHash`·`compileGateSchema`·`validateGateAnswer`·`buildAskGateAnswerSchema`·`validateAskGateStageState`)의 질문 길 부분.
//!
//! 게이트 스키마의 `pattern`은 `decode_ask_gate`가 `schema_hash`로 직접 만든 스키마와 같음을 먼저 증명한 뒤에야 컴파일되므로
//! 이 길에서 만나는 패턴은 `\S` 하나뿐이다. 그 밖의 패턴은 정규식 엔진이 없어 검사할 수 없으니 컴파일 실패(= 지원하지 않는 게이트)로 본다.

use serde_json::{Map, Value, json};

use crate::public::{canonical_json, sha256_hex};
use crate::util::is_js_space;

const MAX_TEXT: usize = 4096;
const GATE_OTHER_OPTION: &str = "Other (type your own)";
const SUPPORTED_KEYWORDS: [&str; 19] = [
    "type", "enum", "const", "properties", "required", "additionalProperties", "items", "minLength", "maxLength", "pattern", "minItems", "maxItems", "uniqueItems", "minimum", "maximum", "title",
    "description", "oneOf", "anyOf",
];
const SUPPORTED_TYPES: [&str; 7] = ["string", "number", "integer", "boolean", "object", "array", "null"];
const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_DEPTH: usize = 16;
const MAX_PROPERTIES: usize = 256;
const MAX_ENUM_VALUES: usize = 512;
const MAX_ANSWER_BYTES: usize = 256 * 1024;

/// 원본 `schemaHash`.
pub fn schema_hash(schema: &Value) -> String {
    sha256_hex(&canonical_json(Some(schema)))
}

fn has_non_space(text: &str) -> bool {
    text.chars().any(|c| !is_js_space(c))
}

/// 원본 `boundedText`: 공백뿐이 아니고 UTF-8 바이트가 `max` 이하인 글.
fn bounded_text(value: Option<&Value>, max: usize) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| has_non_space(s) && s.len() <= max)
}

fn only_keys(value: &Map<String, Value>, permitted: &[&str]) -> bool {
    value.keys().all(|k| permitted.contains(&k.as_str()))
}

// ───────────────────────────── 게이트 스키마(워크플로 게이트 스키마 래퍼) ─────────────────────────────

fn is_non_negative_int(value: &Value) -> bool {
    value.as_f64().is_some_and(|f| f.fract() == 0.0 && f >= 0.0)
}

/// 원본 `walkSchema`: 스키마 모양 검사(지원 키워드·크기·깊이).
fn walk_schema(schema: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    let Some(object) = schema.as_object() else { return false };
    if object.keys().any(|k| !SUPPORTED_KEYWORDS.contains(&k.as_str())) {
        return false;
    }
    if let Some(t) = object.get("type")
        && !t.as_str().is_some_and(|t| SUPPORTED_TYPES.contains(&t))
    {
        return false;
    }
    if let Some(e) = object.get("enum")
        && !e.as_array().is_some_and(|e| e.len() <= MAX_ENUM_VALUES)
    {
        return false;
    }
    if ["title", "description"].iter().any(|k| object.get(*k).is_some_and(|v| !v.is_string())) {
        return false;
    }
    if let Some(p) = object.get("pattern")
        && p.as_str() != Some("\\S")
    {
        return false;
    }
    if ["minLength", "maxLength", "minItems", "maxItems"].iter().any(|k| object.get(*k).is_some_and(|v| !is_non_negative_int(v))) {
        return false;
    }
    if object.get("uniqueItems").is_some_and(|v| !v.is_boolean()) || ["minimum", "maximum"].iter().any(|k| object.get(*k).is_some_and(|v| !v.is_number())) {
        return false;
    }
    if object.get("required").is_some_and(|r| !r.as_array().is_some_and(|r| r.iter().all(Value::is_string))) {
        return false;
    }
    if let Some(properties) = object.get("properties") {
        let Some(properties) = properties.as_object() else { return false };
        if properties.len() > MAX_PROPERTIES || !properties.values().all(|p| walk_schema(p, depth + 1)) {
            return false;
        }
    }
    if let Some(extra) = object.get("additionalProperties")
        && !extra.is_boolean()
        && !(extra.is_object() && walk_schema(extra, depth + 1))
    {
        return false;
    }
    if let Some(items) = object.get("items")
        && !walk_schema(items, depth + 1)
    {
        return false;
    }
    for combiner in ["oneOf", "anyOf"] {
        if let Some(branches) = object.get(combiner)
            && !branches.as_array().is_some_and(|b| b.iter().all(|s| walk_schema(s, depth + 1)))
        {
            return false;
        }
    }
    true
}

/// 원본 `assertSupportedGateSchema`.
fn supported_gate_schema(schema: &Value) -> bool {
    canonical_json(Some(schema)).len() <= MAX_SCHEMA_BYTES && walk_schema(schema, 0)
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|f| f.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        _ => value.is_null(),
    }
}

/// 원본 `validateValue`: 값이 스키마에 안 맞는 곳마다 `{path, keyword, message, expected?}` 오류를 `errors`에 쌓는다.
fn validate_value(schema: &Value, value: &Value, path: &str, errors: &mut Vec<Value>) {
    let canon = |v: &Value| canonical_json(Some(v));
    let error = |errors: &mut Vec<Value>, path: &str, keyword: &str, message: String, expected: Option<Value>| {
        let mut entry = json!({"path": path, "keyword": keyword, "message": message});
        if let Some(expected) = expected {
            entry["expected"] = expected;
        }
        errors.push(entry);
    };
    if let Some(kind) = schema.get("type").and_then(Value::as_str)
        && !type_matches(kind, value)
    {
        error(errors, path, "type", format!("expected {kind}"), Some(json!(kind)));
        return;
    }
    if let Some(expected) = schema.get("const")
        && canon(value) != canon(expected)
    {
        error(errors, path, "const", "value does not equal const".into(), Some(expected.clone()));
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.iter().any(|o| canon(o) == canon(value))
    {
        error(errors, path, "enum", "value not in enum".into(), Some(Value::Array(options.clone())));
    }
    if let Some(text) = value.as_str() {
        let count = text.chars().count() as u64;
        if let Some(m) = schema.get("minLength").and_then(Value::as_u64)
            && count < m
        {
            error(errors, path, "minLength", format!("shorter than {m}"), Some(json!(m)));
        }
        if let Some(m) = schema.get("maxLength").and_then(Value::as_u64)
            && count > m
        {
            error(errors, path, "maxLength", format!("longer than {m}"), Some(json!(m)));
        }
        if let Some(pattern) = schema.get("pattern")
            && !has_non_space(text)
        {
            let pattern = pattern.as_str().unwrap_or("");
            error(errors, path, "pattern", format!("does not match pattern {pattern}"), Some(json!(pattern)));
        }
    }
    if let Some(n) = value.as_f64() {
        if let Some(m) = schema.get("minimum").and_then(Value::as_f64)
            && n < m
        {
            error(errors, path, "minimum", format!("less than {}", number_text(schema.get("minimum"))), schema.get("minimum").cloned());
        }
        if let Some(m) = schema.get("maximum").and_then(Value::as_f64)
            && n > m
        {
            error(errors, path, "maximum", format!("greater than {}", number_text(schema.get("maximum"))), schema.get("maximum").cloned());
        }
    }
    if let Some(object) = value.as_object() {
        for required in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !object.contains_key(required) {
                error(errors, &format!("{path}/{required}"), "required", "missing required property".into(), None);
            }
        }
        for (key, item) in object {
            let child = format!("{path}/{key}");
            if let Some(property) = schema["properties"].get(key.as_str()) {
                validate_value(property, item, &child, errors);
            } else if schema.get("additionalProperties") == Some(&json!(false)) {
                error(errors, &child, "additionalProperties", "unexpected property".into(), None);
            } else if let Some(extra) = schema.get("additionalProperties").filter(|e| e.is_object()) {
                validate_value(extra, item, &child, errors);
            }
        }
    }
    if let Some(items) = value.as_array() {
        let len = items.len() as u64;
        if let Some(m) = schema.get("minItems").and_then(Value::as_u64)
            && len < m
        {
            error(errors, path, "minItems", format!("fewer than {m} items"), Some(json!(m)));
        }
        if let Some(m) = schema.get("maxItems").and_then(Value::as_u64)
            && len > m
        {
            error(errors, path, "maxItems", format!("more than {m} items"), Some(json!(m)));
        }
        if schema.get("uniqueItems") == Some(&json!(true)) {
            let mut seen: Vec<String> = Vec::new();
            for item in items {
                let key = canon(item);
                if seen.contains(&key) {
                    error(errors, path, "uniqueItems", "array items must be unique".into(), None);
                    break;
                }
                seen.push(key);
            }
        }
        if let Some(item_schema) = schema.get("items").filter(|i| !i.is_null()) {
            for (i, item) in items.iter().enumerate() {
                validate_value(item_schema, item, &format!("{path}/{i}"), errors);
            }
        }
    }
    for combiner in ["oneOf", "anyOf"] {
        if let Some(branches) = schema.get(combiner).and_then(Value::as_array) {
            let matched = branches
                .iter()
                .filter(|b| {
                    let mut sub = Vec::new();
                    validate_value(b, value, path, &mut sub);
                    sub.is_empty()
                })
                .count();
            if (combiner == "oneOf" && matched != 1) || (combiner == "anyOf" && matched == 0) {
                error(errors, path, combiner, format!("value did not satisfy {combiner}"), None);
            }
        }
    }
}

/// JS 숫자를 글로 쓴 모양(`${schema.minimum}`).
fn number_text(value: Option<&Value>) -> String {
    value.map_or_else(String::new, |v| gjc_sdk_state::js::js_json(v, None))
}

/// 원본 `validateGateAnswer`의 오류 목록(비면 통과). 답이 `MAX_ANSWER_BYTES`를 넘으면 그 하나뿐이다.
pub fn gate_answer_errors(schema: &Value, answer: &Value) -> Vec<Value> {
    let mut errors = Vec::new();
    if canonical_json(Some(answer)).len() > MAX_ANSWER_BYTES {
        errors.push(json!({"path": "#", "keyword": "maxAnswerBytes", "message": "answer too large"}));
        return errors;
    }
    validate_value(schema, answer, "#", &mut errors);
    errors
}

/// 원본 `validateGateAnswer(compileGateSchema(schema), …) === null`(크기 상한 포함).
fn gate_answer_valid(schema: &Value, answer: &Value) -> bool {
    gate_answer_errors(schema, answer).is_empty()
}

// ───────────────────────────── 질문 게이트 스키마·단계 상태 ─────────────────────────────

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn bounded_string(value: Option<&Value>, max: usize) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| !s.is_empty() && char_count(s) <= max)
}

fn valid_confused_terms(value: &Value) -> bool {
    value.as_array().is_some_and(|terms| terms.len() <= 32 && terms.iter().all(|t| bounded_string(Some(t), 256)))
}

fn valid_reference(value: &Value) -> bool {
    let Some(reference) = value.as_object() else { return false };
    if !only_keys(reference, &["reference_id", "label", "origin", "url", "excerpt"]) || !["reference_id", "label", "origin"].iter().all(|k| reference.contains_key(*k)) {
        return false;
    }
    ["reference_id", "label", "origin"].iter().all(|k| bounded_string(reference.get(*k), 256)) && ["url", "excerpt"].iter().all(|k| reference.get(*k).is_none_or(|v| bounded_string(Some(v), 2048)))
}

/// 원본 `validateAskGateStageState`(던지는 대신 참/거짓).
pub fn valid_ask_gate_stage_state(value: &Value) -> bool {
    let Some(state) = value.as_object() else { return false };
    const ALLOWED: [&str; 18] = [
        "question_id", "multi", "allow_empty", "options", "other_option", "clarification_action", "navigation_label", "deep_interview_metadata", "round", "round_id", "component", "dimension", "mode",
        "challenge_mode", "ambiguity", "topology_gate", "confused_terms", "references",
    ];
    if !only_keys(state, &ALLOWED) {
        return false;
    }
    let options_ok = state.get("options").and_then(Value::as_array).is_some_and(|o| o.iter().all(|x| bounded_string(Some(x), 256)));
    if !bounded_string(state.get("question_id"), 256)
        || !state.get("multi").is_some_and(Value::is_boolean)
        || !state.get("allow_empty").is_some_and(Value::is_boolean)
        || !options_ok
        || state.get("other_option") != Some(&json!(GATE_OTHER_OPTION))
        || state.get("clarification_action") != Some(&json!("clarify"))
    {
        return false;
    }
    if state.get("navigation_label").is_some_and(|n| n != "Next" && n != "Done") {
        return false;
    }
    if ["round_id", "component", "dimension"].iter().any(|k| state.get(*k).is_some_and(|v| !bounded_string(Some(v), 128))) || ["mode", "challenge_mode"].iter().any(|k| state.get(*k).is_some_and(|v| !bounded_string(Some(v), 256))) {
        return false;
    }
    if state.get("deep_interview_metadata").is_some_and(|v| !v.is_boolean()) || state.get("topology_gate").is_some_and(|v| !v.is_boolean()) {
        return false;
    }
    if state.get("round").is_some_and(|r| !r.as_f64().is_some_and(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 && f >= 0.0)) {
        return false;
    }
    if state.get("ambiguity").is_some_and(|a| !a.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f))) {
        return false;
    }
    if state.get("confused_terms").is_some_and(|t| !valid_confused_terms(t)) {
        return false;
    }
    !state.get("references").is_some_and(|r| !r.as_array().is_some_and(|r| r.len() <= 32 && r.iter().all(valid_reference)))
}

/// 원본 `buildAskGateAnswerSchema(question, labels)`(`customMaxLength` 없는 형태).
pub fn build_ask_gate_answer_schema(multi: bool, allow_empty: bool, labels: &[String]) -> Value {
    build_ask_gate_answer_schema_with(multi, allow_empty, labels, None)
}

/// 원본 `buildAskGateAnswerSchema`의 `customMaxLength`까지 받는 형태(심화 면접 질문의 직접 입력 상한).
pub fn build_ask_gate_answer_schema_with(multi: bool, allow_empty: bool, labels: &[String], custom_max_length: Option<u64>) -> Value {
    // 키 차례는 원본 객체 리터럴대로: type, minLength, maxLength, pattern, description.
    let custom = |description: Option<&str>| {
        let mut custom = json!({"type": "string", "minLength": 1});
        if let Some(max) = custom_max_length {
            custom["maxLength"] = json!(max);
        }
        custom["pattern"] = json!("\\S");
        if let Some(description) = description {
            custom["description"] = json!(description);
        }
        custom
    };
    let selected_base = json!({"type": "array", "items": {"type": "string", "enum": labels}, "uniqueItems": true});
    let mut selected_only = selected_base.clone();
    selected_only["minItems"] = json!(if allow_empty { 0 } else { 1 });
    if !multi {
        selected_only["maxItems"] = json!(1);
    }
    let mut selected_with_other = selected_base.clone();
    if !multi {
        selected_with_other["maxItems"] = json!(0);
    }
    json!({
        "type": "object",
        "properties": {
            "selected": selected_base,
            "other": {"type": "boolean", "description": "set true to provide a free-text answer in `custom`"},
            "custom": custom(Some("free-text answer; required when `other` is true")),
            "action": {"type": "string", "enum": ["answer", "clarify"], "description": "set to `clarify` to ask about the choices without answering the round"},
            "question": {"type": "string", "minLength": 1, "pattern": "\\S", "description": "clarification question; required when action is `clarify`"},
        },
        "additionalProperties": false,
        "anyOf": [
            {"type": "object", "properties": {"selected": selected_only, "other": {"const": false}, "action": {"const": "answer"}}, "required": ["selected"], "additionalProperties": false},
            {
                "type": "object",
                "properties": {"selected": selected_with_other, "other": {"const": true}, "custom": custom(None), "action": {"const": "answer"}},
                "required": ["selected", "other", "custom"],
                "additionalProperties": false,
            },
            {"type": "object", "properties": {"action": {"const": "clarify"}, "question": {"type": "string", "minLength": 1, "pattern": "\\S"}}, "required": ["action", "question"], "additionalProperties": false},
        ],
    })
}

// ───────────────────────────── 공개 답 스키마·코덱 ─────────────────────────────

fn bounded_answer_text(description: &str) -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": MAX_TEXT, "pattern": "\\S", "description": description, "x-maxUtf8Bytes": MAX_TEXT})
}

/// 원본 `buildCoordinatorAskAnswerSchema(optionIds, multi, allowEmpty)`(선택지 id가 있는 형태).
pub fn build_coordinator_ask_answer_schema(option_ids: &[String], multi: bool, allow_empty: bool) -> Value {
    let selected_base = json!({"type": "array", "items": {"type": "string", "enum": option_ids}, "uniqueItems": true});
    let mut selected_only = selected_base.clone();
    selected_only["minItems"] = json!(if allow_empty { 0 } else { 1 });
    if !multi {
        selected_only["maxItems"] = json!(1);
    }
    let mut selected_with_other = selected_base.clone();
    selected_with_other["maxItems"] = json!(0);
    let branch_text = "At least one non-whitespace character; maxLength counts Unicode code points and x-maxUtf8Bytes counts UTF-8 bytes.";
    json!({
        "title": "CoordinatorQuestionAnswerV1",
        "type": "object",
        "properties": {
            "selected": selected_base,
            "other": {"type": "boolean", "description": "set true to provide a free-text answer in `custom`"},
            "custom": bounded_answer_text("free-text answer; required when `other` is true"),
            "action": {"type": "string", "enum": ["answer", "clarify"], "description": "set to `clarify` to ask about the choices without answering the round"},
            "question": bounded_answer_text("clarification question; required when action is `clarify`"),
        },
        "additionalProperties": false,
        "oneOf": [
            {"type": "object", "properties": {"selected": selected_only, "other": {"const": false}, "action": {"const": "answer"}}, "required": ["selected"], "additionalProperties": false},
            {
                "type": "object",
                "properties": {"selected": selected_with_other, "other": {"const": true}, "custom": bounded_answer_text(branch_text), "action": {"const": "answer"}},
                "required": ["selected", "other", "custom"],
                "additionalProperties": false,
            },
            {"type": "object", "properties": {"action": {"const": "clarify"}, "question": bounded_answer_text(branch_text)}, "required": ["action", "question"], "additionalProperties": false},
        ],
    })
}

/// 원본 `decodeAskGateV1`: 지원하는 질문 게이트이면 비공개 코덱(WAL의 `codec`)을 낸다.
pub fn decode_ask_gate(gate: &Value) -> Option<Value> {
    let stage = gate.get("stage").and_then(Value::as_str)?;
    let kind = gate.get("kind").and_then(Value::as_str)?;
    if !matches!(format!("{stage}/{kind}").as_str(), "deep-interview/question" | "ralplan/question" | "ultragoal/question" | "ralplan/approval") {
        return None;
    }
    let context = gate.get("context").filter(|c| c.is_object())?;
    if !bounded_text(context.get("prompt"), MAX_TEXT) || context.get("prompt") != context.get("title") {
        return None;
    }
    let options = gate.get("options").and_then(Value::as_array).filter(|o| o.len() <= 32)?;
    let mut labels: Vec<String> = Vec::new();
    let mut recommended: Option<usize> = None;
    for option in options {
        let option = option.as_object()?;
        let value = option.get("value").and_then(Value::as_object)?;
        let label = option.get("label");
        if !bounded_text(label, 256) || !only_keys(value, &["selected"]) {
            return None;
        }
        let selected = value.get("selected").and_then(Value::as_array)?;
        let label = label.and_then(Value::as_str)?;
        if selected.len() != 1 || selected[0].as_str() != Some(label) || labels.iter().any(|l| l == label) {
            return None;
        }
        match option.get("description") {
            Some(d) if d == "recommended" => {
                if recommended.is_some() {
                    return None;
                }
                recommended = Some(labels.len());
            }
            Some(_) => return None,
            None => {}
        }
        labels.push(label.to_string());
    }
    let state = context.get("stage_state")?;
    if !valid_ask_gate_stage_state(state) || state["options"].as_array().is_none_or(|o| o.len() != labels.len() || o.iter().zip(&labels).any(|(a, b)| a.as_str() != Some(b))) {
        return None;
    }
    let multi = state["multi"].as_bool()?;
    let allow_empty = state["allow_empty"].as_bool()?;
    let hash = gate.get("schema_hash").and_then(Value::as_str)?;
    if hash != schema_hash(&build_ask_gate_answer_schema(multi, allow_empty, &labels)) {
        return None;
    }
    let schema = gate.get("schema")?;
    if !supported_gate_schema(schema) || schema_hash(schema) != hash || !options.iter().all(|o| gate_answer_valid(schema, &o["value"])) {
        return None;
    }
    Some(json!({
        "schema_version": 1,
        "labels": labels,
        "recommended_index": recommended,
        "multi": multi,
        "allow_empty": allow_empty,
        "other_allowed": true,
        "clarification_allowed": true,
    }))
}

/// 원본 `projectAskGateQuestion`의 입력 가운데 WAL 질문 기록에서 오는 값들.
pub struct ProjectedQuestion<'a> {
    pub question: &'a Value,
    pub status: &'a str,
    pub reason: Value,
    pub answer_binding: Option<&'a str>,
}

/// 원본 `projectAskGateQuestion`.
pub fn project_ask_gate_question(input: &ProjectedQuestion) -> Value {
    let question = input.question;
    let codec = &question["codec"];
    let labels: Vec<&str> = codec["labels"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let multi = codec["multi"] == true;
    let allow_empty = codec["allow_empty"] == true;
    let ids: Vec<String> = (0..labels.len()).map(|i| format!("opt_{i}")).collect();
    let options: Vec<Value> = labels.iter().enumerate().map(|(i, label)| json!({"id": format!("opt_{i}"), "label": label, "recommended": codec["recommended_index"].as_u64() == Some(i as u64)})).collect();
    let mut out = json!({
        "schema_version": 1,
        "question_id": question["question_id"],
        "session_id": question["session_id"],
        "turn_id": question["turn_id"],
        "status": input.status,
        "stage": question["stage"],
        "kind": question["kind"],
        "prompt": question["prompt"],
        "multi": multi,
        "allow_empty": allow_empty,
        "options": options,
        "other_allowed": true,
        "clarification_allowed": true,
        "answer_schema": build_coordinator_ask_answer_schema(&ids, multi, allow_empty),
        "created_at": question["created_at"],
        "updated_at": question["updated_at"],
        "answered_at": question["answered_at"],
        "reason": input.reason,
    });
    if input.status == "pending"
        && let Some(binding) = input.answer_binding.filter(|b| !b.is_empty())
    {
        out["answer_binding"] = json!(binding);
    }
    out
}

fn is_option_id(item: &str, label_count: usize) -> bool {
    let Some(digits) = item.strip_prefix("opt_") else { return false };
    let canonical = digits.len() == 1 || (digits.len() == 2 && !digits.starts_with('0'));
    canonical && digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<usize>().is_ok_and(|n| n < 32 && n < label_count)
}

/// 원본 `validateCoordinatorAskAnswer`: 틀리면 `None`.
pub fn validate_coordinator_ask_answer(codec: &Value, answer: &Value) -> Option<Value> {
    let answer = answer.as_object()?;
    if answer.get("action") == Some(&json!("clarify")) {
        return (only_keys(answer, &["action", "question"]) && bounded_text(answer.get("question"), MAX_TEXT)).then(|| json!({"action": "clarify", "question": answer["question"]}));
    }
    let label_count = codec["labels"].as_array().map_or(0, Vec::len);
    let selected = answer.get("selected").and_then(Value::as_array)?;
    let mut unique: Vec<&str> = Vec::new();
    for item in selected {
        let item = item.as_str()?;
        if unique.contains(&item) {
            return None;
        }
        unique.push(item);
    }
    if !only_keys(answer, &["selected", "other", "custom", "action"])
        || answer.get("action").is_some_and(|a| a != "answer")
        || selected.len() > 32
        || !unique.iter().all(|i| is_option_id(i, label_count))
        || (codec["multi"] != true && selected.len() > 1)
    {
        return None;
    }
    if answer.get("other") == Some(&json!(true)) {
        return (selected.is_empty() && bounded_text(answer.get("custom"), MAX_TEXT)).then(|| json!({"selected": [], "other": true, "custom": answer["custom"]}));
    }
    if answer.get("other").is_some_and(|o| o != &json!(false)) || answer.contains_key("custom") || (codec["allow_empty"] != true && selected.is_empty()) {
        return None;
    }
    let mut out = json!({"selected": selected});
    if answer.get("other") == Some(&json!(false)) {
        out["other"] = json!(false);
    }
    Some(out)
}

/// 원본 `translateCoordinatorAskAnswer`: 공개 `opt_N`을 게이트의 선택지 글로 바꾼다.
pub fn translate_coordinator_ask_answer(codec: &Value, answer: &Value) -> Value {
    if answer.get("action").is_some() {
        return answer.clone();
    }
    let labels = codec["labels"].as_array().cloned().unwrap_or_default();
    let mut out = answer.clone();
    out["selected"] = Value::Array(
        answer["selected"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|id| id[4..].parse::<usize>().ok()).map(|i| labels.get(i).cloned().unwrap_or(Value::Null)).collect(),
    );
    out
}

/// 원본 `createAnswerBinding`: 무작위 32바이트의 base64url.
pub fn create_answer_binding() -> String {
    use base64::Engine;
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut bytes).expect("system random");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 원본 `answerBindingMatches`(길이가 같을 때 시간이 일정한 비교).
pub fn answer_binding_matches(binding: &str, expected: &str) -> bool {
    let (left, right) = (binding.as_bytes(), expected.as_bytes());
    left.len() == right.len() && left.iter().zip(right).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(labels: &[&str], multi: bool, allow_empty: bool, recommended: Option<usize>) -> Value {
        let labels: Vec<String> = labels.iter().map(|l| l.to_string()).collect();
        let schema = build_ask_gate_answer_schema(multi, allow_empty, &labels);
        let options: Vec<Value> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let mut o = json!({"value": {"selected": [l]}, "label": l});
                if recommended == Some(i) {
                    o["description"] = json!("recommended");
                }
                o
            })
            .collect();
        json!({
            "type": "workflow_gate", "gate_id": "wg_x_deep-interview_000001", "stage": "deep-interview", "kind": "question",
            "schema_hash": schema_hash(&schema), "schema": schema, "options": options,
            "context": {"title": "어느 쪽?", "prompt": "어느 쪽?", "stage_state": {"question_id": "q1", "multi": multi, "options": labels, "other_option": GATE_OTHER_OPTION, "clarification_action": "clarify", "allow_empty": allow_empty}},
            "created_at": "2026-01-01T00:00:00.000Z", "required": true, "runtime_turn_id": "rt-1",
        })
    }

    #[test]
    fn 지원하는_게이트는_비공개_코덱으로_풀린다() {
        let codec = decode_ask_gate(&gate(&["빠르게", "안전하게"], false, false, Some(1))).expect("codec");
        assert_eq!(codec, json!({"schema_version": 1, "labels": ["빠르게", "안전하게"], "recommended_index": 1, "multi": false, "allow_empty": false, "other_allowed": true, "clarification_allowed": true}));
    }

    #[test]
    fn 해시가_다르거나_선택지가_어긋난_게이트는_거절한다() {
        let mut changed = gate(&["가", "나"], false, false, None);
        changed["schema_hash"] = json!("0".repeat(64));
        assert!(decode_ask_gate(&changed).is_none());
        let mut dup = gate(&["가", "나"], false, false, None);
        dup["options"][1]["label"] = json!("가");
        assert!(decode_ask_gate(&dup).is_none());
        let mut stage = gate(&["가"], false, false, None);
        stage["stage"] = json!("autoresearch");
        assert!(decode_ask_gate(&stage).is_none());
        let mut prompt = gate(&["가"], false, false, None);
        prompt["context"]["title"] = json!("다름");
        assert!(decode_ask_gate(&prompt).is_none());
    }

    #[test]
    fn 답_검사는_선택지_수와_단일_복수_규칙을_따른다() {
        let single = decode_ask_gate(&gate(&["가", "나"], false, false, None)).unwrap();
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"selected": ["opt_1"]})), Some(json!({"selected": ["opt_1"]})));
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"selected": ["opt_1"], "other": false})), Some(json!({"selected": ["opt_1"], "other": false})));
        for bad in [json!({"selected": []}), json!({"selected": ["opt_0", "opt_1"]}), json!({"selected": ["opt_2"]}), json!({"selected": ["opt_01"]}), json!({"selected": ["opt_0", "opt_0"]}), json!({"selected": ["opt_0"], "extra": 1}), json!([]), json!({"selected": ["opt_0"], "custom": "x"})] {
            assert_eq!(validate_coordinator_ask_answer(&single, &bad), None, "{bad}");
        }
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"selected": [], "other": true, "custom": " 직접 "})), Some(json!({"selected": [], "other": true, "custom": " 직접 "})));
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"selected": [], "other": true, "custom": "  "})), None);
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"action": "clarify", "question": "무엇이 다른가요?"})), Some(json!({"action": "clarify", "question": "무엇이 다른가요?"})));
        assert_eq!(validate_coordinator_ask_answer(&single, &json!({"action": "clarify"})), None);
        let multi = decode_ask_gate(&gate(&["가", "나", "다"], true, true, None)).unwrap();
        assert!(validate_coordinator_ask_answer(&multi, &json!({"selected": ["opt_0", "opt_2"]})).is_some());
        assert!(validate_coordinator_ask_answer(&multi, &json!({"selected": []})).is_some());
    }

    #[test]
    fn 번역은_옵션_id를_게이트_글로_바꾸고_되묻기는_그대로_둔다() {
        let codec = decode_ask_gate(&gate(&["가", "나"], false, false, None)).unwrap();
        assert_eq!(translate_coordinator_ask_answer(&codec, &json!({"selected": ["opt_1"], "other": false})), json!({"selected": ["나"], "other": false}));
        assert_eq!(translate_coordinator_ask_answer(&codec, &json!({"action": "clarify", "question": "q"})), json!({"action": "clarify", "question": "q"}));
    }

    #[test]
    fn 공개_질문은_대기일_때만_바인딩을_싣고_스키마가_원본_모양이다() {
        let codec = decode_ask_gate(&gate(&["가", "나"], false, false, Some(0))).unwrap();
        let record = json!({"question_id": "wg_x", "session_id": "s", "turn_id": "t", "stage": "deep-interview", "kind": "question", "prompt": "어느 쪽?", "codec": codec, "created_at": "a", "updated_at": "b", "answered_at": null});
        let pending = project_ask_gate_question(&ProjectedQuestion { question: &record, status: "pending", reason: Value::Null, answer_binding: Some("BIND") });
        assert_eq!(pending["answer_binding"], "BIND");
        assert_eq!(pending["options"][0], json!({"id": "opt_0", "label": "가", "recommended": true}));
        assert_eq!(pending["answer_schema"]["oneOf"][0]["properties"]["selected"]["maxItems"], 1);
        let stale = project_ask_gate_question(&ProjectedQuestion { question: &record, status: "stale", reason: json!("terminal_uncertain"), answer_binding: Some("BIND") });
        assert!(stale.get("answer_binding").is_none());
        assert_eq!(create_answer_binding().len(), 43);
        assert!(answer_binding_matches("abc", "abc") && !answer_binding_matches("abc", "abd") && !answer_binding_matches("abc", "ab"));
    }
}
