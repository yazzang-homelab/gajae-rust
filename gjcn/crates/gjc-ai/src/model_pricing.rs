//! 원본 `model-pricing.ts`·`models.ts` `calculateCost`: 모델 정체(공급자·API·id)로 정하는 가격 구간.
//!
//! - Anthropic Haiku 5.5(직접 Messages·Bedrock): 입력 10만 토큰 초과 시 장문 가격(5배), 1시간 캐시 쓰기 별도 단가.
//! - OpenAI GPT 5.6·6·6.1(공급자 `openai`·`openai-codex`): 27.2만 토큰 초과 시 입력·캐시 2배, 출력 1.5배.
//! - OpenRouter: 발견 응답의 `pricing.overrides`에서 온 `longContextPricing`.
//!
//! 모델 관리자(`gjc_session::model_policy`)가 카탈로그 가격을 다시 쓸 때도 같은 표를 쓴다.

use gjc_core::{Model, ModelCost, Usage};

/// OpenAI 장문 구간 시작점(원본 `LONG_CONTEXT_THRESHOLD`).
pub const LONG_CONTEXT_THRESHOLD: f64 = 272_000.0;
/// Haiku 5.5 장문 구간 시작점.
pub const HAIKU_5_5_LONG_CONTEXT_THRESHOLD: f64 = 100_000.0;
/// 직접 Messages API Haiku 5.5의 장문 가격(입력·출력·캐시 읽기·캐시 쓰기, $/1M).
pub const HAIKU_5_5_LONG_CONTEXT_COST: [f64; 4] = [0.5, 2.5, 0.05, 0.625];
const HAIKU_5_5_CACHE_WRITE_1H_STANDARD: f64 = 0.2;
const HAIKU_5_5_CACHE_WRITE_1H_LONG: f64 = 1.0;
/// Bedrock Haiku 5.5 장문 배수.
pub const BEDROCK_HAIKU_5_5_LONG_CONTEXT_MULTIPLIER: f64 = 5.0;
/// Sonnet 5.5 캐시 읽기 배수(기본 입력 단가의 0.05배).
pub const SONNET_5_5_CACHE_READ_MULTIPLIER: f64 = 0.05;

/// OpenAI GPT 5.6/6 계열 가격표: (표준, 장문) 각각 [입력, 출력, 캐시 읽기, 캐시 쓰기].
pub fn openai_tiered_pricing(id: &str) -> Option<([f64; 4], [f64; 4])> {
    let sol = ([5.0, 30.0, 0.5, 6.25], [10.0, 45.0, 1.0, 12.5]);
    Some(match id {
        "gpt-6-astra" => ([10.0, 50.0, 1.0, 12.5], [20.0, 75.0, 2.0, 25.0]),
        "gpt-6-sol" => ([2.0, 10.0, 0.2, 2.5], [4.0, 15.0, 0.4, 5.0]),
        "gpt-6.1-sol" => ([2.0, 10.0, 0.1, 2.5], [4.0, 15.0, 0.2, 5.0]),
        "gpt-6.1-terra" => ([1.0, 5.0, 0.05, 1.25], [2.0, 7.5, 0.1, 2.5]),
        "gpt-6.2-astra" => ([8.0, 40.0, 0.4, 10.0], [16.0, 60.0, 0.8, 20.0]),
        "gpt-6.2-sol" => ([2.0, 10.0, 0.1, 2.5], [4.0, 15.0, 0.2, 5.0]),
        "gpt-6-luna" => ([0.1, 0.5, 0.01, 0.125], [0.2, 0.75, 0.02, 0.25]),
        "gpt-5.6" | "gpt-5.6-sol" => sol,
        "gpt-5.6-terra" => ([2.0, 12.0, 0.2, 2.5], [4.0, 18.0, 0.4, 5.0]),
        "gpt-5.6-luna" => ([0.2, 1.2, 0.02, 0.25], [0.4, 1.8, 0.04, 0.5]),
        _ => return None,
    })
}

/// 원본 `Math.round(x * 1e9) / 1e9`(양수만 다루므로 반올림 방향이 같다).
pub fn round9(x: f64) -> f64 {
    (x * 1e9).round() / 1e9
}

/// `^(?:(?:au|eu|global|jp|us)<sep>)?anthropic<sep>claude-<name>$`. 원본 Haiku 정규식은 점을 이스케이프하지 않아
/// 구분자 자리에 아무 글자나 맞고(`strict_dot=false`), Sonnet 정규식은 점만 맞는다.
fn bedrock_profile_matches(id: &str, name: &str, strict_dot: bool) -> bool {
    let sep_ok = |c: char| !strict_dot || c == '.';
    let tail = |rest: &str| {
        let mut ch = rest.strip_prefix("anthropic").map(str::chars);
        match ch.as_mut().and_then(Iterator::next) {
            Some(c) if sep_ok(c) && c != '\n' => ch.map(|c| c.as_str()) == Some(name),
            _ => false,
        }
    };
    if tail(id) {
        return true;
    }
    ["au", "eu", "global", "jp", "us"].iter().any(|p| {
        let Some(rest) = id.strip_prefix(p) else { return false };
        let mut ch = rest.chars();
        matches!(ch.next(), Some(c) if sep_ok(c) && c != '\n') && tail(ch.as_str())
    })
}

pub fn is_bedrock_haiku_5_5(id: &str) -> bool {
    bedrock_profile_matches(id, "claude-haiku-5-5", false)
}

pub fn is_bedrock_sonnet_5_5(id: &str) -> bool {
    bedrock_profile_matches(id, "claude-sonnet-5-5", true)
}

fn is_direct_haiku_5_5(provider: &str, api: &str, id: &str) -> bool {
    provider == "anthropic" && api == "anthropic-messages" && id == "claude-haiku-5-5"
}

fn is_bedrock_haiku(provider: &str, api: &str, id: &str) -> bool {
    provider == "amazon-bedrock" && api == "bedrock-converse-stream" && is_bedrock_haiku_5_5(id)
}

fn cost_of(c: [f64; 4]) -> ModelCost {
    ModelCost { input: c[0], output: c[1], cache_read: c[2], cache_write: c[3] }
}

/// 원본 `getAnthropicLongContextPricing`: (임계값, 장문 가격). `base`는 모델의 기본 가격(Bedrock 배수 기준).
pub fn anthropic_long_context_pricing(provider: &str, api: &str, id: &str, base: &ModelCost) -> Option<(f64, ModelCost)> {
    if is_direct_haiku_5_5(provider, api, id) {
        return Some((HAIKU_5_5_LONG_CONTEXT_THRESHOLD, cost_of(HAIKU_5_5_LONG_CONTEXT_COST)));
    }
    if is_bedrock_haiku(provider, api, id) {
        let s = |r: f64| round9(r * BEDROCK_HAIKU_5_5_LONG_CONTEXT_MULTIPLIER);
        let cost = ModelCost { input: s(base.input), output: s(base.output), cache_read: s(base.cache_read), cache_write: s(base.cache_write) };
        return Some((HAIKU_5_5_LONG_CONTEXT_THRESHOLD, cost));
    }
    None
}

/// 원본 `getAnthropicModelCost`.
fn anthropic_model_cost(model: &Model, input_tokens: f64) -> Option<ModelCost> {
    let (threshold, cost) = anthropic_long_context_pricing(&model.provider, model.api.as_str(), &model.id, &model.cost)?;
    (input_tokens > threshold).then_some(cost)
}

/// 원본 `getOpenAIModelCost`: 표에 있는 모델은 모델에 적힌 가격 대신 표의 구간 가격을 쓴다.
fn openai_model_cost(model: &Model, input_tokens: f64) -> Option<ModelCost> {
    if model.provider != "openai" && model.provider != "openai-codex" {
        return None;
    }
    let (std, long) = openai_tiered_pricing(&model.id)?;
    Some(cost_of(if input_tokens > LONG_CONTEXT_THRESHOLD { long } else { std }))
}

/// 원본 `getDiscoveredLongContextCost`: OpenRouter 발견 모델만.
fn discovered_long_context_cost(model: &Model, input_tokens: f64) -> Option<ModelCost> {
    if model.provider != "openrouter" {
        return None;
    }
    let p = model.long_context_pricing.as_ref()?;
    (input_tokens > p.threshold).then_some(p.cost)
}

/// 원본 `ANTHROPIC_FABLE_ID`: 직접 Messages API의 Claude Fable 5.x는 1시간 캐시 쓰기를 기본 입력 단가의 2배로 계산한다.
fn is_direct_fable_5(provider: &str, api: &str, id: &str) -> bool {
    if provider != "anthropic" || api != "anthropic-messages" {
        return false;
    }
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^claude-fable-5(?:-\d)?(?:-\d{8})?$").expect("정규식"));
    RE.is_match(id)
}

/// 원본 `getAnthropicCacheWriteOneHourRate`: 1시간 캐시 쓰기 단가($/1M). 단가가 하나뿐인 모델은 `None`.
pub fn anthropic_cache_write_one_hour_rate(model: &Model, input_tokens: f64) -> Option<f64> {
    let above = input_tokens > HAIKU_5_5_LONG_CONTEXT_THRESHOLD;
    let api = model.api.as_str();
    if is_direct_haiku_5_5(&model.provider, api, &model.id) {
        return Some(if above { HAIKU_5_5_CACHE_WRITE_1H_LONG } else { HAIKU_5_5_CACHE_WRITE_1H_STANDARD });
    }
    if is_direct_fable_5(&model.provider, api, &model.id) {
        return Some(round9(2.0 * model.cost.input));
    }
    if is_bedrock_haiku(&model.provider, api, &model.id) {
        let m = if above { BEDROCK_HAIKU_5_5_LONG_CONTEXT_MULTIPLIER } else { 1.0 };
        return Some(round9(2.0 * model.cost.input * m));
    }
    None
}

/// 원본 `calculateCost`: `cost.X = (pricing.X / 1_000_000) * usage.X`, 1시간 캐시 쓰기는 별도 단가.
pub fn calculate_cost(model: &Model, usage: &mut Usage) {
    let input_tokens = (usage.input + usage.cache_read + usage.cache_write) as f64;
    let pricing = anthropic_model_cost(model, input_tokens)
        .or_else(|| openai_model_cost(model, input_tokens))
        .or_else(|| discovered_long_context_cost(model, input_tokens))
        .unwrap_or(model.cost);
    usage.cost.input = pricing.input / 1_000_000.0 * usage.input as f64;
    usage.cost.output = pricing.output / 1_000_000.0 * usage.output as f64;
    usage.cost.cache_read = pricing.cache_read / 1_000_000.0 * usage.cache_read as f64;
    let one_hour_rate = anthropic_cache_write_one_hour_rate(model, input_tokens);
    let one_hour_tokens = match one_hour_rate {
        Some(_) => usage.cttl.and_then(|t| t.ephemeral_1h).unwrap_or(0).min(usage.cache_write),
        None => 0,
    };
    usage.cost.cache_write = pricing.cache_write / 1_000_000.0 * (usage.cache_write - one_hour_tokens) as f64
        + one_hour_rate.unwrap_or(0.0) / 1_000_000.0 * one_hour_tokens as f64;
    usage.cost.total = usage.cost.input + usage.cost.output + usage.cost.cache_read + usage.cost.cache_write;
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::{Api, CacheTtl, LongContextPricing};

    fn model(provider: &str, api: Api, id: &str, cost: [f64; 4]) -> Model {
        let mut m = crate::testutil::model(api, provider, id);
        m.cost = cost_of(cost);
        m
    }

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
        Usage { input, output, cache_read, cache_write, ..Default::default() }
    }

    #[test]
    fn 기본_가격표() {
        let m = model("p", Api::OpenAiCompletions, "m", [3.0, 15.0, 0.3, 3.75]);
        let mut u = usage(1000, 200, 300, 100);
        calculate_cost(&m, &mut u);
        assert!((u.cost.input - 0.003).abs() < 1e-12);
        assert!((u.cost.output - 0.003).abs() < 1e-12);
        assert!((u.cost.cache_read - 0.00009).abs() < 1e-12);
        assert!((u.cost.cache_write - 0.000375).abs() < 1e-12);
    }

    #[test]
    fn 하이쿠_장문과_1시간_캐시_쓰기() {
        let m = model("anthropic", Api::AnthropicMessages, "claude-haiku-5-5", [0.1, 0.5, 0.01, 0.125]);
        // 입력 합계 10만 이하: 기본 가격, 1시간 쓰기 0.2.
        let mut u = usage(50_000, 100, 0, 1000);
        u.cttl = Some(CacheTtl { ephemeral_5m: Some(400), ephemeral_1h: Some(600) });
        calculate_cost(&m, &mut u);
        assert!((u.cost.input - 0.005).abs() < 1e-12);
        assert!((u.cost.cache_write - (0.125 * 400.0 + 0.2 * 600.0) / 1e6).abs() < 1e-15);
        // 10만 초과: 장문 가격, 1시간 쓰기 1.
        let mut u = usage(150_000, 100, 0, 1000);
        u.cttl = Some(CacheTtl { ephemeral_5m: None, ephemeral_1h: Some(5000) });
        calculate_cost(&m, &mut u);
        assert!((u.cost.input - 0.075).abs() < 1e-12);
        assert!((u.cost.cache_write - 1.0 * 1000.0 / 1e6).abs() < 1e-15, "1시간 토큰은 cacheWrite로 묶는다");
    }

    #[test]
    fn 베드록_하이쿠는_자기_단가의_5배() {
        let m = model("amazon-bedrock", Api::BedrockConverseStream, "us.anthropic.claude-haiku-5-5", [0.11, 0.55, 0.011, 0.1375]);
        let mut u = usage(200_000, 0, 0, 0);
        calculate_cost(&m, &mut u);
        assert!((u.cost.input - 0.11).abs() < 1e-12);
        assert_eq!(anthropic_cache_write_one_hour_rate(&m, 0.0), Some(0.22));
        assert!(is_bedrock_haiku_5_5("anthropicXclaude-haiku-5-5"), "원본 정규식은 점을 이스케이프하지 않는다");
        assert!(!is_bedrock_sonnet_5_5("anthropicXclaude-sonnet-5-5"));
        assert!(is_bedrock_sonnet_5_5("global.anthropic.claude-sonnet-5-5"));
        assert!(!is_bedrock_haiku_5_5("xx.anthropic.claude-haiku-5-5"));
    }

    #[test]
    fn 오픈ai_구간_가격은_모델_가격을_무시한다() {
        let m = model("openai", Api::OpenAiResponses, "gpt-6-sol", [99.0, 99.0, 99.0, 99.0]);
        let mut u = usage(272_000, 1_000_000, 0, 0);
        calculate_cost(&m, &mut u);
        assert!((u.cost.output - 10.0).abs() < 1e-9);
        let mut u = usage(272_001, 1_000_000, 0, 0);
        calculate_cost(&m, &mut u);
        assert!((u.cost.output - 15.0).abs() < 1e-9);
        let other = model("mock", Api::OpenAiResponses, "gpt-6-sol", [1.0, 1.0, 1.0, 1.0]);
        let mut u = usage(0, 1_000_000, 0, 0);
        calculate_cost(&other, &mut u);
        assert!((u.cost.output - 1.0).abs() < 1e-9);
    }

    #[test]
    fn 오픈라우터_발견_장문_가격() {
        let mut m = model("openrouter", Api::OpenAiCompletions, "x/y", [1.0, 2.0, 0.1, 0.0]);
        m.long_context_pricing = Some(LongContextPricing { threshold: 200_000.0, cost: cost_of([2.0, 4.0, 0.2, 0.0]) });
        let mut u = usage(200_001, 1_000_000, 0, 0);
        calculate_cost(&m, &mut u);
        assert!((u.cost.output - 4.0).abs() < 1e-9);
        m.provider = "other".into();
        let mut u = usage(200_001, 1_000_000, 0, 0);
        calculate_cost(&m, &mut u);
        assert!((u.cost.output - 2.0).abs() < 1e-9);
    }

    #[test]
    fn fable_5_2_one_hour_cache_and_gpt_6_2_pricing() {
        let fable = model("anthropic", Api::AnthropicMessages, "claude-fable-5-2", [8.0, 40.0, 0.8, 10.0]);
        assert_eq!(anthropic_cache_write_one_hour_rate(&fable, 10_000.0), Some(16.0));
        let fable5 = model("anthropic", Api::AnthropicMessages, "claude-fable-5", [10.0, 50.0, 1.0, 12.5]);
        assert_eq!(anthropic_cache_write_one_hour_rate(&fable5, 0.0), Some(20.0));
        let bedrock_fable = model("amazon-bedrock", Api::BedrockConverseStream, "us.anthropic.claude-fable-5-2", [8.0, 40.0, 0.8, 10.0]);
        assert_eq!(anthropic_cache_write_one_hour_rate(&bedrock_fable, 0.0), None);

        let astra = model("openai", Api::OpenAiResponses, "gpt-6.2-astra", [0.0; 4]);
        let mut u = usage(272_000, 1_000_000, 0, 0);
        calculate_cost(&astra, &mut u);
        assert!((u.cost.output - 40.0).abs() < 1e-9);
        let mut u_long = usage(272_001, 1_000_000, 0, 0);
        calculate_cost(&astra, &mut u_long);
        assert!((u_long.cost.output - 60.0).abs() < 1e-9);

        let sol = model("openai-codex", Api::OpenAiCodexResponses, "gpt-6.2-sol", [0.0; 4]);
        let mut u_sol = usage(300_000, 1_000_000, 0, 0);
        calculate_cost(&sol, &mut u_sol);
        assert!((u_sol.cost.output - 15.0).abs() < 1e-9);
    }
}
