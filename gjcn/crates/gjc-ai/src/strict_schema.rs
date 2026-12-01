//! OpenAI strict 모드 도구 스키마(`tryEnforceStrictSchema`). 원본 `utils/schema/normalize.ts`의 `hasUnrepresentableStrictObjectMap`(1329),
//! `sanitizeSchemaForStrictMode`(1420), `enforceStrictSchema`(1684), `tryEnforceStrictSchema`(1830)를 옮긴 것이다.
//!
//! 뿌리 조합자 펴기는 부르는 쪽이 먼저 한다(`tool_wire::flat_wire_schema`). 원본과 다른 점: 초안 07 모양을 2020-12로 올리는 단계
//! (`upgradeJsonSchemaTo202012`)는 하지 않는다. 내장 도구 스키마는 처음부터 2020-12이고 MCP 스키마는 `gjc-mcp`가 받을 때 올린다.
//! JSON 값은 나무라서 순환 검사도 없다.

use serde_json::{Map, Value, json};

const COMBINATOR_KEYS: [&str; 3] = ["anyOf", "allOf", "oneOf"];

/// 원본 `NON_STRUCTURAL_SCHEMA_KEYS`(`utils/schema/fields.ts:70`).
const NON_STRUCTURAL_KEYS: [&str; 40] = [
    "format", "pattern", "minLength", "maxLength", "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "minItems", "maxItems", "uniqueItems",
    "multipleOf", "$schema", "examples", "default", "title", "$comment", "if", "then", "else", "not", "unevaluatedProperties", "unevaluatedItems",
    "patternProperties", "propertyNames", "contains", "minContains", "maxContains", "dependentRequired", "dependentSchemas", "contentEncoding",
    "contentMediaType", "contentSchema", "deprecated", "readOnly", "writeOnly", "minProperties", "maxProperties", "$dynamicRef", "$dynamicAnchor",
];

fn is_object(v: &Value) -> bool {
    matches!(v, Value::Object(_))
}

/// 원본 `hasUnrepresentableStrictObjectMap`: `patternProperties`나 열린 `additionalProperties`가 있으면 strict로 못 보낸다.
fn has_unrepresentable_object_map(schema: &Map<String, Value>) -> bool {
    if schema.get("patternProperties").and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
        return true;
    }
    if matches!(schema.get("additionalProperties"), Some(Value::Bool(true) | Value::Object(_))) {
        return true;
    }
    let mut children: Vec<&Value> = Vec::new();
    if let Some(Value::Object(p)) = schema.get("properties") {
        children.extend(p.values());
    }
    match schema.get("items") {
        Some(v @ Value::Object(_)) => children.push(v),
        Some(Value::Array(a)) => children.extend(a),
        _ => {}
    }
    if let Some(Value::Array(a)) = schema.get("prefixItems") {
        children.extend(a);
    }
    for key in COMBINATOR_KEYS {
        if let Some(Value::Array(a)) = schema.get(key) {
            children.extend(a);
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(d)) = schema.get(key) {
            children.extend(d.values());
        }
    }
    children.into_iter().filter_map(Value::as_object).any(has_unrepresentable_object_map)
}

fn primitive_type_of(v: &Value) -> Option<&'static str> {
    match v {
        Value::String(_) => Some("string"),
        Value::Number(_) => Some("number"),
        Value::Bool(_) => Some("boolean"),
        _ => None,
    }
}

/// 원본 `inferStrictPrimitiveTypeFromEnumOrConst`: 모든 값이 같은 원시형일 때만 그 형을 돌려준다.
fn infer_primitive_type(node: &Map<String, Value>) -> Option<&'static str> {
    let values: Vec<&Value> = match (node.get("enum"), node.get("const")) {
        (Some(Value::Array(a)), _) => a.iter().collect(),
        (_, Some(c)) => vec![c],
        _ => return None,
    };
    let mut inferred = None;
    for v in values {
        let t = primitive_type_of(v)?;
        match inferred {
            None => inferred = Some(t),
            Some(prev) if prev != t => return None,
            _ => {}
        }
    }
    inferred
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Map<String, Value>> {
    let path = reference.strip_prefix("#/")?;
    let mut cursor = root;
    for raw in path.split('/') {
        let segment = raw.replace("~1", "/").replace("~0", "~");
        cursor = cursor.as_object()?.get(&segment)?;
    }
    cursor.as_object()
}

fn sanitize_child(v: &Value, root: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(sanitize(m, root)),
        other => other.clone(),
    }
}

/// 원본 `sanitizeSchemaForStrictMode`.
fn sanitize(schema: &Map<String, Value>, root: &Value) -> Map<String, Value> {
    // `$ref`와 이웃 키가 함께 있으면 가리키는 정의를 끼워 넣는다(이웃 키가 이긴다).
    if let Some(Value::String(r)) = schema.get("$ref")
        && schema.len() > 1
        && let Some(resolved) = resolve_ref(root, r)
    {
        let mut merged = resolved.clone();
        for (k, v) in schema {
            if k != "$ref" {
                merged.insert(k.clone(), v.clone());
            }
        }
        return sanitize(&merged, root);
    }
    // 원소가 하나뿐인 `allOf`는 그 원소를 끼워 넣는다(원소의 키가 이긴다).
    if let Some(Value::Array(all_of)) = schema.get("allOf")
        && all_of.len() == 1
        && let Some(Value::Object(sole)) = all_of.first()
    {
        let mut merged = schema.clone();
        merged.shift_remove("allOf");
        for (k, v) in sole {
            merged.insert(k.clone(), v.clone());
        }
        return sanitize(&merged, root);
    }

    let type_value = schema.get("type");
    if let Some(Value::Array(types)) = type_value {
        let variants: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
        let mut without_type = schema.clone();
        without_type.shift_remove("type");
        let sanitized_without_type = sanitize(&without_type, root);
        if variants.is_empty() {
            return sanitized_without_type;
        }
        let mut base = sanitized_without_type;
        let description = base.shift_remove("description");
        let mut built: Vec<Map<String, Value>> = Vec::new();
        for variant_type in &variants {
            let mut v = base.clone();
            v.insert("type".into(), json!(variant_type));
            if *variant_type != "object" {
                v.shift_remove("properties");
                v.shift_remove("required");
                v.shift_remove("additionalProperties");
            }
            if *variant_type != "array" {
                v.shift_remove("items");
            }
            built.push(sanitize(&v, root));
        }
        if built.len() == 1 {
            let mut sole = built.remove(0);
            if let Some(d) = description
                && !sole.contains_key("description")
            {
                sole.insert("description".into(), d);
            }
            return sole;
        }
        let mut result = Map::new();
        result.insert("anyOf".into(), Value::Array(built.into_iter().map(Value::Object).collect()));
        if let Some(d) = description {
            result.insert("description".into(), d);
        }
        return result;
    }

    let mut sanitized = Map::new();
    for (key, value) in schema {
        let k = key.as_str();
        if NON_STRUCTURAL_KEYS.contains(&k) || k == "type" || k == "const" || k == "nullable" || k == "additionalProperties" {
            continue;
        }
        match (k, value) {
            ("properties", Value::Object(props)) => {
                sanitized.insert(key.clone(), Value::Object(props.iter().map(|(n, v)| (n.clone(), sanitize_child(v, root))).collect()));
            }
            ("items", Value::Object(m)) => {
                sanitized.insert(key.clone(), Value::Object(sanitize(m, root)));
            }
            ("items" | "prefixItems", Value::Array(a)) => {
                sanitized.insert(key.clone(), Value::Array(a.iter().map(|v| sanitize_child(v, root)).collect()));
            }
            (_, Value::Array(a)) if COMBINATOR_KEYS.contains(&k) => {
                sanitized.insert(key.clone(), Value::Array(a.iter().map(|v| sanitize_child(v, root)).collect()));
            }
            ("$defs" | "definitions", Value::Object(defs)) => {
                sanitized.insert(key.clone(), Value::Object(defs.iter().map(|(n, v)| (n.clone(), sanitize_child(v, root))).collect()));
            }
            ("description", Value::String(text)) if schema.get("default").is_some() => {
                // strict 모드가 `default`를 못 받으니 값을 설명 글 끝에 `(default: X)`로 적어 둔다.
                let default = &schema["default"];
                let formatted = match default {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let merged = if text.contains("(default:") { text.clone() } else { format!("{text} (default: {formatted})") };
                sanitized.insert(key.clone(), json!(merged));
            }
            _ => {
                sanitized.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(constant) = schema.get("const") {
        let mut existing = match sanitized.get("enum") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if !existing.contains(constant) {
            existing.push(constant.clone());
        }
        sanitized.insert("enum".into(), Value::Array(existing));
    }
    if let Some(Value::String(t)) = type_value {
        sanitized.insert("type".into(), json!(t));
    }
    if !sanitized.contains_key("type") && sanitized.get("properties").is_some_and(is_object) {
        sanitized.insert("type".into(), json!("object"));
    }
    if !sanitized.contains_key("type") && (sanitized.contains_key("items") || sanitized.contains_key("prefixItems")) {
        sanitized.insert("type".into(), json!("array"));
    }
    if !sanitized.contains_key("type")
        && let Some(t) = infer_primitive_type(&sanitized)
    {
        sanitized.insert("type".into(), json!(t));
    }
    if schema.get("nullable") == Some(&Value::Bool(true)) {
        sanitized.shift_remove("nullable");
        let description = sanitized.shift_remove("description");
        let mut wrapper = Map::new();
        wrapper.insert("anyOf".into(), json!([Value::Object(sanitized), {"type": "null"}]));
        if let Some(d) = description {
            wrapper.insert("description".into(), d);
        }
        return wrapper;
    }
    sanitized
}

fn is_null_variant(v: &Value) -> bool {
    v.get("type") == Some(&json!("null"))
}

fn enforce_child(v: &Value) -> Result<Value, String> {
    match v {
        Value::Object(m) => enforce(m).map(Value::Object),
        other => Ok(other.clone()),
    }
}

/// 원본 `enforceStrictSchema`: 객체마다 `additionalProperties: false`, 모든 속성을 `required`로(선택 속성은 널 허용으로 감싼다).
fn enforce(schema: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut result = schema.clone();
    if result.get("type") == Some(&json!("object")) {
        result.insert("additionalProperties".into(), json!(false));
        let props: Map<String, Value> = match result.get("properties") {
            Some(Value::Object(p)) => p.clone(),
            _ => Map::new(),
        };
        let original_required: Vec<&str> = match result.get("required") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let mut strict_properties = Map::new();
        for (key, value) in &props {
            let processed = enforce_child(value)?;
            if !original_required.contains(&key.as_str()) {
                if let Value::Object(p) = &processed {
                    if p.get("anyOf").and_then(Value::as_array).is_some_and(|a| a.iter().any(is_null_variant)) {
                        strict_properties.insert(key.clone(), processed);
                        continue;
                    }
                    if let Some(description) = p.get("description").filter(|d| d.is_string()) {
                        let mut without = p.clone();
                        without.shift_remove("description");
                        strict_properties.insert(key.clone(), json!({"anyOf": [Value::Object(without), {"type": "null"}], "description": description}));
                        continue;
                    }
                }
                strict_properties.insert(key.clone(), json!({"anyOf": [processed, {"type": "null"}]}));
                continue;
            }
            strict_properties.insert(key.clone(), processed);
        }
        let required: Vec<Value> = strict_properties.keys().map(|k| json!(k)).collect();
        result.insert("properties".into(), Value::Object(strict_properties));
        result.insert("required".into(), Value::Array(required));
    }
    match result.get("items").cloned() {
        Some(Value::Array(a)) => {
            result.insert("items".into(), Value::Array(a.iter().map(enforce_child).collect::<Result<_, _>>()?));
        }
        Some(v @ Value::Object(_)) => {
            result.insert("items".into(), enforce_child(&v)?);
        }
        _ => {}
    }
    if let Some(Value::Array(a)) = result.get("prefixItems").cloned() {
        result.insert("prefixItems".into(), Value::Array(a.iter().map(enforce_child).collect::<Result<_, _>>()?));
    }
    for key in COMBINATOR_KEYS {
        if let Some(Value::Array(a)) = result.get(key).cloned() {
            result.insert(key.into(), Value::Array(a.iter().map(enforce_child).collect::<Result<_, _>>()?));
        }
    }
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = result.get(key).cloned() {
            let next: Map<String, Value> = defs.iter().map(|(n, d)| enforce_child(d).map(|d| (n.clone(), d))).collect::<Result<_, _>>()?;
            result.insert(key.into(), Value::Object(next));
        }
    }
    if !result.contains_key("type")
        && let Some(t) = infer_primitive_type(&result)
    {
        result.insert("type".into(), json!(t));
    }
    if !result.contains_key("type")
        && !result.contains_key("$ref")
        && !COMBINATOR_KEYS.iter().any(|k| result.get(*k).is_some_and(Value::is_array))
        && !result.get("not").is_some_and(is_object)
    {
        return Err("Schema node has no type, combinator, or $ref — cannot enforce strict mode".into());
    }
    Ok(result)
}

/// 원본 `tryEnforceStrictSchema`: strict로 만들 수 있으면 `(스키마, true)`, 없으면 `(원래 스키마, false)`.
pub fn try_enforce(schema: &Value) -> (Value, bool) {
    let Value::Object(map) = schema else { return (schema.clone(), false) };
    if has_unrepresentable_object_map(map) {
        return (schema.clone(), false);
    }
    let sanitized = sanitize(map, schema);
    match enforce(&sanitized) {
        Ok(enforced) => (Value::Object(enforced), true),
        Err(_) => (schema.clone(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 선택_속성은_널_허용으로_감싸고_default는_설명에_적는다() {
        let schema = json!({"type": "object", "properties": {
            "a": {"type": "string"},
            "n": {"type": "number", "description": "개수", "default": 5, "minimum": 1},
            "e": {"enum": ["x", "y"]}
        }, "required": ["a"]});
        let (out, strict) = try_enforce(&schema);
        assert!(strict);
        assert_eq!(out["additionalProperties"], false);
        assert_eq!(out["required"], json!(["a", "n", "e"]));
        assert_eq!(out["properties"]["n"], json!({"anyOf": [{"type": "number"}, {"type": "null"}], "description": "개수 (default: 5)"}));
        assert_eq!(out["properties"]["e"], json!({"anyOf": [{"enum": ["x", "y"], "type": "string"}, {"type": "null"}]}));
    }

    #[test]
    fn 열린_객체는_strict가_아니다() {
        let schema = json!({"type": "object", "properties": {"m": {"type": "object", "additionalProperties": {"type": "string"}}}});
        let (out, strict) = try_enforce(&schema);
        assert!(!strict);
        assert_eq!(out, schema);
    }

    #[test]
    fn 타입_없는_노드는_strict가_아니다() {
        let (_, strict) = try_enforce(&json!({"type": "object", "properties": {"x": {}}, "required": ["x"]}));
        assert!(!strict);
    }
}
