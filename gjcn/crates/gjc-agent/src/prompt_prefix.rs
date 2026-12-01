//! 요청마다의 프롬프트 접두사 지문(원본 `prompt-prefix-telemetry.ts`, 이슈 #5946).
//!
//! 프로바이더의 프롬프트 캐시는 접두사 캐시다. 세션 중간에 `cacheRead`가 거의 없을 때, 앞 요청이 이미 보낸 바이트를
//! 클라이언트가 바꾼 것인지 프로바이더가 캐시를 버린 것인지를, 같은 에이전트의 앞 요청과 견주어 가린다. 글은 남기지 않는다.
//!
//! 원본과 다른 점: 해시는 원본처럼 xxHash64(씨앗 0)로 같은 틀(`모델|옵션|도구|시스템|메시지들`)에 걸지만, 원본은 JS 객체를
//! `JSON.stringify`한 바이트를 해시하고 이 재구현은 자기 메시지 모양의 JSON을 해시한다. 그래서 `hash` 값은 원본과 다르다.
//! `messages`·`reusedMessages`·`previousMessages`·`change`·`divergedRole`은 같은 규칙으로 정한다.

use gjc_core::{Context, Model, StreamOptions};
use serde_json::{Map, Value, json};

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

fn read64(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

fn read32(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 4];
    w.copy_from_slice(&b[at..at + 4]);
    u64::from(u32::from_le_bytes(w))
}

fn round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

fn merge(acc: u64, val: u64) -> u64 {
    (acc ^ round(0, val)).wrapping_mul(P1).wrapping_add(P4)
}

/// XXH64(씨앗 0). `Bun.hash.xxHash64(문자열)`과 같은 값이다(문자열은 UTF-8 바이트로 해시된다).
pub fn xxh64(data: &[u8]) -> u64 {
    let len = data.len();
    let mut i = 0;
    let mut h = if len >= 32 {
        let (mut v1, mut v2, mut v3, mut v4) = (P1.wrapping_add(P2), P2, 0u64, 0u64.wrapping_sub(P1));
        while i + 32 <= len {
            v1 = round(v1, read64(data, i));
            v2 = round(v2, read64(data, i + 8));
            v3 = round(v3, read64(data, i + 16));
            v4 = round(v4, read64(data, i + 24));
            i += 32;
        }
        let h = v1.rotate_left(1).wrapping_add(v2.rotate_left(7)).wrapping_add(v3.rotate_left(12)).wrapping_add(v4.rotate_left(18));
        merge(merge(merge(merge(h, v1), v2), v3), v4)
    } else {
        P5
    };
    h = h.wrapping_add(len as u64);
    while i + 8 <= len {
        h ^= round(0, read64(data, i));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        i += 8;
    }
    if i + 4 <= len {
        h ^= read32(data, i).wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        i += 4;
    }
    while i < len {
        h ^= u64::from(data[i]).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}

/// 직렬화한 JSON의 해시. 직렬화에 실패해도 지문이 턴을 막지 않게 "null"로 본다(원본 `?? "null"`).
fn hash_json(serialised: serde_json::Result<String>) -> u64 {
    xxh64(serialised.unwrap_or_else(|_| "null".into()).as_bytes())
}

struct Observation {
    model_key: String,
    options_hash: u64,
    system_hash: u64,
    tools_hash: u64,
    message_hashes: Vec<u64>,
    message_roles: Vec<&'static str>,
}

/// 에이전트 하나가 마지막으로 보낸 요청을 기억하고 다음 요청의 접두사가 그것과 어떻게 이어지는지 가른다.
/// 하위 에이전트와 곁가지 세션은 제 추적기를 갖는다(캐시 계보가 다르다).
#[derive(Default)]
pub struct PromptPrefixTracker {
    previous: Option<Observation>,
}

impl PromptPrefixTracker {
    /// 프로바이더가 볼 요청을 기록하고 앞 요청과 견주어 분류한다. 결과는 assistant 메시지의 `promptPrefix`다.
    pub fn observe(&mut self, model: &Model, context: &Context, options: &StreamOptions) -> Value {
        let current = Observation {
            model_key: format!("{}/{}", model.provider, model.id),
            // 원본 `[toolChoice, reasoning, serviceTier]`(등급은 설정값 그대로, 없으면 null).
            options_hash: hash_json(serde_json::to_string(&json!([options.tool_choice.map(|c| c.completions_value()), options.reasoning, options.service_tier]))),
            system_hash: hash_json(serde_json::to_string(&context.system_prompt)),
            tools_hash: hash_json(serde_json::to_string(
                &context.tool_list().iter().map(|t| json!({"name": t.name, "description": t.description, "parameters": t.parameters})).collect::<Vec<_>>(),
            )),
            message_hashes: context.messages.iter().map(|m| hash_json(serde_json::to_string(m))).collect(),
            message_roles: context.messages.iter().map(|m| m.role()).collect(),
        };
        let previous = self.previous.take();
        let mut reused = 0;
        if let Some(prev) = previous.as_ref().filter(|p| p.model_key == current.model_key) {
            let max = prev.message_hashes.len().min(current.message_hashes.len());
            while reused < max && prev.message_hashes[reused] == current.message_hashes[reused] {
                reused += 1;
            }
        }
        let change = match &previous {
            None => "initial",
            Some(p) if p.model_key != current.model_key => "model",
            Some(p) if p.tools_hash != current.tools_hash => "tools",
            Some(p) if p.system_hash != current.system_hash => "system",
            Some(p) if reused < p.message_hashes.len() => "messages",
            Some(p) if p.options_hash != current.options_hash => "options",
            Some(_) => "append",
        };
        let joined = current.message_hashes.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let hash = xxh64(format!("{}|{}|{}|{}|{}", current.model_key, current.options_hash, current.tools_hash, current.system_hash, joined).as_bytes());
        let mut out = Map::new();
        out.insert("hash".into(), json!(format!("{hash:016x}")));
        out.insert("messages".into(), json!(current.message_hashes.len()));
        out.insert("reusedMessages".into(), json!(reused));
        out.insert("previousMessages".into(), json!(previous.as_ref().map_or(0, |p| p.message_hashes.len())));
        out.insert("change".into(), json!(change));
        if change == "messages"
            && let Some(role) = previous.as_ref().and_then(|p| p.message_roles.get(reused))
        {
            out.insert("divergedRole".into(), json!(role));
        }
        self.previous = Some(current);
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::Message;

    #[test]
    fn xxh64는_알려진_값과_같다() {
        assert_eq!(xxh64(b""), 0xEF46_DB37_51D8_E999);
        assert_eq!(xxh64(b"abc"), 0x44BC_2CF5_AD77_0999);
        assert_eq!(xxh64(b"Nobody inspects the spammish repetition"), 0xFBCE_A83C_8A37_8BF1);
    }

    fn ctx(texts: &[&str]) -> Context {
        // 시각을 고정한다: `user_text`의 지금 시각이 호출 사이에 ms 경계를 넘으면 같은 글도 다른 메시지가 된다(부하 중 간헐 실패).
        let message = |t: &str| match Message::user_text(t) {
            Message::User(mut u) => {
                u.timestamp = 1;
                Message::User(u)
            }
            other => other,
        };
        Context { system_prompt: vec!["s".into()], messages: texts.iter().map(|t| message(t)).collect(), tools: None }
    }

    fn model(id: &str) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            api: gjc_core::Api::OpenAiCompletions,
            provider: "p".into(),
            base_url: "http://x".into(),
            reasoning: false,
            input: vec!["text".into()],
            cost: Default::default(),
            context_window: 1000,
            max_tokens: 100,
            headers: Default::default(),
            compat: Value::Null,
            thinking: None,
            wire_model_id: None,
            max_tokens_configured: false,
            apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
        }
    }

    #[test]
    fn 앞_요청과_견주어_바뀐_곳을_가른다() {
        let mut t = PromptPrefixTracker::default();
        let opts = StreamOptions::default();
        let first = t.observe(&model("m"), &ctx(&["a", "b"]), &opts);
        assert_eq!((first["change"].clone(), first["messages"].clone(), first["previousMessages"].clone()), (json!("initial"), json!(2), json!(0)));
        assert!(first["hash"].as_str().is_some_and(|h| h.len() == 16));
        let append = t.observe(&model("m"), &ctx(&["a", "b", "c"]), &opts);
        assert_eq!((append["change"].clone(), append["reusedMessages"].clone(), append["previousMessages"].clone()), (json!("append"), json!(2), json!(2)));
        let rewritten = t.observe(&model("m"), &ctx(&["a", "x"]), &opts);
        assert_eq!((rewritten["change"].clone(), rewritten["reusedMessages"].clone(), rewritten["divergedRole"].clone()), (json!("messages"), json!(1), json!("user")));
        let switched = t.observe(&model("m2"), &ctx(&["a", "x"]), &opts);
        assert_eq!((switched["change"].clone(), switched["reusedMessages"].clone()), (json!("model"), json!(0)));
        let mut reasoning = opts.clone();
        reasoning.reasoning = Some(gjc_core::Effort::High);
        assert_eq!(t.observe(&model("m2"), &ctx(&["a", "x"]), &reasoning)["change"], json!("options"));
        assert!(rewritten.get("divergedRole").is_some() && append.get("divergedRole").is_none());
    }
}
