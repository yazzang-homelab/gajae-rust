//! MCP 도구 입력 스키마 정규화. 원본 `packages/ai/src/utils/schema/{draft,dereference,normalize}.ts`의
//! `normalizeSchemaForMCP` 경로와 `runtime-mcp/tool-bridge.ts`의 `frameMcpSchemaNode`를 옮겼다.
//!
//! 파이프라인: `upgradeJsonSchemaTo202012` → `dereferenceJsonSchema` → `normalizeSchemaNode`(MCP 옵션)
//! → `makeImplicitMcpObjectMapsExplicit` → (도구 다리에서) 글 틀 씌우기.
//!
//! 원본과 다른 점: Zod 오염 제거(`zod-decontaminate.ts`)는 하지 않는다. MCP 서버가 준 스키마는 순수 JSON이라
//! Zod 모양의 노드(`def.type === node.type`)가 오지 않는다. 방문 도장(`once`)도 쓰지 않는다. 역직렬화한 JSON은
//! 같은 객체를 두 곳에서 가리키지 않아서 순환·별칭이 생길 수 없다(`$ref` 순환은 아래 dereference가 `{}`로 끊는다).

use serde_json::{Map, Value};
use std::collections::HashSet;

pub const JSON_SCHEMA_DRAFT_2020_12_URI: &str = "https://json-schema.org/draft/2020-12/schema";

const DRAFT_07_URIS: [&str; 4] = [
    "http://json-schema.org/draft-07/schema#",
    "https://json-schema.org/draft-07/schema#",
    "http://json-schema.org/draft-07/schema",
    "https://json-schema.org/draft-07/schema",
];

/// 속성 이름 → 스키마 지도 키(draft.ts `SCHEMA_MAP_KEYS`).
fn is_draft_map_key(key: &str) -> bool {
    matches!(key, "properties" | "patternProperties" | "dependentSchemas")
}

/// 값 자체가 데이터라서 업그레이드가 내려가지 않는 키(draft.ts `NON_SCHEMA_VALUE_KEYS`).
fn is_non_schema_value_key(key: &str) -> bool {
    matches!(key, "const" | "default" | "enum" | "example" | "examples" | "required" | "dependentRequired" | "type")
}

/// 인스턴스 데이터를 담는 키(dereference·normalize의 `JSON_SCHEMA_LITERAL_PAYLOAD_KEYS`).
fn is_literal_payload_key(key: &str) -> bool {
    matches!(key, "default" | "const" | "enum" | "examples")
}

/// 값이 스키마 지도인 키(dereference·normalize의 `JSON_SCHEMA_MAP_KEYS`).
fn is_schema_map_key(key: &str) -> bool {
    matches!(key, "properties" | "patternProperties" | "dependencies" | "dependentSchemas" | "$defs" | "definitions")
}

fn is_object(value: &Value) -> bool {
    value.is_object()
}

// ---------------------------------------------------------------------------
// draft 업그레이드
// ---------------------------------------------------------------------------

fn convert_ref(value: &str) -> String {
    match value.strip_prefix("#/definitions/") {
        Some(rest) => format!("#/$defs/{rest}"),
        None => value.to_string(),
    }
}

fn get_object_map<'a>(target: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    if !target.get(key).is_some_and(is_object) {
        target.insert(key.to_string(), Value::Object(Map::new()));
    }
    match target.get_mut(key) {
        Some(Value::Object(map)) => map,
        _ => unreachable!("방금 객체를 넣었다"),
    }
}

fn merge_schema_map(target: &mut Map<String, Value>, key: &str, value: &Map<String, Value>) {
    let upgraded: Vec<(String, Value)> = value.iter().map(|(name, entry)| (name.clone(), upgrade_impl(entry))).collect();
    let map = get_object_map(target, key);
    for (name, entry) in upgraded {
        map.insert(name, entry);
    }
}

fn copy_schema_map(target: &mut Map<String, Value>, key: &str, value: &Value) {
    match value {
        Value::Object(map) => merge_schema_map(target, key, map),
        other => {
            target.insert(key.to_string(), other.clone());
        }
    }
}

/// 두 스키마의 교집합(draft.ts `combineSchemas`). `None`은 JS의 `undefined`.
fn combine_schemas(left: Option<&Value>, right: Option<&Value>) -> Option<Value> {
    let (left, right) = match (left, right) {
        (None, r) => return r.cloned(),
        (l, None) => return l.cloned(),
        (Some(l), Some(r)) => (l, r),
    };
    if left == &Value::Bool(true) {
        return Some(right.clone());
    }
    if right == &Value::Bool(true) {
        return Some(left.clone());
    }
    if left == &Value::Bool(false) || right == &Value::Bool(false) {
        return Some(Value::Bool(false));
    }
    if left == right {
        return Some(left.clone());
    }
    let mut all_of = Map::new();
    all_of.insert("allOf".into(), Value::Array(vec![left.clone(), right.clone()]));
    Some(Value::Object(all_of))
}

fn merge_array_values(left: &[Value], right: &[Value]) -> Vec<Value> {
    let mut merged = left.to_vec();
    for value in right {
        if !merged.iter().any(|existing| existing == value) {
            merged.push(value.clone());
        }
    }
    merged
}

fn merge_prefix_items(existing: Option<&Value>, converted: Vec<Value>) -> Vec<Value> {
    let Some(Value::Array(existing)) = existing else { return converted };
    let mut merged = existing.clone();
    for (index, item) in converted.into_iter().enumerate() {
        if index < merged.len() {
            merged[index] = combine_schemas(Some(&merged[index]), Some(&item)).unwrap_or(Value::Null);
        } else {
            merged.push(item);
        }
    }
    merged
}

fn convert_dependencies(source: &Map<String, Value>, target: &mut Map<String, Value>) {
    let Some(Value::Object(dependencies)) = source.get("dependencies") else { return };
    for (key, dependency) in dependencies {
        let converted = upgrade_impl(dependency);
        if let Value::Array(deps) = &converted {
            let required = get_object_map(target, "dependentRequired");
            match required.get(key) {
                None => {
                    required.insert(key.clone(), converted.clone());
                }
                Some(Value::Array(existing)) => {
                    let merged = merge_array_values(existing, deps);
                    required.insert(key.clone(), Value::Array(merged));
                }
                Some(_) => {}
            }
        } else {
            let schemas = get_object_map(target, "dependentSchemas");
            let existing = schemas.get(key).cloned();
            if let Some(combined) = combine_schemas(existing.as_ref(), Some(&converted)) {
                schemas.insert(key.clone(), combined);
            }
        }
    }
}

fn has_null_type(value: &Value) -> bool {
    match value {
        Value::String(s) => s == "null",
        Value::Array(items) => items.iter().any(|i| i == "null"),
        _ => false,
    }
}

fn has_null_variant(variants: &[Value]) -> bool {
    variants.iter().any(|variant| variant.as_object().and_then(|o| o.get("type")).is_some_and(has_null_type))
}

/// `nullable: true`를 널 허용 모양으로 바꾼다(draft.ts `makeNullable`). 새 껍데기를 돌려줄 수 있다.
fn make_nullable(mut schema: Map<String, Value>) -> Map<String, Value> {
    match schema.get("type").cloned() {
        Some(Value::String(ty)) => {
            if ty != "null" {
                schema.insert("type".into(), Value::Array(vec![Value::String(ty), Value::String("null".into())]));
            }
            return schema;
        }
        Some(Value::Array(types)) => {
            if !types.iter().any(|t| t == "null") {
                let mut next = types;
                next.push(Value::String("null".into()));
                schema.insert("type".into(), Value::Array(next));
            }
            return schema;
        }
        _ => {}
    }
    if let Some(Value::Array(any_of)) = schema.get("anyOf").cloned() {
        if !has_null_variant(&any_of) {
            let mut next = any_of;
            next.push(serde_json::json!({"type": "null"}));
            schema.insert("anyOf".into(), Value::Array(next));
        }
        return schema;
    }
    let mut wrapper = Map::new();
    wrapper.insert("anyOf".into(), Value::Array(vec![Value::Object(schema), serde_json::json!({"type": "null"})]));
    wrapper
}

fn map_needs_upgrade(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.values().any(needs_upgrade),
        _ => false,
    }
}

/// 업그레이드가 고칠 것이 있는지 먼저 본다(draft.ts `schemaNeedsDraft202012UpgradeImpl`).
fn needs_upgrade(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(needs_upgrade),
        Value::Object(map) => {
            for (key, entry) in map {
                match key.as_str() {
                    "$schema" => {
                        if entry.as_str().is_some_and(|s| DRAFT_07_URIS.contains(&s)) {
                            return true;
                        }
                        continue;
                    }
                    "definitions" | "dependencies" | "additionalItems" | "nullable" => return true,
                    "$ref" => {
                        if entry.as_str().is_some_and(|s| s.starts_with("#/definitions/")) {
                            return true;
                        }
                        continue;
                    }
                    "items" if entry.is_array() => return true,
                    "$defs" => {
                        if map_needs_upgrade(entry) {
                            return true;
                        }
                        continue;
                    }
                    k if is_draft_map_key(k) => {
                        if map_needs_upgrade(entry) {
                            return true;
                        }
                        continue;
                    }
                    k if is_non_schema_value_key(k) => continue,
                    _ => {}
                }
                if needs_upgrade(entry) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn upgrade_impl(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(upgrade_impl).collect()),
        Value::Object(source) => {
            let mut result = Map::new();
            for (key, entry) in source {
                match key.as_str() {
                    "definitions" | "$defs" => {
                        if let Value::Object(map) = entry {
                            merge_schema_map(&mut result, "$defs", map);
                        }
                        continue;
                    }
                    k if is_draft_map_key(k) => {
                        copy_schema_map(&mut result, k, entry);
                        continue;
                    }
                    k if is_non_schema_value_key(k) => {
                        result.insert(key.clone(), entry.clone());
                        continue;
                    }
                    "dependencies" | "additionalItems" | "nullable" => continue,
                    "$schema" => {
                        let next = match entry.as_str() {
                            Some(s) if DRAFT_07_URIS.contains(&s) => Value::String(JSON_SCHEMA_DRAFT_2020_12_URI.into()),
                            _ => entry.clone(),
                        };
                        result.insert("$schema".into(), next);
                        continue;
                    }
                    "$ref" => {
                        if let Some(s) = entry.as_str() {
                            result.insert("$ref".into(), Value::String(convert_ref(s)));
                            continue;
                        }
                    }
                    "items" if entry.is_array() => continue,
                    _ => {}
                }
                result.insert(key.clone(), upgrade_impl(entry));
            }

            if let Some(Value::Array(tuple)) = source.get("items") {
                let converted: Vec<Value> = tuple.iter().map(upgrade_impl).collect();
                let merged = merge_prefix_items(result.get("prefixItems"), converted);
                result.insert("prefixItems".into(), Value::Array(merged));
                match source.get("additionalItems") {
                    Some(extra) if extra != &Value::Bool(true) => {
                        result.insert("items".into(), upgrade_impl(extra));
                    }
                    _ => {
                        result.shift_remove("items");
                    }
                }
            }

            convert_dependencies(source, &mut result);

            if source.get("nullable") == Some(&Value::Bool(true)) {
                return Value::Object(make_nullable(result));
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
}

/// 옛 JSON Schema 모양을 2020-12로 올린다(draft.ts `upgradeJsonSchemaTo202012`). 고칠 게 없으면 그대로 둔다.
pub fn upgrade_json_schema_to_202012(schema: &Value) -> Value {
    if !needs_upgrade(schema) {
        return schema.clone();
    }
    upgrade_impl(schema)
}

// ---------------------------------------------------------------------------
// $ref 풀기
// ---------------------------------------------------------------------------

/// `%XX`를 풀어 UTF-8 문자열로 만든다(`decodeURIComponent`). 잘못된 열은 `None`.
fn decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 로컬 JSON Pointer를 푼다(dereference.ts `resolveLocalRef`).
fn resolve_local_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    let rest = reference.strip_prefix('#')?;
    let pointer = decode_uri_component(rest)?;
    if pointer.is_empty() {
        return Some(root);
    }
    let pointer = pointer.strip_prefix('/')?;
    let mut current = root;
    for encoded in pointer.split('/') {
        let segment = encoded.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Array(items) => {
                let canonical = segment == "0" || (!segment.starts_with('0') && !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()));
                if !canonical {
                    return None;
                }
                items.get(segment.parse::<usize>().ok()?)?
            }
            Value::Object(map) => map.get(&segment)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 스키마 그래프 어딘가에 정의 지도(`$defs`·`definitions`)가 있는지(리터럴 데이터는 제외).
fn has_definition_map_deep(value: &Value, in_schema_map: bool) -> bool {
    match value {
        Value::Array(items) => items.iter().any(|entry| has_definition_map_deep(entry, false)),
        Value::Object(map) => {
            for (key, child) in map {
                if !in_schema_map && (key == "$defs" || key == "definitions") {
                    return true;
                }
                if !in_schema_map && is_literal_payload_key(key) {
                    continue;
                }
                let child_in_map = !in_schema_map && is_schema_map_key(key);
                if has_definition_map_deep(child, child_in_map) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

struct Deref<'a> {
    root: &'a Value,
    visiting_refs: HashSet<String>,
    visiting_nodes: HashSet<usize>,
    unresolved_ref: bool,
}

impl<'a> Deref<'a> {
    fn schema_map(&mut self, map: &'a Map<String, Value>) -> Value {
        let mut result = Map::new();
        for (key, child) in map {
            let next = self.node(child, false);
            result.insert(key.clone(), next);
        }
        Value::Object(result)
    }

    fn node(&mut self, node: &'a Value, in_schema_map: bool) -> Value {
        let id = node as *const Value as usize;
        match node {
            Value::Array(_) | Value::Object(_) => {}
            other => return other.clone(),
        }
        if self.visiting_nodes.contains(&id) {
            return Value::Object(Map::new());
        }
        self.visiting_nodes.insert(id);

        if let Value::Array(items) = node {
            let result = items.iter().map(|item| self.node(item, false)).collect();
            self.visiting_nodes.remove(&id);
            return Value::Array(result);
        }
        let Value::Object(schema_node) = node else { unreachable!() };

        if let Some(Value::String(reference)) = schema_node.get("$ref") {
            if self.visiting_refs.contains(reference) {
                self.visiting_nodes.remove(&id);
                return Value::Object(Map::new());
            }
            if let Some(resolved) = resolve_local_ref(reference, self.root) {
                self.visiting_refs.insert(reference.clone());
                let inlined = self.node(resolved, false);
                self.visiting_refs.remove(reference);

                let has_siblings = schema_node.keys().any(|k| k != "$ref");
                if inlined == Value::Bool(false) {
                    self.visiting_nodes.remove(&id);
                    return Value::Bool(false);
                }
                if !has_siblings || (!inlined.is_object() && inlined != Value::Bool(true)) {
                    self.visiting_nodes.remove(&id);
                    return inlined;
                }
                let mut merged = Map::new();
                if let Value::Object(inlined_map) = &inlined {
                    for (key, value) in inlined_map {
                        merged.insert(key.clone(), value.clone());
                    }
                }
                for (key, sibling_value) in schema_node {
                    if key == "$ref" {
                        continue;
                    }
                    let sibling = if !in_schema_map && is_literal_payload_key(key) {
                        sibling_value.clone()
                    } else if !in_schema_map && is_schema_map_key(key) && sibling_value.is_object() {
                        let Value::Object(map) = sibling_value else { unreachable!() };
                        self.schema_map(map)
                    } else {
                        self.node(sibling_value, false)
                    };
                    merged.insert(key.clone(), sibling);
                }
                if !self.unresolved_ref {
                    merged.shift_remove("$defs");
                    merged.shift_remove("definitions");
                }
                self.visiting_nodes.remove(&id);
                return Value::Object(merged);
            }
            self.unresolved_ref = true;
        }

        let mut result = Map::new();
        for (key, value) in schema_node {
            if !in_schema_map && is_literal_payload_key(key) {
                result.insert(key.clone(), value.clone());
                continue;
            }
            if !in_schema_map && is_schema_map_key(key) && value.is_object() {
                let Value::Object(map) = value else { unreachable!() };
                let next = self.schema_map(map);
                result.insert(key.clone(), next);
                continue;
            }
            let next = self.node(value, false);
            result.insert(key.clone(), next);
        }
        if !self.unresolved_ref {
            result.shift_remove("$defs");
            result.shift_remove("definitions");
        }
        self.visiting_nodes.remove(&id);
        Value::Object(result)
    }
}

/// 로컬 `$ref`를 모두 인라인하고 루트의 `$defs`를 지운다(dereference.ts `dereferenceJsonSchema`).
pub fn dereference_json_schema(schema: &Value) -> Value {
    if !schema.is_object() || !has_definition_map_deep(schema, false) {
        return schema.clone();
    }
    let mut state = Deref { root: schema, visiting_refs: HashSet::new(), visiting_nodes: HashSet::new(), unresolved_ref: false };
    state.node(schema, false)
}

// ---------------------------------------------------------------------------
// 정규화(MCP 옵션)
// ---------------------------------------------------------------------------

fn infer_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Object(_) => "object",
    }
}

fn push_enum_value(values: &mut Vec<Value>, value: Value) {
    if !values.iter().any(|existing| existing == &value) {
        values.push(value);
    }
}

fn normalize_node(value: &Value, inside_properties: bool) -> Value {
    match value {
        Value::Array(items) => return Value::Array(items.iter().map(|entry| normalize_node(entry, inside_properties)).collect()),
        Value::Object(_) => {}
        other => return other.clone(),
    }
    let Value::Object(obj) = value else { unreachable!() };
    if inside_properties {
        let mut result = Map::new();
        for (key, child) in obj {
            result.insert(key.clone(), normalize_node(child, false));
        }
        return Value::Object(result);
    }

    let mut result = Map::new();
    for combiner in ["anyOf", "oneOf"] {
        let Some(Value::Array(variants)) = obj.get(combiner) else { continue };
        let all_const = variants.iter().all(|v| v.as_object().is_some_and(|o| o.contains_key("const")));
        if !all_const || variants.is_empty() {
            continue;
        }
        let mut deduped: Vec<Value> = Vec::new();
        for variant in variants {
            if let Some(c) = variant.get("const") {
                push_enum_value(&mut deduped, c.clone());
            }
        }
        result.insert("enum".into(), Value::Array(deduped.clone()));

        let explicit: Vec<&str> = variants.iter().filter_map(|v| v.get("type").and_then(Value::as_str)).collect();
        if explicit.len() == variants.len() && explicit.iter().all(|t| *t == explicit[0]) && !explicit[0].is_empty() {
            result.insert("type".into(), Value::String(explicit[0].to_string()));
        } else {
            let inferred: Vec<&str> = deduped.iter().map(infer_type).collect();
            let set: HashSet<&str> = inferred.iter().copied().collect();
            if set.len() == 1 {
                result.insert("type".into(), Value::String(inferred[0].to_string()));
            } else {
                let non_null: Vec<&str> = inferred.iter().copied().filter(|t| *t != "null").collect();
                let non_null_set: HashSet<&str> = non_null.iter().copied().collect();
                if inferred.contains(&"null") && non_null_set.len() == 1 {
                    result.insert("type".into(), Value::String(non_null[0].to_string()));
                }
            }
        }

        for (key, entry) in obj {
            if key == combiner || result.contains_key(key) {
                continue;
            }
            if key == "$schema" || key == "nullable" {
                continue;
            }
            if is_literal_payload_key(key) {
                result.insert(key.clone(), entry.clone());
                continue;
            }
            result.insert(key.clone(), normalize_node(entry, is_schema_map_key(key)));
        }
        return Value::Object(result);
    }

    let mut const_value: Option<Value> = None;
    for (key, entry) in obj {
        if key == "$schema" || key == "nullable" {
            continue;
        }
        if key == "const" {
            const_value = Some(entry.clone());
            continue;
        }
        if is_literal_payload_key(key) {
            result.insert(key.clone(), entry.clone());
            continue;
        }
        result.insert(key.clone(), normalize_node(entry, is_schema_map_key(key)));
    }
    if let Some(constant) = const_value {
        let mut existing = match result.get("enum") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        push_enum_value(&mut existing, constant.clone());
        result.insert("enum".into(), Value::Array(existing));
        let has_type = match result.get("type") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
        };
        if !has_type {
            result.insert("type".into(), Value::String(infer_type(&constant).to_string()));
        }
    }
    Value::Object(result)
}

fn is_array_key(key: &str) -> bool {
    matches!(key, "anyOf" | "oneOf" | "allOf" | "prefixItems")
}

fn is_value_key(key: &str) -> bool {
    matches!(
        key,
        "items" | "additionalItems" | "contains" | "contentSchema" | "propertyNames" | "if" | "then" | "else" | "not" | "additionalProperties" | "unevaluatedItems" | "unevaluatedProperties"
    )
}

fn declares_object_type(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(items)) => items.iter().any(|v| v == "object"),
        _ => false,
    }
}

fn explicit_array(items: &[Value]) -> Vec<Value> {
    items.iter().map(explicit_node).collect()
}

/// 객체 타입인데 `properties`·`additionalProperties` 따위가 없으면 `additionalProperties: true`를 적는다
/// (normalize.ts `makeImplicitMcpObjectMapsExplicit`).
fn explicit_node(value: &Value) -> Value {
    let Value::Object(obj) = value else { return value.clone() };
    let mut output = Map::new();
    for (key, child) in obj {
        let next = if is_schema_map_key(key) && child.is_object() {
            let Value::Object(map) = child else { unreachable!() };
            Value::Object(map.iter().map(|(k, v)| (k.clone(), explicit_node(v))).collect())
        } else if is_array_key(key) && child.is_array() {
            let Value::Array(items) = child else { unreachable!() };
            Value::Array(explicit_array(items))
        } else if is_value_key(key) {
            match child {
                Value::Array(items) => Value::Array(explicit_array(items)),
                other => explicit_node(other),
            }
        } else {
            child.clone()
        };
        output.insert(key.clone(), next);
    }
    if declares_object_type(obj.get("type"))
        && !obj.contains_key("properties")
        && !obj.contains_key("additionalProperties")
        && !obj.contains_key("patternProperties")
        && !obj.contains_key("unevaluatedProperties")
    {
        output.insert("additionalProperties".into(), Value::Bool(true));
    }
    Value::Object(output)
}

/// 원본 `normalizeSchemaForMCP`.
pub fn normalize_schema_for_mcp(value: &Value) -> Value {
    let upgraded = upgrade_json_schema_to_202012(value);
    let dereferenced = dereference_json_schema(&upgraded);
    let normalized = normalize_node(&dereferenced, false);
    explicit_node(&normalized)
}

// ---------------------------------------------------------------------------
// 모델에 보여 주는 모양(글 틀 씌우기, 의도 칸)
// ---------------------------------------------------------------------------

fn frame_map(map: &Map<String, Value>) -> Value {
    Value::Object(map.iter().map(|(k, v)| (k.clone(), frame_node(v))).collect())
}

/// 스키마 노드 하나에 글 틀을 씌운다(tool-bridge.ts `frameMcpSchemaNode`). 설명 같은 글(`description`·`title`·`$comment`)만
/// `<untrusted-content>`로 감싸고, 인스턴스 데이터(`default`·`const`·`enum`·`examples`·`example`)는 그대로 둔다.
fn frame_node(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(frame_node).collect()),
        Value::Object(obj) => {
            let mut output = Map::new();
            for (key, child) in obj {
                let next = if matches!(key.as_str(), "default" | "const" | "enum" | "examples" | "example") {
                    child.clone()
                } else if matches!(key.as_str(), "description" | "title" | "$comment") && child.is_string() {
                    Value::String(gjc_tools::prompt_text::wrap_untrusted_content(child.as_str().unwrap_or_default()))
                } else if matches!(key.as_str(), "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas") && child.is_object() {
                    let Value::Object(map) = child else { unreachable!() };
                    frame_map(map)
                } else if matches!(key.as_str(), "anyOf" | "oneOf" | "allOf" | "prefixItems") && child.is_array() {
                    let Value::Array(items) = child else { unreachable!() };
                    Value::Array(items.iter().map(frame_node).collect())
                } else {
                    frame_node(child)
                };
                output.insert(key.clone(), next);
            }
            Value::Object(output)
        }
        other => other.clone(),
    }
}

/// 원본 `mcpModelParameters`: 정규화 뒤 글 틀을 씌운다.
pub fn model_parameters(input_schema: &Value) -> Value {
    frame_node(&normalize_schema_for_mcp(input_schema))
}

/// 원본 `injectIntentIntoSchema`(선택 모드): `_i` 칸을 `properties` 맨 앞에 넣는다. 이미 있으면 맨 앞으로 옮긴다.
pub fn inject_intent(schema: &Value) -> Value {
    let Value::Object(record) = schema else { return schema.clone() };
    let properties = match record.get("properties") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    let intent = properties.get("_i").cloned().unwrap_or_else(|| serde_json::json!({"type": "string"}));
    let mut next_properties = Map::new();
    next_properties.insert("_i".into(), intent);
    for (key, value) in &properties {
        if key != "_i" {
            next_properties.insert(key.clone(), value.clone());
        }
    }
    let mut out = record.clone();
    out.insert("properties".into(), Value::Object(next_properties));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nullable과_draft07은_2020_12로_올라가고_스키마_키는_빠진다() {
        let input = json!({
            "type": "object",
            "$schema": "http://json-schema.org/draft-07/schema#",
            "properties": {"maybe": {"type": "string", "nullable": true}, "n": {"type": "integer", "default": 3}},
            "required": ["n"],
            "additionalProperties": false
        });
        let out = normalize_schema_for_mcp(&input);
        assert_eq!(
            out,
            json!({"type": "object", "properties": {"maybe": {"type": ["string", "null"]}, "n": {"type": "integer", "default": 3}}, "required": ["n"], "additionalProperties": false})
        );
    }

    #[test]
    fn 객체_타입에_속성이_없으면_추가_속성을_허용으로_적는다() {
        let out = normalize_schema_for_mcp(&json!({"type": "object", "properties": {"free": {"type": "object"}, "closed": {"type": "object", "properties": {}}}}));
        assert_eq!(out["properties"]["free"], json!({"type": "object", "additionalProperties": true}));
        assert_eq!(out["properties"]["closed"], json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn 로컬_ref는_인라인하고_순환은_빈_객체로_끊는다() {
        let input = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/definitions/Node"}},
            "definitions": {"Node": {"type": "object", "properties": {"next": {"$ref": "#/definitions/Node"}, "v": {"type": "string"}}}}
        });
        let out = normalize_schema_for_mcp(&input);
        assert!(out.get("$defs").is_none() && out.get("definitions").is_none());
        assert_eq!(out["properties"]["a"]["properties"]["v"], json!({"type": "string"}));
        assert_eq!(out["properties"]["a"]["properties"]["next"], json!({"additionalProperties": true}).as_object().map(|_| json!({})).unwrap());
    }

    #[test]
    fn const는_enum으로_바뀌고_const_조합은_enum으로_접힌다() {
        let out = normalize_schema_for_mcp(&json!({"type": "object", "properties": {"k": {"const": "x"}, "u": {"anyOf": [{"const": 1}, {"const": 2}, {"const": 1}]}}}));
        assert_eq!(out["properties"]["k"], json!({"enum": ["x"], "type": "string"}));
        assert_eq!(out["properties"]["u"], json!({"enum": [1, 2], "type": "number"}));
    }

    #[test]
    fn 글_틀은_설명만_감싸고_데이터는_그대로_둔다() {
        let framed = model_parameters(&json!({"type": "object", "properties": {"m": {"type": "string", "description": "pick", "enum": ["a"], "default": "a"}}}));
        assert_eq!(framed["properties"]["m"]["description"], "<untrusted-content>\npick\n</untrusted-content>");
        assert_eq!(framed["properties"]["m"]["enum"], json!(["a"]));
        assert_eq!(framed["properties"]["m"]["default"], "a");
    }

    #[test]
    fn 의도_칸은_맨_앞에_들어가고_필수가_아니다() {
        let out = inject_intent(&json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}));
        assert_eq!(out["properties"].as_object().unwrap().keys().next().unwrap(), "_i");
        assert_eq!(out["required"], json!(["text"]));
    }

    #[test]
    fn 튜플_items는_prefix_items로_옮긴다() {
        let out = normalize_schema_for_mcp(&json!({"type": "object", "properties": {"t": {"type": "array", "items": [{"type": "string"}, {"type": "integer"}], "additionalItems": false}}}));
        assert_eq!(out["properties"]["t"], json!({"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}], "items": false}));
    }
}
