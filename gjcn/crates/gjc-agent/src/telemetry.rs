//! 실행 단위 집계(원본 `packages/agent/src/run-collector.ts`의 `AgentRunCollector`).
//!
//! 원본은 `agentLoop` 호출마다 수집기 하나를 두고 chat(모델 호출 한 번)·tool(도구 호출 한 번) 기록을 쌓아
//! `agent_end` 이벤트의 `telemetry`(`AgentRunSummary`)와 `coverage`(`AgentRunCoverage`)로 낸다(`agent-loop.ts` `buildAgentEndEvent`).
//! 키 순서·정렬·합산은 `run-collector.ts`의 `#buildSummary`·`#buildCoverage`를 그대로 따른다.
//! 비용은 원본 코딩 에이전트가 `costEstimator`를 달지 않으므로 늘 `estimatedUsd: 0`·`unavailableReasons: []`다.

use serde_json::{Map, Number, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// 도구 호출의 끝 상태(원본 `ToolStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    Error,
    Skipped,
    Blocked,
    Aborted,
}
// 원본 `ToolStatus`에는 `timeout`도 있으나 에이전트 루프가 그 상태로 끝내는 곳이 없어 늘 0이다(`agent-loop.ts` `runTool`).

impl ToolStatus {
    /// `error.type`으로 쓰는 값(원본 `STATUS_ERROR_TYPE`). `Ok`는 없다.
    fn error_type(self) -> Option<&'static str> {
        match self {
            Self::Ok => None,
            Self::Error => Some("tool_error"),
            Self::Skipped => Some("tool_skipped"),
            Self::Blocked => Some("tool_blocked"),
            Self::Aborted => Some("tool_aborted"),
        }
    }
}

struct ChatRecord {
    stop_reason: Option<String>,
    latency_ms: f64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cache_write_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
    error_type: Option<String>,
}

struct ToolRecord {
    tool_name: String,
    status: ToolStatus,
    latency_ms: f64,
    error_type: Option<String>,
}

/// 모델 응답 한 번에서 집계에 쓰는 값.
pub struct ChatUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    pub reasoning_tokens: u64,
}

/// 호출 하나를 재는 시계. 시작 순간을 들고 있다가 끝낼 때 밀리초(소수 포함)를 낸다(원본 `performance.now()` 차).
#[derive(Clone, Copy)]
pub struct Stopwatch(Instant);

impl Stopwatch {
    pub fn start() -> Self {
        Self(Instant::now())
    }

    fn elapsed_ms(self) -> f64 {
        self.0.elapsed().as_secs_f64() * 1000.0
    }
}

#[derive(Default)]
pub struct RunCollector {
    chats: Vec<ChatRecord>,
    tools: Vec<ToolRecord>,
    available: BTreeSet<String>,
    invoked: BTreeSet<String>,
    models: BTreeSet<String>,
    providers: BTreeSet<String>,
    /// 모델 호출을 시작한 횟수(원본 `stepCounter.count`).
    steps: u64,
}

/// JS가 정수 값 숫자를 `50`으로 찍듯 소수부가 없으면 정수로 낸다.
fn number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9.0e15 {
        Value::Number(Number::from(value as i64))
    } else {
        Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

/// `by_status`는 ok·error·skipped·blocked·timeout·aborted 차례다.
fn counters(total: u64, by_status: [u64; 6], latency: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("total".into(), json!(total));
    for (key, v) in ["ok", "error", "skipped", "blocked", "timeout", "aborted"].into_iter().zip(by_status) {
        m.insert(key.into(), json!(v));
    }
    m.insert("totalLatencyMs".into(), number(latency));
    m
}

impl RunCollector {
    /// 모델 요청 하나를 시작한다(`startChatSpan`): 단계 수를 올리고 요청에 실린 도구 이름과 모델을 적는다.
    pub fn begin_chat(&mut self, model: &str, provider: &str, tools: impl IntoIterator<Item = String>) {
        self.steps += 1;
        self.available.extend(tools);
        self.models.insert(model.to_string());
        if !provider.is_empty() {
            self.providers.insert(provider.to_string());
        }
    }

    /// 모델 응답을 마쳤다(`finishChatSpan`).
    pub fn end_chat(&mut self, clock: Stopwatch, stop_reason: &str, usage: &ChatUsage) {
        let input_tokens = usage.input + usage.cache_read + usage.cache_write;
        self.chats.push(ChatRecord {
            stop_reason: Some(stop_reason.to_string()),
            latency_ms: clock.elapsed_ms(),
            input_tokens,
            output_tokens: usage.output,
            cached_input_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            reasoning_output_tokens: usage.reasoning_tokens,
            total_tokens: usage.total_tokens,
            error_type: matches!(stop_reason, "error" | "aborted").then(|| stop_reason.to_string()),
        });
    }

    /// 도구 호출을 시작한다(`beginTool`): 부른 도구로 센다.
    pub fn begin_tool(&mut self, name: &str) {
        self.invoked.insert(name.to_string());
    }

    /// 도구 호출을 마쳤다(`finishExecuteToolSpan`). `error_name`은 던져진 오류의 이름이다(없으면 상태별 값).
    pub fn end_tool(&mut self, clock: Stopwatch, name: &str, status: ToolStatus, error_name: Option<&str>) {
        let error_type = match status {
            ToolStatus::Ok => None,
            ToolStatus::Error => Some(error_name.unwrap_or("tool_error").to_string()),
            other => other.error_type().map(str::to_string),
        };
        self.tools.push(ToolRecord { tool_name: name.to_string(), status, latency_ms: clock.elapsed_ms(), error_type });
    }

    /// 실행 기록 없이 채운 호출(`recordOrphanTool`): 모델이 불렀으니 부른 도구로 센다. 지연은 0이고 오류 종류는 없다.
    pub fn orphan_tool(&mut self, name: &str, status: ToolStatus) {
        self.invoked.insert(name.to_string());
        self.tools.push(ToolRecord { tool_name: name.to_string(), status, latency_ms: 0.0, error_type: None });
    }

    /// `AgentRunSummary`(원본 `#buildSummary`, 키 순서 포함).
    pub fn summary(&self) -> Value {
        let mut by_stop: BTreeMap<&str, u64> = BTreeMap::new();
        let (mut chat_latency, mut input, mut output, mut cached, mut cache_write, mut reasoning, mut total) = (0.0, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
        let mut errors: BTreeMap<String, u64> = BTreeMap::new();
        for chat in &self.chats {
            chat_latency += chat.latency_ms;
            input += chat.input_tokens;
            output += chat.output_tokens;
            cached += chat.cached_input_tokens;
            cache_write += chat.cache_write_tokens;
            reasoning += chat.reasoning_output_tokens;
            total += chat.total_tokens;
            if let Some(reason) = &chat.stop_reason {
                *by_stop.entry(reason).or_default() += 1;
            }
            if let Some(kind) = &chat.error_type {
                *errors.entry(kind.clone()).or_default() += 1;
            }
        }
        let mut by_name: BTreeMap<&str, [u64; 7]> = BTreeMap::new();
        let mut by_name_latency: BTreeMap<&str, f64> = BTreeMap::new();
        let mut totals = [0u64; 7];
        let mut tool_latency = 0.0;
        // 칸 순서: total, ok, error, skipped, blocked, timeout, aborted.
        let slot = |status: ToolStatus| match status {
            ToolStatus::Ok => 1,
            ToolStatus::Error => 2,
            ToolStatus::Skipped => 3,
            ToolStatus::Blocked => 4,
            ToolStatus::Aborted => 6,
        };
        for tool in &self.tools {
            tool_latency += tool.latency_ms;
            totals[slot(tool.status)] += 1;
            let entry = by_name.entry(&tool.tool_name).or_default();
            entry[0] += 1;
            entry[slot(tool.status)] += 1;
            *by_name_latency.entry(&tool.tool_name).or_default() += tool.latency_ms;
            if let Some(kind) = &tool.error_type {
                *errors.entry(kind.clone()).or_default() += 1;
            }
        }
        let error_total: u64 = errors.values().sum();
        let mut tools = counters(self.tools.len() as u64, [totals[1], totals[2], totals[3], totals[4], totals[5], totals[6]], tool_latency);
        let mut names = Map::new();
        for (name, c) in &by_name {
            names.insert((*name).into(), Value::Object(counters(c[0], [c[1], c[2], c[3], c[4], c[5], c[6]], by_name_latency.get(name).copied().unwrap_or(0.0))));
        }
        tools.insert("byName".into(), Value::Object(names));
        let record = |map: BTreeMap<String, u64>| Value::Object(map.into_iter().map(|(k, v)| (k, json!(v))).collect());
        json!({
            "chats": {
                "total": self.chats.len(),
                "byStopReason": record(by_stop.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
                "totalLatencyMs": number(chat_latency),
            },
            "tools": Value::Object(tools),
            "usage": {
                "inputTokens": input,
                "outputTokens": output,
                "cachedInputTokens": cached,
                "cacheWriteTokens": cache_write,
                "reasoningOutputTokens": reasoning,
                "totalTokens": total,
            },
            "cost": {"estimatedUsd": 0, "unavailableReasons": []},
            "errors": {"total": error_total, "byType": record(errors)},
            "stepCount": self.steps,
        })
    }

    /// `AgentRunCoverage`(원본 `#buildCoverage`): 이름은 모두 오름차순·중복 없음.
    pub fn coverage(&self) -> Value {
        let unused: Vec<&String> = self.available.iter().filter(|name| !self.invoked.contains(*name)).collect();
        json!({
            "toolsAvailable": self.available,
            "toolsInvoked": self.invoked,
            "toolsUnused": unused,
            "modelsUsed": self.models,
            "providersUsed": self.providers,
        })
    }
}

/// 한 실행의 끝에 낸 집계. 호출한 쪽이 `agent_end`에 `telemetry`·`coverage`로 붙인다.
#[derive(Debug, Clone, PartialEq)]
pub struct RunTelemetry {
    pub telemetry: Value,
    pub coverage: Value,
}

/// Map a provider identifier to its OpenTelemetry `gen_ai.system` label
/// (upstream `packages/agent/src/telemetry.ts::mapProviderNameToOtel`, updated in #8197
/// to drop removed `google-antigravity` and `google-gemini-cli` providers).
pub fn map_provider_name_to_otel(provider: Option<&str>) -> Option<&str> {
    match provider {
        None => None,
        Some("") => Some(""),
        Some("amazon-bedrock") => Some("aws.bedrock"),
        Some("google") => Some("gcp.gemini"),
        Some("google-vertex") => Some("gcp.vertex_ai"),
        Some("mistral") => Some("mistral_ai"),
        Some("openai-codex") => Some("openai"),
        Some("xai") => Some("x_ai"),
        Some(other) => Some(other),
    }
}

/// 실행이 끝날 때 집계를 내려놓는 자리. 루프가 `agent_end`를 내보내기 전에 채우고, 그 이벤트를 받는 쪽이 비운다.
pub type RunTelemetrySlot = std::sync::Arc<std::sync::Mutex<Option<RunTelemetry>>>;
