//! 세션 범위의 공유 상태: `local://` 루트, 계획 모드의 계획 파일, 도구가 실행을 끊는 통로.
//! 호스트 스레드(제어)와 도는 도구가 같이 쓰므로 안쪽은 `Mutex`·`AtomicBool`이다.

use std::{
    path::PathBuf,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// 미리보기를 낸 도구가 `resolve`로 적용·버리기를 기다리는 동작(원본 `queueResolveHandler`의 호출 인자).
pub struct PendingAction {
    /// 승인 요청 표시 글(`AST Edit: 3 replacements in 2 files`).
    pub label: String,
    /// 미리보기를 낸 도구 이름.
    pub source_tool: String,
    /// `apply`가 오면 도는 일. 오류면 미리보기는 그대로 남고 모델이 다시 `resolve`할 수 있다.
    pub apply: Box<dyn Fn() -> futures::future::BoxFuture<'static, Result<crate::tool::ToolResult, crate::tool::ToolError>> + Send + Sync>,
}

/// 도구가 다음 모델 호출 앞에 끼워 넣는 steer 메시지(원본 `sendCustomMessage(..., {deliverAs: "steer"})`, 모델에는 사용자 메시지로 간다).
pub struct Reminder {
    pub custom_type: String,
    pub text: String,
    pub details: serde_json::Value,
}

/// 원본 `BashRestrictionProfile`("workflow" | "read-only"). 제한 역할 에이전트의 bash 자세.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashRestrictionProfile {
    Workflow,
    ReadOnly,
}

impl BashRestrictionProfile {
    pub fn is_read_only(self) -> bool {
        self == BashRestrictionProfile::ReadOnly
    }
}

/// 세션의 bash 제한(원본 `ToolSession.bashAllowedPrefixes`·`bashRestrictionProfile`과
/// gjc 바인딩이 쓰는 `credentialSessionId`). 모두 비어 있으면 제한이 없다.
#[derive(Debug, Clone, Default)]
pub struct BashRestriction {
    pub profile: Option<BashRestrictionProfile>,
    /// 정규화(trim·비공백 제거)된 허용 접두 목록.
    pub prefixes: Vec<String>,
    /// 자식 세션의 gjc 바인딩에 쓰는 부모(자격) 세션 id.
    pub credential_session_id: Option<String>,
}

pub struct SessionScope {
    pending_action: Mutex<Option<std::sync::Arc<PendingAction>>>,
    /// 다음 모델 호출 한 번을 `resolve`로 강제할지(원본 도구 선택 큐의 `pending-action` 지시는 한 번 쓰면 사라진다).
    force_resolve: AtomicBool,
    reminders: Mutex<Vec<Reminder>>,
    session_id: Mutex<String>,
    plan_file: Mutex<Option<String>>,
    tool_abort: AtomicBool,
    jobs: std::sync::Arc<crate::jobs::JobHub>,
    /// 세션마다 따로 두는 도구 상태(예: LSP 쓰기 통과 설정). 이 크레이트는 내용을 모른다.
    extensions: Mutex<std::collections::HashMap<&'static str, std::sync::Arc<dyn std::any::Any + Send + Sync>>>,
    /// bash 허용 접두·제한 프로필(원본 세션의 `bashAllowedPrefixes`·`bashRestrictionProfile`).
    bash_restriction: Mutex<BashRestriction>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 원본 `safeSessionId`(`internal-urls/local-protocol.ts` 170): 글자·숫자·`_.-` 밖은 `_`로 바꾸고, 빈 값·`.`·`..`이면 `session`.
fn safe_session_id(id: &str) -> String {
    let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '_' }).collect();
    if safe.is_empty() || safe == "." || safe == ".." { "session".into() } else { safe }
}

impl SessionScope {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self { pending_action: Mutex::new(None), force_resolve: AtomicBool::new(false), reminders: Mutex::new(Vec::new()), session_id: Mutex::new(session_id.into()), plan_file: Mutex::new(None), tool_abort: AtomicBool::new(false), jobs: Default::default(), extensions: Mutex::default(), bash_restriction: Mutex::default() }
    }

    /// 세션 도구 상태를 건다(같은 키는 덮어쓴다).
    pub fn set_extension(&self, key: &'static str, value: std::sync::Arc<dyn std::any::Any + Send + Sync>) {
        lock(&self.extensions).insert(key, value);
    }

    pub fn extension(&self, key: &'static str) -> Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
        lock(&self.extensions).get(key).cloned()
    }

    /// 대기 중인 미리보기 동작을 건다. 새 미리보기가 이전 것을 대신한다(원본: 가장 나중 미리보기가 이긴다).
    pub fn set_pending_action(&self, action: PendingAction) {
        *lock(&self.pending_action) = Some(std::sync::Arc::new(action));
        self.force_resolve.store(true, Ordering::SeqCst);
    }

    pub fn pending_action(&self) -> Option<std::sync::Arc<PendingAction>> {
        lock(&self.pending_action).clone()
    }

    /// 적용·버리기가 끝난 동작을 치운다.
    pub fn clear_pending_action(&self) {
        *lock(&self.pending_action) = None;
    }

    /// 적용이 실패했을 때 같은 지시를 다시 건다(원본 `onApplyError`의 `pushDirective`).
    pub fn force_resolve_again(&self) {
        self.force_resolve.store(true, Ordering::SeqCst);
    }

    /// 다음 모델 호출이 `resolve`를 이름으로 강제해야 하면 한 번만 `Some`이다(원본 도구 선택 큐: 지시는 한 호출에 쓰이고 사라진다).
    pub fn take_forced_tool(&self) -> Option<&'static str> {
        let armed = self.force_resolve.swap(false, Ordering::SeqCst);
        (armed && lock(&self.pending_action).is_some()).then_some("resolve")
    }

    /// 다음 steering 지점에 끼울 메시지를 쌓는다.
    pub fn push_reminder(&self, reminder: Reminder) {
        lock(&self.reminders).push(reminder);
    }

    pub fn take_reminders(&self) -> Vec<Reminder> {
        std::mem::take(&mut *lock(&self.reminders))
    }

    /// 뒤에서 도는 작업 장부.
    pub fn jobs(&self) -> &std::sync::Arc<crate::jobs::JobHub> {
        &self.jobs
    }

    /// 지금 세션 id.
    pub fn session_id(&self) -> String {
        lock(&self.session_id).clone()
    }

    pub fn set_session_id(&self, id: impl Into<String>) {
        *lock(&self.session_id) = id.into();
    }

    /// `local://`의 루트: `<임시 폴더>/gjc-local/<세션 id>`(원본 `resolveLocalRoot`의 관리되는 세션).
    pub fn local_root(&self) -> PathBuf {
        std::env::temp_dir().join("gjc-local").join(safe_session_id(&lock(&self.session_id)))
    }

    /// 계획 모드가 켜져 있으면 계획 파일 경로(`local://PLAN.md` 등).
    pub fn plan_file(&self) -> Option<String> {
        lock(&self.plan_file).clone()
    }

    pub fn set_plan_file(&self, path: Option<String>) {
        *lock(&self.plan_file) = path;
    }

    /// 도구가 도는 실행을 끊어 달라고 청한다(원본: 계획 승인 요청이 `session.abort()`를 부른다). 루프가 그 도구의 결과를 낸 뒤
    /// 실행을 끊는다(원본은 `tool_execution_end`를 받은 뒤에 끊는다).
    /// 세션의 bash 제한을 건다(하위 에이전트 세션만 값이 있다).
    pub fn set_bash_restriction(&self, restriction: BashRestriction) {
        *lock(&self.bash_restriction) = restriction;
    }

    /// 세션의 bash 제한(없으면 기본값).
    pub fn bash_restriction(&self) -> BashRestriction {
        lock(&self.bash_restriction).clone()
    }
    pub fn abort_run(&self) {
        self.tool_abort.store(true, Ordering::SeqCst);
    }

    /// 도구가 실행을 끊었는가(한 번 읽으면 지운다).
    pub fn take_tool_abort(&self) -> bool {
        self.tool_abort.swap(false, Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 세션_id는_안전한_글자만_남겨_루트가_된다() {
        assert_eq!(safe_session_id("a/b c"), "a_b_c");
        assert_eq!(safe_session_id(".."), "session");
        assert_eq!(safe_session_id(""), "session");
        let scope = SessionScope::new("abc-1");
        assert!(scope.local_root().ends_with("gjc-local/abc-1"));
    }

    #[test]
    fn 도구가_끊어_달라고_청하면_표지가_서고_한_번만_읽힌다() {
        let scope = SessionScope::new("s");
        assert!(!scope.take_tool_abort());
        scope.abort_run();
        assert!(scope.take_tool_abort());
        assert!(!scope.take_tool_abort(), "표지는 한 번 읽으면 지워진다");
    }
}
