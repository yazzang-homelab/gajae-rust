//! `apply_patch`·`patch` 모드 실행. 원본 `edit/modes/patch.ts`의 `executePatchSingle`·`applyPatch`와
//! `edit/index.ts`의 집계(`executeApplyPatchPerFile`·`executeSinglePathEntries`)를 옮겼다.
//! 헝크 파싱·위치 찾기는 `crate::patch`(원본이 네이티브로 돌리는 부분)가 맡는다.
//!
//! 원본과 다른 점: LSP 쓰기 통과(진단·포맷)와 자동 생성 파일 가드, 파일 시스템 캐시 무효화, 프로세스 간 파일 잠금,
//! 노트북 편집은 없다. 도구는 `Exclusive`라 한 번에 하나만 돈다.

use std::path::{Component, Path, PathBuf};

use gjc_core::{SessionScope, ToolError, ToolResult, UserContentBlock};
use serde_json::{Map, Value, json};

use crate::local::{enforce_plan_write_op, resolve_plan_path};
use crate::patch::apply::apply_patch_text;
use crate::patch::diff_parse::normalize_create_content;
use crate::patch::envelope::{ApplyPatchEntry, Operation, parse_apply_patch};
use crate::patch::jsdiff::generate_unified_diff_string;
use crate::patch::text::{detect_line_ending, normalize_to_lf, restore_line_endings, strip_bom};
use crate::write::atomic_write;

/// 원본 `MAX_EDIT_FILE_BYTES`.
const MAX_EDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// 한 파일 처리 결과: 모델에 가는 글과 `details`(원본 키 순서: diff, path, firstChangedLine, op, move, oldText, newText).
pub(crate) struct Single {
    pub text: String,
    pub details: Map<String, Value>,
}

impl Single {
    fn diff(&self) -> &str {
        self.details.get("diff").and_then(Value::as_str).unwrap_or("")
    }

    fn first_changed_line(&self) -> Option<i64> {
        self.details.get("firstChangedLine").and_then(Value::as_i64)
    }
}

/// 헝크 하나(원본 `PatchEditEntry & {path}`).
pub(crate) struct PatchEntry {
    pub path: String,
    pub op: Option<String>,
    pub rename: Option<String>,
    pub diff: Option<String>,
}

/// 편집 실행에 필요한 세션 상태.
pub(crate) struct PatchEnv<'a> {
    pub cwd: &'a Path,
    pub scope: Option<&'a SessionScope>,
    pub fuzzy: bool,
    pub threshold: f64,
}

fn apply_err(m: impl Into<String>) -> ToolError {
    ToolError::new(m)
}

fn within(target: &Path, root: &Path) -> bool {
    target.starts_with(root)
}

/// 원본 `boundaryForPatchDelete`: 관리되는 세션 폴더(`<임시>/gjc-local/<세션>`) 밑이면 그 폴더, 아니면 cwd.
fn boundary_for(cwd: &Path, absolute: &Path) -> PathBuf {
    let resolved = crate::path::lexical_normalize(absolute);
    let managed = std::env::temp_dir().join("gjc-local");
    if let Ok(rest) = resolved.strip_prefix(&managed)
        && let Some(Component::Normal(seg)) = rest.components().next()
    {
        return managed.join(seg);
    }
    crate::path::lexical_normalize(cwd)
}

/// 원본 `realpathThroughExistingAncestor`: 있는 가장 가까운 조상의 실경로에 없는 꼬리를 붙인다.
fn realpath_through_existing_ancestor(target: &Path) -> PathBuf {
    let resolved = crate::path::lexical_normalize(target);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = resolved.clone();
    loop {
        match std::fs::canonicalize(&cursor) {
            Ok(real) => {
                let mut out = real;
                out.extend(missing.iter().rev());
                return out;
            }
            Err(_) => {
                let Some(parent) = cursor.parent().map(Path::to_path_buf) else { return resolved };
                let Some(name) = cursor.file_name().map(std::ffi::OsStr::to_os_string) else { return resolved };
                missing.push(name);
                cursor = parent;
            }
        }
    }
}

/// 원본 `resolvePatchMkdirPath`: 부모 디렉터리가 뿌리 밖으로 빠지는 심볼릭 링크를 지나지 않는지 본다.
fn resolve_mkdir_path(cwd: &Path, absolute: &Path, parent: &Path, display: &str) -> Result<PathBuf, ToolError> {
    let boundary = boundary_for(cwd, absolute);
    let lexical_parent = crate::path::lexical_normalize(parent);
    if !within(&lexical_parent, &boundary) {
        return Ok(parent.to_path_buf());
    }
    let real_root = realpath_through_existing_ancestor(&boundary);
    let real_parent = realpath_through_existing_ancestor(&lexical_parent);
    if !within(&real_parent, &real_root) {
        return Err(apply_err(format!("Parent directory resolves outside its root: {display}")));
    }
    Ok(real_parent)
}

fn reject_mkdir_escape(cwd: &Path, absolute: &Path, display: &str) -> Result<(), ToolError> {
    match absolute.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => resolve_mkdir_path(cwd, absolute, parent, display).map(drop),
        None => Ok(()),
    }
}

/// 원본 `resolvePatchDeletePath`: 부모만 실경로로 풀고 마지막 이름은 그대로 둔다(링크 자체를 지운다).
fn resolve_delete_path(root: &Path, absolute: &Path, display: &str) -> Result<PathBuf, ToolError> {
    let not_found = || apply_err(format!("File not found: {display}"));
    let real_root = std::fs::canonicalize(root).map_err(|_| not_found())?;
    let parent = absolute.parent().unwrap_or(Path::new("."));
    let real_parent = std::fs::canonicalize(parent).map_err(|_| not_found())?;
    if !within(&real_parent, &real_root) {
        return Err(apply_err(format!("Delete target resolves outside its root: {display}")));
    }
    Ok(real_parent.join(absolute.file_name().unwrap_or_default()))
}

/// 원본 `readExistingPatchFile`+`readEditFileText`: 읽어 JS 문자열처럼 UTF-8(깨진 바이트는 U+FFFD)로 푼다. BOM은 글 앞에 남는다.
fn read_existing(abs: &Path, display: &str) -> Result<String, ToolError> {
    let meta = match std::fs::metadata(abs) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(apply_err(format!("File not found: {display}"))),
        Err(e) => return Err(apply_err(io_message(&e, "stat", abs))),
    };
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return Err(apply_err(format!(
            "File too large to edit safely: {display} is {} bytes (limit {MAX_EDIT_FILE_BYTES}). Editing loads and diffs the whole file on the main thread; make a more targeted change, split the file, or use a specialized tool.",
            meta.len()
        )));
    }
    match std::fs::read(abs) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(apply_err(format!("File not found: {display}"))),
        Err(e) => Err(apply_err(io_message(&e, "read", abs))),
    }
}

/// Bun/Node 형식의 시스템 오류 문구(`EISDIR: illegal operation on a directory, read`).
fn io_message(e: &std::io::Error, syscall: &str, path: &Path) -> String {
    let (code, text) = match e.raw_os_error() {
        Some(21) => ("EISDIR", "illegal operation on a directory"),
        Some(13) => ("EACCES", "permission denied"),
        Some(1) => ("EPERM", "operation not permitted"),
        Some(20) => ("ENOTDIR", "not a directory"),
        _ => return e.to_string(),
    };
    format!("{code}: {text}, {syscall} '{}'", path.display())
}

fn write_text(abs: &Path, content: &str) -> Result<(), ToolError> {
    atomic_write(abs, content.as_bytes())
}

fn io_apply_err(e: &std::io::Error, syscall: &str, path: &Path) -> ToolError {
    apply_err(io_message(e, syscall, path))
}

/// 원본 `applyNormalizedPatch`의 결과.
struct Change {
    kind: Operation,
    new_path: Option<PathBuf>,
    old_content: Option<String>,
    new_content: Option<String>,
}

fn apply_normalized(cwd: &Path, input_path: &Path, op: Operation, rename: Option<&Path>, diff: Option<&str>, env: &PatchEnv<'_>) -> Result<Change, ToolError> {
    if let Some(dest) = rename
        && dest == input_path
    {
        return Err(apply_err("rename path is the same as source path"));
    }
    let display = input_path.to_string_lossy().into_owned();
    match op {
        Operation::Create => {
            let diff = diff.filter(|d| !d.is_empty()).ok_or_else(|| apply_err("Create operation requires diff (file content)"))?;
            let normalized = normalize_create_content(diff);
            let content = if normalized.ends_with('\n') { normalized } else { format!("{normalized}\n") };
            if let Some(parent) = input_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let mkdir = resolve_mkdir_path(cwd, input_path, parent, &display)?;
                std::fs::create_dir_all(&mkdir).map_err(|e| io_apply_err(&e, "mkdir", &mkdir))?;
            }
            write_text(input_path, &content)?;
            Ok(Change { kind: Operation::Create, new_path: None, old_content: None, new_content: Some(content) })
        }
        Operation::Delete => {
            let boundary = boundary_for(cwd, input_path);
            let delete_path = resolve_delete_path(&boundary, input_path, &display)?;
            let old = read_existing(&delete_path, &display)?;
            std::fs::remove_file(&delete_path).map_err(|e| io_apply_err(&e, "unlink", &delete_path))?;
            Ok(Change { kind: Operation::Delete, new_path: None, old_content: Some(old), new_content: None })
        }
        Operation::Update => {
            let diff = diff.filter(|d| !d.is_empty()).ok_or_else(|| apply_err("Update operation requires diff (hunks)"))?;
            let original = read_existing(input_path, &display)?;
            let (bom, stripped) = strip_bom(&original);
            let line_ending = detect_line_ending(stripped);
            let normalized = normalize_to_lf(stripped);
            let (new_content, _warnings) = apply_patch_text(&normalized, &display, diff, env.threshold, env.fuzzy).map_err(|e| apply_err(e.to_string()))?;
            let final_content = format!("{bom}{}", restore_line_endings(&new_content, line_ending));
            // 쓰기 직전 비교-후-교환: 읽은 뒤 다른 쪽이 파일을 바꿨으면 거부한다.
            if read_existing(input_path, &display)? != original {
                return Err(apply_err(format!("concurrent edit conflict: file changed since read: {display}")));
            }
            let dest = rename.unwrap_or(input_path);
            let is_move = rename.is_some_and(|d| d != input_path);
            let move_parent = if is_move {
                match dest.parent().filter(|p| !p.as_os_str().is_empty()) {
                    Some(parent) => Some(resolve_mkdir_path(cwd, dest, parent, &dest.to_string_lossy())?),
                    None => None,
                }
            } else {
                None
            };
            if is_move {
                if let Some(parent) = move_parent {
                    std::fs::create_dir_all(&parent).map_err(|e| io_apply_err(&e, "mkdir", &parent))?;
                }
                write_text(dest, &final_content)?;
                std::fs::remove_file(input_path).map_err(|e| io_apply_err(&e, "unlink", input_path))?;
            } else {
                write_text(input_path, &final_content)?;
            }
            Ok(Change {
                kind: Operation::Update,
                new_path: is_move.then(|| dest.to_path_buf()),
                old_content: Some(original),
                new_content: Some(final_content),
            })
        }
    }
}

/// 원본 `preflightPatchMkdir`: 쓰기 전에 만들 디렉터리가 뿌리를 벗어나는지만 본다.
fn preflight(cwd: &Path, abs: &Path, op: Operation, rename: Option<&Path>, display: &str) -> Result<(), ToolError> {
    if op == Operation::Create {
        reject_mkdir_escape(cwd, abs, display)?;
    }
    if let Some(dest) = rename
        && dest != abs
    {
        reject_mkdir_escape(cwd, abs, display)?;
        reject_mkdir_escape(cwd, dest, &dest.to_string_lossy())?;
    }
    Ok(())
}

/// 원본 `executePatchSingle`.
pub(crate) fn execute_single(env: &PatchEnv<'_>, entry: &PatchEntry) -> Result<Single, ToolError> {
    let op = match entry.op.as_deref() {
        Some("create") => Operation::Create,
        Some("delete") => Operation::Delete,
        _ => Operation::Update,
    };
    let path = entry.path.as_str();
    let op_name = match op {
        Operation::Create => "create",
        Operation::Delete => "delete",
        Operation::Update => "update",
    };
    let rename = entry.rename.as_deref().filter(|r| !r.is_empty());
    enforce_plan_write_op(env.cwd, env.scope, path, op_name, rename.is_some())?;
    let resolved = resolve_plan_path(env.cwd, env.scope, path)?;
    let resolved_rename = match rename {
        Some(r) => Some(resolve_plan_path(env.cwd, env.scope, r)?),
        None => None,
    };
    let pre_edit: Option<Vec<u8>> = if op == Operation::Update { std::fs::read(&resolved).ok() } else { None };

    preflight(env.cwd, &resolved, op, resolved_rename.as_deref(), &resolved.to_string_lossy())?;
    let change = apply_normalized(env.cwd, &resolved, op, resolved_rename.as_deref(), entry.diff.as_deref(), env)?;

    // 쓴 뒤 검증: 제자리 갱신에서 내용이 실제로 바뀌었는지 다시 읽어 본다.
    if change.kind == Operation::Update
        && change.new_path.is_none()
        && let (Some(pre), Some(old), Some(new)) = (&pre_edit, &change.old_content, &change.new_content)
        && old != new
        && std::fs::read(&resolved).ok().as_ref() == Some(pre)
    {
        return Err(apply_err(format!("edit appeared successful but file content did not change on disk: {}", resolved.display())));
    }

    let effective_rename = change.new_path.as_ref().and(rename);
    let mut diff = String::new();
    let mut first_changed: Option<u32> = None;
    if change.kind == Operation::Update
        && let (Some(old), Some(new)) = (change.old_content.as_deref().filter(|s| !s.is_empty()), change.new_content.as_deref().filter(|s| !s.is_empty()))
    {
        let old_n = normalize_to_lf(strip_bom(old).1).into_owned();
        let new_n = normalize_to_lf(strip_bom(new).1).into_owned();
        let (d, f) = generate_unified_diff_string(&old_n, &new_n, 3);
        diff = d;
        first_changed = f;
    }
    let text = match change.kind {
        Operation::Create => format!("Created {path}"),
        Operation::Delete => format!("Deleted {path}"),
        Operation::Update => match effective_rename {
            Some(r) => format!("Updated and moved {path} to {r}"),
            None => format!("Updated {path}"),
        },
    };
    let mut details = Map::new();
    details.insert("diff".into(), json!(diff));
    details.insert("path".into(), json!(change.new_path.as_ref().unwrap_or(&resolved).to_string_lossy()));
    if let Some(f) = first_changed {
        details.insert("firstChangedLine".into(), json!(f));
    }
    details.insert("op".into(), json!(op_name));
    if let Some(r) = effective_rename {
        details.insert("move".into(), json!(r));
    }
    if change.kind != Operation::Create
        && let Some(old) = &change.old_content
    {
        details.insert("oldText".into(), json!(old));
    }
    if change.kind != Operation::Delete
        && let Some(new) = &change.new_content
    {
        details.insert("newText".into(), json!(new));
    }
    Ok(Single { text, details })
}

fn text_result(text: String, details: Value, is_error: bool) -> ToolResult {
    ToolResult { content: vec![UserContentBlock::text(text)], details: Some(details), is_error, body_truncation_footer: None }
}

/// 원본 `executeApplyPatchPerFile`. 파일 하나면 그대로, 여럿이면 순서대로 돌려 결과를 모은다(원자적이지 않다).
fn aggregate_per_file(env: &PatchEnv<'_>, entries: &[PatchEntry]) -> Result<ToolResult, ToolError> {
    if entries.len() == 1 {
        let single = execute_single(env, &entries[0])?;
        return Ok(text_result(single.text, Value::Object(single.details), false));
    }
    let mut per_file: Vec<Value> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut diffs: Vec<String> = Vec::new();
    let mut first_changed: Option<i64> = None;
    for entry in entries {
        match execute_single(env, entry) {
            Ok(single) => {
                let d = &single.details;
                let mut item = Map::new();
                item.insert("path".into(), d.get("path").cloned().unwrap_or_else(|| json!(entry.path)));
                item.insert("diff".into(), json!(single.diff()));
                for key in ["firstChangedLine", "op", "move", "oldText", "newText"] {
                    if let Some(v) = d.get(key) {
                        item.insert(key.into(), v.clone());
                    }
                }
                if !single.diff().is_empty() {
                    diffs.push(single.diff().to_string());
                }
                if first_changed.is_none() {
                    first_changed = single.first_changed_line().filter(|n| *n != 0);
                }
                if !single.text.is_empty() {
                    texts.push(single.text.clone());
                }
                per_file.push(Value::Object(item));
            }
            Err(e) => {
                per_file.push(json!({"path": entry.path, "diff": "", "isError": true, "errorText": e.0}));
                texts.push(format!("Error editing {}: {}", entry.path, e.0));
            }
        }
    }
    let mut details = Map::new();
    details.insert("diff".into(), json!(diffs.join("\n")));
    if let Some(f) = first_changed {
        details.insert("firstChangedLine".into(), json!(f));
    }
    details.insert("perFileResults".into(), Value::Array(per_file));
    Ok(text_result(texts.join("\n"), Value::Object(details), false))
}

/// `apply_patch` 모드(`{input}`): 봉투를 풀어 파일마다 실행한다. 봉투 오류는 도구 오류다.
pub(crate) fn execute_apply_patch(env: &PatchEnv<'_>, input: &str) -> Result<ToolResult, ToolError> {
    let hunks: Vec<ApplyPatchEntry> = parse_apply_patch(input).map_err(|e| ToolError::new(e.to_string()))?;
    if hunks.is_empty() {
        return Err(ToolError::new("No files were modified."));
    }
    let entries: Vec<PatchEntry> = hunks
        .into_iter()
        .map(|h| PatchEntry {
            path: h.path,
            op: Some(match h.op {
                Operation::Create => "create".into(),
                Operation::Delete => "delete".into(),
                Operation::Update => "update".into(),
            }),
            rename: h.rename,
            diff: h.diff,
        })
        .collect();
    aggregate_per_file(env, &entries)
}

/// `patch` 모드(`{path, edits}`): 한 경로에 항목을 순서대로 적용한다. 원본 `executeSinglePathEntries`.
pub(crate) fn execute_patch_entries(env: &PatchEnv<'_>, path: &str, edits: &[PatchEntry]) -> Result<ToolResult, ToolError> {
    if edits.len() == 1 {
        let single = execute_single(env, &edits[0])?;
        return Ok(text_result(single.text, Value::Object(single.details), false));
    }
    let mut texts: Vec<String> = Vec::new();
    let mut diffs: Vec<String> = Vec::new();
    let mut first_changed: Option<i64> = None;
    let mut error_count = 0usize;
    let mut metadata_path: Option<Value> = None;
    let mut first_old: Option<Option<Value>> = None;
    let mut last_new: Option<Option<Value>> = None;
    for entry in edits {
        match execute_single(env, entry) {
            Ok(single) => {
                if !single.diff().is_empty() {
                    diffs.push(single.diff().to_string());
                }
                if first_changed.is_none() {
                    first_changed = single.first_changed_line();
                }
                if metadata_path.is_none() {
                    metadata_path = single.details.get("path").cloned();
                }
                if first_old.is_none() && single.details.contains_key("oldText") {
                    first_old = Some(single.details.get("oldText").cloned());
                }
                if single.details.contains_key("newText") {
                    last_new = Some(single.details.get("newText").cloned());
                }
                if !single.text.is_empty() {
                    texts.push(single.text);
                }
            }
            Err(e) => {
                texts.push(format!("Error editing {path}: {}", e.0));
                error_count += 1;
            }
        }
    }
    let mut details = Map::new();
    details.insert("diff".into(), json!(diffs.join("\n")));
    if let Some(f) = first_changed {
        details.insert("firstChangedLine".into(), json!(f));
    }
    details.insert("path".into(), metadata_path.unwrap_or_else(|| json!(path)));
    if let Some(Some(v)) = first_old {
        details.insert("oldText".into(), v);
    }
    if let Some(Some(v)) = last_new {
        details.insert("newText".into(), v);
    }
    Ok(text_result(texts.join("\n"), Value::Object(details), error_count > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &Path) -> PatchEnv<'_> {
        PatchEnv { cwd: dir, scope: None, fuzzy: true, threshold: 0.95 }
    }

    fn put(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn get(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).unwrap()
    }

    fn envelope(body: &[&str]) -> String {
        format!("*** Begin Patch\n{}\n*** End Patch", body.join("\n"))
    }

    #[test]
    fn apply_patch_갱신은_글과_diff를_원본_꼴로_낸다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "one\ntwo\nthree\n");
        let r = execute_apply_patch(&env(d.path()), &envelope(&["*** Update File: a.txt", "@@", "-two", "+TWO"])).unwrap();
        assert_eq!(r.joined_text(), "Updated a.txt");
        assert!(!r.is_error);
        assert_eq!(get(d.path(), "a.txt"), "one\nTWO\nthree\n");
        let details = r.details.unwrap();
        assert_eq!(details["diff"], "@@ -1,3 +1,3 @@\n 1|one\n-2|two\n+2|TWO\n 3|three");
        assert_eq!(details["op"], "update");
        assert_eq!(details["firstChangedLine"], 2);
        assert_eq!(details["path"], d.path().join("a.txt").to_string_lossy().as_ref());
        assert_eq!(details["newText"], "one\nTWO\nthree\n");
    }

    #[test]
    fn apply_patch_추가_삭제_이름바꾸기와_다중_파일_집계() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "gone.txt", "bye\n");
        put(d.path(), "m.txt", "mv\nkeep\n");
        let patch = envelope(&["*** Add File: sub/new.txt", "+hello", "*** Delete File: gone.txt", "*** Update File: m.txt", "*** Move to: moved/m.txt", "@@", "-mv", "+MV"]);
        let r = execute_apply_patch(&env(d.path()), &patch).unwrap();
        assert_eq!(r.joined_text(), "Created sub/new.txt\nDeleted gone.txt\nUpdated and moved m.txt to moved/m.txt");
        assert!(!r.is_error);
        assert_eq!(get(d.path(), "sub/new.txt"), "hello\n");
        assert!(!d.path().join("gone.txt").exists() && !d.path().join("m.txt").exists());
        assert_eq!(get(d.path(), "moved/m.txt"), "MV\nkeep\n");
        let details = r.details.unwrap();
        let per = details["perFileResults"].as_array().unwrap();
        assert_eq!(per.len(), 3);
        assert_eq!(per[2]["move"], "moved/m.txt");
        assert_eq!(per[2]["path"], d.path().join("moved/m.txt").to_string_lossy().as_ref(), "이름을 바꾸면 도착 경로를 가리킨다");
    }

    #[test]
    fn apply_patch_다중_파일은_원자적이지_않고_실패는_오류_줄로_모은다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "x\n");
        let patch = envelope(&["*** Update File: a.txt", "@@", "-x", "+y", "*** Update File: none.txt", "@@", "-a", "+b"]);
        let r = execute_apply_patch(&env(d.path()), &patch).unwrap();
        assert!(!r.is_error, "집계 결과 자체는 오류가 아니다");
        let none = d.path().join("none.txt");
        assert_eq!(r.joined_text(), format!("Updated a.txt\nError editing none.txt: File not found: {}", none.display()));
        assert_eq!(get(d.path(), "a.txt"), "y\n", "앞 파일은 그대로 적용된다");
        assert_eq!(r.details.unwrap()["perFileResults"][1]["isError"], true);
    }

    #[test]
    fn apply_patch_단일_파일_실패는_도구_오류이고_빈_봉투도_오류다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "x\n");
        let e = execute_apply_patch(&env(d.path()), &envelope(&["*** Update File: a.txt", "@@", "-nope", "+z"])).err().unwrap();
        assert!(e.0.starts_with(&format!("Could not find a close enough match in {}", d.path().join("a.txt").display())), "{}", e.0);
        let e = execute_apply_patch(&env(d.path()), &envelope(&["*** Update File: missing.txt", "@@", "-a", "+b"])).err().unwrap();
        assert_eq!(e.0, format!("File not found: {}", d.path().join("missing.txt").display()));
        let e = execute_apply_patch(&env(d.path()), "*** Begin Patch\n*** End Patch").err().unwrap();
        assert_eq!(e.0, "No files were modified.");
        assert!(execute_apply_patch(&env(d.path()), "그냥 글").is_err());
    }

    #[test]
    fn 갱신은_bom과_crlf를_보존한다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "w.txt", "\u{feff}a\r\nb\r\n");
        execute_apply_patch(&env(d.path()), &envelope(&["*** Update File: w.txt", "@@", "-a", "+A"])).unwrap();
        assert_eq!(std::fs::read(d.path().join("w.txt")).unwrap(), "\u{feff}A\r\nb\r\n".as_bytes());
    }

    #[test]
    fn 이름_바꾸기_도착지가_같으면_거부한다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "x\n");
        let e = execute_apply_patch(&env(d.path()), &envelope(&["*** Update File: a.txt", "*** Move to: a.txt", "@@", "-x", "+y"])).err().unwrap();
        assert_eq!(e.0, "rename path is the same as source path");
        assert_eq!(get(d.path(), "a.txt"), "x\n");
    }

    #[test]
    fn 뿌리_밖으로_빠지는_심볼릭_링크_디렉터리에는_만들지_않는다() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();
        let e = execute_apply_patch(&env(d.path()), &envelope(&["*** Add File: link/x.txt", "+hi"])).err().unwrap();
        assert!(e.0.starts_with("Parent directory resolves outside its root:"), "{}", e.0);
        assert!(!outside.path().join("x.txt").exists());
        // 지우기도 같은 경계를 따른다.
        put(outside.path(), "victim.txt", "keep\n");
        let e = execute_apply_patch(&env(d.path()), &envelope(&["*** Delete File: link/victim.txt"])).err().unwrap();
        assert!(e.0.starts_with("Delete target resolves outside its root:"), "{}", e.0);
        assert!(outside.path().join("victim.txt").exists());
    }

    #[test]
    fn patch_모드는_한_경로의_항목을_차례로_적용하고_실패가_있으면_오류로_표시한다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "l1\nl2\nl3\n");
        let entry = |diff: &str| PatchEntry { path: "a.txt".into(), op: Some("update".into()), rename: None, diff: Some(diff.into()) };
        let r = execute_patch_entries(&env(d.path()), "a.txt", &[entry("@@\n-l1\n+L1\n"), entry("@@\n-l3\n+L3\n")]).unwrap();
        assert_eq!(r.joined_text(), "Updated a.txt\nUpdated a.txt");
        assert!(!r.is_error);
        assert_eq!(get(d.path(), "a.txt"), "L1\nl2\nL3\n");
        let details = r.details.unwrap();
        assert_eq!(details["oldText"], "l1\nl2\nl3\n");
        assert_eq!(details["newText"], "L1\nl2\nL3\n");
        let r = execute_patch_entries(&env(d.path()), "a.txt", &[entry("@@\n-L1\n+x\n"), entry("@@\n-zzz\n+y\n")]).unwrap();
        assert!(r.is_error);
        assert!(r.joined_text().starts_with("Updated a.txt\nError editing a.txt: Could not find a close enough match"), "{}", r.joined_text());
    }

    #[test]
    fn 계획_모드는_삭제와_이름_바꾸기와_계획_밖_쓰기를_막는다() {
        let d = tempfile::tempdir().unwrap();
        put(d.path(), "a.txt", "x\n");
        let scope = SessionScope::new("s");
        scope.set_plan_file(Some("local://PLAN.md".into()));
        let env = PatchEnv { cwd: d.path(), scope: Some(&scope), fuzzy: true, threshold: 0.95 };
        let e = execute_apply_patch(&env, &envelope(&["*** Delete File: a.txt"])).err().unwrap();
        assert_eq!(e.0, "Plan mode: deleting files is not allowed.");
        let e = execute_apply_patch(&env, &envelope(&["*** Update File: a.txt", "*** Move to: b.txt", "@@", "-x", "+y"])).err().unwrap();
        assert_eq!(e.0, "Plan mode: renaming files is not allowed.");
        let e = execute_apply_patch(&env, &envelope(&["*** Add File: other.txt", "+z"])).err().unwrap();
        assert!(e.0.starts_with("Plan mode: only the plan file may be modified"), "{}", e.0);
        assert_eq!(get(d.path(), "a.txt"), "x\n");
    }
}
