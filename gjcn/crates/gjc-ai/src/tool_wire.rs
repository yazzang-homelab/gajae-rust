//! 도구 스키마를 요청에 싣기 전의 공통 손질. 원본 `utils/schema/wire.ts`의 `toolWireSchema`(빈 스키마 `{}` → `true`)와
//! `utils/schema/root-combinator.ts`의 `flattenToolRootCombinators`(뿌리 `oneOf`·`anyOf`·`allOf` 펴기)를 옮겼다.
//!
//! 원본과 다른 점: `toolWireSchema`의 2020-12 올리기(`upgradeJsonSchemaTo202012`)는 여기서 하지 않는다. 내장 도구 스키마는
//! 처음부터 2020-12 모양이고, MCP 도구는 `gjc-mcp`가 받을 때 이미 올린다. 원본도 같은 입력에 한 번 더 올려 봐야 바뀌는 것이 없다.

use serde_json::{Map, Value, json};

/// 원본 `COMBINATOR_KEYS`(`utils/schema/fields.ts:175`). 순서가 결과에 영향을 준다.
pub(crate) const COMBINATOR_KEYS: [&str; 3] = ["anyOf", "allOf", "oneOf"];

/// 값이 스키마 하나인 키(`wire.ts` `SCHEMA_VALUE_KEYS`).
const SCHEMA_VALUE_KEYS: [&str; 10] =
    ["additionalProperties", "unevaluatedProperties", "unevaluatedItems", "items", "contains", "propertyNames", "if", "then", "else", "not"];
/// 값이 `{이름: 스키마}` 지도인 키.
const SCHEMA_MAP_KEYS: [&str; 4] = ["properties", "patternProperties", "$defs", "definitions"];
/// 값이 스키마 배열인 키.
const SCHEMA_ARRAY_KEYS: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];

fn is_empty_object(v: &Value) -> bool {
    v.as_object().is_some_and(Map::is_empty)
}

/// 원본 `normalizeEmptySchemas`: 스키마 자리의 `{}`("아무 값")를 `true`로 바꾼다. 문법 제약 샘플러가 `{}`를 "빈 객체"로
/// 읽는 문제(#1179) 때문이다. 원본처럼 모든 키의 값으로 내려가며 제자리에서 바꾼다.
pub(crate) fn normalize_empty_schemas(node: &mut Value) {
    match node {
        Value::Array(items) => items.iter_mut().for_each(normalize_empty_schemas),
        Value::Object(obj) => {
            for key in SCHEMA_VALUE_KEYS {
                if let Some(v) = obj.get_mut(key)
                    && is_empty_object(v)
                {
                    *v = Value::Bool(true);
                }
            }
            for key in SCHEMA_MAP_KEYS {
                if let Some(Value::Object(map)) = obj.get_mut(key) {
                    map.values_mut().filter(|v| is_empty_object(v)).for_each(|v| *v = Value::Bool(true));
                }
            }
            for key in SCHEMA_ARRAY_KEYS {
                if let Some(Value::Array(arr)) = obj.get_mut(key) {
                    arr.iter_mut().filter(|v| is_empty_object(v)).for_each(|v| *v = Value::Bool(true));
                }
            }
            obj.values_mut().for_each(normalize_empty_schemas);
        }
        _ => {}
    }
}

/// 원본 `toolWireSchema`에 해당하는 부분. 객체가 아닌 매개변수는 빈 객체 스키마로 본다.
pub(crate) fn wire_schema(parameters: &Value) -> Value {
    if !parameters.is_object() {
        return json!({"type": "object", "properties": {}});
    }
    let mut schema = parameters.clone();
    normalize_empty_schemas(&mut schema);
    schema
}

/// `flattenToolRootCombinators(toolWireSchema(tool))`. 대부분의 공급자가 쓰는 꼴.
pub(crate) fn flat_wire_schema(parameters: &Value) -> Value {
    flatten_root_combinators(wire_schema(parameters))
}

/// 떼어 낸 키를 `description`에 내려 적는다. `utils/schema/spill.ts`의 기본(`spill`) 형식.
pub(crate) fn spill_to_description(node: &mut Map<String, Value>, spill: &[(String, Value)]) {
    if spill.is_empty() {
        return;
    }
    let formatted = format!("{{{}}}", spill.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", "));
    let existing = node.get("description").and_then(Value::as_str).unwrap_or("");
    let description = if existing.is_empty() { formatted } else { format!("{existing}\n\n{formatted}") };
    node.insert("description".into(), Value::String(description));
}

fn is_array_node(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) => t == "array",
        Some(Value::Array(t)) => t.iter().any(|v| v == "array") && !t.iter().any(|v| v == "object"),
        _ => false,
    }
}

/// 원본 `isJsonSchemaObjectNode`.
pub(crate) fn is_object_node(schema: &Map<String, Value>) -> bool {
    if is_array_node(schema) {
        return false;
    }
    match schema.get("type") {
        Some(Value::String(t)) if t == "object" => return true,
        Some(Value::Array(t)) if t.iter().any(|v| v == "object") => return true,
        _ => {}
    }
    schema.get("properties").is_some_and(Value::is_object)
}

/// `getRequiredNames`: 글자인 항목만, 처음 나온 순서대로 겹침 없이.
fn required_names(schema: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(Value::Array(req)) = schema.get("required") {
        for name in req.iter().filter_map(Value::as_str) {
            if !out.iter().any(|n| n == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// `getSingleLiteralValue`: `const`가 있으면 그 값, 항목 하나짜리 `enum`이면 그 항목.
fn single_literal(schema: Option<&Value>) -> Option<Value> {
    let schema = schema?.as_object()?;
    if let Some(c) = schema.get("const") {
        return Some(c.clone());
    }
    match schema.get("enum") {
        Some(Value::Array(e)) if e.len() == 1 => Some(e[0].clone()),
        _ => None,
    }
}

fn describe_branch(index: usize, branch: &Map<String, Value>, action: Option<&Value>) -> String {
    let mut parts = vec![format!("Branch {}", index + 1)];
    if let Some(a @ (Value::String(_) | Value::Number(_) | Value::Bool(_))) = action {
        parts.push(format!("action {a}"));
    }
    let required = required_names(branch);
    if !required.is_empty() {
        parts.push(format!("branch-required fields: {}", required.join(", ")));
    }
    if let Some(Value::String(d)) = branch.get("description")
        && !d.is_empty()
    {
        parts.push(d.clone());
    }
    parts.join("; ")
}

/// `collectRootObjectBranches`: 객체 노드면 그 하나, 조합자뿐이면 가지를 모두 펴서 모은다. 하나라도 객체로 못 펴면 `None`.
fn collect_branches(schema: &Value) -> Option<Vec<Map<String, Value>>> {
    let schema = schema.as_object()?;
    if is_object_node(schema) {
        return Some(vec![schema.clone()]);
    }
    let keys: Vec<&str> = COMBINATOR_KEYS.into_iter().filter(|k| schema.get(*k).is_some_and(Value::is_array)).collect();
    if keys.is_empty() {
        return None;
    }
    let mut branches = Vec::new();
    for key in keys {
        let variants = schema.get(key).and_then(Value::as_array)?;
        if variants.is_empty() {
            return None;
        }
        for variant in variants {
            branches.extend(collect_branches(variant)?);
        }
    }
    Some(branches)
}

/// 원본 `flattenToolRootCombinators`: 뿌리의 조합자를 `type: "object"` 하나로 편다. 객체 가지의 속성을 합치고,
/// `action` 판별값을 `enum`으로 모으고, 모든 가지에 공통인 필수 필드만 남기고, 가지별 안내와 남은 조합자는 설명에 내려 적는다.
/// 속성 안의 조합자는 건드리지 않는다. 뿌리에 조합자가 없으면 그대로 돌려준다.
pub(crate) fn flatten_root_combinators(schema: Value) -> Value {
    let Value::Object(mut result) = schema else { return schema };
    let root: Vec<&str> = COMBINATOR_KEYS.into_iter().filter(|k| result.get(*k).is_some_and(Value::is_array)).collect();
    if root.is_empty() {
        return Value::Object(result);
    }
    let mut properties = match result.get("properties") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    let flattened = root.iter().find_map(|key| {
        let mut probe = Map::new();
        probe.insert((*key).to_string(), result[*key].clone());
        collect_branches(&Value::Object(probe)).filter(|b| !b.is_empty()).map(|b| (*key, b))
    });

    result.insert("type".into(), json!("object"));
    result.insert("properties".into(), Value::Object(Map::new()));
    if !result.contains_key("additionalProperties") {
        result.insert("additionalProperties".into(), Value::Bool(false));
    }

    let mut spill: Vec<(String, Value)> = Vec::new();
    if let Some((flat_key, variants)) = flattened {
        let sets: Vec<Vec<String>> = variants.iter().map(required_names).collect();
        let required: Vec<Value> = sets[0].iter().filter(|n| sets.iter().all(|s| s.contains(n))).map(|n| json!(n)).collect();
        let mut actions: Vec<Value> = Vec::new();
        let mut guidance: Vec<Value> = Vec::new();
        for (index, branch) in variants.iter().enumerate() {
            if let Some(Value::Object(branch_props)) = branch.get("properties") {
                for (k, v) in branch_props {
                    properties.insert(k.clone(), v.clone());
                }
                let action = single_literal(branch_props.get("action"));
                if let Some(a) = &action
                    && !actions.contains(a)
                {
                    actions.push(a.clone());
                }
                guidance.push(json!(describe_branch(index, branch, action.as_ref())));
            } else {
                guidance.push(json!(describe_branch(index, branch, None)));
            }
        }
        if !actions.is_empty() {
            let mut action = match properties.get("action") {
                Some(Value::Object(a)) => a.clone(),
                _ => Map::new(),
            };
            action.shift_remove("const");
            action.insert("enum".into(), Value::Array(actions));
            properties.insert("action".into(), Value::Object(action));
        }
        result.insert("properties".into(), Value::Object(properties));
        result.insert("required".into(), Value::Array(required));
        spill.push(("rootCombinatorGuidance".into(), Value::Array(guidance)));
        spill.extend(root.iter().filter(|k| **k != flat_key).map(|k| ((*k).to_string(), result[*k].clone())));
    } else {
        result.insert("properties".into(), Value::Object(properties));
        spill.extend(root.iter().map(|k| ((*k).to_string(), result[*k].clone())));
    }
    spill_to_description(&mut result, &spill);
    for key in COMBINATOR_KEYS {
        result.shift_remove(key);
    }
    Value::Object(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 원본 `test/schema-wire.test.ts` "normalizeEmptySchemas".
    #[test]
    fn 빈_스키마는_true로_바꾼다() {
        let mut s = json!({
            "type": "object",
            "properties": {"a": {}, "b": {"type": "array", "items": {}}, "c": {"type": "object", "additionalProperties": {}}},
            "anyOf": [{}, {"type": "string"}],
            "default": {"items": {}},
        });
        normalize_empty_schemas(&mut s);
        assert_eq!(s["properties"]["a"], true);
        assert_eq!(s["properties"]["b"]["items"], true);
        assert_eq!(s["properties"]["c"]["additionalProperties"], true);
        assert_eq!(s["anyOf"], json!([true, {"type": "string"}]));
        // 원본은 모든 키로 내려가므로 `default` 안의 같은 모양도 바뀐다.
        assert_eq!(s["default"]["items"], true);
        let mut keep = json!({"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": false});
        let before = keep.clone();
        normalize_empty_schemas(&mut keep);
        assert_eq!(keep, before);
        assert_eq!(wire_schema(&json!(null)), json!({"type": "object", "properties": {}}));
    }

    // 원본 `test/anthropic-tool-schema.test.ts` "flattenToolRootCombinators" 첫 사례.
    #[test]
    fn 뿌리_oneof를_편다() {
        let out = flatten_root_combinators(json!({
            "type": "object",
            "oneOf": [
                {"type": "object", "description": "Move the cursor", "properties": {
                    "action": {"const": "move"}, "x": {"type": "integer"}, "y": {"type": "integer"},
                    "button": {"anyOf": [{"type": "string", "enum": ["left"]}, {"type": "null"}]}},
                 "required": ["action", "x", "y"]},
                {"type": "object", "description": "Type text", "properties": {"action": {"enum": ["type"]}, "text": {"type": "string"}},
                 "required": ["action", "text"]},
            ],
        }));
        let o = out.as_object().unwrap();
        assert!(COMBINATOR_KEYS.iter().all(|k| !o.contains_key(*k)));
        assert_eq!(out["type"], "object");
        assert_eq!(out["required"], json!(["action"]));
        assert_eq!(out["additionalProperties"], false);
        // 마지막 가지의 `action`(`enum: ["type"]`)에 모은 값이 덮인다.
        assert_eq!(out["properties"]["action"], json!({"enum": ["move", "type"]}));
        assert_eq!(out["properties"]["button"]["anyOf"], json!([{"type": "string", "enum": ["left"]}, {"type": "null"}]));
        assert_eq!(
            out["description"],
            "{rootCombinatorGuidance: [\"Branch 1; action \\\"move\\\"; branch-required fields: action, x, y; Move the cursor\",\"Branch 2; action \\\"type\\\"; branch-required fields: action, text; Type text\"]}"
        );
        let keys: Vec<&String> = o.keys().collect();
        assert_eq!(keys, ["type", "properties", "additionalProperties", "required", "description"]);
    }

    #[test]
    fn 객체로_못_펴는_뿌리_조합자는_설명으로_내린다() {
        let out = flatten_root_combinators(json!({
            "type": "object",
            "properties": {"value": {"anyOf": [{"type": "string"}, {"type": "integer"}]}},
            "anyOf": [{"type": "string"}, {"type": "integer"}],
            "description": "값",
        }));
        assert!(out.get("anyOf").is_none());
        assert_eq!(out["description"], "값\n\n{anyOf: [{\"type\":\"string\"},{\"type\":\"integer\"}]}");
        assert_eq!(out["properties"]["value"]["anyOf"], json!([{"type": "string"}, {"type": "integer"}]));
        assert!(out.get("required").is_none());
    }

    #[test]
    fn 겹친_조합자와_나머지_조합자() {
        // anyOf 안의 oneOf까지 편다. allOf는 펼 수 없는 뿌리 조합자로 남아 설명에 들어간다.
        let out = flatten_root_combinators(json!({
            "anyOf": [
                {"oneOf": [
                    {"type": "object", "properties": {"action": {"const": "a"}}, "required": ["action", "x"]},
                    {"type": "object", "properties": {"action": {"const": "b"}}, "required": ["x", "action"]},
                ]},
                {"type": "object", "properties": {"action": {"const": "c"}, "n": {"type": "number"}}, "required": ["action", "x"]},
            ],
            "allOf": [{"type": "string"}],
        }));
        assert_eq!(out["required"], json!(["action", "x"]));
        assert_eq!(out["properties"]["action"]["enum"], json!(["a", "b", "c"]));
        let d = out["description"].as_str().unwrap();
        // 안내는 JSON 문자열 배열로 적히므로 따옴표가 이스케이프된다.
        assert!(d.contains(r#""Branch 3; action \"c\"; branch-required fields: action, x"]"#), "{d}");
        assert!(d.ends_with(", allOf: [{\"type\":\"string\"}]}"), "{d}");
        // 뿌리에 조합자가 없으면 그대로.
        let plain = json!({"type": "object", "properties": {}});
        assert_eq!(flatten_root_combinators(plain.clone()), plain);
    }
}
