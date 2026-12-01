//! 세션 상태(설정 옵션·모드)와 `_gjc/sdk/*` 연산 정책. 원본 `acp-agent.ts`의 `acpSessionStateFromConfig`(1474)·`ACP_CONFIG_OPTIONS`(561)·
//! `sdk/acp/adapter.ts`의 `#assertGenericDisposition`(978). 모르는 연산은 호스트가 `unknown_operation`으로 답한다.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub const MODE_ID: &str = "mode";
pub const MODEL_ID: &str = "model";
pub const THINKING_ID: &str = "thinking";
pub const DEFAULT_MODE: &str = "default";
pub const PLAN_MODE: &str = "plan";

const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// 응답 봉투에서 `page.items`를 꺼낸다(원본 `pageItems`: `result.page`이거나 봉투의 `page`).
pub fn page_items(response: &Value) -> Vec<Value> {
    let result = response.get("result").filter(|r| r.is_object()).unwrap_or(response);
    result.get("page").and_then(|p| p.get("items")).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// 원본 `configValues`: 항목마다 `{id, value}`이거나 `{키: 문자열 값, …}`.
fn config_values(response: &Value) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for item in page_items(response) {
        let Some(record) = item.as_object() else { continue };
        if let (Some(id), Some(value)) = (record.get("id").and_then(Value::as_str), record.get("value").and_then(Value::as_str)) {
            values.insert(id.to_string(), value.to_string());
            continue;
        }
        for (key, value) in record {
            if let Some(text) = value.as_str() {
                values.insert(key.clone(), text.to_string());
            }
        }
    }
    values
}

fn named(options: &[(&str, &str)]) -> Value {
    Value::Array(options.iter().map(|(value, name)| json!({"value": value, "name": name})).collect())
}

/// 원본 `modelConfigOptions`: 카탈로그의 `provider/id`(이름이 있으면 이름), 현재 값이 없으면 덧붙인다.
fn model_options(catalog: &Value, current: Option<&str>, active: Option<&HashSet<String>>) -> Vec<Value> {
    let mut options: Vec<(String, String)> = Vec::new();
    for item in page_items(catalog) {
        let (Some(provider), Some(id)) = (item.get("provider").and_then(Value::as_str), item.get("id").and_then(Value::as_str)) else { continue };
        // 예약된 `gajae-code` 이름공간은 실제 공급자가 아니라 가상 묶음이라 걸러내지 않는다.
        if provider != "gajae-code" && active.is_some_and(|a| !a.contains(provider)) {
            continue;
        }
        let value = format!("{provider}/{id}");
        let name = item.get("name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| value.clone());
        if let Some(existing) = options.iter_mut().find(|(v, _)| *v == value) {
            existing.1 = name;
        } else {
            options.push((value, name));
        }
    }
    if let Some(current) = current
        && !options.iter().any(|(v, _)| v == current)
    {
        options.push((current.to_string(), current.to_string()));
    }
    options.into_iter().map(|(value, name)| json!({"value": value, "name": name})).collect()
}

/// 원본 `thinkingConfigOptions`: 현재 모델의 `thinking.validLevels`, 없으면 전부.
fn thinking_options(catalog: &Value, current_model: Option<&str>) -> Vec<Value> {
    let all = || THINKING_LEVELS.iter().map(|l| json!({"value": l, "name": l})).collect::<Vec<_>>();
    let Some(current) = current_model else { return all() };
    let Some((provider, id)) = current.split_once('/').filter(|(p, i)| !p.is_empty() && !i.is_empty()) else { return all() };
    let model = page_items(catalog).into_iter().find(|m| m.get("provider").and_then(Value::as_str) == Some(provider) && m.get("id").and_then(Value::as_str) == Some(id));
    let levels: Vec<Value> = model
        .and_then(|m| m.get("thinking")?.get("validLevels")?.as_array().cloned())
        .map(|levels| levels.into_iter().filter_map(|l| l.as_str().map(|s| json!({"value": s, "name": s}))).collect())
        .unwrap_or_default();
    if levels.is_empty() { all() } else { levels }
}

/// 원본 `acpSessionStateFromConfig`: `{configOptions, modes}`.
pub fn session_state(config: &Value, catalog: &Value, active: Option<&HashSet<String>>) -> Value {
    let values = config_values(config);
    let mode = if values.get(MODE_ID).map(String::as_str) == Some(PLAN_MODE) { PLAN_MODE } else { DEFAULT_MODE };
    let model = values.get(MODEL_ID).map(String::as_str);
    let mut options = vec![json!({"id": MODE_ID, "name": "Mode", "category": "mode", "type": "select", "currentValue": mode,
        "options": named(&[(DEFAULT_MODE, "Default"), (PLAN_MODE, "Plan")])})];
    let queue = |id: &str, name: &str, choices: &[(&str, &str)]| -> Option<Value> {
        let value = values.get(id)?;
        Some(json!({"id": id, "name": name, "options": named(choices), "type": "select", "currentValue": value}))
    };
    if let Some(value) = values.get(MODEL_ID) {
        options.push(json!({"id": MODEL_ID, "name": "Model", "category": "model", "options": model_options(catalog, model, active), "type": "select", "currentValue": value}));
    }
    if let Some(value) = values.get(THINKING_ID) {
        options.push(json!({"id": THINKING_ID, "name": "Thinking", "category": "thought_level", "options": thinking_options(catalog, model), "type": "select", "currentValue": value}));
    }
    let both = [("all", "All"), ("one-at-a-time", "One at a time")];
    options.extend(queue("steeringMode", "Steering queue", &both));
    options.extend(queue("followUpMode", "Follow-up queue", &both));
    options.extend(queue("toolInterruptPolicy", "Tool interrupt policy", &[("abort_tools", "Abort running tools"), ("finish_tools", "Finish running tools")]));
    json!({"configOptions": options, "modes": {"availableModes": [{"id": DEFAULT_MODE, "name": "Default"}, {"id": PLAN_MODE, "name": "Plan"}], "currentModeId": mode}})
}

/// 설정 옵션 id → 호스트 제어(원본 `ACP_CONFIG_CONTROL_OPERATIONS`).
pub fn config_control(config_id: &str) -> Option<&'static str> {
    match config_id {
        "steeringMode" => Some("queue.steering_mode.set"),
        "followUpMode" => Some("queue.follow_up_mode.set"),
        "toolInterruptPolicy" => Some("queue.tool_interrupt_policy.set"),
        _ => None,
    }
}

/// 원본 `#assertGenericDisposition`: ACP에서 쓸 수 없는 연산이면 (코드, 메시지).
pub fn disposition_error(kind: &str, name: &str) -> Option<(&'static str, String)> {
    let prohibited = if kind == "control" {
        // C25–C32·C34·C48(세션 수명)과 C54–C59(이미지 올리기·허락 채널): ACP에서 금지.
        matches!(
            name,
            "bash.execute" | "bash.abort" | "session.new" | "session.fork" | "session.resume" | "session.close" | "session.switch" | "session.branch" | "session.handoff" | "session.delete"
                | "turn.image.begin" | "turn.image.append" | "turn.image.finish" | "turn.image.discard" | "permission.channel.set" | "permission.respond"
        )
    } else {
        // 표에 없는 이름은 `unknown_operation`(원본 `#assertGenericDisposition`, `adapter.ts` 990).
        if !crate::host::is_sdk_query(name) {
            return Some(("unknown_operation", format!("Unknown SDK query: {name}")));
        }
        name == "permission.requests.list"
    };
    if prohibited {
        return Some(("operation_prohibited", format!("{name} is prohibited for ACP.")));
    }
    if kind == "control" && matches!(name, "auth.login" | "host_tools.register" | "host_uri.register") {
        return Some(("provider_required", format!("{name} must be invoked through ACP provider registration, not _gjc/sdk/control.")));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 설정_값이_없는_옵션은_빠지고_모드는_기본이다() {
        let config = json!({"page": {"items": [{"mode": "default", "model": "mock/m", "thinking": "off", "steeringMode": "all"}]}});
        let catalog = json!({"page": {"items": [{"provider": "mock", "id": "m", "name": "mock"}]}});
        let state = session_state(&config, &catalog, None);
        let ids: Vec<&str> = state["configOptions"].as_array().unwrap().iter().map(|o| o["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["mode", "model", "thinking", "steeringMode"]);
        assert_eq!(state["configOptions"][1]["options"], json!([{"value": "mock/m", "name": "mock"}]));
        assert_eq!(state["modes"]["currentModeId"], "default");
    }

    #[test]
    fn 생각_수준은_모델의_유효한_수준으로_좁혀진다() {
        let catalog = json!({"page": {"items": [{"provider": "p", "id": "x", "thinking": {"validLevels": ["off", "high"]}}]}});
        assert_eq!(thinking_options(&catalog, Some("p/x")), vec![json!({"value": "off", "name": "off"}), json!({"value": "high", "name": "high"})]);
        assert_eq!(thinking_options(&catalog, Some("p/none")).len(), 7);
    }

    #[test]
    fn 연산_처분은_원본_등록부를_따른다() {
        assert_eq!(disposition_error("control", "session.new").unwrap().1, "session.new is prohibited for ACP.");
        assert!(disposition_error("control", "turn.btw").is_none(), "모르는 연산은 호스트가 판단합니다");
        assert_eq!(disposition_error("query", "permission.requests.list").unwrap().0, "operation_prohibited");
        assert_eq!(disposition_error("control", "auth.login").unwrap().0, "provider_required");
        assert!(disposition_error("control", "permission_mode.set").is_none());
        assert!(disposition_error("query", "config.list/get").is_none());
    }
}
