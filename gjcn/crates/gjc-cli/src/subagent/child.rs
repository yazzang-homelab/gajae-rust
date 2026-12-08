//! 자식 세션 하나를 같은 프로세스에서 떼어 돌리는 곳(원본 `task/executor.ts`의 `runSubagent`).
//!
//! 자식은 전용 OS 스레드의 현재 스레드 tokio 런타임에서 자기 [`Runtime`]을 돌린다(도구 퓨처가 `Send`가 아니어도 되고, 부모의 실행기를 막지 않는다).

use super::{Hub, Notice, Record, Status, agents::AgentDef, model::{self, ParentView}, now_ms, render, tools};
use crate::runtime::{Port, Runtime, Selection};
use futures::future::BoxFuture;
use gjc_core::{AgentEvent, AgentTool, Cancel, Effort, Message, Model, ToolContext, ToolError, ToolResult, UserContent, UserContentBlock, UserMessage};
use gjc_session::{ModelRegistry, Paths, SessionManager, Settings, template};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

const SUBAGENT_PROMPT: &str = include_str!("../../prompts/subagent-system-prompt.md");
const YIELD_REMINDER: &str = include_str!("../../prompts/subagent-yield-reminder.md");
const MAX_YIELD_RETRIES: u32 = 3;
const MISSING_YIELD: &str = "SYSTEM WARNING: Subagent exited without calling yield tool after 3 reminders.";

/// 자식을 띄울 때 필요한 부모 쪽 환경(실행기가 시작하며 채운다).
pub struct ChildEnv {
    pub paths: Paths,
    pub cwd: PathBuf,
    pub settings: Settings,
    pub model: Model,
    pub api_key: Option<String>,
    pub artifacts_dir: Option<PathBuf>,
    /// 부모 세션의 작업 장부: 끝난 자식의 알림이 여기로 올라간다.
    pub jobs: Arc<gjc_core::jobs::JobHub>,
    /// 부모가 `--no-lsp`로 열렸다(원본 `subagentLspEnabled = (session.enableLsp ?? true) && …`).
    pub no_lsp: bool,
}

/// 부모 세션의 bash 자세(원본 `inheritedBashRestriction` + `parentCredentialSessionId ?? parentSessionId`).
#[derive(Debug, Clone, Default)]
pub struct ParentBash {
    pub profile: Option<gjc_core::BashRestrictionProfile>,
    pub prefixes: Vec<String>,
    /// 부모(자격) 세션 id. 자식의 `gjc …` 명령 바인딩에 들어간다.
    pub session_id: Option<String>,
}

/// `task`가 넘기는 자식 하나의 일감.
pub struct Launch {
    pub id: String,
    pub agent: AgentDef,
    pub description: String,
    pub assignment: String,
    pub context: Option<String>,
    /// 과업의 `tier`(자동 라우팅이 켜졌을 때만 모델을 가른다).
    pub tier: Option<String>,
    pub parent_bash: ParentBash,
}

/// 자식 [`Runtime`]을 짓는 데 쓰는 입력.
pub struct ChildSpec {
    pub agent: String,
    pub tool_names: Option<Vec<String>>,
    pub thinking: String,
    /// 자식 세션의 요청 등급(시작 엔트리로 남는다).
    pub service_tier: Option<String>,
    /// `[ROLE]`~`[COMPLETION]` 블록.
    pub prompt_block: String,
    /// 자식 세션의 bash 제한(원본 `createAgentSession`의 `bashAllowedPrefixes`·`bashRestrictionProfile`).
    pub bash_restriction: gjc_core::BashRestriction,
    pub extra_tools: Vec<Arc<dyn AgentTool>>,
    pub reminders: Vec<String>,
    pub inbox: Arc<Mutex<Vec<String>>>,
    pub task: String,
    pub no_lsp: bool,
}

/// 요청 도구 차례(원본 실측: 자식 도구 목록).
const ORDER: [&str; 14] = ["read", "bash", "edit", "find", "search", "irc", "search_tool_bm25", "skill_discovery", "write", "skill", "goal", "yield", "report_metric", "resolve"];
/// 도구 목록을 좁혀도 늘 붙는 도구.
const ALWAYS: [&str; 7] = ["search_tool_bm25", "skill_discovery", "skill", "goal", "yield", "report_metric", "resolve"];

/// 하위 에이전트의 도구에는 `_i` 의도 필드가 없다.
struct NoIntent(Arc<dyn AgentTool>);

impl AgentTool for NoIntent {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn description(&self) -> &str {
        self.0.description()
    }
    fn parameters(&self) -> Value {
        let mut p = self.0.parameters();
        if let Some(props) = p.get_mut("properties").and_then(Value::as_object_mut) {
            props.shift_remove("_i");
        }
        if let Some(req) = p.get_mut("required").and_then(Value::as_array_mut) {
            req.retain(|r| r.as_str() != Some("_i"));
        }
        p
    }
    fn concurrency(&self) -> gjc_core::tool::Concurrency {
        self.0.concurrency()
    }
    fn custom_wire_name(&self) -> Option<&str> {
        self.0.custom_wire_name()
    }
    fn custom_format(&self) -> Option<Value> {
        self.0.custom_format()
    }
    fn intent(&self, args: &Value) -> Option<String> {
        self.0.intent(args)
    }
    fn matcher_entries(&self, args: &Value, cwd: &std::path::Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.0.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &Value, cwd: &std::path::Path) -> Option<String> {
        self.0.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &serde_json::Value) -> gjc_core::RawArgumentValidation {
        self.0.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.0.display_safe_escaped_arg_fields()
    }
    fn execute<'a>(&'a self, id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        self.0.execute(id, args, ctx)
    }
}

impl ChildSpec {
    /// 에이전트의 도구 목록으로 도구를 거르고 차례를 맞춘다.
    pub fn select_tools(&self, all: Vec<Arc<dyn AgentTool>>) -> Vec<Arc<dyn AgentTool>> {
        let mut picked: Vec<Arc<dyn AgentTool>> = all
            .into_iter()
            .filter(|t| self.tool_names.as_ref().is_none_or(|names| names.iter().any(|n| n == t.name()) || ALWAYS.contains(&t.name())))
            .map(|t| Arc::new(NoIntent(t)) as Arc<dyn AgentTool>)
            .collect();
        picked.sort_by_key(|t| ORDER.iter().position(|n| *n == t.name()).unwrap_or(ORDER.len()));
        picked
    }

    /// 시작 엔트리: model_change → thinking_level_change → (service_tier_change) → configured_model_chain(origin=subagent).
    pub fn write_start(&self, s: &mut SessionManager, model: &Model) {
        let model_ref = format!("{}/{}", model.provider, model.id);
        let written = s.append_model_change(&model_ref, None).and_then(|_| s.append_thinking_level_change(Some(&self.thinking)))
            .and_then(|_| self.service_tier.as_deref().map_or(Ok(()), |t| s.append_service_tier_change(Some(t)).map(|_| ())))
            .and_then(|_| {
            s.append_raw_entry(
                "configured_model_chain",
                vec![("role", json!("default")), ("entries", json!([model_ref])), ("origin", json!("subagent")), ("identity", json!(self.agent)), ("explicitHead", json!(true)), ("cleared", json!(false))],
            )
        });
        if let Err(e) = written {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }

    /// `session_init`: 시스템 프롬프트·과업·도구(원본 `appendSessionInit`).
    pub fn write_init(&self, s: &mut SessionManager, system_prompt: &[String], tools: &[Arc<dyn AgentTool>]) {
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        if let Err(e) = s.append_raw_entry("session_init", vec![("systemPrompt", json!(system_prompt.join("\n\n"))), ("task", json!(self.task)), ("tools", json!(names))]) {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }
}

/// 자식 [`Runtime`]의 이벤트를 받는 쪽: 성공한 `yield`의 상세를 붙든다.
#[derive(Default)]
struct ChildPort {
    yielded: Option<Value>,
}

impl Port for ChildPort {
    fn begin_run(&mut self, _injected: Vec<Value>) {}
    fn emit(&mut self, event: &AgentEvent) {
        if let AgentEvent::ToolExecutionEnd { tool_name, result, is_error: false, .. } = event
            && tool_name == "yield"
        {
            self.yielded = result.get("details").cloned();
        }
    }
    fn emit_unscoped(&mut self, _event: &AgentEvent) {}
}

fn agent_user(text: String) -> Message {
    Message::User(UserMessage { provider_payload: None, content: UserContent::Blocks(vec![UserContentBlock::text(text)]), synthetic: None, custom: None, attribution: Some("agent".into()), timestamp: now_ms() })
}

/// 자식을 장부에 올리고 전용 스레드에서 돌린다. 곧바로 돌아온다.
pub fn spawn(hub: Arc<Hub>, env: Arc<ChildEnv>, launch: Launch) {
    let dir = env.artifacts_dir.clone().unwrap_or_else(|| std::env::temp_dir().join(format!("gjcn-subagents-{}", uuid::Uuid::new_v4())));
    let file = dir.join(format!("{}.jsonl", launch.id));
    let cancel = Cancel::new();
    let inbox: Arc<Mutex<Vec<String>>> = Arc::default();
    hub.register(Record {
        id: launch.id.clone(),
        agent: launch.agent.name.clone(),
        description: launch.description.clone(),
        assignment: launch.assignment.clone(),
        status: Status::Running,
        start_ms: now_ms(),
        end_ms: None,
        result_text: None,
        effective_model: String::new(),
        requested_model: None,
        model_fell_back: false,
        model_fallback_reason: None,
        setup_failure: None,
        cancel: cancel.clone(),
        unacked: false,
        inbox: inbox.clone(),
    });
    let name = format!("subagent-{}", launch.id);
    let thread = std::thread::Builder::new().name(name).spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(run(hub, env, launch, dir, file, cancel, inbox));
    });
    if let Err(e) = thread {
        eprintln!("Warning: failed to start subagent thread: {e}");
    }
}

/// 세션 파일처럼 소유자만 읽고 쓰게(0600) 적는다.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Option<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).ok()?;
    f.write_all(bytes).ok()
}

fn write_output(dir: &std::path::Path, id: &str, raw: &str) -> Option<(usize, usize)> {
    std::fs::create_dir_all(dir).ok()?;
    let sha = |bytes: &[u8]| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let (size, lines) = (raw.len(), raw.split('\n').count());
    let name = format!("{id}.md.{}.output", uuid::Uuid::new_v4());
    let created = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let meta = serde_json::to_string_pretty(&json!({"id": id, "kind": "agent-output", "sizeBytes": size, "lineCount": lines, "sha256": sha(raw.as_bytes()), "createdAt": created})).ok()?;
    let meta_name = format!("{name}.meta.json");
    write_private(&dir.join(&name), raw.as_bytes())?;
    write_private(&dir.join(&meta_name), meta.as_bytes())?;
    let selector = json!({"outputFilename": name, "metadataFilename": meta_name, "outputSizeBytes": size, "outputSha256": sha(raw.as_bytes()), "metadataSizeBytes": meta.len(), "metadataSha256": sha(meta.as_bytes())});
    write_private(&dir.join(format!("{id}.md.selector.json")), selector.to_string().as_bytes())?;
    Some((lines, size))
}

async fn run(hub: Arc<Hub>, env: Arc<ChildEnv>, launch: Launch, dir: PathBuf, file: PathBuf, cancel: Cancel, inbox: Arc<Mutex<Vec<String>>>) {
    let started = now_ms();
    let id = launch.id.clone();
    let task = format!("Complete the assignment below, thoroughly:\n\n{}", launch.assignment);
    // 모델 결정(원본 `task/index.ts` 1944–1991 + `task/executor.ts` 1880–2028): 역할 지정·세션 프로필·에이전트 정의·부모의 지금 모델.
    let parent = hub.parent().unwrap_or_else(|| ParentView {
        model: env.model.clone(),
        api_key: env.api_key.clone(),
        profile: None,
        startup_default: None,
        service_tier: env.settings.get_str("serviceTier").filter(|t| *t != "none").map(str::to_string),
    });
    let decision = match ModelRegistry::load(&env.paths) {
        Ok(mut registry) => {
            // 원본 실행기는 부모의 레지스트리(세션을 열 때 암묵 로컬 공급자를 백그라운드로 찾아 둔 것)를 쓴다. 이 재구현의 자식은 자기 레지스트리를
            // 읽으므로 같은 암묵 로컬 공급자(ollama·llama.cpp·lm-studio·omlx) 모델을 여기서 더한다. 맨 별칭(`t`)이 로컬 모델로 풀릴 수 있다.
            registry.discover_local();
            model::decide(&launch.agent, launch.tier.as_deref(), &parent, &env.settings, &registry, &env.paths, &env.cwd)
        }
        // 레지스트리를 못 읽으면 부모의 모델을 그대로 쓴다(부모는 같은 파일로 시작했으니 드문 경우다).
        Err(_) => Ok(model::Decision { model: parent.model.clone(), level: None, api_key: parent.api_key.clone(), fell_back: None, routing: None }),
    };
    let decision = match decision {
        Ok(d) => d,
        Err(message) => return fail_before_start(&hub, &env, &launch, &dir, started, &message),
    };
    // 세션을 열기 전에 실제로 쓸 모델을 장부에 올린다(원본 `updateSubagentModel`: 도는 중의 조회에도 모델 줄이 나온다).
    let resolved = format!("{}/{}", decision.model.provider, decision.model.id);
    match &decision.fell_back {
        Some(f) => hub.set_effective_model_with_reason(&id, &f.effective, &f.requested, true, Some("no_credentials")),
        None => hub.set_effective_model_with_reason(&id, &resolved, &resolved, false, None),
    }
    // 선택자의 단계 → 에이전트 정의의 `thinking-level` → 기본값 순(원본 `effectiveThinkingLevel`).
    let level = decision.level.clone().or_else(|| launch.agent.thinking_level.clone()).unwrap_or_else(|| "medium".into());
    // Subagent children remain exempt from single-owner session claims (design §13 L2, `cd2f946037`).
    let session = SessionManager::create_at(&file, &env.cwd);
    let effort = if decision.model.thinking.is_some() { Effort::parse(&level) } else { None };
    // 원본 `createSubagentSettings`: 자식 설정의 `serviceTier`는 `task.serviceTier`(`inherit`이면 부모 세션 등급, 없으면 `none`).
    let service_tier = match env.settings.get_str("task.serviceTier").unwrap_or("inherit") {
        "inherit" => parent.service_tier.clone(),
        "none" => None,
        t => Some(t.to_string()),
    };
    let child_settings = env.settings.clone().with_overrides(json!({"serviceTier": service_tier.as_deref().unwrap_or("none")}));
    let selection = Selection::for_child(child_settings, session, decision.model.clone(), effort, decision.api_key.clone());
    let peers = tools::peer_roster(&hub, &id);
    let block = template::render(
        SUBAGENT_PROMPT,
        &json!({"agent": launch.agent.role_body(false), "context": launch.context.as_deref().map(str::trim).unwrap_or(""), "worktree": "", "contextFile": "", "ircPeers": peers, "ircSelfId": id, "forkContext": ""}),
    )
    .unwrap_or_default();
    // 자식 bash 자세(원본 `resolveChildBashRestriction`): 부모 제한과 에이전트 정의의 접두를 합친다.
    let child_bash = gjc_tools::bash_allowed_prefixes::resolve_child_bash_restriction(launch.parent_bash.profile, &launch.parent_bash.prefixes, &launch.agent.bash_allowed_prefixes);
    let spec = ChildSpec {
        agent: launch.agent.name.clone(),
        tool_names: launch.agent.tools.clone(),
        thinking: level,
        service_tier,
        prompt_block: block,
        bash_restriction: gjc_core::BashRestriction {
            profile: child_bash.profile,
            prefixes: child_bash.prefixes.unwrap_or_default(),
            credential_session_id: launch.parent_bash.session_id.clone(),
        },
        extra_tools: vec![tools::IrcTool::shared(hub.clone(), &id), tools::YieldTool::shared(), tools::ReportMetricTool::shared()],
        reminders: tools::roster_reminder(&hub, &id).into_iter().collect(),
        inbox: inbox.clone(),
        task: task.clone(),
        no_lsp: env.no_lsp,
    };
    let mut rt = Runtime::start_child(selection, &env.paths, &env.cwd, spec);
    // 원본 `task/executor.ts`: 자식 세션도 확장을 싣고 `session_start`를 낸다(`sessionMetadata.kind: "sub"`).
    rt.start_extensions(false).await;
    let mut port = ChildPort::default();
    // `yield`는 실행 토큰을 끊어 루프를 멈춘다. 부모의 취소와 구분하려고 실행마다 자식 토큰을 쓴다.
    rt.prompt(agent_user(task), &cancel.child_token(), &mut port).await;
    let mut retries = 0;
    while port.yielded.is_none() && retries < MAX_YIELD_RETRIES && !cancel.is_cancelled() {
        if rt.history().iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a.stop_reason == gjc_core::StopReason::Error) } else { None }).unwrap_or(false) {
            break;
        }
        retries += 1;
        let reminder = template::render(YIELD_REMINDER, &json!({"retryCount": retries, "maxRetries": MAX_YIELD_RETRIES})).unwrap_or_default();
        let last = retries >= MAX_YIELD_RETRIES;
        if last {
            rt.cfg.options.tool_choice = Some(gjc_core::ToolChoice::Named("yield"));
        }
        rt.prompt(agent_user(reminder), &cancel.child_token(), &mut port).await;
        rt.cfg.options.tool_choice = None;
    }
    rt.flush();
    rt.shutdown_extensions().await;
    if cancel.is_cancelled() {
        return;
    }
    // 결과 정리(원본 `finalizeSubprocessOutput`): 성공한 yield면 데이터를 JSON으로, yield가 오류면 중단, 없으면 마지막 글 또는 경고.
    let (status, raw, aborted, error) = match port.yielded.as_ref().and_then(|d| d.get("status").and_then(Value::as_str).map(|s| (s.to_string(), d.clone()))) {
        Some((s, d)) if s == "aborted" => ("aborted", serde_json::to_string_pretty(&json!({"aborted": true, "error": d.get("error")})).unwrap_or_default(), true, false),
        Some((_, d)) => ("completed", serde_json::to_string_pretty(d.get("data").unwrap_or(&Value::Null)).unwrap_or_default(), false, false),
        // 제공자 오류로 끝났으면 원본 `done.error`다: 최종 출력이 비어 산출물을 쓰지 않고 영수증은 `error recorded`만 말한다.
        None if rt.history().iter().rev().find_map(|m| if let Message::Assistant(a) = m { Some(a.stop_reason == gjc_core::StopReason::Error) } else { None }).unwrap_or(false) => ("failed", String::new(), false, true),
        None => match rt.last_assistant_text() {
            Some(text) => ("completed", text, false, false),
            None => ("failed", MISSING_YIELD.to_string(), false, true),
        },
    };
    finish(&hub, &env, &launch, &dir, started, (status, raw, aborted, error), Extras { routed: decision.routing.as_ref().map(|r| (&decision.model, r)), setup_failure: None });
}

/// 모델을 풀지 못해 자식 세션을 열기 전에 끝낸다(원본: 실행기의 오류가 실패 결과가 된다).
fn fail_before_start(hub: &Arc<Hub>, env: &Arc<ChildEnv>, launch: &Launch, dir: &std::path::Path, started: u64, message: &str) {
    // 첫 모델 요청 전의 실패는 설정 실패다: 요약을 장부와 영수증에 남기고 산출물은 쓰지 않는다(원본 `createSetupFailureSummary`·`buildSafeSynopsis`).
    let summary = render::setup_failure_summary(message);
    hub.set_setup_failure(&launch.id, &summary);
    finish(hub, env, launch, dir, started, ("failed", message.to_string(), false, true), Extras { routed: None, setup_failure: Some(summary) });
}

/// `finish`에 덧붙는 영수증 재료: 모델 선택 증거(모델과 라우팅 짝)와 설정 실패 요약.
struct Extras<'a> {
    routed: Option<(&'a Model, &'a model::RoutingEvidence)>,
    setup_failure: Option<String>,
}

/// 결과를 산출물로 쓰고, 알림을 올린 뒤 장부를 닫는다.
fn finish(hub: &Arc<Hub>, env: &Arc<ChildEnv>, launch: &Launch, dir: &std::path::Path, started: u64, result: (&'static str, String, bool, bool), extras: Extras) {
    let Extras { routed, setup_failure } = extras;
    let id = launch.id.clone();
    let (status, raw, aborted, error) = result;
    // 원본은 설정 실패와 빈 출력(`rawOutput.length > 0` 아님)에는 산출물을 쓰지 않는다(`task/executor.ts` 2839–2868).
    let output = if setup_failure.is_some() || raw.is_empty() { None } else { write_output(dir, &id, &raw) };
    let outcome = render::Outcome {
        id: id.clone(),
        agent: launch.agent.name.clone(),
        status,
        output,
        error,
        aborted,
        setup_failure,
        retry_failure: None,
        routing: routed.map(|(m, r)| (r.tier.clone(), format!("{}/{}", m.provider, m.id), r.note.clone())),
    };
    let text = render::task_summary(&[outcome], now_ms().saturating_sub(started));
    let record_status = if status == "completed" { Status::Completed } else { Status::Failed };
    // 알림을 먼저 올린 뒤 장부를 닫는다: 기다리던 `await`가 깨어 알림을 거둘 때 이미 줄에 서 있어야 한다.
    let notice = Notice { id: id.clone(), result: text.clone(), duration_ms: now_ms().saturating_sub(started) };
    publish(env, &notice);
    if hub.finish(&id, record_status, text).is_none() {
        env.jobs.purge_notices(&|n| n.details["jobs"].as_array().is_some_and(|jobs| jobs.iter().any(|j| j["jobId"] == id.as_str())));
    }
}

/// 끝난 자식의 알림을 부모 세션의 작업 장부에 올린다(원본 `async-result` 알림, `type: "task"`).
fn publish(env: &ChildEnv, n: &Notice) {
    let body = gjc_tools::job::format_async_result(&n.result, env.artifacts_dir.as_deref());
    // 원본 `async-result.md`를 `prompt.render`로 펼친 것: post-render 정리까지 거친다.
    let content = gjc_session::template::format(&format!("<system-notice>\nBackground job {} has completed. Resume your work using the result below.\n{body}\n</system-notice>", n.id));
    env.jobs.push_notice(gjc_core::jobs::Notice {
        custom_type: "async-result".into(),
        content,
        display: true,
        details: json!({"jobs": [{"durationMs": n.duration_ms, "jobId": n.id, "label": "", "type": "task"}]}),
        opens_prompt: false,
    });
}
