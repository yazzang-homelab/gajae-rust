//! 도구 인자 검증. 원본 `validateToolArguments`(ai/src/utils/validation.ts:1022-1086)의 관찰 가능한 동작:
//! 선택 필드의 null/"null" 정규화 → 검증 → 실패하면 문제 지점 강제 변환(문자열 JSON·숫자 문자열, 모르는 키 삭제)과
//! 정규화를 되풀이(최대 5회) → `Validation failed for tool "<name>":` 머리말의 오류.
//!
//! 검증기는 둘이다(`getValidationContext`). 불러온 도구는 Zod 스키마로 검증해 Zod 4 문구
//! (`Invalid input: expected string, received number`)를 내고 `default()`를 채운다. 아직 불러오지 않은 지연 도구
//! (`LazyAgentTool`이 카탈로그 JSON 스키마를 광고하는 동안)는 원본 내장 JSON Schema 검증기
//! (`ai/src/utils/schema/json-schema-validator.ts`) 문구(`expected string, received integer`, `is required`)를 내고
//! 기본값을 채우지 않는다. 두 문구 모두 `parity/tool_details.py`(`TOOL_DETAILS_SET=validate`)로 실측 대조했다.

use serde_json::{Map, Value};

const MAX_COERCION_PASSES: usize = 5;
const MAX_REJECTED_FIELDS: usize = 12;
const MAX_REF_DEPTH: usize = 64;
const MAX_HEAL_DISTANCE: usize = 3;

/// 검증기 종류(원본 `ValidationContext.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// 불러온 도구의 Zod 스키마.
    Zod,
    /// 아직 불러오지 않은 지연 도구의 카탈로그 JSON 스키마.
    JsonSchema,
}

/// 강제 변환이 쓰는 이슈 갈래(원본 `FlatIssue.keyword`).
enum Kind {
    /// 타입 불일치: 기대 타입 목록(JSON Schema 이름).
    Type(Vec<String>),
    /// 엄격 객체의 모르는 키들(이슈 경로 아래의 키). 강제 변환이 지운다.
    Unrecognized(Vec<String>),
    Other,
}

struct Issue {
    path: Vec<String>,
    message: String,
    kind: Kind,
}

fn push(issues: &mut Vec<Issue>, path: &[String], message: impl Into<String>, kind: Kind) {
    issues.push(Issue { path: path.to_vec(), message: message.into(), kind });
}

fn child(path: &[String], seg: impl Into<String>) -> Vec<String> {
    let mut p = path.to_vec();
    p.push(seg.into());
    p
}

/// RFC 6901 포인터(원본 `pathToPointer`).
fn pointer(path: &[String]) -> String {
    path.iter().map(|s| format!("/{}", s.replace('~', "~0").replace('/', "~1"))).collect()
}

/// JS `${n}`와 같은 숫자 표기.
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

fn is_integer(v: &Value) -> bool {
    v.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

fn expected_types(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn matches_type(expected: &str, v: &Value) -> bool {
    match expected {
        "string" => v.is_string(),
        "number" => v.as_f64().is_some_and(f64::is_finite),
        "integer" => is_integer(v),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => false,
    }
}

fn required_of(schema: &Value) -> Vec<&str> {
    match schema.get("required") {
        Some(Value::Array(r)) => r.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// JS `String.length`(UTF-16 단위) 길이.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `new RegExp(p).test(s)`에 가까운 판정. 정규식이 틀리면 `None`.
fn regex_test(pattern: &str, s: &str) -> Option<bool> {
    regex::Regex::new(pattern).ok().map(|re| re.is_match(s))
}

// ============================================================================
// Zod 검증(불러온 도구)
// ============================================================================

/// Zod 4가 쓰는 받은 값의 종류 이름.
fn zod_received(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// `z.record(...)`의 와이어 스키마: 속성 없이 `additionalProperties`가 스키마인 객체.
fn is_zod_record(schema: &Value) -> bool {
    schema.get("properties").is_none() && schema.get("additionalProperties").is_some_and(Value::is_object)
}

/// 타입이 틀렸거나 값이 없을 때의 Zod 문구.
fn zod_invalid_input(schema: &Value, received: Option<&Value>) -> String {
    if let Some(Value::Array(allowed)) = schema.get("enum") {
        let options = allowed.iter().map(Value::to_string).collect::<Vec<_>>().join("|");
        return format!("Invalid option: expected one of {options}");
    }
    let expected = match expected_types(schema).first().copied() {
        Some("integer") => "number",
        Some("object") if is_zod_record(schema) => "record",
        Some(t) => t,
        None => "nonoptional",
    };
    format!("Invalid input: expected {expected}, received {}", zod_received(received))
}

/// 강제 변환이 쓰는 기대 타입(원본 `mapZodExpectedToJsonSchemaType`: record→object).
fn zod_type_kind(schema: &Value) -> Kind {
    if schema.get("enum").is_some() {
        return Kind::Other;
    }
    let types = expected_types(schema);
    if types.is_empty() { Kind::Other } else { Kind::Type(types.iter().map(|t| t.to_string()).collect()) }
}

fn zod_check(schema: &Value, v: &Value, path: &[String], issues: &mut Vec<Issue>) {
    if let Some(Value::Array(allowed)) = schema.get("enum") {
        if !allowed.contains(v) {
            push(issues, path, zod_invalid_input(schema, Some(v)), Kind::Other);
        }
        return;
    }
    let types = expected_types(schema);
    if !types.is_empty() && !types.iter().any(|t| matches_type(t, v)) {
        push(issues, path, zod_invalid_input(schema, Some(v)), zod_type_kind(schema));
        return;
    }
    match v {
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or(0.0);
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64).filter(|m| n < *m) {
                push(issues, path, format!("Too small: expected number to be >={}", js_number(min)), Kind::Other);
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64).filter(|m| n > *m) {
                push(issues, path, format!("Too big: expected number to be <={}", js_number(max)), Kind::Other);
            }
        }
        Value::String(s) => {
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64).filter(|m| (js_len(s) as u64) < *m) {
                push(issues, path, format!("Too small: expected string to have >={min} characters"), Kind::Other);
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64).filter(|m| (js_len(s) as u64) > *m) {
                push(issues, path, format!("Too big: expected string to have <={max} characters"), Kind::Other);
            }
            if let Some(p) = schema.get("pattern").and_then(Value::as_str)
                && regex_test(p, s) == Some(false)
            {
                push(issues, path, format!("Invalid string: must match pattern /{p}/"), Kind::Other);
            }
        }
        Value::Object(obj) if is_zod_record(schema) => {
            // `z.record(key, value)`: 키 검사가 틀리면 `Invalid key in record`(실측: bash env `1BAD`), 아니면 값 검사.
            let value_schema = &schema["additionalProperties"];
            let key_pattern = schema.get("propertyNames").and_then(|p| p.get("pattern")).and_then(Value::as_str);
            for (k, val) in obj {
                let at = child(path, k.as_str());
                if key_pattern.is_some_and(|p| regex_test(p, k) == Some(false)) {
                    push(issues, &at, "Invalid key in record", Kind::Other);
                    continue;
                }
                zod_check(value_schema, val, &at, issues);
            }
        }
        Value::Object(obj) => {
            let required = required_of(schema);
            let props = schema.get("properties").and_then(Value::as_object);
            // Zod는 스키마 키 순서로 속성을 검사하고, 그 뒤에 모르는 키를 한 건으로 보고한다.
            if let Some(props) = props {
                for (k, sub) in props {
                    match obj.get(k) {
                        Some(val) => zod_check(sub, val, &child(path, k.as_str()), issues),
                        None if required.contains(&k.as_str()) => {
                            push(issues, &child(path, k.as_str()), zod_invalid_input(sub, None), zod_type_kind(sub));
                        }
                        None => {}
                    }
                }
            }
            for name in required.iter().filter(|n| props.is_none_or(|p| !p.contains_key(**n)) && !obj.contains_key(**n)) {
                push(issues, &child(path, *name), "Invalid input: expected nonoptional, received undefined", Kind::Other);
            }
            if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                let unknown: Vec<String> = obj.keys().filter(|k| props.is_none_or(|p| !p.contains_key(k.as_str()))).cloned().collect();
                if !unknown.is_empty() {
                    let noun = if unknown.len() == 1 { "key" } else { "keys" };
                    let listed = unknown.iter().map(|k| format!("\"{k}\"")).collect::<Vec<_>>().join(", ");
                    push(issues, path, format!("Unrecognized {noun}: {listed}"), Kind::Unrecognized(unknown));
                }
            }
        }
        Value::Array(items) => {
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64).filter(|m| (items.len() as u64) < *m) {
                push(issues, path, format!("Too small: expected array to have >={min} items"), Kind::Other);
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64).filter(|m| (items.len() as u64) > *m) {
                push(issues, path, format!("Too big: expected array to have <={max} items"), Kind::Other);
            }
            if let Some(sub) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    zod_check(sub, item, &child(path, i.to_string()), issues);
                }
            }
        }
        _ => {}
    }
}

// ============================================================================
// JSON Schema 검증(지연 도구, 원본 json-schema-validator.ts)
// ============================================================================

/// 원본 `typeOfJsonValue`: 정수는 `integer`.
fn json_type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) if is_integer(v) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// 원본 `schemaTypes`: `nullable: true`는 `null`을 더한다.
fn json_schema_types(schema: &Map<String, Value>) -> Vec<String> {
    let mut types: Vec<String> = match schema.get("type") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    if schema.get("nullable") == Some(&Value::Bool(true)) && !types.is_empty() && !types.iter().any(|t| t == "null") {
        types.push("null".into());
    }
    types
}

/// 원본 `areJsonValuesEqual`: 숫자는 값으로 비교한다.
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_equal(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, p)| y.get(k).is_some_and(|q| json_equal(p, q))),
        _ => a == b,
    }
}

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" {
        return Some(root);
    }
    let rest = reference.strip_prefix("#/")?;
    let mut cur = root;
    for token in rest.split('/') {
        let token = token.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get(&token)?,
            _ => return None,
        };
    }
    Some(cur)
}

struct JsonCtx<'a> {
    root: &'a Value,
    depth: usize,
}

fn json_check(schema: &Value, v: &Value, path: &[String], ctx: &mut JsonCtx, issues: &mut Vec<Issue>) -> bool {
    let schema = match schema {
        Value::Bool(true) => return true,
        Value::Bool(false) => {
            push(issues, path, "must not match false schema", Kind::Other);
            return false;
        }
        Value::Object(map) => map,
        _ => {
            push(issues, path, "schema must be an object or boolean", Kind::Other);
            return false;
        }
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(resolved) = resolve_local_ref(ctx.root, reference) else {
            push(issues, path, format!("unresolved reference {reference}"), Kind::Other);
            return false;
        };
        if ctx.depth >= MAX_REF_DEPTH {
            push(issues, path, "reference depth exceeded", Kind::Other);
            return false;
        }
        ctx.depth += 1;
        let ok = json_check(resolved, v, path, ctx, issues);
        ctx.depth -= 1;
        return ok;
    }
    if v.is_null() && schema.get("nullable") == Some(&Value::Bool(true)) {
        return true;
    }
    let mut valid = true;
    let types = json_schema_types(schema);
    if !types.is_empty() && !types.iter().any(|t| matches_type(t, v)) {
        push(issues, path, format!("expected {}, received {}", types.join(" or "), json_type_of(v)), Kind::Type(types));
        return false;
    }
    if let Some(c) = schema.get("const")
        && !json_equal(v, c)
    {
        push(issues, path, "must equal const value", Kind::Other);
        valid = false;
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.iter().any(|e| json_equal(e, v))
    {
        push(issues, path, "must be one of the allowed enum values", Kind::Other);
        valid = false;
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        let Some(Value::Array(branches)) = schema.get(keyword) else { continue };
        if keyword == "allOf" {
            for branch in branches {
                valid = json_check(branch, v, path, ctx, issues) && valid;
            }
            continue;
        }
        let mut matches = 0;
        let mut first: Option<Vec<Issue>> = None;
        for branch in branches {
            let mut branch_issues = Vec::new();
            if json_check(branch, v, path, ctx, &mut branch_issues) {
                matches += 1;
            } else if first.is_none() {
                first = Some(branch_issues);
            }
        }
        let ok = if keyword == "anyOf" { matches > 0 } else { matches == 1 };
        if !ok {
            match first {
                Some(found) if matches == 0 && !found.is_empty() => issues.extend(found),
                _ => push(issues, path, if keyword == "anyOf" { "must match at least one schema" } else { "must match exactly one schema" }, Kind::Other),
            }
            valid = false;
        }
    }
    if let Some(not) = schema.get("not")
        && json_check(not, v, path, ctx, &mut Vec::new())
    {
        push(issues, path, "must not match excluded schema", Kind::Other);
        valid = false;
    }
    if let Some(cond) = schema.get("if") {
        let branch = if json_check(cond, v, path, ctx, &mut Vec::new()) { schema.get("then") } else { schema.get("else") };
        if let Some(branch) = branch {
            valid = json_check(branch, v, path, ctx, issues) && valid;
        }
    }
    match v {
        Value::Object(obj) => valid = json_object(schema, obj, path, ctx, issues) && valid,
        Value::Array(items) => valid = json_array(schema, items, path, ctx, issues) && valid,
        Value::String(s) => valid = json_string(schema, s, path, issues) && valid,
        Value::Number(n) => {
            if let Some(n) = n.as_f64().filter(|f| f.is_finite()) {
                valid = json_number(schema, n, path, issues) && valid;
            }
        }
        _ => {}
    }
    valid
}

fn json_object(schema: &Map<String, Value>, obj: &Map<String, Value>, path: &[String], ctx: &mut JsonCtx, issues: &mut Vec<Issue>) -> bool {
    let mut valid = true;
    let empty = Map::new();
    let props = schema.get("properties").and_then(Value::as_object).unwrap_or(&empty);
    if let Some(Value::Array(required)) = schema.get("required")
        && required.iter().all(Value::is_string)
    {
        for key in required.iter().filter_map(Value::as_str) {
            if !obj.contains_key(key) {
                push(issues, &child(path, key), "is required", Kind::Other);
                valid = false;
            }
        }
    }
    for (key, sub) in props {
        if let Some(val) = obj.get(key) {
            valid = json_check(sub, val, &child(path, key.as_str()), ctx, issues) && valid;
        }
    }
    if let Some(names) = schema.get("propertyNames") {
        for key in obj.keys() {
            valid = json_check(names, &Value::String(key.clone()), &child(path, key.as_str()), ctx, issues) && valid;
        }
    }
    let mut known: Vec<&str> = props.keys().map(String::as_str).collect();
    if let Some(Value::Object(patterns)) = schema.get("patternProperties") {
        for (pattern, sub) in patterns {
            let Ok(re) = regex::Regex::new(pattern) else {
                push(issues, path, format!("invalid patternProperties regex {pattern}"), Kind::Other);
                valid = false;
                continue;
            };
            for (key, val) in obj {
                if !re.is_match(key) {
                    continue;
                }
                known.push(key.as_str());
                valid = json_check(sub, val, &child(path, key.as_str()), ctx, issues) && valid;
            }
        }
    }
    if let Some(Value::Object(dependent)) = schema.get("dependentRequired") {
        for (key, deps) in dependent {
            let (true, Value::Array(deps)) = (obj.contains_key(key), deps) else { continue };
            for dep in deps.iter().filter_map(Value::as_str) {
                if !obj.contains_key(dep) {
                    push(issues, &child(path, dep), format!("is required when \"{key}\" is present"), Kind::Other);
                    valid = false;
                }
            }
        }
    }
    if let Some(Value::Object(dependent)) = schema.get("dependentSchemas") {
        let whole = Value::Object(obj.clone());
        for (key, sub) in dependent {
            if obj.contains_key(key) {
                valid = json_check(sub, &whole, path, ctx, issues) && valid;
            }
        }
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            for key in obj.keys().filter(|k| !known.contains(&k.as_str())) {
                // 원본 `flattenJsonSchemaIssues`: additionalProperties 이슈는 그 키를 지우는 unrecognized 갈래다.
                push(issues, &child(path, key.as_str()), "must not be present", Kind::Unrecognized(Vec::new()));
                valid = false;
            }
        }
        Some(Value::Bool(true)) | None => {}
        Some(additional) => {
            for (key, val) in obj.iter().filter(|(k, _)| !known.contains(&k.as_str())) {
                valid = json_check(additional, val, &child(path, key.as_str()), ctx, issues) && valid;
            }
        }
    }
    if let Some(min) = schema.get("minProperties").and_then(Value::as_u64).filter(|m| (obj.len() as u64) < *m) {
        push(issues, path, format!("must have at least {min} properties"), Kind::Other);
        valid = false;
    }
    if let Some(max) = schema.get("maxProperties").and_then(Value::as_u64).filter(|m| (obj.len() as u64) > *m) {
        push(issues, path, format!("must have at most {max} properties"), Kind::Other);
        valid = false;
    }
    valid
}

fn json_array(schema: &Map<String, Value>, items: &[Value], path: &[String], ctx: &mut JsonCtx, issues: &mut Vec<Issue>) -> bool {
    let mut valid = true;
    if let Some(min) = schema.get("minItems").and_then(Value::as_u64).filter(|m| (items.len() as u64) < *m) {
        push(issues, path, format!("must have at least {min} items"), Kind::Other);
        valid = false;
    }
    if let Some(max) = schema.get("maxItems").and_then(Value::as_u64).filter(|m| (items.len() as u64) > *m) {
        push(issues, path, format!("must have at most {max} items"), Kind::Other);
        valid = false;
    }
    if schema.get("uniqueItems") == Some(&Value::Bool(true)) {
        for i in 0..items.len() {
            for j in i + 1..items.len() {
                if json_equal(&items[i], &items[j]) {
                    push(issues, &child(path, j.to_string()), "must be unique", Kind::Other);
                    valid = false;
                }
            }
        }
    }
    let prefix = schema.get("prefixItems").and_then(Value::as_array);
    match (schema.get("items"), prefix) {
        (Some(Value::Array(_)), _) => {
            push(issues, path, "array-valued items is not valid in JSON Schema 2020-12; use prefixItems", Kind::Other);
            valid = false;
        }
        (rest, Some(prefix)) => {
            for (i, (sub, item)) in prefix.iter().zip(items).enumerate() {
                valid = json_check(sub, item, &child(path, i.to_string()), ctx, issues) && valid;
            }
            if let Some(rest) = rest {
                for (i, item) in items.iter().enumerate().skip(prefix.len()) {
                    valid = json_check(rest, item, &child(path, i.to_string()), ctx, issues) && valid;
                }
            }
        }
        (Some(sub), None) => {
            for (i, item) in items.iter().enumerate() {
                valid = json_check(sub, item, &child(path, i.to_string()), ctx, issues) && valid;
            }
        }
        (None, None) => {}
    }
    if let Some(contains) = schema.get("contains") {
        let min = schema.get("minContains").and_then(Value::as_u64).unwrap_or(1);
        let max = schema.get("maxContains").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let count = items.iter().enumerate().filter(|(i, item)| json_check(contains, item, &child(path, i.to_string()), ctx, &mut Vec::new())).count() as u64;
        if count < min {
            push(issues, path, format!("must contain at least {min} matching item(s)"), Kind::Other);
            valid = false;
        }
        if count > max {
            push(issues, path, format!("must contain at most {max} matching item(s)"), Kind::Other);
            valid = false;
        }
    }
    valid
}

fn json_string(schema: &Map<String, Value>, s: &str, path: &[String], issues: &mut Vec<Issue>) -> bool {
    let mut valid = true;
    if let Some(min) = schema.get("minLength").and_then(Value::as_u64).filter(|m| (js_len(s) as u64) < *m) {
        push(issues, path, format!("must be at least {min} characters"), Kind::Other);
        valid = false;
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_u64).filter(|m| (js_len(s) as u64) > *m) {
        push(issues, path, format!("must be at most {max} characters"), Kind::Other);
        valid = false;
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        match regex_test(pattern, s) {
            Some(true) => {}
            Some(false) => {
                push(issues, path, "must match pattern", Kind::Other);
                valid = false;
            }
            None => {
                push(issues, path, "schema pattern is invalid", Kind::Other);
                valid = false;
            }
        }
    }
    valid
}

fn json_number(schema: &Map<String, Value>, n: f64, path: &[String], issues: &mut Vec<Issue>) -> bool {
    let mut valid = true;
    let num = |k: &str| schema.get(k).and_then(Value::as_f64);
    let mut fail = |message: String| {
        push(issues, path, message, Kind::Other);
        valid = false;
    };
    if let Some(m) = num("minimum").filter(|m| n < *m) {
        fail(format!("must be >= {}", js_number(m)));
    }
    if let Some(m) = num("maximum").filter(|m| n > *m) {
        fail(format!("must be <= {}", js_number(m)));
    }
    if let Some(m) = num("exclusiveMinimum").filter(|m| n <= *m) {
        fail(format!("must be > {}", js_number(m)));
    }
    if let Some(m) = num("exclusiveMaximum").filter(|m| n >= *m) {
        fail(format!("must be < {}", js_number(m)));
    }
    if schema.get("exclusiveMinimum") == Some(&Value::Bool(true))
        && let Some(m) = num("minimum").filter(|m| n <= *m)
    {
        fail(format!("must be > {}", js_number(m)));
    }
    if schema.get("exclusiveMaximum") == Some(&Value::Bool(true))
        && let Some(m) = num("maximum").filter(|m| n >= *m)
    {
        fail(format!("must be < {}", js_number(m)));
    }
    if let Some(step) = num("multipleOf").filter(|s| *s > 0.0) {
        let q = n / step;
        if (q - q.round()).abs() > f64::EPSILON * 10.0 {
            fail(format!("must be a multiple of {}", js_number(step)));
        }
    }
    valid
}

fn json_valid(schema: &Value, v: &Value) -> bool {
    json_check(schema, v, &[], &mut JsonCtx { root: schema, depth: 0 }, &mut Vec::new())
}

// ============================================================================
// 정규화·강제 변환(원본 validation.ts의 LLM 버릇 처리)
// ============================================================================

/// 숫자 문자열(앞자리 0 허용, 원본 `NUMERIC_STRING_PATTERN`)을 숫자로.
fn parse_numeric_string(s: &str) -> Option<f64> {
    let t = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exponent) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let ok = digits(int)
        && frac.is_none_or(digits)
        && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    if !ok {
        return None;
    }
    s.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// JS 숫자를 JSON 값으로(정수 값은 정수로 적는다).
fn js_number_value(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 { Value::from(f as i64) } else { Value::from(f) }
}

fn matches_any(v: &Value, types: &[String]) -> bool {
    types.iter().any(|t| matches_type(t, v))
}

/// 원본 `tryParseNumberString`.
fn try_parse_number_string(s: &str, types: &[String]) -> Option<Value> {
    if !types.iter().any(|t| t == "number" || t == "integer") {
        return None;
    }
    let parsed = js_number_value(parse_numeric_string(s.trim())?);
    matches_any(&parsed, types).then_some(parsed)
}

/// 원본 JSON 숫자 리터럴(`JSON_NUMBER_PATTERN`, 앞자리 0 불가).
fn is_json_number_literal(s: &str) -> bool {
    let t = s.strip_prefix(['+', '-']).unwrap_or(s);
    let int_end = t.find(['.', 'e', 'E']).unwrap_or(t.len());
    let int = &t[..int_end];
    (int == "0" || (!int.is_empty() && !int.starts_with('0'))) && parse_numeric_string(s).is_some()
}

/// 문자열 밖의 글자 그대로 `\n`·`\t`·`\r`를 공백으로(원본 `cleanLiteralEscapes`).
fn clean_literal_escapes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let (mut i, mut in_string) = (0, false);
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            if ch == '\\' && i + 1 < chars.len() {
                out.push(ch);
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], 'n' | 't' | 'r') {
            out.push(' ');
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// 문자열 안의 날 제어 문자를 이스케이프한다(원본 `escapeRawControlsInJsonStrings`). 바뀌지 않으면 `None`.
fn escape_raw_controls(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let (mut in_string, mut escaped, mut changed) = (false, false, false);
    for ch in value.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            } else if (ch as u32) < 0x20 {
                changed = true;
                match ch {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    _ => out.push_str(&format!("\\u{:04x}", ch as u32)),
                }
                continue;
            }
        } else if ch == '"' {
            in_string = true;
        }
        out.push(ch);
    }
    changed.then_some(out)
}

fn parse_json(s: &str) -> Option<Value> {
    serde_json::from_str(s).ok()
}

/// 끝쪽 괄호 한 글자 오류를 고쳐 본다(원본 `tryHealMalformedJson`).
fn try_heal(value: &str) -> Option<Value> {
    if let Some(v) = parse_json(value) {
        return Some(v);
    }
    let chars: Vec<char> = value.chars().collect();
    let tail = chars.len().saturating_sub(MAX_HEAL_DISTANCE * 2 + 1);
    for i in tail..chars.len() {
        let candidate: String = chars[..i].iter().chain(&chars[i + 1..]).collect();
        if let Some(v) = parse_json(&candidate) {
            return Some(v);
        }
    }
    for i in tail..chars.len() {
        for replacement in ['[', ']', '{', '}'] {
            if replacement == chars[i] {
                continue;
            }
            let candidate: String = chars[..i].iter().chain(std::iter::once(&replacement)).chain(&chars[i + 1..]).collect();
            if let Some(v) = parse_json(&candidate) {
                return Some(v);
            }
        }
    }
    None
}

/// 균형 잡힌 첫 컨테이너만 떼어 읽는다(원본 `tryParseLeadingJsonContainer`).
fn try_leading_container(value: &str) -> Option<Value> {
    let first = value.chars().next()?;
    let closing = match first {
        '{' => '}',
        '[' => ']',
        _ => return None,
    };
    let (mut depth, mut in_string, mut escaped) = (0i32, false, false);
    for (index, ch) in value.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            continue;
        }
        if ch == first {
            depth += 1;
            continue;
        }
        if ch != closing {
            continue;
        }
        depth -= 1;
        if depth != 0 {
            continue;
        }
        let prefix = &value[..index + ch.len_utf8()];
        if let Some(v) = parse_json(prefix) {
            return Some(v);
        }
        let cleaned = clean_literal_escapes(prefix);
        if cleaned != prefix
            && let Some(v) = parse_json(&cleaned)
        {
            return Some(v);
        }
        if let Some(escaped) = escape_raw_controls(prefix)
            && let Some(v) = parse_json(&escaped)
        {
            return Some(v);
        }
        return try_heal(prefix);
    }
    None
}

/// 원본 `tryParseJsonForTypes`.
fn try_parse_json_for_types(value: &str, types: &[String]) -> Option<Value> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(n) = try_parse_number_string(trimmed, types) {
        return Some(n);
    }
    let looks_object = trimmed.starts_with('{');
    let looks_array = trimmed.starts_with('[');
    let looks_literal = matches!(trimmed, "true" | "false" | "null") || is_json_number_literal(trimmed);
    if !looks_object && !looks_array && !looks_literal {
        return None;
    }
    if let Some(parsed) = parse_json(trimmed) {
        // "null"은 기대 타입과 상관없이 null로 받는다(선택 필드는 정규화가 지운다).
        if parsed.is_null() && trimmed == "null" {
            return Some(Value::Null);
        }
        return matches_any(&parsed, types).then_some(parsed);
    }
    if looks_object || looks_array {
        if let Some(escaped) = escape_raw_controls(trimmed)
            && let Some(parsed) = parse_json(&escaped).filter(|p| matches_any(p, types))
        {
            return Some(parsed);
        }
        if let Some(parsed) = try_leading_container(trimmed).filter(|p| matches_any(p, types)) {
            return Some(parsed);
        }
        if let Some(parsed) = try_heal(trimmed).filter(|p| matches_any(p, types)) {
            return Some(parsed);
        }
    }
    None
}

/// 원본 `normalizeOptionalNullsForSchema`: 선택 필드의 null/"null" 제거, 필수 필드 null의 `default` 대입,
/// 숫자 타입 문자열의 숫자 변환, 루트가 아닌 엄격 객체의 null 모르는 키 제거. 바뀌면 새 값을 돌려준다.
fn normalize(schema: &Value, value: &Value, is_root: bool) -> Option<Value> {
    if value.is_null() {
        return None;
    }
    let schema_obj = schema.as_object()?;
    for keyword in ["anyOf", "oneOf"] {
        let Some(Value::Array(branches)) = schema_obj.get(keyword) else { continue };
        let mut candidate = None;
        for branch in branches {
            let Some(normalized) = normalize(branch, value, is_root) else { continue };
            if json_valid(branch, &normalized) {
                return Some(normalized);
            }
            candidate.get_or_insert(normalized);
        }
        if candidate.is_some() {
            return candidate;
        }
    }
    if let Some(Value::Array(branches)) = schema_obj.get("allOf") {
        let mut next: Option<Value> = None;
        for branch in branches {
            if let Some(normalized) = normalize(branch, next.as_ref().unwrap_or(value), is_root) {
                next = Some(normalized);
            }
        }
        if next.is_some() {
            return next;
        }
    }
    if let Value::Array(items) = value {
        let item_schema = schema_obj.get("items").filter(|s| s.is_object())?;
        let mut next: Option<Vec<Value>> = None;
        for (i, item) in items.iter().enumerate() {
            if let Some(normalized) = normalize(item_schema, item, false) {
                next.get_or_insert_with(|| items.clone())[i] = normalized;
            }
        }
        return next.map(Value::Array);
    }
    let ty = schema_obj.get("type").and_then(Value::as_str);
    if let (Some(t @ ("number" | "integer")), Value::String(s)) = (ty, value) {
        return try_parse_number_string(s, &[t.to_string()]);
    }
    if ty != Some("object") {
        return None;
    }
    let (Value::Object(obj), Some(props)) = (value, schema_obj.get("properties").and_then(Value::as_object)) else { return None };
    let required = required_of(schema);
    let mut next: Option<Map<String, Value>> = None;
    for (key, prop_schema) in props {
        let Some(current) = next.as_ref().unwrap_or(obj).get(key).cloned() else { continue };
        let nullish = current.is_null() || current.as_str() == Some("null");
        if nullish && !required.contains(&key.as_str()) {
            next.get_or_insert_with(|| obj.clone()).shift_remove(key);
            continue;
        }
        if nullish && let Some(default) = prop_schema.get("default") {
            next.get_or_insert_with(|| obj.clone()).insert(key.clone(), default.clone());
            continue;
        }
        if let Some(normalized) = normalize(prop_schema, &current, false) {
            next.get_or_insert_with(|| obj.clone()).insert(key.clone(), normalized);
        }
    }
    if !is_root && schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
        let unknown: Vec<String> = next
            .as_ref()
            .unwrap_or(obj)
            .iter()
            .filter(|(k, v)| !props.contains_key(k.as_str()) && (v.is_null() || v.as_str() == Some("null")))
            .map(|(k, _)| k.clone())
            .collect();
        for key in unknown {
            next.get_or_insert_with(|| obj.clone()).shift_remove(&key);
        }
    }
    next.map(Value::Object)
}

fn delete_at(root: &mut Value, path: &[String]) -> bool {
    let Some((last, parents)) = path.split_last() else { return false };
    let mut cur = root;
    for seg in parents {
        cur = match cur {
            Value::Array(items) => match seg.parse::<usize>().ok().and_then(|i| items.get_mut(i)) {
                Some(next) => next,
                None => return false,
            },
            Value::Object(map) => match map.get_mut(seg) {
                Some(next) => next,
                None => return false,
            },
            _ => return false,
        };
    }
    match cur {
        Value::Array(items) => match last.parse::<usize>() {
            Ok(i) if i < items.len() => {
                items.remove(i);
                true
            }
            _ => false,
        },
        Value::Object(map) => map.shift_remove(last).is_some(),
        _ => false,
    }
}

fn value_at_mut<'a>(root: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut cur = root;
    for seg in path {
        cur = match cur {
            Value::Array(items) => items.get_mut(seg.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get_mut(seg)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// 원본 `coerceArgsFromIssues`: 모르는 키를 지우고, 타입이 틀린 문자열을 기대 타입의 JSON 값으로 바꾼다.
fn coerce(value: &mut Value, issues: &[Issue]) -> bool {
    let mut changed = false;
    for issue in issues {
        match &issue.kind {
            Kind::Unrecognized(keys) if keys.is_empty() => changed |= delete_at(value, &issue.path),
            Kind::Unrecognized(keys) => {
                for key in keys {
                    changed |= delete_at(value, &child(&issue.path, key.as_str()));
                }
            }
            Kind::Type(types) => {
                let Some(target) = value_at_mut(value, &issue.path) else { continue };
                let Value::String(s) = &*target else { continue };
                if let Some(parsed) = try_parse_json_for_types(s, types) {
                    *target = parsed;
                    changed = true;
                }
            }
            Kind::Other => {}
        }
    }
    changed
}

/// 없는 선택 필드에 스키마 `default`를 넣는다(Zod `.default()`와 같은 효과, 실측: bash `timeout: 300`).
fn apply_defaults(schema: &Value, v: &mut Value) {
    let (Some(props), Value::Object(obj)) = (schema.get("properties").and_then(Value::as_object), v) else { return };
    for (k, sub) in props {
        match obj.get_mut(k) {
            Some(child) => apply_defaults(sub, child),
            None => {
                if let Some(d) = sub.get("default") {
                    obj.insert(k.clone(), d.clone());
                }
            }
        }
    }
}

fn run_check(dialect: Dialect, schema: &Value, value: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    match dialect {
        Dialect::Zod => zod_check(schema, value, &[], &mut issues),
        Dialect::JsonSchema => {
            json_check(schema, value, &[], &mut JsonCtx { root: schema, depth: 0 }, &mut issues);
        }
    }
    issues
}

/// 원본 `validateToolArguments` 머리: 도구의 원시 인자 계약(`rawArgumentValidation`)을 먼저 보고 스키마로 검증한다.
pub fn validate_tool_call_arguments(tool: &dyn gjc_core::AgentTool, args: &Value, dialect: Dialect) -> Result<Value, String> {
    match tool.raw_argument_validation(args) {
        gjc_core::RawArgumentValidation::Reject { code, rejected_keys, hint } => {
            Err(gjc_core::tool::raw_rejection_message(tool.name(), code, &rejected_keys, hint.as_deref()))
        }
        gjc_core::RawArgumentValidation::Accept(value) => validate_tool_arguments_with(tool.name(), &tool.parameters(), &value, dialect),
        gjc_core::RawArgumentValidation::Passthrough => validate_tool_arguments_with(tool.name(), &tool.parameters(), args, dialect),
    }
}

/// 불러온 도구(Zod)로 검증한다. 성공하면 정규화된 인자를, 실패하면 원본 형식의 오류 메시지를 돌려준다.
pub fn validate_tool_arguments(tool_name: &str, schema: &Value, args: &Value) -> Result<Value, String> {
    validate_tool_arguments_with(tool_name, schema, args, Dialect::Zod)
}

/// `dialect`에 맞는 검증기로 검증한다. Zod는 성공한 값에 스키마 `default`를 채우고, JSON Schema는 채우지 않는다.
pub fn validate_tool_arguments_with(tool_name: &str, schema: &Value, args: &Value, dialect: Dialect) -> Result<Value, String> {
    let mut value = args.clone();
    if let Some(normalized) = normalize(schema, &value, true) {
        value = normalized;
    }
    let mut issues = run_check(dialect, schema, &value);
    for _ in 0..MAX_COERCION_PASSES {
        if issues.is_empty() || !coerce(&mut value, &issues) {
            break;
        }
        if let Some(normalized) = normalize(schema, &value, true) {
            value = normalized;
        }
        issues = run_check(dialect, schema, &value);
    }
    if issues.is_empty() {
        if dialect == Dialect::Zod {
            apply_defaults(schema, &mut value);
        }
        return Ok(value);
    }
    let errors = issues
        .iter()
        .map(|i| format!("  - {}: {}", if i.path.is_empty() { "root".to_string() } else { i.path.join("/") }, i.message))
        .collect::<Vec<_>>()
        .join("\n");
    let mut fields: Vec<String> = Vec::new();
    for issue in &issues {
        let pointers = match &issue.kind {
            Kind::Unrecognized(keys) if !keys.is_empty() => keys.iter().map(|k| pointer(&child(&issue.path, k.as_str()))).collect(),
            _ => vec![pointer(&issue.path)],
        };
        for p in pointers {
            let p = if p.is_empty() { "/".to_string() } else { p };
            if !fields.contains(&p) {
                fields.push(p);
            }
        }
    }
    let omitted = fields.len().saturating_sub(MAX_REJECTED_FIELDS);
    let lines = fields.iter().take(MAX_REJECTED_FIELDS).map(|f| format!("  - {f}")).collect::<Vec<_>>().join("\n");
    let tail = if omitted > 0 { format!("\n  … and {omitted} more") } else { String::new() };
    Err(format!("Validation failed for tool \"{tool_name}\":\n{errors}\n\nRejected fields:\n{lines}{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({"type":"object","required":["path"],"properties":{
            "path":{"type":"string"},"limit":{"type":"number"},"all":{"type":"boolean"},
            "edits":{"type":"array","items":{"type":"object","required":["old_text"],"properties":{"old_text":{"type":"string"}}}}}})
    }

    fn write_schema() -> Value {
        json!({"type":"object","properties":{"_i":{"type":"string"},"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false})
    }

    fn find_schema() -> Value {
        json!({"type":"object","properties":{"_i":{"type":"string"},
            "paths":{"minItems":1,"type":"array","items":{"type":"string"}},
            "limit":{"default":1000,"type":"number"},"timeout":{"default":5,"type":"number","minimum":0.5,"maximum":60}},
            "required":["paths"],"additionalProperties":false})
    }

    #[test]
    fn strips_optional_nulls_and_coerces_strings() {
        let out = validate_tool_arguments("t", &schema(), &json!({"path":"a","limit":"12","all":"true","edits":null})).unwrap();
        assert_eq!(out, json!({"path":"a","limit":12,"all":true}));
        let out = validate_tool_arguments("t", &schema(), &json!({"path":"a","edits":"[{\"old_text\":\"x\"}]"})).unwrap();
        assert_eq!(out["edits"][0]["old_text"], "x");
    }

    #[test]
    fn reports_header_and_rejected_fields_without_echoing_values() {
        let err = validate_tool_arguments("edit", &schema(), &json!({"limit":"secret-value","edits":[{}]})).unwrap_err();
        assert!(err.starts_with("Validation failed for tool \"edit\":\n"), "{err}");
        assert!(err.contains("\n\nRejected fields:\n  - /path\n  - /limit\n  - /edits/0/old_text"), "{err}");
        assert!(!err.contains("secret-value"), "인자 값이 오류에 노출되면 안 된다: {err}");
    }

    #[test]
    fn 객체가_아닌_인자는_루트_타입_오류() {
        let s = json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]});
        let err = validate_tool_arguments("t", &s, &json!("oops")).unwrap_err();
        assert_eq!(err, "Validation failed for tool \"t\":\n  - root: Invalid input: expected object, received string\n\nRejected fields:\n  - /");
    }

    #[test]
    fn 실측과_같은_zod_문구() {
        let s = json!({"type":"object","properties":{"_i":{"type":"string"},"path":{"type":"string"}},"required":["path"],"additionalProperties":false});
        let err = validate_tool_arguments("read", &s, &json!({})).unwrap_err();
        assert_eq!(err, "Validation failed for tool \"read\":\n  - path: Invalid input: expected string, received undefined\n\nRejected fields:\n  - /path");
        // 실측: 모르는 키는 강제 변환이 지워 통과한다(오류 목록에 남지 않는다).
        let out = validate_tool_arguments("read", &s, &json!({"path":"a","extra":"y","b":2})).unwrap();
        assert_eq!(out, json!({"path":"a"}));
        let err = validate_tool_arguments("read", &s, &json!({"path":1,"foo":1})).unwrap_err();
        assert_eq!(err, "Validation failed for tool \"read\":\n  - path: Invalid input: expected string, received number\n\nRejected fields:\n  - /path");
    }

    #[test]
    fn 선택_필드의_문자열_null은_타입과_상관없이_지운다() {
        let s = json!({"type":"object","properties":{"path":{"type":"string"},"truncation":{"type":"string","enum":["head","last","both"]}},"required":["path"]});
        assert_eq!(validate_tool_arguments("read", &s, &json!({"path":"a","truncation":"null"})).unwrap(), json!({"path":"a"}));
        // 필수 필드의 "null"은 문자열 그대로 통과한다(실측: write content "null").
        let out = validate_tool_arguments_with("write", &write_schema(), &json!({"path":"w","content":"null"}), Dialect::JsonSchema).unwrap();
        assert_eq!(out["content"], "null");
    }

    #[test]
    fn zod_레코드_문구() {
        let s = json!({"type":"object","properties":{"env":{"type":"object","propertyNames":{"type":"string","pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},"additionalProperties":{"type":"string"}}}});
        let err = validate_tool_arguments("bash", &s, &json!({"env":"x"})).unwrap_err();
        assert!(err.contains("  - env: Invalid input: expected record, received string\n"), "{err}");
        let err = validate_tool_arguments("bash", &s, &json!({"env":{"A":1}})).unwrap_err();
        assert!(err.contains("  - env/A: Invalid input: expected string, received number\n\nRejected fields:\n  - /env/A"), "{err}");
        let err = validate_tool_arguments("bash", &s, &json!({"env":{"1BAD":"x"}})).unwrap_err();
        assert!(err.contains("  - env/1BAD: Invalid key in record\n\nRejected fields:\n  - /env/1BAD"), "{err}");
    }

    #[test]
    fn 지연_도구는_json_schema_문구를_쓰고_기본값을_채우지_않는다() {
        let j = |args: Value| validate_tool_arguments_with("find", &find_schema(), &args, Dialect::JsonSchema);
        assert_eq!(j(json!({"paths":"*.txt"})).unwrap_err(), "Validation failed for tool \"find\":\n  - paths: expected array, received string\n\nRejected fields:\n  - /paths");
        assert!(j(json!({"paths":[]})).unwrap_err().contains("  - paths: must have at least 1 items\n"));
        assert!(j(json!({"paths":["a"],"timeout":100})).unwrap_err().contains("  - timeout: must be <= 60\n"));
        assert!(j(json!({"paths":["a"],"timeout":0.1})).unwrap_err().contains("  - timeout: must be >= 0.5\n"));
        assert_eq!(j(json!({"paths":["a"],"zz":1})).unwrap(), json!({"paths":["a"]}));
        assert_eq!(j(json!({"paths":"[\"*.rs\"]"})).unwrap(), json!({"paths":["*.rs"]}));
        let w = |args: Value| validate_tool_arguments_with("write", &write_schema(), &args, Dialect::JsonSchema);
        assert_eq!(w(json!({"content":"a"})).unwrap_err(), "Validation failed for tool \"write\":\n  - path: is required\n\nRejected fields:\n  - /path");
        assert_eq!(
            w(json!({"path":5,"content":6})).unwrap_err(),
            "Validation failed for tool \"write\":\n  - path: expected string, received integer\n  - content: expected string, received integer\n\nRejected fields:\n  - /path\n  - /content"
        );
        // Zod였다면 채웠을 기본값이 없다.
        assert_eq!(validate_tool_arguments("find", &find_schema(), &json!({"paths":["a"]})).unwrap(), json!({"paths":["a"],"limit":1000,"timeout":5}));
    }

    #[test]
    fn 숫자_문자열과_json_조각_강제_변환() {
        let s = json!({"type":"object","properties":{"timeout":{"type":"number"},"items":{"type":"array","items":{"type":"string"}}}});
        assert_eq!(validate_tool_arguments("t", &s, &json!({"timeout":" 7 "})).unwrap(), json!({"timeout":7}));
        assert!(validate_tool_arguments("t", &s, &json!({"timeout":"5s"})).unwrap_err().contains("  - timeout: Invalid input: expected number, received string\n"));
        // 끝에 쓰레기가 붙은 컨테이너와 끝 괄호 한 글자 오류.
        assert_eq!(validate_tool_arguments("t", &s, &json!({"items":"[\"a\"] trailing"})).unwrap(), json!({"items":["a"]}));
        assert_eq!(validate_tool_arguments("t", &s, &json!({"items":"[\"a\"}"})).unwrap(), json!({"items":["a"]}));
    }

    #[test]
    fn 범위와_열거_문구() {
        let s = json!({"type":"object","additionalProperties":false,"required":["command"],"properties":{
            "command":{"type":"string"},"timeout":{"type":"number","default":300,"minimum":0.5,"maximum":60},
            "mode":{"type":"string","enum":["a","b"]},"paths":{"type":"array","minItems":1,"items":{"type":"string"}}}});
        assert_eq!(validate_tool_arguments("t", &s, &json!({"command":"x"})).unwrap(), json!({"command":"x","timeout":300}));
        let err = validate_tool_arguments("t", &s, &json!({"command":1,"timeout":90,"mode":"c","paths":[],"zz":1})).unwrap_err();
        assert_eq!(
            err,
            "Validation failed for tool \"t\":\n  - command: Invalid input: expected string, received number\n  - timeout: Too big: expected number to be <=60\n  - mode: Invalid option: expected one of \"a\"|\"b\"\n  - paths: Too small: expected array to have >=1 items\n\nRejected fields:\n  - /command\n  - /timeout\n  - /mode\n  - /paths"
        );
        let err = validate_tool_arguments_with("t", &s, &json!({"command":"x","mode":"c"}), Dialect::JsonSchema).unwrap_err();
        assert!(err.contains("  - mode: must be one of the allowed enum values\n"), "{err}");
    }
}
