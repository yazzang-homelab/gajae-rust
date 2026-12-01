//! 계획 모드(`mode.plan.set`). 원본 근거(`upstream/packages/coding-agent/src/`):
//! - `modes/interactive-mode.ts` 614~636 `setSdkPlanModeHandler`: 목표 모드가 켜져 있거나 멈춘 채면 켜기를 거절(`conflict`; 호스트
//!   응답으로는 `internal` "Control operation failed."), 켜기는 `PlanModeController.enter()`, 끄기는 `exit()`.
//! - `modes/controllers/plan-mode-controller.ts` `enter`·`exit`·`restoreFromSession`: 상태·`mode_change` 엔트리·복원.
//! - `session/agent-session.ts` `#buildPlanModeMessage`·`#buildPlanReferenceMessage`·`#buildAutomaticPlanModeMessage`·
//!   `#enforcePlanModeToolDecision`: 컨텍스트 메시지와 빈 실행.
//! - `plan-mode/state.ts` `restoredPlanFilePath`, `tools/plan-mode-guard.ts`(쓰기 가드는 `gjc-tools/src/local.rs`).
//!
//! 상태는 호스트 스레드(제어)와 실행기가 같이 쓰므로 안쪽은 `Mutex`다. 전이가 낳는 세션 기록은 [`PlanEffect`]로 쌓아 두었다가
//! 실행기가 차례대로 적는다(목표 모드의 `Effect`와 같은 방식).
//!
//! 원본과 다른 점
//! - `ask` 도구가 없어 빈 실행(`#enforcePlanModeToolDecision`)은 도구 목록에 `ask`를 붙이지 않고 `tool_choice: required`도 걸지
//!   않는다(`StreamOptions`에 `tool_choice`가 없다). 알림(developer 메시지)과 실행 수명 주기 프레임은 같다.
//! - 계획 승인 화면이 없다: `resolve`가 성공하면 원본처럼 실행을 끊고(`session.abort`) 계획 모드는 켜 둔다.
//! - 실행 중 켜기·끄기가 쌓은 `mode_change` 엔트리는 그 실행이 끝난 뒤에 적는다(원본은 바로 적는다).

use futures::future::BoxFuture;
use gjc_core::{AgentTool, SessionScope, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const ACTIVE_TEMPLATE: &str = include_str!("../prompts/plan-mode-active.md");
const REFERENCE_TEMPLATE: &str = include_str!("../prompts/plan-mode-reference.md");
const RESOLVE_DESCRIPTION: &str = include_str!("../prompts/resolve.md");
const REMINDER_TEMPLATE: &str = include_str!("../prompts/plan-mode-tool-decision-reminder.md");
/// 원본 `DEFAULT_PLAN_FILE_PATH`.
pub const DEFAULT_PLAN_FILE: &str = "local://PLAN.md";

/// 실행기가 세션에 적을 일.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanEffect {
    /// `mode_change`: `plan`(데이터 `{planFilePath}`)·`plan_paused`·`none`.
    Mode { mode: &'static str, plan_file_path: Option<String> },
    /// 숨은 `custom_message`(실행 중 켜서 steer로 보낸 컨텍스트).
    Custom { custom_type: &'static str, text: String },
}

#[derive(Default)]
struct Inner {
    enabled: bool,
    paused: bool,
    plan_file_path: String,
    has_entered: bool,
    reentry: bool,
    reference_sent: bool,
    reference_path: Option<String>,
    injected_sig: Option<String>,
    effects: Vec<PlanEffect>,
    /// 계획 모델로 갈아타기 전의 모델(원본 `#previousModelState`). 끌 때 되돌린다.
    previous_model: Option<(gjc_core::Model, Option<gjc_core::Effort>)>,
}

pub struct PlanHandle {
    scope: Arc<SessionScope>,
    inner: Mutex<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 원본 `restoredPlanFilePath`: 저장된 계획 경로는 세션 `local:` 루트 밑 상대 경로일 때만 받고, 아니면 기본값이다.
pub fn restored_plan_file_path(value: Option<&Value>) -> String {
    let Some(text) = value.and_then(Value::as_str) else { return DEFAULT_PLAN_FILE.into() };
    let relative = text.strip_prefix("local://").or_else(|| text.strip_prefix("local:")).filter(|r| !r.is_empty() && !r.contains(['\\', '%', '?', '#']));
    match relative {
        Some(r) if r.split('/').all(|s| !s.is_empty() && s != "." && s != "..") => text.to_string(),
        _ => DEFAULT_PLAN_FILE.into(),
    }
}

/// 원본 `framePlanModeDisplayPath`: 경로를 `<untrusted-content>`로 감싼다(안의 `critical`·`untrusted-content` 태그는 이스케이프).
fn frame_display_path(value: &str) -> String {
    let mut out = String::new();
    let lower = value.to_ascii_lowercase();
    let mut i = 0;
    'scan: while i < value.len() {
        if value[i..].starts_with('<') {
            let tail = &lower[i + 1..];
            let body = tail.strip_prefix('/').unwrap_or(tail).trim_start();
            for name in ["critical", "untrusted-content"] {
                if let Some(rest) = body.strip_prefix(name)
                    && (rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/'))
                {
                    out.push_str("&lt;");
                    i += 1;
                    continue 'scan;
                }
            }
        }
        let ch = value[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    format!("<untrusted-content>\n{out}\n</untrusted-content>")
}

impl PlanHandle {
    pub fn new(scope: Arc<SessionScope>) -> Arc<PlanHandle> {
        Arc::new(PlanHandle { scope, inner: Mutex::new(Inner::default()) })
    }

    /// 켜져 있으면 계획 파일 경로.
    fn plan_file(&self) -> Option<String> {
        let inner = lock(&self.inner);
        inner.enabled.then(|| inner.plan_file_path.clone())
    }

    pub fn enabled(&self) -> bool {
        lock(&self.inner).enabled
    }

    /// 원본 `getPlanModeState()`: 켜져 있을 때만 있다.
    pub fn state_json(&self) -> Option<Value> {
        let inner = lock(&self.inner);
        inner.enabled.then(|| json!({"enabled": true, "planFilePath": inner.plan_file_path, "workflow": "parallel", "reentry": inner.reentry}))
    }

    pub fn set_previous_model(&self, model: Option<(gjc_core::Model, Option<gjc_core::Effort>)>) {
        lock(&self.inner).previous_model = model;
    }

    pub fn take_previous_model(&self) -> Option<(gjc_core::Model, Option<gjc_core::Effort>)> {
        lock(&self.inner).previous_model.take()
    }

    pub fn take_effects(&self) -> Vec<PlanEffect> {
        std::mem::take(&mut lock(&self.inner).effects)
    }

    fn do_enter(&self, inner: &mut Inner, plan_file_path: String) {
        inner.paused = false;
        inner.enabled = true;
        // 원본 `setPlanModeState`: 켜면 참고 메시지를 다시 보낼 수 있게 하고 참고 경로를 계획 파일로 둔다.
        inner.reentry = inner.has_entered;
        inner.reference_sent = false;
        inner.reference_path = Some(plan_file_path.clone());
        inner.plan_file_path = plan_file_path.clone();
        inner.has_entered = true;
        self.scope.set_plan_file(Some(plan_file_path));
    }

    /// 원본 `enter()`. 이미 켜져 있으면 아무것도 하지 않는다(`false`). 새로 켰으면 `true`.
    pub fn enter(&self) -> bool {
        let mut inner = lock(&self.inner);
        if inner.enabled {
            return false;
        }
        self.do_enter(&mut inner, DEFAULT_PLAN_FILE.into());
        inner.effects.push(PlanEffect::Mode { mode: "plan", plan_file_path: Some(DEFAULT_PLAN_FILE.into()) });
        true
    }

    /// 원본 `exit()`. 켜져 있지 않으면 아무것도 하지 않는다(`false`).
    pub fn exit(&self) -> bool {
        let mut inner = lock(&self.inner);
        if !inner.enabled {
            return false;
        }
        inner.enabled = false;
        inner.paused = false;
        inner.plan_file_path.clear();
        self.scope.set_plan_file(None);
        inner.effects.push(PlanEffect::Mode { mode: "none", plan_file_path: None });
        true
    }

    /// 원본 `restoreFromSession`. `session_mode`는 마지막 `mode_change`의 `mode`, `data`는 그 데이터. 쓰는 엔트리가 있으면 쌓는다.
    pub fn restore(&self, session_mode: &str, data: Option<&Value>, plan_enabled_setting: bool) {
        let mut inner = lock(&self.inner);
        let planned = session_mode == "plan" || session_mode == "plan_paused";
        if !plan_enabled_setting {
            if planned {
                inner.effects.push(PlanEffect::Mode { mode: "none", plan_file_path: None });
            }
            return;
        }
        if !planned {
            return;
        }
        if session_mode == "plan" {
            let path = restored_plan_file_path(data.and_then(|d| d.get("planFilePath")));
            self.do_enter(&mut inner, path.clone());
            inner.effects.push(PlanEffect::Mode { mode: "plan", plan_file_path: Some(path) });
        } else {
            inner.paused = true;
            inner.has_entered = true;
        }
    }

    /// 켜는 순간 실행 중이면 steer로 보낼 컨텍스트 글(원본 `sendPlanModeContext`). 같은 글을 다음 프롬프트가 또 싣지 않게 표시한다.
    pub fn context_for_steer(&self) -> Option<String> {
        let text = self.context_message()?;
        lock(&self.inner).effects.push(PlanEffect::Custom { custom_type: "plan-mode-context", text: text.clone() });
        Some(text)
    }

    /// 이번 프롬프트에 싣을 `plan-mode-context` 글. 내용이 바뀌었거나 아직 안 실었을 때만 있다(원본 `#buildAutomaticPlanModeMessage`).
    pub fn context_message(&self) -> Option<String> {
        let mut inner = lock(&self.inner);
        if !inner.enabled {
            inner.injected_sig = None;
            return None;
        }
        let path = inner.plan_file_path.clone();
        let resolved = if path.starts_with("local:") { gjc_tools::local::resolve_local(Some(&self.scope), &gjc_tools::local::normalize_local_scheme(&path)).ok() } else { None };
        let plan_exists = resolved.as_ref().is_some_and(|p| p.exists());
        let ctx = json!({
            "planFilePath": frame_display_path(&path),
            "planExists": plan_exists,
            "askToolName": "ask",
            "writeToolName": "write",
            "editToolName": "edit",
            "reentry": inner.reentry,
            "iterative": false,
        });
        let content = gjc_session::template::render(ACTIVE_TEMPLATE, &ctx).unwrap_or_default();
        let signature = format!("enabled\u{0}{path}\u{0}parallel\u{0}{content}");
        if inner.injected_sig.as_deref() == Some(signature.as_str()) {
            return None;
        }
        inner.injected_sig = Some(signature);
        Some(content)
    }

    /// 계획 모드를 끈 뒤 처음 받는 프롬프트가 싣는 `plan-mode-reference` 글(원본 `#buildPlanReferenceMessage`).
    pub fn reference_message(&self) -> Option<String> {
        let mut inner = lock(&self.inner);
        if inner.enabled || inner.reference_sent {
            return None;
        }
        let path = inner.reference_path.clone()?;
        let resolved = gjc_tools::local::resolve_local(Some(&self.scope), &gjc_tools::local::normalize_local_scheme(&path)).ok()?;
        let content = std::fs::read_to_string(resolved).ok()?;
        let text = gjc_session::template::render(REFERENCE_TEMPLATE, &json!({"planFilePath": path, "planContent": content})).unwrap_or_default();
        inner.reference_sent = true;
        Some(text)
    }

    /// 압축·정리로 이력이 바뀌었다: 다음 프롬프트가 컨텍스트를 다시 싣는다(원본 `#resetInjectedContextSignatures`).
    pub fn reset_context_signature(&self) {
        lock(&self.inner).injected_sig = None;
    }

    /// 빈 실행의 알림(원본 `plan-mode-tool-decision-reminder`).
    pub fn reminder_text() -> String {
        gjc_session::template::render(REMINDER_TEMPLATE, &json!({"askToolName": "ask"})).unwrap_or_default()
    }
}

/// 숨은 `resolve` 도구(원본 `tools/resolve.ts`). 대기 중인 동작은 계획 모드의 승인 요청 하나뿐이다
/// (`plan-mode-controller.ts` `#runApprovalResolve`). 승인(`apply`)이 통하면 원본 이벤트 컨트롤러처럼 실행을 끊는다.
pub struct ResolveTool {
    plan: Arc<PlanHandle>,
}

impl ResolveTool {
    pub fn shared(plan: Arc<PlanHandle>) -> Arc<dyn AgentTool> {
        Arc::new(ResolveTool { plan })
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let Some(plan_path) = self.plan.plan_file() else {
            return Err(ToolError::new("No pending action to resolve. Nothing to apply or discard."));
        };
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let reason = args.get("reason").and_then(Value::as_str).unwrap_or("");
        let extra = args.get("extra").filter(|v| !v.is_null());
        let label = "Plan ready for approval";
        let mut base = json!({"action": action, "reason": reason, "sourceToolName": "plan_approval", "label": label});
        if let (Some(extra), Some(obj)) = (extra, base.as_object_mut()) {
            obj.insert("extra".into(), extra.clone());
        }
        if action != "apply" {
            return Ok(ToolResult::text(format!("Discarded: {label}. Reason: {reason}")).with_details(base));
        }
        let path = if plan_path.starts_with("local:") {
            gjc_tools::local::resolve_local(ctx.scope.as_deref(), &gjc_tools::local::normalize_local_scheme(&plan_path))?
        } else {
            gjc_tools::path::resolve_path(&ctx.cwd, &plan_path)
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Err(ToolError::new(format!("Plan file not found at {plan_path}. Write the finalized plan to {plan_path} before requesting approval.")));
        };
        let (title, file_name) = resolve_plan_title(extra.and_then(|e| e.get("title")), &content, &plan_path);
        if let Some(obj) = base.as_object_mut() {
            obj.insert("sourceResultDetails".into(), json!({"planFilePath": plan_path, "finalPlanFilePath": format!("local://{file_name}"), "title": title, "planExists": true}));
        }
        // 승인 요청은 도는 실행을 끊는다(원본 `handleApproval`의 `session.abort`). 이 도구의 결과 `message_end`는 `turn_end` 뒤로 간다.
        if let Some(scope) = &ctx.scope {
            scope.abort_run();
        }
        Ok(ToolResult::text("Plan ready for approval.").with_details(base))
    }
}

impl AgentTool for ResolveTool {
    fn name(&self) -> &str {
        "resolve"
    }
    fn description(&self) -> &str {
        RESOLVE_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["apply", "discard"]},
                "reason": {"type": "string", "description": "reason for action"},
                "extra": {"description": "free-form metadata", "type": "object", "propertyNames": {"type": "string"}, "additionalProperties": true},
            },
            "required": ["action", "reason"],
            "additionalProperties": false,
        })
    }
    fn intent(&self, args: &Value) -> Option<String> {
        let reason = args.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty());
        Some(match (args.get("action").and_then(Value::as_str), reason) {
            (Some("discard"), Some(r)) => format!("discarding: {r}"),
            (Some("discard"), None) => "discarding changes".into(),
            (_, Some(r)) => format!("accepting: {r}"),
            (_, None) => "accepting changes".into(),
        })
    }
    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            // 원본: 도구가 큐에 건 미리보기 동작(`peekQueueInvoker`)이 계획 모드의 상시 핸들러보다 먼저다.
            if let Some(pending) = ctx.scope.as_ref().and_then(|s| s.pending_action()) {
                return run_pending(&pending, &args, &ctx).await;
            }
            self.run(&args, &ctx)
        })
    }
}

/// 원본 `runResolveInvocation`: 대기 중인 미리보기 동작을 적용하거나 버린다.
/// 적용이 실패하면 미리보기는 그대로 남고(같은 강제 지시와 알림을 다시 건다) 모델이 `discard`하거나 고쳐서 다시 `apply`할 수 있다.
async fn run_pending(pending: &gjc_core::PendingAction, args: &Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
    let scope = ctx.scope.as_ref().ok_or_else(|| ToolError::new("No pending action to resolve. Nothing to apply or discard."))?;
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    let reason = args.get("reason").and_then(Value::as_str).unwrap_or("");
    let mut base = json!({"action": action, "reason": reason, "sourceToolName": pending.source_tool, "label": pending.label});
    if let (Some(extra), Some(obj)) = (args.get("extra").filter(|v| !v.is_null()), base.as_object_mut()) {
        obj.insert("extra".into(), extra.clone());
    }
    if action == "apply" {
        return match (pending.apply)().await {
            Ok(mut result) => {
                scope.clear_pending_action();
                let source = result.details.take();
                if let (Some(source), Some(obj)) = (source, base.as_object_mut()) {
                    obj.insert("sourceResultDetails".into(), source);
                }
                result.details = Some(base);
                Ok(result)
            }
            Err(error) => {
                scope.force_resolve_again();
                scope.push_reminder(gjc_core::Reminder {
                    custom_type: "resolve-reminder".into(),
                    text: "<system-reminder>\nThis is a preview. Call the `resolve` tool to apply or discard these changes.\n</system-reminder>".into(),
                    details: json!({"toolName": pending.source_tool}),
                });
                Err(error)
            }
        };
    }
    scope.clear_pending_action();
    Ok(ToolResult::text(format!("Discarded: {}. Reason: {reason}", pending.label)).with_details(base))
}

/// 원본 `normalizePlanTitle`(`plan-mode/approved-plan.ts`).
fn normalize_plan_title(title: &str) -> Result<(String, String), String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("Plan title is required and must not be empty.".into());
    }
    if trimmed.contains(['/', '\\']) || trimmed.contains("..") {
        return Err("Plan title must not contain path separators or '..'.".into());
    }
    let without_ext = if trimmed.len() >= 3 && trimmed.get(trimmed.len() - 3..).is_some_and(|s| s.eq_ignore_ascii_case(".md")) { &trimmed[..trimmed.len() - 3] } else { trimmed };
    let mut sanitized = String::new();
    let mut in_space = false;
    for c in without_ext.chars() {
        if c.is_whitespace() {
            if !in_space {
                sanitized.push('-');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            sanitized.push(c);
        }
    }
    while sanitized.contains("--") {
        sanitized = sanitized.replace("--", "-");
    }
    let sanitized = sanitized.trim_matches('-').to_string();
    if sanitized.is_empty() {
        return Err("Plan title must contain at least one letter, number, underscore, or hyphen after sanitization.".into());
    }
    Ok((sanitized.clone(), format!("{sanitized}.md")))
}

/// 원본 `resolvePlanTitle`: 넘겨 준 제목 → 첫 `# 제목` → 파일 이름 줄기 → `plan`.
pub fn resolve_plan_title(supplied: Option<&Value>, plan_content: &str, plan_file_path: &str) -> (String, String) {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(s) = supplied.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(s.to_string());
    }
    let heading = plan_content.lines().find_map(|l| {
        let t = l.trim_start_matches([' ', '\t']);
        let rest = t.strip_prefix('#')?;
        let body = rest.strip_prefix([' ', '\t'])?.trim();
        (!body.is_empty()).then(|| body.to_string())
    });
    candidates.extend(heading);
    let without_scheme = plan_file_path.trim_start_matches("local:").trim_start_matches('/');
    let last = without_scheme.rsplit(['\\', '/']).next().unwrap_or("");
    let stem = if last.len() >= 3 && last.get(last.len() - 3..).is_some_and(|s| s.eq_ignore_ascii_case(".md")) { &last[..last.len() - 3] } else { last };
    if !stem.is_empty() {
        candidates.push(stem.to_string());
    }
    candidates.push("plan".into());
    candidates.iter().find_map(|c| normalize_plan_title(c).ok()).unwrap_or_else(|| ("plan".into(), "plan.md".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 시험마다 다른 세션 id의 `local://` 루트를 비운 채로 쓴다(임시 폴더에 앞 실행의 파일이 남아 있을 수 있다).
    fn handle(id: &str) -> Arc<PlanHandle> {
        let scope = Arc::new(SessionScope::new(id));
        let _ = std::fs::remove_dir_all(scope.local_root());
        PlanHandle::new(scope)
    }

    fn write_plan(h: &PlanHandle, text: &str) {
        let root = h.scope.local_root();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("PLAN.md"), text).unwrap();
    }

    #[test]
    fn 켜기는_상태를_돌려주고_다시_켜도_그대로이며_재진입은_표시된다() {
        let h = handle("plan-test-enter");
        assert_eq!(h.state_json(), None);
        assert!(h.enter());
        assert_eq!(h.state_json(), Some(json!({"enabled": true, "planFilePath": "local://PLAN.md", "workflow": "parallel", "reentry": false})));
        assert!(!h.enter(), "이미 켜져 있으면 아무것도 하지 않는다");
        assert_eq!(h.state_json().unwrap()["reentry"], json!(false), "다시 켜기는 상태를 바꾸지 않는다");
        assert!(h.exit());
        assert!(!h.exit(), "꺼져 있을 때 끄기는 아무것도 하지 않는다");
        assert!(h.enter());
        assert_eq!(h.state_json().unwrap()["reentry"], json!(true), "한 번 들어갔다 나온 뒤 켜면 재진입이다");
        assert_eq!(
            h.take_effects(),
            vec![
                PlanEffect::Mode { mode: "plan", plan_file_path: Some("local://PLAN.md".into()) },
                PlanEffect::Mode { mode: "none", plan_file_path: None },
                PlanEffect::Mode { mode: "plan", plan_file_path: Some("local://PLAN.md".into()) },
            ]
        );
    }

    #[test]
    fn 켜고_끄면_범위의_계획_파일_표지가_따라온다() {
        let h = handle("plan-test-scope");
        h.enter();
        assert_eq!(h.scope.plan_file().as_deref(), Some("local://PLAN.md"));
        h.exit();
        assert_eq!(h.scope.plan_file(), None);
    }

    #[test]
    fn 컨텍스트는_바뀔_때만_싣고_끄면_서명이_지워진다() {
        let h = handle("plan-test-context");
        assert_eq!(h.context_message(), None, "꺼져 있으면 없다");
        h.enter();
        let first = h.context_message().expect("처음에는 싣는다");
        assert!(first.contains("Plan mode active"), "{first}");
        assert!(first.contains("You MUST create a plan at `<untrusted-content>\nlocal://PLAN.md\n</untrusted-content>`"), "파일이 없으면 만들라고 한다: {first}");
        assert_eq!(h.context_message(), None, "같은 글은 다시 싣지 않는다");
        write_plan(&h, "# 계획\n");
        let changed = h.context_message().expect("계획 파일이 생겨 글이 바뀌었다");
        assert!(changed.contains("Plan file exists at"), "{changed}");
        h.reset_context_signature();
        assert!(h.context_message().is_some(), "서명을 지우면 다시 싣는다");
        h.exit();
        assert_eq!(h.context_message(), None);
        h.enter();
        let again = h.context_message().expect("끄면 서명이 지워져 다시 켠 뒤 싣는다");
        assert!(again.contains("Plan file exists at"), "{again}");
    }

    #[test]
    fn 끈_뒤_첫_프롬프트가_계획_파일을_참고로_싣고_한_번만_싣는다() {
        let h = handle("plan-test-reference");
        let _ = std::fs::remove_dir_all(h.scope.local_root());
        h.enter();
        h.exit();
        assert_eq!(h.reference_message(), None, "계획 파일이 없으면 싣지 않는다");
        write_plan(&h, "# 계획\n1. 하나\n");
        let text = h.reference_message().expect("파일이 있으면 싣는다");
        assert!(text.contains("Plan file from previous session: `local://PLAN.md`") && text.contains("1. 하나"), "{text}");
        assert_eq!(h.reference_message(), None, "한 번만 싣는다");
        h.enter();
        assert_eq!(h.reference_message(), None, "켜져 있는 동안은 싣지 않는다");
        h.exit();
        assert!(h.reference_message().is_some(), "다시 켰다 끄면 다시 싣는다");
    }

    #[test]
    fn 복원은_설정과_저장된_모드를_따른다() {
        let h = handle("plan-test-restore");
        h.restore("none", None, true);
        assert!(!h.enabled());
        h.restore("plan", Some(&json!({"planFilePath": "local://PLAN.md"})), false);
        assert!(!h.enabled(), "plan.enabled가 꺼져 있으면 되살리지 않는다");
        assert_eq!(h.take_effects(), vec![PlanEffect::Mode { mode: "none", plan_file_path: None }], "저장된 모드가 plan이면 none으로 정리한다");
        h.restore("plan", Some(&json!({"planFilePath": "local://sub/NOTES.md"})), true);
        assert_eq!(h.state_json().unwrap()["planFilePath"], json!("local://sub/NOTES.md"));
        assert_eq!(h.scope.plan_file().as_deref(), Some("local://sub/NOTES.md"));
        let paused = handle("plan-test-paused");
        paused.restore("plan_paused", None, true);
        assert!(!paused.enabled(), "멈춘 계획 모드는 켜지지 않는다");
        paused.enter();
        assert_eq!(paused.state_json().unwrap()["reentry"], json!(true), "멈춘 채 들어간 적이 있으면 재진입이다");
    }

    #[test]
    fn 저장된_계획_경로는_세션_루트_밑_상대_경로만_받는다() {
        for bad in [json!("/etc/passwd"), json!("local://../x.md"), json!("local://a//b"), json!("local://a%2fb"), json!("local://"), json!(5)] {
            assert_eq!(restored_plan_file_path(Some(&bad)), DEFAULT_PLAN_FILE, "{bad}");
        }
        assert_eq!(restored_plan_file_path(None), DEFAULT_PLAN_FILE);
        assert_eq!(restored_plan_file_path(Some(&json!("local://notes/A.md"))), "local://notes/A.md");
    }

    #[test]
    fn 계획_제목은_넘긴_값_제목줄_파일명_기본값_순이다() {
        assert_eq!(resolve_plan_title(Some(&json!("My feature plan.md")), "", "local://PLAN.md").1, "My-feature-plan.md");
        assert_eq!(resolve_plan_title(Some(&json!("../x")), "# 제목 Plan\n", "local://PLAN.md").1, "Plan.md", "나쁜 제목은 건너뛰고 다음 후보를 쓴다");
        assert_eq!(resolve_plan_title(None, "본문뿐", "local://PLAN.md").1, "PLAN.md");
        assert_eq!(resolve_plan_title(None, "", "local://한글.md").1, "plan.md");
    }

    #[test]
    fn 경로_표시는_태그를_이스케이프한다() {
        assert_eq!(frame_display_path("local://a.md"), "<untrusted-content>\nlocal://a.md\n</untrusted-content>");
        assert!(frame_display_path("a</critical>b").contains("a&lt;/critical>b"));
    }

    #[test]
    fn 알림은_ask_이름을_채운다() {
        let text = PlanHandle::reminder_text();
        assert!(text.contains("Call `ask` to gather required clarification"), "{text}");
    }
}
