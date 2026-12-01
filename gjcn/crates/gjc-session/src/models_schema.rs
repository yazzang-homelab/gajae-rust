//! `models.yml`의 `modelBindings`·`equivalence`·`profiles` 스키마 위반(원본 `config/models-config-schema.ts`의 `ModelBindingsSchema`·
//! `EquivalenceConfigSchema`·`ProfilesSchema`, zod 4.4.3 실측 문구와 차례).
//!
//! 위반은 zod가 내는 차례로 모은다: 객체는 모양의 키 차례 뒤에 모르는 키, 레코드는 읽은 키 차례, 배열은 원소 차례. 경로는 `/a/b` 꼴이고
//! 뿌리는 빈 문자열이다.
//!
//! zod 4 `z.union([문자열, 배열])`(`stringOrNonEmptyArray`)의 위반 고르기: 값이 문자열도 배열도 아니거나 배열 원소 중 문자열이 아닌 것이
//! 있으면 두 갈래가 모두 형식 오류로 끊겨 그 자리에 `Invalid input` 하나만 남는다. 그 밖에는 맞는 갈래의 위반(빈 배열·원소별 위반)이 그대로 나온다.

use serde_json::{Map, Value};

/// (경로, 문구).
pub type Issue = (String, String);

/// 원본 `GJC_MODEL_ASSIGNMENT_TARGET_IDS`.
const PROFILE_ROLES: [&str; 6] = ["default", "executor", "architect", "planner", "critic", "image"];
/// 원본 `ProfileModelSelectorPattern`.
const SELECTOR_PATTERN: &str = "^(?:[^,/]+/[^,]*[^,:]|[^/,]*[^/,:])$";
pub const SELECTOR_MESSAGE: &str = "Expected modelId or provider/modelId with optional :effort suffix";
const TOO_SMALL_STRING: &str = "Too small: expected string to have >=1 characters";

pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn expected(path: &str, kind: &str, got: Option<&Value>, out: &mut Vec<Issue>) {
    let got = got.map_or("undefined", type_name);
    out.push((path.to_string(), format!("Invalid input: expected {kind}, received {got}")));
}

/// `z.string().min(1)`.
fn non_empty_string(v: &Value, path: &str, out: &mut Vec<Issue>) {
    match v {
        Value::String(s) if s.is_empty() => out.push((path.to_string(), TOO_SMALL_STRING.into())),
        Value::String(_) => {}
        other => expected(path, "string", Some(other), out),
    }
}

/// `z.string().trim().min(1)[.regex(…)]`: 둘 다 어긋나면 둘 다 낸다.
fn selector_string(s: &str, path: &str, re: Option<&regex::Regex>, out: &mut Vec<Issue>) {
    let s = s.trim();
    if s.is_empty() {
        out.push((path.to_string(), TOO_SMALL_STRING.into()));
    }
    if let Some(re) = re
        && !re.is_match(s)
    {
        out.push((path.to_string(), SELECTOR_MESSAGE.into()));
    }
}

/// `stringOrNonEmptyArray(선택자)`.
fn selector_value(v: &Value, path: &str, re: Option<&regex::Regex>, out: &mut Vec<Issue>) {
    match v {
        Value::String(s) => selector_string(s, path, re, out),
        Value::Array(items) if items.iter().any(|x| !x.is_string()) => out.push((path.to_string(), "Invalid input".into())),
        Value::Array(items) if items.is_empty() => out.push((path.to_string(), "Too small: expected array to have >=1 items".into())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                selector_string(item.as_str().unwrap_or_default(), &format!("{path}/{i}"), re, out);
            }
        }
        _ => out.push((path.to_string(), "Invalid input".into())),
    }
}

fn selector_regex() -> regex::Regex {
    regex::Regex::new(SELECTOR_PATTERN).expect("선택자 정규식")
}

/// `ProfileDefinitionSchema`(엄격한 객체).
pub fn profile_issues(v: &Value, path: &str, out: &mut Vec<Issue>) {
    let Value::Object(m) = v else {
        expected(path, "object", Some(v), out);
        return;
    };
    let field = |k: &str| format!("{path}/{k}");
    match m.get("required_providers") {
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                non_empty_string(item, &format!("{path}/required_providers/{i}"), out);
            }
        }
        other => expected(&field("required_providers"), "array", other, out),
    }
    if let Some(d) = m.get("display_name") {
        non_empty_string(d, &field("display_name"), out);
    }
    match m.get("model_mapping") {
        Some(Value::Object(mapping)) => {
            let re = selector_regex();
            for (role, value) in mapping {
                let at = format!("{path}/model_mapping/{role}");
                if PROFILE_ROLES.contains(&role.as_str()) {
                    selector_value(value, &at, Some(&re), out);
                } else {
                    out.push((at, "Invalid key in record".into()));
                }
            }
        }
        other => expected(&field("model_mapping"), "record", other, out),
    }
    let unknown: Vec<String> =
        m.keys().filter(|k| !matches!(k.as_str(), "required_providers" | "display_name" | "model_mapping")).map(|k| format!("\"{k}\"")).collect();
    match unknown.len() {
        0 => {}
        1 => out.push((path.to_string(), format!("Unrecognized key: {}", unknown[0]))),
        _ => out.push((path.to_string(), format!("Unrecognized keys: {}", unknown.join(", ")))),
    }
}

/// `ProfilesSchema`: 이름은 비어 있지 않은 문자열인 레코드.
fn profiles_issues(v: &Value, out: &mut Vec<Issue>) {
    let Value::Object(m) = v else {
        expected("/profiles", "record", Some(v), out);
        return;
    };
    for (name, def) in m {
        if name.is_empty() {
            out.push(("/profiles/".into(), "Invalid key in record".into()));
        } else {
            profile_issues(def, &format!("/profiles/{name}"), out);
        }
    }
}

/// `ModelBindingsSchema`(느슨한 객체: 모르는 키는 버린다).
fn bindings_issues(v: &Value, out: &mut Vec<Issue>) {
    let Value::Object(m) = v else {
        expected("/modelBindings", "object", Some(v), out);
        return;
    };
    for key in ["modelRoles", "agentModelOverrides"] {
        let path = format!("/modelBindings/{key}");
        match m.get(key) {
            None => {}
            Some(Value::Object(roles)) => {
                for (role, value) in roles {
                    selector_value(value, &format!("{path}/{role}"), None, out);
                }
            }
            Some(other) => expected(&path, "record", Some(other), out),
        }
    }
}

/// `EquivalenceConfigSchema`(느슨한 객체).
fn equivalence_issues(v: &Value, out: &mut Vec<Issue>) {
    let Value::Object(m) = v else {
        expected("/equivalence", "object", Some(v), out);
        return;
    };
    match m.get("overrides") {
        None => {}
        Some(Value::Object(map)) => {
            for (k, value) in map {
                non_empty_string(value, &format!("/equivalence/overrides/{k}"), out);
            }
        }
        Some(other) => expected("/equivalence/overrides", "record", Some(other), out),
    }
    match m.get("exclude") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                non_empty_string(item, &format!("/equivalence/exclude/{i}"), out);
            }
        }
        Some(other) => expected("/equivalence/exclude", "array", Some(other), out),
    }
}

/// 뿌리 객체의 `modelBindings`·`equivalence`·`profiles` 위반(그 차례로).
pub fn section_issues(top: &Map<String, Value>) -> Vec<Issue> {
    let mut out = Vec::new();
    if let Some(v) = top.get("modelBindings") {
        bindings_issues(v, &mut out);
    }
    if let Some(v) = top.get("equivalence") {
        equivalence_issues(v, &mut out);
    }
    if let Some(v) = top.get("profiles") {
        profiles_issues(v, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn render(issues: &[Issue]) -> Vec<String> {
        issues.iter().map(|(p, m)| format!("{}: {m}", if p.is_empty() { "root" } else { p })).collect()
    }

    #[test]
    fn 프로필_위반_차례와_문구() {
        // 원본 0.20.0 시작 알림 실측(parity/models_yml_error_notice_probe.py `profiles`).
        let top = json!({"profiles": {
            "a": {"model_mapping": {"default": "x,y", "bogus": "p/m", "executor": []}, "extra": 1},
            "b": {"required_providers": [""], "display_name": "", "model_mapping": {"planner": " ", "critic": ["p/m", 5]}},
            "c": 3
        }});
        assert_eq!(
            render(&section_issues(top.as_object().unwrap())),
            [
                "/profiles/a/required_providers: Invalid input: expected array, received undefined",
                "/profiles/a/model_mapping/default: Expected modelId or provider/modelId with optional :effort suffix",
                "/profiles/a/model_mapping/bogus: Invalid key in record",
                "/profiles/a/model_mapping/executor: Too small: expected array to have >=1 items",
                "/profiles/a: Unrecognized key: \"extra\"",
                "/profiles/b/required_providers/0: Too small: expected string to have >=1 characters",
                "/profiles/b/display_name: Too small: expected string to have >=1 characters",
                "/profiles/b/model_mapping/planner: Too small: expected string to have >=1 characters",
                "/profiles/b/model_mapping/planner: Expected modelId or provider/modelId with optional :effort suffix",
                "/profiles/b/model_mapping/critic: Invalid input",
                "/profiles/c: Invalid input: expected object, received number",
            ]
        );
        assert_eq!(render(&section_issues(json!({"profiles": [1]}).as_object().unwrap())), ["/profiles: Invalid input: expected record, received array"]);
    }

    #[test]
    fn 바인딩과_동등성_위반() {
        let top = json!({
            "modelBindings": {"modelRoles": {"default": "", "executor": []}, "agentModelOverrides": 3, "junk": 1},
            "equivalence": {"overrides": {"a": ""}, "exclude": [""]}
        });
        assert_eq!(
            render(&section_issues(top.as_object().unwrap())),
            [
                "/modelBindings/modelRoles/default: Too small: expected string to have >=1 characters",
                "/modelBindings/modelRoles/executor: Too small: expected array to have >=1 items",
                "/modelBindings/agentModelOverrides: Invalid input: expected record, received number",
                "/equivalence/overrides/a: Too small: expected string to have >=1 characters",
                "/equivalence/exclude/0: Too small: expected string to have >=1 characters",
            ]
        );
    }
}
