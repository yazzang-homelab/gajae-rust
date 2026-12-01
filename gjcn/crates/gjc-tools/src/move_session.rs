//! `move_session` 도구: 세션을 지금 세션 폴더 안쪽의 폴더로 옮긴다(원본 `tools/move-session.ts`와
//! `sdk/session.ts`의 `rescopeSessionCwd`, 3121–3380).
//!
//! 이 도구는 검사(경로 풀기·심볼릭 링크 따라가기·"엄밀히 안쪽" 확인)와 문구만 맡는다.
//! 세션 파일·아티팩트 폴더를 옮기는 일은 세션을 쥔 쪽이 [`SessionRescope::commit`]으로 한다.
//!
//! # 미구현
//! - 원본은 열린 디렉터리 핸들로 옮기는 동안 대상의 신원(dev/ino)이 바뀌었는지 다시 확인한다
//!   (`Directory identity changed during confinement validation`). 여기서는 검사 직후 한 번만 확인한다.
//! - 활성 워크플로 스킬이 있으면 거절하는 검사(`A workflow skill is active in this session; …`).
//!   이 재구현에는 실행 중 워크플로 스킬 상태가 없다.
//! - 플러그인·LSP·SSH 도구의 cwd 재바인딩과 프로세스 cwd 이동(`setProjectDir`). 해당 기능이 없다.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};

const DESCRIPTION: &str = include_str!("../prompts/move_session.md");

/// 세션이 `move_session`에 내놓는 옮기기 권한(원본 `ToolSession.rescopeSessionCwd`의 뒷면).
pub trait SessionRescope: Send + Sync {
    /// 세션의 지금 작업 폴더.
    fn current_cwd(&self) -> PathBuf;
    /// 이 세션이 이미 한 번 옮겼는가.
    fn consumed(&self) -> bool;
    /// 세션을 `to`(정규화한 절대 경로)로 옮긴다. 성공하면 한 번을 쓴 것으로 친다. 실패는 옮기기 전 상태 그대로다.
    fn commit(&self, to: PathBuf) -> BoxFuture<'_, Result<(), String>>;
}

/// 원본 `path.resolve(from, target)`: 절대 경로면 그대로, 아니면 `from` 아래로 풀고 `.`·`..`를 글자로 접는다.
fn js_resolve(from: &Path, target: &str) -> PathBuf {
    let joined = from.join(target);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn node_code(e: &std::io::Error) -> Option<(&'static str, &'static str)> {
    match e.raw_os_error() {
        Some(libc::EACCES) => Some(("EACCES", "permission denied")),
        Some(libc::EPERM) => Some(("EPERM", "operation not permitted")),
        _ => None,
    }
}

/// 원본 `rescopeSessionCwd`의 검사 단계. 통과하면 정규화한 대상 폴더를 돌려준다.
pub fn validate_rescope(from: &Path, target: &str) -> Result<PathBuf, String> {
    if !from.is_dir() {
        return Err(format!("Current session directory is no longer a directory: {}", from.display()));
    }
    let resolved = js_resolve(from, target);
    let canonical_from = std::fs::canonicalize(from).map_err(|_| format!("Current session directory is no longer a directory: {}", from.display()))?;
    let canonical_target = match std::fs::canonicalize(&resolved) {
        Ok(p) => p,
        Err(e) => {
            return Err(match node_code(&e) {
                Some((code, text)) => format!("Directory identity or access unavailable: {} ({code}: {text}, realpath '{}')", resolved.display(), resolved.display()),
                None => format!("Directory does not exist or is not a directory: {}", resolved.display()),
            });
        }
    };
    if !canonical_target.is_dir() {
        return Err(format!("Directory does not exist or is not a directory: {}", resolved.display()));
    }
    if canonical_target == canonical_from {
        return Err(format!("Target {} is the current session directory; nothing to move.", canonical_target.display()));
    }
    if !canonical_target.starts_with(&canonical_from) {
        return Err(format!(
            "Refusing to rescope outside the current session directory: {} is not within {}. move_session only narrows the session scope; ask the user to restart or /move for a broader relocation.",
            canonical_target.display(),
            canonical_from.display()
        ));
    }
    // 원본 `fs.access(canonicalTarget, R_OK | X_OK)`.
    let c_path = std::ffi::CString::new(canonical_target.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: `c_path`는 NUL로 끝나는 유효한 C 문자열이고 호출 동안 살아 있다.
    if unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::X_OK) } != 0 {
        let e = std::io::Error::last_os_error();
        let detail = match node_code(&e) {
            Some((code, text)) => format!("{code}: {text}, access '{}'", canonical_target.display()),
            None => e.to_string(),
        };
        return Err(format!("Directory identity or access unavailable: {} ({detail})", canonical_target.display()));
    }
    Ok(canonical_target)
}

pub struct MoveSessionTool {
    rescope: Arc<dyn SessionRescope>,
}

impl MoveSessionTool {
    pub fn shared(rescope: Arc<dyn SessionRescope>) -> Arc<dyn AgentTool> {
        crate::meta::WithMetaNotice::wrap(Arc::new(MoveSessionTool { rescope }))
    }
}

impl AgentTool for MoveSessionTool {
    fn name(&self) -> &str {
        "move_session"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": "target directory: absolute, or relative to the current session cwd"}},
            "required": ["path"],
            "additionalProperties": false,
        })
    }
    /// 원본 `concurrency = "exclusive"`: 옮기기는 다른 도구 실행과 섞이면 안 된다.
    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }
    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let path = args.get("path").and_then(Value::as_str).filter(|p| !p.trim().is_empty()).ok_or_else(|| ToolError::new("path is required and must be a directory path."))?;
            if self.rescope.consumed() {
                return Err(ToolError::new("This session has already been rescoped; only one agent-invoked move is allowed per session."));
            }
            let from = self.rescope.current_cwd();
            let to = validate_rescope(&from, path).map_err(ToolError::new)?;
            self.rescope.commit(to.clone()).await.map_err(ToolError::new)?;
            let (from, to) = (from.display().to_string(), to.display().to_string());
            Ok(ToolResult::text(format!("Session moved to {to} (from {from}).")).with_details(json!({"from": from, "to": to})))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Fake {
        cwd: Mutex<PathBuf>,
        consumed: AtomicBool,
        committed: Mutex<Vec<PathBuf>>,
        fail: bool,
    }

    impl Fake {
        fn at(cwd: &Path) -> Arc<Fake> {
            Arc::new(Fake { cwd: Mutex::new(cwd.to_path_buf()), consumed: AtomicBool::new(false), committed: Mutex::new(Vec::new()), fail: false })
        }
    }

    impl SessionRescope for Fake {
        fn current_cwd(&self) -> PathBuf {
            self.cwd.lock().unwrap().clone()
        }
        fn consumed(&self) -> bool {
            self.consumed.load(Ordering::SeqCst)
        }
        fn commit(&self, to: PathBuf) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if self.fail {
                    return Err("disk full".into());
                }
                self.committed.lock().unwrap().push(to.clone());
                *self.cwd.lock().unwrap() = to;
                self.consumed.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    fn call(tool: &Arc<dyn AgentTool>, path: Value) -> Result<ToolResult, ToolError> {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(tool.execute("c", json!({"path": path}), ToolContext::new("/")))
    }

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("sibling")).unwrap();
        std::fs::write(root.join("a/file.txt"), "x").unwrap();
        (tmp, root)
    }

    #[test]
    fn 안쪽_폴더로_옮기면_문구와_details를_낸다() {
        let (_tmp, root) = tree();
        let fake = Fake::at(&root);
        let tool = MoveSessionTool::shared(fake.clone());
        let r = call(&tool, json!("a")).unwrap();
        let (from, to) = (root.display().to_string(), root.join("a").display().to_string());
        assert_eq!(r.joined_text(), format!("Session moved to {to} (from {from})."));
        assert_eq!(r.details.unwrap(), json!({"from": from, "to": to}));
        assert_eq!(fake.committed.lock().unwrap().as_slice(), [root.join("a")]);
        // 한 세션에 한 번뿐이다.
        assert_eq!(call(&tool, json!("b")).unwrap_err().0, "This session has already been rescoped; only one agent-invoked move is allowed per session.");
    }

    #[test]
    fn 절대_경로와_점_점도_세션_폴더_기준으로_풀고_심볼릭_링크는_따라간다() {
        let (_tmp, root) = tree();
        std::os::unix::fs::symlink(root.join("a/b"), root.join("link")).unwrap();
        let tool = MoveSessionTool::shared(Fake::at(&root));
        let r = call(&tool, json!("sibling/../link")).unwrap();
        assert_eq!(r.details.unwrap()["to"], json!(root.join("a/b").display().to_string()), "심볼릭 링크는 실제 경로로 정규화합니다");
        let tool = MoveSessionTool::shared(Fake::at(&root));
        assert!(call(&tool, json!(root.join("a").display().to_string())).is_ok(), "절대 경로도 안쪽이면 됩니다");
    }

    #[test]
    fn 거절_문구는_원본과_같고_거절은_한_번을_쓰지_않는다() {
        let (_tmp, root) = tree();
        let fake = Fake::at(&root.join("a"));
        let tool = MoveSessionTool::shared(fake.clone());
        assert_eq!(call(&tool, json!("  ")).unwrap_err().0, "path is required and must be a directory path.");
        assert_eq!(call(&tool, json!(7)).unwrap_err().0, "path is required and must be a directory path.");
        let missing = root.join("a/none");
        assert_eq!(call(&tool, json!("none")).unwrap_err().0, format!("Directory does not exist or is not a directory: {}", missing.display()));
        let file = root.join("a/file.txt");
        assert_eq!(call(&tool, json!("file.txt")).unwrap_err().0, format!("Directory does not exist or is not a directory: {}", file.display()));
        assert_eq!(call(&tool, json!(".")).unwrap_err().0, format!("Target {} is the current session directory; nothing to move.", root.join("a").display()));
        let outside = "Refusing to rescope outside the current session directory: ";
        let tail = "move_session only narrows the session scope; ask the user to restart or /move for a broader relocation.";
        assert_eq!(call(&tool, json!("..")).unwrap_err().0, format!("{outside}{} is not within {}. {tail}", root.display(), root.join("a").display()));
        assert_eq!(call(&tool, json!("../sibling")).unwrap_err().0, format!("{outside}{} is not within {}. {tail}", root.join("sibling").display(), root.join("a").display()));
        assert!(fake.committed.lock().unwrap().is_empty());
        assert!(!fake.consumed(), "거절된 호출은 옮기기 한 번을 쓰지 않습니다");
        assert!(call(&tool, json!("b")).is_ok());
    }

    #[test]
    fn 세션이_옮기기를_못하면_그_오류를_그대로_낸다() {
        let (_tmp, root) = tree();
        let fake = Arc::new(Fake { cwd: Mutex::new(root.clone()), consumed: AtomicBool::new(false), committed: Mutex::new(Vec::new()), fail: true });
        let tool = MoveSessionTool::shared(fake.clone());
        assert_eq!(call(&tool, json!("a")).unwrap_err().0, "disk full");
        assert!(!fake.consumed());
    }

    #[test]
    fn 도구_정의는_원본_요청의_정의와_같다() {
        let (_tmp, root) = tree();
        let tool = MoveSessionTool::shared(Fake::at(&root));
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../parity/out/host/ref-orig-request.json");
        let reference: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap();
        let def = reference["tools"].as_array().unwrap().iter().find(|d| d["function"]["name"] == "move_session").expect("원본 요청에 move_session이 없습니다");
        assert_eq!(def["function"]["description"], json!(tool.description()));
        assert_eq!(def["function"]["parameters"].to_string(), tool.parameters().to_string());
        assert_eq!(tool.concurrency(), Concurrency::Exclusive);
    }
}
