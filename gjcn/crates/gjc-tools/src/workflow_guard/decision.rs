//! 워크플로 변경 가드의 결정부(원본 `workflow-mutation-guard.ts`의 메시지 상수, `WORKFLOW_MUTATION_TOOL_NAMES`,
//! `extractWriteTargets`·`extractAstEditTargets`·`extractVimSwitchTargets`·`extractApplyPatchTargets`·`extractEditTargets`,
//! `extractTargets`, `assertWorkflowMutationRawPathsAllowed`, `getWorkflowMutationDecision`, `assertWorkflowMutationAllowed`)
//! 와 연결부(`tools/monitor-mutation.ts`·`tools/recipe/recipe-guard.ts`·`agent-session.ts`의 도구 감싸기와
//! `assertDebugExecutionMutationAllowed`·`tools/ast-edit-write-path.ts` 호출).

use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, SessionScope, ToolContext, ToolError, ToolResult};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

use super::ExtractedTargets;
use super::paths;
use super::state::{self, GatedSkill};

// ───────────────────────────── 메시지(원본 29~38행, 바이트 그대로) ─────────────────────────────

pub const DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE: &str = "Deep-interview phase boundary: continue gathering context/questions/risks and emit a handoff/spec before code edits. Mutation tools and patch execution are blocked while deep-interview is active; finalize specs through `gjc deep-interview --write --stage final` or hand off to an execution phase.";
pub const WORKFLOW_STATE_MUTATION_BLOCK_MESSAGE: &str = ".gjc workflow state and artifacts are runtime-owned. Agent mutation tools cannot edit `.gjc/**`; use the sanctioned `gjc` CLI instead.";
pub const RALPLAN_MUTATION_BLOCK_MESSAGE: &str = "Ralplan planning phase boundary: keep refining the consensus plan and persist plan artifacts through `gjc ralplan --write` (stage scratch files under a temp dir if needed). Product-code mutation tools and patch execution are blocked while ralplan is active; mutate only after the plan is approved and execution begins.";
pub const ULTRAGOAL_GOAL_PLANNING_MUTATION_BLOCK_MESSAGE: &str = "Ultragoal goal-planning phase boundary: finish goal planning and record goals through `gjc ultragoal` before editing code. Product-code mutation tools and patch execution are blocked until goal planning completes and execution begins.";
pub const AUTORESEARCH_MUTATION_BLOCK_MESSAGE: &str = "Autoresearch research-only boundary: this workflow produces findings, evidence, and a verdict — never product code. Product-code mutation tools and patch execution are blocked everywhere, on every branch. Write the root `autoresearch.sh` only with direct file tools; mission state stays writable through the sanctioned `gjc autoresearch` CLI. Run experiments through the `python` tool, or finish the mission and hand off to an approved implementation workflow.";

/// 원본 `planningPhaseBlockMessage`.
fn planning_phase_block_message(skill: GatedSkill) -> &'static str {
    match skill {
        GatedSkill::Ralplan => RALPLAN_MUTATION_BLOCK_MESSAGE,
        GatedSkill::Autoresearch => AUTORESEARCH_MUTATION_BLOCK_MESSAGE,
        GatedSkill::Ultragoal => ULTRAGOAL_GOAL_PLANNING_MUTATION_BLOCK_MESSAGE,
        GatedSkill::DeepInterview => DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE,
    }
}

/// 원본 `WORKFLOW_MUTATION_TOOL_NAMES`.
pub const WORKFLOW_MUTATION_TOOL_NAMES: [&str; 7] = ["edit", "write", "ast_edit", "bash", "github", "eval", "python"];
/// 원본 `AUTORESEARCH_HARNESS_FILE_TOOL_NAMES`.
const AUTORESEARCH_HARNESS_FILE_TOOL_NAMES: [&str; 2] = ["edit", "write"];

/// 원본 `isWorkflowMutationTool`.
pub fn is_workflow_mutation_tool(name: &str) -> bool {
    WORKFLOW_MUTATION_TOOL_NAMES.contains(&name)
}

// ───────────────────────────── 대상 추출 ─────────────────────────────

fn get_record(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    v.as_object()
}

fn add_path(targets: &mut ExtractedTargets, value: Option<&Value>) {
    if let Some(s) = value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        targets.paths.push(s.to_string());
    }
}

/// 원본 `extractWriteTargets`.
fn extract_write_targets(args: &Value) -> ExtractedTargets {
    let mut targets = ExtractedTargets::default();
    if let Some(record) = get_record(args) {
        add_path(&mut targets, record.get("path"));
    }
    if targets.paths.is_empty() {
        targets.unknown = true;
    }
    targets
}

/// 원본 `extractAstEditTargets`.
fn extract_ast_edit_targets(args: &Value) -> ExtractedTargets {
    let mut targets = ExtractedTargets::default();
    if let Some(paths) = get_record(args).and_then(|r| r.get("paths")).and_then(Value::as_array) {
        for entry in paths {
            add_path(&mut targets, Some(entry));
        }
    }
    if targets.paths.is_empty() {
        targets.unknown = true;
    }
    targets
}

/// 원본 `VIM_FILE_SWITCH_RE`.
static VIM_FILE_SWITCH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*:(?:e|e!|edit|edit!)(?:\s+([^<\r\n]+))?(?:<CR>|\r|\n|$)").unwrap());

/// 원본 `extractVimSwitchTargets`: `:edit <경로><CR>` 키 시퀀스의 파일 전환.
fn extract_vim_switch_targets(steps: Option<&Value>, targets: &mut ExtractedTargets) {
    let Some(steps) = steps.and_then(Value::as_array) else { return };
    for step in steps {
        let Some(keys) = get_record(step).and_then(|r| r.get("kbd")).and_then(Value::as_array) else { continue };
        for key in keys {
            let Some(key) = key.as_str() else { continue };
            let Some(m) = VIM_FILE_SWITCH_RE.captures(key) else { continue };
            match m.get(1).map(|g| g.as_str().trim()).filter(|s| !s.is_empty()) {
                Some(path) => targets.paths.push(path.to_string()),
                None => targets.unknown = true,
            }
        }
    }
}

/// 원본 `extractApplyPatchTargets`의 봉투 확장 부분(`expandApplyPatchToEntries`).
fn extract_apply_patch_targets(args: &Value, targets: &mut ExtractedTargets) -> bool {
    let Some(input) = get_record(args).and_then(|r| r.get("input")).and_then(Value::as_str) else {
        return false;
    };
    match crate::patch::envelope::parse_apply_patch(input) {
        Ok(entries) => {
            for entry in entries {
                add_path(targets, Some(&Value::String(entry.path)));
                if let Some(rename) = entry.rename {
                    add_path(targets, Some(&Value::String(rename)));
                }
            }
        }
        Err(_) => targets.unknown = true,
    }
    true
}

/// 원본 `extractEditTargets`: apply_patch 봉투 → `path`/`file`/`edits[].rename`·`edits[].path` → vim 전환 순서.
fn extract_edit_targets(args: &Value, custom_wire_name: Option<&str>, edit_mode: Option<&str>) -> ExtractedTargets {
    let record = get_record(args);
    let mut targets = ExtractedTargets::default();
    let is_apply_patch_mode = custom_wire_name == Some("apply_patch") || edit_mode == Some("apply_patch");
    let has_apply_patch_input = record.and_then(|r| r.get("input")).is_some_and(Value::is_string);
    if is_apply_patch_mode || has_apply_patch_input {
        extract_apply_patch_targets(args, &mut targets);
        if targets.paths.is_empty() {
            targets.unknown = true;
        }
        return targets;
    }

    if let Some(record) = record {
        add_path(&mut targets, record.get("path"));
        add_path(&mut targets, record.get("file"));
        if let Some(edits) = record.get("edits").and_then(Value::as_array) {
            for edit in edits {
                if let Some(edit_record) = get_record(edit) {
                    add_path(&mut targets, edit_record.get("rename"));
                    add_path(&mut targets, edit_record.get("path"));
                }
            }
        }
        if record.get("file").is_some() || edit_mode == Some("vim") {
            extract_vim_switch_targets(record.get("steps"), &mut targets);
        }
    }
    if targets.paths.is_empty() {
        targets.unknown = true;
    }
    targets
}

/// 원본 `extractTargets`: 도구 이름·와이어 이름·edit 모드로 갈라 각 추출기를 부른다.
fn extract_targets(input: &GuardInput) -> ExtractedTargets {
    match input.tool_name {
        "write" => extract_write_targets(input.args),
        "ast_edit" => extract_ast_edit_targets(input.args),
        "edit" => extract_edit_targets(input.args, input.custom_wire_name, input.edit_mode),
        "bash" => super::extract_bash_targets(input.args),
        "github" => super::extract_github_targets(input.args),
        "python" | "eval" => super::extract_code_tool_targets(input.tool_name, input.args),
        _ => ExtractedTargets { paths: Vec::new(), unknown: true, explicit_mutation: false },
    }
}

// ───────────────────────────── 입력·결정 ─────────────────────────────

/// 원본 `WorkflowMutationGuardInput`. `scope`는 `local://` 대상 해석에 쓴다(원본의 `LocalProtocolHandler.resolveOptions()` 대응).
pub struct GuardInput<'a> {
    pub cwd: &'a Path,
    /// 세션 범위(`local://` 루트·세션 id 기본값). 없으면 `local://`는 미해석이다.
    pub scope: Option<&'a SessionScope>,
    pub session_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub tool_name: &'a str,
    /// 원본 `tool.customWireName`(apply_patch 모드의 `edit`만 값이 있다).
    pub custom_wire_name: Option<&'a str>,
    /// 원본 `tool.mode`(edit 도구가 호출 시점에 해석하는 모드).
    pub edit_mode: Option<&'a str>,
    pub args: &'a Value,
    pub force_override: bool,
    /// 원본 `enforceWorkflowState`: `false`가 아니면 `.gjc/**`를 늘 막는다.
    pub enforce_workflow_state: bool,
}

/// 원본 `WorkflowMutationDecision`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    pub blocked: bool,
    pub message: Option<String>,
    pub targets: Vec<String>,
    pub reason: Option<String>,
    pub command: Option<String>,
}

impl Decision {
    fn allowed(targets: Vec<String>) -> Self {
        Decision { blocked: false, targets, ..Decision::default() }
    }

    fn blocked(message: impl Into<String>, targets: Vec<String>, reason: &str, command: Option<String>) -> Self {
        Decision { blocked: true, message: Some(message.into()), targets, reason: Some(reason.to_string()), command }
    }
}

/// 원본 `getWorkflowMutationDecision`.
pub fn workflow_mutation_decision(input: &GuardInput) -> Result<Decision, String> {
    let (cwd, scope) = (input.cwd, input.scope);
    if !is_workflow_mutation_tool(input.tool_name) {
        return Ok(Decision::allowed(Vec::new()));
    }
    let targets = extract_targets(input);
    if input.tool_name != "bash" && input.enforce_workflow_state && paths::has_blocked_gjc_target(cwd, scope, &targets) {
        let state_skill = paths::first_blocked_workflow_state_skill(cwd, scope, &targets);
        let command = state_skill.map(paths::sanctioned_workflow_state_command).unwrap_or_else(|| "gjc <workflow-command>".to_string());
        return Ok(Decision::blocked(format!("{WORKFLOW_STATE_MUTATION_BLOCK_MESSAGE}\nUse: {command}"), targets.paths, if state_skill.is_some() { "workflow-state-target" } else { "gjc-target" }, Some(command)));
    }
    let guard_context = state::read_workflow_guard_context(cwd, input.session_id, input.thread_id)?;
    let planning = state::get_active_planning_skill(cwd, input.session_id, input.thread_id, Some(&guard_context))?;
    let Some(planning) = planning else {
        return Ok(Decision::allowed(Vec::new()));
    };
    if input.force_override {
        return Ok(Decision::allowed(Vec::new()));
    }
    // 원본의 autoresearch 하니스 예외: 직접 파일 도구가 루트 `autoresearch.sh`만 겨냥하고 공유 대상이 아닐 때.
    if planning.skill == GatedSkill::Autoresearch
        && AUTORESEARCH_HARNESS_FILE_TOOL_NAMES.contains(&input.tool_name)
        && !targets.paths.is_empty()
        && !targets.unknown
        && targets.paths.iter().all(|p| paths::is_autoresearch_authorized_research_path(cwd, p))
        && targets.paths.iter().all(|p| paths::has_unshared_file_target(cwd, scope, p))
    {
        return Ok(Decision::allowed(targets.paths));
    }
    let message = planning_phase_block_message(planning.skill);
    if targets.unknown && (input.tool_name != "bash" || targets.explicit_mutation) {
        return Ok(Decision::blocked(message, targets.paths, "unknown-target", None));
    }
    let blocked_targets = paths::planning_blocked_targets(cwd, scope, &targets, guard_context.session_id.as_deref());
    if blocked_targets.is_empty() {
        return Ok(Decision::allowed(targets.paths));
    }
    Ok(Decision::blocked(
        message,
        targets.paths.clone(),
        if paths::all_targets_allowlisted(cwd, scope, &targets, guard_context.session_id.as_deref()) { "handoff-artifact-tool-target" } else { "phase-boundary" },
        None,
    ))
}

/// 원본 `assertWorkflowMutationAllowed`.
pub fn assert_workflow_mutation_allowed(input: &GuardInput) -> Result<(), String> {
    let decision = workflow_mutation_decision(input)?;
    if decision.blocked {
        return Err(decision.message.unwrap_or_else(|| DEEP_INTERVIEW_MUTATION_BLOCK_MESSAGE.to_string()));
    }
    Ok(())
}

/// 원본 `assertWorkflowMutationRawPathsAllowed`(지연 적용 대상의 날 경로).
pub fn assert_raw_paths_allowed(cwd: &Path, scope: Option<&SessionScope>, session_id: Option<&str>, thread_id: Option<&str>, raw_paths: &[String], force_override: bool) -> Result<(), String> {
    let targets = ExtractedTargets { paths: raw_paths.to_vec(), unknown: raw_paths.is_empty(), explicit_mutation: false };
    // `.gjc/**` 런타임 소유 차단은 언제나, `forceOverride`보다 앞선다.
    if paths::has_blocked_gjc_target(cwd, scope, &targets) {
        let command = paths::first_blocked_workflow_state_skill(cwd, scope, &targets).map(paths::sanctioned_workflow_state_command).unwrap_or_else(|| "gjc <workflow-command>".to_string());
        return Err(format!("{WORKFLOW_STATE_MUTATION_BLOCK_MESSAGE}\nUse: {command}"));
    }
    if force_override {
        return Ok(());
    }
    let guard_context = state::read_workflow_guard_context(cwd, session_id, thread_id)?;
    let Some(planning) = state::get_active_planning_skill(cwd, session_id, thread_id, Some(&guard_context))? else { return Ok(()) };
    let message = planning_phase_block_message(planning.skill);
    if raw_paths.is_empty() {
        return Err(message.to_string());
    }
    let blocked = paths::planning_blocked_targets(cwd, scope, &targets, guard_context.session_id.as_deref());
    if !blocked.is_empty() {
        return Err(message.to_string());
    }
    Ok(())
}

// ───────────────────────────── monitor·recipe·debug 연결 ─────────────────────────────

fn scope_session_id(scope: Option<&SessionScope>) -> Option<String> {
    scope.map(|s| s.session_id())
}

/// 원본 `assertMonitorMutationAllowed`(`tools/monitor-mutation.ts`): bash 모양 인자로 같은 가드를 돌린다.
pub fn assert_monitor_mutation_allowed(cwd: &Path, scope: Option<&SessionScope>, command: &str) -> Result<(), String> {
    let session_id = scope_session_id(scope);
    let args = serde_json::json!({"command": command});
    assert_workflow_mutation_allowed(&GuardInput {
        cwd,
        scope,
        session_id: session_id.as_deref(),
        thread_id: None,
        tool_name: "bash",
        custom_wire_name: None,
        edit_mode: None,
        args: &args,
        force_override: false,
        enforce_workflow_state: true,
    })
}

/// 원본 `assertRecipeCommandAllowed`(`tools/recipe/recipe-guard.ts`).
pub fn assert_recipe_command_allowed(cwd: &Path, scope: Option<&SessionScope>, command: &str, command_cwd: Option<&str>) -> Result<(), String> {
    let session_id = scope_session_id(scope);
    let args = match command_cwd {
        Some(c) => serde_json::json!({"command": command, "cwd": c}),
        None => serde_json::json!({"command": command}),
    };
    assert_workflow_mutation_allowed(&GuardInput {
        cwd,
        scope,
        session_id: session_id.as_deref(),
        thread_id: None,
        tool_name: "bash",
        custom_wire_name: None,
        edit_mode: None,
        args: &args,
        force_override: false,
        enforce_workflow_state: true,
    })
}

/// 원본 `assertDebugExecutionMutationAllowed`(`agent-session.ts` 2414행): `launch`/`attach`는 불투명 변경으로 닫힌다.
pub fn assert_debug_execution_mutation_allowed(cwd: &Path, scope: Option<&SessionScope>, args: &Value) -> Result<(), String> {
    let record = args.as_object();
    let action = record.and_then(|r| r.get("action")).and_then(Value::as_str);
    if action != Some("launch") && action != Some("attach") {
        return Ok(());
    }
    let program = record.and_then(|r| r.get("program")).and_then(Value::as_str).filter(|s| !s.is_empty());
    let raw_paths: Vec<String> = match program {
        Some(p) => vec![String::new(), p.to_string()],
        None => vec![String::new()],
    };
    let session_id = scope_session_id(scope);
    assert_raw_paths_allowed(cwd, scope, session_id.as_deref(), None, &raw_paths, false)
}

// ───────────────────────────── 도구 감싸기 ─────────────────────────────

/// 원본 `#wrapToolForWorkflowMutationGuard`(`agent-session.ts` 14247행): 변경 도구·`debug`의 execute 앞에 가드를 둔다.
/// 막히면 `ToolError`가 도구 오류 결과가 된다(원본이 `ToolError`를 던지는 것과 같다).
pub struct GuardedTool {
    inner: Arc<dyn AgentTool>,
    /// `tool.mode` 대응: 호출 시점의 edit 모드(`apply_patch`·`vim` 판별에 쓴다).
    edit_mode: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl GuardedTool {
    /// `inner`를 감싼다. `edit_mode`는 edit 도구의 모드 해석기(보통 공유 `EditModeContext`)다.
    pub fn wrap(inner: Arc<dyn AgentTool>, edit_mode: Arc<dyn Fn() -> Option<String> + Send + Sync>) -> Arc<dyn AgentTool> {
        Arc::new(Self { inner, edit_mode })
    }
}

impl AgentTool for GuardedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }
    fn custom_wire_name(&self) -> Option<&str> {
        self.inner.custom_wire_name()
    }
    fn custom_format(&self) -> Option<Value> {
        self.inner.custom_format()
    }
    fn concurrency(&self) -> Concurrency {
        self.inner.concurrency()
    }
    fn intent(&self, args: &Value) -> Option<String> {
        self.inner.intent(args)
    }
    fn matcher_entries(&self, args: &Value, cwd: &Path) -> Option<Vec<gjc_core::MatcherEntry>> {
        self.inner.matcher_entries(args, cwd)
    }
    fn matcher_digest(&self, args: &Value, cwd: &Path) -> Option<String> {
        self.inner.matcher_digest(args, cwd)
    }
    fn raw_argument_validation(&self, args: &serde_json::Value) -> gjc_core::RawArgumentValidation {
        self.inner.raw_argument_validation(args)
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        self.inner.display_safe_escaped_arg_fields()
    }

    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let name = self.inner.name();
            if is_workflow_mutation_tool(name) || name == "debug" {
                let scope = ctx.scope.as_deref();
                let blocked = if name == "debug" {
                    assert_debug_execution_mutation_allowed(&ctx.cwd, scope, &args)
                } else {
                    let session_id = scope_session_id(scope);
                    // 원본 `tool.mode`는 edit 도구에만 있다(`modeOrDefault`는 호출 시점 해석).
                    let edit_mode = if name == "edit" { (self.edit_mode)() } else { None };
                    assert_workflow_mutation_allowed(&GuardInput {
                        cwd: &ctx.cwd,
                        scope,
                        session_id: session_id.as_deref(),
                        thread_id: None,
                        tool_name: name,
                        custom_wire_name: self.inner.custom_wire_name(),
                        edit_mode: edit_mode.as_deref(),
                        args: &args,
                        force_override: false,
                        enforce_workflow_state: true,
                    })
                };
                if let Err(message) = blocked {
                    return Err(ToolError::new(message));
                }
            }
            self.inner.execute(tool_call_id, args, ctx).await
        })
    }
}

/// 원본 `#wrapToolForWorkflowMutationGuard`의 도구 필터 + 감싸기: 목록에서 변경 도구·`debug`만 [`GuardedTool`]로 바꾼다.
/// `edit_mode`는 공유 `EditModeContext`다(원본 `tool.mode` getter와 같이 호출 때마다 다시 해석한다).
pub fn guard_tool_list(tools: Vec<Arc<dyn AgentTool>>, edit_mode: Arc<crate::edit_mode::EditModeContext>) -> Vec<Arc<dyn AgentTool>> {
    tools
        .into_iter()
        .map(|t| {
            if is_workflow_mutation_tool(t.name()) || t.name() == "debug" {
                let ctx = edit_mode.clone();
                GuardedTool::wrap(t, Arc::new(move || Some(ctx.mode_or_default().id().to_string())))
            } else {
                t
            }
        })
        .collect()
}
