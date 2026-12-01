//! Azure OpenAI Responses(`azure-openai-responses`) 요청 생성. 근거: 원본 `providers/azure-openai-responses.ts`.
//!
//! 응답 해석(SSE)·오류·재시도는 `openai_responses`와 같은 경로를 쓴다(`AzureOpenAI`는 OpenAI SDK의 하위 클래스다).
//! 다른 점: 주소(`<base>/responses?api-version=<버전>`, 버전 기본 `v1`), 인증 헤더(`api-key: <키>`, `Authorization` 없음),
//! 배포 이름(`AZURE_OPENAI_DEPLOYMENT_NAME_MAP`), 시스템 글은 `instructions`가 아니라 입력 항목(`developer` 또는 `system`),
//! `store`·세션 헤더·제어 토큰 중화 없음, 추론 강도는 매핑 없이 그대로, 출력 항목 저장(`providerPayload`) 없음.
//!
//! 미구현(범위 밖): `azureApiVersion`·`azureResourceName`·`azureBaseUrl`·`azureDeploymentName` 옵션(환경 변수만 읽는다),
//! 서비스 티어, 샘플링 확장 옵션, 이름 지정 `tool_choice`, 강제 도구 선택 거절 시 재시도, 속도 제한 감싸기(`wrapOpenAIFetchForBoundedRateLimits`).

use crate::common::{RequestParts, host_matches, host_of, put_header, resolve_max_tokens};
use crate::openai_responses::{convert_input, normalize_prompt_cache_key, supports_reasoning_control};
use crate::responses_history::sanitize_schema_for_responses;
use gjc_core::{Context, Model, StreamOptions};
use serde_json::{Map, Value, json};

const DEFAULT_API_VERSION: &str = "v1";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// 원본 `parseDeploymentNameMap`.
fn deployment_name(model: &Model) -> String {
    let map = env("AZURE_OPENAI_DEPLOYMENT_NAME_MAP").unwrap_or_default();
    for entry in map.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        // JS `split("=", 2)`는 두 조각까지만 돌려준다(나머지는 버린다).
        let mut it = entry.splitn(3, '=');
        let (Some(id), Some(deployment)) = (it.next(), it.next()) else { continue };
        if id.is_empty() || deployment.is_empty() {
            continue;
        }
        if id.trim() == model.id {
            return deployment.trim().to_string();
        }
    }
    model.id.clone()
}

/// 원본 `resolveAzureConfig`: (기준 주소, api-version).
fn resolve_config(model: &Model) -> Result<(String, String), String> {
    let api_version = env("AZURE_OPENAI_API_VERSION").unwrap_or_else(|| DEFAULT_API_VERSION.to_string());
    let mut base = env("AZURE_OPENAI_BASE_URL");
    if base.is_none()
        && let Some(resource) = env("AZURE_OPENAI_RESOURCE_NAME")
    {
        base = Some(format!("https://{resource}.openai.azure.com/openai/v1"));
    }
    if base.is_none() && !model.base_url.is_empty() {
        base = Some(model.base_url.clone());
    }
    let Some(base) = base else {
        return Err("Azure OpenAI base URL is required. Set AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME, or pass azureBaseUrl, azureResourceName, or model.baseUrl.".to_string());
    };
    Ok((base.trim_end_matches('/').to_string(), api_version))
}

/// 원본 `supportsDeveloperRole(resolvedBaseUrl)`의 문자열 갈래: 주소만 본다.
fn supports_developer_role(base_url: &str) -> bool {
    let lower = base_url.to_lowercase();
    let host = host_of(base_url);
    host_matches(host.as_deref(), "api.openai.com")
        || lower.contains(".openai.azure.com")
        || lower.contains("azure.com/openai")
        || lower.contains("models.inference.ai.azure.com")
        || lower.contains("githubcopilot.com")
        || lower.contains("copilot-api.")
}

/// 키 확인은 `lib.rs`가 한다(`AZURE_OPENAI_API_KEY`). 여기서는 주소 해석 실패만 오류다.
pub fn build_request(model: &Model, context: &Context, options: &StreamOptions) -> Result<RequestParts, String> {
    let (base, api_version) = resolve_config(model)?;
    let url = format!("{base}/responses?api-version={api_version}");

    // SDK 기본 헤더 뒤에 모델·호출자 헤더가 덮는다. 인증은 `api-key`다.
    let mut headers: Vec<(String, String)> = Vec::new();
    put_header(&mut headers, "Content-Type", "application/json");
    put_header(&mut headers, "Accept", "application/json");
    if let Some(key) = options.api_key.as_deref().filter(|k| !k.is_empty()) {
        put_header(&mut headers, "api-key", key);
    }
    for (k, v) in model.headers.iter().chain(options.headers.iter()) {
        put_header(&mut headers, k, v.clone());
    }

    let mut input = convert_input(model, context, true);
    // 시스템 글은 입력 맨 앞에 글마다 한 항목이다(`normalizeSystemPrompts`는 빈 글을 뺀다).
    let role = if model.reasoning && supports_developer_role(&base) { "developer" } else { "system" };
    let mut items: Vec<Value> = context.system_prompt.iter().filter(|p| !p.is_empty()).map(|p| json!({"role": role, "content": p})).collect();
    items.append(&mut input);
    let mut input = items;

    let mut body = Map::new();
    body.insert("model".into(), json!(deployment_name(model)));
    // 입력은 추론 처리에서 항목이 더해질 수 있어 마지막에 넣는다. 키 순서만 맞춰 자리를 잡아 둔다.
    body.insert("input".into(), Value::Null);
    body.insert("stream".into(), json!(true));
    if let Some(k) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
        body.insert("prompt_cache_key".into(), json!(normalize_prompt_cache_key(k)));
    }
    // 원본은 요청값이 있을 때만 싣지만 에이전트가 항상 채워 보낸다(`resolveDefaultRequestMaxTokens`).
    body.insert("max_output_tokens".into(), json!(resolve_max_tokens(model, options)));
    if let Some(t) = options.temperature {
        body.insert("temperature".into(), json!(t));
    }
    // 원본 `if (context.tools)`: 빈 목록도 `tools: []`로 보낸다.
    if context.tools.is_some() {
        let tools: Vec<Value> = context
            .tool_list()
            .iter()
            .map(|t| {
                let params = sanitize_schema_for_responses(&crate::tool_wire::flat_wire_schema(&t.parameters));
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": params, "strict": false})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        // 원본 `resolveToolChoice`: 이 모델이 받는 등급까지 낮춘다.
        if let Some(choice) = crate::tool_choice::resolve_tool_choice(model, options.tool_choice) {
            body.insert("tool_choice".into(), choice.responses_value());
        }
    }
    if model.reasoning {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
        if supports_reasoning_control(model) {
            if let Some(e) = crate::openai_responses::requested_reasoning(options) {
                body.insert("reasoning".into(), crate::openai_responses::reasoning_param(e.as_str(), options));
            } else if model.name.to_lowercase().starts_with("gpt-5") {
                input.push(json!({"role": "developer", "content": [{"type": "input_text", "text": "# Juice: 0 !important"}]}));
            }
        }
    }
    body.insert("input".into(), Value::Array(input));
    Ok(RequestParts { url, headers, body: Value::Object(body) })
}
