//! 내장 프로바이더 프리셋 카탈로그(원본 `packages/coding-agent/src/setup/provider-presets.json`).
//!
//! Standard Compute, UberLLM (#7725), Requesty (#7794), LLMTR (#8117), WorldRouter (#8255), TeamoRouter (#8038) 포함 18종.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// 원본 `provider-presets.json` 원본 JSON.
pub const PROVIDER_PRESETS_JSON: &str = r#"[
  {"id":"minimax","aliases":["minimax-code"],"name":"MiniMax Coding Plan","description":"OpenAI-compatible MiniMax Coding Plan endpoint","compatibility":"openai","api":"openai-completions","providerId":"minimax-code","baseUrl":"https://api.minimax.io/v1","apiKeyEnv":"MINIMAX_CODE_API_KEY","models":["MiniMax-M3"],"compat":{"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"reasoningContentField":"reasoning_content"}},
  {"id":"minimax-cn","aliases":["minimax-code-cn","minimaxi"],"name":"MiniMax Coding Plan (China)","description":"OpenAI-compatible MiniMax China endpoint","compatibility":"openai","api":"openai-completions","providerId":"minimax-code-cn","baseUrl":"https://api.minimaxi.com/v1","apiKeyEnv":"MINIMAX_CODE_CN_API_KEY","models":["MiniMax-M3"],"compat":{"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"reasoningContentField":"reasoning_content"}},
  {"id":"glm","aliases":["zai","z-ai","bigmodel"],"name":"GLM / zAI","description":"OpenAI-compatible GLM endpoint from zAI/BigModel","compatibility":"openai","api":"openai-completions","providerId":"glm-proxy","baseUrl":"https://api.z.ai/api/paas/v4","apiKeyEnv":"ZAI_API_KEY","models":["glm-4.6"],"compat":{"supportsDeveloperRole":false,"supportsReasoningEffort":false,"thinkingFormat":"zai","reasoningContentField":"reasoning_content"}},
  {"id":"alibaba-token-plan","aliases":["alibaba","token-plan"],"name":"Alibaba Token Plan","description":"OpenAI-compatible Alibaba Token Plan endpoint","compatibility":"openai","api":"openai-completions","providerId":"alibaba-token-plan","baseUrl":"https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1","apiKeyEnv":"ALIBABA_TOKEN_PLAN_API_KEY","models":["qwen3.8-max-preview","qwen3.8-max","glm-5.2","deepseek-v4-pro"],"modelApi":{"qwen3.8-max-preview":"openai-responses","qwen3.8-max":"openai-responses","glm-5.2":"openai-completions","deepseek-v4-pro":"openai-completions"},"compat":{"supportsDeveloperRole":false}},
  {"id":"cline-pass","aliases":["clinepass","cline"],"name":"ClinePass","description":"ClinePass subscription models discovered from Cline's upstream models.dev catalog","compatibility":"openai","api":"openai-completions","providerId":"cline-pass","baseUrl":"https://api.cline.bot/api/v1","apiKeyEnv":"CLINE_API_KEY","discovery":{"type":"models-dev","modelsDevProvider":"cline-pass"},"compat":{"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"reasoningContentField":"reasoning"}},
  {"id":"commandcode-goat","aliases":["commandcode","command-code","goat"],"name":"Command Code GOAT","description":"Command Code GOAT coding-plan models discovered from its OpenAI-compatible Provider API","compatibility":"openai","api":"openai-completions","providerId":"commandcode-goat","baseUrl":"https://api.commandcode.ai/provider/v1","apiKeyEnv":"CMD_API_KEY","discovery":{"type":"openai-models-list","apiByModelPrefix":{"claude":"anthropic-messages","anthropic/claude":"anthropic-messages"}},"compat":{"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"maxTokensField":"max_tokens","reasoningContentField":"reasoning_content"}},
  {"id":"litellm","aliases":["litellm-proxy"],"name":"LiteLLM Proxy","description":"OpenAI-compatible LiteLLM proxy endpoint (user-supplied base URL) with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"litellm","parameterized":true,"apiKeyEnv":"LITELLM_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"openai-compatible-proxy","aliases":["openai-proxy","compatible-proxy","custom-proxy"],"name":"OpenAI-Compatible Proxy","description":"Generic OpenAI-compatible gateway (OpenRouter, OpenCode Go, custom) with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"openai-compatible-proxy","parameterized":true,"apiKeyEnv":"OPENAI_COMPATIBLE_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"ionet","aliases":["io-net","io-intelligence"],"name":"IO Intelligence (io.net)","description":"OpenAI-compatible IO Intelligence endpoint by io.net with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"ionet","baseUrl":"https://api.intelligence.io.solutions/api/v1","apiKeyEnv":"IONET_API_KEY","discovery":{"type":"openai-models-list"},"compat":{"supportsStore":false,"supportsDeveloperRole":false,"supportsReasoningEffort":false,"supportsUsageInStreaming":false,"maxTokensField":"max_tokens","reasoningContentField":"reasoning_content","extraBody":{"tool_choice":"auto"}}},
  {"id":"runcrate","aliases":["runcrate-ai"],"name":"Runcrate","description":"OpenAI-compatible Runcrate inference endpoint with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"runcrate","baseUrl":"https://api.runcrate.ai/v1","apiKeyEnv":"RUNCRATE_API_KEY","discovery":{"type":"openai-models-list","outputModalities":["text"]},"compat":{"reasoningContentField":"reasoning_content"}},
  {"id":"cloudgpu","aliases":["cloudgpu-app"],"name":"CloudGPU","description":"OpenAI-compatible CloudGPU model API gateway with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"cloudgpu","baseUrl":"https://cloudgpu.app/v1","apiKeyEnv":"CLOUDGPU_API_KEY","discovery":{"type":"openai-models-list","outputModalities":["text"],"inputModalities":["text"]},"compat":{"supportsDeveloperRole":false,"reasoningContentField":"reasoning_content"}},
  {"id":"cheaper-inference","aliases":["cheaperinference"],"name":"Cheaper Inference","description":"OpenAI-compatible Cheaper Inference LLM gateway with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"cheaper-inference","baseUrl":"https://api.cheaperinference.com/v1","apiKeyEnv":"CHEAPER_INFERENCE_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"standardcompute","aliases":["standard-compute"],"name":"Standard Compute","description":"OpenAI-compatible Standard Compute gateway that routes each request to the cheapest capable model, with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"standardcompute","baseUrl":"https://api.stdcmpt.com/v1","apiKeyEnv":"STANDARDCOMPUTE_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"uberllm","aliases":["uberllm-dev"],"name":"UberLLM","description":"OpenAI-compatible UberLLM gateway with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"uberllm","baseUrl":"https://api.uberllm.dev/v1","apiKeyEnv":"UBERLLM_API_KEY","discovery":{"type":"openai-models-list","outputModalities":["text"]}},
  {"id":"requesty","aliases":["requesty-ai"],"name":"Requesty","description":"OpenAI-compatible Requesty LLM gateway routing to first-party providers","compatibility":"openai","api":"openai-completions","providerId":"requesty","baseUrl":"https://router.requesty.ai/v1","apiKeyEnv":"REQUESTY_API_KEY","models":["openai/gpt-5.4","openai/gpt-5.4-mini","anthropic/claude-sonnet-5-5","anthropic/claude-opus-5-5","google/gemini-3.6-flash"]},
  {"id":"llmtr","aliases":["llmtr-com"],"name":"LLMTR","description":"OpenAI-compatible LLMTR gateway with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"llmtr","baseUrl":"https://llmtr.com/v1","apiKeyEnv":"LLMTR_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"worldrouter","aliases":[],"name":"WorldRouter","description":"OpenAI-compatible WorldRouter gateway with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"worldrouter","baseUrl":"https://inference-api.worldrouter.ai/v1","apiKeyEnv":"WORLDROUTER_API_KEY","discovery":{"type":"openai-models-list"}},
  {"id":"teamorouter","aliases":["teamo-router"],"name":"TeamoRouter","description":"OpenAI-compatible TeamoRouter gateway for GLM, Kimi, DeepSeek, Qwen, Claude, GPT and Gemini, with live model discovery","compatibility":"openai","api":"openai-completions","providerId":"teamorouter","baseUrl":"https://api.teamorouter.com/v1","apiKeyEnv":"TEAMOROUTER_API_KEY","discovery":{"type":"openai-models-list"}}
]"#;

/// 파싱된 프로바이더 프리셋(원본 `ProviderPreset`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPreset {
    pub id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub name: String,
    pub description: String,
    pub compatibility: String,
    pub api: String,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub parameterized: bool,
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_api: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<Value>,
}

static PARSED_PRESETS: LazyLock<Vec<ProviderPreset>> =
    LazyLock::new(|| serde_json::from_str(PROVIDER_PRESETS_JSON).expect("내장 provider-presets.json은 유효해야 한다"));

/// 모든 내장 프로바이더 프리셋 목록.
pub fn provider_presets() -> &'static [ProviderPreset] {
    &PARSED_PRESETS
}

/// ID 또는 별칭(대소문자 무시)으로 프리셋을 찾는다.
pub fn find_provider_preset(id_or_alias: &str) -> Option<&'static ProviderPreset> {
    let needle = id_or_alias.trim().to_ascii_lowercase();
    provider_presets().iter().find(|p| {
        p.id.eq_ignore_ascii_case(&needle) || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(&needle))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_18_presets_including_new_dev_gateways() {
        let all = provider_presets();
        assert_eq!(all.len(), 18);
        for (query, expected_id, expected_env, expected_url) in [
            ("standard-compute", "standardcompute", "STANDARDCOMPUTE_API_KEY", "https://api.stdcmpt.com/v1"),
            ("uberllm-dev", "uberllm", "UBERLLM_API_KEY", "https://api.uberllm.dev/v1"),
            ("requesty-ai", "requesty", "REQUESTY_API_KEY", "https://router.requesty.ai/v1"),
            ("llmtr-com", "llmtr", "LLMTR_API_KEY", "https://llmtr.com/v1"),
            ("worldrouter", "worldrouter", "WORLDROUTER_API_KEY", "https://inference-api.worldrouter.ai/v1"),
            ("teamo-router", "teamorouter", "TEAMOROUTER_API_KEY", "https://api.teamorouter.com/v1"),
        ] {
            let p = find_provider_preset(query).unwrap_or_else(|| panic!("missing preset {query}"));
            assert_eq!(p.id, expected_id);
            assert_eq!(p.api_key_env, expected_env);
            assert_eq!(p.base_url.as_deref(), Some(expected_url));
        }
        let req = find_provider_preset("requesty").unwrap();
        assert_eq!(req.models.len(), 5);
    }
}
