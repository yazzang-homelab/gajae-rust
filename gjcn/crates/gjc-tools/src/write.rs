//! write 도구: 부모 디렉터리 생성, 덮어쓰기, 임시 파일 후 rename 방식의 원자적 게시.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};

use crate::path::format_path_relative_to_cwd;
use crate::{join_err, req_str};

const DESCRIPTION: &str = include_str!("../prompts/write.md");

/// `write` 도구.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteTool;

fn io_err(dest: &Path, e: &std::io::Error) -> ToolError {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        let code = match e.raw_os_error() {
            Some(1) => "EPERM",
            Some(30) => "EROFS",
            _ => "EACCES",
        };
        return ToolError::new(format!("Permission denied writing '{}' ({code}). Check that the file and its directory are writable.", dest.display()));
    }
    ToolError::new(format!("Cannot write '{}': {e}", dest.display()))
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    format!("{}.{n}.{nanos}", std::process::id())
}

/// 같은 디렉터리의 임시 파일(`.{이름}.{pid}.….tmp`, 배타 생성)에 쓴 뒤 `rename`으로 게시한다.
/// 부분 기록이 대상에 보이지 않는다. 심볼릭 링크는 따라가서 가리키는 파일을 교체하고,
/// 기존 파일의 권한은 유지한다.
pub(crate) fn atomic_write(dest: &Path, data: &[u8]) -> Result<(), ToolError> {
    let target: PathBuf = match std::fs::symlink_metadata(dest) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf()),
        _ => dest.to_path_buf(),
    };
    if target.is_dir() {
        return Err(ToolError::new(format!("Cannot write '{}': path is a directory.", dest.display())));
    }
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| io_err(dest, &e))?;
    let perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let base = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for _ in 0..8 {
        let tmp = parent.join(format!(".{base}.{}.tmp", unique_suffix()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut f) => {
                let written = f.write_all(data).and_then(|()| f.flush());
                drop(f);
                if let Err(e) = written {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_err(dest, &e));
                }
                if let Some(p) = perms {
                    let _ = std::fs::set_permissions(&tmp, p);
                }
                if let Err(e) = std::fs::rename(&tmp, &target) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_err(dest, &e));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err(dest, &e)),
        }
    }
    Err(ToolError::new(format!("Cannot write '{}': could not allocate a temporary file.", dest.display())))
}

impl AgentTool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"_i": {"type": "string"}, "path": {"type": "string", "description": "file path"}, "content": {"type": "string", "description": "file content"}}, "required": ["path", "content"], "additionalProperties": false})
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    /// 원본 `WriteTool.matcherDigest`: 인자의 JSON 이스케이프가 아니라 실제 파일 내용을 구조 검색에 보인다.
    fn matcher_digest(&self, args: &Value, _cwd: &Path) -> Option<String> {
        args.get("content").and_then(Value::as_str).map(str::to_string)
    }

    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let path = req_str(&args, "path")?.to_string();
            let content = req_str(&args, "content")?.to_string();
            let cwd = ctx.cwd.clone();
            let cwd_for_target = cwd.clone();
            let scope = ctx.scope.clone();
            let call_id = tool_call_id.to_string();
            let content_for_write = content.clone();
            let (dest, delegated) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, bool), ToolError> {
                // 원본 `tools/write.ts` 774: 계획 모드 가드, 그다음 `local://`·계획 파일 돌리기.
                let dest = crate::local::target_for_write(&cwd_for_target, scope.as_deref(), &path)?;
                // 클라이언트가 쓰기를 위임받았으면 디스크에 쓰지 않는다(원본 `write.ts` 784). 전송 경로가 없을 때만 디스크로 물러선다.
                let delegated = match crate::bridge::with_call(&call_id, || crate::bridge::write_through(&dest.to_string_lossy(), &content_for_write)) {
                    Some(Ok(())) => true,
                    Some(Err(error)) if !error.unavailable => return Err(ToolError::new(error.message)),
                    _ => false,
                };
                Ok((dest, delegated))
            })
            .await
            .map_err(join_err)??;
            // 원본 `tools/write.ts` 800-830: LSP 쓰기 통과가 켜져 있으면 서버와 동기화하고 진단을 받는다.
            let diagnostics = if delegated { None } else { crate::lsp::writethrough::write_file(ctx.scope.as_deref(), &dest, &content, &cwd, &ctx.cancel).await? };
            // 원본 `content.length`는 JS 문자열 길이(UTF-16 코드 유닛)다.
            let len = content.encode_utf16().count();
            // 원본 `tools/write.ts:810-820`: 표시 경로는 cwd 기준이고, 진단이 없으면 `details`는 빈 객체다.
            let display = format_path_relative_to_cwd(&cwd, &dest.to_string_lossy(), false);
            let text = format!("Successfully wrote {len} bytes to {display}");
            let Some(d) = diagnostics else { return Ok(ToolResult::text(text).with_details(json!({}))) };
            // 원본 `outputMeta().diagnostics()`는 메시지가 없으면 아무것도 하지 않아 `meta`가 없다.
            let mut details = json!({"diagnostics": d.to_value()});
            if !d.messages.is_empty() {
                details["meta"] = json!({"diagnostics": {"summary": d.summary, "messages": d.messages}});
            }
            Ok(ToolResult::text(text).with_details(details))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(dir: &Path, args: Value) -> Result<ToolResult, ToolError> {
        WriteTool.execute("t", args, ToolContext::new(dir)).await
    }

    #[tokio::test]
    async fn creates_parent_dirs_and_reports_utf16_length() {
        let d = tempfile::tempdir().unwrap();
        let r = run(d.path(), json!({"path": "a/b/c.txt", "content": "가a😀"})).await.unwrap();
        assert_eq!(r.joined_text(), "Successfully wrote 4 bytes to a/b/c.txt");
        assert_eq!(std::fs::read_to_string(d.path().join("a/b/c.txt")).unwrap(), "가a😀");
        assert_eq!(r.details, Some(json!({})), "원본은 진단이 없으면 빈 details를 남긴다");
        // cwd 안의 절대 경로와 `./`·`..`가 섞인 경로도 cwd 기준으로 보여 준다.
        let abs = d.path().join("a/./b/../x.txt");
        let r = run(d.path(), json!({"path": abs.to_string_lossy(), "content": "z"})).await.unwrap();
        assert_eq!(r.joined_text(), "Successfully wrote 1 bytes to a/x.txt");
    }

    #[tokio::test]
    async fn overwrites_existing_file_and_leaves_no_temp_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), "old content that is longer").unwrap();
        run(d.path(), json!({"path": "f", "content": "new"})).await.unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("f")).unwrap(), "new");
        let names: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "임시 파일이 남으면 안 된다: {names:?}");
    }

    #[tokio::test]
    async fn refuses_directory_target() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let e = run(d.path(), json!({"path": "sub", "content": "x"})).await.unwrap_err();
        assert!(e.0.contains("path is a directory"), "{e}");
    }

    #[tokio::test]
    async fn keeps_permissions_of_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("run.sh");
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        run(d.path(), json!({"path": "run.sh", "content": "#!/bin/sh\necho 1\n"})).await.unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o755);
    }
}
