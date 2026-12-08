//! 세션 하나를 들고 프롬프트를 차례로 돌리는 실행기. print 모드와 호스트 모드가 같이 쓴다.
//!
//! 하는 일: 모델·세션 고르기([`Selection`]), 도구와 시스템 프롬프트 조립, 프롬프트 앞의 압축 검사, 휘발 컨텍스트 싣기,
//! 에이전트 루프 돌리기, 메시지 기록, 턴 사이·실행 끝의 유지보수. 이벤트는 [`Port`]로 내보낸다.

use crate::{
    args::Args,
    startup_profile,
    subagent::{self, child::ChildSpec},
    goal::{Effect, GoalHandle, GoalTool, settled_assistant},
    plan::{PlanEffect, PlanHandle},
    maintain::{self, FollowUp, Maintainer, UsageCheck, Work},
    print::{INTENT_FIELD, Saved, TOOL_LABELS, TOOL_ORDER, VOLATILE_TREE_TTL, gpu_cache_path, last_assistant, open_session, select_model_detailed},
    toolset::{DiscoveryMode, MoveGate, MoveRequest, PromptBase, ToolSet, restored_mcp_selection, restored_selection},
    workflow_intent,
};
use gjc_agent::{LiveConfig, LoopConfig, Maintenance, QueueFn, agent_loop};
use gjc_core::{AgentEvent, AgentTool, AssistantContent, AssistantMessage, Cancel, CustomMeta, DeveloperMessage, Effort, Message, Model, SessionScope, StopReason, StreamOptions, UserContent, UserContentBlock, UserMessage, now_ms};
use gjc_tools::skill::{SKILL_PROMPT_MESSAGE_TYPE, SkillEnv, SkillPolicy, SkillPromptMessage, SkillPromptQueue};
use gjc_session::{ModelRegistry, Paths, SessionManager, Settings, compaction::CompactionSettings, workspace_tree::WorkspaceTree};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

/// 실행기가 이벤트를 내보내는 곳.
pub trait Port {
    /// 실행 하나가 시작된다. `injected`는 이 실행에 새로 싣는 컨텍스트 메시지(이벤트 모양)를 싣는 차례대로 담는다: 목표가 바뀌었으면
    /// `goal-mode-context`, 그다음 휘발 컨텍스트. 새로 싣는 것이 없으면 비어 있다.
    fn begin_run(&mut self, injected: Vec<serde_json::Value>);
    /// 에이전트 루프와 턴 사이 유지보수의 이벤트.
    fn emit(&mut self, event: &AgentEvent);
    /// 실행 밖(프롬프트 앞, 실행 끝)에서 세션이 내는 이벤트.
    fn emit_unscoped(&mut self, event: &AgentEvent);
    /// 곧 나갈 `agent_end`에 붙는 실행 집계(원본 `agent_end`의 `telemetry`·`coverage`). 쓰지 않는 쪽은 버린다.
    fn run_summary(&mut self, _summary: gjc_agent::RunTelemetry) {}
    /// 실행 도중 컨텍스트 사용률이 바뀌었다(`Runtime::context_usage`의 `percent`). 원본 상태줄은 이벤트마다 `getContextUsage()`를 다시 읽는다.
    fn context_percent(&mut self, _percent: Option<f64>) {}
    /// 자동 인계로 새 세션에 갈아탔다(원본 `auto_compaction_end` handoff 처리기의 대화 다시 그리기). `items`는 새 세션의 표시 항목이다.
    /// 화면이 없는 쪽은 버린다.
    fn session_replaced(&mut self, _items: &[gjc_session::DisplayItem]) {}
    /// 압축이 끝나 대화 화면을 지금 세션으로 다시 지어야 하는가(원본 `auto_compaction_end` 처리기의 `rebuildChatFromMessages`).
    /// 유지보수를 부른 자리가 이 값을 보고 [`Port::sync_transcript`]에 표시 항목을 넘긴다.
    fn wants_transcript(&self) -> bool {
        false
    }
    fn sync_transcript(&mut self, _items: &[gjc_session::DisplayItem]) {}
}

/// 호출 전 훅 둘을 잇는다. 원본은 TTSR(루프 `beforeToolCall`)이 먼저고, 확장 `tool_call`은 도구 실행 안(`ExtensionToolWrapper`)이라 뒤다.
fn chain_before_hooks(first: Option<gjc_agent::BeforeToolCallHook>, second: Option<gjc_agent::BeforeToolCallHook>) -> Option<gjc_agent::BeforeToolCallHook> {
    match (first, second) {
        (Some(first), Some(second)) => Some(Arc::new(move |ctx: gjc_agent::BeforeToolCallContext| {
            let (first, second) = (first.clone(), second.clone());
            Box::pin(async move {
                match first(ctx.clone()).await {
                    Some(result) if result.block => Some(result),
                    _ if ctx.cancel.is_cancelled() => None,
                    _ => second(ctx).await,
                }
            }) as futures::future::BoxFuture<'static, Option<gjc_agent::BeforeToolCallResult>>
        })),
        (first, second) => first.or(second),
    }
}

/// 결과 후 훅 둘을 잇는다: 앞 훅의 덮어쓰기를 결과에 합쳐 뒤 훅에 넘긴다(원본: 확장 래퍼의 `tool_result` 다음에 루프의 `afterToolCall`).
fn chain_after_hooks(first: Option<gjc_agent::AfterToolCallHook>, second: Option<gjc_agent::AfterToolCallHook>) -> Option<gjc_agent::AfterToolCallHook> {
    match (first, second) {
        (Some(first), Some(second)) => Some(Arc::new(move |ctx: gjc_agent::AfterToolCallContext| {
            let (first, second) = (first.clone(), second.clone());
            Box::pin(async move {
                let gjc_agent::AfterToolCallContext { assistant_message, tool_call, args, mut result, executed, thrown, cancel, .. } = ctx;
                let changed = first(gjc_agent::AfterToolCallContext {
                    assistant_message: assistant_message.clone(),
                    tool_call: tool_call.clone(),
                    args: args.clone(),
                    result: result.clone(),
                    is_error: result.is_error,
                    executed,
                    thrown,
                    cancel: cancel.clone(),
                })
                .await;
                if let Some(after) = &changed {
                    if let Some(content) = &after.content {
                        result.content = content.clone();
                    }
                    if let Some(details) = &after.details {
                        result.details = (!details.is_null()).then(|| details.clone());
                    }
                    if let Some(is_error) = after.is_error {
                        result.is_error = is_error;
                    }
                }
                let is_error = result.is_error;
                let snapshot = result.clone();
                let later = second(gjc_agent::AfterToolCallContext { assistant_message, tool_call, args, result, is_error, executed, thrown, cancel }).await;
                match (changed, later) {
                    (None, later) => later,
                    (Some(_), None) => Some(gjc_agent::AfterToolCallResult { content: Some(snapshot.content), details: Some(snapshot.details.unwrap_or(serde_json::Value::Null)), is_error: Some(snapshot.is_error) }),
                    (Some(_), Some(later)) => Some(gjc_agent::AfterToolCallResult {
                        content: Some(later.content.unwrap_or(snapshot.content)),
                        details: Some(later.details.or(snapshot.details).unwrap_or(serde_json::Value::Null)),
                        is_error: Some(later.is_error.unwrap_or(snapshot.is_error)),
                    }),
                }
            }) as futures::future::BoxFuture<'static, Option<gjc_agent::AfterToolCallResult>>
        })),
        (first, second) => first.or(second),
    }
}

/// 포트가 바라면(압축 끝) 세션의 표시 항목을 넘겨 대화 화면을 다시 짓게 한다. 항목은 바랄 때만 만든다.
fn sync_port_transcript(port: &mut dyn Port, session: Option<&SessionManager>) {
    if port.wants_transcript()
        && let Some(s) = session
    {
        port.sync_transcript(&s.display_items());
    }
}

/// 컨텍스트 사용량(원본 `getContextUsage`): 압축 경계 뒤의 마지막 정상 응답이 보고한 사용량(닻) + 그 뒤 메시지의 어림,
/// 닻이 없으면 고정 몫 + 모든 메시지의 어림. 압축한 뒤 닻이 없으면 토큰을 모른다. 메시지를 하나씩 더할 수 있어
/// 실행 도중(`message_end`마다)에도 이력 전체를 다시 훑지 않고 센다.
struct UsageMeter {
    boundary: u64,
    anchored: bool,
    /// 닻이 있으면 닻 + 뒤 메시지 어림, 없으면 메시지 어림의 합(고정 몫은 `usage`가 더한다).
    tokens: u64,
}

impl UsageMeter {
    fn anchor_of(message: &Message, boundary: u64) -> Option<u64> {
        use gjc_session::compaction as c;
        match message {
            Message::Assistant(a)
                if !matches!(a.stop_reason, StopReason::Aborted | StopReason::Error) && c::context_tokens(&a.usage) > 0 && (boundary == 0 || a.timestamp > boundary) =>
            {
                Some(c::context_tokens(&a.usage))
            }
            _ => None,
        }
    }

    fn from_history(history: &[Message], boundary: u64) -> Self {
        use gjc_session::compaction as c;
        match history.iter().enumerate().rev().find_map(|(i, m)| Self::anchor_of(m, boundary).map(|used| (i, used))) {
            Some((index, used)) => Self { boundary, anchored: true, tokens: used + history[index + 1..].iter().map(c::estimate_llm_message_tokens).sum::<u64>() },
            None => Self { boundary, anchored: false, tokens: history.iter().map(c::estimate_llm_message_tokens).sum() },
        }
    }

    fn push(&mut self, message: &Message) {
        match Self::anchor_of(message, self.boundary) {
            Some(used) => {
                self.anchored = true;
                self.tokens = used;
            }
            None => self.tokens += gjc_session::compaction::estimate_llm_message_tokens(message),
        }
    }

    fn usage(&self, cfg: &LoopConfig) -> Option<serde_json::Value> {
        let window = cfg.model.context_window;
        if window == 0 {
            return None;
        }
        if self.boundary > 0 && !self.anchored {
            return Some(json!({"tokens": null, "contextWindow": window, "percent": null, "source": "unknown"}));
        }
        let (tokens, source) = if self.anchored {
            (self.tokens, "provider_anchor")
        } else {
            // 원본 `computeNonMessageBreakdown`은 `agent.state.tools`(원래 스키마)를 센다. `_i` 의도 필드는 요청을 만들 때 루프가 끼우므로
            // 어림에는 들어가지 않는다(여기 도구는 이미 끼운 꼴이라 뺀다).
            // 도구·시스템 프롬프트는 요청과 같은 실시간 값을 센다(프로필을 켜 `task`가 활성으로 올라온 뒤 등: 원본 `syncEagerDelegation`).
            let live = cfg.live.as_ref().map(|l| l.snapshot()).unwrap_or_default();
            let tools = live.tools.as_ref().unwrap_or(&cfg.tools);
            let system_prompt = live.system_prompt.as_ref().unwrap_or(&cfg.system_prompt);
            let specs: Vec<gjc_core::ToolSpec> = tools
                .iter()
                .map(|t| {
                    let mut spec = gjc_core::ToolSpec::from_tool(t.as_ref());
                    if let Some(props) = spec.parameters.get_mut("properties").and_then(serde_json::Value::as_object_mut) {
                        props.remove(INTENT_FIELD);
                    }
                    if let Some(req) = spec.parameters.get_mut("required").and_then(serde_json::Value::as_array_mut) {
                        req.retain(|v| v.as_str() != Some(INTENT_FIELD));
                    }
                    spec
                })
                .collect();
            (gjc_session::compaction::non_message_tokens(system_prompt, &specs) + self.tokens, "heuristic")
        };
        Some(json!({"tokens": tokens, "contextWindow": window, "percent": (tokens as f64 / window as f64) * 100.0, "source": source}))
    }

    fn percent(&self, cfg: &LoopConfig) -> Option<f64> {
        self.usage(cfg).and_then(|u| u.get("percent").and_then(serde_json::Value::as_f64))
    }
}

/// 실행을 시작하기 전에 정해지는 것: 설정, 세션, 모델, thinking 수준, API 키.
pub struct Selection {
    pub(crate) settings: Settings,
    pub(crate) session: Option<SessionManager>,
    /// 이어받은 세션인가(엔트리가 이미 있다).
    resumed: bool,
    model: Model,
    effort: Option<Effort>,
    api_key: Option<String>,
    /// 시작 때 켠 모델 프로필(`startup_profile`): 설정의 `modelProfile.default`, 이어서 `--mpreset`. 시작 엔트리는 하나씩 적히고 에이전트 역할 사슬은 마지막 것을 따른다.
    profiles: Vec<(crate::host_profiles::Ready, Option<Effort>)>,
    /// `--mpreset`이 모델을 바꾸기 전 처음 고른 모델(`provider/id`). 새 세션의 첫 `model_change`는 이것이다(원본은 프로필 활성화 전에 세션을 열어 기록한다).
    start_ref: Option<String>,
    /// 시작 사고 단계 선택(`print::startup_thinking`): 첫 `thinking_level_change`와 `--model` 체인의 단계가 이것을 따른다.
    start_thinking: Option<Option<Effort>>,
    /// 쓸 수 있는 첫 모델을 자동 선택했을 때 세션이 모델에 맞추지 않은 채 시작하는 thinking 수준(`print::select_model_detailed`). 아니면 `None`.
    session_level: Option<Option<Effort>>,
    /// 압축 요약의 후보 사슬·자격 해석에 쓰는 레지스트리. 하위 에이전트 선택에는 없다.
    pub(crate) registry: Option<Arc<ModelRegistry>>,
    /// 대화형 시작에서 모델을 고르지 못했을 때의 안내(원본 `modelFallbackMessage`). 이때 `model`은 [`unselected_model`]이고,
    /// 화면은 이 안내를 경고로 보이고 모델 선택기를 연다(원본 `openModelSelectorWithFallback`).
    pub(crate) no_model: Option<String>,
    /// 사라진 세션 모델을 기본 프리셋으로 되살렸다(`print::durable_recovery`). 그 프리셋(`profiles`의 첫 항목)은 활성화 엔트리를 적지 않는다.
    pub(crate) recovered: bool,
    /// 세션을 갈아탈 때 앞 실행기에서 이어받는 확장 런타임(원본 러너는 세션 교체에 살아남는다). 없으면 새로 발견해 싣는다.
    pub(crate) extensions: Option<Arc<crate::extension::Extensions>>,
}

/// 모델이 없는 대화형 세션의 자리 모델(원본 `session.model === undefined`). id가 비어 있어 상태줄은 `no-model`로 그리고,
/// 프롬프트는 보내기 전에 [`Runtime::has_model`]로 막는다.
pub(crate) fn unselected_model() -> Model {
    Model {
        id: String::new(),
        name: String::new(),
        api: gjc_core::Api::OpenAiCompletions,
        provider: String::new(),
        base_url: String::new(),
        reasoning: false,
        input: Vec::new(),
        cost: Default::default(),
        context_window: 0,
        max_tokens: 0,
        max_tokens_configured: false,
        headers: Default::default(),
        compat: serde_json::Value::Null,
        thinking: None,
        wire_model_id: None,
        apply_patch_tool_type: None,
        is_oauth: false,
        long_context_pricing: None,
        cache_retention: None,
        stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
    }
}

/// 환영 화면의 모델·공급자 칸(원본 `session.model?.name ?? "Unknown"`, `session.model?.provider ?? "Unknown"`).
pub(crate) fn welcome_model_labels(model: &Model) -> (&str, &str) {
    if model.id.is_empty() { ("Unknown", "Unknown") } else { (&model.name, &model.provider) }
}

/// 원본 `print`·RPC가 모델 없이 끝날 때 안내 뒤에 붙이는 줄(`main.ts` 2830). 대화형은 이 줄 없이 앞의 안내만 경고로 보인다.
pub(crate) const MANUAL_CONFIG_SUFFIX: &str = "\n\nAdvanced manual config remains available at ";

impl Selection {
    /// 하위 에이전트의 선택: 부모와 같은 설정·모델·키에 새 세션(원본 `task/executor.ts`가 `createAgentSession`에 넘기는 값).
    pub fn for_child(settings: Settings, session: SessionManager, model: Model, effort: Option<Effort>, api_key: Option<String>) -> Selection {
        Selection { settings, session: Some(session), resumed: false, model, effort, api_key, profiles: Vec::new(), start_ref: None, start_thinking: None, session_level: None, registry: None, no_model: None, recovered: false, extensions: None }
    }

    /// 설정을 읽고, 세션을 열고, 모델을 고른다. 설정 경고는 stderr로 낸다. 모델을 고르지 못하면 오류다(print·RPC·호스트).
    pub fn resolve(args: &Args, paths: &Paths, cwd: &Path) -> Result<Selection, String> {
        Self::resolve_for(args, paths, cwd, false)
    }

    /// 대화형 시작: 모델을 고르지 못해도(원본 `modelFallbackMessage`가 있는 경우) 모델 없이 시작한다(`main.ts` 2801
    /// `shouldOpenModelSelectorOnStartup`). 그 밖의 시작 오류는 [`Selection::resolve`]와 같다.
    pub fn resolve_interactive(args: &Args, paths: &Paths, cwd: &Path) -> Result<Selection, String> {
        Self::resolve_for(args, paths, cwd, true)
    }

    fn resolve_for(args: &Args, paths: &Paths, cwd: &Path, interactive: bool) -> Result<Selection, String> {
        let settings = Settings::load(paths, cwd);
        for w in settings.warnings() {
            eprintln!("Warning: {w}");
        }
        let mut registry = ModelRegistry::load(paths)?;
        // 원본 `main.ts` 2423~2449: 시작 선택지의 공급자 모델이 아직 없으면 그 공급자를 기다려 새로 고친 뒤 고른다.
        registry.refresh_missing_qualified(&startup_refresh_selectors(args, &settings));
        let registry = Arc::new(registry);
        // 세션을 먼저 연다: 이어받은 세션이면 거기 적힌 모델과 thinking 수준을 되살린다. 새 세션은 첫 엔트리를 쓸 때까지 파일을 만들지 않는다.
        let session = open_session(args, paths, cwd)?;
        let resumed = session.as_ref().is_some_and(|s| !s.entries().is_empty());
        // 자격 증명 세션 id(원본 `credentialSessionId`, `sdk/session.ts` 2061): 저장 행이 여럿일 때 시작 행을 해시로 정한다.
        let credential_session = args.provider_session_id.clone().filter(|id| !id.is_empty()).or_else(|| session.as_ref().map(|s| s.session_id().to_string())).unwrap_or_else(SessionManager::new_session_id);
        *gjc_session::auth_store::credential_session().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(credential_session);
        // 원본 `resolveStartupAuthConfig`: 순위 방식·고정·선호는 환경 변수와 전역 설정만 본다(프로젝트 설정은 자격 선택에 영향을 주지 않는다).
        // 루트 실행은 이미 풀어 두었고, 그 밖의 입구(시험 등)는 여기서 푼다.
        let startup_auth = crate::credential_selector::ensure_startup_auth(paths)?;
        let saved = session.as_ref().map(|s| Saved { models: s.saved_default_models(), thinking: s.saved_thinking_level() }).unwrap_or_default();
        let recovered = resumed && crate::print::durable_recovery(args, &registry, &settings, &saved).is_some();
        let (mut model, mut effort, session_level) = match select_model_detailed(args, &registry, &settings, &paths.models_yml(), &saved) {
            Ok(picked) => picked,
            Err(e) if interactive && e.contains(MANUAL_CONFIG_SUFFIX) => {
                // 모델 없이 여는 세션: 시작 프로필·자격 선택·키 확인은 모델이 있어야 하는 일이라 건너뛴다.
                let message = e.split(MANUAL_CONFIG_SUFFIX).next().unwrap_or_default().to_string();
                return Ok(Selection {
                    settings,
                    session,
                    resumed,
                    model: unselected_model(),
                    effort: None,
                    api_key: args.api_key.clone(),
                    profiles: Vec::new(),
                    start_ref: None,
                    start_thinking: None,
                    session_level: None,
                    registry: Some(registry),
                    no_model: Some(message),
                    recovered: false,
                    extensions: None,
                });
            }
            Err(e) => return Err(e),
        };
        // 시작 프로필(원본 `applyStartupModelProfilesWithPolicy`): 설정의 `modelProfile.default`를 먼저, 이어서 `--mpreset`을 켠다. 마지막 프로필이
        // 이번 세션의 모델이 된다. 명시한 `--model`·`--thinking`이 이긴다. 두 프로필 모두 켜지면 활성화 엔트리가 두 번 적힌다(실측 mpreset-default-twice).
        let mut profiles: Vec<(crate::host_profiles::Ready, Option<Effort>)> = Vec::new();
        let mut start_ref = None;
        let mut activate = |ready: crate::host_profiles::Ready, thinking_override: Option<&str>, model: &mut Model, effort: &mut Option<Effort>| {
            if args.model.is_none() {
                start_ref.get_or_insert_with(|| format!("{}/{}", model.provider, model.id));
                *model = ready.model.clone();
                *effort = match args.thinking {
                    Some(explicit) => explicit,
                    None if !model.reasoning => None,
                    // `thinkingLevelOverride ?? prepared.defaultThinkingLevel`(`model-profile-activation.ts` 2481).
                    None if thinking_override.is_some() => thinking_override.and_then(|l| crate::host::meta::resolve_thinking(Some(model), l)).as_deref().and_then(Effort::parse),
                    None => startup_profile::default_level(&ready).as_deref().and_then(Effort::parse).or_else(|| {
                        let from_model = model.thinking.as_ref().and_then(|t| t.default_level.as_deref()).and_then(Effort::parse);
                        from_model.or_else(|| Effort::parse(settings.default_thinking_level()))
                    }),
                };
            }
            profiles.push((ready, *effort));
        };
        // 명시한 `--mpreset`·`--model`이 있으면 기본 프로필의 실패는 경고로 넘어간다(`tolerateDefaultProfileFailure`). 아니면 시작 오류다.
        if let Some(name) = settings.get_str("modelProfile.default").filter(|n| !n.is_empty()) {
            let tolerate = args.mpreset.is_some() || args.model.is_some();
            match startup_profile::pick_or_failure(&registry, name) {
                Ok(ready) => {
                    let level = settings.has_explicit("defaultThinkingLevel").then(|| settings.default_thinking_level().to_string());
                    activate(ready, level.as_deref(), &mut model, &mut effort);
                }
                Err(failure) if tolerate => {
                    let message = match failure {
                        startup_profile::Failure::Unknown(_) => startup_profile::stale_default_message(name),
                        startup_profile::Failure::Credential(message) => message,
                    };
                    eprintln!("{}", crate::yellow(&format!("Warning: {message}")));
                }
                Err(startup_profile::Failure::Unknown(message) | startup_profile::Failure::Credential(message)) => return Err(crate::red(&format!("Error: {message}"))),
            }
        }
        if let Some(name) = &args.mpreset {
            let ready = startup_profile::pick(&registry, name).map_err(|e| crate::red(&e))?;
            if args.default_preset {
                startup_profile::persist_default(paths, cwd, &ready).map_err(|e| crate::red(&e))?;
            }
            activate(ready, None, &mut model, &mut effort);
        }
        // `--prefer-credential`·`--credential`: 저장 자격 행을 고르고 세션에 고정한다(원본 `main.ts` 2404, `sdk/session.ts` 2073).
        if let Some(raw) = &args.prefer_credential {
            let selector = crate::credential_selector::parse(raw).map_err(|e| crate::red(&e))?;
            crate::credential_selector::apply_preference(&registry, &selector).map_err(|e| crate::red(&e))?;
        }
        if let Some(raw) = &args.credential {
            let selector = crate::credential_selector::parse(raw).map_err(|e| crate::red(&e))?;
            crate::credential_selector::apply_credential(&registry, &selector, raw, Some(&model.provider)).map_err(|e| crate::credential_selector::uncaught(format!("Error: {e}")))?;
        }
        crate::credential_selector::apply_configured_pins(&registry, &startup_auth)?;
        validate_edit_mode(args, &settings, &model)?;
        // 원본 `applyCliRuntimeApiKeyOverride`: `--api-key`는 시작 모델 공급자의 런타임 고정이다(사용 한도 회전도 건드리지 않는다).
        if let Some(key) = &args.api_key {
            gjc_session::auth_store::runtime_key_providers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(model.provider.clone());
            gjc_session::usage_fetch::set_runtime_key(&model.provider, key);
        }
        let api_key = args.api_key.clone().or_else(|| registry.api_key(&model));
        // 명시한 `--model`의 키 확인(원본 `main.ts` `applyStartupModelProfilesForRoot` → `setModelTemporary`의 `No API key for <공급자>/<id>`): 요청을 보내기 전에 끝낸다.
        if args.model.is_some() && api_key.is_none() && !registry.provider_authenticated(&model.provider) {
            return Err(crate::red(&format!("Error: No API key for {}/{}", model.provider, model.id)));
        }
        let start_thinking = crate::print::startup_thinking(args, &registry, &settings);
        // 원본 `clampThinkingLevelForModel`: 공식 주소가 아닌 `anthropic` 모델은 어떤 단계도 요청에 싣지 않는다.
        if !gjc_ai::reasoning_endpoint_allowed(&model) {
            effort = None;
        }
        Ok(Selection { settings, session, resumed, model, effort, api_key, profiles, start_ref, start_thinking, session_level, registry: Some(registry), no_model: None, recovered, extensions: None })
    }
}

/// 원본 `resolveStartupModelRefreshSelectors`(`model-resolver.ts:67`): `--credential`이면 없고, `--model`이 있으면 그것(`--provider`는
/// 접두사가 없을 때만 앞에 붙인다), 시작 프로필·`--continue`·`--resume`이면 없고, 그 밖에는 설정의 기본 역할 선택지들이다.
/// 역할 별칭 `pi/default`는 같은 목록으로 풀리므로 따로 펼치지 않는다.
fn startup_refresh_selectors(args: &Args, settings: &Settings) -> Vec<String> {
    if args.credential.is_some() {
        return Vec::new();
    }
    if let Some(model) = &args.model {
        return vec![match &args.provider {
            Some(p) if !model.to_lowercase().starts_with(&format!("{}/", p.to_lowercase())) => format!("{p}/{model}"),
            _ => model.clone(),
        }];
    }
    let has_profile = args.mpreset.is_some() || settings.get_str("modelProfile.default").is_some_and(|n| !n.is_empty());
    if has_profile || args.continue_recent || args.resume.is_some() || args.resume_picker {
        return Vec::new();
    }
    let split = |s: &str| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let patterns = match settings.get("modelRoles").and_then(|r| r.get("default")) {
        Some(serde_json::Value::String(s)) => split(s),
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(serde_json::Value::as_str).flat_map(split).collect(),
        _ => Vec::new(),
    };
    patterns.into_iter().filter(|p| p.split_once(':').map_or(p.as_str(), |(head, _)| head) != "pi/default").collect()
}

/// 브로커가 띄운 호스트가 시작에 실패했을 때 남는 새 세션 기록. 원본은 세션을 먼저 만들고(시작 모델의 model_change →
/// thinking_level_change) 그 뒤 프로필 적용·준비 점검에서 실패하므로, 실패 영수증의 기록 증거가 이 파일을 가리킨다.
/// 프로필 없이 고른 시작 모델로 두 엔트리를 적고 파일 경로를 돌려준다. 이미 엔트리가 있는(이어받은) 세션은 건드리지 않는다.
pub(crate) fn failed_start_transcript(args: &mut Args, paths: &Paths, cwd: &Path) -> Option<PathBuf> {
    let preset = args.mpreset.take();
    let selection = Selection::resolve(args, paths, cwd);
    args.mpreset = preset;
    let Selection { mut session, model, start_ref, start_thinking, .. } = selection.ok()?;
    let s = session.as_mut().filter(|s| s.entries().is_empty())?;
    let model_ref = start_ref.unwrap_or_else(|| format!("{}/{}", model.provider, model.id));
    let level = start_thinking.map(|e| e.map_or("off", Effort::as_str));
    s.append_model_change(&model_ref, None).ok()?;
    s.append_thinking_level_change(Some(level.unwrap_or("inherit"))).ok()?;
    // 원본 `ensureOnDisk`: 어시스턴트 메시지 전이라도 기록 증거를 위해 파일을 만든다.
    s.flush().ok()?;
    Some(s.file().to_path_buf())
}

/// `web_search` 검색 정책(원본 `searchPolicyFromSettings`): `providers.webSearch`가 설정돼 있거나 `auto`가 아니면 그것, 아니면 옛 `web_search.provider`.
pub(crate) fn web_search_settings(settings: &Settings) -> gjc_tools::web_search::SearchSettings {
    let primary = settings.get_str("providers.webSearch").unwrap_or("auto");
    let preferred = if settings.has_explicit("providers.webSearch") || primary != "auto" { primary } else { settings.get_str("web_search.provider").unwrap_or("auto") };
    let fallback = settings.get("web_search.fallback").and_then(serde_json::Value::as_array).map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    // `web_search.timeout`은 사용자가 정했을 때만 종류별 기본 시간 제한을 덮는다(스키마 기본값 300은 쓰지 않는다).
    let hard_timeout_ms = settings.has_explicit("web_search.timeout").then(|| settings.get("web_search.timeout").and_then(serde_json::Value::as_f64)).flatten().filter(|v| v.is_finite() && *v > 0.0).map(|v| (v * 1000.0) as u64);
    gjc_tools::web_search::SearchSettings { preferred: preferred.to_string(), fallback, hard_timeout_ms }
}

/// 활성 모델을 검색 맥락으로(원본 `getActiveSearchModelContext`와 해석된 자격).
fn web_search_model(model: &Model, api_key: Option<&str>) -> gjc_tools::web_search::ActiveModel {
    gjc_tools::web_search::ActiveModel {
        provider: model.provider.clone(),
        model_id: model.id.clone(),
        wire_model_id: model.wire_model_id.clone(),
        api: model.api.as_str().to_string(),
        base_url: model.base_url.clone(),
        headers: model.headers.clone(),
        api_key: api_key.map(str::to_string),
        owner_auth_override: false,
        web_search: None,
    }
}

/// 설정에서 edit 모드 해석에 필요한 값을 뽑는다.
fn edit_settings(settings: &Settings) -> gjc_tools::EditSettings {
    gjc_tools::EditSettings::from_lookup(|k| settings.get(k))
}

/// bash 계열(일반·async·PTY·monitor) 출력 예산(꼬리·머리 바이트). 원본 `resolveBashOutputSink*Bytes`처럼
/// 명시(`has_explicit`)된 `tools.artifactTailBytes`·`tools.artifactHeadBytes`(KiB, 소수 허용)만 쓴다.
fn bash_output_budget(settings: &Settings) -> (usize, usize) {
    gjc_tools::bash::resolve_output_budget(|k| settings.get(k).and_then(serde_json::Value::as_f64), |k| settings.has_explicit(k))
}

/// bash 도구(설정 `async.enabled`와 출력 예산을 반영해 만든다).
fn bash_tool(settings: &Settings) -> gjc_tools::BashTool {
    let (tail, head) = bash_output_budget(settings);
    gjc_tools::BashTool::new(settings.get_bool("async.enabled").unwrap_or(false)).with_output_budget(tail, head)
}

/// `#8037`: `WithMetaNotice` 스필 설정 (`tools.bashOutput*Bytes` / `tools.artifact*Bytes`).
fn spill_config(settings: &Settings) -> gjc_tools::meta::SpillConfig {
    let mut cfg = gjc_tools::meta::SpillConfig::default();
    let kib = |key: &str| -> Option<usize> {
        settings
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| (v * 1024.0).round() as usize)
    };
    if let Some(v) = kib("tools.artifactSpillThreshold") {
        cfg.threshold = v;
    }
    if let Some(v) = kib("tools.readArtifactSpillThreshold") {
        cfg.read_threshold = v;
    }
    if let Some(v) = kib("tools.artifactTailBytes") {
        cfg.tail_bytes = v;
    }
    if let Some(v) = kib("tools.artifactHeadBytes") {
        cfg.head_bytes = v;
    }
    if let Some(v) = settings.get("tools.artifactTailLines").and_then(serde_json::Value::as_u64) {
        cfg.tail_lines = v as usize;
    }
    if let Some(v) = kib("tools.bashOutputTailBytes") {
        cfg.bash_tail_bytes = v;
    }
    if let Some(v) = kib("tools.bashOutputHeadBytes") {
        cfg.bash_head_bytes = v;
    }
    if let Some(v) = kib("tools.maxInlineResultBytes") {
        cfg.max_inline_bytes = v;
    }
    cfg
}

/// edit 도구가 만들어질 때 원본이 던지는 오류(무효 `GJC_EDIT_VARIANT`·`edit.modelVariants`·`PI_EDIT_FUZZY*`)를 시작 전에 낸다.
fn validate_edit_mode(args: &Args, settings: &Settings, model: &Model) -> Result<(), String> {
    let edit_active = !args.no_tools && args.tools.as_ref().is_none_or(|names| names.iter().any(|n| n.trim().eq_ignore_ascii_case("edit")));
    if !edit_active {
        return Ok(());
    }
    let ctx = gjc_tools::EditModeContext::new(edit_settings(settings), Some(format!("{}/{}", model.provider, model.id)));
    gjc_tools::EditTool::with_context(ctx.clone())?;
    ctx.resolve().map(drop)
}

type MaintainRequest = (Vec<Message>, tokio::sync::oneshot::Sender<Maintenance>);

/// 원본 `formatModelSelectorValue`: 단계가 있고 `inherit`이 아니면 `선택자:단계`.
pub fn model_selector(model_ref: &str, level: Option<&str>) -> String {
    match level {
        Some(level) if level != "inherit" => format!("{model_ref}:{level}"),
        _ => model_ref.to_string(),
    }
}

/// 모델 선택이 세션의 thinking 수준을 모델에 맞춰 바꾸면(원본 `setThinkingLevel`: 값이 달라질 때만) `thinking_level_change`를 적는다.
/// `session_level`은 자동 선택한 모델로 시작한 세션만 `Some`이다(그 밖에는 시작 수준이 이미 모델에 맞춰져 있다). 꺼진 수준은 `null`이다.
fn note_session_level(s: &mut SessionManager, session_level: &mut Option<Option<Effort>>, model: &Model, requested: Option<Effort>) -> Result<(), gjc_session::SessionError> {
    let Some(current) = session_level.as_mut() else { return Ok(()) };
    let fitted = requested.and_then(|e| crate::host::meta::resolve_thinking(Some(model), e.as_str())).as_deref().and_then(Effort::parse);
    if fitted != *current {
        s.append_thinking_level_change(fitted.map(Effort::as_str))?;
        *current = fitted;
    }
    Ok(())
}

/// 시작 때 `--model`로 고른 기본 모델 체인 엔트리의 칸(원본 키 차례).
fn startup_chain(selector: String) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("role", json!("default")),
        ("entries", json!([selector])),
        ("origin", json!("startup-override")),
        ("explicitHead", json!(true)),
        ("cleared", json!(false)),
    ]
}

/// 프롬프트 하나를 돌린 결과.
pub struct Done {
    /// 실행이 끝났을 때의 마지막 assistant 메시지. 실행 뒤의 압축이 이력을 고쳐도 답은 이것이다.
    pub answer: Option<AssistantMessage>,
    /// 이 실행에서 새로 생긴 메시지.
    pub new_messages: Vec<Message>,
}

/// [`Runtime::navigate_tree`]의 결과(원본 `navigateTree`의 `editorText`·`aborted`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TreeNavigation {
    /// 사용자·custom 메시지를 골랐을 때 입력창에 돌려줄 글.
    pub editor_text: Option<String>,
    /// 가지 요약을 취소해 옮기지 않았다.
    pub aborted: bool,
    /// 옮기지 않았다(`session_before_tree` 처리기의 취소이거나 요약 취소).
    pub cancelled: bool,
}

pub struct Runtime {
    pub cfg: LoopConfig,
    pub session: Option<SessionManager>,
    /// 세션 파일이 없는 실행(`--no-session`)의 헤더 줄. json 출력의 첫 줄이다.
    pub anonymous_header: Option<serde_json::Value>,
    history: Vec<Message>,
    maintainer: Maintainer,
    /// TTSR 상태(스트림 감시·주입 대기). 규칙이 없으면 감시하지 않는다.
    ttsr: Arc<crate::ttsr_runtime::TtsrState>,
    /// 시작 때 모인 설정·발견 경고(원본 `session.configWarnings`): print 모드가 시작할 때 stderr에 낸다.
    pub config_warnings: Vec<String>,
    /// 원본 `modelRegistry.getError()`: models.yml·수락된 프리셋 레지스트리 오류. 대화형만 시작 알림(오류)으로 보인다.
    pub config_error: Option<String>,
    /// 모델 없이 연 대화형 세션의 시작 안내(원본 `openModelSelectorWithFallback`). 화면이 시작 때 한 번 꺼내 쓴다.
    pub startup_fallback: Option<String>,
    /// `--model`이 깐 `modelRoles.default` 덮어쓰기(원본 `overrideModelRoles({default})`). 프로필은 `default`를 덮지 않으므로 위임 정책은 이 값을 본다.
    cli_default_role: Option<String>,
    /// 에이전트 루프가 턴 사이에 보내는 유지보수 요청. 세션 파일을 쓰는 곳이 이 실행기 하나라서 여기서 받는다.
    maintain_rx: tokio::sync::mpsc::UnboundedReceiver<MaintainRequest>,
    cwd: PathBuf,
    home: PathBuf,
    /// 휘발 컨텍스트에 싣는 워크스페이스 트리와 마지막으로 실은 때.
    tree: WorkspaceTree,
    tree_at: Option<Instant>,
    /// `/move`로 작업 폴더가 바뀌어 다음 프롬프트가 새 폴더를 다시 훑어야 한다(원본 `#pendingWorkspaceTreeRescope`).
    tree_rescope: bool,
    /// 이력에 남아 있는 마지막 휘발 컨텍스트의 글. 압축이 이력을 고치면 휘발 메시지는 이력에서 빠지므로 비운다.
    retained_volatile: Option<String>,
    /// 실행마다 이력에 끼워 넣은 컨텍스트 메시지의 `(시각, 글, customType)`. `/dump`가 원본 `custom` 메시지 모양으로 되돌린다.
    injected_contexts: Vec<(u64, String, &'static str)>,
    /// 자동 인계로 새 세션에 갈아탔다(대화형 화면이 읽고 지운다).
    handed_off: bool,
    /// 목표 모드 상태. `goal` 도구와 호스트 제어가 같이 쓴다.
    pub goal: Arc<GoalHandle>,
    /// 계획 모드 상태. `resolve` 도구·쓰기 가드·호스트 제어가 같이 쓴다.
    pub plan: Arc<PlanHandle>,
    /// 대기 중인 질문. `ask` 도구와 호스트의 `ask.requests.list`·`ask.answer`가 같이 쓴다.
    pub asks: Arc<crate::ask::PendingAsks>,
    /// bash `pty` 오버레이 다리(원본 `ctx.ui`). `SessionScope`의 `bash-pty` 확장에도 심겨 있어 bash 도구가 찾는다.
    pub pty: Arc<gjc_tools::pty::BashPtyBridge>,
    /// 마지막 실행이 도구를 돌렸는가(계획 모드 빈 실행의 수명 주기 프레임이 갈린다).
    last_run_had_tools: bool,
    paths: Paths,
    /// 활성·숨은 도구와 `search_tool_bm25`의 활성화 상태.
    pub toolset: Arc<ToolSet>,
    /// 붙은 MCP 서버들(없으면 `None`).
    mcp: Option<crate::mcp::McpSession>,
    /// edit 모드 해석에 쓰는 설정·현재 모델. read·search·edit 도구가 같이 쥔다.
    edit_mode: Arc<gjc_tools::EditModeContext>,
    /// `todo_write` 도구의 단계 목록. 호스트의 `todo.list`·`todo.replace`가 도구와 같이 쓴다.
    pub todo: Arc<gjc_tools::TodoWriteTool>,
    /// 실행 중 도구가 바꾸는 요청 구성. 실행이 끝나면 `cfg`에 합친다.
    live: Arc<LiveConfig>,
    /// `move_session` 권한(세션 cwd와 "한 번만" 표시).
    move_gate: Arc<MoveGate>,
    /// `move_session`이 보내는 옮기기 요청. 세션 파일을 쓰는 곳이 이 실행기 하나라서 여기서 받는다.
    move_rx: tokio::sync::mpsc::UnboundedReceiver<MoveRequest>,
    /// 실행 중에 들어온 세션 이름 바꾸기(호스트 `session.rename`). 원본은 바로 `header_patch`를 적으므로 실행 중이면
    /// 이벤트 루프가 받아 그 자리에서 적고, 쉴 때는 `apply_pending_renames`가 비운다.
    pub renames: tokio::sync::mpsc::UnboundedSender<String>,
    rename_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// `skill` 도구가 현재 턴에 끼워 넣는 skill-prompt 메시지의 줄(원본 `sendCustomMessage(..., {deliverAs: "steer"})`).
    skill_queue: Arc<SkillPromptQueue>,
    /// 호스트가 건 steering 줄. 루프에는 이것과 `skill_queue`를 합친 함수가 간다.
    host_steering: Arc<std::sync::Mutex<Option<QueueFn>>>,
    /// 네이티브 워크플로 상태 저장소(`<cwd>/.gjc/_session-<id>/state`).
    workflow: crate::workflow_state::Store,
    /// 울트라골 목표 모드 요청으로 켠 목표의 컨텍스트(원본 `sendGoalModeContext({deliverAs: "steer"})`). steering 줄이 꺼내 간다.
    goal_steer: Arc<std::sync::Mutex<Vec<Message>>>,
    /// `--no-tools`(원본 `#explicitEmptyToolSelection`): 목표 모드 요청을 켜지 않는다.
    no_tools: bool,
    /// 이번 프롬프트에서 압축이 건 이어 가기(원본 `#scheduleAgentContinue`)를 돌았다. print는 이것을 기다린 이어 가기 하나로 센다.
    auto_continued: bool,
    /// 런타임 상태·토큰 로그 사이드카(`<cwd>/.gjc/_session-<id>/{runtime,token-logs}`).
    sidecar: crate::sidecar::BackgroundSidecar,
    /// 이 프롬프트에서 심화 면접 Stop 이어가기를 낸 횟수(원본 `#deepInterviewContinuationBudget.committed`, 사용자 프롬프트마다 0).
    di_continuations: u8,
    /// 세션에 적은 Stop 알림 중 호스트가 아직 기록 번호(revision)에 세지 않은 수.
    stop_reminders: u64,
    /// 이 프롬프트에서 낸 할 일 알림 수(원본 `#todoReminderCount`, 사용자 프롬프트·새 세션마다 0).
    todo_reminder_count: u64,
    /// 다음 이어 가기가 할 일 알림의 이어 가기인가(관리형 폴백·세션 재시도를 끈다).
    todo_reminder_run: bool,
    /// 아직 내보내지 않은 `todo_reminder` 이벤트([`Runtime::flush_goal_effects`]가 비운다).
    todo_events: Vec<AgentEvent>,
    /// 시작 때의 프롬프트·도구 플래그(새 세션을 열 때 같은 실행기를 다시 짓는 데 쓴다).
    launch: LaunchFlags,
    /// `/ssh`가 `ssh` 도구를 활성으로 올려도 되는가(원본 `sshAllowed`, 시작 때 정해진다).
    ssh_allowed: bool,
    /// 세션 제목 생성 상태(대화형만 쓴다, `interactive/title.rs`).
    pub title: crate::interactive::TitleState,
    /// 켜면 [`Runtime::flush`]가 아직 디스크에 없는 세션 파일을 만들지 않는다(대화형: 원본은 첫 메시지 때까지 파일을 미룬다).
    pub lazy_session_flush: bool,
    /// 하위 에이전트의 첫 실행 앞에 한 번 끼우는 알림(`<system-reminder>IRC peers: …`). 세션에는 적지 않는다.
    reminders: Vec<String>,
    /// 하위 에이전트면 `yield`의 도구 결과를 세션에 적지 않는다(원본 실측: `yield`가 실행을 끊으면 결과 메시지는 남지 않는다).
    skip_yield_result: bool,
    /// 하위 에이전트 장부(최상위 세션만). 실행을 열 때마다 부모의 지금 모델·키·세션 프로필을 알린다([`Runtime::sync_subagent_parent`]).
    subagent_hub: Option<Arc<subagent::Hub>>,
    /// 세션 범위 모델 프로필이 깐 자식 역할 지정(`model.profile.set`). 새 세션·모델 직접 선택이 지운다.
    profile: Option<subagent::model::ProfileView>,
    /// 시작 때 준 `--model`의 선택자(원본이 메모리 `modelRoles.default`로 덮는 값).
    startup_default: Option<String>,
    /// 위임 정책을 다시 따질 때 읽는 시작 설정(`task.eager`·`task.agentModelOverrides`).
    settings: Settings,
    /// 세션 자동 재시도 횟수(원본 `#retryAttempt`). 사용자 프롬프트마다 0으로 되돌린다.
    retry_attempt: u32,
    /// 제공자가 보고한 총 시도 한도의 누적 최솟값(원본 `#providerRetryMaxAttempts`).
    provider_retry_max_attempts: Option<u64>,
    /// 첫 이벤트 타임아웃 재시도 체인의 시작 시각(원본 `#firstEventTimeoutRetryStartedAt`).
    first_event_started_ms: Option<u64>,
    /// 이 프롬프트 에폭에서 관측 가능한 활동(텍스트·사고·도구 실행)이 있었는가. 원본 `#hasCleanRetryReplaySafety`의 반대.
    retry_replay_dirty: bool,
    /// `retry.now`/`retry.abort`와 백오프 대기가 나누는 상태(원본 `#retryAbortController`·`#retryNowRequested`).
    pub retry_gate: Arc<gjc_ai::session_retry::RetryGate>,
    /// `retry.auto.set`이 `retry.enabled`를 런타임에 명시했다(원본 `settings.set`도 `settings.has`에 걸려 legacy 경로가 된다).
    retry_auto_override: bool,
    /// `agent_end`에서 정한 재시도 계획. `run_once`가 끝난 뒤 `run_prompt`가 소비한다.
    pending_retry: Option<PendingRetry>,
    /// 사용 한도 뒤 자격 회전(`credential_rotation`)이 쓰는 레지스트리. `--api-key`면 없다(런타임 키 고정).
    credential_registry: Option<Arc<ModelRegistry>>,
    /// 지금 도는 재시도 실행이 새 실행(`agent_start`를 낸다)인가(`PendingRetry::new_run`).
    retry_new_run: bool,
    /// 기본 모델의 관리형 폴백(체인 항목이 둘 이상일 때만 만든다; 원본 `#defaultFallbackChain` 컨트롤러와
    /// 레지스트리 서킷·억제를 한데 둔다). 모델 요청 경계의 시도 충전 훅(`on_model_attempt`)과도 나눠 쓴다.
    pub(crate) fallback: Option<Arc<std::sync::Mutex<FallbackRuntime>>>,
    /// 마스터 모드 문맥(`--master`). 프로세스당 하나: 세션 등록 증명·권한 검증·피어 스냅숏·bash env가 나눠 쓴다.
    pub(crate) master: Option<Arc<crate::master::Master>>,
    /// 원본 `#fastModeAutoDisabledProviderKeys`: 서버가 fast 모드를 거절해 `speed` 없이 다시 보낸 공급자(경고는 공급자마다 한 번).
    fast_auto_disabled: std::collections::BTreeSet<String>,
    /// JS/TS 확장 런타임(확장이 없으면 호스트 없는 빈 관리자). 세션을 갈아타도 같은 것을 넘긴다(원본 러너는 세션 교체에 살아남는다).
    pub(crate) extensions: Arc<crate::extension::Extensions>,
    /// `before_agent_start`가 바꾼 시스템 프롬프트: (바탕, 바꾼 것). 다음 프롬프트 앞에 바탕으로 되돌린다(원본은 프롬프트마다 다시 짓는다).
    ext_prompt: Option<(Vec<String>, Vec<String>)>,
}

/// 기본 모델 체인의 런타임 상태(원본 `FallbackChainController` + 레지스트리 서킷·억제).
pub(crate) struct FallbackRuntime {
    chain: gjc_ai::session_retry::FallbackChain,
    circuits: gjc_ai::session_retry::SelectorCircuits,
    /// 원본 `#managedFallbackProviderAttemptCount`(요청 경계에서 센 수).
    provider_attempt_count: u32,
    /// 원본 `#providerRetryMaxAttempts`(관리 경로의 누적 최솟값).
    provider_retry_max_attempts: Option<u64>,
    /// 원본 `#defaultFallbackExhaustedLastTurn`.
    exhausted_last_turn: bool,
    /// `fallback.circuitCooldownMs`·`fallback.circuitMaxCooldownMs`.
    circuit_cooldown_ms: u64,
    circuit_max_cooldown_ms: u64,
    /// 원본 `retry.fallbackRevertPolicy`(레거시 `retry.fallbackChains`가 글로벌에 남았을 때만 읽힌다).
    revert_policy: String,
    /// 서킷 조사 리스의 소유자(원본 `sessionId`).
    session_id: String,
    registry: Option<Arc<ModelRegistry>>,
    /// 원본 `#escapedNonAsciiManagedRetries`: 이 모델에서 이스케이프 폐기로 다시 낸 횟수. 받아들인 응답·사슬 이동·새 턴에 0.
    escaped_managed_retries: u32,
}

/// 원본 `MAX_ESCAPED_NONASCII_MANAGED_RETRIES`.
const MAX_ESCAPED_NONASCII_MANAGED_RETRIES: u32 = 2;

/// 관리형 이스케이프 폐기의 세션 판정(원본 `#handleManagedAttemptOutcome`의 `escaped_arguments_discarded` 갈래).
enum EscapedDecision {
    /// 같은 모델로 복구 지시를 붙여 다시 낸다(청구·사슬 이동 없음).
    Retry,
    /// 이 모델의 예산을 다 써서 다음 항목으로 옮겼다. 바꾸기 이벤트는 옮긴 셀렉터가 다를 때만 낸다.
    Advance(Box<gjc_ai::session_retry::AdvanceResolution>),
    /// 옮길 항목이 없다: 이 글로 닫는다(실패 꼬리 알림은 사슬 소진 문구).
    Terminal(String),
}

fn escaped_managed_decision(fb: &mut FallbackRuntime, model: &Model, now: u64) -> EscapedDecision {
    fb.escaped_managed_retries += 1;
    if fb.escaped_managed_retries <= MAX_ESCAPED_NONASCII_MANAGED_RETRIES {
        fb.chain.discard_started_attempt();
        return EscapedDecision::Retry;
    }
    let error_message = format!(
        "Managed fallback retried the escaped non-ASCII tool-call turn {MAX_ESCAPED_NONASCII_MANAGED_RETRIES} times without a literal-UTF-8 re-issue; giving up on this model so the next eligible fallback can re-issue with literal UTF-8."
    );
    let terminal = format!("Managed fallback exhausted every eligible model after escaped non-ASCII tool-call retries; the run fails closed. {error_message}");
    fb.chain.mark_escaped_exhausted(model);
    fb.chain.discard_started_attempt();
    let advanced = fb.chain.record_escaped_arguments_failure(&error_message, false);
    fb.escaped_managed_retries = 0;
    // 원본은 진행 여부와 상관없이 `controller.advance()`를 하고, 진행이면 그 자리부터 다음 가용 항목을 푼다.
    fb.chain.advance();
    if advanced {
        let session_id = fb.session_id.clone();
        let registry = fb.registry.clone();
        if let Some(res) = gjc_ai::session_retry::resolve_advance(&mut fb.chain, &mut fb.circuits, &session_id, now, |sel| resolve_fallback_selector(&registry, sel)) {
            return EscapedDecision::Advance(Box::new(res));
        }
    }
    fb.exhausted_last_turn = true;
    EscapedDecision::Terminal(terminal)
}

/// 셀렉터를 모델로 풀고 인증 여부를 단다(원본 `resolveModelRoleValue` + `getApiKey`/`isAuthenticated`).
/// `(인증됨, 모델, API 키)` — `auth: none`처럼 키가 없어도 인증된 공급자는 통과다.
fn resolve_fallback_selector(registry: &Option<Arc<ModelRegistry>>, selector: &str) -> Option<(bool, Model, Option<String>)> {
    let registry = registry.as_ref()?;
    let (model, _effort) = registry.resolve(selector).ok()?;
    let key = registry.api_key(&model);
    let authenticated = key.is_some() || registry.provider_authenticated(&model.provider);
    Some((authenticated, model, key))
}



/// 원본 `#markRetryReplayUnsafe`의 관측 활동 판정. 스테이징된 이벤트(쥐고 있는 시도)에도 같은 규칙으로 센다.
fn marks_retry_dirty(event: &AgentEvent) -> bool {
    matches!(event,
        AgentEvent::ToolExecutionStart { .. } | AgentEvent::ToolExecutionUpdate { .. } | AgentEvent::ToolExecutionEnd { .. })
        || match event {
            AgentEvent::MessageEnd { message } => {
                matches!(message, Message::ToolResult(_))
                    || matches!(message, Message::Assistant(a) if gjc_ai::session_retry::has_visible_or_tool_content(a))
            }
            AgentEvent::MessageUpdate { assistant_message_event, .. } => match assistant_message_event {
                gjc_core::AssistantMessageEvent::ToolCallStart { .. }
                | gjc_core::AssistantMessageEvent::ToolCallDelta { .. }
                | gjc_core::AssistantMessageEvent::ToolCallEnd { .. } => true,
                gjc_core::AssistantMessageEvent::TextDelta { delta, .. }
                | gjc_core::AssistantMessageEvent::ThinkingDelta { delta, .. }
                | gjc_core::AssistantMessageEvent::ReasoningSummaryDelta { delta, .. } => !delta.is_empty(),
                gjc_core::AssistantMessageEvent::TextEnd { content, .. }
                | gjc_core::AssistantMessageEvent::ThinkingEnd { content, .. }
                | gjc_core::AssistantMessageEvent::ReasoningSummaryEnd { content, .. } => !content.is_empty(),
                _ => false,
            },
            _ => false,
        }
}
/// `agent_end`에서 정한 재시도(`auto_retry_start`에 실리는 것들).
struct PendingRetry {
    /// 원본 `#retryAttempt`(지금까지 쓴 시도 수, 1부터).
    attempt: u32,
    /// 이벤트에 실리는 표시 한도(원본 `maxAttempts`).
    max_attempts: u64,
    /// 백오프 대기(원본 `delayMs`).
    delay_ms: u64,
    /// 실패한 응답의 오류 글(원본 `errorMessage`).
    error_message: String,
    /// legacy 일시 오류의 무제한 재시도인가(원본 `unbounded`).
    unbounded: bool,
    /// 커밋된 관리형 실패의 재시도인가. 원본은 이 갈래에서 `#scheduleAgentContinue`로 새 실행을 열어
    /// `agent_start`를 다시 낸다(버린 시도의 관리형 이어가기는 같은 논리 실행이라 내지 않는다).
    new_run: bool,
    /// 관리형 이스케이프 폐기의 재요청(원본 `transientRecoveryMessage` 이어가기): `auto_retry_start`·대기 없이
    /// 복구 지시를 붙여 바로 다시 낸다.
    escaped: bool,
}

/// `AgentSession.getSessionStats`의 집계.
#[derive(Default, Clone, Debug)]
pub struct SessionStats {
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
}

/// 새 세션에서도 이어 가는 시작 플래그. 원본은 `/new`·`/resume`이 같은 AgentSession 안에서 일어나므로 시작 때 만든 도구·MCP·LSP 선택이 그대로 남는다.
#[derive(Clone, Default)]
struct LaunchFlags {
    system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    no_tools: bool,
    tools: Option<Vec<String>>,
    /// `--models`(원본 `session.scopedModels`의 시작 인자 원천). `/routing`의 범위 세션 거절이 본다.
    models: Option<Vec<String>>,
    no_lsp: bool,
    no_mcp: bool,
    mcp_config: Option<String>,
    provider_session_id: Option<String>,
    no_rules: bool,
    /// `--api-key`를 받은 공급자(시작 모델의 공급자). `/credential`이 이 공급자의 계정 전환을 거절한다.
    runtime_key_provider: Option<String>,
}

/// `/mcp` 명령이 쓰는 제어 면(원본 `hasExactMcpControls`/`hasSessionMcpControls`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpControls {
    /// 제어가 없다: 입력을 일반 프롬프트로 보낸다(원본 `{prompt: command.text}`).
    None,
    /// `--mcp-config`로 띄운 세션의 tools-only 제어(`status|list|suspend|resume|reconnect`).
    Exact,
    /// 일반 autoload 세션의 세션 제어(`status|list|connect|disconnect|reconnect`).
    Session,
}
impl LaunchFlags {
    fn of(args: &Args) -> LaunchFlags {
        LaunchFlags {
            system_prompt: args.system_prompt.clone(),
            append_system_prompt: args.append_system_prompt.clone(),
            no_tools: args.no_tools,
            tools: args.tools.clone(),
            models: args.models.clone(),
            no_lsp: args.no_lsp,
            no_mcp: args.no_mcp,
            mcp_config: args.mcp_config.clone(),
            provider_session_id: args.provider_session_id.clone(),
            no_rules: args.no_rules,
            runtime_key_provider: None,
        }
    }

    /// 새 세션을 여는 인자: 시작 플래그만 물려받고 모델·세션 선택은 비운다.
    fn into_args(self, resume: Option<String>) -> Args {
        Args {
            resume,
            system_prompt: self.system_prompt,
            append_system_prompt: self.append_system_prompt,
            no_tools: self.no_tools,
            tools: self.tools,
            no_lsp: self.no_lsp,
            no_mcp: self.no_mcp,
            mcp_config: self.mcp_config,
            provider_session_id: self.provider_session_id,
            no_rules: self.no_rules,
            ..Args::default()
        }
    }
}

/// skill-prompt 메시지를 루프의 steering 메시지로 바꾼다: 모델에는 사용자 메시지(attribution `user`)로 가고, 이벤트·세션에서는
/// 도구가 건 steer 알림(`display: false`, 귀속 `agent`인 custom 사용자 메시지: 원본 `sendCustomMessage(…, {deliverAs: "steer"})`).
fn reminder_message(reminder: gjc_core::Reminder, timestamp: u64) -> Message {
    Message::User(UserMessage { provider_payload: None,
        content: UserContent::Text(reminder.text),
        synthetic: None,
        custom: Some(Box::new(CustomMeta { custom_type: reminder.custom_type, display: false, details: Some(reminder.details) })),
        attribution: Some("agent".into()),
        timestamp,
    })
}

/// 원본 `#activatePendingGjcGoalModeRequest`: 울트라골 CLI가 남긴 목표 모드 요청을 꺼내 목표를 만든다.
/// 이미 끝나지 않은 목표가 있으면 요청만 꺼내고 그대로 둔다. `steer`가 있으면(실행 중) 목표 컨텍스트를 steer로 보낸다.
/// 목표 도구는 늘 켜져 있어 원본의 `setActiveToolsByName([..., "goal"])`에 해당하는 일은 없다.
fn activate_goal_request(workflow: &crate::workflow_state::Store, goal: &GoalHandle, settings: &Settings, no_tools: bool, steer: Option<&std::sync::Mutex<Vec<Message>>>) -> bool {
    if no_tools || settings.get_bool("goal.enabled") == Some(false) {
        return false;
    }
    let pending = match crate::workflow_state::goal_request::consume(workflow) {
        Ok(Some(pending)) => pending,
        Ok(None) => return false,
        Err(e) => {
            eprintln!("Warning: failed to read goal mode request: {e}");
            return false;
        }
    };
    if goal.state().is_some_and(|s| !matches!(s.goal.status, crate::goal::Status::Complete | crate::goal::Status::Dropped)) {
        return false;
    }
    if let Err(e) = goal.create_with(&pending.objective, pending.provenance) {
        eprintln!("Warning: failed to activate goal mode: {e}");
        return false;
    }
    if let (Some(queue), Some(text)) = (steer, goal.active_prompt()) {
        queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Message::User(UserMessage {
            provider_payload: None,
            content: UserContent::Text(text),
            synthetic: None,
            custom: Some(Box::new(CustomMeta { custom_type: "goal-mode-context".into(), display: false, details: None })),
            attribution: Some("agent".into()),
            timestamp: now_ms(),
        }));
    }
    true
}

/// `customType: "skill-prompt"`, `display: true`인 custom 메시지다(원본 `convertToLlm`·`message_end` 영속화).
pub(crate) fn skill_prompt_message(prompt: SkillPromptMessage, timestamp: u64) -> Message {
    Message::User(UserMessage { provider_payload: None,
        content: UserContent::Text(prompt.content),
        synthetic: None,
        custom: Some(Box::new(CustomMeta { custom_type: SKILL_PROMPT_MESSAGE_TYPE.into(), display: true, details: Some(prompt.details) })),
        attribution: Some("user".into()),
        timestamp,
    })
}

/// 세션 파일에 적는 `custom_message` 엔트리의 필드(원본 `appendCustomMessageEntry`의 키 차례).
fn custom_message_fields(content: &UserContent, meta: &CustomMeta, attribution: Option<&str>) -> Vec<(&'static str, serde_json::Value)> {
    let mut fields = vec![("customType", json!(meta.custom_type)), ("content", serde_json::to_value(content).unwrap_or_default()), ("display", json!(meta.display))];
    if let Some(details) = &meta.details {
        fields.push(("details", details.clone()));
    }
    fields.push(("attribution", json!(attribution.unwrap_or("agent"))));
    fields
}

/// TTSR 주입 메시지(원본 `role: "custom"`, `customType: "ttsr-injection"`).
fn ttsr_message(injection: &crate::ttsr_runtime::Injection) -> Message {
    let meta = CustomMeta { custom_type: "ttsr-injection".into(), display: false, details: Some(json!({"rules": injection.rule_names})) };
    Message::User(UserMessage { provider_payload: None, content: UserContent::Text(injection.content.clone()), synthetic: None, attribution: Some("agent".into()), timestamp: now_ms(), custom: Some(Box::new(meta)) })
}

/// 엔트리 `content`(문자열 또는 블록 배열)의 글 블록을 `sep`로 이어 붙인다(원본 `#extractUserMessageText`).
fn content_text(content: Option<&serde_json::Value>, sep: &str) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(a)) => a.iter().filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text")).filter_map(|b| b.get("text").and_then(serde_json::Value::as_str)).collect::<Vec<_>>().join(sep),
        _ => String::new(),
    }
}

/// 도구 호출을 냈는데 결과가 아직 없이 끝난 응답(원본 `#isUnresolvedToolUseAssistant`).
fn unresolved_tool_use(a: &AssistantMessage) -> bool {
    a.stop_reason == StopReason::ToolUse && a.content.iter().any(|c| matches!(c, AssistantContent::ToolCall(_)))
}

/// 실행을 연 것이 무엇인가.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunKind {
    /// `turn.prompt`·print 프롬프트: 분류 결과·목표 컨텍스트·휘발 컨텍스트를 싣는다.
    Prompt,
    /// 쉴 때 받은 steer·follow-up.
    Queued,
    /// 목표 이어가기: 이력에만 붙은 알림으로 프롬프트 없이 루프를 다시 돈다.
    Continuation,
    /// 계획 모드 빈 실행: developer 알림 하나를 프롬프트로 넣는다(원본 `#enforcePlanModeToolDecision`).
    Enforce,
    /// 오버플로 복구 뒤 다시 시도: 압축한 이력의 끝에서 프롬프트 없이 루프를 다시 돈다(원본 `agent.continue()`).
    Resume,
    /// `retry.last`: 실패한 응답을 이력에서 빼고 프롬프트 없이 루프를 다시 돈다(원본 `AgentSession.retry`의 `#scheduleAgentContinue`).
    /// 목표 이어가기가 아니므로 목표 가드는 새 실행으로 센다.
    Retry,
    /// 압축 뒤 자동 계속: 이어 가라는 developer 프롬프트로 새 실행을 연다. 프롬프트 앞의 압축 검사는 건너뛴다(원본 `skipCompactionCheck`).
    AutoContinue,
}

/// 쌓인 목표 쓰기·이벤트를 세션에 적고 이벤트를 내보낸다(원본 `GoalRuntimeHost.persist`·`emit`).
fn write_goal_effects(session: &mut Option<SessionManager>, effects: Vec<Effect>, mut emit: impl FnMut(AgentEvent)) {
    for effect in effects {
        match effect {
            Effect::Persist { mode, goal } => {
                let mut fields = vec![("mode", json!(mode))];
                if let Some(goal) = goal {
                    fields.push(("data", json!({"goal": goal.to_json()})));
                }
                if let Some(s) = session.as_mut()
                    && let Err(e) = s.append_raw_entry("mode_change", fields)
                {
                    eprintln!("Warning: failed to persist session entry: {e}");
                }
            }
            Effect::Updated { goal, state } => emit(AgentEvent::GoalUpdated { goal: goal.map(|g| g.to_json()), state: state.map(|s| s.to_json()) }),
            Effect::Completed(goal) => {
                let data = json!({"objective": goal.objective, "tokensUsed": goal.tokens_used, "timeUsedSeconds": goal.time_used_seconds});
                if let Some(s) = session.as_mut()
                    && let Err(e) = s.append_custom("goal-completed", Some(data))
                {
                    eprintln!("Warning: failed to persist session entry: {e}");
                }
            }
        }
    }
}

/// 도구 찾기가 쌓은 숨은 도구 선택을 세션에 적는다(원본 `appendDiscoveredBuiltinToolSelection`).
fn write_tool_selections(session: &mut Option<SessionManager>, toolset: &ToolSet) {
    for selected in toolset.take_pending() {
        if let Some(s) = session.as_mut()
            && let Err(e) = s.append_raw_entry("discovered_builtin_tool_selection", vec![("selectedToolNames", json!(selected))])
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }
    // MCP 도구 선택은 따로 적는다(원본 `appendMCPToolSelection`).
    for selected in toolset.take_pending_mcp() {
        if let Some(s) = session.as_mut()
            && let Err(e) = s.append_raw_entry("mcp_tool_selection", vec![("selectedToolNames", json!(selected))])
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }
}

impl Runtime {
    /// 활성·숨은 도구를 모두 같은 함수로 감싼다(호스트의 허락 검사).
    /// 호스트의 steering 줄을 건다. 루프는 이 줄을 먼저, 그다음 skill-prompt 줄을 비운다.
    pub fn set_steering(&mut self, steering: QueueFn) {
        *self.host_steering.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(steering);
    }

    pub fn map_tools(&mut self, wrap: impl Fn(Arc<dyn AgentTool>) -> Arc<dyn AgentTool>) {
        self.cfg.tools = std::mem::take(&mut self.cfg.tools).into_iter().map(&wrap).collect();
        self.toolset.map(wrap);
    }

    /// 도구와 시스템 프롬프트를 조립하고 세션의 시작 엔트리를 적는다. `emit_message_updates`면 스트리밍 중 이벤트도 낸다.
    /// 모델이 정해져 있는가(원본 `session.model !== undefined`). 모델 없이 연 대화형 세션은 `/model`로 고르기 전까지 거짓이다.
    pub fn has_model(&self) -> bool {
        !self.cfg.model.id.is_empty()
    }

    pub fn start(selection: Selection, args: &Args, paths: &Paths, cwd: &Path, emit_message_updates: bool) -> Runtime {
        Self::start_with(selection, args, paths, cwd, emit_message_updates, None)
    }

    /// 하위 에이전트 세션을 시작한다(원본 `task/executor.ts`의 `createAgentSession`): 같은 도구 조립에 역할 블록·`irc`·`yield`가 붙는다.
    pub fn start_child(selection: Selection, paths: &Paths, cwd: &Path, spec: ChildSpec) -> Runtime {
        Self::start_with(selection, &Args::default(), paths, cwd, false, Some(spec))
    }

    fn start_with(selection: Selection, args: &Args, paths: &Paths, cwd: &Path, emit_message_updates: bool, child: Option<ChildSpec>) -> Runtime {
        let Selection { settings, mut session, resumed, model, effort, api_key, profiles: profiles_at_start, start_ref, start_thinking, mut session_level, registry, no_model, recovered, extensions: inherited_extensions } = selection;
        // 모델 없이 연 세션(원본 `session.model === undefined`)은 시작 엔트리를 적지 않는다. 모델을 고르면 그때 `model_change`가 적힌다.
        let has_model = !model.id.is_empty();
        // 원본 `main.ts` 2491: 이어받은 세션의 폴더(예: `--worktree` 세션)가 지금과 다르면 그 폴더에서 일한다. 하위 에이전트는 부모 폴더를 쓴다.
        let cwd: PathBuf = if child.is_none() { crate::launch_worktree::resumed_session_cwd(session.as_ref().and_then(|s| s.cwd()), cwd) } else { cwd.to_path_buf() };
        // 큰 이미지는 세션 파일에 `blob:sha256:` 참조로 적고 본문은 `<agent>/blobs`에 둔다(원본 `externalizeImageDataSync`). 이어받은 세션의 참조는 여기서 되살린다.
        if let Some(s) = session.as_mut() {
            s.set_blobs_dir(paths.blobs_dir());
        }
        // 이어받은 대화의 끝에 결과 없는 tool call이 남았으면 합성 결과를 붙인다(원본 `sdk/session.ts` `agent.replaceMessages(reconcileTrailingToolCalls(…))`).
        let history: Vec<Message> = gjc_session::session::reconcile_trailing_tool_calls(session.as_ref().map(|s| s.messages()).unwrap_or_default());
        // 하위 에이전트 세션의 시작 엔트리(실측 `parity/subagent_probe.py`): model_change → thinking_level_change → configured_model_chain(origin=subagent) → session_init.
        if let (Some(spec), Some(s)) = (&child, session.as_mut().filter(|s| s.entries().is_empty())) {
            spec.write_start(s, &model);
        }
        // 새 세션의 시작 엔트리(실측 순서): model_change → thinking_level_change. 이어서 `--mpreset`의 프로필 활성화(원본 `activateModelProfile`:
        // 기본 체인 → 임시 모델 → 기본 모델), 그다음 `--model`이면 기본 모델 재기록과 체인(`startup-override`).
        let mut fresh = false;
        if child.is_none() && has_model && let Some(s) = session.as_mut().filter(|s| s.entries().is_empty()) {
            fresh = true;
            let model_ref = start_ref.clone().unwrap_or_else(|| format!("{}/{}", model.provider, model.id));
            let level = start_thinking.map(|e| e.map_or("off", Effort::as_str));
            let written = s.append_model_change(&model_ref, None).and_then(|_| s.append_thinking_level_change(Some(level.unwrap_or("inherit"))));
            // 원본 `sdk/session.ts` 5698: 새 세션은 설정 `serviceTier`(`none` 제외)를 시작 엔트리로 남긴다.
            let written = written.and_then(|_| match settings.get_str("serviceTier").filter(|t| *t != "none") {
                Some(tier) => s.append_service_tier_change(Some(tier)).map(|_| ()),
                None => Ok(()),
            });
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
        // 이어받은 세션도 시작 프로필을 다시 켜며 같은 엔트리를 적는다(실측 session_recovery_probe restorable-*). 사라진 모델을 기본 프리셋으로
        // 되살린 세션은 그 프리셋의 런타임 바인딩만 깐다(원본 `runtimeBindingsOnly: hasRecoveredDefaultFallbackChain()`).
        let write_profiles = fresh || (resumed && child.is_none() && has_model);
        for (i, (ready, step_level)) in profiles_at_start.iter().enumerate().filter(|_| write_profiles) {
            if recovered && i == 0 {
                continue;
            }
            let Some(s) = session.as_mut() else { break };
            let ref_of = |m: &Model| format!("{}/{}", m.provider, m.id);
            let model_ref = ref_of(&ready.model);
            let written = s
                .append_raw_entry(
                    "configured_model_chain",
                    vec![
                        ("role", json!("default")),
                        ("entries", json!(ready.chain)),
                        ("origin", json!("profile-activation")),
                        ("identity", json!(ready.id)),
                        ("explicitHead", json!(true)),
                        ("cleared", json!(false)),
                    ],
                )
                .and_then(|_| s.append_model_change(&model_ref, Some("temporary")))
                .and_then(|_| note_session_level(s, &mut session_level, &ready.model, *step_level))
                .and_then(|_| s.append_model_change(&model_ref, Some("default")));
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
        if fresh
            && args.model.is_some()
            && let Some(s) = session.as_mut()
            && let Err(e) = s.append_model_change(&format!("{}/{}", model.provider, model.id), Some("default"))
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        // `--thinking`만 주고 `--model`이 없으면 원본은 현재 모델을 그 단계로 임시 고정한다(`main.ts` 766 `setModelTemporary(session.model, thinking)`).
        // 이어받은 세션에도 적는다(실측 session_recovery_probe resume-thinking-flag*).
        if write_profiles
            && args.model.is_none() && args.thinking.is_some()
            && let Some(s) = session.as_mut()
            && let Err(e) = s
                .append_model_change(&format!("{}/{}", model.provider, model.id), Some("temporary"))
                .and_then(|_| note_session_level(s, &mut session_level, &model, effort))
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        // 이어받은 세션에 `--model`을 주면 원본은 그 모델을 기본 role로 다시 적는다(실측 `parity/compaction_probe.py` cross:
        // 앞과 같은 모델이어도 적고, `--model` 없이 이으면 적지 않는다).
        if resumed
            && has_model
            && args.model.is_some()
            && let Some(s) = session.as_mut()
            && let Err(e) = s.append_model_change(&format!("{}/{}", model.provider, model.id), Some("default"))
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        // `--model`을 주면 원본은 기본 모델 체인을 두 번 적는다(`main.ts` `applyStartupModelProfilesWithPolicy`):
        // `setModelTemporary(…, {persistAsSessionDefault, cause: "startup-override"})`가 선택자에 실효 thinking 단계를 붙여 한 번,
        // 이어서 `setConfiguredModelChain("default", [선택자], "startup-override")`가 단계 없이 한 번(실측 `parity/out/orig-json`).
        if args.model.is_some()
            && has_model
            && let Some(s) = session.as_mut()
        {
            let model_ref = format!("{}/{}", model.provider, model.id);
            let level = start_thinking
                .map(|e| e.map_or("off", Effort::as_str).to_string())
                .or_else(|| model.thinking.as_ref().and_then(|t| t.default_level.clone()))
                // 원본 `this.thinkingLevel`: 모델에 맞춘 실효 단계(`clampThinkingLevelForModel`: 사고 조절을 받고 `thinking` 메타가 있는
                // 모델만 단계가 있다, 그 밖에는 없음).
                .or_else(|| (model.thinking.is_some() && gjc_ai::supports_reasoning_control(&model)).then(|| effort.map_or("off", Effort::as_str).to_string()));
            let written = s
                .append_raw_entry("configured_model_chain", startup_chain(model_selector(&model_ref, level.as_deref())))
                .and_then(|_| s.append_raw_entry("configured_model_chain", startup_chain(model_ref)));
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }

        // `modelRoles.default`(+레거시 `retry.fallbackChains` 꼬리)에서 읽은 설정 사슬(원본 `#defaultFallbackChain`의
        // settingsEntries). `--model`은 런타임 오버라이드로 사슬을 1항으로 덮으므로 빈 것으로 본다.
        let settings_entries = if args.model.is_some() { Vec::new() } else { settings.model_role_chain("default") };
        // 설정 사슬이 둘 이상이면 새 세션에 사슬 엔트리를 적는다(원본 `applyConfiguredProfiles`가
        // `setConfiguredModelChain("default", entries, "modelRoles")`으로 남기는 한 줄; 단일 항목은 적지 않는다, 실측).
        if fresh && settings_entries.len() > 1 && profiles_at_start.is_empty()
            && let Some(s) = session.as_mut()
            && let Err(e) = s.append_raw_entry(
                "configured_model_chain",
                vec![
                    ("role", json!("default")),
                    ("entries", json!(settings_entries)),
                    ("origin", json!("modelRoles")),
                    ("explicitHead", json!(true)),
                    ("cleared", json!(false)),
                ],
            )
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        // 관리형 폴백 사슬(원본 `#defaultFallbackChain`): 세션에 적힌 `configured_model_chain`이 먼저,
        // 없으면 설정 사슬, 그것도 없으면 지금 모델 하나.
        let mut fallback_entries = session.as_ref().map(|s| s.saved_default_models()).unwrap_or_default();
        if fallback_entries.is_empty() {
            fallback_entries = settings_entries;
        }
        if fallback_entries.is_empty() && has_model {
            fallback_entries.push(format!("{}/{}", model.provider, model.id));
        }
        let mut usage = [0u64; 4];
        for message in &history {
            if let Message::Assistant(a) = message {
                usage[0] += a.usage.input;
                usage[1] += a.usage.output;
                usage[2] += a.usage.cache_read;
                usage[3] += a.usage.cache_write;
            }
        }
        let goal = GoalHandle::new(usage);
        let session_id = session.as_ref().map_or_else(SessionManager::new_session_id, |s| s.session_id().to_string());
        // 원본 `--no-session`도 메모리 세션 관리자의 헤더를 가진다: json 출력은 첫 줄에 그것을 낸다(실측).
        let anonymous_header = session.is_none().then(|| {
            json!({
                "type": "session",
                "version": 5,
                "starredPatchVersion": 1,
                "id": session_id,
                "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "cwd": cwd.to_string_lossy(),
            })
        });
        let scope = Arc::new(SessionScope::new(session_id.clone()));
        // 마스터 문맥은 프로세스당 하나(원본 `createMasterModeContext`). 소유 세션 id는 처음 세션의 id로 고정되고 이후 세션 전환도 그대로다.
        let master: Option<Arc<crate::master::Master>> = (child.is_none() && args.master).then(|| {
            let master = Arc::new(crate::master::Master::new(args.master_scope.as_deref().unwrap_or("repo"), &session_id));
            scope.set_extension(
                gjc_tools::bash::MASTER_ENV_KEY,
                Arc::new(gjc_tools::bash::MasterEnv { capability: master.capability().to_string(), owner_session_id: master.owner_session_id.clone() }),
            );
            // 원본 `#runDirectMasterSpawn`: strict `gjc sdk spawn`은 셸 없이 이 프로세스에서 실행한다.
            let agent_dir = paths.agent_dir().to_path_buf();
            scope.set_extension(
                gjc_tools::bash::DIRECT_SPAWN_KEY,
                Arc::new(gjc_tools::bash::DirectSpawn(Arc::new(move |tokens, cwd, master| crate::sdk_spawn::direct_run(tokens, cwd, master, agent_dir.clone())))),
            );
            master
        });
        // 자식 세션의 bash 제한(원본 `createAgentSession`의 `bashAllowedPrefixes`·`bashRestrictionProfile`).
        if let Some(spec) = &child {
            scope.set_bash_restriction(spec.bash_restriction.clone());
        }
        let plan = PlanHandle::new(scope.clone());
        let asks = Arc::new(crate::ask::PendingAsks::new(&session_id));
        let pty = Arc::new(gjc_tools::pty::BashPtyBridge::new());
        scope.set_extension(gjc_tools::pty::EXTENSION_KEY, pty.clone());
        let user_message_signal = Arc::new(gjc_tools::job::UserMessageSignal::new());
        scope.set_extension(gjc_tools::job::USER_MESSAGE_SIGNAL_KEY, user_message_signal.clone());
        // 원본 시스템 프롬프트 준비(`system-prompt.ts` 706~727): 훑기가 5초 안에 끝나지 않으면 빈 트리로 가고 한 줄 경고를 낸다.
        let tree = gjc_session::workspace_tree::build_with_deadline(&cwd, gjc_session::workspace_tree::SCAN_TIMEOUT).unwrap_or_else(|| {
            if child.is_none() {
                eprintln!(
                    "Warning: system prompt preparation steps timed out after {}ms (buildWorkspaceTree); using minimal fallback for those steps.",
                    gjc_session::workspace_tree::SCAN_TIMEOUT.as_millis()
                );
            }
            Default::default()
        });
        let mode = DiscoveryMode::from_settings(&settings, args.mcp_config.is_some() && child.is_none());
        // MCP 서버에 붙는다(원본 `discoverAndConnect`). 시스템 프롬프트의 도구 목록에 `서버/도구` 라벨이 들어가야 해서 프롬프트 바탕보다 먼저 한다.
        let mcp: Option<crate::mcp::McpSession> = if child.is_none() && !args.no_tools && !args.no_mcp { crate::mcp::start(paths, &settings, &cwd, mode, args.tools.as_deref(), session.as_ref().and_then(restored_mcp_selection), args.mcp_config.as_deref().map(Path::new)) } else { None };
        // 위임 정책(원본 `resolveEagerTaskDelegation`): 일꾼 역할이 `default`와 다른 공급자로 못 박혀 있으면 `task`가 처음부터 활성이고 위임 지시문이 켜진다.
        // 시작 때의 `default` 역할은 `--model`이 깐 값이 설정보다 앞선다.
        let cli_default_role = (args.model.is_some() && has_model).then(|| format!("{}/{}", model.provider, model.id));
        let eager = {
            let default_chain = match &cli_default_role {
                Some(role) => vec![role.clone()],
                None => subagent::model::normalize_selector_value(settings.get("modelRoles").and_then(|r| r.get("default"))),
            };
            subagent::model::eager_tasks(&settings, &default_chain, &subagent::model::effective_overrides(&settings, None))
        };
        let live = Arc::new(LiveConfig::default());
        let (move_tx, move_rx) = tokio::sync::mpsc::unbounded_channel::<MoveRequest>();
        let (renames, rename_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let move_gate = Arc::new(MoveGate::new(&cwd, move_tx));
        // 규칙 발견·분류(원본 `discoverTtsrRules`). `rule://`이 읽는 활성 규칙은 최상위 세션만 갱신한다(원본: `parentTaskPrefix`가 없을 때만 `setActiveRules`).
        let (rule_buckets, ttsr_manager, _rule_warnings) = gjc_session::rules::load_buckets(paths, &settings, &cwd, args.no_rules);
        if child.is_none() {
            gjc_tools::rules::set_active_rules(rule_buckets.active());
        }
        let ttsr = crate::ttsr_runtime::TtsrState::new(ttsr_manager, cwd.clone());
        let (context_files, config_warnings) = gjc_session::context_files::discover(&gjc_session::capability::LoadCtx::new(paths, &cwd, Some(&settings)));
        // JS/TS 확장(원본 `discoverAndLoadExtensions`): 사용자 `<agentDir>/extensions`와 전역 설정 `extensions`만 싣는다.
        // 등록 도구가 프롬프트 도구 목록에 들어가야 해서 프롬프트 바탕보다 먼저 한다.
        let extensions = if let Some(inherited) = inherited_extensions {
            inherited
        } else {
            let strings = |v: Option<&serde_json::Value>| -> Vec<String> { v.and_then(serde_json::Value::as_array).map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()).unwrap_or_default() };
            let configured = strings(settings.global_layer().get("extensions"));
            let disabled = strings(settings.get("disabledExtensions"));
            let meta = match &child {
                Some(spec) => crate::extension::SessionMeta { kind: "sub", task_depth: 1, current_agent_type: Some(spec.agent.clone()) },
                None => crate::extension::SessionMeta::main(),
            };
            let extensions = Arc::new(crate::extension::Extensions::start(paths.agent_dir(), &cwd, paths.home(), &configured, &disabled, false, meta, &[]));
            let model_value = has_model.then(|| crate::extension::model_json(&model));
            extensions.set_session(&session_id, model_value, Vec::new());
            extensions
        };
        // 확장 `sendMessage`는 이 세션의 작업 장부로 간다(세션을 갈아타면 새 장부로 다시 잇는다).
        extensions.bind_jobs(scope.jobs().clone());
        let extension_tools: Vec<Arc<dyn AgentTool>> = extensions
            .tools
            .iter()
            // 최상위 세션의 도구 스키마에는 `_i` 의도 칸이 맨 앞에 붙는다(원본 `injectIntentIntoSchema`; 하위 에이전트에는 없다).
            .map(|t| crate::extension::tool::ExtensionTool::new(t.name.clone(), t.description.clone(), if child.is_none() { gjc_mcp::schema::inject_intent(&t.parameters) } else { t.parameters.clone() }, extensions.clone()))
            .collect();
        let prompt_base = PromptBase {
            cwd: cwd.clone(),
            home: paths.home().to_path_buf(),
            context_files: context_files.clone(),
            agents_md_files: tree.agents_md_files.clone(),
            rules: rule_buckets.rulebook.iter().map(|r| gjc_session::prompt::PromptRule { name: r.name.clone(), description: r.description.clone(), globs: r.globs.clone().unwrap_or_default() }).collect(),
            always_apply_rules: rule_buckets.always_apply.iter().map(|r| gjc_session::prompt::AlwaysApplyRule { name: r.name.clone(), content: r.content.clone(), path: r.path.clone() }).collect(),
            environment: gjc_session::prompt::detect_environment(gjc_session::prompt::detect_gpu(&gpu_cache_path(paths))),
            // 하위 에이전트의 도구에는 `_i` 의도 필드가 없다(원본 실측: 자식 요청의 스키마).
            intent_field: if child.is_some() { String::new() } else { INTENT_FIELD.into() },
            tool_labels: TOOL_LABELS
                .iter()
                .chain(subagent::tools::LABELS.iter())
                .map(|(n, l)| ((*n).to_string(), (*l).to_string()))
                .chain(mcp.iter().flat_map(|m| m.labels()))
                .chain(extensions.tools.iter().filter(|t| !t.label.is_empty()).map(|t| (t.name.clone(), t.label.clone())))
                .collect(),
            mcp_labels: Default::default(),
            custom_prompt: args.system_prompt.clone(),
            customization: gjc_session::prompt::load_system_prompt_customization(paths),
            append_prompt: match &args.append_system_prompt {
                Some(a) => gjc_session::prompt::resolve_prompt_input(a),
                None => crate::host::host_lifecycle::discover_append_system_prompt_file(paths.agent_dir())
                    .and_then(|p| crate::host::host_lifecycle::read_append_system_prompt_file(&p, None))
                    .or_else(|| gjc_session::prompt::load_user_append_system_prompt(paths)),
            },
            discovery_active: mode != DiscoveryMode::Off,
            subagent_block: child.as_ref().map(|c| c.prompt_block.clone()),
            master_appendix: master.is_some().then(|| crate::master::PROMPT.trim().to_string()),
            eager_tasks: std::sync::atomic::AtomicBool::new(eager),
        };
        let toolset = ToolSet::new(live.clone(), prompt_base, mode);
        let skill_queue = SkillPromptQueue::new();
        skill_queue.set_session_id(Some(session_id.clone()));
        let workflow = crate::workflow_state::Store::new(&cwd, &session_id);
        let extension_tools: Vec<Arc<dyn AgentTool>> = extension_tools
            .into_iter()
            .map(|t| crate::ask::guard_tool_for_ultragoal_ask(t, workflow.clone(), Some(paths.agent_dir().to_path_buf())))
            .collect();
        let session_file = session.as_ref().filter(|s| !s.is_memory()).map(|s| s.file().to_path_buf());
        let sidecar = crate::sidecar::BackgroundSidecar::new(crate::sidecar::Sidecar::new(&cwd, &session_id, session_file.as_deref(), paths.config_root()));
        let workflow_hooks = crate::workflow_state::Hooks::new(workflow.clone(), toolset.clone());
        skill_queue.set_hooks(workflow_hooks.clone(), crate::workflow_state::SETTLE);
        let skill_env = SkillEnv::new(&cwd, paths.agent_dir(), paths.home())
            .with_config_dir_name(paths.config_dir_name())
            .with_policy(SkillPolicy::from_settings(settings.raw(), settings.global_layer()))
            .with_bridge(skill_queue.clone());
        let host_steering: Arc<std::sync::Mutex<Option<QueueFn>>> = Arc::default();
        let goal_steer: Arc<std::sync::Mutex<Vec<Message>>> = Arc::default();
        // 최상위 세션만 하위 에이전트 장부를 쥔다. `irc`로 받은 글은 이 세션(또는 자식)의 steering 줄로 들어온다.
        let startup_default = (args.model.is_some() && has_model).then(|| format!("{}/{}", model.provider, model.id));
        let subagents: Option<Arc<subagent::Hub>> = child.is_none().then(subagent::Hub::new);
        let irc_inbox = child.as_ref().map(|c| c.inbox.clone()).or_else(|| subagents.as_ref().map(|h| h.main_inbox()));
        let steering: QueueFn = {
            let (host, queue, reminder_scope, goal_steer, ext, user_sig) = (host_steering.clone(), skill_queue.clone(), scope.clone(), goal_steer.clone(), extensions.clone(), user_message_signal.clone());
            Arc::new(move || {
                let host = host.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                let mut taken = host.map(|f| f()).unwrap_or_default();
                if !taken.is_empty() {
                    user_sig.notify_steering();
                }
                // 확장 `sendMessage({deliverAs: "steer"})`(원본 `agent.steer`).
                taken.append(&mut ext.take_steers());
                taken.append(&mut goal_steer.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                let base = now_ms();
                taken.extend(queue.drain().into_iter().enumerate().map(|(i, p)| skill_prompt_message(p, base + i as u64)));
                // 도구가 쌓은 steer 알림(`resolve-reminder`)은 모델에 사용자 메시지로 가고 화면에는 나오지 않는다.
                taken.extend(reminder_scope.take_reminders().into_iter().enumerate().map(|(i, r)| reminder_message(r, base + 1000 + i as u64)));
                if let Some(inbox) = &irc_inbox {
                    taken.extend(subagent::drain_irc(inbox));
                }
                taken
            })
        };
        // 원본 `resolveEditMode`의 입력: 설정(`edit.*`·`readHashLines`·`readLineNumbers`)과 현재 모델(`공급자/id`).
        let edit_mode = gjc_tools::EditModeContext::new(edit_settings(&settings), Some(format!("{}/{}", model.provider, model.id)));
        let spill = spill_config(&settings);
        let (todo, todo_tool) = gjc_tools::shared_todo_write(session_file.is_some());
        let tools: Vec<Arc<dyn AgentTool>> = if let Some(spec) = &child {
            // 하위 에이전트: 같은 도구 조립에서 숨은 도구·`move_session`·`ask`가 빠지고 `irc`·`yield`·`report_metric`이 붙는다.
            let mut all = gjc_tools::builtin_tools_with_config(edit_mode.clone(), bash_tool(&settings), spill.clone()).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(1)
            });
            all.push(GoalTool::shared(goal.clone()));
            all.push(gjc_tools::SearchToolBm25Tool::shared(toolset.clone()));
            if settings.get_bool("skill.enabled") != Some(false) {
                all.push(gjc_tools::skill::SkillDiscoveryTool::shared(skill_env.clone()));
            }
            all.push(gjc_tools::skill::SkillTool::shared(skill_env.clone()));
            all.push(crate::plan::ResolveTool::shared(plan.clone()));
            if settings.get_bool("web_search.enabled") != Some(false) {
                all.push(gjc_tools::meta::WithMetaNotice::wrap(gjc_tools::web_search::WebSearchTool::shared(web_search_settings(&settings), Some(web_search_model(&model, api_key.as_deref())))));
            }
            if settings.get_bool("browser.enabled") != Some(false) {
                all.push(gjc_tools::meta::WithMetaNotice::wrap(gjc_tools::BrowserTool::shared(settings.get_bool("browser.headless").unwrap_or(true))));
            }
            all.extend(spec.extra_tools.iter().cloned());
            all.extend(extension_tools.iter().cloned());
            // 워크플로 변경 가드(원본 `#wrapToolForWorkflowMutationGuard`): 변경 도구·`debug` 실행 앞에 가드를 둔다.
            let all = spec.select_tools(gjc_tools::workflow_guard::guard_tool_list(all, edit_mode.clone()));
            edit_mode.set_has_edit_tool(all.iter().any(|t| t.name() == "edit"));
            toolset.install(all, Vec::new(), &[]);
            toolset.active()
        } else if args.no_tools {
            toolset.install(Vec::new(), Vec::new(), &[]);
            Vec::new()
        } else {
            let mut all = gjc_tools::builtin_tools_with_config(edit_mode.clone(), bash_tool(&settings), spill.clone()).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(1)
            });
            // 원본은 `goal.enabled`(기본 켜짐)일 때 `goal` 도구를 늘 목록에 넣는다(실측 요청 도구 목록).
            all.push(GoalTool::shared(goal.clone()));
            // 도구 찾기는 `tools.discoveryMode`가 `off`가 아닐 때만 있다(원본 `SearchToolBm25Tool.createIf`).
            if mode != DiscoveryMode::Off {
                all.push(gjc_tools::SearchToolBm25Tool::shared(toolset.clone()));
            }
            // 원본은 최상위 세션(하위 에이전트·제한 프로필이 아닌)에만 `move_session`을 준다. 이 재구현은 늘 최상위 세션이다.
            // 원본 `skill_discovery`는 `skill.enabled`(기본 켜짐)일 때, `skill`은 현재 턴에 메시지를 끼울 통로가 있을 때(늘) 있다.
            if settings.get_bool("skill.enabled") != Some(false) {
                all.push(gjc_tools::skill::SkillDiscoveryTool::shared(skill_env.clone()));
            }
            all.push(gjc_tools::skill::SkillTool::shared(skill_env.clone()));
            // `--mcp-config`로 정확한 설정을 주면 이동 도구가 빠진다(원본 `sdk/session.ts` 3115 `explicitMcpConfigPath === undefined` 조건).
            if args.mcp_config.is_none() {
                all.push(gjc_tools::MoveSessionTool::shared(move_gate.clone()));
            }
            // 확장이 등록한 도구(원본: 내장 뒤 레지스트리에 올라간다).
            all.extend(extension_tools.iter().cloned());
            // 숨은 내장 도구는 `tools.discoveryMode`가 `all`일 때만 있다. `off`와 `mcp-only`에서는 내장 도구가 전부 활성이다(`mcp-only`는 MCP 도구만 찾기로 고른다).
            let all_visible = mode != DiscoveryMode::All;
            let todo_enabled = settings.get_bool("todo.enabled").unwrap_or(true);
            let mut hidden: Vec<Arc<dyn AgentTool>> = Vec::new();
            match &args.tools {
                // `--tools`로 이름을 주면 그 도구만이고, 원본은 `goal`을 늘 더한다. 요청한 숨은 도구는 바로 활성이다.
                Some(names) => {
                    let asked = |t: &Arc<dyn AgentTool>| names.iter().any(|n| n.trim().eq_ignore_ascii_case(t.name()));
                    all.retain(|t| t.name() == "goal" || asked(t));
                    if todo_enabled && asked(&todo_tool) {
                        all.push(todo_tool);
                    }
                }
                // 숨은 도구: 도구 찾기가 켜져 있으면 `search_tool_bm25`가 찾을 때까지 숨고, 꺼져 있으면 처음부터 활성이다.
                None if todo_enabled => {
                    if all_visible { all.push(todo_tool) } else { hidden.push(todo_tool) }
                }
                None => {}
            }
            // 숨은 `resolve` 도구는 계획 모드의 승인 요청에 쓴다. 원본은 기본 도구 목록 맨 끝에 늘 붙인다(print도 같다).
            // `--tools`로 이름을 주면 활성 목록에 `resolve`가 없다(`createTools`가 요청 목록에서 빼고 숨은 도구로만 붙인다.
            // 실측 `--tools read,find` → read·find·goal, `resolve`를 직접 적어도 마찬가지).
            if args.tools.is_none() {
                all.push(crate::plan::ResolveTool::shared(plan.clone()));
            }
            // 숨은 `ask`: 원본 `descriptors.ts`는 UI나 워크플로 게이트가 있으면 만든다(호스트·print 모두 해당). 숨은 도구 가운데 맨 앞이다(실측 활성화 차례).
            let workflow_store = workflow.clone();
            let recorder_store = workflow.clone();
            let recorder: crate::ask::RecordFn = Arc::new(move |input| {
                // 원본 `ask.ts`: 기록이 끝나면(`then`) 적힌 상태로 HUD를 한 번 더 맞춘다.
                crate::workflow_state::di_record::record_answer(&recorder_store, input)?;
                crate::workflow_state::di_record::sync_hud_from_persisted(&recorder_store);
                Ok(())
            });
            let ask = crate::ask::AskTool::shared_with_stage(asks.clone(), Arc::new(move || workflow_store.deep_interview_ask_stage()), Some(recorder), Some(workflow.clone()));
            match &args.tools {
                Some(names) => {
                    if names.iter().any(|n| n.trim().eq_ignore_ascii_case("ask")) {
                        all.push(ask);
                    }
                }
                None if all_visible => all.push(ask),
                None => hidden.insert(0, ask),
            }
            // 숨은 `ast_grep`·`ast_edit`: 원본 레지스트리에서 `edit` 다음, `ask` 앞이다. `astGrep.enabled`·`astEdit.enabled`(기본 켜짐)가 꺼지면 도구가 없고,
            // `--tools search`·`--tools edit`는 켜진 쪽의 AST 도구를 함께 받는다(원본 `createTools`).
            {
                let ast_tools: Vec<Arc<dyn AgentTool>> = vec![
                    Arc::new(gjc_tools::AstGrepTool::new(settings.get_bool("astGrep.enabled").unwrap_or(true), Some(edit_mode.clone()))),
                    Arc::new(gjc_tools::AstEditTool::new(settings.get_bool("astEdit.enabled").unwrap_or(true), Some(edit_mode.clone()))),
                ];
                for (i, tool) in ast_tools.into_iter().enumerate() {
                    let enabled = settings.get_bool(if i == 0 { "astGrep.enabled" } else { "astEdit.enabled" }).unwrap_or(true);
                    if !enabled {
                        continue;
                    }
                    match &args.tools {
                        Some(names) => {
                            let carrier = if i == 0 { "search" } else { "edit" };
                            if names.iter().any(|n| n.trim().eq_ignore_ascii_case(tool.name()) || n.trim().eq_ignore_ascii_case(carrier)) {
                                all.push(tool);
                            }
                        }
                        None if all_visible => all.push(tool),
                        None => hidden.insert(i, tool),
                    }
                }
            }
            // 숨은 `job`·`monitor`·`cron`: 원본 레지스트리 순서(`job, monitor, cron`)로 `todo_write` 앞에 둔다. `cron`은 `CLAUDE_CODE_DISABLE_CRON=1`이면 없다.
            let mut background: Vec<Arc<dyn AgentTool>> = vec![
                Arc::new(gjc_tools::job::JobTool::new(gjc_tools::job::parse_wait_duration_ms(settings.get_str("async.pollWaitDuration")))),
                Arc::new(gjc_tools::monitor::MonitorTool::with_output_budget(bash_output_budget(&settings).0, bash_output_budget(&settings).1)),
            ];
            if std::env::var("CLAUDE_CODE_DISABLE_CRON").map_or(true, |v| v != "1") {
                let cron = Arc::new(gjc_tools::cron::CronTool::new());
                // `/monitors` 오버레이가 같은 장부를 읽고 지우게 세션 스코프 확장으로 둔다.
                scope.set_extension(gjc_tools::cron::EXTENSION_KEY, Arc::new(cron.registry()));
                background.push(cron);
            }
            match &args.tools {
                Some(names) => all.extend(background.into_iter().filter(|t| names.iter().any(|n| n.trim().eq_ignore_ascii_case(t.name())))),
                None if all_visible => all.extend(background),
                None => {
                    let at = hidden.iter().position(|t| t.name() == "todo_write").unwrap_or(hidden.len());
                    hidden.splice(at..at, background);
                }
            }
            // 숨은 `bisect`·`ssh`·`recipe`·`telegram_send`: 원본 레지스트리 순서에 맞춰 이웃 도구 곁에 둔다(`bisect, ssh`는 `ask` 다음, `recipe`는 `cron` 다음, `telegram_send`는 `todo_write` 다음).
            // 원본은 `recipe.enabled`가 꺼졌거나 호스트·텔레그램이 없으면 도구를 만들지 못하고 처음 쓸 때 `Tool "<name>" failed to load`로 실패한다. 각 도구가 그렇게 한다.
            {
                let wrap = gjc_tools::meta::WithMetaNotice::wrap;
                let telegram_on = gjc_tools::telegram_send::telegram_effectively_enabled(settings.global_layer());
                let recipe_on = settings.get_bool("recipe.enabled").unwrap_or(true);
                let debug_on = settings.get_bool("debug.enabled").unwrap_or(true);
                let eval_backends = gjc_tools::eval::Backends { py: settings.get_bool("eval.py").unwrap_or(true), js: settings.get_bool("eval.js").unwrap_or(true) };
                let (eval_js, eval_py) = (Arc::new(gjc_tools::eval_js::JsBackend::default()), Arc::new(gjc_tools::eval_py_exec::PyBackend::new(paths.agent_dir().join("python-env"))));
                let tool_lookup: gjc_tools::eval_bridge::ToolLookup = {
                    let weak = Arc::downgrade(&toolset);
                    Arc::new(move |name: &str| weak.upgrade().and_then(|t| t.find_validated(name)))
                };
                let eval_on = eval_backends.py || eval_backends.js;
                let recipe = Arc::new(gjc_tools::RecipeTool::new(recipe_on));
                // `--tools`로 이름을 준 도구는 숨지 않고 바로 만들어진다. 원본은 그때 `createIf`·`loadSshTool`이 `null`이면 목록에서 뺀다
                // (실측 `--tools …,ssh,recipe,telegram_send` → 호스트·실행기·텔레그램이 없으면 셋 다 없다).
                let loadable = |name: &str| match name {
                    "ssh" => !gjc_tools::ssh_config::load_hosts(&cwd, paths.agent_dir(), paths.home()).0.is_empty(),
                    "telegram_send" => telegram_on,
                    "recipe" => recipe.preload(&cwd),
                    _ => true,
                };
                let placed: Vec<(Arc<dyn AgentTool>, &str, bool)> = vec![
                    (wrap(Arc::new(gjc_tools::DebugTool::new(debug_on))), "job", false),
                    (wrap(Arc::new(gjc_tools::BisectTool)), "job", false),
                    (wrap(Arc::new(gjc_tools::EvalTool::new(tool_lookup.clone(), eval_js.clone(), eval_py.clone(), eval_backends, session_file.clone()).with_scoped_lookup(ttsr.scoped_tool_lookup(toolset.clone())))), "job", false),
                    (wrap(Arc::new(gjc_tools::PythonTool::new(eval_py.clone(), tool_lookup.clone(), session_file.clone()))), "job", false),
                    (wrap(gjc_tools::SshTool::shared(paths.config_root().to_path_buf(), paths.agent_dir().to_path_buf(), paths.home().to_path_buf())), "job", false),
                    // 원본 `lsp.enabled`(기본 켜짐)가 꺼지면 도구가 레지스트리에 없다.
                    (wrap(gjc_tools::LspTool::shared(paths.config_root().join("agent"), paths.home().to_path_buf())), "job", false),
                    (wrap(gjc_tools::BrowserTool::shared(settings.get_bool("browser.headless").unwrap_or(true))), "job", false),
                    (wrap(recipe.clone()), "cron", true),
                    (wrap(Arc::new(gjc_tools::TelegramSendTool::new(telegram_on))), "todo_write", true),
                ];
                // 원본 `--no-lsp` → `enableLsp=false`(`main.ts` 1715): `lsp` 도구가 레지스트리에서 빠지고(`lsp/index.ts` 1144) write·edit의 LSP 쓰기 통과도 꺼진다.
                let lsp_on = settings.get_bool("lsp.enabled").unwrap_or(true) && !(args.no_lsp || child.as_ref().is_some_and(|c| c.no_lsp));
                let browser_on = settings.get_bool("browser.enabled").unwrap_or(true);
                // 원본 `tools/write.ts` 232-237: write 도구의 LSP 쓰기 통과는 `lsp.formatOnWrite`·`lsp.diagnosticsOnWrite`를 따르고, 하위 에이전트는 `task.enableLsp`(기본 꺼짐)가 켜져야 쓴다.
                // 하위 에이전트는 부모의 `enableLsp`와 `task.enableLsp`가 둘 다 켜져야 쓴다(`task/index.ts` 1862). `--no-lsp`는 `lsp` 도구도 자식에게서 뺀다.
                let no_lsp = args.no_lsp || child.as_ref().is_some_and(|c| c.no_lsp);
                let session_lsp = !no_lsp && child.as_ref().is_none_or(|_| settings.get_bool("task.enableLsp").unwrap_or(false));
                if session_lsp {
                    gjc_tools::lsp::writethrough::install(&scope, paths.config_root().join("agent"), paths.home().to_path_buf(), settings.get_bool("lsp.formatOnWrite").unwrap_or(false), settings.get_bool("lsp.diagnosticsOnWrite").unwrap_or(true));
                }
                let mut bisect_ssh_at: Option<usize> = None;
                for (tool, near, after) in placed.into_iter().filter(|(t, _, _)| (lsp_on || t.name() != "lsp") && (browser_on || t.name() != "browser") && (eval_on || !matches!(t.name(), "eval" | "python"))) {
                    match &args.tools {
                        Some(names) => {
                            if names.iter().any(|n| n.trim().eq_ignore_ascii_case(tool.name())) && loadable(tool.name()) {
                                all.push(tool);
                            }
                        }
                        None if all_visible => all.push(tool),
                        None => {
                            let found = hidden.iter().position(|t| t.name() == near);
                            let at = match (tool.name(), found) {
                                ("eval" | "python" | "ssh" | "lsp" | "browser", _) if bisect_ssh_at.is_some() => bisect_ssh_at.unwrap_or(0) + 1,
                                (_, Some(i)) => i + usize::from(after),
                                ("recipe", None) => hidden.iter().position(|t| t.name() == "todo_write").unwrap_or(hidden.len()),
                                (_, None) => hidden.len(),
                            };
                            if matches!(tool.name(), "bisect" | "eval" | "python" | "ssh" | "lsp" | "browser") {
                                bisect_ssh_at = Some(at);
                            }
                            hidden.insert(at, tool);
                        }
                    }
                }
            }
            // 숨은 `task`·`subagent`·`irc`: 원본 레지스트리 순서(`… task, subagent, job, …, recipe, irc, todo_write`)에 맞춰 `job` 앞과 `todo_write` 앞에 둔다.
            if let Some(hub) = &subagents {
                let tools: Vec<Arc<dyn AgentTool>> = vec![subagent::tools::TaskTool::shared(hub.clone()), subagent::tools::SubagentTool::shared(hub.clone()), subagent::tools::IrcTool::shared(hub.clone(), subagent::MAIN_AGENT_ID)];
                for tool in tools {
                    match &args.tools {
                        Some(names) => {
                            if names.iter().any(|n| n.trim().eq_ignore_ascii_case(tool.name())) {
                                all.push(tool);
                            }
                        }
                        None if all_visible || (eager && tool.name() == "task") => all.push(tool),
                        None => {
                            let before = if tool.name() == "irc" { "todo_write" } else { "job" };
                            let at = hidden.iter().position(|t| t.name() == before).unwrap_or(hidden.len());
                            hidden.insert(at, tool);
                        }
                    }
                }
            }
            // 숨은 `web_search`: 원본 레지스트리 순서(`todo_write, web_search, … telegram_send`)에 맞춰 `todo_write` 바로 뒤에 둔다. `web_search.enabled`가 꺼지면 도구가 없다(`descriptors.ts`).
            if settings.get_bool("web_search.enabled") != Some(false) {
                let tool = gjc_tools::meta::WithMetaNotice::wrap(gjc_tools::web_search::WebSearchTool::shared(web_search_settings(&settings), Some(web_search_model(&model, api_key.as_deref()))));
                match &args.tools {
                    Some(names) => {
                        if names.iter().any(|n| n.trim().eq_ignore_ascii_case("web_search")) {
                            all.push(tool);
                        }
                    }
                    None if all_visible => all.push(tool),
                    None => {
                        let at = hidden.iter().position(|t| t.name() == "todo_write").map_or(hidden.len(), |i| i + 1);
                        hidden.insert(at, tool);
                    }
                }
            }
            // MCP 도구를 더한다(서버에는 위에서 붙었다): 찾기가 꺼져 있으면 모두 활성, 켜져 있으면 선택 정책에 따라 활성·숨은 도구로 나뉜다.
            if let Some(mcp) = &mcp {
                let (active, hidden_mcp) = mcp.install(&toolset);
                mcp.attach(&toolset);
                all.extend(active);
                hidden.extend(hidden_mcp);
            }
            if all_visible {
                // 숨은 내장 도구가 없으면 도구 전부가 레지스트리 순서로 활성이다. `ssh`·`recipe`·`telegram_send`는 처음엔 꺼져 있는 도구라(원본 `defaultInactive`) `--tools`로 부르지 않으면 빠진다.
                if args.tools.is_none() && mode == DiscoveryMode::Off {
                    all.retain(|t| !matches!(t.name(), "ssh" | "recipe" | "telegram_send"));
                }
                all.sort_by_key(|t| crate::toolset::REGISTRY_ORDER.iter().position(|n| *n == t.name()).unwrap_or(crate::toolset::REGISTRY_ORDER.len()));
            } else {
                // 위임 정책이 켜져 처음부터 활성인 `task`는 `search` 바로 뒤에 선다(원본 실측: `read, bash, edit, find, search, task, search_tool_bm25, …`).
                let key = |n: &str| if n == "task" { TOOL_ORDER.iter().position(|o| *o == "search").map_or(TOOL_ORDER.len() * 2, |i| i * 2 + 1) } else { TOOL_ORDER.iter().position(|o| *o == n).map_or(TOOL_ORDER.len() * 2, |i| i * 2) };
                all.sort_by_key(|t| key(t.name()));
            }
            // `--tools`로 이름을 주면 활성 목록은 사용자가 준 차례(`goal`은 맨 끝에 더한 이름)를 따른다(`sdk/session.ts` 5260).
            // 도구 찾기가 `all`이면 기본 묶음(essential 도구·`DEFAULT_ESSENTIAL_TOOL_NAMES`)을 먼저, 나머지 찾기 도구를 뒤에 둔다
            // (5333-5366, 실측 `--tools find,todo_write,ask,read` → find, read, goal, todo_write, ask). `web_search`는 실측상 기본 묶음에 든다.
            // 기본 묶음 바꾸기(`tools.essentialOverride`)는 이 재구현에 없다.
            if let Some(names) = &args.tools {
                const BASELINE: [&str; 13] =
                    ["read", "bash", "edit", "write", "search", "find", "search_tool_bm25", "skill_discovery", "skill", "goal", "move_session", "report_issue", "web_search"];
                let split = mode == DiscoveryMode::All;
                let builtin = |n: &str| crate::toolset::REGISTRY_ORDER.contains(&n);
                let rank = |n: &str| names.iter().position(|m| m.trim().eq_ignore_ascii_case(n)).unwrap_or(if n == "goal" { names.len() } else { names.len() + 1 });
                all.sort_by_key(|t| (usize::from(split && builtin(t.name()) && !BASELINE.contains(&t.name())), rank(t.name())));
            }
            let restored = if args.tools.is_some() { Vec::new() } else { session.as_ref().map(restored_selection).unwrap_or_default() };
            // 원본 `session.hasEditTool`(도구 레지스트리에 `edit`가 있는가): 없으면 read·search가 해시 앵커를 붙이지 않는다(`--tools read` 실측).
            edit_mode.set_has_edit_tool(all.iter().chain(hidden.iter()).any(|t| t.name() == "edit"));
            // 워크플로 변경 가드(원본 `#wrapToolForWorkflowMutationGuard`): 활성·숨은 도구 모두 같은 검사를 거친다.
            let all = gjc_tools::workflow_guard::guard_tool_list(all, edit_mode.clone());
            let hidden = gjc_tools::workflow_guard::guard_tool_list(hidden, edit_mode.clone());
            toolset.install(all, hidden, &restored);
            toolset.active()
        };
        let system_prompt = toolset.system_prompt();
        if let (Some(spec), Some(s)) = (&child, session.as_mut()) {
            spec.write_init(s, &system_prompt, &tools);
        }
        // 턴 사이 유지보수는 이벤트를 받는 쪽(아래 루프)이 한다: 세션 파일을 쓰는 곳이 거기 하나이기 때문이다.
        // 루프는 요청을 보내고 답을 기다린다. 세션 파일이 없으면 유지보수를 하지 않는다(`maintain.rs` 미구현 목록).
        type MaintainRequest = (Vec<Message>, tokio::sync::oneshot::Sender<Maintenance>);
        let (maintain_tx, maintain_rx) = tokio::sync::mpsc::unbounded_channel::<MaintainRequest>();
        let maintain: Option<gjc_agent::MaintainFn> = session.as_ref().map(|_| {
            let hook: gjc_agent::MaintainFn = Arc::new(move |context| {
                let requests = maintain_tx.clone();
                Box::pin(async move {
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    if requests.send((context, reply)).is_err() {
                        return Maintenance::Failed("Context maintenance is unavailable: the session event consumer has stopped.".into());
                    }
                    answer.await.unwrap_or_else(|_| Maintenance::Failed("Context maintenance did not report an outcome.".into()))
                })
            });
            hook
        });
        let mut maintainer = Maintainer::new(CompactionSettings::from_settings(&settings));
        maintainer.set_context_promotion(settings.get_bool("contextPromotion.enabled").unwrap_or(false));
        // 요약 후보 사슬과 재시도 설정(원본은 압축할 때마다 `modelRoles.default`와 `retry.*`를 읽는다).
        maintainer.set_retry(gjc_ai::session_retry::RetrySettings::from_lookup(|k| settings.get(k).cloned()));
        if let Some(registry) = &registry {
            maintainer.set_compaction_registry(registry.clone());
        }
        maintainer.set_role_default(settings.model_role("default").map(str::to_string));
        maintainer.set_blobs_dir(paths.blobs_dir());
        maintainer.set_extensions(extensions.clone());
        maintainer.set_work({
            let (goal, todo, workflow) = (goal.clone(), todo.clone(), workflow.clone());
            Arc::new(move || {
                use crate::workflow_state::recovery;
                let goal = goal.state().map(|s| maintain::GoalSnapshot { objective: s.goal.objective.clone(), status: s.goal.status.as_str(), enabled: s.enabled });
                let phases = todo.phases_value();
                let open_todos: Vec<String> = phases
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.get("tasks").and_then(|t| t.as_array()))
                    .flatten()
                    .filter(|t| matches!(t.get("status").and_then(|s| s.as_str()), Some("pending" | "in_progress")))
                    .take(10)
                    .map(|t| t.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string())
                    .collect();
                let active_skills = recovery::compaction_active_skills(&workflow);
                // 원본: 멈춘 목표는 사람을 기다리는 끝이라 워크플로 계약을 투영하지 않는다.
                let paused = goal.as_ref().is_some_and(|g| g.status == "paused");
                let recovery = if paused { None } else { recovery::project(&workflow, &active_skills) };
                Work { goal, open_todos, queued: false, active_skills, recovery }
            })
        });

        if let Some(hub) = &subagents {
            hub.set_env(subagent::child::ChildEnv {
                paths: paths.clone(),
                cwd: cwd.clone(),
                settings: settings.clone(),
                model: model.clone(),
                api_key: api_key.clone(),
                artifacts_dir: session.as_ref().map(|s| s.artifacts_dir()),
                jobs: scope.jobs().clone(),
                no_lsp: args.no_lsp,
            });
        }
        // 사슬 항목이 둘 이상일 때만 관리형 폴백을 둔다(원본 `managedFallback = controller.chain.entries.length > 1`).
        let fallback = (fallback_entries.len() > 1).then(|| {
            Arc::new(std::sync::Mutex::new(FallbackRuntime {
                chain: gjc_ai::session_retry::FallbackChain::new(fallback_entries, settings.get_i64("fallback.maxAttempts").unwrap_or(3).max(1) as u32),
                circuits: gjc_ai::session_retry::SelectorCircuits::default(),
                provider_attempt_count: 0,
                provider_retry_max_attempts: None,
                exhausted_last_turn: false,
                escaped_managed_retries: 0,
                circuit_cooldown_ms: settings.get_i64("fallback.circuitCooldownMs").unwrap_or(60_000).max(0) as u64,
                circuit_max_cooldown_ms: settings.get_i64("fallback.circuitMaxCooldownMs").unwrap_or(1_800_000).max(0) as u64,
                revert_policy: settings.fallback_revert_policy().to_string(),
                session_id: session_id.clone(),
                registry: registry.clone(),
            }))
        });
        // 원본 `initialServiceTier`: 가지에 `service_tier_change`가 있으면 그 값(null 포함), 없으면 설정 `serviceTier`(`none`은 없음).
        let service_tier = match session.as_ref().and_then(SessionManager::saved_service_tier) {
            Some(saved) => saved,
            None => settings.get_str("serviceTier").filter(|t| *t != "none").map(str::to_string),
        };
        let client = gjc_ai::default_client();
        // 요청마다 키를 다시 푼다(원본 에이전트 루프의 요청별 `getApiKey`): OAuth 토큰이 긴 세션 중에 만료되면 갱신하고,
        // `/credential`로 바꾼 계정이 다음 요청부터 쓰인다. `--api-key`는 늘 이긴다(원본 런타임 키 우선).
        let key_registry = if args.api_key.is_some() { None } else { registry.clone() };
        let key_registry_for_rotation = key_registry.clone();
        let runtime_key_provider = args.api_key.is_some().then(|| model.provider.clone());
        let cfg = LoopConfig {
            emit_message_updates,
            options: StreamOptions {
                api_key,
                reasoning: effort,
                // 실측: 원본은 `--no-session`이어도 요청에 세션 id를 싣는다(`parity/out/wire`).
                // `--provider-session-id`는 공급자 쪽 세션 친화도 id를 대신 정한다(`sdk/session.ts` 2048 `options.providerSessionId ?? logicalSessionId`, 에이전트 루프 `sessionId: config.providerSessionId ?? config.sessionId`).
                session_id: Some(args.provider_session_id.clone().filter(|id| !id.is_empty()).unwrap_or(session_id)),
                // 원본의 세션은 늘 프로바이더 상태를 들고 다닌다. 이어 연 세션의 첫 요청은 저장된 출력 항목을 재생하지 않는다.
                provider_state: Some(gjc_core::ProviderSessionState::new()),
                http_400_dump_dir: Some(paths.http_400_dump_dir()),
                // 원본 `sdk/session.ts`의 retry 그룹 전달(명시가 없으면 프로바이더 기본).
                request_max_retries: settings.get_i64("retry.requestMaxRetries").map(|v| v.max(0) as u32),
                // 원본 세션은 retry 그룹 값을 늘 넘긴다(설정 기본값 5, `settings-schema.ts:1690`). 넘기지 않으면 공급자 기본(3)이 된다.
                stream_max_retries: Some(settings.get_i64("retry.streamMaxRetries").map_or(5, |v| v.max(0) as u32)),
                // 원본 `settings.has(...)` 갈래: 명시가 없으면 프로바이더 기본(env 포함)이 적용된다.
                stream_first_event_timeout_ms: settings.has_explicit("retry.streamFirstEventTimeoutMs")
                    .then(|| settings.get_i64("retry.streamFirstEventTimeoutMs").map(|v| v.max(0) as u64))
                    .flatten(),
                // 429 경계 래퍼의 상한(`maxRetryDelayMs`; 원본 `retrySettings.maxDelayMs` 그룹 병합값).
                max_retry_delay_ms: settings.get_i64("retry.maxDelayMs").map(|v| v.max(0) as u64),
                service_tier,
                // 원본 `sdk/session.ts` 5559 `hideThinkingSummary: settings.get("hideThinkingBlock")`.
                hide_thinking_summary: settings.get_bool("hideThinkingBlock").unwrap_or(false),
                ..Default::default()
            },
            system_prompt,
            tools,
            cwd: cwd.clone(),
            artifacts_dir: session.as_ref().map(|s| s.artifacts_dir()),
            // 원본 `convertToLlm`은 `debug`·`bisect` 도구 결과를 모델 경계에서 `<untrusted-content>`로 감싼다.
            stream_fn: Arc::new(move |m, c, o, cancel| {
                let refreshed = (!o.api_key_pinned).then(|| key_registry.as_ref().and_then(|r| r.api_key(m))).flatten().filter(|k| o.api_key.as_deref() != Some(k.as_str()));
                let rekeyed;
                let o = match refreshed {
                    Some(key) => {
                        rekeyed = StreamOptions { api_key: Some(key), ..o.clone() };
                        &rekeyed
                    }
                    None => o,
                };
                match gjc_tools::prompt_text::frame_untrusted_tool_results(c) {
                    Some(framed) => gjc_ai::stream(&client, m, &framed, o, cancel),
                    None => gjc_ai::stream(&client, m, c, o, cancel),
                }
            }),
            steering: Some(steering),
            follow_up: None,
            follow_up_after_turn_start: None,
            maintain,
            stream_guard: ttsr.has_rules().then(|| ttsr.guard()),
            before_tool_call: chain_before_hooks(ttsr.has_ast_rules().then(|| ttsr.before_hook()), extensions.before_hook()),
            after_tool_call: chain_after_hooks(extensions.after_hook(), ttsr.has_rules().then(|| ttsr.after_hook())),
            // 요청이 전송 경계에 닿을 때마다 사슬 시도를 충전한다(원본 `nextFallbackAttempt` → `onAttemptStarted`).
            on_model_attempt: fallback.clone().map(|fb| -> Arc<dyn Fn() + Send + Sync> {
                Arc::new(move || {
                    let mut f = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    f.chain.on_attempt_started();
                    f.provider_attempt_count = f.provider_attempt_count.saturating_add(1);
                })
            }),
            prompt_prefix: Some(Arc::default()),
            scope: Some(scope.clone()),
            live: Some(live.clone()),
            finish_tools: Some(Arc::default()),
            diagnostics: None,
            run_summary: Some(Arc::default()),
            loaded_tools: Some(Arc::default()),
            escaped_recovery: false,
            // 세션 호스트는 이스케이프 표지가 붙은 도구 호출의 임시 이벤트를 거절한다(원본 `AgentSession` 생성자).
            reject_escaped_provisional: true,
            on_event: extensions.observer(),
            model,
        };
        // 원본 `requestedToolNameSet`: 시작 때 레지스트리에 `ssh`가 있어야(호스트가 있어야) 하고, `--tools`를 줬으면 그 안에 있어야 한다.
        let ssh_allowed = !gjc_tools::ssh_config::load_hosts(&cwd, paths.agent_dir(), paths.home()).0.is_empty() && args.tools.as_ref().is_none_or(|names| names.iter().any(|n| n.eq_ignore_ascii_case("ssh")));
        let mut rt = Runtime {
            cfg,
            session,
            anonymous_header,
            history,
            maintainer,
            ttsr,
            config_warnings,
            config_error: registry.as_ref().and_then(|r| r.config_error()),
            startup_fallback: no_model,
            cli_default_role,
            maintain_rx,
            cwd,
            home: paths.home().to_path_buf(),
            tree,
            tree_at: None,
            tree_rescope: false,
            retained_volatile: None,
            injected_contexts: Vec::new(),
            handed_off: false,
            goal,
            plan,
            asks,
            pty,
            last_run_had_tools: false,
            paths: paths.clone(),
            toolset,
            mcp,
            edit_mode,
            todo,
            live,
            move_gate,
            move_rx,
            renames,
            rename_rx,
            skill_queue,
            host_steering,
            workflow,
            goal_steer,
            no_tools: args.no_tools,
            auto_continued: false,
            sidecar,
            di_continuations: 0,
            stop_reminders: 0,
            todo_reminder_count: 0,
            todo_reminder_run: false,
            todo_events: Vec::new(),
            title: crate::interactive::TitleState::new(args.model.clone()),
            lazy_session_flush: false,
            reminders: child.as_ref().map(|c| c.reminders.clone()).unwrap_or_default(),
            skip_yield_result: child.is_some(),
            subagent_hub: subagents.clone(),
            profile: None,
            startup_default,
            settings: settings.clone(),
            retry_attempt: 0,
            provider_retry_max_attempts: None,
            first_event_started_ms: None,
            retry_replay_dirty: false,
            retry_gate: Arc::default(),
            retry_auto_override: false,
            pending_retry: None,
            credential_registry: key_registry_for_rotation,
            retry_new_run: false,
            fallback: fallback.clone(),
            master,
            launch: LaunchFlags { runtime_key_provider, ..LaunchFlags::of(args) },
            ssh_allowed,
            fast_auto_disabled: Default::default(),
            extensions,
            ext_prompt: None,
        };
        // `/mcp`의 자동완성 면(원본 `getBuiltinSlashCommandsForSession`): 세션 제어 세션과 정확한 파일 세션이 보이는 하위 명령이 다르다.
        crate::interactive::slash::set_mcp_surface(match rt.mcp_controls() {
            McpControls::Session => crate::interactive::slash::McpSurface::Session,
            McpControls::Exact => crate::interactive::slash::McpSurface::Exact,
            McpControls::None => crate::interactive::slash::McpSurface::None,
        });
        // 이어 연 세션에서 워크플로가 진행 중이면 질문 도구가 이미 붙어 있어야 한다.
        workflow_hooks.restore();
        // `--mpreset`: 에이전트 역할 사슬을 세션에 깐다(원본 `activateModelProfile`의 `settings.override("task.agentModelOverrides", …)`).
        if let Some((ready, _)) = profiles_at_start.into_iter().next_back() {
            rt.set_profile_roles(Some(subagent::model::ProfileView { name: ready.id, agents: ready.roles.into_iter().collect() }), &ready.chain);
        }
        rt
    }

    /// 모델이 바뀐 뒤(원본 `#syncEditToolModeAfterModelChange`): edit 모드를 새 모델로 다시 해석하게 하고, edit 도구가 활성이면
    /// 시스템 프롬프트를 다시 만든다(모드가 바꾸는 도구 설명·와이어 이름이 거기 실린다). 도구 설명·스키마는 요청마다 도구에서 읽으므로 따로 고치지 않는다.
    pub fn sync_edit_mode_after_model_change(&mut self) {
        self.edit_mode.set_model(Some(format!("{}/{}", self.cfg.model.provider, self.cfg.model.id)));
        if self.cfg.tools.iter().any(|t| t.name() == "edit") {
            let system_prompt = self.toolset.rebuild_prompt();
            self.cfg.system_prompt = system_prompt;
        }
    }

    /// 도구가 쓰는 작업 폴더.
    /// `ssh.json`을 고친 뒤 `ssh` 도구를 새 호스트 목록으로 다시 만든다(원본 `refreshSshTool`). `had_hosts`는 고치기 전에 호스트가 있었는지다.
    /// 시작 때 `ssh` 도구가 없었거나 `--tools`에 빠졌으면 활성으로 두지 않는다(원본 `sshAllowed`).
    pub fn refresh_ssh_tool(&self, had_hosts: bool, activate_if_available: bool) {
        let (names, _) = gjc_tools::ssh_config::load_hosts(self.cwd(), self.paths.agent_dir(), self.paths.home());
        let fresh = gjc_tools::meta::WithMetaNotice::wrap(gjc_tools::SshTool::shared(self.paths.config_root().to_path_buf(), self.paths.agent_dir().to_path_buf(), self.paths.home().to_path_buf()));
        self.toolset.refresh_ssh(fresh, !names.is_empty(), had_hosts, self.ssh_allowed, activate_if_available);
    }

    /// 설정·세션 경로.
    /// `--api-key`가 걸린 공급자(`/credential` 거절 판단).
    pub fn runtime_key_provider(&self) -> Option<&str> {
        self.launch.runtime_key_provider.as_deref()
    }

    /// 시작 때 준 `--models` 패턴(원본 `session.scopedModels`의 한 원천; 없으면 `enabledModels`를 본다).
    pub fn launch_models(&self) -> Option<&[String]> {
        self.launch.models.as_deref()
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// 세션의 설정(불러올 때의 스냅샷; `/mcp`의 프로젝트 설정 판정이 쓴다).
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// `/mcp`가 쓰는 제어 면(원본 `hasExactMcpControls`/`hasSessionMcpControls`): `Exact`은 `--mcp-config`로 띄운 세션,
    /// `Session`은 일반 autoload 세션이다. `--no-mcp`(원본 `enableMcpAutoload === false`)이면 둘 다 없다.
    pub fn mcp_controls(&self) -> McpControls {
        if self.launch.mcp_config.is_some() {
            McpControls::Exact
        } else if !self.launch.no_mcp {
            McpControls::Session
        } else {
            McpControls::None
        }
    }

    /// 붙은 MCP 서버들(없으면 `None`; `--mcp-config` 세션도 선언이 비면 `None`이다).
    pub fn mcp(&self) -> Option<&crate::mcp::McpSession> {
        self.mcp.as_ref()
    }

    /// `--mcp-config <절대 경로>`(원본 `controls.configPath`; `/mcp` 상태가 선언을 다시 읽는다).
    pub fn mcp_config_path(&self) -> Option<&Path> {
        self.launch.mcp_config.as_deref().map(Path::new)
    }

    /// 세션과 도구의 작업 폴더를 `new_cwd`(정규화한 절대 경로)로 옮긴다(원본 `session.cwd.move` → `SessionManager.moveTo`).
    /// 세션 파일과 아티팩트 폴더는 새 cwd의 세션 폴더로 가고, 도구의 cwd·아티팩트 폴더·휘발 컨텍스트의 cwd와 트리가 바뀐다.
    /// 시스템 프롬프트는 시작 때 만든 그대로다.
    pub fn move_cwd(&mut self, paths: &Paths, new_cwd: &Path) -> Result<(), String> {
        if let Some(s) = self.session.as_mut() {
            s.move_to(paths, new_cwd).map_err(|e| e.to_string())?;
            self.cfg.artifacts_dir = Some(s.artifacts_dir());
        }
        self.cwd = new_cwd.to_path_buf();
        self.cfg.cwd = new_cwd.to_path_buf();
        let moved_file = self.session.as_ref().filter(|s| !s.is_memory()).map(|s| s.file().to_path_buf());
        let session_id = self.session.as_ref().map(|s| s.session_id().to_string());
        if let Some(id) = session_id {
            self.sidecar.rebind(new_cwd, &id, moved_file.as_deref());
        }
        self.move_gate.set_cwd(new_cwd);
        // 트리는 여기서 훑지 않는다: 큰 폴더로 옮겨도 화면이 멈추지 않게 다음 프롬프트가 백그라운드 스레드에서 훑는다(원본 rescope).
        self.tree = WorkspaceTree::default();
        self.tree_at = None;
        self.tree_rescope = true;
        Ok(())
    }

    /// `/settings`가 `compaction.*`·`retry.*`·`modelRoles.*`를 바꿨다: 유지보수가 설정 파일의 값을 다시 읽는다.
    pub fn reload_compaction(&mut self, settings: &Settings) {
        self.maintainer.set_settings(CompactionSettings::from_settings(settings));
        self.maintainer.set_context_promotion(settings.get_bool("contextPromotion.enabled").unwrap_or(false));
        self.maintainer.set_retry(gjc_ai::session_retry::RetrySettings::from_lookup(|k| settings.get(k).cloned()));
        self.maintainer.set_role_default(settings.model_role("default").map(str::to_string));
    }

    /// `compaction.auto.set`: 자동 압축을 켜고 끈다.
    pub fn set_auto_compaction(&mut self, on: bool) {
        self.maintainer.set_auto_enabled(on);
    }

    /// `retry.auto.set`(원본 `setAutoRetryEnabled`의 `settings.set("retry.enabled")`): 세션 메모리 설정으로 다음 판정부터 읽는다.
    pub fn set_auto_retry(&mut self, on: bool) {
        self.retry_auto_override = true;
        self.settings = self.settings.clone().override_path("retry.enabled", json!(on));
        self.maintainer.set_retry(gjc_ai::session_retry::RetrySettings::from_lookup(|k| self.settings.get(k).cloned()));
    }

    /// 이력이 바뀌어 앞서 실은 컨텍스트(목표·계획·휘발)가 빠졌을 수 있다: 다음 프롬프트가 다시 싣는다.
    fn history_rewritten(&mut self) {
        self.retained_volatile = None;
        self.goal.reset_context_signature();
        self.plan.reset_context_signature();
    }

    /// 지금 이력(화면 재구성이 읽는다).
    /// 마지막 실행에 도구 결과가 있었는지(대화형 목표 이어가기의 억제 판단, 원본 `#turnHadToolCalls`).
    pub fn last_run_had_tools(&self) -> bool {
        self.last_run_had_tools
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }

    /// 실행기가 끼워 넣은 숨은 컨텍스트 메시지인가(원본에서는 `role: "custom"`이라 사용자 글로 보이지 않는다).
    pub fn is_injected_context(&self, message: &Message) -> bool {
        let Message::User(u) = message else { return false };
        u.custom.is_none() && self.injected_contexts.iter().any(|(ts, text, _)| *ts == u.timestamp && u.content.joined_text() == *text)
    }

    /// 대화 화면을 다시 지을 항목(원본 `sessionManager.buildSessionContext().messages`). 세션이 없으면(`--no-session`)
    /// 이 실행이 가진 LLM 메시지를 그대로 쓴다.
    pub fn display_items(&self) -> Vec<gjc_session::DisplayItem> {
        match &self.session {
            Some(s) => s.display_items(),
            None => self.history.iter().cloned().map(|message| gjc_session::DisplayItem::Message { message, entry_id: None }).collect(),
        }
    }

    /// 메모리 `modelRoles.default`(원본 런타임 오버라이드 층): `--model`로 시작했거나 역할 순환이 기본 모델을 바꿨을 때만 있다.
    pub fn default_role_override(&self) -> Option<&str> {
        self.startup_default.as_deref()
    }

    /// 역할 순환(`app.model.cycleForward`)이 기본 모델을 바꾼다(원본 `setDefaultModelSelection`의 `roleCycle`이 메모리 `modelRoles.default`를 고친다).
    pub fn set_default_role_override(&mut self, selector: String) {
        self.startup_default = Some(selector);
    }

    /// 끝난 사용자 bash를 이력과 세션에 남긴다(원본 `recordBashResult`: `agent.appendMessage` 뒤 `sessionManager.appendMessage`).
    /// 컨텍스트에서 뺀 것(`!!`, SDK `bash.execute`)은 세션 엔트리만 되고 다음 요청에 들어가지 않는다.
    /// 에이전트 실행이 도는 중에는 부르지 않는다: 호출자(호스트의 `RuntimeOp`, TUI 주 루프)가 실행이 끝난 뒤 부른다(원본 `#pendingBashMessages`).
    /// 세션 범위 활성 프로필(원본 `session.getActiveModelProfile()`).
    pub fn active_profile(&self) -> Option<&subagent::model::ProfileView> {
        self.profile.as_ref()
    }

    /// 프로필을 이 세션에 켠다(원본 `activateModelProfile`: `applyPreparedModelProfileActivation`의 자식 역할 지정 →
    /// `publishPreparedModelProfileActivation`의 `setConfiguredModelChain` → 임시 모델 → `recordResumeDefaultModel`의 기본 모델).
    /// 사고 단계 엔트리는 남기지 않는다(`#applyThinkingLevel(…, false, false)`, 실측 `profile-orig.txt`). 세션이 없으면 `None`.
    pub fn activate_profile(
        &mut self,
        model: Model,
        chain: &[String],
        profile: String,
        level: Option<String>,
        roles: Vec<(String, Vec<String>)>,
        api_key: Option<String>,
    ) -> Option<gjc_session::session::Result<String>> {
        let model_ref = format!("{}/{}", model.provider, model.id);
        self.set_profile_roles(Some(subagent::model::ProfileView { name: profile.clone(), agents: roles.into_iter().collect() }), chain);
        self.cfg.options.api_key = api_key;
        self.cfg.options.reasoning = level.as_deref().and_then(Effort::parse);
        self.cfg.model = model;
        self.sync_edit_mode_after_model_change();
        self.session.as_mut().map(|s| {
            s.append_raw_entry(
                "configured_model_chain",
                vec![
                    ("role", json!("default")),
                    ("entries", json!(chain)),
                    ("origin", json!("profile-activation")),
                    ("identity", json!(profile)),
                    ("explicitHead", json!(true)),
                    ("cleared", json!(false)),
                ],
            )
            .and_then(|_| s.append_model_change(&model_ref, Some("temporary")))
            .and_then(|_| s.append_model_change(&model_ref, Some("default")))
        })
    }

    /// 세션 범위 프로필의 자식 역할 지정을 깐다(원본 `settings.override("task.agentModelOverrides", …)`). `None`이면 지운다.
    /// 프로필의 `default` 사슬이 새 `default` 역할이 되므로 위임 정책도 다시 따진다(원본 `syncEagerDelegation`).
    pub fn set_profile_roles(&mut self, profile: Option<subagent::model::ProfileView>, default_chain: &[String]) {
        self.profile = profile;
        self.sync_subagent_parent();
        // 원본 `collectEffectiveRoleSelectors`: 프로필 사상이 바탕이고, 설정의 `default` 역할(`--model`이 깐 덮어쓰기 포함)이 있으면 그것이 이긴다.
        let configured = match &self.cli_default_role {
            Some(role) => vec![role.clone()],
            None => subagent::model::normalize_selector_value(self.settings.get("modelRoles").and_then(|r| r.get("default"))),
        };
        let default_chain = if configured.is_empty() { default_chain } else { &configured };
        let eager = subagent::model::eager_tasks(&self.settings, default_chain, &subagent::model::effective_overrides(&self.settings, self.profile.as_ref()));
        self.toolset.sync_eager(eager);
    }

    /// 부모의 지금 모델·키·프로필을 하위 에이전트 장부에 알린다. 자식은 띄워질 때 이 값으로 모델을 정한다(원본 `session.getActiveModelString()`).
    pub fn sync_subagent_parent(&self) {
        if let Some(hub) = &self.subagent_hub {
            hub.set_parent(subagent::model::ParentView { model: self.cfg.model.clone(), api_key: self.cfg.options.api_key.clone(), profile: self.profile.clone(), startup_default: self.startup_default.clone(), service_tier: self.cfg.options.service_tier.clone() });
        }
    }

    /// 하위 에이전트 장부(활동 표시줄의 subagent 몫이 잰다). 최상위 세션에서만 있다.
    pub fn subagent_hub(&self) -> Option<Arc<subagent::Hub>> {
        self.subagent_hub.clone()
    }

    /// 원본 `sendCustomMessage`(쉬는 중): custom 메시지를 실행 없이 맥락에 넣고 `custom_message` 엔트리로 적는다.
    pub fn append_custom_message(&mut self, message: Message) {
        if let (Some(session), Message::User(UserMessage { content, attribution, custom: Some(meta), .. })) = (self.session.as_mut(), &message)
            && let Err(e) = session.append_raw_entry("custom_message", custom_message_fields(content, meta, attribution.as_deref()))
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        self.history.push(message);
    }

    pub fn record_user_bash(&mut self, message: serde_json::Value) {
        let now = gjc_core::now_ms();
        // 원본 `executeBash`: 끝 코드 0으로 끝나고 취소되지 않은 명령 뒤 목표 모드 요청을 꺼낸다. 쉴 때 적히므로 steer는 없고
        // 목표 컨텍스트는 다음 프롬프트가 싣는다. 목표 엔트리·이벤트는 호출한 쪽의 다음 `flush_goal_effects`가 낸다.
        let succeeded = message.get("exitCode").and_then(serde_json::Value::as_i64) == Some(0) && message.get("cancelled").and_then(serde_json::Value::as_bool) != Some(true);
        if let Some(llm) = gjc_session::bash_execution_to_llm(&message, now) {
            self.history.push(llm);
        }
        if let Some(session) = self.session.as_mut()
            && let Err(e) = session.append_raw_entry("message", vec![("message", message)])
        {
            eprintln!("Warning: failed to persist bash execution: {e}");
        }
        if succeeded {
            activate_goal_request(&self.workflow, &self.goal, &self.settings, self.no_tools, None);
        }
    }

    /// `switchSession`(원본 `/resume` 선택기): 고른 세션 파일을 열어 실행기를 새로 짓는다. 모델·thinking은 세션에 적힌 것을 되살린다.
    /// 호스트가 건 steering·follow-up 줄만 넘겨받는다(`new_session`과 같다).
    pub fn resume_session(&mut self, paths: &Paths, file: &Path) -> Result<(), String> {
        self.flush();
        let flags = self.launch.clone();
        let fresh = flags.into_args(Some(file.to_string_lossy().into_owned()));
        let mut selection = Selection::resolve(&fresh, paths, &self.cwd)?;
        selection.extensions = Some(self.extensions.clone());
        let host_steering = self.host_steering.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let follow_up = self.cfg.follow_up.clone();
        let cwd = self.cwd.clone();
        let mut next = Runtime::start(selection, &fresh, paths, &cwd, true);
        if let Some(steering) = host_steering {
            next.set_steering(steering);
        }
        next.cfg.follow_up = follow_up;
        next.title.model_override = self.title.model_override.clone();
        next.lazy_session_flush = self.lazy_session_flush;
        // `switch_session`과 같이 작업 폴더 나무의 갱신 주기는 실행기의 것이다(원본 `switchSession`·`reload`도 `#cachedWorkspaceTreeAt`을 그대로 둔다).
        next.tree = std::mem::take(&mut self.tree);
        next.tree_at = self.tree_at;
        next.tree_rescope = self.tree_rescope;
        let previous_file = self.session.as_ref().map(|s| s.file().to_string_lossy().into_owned());
        *self = next;
        self.notify_session_switch("resume", previous_file);
        Ok(())
    }

    /// 원본 `reload()` → `switchSession(지금 파일)`. 메모리 세션(`--no-session`)은 원본처럼 세션 파일이 없어 아무것도 하지 않는다.
    /// 세션을 다시 열었으면 참이다.
    pub async fn reload_session(&mut self) -> Result<bool, String> {
        let Some(file) = self.session.as_ref().filter(|s| !s.is_memory()).map(|s| s.file().to_path_buf()) else { return Ok(false) };
        self.switch_to_file(&file).await
    }

    /// 원본 `switchSession(file)`: `session_before_switch`(reason resume)가 취소하지 않으면 `file`을 연다. 갈아탔으면 참이다.
    pub async fn switch_to_file(&mut self, file: &Path) -> Result<bool, String> {
        if self.extensions.active() && self.extensions.has_handlers("session_before_switch") {
            self.sync_extension_ctx();
            let event = json!({"type": "session_before_switch", "reason": "resume", "targetSessionFile": file.to_string_lossy()});
            if let Some(result) = self.extensions.emit("session_before_switch", event).await
                && result.get("cancel").and_then(serde_json::Value::as_bool) == Some(true)
            {
                return Ok(false);
            }
        }
        let paths = self.paths.clone();
        self.resume_session(&paths, file)?;
        Ok(true)
    }

    /// 원본 `navigateTree`: leaf를 옮기고 이력을 그 가지로 바꾼다. 사용자·custom 메시지를 고르면 leaf는 그 부모이고 글을 입력창에 돌려준다.
    /// `summarize`면 떠나는 가지(옛 leaf에서 공통 조상 앞까지)를 지금 모델로 요약해 새 leaf 자리에 `branch_summary`로 적는다.
    /// 요약이 취소되면 아무것도 바꾸지 않고 `aborted`를 돌려준다.
    pub async fn navigate_tree(&mut self, target_id: &str, summarize: bool, custom_instructions: Option<&str>, cancel: &Cancel) -> Result<TreeNavigation, String> {
        let s = self.session.as_ref().ok_or_else(|| "No session".to_string())?;
        let old_leaf = s.leaf_id().map(str::to_string);
        if old_leaf.as_deref() == Some(target_id) {
            return Ok(TreeNavigation::default());
        }
        if s.entry(target_id).is_none() {
            return Err(format!("Entry {target_id} not found"));
        }
        let (entries, common_ancestor) = gjc_session::branch_summary::collect_entries(s, old_leaf.as_deref(), target_id);
        let mut summary = None;
        // 원본 `session_before_tree`: 처리기가 취소하면 옮기지 않고, 요약을 원할 때 돌려준 `summary`는 확장 요약으로 쓴다.
        let mut from_extension = false;
        if self.extensions.active() && self.extensions.has_handlers("session_before_tree") {
            self.sync_extension_ctx();
            let event = json!({
                "type": "session_before_tree",
                "preparation": {
                    "targetId": target_id,
                    "oldLeafId": old_leaf,
                    "commonAncestorId": common_ancestor,
                    "entriesToSummarize": entries.iter().map(|e| e.raw.clone()).collect::<Vec<_>>(),
                    "userWantsSummary": summarize,
                },
            });
            if let Some(result) = self.extensions.emit("session_before_tree", event).await {
                if result.get("cancel").and_then(serde_json::Value::as_bool) == Some(true) {
                    return Ok(TreeNavigation { cancelled: true, ..TreeNavigation::default() });
                }
                if summarize && let Some(hook) = result.get("summary").filter(|v| v.is_object()) {
                    let text = hook.get("summary").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                    summary = Some((text, hook.get("details").cloned().unwrap_or(serde_json::Value::Null)));
                    from_extension = true;
                }
            }
        }
        if summarize && !entries.is_empty() && !from_extension {
            let api_key = self.cfg.options.api_key.clone().ok_or_else(|| format!("No API key for {}", self.cfg.model.provider))?;
            let reserve = gjc_session::branch_summary::BranchSummarySettings::from_settings(&self.settings).reserve_tokens;
            match crate::branch_summary::generate(&self.cfg, &entries, custom_instructions, reserve, &api_key, cancel).await {
                crate::branch_summary::Outcome::Summary { summary: text, details } => summary = Some((text, details)),
                crate::branch_summary::Outcome::Aborted => return Ok(TreeNavigation { editor_text: None, aborted: true, cancelled: true }),
                crate::branch_summary::Outcome::Error(e) => return Err(e),
            }
        }
        let s = self.session.as_mut().ok_or_else(|| "No session".to_string())?;
        let entry = s.entry(target_id).ok_or_else(|| format!("Entry {target_id} not found"))?;
        let raw = entry.raw.clone();
        let parent = entry.parent_id.clone();
        let (new_leaf, editor_text) = match entry.kind.as_str() {
            "message" if raw.pointer("/message/role").and_then(serde_json::Value::as_str) == Some("user") => {
                (parent, Some(content_text(raw.pointer("/message/content"), "")))
            }
            "custom_message" => (parent, Some(content_text(raw.get("content"), ""))),
            _ => (Some(target_id.to_string()), None),
        };
        // 원본처럼 빈 요약 글은 요약 없이 옮긴다.
        let summary = summary.filter(|(text, _)| !text.is_empty());
        let had_summary = summary.is_some();
        let summary_id = match (new_leaf, summary) {
            (from, Some((text, details))) => {
                let details = (!details.is_null()).then_some(details);
                Some(s.branch_with_summary(from.as_deref(), &text, details, from_extension).map_err(|e| e.to_string())?)
            }
            (Some(id), None) => {
                s.branch(&id).map_err(|e| e.to_string())?;
                None
            }
            (None, None) => {
                s.reset_leaf();
                None
            }
        };
        self.history = s.messages();
        self.cfg.prompt_prefix = Some(Arc::default());
        self.history_rewritten();
        // 원본 `session_tree`: 옮긴 뒤 새·옛 leaf와 적은 요약 엔트리를 처리기에 보이고 끝나기를 기다린다.
        if self.extensions.active() && self.extensions.has_handlers("session_tree") {
            self.sync_extension_ctx();
            let s = self.session.as_ref().ok_or_else(|| "No session".to_string())?;
            let mut event = json!({"type": "session_tree", "newLeafId": s.leaf_id(), "oldLeafId": old_leaf});
            if let Some(entry) = summary_id.as_deref().and_then(|id| s.entry(id)) {
                event["summaryEntry"] = (*entry.raw).clone();
            }
            if had_summary {
                event["fromExtension"] = json!(from_extension);
            }
            self.extensions.emit("session_tree", event).await;
        }
        Ok(TreeNavigation { editor_text, aborted: false, cancelled: false })
    }

    /// `compaction.run`(원본 `compact()`): 지금 이력을 요약해 세션에 적고 컨텍스트를 바꾼다. 압축할 것이 없으면 아무것도 하지 않는다.
    pub async fn compact_now(&mut self, cancel: &Cancel) {
        let _ = self.compact_now_result(None, cancel).await;
    }

    /// [`compact_now`]과 같되 이력을 못 줄인 까닭을 돌려준다(대화형 `/compact`).
    pub async fn compact_now_result(&mut self, instructions: Option<&str>, cancel: &Cancel) -> Result<(), crate::maintain::ManualFailure> {
        let Some(s) = self.session.as_mut() else { return Ok(()) };
        let rewritten = self.maintainer.compact_manual_result(&self.history, s, &self.cfg, instructions, cancel).await?;
        self.history = rewritten;
        self.history_rewritten();
        Ok(())
    }

    /// 확장 명령이 맡긴 세션 조작(원본 print·SDK의 `ExtensionCommandContextActions`). `compact`는 원본 `runExtensionCompact` →
    /// `session.compact(instructions)`이며 실패는 원본 오류 문구로 돌려준다. 답에는 압축 뒤 사용량과 `CompactionResult`를 싣는다.
    pub async fn serve_extension_op(&mut self, op: &crate::extension::host::SessionOp, cancel: &Cancel) -> Result<serde_json::Value, String> {
        use crate::maintain::ManualFailure;
        match op.op.as_str() {
            "compact" => {
                let instructions = op.args.get("instructions").and_then(serde_json::Value::as_str).map(str::to_string);
                match self.compact_now_result(instructions.as_deref(), cancel).await {
                    Ok(()) => {
                        let entry = self.session.as_ref().and_then(|s| s.entries().iter().rev().find(|e| e.kind == "compaction").map(|e| e.raw.clone()));
                        let result = entry.map(|raw| {
                            let mut result = serde_json::Map::new();
                            for key in ["summary", "shortSummary", "firstKeptEntryId", "tokensBefore", "details", "preserveData"] {
                                if let Some(value) = raw.get(key) {
                                    result.insert(key.to_string(), value.clone());
                                }
                            }
                            serde_json::Value::Object(result)
                        });
                        Ok(json!({"usage": self.context_usage(), "result": result}))
                    }
                    Err(ManualFailure::Skipped) => {
                        let already = self.session.as_ref().and_then(|s| s.get_branch(None).last().map(|e| e.kind == "compaction")).unwrap_or(false);
                        Err(if already { "Already compacted" } else { "Nothing to compact (session too small)" }.to_string())
                    }
                    Err(ManualFailure::Aborted) => Err("Compaction cancelled".to_string()),
                    Err(ManualFailure::Failed(message)) => Err(message),
                }
            }
            "navigateTree" => {
                let target = op.args.get("targetId").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                let summarize = op.args.get("summarize").and_then(serde_json::Value::as_bool).unwrap_or(false);
                let nav = self.navigate_tree(&target, summarize, None, cancel).await?;
                Ok(json!({"cancelled": nav.cancelled, "usage": self.context_usage()}))
            }
            "reload" => {
                self.reload_session().await?;
                Ok(json!({"usage": self.context_usage()}))
            }
            other => Err(format!("{other} has no AgentSession implementation.")),
        }
    }

    /// 지금 서비스 등급(원본 `AgentSession.serviceTier`).
    pub fn service_tier(&self) -> Option<&str> {
        self.cfg.options.service_tier.as_deref()
    }

    /// 원본 `setServiceTier`: priority를 다시 거는 값이면 공급자의 fast 거절 표지를 먼저 지우고(값이 같아도), 바뀌었을 때만 세션에 적는다.
    pub fn set_service_tier(&mut self, tier: Option<&str>) {
        if matches!(tier, Some("priority" | "claude-only")) {
            self.rearm_fast_mode();
        }
        if self.service_tier() == tier {
            return;
        }
        self.cfg.options.service_tier = tier.map(str::to_string);
        if let Some(s) = self.session.as_mut()
            && let Err(e) = s.append_service_tier_change(tier)
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }

    fn rearm_fast_mode(&mut self) {
        if let Some(state) = &self.cfg.options.provider_state {
            state.clear_fast_mode("anthropic");
        }
        self.fast_auto_disabled.clear();
    }

    /// 원본 `isFastModeEnabled`: 공급자와 상관없이 fast를 주는 등급(`priority`·`claude-only`·`openai-only`)인가. 범위 붙은 값을 켜고 끌 때 넓히지 않는다.
    pub fn is_fast_mode_enabled(&self) -> bool {
        matches!(self.service_tier(), Some("priority" | "claude-only" | "openai-only"))
    }

    /// 원본 `isFastModeActive`: 지금 모델 공급자에서 실제로 fast로 나가는가(자동으로 끈 공급자는 뺀다).
    pub fn is_fast_mode_active(&self) -> bool {
        let provider = &self.cfg.model.provider;
        gjc_core::model::is_fast_mode_effective_for_provider(self.service_tier(), provider, self.cfg.model.supports_service_tier())
            && !self.fast_auto_disabled.contains(provider)
    }

    /// 원본 `setFastMode`: 이미 켜진 범위면 등급은 두고 다시 걸기만 한다.
    pub fn set_fast_mode(&mut self, enabled: bool) {
        if enabled && self.is_fast_mode_enabled() {
            self.rearm_fast_mode();
            return;
        }
        self.set_service_tier(enabled.then_some("priority"));
    }

    /// 원본 `toggleFastMode`.
    pub fn toggle_fast_mode(&mut self) -> bool {
        let enabled = !self.is_fast_mode_enabled();
        self.set_fast_mode(enabled);
        enabled
    }

    /// `context.clear`(원본 `AgentSession.clearContext`): 세션 파일에 새 루트 가지를 시작하는 마커(`context_clear`)와 모델·thinking·서비스 등급
    /// 엔트리를 적고, 메모리의 이력과 할 일을 비운다. 세션 id와 앞선 엔트리는 그대로다.
    pub fn clear_context(&mut self) {
        let model_ref = format!("{}/{}", self.cfg.model.provider, self.cfg.model.id);
        let thinking = self.cfg.options.reasoning.map(|e| e.as_str().to_string());
        let tier = self.cfg.options.service_tier.clone();
        let mut cleared_session_id: Option<String> = None;
        if let Some(s) = self.session.as_mut() {
            let id = s.session_id().to_string();
            cleared_session_id = Some(id.clone());
            let written = s
                .flush()
                .and_then(|()| {
                    s.reset_leaf();
                    s.append_custom("context_clear", Some(json!({"sessionId": id})))
                })
                .and_then(|_| s.append_thinking_level_change(thinking.as_deref()))
                .and_then(|_| s.append_model_change(&model_ref, None))
                .and_then(|_| s.append_service_tier_change(tier.as_deref()));
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
        if let Some(id) = cleared_session_id {
            self.extensions.emit_session_context_clear(&id);
        }
        self.history.clear();
        // 프롬프트 접두사 지문도 처음부터 다시 낸다(실측: 지운 뒤 첫 응답의 `promptPrefix.change`는 `initial`).
        self.cfg.prompt_prefix = Some(Arc::default());
        self.todo.replace_phases(&json!([]));
        self.todo_reminder_count = 0;
        self.history_rewritten();
    }

    /// `session.new`(원본 `AgentSession.newSession`): 같은 모델·thinking으로 새 id의 세션을 연다. 새 파일의 첫 엔트리는 실측 순서대로
    /// `thinking_level_change`(`level_label`: 명시한 수준, 없으면 `inherit`) → `model_change` → `service_tier_change(null)`이다.
    /// 세션 id에 매인 것(범위·질문·계획·워크플로·사이드카·도구)이 많아 실행기를 새로 짓고, 호스트가 건 steering·follow-up 줄만 넘겨받는다.
    /// 목표·계획·할 일은 새 실행기라 처음 상태다.
    pub fn new_session(&mut self, paths: &Paths, level_label: &str) -> Result<(), String> {
        self.flush();
        let mut session = SessionManager::create(paths, &self.cwd);
        session.set_blobs_dir(paths.blobs_dir());
        let model_ref = format!("{}/{}", self.cfg.model.provider, self.cfg.model.id);
        session
            .append_thinking_level_change(Some(level_label))
            .and_then(|_| session.append_model_change(&model_ref, None))
            .and_then(|_| session.append_service_tier_change(self.cfg.options.service_tier.as_deref()))
            .map_err(|e| e.to_string())?;
        self.switch_session(paths, session, false);
        Ok(())
    }

    /// 원본 `AgentSession.handoff`의 문서 만들기(`generateHandoff`): 지금 대화(휘발 컨텍스트 뺀 이력)에 핸드오프 요청 글을 붙여
    /// 기본 시스템 프롬프트·지금 도구와 함께 `tool_choice: none`으로 한 번 부른다. 빈 문서면 `Ok(None)`(원본 `undefined`).
    pub async fn generate_handoff(&self, custom_instructions: Option<&str>, cancel: &Cancel) -> Result<Option<String>, String> {
        let model = &self.cfg.model;
        let api_key = self.cfg.options.api_key.clone().ok_or_else(|| format!("No API key for {}", model.provider))?;
        let extension = self.settings.get_str("compaction.handoffPromptExtension");
        let tools: Vec<gjc_core::ToolSpec> = self.active_tools().iter().map(|t| gjc_core::ToolSpec::from_tool(t.as_ref())).collect();
        let text = crate::maintain::generate_handoff(&self.cfg, self.dump_messages(), self.cfg.system_prompt.clone(), tools, custom_instructions, extension, &api_key, cancel).await?;
        Ok((!text.is_empty()).then_some(text))
    }

    /// 원본 `AgentSession.handoff`의 세션 갈아타기: 이전 세션 파일을 `parentSession`으로 둔 새 세션에 `model_change` →
    /// `thinking_level_change`(명시한 수준, `inherit`이면 null) → `service_tier_change(null)` → `custom_message(handoff, 표시, agent)`를 적어
    /// 바로 디스크에 내리고(`ensurePreparedNewSessionOnDisk`), 그 세션을 이어받은 실행기로 바꾼다.
    pub fn commit_handoff(&mut self, paths: &Paths, level_label: &str, document: &str) -> Result<(), String> {
        self.flush();
        let memory = self.session.as_ref().is_none_or(SessionManager::is_memory);
        let mut session = match self.session.as_ref().filter(|_| !memory) {
            Some(previous) => SessionManager::create_with_parent(paths, &self.cwd, &previous.file().to_string_lossy()),
            None => SessionManager::in_memory_with_id(paths, &self.cwd, None).map_err(|e| e.to_string())?,
        };
        session.set_blobs_dir(paths.blobs_dir());
        let model_ref = format!("{}/{}", self.cfg.model.provider, self.cfg.model.id);
        let level = (level_label != "inherit").then_some(level_label);
        let content = serde_json::Value::String(gjc_session::compaction::handoff_context(document));
        session
            .append_model_change(&model_ref, None)
            .and_then(|_| session.append_thinking_level_change(level))
            .and_then(|_| session.append_service_tier_change(self.cfg.options.service_tier.as_deref()))
            .and_then(|_| session.append_custom_message("handoff", content, true, Some("agent")))
            .and_then(|_| if memory { Ok(()) } else { session.flush() })
            .map_err(|e| e.to_string())?;
        self.switch_session(paths, session, true);
        Ok(())
    }

    /// 실행기를 `session`으로 새로 짓는다(`resumed`면 세션의 대화를 이력으로 이어받는다). 호스트가 건 steering·follow-up과 제목 모델만 넘긴다.
    fn switch_session(&mut self, paths: &Paths, session: SessionManager, resumed: bool) {
        let selection = Selection {
            settings: Settings::load(paths, &self.cwd),
            session: Some(session),
            resumed,
            model: self.cfg.model.clone(),
            effort: self.cfg.options.reasoning,
            api_key: self.cfg.options.api_key.clone(),
            profiles: Vec::new(),
            start_ref: None,
            start_thinking: None,
            session_level: None,
            registry: ModelRegistry::load(paths).ok().map(Arc::new),
            no_model: None,
            recovered: false,
            extensions: Some(self.extensions.clone()),
        };
        let flags = self.launch.clone();
        let fresh = flags.into_args(None);
        let host_steering = self.host_steering.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let follow_up = self.cfg.follow_up.clone();
        let cwd = self.cwd.clone();
        let mut next = Runtime::start(selection, &fresh, paths, &cwd, true);
        if let Some(steering) = host_steering {
            next.set_steering(steering);
        }
        next.cfg.follow_up = follow_up;
        next.title.model_override = self.title.model_override.clone();
        next.lazy_session_flush = self.lazy_session_flush;
        // 작업 폴더 나무의 갱신 주기는 세션이 아니라 실행기의 것이다(원본 `#cachedWorkspaceTreeAt`은 새 세션·인계로 바뀌지 않는다):
        // 갈아탄 뒤 첫 프롬프트도 주기 안이면 나무를 다시 싣지 않는다(실측 `parity/compaction_probe.py` handoff).
        next.tree = std::mem::take(&mut self.tree);
        next.tree_at = self.tree_at;
        next.tree_rescope = self.tree_rescope;
        let previous_file = self.session.as_ref().map(|s| s.file().to_string_lossy().into_owned());
        *self = next;
        self.notify_session_switch("new", previous_file);
    }

    /// 적응형 압축 임계가 보는 호출 빈도 상태(원본 `getAutoCompactionThresholdTokens`의 `adaptiveState`). 꺼져 있으면 `None`.
    pub fn adaptive_compaction_state(&self) -> Option<gjc_session::compaction::AdaptiveDecisionState> {
        self.maintainer.adaptive_state()
    }

    /// 원본 `AgentSession.getSessionStats`의 메시지·토큰 집계(메모리의 이력 기준).
    pub fn session_stats(&self) -> SessionStats {
        let mut st = SessionStats { total_messages: self.history.len(), ..SessionStats::default() };
        for m in &self.history {
            match m {
                Message::User(u) if u.attribution.as_deref() != Some("agent") => st.user_messages += 1,
                Message::User(_) => {}
                Message::Assistant(a) => {
                    st.assistant_messages += 1;
                    st.tool_calls += a.content.iter().filter(|c| matches!(c, AssistantContent::ToolCall(_))).count();
                    st.input += a.usage.input;
                    st.output += a.usage.output;
                    st.cache_read += a.usage.cache_read;
                    st.cache_write += a.usage.cache_write;
                    st.cost += a.usage.cost.total;
                }
                Message::ToolResult(_) => st.tool_results += 1,
                Message::Developer(_) => {}
            }
        }
        st
    }

    /// 원본 `getLastAssistantText`: 내용 없이 중단된 응답은 건너뛴 마지막 어시스턴트 응답의 글 블록을 이어 붙여 다듬은 것.
    pub fn last_assistant_text(&self) -> Option<String> {
        let a = self.history.iter().rev().find_map(|m| match m {
            Message::Assistant(a) if !(a.stop_reason == StopReason::Aborted && a.content.is_empty()) => Some(a),
            _ => None,
        })?;
        let text: String = a.content.iter().filter_map(|c| if let AssistantContent::Text(t) = c { Some(t.text.as_str()) } else { None }).collect();
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    /// 사이드카 쓰기를 전용 스레드로 보낸다(대화형 화면이 디스크 대기로 멈추지 않게). 호스트는 부르지 않는다.
    pub fn sidecar_in_background(&self) {
        self.sidecar.run_in_background();
    }

    /// 지금 세션의 메시지 엔트리 수(원본 `handleCompactCommand`의 "Nothing to compact" 검사).
    pub fn session_message_entries(&self) -> usize {
        self.session.as_ref().map_or(0, |s| s.entries().iter().filter(|e| e.kind == "message").count())
    }

    /// `context.get`의 `usage`(원본 `AgentSession.getContextUsage`): 마지막 압축 뒤의 닻(정상으로 끝난 assistant의 사용량)이 있으면 그 사용량
    /// + 뒤 메시지의 어림, 없으면 고정 몫 + 모든 메시지의 어림. 압축한 뒤 닻이 없으면 토큰을 모른다. 창 크기를 모르면 `None`.
    pub fn context_usage(&self) -> Option<serde_json::Value> {
        let boundary = self.session.as_ref().map_or(0, SessionManager::latest_compaction_timestamp_ms);
        UsageMeter::from_history(&self.history, boundary).usage(&self.cfg)
    }

    /// 쉴 때 줄에 세운 steer·follow-up이 바로 실행을 열 수 있는가: 이력의 마지막이 assistant 메시지다(원본 `#canAutoContinueForSteer`).
    pub fn can_auto_continue(&self) -> bool {
        matches!(self.history.last(), Some(Message::Assistant(_)))
    }

    /// `retry.last`가 다시 돌릴 꼬리가 있는가(원본 `AgentSession.retry`): 이력의 마지막이 assistant가 아니면(사용자·developer·도구 결과 등
    /// 응답 없이 끊긴 꼬리) 이어 돌고, assistant면 오류·중단으로 끝났거나 도구 호출이 풀리지 않은 응답만 뺀 뒤 다시 돈다.
    pub fn retry_target(&self) -> bool {
        match self.history.last() {
            None => false,
            Some(Message::Assistant(a)) => a.stop_reason == StopReason::Error || a.stop_reason == StopReason::Aborted || unresolved_tool_use(a),
            Some(_) => true,
        }
    }

    /// 실패한 응답을 빼고 프롬프트 없이 실행을 다시 돈다. 다시 돌 꼬리가 없으면 `None`.
    pub async fn retry_last(&mut self, cancel: &Cancel, port: &mut dyn Port) -> Option<Done> {
        if !self.retry_target() {
            return None;
        }
        if matches!(self.history.last(), Some(Message::Assistant(_))) {
            self.history.pop();
            self.retained_volatile = None;
        }
        let placeholder = Message::Developer(DeveloperMessage { content: UserContent::Blocks(Vec::new()), attribution: None, timestamp: now_ms() });
        self.run_prompt(placeholder, cancel, port, RunKind::Retry).await
    }

    /// 시스템 프롬프트(블록 목록).
    pub fn system_prompt(&self) -> &[String] {
        &self.cfg.system_prompt
    }

    /// 다음 요청이 보낼 시스템 프롬프트(원본 `session.systemPrompt`): 실행 중·프로필 전환 뒤 다시 만든 값이 먼저다.
    pub fn live_system_prompt(&self) -> Vec<String> {
        self.live.snapshot().system_prompt.unwrap_or_else(|| self.cfg.system_prompt.clone())
    }

    /// 지금 모델이 보는 도구 목록(원본 `agent.state.tools`): 실행 중 `search_tool_bm25`가 켠 것까지 합친 값이다.
    pub fn active_tools(&self) -> Vec<Arc<dyn gjc_core::tool::AgentTool>> {
        self.live.snapshot().tools.unwrap_or_else(|| self.cfg.tools.clone())
    }

    /// 지금 모델이 받는 시스템 프롬프트(원본 `agent.state.systemPrompt`).
    pub fn active_system_prompt(&self) -> Vec<String> {
        self.live.snapshot().system_prompt.unwrap_or_else(|| self.cfg.system_prompt.clone())
    }

    /// `/dump`가 읽는 이력(원본 `#withoutEphemeralCustomMessages(messages)`): 요청마다 붙는 휘발 컨텍스트는 빼고, 목표·계획 컨텍스트는 `custom` 메시지로 되돌린다.
    pub fn dump_messages(&self) -> Vec<Message> {
        maintain::without_ephemeral(&self.history, &self.injected_contexts)
    }

    /// 뒤에서 도는 작업 장부 스냅샷(원본 `getAsyncJobSnapshot`). 작업 범위가 없으면 `None`.
    pub fn job_snapshot(&self) -> Option<serde_json::Value> {
        self.cfg.scope.as_ref().map(|scope| scope.jobs().snapshot())
    }

    /// 세션 파일에 아직 쓰지 않은 것을 쓴다.
    pub fn flush(&mut self) {
        self.sidecar.flush();
        if let Some(s) = self.session.as_mut()
            && let Err(e) = if self.lazy_session_flush { s.flush_persisted() } else { s.flush() }
        {
            eprintln!("Warning: failed to flush session: {e}");
        }
    }

    /// 턴 앞에 붙는 휘발 컨텍스트(날짜·cwd, 때에 따라 워크스페이스 트리). 프롬프트마다 새로 만들어 프로바이더에 user 메시지로 보낸다.
    /// 트리는 첫 프롬프트에 싣고, 그 뒤로는 `VOLATILE_TREE_TTL`이 지났을 때만 다시 훑어 싣는다(원본 `#buildVolatileProjectContextMessage`).
    async fn volatile_context(&mut self) -> String {
        let rescan = self.tree_rescope || self.tree_at.is_some_and(|at| at.elapsed() >= VOLATILE_TREE_TTL);
        if rescan {
            // 훑기는 막는 입출력이라 블로킹 풀에서 돌리고 기다린다(UI는 그동안 계속 돈다). 실패하면 빈 트리.
            let cwd = self.cwd.clone();
            self.tree = tokio::task::spawn_blocking(move || gjc_session::workspace_tree::build_workspace_tree(&cwd)).await.unwrap_or_default();
            self.tree_rescope = false;
        }
        let include_tree = self.tree_at.is_none() || rescan;
        if include_tree {
            self.tree_at = Some(Instant::now());
        }
        gjc_session::prompt::build_volatile_project_context(
            &gjc_session::prompt::VolatileInput {
                cwd: &self.cwd,
                home: Some(&self.home),
                workspace_tree: Some(self.tree.rendered.as_str()).filter(|t| include_tree && !t.is_empty()),
                tree_truncated: include_tree && self.tree.truncated,
                date: None,
                local_time: None,
            },
            chrono::Local::now(),
        )
    }

    /// 호스트가 연 실행의 SDK 상관 토큰을 사이드카에 알린다.
    /// 브로커가 띄운 헤드리스 호스트(`--host-form broker`)면 토큰 로그·`correlation_id`를 쓰지 않는다.
    pub fn set_broker_form(&self, broker: bool) {
        self.sidecar.set_broker_form(broker);
    }

    pub fn set_run_token(&self, token: Option<String>) {
        self.sidecar.set_run_token(token);
    }

    /// 프롬프트 하나를 넣고 실행이 끝날 때까지 돌린다. 프롬프트를 넣기 전에 취소되면 `None`이다.
    pub async fn prompt(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port) -> Option<Done> {
        self.ttsr.on_prompt_start();
        if let Some(sig) = self
            .cfg
            .scope
            .as_ref()
            .and_then(|s| s.extension(gjc_tools::job::USER_MESSAGE_SIGNAL_KEY))
            .and_then(|e| e.downcast::<gjc_tools::job::UserMessageSignal>().ok())
        {
            sig.notify_follow_up();
        }
        self.run_prompt(prompt, cancel, port, RunKind::Prompt).await
    }

    /// 쉴 때 받은 steer·follow-up으로 실행을 연다. 원본은 이때 휘발 컨텍스트를 싣지 않는다(실측: 분이 바뀐 뒤에도
    /// steer·follow-up 요청에는 없고 그다음 `turn.prompt` 요청에만 실린다).
    pub async fn prompt_queued(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port) -> Option<Done> {
        self.run_prompt(prompt, cancel, port, RunKind::Queued).await
    }

    /// 이번 프롬프트가 압축이 건 이어 가기를 돌았는가(원본에서는 예약된 이어 가기 하나다).
    pub fn auto_continued(&self) -> bool {
        self.auto_continued
    }

    /// 목표 이어가기: [`Runtime::goal_after_run`]이 낸 알림을 이력에만 붙이고 프롬프트 없이 루프를 다시 돈다(원본 `agent.appendMessage`
    /// 뒤 `agent.continue()`). 알림은 세션에 적지 않고 이벤트도 내지 않는다(실측).
    pub async fn continue_goal(&mut self, reminder: Message, cancel: &Cancel, port: &mut dyn Port) -> Option<Done> {
        self.run_prompt(reminder, cancel, port, RunKind::Continuation).await
    }

    /// 실행이 끝난 뒤의 목표 처리(원본 `#checkGoalCompletion`과 컨트롤러의 정리). 취소로 끝났으면 상태만 정리하고, 아니면 완료한
    /// 목표를 정리하거나(`tui`: 호스트·TUI가 하는 일, print는 하지 않는다) 이어갈 알림을 낸다.
    /// 쌓인 쓰기·이벤트는 [`Runtime::flush_goal_effects`]로 비운다.
    pub fn goal_after_run(&mut self, cancelled: bool, tui: bool) -> Option<Message> {
        // 다음 이어 가기가 할 일 알림의 것인지는 이번 판정이 정한다.
        self.todo_reminder_run = false;
        if cancelled {
            self.goal.on_aborted();
            return None;
        }
        if tui && self.goal.exit_if_exiting() {
            return None;
        }
        let last = settled_assistant(&self.history)?.clone();
        // 심화 면접 Stop 검사가 먼저다(원본: 해당 없음일 때만 목표·할 일 검사로 간다).
        if let Some(reminder) = self.workflow_stop() {
            return reminder;
        }
        if let Some(reminder) = self.goal.continuation_reminder(&last) {
            return Some(reminder);
        }
        self.todo_reminder()
    }

    /// 원본 `#checkTodoCompletion`: 끝나지 않은 할 일이 남았으면 `todo_reminder` 이벤트를 쌓고 이어 갈 알림(developer)을 돌려준다.
    /// 알림은 세션에 적지 않는다(원본 `agent.appendMessage`, 실측: 세션 파일에 두 응답이 잇달아 남는다).
    fn todo_reminder(&mut self) -> Option<Message> {
        match crate::todo_reminder::check(&self.todo.phases_value(), &self.settings, &self.goal, self.todo_reminder_count) {
            crate::todo_reminder::Check::Skip => None,
            crate::todo_reminder::Check::Reset => {
                self.todo_reminder_count = 0;
                None
            }
            crate::todo_reminder::Check::Remind(plan) => {
                self.todo_reminder_count += 1;
                self.todo_events.push(plan.event(self.todo_reminder_count));
                self.todo_reminder_run = true;
                let text = plan.reminder_text(self.todo_reminder_count);
                Some(Message::Developer(DeveloperMessage { content: UserContent::Blocks(vec![UserContentBlock::text(text)]), attribution: Some("agent".into()), timestamp: now_ms() }))
            }
        }
    }

    /// 심화 면접이 면접 중인 채 멈췄으면 이어가기 알림(developer)을 세션에 적고 돌려준다(원본 `#checkActiveDeepInterviewCompletion`).
    /// 바깥 `None`은 해당 없음(목표·할 일 검사로 간다), 안쪽 `None`은 이미 처리됨(이 프롬프트의 이어가기 2회를 다 씀). 알림 문구와
    /// 횟수는 원본 그대로다.
    fn workflow_stop(&mut self) -> Option<Option<Message>> {
        if self.workflow.stop_reason().as_deref() != Some(crate::workflow_state::DEEP_INTERVIEW_INTERVIEWING_STOP) {
            return None;
        }
        if self.di_continuations >= 2 {
            return Some(None);
        }
        self.di_continuations += 1;
        let text = [
            "<system-reminder>".to_string(),
            format!("You stopped while the GJC deep-interview workflow is still active (stop gate: {})." , crate::workflow_state::DEEP_INTERVIEW_INTERVIEWING_STOP),
            "Continue the active round immediately: score and persist the answered round, report progress, then use the ask tool for the next question.".to_string(),
            "Only stop after crystallizing the spec, recording a handoff, or explicitly cancelling the workflow.".to_string(),
            format!("(Continuation {}/2 for this prompt)", self.di_continuations),
            "</system-reminder>".to_string(),
        ]
        .join("\n");
        let reminder = Message::Developer(DeveloperMessage { content: UserContent::Blocks(vec![UserContentBlock::text(text)]), attribution: Some("agent".into()), timestamp: now_ms() });
        if let Some(s) = self.session.as_mut()
            && let Err(e) = s.append_message(&reminder)
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        self.stop_reminders += 1;
        Some(Some(reminder))
    }

    /// 세션에 적은 Stop 알림 수를 비운다. 호스트는 이를 기록 번호에 더한다(원본은 developer 메시지도 기록 번호를 올린다).
    pub fn take_stop_reminders(&mut self) -> u64 {
        std::mem::take(&mut self.stop_reminders)
    }

    /// 계획 모드 빈 실행(원본 `#enforcePlanModeToolDecision`): 계획 모드가 켜져 있고 마지막 응답이 `ask`·`resolve`를 부르지 않고 끝났으면
    /// 알림(developer 메시지)을 낸다. 둘째 값은 앞 실행이 도구를 돌렸는가(그러면 `agent_start`·`agent_end` 프레임이 나가지 않는다: 실측).
    pub fn plan_after_run(&mut self, cancelled: bool) -> Option<(Message, bool)> {
        if cancelled || !self.plan.enabled() {
            return None;
        }
        let last = last_assistant(&self.history)?;
        if matches!(last.stop_reason, StopReason::Error | StopReason::Aborted) {
            return None;
        }
        if last.content.iter().any(|c| matches!(c, AssistantContent::ToolCall(call) if call.name == "ask" || call.name == "resolve")) {
            return None;
        }
        // 원본은 `ask`와 `resolve`가 레지스트리에 둘 다 있을 때만 돌린다(없으면 경고만 남기고 건너뛴다).
        if !(self.toolset.has("ask") && self.toolset.has("resolve")) {
            return None;
        }
        self.toolset.attach("ask");
        let text = PlanHandle::reminder_text();
        let reminder = Message::Developer(DeveloperMessage { content: UserContent::Blocks(vec![UserContentBlock::text(text)]), attribution: Some("agent".into()), timestamp: now_ms() });
        Some((reminder, self.last_run_had_tools))
    }

    /// 빈 실행을 돈다.
    pub async fn enforce_plan(&mut self, reminder: Message, cancel: &Cancel, port: &mut dyn Port) -> Option<Done> {
        self.run_prompt(reminder, cancel, port, RunKind::Enforce).await
    }

    /// 쉴 때 일어난 계획 모드 전이(호스트 제어)가 쌓은 세션 기록을 적는다.
    pub fn flush_plan_effects(&mut self) {
        let effects = self.plan.take_effects();
        let Some(s) = self.session.as_mut() else { return };
        for effect in effects {
            let written = match effect {
                PlanEffect::Mode { mode, plan_file_path } => {
                    let mut fields = vec![("mode", json!(mode))];
                    if let Some(path) = plan_file_path {
                        fields.push(("data", json!({"planFilePath": path})));
                    }
                    s.append_raw_entry("mode_change", fields).map(|_| ())
                }
                PlanEffect::Custom { custom_type, text } => s.append_custom_message(custom_type, json!(text), false, Some("agent")).map(|_| ()),
            };
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
    }

    /// 쉴 때 일어난 목표 전이(호스트 제어)가 쌓은 쓰기·이벤트를 비운다.
    /// 실행이 끝날 무렵 들어와 이벤트 루프가 받지 못한 이름 바꾸기를 적는다.
    pub fn apply_pending_renames(&mut self) {
        while let Ok(name) = self.rename_rx.try_recv() {
            if let Some(Err(e)) = self.session.as_mut().map(|s| s.set_title(&name, "user")) {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
    }

    pub fn flush_goal_effects(&mut self, port: &mut dyn Port) {
        let Runtime { session, goal, todo_events, .. } = self;
        write_goal_effects(session, goal.take_effects(), |event| port.emit_unscoped(&event));
        for event in todo_events.drain(..) {
            port.emit_unscoped(&event);
        }
    }

    /// 실행 하나를 돌리고, 유지보수가 걸어 둔 이어 가기(오버플로 복구의 다시 시도, 압축 뒤 자동 계속)가 있으면 이어서 돈다.
    /// 이어 가기 앞 실행의 `agent_end`는 내지 않는다(원본 `suppressPredecessorAgentEnd`). 결과는 마지막 실행의 것이다.
    async fn run_prompt(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port, kind: RunKind) -> Option<Done> {
        if !self.extensions.active() {
            return self.run_prompt_inner(prompt, cancel, port, kind).await;
        }
        // 확장이 있으면 세션 이벤트를 확장 사건으로도 낸다(원본 `#emitExtensionEvent`). 실행 중에는 `isIdle()`이 거짓이다.
        let extensions = self.extensions.clone();
        self.sync_extension_ctx();
        extensions.set_running(true);
        let mut ext_port = crate::extension::ExtPort { inner: port, extensions: extensions.clone() };
        let done = self.run_prompt_inner(prompt, cancel, &mut ext_port, kind).await;
        extensions.set_running(false);
        done
    }

    /// 확장 ctx의 가변 칸(세션 id·모델·활성 도구)을 지금 값으로 맞춘다.
    fn sync_extension_ctx(&self) {
        if !self.extensions.active() {
            return;
        }
        let session_id = self.session.as_ref().map(|s| s.session_id().to_string()).unwrap_or_else(|| self.extensions.session_id());
        let model = (!self.cfg.model.id.is_empty()).then(|| crate::extension::model_json(&self.cfg.model));
        let active = self.toolset.active().iter().map(|t| t.name().to_string()).collect();
        self.extensions.set_session(&session_id, model, active);
    }

    /// 확장 `session_start`(원본 `initializeExtensions` 끝의 `runner.emit({type: "session_start"})`). `has_ui`는 TUI에서만 참이다.
    pub async fn start_extensions(&self, has_ui: bool) {
        if !self.extensions.active() {
            return;
        }
        self.extensions.set_has_ui(has_ui);
        self.sync_extension_ctx();
        if self.extensions.has_handlers("session_start") {
            let _ = self.extensions.emit("session_start", json!({"type": "session_start"})).await;
        }
    }

    /// 확장 `session_shutdown`을 보내고 호스트를 닫는다(원본 `emitSessionShutdownEvent`). 앞서 보낸 관찰 사건 처리도 끝난 뒤 돌아온다.
    pub async fn shutdown_extensions(&self) {
        self.sync_extension_ctx();
        self.extensions.shutdown().await;
    }

    /// 세션을 갈아탄 뒤(`new_session`·`resume_session`): 이어받은 확장에 `session_switch`를 낸다(원본 `reason`·`previousSessionFile`).
    fn notify_session_switch(&self, reason: &str, previous_file: Option<String>) {
        if !self.extensions.active() {
            return;
        }
        self.sync_extension_ctx();
        if self.extensions.has_handlers("session_switch") {
            self.extensions.emit_detached("session_switch", json!({"type": "session_switch", "reason": reason, "previousSessionFile": previous_file}));
        }
    }

    /// 원본 `prompt()`의 사전 단계 A: 이번 프롬프트의 시스템 프롬프트를 짓고 `before_agent_start`가 바꾸면 그것을 씁힌다
    /// (`agent.setSystemPrompt(result.systemPrompt)`, 아니면 바탕). 실행 가운데 도구가 바뀌어 프롬프트를 다시 지으면 그것이 이긴다(원본도 덮어쓴다).
    async fn extension_before_agent_start(&mut self, prompt: &Message) {
        // 앞 프롬프트가 씁힌 프롬프트가 그대로면 바탕으로 되돌린다.
        if let Some((base, applied)) = self.ext_prompt.take()
            && self.live.snapshot().system_prompt.as_ref() == Some(&applied)
        {
            self.live.update(|l| l.system_prompt = Some(base));
        }
        if !self.extensions.active() || !self.extensions.has_handlers("before_agent_start") {
            return;
        }
        let base = self.live_system_prompt();
        let text = match prompt {
            Message::User(u) => u.content.joined_text(),
            Message::Developer(d) => d.content.joined_text(),
            _ => String::new(),
        };
        self.sync_extension_ctx();
        if let Some(changed) = self.extensions.before_agent_start(&text, &base).await {
            let applied = changed.clone();
            self.live.update(|l| l.system_prompt = Some(changed));
            self.ext_prompt = Some((base, applied));
        }
    }

    async fn run_prompt_inner(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port, kind: RunKind) -> Option<Done> {
        // 원본 `resetRetryReplaySafety`: 새 사용자 프롬프트·큐에서 꺼낸 프롬프트는 재시도 에폭을 새로 연다.
        if matches!(kind, RunKind::Prompt | RunKind::Queued) {
            self.auto_continued = false;
            self.retry_attempt = 0;
            self.provider_retry_max_attempts = None;
            self.first_event_started_ms = None;
            self.retry_replay_dirty = false;
            // 새 사용자 턴: 소진 복구·되돌리기 정책·해석 시드를 적용한다.
            self.begin_fallback_turn(port);
        }
        let mut done = self.run_once(prompt, cancel, port, kind).await?;
        loop {
            // 세션 자동 재시도: `agent_end`에서 정한 계획이 있으면 실패한 응답 꼬리를 잘라내고 프롬프트 없이 다시 돈다.
            if let Some(retry) = self.pending_retry.take() {
                if cancel.is_cancelled() {
                    break;
                }
                if retry.escaped {
                    self.cfg.escaped_recovery = true;
                    let next = self.run_once(Message::Developer(DeveloperMessage { content: UserContent::Blocks(Vec::new()), attribution: None, timestamp: now_ms() }), cancel, port, RunKind::Retry).await;
                    self.cfg.escaped_recovery = false;
                    match next {
                        Some(next_done) => done = next_done,
                        None => break,
                    }
                    continue;
                }
                gjc_ai::session_retry::strip_failed_assistant_tail(&mut self.history);
                port.context_percent(self.context_usage().and_then(|u| u.get("percent").and_then(serde_json::Value::as_f64)));
                port.emit_unscoped(&AgentEvent::AutoRetryStart {
                    attempt: u64::from(retry.attempt),
                    max_attempts: retry.max_attempts,
                    delay_ms: retry.delay_ms,
                    error_message: retry.error_message.clone(),
                    unbounded: retry.unbounded,
                });
                self.retry_gate.begin_wait(now_ms() + retry.delay_ms);
                let end = self.retry_gate.wait(retry.delay_ms, cancel).await;
                let (now_requested, aborted) = self.retry_gate.end_wait();
                // 원본 `scheduler.wait`의 abort 갈래: `retry.abort`든 세션 취소든 `auto_retry_end{success:false, "Retry cancelled"}`를 낸다.
                if aborted || end == gjc_ai::session_retry::WaitEnd::Cancelled {
                    self.retry_attempt = 0;
                    port.emit_unscoped(&AgentEvent::AutoRetryEnd { success: false, attempt: u64::from(retry.attempt), final_error: Some("Retry cancelled".into()) });
                    break;
                }
                let _ = now_requested;
                self.retry_new_run = retry.new_run;
                let next = self.run_once(Message::Developer(DeveloperMessage { content: UserContent::Blocks(Vec::new()), attribution: None, timestamp: now_ms() }), cancel, port, RunKind::Retry).await;
                self.retry_new_run = false;
                match next {
                    Some(next_done) => done = next_done,
                    None => break,
                }
                continue;
            }
            if cancel.is_cancelled() {
                break;
            }
            // TTSR: 끊긴 실행은 주입 메시지를 넣고 이어 간다. 정상으로 끝난 실행의 끊지 않은 산문 매치는 후속 주입 메시지가 된다.
            let last_failed = done.answer.as_ref().is_some_and(|a| matches!(a.stop_reason, StopReason::Aborted | StopReason::Error));
            if let Some(injection) = self.ttsr.take_resume() {
                self.append_ttsr_injection(&injection);
                match self.run_once(Message::Developer(DeveloperMessage { content: UserContent::Blocks(Vec::new()), attribution: None, timestamp: now_ms() }), cancel, port, RunKind::Resume).await {
                    Some(next_done) => done = next_done,
                    None => break,
                }
                continue;
            }
            // 끊지 않은 산문 매치: 후속 주입 메시지가 새 실행의 프롬프트로 나간다(원본 `#queueFollowUpAfterReservation` → `agent.continue()`).
            // 이 메시지는 보통 메시지처럼 `message_start`/`message_end`를 내고, 그 `message_end`에서 `ttsr_injection` 엔트리가 적힌다.
            if !last_failed && let Some(injection) = self.ttsr.take_deferred() {
                let message = ttsr_message(&injection);
                self.ttsr.push_folded(injection);
                match self.run_once(message, cancel, port, RunKind::Queued).await {
                    Some(next_done) => done = next_done,
                    None => break,
                }
                continue;
            }
            self.ttsr.discard_pending();
            let Some(follow) = self.maintainer.take_follow_up() else { break };
            // 실패한 오버플로 응답은 이력에서 빼고 다시 본다. 세션 파일에는 남는다.
            maintain::strip_overflow_failed_turn(&mut self.history, self.cfg.model.context_window);
            let (next, kind) = match follow {
                FollowUp::Resume => (Message::Developer(DeveloperMessage { content: UserContent::Blocks(Vec::new()), attribution: None, timestamp: now_ms() }), RunKind::Resume),
                FollowUp::Prompt => {
                    // 원본 `agent_end`: 압축 검사가 이어 가기를 걸어도 같은 처리기가 이어서 심화 면접 → 목표 → 할 일 검사를 한다.
                    // 그 알림은 압축 뒤 이력 끝에 붙어 이어 가기 프롬프트 앞에 실리고(실측 wfultragoal), 이어 가기는 하나로 합쳐진다.
                    if let Some(reminder) = self.goal_after_run(false, false) {
                        self.history.push(reminder);
                    }
                    self.auto_continued = true;
                    (self.maintainer.continue_prompt(), RunKind::AutoContinue)
                }
            };
            match self.run_once(next, cancel, port, kind).await {
                Some(next_done) => done = next_done,
                None => break,
            }
        }
        Some(done)
    }

    /// TTSR 주입 메시지를 이력과 세션에 넣는다(원본 `agent.appendMessage` + `appendCustomMessageEntry("ttsr-injection")` + `#markTtsrInjected`).
    /// 이벤트는 내지 않는다(원본도 이 메시지로는 `message_start`/`message_end`를 내지 않는다, 실측).
    fn append_ttsr_injection(&mut self, injection: &crate::ttsr_runtime::Injection) {
        // 호출 전 훅이 끊은 응답은 `contextMode: discard`면 그 응답부터 이력에서 뺀다(원본 `replaceMessages(slice(0, targetAssistantIndex))`; 세션 파일에는 남는다).
        if let Some(timestamp) = injection.discard_from_timestamp
            && let Some(index) = self.history.iter().rposition(|m| matches!(m, Message::Assistant(a) if a.timestamp == timestamp))
        {
            self.history.truncate(index);
            self.retained_volatile = None;
            self.goal.reset_context_signature();
            self.plan.reset_context_signature();
        }
        let message = ttsr_message(injection);
        if let Some(s) = self.session.as_mut() {
            let Message::User(UserMessage { content, custom: Some(meta), .. }) = &message else { return };
            let written = s
                .append_raw_entry("custom_message", custom_message_fields(content, meta, Some("agent")))
                .and_then(|_| s.append_raw_entry("ttsr_injection", crate::ttsr_runtime::injection_entry_fields(injection)));
            if let Err(e) = written {
                eprintln!("Warning: failed to persist session entry: {e}");
            }
        }
        self.history.push(message);
    }

    /// 새 사용자 턴의 사슬 재설정(원본 `#resetDefaultFallbackForNewTurn` + `#ensureDefaultFallbackResolution` +
    /// `controller.resetAttemptBudget()`). 소진 뒤면 사슬 처음부터 첫 가용 항목으로 간다(원본 advance "new_turn").
    fn begin_fallback_turn(&mut self, port: &mut dyn Port) {
        let Some(fb) = self.fallback.clone() else { return };
        let now = now_ms();
        let mut switches: Vec<(gjc_ai::session_retry::AdvanceResolution, &str)> = Vec::new();
        {
            let mut f = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let f: &mut FallbackRuntime = &mut f;
            let session_id = f.session_id.clone();
            let registry = f.registry.clone();
            // 원본 `#resetDefaultFallbackForNewTurn`: 이스케이프 재시도 예산과 소진 모델 목록은 턴마다 새로 연다.
            f.escaped_managed_retries = 0;
            f.chain.clear_escaped_exhausted();
            if f.exhausted_last_turn {
                f.exhausted_last_turn = false;
                f.chain.reset_for_new_turn();
                if f.chain.entries().len() > 1
                    && let Some(res) = gjc_ai::session_retry::resolve_advance(
                        &mut f.chain,
                        &mut f.circuits,
                        &session_id,
                        now,
                        |sel| resolve_fallback_selector(&registry, sel),
                    )
                {
                    if res.moved {
                        switches.push((res.clone(), "new_turn"));
                    }
                    self.cfg.model = res.model;
                    self.cfg.options.api_key = res.api_key;
                }
            } else if f.chain.active_index() > 0 && f.revert_policy == "cooldown-expiry" {
                // 되돌리기 정책 `cooldown-expiry`: 머리의 억제가 끝났거나 서킷이 반열림이면 머리로 되돌린다.
                let head = f.chain.entries().first().cloned().unwrap_or_default();
                if f.circuits.suppression_status(&head, now) == "expired" || f.circuits.is_circuit_half_open(&head, now) {
                    f.chain.reset_for_new_turn();
                }
            }
            // 원본 `#ensureDefaultFallbackResolution`: 남은 항목을 다시 풀어 첫 가용 셀렉터로 시드한다.
            if f.chain.entries().len() >= 2
                && let Some(res) = gjc_ai::session_retry::ensure_resolution(
                    &mut f.chain,
                    &mut f.circuits,
                    &session_id,
                    now,
                    |sel| resolve_fallback_selector(&registry, sel),
                )
            {
                if res.moved {
                    switches.push((res.clone(), "resolution"));
                }
                self.cfg.model = res.model;
                self.cfg.options.api_key = res.api_key;
            }
            // 원본: 새 사용자 프롬프트는 항상 시도 예산을 새로 연다.
            f.chain.reset_attempt_budget();
        }
        for (res, reason) in switches {
            port.emit_unscoped(&AgentEvent::ModelFallbackSwitched {
                event_id: SessionManager::new_session_id(),
                from: res.from,
                to: res.to,
                reason: reason.into(),
                role: "default".into(),
                scope: "session".into(),
                active_index: res.active_index as u64,
                chain_length: res.chain_length as u64,
                attempts_used: u64::from(res.attempts_used),
            });
        }
    }

    /// 실행 하나를 돌리고, 그 실행의 유지보수가 자동 인계 문서를 만들었으면 새 세션으로 갈아탄다.
    async fn run_once(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port, kind: RunKind) -> Option<Done> {
        let done = self.run_once_inner(prompt, cancel, port, kind).await;
        self.apply_context_promotion();
        self.commit_auto_handoff(port);
        done
    }

    /// 유지보수가 큰 창 모델로 올라탔으면 다음 요청부터 그 모델로 보낸다(원본 `setModelTemporary(target, undefined,
    /// {reason: "context-promotion"})`, 세션의 `model_change`는 유지보수가 적었다).
    fn apply_context_promotion(&mut self) {
        let Some((model, key)) = self.maintainer.take_promotion() else { return };
        self.cfg.options.api_key = key;
        self.cfg.model = model;
        self.sync_edit_mode_after_model_change();
        self.sync_subagent_parent();
    }

    /// 유지보수가 만든 자동 인계 문서가 있으면 새 세션으로 갈아탄다(원본 `handoff(focus, {autoTriggered: true})`의 세션 교체).
    /// 갈아탔으면 `true`. 갈아타지 못하면 지금 세션을 그대로 둔다(원본은 롤백한다).
    fn commit_auto_handoff(&mut self, port: &mut dyn Port) -> bool {
        let Some(document) = self.maintainer.take_handoff() else { return false };
        // 원본 `appendPreparedThinkingLevelChange(this.thinkingLevel)`: 세션에 적힌 수준(기본 `inherit` → null).
        let level = self.session.as_ref().and_then(SessionManager::saved_thinking_level).unwrap_or_else(|| "inherit".to_string());
        let save = self.settings.get_bool("compaction.handoffSaveToDisk").unwrap_or(false);
        let paths = self.paths.clone();
        if let Err(e) = self.commit_handoff(&paths, &level, &document) {
            eprintln!("Warning: auto-handoff failed: {e}");
            return false;
        }
        // 원본 `compaction.handoffSaveToDisk`: 자동 인계 문서를 새 세션의 산출물(`handoff`)로도 남긴다. 실패는 무시한다(원본 `logger.warn`).
        if save && let Some(dir) = self.session.as_ref().map(SessionManager::artifacts_dir) {
            let _ = std::fs::create_dir_all(&dir).and_then(|()| gjc_tools::artifact::save(&dir, &format!("{document}\n"), "handoff"));
        }
        self.handed_off = true;
        port.session_replaced(&self.display_items());
        true
    }

    /// 원본 `#currentContextTokens`(`event-controller.ts`): 중단되지 않은 마지막 응답의 요청 토큰(`calculatePromptTokens`). 없으면 0.
    pub fn current_context_tokens(&self) -> u64 {
        self.history
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Assistant(a) if a.stop_reason != gjc_core::StopReason::Aborted => Some(gjc_session::compaction::prompt_tokens(&a.usage)),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// 원본 `#scheduleIdleCompaction`의 설정 조건: `compaction.idleEnabled`이고 임계(`idleThresholdTokens`)가 양수이고 지금 맥락이
    /// 그 임계 이상이면 (임계, 기다릴 시간)을 돌려준다. 기다릴 시간은 `idleTimeoutSeconds`를 60~3600초로 묶은 것이다.
    pub fn idle_compaction_plan(&self) -> Option<(u64, std::time::Duration)> {
        if !self.settings.get_bool("compaction.idleEnabled").unwrap_or(false) {
            return None;
        }
        let threshold = self.settings.get("compaction.idleThresholdTokens").and_then(serde_json::Value::as_f64).unwrap_or(200_000.0);
        if threshold <= 0.0 || (self.current_context_tokens() as f64) < threshold {
            return None;
        }
        let seconds = self.settings.get("compaction.idleTimeoutSeconds").and_then(serde_json::Value::as_f64).unwrap_or(300.0).clamp(60.0, 3600.0);
        Some((threshold as u64, std::time::Duration::from_secs_f64(seconds)))
    }

    /// 원본 `runIdleCompaction`: 쉬는 동안의 압축(인계 전략이면 인계)을 돌린다. 이벤트는 실행 밖 이벤트로 낸다.
    pub async fn run_idle_compaction(&mut self, cancel: &Cancel, port: &mut dyn Port) {
        if let Some(s) = self.session.as_mut()
            && let Some(rewritten) = self.maintainer.run_idle(&self.history, &self.injected_contexts, s, &self.cfg, cancel, |event| port.emit_unscoped(event)).await
        {
            self.history = rewritten;
            self.retained_volatile = None;
            self.goal.reset_context_signature();
            self.plan.reset_context_signature();
        }
        sync_port_transcript(port, self.session.as_ref());
        self.commit_auto_handoff(port);
    }

    /// 자동 인계로 세션이 바뀌었는가(대화형 화면이 새 세션으로 다시 그린다). 읽으면 지운다.
    pub fn take_handed_off(&mut self) -> bool {
        std::mem::take(&mut self.handed_off)
    }

    /// 실행을 열기 전의 실행기 상태 정리. 프롬프트 앞 인계로 실행기가 바뀌면 새 실행기에 다시 한다.
    fn begin_run_once(&mut self, kind: RunKind) {
        self.sync_subagent_parent();
        // 앞선 실행이 남긴 이어 가기는 이 실행과 상관없다. 사용자 메시지로 열리는 실행은 오버플로 복구 횟수를 되돌린다.
        self.maintainer.take_follow_up();
        if matches!(kind, RunKind::Prompt | RunKind::Queued) {
            self.maintainer.reset_overflow_attempts();
            self.di_continuations = 0;
            self.todo_reminder_run = false;
        }
        // 원본: 새 사용자 프롬프트(`prompt()`)에서만 할 일 알림 수를 되돌린다(큐 이어 가기는 `continue` 계열이라 두지 않는다).
        if kind == RunKind::Prompt {
            self.todo_reminder_count = 0;
        }
        // 계획 모드가 끝났으면 빈 실행이 붙였던 도구는 원래 도구 목록에서 빠진다(원본 `PlanModeController.exit`의 도구 복원).
        if !self.plan.enabled() {
            self.toolset.detach_attached();
        }
        self.goal.begin_run(matches!(kind, RunKind::Continuation | RunKind::Resume));
    }

    async fn run_once_inner(&mut self, prompt: Message, cancel: &Cancel, port: &mut dyn Port, kind: RunKind) -> Option<Done> {
        // 확장이 쉴 때 턴 없이 보낸 메시지(원본 `agent.appendMessage` + `custom_message` 엔트리)는 받은 차례대로 이미 맥락에 있다.
        for message in self.extensions.take_appends() {
            self.append_custom_message(message);
        }
        self.begin_run_once(kind);
        if !matches!(kind, RunKind::Continuation | RunKind::Resume | RunKind::Retry | RunKind::AutoContinue) {
            // 프롬프트를 넣기 전의 검사 둘(원본 `prompt()`): 마지막 응답의 사용량, 그다음 넣을 메시지까지의 어림.
            let mut promoted = false;
            if let Some(s) = self.session.as_mut() {
                if let Some(last) = last_assistant(&self.history).cloned()
                    && let Some(rewritten) = self.maintainer.after_assistant(UsageCheck::BeforePrompt(&last), &self.history, &self.injected_contexts, s, &self.cfg, cancel, |event| port.emit_unscoped(event)).await
                {
                    self.history = rewritten;
                    self.retained_volatile = None;
                    self.goal.reset_context_signature();
                    self.plan.reset_context_signature();
                }
                // 사용량 검사가 큰 창 모델로 올라탔으면 어림 검사와 이 프롬프트는 그 모델로 간다.
                if let Some((model, key)) = self.maintainer.take_promotion() {
                    self.cfg.options.api_key = key;
                    self.cfg.model = model;
                    promoted = true;
                }
                if let Some(rewritten) =
                    self.maintainer.before_prompt(&self.history, std::slice::from_ref(&prompt), &self.injected_contexts, s, &self.cfg, cancel, |event| port.emit_unscoped(event)).await
                {
                    self.history = rewritten;
                    self.retained_volatile = None;
                    self.goal.reset_context_signature();
                    self.plan.reset_context_signature();
                }
            }
            if promoted {
                self.sync_edit_mode_after_model_change();
                self.sync_subagent_parent();
            }
            sync_port_transcript(port, self.session.as_ref());
            // 프롬프트 앞 어림 검사가 인계했다: 새 세션의 실행기에서 이 프롬프트를 넣는다(원본은 인계 뒤 같은 `prompt()`가 이어 간다).
            if self.commit_auto_handoff(port) {
                self.begin_run_once(kind);
            }
        }
        if cancel.is_cancelled() {
            return None;
        }
        if kind == RunKind::Prompt {
            self.extension_before_agent_start(&prompt).await;
        }

        // 원본은 합성이 아닌 프롬프트(`turn.prompt`·print)를 받아들일 때 사용자 메시지보다 먼저 분류 결과를 적는다.
        // steer·follow-up은 적지 않는다(실측: `parity/out/host/controls-orig.txt`).
        let with_volatile = matches!(kind, RunKind::Prompt | RunKind::AutoContinue);
        // custom 프롬프트(대화형 `/goal`의 `goal-continuation`)는 사용자 입력이 아니라 분류하지 않는다(원본 `promptCustomMessage`).
        let is_custom = matches!(&prompt, Message::User(u) if u.custom.is_some());
        if with_volatile && !is_custom && let Some(s) = self.session.as_mut() {
            workflow_intent::record(s, &prompt);
        }
        // 목표 컨텍스트는 목표가 바뀌었을 때만, 분류 결과 뒤 사용자 메시지 앞에 `custom_message`로 적는다(실측 엔트리 차례).
        let goal_context = if with_volatile { self.goal.context_message() } else { None };
        if let (Some(text), Some(s)) = (&goal_context, self.session.as_mut())
            && let Err(e) = s.append_custom_message("goal-mode-context", json!(text), false, Some("agent"))
        {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
        // 계획 모드 컨텍스트(켜져 있을 때)와 끈 뒤의 참고 메시지(계획 파일이 있을 때): 목표 컨텍스트와 같은 자리에 적는다.
        let mut plan_contexts: Vec<(&'static str, String)> = Vec::new();
        if with_volatile {
            plan_contexts.extend(self.plan.context_message().map(|t| ("plan-mode-context", t)));
            plan_contexts.extend(self.plan.reference_message().map(|t| ("plan-mode-reference", t)));
        }
        if let Some(s) = self.session.as_mut() {
            for (custom_type, text) in &plan_contexts {
                if let Err(e) = s.append_custom_message(custom_type, json!(text), false, Some("agent")) {
                    eprintln!("Warning: failed to persist session entry: {e}");
                }
            }
        }
        // 시작 대기 뒤에 붙은 MCP 서버의 도구를 이번 실행부터 쓴다.
        if let Some(mcp) = &self.mcp {
            mcp.poll(&self.toolset);
        }
        let volatile = if with_volatile { Some(self.volatile_context().await) } else { None };
        // 이어가기의 알림은 이력에만 붙고 루프에는 프롬프트가 없다.
        let (mut prompts, reminder) = match kind {
            RunKind::Continuation => (Vec::new(), Some(prompt)),
            RunKind::Resume | RunKind::Retry => (Vec::new(), None),
            // 확장이 실행 중 `nextTurn`으로 맡긴 메시지는 다음 프롬프트 앞에 실린다(원본 `#pendingNextTurnMessages`).
            RunKind::Prompt | RunKind::Queued => {
                let mut prompts = self.extensions.take_next_turn();
                prompts.push(prompt);
                (prompts, None)
            }
            _ => (vec![prompt], None),
        };
        if let Some(reminder) = reminder {
            self.history.push(reminder);
        }
        // 계획 모드 빈 실행은 도구 호출을 강제한다(원본 `prompt(reminder, {toolChoice: "required"})`).
        if kind == RunKind::Enforce {
            self.cfg.options.tool_choice = Some(gjc_core::ToolChoice::Required);
        }
        let Runtime { cfg: cfg_mut, session, history, maintainer, ttsr, maintain_rx, retained_volatile, injected_contexts, goal, plan, last_run_had_tools, cwd, tree, tree_at, tree_rescope, paths, toolset, live, move_rx, rename_rx, skill_queue, sidecar, title, reminders, skip_yield_result, mcp, settings, todo, todo_reminder_count, todo_reminder_run, workflow, retry_attempt, provider_retry_max_attempts, first_event_started_ms, retry_replay_dirty, pending_retry, retry_new_run, retry_auto_override, fallback, master, fast_auto_disabled, goal_steer, no_tools, credential_registry, extensions, .. } = self;
        // 원본 `#managedFallbackPromptOptions`: 사슬 항목이 둘 이상이면 이 프롬프트의 시도는 관리형이다(`fallbackManaged`).
        // 할 일 알림의 이어 가기는 관리형 폴백을 끈다(원본 `disableManagedFallback`).
        let reminder_run = kind == RunKind::Continuation && *todo_reminder_run;
        let managed = fallback.is_some() && !reminder_run;
        cfg_mut.options.fallback_managed = managed;
        let cfg: &LoopConfig = cfg_mut;
        let context_message = |custom_type: &str, content: &str| {
            json!({
                "role": "custom",
                "customType": custom_type,
                "content": content,
                "display": false,
                "attribution": "agent",
                "timestamp": now_ms(),
            })
        };
        let agent_user = |text: &str| {
            Message::User(UserMessage { provider_payload: None, content: UserContent::Blocks(vec![UserContentBlock::text(text.to_string())]), synthetic: None, custom: None, attribution: Some("agent".into()), timestamp: now_ms() })
        };
        // 이력에 같은 글이 남아 있으면 다시 싣지 않는다.
        let mcp_instructions = mcp.as_ref().and_then(|m| m.instructions_message()).filter(|text| !history.iter().any(|m| matches!(m, Message::User(u) if injected_contexts.iter().any(|(ts, t, ty)| *ty == crate::mcp::INSTRUCTIONS_TYPE && *ts == u.timestamp && t == text))));
        let mut injected = Vec::new();
        let mut push_injected = |history: &mut Vec<Message>, custom_type: &'static str, text: &str| {
            let message = agent_user(text);
            if let Message::User(u) = &message {
                injected_contexts.push((u.timestamp, text.to_string(), custom_type));
            }
            history.push(message);
        };
        if let Some(text) = &goal_context {
            injected.push(context_message("goal-mode-context", text));
            push_injected(history, "goal-mode-context", text);
        }
        for (custom_type, text) in &plan_contexts {
            injected.push(context_message(custom_type, text));
            push_injected(history, custom_type, text);
        }
        // 이력에 남은 마지막 휘발 컨텍스트와 글이 같으면 다시 싣지 않는다(원본 `#isLatestRetainedEphemeralCopy`).
        if let Some(volatile) = volatile.filter(|v| retained_volatile.as_deref() != Some(v.as_str())) {
            // 실측: 원본은 이 메시지를 세션 파일에 쓰지 않고, 이벤트로만 `role:"custom"` 형태로 낸다.
            injected.push(context_message("volatile-project-context", &volatile));
            push_injected(history, "volatile-project-context", &volatile);
            *retained_volatile = Some(volatile);
        }
        // 연결된 MCP 서버의 안내 글(원본 `#buildUntrustedMcpServerInstructionsMessage`).
        if let Some(text) = &mcp_instructions {
            injected.push(context_message(crate::mcp::INSTRUCTIONS_TYPE, text));
            push_injected(history, crate::mcp::INSTRUCTIONS_TYPE, text);
        }
        // 하위 에이전트: 동료 명단 알림이 휘발 컨텍스트 뒤, 과업 앞에 한 번 들어간다(세션에는 적지 않는다).
        for text in std::mem::take(reminders) {
            push_injected(history, "irc-peer-roster", &text);
        }
        // 원본 `extractFileMentions` → `generateFileMentionMessages`(`agent-session.ts`의 프롬프트 수락):
        // 사용자 프롬프트의 `@경로` 멘션을 읽어 프롬프트 바로 뒤 `fileMention` 메시지로 붙인다.
        // 모델에는 사용자 메시지로 보이고(아래 `to_llm_message`), `message_end`에서 세션의 fileMention 엔트리가 적힌다.
        if matches!(kind, RunKind::Prompt | RunKind::Queued)
            && !is_custom
            && let Some(Message::User(u)) = prompts.first()
        {
            let mentions = gjc_tools::file_mention::extract_file_mentions(&u.content.joined_text());
            if !mentions.is_empty() {
                // 최근 창(원본 `RECENT_MENTION_WINDOW` 40)에서 이미 보인 경로는 짧은 중복 안내로 내린다.
                const RECENT_MENTION_WINDOW: usize = 40;
                let mut recently_shown: std::collections::HashSet<String> = std::collections::HashSet::new();
                if let Some(s) = session.as_ref() {
                    for entry in s.get_branch(None).iter().rev().take(RECENT_MENTION_WINDOW) {
                        if entry.kind != "message" {
                            continue;
                        }
                        let Some(m) = entry.raw.get("message") else { continue };
                        match m.get("role").and_then(serde_json::Value::as_str) {
                            Some("fileMention") => {
                                for file in m.get("files").and_then(serde_json::Value::as_array).map(Vec::as_slice).unwrap_or_default() {
                                    if file.get("duplicate").and_then(serde_json::Value::as_bool) == Some(true)
                                        || file.get("pruned").and_then(serde_json::Value::as_bool) == Some(true)
                                    {
                                        continue;
                                    }
                                    if let Some(p) = file.get("path").and_then(serde_json::Value::as_str) {
                                        recently_shown.insert(gjc_tools::path::resolve_read_path(p, cwd));
                                    }
                                }
                            }
                            Some("toolResult") => {
                                if let Some(p) =
                                    m.get("details").and_then(|d| d.get("resolvedPath")).and_then(serde_json::Value::as_str).filter(|p| !p.is_empty())
                                {
                                    recently_shown.insert(gjc_tools::path::resolve_read_path(p, cwd));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let opts = gjc_tools::file_mention::MentionOptions {
                    auto_resize_images: settings.get_bool("images.autoResize").unwrap_or(true),
                    use_hash_lines: false,
                    max_inline_bytes: settings.get("tools.fileMentionInlineBytes").and_then(serde_json::Value::as_f64).map(|kib| (kib * 1024.0) as usize),
                    recently_shown,
                };
                if let Some(message) = gjc_tools::file_mention::generate(&mentions, cwd, &opts)
                    && let Some(mut llm) = gjc_tools::file_mention::to_llm_message(&message, now_ms())
                {
                    // 세션에는 fileMention JSON으로 적히고(아래 `message_end` 분기), 이벤트에는 role fileMention으로 나간다.
                    if let Message::User(u) = &mut llm {
                        u.custom = Some(Box::new(CustomMeta { custom_type: "fileMention".into(), display: false, details: Some(message) }));
                    }
                    prompts.push(llm);
                }
            }
        }
        // 원본 `createMasterPeerSnapshotContributor`: 마스터 세션의 첫 수락 요청에 피어 스냅숏을 한 번 넣는다.
        // 세션에 이미 적혀 있으면(첫 요청이 수락된 적이 있으면) 다시 넣지 않는다(원본 `hasPersistedInjection`).
        // 원본은 기여 메시지를 프롬프트 뒤(요청 끝)에 custom 메시지로 붙이고(`#appendBeforeAgentStartCustomMessages`)
        // 그 `message_end`가 `custom_message` 엔트리로 적힌다. 프롬프트 뒤에 실어 `run.commit`의 같은 길을 타게 한다.
        if let (Some(master), Some(s)) = (master.clone(), session.as_ref())
            && !prompts.is_empty()
            && !s.entries().iter().any(|e| e.kind == "custom_message" && e.field("customType") == Some(&json!(crate::master::PEER_SNAPSHOT_TYPE)))
        {
            let (agent_dir, sid, dir) = (paths.agent_dir().to_path_buf(), s.session_id().to_string(), cwd.clone());
            if let Ok(Some(text)) = tokio::task::spawn_blocking(move || crate::master::collect_peer_snapshot(&agent_dir, &master, &sid, &dir)).await {
                let meta = CustomMeta { custom_type: crate::master::PEER_SNAPSHOT_TYPE.into(), display: false, details: None };
                prompts.push(Message::User(UserMessage { provider_payload: None, content: UserContent::Text(text), synthetic: None, attribution: Some("agent".into()), timestamp: now_ms(), custom: Some(Box::new(meta)) }));
            }
        }
        port.begin_run(injected);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        // 관리형 폴백이 켜져 있으면 종결된 시도의 스테이징을 같은 채널로 되밀어 평소 처리로 보낸다(원본 트랜잭션 커밋).
        // 채널을 닫지 않으려고 송신자는 판정 시점에만 꺼내 쓴다.
        let mut tx_replay = fallback.is_some().then(|| tx.clone());
        // 받아들인 시도에서 쥐고 있던 이벤트를 커밋할 때 쓰는 우선 대기열(아래 `committed_left`개가 쥐기 없이 평소 길로 간다).
        let (committed_tx, mut committed_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let mut committed_left = 0usize;
        // 관리형 시도가 열려 있는가(받아들인 응답 뒤로는 다음 assistant `message_start`까지 닫힌다).
        let mut attempt_open = true;
        let (cfg_ref, hist, run_cancel): (&LoopConfig, _, _) = (cfg, history.clone(), cancel.clone());
        // tx를 이 future가 소유해 루프가 끝나면 채널이 닫히고 drain이 끝난다.
        let run = async move { agent_loop(prompts, hist, cfg_ref, run_cancel, &tx).await };
        // 이 실행의 새 메시지가 얹히는 바탕. 턴 사이 유지보수가 이력을 고치면 그 컨텍스트로 바뀐다.
        let mut base = history.clone();
        // 실행 도중의 컨텍스트 사용률: 메시지가 끝날 때마다 더해 상태줄에 알린다.
        let mut meter = UsageMeter::from_history(&base, session.as_ref().map_or(0, SessionManager::latest_compaction_timestamp_ms));
        // 실행이 끝난 뒤의 압축이 고친 이력.
        let mut after_run: Option<Vec<Message>> = None;
        // 이 실행 하나의 관측 활동(원본 attempt scope `wasClean`): 재시도는 새 실행에서 다시 세지고, 에폭 재생 안전(`retry_replay_dirty`)은 넘어가도 남는다.
        let mut attempt_dirty = false;
        // 한도 소진의 접두 문구(원본은 같은 메시지 객체를 고치므로 컨텍스트에도 남는다. 세션 파일에는 원문이 남는다).
        let mut error_rewrite: Option<String> = None;
        // 관리형 폴백(사슬 둘 이상): 시도 이벤트를 받아들이기 전까지 쥔다(원본 `ManagedAttemptTransaction`).
        // 버려진 시도는 이벤트·세션 기록·오염 표지가 모두 나가지 않는다.
        let mut staged: Option<Vec<AgentEvent>> = managed.then(Vec::new);
        // 쥐고 있는 시도의 관측 활동(버려지면 없던 활동으로 돌린다).
        let mut staged_dirty = false;
        // 받아들인 시도의 `auto_retry_end`(원본은 `turn_end` 뒤·`agent_end` 앞에 나간다). 세션 이벤트라 scope가 없다.
        let mut deferred_retry_end: Vec<AgentEvent> = Vec::new();
        // 되민 버퍼 뒤에 붙는 세션 이벤트(`auto_retry_end`)는 unscoped로 낸다.
        let mut replay_buf_left = 0usize;
        let mut replay_unscoped_left = 0usize;
        // 이 실행의 관리형 판정이 끝났는가(풀어 보낸 `agent_end`를 다시 판정하지 않게).
        let mut managed_eval_done = false;
        // 관리형 판정이 커밋 갈래로 끝난 결과(원본 agent-loop `managedRetryableFailure`가 거짓이라 시도를 커밋하고
        // 세션의 평소 `agent_end` 처리기가 사슬을 판정한 경우). 되민 `agent_end`에서 쓴다.
        let mut committed_retry = false;
        let mut committed_notice: Option<String> = None;
        let mut committed_switch: Option<AgentEvent> = None;
        // 관리형 소진으로 덮어 쓴 끝 메시지(원본 `#managedFallbackExhaustionMessage`). 실행 끝에서 이력·답에도 적는다.
        let mut exhaustion_message: Option<AssistantMessage> = None;
        // 사슬이 가리킨 다음 모델·키(실행이 끝나 `cfg`의 빌림이 풀린 뒤 적용한다).
        let mut pending_model_switch: Option<(Model, Option<String>)> = None;
        // 성공한 bash가 끝났다: 그 턴이 끝난 다음 이벤트에서 목표 모드 요청을 꺼낸다(아래 `activate_goal_request`).
        let mut goal_request_armed = false;
        let goal_ref: &GoalHandle = goal;
        let plan_ref: &PlanHandle = plan;
        let toolset_ref: &ToolSet = toolset;
        let live_ref: &LiveConfig = live;
        // 실행 가운데 유지보수가 큰 창 모델로 올라탄 뒤의 설정(원본 `this.model`이 곧바로 바뀐다): 그 뒤의 유지보수·실행 끝 검사는 큰 모델로 본다.
        let mut promoted_cfg: Option<LoopConfig> = None;
        let mut promote_next: Option<LoopConfig> = None;
        let drain = async {
            loop {
                if let Some(next) = promote_next.take() {
                    promoted_cfg = Some(next);
                }
                let cfg: &LoopConfig = match &promoted_cfg {
                    Some(promoted) => promoted,
                    None => cfg,
                };
                tokio::select! {
                    // 이벤트를 먼저 비운다: 유지보수 요청을 받을 때는 그 앞의 메시지가 모두 세션에 적혀 있어야 한다.
                    biased;
                    // 받아들인 시도의 쥔 이벤트(`committed_rx`)가 채널에 이미 들어온 뒤 이벤트(도구 결과 등)보다 먼저다.
                    event = async { if let Ok(e) = committed_rx.try_recv() { Some(e) } else { rx.recv().await } } => {
                        let Some(mut event) = event else { break };
                        let committed = committed_left > 0;
                        committed_left = committed_left.saturating_sub(1);
                        // 관리형 폴백: 시도 이벤트는 받아들이기 전까지 쥔다(원본 `ManagedAttemptTransaction`). 프롬프트·
                        // 도구 결과·`agent_start`처럼 트랜잭션 밖으로 바로 커밋되는 이벤트는 그대로 나간다.
                        // 받아들인 시도 뒤(도구 실행·`turn_end`·다음 `turn_start`)는 다음 시도의 assistant `message_start`까지 쥐지 않는다
                        // (원본 트랜잭션은 스트림 시도 하나만 감싼다).
                        if !committed && !attempt_open && matches!(&event, AgentEvent::MessageStart { message: Message::Assistant(_) }) {
                            attempt_open = true;
                        }
                        if let Some(buf) = staged.as_mut().filter(|_| !committed && attempt_open) {
                            let direct = matches!(
                                &event,
                                AgentEvent::AgentStart
                                    | AgentEvent::AgentEnd { .. }
                                    | AgentEvent::MessageStart { message: Message::User(_) | Message::Developer(_) | Message::ToolResult(_) }
                                    | AgentEvent::MessageEnd { message: Message::User(_) | Message::Developer(_) | Message::ToolResult(_) }
                            );
                            if !direct {
                                staged_dirty |= marks_retry_dirty(&event);
                                // 받아들인 응답(`message_end` 정상 종결)은 그 시도를 커밋한다(원본 `onManagedAttemptAccepted`
                                // + 성공 메시지의 제공자 한도 리셋). `auto_retry_end`는 버퍼 끝에 실어 재생 차례를 맞춘다.
                                let accepted = matches!(&event, AgentEvent::MessageEnd { message: Message::Assistant(a) } if !matches!(a.stop_reason, StopReason::Error | StopReason::Aborted));
                                buf.push(event);
                                if accepted {
                                    if let Some(fb) = fallback.as_ref() {
                                        let mut f = fb.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                        if let Some(sel) = f.chain.current_selector().map(str::to_string) {
                                            f.circuits.close_circuit(&sel);
                                        }
                                        f.chain.reset_attempt_budget();
                                        f.provider_attempt_count = 0;
                                        f.provider_retry_max_attempts = None;
                                        f.escaped_managed_retries = 0;
                                    }
                                    *provider_retry_max_attempts = None;
                                    if *retry_attempt > 0 {
                                        let attempt = u64::from(*retry_attempt);
                                        *retry_attempt = 0;
                                        deferred_retry_end.push(AgentEvent::AutoRetryEnd { success: true, attempt, final_error: None });
                                    }
                                    // 원본 `transaction.flush()`(`agent-loop.ts` 4446): 받아들인 시도는 `message_end`에서 바로 커밋된다.
                                    // 도구 실행(결과 기록)보다 먼저 세션·이벤트로 나가야 assistant 엔트리가 도구 결과 앞에 선다.
                                    committed_left += buf.len();
                                    for e in buf.drain(..) {
                                        let _ = committed_tx.send(e);
                                    }
                                    staged_dirty = false;
                                    attempt_open = false;
                                }
                                continue;
                            }
                            // 관리형 이어가기는 같은 논리 실행의 새 시도라 `agent_start`를 내지 않는다(원본 `!continuesLogicalRun`).
                            if matches!(&event, AgentEvent::AgentStart) && !matches!(kind, RunKind::Prompt | RunKind::Queued) && !*retry_new_run {
                                continue;
                            }
                        }
                        if matches!(&event, AgentEvent::TurnEnd { .. }) {
                            ttsr.on_turn_end();
                        }
                        // 원본 `#markRetryReplayUnsafe`: 이 실행에서 관측 가능한 활동이 나가면 재시도는 더는 깨끗한 재생이 아니다.
                        // `attempt_dirty`는 이 실행 하나의 활동(원본 `attempt scope`의 `isClean`) — 에폭 전체를 보는 `retry_replay_dirty`와 따로 센다.
                        let mark_dirty = marks_retry_dirty(&event);
                        if mark_dirty {
                            *retry_replay_dirty = true;
                            attempt_dirty = true;
                        }
                        if let AgentEvent::MessageEnd { message } = &event {
                            meter.push(message);
                            // 메시지가 끝날 때마다 바로 기록해 중간에 죽어도 세션이 남게 한다.
                            if let Some(s) = session.as_mut().filter(|_| !(*skip_yield_result && matches!(message, Message::ToolResult(t) if t.tool_name == "yield"))) {
                                // 도구 결과에 접혀 전달된 TTSR 알림의 주입 기록은 그 결과 엔트리보다 먼저 적는다(원본 `#settlePerToolTtsrEvent`는 결과 기록 전에 동기로 돈다, 실측 엔트리 차례).
                                if matches!(message, Message::ToolResult(_)) {
                                    for injection in ttsr.take_folded() {
                                        if let Err(e) = s.append_raw_entry("ttsr_injection", crate::ttsr_runtime::injection_entry_fields(&injection)) {
                                            eprintln!("Warning: failed to persist session entry: {e}");
                                        }
                                    }
                                }
                                let written = match message {
                                    // fileMention 표지를 단 사용자 메시지는 원본 `role:"fileMention"`의 `message` 엔트리로 적는다
                                    // (원본 `message_end`의 `fileMention` 분기). 본문은 `custom.details`에 실린다.
                                    Message::User(UserMessage { custom: Some(meta), .. }) if meta.custom_type == "fileMention" => {
                                        s.append_raw_entry("message", vec![("message", meta.details.clone().unwrap_or(serde_json::Value::Null))]).map(|_| ())
                                    }
                                    // custom 메시지는 `custom_message` 엔트리로 적는다(원본 `message_end`의 `role: "custom"` 분기).
                                    Message::User(UserMessage { content, attribution, custom: Some(meta), .. }) => {
                                        s.append_raw_entry("custom_message", custom_message_fields(content, meta, attribution.as_deref())).map(|_| ())
                                    }
                                    _ => s.append_message(message).map(|_| ()),
                                };
                                if let Err(e) = written {
                                    eprintln!("Warning: failed to persist session entry: {e}");
                                }
                                // 도구 결과에 접혀 전달된 TTSR 알림의 주입 기록(원본 `#settlePerToolTtsrDelivery`의 `appendTtsrInjection`).
                                if matches!(message, Message::User(UserMessage { custom: Some(meta), .. }) if meta.custom_type == "ttsr-injection") {
                                    for injection in ttsr.take_folded() {
                                        if let Err(e) = s.append_raw_entry("ttsr_injection", crate::ttsr_runtime::injection_entry_fields(&injection)) {
                                            eprintln!("Warning: failed to persist session entry: {e}");
                                        }
                                    }
                                }
                            }
                        }
                        // 세션 자동 재시도 판정(원본 `#handleRetryableError`는 `#checkCompaction`과 `agent_end` 전달보다 먼저 돈다).
                        // 재시도가 정해지면 이 실행의 `agent_end`와 실행 끝 유지보수는 건너뛴다(원본 `didRetry` → return).
                        // 관리형 폴백 판정(원본 `#handleRetryableError`의 managedFallback 갈래). 시도가 버려지면
                        // 스테이징을 버리고 재시도·체인 이동·소진을 처리하고, 종결이면 스테이징을 되밀어 평소 길로 보낸다.
                        if staged.is_some()
                            && !managed_eval_done
                            && let AgentEvent::AgentEnd { messages, .. } = &event
                        {
                            managed_eval_done = true;
                            let buf = staged.take().unwrap_or_default();
                            let mut exhausted: Option<String> = None;
                            let mut discarded_terminal: Option<String> = None;
                            let mut failed_msg: Option<AssistantMessage> = None;
                            let mut discard = false;
                            // 이스케이프 폐기 소진의 꼬리 알림(원본: 끝 메시지가 `agent_end` 처리기의 재시도 판정에 들어가
                            // 이미 소진된 사슬의 문구를 알린다). 끝 메시지 뒤·`agent_end` 앞에 나간다.
                            let mut notice_after: Option<String> = None;
                            let escaped_end = matches!(&event, AgentEvent::AgentEnd { stop_reason: Some(r), .. } if r == gjc_agent::ESCAPED_DISCARDED_STOP);
                            {
                                let mut fb_guard = fallback.as_ref().map(|f| f.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                                if escaped_end && let Some(fb) = fb_guard.as_mut() {
                                    let fb: &mut FallbackRuntime = fb;
                                    let escaped_retry = || PendingRetry { attempt: 0, max_attempts: 0, delay_ms: 0, error_message: String::new(), unbounded: false, new_run: false, escaped: true };
                                    match escaped_managed_decision(fb, &cfg.model, now_ms()) {
                                        EscapedDecision::Retry => {
                                            *pending_retry = Some(escaped_retry());
                                            discard = true;
                                        }
                                        EscapedDecision::Advance(res) => {
                                            let res = *res;
                                            if res.moved {
                                                port.emit_unscoped(&AgentEvent::ModelFallbackSwitched {
                                                    event_id: SessionManager::new_session_id(),
                                                    from: res.from,
                                                    to: res.to,
                                                    reason: "escaped_non_ascii".into(),
                                                    role: "default".into(),
                                                    scope: "session".into(),
                                                    active_index: res.active_index as u64,
                                                    chain_length: res.chain_length as u64,
                                                    attempts_used: 1,
                                                });
                                            }
                                            pending_model_switch = Some((res.model, res.api_key));
                                            *pending_retry = Some(escaped_retry());
                                            discard = true;
                                        }
                                        EscapedDecision::Terminal(text) => {
                                            notice_after = Some(fb.chain.exhaustion_error());
                                            fb.chain.reset_for_new_turn();
                                            discarded_terminal = Some(text);
                                        }
                                    }
                                    failed_msg = last_assistant(messages).cloned();
                                } else if let (Some(fb), Some(msg)) = (fb_guard.as_mut(), last_assistant(messages).cloned().filter(|m| m.stop_reason == StopReason::Error))
                                {
                                    let fb: &mut FallbackRuntime = fb;
                                    let retry_settings = gjc_ai::session_retry::RetrySettings::from_lookup(|k| settings.get(k).cloned());
                                    let ctx = gjc_ai::session_retry::ManagedEval {
                                        scope_clean: !(attempt_dirty || staged_dirty),
                                        run_clean: !(*retry_replay_dirty || staged_dirty),
                                        retry_attempt: *retry_attempt,
                                        cancelled: cancel.is_cancelled(),
                                        provider_retry_max_attempts: fb.provider_retry_max_attempts,
                                        provider_attempt_count: fb.provider_attempt_count,
                                        context_window: cfg.model.context_window,
                                        now_ms: now_ms(),
                                        base_delay_ms: retry_settings.base_delay_ms,
                                        max_delay_ms: retry_settings.max_delay_ms,
                                        circuit_cooldown_ms: fb.circuit_cooldown_ms,
                                        circuit_max_cooldown_ms: fb.circuit_max_cooldown_ms,
                                        rand: rand::random::<f64>(),
                                    };
                                    // 원본 agent-loop `managedRetryableFailure`가 거짓인 실패는 버리지 않고 커밋한다.
                                    let committed = !gjc_ai::session_retry::managed_retryable_failure(&msg);
                                    let decision = gjc_ai::session_retry::evaluate_managed(&msg, &cfg.model, &ctx, &mut fb.chain, &mut fb.circuits);
                                    fb.provider_retry_max_attempts = decision.provider_retry_max_attempts;
                                    match decision.verdict {
                                        gjc_ai::session_retry::ManagedVerdict::Terminal => {}
                                        gjc_ai::session_retry::ManagedVerdict::Retry { attempt, max_attempts, delay_ms, error_message } => {
                                            *retry_attempt = attempt;
                                            *pending_retry = Some(PendingRetry { attempt, max_attempts, delay_ms, error_message, unbounded: false, new_run: committed, escaped: false });
                                            if committed {
                                                committed_retry = true;
                                            } else {
                                                discard = true;
                                            }
                                        }
                                        gjc_ai::session_retry::ManagedVerdict::Advance { attempts_used, max_attempts, error_message, trigger, .. } => {
                                            // 원본: 진행하면 제공자 한도 누적·제공자 시도 수를 지우고 다음 셀렉터를 해석한다.
                                            let fb_session_id = fb.session_id.clone();
                                            let fb_registry = fb.registry.clone();
                                            let resolved = gjc_ai::session_retry::resolve_advance(
                                                &mut fb.chain,
                                                &mut fb.circuits,
                                                &fb_session_id,
                                                ctx.now_ms,
                                                |sel| resolve_fallback_selector(&fb_registry, sel),
                                            );
                                            fb.provider_attempt_count = 0;
                                            if let Some(res) = resolved {
                                                pending_model_switch = Some((res.model, res.api_key));
                                                *retry_attempt = attempts_used;
                                                if res.moved {
                                                    let switched = AgentEvent::ModelFallbackSwitched {
                                                        event_id: SessionManager::new_session_id(),
                                                        from: res.from,
                                                        to: res.to,
                                                        reason: trigger.as_str().into(),
                                                        role: "default".into(),
                                                        scope: "session".into(),
                                                        active_index: res.active_index as u64,
                                                        chain_length: res.chain_length as u64,
                                                        attempts_used: u64::from(attempts_used),
                                                    };
                                                    // 커밋 갈래의 사슬 이동은 원본 재시도 continuation(`#advanceDefaultFallback`)이 내므로
                                                    // 커밋된 시도의 `turn_end` 뒤, `auto_retry_start` 앞에 나간다.
                                                    if committed {
                                                        committed_switch = Some(switched);
                                                    } else {
                                                        port.emit_unscoped(&switched);
                                                    }
                                                }
                                                *pending_retry = Some(PendingRetry { attempt: attempts_used, max_attempts, delay_ms: 0, error_message, unbounded: false, new_run: committed, escaped: false });
                                                if committed {
                                                    committed_retry = true;
                                                } else {
                                                    discard = true;
                                                }
                                            } else {
                                                // 원본 진행 실패 갈래: 소진 표지·`retryAttempt = 0`(auto_retry_end를 내지 않는다)·사슬 리셋.
                                                fb.exhausted_last_turn = true;
                                                *retry_attempt = 0;
                                                let message = fb.chain.exhaustion_error();
                                                fb.chain.reset_for_new_turn();
                                                if committed {
                                                    committed_notice = Some(message);
                                                } else {
                                                    exhausted = Some(message);
                                                }
                                            }
                                        }
                                        gjc_ai::session_retry::ManagedVerdict::Exhausted { message } => {
                                            // 원본 `outcome === "exhausted"` 갈래: 소진 표지를 켜고 사슬을 돌린다.
                                            fb.exhausted_last_turn = true;
                                            // 커밋 갈래(원본 `managedOutcome=false`)의 소진은 알림만 내고 끝 메시지는 그대로 둔다.
                                            if committed {
                                                committed_notice = Some(message);
                                            } else {
                                                exhausted = Some(message);
                                            }
                                        }
                                        gjc_ai::session_retry::ManagedVerdict::TerminalDiscarded { .. } if committed => {}
                                        gjc_ai::session_retry::ManagedVerdict::TerminalDiscarded { error_message } => {
                                            // 원본 `!trigger`의 `#managedFallbackExhaustionDecision`: 알림·소진 표지 없이
                                            // 본문을 지운 끝 메시지만 낸다.
                                            discarded_terminal = Some(error_message);
                                        }
                                    }
                                    failed_msg = Some(msg);
                                }
                            }
                            // 원본 관리형 취소 갈래(`{stopReason:"cancelled"}`의 requestRunTerminal): 쥔 이벤트는
                            // 버리고 `agent_end`만 낸다(메시지는 커밋하지 않는다).
                            if cancel.is_cancelled() {
                                port.emit(&AgentEvent::AgentEnd { messages: Vec::new(), stop_reason: Some("cancelled".into()), maintenance_outcome: None });
                                tx_replay = None;
                                continue;
                            }
                            let terminal_outcome = exhausted.map(|m| (m, true)).or(discarded_terminal.map(|m| (m, false)));
                            if let Some((err, with_notice)) = terminal_outcome {
                                // 원본 `#managedFallbackExhaustionMessage` + `requestRunTerminal`: 버린 메시지를 복제해
                                // 본문을 지우고 이 문구를 싣는다. 소진 갈래만 알림을 내고(`emitNotice`), 둘 다 `agent_end`는
                                // 붙이지 않는다(`stopReason`은 "cancelled"만 전파된다).
                                let mut terminal = failed_msg.unwrap_or_else(|| AssistantMessage::empty(cfg.model.api.as_str(), &cfg.model.provider, &cfg.model.id));
                                terminal.content = vec![AssistantContent::Text(gjc_core::TextContent { text: String::new(), text_signature: None })];
                                terminal.extra.remove("providerPayload");
                                terminal.stop_reason = StopReason::Error;
                                terminal.error_message = Some(err.clone());
                                terminal.timestamp = now_ms();
                                let terminal_msg = Message::Assistant(terminal.clone());
                                if with_notice {
                                    port.emit_unscoped(&AgentEvent::Notice { level: "error".into(), message: err.clone(), source: Some("fallback".into()) });
                                }
                                port.emit_unscoped(&AgentEvent::MessageStart { message: terminal_msg.clone() });
                                port.emit_unscoped(&AgentEvent::MessageEnd { message: terminal_msg.clone() });
                                if let Some(s) = session.as_mut()
                                    && let Err(e) = s.append_message(&terminal_msg)
                                {
                                    eprintln!("Warning: failed to persist session entry: {e}");
                                }
                                if let Some(notice) = notice_after.take() {
                                    port.emit_unscoped(&AgentEvent::Notice { level: "error".into(), message: notice, source: Some("fallback".into()) });
                                }
                                // 원본 `agent_end` 처리기의 꼬리: 앞 재시도가 있었으면 끝난 것으로 알린다.
                                if *retry_attempt > 0 {
                                    port.emit_unscoped(&AgentEvent::AutoRetryEnd { success: false, attempt: u64::from(*retry_attempt), final_error: Some(err.clone()) });
                                    *retry_attempt = 0;
                                }
                                port.emit(&AgentEvent::AgentEnd { messages: vec![terminal_msg], stop_reason: None, maintenance_outcome: None });
                                exhaustion_message = Some(terminal);
                                tx_replay = None;
                                continue;
                            }
                            if discard {
                                // 버린 시도(재시도·체인 이동): 스테이징·`agent_end` 모두 버리고 송신자도 닫는다.
                                tx_replay = None;
                                continue;
                            }
                            // 종결(버리지 않음): 스테이징을 되밀어 평소 길로 보낸다. `agent_end`도 다시 넣어
                            // 비관리 평가와 같은 자리에서 처리된다.
                            if let Some(replay) = tx_replay.take() {
                                replay_buf_left = buf.len();
                                replay_unscoped_left = deferred_retry_end.len();
                                for e in buf {
                                    let _ = replay.send(e);
                                }
                                // 받아들인 시도의 `auto_retry_end`는 마지막 `turn_end` 뒤·`agent_end` 앞에 재생한다.
                                for e in deferred_retry_end.drain(..) {
                                    let _ = replay.send(e);
                                }
                                let _ = replay.send(event);
                            }
                            continue;
                        }
                        let mut retry_decided = false;
                        if matches!(&event, AgentEvent::AgentEnd { .. }) {
                            // 관리형 커밋 갈래: 알림은 `agent_end` 처리 중(끝 메시지·auto_retry_end보다 앞)에 나가고,
                            // 재시도가 정해졌으면 이 실행의 `agent_end`를 내지 않는다.
                            if let Some(notice) = committed_notice.take() {
                                port.emit_unscoped(&AgentEvent::Notice { level: "error".into(), message: notice, source: Some("fallback".into()) });
                            }
                            if let Some(switched) = committed_switch.take() {
                                port.emit_unscoped(&switched);
                            }
                            retry_decided = std::mem::take(&mut committed_retry);
                        }
                        // 유지보수 실패 터미널(`agent_end.stopReason == "maintenance"`)의 검사 이벤트(원본은 `agent_end` 뒤의 다음 검사가 낸다).
                        let mut post_terminal_events: Vec<AgentEvent> = Vec::new();
                        if let AgentEvent::AgentEnd { messages, maintenance_outcome, .. } = &mut event
                            && let Some(last) = messages.iter_mut().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None })
                        {
                            // 원본: 유지보수 실패가 끝낸 실행의 합성 오류는 다시 보내지 않는다(고치지 못한 컨텍스트를 그대로 다시 보내게 된다).
                            let maintenance_failed = maintenance_outcome.as_deref() == Some("failed");
                            let retry_settings = gjc_ai::session_retry::RetrySettings::from_lookup(|k| settings.get(k).cloned());
                            // 관리형 폴백 실행은 위 관리형 판정이 다 다룬다(원본은 `managedFallback` 한 갈래만 탄다).
                            // 할 일 알림의 이어 가기에서 난 오류는 다시 시도하지 않는다(원본 `isReminderContinuationError`).
                            let retryable = !managed_eval_done
                                && !maintenance_failed
                                && !reminder_run
                                && last.stop_reason == StopReason::Error
                                && gjc_ai::session_retry::is_retryable_error(last, &cfg.model, cfg.model.context_window, retry_settings.enabled, false);
                            if retryable {
                                let now = now_ms();
                                let decision = gjc_ai::session_retry::evaluate(last, &cfg.model, &gjc_ai::session_retry::Eval {
                                    settings: retry_settings,
                                    legacy_configured: gjc_ai::session_retry::legacy_retry_configured(|k| settings.has_explicit(k) || (k == "retry.enabled" && *retry_auto_override)),
                                    run_clean: !*retry_replay_dirty,
                                    scope_clean: !attempt_dirty,
                                    attempt: *retry_attempt,
                                    cancelled: cancel.is_cancelled(),
                                    provider_retry_max_attempts: *provider_retry_max_attempts,
                                    first_event_started_ms: *first_event_started_ms,
                                    now_ms: now,
                                    context_window: cfg.model.context_window,
                                }, &mut |class, hint| match credential_registry.as_deref() {
                                    Some(registry) => crate::credential_rotation::mark_failed_credential(registry, &cfg.model, class, hint),
                                    None => gjc_ai::session_retry::CredentialMark::Unchanged,
                                });
                                *provider_retry_max_attempts = decision.provider_retry_max_attempts;
                                // 원본 `#stampQuotaRetryableAt`: 같은 종류 자격이 모두 막혔으면 오류 글 끝에 풀리는 시각을 붙인다(같은 메시지 객체).
                                if let Some(at) = decision.quota_retryable_at_ms {
                                    let text = gjc_ai::session_retry::attach_retryable_at_hint(last.error_message.as_deref(), at);
                                    error_rewrite = Some(text.clone());
                                    last.error_message = Some(text);
                                }
                                if decision.start_first_event_timer {
                                    *first_event_started_ms = Some(now);
                                }
                                match decision.outcome {
                                    gjc_ai::session_retry::Outcome::Retry { attempt, max_attempts, retry_after_ms, unbounded } => {
                                        *retry_attempt = attempt;
                                        *pending_retry = Some(PendingRetry {
                                            attempt,
                                            max_attempts,
                                            // 원본: 자격을 옮긴 재시도는 기다리지 않는다. 새 키는 요청마다 키를 다시 푸는 `stream_fn`이 막힌 행을 건너뛰어 고른다.
                                            delay_ms: if decision.credential_rotated {
                                                0
                                            } else {
                                                gjc_ai::session_retry::retry_delay_ms(retry_settings.base_delay_ms, retry_settings.max_delay_ms, attempt, retry_after_ms, rand::random::<f64>())
                                            },
                                            error_message: last.error_message.clone().unwrap_or_else(|| "Unknown error".into()),
                                            unbounded,
                                            new_run: false,
                                            escaped: false,
                                        });
                                        retry_decided = true;
                                    }
                                    gjc_ai::session_retry::Outcome::Exhausted { rewritten } => {
                                        // 원본: 제공자 한도·첫 이벤트 타임아웃 소진은 `errorMessage`를 접두 문구로 고친다.
                                        if let Some(text) = rewritten {
                                            error_rewrite = Some(text.clone());
                                            last.error_message = Some(text);
                                        }
                                    }
                                    gjc_ai::session_retry::Outcome::NoRetry => {}
                                }
                            }
                            // 앞 재시도의 마지막 응답이 정착했다: 결과를 `agent_end` 직전에 닫는다(원본 `auto_retry_end`).
                            if !retry_decided {
                                if !matches!(last.stop_reason, StopReason::Error | StopReason::Aborted) {
                                    // 원본: 오류 없이 끝난 응답은 제공자 한도를 지운다.
                                    *provider_retry_max_attempts = None;
                                }
                                if *retry_attempt > 0 {
                                    let attempt = u64::from(*retry_attempt);
                                    *retry_attempt = 0;
                                    if !matches!(last.stop_reason, StopReason::Error | StopReason::Aborted) {
                                        port.emit_unscoped(&AgentEvent::AutoRetryEnd { success: true, attempt, final_error: None });
                                    } else {
                                        port.emit_unscoped(&AgentEvent::AutoRetryEnd { success: false, attempt, final_error: last.error_message.clone() });
                                    }
                                }
                            }
                        }
                        // 원본 `agent_end` 처리기는 목표 집계(`onAgentEnd`)를 압축 검사보다 먼저 한다(실측 wfultragoal: `goal_updated` →
                        // `auto_compaction_start`, 세션 `mode_change` → `compaction`).
                        let goal_flushed_early = !retry_decided && matches!(&event, AgentEvent::AgentEnd { .. });
                        if goal_flushed_early {
                            goal_ref.observe(&event);
                            write_goal_effects(session, goal_ref.take_effects(), |e| port.emit(&e));
                        }
                        // 실행이 끝나면 `agent_end`를 내기 전에 마지막 응답의 사용량을 본다(원본 `#checkCompaction`, 실측 순서).
                        if !retry_decided
                            && let AgentEvent::AgentEnd { messages, stop_reason, .. } = &event
                            && let Some(last) = last_assistant(messages).cloned()
                            && let Some(s) = session.as_mut()
                        {
                            let context: Vec<Message> = base.iter().chain(messages).cloned().collect();
                            // 유지보수 실패(`stopReason: "maintenance"`)로 끝난 실행만 검사 이벤트를 `agent_end` 뒤로 미룬다:
                            // 원본 `agent_end` 처리기가 그 실행의 터미널 검사를 건너뛰고, 합성된 오류 응답의 오버플로 복구는
                            // 다음 프롬프트의 `#checkCompaction`이 낸다(실측 `ssig`: `agent_end` → overflow 복구 → 프롬프트 앞 서명 건너뜀).
                            // 그 밖의 오류 터미널(제공자 요청의 오버플로)은 원본 `context_overflow_discarded`의 연속이라 `agent_end` 앞에 낸다
                            // (실측 `overflowtiny`·`overflow2`). 이어 가기가 걸려 `agent_end`가 안 나가도 그 자리에서 비운다.
                            let maintenance_terminal = matches!(stop_reason.as_deref(), Some("maintenance"));
                            if maintenance_terminal {
                                after_run = maintainer.after_assistant(UsageCheck::RunEnd(&last), &context, injected_contexts, s, cfg, cancel, |event| post_terminal_events.push(event.clone())).await;
                            } else {
                                after_run = maintainer.after_assistant(UsageCheck::RunEnd(&last), &context, injected_contexts, s, cfg, cancel, |event| port.emit_unscoped(event)).await;
                                sync_port_transcript(port, Some(s));
                            }
                        }
                        // 목표 집계와 그 전이가 쌓은 엔트리·이벤트는 이 이벤트보다 먼저 나간다(실측: `goal_updated`가 `tool_execution_end` 앞).
                        // 원본 `tool_execution_end`(bash, 오류 아님) → `#activatePendingGjcGoalModeRequest`. 원본 처리기는 비동기라
                        // 실측에서 목표 생성(`mode_change`·`goal_updated`)은 그 턴의 `turn_end` 뒤, 다음 `turn_start` 앞에 나오고
                        // steer로 보낸 컨텍스트는 다음 응답 뒤에 모델에 닿는다. 실행이 끝났으면 steer 없이 켠다(다음 프롬프트가 싣는다).
                        if matches!(&event, AgentEvent::ToolExecutionEnd { tool_name, is_error: false, .. } if tool_name == "bash") {
                            goal_request_armed = true;
                        }
                        if goal_request_armed && matches!(&event, AgentEvent::TurnStart | AgentEvent::AgentEnd { .. }) {
                            goal_request_armed = false;
                            let streaming = matches!(&event, AgentEvent::TurnStart);
                            activate_goal_request(workflow, goal_ref, settings, *no_tools, streaming.then_some(&**goal_steer));
                        }
                        // 도구 끝: 도구가 실행 중에 낸 전이(`goal` 도구)는 `tool_execution_end` 앞에 나간다. 그 뒤 도구 경계 집계
                        // (원본 비동기 `onToolCompleted`)의 `goal_updated`는 실측대로 `message_start toolResult` 뒤, `message_end` 앞에 나간다.
                        let tool_end = matches!(&event, AgentEvent::ToolExecutionEnd { .. });
                        if tool_end {
                            write_goal_effects(session, goal_ref.take_effects(), |e| port.emit(&e));
                        }
                        if !goal_flushed_early {
                            goal_ref.observe(&event);
                        }
                        // 스트리밍 중에 일찍 시작한 도구(`goal`)가 쌓은 전이는 그 호출을 담은 어시스턴트 메시지가 끝나 적힌 뒤에 쓴다
                        // (원본 실측: 어시스턴트 엔트리 → `mode_change`). 스트림 이벤트에서 비우면 도구 속도에 따라 순서가 뒤바뀐다.
                        if !matches!(&event, AgentEvent::MessageStart { .. } | AgentEvent::MessageUpdate { .. }) {
                            if !tool_end {
                                write_goal_effects(session, goal_ref.take_effects(), |e| port.emit(&e));
                            }
                            write_tool_selections(session, toolset_ref);
                        }
                        // 유지보수·재시도가 이어 가기를 걸었으면 이 실행은 끝나지 않은 것이다: `agent_end`를 내지 않는다(원본 `suppressPredecessorAgentEnd`·`didRetry` return).
                        // 할 일 알림이 뒤따를 실행도 끝나지 않은 것이다(원본 `suppressPredecessorAgentEnd`). 판정은 실행 뒤
                        // `goal_after_run`(심화 면접 → 목표 → 할 일 차례)과 같아야 한다.
                        let todo_follows = !retry_decided
                            && matches!(&event, AgentEvent::AgentEnd { messages, .. } if crate::goal::settled_assistant(messages).is_some_and(|last| {
                                workflow.stop_reason().as_deref() != Some(crate::workflow_state::DEEP_INTERVIEW_INTERVIEWING_STOP)
                                    && !goal_ref.would_remind(last)
                                    && matches!(crate::todo_reminder::check(&todo.phases_value(), settings, goal_ref, *todo_reminder_count), crate::todo_reminder::Check::Remind(_))
                            }));
                        if !(matches!(&event, AgentEvent::AgentEnd { .. }) && (retry_decided || todo_follows || extensions.next_turn_triggered() || maintainer.has_follow_up() || ttsr.will_resume(matches!(&event, AgentEvent::AgentEnd { messages, .. } if last_assistant(messages).is_some_and(|a| matches!(a.stop_reason, StopReason::Aborted | StopReason::Error)))))) {
                            // 사이드카 쓰기를 이벤트 전달보다 먼저 한다(원본은 쓰기를 먼저 줄 세우고 전달한다).
                            sidecar.observe(&event);
                            if matches!(&event, AgentEvent::AgentEnd { .. })
                                && let Some(summary) = cfg.run_summary.as_ref().and_then(|slot| slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take())
                            {
                                port.run_summary(summary);
                            }
                            if replay_buf_left > 0 {
                                replay_buf_left -= 1;
                                port.emit(&event);
                            } else if replay_unscoped_left > 0 {
                                replay_unscoped_left -= 1;
                                port.emit_unscoped(&event);
                            } else {
                                port.emit(&event);
                            }
                            if matches!(&event, AgentEvent::MessageEnd { .. }) {
                                port.context_percent(meter.percent(cfg));
                            }
                            // 원본 `message_end`: 공급자가 fast 모드를 빼고 다시 보냈으면 그 공급자를 자동 끔으로 표시하고 한 번만 경고한다.
                            if let AgentEvent::MessageEnd { message: Message::Assistant(a) } = &event
                                && a.extra.get("disabledFeatures").and_then(serde_json::Value::as_array).is_some_and(|f| f.iter().any(|x| x == "priority"))
                                && matches!(cfg.options.service_tier.as_deref(), Some("priority" | "claude-only"))
                                && fast_auto_disabled.insert(cfg.model.provider.clone())
                            {
                                port.emit_unscoped(&AgentEvent::Notice {
                                    level: "warning".into(),
                                    message: "Priority/fast mode rejected for this model; retried without it. Fast mode is off for this model until you re-enable it with /fast on.".into(),
                                    source: Some("priority".into()),
                                });
                            }
                        } else if matches!(&event, AgentEvent::AgentEnd { .. }) {
                            // 내지 않는 `agent_end`의 집계는 버린다.
                            if let Some(slot) = &cfg.run_summary {
                                slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                            }
                        }
                        // 유지보수 실패로 끝난 실행의 터미널 검사 이벤트는 `agent_end` 뒤에 낸다(실측 `ssig`).
                        let had_post_terminal = !post_terminal_events.is_empty();
                        for event in post_terminal_events.drain(..) {
                            port.emit_unscoped(&event);
                        }
                        if had_post_terminal {
                            sync_port_transcript(port, session.as_ref());
                        }
                        // 프롬프트 앞의 검사가 걸어 둔 자동 계속 알림은 프롬프트의 사용자 메시지 뒤에 나온다(실측 순서).
                        if matches!(&event, AgentEvent::MessageEnd { message: Message::User(_) })
                            && let Some(notice) = maintainer.take_continue_notice()
                        {
                            port.emit_unscoped(&notice);
                        }
                    }
                    // `move_session`: 이벤트를 먼저 비운 뒤(위 `biased`) 세션 파일과 아티팩트 폴더를 옮기고 루프에 새 cwd를 올린다.
                    // 제목 요청의 결과: 첫 어시스턴트 메시지를 적기 전이면 헤더에, 뒤면 `header_patch`로 들어간다.
                    Some(reply) = title.rx.recv() => title.apply(session, reply),
                    Some(name) = rename_rx.recv() => {
                        if let Some(Err(e)) = session.as_mut().map(|s| s.set_title(&name, "user")) {
                            eprintln!("Warning: failed to persist session entry: {e}");
                        }
                    }
                    Some(MoveRequest { to, reply }) = move_rx.recv() => {
                        let moved = match session.as_mut() {
                            Some(s) => s.move_to(paths, &to).map(|()| Some(s.artifacts_dir())).map_err(|e| e.to_string()),
                            None => Ok(None),
                        };
                        if let Ok(artifacts) = &moved {
                            live_ref.update(|l| {
                                l.cwd = Some(to.clone());
                                if let Some(dir) = artifacts {
                                    l.artifacts_dir = Some(Some(dir.clone()));
                                }
                            });
                            // 큰 폴더를 여기서 훑으면 이벤트 처리가 멎는다: 다음 프롬프트가 백그라운드 스레드에서 훑는다.
                            *tree = WorkspaceTree::default();
                            *tree_at = None;
                            *tree_rescope = true;
                            *cwd = to;
                        }
                        let _ = reply.send(moved.map(|_| ()));
                    }
                    Some((context, reply)) = maintain_rx.recv() => {
                        let had_promotion = maintainer.promotion().is_some();
                        let outcome = match session.as_mut() {
                            Some(s) => maintainer.run(&context, s, cfg, cancel, |event| port.emit(event)).await,
                            None => Maintenance::NotNeeded,
                        };
                        // 올라탔으면 같은 실행의 다음 요청부터 큰 모델로 보낸다. 실행이 끝나면 `apply_context_promotion`이 기본 설정에 깐다.
                        if !had_promotion && let Some((model, key)) = maintainer.promotion().cloned() {
                            live_ref.update(|l| l.model = Some((Box::new(model.clone()), key.clone())));
                            let mut promoted = cfg.clone();
                            promoted.model = model;
                            promoted.options.api_key = key;
                            promote_next = Some(promoted);
                        }
                        sync_port_transcript(port, session.as_ref());
                        if let Maintenance::Rewritten(context) = &outcome {
                            base = context.clone();
                            meter = UsageMeter::from_history(&base, session.as_ref().map_or(0, SessionManager::latest_compaction_timestamp_ms));
                            port.context_percent(meter.percent(cfg));
                            *retained_volatile = None;
                            goal_ref.reset_context_signature();
                            plan_ref.reset_context_signature();
                        }
                        // 받는 쪽이 사라졌으면 루프가 이미 끝난 것이다.
                        let _ = reply.send(outcome);
                    }
                }
            }
        };
        let (outcome, ()) = tokio::join!(run, drain);
        // 실행이 끝나면 진행 중 스킬이 풀리고(원본 `agent_end`), 루프가 꺼내 가지 못한 skill-prompt는 버린다.
        skill_queue.clear_active();
        skill_queue.clear_pending();
        write_goal_effects(session, goal.take_effects(), |e| port.emit(&e));
        write_tool_selections(session, toolset_ref);
        // 실행 중 도구가 바꾼 요청 구성(활성 도구·시스템 프롬프트·cwd)은 이제부터의 기본값이다.
        let moved = live_ref.take();
        cfg_mut.options.tool_choice = None;
        // 빈 실행이 붙인 도구는 이 실행이 끝난 뒤에야 시스템 프롬프트에 오른다(원본 `refreshBaseSystemPrompt`는 비동기다).
        toolset_ref.refresh_prompt();
        if let Some(tools) = moved.tools {
            cfg_mut.tools = tools;
        }
        if let Some(system_prompt) = moved.system_prompt {
            cfg_mut.system_prompt = system_prompt;
        }
        if let Some(dir) = moved.cwd {
            cfg_mut.cwd = dir;
        }
        if let Some(dir) = moved.artifacts_dir {
            cfg_mut.artifacts_dir = dir;
        }
        let mut answer = last_assistant(&outcome.context).cloned();
        let mut new_messages = outcome.new_messages;
        *last_run_had_tools = new_messages.iter().any(|m| matches!(m, Message::ToolResult(_)));
        if after_run.is_some() {
            *retained_volatile = None;
            goal.reset_context_signature();
            plan.reset_context_signature();
        }
        *history = after_run.unwrap_or(outcome.context);
        if let Some((model, key)) = pending_model_switch {
            // 사슬 이동: 다음 실행부터 새 모델·키를 쓴다(원본 `setModelAuthoritatively` + `apiKey`).
            cfg_mut.model = model;
            cfg_mut.options.api_key = key;
        }
        if let Some(terminal) = exhaustion_message {
            // 원본 `requestRunTerminal`은 진단 메시지를 appendMessage로 상태에 붙인다: 실패 메시지는 그대로 둔다.
            let msg = Message::Assistant(terminal.clone());
            history.push(msg.clone());
            new_messages.push(msg);
            answer = Some(terminal);
        }
        if let Some(text) = error_rewrite {
            // 원본은 한도 소진의 접두 문구를 같은 메시지 객체에 고친다: 컨텍스트와 `answer`에도 남는다.
            if let Some(Message::Assistant(a)) = history.last_mut() {
                a.error_message = Some(text.clone());
            }
            if let Some(a) = answer.as_mut().filter(|a| a.error_message.is_some()) {
                a.error_message = Some(text);
            }
        }
        Some(Done { answer, new_messages })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::{AssistantMessageEvent, DoneReason, ToolCall};
    use gjc_tools::ToolDiscovery;
    use gjc_tools::skill::SkillBridge;
    use std::sync::Mutex;

    fn after_ctx(result: gjc_core::ToolResult) -> gjc_agent::AfterToolCallContext {
        gjc_agent::AfterToolCallContext {
            assistant_message: gjc_core::AssistantMessage::empty("api", "p", "m"),
            tool_call: ToolCall { id: "c1".into(), name: "t".into(), ..Default::default() },
            args: json!({}),
            is_error: result.is_error,
            result,
            executed: true,
            thrown: true,
            cancel: Cancel::new(),
        }
    }

    /// 결과 후 훅 사슬: 뒤 훅은 앞 훅이 바꾼 결과를 보고, 앞 훅이 지운 details(`Null`)는 뒤 훅이 손대지 않아도 지워진 채 남는다.
    #[tokio::test]
    async fn chain_after_hooks_feeds_first_result_into_second() {
        let first: gjc_agent::AfterToolCallHook = Arc::new(|_ctx| {
            Box::pin(async { Some(gjc_agent::AfterToolCallResult { content: Some(vec![gjc_core::UserContentBlock::text("recovered")]), details: Some(serde_json::Value::Null), is_error: Some(false) }) })
        });
        let seen = Arc::new(Mutex::new(None));
        let seen_in = seen.clone();
        let second: gjc_agent::AfterToolCallHook = Arc::new(move |ctx: gjc_agent::AfterToolCallContext| {
            *seen_in.lock().unwrap() = Some((ctx.is_error, ctx.result.details.clone(), ctx.result.content.len()));
            Box::pin(async { None })
        });
        let failed = gjc_core::ToolResult::error("boom").with_details(json!({"failureKind": "execution"}));
        let chained = chain_after_hooks(Some(first.clone()), Some(second)).unwrap();
        let out = chained(after_ctx(failed.clone())).await.expect("앞 훅이 바꿨다");
        assert_eq!(*seen.lock().unwrap(), Some((false, None, 1)));
        assert_eq!(out.is_error, Some(false));
        assert_eq!(out.details, Some(serde_json::Value::Null));
        // 뒤 훅이 덮어쓰면 그 칸이 이긴다.
        let second: gjc_agent::AfterToolCallHook = Arc::new(|_ctx| Box::pin(async { Some(gjc_agent::AfterToolCallResult { details: Some(json!({"later": true})), ..Default::default() }) }));
        let out = chain_after_hooks(Some(first), Some(second)).unwrap()(after_ctx(failed.clone())).await.unwrap();
        assert_eq!(out.details, Some(json!({"later": true})));
        assert_eq!(out.is_error, Some(false));
        // 앞 훅이 바꾸지 않으면 뒤 훅의 답이 그대로다.
        let none: gjc_agent::AfterToolCallHook = Arc::new(|_ctx| Box::pin(async { None }));
        assert!(chain_after_hooks(Some(none.clone()), Some(none)).unwrap()(after_ctx(failed)).await.is_none());
    }

    /// 이벤트를 모으기만 하는 출구.
    struct Sink;
    impl Port for Sink {
        fn begin_run(&mut self, _injected: Vec<serde_json::Value>) {}
        fn emit(&mut self, _event: &AgentEvent) {}
        fn emit_unscoped(&mut self, _event: &AgentEvent) {}
    }

    /// 모의 모델이 든 에이전트 디렉터리와 시작 폴더를 만든다.
    fn setup(root: &Path) -> (Paths, PathBuf, Args) {
        let paths = Paths::with_agent_dir(root.join(".gjc").join("agent"));
        std::fs::create_dir_all(paths.agent_dir()).unwrap();
        std::fs::write(paths.models_yml(), "providers:\n  mock:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}]\n").unwrap();
        let from = root.join("from");
        std::fs::create_dir_all(from.join("sub")).unwrap();
        (paths, from, Args { model: Some("mock/m".into()), ..Default::default() })
    }

    fn start(root: &Path, args: &Args, overrides: serde_json::Value) -> (Runtime, Paths, PathBuf) {
        let (paths, from, _) = setup(root);
        let mut selection = Selection::resolve(args, &paths, &from).unwrap();
        selection.settings = selection.settings.with_overrides(overrides);
        (Runtime::start(selection, args, &paths, &from, true), paths, from)
    }

    #[test]
    fn startup_refresh_selectors_follow_original_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, from, _) = setup(dir.path());
        let settings = Settings::load(&paths, &from).with_overrides(serde_json::json!({"modelRoles": {"default": "glm-zcode/glm-4.6:high, pi/default, openai-codex/x"}}));
        let sel = |args: Args| startup_refresh_selectors(&args, &settings);
        // --provider는 접두사가 없을 때만 붙는다.
        assert_eq!(sel(Args { model: Some("m".into()), provider: Some("P".into()), ..Default::default() }), vec!["P/m"]);
        assert_eq!(sel(Args { model: Some("p/m".into()), provider: Some("P".into()), ..Default::default() }), vec!["p/m"]);
        // --credential은 새로 고침을 끄고, 프로필·이어받기는 설정 기본 역할을 쓰지 않는다.
        assert!(sel(Args { model: Some("p/m".into()), credential: Some("c".into()), ..Default::default() }).is_empty());
        assert!(sel(Args { continue_recent: true, ..Default::default() }).is_empty());
        assert!(sel(Args { mpreset: Some("x".into()), ..Default::default() }).is_empty());
        assert_eq!(sel(Args::default()), vec!["glm-zcode/glm-4.6:high", "openai-codex/x"]);
    }

    /// 원본 `shouldOpenModelSelectorOnStartup`: 대화형은 모델을 못 골라도 모델 없이 열고(안내는 models.yml 줄 없이), print는 오류다.
    /// 모델 없이 연 새 세션은 시작 엔트리(model_change·configured_model_chain)를 적지 않는다.
    #[test]
    fn 쉬는_동안_압축_예약은_설정과_마지막_응답의_맥락으로_정한다() {
        let tmp = tempfile::tempdir().unwrap();
        let args = Args { model: Some("mock/m".into()), ..Default::default() };
        let answer = |input: u64, stop: StopReason| {
            let mut a = gjc_core::AssistantMessage::empty("openai-responses", "mock", "m");
            a.usage.input = input;
            a.stop_reason = stop;
            Message::Assistant(a)
        };
        // 꺼져 있으면(기본값) 맥락이 커도 잡지 않는다.
        let (mut rt, _, _) = start(tmp.path(), &args, json!({}));
        rt.history = vec![answer(500_000, StopReason::Stop)];
        assert_eq!(rt.idle_compaction_plan(), None);
        // 대기 시간은 60~3600초로 묶이고, 중단된 응답은 건너뛰고 그 앞 응답의 요청 토큰을 본다.
        let (mut rt, _, _) = start(tmp.path(), &args, json!({"compaction": {"idleEnabled": true, "idleThresholdTokens": 1000, "idleTimeoutSeconds": 5}}));
        rt.history = vec![answer(1000, StopReason::Stop), answer(10, StopReason::Aborted)];
        assert_eq!(rt.current_context_tokens(), 1000);
        assert_eq!(rt.idle_compaction_plan(), Some((1000, std::time::Duration::from_secs(60))));
        rt.history = vec![answer(999, StopReason::Stop)];
        assert_eq!(rt.idle_compaction_plan(), None);
        let (mut rt, _, _) = start(tmp.path(), &args, json!({"compaction": {"idleEnabled": true, "idleThresholdTokens": 1000, "idleTimeoutSeconds": 99999}}));
        rt.history = vec![answer(2000, StopReason::Stop)];
        assert_eq!(rt.idle_compaction_plan(), Some((1000, std::time::Duration::from_secs(3600))));
        // 임계가 0이면 잡지 않는다.
        let (mut rt, _, _) = start(tmp.path(), &args, json!({"compaction": {"idleEnabled": true, "idleThresholdTokens": 0}}));
        rt.history = vec![answer(2000, StopReason::Stop)];
        assert_eq!(rt.idle_compaction_plan(), None);
    }

    #[test]
    fn 대화형은_모델_없이_시작한다() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, from, _) = setup(dir.path());
        let args = Args { model: Some("zz/zz".into()), ..Default::default() };
        let err = Selection::resolve(&args, &paths, &from).err().unwrap();
        assert!(err.starts_with("Model \"zz/zz\" not found\n\nAdvanced manual config remains available at "), "{err}");
        let selection = Selection::resolve_interactive(&args, &paths, &from).unwrap();
        assert_eq!(selection.no_model.as_deref(), Some("Model \"zz/zz\" not found"));
        let mut rt = Runtime::start(selection, &args, &paths, &from, true);
        assert!(!rt.has_model());
        assert_eq!(rt.startup_fallback.take().as_deref(), Some("Model \"zz/zz\" not found"));
        assert!(rt.session.as_ref().is_none_or(|s| s.entries().is_empty()), "모델 없는 시작은 엔트리를 적지 않는다");
        assert_eq!(welcome_model_labels(&rt.cfg.model), ("Unknown", "Unknown"));
        // 모델을 찾으면 대화형도 평소처럼 고른다.
        let args = Args { model: Some("mock/m".into()), ..Default::default() };
        let selection = Selection::resolve_interactive(&args, &paths, &from).unwrap();
        assert!(selection.no_model.is_none());
        assert!(Runtime::start(selection, &args, &paths, &from, true).has_model());
    }

    fn names(tools: &[Arc<dyn AgentTool>]) -> Vec<String> {
        tools.iter().map(|t| t.name().to_string()).collect()
    }

    fn inventory(system_prompt: &[String]) -> Vec<String> {
        let main = &system_prompt[0];
        let (start, end) = (main.find("<inventory>").unwrap(), main.find("</inventory>").unwrap());
        main[start + "<inventory>\n".len()..end].lines().filter(|l| !l.is_empty()).map(str::to_string).collect()
    }

    /// 요청마다 (도구 이름들, 시스템 프롬프트)를 기록하며 미리 정한 응답을 내는 스트림 함수.
    type Seen = Arc<Mutex<Vec<(Vec<String>, String)>>>;
    fn scripted(responses: Vec<(StopReason, Vec<AssistantContent>)>) -> (gjc_agent::StreamFn, Seen) {
        let seen: Seen = Arc::default();
        let queue = Arc::new(Mutex::new(responses.into_iter().collect::<std::collections::VecDeque<_>>()));
        let log = seen.clone();
        let stream: gjc_agent::StreamFn = Arc::new(move |_m, ctx, _o, _c| {
            log.lock().unwrap().push((ctx.tool_list().iter().map(|t| t.name.clone()).collect(), ctx.system_prompt.join("\n")));
            let (stop, content) = queue.lock().unwrap().pop_front().expect("응답이 모자랍니다");
            let mut msg = AssistantMessage::empty("openai-responses", "mock", "m");
            msg.content = content;
            msg.stop_reason = stop;
            let reason = if stop == StopReason::ToolUse { DoneReason::ToolUse } else { DoneReason::Stop };
            let start = AssistantMessage::empty("openai-responses", "mock", "m");
            Box::pin(futures::stream::iter(vec![AssistantMessageEvent::Start { partial: Arc::new(start) }, AssistantMessageEvent::Done { reason, message: msg }]))
        });
        (stream, seen)
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall { id: id.into(), name: name.into(), arguments: args, ..Default::default() })
    }

    fn text(s: &str) -> AssistantContent {
        AssistantContent::Text(gjc_core::TextContent { text: s.into(), text_signature: None })
    }

    #[test]
    fn 기본_도구_목록은_원본_차례이고_print와_호스트가_같다() {
        let tmp = tempfile::tempdir().unwrap();
        let (rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        // 원본 차례 `read,bash,edit,find,search,search_tool_bm25,skill_discovery,write,skill,goal,move_session,resolve`. `todo_write`는 숨어 있다.
        assert_eq!(names(&rt.cfg.tools), ["read", "bash", "edit", "find", "search", "search_tool_bm25", "skill_discovery", "write", "skill", "goal", "move_session", "resolve"]);
        assert_eq!(names(&rt.toolset.active()), names(&rt.cfg.tools));
    }

    #[test]
    fn 시스템_프롬프트의_도구_목록은_활성_도구를_원본_라벨로_싣고_도구_찾기_블록이_붙는다() {
        let tmp = tempfile::tempdir().unwrap();
        let (rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let expected = [
            "- Read: `read`",
            "- Bash: `bash`",
            "- Edit: `edit`",
            "- Find: `find`",
            "- Search: `search`",
            "- SearchTools: `search_tool_bm25`",
            "- SkillDiscovery: `skill_discovery`",
            "- Write: `write`",
            "- Skill: `skill`",
            "- Goal: `goal`",
            "- Move Session: `move_session`",
            "- Resolve: `resolve`",
        ];
        assert_eq!(inventory(&rt.cfg.system_prompt), expected);
        let main = &rt.cfg.system_prompt[0];
        assert!(main.contains("<tool-discovery>\nUse `search_tool_bm25` to activate hidden tools when a purpose-built capability would improve the task;"));
        assert!(main.contains("Do not claim a web search, browser action, integration, or subagent ran without that tool's result.\n</tool-discovery>"));
        // 블록은 도구 목록 `</inventory>` 바로 뒤에 온다.
        assert!(main.contains("</inventory>\n\n<tool-discovery>"));
    }

    #[test]
    fn 도구_찾기를_끄면_도구와_블록이_없고_숨은_도구는_처음부터_활성이다() {
        let tmp = tempfile::tempdir().unwrap();
        let (rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({"tools": {"discoveryMode": "off"}}));
        let active = names(&rt.cfg.tools);
        assert!(!active.contains(&"search_tool_bm25".to_string()));
        assert!(active.contains(&"todo_write".to_string()), "{active:?}");
        assert!(!rt.cfg.system_prompt[0].contains("<tool-discovery>"));
    }

    #[test]
    fn tools_옵션은_그_도구와_goal만_싣는다() {
        let tmp = tempfile::tempdir().unwrap();
        let args = Args { model: Some("mock/m".into()), tools: Some(vec!["read".into(), "todo_write".into()]), ..Default::default() };
        let (rt, _, _) = start(tmp.path(), &args, json!({}));
        assert_eq!(names(&rt.cfg.tools), ["read", "goal", "todo_write"]);
        let tmp = tempfile::tempdir().unwrap();
        let args = Args { model: Some("mock/m".into()), no_tools: true, ..Default::default() };
        let (rt, _, _) = start(tmp.path(), &args, json!({}));
        assert!(rt.cfg.tools.is_empty());
        assert!(!rt.cfg.system_prompt[0].contains("<tool-discovery>"));
    }

    #[tokio::test]
    async fn 도구를_찾으면_같은_실행의_다음_요청부터_도구와_프롬프트가_바뀌고_세션에_선택이_남는다() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let (stream, seen) = scripted(vec![
            (StopReason::ToolUse, vec![call("c1", "search_tool_bm25", json!({"query": "todo list"}))]),
            (StopReason::ToolUse, vec![call("c2", "todo_write", json!({"ops": [{"op": "init", "list": [{"phase": "A", "items": ["a"]}]}]}))]),
            (StopReason::Stop, vec![text("끝")]),
        ]);
        rt.cfg.stream_fn = stream;
        let done = rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut Sink).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        let base = ["read", "bash", "edit", "find", "search", "search_tool_bm25", "skill_discovery", "write", "skill", "goal", "move_session", "resolve"];
        assert_eq!(seen[0].0, base);
        let mut after: Vec<&str> = base.to_vec();
        // BM25 점수가 기준을 넘는 숨은 도구가 함께 켜진다("todo list"는 todo_write 외에 cron·job도 맞는다).
        after.extend(["todo_write", "cron", "job"]);
        assert_eq!(seen[1].0, after, "활성화한 도구는 목록 맨 뒤에 붙는다");
        assert_eq!(seen[2].0, after);
        assert!(!seen[0].1.contains("- Todo Write: `todo_write`"));
        assert!(seen[1].1.contains("- Resolve: `resolve`\n- Todo Write: `todo_write`\n"), "시스템 프롬프트 도구 목록도 다시 만들어집니다");
        // 활성화한 도구가 실제로 실행된다(`Tool todo_write not found`가 아니다).
        let results: Vec<String> = done.new_messages.iter().filter_map(|m| if let Message::ToolResult(r) = m { Some(format!("{}:{}", r.tool_name, r.is_error)) } else { None }).collect();
        assert_eq!(results, ["search_tool_bm25:false", "todo_write:false"]);
        let search_result = done.new_messages.iter().find_map(|m| if let Message::ToolResult(r) = m { Some(r.clone()) } else { None }).unwrap();
        let body: serde_json::Value = serde_json::from_str(serde_json::to_value(search_result.content).unwrap()[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["query"], "todo list");
        assert_eq!(body["activated_tools"], json!(["todo_write", "cron", "job"]));
        assert_eq!(body["match_count"], 3);
        assert_eq!(body["total_tools"].as_u64(), Some((rt.toolset.all_names().len() - base.len()) as u64), "숨은 도구 전체 수");
        // 세션: 어시스턴트 메시지 다음, 도구 결과 앞에 선택 엔트리가 한 번 적힌다.
        rt.flush();
        let kinds: Vec<(String, Option<serde_json::Value>)> = rt.session.as_ref().unwrap().entries().iter().map(|e| (e.kind.clone(), e.field("selectedToolNames").cloned())).collect();
        let at = kinds.iter().position(|(k, _)| k == "discovered_builtin_tool_selection").expect("선택 엔트리가 없습니다");
        assert_eq!(kinds[at].1, Some(json!(["todo_write", "cron", "job"])));
        assert_eq!(kinds.iter().filter(|(k, _)| k == "discovered_builtin_tool_selection").count(), 1);
        assert_eq!(kinds[at - 1].0, "message");
        // 실행이 끝나면 기본 구성에 합쳐진다.
        assert_eq!(names(&rt.cfg.tools).last().map(String::as_str), Some("job"));
        assert!(rt.cfg.system_prompt[0].contains("- Todo Write: `todo_write`"));
    }

    #[tokio::test]
    async fn 이어받은_세션은_앞서_찾은_도구를_되살린다() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut rt, paths, from) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let (stream, _) = scripted(vec![(StopReason::ToolUse, vec![call("c1", "search_tool_bm25", json!({"query": "todo"}))]), (StopReason::Stop, vec![text("끝")])]);
        rt.cfg.stream_fn = stream;
        rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut Sink).await.unwrap();
        rt.flush();
        let file = rt.session.as_ref().unwrap().file().to_path_buf();
        drop(rt);
        let args = Args { model: Some("mock/m".into()), resume: Some(file.display().to_string()), ..Default::default() };
        let selection = Selection::resolve(&args, &paths, &from).unwrap();
        let rt = Runtime::start(selection, &args, &paths, &from, true);
        assert_eq!(names(&rt.cfg.tools).last().map(String::as_str), Some("todo_write"));
        assert!(rt.cfg.system_prompt[0].contains("- Todo Write: `todo_write`"));
        assert!(rt.toolset.selected().contains(&"todo_write".to_string()));
    }

    #[tokio::test]
    async fn move_session은_세션_파일과_뒤따르는_도구의_cwd를_옮기고_한_번만_된다() {
        // bash 도구는 내장 셸 사슬을 띄운다. 시험 실행 파일은 그 인자를 모르므로 같은 프로필의 gjcn을 쓴다.
        gjc_tools::shell_worker::use_worker_exe(gjc_tools::shell_worker::test_sibling_gjcn());
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let (mut rt, paths, from) = start(&root, &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        rt.flush();
        let sub = from.join("sub");
        let (stream, _) = scripted(vec![
            (StopReason::ToolUse, vec![call("c1", "move_session", json!({"path": "sub"}))]),
            (StopReason::ToolUse, vec![call("c2", "bash", json!({"command": "pwd"}))]),
            (StopReason::ToolUse, vec![call("c3", "move_session", json!({"path": "."}))]),
            (StopReason::Stop, vec![text("끝")]),
        ]);
        rt.cfg.stream_fn = stream;
        let done = rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut Sink).await.unwrap();
        let texts: Vec<(bool, String)> = done
            .new_messages
            .iter()
            .filter_map(|m| if let Message::ToolResult(r) = m { Some((r.is_error, serde_json::to_value(&r.content).unwrap()[0]["text"].as_str().unwrap_or("").to_string())) } else { None })
            .collect();
        assert_eq!(texts[0], (false, format!("Session moved to {} (from {}).", sub.display(), from.display())));
        assert!(texts[1].1.contains(&sub.display().to_string()), "옮긴 뒤의 bash는 새 폴더에서 돈다: {:?}", texts[1]);
        assert_eq!(texts[2], (true, "This session has already been rescoped; only one agent-invoked move is allowed per session.".to_string()));
        assert_eq!(rt.cwd(), sub);
        assert_eq!(rt.cfg.cwd, sub);
        let new_file = rt.session.as_ref().unwrap().file().to_path_buf();
        assert_eq!(new_file.parent().unwrap(), paths.session_dir(&sub));
        assert!(new_file.exists());
        let reopened = gjc_session::SessionManager::open(&new_file).unwrap();
        assert_eq!(reopened.cwd(), Some(sub.to_str().unwrap()));
    }

    /// 이벤트를 모으는 출구.
    #[derive(Default)]
    struct Collect(Vec<AgentEvent>);
    impl Port for Collect {
        fn begin_run(&mut self, _injected: Vec<serde_json::Value>) {}
        fn emit(&mut self, event: &AgentEvent) {
            self.0.push(event.clone());
        }
        fn emit_unscoped(&mut self, _event: &AgentEvent) {}
    }

    #[tokio::test]
    async fn skill을_부르면_skill_prompt가_같은_실행의_다음_요청에_사용자_메시지로_들어가고_custom_엔트리로_남는다() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        // 활성화 지연(250ms)보다 실행이 길면(부하 아래) 활성화가 실행 끝의 표지 풀기보다 먼저 반영돼 지워진다.
        // 이 시험은 "실행 끝 → 늦은 활성화" 차례를 보므로 지연을 실행보다 넉넉히 길게 둔다.
        rt.skill_queue.set_settle(std::time::Duration::from_secs(3));
        let requests: Arc<Mutex<Vec<Vec<Message>>>> = Arc::default();
        let log = requests.clone();
        let responses = Arc::new(Mutex::new(std::collections::VecDeque::from(vec![
            (StopReason::ToolUse, vec![call("c1", "skill", json!({"name": "ralplan", "args": "  go  "}))]),
            (StopReason::ToolUse, vec![call("c2", "skill", json!({"name": "ultragoal"}))]),
            (StopReason::Stop, vec![text("끝")]),
        ])));
        rt.cfg.stream_fn = Arc::new(move |_m, ctx, _o, _c| {
            log.lock().unwrap().push(ctx.messages.clone());
            let (stop, content) = responses.lock().unwrap().pop_front().unwrap();
            let mut msg = AssistantMessage::empty("openai-responses", "mock", "m");
            msg.content = content;
            msg.stop_reason = stop;
            let reason = if stop == StopReason::ToolUse { DoneReason::ToolUse } else { DoneReason::Stop };
            let start = AssistantMessage::empty("openai-responses", "mock", "m");
            Box::pin(futures::stream::iter(vec![AssistantMessageEvent::Start { partial: Arc::new(start) }, AssistantMessageEvent::Done { reason, message: msg }]))
        });
        let mut sink = Collect::default();
        let done = rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut sink).await.unwrap();
        // 첫 요청에는 skill-prompt가 없고, 둘째 요청에는 도구 결과 뒤에 사용자 메시지(attribution user)로 들어 있다.
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        let customs = |msgs: &[Message]| msgs.iter().filter(|m| matches!(m, Message::User(UserMessage { custom: Some(_), .. }))).count();
        assert_eq!(customs(&requests[0]), 0);
        assert_eq!(customs(&requests[1]), 1);
        let Some(Message::User(u)) = requests[1].last() else { panic!("마지막이 skill-prompt여야 한다") };
        assert_eq!(u.attribution.as_deref(), Some("user"));
        assert!(u.content.joined_text().starts_with("<untrusted-content>\n"));
        assert!(u.content.joined_text().ends_with("Skill: embedded:gjc/skills/ralplan/SKILL.md\nUser: go"));
        assert!(matches!(&requests[1][requests[1].len() - 2], Message::ToolResult(_)), "도구 결과 바로 뒤에 온다");
        // 번들 스킬의 활성화는 약 250ms 뒤에 반영된다(원본 실측). 같은 실행의 둘째 호출 때 진행 중 표지는 아직 없어 가드에 걸리지 않는다.
        let results: Vec<(bool, String)> = done
            .new_messages
            .iter()
            .filter_map(|m| if let Message::ToolResult(r) = m { Some((r.is_error, UserContent::Blocks(r.content.clone()).joined_text())) } else { None })
            .collect();
        assert!(!results[0].0 && results[0].1.starts_with("{\"callee\":\"ralplan\""), "{results:?}");
        assert!(!results[1].0 && results[1].1.starts_with("{\"callee\":\"ultragoal\""), "{results:?}");
        // 이벤트: message_start/end가 role custom으로 나가는 쪽은 json 변환이 맡는다. 여기서는 메시지가 custom 표지를 단 채 나간다.
        let ended: Vec<&Message> = sink.0.iter().filter_map(|e| if let AgentEvent::MessageEnd { message } = e { Some(message) } else { None }).collect();
        let custom = ended.iter().find(|m| matches!(m, Message::User(UserMessage { custom: Some(_), .. }))).expect("custom 메시지 이벤트");
        let mut v = serde_json::to_value(custom).unwrap();
        crate::print::custom_view(&mut v);
        assert_eq!(v["role"], "custom");
        assert_eq!(v["customType"], "skill-prompt");
        assert_eq!(v["display"], true);
        assert_eq!(v["attribution"], "user");
        assert_eq!(v["details"]["name"], "ralplan");
        assert_eq!(v["details"]["args"], "go");
        assert!(v.get("custom").is_none() && v["content"].is_string());
        // 세션: custom_message 엔트리(display true, details, attribution user), message 엔트리는 아니다.
        rt.flush();
        let entry = rt.session.as_ref().unwrap().entries().iter().find(|e| e.kind == "custom_message").expect("엔트리");
        assert_eq!(entry.field("customType"), Some(&json!("skill-prompt")));
        assert_eq!(entry.field("display"), Some(&json!(true)));
        assert_eq!(entry.field("attribution"), Some(&json!("user")));
        assert!(entry.field("details").unwrap()["lineCount"].as_u64().is_some());
        // 실행이 끝나면 진행 중 스킬이 풀린다.
        assert!(rt.skill_queue.active_skill().is_none());
        // 지연된 활성화가 반영되면 ultragoal이 표지가 되고 모드 상태가 심긴다(원본 실측: 마지막으로 꺼낸 스킬이 이긴다).
        // 지연은 고정 시간이 아니라 부하에 따라 늘어나므로 반영될 때까지(최대 20초) 기다린다.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while rt.skill_queue.active_skill().is_none_or(|s| s.skill != "ultragoal") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(rt.skill_queue.active_skill().unwrap().skill, "ultragoal");
        assert_eq!(rt.workflow.phase("ultragoal").as_deref(), Some("goal-planning"));
        assert_eq!(rt.workflow.phase("ralplan").as_deref(), Some("planner"));
        assert!(rt.toolset.active().iter().any(|t| t.name() == "ask"), "워크플로 스킬이 시작되면 질문 도구가 붙는다");
    }

    #[tokio::test]
    async fn 끝나지_않은_할_일이_남으면_알림을_최대_횟수까지_내고_앞_실행의_agent_end를_내지_않는다() {
        struct All(Vec<AgentEvent>);
        impl Port for All {
            fn begin_run(&mut self, _injected: Vec<serde_json::Value>) {}
            fn emit(&mut self, event: &AgentEvent) {
                self.0.push(event.clone());
            }
            fn emit_unscoped(&mut self, event: &AgentEvent) {
                self.0.push(event.clone());
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let (mut rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let (stream, _) = scripted(vec![(StopReason::Stop, vec![text("끝")]); 6]);
        rt.cfg.stream_fn = stream;
        rt.todo.replace_phases(&json!([{"name": "준비", "tasks": [{"content": "읽기", "status": "in_progress"}, {"content": "됨", "status": "completed"}]}]));
        let mut port = All(Vec::new());
        rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut port).await.unwrap();
        assert!(!port.0.iter().any(|e| matches!(e, AgentEvent::AgentEnd { .. })), "할 일 알림이 뒤따르면 앞 실행의 agent_end는 나가지 않는다");
        for attempt in 1..=3u64 {
            let reminder = rt.goal_after_run(false, false).expect("알림");
            let Message::Developer(d) = &reminder else { panic!("developer 메시지여야 합니다") };
            assert!(d.content.joined_text().ends_with(&format!("(Reminder {attempt}/3)\n</system-reminder>")));
            port.0.clear();
            rt.flush_goal_effects(&mut port);
            assert!(matches!(port.0.as_slice(), [AgentEvent::TodoReminder { attempt: a, max_attempts: 3, todos }] if *a == attempt && todos.len() == 1));
            assert!(rt.todo_reminder_run, "알림 이어 가기는 관리형 폴백·재시도를 끈다");
            port.0.clear();
            rt.continue_goal(reminder, &Cancel::new(), &mut port).await.unwrap();
            // 마지막 알림 뒤에는 더 이어 가지 않으므로 그 실행의 agent_end는 나간다.
            assert_eq!(port.0.iter().any(|e| matches!(e, AgentEvent::AgentEnd { .. })), attempt == 3);
        }
        assert!(rt.goal_after_run(false, false).is_none(), "상한에 닿으면 더 알리지 않는다");
        // 알림은 세션에 적지 않는다(원본 `agent.appendMessage`).
        rt.flush();
        assert!(!rt.session.as_ref().unwrap().entries().iter().any(|e| e.field("message").is_some_and(|m| m["role"] == "developer")));
        // 새 사용자 프롬프트는 횟수를 되돌리고, 할 일을 다 끝냈으면 알리지 않는다.
        rt.prompt(Message::user_text("다시"), &Cancel::new(), &mut port).await.unwrap();
        assert!(rt.goal_after_run(false, false).is_some_and(|m| matches!(&m, Message::Developer(d) if d.content.joined_text().contains("(Reminder 1/3)"))));
        rt.todo.replace_phases(&json!([{"name": "준비", "tasks": [{"content": "읽기", "status": "completed"}]}]));
        assert!(rt.goal_after_run(false, false).is_none());
        assert_eq!(rt.todo_reminder_count, 0);
    }

    #[tokio::test]
    async fn 심화_면접이_면접_중인_채_멈추면_알림을_두_번까지_이어가고_세션에_적는다() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let responses = Arc::new(Mutex::new(std::collections::VecDeque::from(vec![(StopReason::Stop, vec![text("멈춤")])])));
        rt.cfg.stream_fn = Arc::new(move |_m, _ctx, _o, _c| {
            let (stop, content) = responses.lock().unwrap().pop_front().unwrap();
            let mut msg = AssistantMessage::empty("openai-responses", "mock", "m");
            msg.content = content;
            msg.stop_reason = stop;
            let start = AssistantMessage::empty("openai-responses", "mock", "m");
            Box::pin(futures::stream::iter(vec![AssistantMessageEvent::Start { partial: Arc::new(start) }, AssistantMessageEvent::Done { reason: DoneReason::Stop, message: msg }]))
        });
        let mut sink = Collect::default();
        rt.prompt(Message::user_text("hi"), &Cancel::new(), &mut sink).await.unwrap();
        // 워크플로 상태가 없으면 해당 없음이다.
        assert!(rt.goal_after_run(false, true).is_none());
        rt.workflow.seed_activation("deep-interview").unwrap();
        let first = rt.goal_after_run(false, true).expect("첫 이어가기");
        let Message::Developer(d) = &first else { panic!("developer 메시지여야 한다") };
        let body = d.content.joined_text();
        assert!(body.starts_with("<system-reminder>\nYou stopped while the GJC deep-interview workflow is still active (stop gate: gjc_skill_deep_interview_interviewing)."), "{body}");
        assert!(body.ends_with("(Continuation 1/2 for this prompt)\n</system-reminder>"), "{body}");
        assert!(rt.goal_after_run(false, true).is_some_and(|m| matches!(&m, Message::Developer(d) if d.content.joined_text().contains("(Continuation 2/2"))));
        assert!(rt.goal_after_run(false, true).is_none(), "이 프롬프트의 두 번을 다 썼으면 목표·할 일 검사로도 가지 않는다");
        assert_eq!(rt.take_stop_reminders(), 2);
        assert_eq!(rt.take_stop_reminders(), 0);
        rt.flush();
        let developers = rt.session.as_ref().unwrap().entries().iter().filter(|e| e.kind == "message" && e.field("message").is_some_and(|m| m["role"] == "developer")).count();
        assert_eq!(developers, 2, "알림은 세션 엔트리로 남는다");
        // 새 프롬프트는 횟수를 되돌린다. 하류 스킬(ralplan)이 심기면 심화 면접은 더 이상 막지 않는다.
        rt.di_continuations = 0;
        rt.workflow.seed_activation("ralplan").unwrap();
        assert!(rt.goal_after_run(false, true).is_none());
    }

    #[test]
    fn 요청의_도구_정의는_원본_요청에_있는_같은_이름의_정의와_바이트가_같다() {
        let tmp = tempfile::tempdir().unwrap();
        let (rt, _, _) = start(tmp.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../parity/out/host/ref-orig-request.json");
        let reference: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap();
        let defs = reference["tools"].as_array().unwrap();
        let reference_names: Vec<&str> = defs.iter().map(|d| d["function"]["name"].as_str().unwrap()).collect();
        assert_eq!(names(&rt.cfg.tools), reference_names);
        for tool in &rt.cfg.tools {
            let def = defs.iter().find(|d| d["function"]["name"] == tool.name()).unwrap();
            assert_eq!(def["function"]["description"], json!(tool.description()), "{} 설명", tool.name());
            assert_eq!(def["function"]["parameters"].to_string(), tool.parameters().to_string(), "{} 스키마", tool.name());
        }
        // 시스템 프롬프트의 도구 목록도 원본과 같다.
        let reference_prompt = reference["messages"][0]["content"].as_str().map(str::to_string).unwrap_or_else(|| {
            reference["messages"][0]["content"].as_array().unwrap().iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("")
        });
        let original_inventory: Vec<String> = {
            let (a, b) = (reference_prompt.find("<inventory>").unwrap(), reference_prompt.find("</inventory>").unwrap());
            reference_prompt[a + "<inventory>\n".len()..b].lines().filter(|l| !l.is_empty()).map(str::to_string).collect()
        };
        assert_eq!(inventory(&rt.cfg.system_prompt), original_inventory);
        let block = |text: &str| text[text.find("<tool-discovery>").unwrap()..text.find("</tool-discovery>").unwrap()].to_string();
        assert_eq!(block(&rt.cfg.system_prompt[0]), block(&reference_prompt));
    }

    #[test]
    fn 모델을_바꾸면_edit_모드와_시스템_프롬프트가_따라_바뀐다() {
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _paths, _from) = start(dir.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({}));
        let edit = |rt: &Runtime| rt.cfg.tools.iter().find(|t| t.name() == "edit").cloned().unwrap();
        // 알 수 없는 모델은 hashline이다.
        assert_eq!(edit(&rt).custom_wire_name(), None);
        assert!(rt.cfg.system_prompt[0].contains("- Edit: `edit`"));
        assert!(rt.cfg.system_prompt[0].contains("- Surgical text edits → `edit`."));
        // gpt 계열로 바뀌면 apply_patch 모드: 와이어 이름이 `apply_patch`가 되고 프롬프트의 도구 이름도 바뀐다.
        rt.cfg.model.id = "gpt-5.4".into();
        rt.sync_edit_mode_after_model_change();
        assert_eq!(edit(&rt).custom_wire_name(), Some("apply_patch"));
        assert!(edit(&rt).description().contains("apply_patch"));
        assert!(rt.cfg.system_prompt[0].contains("- Edit: `apply_patch`"), "{}", rt.cfg.system_prompt[0]);
        assert!(rt.cfg.system_prompt[0].contains("- Surgical text edits → `apply_patch`."));
        // claude 계열은 replace 모드로 돌아가 와이어 이름이 없다.
        rt.cfg.model.id = "claude-sonnet-4".into();
        rt.sync_edit_mode_after_model_change();
        assert_eq!(edit(&rt).custom_wire_name(), None);
        assert!(rt.cfg.system_prompt[0].contains("- Edit: `edit`"));
    }

    #[test]
    fn edit_mode_설정은_모델_계열보다_앞선다() {
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _paths, _from) = start(dir.path(), &Args { model: Some("mock/m".into()), ..Default::default() }, json!({"edit": {"mode": "patch"}}));
        let edit = rt.cfg.tools.iter().find(|t| t.name() == "edit").cloned().unwrap();
        assert!(edit.parameters()["properties"].get("edits").is_some(), "patch 모드 스키마");
        rt.cfg.model.id = "gpt-5.4".into();
        rt.sync_edit_mode_after_model_change();
        assert!(edit.parameters()["properties"].get("edits").is_some(), "설정이 gpt 계열의 apply_patch보다 앞선다");
        assert_eq!(edit.custom_wire_name(), None);
    }

    fn goal_request_fixture(tag: &str) -> (tempfile::TempDir, crate::workflow_state::Store) {
        let dir = tempfile::tempdir().expect("임시 폴더");
        let store = crate::workflow_state::Store::new(dir.path(), &format!("sess-{tag}"));
        std::fs::create_dir_all(store.state_dir()).expect("상태 폴더");
        let request = json!({"version": 1, "kind": "goal_mode_request", "source": "ultragoal", "objective": "울트라골 끝내기", "provenance": {"source": "ultragoal", "runId": format!("sess-{tag}"), "goalId": "G001"}, "sessionId": format!("sess-{tag}")});
        std::fs::write(store.state_dir().join("goal-mode-request.json"), request.to_string()).expect("요청");
        (dir, store)
    }

    #[test]
    fn 목표_모드_요청은_목표를_만들고_컨텍스트를_steer로_보낸다() {
        let (_dir, store) = goal_request_fixture("a");
        let goal = GoalHandle::new([0; 4]);
        let settings = Settings::from_layers(json!({}), json!({}), Vec::new());
        let queue = std::sync::Mutex::new(Vec::new());
        assert!(activate_goal_request(&store, &goal, &settings, false, Some(&queue)));
        let state = goal.state().expect("목표");
        assert_eq!(state.goal.objective, "울트라골 끝내기");
        assert_eq!(state.goal.provenance, Some(crate::goal::Provenance::Ultragoal { run_id: "sess-a".into(), goal_id: "G001".into() }));
        assert!(!store.state_dir().join("goal-mode-request.json").exists());
        let queued = queue.lock().expect("줄").clone();
        assert!(matches!(queued.as_slice(), [Message::User(UserMessage { custom: Some(meta), content: UserContent::Text(text), .. })] if meta.custom_type == "goal-mode-context" && !meta.display && meta.details.is_none() && text.starts_with("<goal_context>")));
        // steer 컨텍스트는 자동 컨텍스트 서명을 건드리지 않는다: 다음 프롬프트가 따로 싣는다.
        assert!(goal.context_message().is_some());
    }

    #[test]
    fn 끝나지_않은_목표가_있거나_꺼져_있으면_목표를_바꾸지_않는다() {
        let (_dir, store) = goal_request_fixture("b");
        let goal = GoalHandle::new([0; 4]);
        let off = Settings::from_layers(json!({"goal": {"enabled": false}}), json!({}), Vec::new());
        assert!(!activate_goal_request(&store, &goal, &off, false, None));
        assert!(!activate_goal_request(&store, &goal, &Settings::from_layers(json!({}), json!({}), Vec::new()), true, None), "--no-tools");
        assert!(store.state_dir().join("goal-mode-request.json").exists(), "꺼져 있으면 요청을 꺼내지 않는다");
        goal.create("사용자 목표").expect("목표");
        let settings = Settings::from_layers(json!({}), json!({}), Vec::new());
        assert!(!activate_goal_request(&store, &goal, &settings, false, None));
        assert_eq!(goal.state().expect("목표").goal.objective, "사용자 목표");
        assert!(!store.state_dir().join("goal-mode-request.json").exists(), "요청은 꺼내 버린다");
    }
}
