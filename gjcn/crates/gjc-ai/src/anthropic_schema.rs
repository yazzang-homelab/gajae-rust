//! Anthropic 도구 `input_schema` 변환. 원본 `packages/ai/src/providers/anthropic.ts:4504-4930`을 옮긴 것이다.
//!
//! 두 단계다.
//! 1. 화이트리스트 정규화(`normalizeAnthropicToolSchema`): Anthropic 검증기가 받는 키만 남기고 나머지는 그 노드의
//!    `description` 끝에 `\n\n{키: 값, …}`으로 내려 적는다(모델이 제약을 글로는 보게).
//! 2. strict 계획(`buildAnthropicToolSchemaPlans`): 허용 목록(`bash`·`python`·`edit`·`find`)의 도구 가운데 닫힌 객체만으로
//!    된 스키마에 `strict: true`를 건다. 선택 매개변수 24개·유니온 16개·도구 20개 예산을 요청 전체에서 나눠 쓴다.
//!
//! 미구현(원본과 다른 점):
//! - 뿌리가 `anyOf`/`oneOf`/`allOf`인 스키마 펴기(`flattenToolRootCombinators`, `utils/schema/root-combinator.ts:90`).
//!   이 구현의 도구 6개에는 그런 뿌리가 없다. 그런 스키마가 오면 펴지 않고 정규화만 한다.
//! - 도구별 `strict: false` 지정(`tool.strict === false`이면 strict 후보에서 뺀다). [`gjc_core::ToolSpec`]에 그 필드가 없다.
//!   원본에서도 이 구현의 도구 6개는 지정하지 않는다.
//! - 순환 스키마(원본은 진행 중인 결과를 다시 쓰는 방식으로 푼다). JSON 값은 나무라서 순환이 없다.

use gjc_core::ToolSpec;
use crate::tool_wire::{COMBINATOR_KEYS, is_object_node, spill_to_description};
use serde_json::{Map, Value, json};

/// 모든 노드에 남기는 키. `anthropic.ts:4516-4531`.
const UNIVERSAL_KEEP: [&str; 14] =
    ["$ref", "$defs", "$schema", "definitions", "type", "anyOf", "oneOf", "allOf", "enum", "const", "description", "title", "default", "nullable"];
const OBJECT_KEEP: [&str; 3] = ["properties", "required", "additionalProperties"];
/// `minItems`는 값이 0이나 1일 때만 남긴다.
const ARRAY_KEEP: [&str; 3] = ["items", "prefixItems", "minItems"];
/// `format`은 값이 [`STRING_FORMATS`]에 있을 때만 남긴다.
const STRING_KEEP: [&str; 1] = ["format"];
const STRING_FORMATS: [&str; 10] = ["date-time", "time", "date", "duration", "email", "hostname", "uri", "ipv4", "ipv6", "uuid"];
/// `ANTHROPIC_STRICT_TOOL_ALLOWLIST`. `anthropic.ts:4553`.
const STRICT_TOOL_ALLOWLIST: [&str; 4] = ["bash", "python", "edit", "find"];
const MAX_STRICT_TOOLS: usize = 20;
const MAX_STRICT_OPTIONAL_PARAMETERS: usize = 24;
const MAX_STRICT_UNION_PARAMETERS: usize = 16;

/// `type`에서 `"null"`이 아닌 첫 스칼라 타입을 고른다(`["number","null"]` → `number`).
fn scalar_type(ty: Option<&Value>) -> Option<&str> {
    match ty {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).find(|s| *s != "null"),
        _ => None,
    }
}

fn per_type_keep(scalar: Option<&str>) -> &'static [&'static str] {
    match scalar {
        Some("object") => &OBJECT_KEEP,
        Some("array") => &ARRAY_KEEP,
        Some("string") => &STRING_KEEP,
        _ => &[],
    }
}

fn normalize_values(map: &Map<String, Value>) -> Value {
    Value::Object(map.iter().map(|(k, v)| (k.clone(), normalize_tool_schema(v))).collect())
}

/// `normalizeAnthropicToolSchema`. 키 순서는 원본처럼 입력 순서를 따르고, 새로 넣는 키(`additionalProperties`, `description`)는 끝에 붙는다.
pub fn normalize_tool_schema(schema: &Value) -> Value {
    let map = match schema {
        Value::Array(a) => return Value::Array(a.iter().map(normalize_tool_schema).collect()),
        Value::Object(m) => m,
        other => return other.clone(),
    };
    let scalar = scalar_type(map.get("type"));
    let keep = per_type_keep(scalar);
    let mut result = Map::new();
    let mut spill: Vec<(String, Value)> = Vec::new();
    for (key, value) in map {
        if UNIVERSAL_KEEP.contains(&key.as_str()) || keep.contains(&key.as_str()) {
            result.insert(key.clone(), value.clone());
        } else {
            spill.push((key.clone(), value.clone()));
        }
    }

    if scalar == Some("string")
        && let Some(Value::String(format)) = result.get("format")
        && !STRING_FORMATS.contains(&format.as_str())
    {
        let format = format.clone();
        result.shift_remove("format");
        spill.push(("format".into(), Value::String(format)));
    }
    if scalar == Some("array")
        && let Some(min_items) = result.get("minItems")
        && !min_items.as_f64().is_some_and(|n| n == 0.0 || n == 1.0)
    {
        let min_items = min_items.clone();
        result.shift_remove("minItems");
        spill.push(("minItems".into(), min_items));
    }
    if scalar == Some("object") && !result.contains_key("additionalProperties") {
        result.insert("additionalProperties".into(), Value::Bool(false));
    }

    if let Some(Value::Object(properties)) = result.get("properties") {
        let normalized = normalize_values(properties);
        result.insert("properties".into(), normalized);
    }
    if let Some(additional @ Value::Object(_)) = result.get("additionalProperties") {
        let normalized = normalize_tool_schema(additional);
        // 빈 스키마(`{}`)는 "무엇이든"이므로 `true`로 적는다.
        let value = if normalized.as_object().is_some_and(Map::is_empty) { Value::Bool(true) } else { normalized };
        result.insert("additionalProperties".into(), value);
    }
    if let Some(items @ (Value::Array(_) | Value::Object(_))) = result.get("items") {
        let normalized = normalize_tool_schema(items);
        result.insert("items".into(), normalized);
    }
    if let Some(prefix @ Value::Array(_)) = result.get("prefixItems") {
        let normalized = normalize_tool_schema(prefix);
        result.insert("prefixItems".into(), normalized);
    }
    for key in COMBINATOR_KEYS {
        if let Some(variants @ Value::Array(_)) = result.get(key) {
            let normalized = normalize_tool_schema(variants);
            result.insert(key.into(), normalized);
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(definitions)) = result.get(key) {
            let normalized = normalize_values(definitions);
            result.insert(key.into(), normalized);
        }
    }

    spill_to_description(&mut result, &spill);
    Value::Object(result)
}

/// `buildAnthropicBaseToolInputSchema`: 뿌리를 `type: "object"`로 맞추고(`properties`·`required`가 없으면 빈 값) 정규화한다.
fn base_input_schema(tool: &ToolSpec) -> Value {
    let wire = crate::tool_wire::wire_schema(&tool.parameters);
    let mut root = wire.as_object().cloned().unwrap_or_default();
    let properties = match root.get("properties") {
        Some(p @ Value::Object(_)) => p.clone(),
        _ => json!({}),
    };
    let required: Vec<Value> = match root.get("required") {
        Some(Value::Array(a)) => a.iter().filter(|v| v.is_string()).cloned().collect(),
        _ => Vec::new(),
    };
    root.insert("type".into(), json!("object"));
    root.insert("properties".into(), properties);
    root.insert("required".into(), Value::Array(required));
    crate::tool_wire::flatten_root_combinators(normalize_tool_schema(&Value::Object(root)))
}

/// 요청 하나에서 strict 스키마들이 나눠 쓰는 예산. `anthropic.ts:4717-4722`.
struct StrictBudget {
    optional_remaining: usize,
    union_remaining: usize,
    optional_count: usize,
    union_count: usize,
}

fn has_union_type(schema: &Map<String, Value>) -> bool {
    schema.get("type").is_some_and(Value::is_array) || schema.get("anyOf").is_some_and(Value::is_array)
}

fn has_null_variant(schema: &Map<String, Value>) -> bool {
    if let Some(Value::Array(types)) = schema.get("type")
        && types.iter().any(|t| t.as_str() == Some("null"))
    {
        return true;
    }
    matches!(schema.get("anyOf"), Some(Value::Array(variants)) if variants.iter().any(|v| v.get("type").and_then(Value::as_str) == Some("null")))
}

/// 선택 매개변수를 "필수이되 null 허용"으로 바꾼다(선택 예산이 떨어졌을 때). 유니온 예산이 없으면 `None`.
fn make_nullable(schema: Value, budget: &mut StrictBudget) -> Option<Value> {
    if let Value::Object(map) = &schema {
        if has_null_variant(map) {
            return Some(schema);
        }
        if let Some(Value::Array(variants)) = map.get("anyOf") {
            let mut variants = variants.clone();
            variants.push(json!({"type": "null"}));
            let mut out = map.clone();
            out.insert("anyOf".into(), Value::Array(variants));
            return Some(Value::Object(out));
        }
        if let Some(Value::Array(types)) = map.get("type") {
            let mut types = types.clone();
            types.push(json!("null"));
            let mut out = map.clone();
            out.insert("type".into(), Value::Array(types));
            return Some(Value::Object(out));
        }
    }
    if budget.union_remaining == 0 {
        return None;
    }
    budget.union_remaining -= 1;
    budget.union_count += 1;
    Some(json!({"anyOf": [schema, {"type": "null"}]}))
}

/// `normalizeAnthropicStrictSchemaNode`. strict로 보낼 수 없으면(열린 객체, 예산 초과) `None`.
fn strict_node(schema: &Value, budget: &mut StrictBudget) -> Option<Value> {
    let map = match schema {
        Value::Array(a) => return a.iter().map(|entry| strict_node(entry, budget)).collect::<Option<Vec<_>>>().map(Value::Array),
        Value::Object(m) => m,
        other => return Some(other.clone()),
    };
    // strict 도구 호출은 닫힌 객체만 받는다.
    if is_object_node(map) && map.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let mut result = map.clone();
    if has_union_type(&result) {
        if budget.union_remaining == 0 {
            return None;
        }
        budget.union_remaining -= 1;
        budget.union_count += 1;
    }

    if let Some(Value::Object(source)) = map.get("properties") {
        let original_required: Vec<&str> = match map.get("required") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let mut properties = Map::new();
        let mut required: Vec<Value> = Vec::new();
        for (name, property) in source {
            let normalized = strict_node(property, budget)?;
            if original_required.contains(&name.as_str()) {
                properties.insert(name.clone(), normalized);
                required.push(json!(name));
            } else if budget.optional_remaining > 0 {
                budget.optional_remaining -= 1;
                budget.optional_count += 1;
                properties.insert(name.clone(), normalized);
            } else {
                properties.insert(name.clone(), make_nullable(normalized, budget)?);
                required.push(json!(name));
            }
        }
        result.insert("properties".into(), Value::Object(properties));
        result.insert("required".into(), Value::Array(required));
    }

    for key in ["items", "prefixItems"] {
        let structural = match (key, map.get(key)) {
            ("items", Some(v @ (Value::Array(_) | Value::Object(_)))) | ("prefixItems", Some(v @ Value::Array(_))) => Some(v),
            _ => None,
        };
        if let Some(value) = structural {
            result.insert(key.into(), strict_node(value, budget)?);
        }
    }
    for key in COMBINATOR_KEYS {
        if let Some(variants @ Value::Array(_)) = map.get(key) {
            result.insert(key.into(), strict_node(variants, budget)?);
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(definitions)) = map.get(key) {
            let mut normalized = Map::new();
            for (name, definition) in definitions {
                normalized.insert(name.clone(), strict_node(definition, budget)?);
            }
            result.insert(key.into(), Value::Object(normalized));
        }
    }
    Some(Value::Object(result))
}

/// 도구마다 보낼 `input_schema`와 `strict` 여부. `buildAnthropicToolSchemaPlans`(`anthropic.ts:4884`).
///
/// `disable_strict`는 원본의 `NO_STRICT`(환경 변수 `GJC_NO_STRICT`/`PI_NO_STRICT`), OAuth 토큰, `github-copilot` 프로바이더에 해당한다.
pub fn tool_schema_plans(tools: &[ToolSpec], disable_strict: bool) -> Vec<(Value, bool)> {
    let mut plans: Vec<(Value, bool)> = tools.iter().map(|tool| (base_input_schema(tool), false)).collect();
    if disable_strict {
        return plans;
    }
    let (mut strict_tools, mut optional_used, mut union_used) = (0usize, 0usize, 0usize);
    for (tool, plan) in tools.iter().zip(plans.iter_mut()) {
        if !STRICT_TOOL_ALLOWLIST.contains(&tool.name.as_str()) {
            continue;
        }
        if strict_tools >= MAX_STRICT_TOOLS {
            break;
        }
        let mut budget = StrictBudget {
            optional_remaining: MAX_STRICT_OPTIONAL_PARAMETERS.saturating_sub(optional_used),
            union_remaining: MAX_STRICT_UNION_PARAMETERS.saturating_sub(union_used),
            optional_count: 0,
            union_count: 0,
        };
        let Some(strict @ Value::Object(_)) = strict_node(&plan.0, &mut budget) else { continue };
        *plan = (strict, true);
        strict_tools += 1;
        optional_used += budget.optional_count;
        union_used += budget.union_count;
    }
    plans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, parameters: Value) -> ToolSpec {
        ToolSpec { name: name.into(), description: String::new(), parameters, ..Default::default() }
    }

    #[test]
    fn 받지_않는_키는_설명으로_내려_적는다() {
        let schema = json!({"default": 5, "description": "timeout in seconds (0.5–60)", "type": "number", "minimum": 0.5, "maximum": 60});
        assert_eq!(
            normalize_tool_schema(&schema).to_string(),
            r#"{"default":5,"description":"timeout in seconds (0.5–60)\n\n{minimum: 0.5, maximum: 60}","type":"number"}"#,
            "원본이 보낸 find·search의 timeout과 같아야 한다"
        );
        let no_description = json!({"type": "string", "pattern": "^a+$", "minLength": 1});
        assert_eq!(normalize_tool_schema(&no_description), json!({"type": "string", "description": "{pattern: \"^a+$\", minLength: 1}"}), "설명이 없으면 내려 적은 글만 설명이 된다");
    }

    #[test]
    fn 객체는_기본으로_닫고_열린_맵은_그대로_둔다() {
        let schema = json!({
            "type": "object",
            "properties": {
                "env": {"type": "object", "description": "extra env vars", "propertyNames": {"type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]*$"}, "additionalProperties": {"type": "string"}},
                "any": {"type": "object", "additionalProperties": {}},
                "nested": {"type": "object", "properties": {"x": {"type": "integer", "exclusiveMinimum": 0}}}
            }
        });
        let out = normalize_tool_schema(&schema);
        assert_eq!(out["additionalProperties"], json!(false), "뿌리 객체는 닫는다");
        assert_eq!(
            out["properties"]["env"]["description"],
            json!("extra env vars\n\n{propertyNames: {\"type\":\"string\",\"pattern\":\"^[A-Za-z_][A-Za-z0-9_]*$\"}}"),
            "원본이 보낸 bash의 env와 같아야 한다"
        );
        assert_eq!(out["properties"]["env"]["additionalProperties"], json!({"type": "string"}), "스키마로 적힌 열린 맵은 남는다");
        assert!(out["properties"]["env"].get("propertyNames").is_none());
        assert_eq!(out["properties"]["any"]["additionalProperties"], json!(true), "빈 스키마는 true가 된다");
        assert_eq!(out["properties"]["nested"]["additionalProperties"], json!(false), "안쪽 객체도 닫는다");
        assert_eq!(out["properties"]["nested"]["properties"]["x"], json!({"type": "integer", "description": "{exclusiveMinimum: 0}"}));
    }

    #[test]
    fn 문자열_format과_배열_min_items는_값에_따라_남긴다() {
        assert_eq!(normalize_tool_schema(&json!({"type": "string", "format": "uuid"})), json!({"type": "string", "format": "uuid"}));
        assert_eq!(normalize_tool_schema(&json!({"type": "string", "format": "regex"})), json!({"type": "string", "description": "{format: \"regex\"}"}));
        assert_eq!(normalize_tool_schema(&json!({"type": "array", "minItems": 1, "items": {"type": "string"}}))["minItems"], json!(1));
        let two = normalize_tool_schema(&json!({"type": "array", "minItems": 2, "maxItems": 9, "items": {"type": "string", "maxLength": 3}}));
        assert_eq!(two, json!({"type": "array", "items": {"type": "string", "description": "{maxLength: 3}"}, "description": "{maxItems: 9, minItems: 2}"}));
        let nullable = normalize_tool_schema(&json!({"type": ["string", "null"], "format": "date", "minLength": 2}));
        assert_eq!(nullable, json!({"type": ["string", "null"], "format": "date", "description": "{minLength: 2}"}), "null이 섞인 type은 null이 아닌 쪽으로 본다");
    }

    #[test]
    fn 유니온과_정의_안쪽도_정규화한다() {
        let schema = json!({"anyOf": [{"type": "number", "minimum": 1}, {"type": "null"}], "$defs": {"p": {"type": "object", "properties": {}}}});
        let out = normalize_tool_schema(&schema);
        assert_eq!(out["anyOf"][0], json!({"type": "number", "description": "{minimum: 1}"}));
        assert_eq!(out["$defs"]["p"]["additionalProperties"], json!(false));
    }

    #[test]
    fn 닫힌_객체만으로_된_허용_목록_도구만_strict다() {
        let closed = json!({"type": "object", "properties": {"paths": {"type": "array", "minItems": 1, "items": {"type": "string"}}, "limit": {"type": "number"}}, "required": ["paths"]});
        let open = json!({"type": "object", "properties": {"command": {"type": "string"}, "env": {"type": "object", "additionalProperties": {"type": "string"}}}, "required": ["command"]});
        let edit = json!({"type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"], "additionalProperties": true});
        let tools = [tool("read", closed.clone()), tool("bash", open), tool("edit", edit), tool("find", closed)];
        let plans = tool_schema_plans(&tools, false);
        assert_eq!(plans.iter().map(|p| p.1).collect::<Vec<_>>(), [false, false, false, true], "read는 허용 목록 밖, bash·edit는 열린 객체");
        assert_eq!(plans[3].0["required"], json!(["paths"]), "선택 매개변수는 예산 안에서 선택으로 남는다");
        assert_eq!(plans[3].0, plans[0].0, "예산 안에서는 strict 스키마가 기본 스키마와 같다");
        assert!(tool_schema_plans(&tools, true).iter().all(|p| !p.1), "strict를 끄면 아무 도구도 strict가 아니다");
    }

    #[test]
    fn 선택_예산이_떨어지면_null_허용_필수로_바꾼다() {
        let mut properties = Map::new();
        for i in 0..26 {
            properties.insert(format!("p{i:02}"), json!({"type": "string"}));
        }
        let plans = tool_schema_plans(&[tool("find", json!({"type": "object", "properties": properties}))], false);
        assert!(plans[0].1);
        let schema = &plans[0].0;
        assert_eq!(schema["properties"]["p23"], json!({"type": "string"}), "24번째까지는 선택 그대로");
        assert_eq!(schema["properties"]["p24"], json!({"anyOf": [{"type": "string"}, {"type": "null"}]}));
        assert_eq!(schema["required"], json!(["p24", "p25"]));
    }

    #[test]
    fn 예산은_요청_안의_도구들이_나눠_쓴다() {
        let mut properties = Map::new();
        for i in 0..20 {
            properties.insert(format!("p{i:02}"), json!({"type": "string"}));
        }
        let schema = json!({"type": "object", "properties": properties});
        let plans = tool_schema_plans(&[tool("bash", schema.clone()), tool("find", schema)], false);
        assert_eq!(plans[0].0["required"], json!([]), "첫 도구는 20개 모두 선택");
        let second: Vec<&str> = plans[1].0["required"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        assert_eq!(second.len(), 16, "둘째 도구는 남은 선택 예산 4개를 쓰고 16개가 null 허용 필수가 된다");
        assert_eq!(second.first(), Some(&"p04"));
        assert!(plans[1].1);

        let mut many = Map::new();
        for i in 0..45 {
            many.insert(format!("p{i:02}"), json!({"type": "string"}));
        }
        let over = tool_schema_plans(&[tool("find", json!({"type": "object", "properties": many}))], false);
        assert!(!over[0].1, "유니온 예산(16)까지 넘으면 strict를 걸지 않는다");
        assert!(over[0].0["properties"]["p44"].get("anyOf").is_none(), "strict를 못 걸면 기본 스키마를 그대로 보낸다");
    }

    #[test]
    fn 뿌리에_properties나_required가_없으면_빈_값을_넣는다() {
        let plans = tool_schema_plans(&[tool("x", json!({"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": false}))], false);
        assert_eq!(plans[0].0.to_string(), r#"{"type":"object","properties":{"a":{"type":"string"}},"additionalProperties":false,"required":[]}"#, "원본의 skill_discovery처럼 required가 끝에 붙는다");
        let empty = tool_schema_plans(&[tool("y", Value::Null)], false);
        assert_eq!(empty[0].0, json!({"type": "object", "properties": {}, "required": [], "additionalProperties": false}));
    }
}
