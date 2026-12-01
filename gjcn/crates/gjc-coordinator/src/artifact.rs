//! 산출물 읽기. 원본 `policy.ts` 228-260(`assertCoordinatorArtifactPath`)·358-385(`safeOpenCoordinatorArtifact`),
//! `server.ts` 3376-3438(`decodeUtf8WithinByteCap`·`readCoordinatorArtifact`).

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::errors::Failure;
use crate::policy::Config;
use crate::util::{is_inside, js_trim, path_join, path_resolve};

/// 원본 `realpathIfExists`: 없는 뒤쪽 구성 요소는 떼어 두고 있는 가장 가까운 조상을 `realpath`한 뒤 다시 붙인다. `ENOENT` 말고는 던진다.
pub fn realpath_if_exists(value: &Path, cwd: &Path) -> std::io::Result<PathBuf> {
    let mut current = path_resolve(&value.display().to_string(), cwd);
    let mut missing: Vec<String> = Vec::new();
    loop {
        match fs::canonicalize(&current) {
            Ok(canonical) => {
                let rest: Vec<&str> = missing.iter().rev().map(String::as_str).collect();
                return Ok(path_join(&canonical, &rest));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let parent = current.parent().map(Path::to_path_buf);
                let Some(parent) = parent else { return Err(e) };
                missing.push(current.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                current = parent;
            }
            Err(e) => return Err(e),
        }
    }
}

fn canonical_allowed_roots(config: &Config, cwd: &Path) -> std::io::Result<Vec<PathBuf>> {
    config.allowed_roots.iter().map(|root| realpath_if_exists(root, cwd)).collect()
}

fn io_failure(error: std::io::Error) -> Failure {
    Failure::message(error.to_string())
}

/// 원본 `assertCoordinatorArtifactPath`. 허용된 경로를 `path.resolve`한 값으로 돌려준다.
pub fn assert_artifact_path(config: &Config, artifact_path: Option<&str>, cwd: &Path) -> Result<PathBuf, Failure> {
    let Some(raw) = artifact_path.filter(|p| !js_trim(p).is_empty()) else {
        return Err(Failure::message("coordinator_artifact_path_required"));
    };
    if config.allowed_roots.is_empty() {
        return Err(Failure::message("coordinator_artifact_roots_required"));
    }
    let requested = path_resolve(raw, cwd);
    let canonical_requested = realpath_if_exists(&requested, cwd).map_err(io_failure)?;
    let canonical_state_root = realpath_if_exists(&config.state_root, cwd).map_err(io_failure)?;
    if is_inside(&canonical_requested, &canonical_state_root) {
        return Err(Failure::message("coordinator_artifact_state_root_denied"));
    }
    let roots = canonical_allowed_roots(config, cwd).map_err(io_failure)?;
    if !roots.iter().any(|root| is_inside(&canonical_requested, root)) {
        return Err(Failure::message(format!("coordinator_artifact_outside_allowed_roots:{}", requested.display())));
    }
    Ok(requested)
}

/// 원본 `safeOpenCoordinatorArtifact`: 경로가 아니라 열린 핸들의 신원(`/proc/self/fd`)으로 다시 인가한다. 마지막 구성 요소가 심볼릭 링크면 거절한다.
fn safe_open(config: &Config, artifact_path: Option<&str>, cwd: &Path) -> Result<File, Failure> {
    let requested = assert_artifact_path(config, artifact_path, cwd)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&requested).map_err(io_failure)?;
    if !file.metadata().map_err(io_failure)?.is_file() {
        return Err(Failure::message("artifact_identity_unavailable"));
    }
    use std::os::fd::AsRawFd;
    let canonical_target = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(io_failure)?;
    let canonical_state_root = realpath_if_exists(&config.state_root, cwd).map_err(io_failure)?;
    let roots = canonical_allowed_roots(config, cwd).map_err(io_failure)?;
    if is_inside(&canonical_target, &canonical_state_root) {
        return Err(Failure::message("coordinator_artifact_state_root_denied"));
    }
    if !roots.iter().any(|root| is_inside(&canonical_target, root)) {
        return Err(Failure::message(format!("coordinator_artifact_outside_allowed_roots:{}", requested.display())));
    }
    Ok(file)
}

/// 원본 `decodeUtf8WithinByteCap`: 상한 안에서 완결된 UTF-8 접두만 글자로 바꾼다. 잘못된 바이트를 만나면 그 앞에서 멈춘다.
/// `TextDecoder`가 앞의 BOM을 떼는 동작도 그대로 따른다.
pub fn decode_utf8_within_byte_cap(bytes: &[u8], byte_cap: usize) -> String {
    let limit = bytes.len().min(byte_cap);
    let mut index = 0;
    let mut valid_end = 0;
    'scan: while index < limit {
        let lead = bytes[index];
        let width = match lead {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ if lead > 0x7f => break,
            _ => 1,
        };
        if index + width > limit {
            break;
        }
        if width > 1 {
            let second = bytes[index + 1];
            if !(0x80..=0xbf).contains(&second)
                || (width == 3 && ((lead == 0xe0 && second < 0xa0) || (lead == 0xed && second > 0x9f)))
                || (width == 4 && ((lead == 0xf0 && second < 0x90) || (lead == 0xf4 && second > 0x8f)))
            {
                break;
            }
            for offset in 2..width {
                if !(0x80..=0xbf).contains(&bytes[index + offset]) {
                    break 'scan;
                }
            }
        }
        index += width;
        valid_end = index;
    }
    let text = String::from_utf8_lossy(&bytes[..valid_end]).into_owned();
    text.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(text)
}

/// 원본 `readCoordinatorArtifact`. 실패는 값으로 돌려준다(`outside` 사유 또는 `artifact_unavailable`).
pub fn read_artifact(config: &Config, path_arg: Option<&Value>, cwd: &Path) -> Value {
    let path_text = path_arg.and_then(Value::as_str);
    match read_bounded(config, path_text, cwd) {
        Ok((text, truncated)) => {
            let path = path_text.map(|p| path_resolve(p, cwd).display().to_string()).unwrap_or_default();
            json!({"ok": true, "path": path, "text": text.as_str(), "bytes": text.len(), "truncated": truncated})
        }
        Err(Failure::Message(message)) if message.starts_with("coordinator_artifact_outside_allowed_roots:") => {
            json!({"ok": false, "reason": "artifact_outside_allowed_roots"})
        }
        Err(_) => json!({"ok": false, "error": {"code": "artifact_unavailable", "message": "Coordinator artifact could not be read."}}),
    }
}

fn read_bounded(config: &Config, path_text: Option<&str>, cwd: &Path) -> Result<(String, bool), Failure> {
    let file = safe_open(config, path_text, cwd)?;
    let read_limit = config.artifact_byte_cap + 1;
    let mut buffer = vec![0u8; read_limit];
    let mut read = 0;
    while read < read_limit {
        let got = file.read_at(&mut buffer[read..], read as u64).map_err(io_failure)?;
        if got == 0 {
            break;
        }
        read += got;
    }
    let bounded = &buffer[..read.min(config.artifact_byte_cap)];
    Ok((decode_utf8_within_byte_cap(bounded, config.artifact_byte_cap), read > config.artifact_byte_cap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::MutationClass;
    use crate::policy::Namespace;
    use std::collections::HashSet;

    fn config(root: &Path, state: &Path, cap: usize) -> Config {
        Config {
            allowed_roots: vec![root.to_path_buf()],
            mutation_classes: HashSet::<MutationClass>::new(),
            artifact_byte_cap: cap,
            namespace: Namespace { profile: None, repo: None, identity: "ns1_x".into() },
            state_root: state.to_path_buf(),
            session_command: None,
            managed_worktree_roots: vec![], require_worktree: false, force_stop_enabled: false, session_idle_ttl_ms: 1_800_000, session_sweep_interval_ms: 300_000,
        }
    }

    fn read(config: &Config, path: &Path) -> Value {
        read_artifact(config, Some(&json!(path.display().to_string())), Path::new("/"))
    }

    #[test]
    fn decode_stops_at_invalid_or_split_sequences() {
        assert_eq!(decode_utf8_within_byte_cap(b"ab\xff\xfecd", 100), "ab");
        let ko = "가나".as_bytes();
        assert_eq!(decode_utf8_within_byte_cap(ko, 4), "가");
        assert_eq!(decode_utf8_within_byte_cap(ko, 6), "가나");
        assert_eq!(decode_utf8_within_byte_cap(b"\xc0\x80", 10), "");
        assert_eq!(decode_utf8_within_byte_cap(b"\xed\xa0\x80", 10), "");
        assert_eq!(decode_utf8_within_byte_cap("😀x".as_bytes(), 4), "😀");
        assert_eq!(decode_utf8_within_byte_cap("😀x".as_bytes(), 3), "");
        assert_eq!(decode_utf8_within_byte_cap(b"\xef\xbb\xbfhi", 100), "hi");
    }

    #[test]
    fn read_inside_root_truncates_at_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::write(root.join("a.txt"), "hello 안녕").unwrap();
        fs::write(root.join("big.txt"), "x".repeat(20)).unwrap();
        fs::write(root.join("exact.txt"), "e".repeat(10)).unwrap();
        let config = config(&root, state.path(), 10);
        assert_eq!(read(&config, &root.join("a.txt"))["text"], "hello 안");
        assert_eq!(read(&config, &root.join("a.txt"))["truncated"], true);
        assert_eq!(read(&config, &root.join("big.txt")), json!({"ok": true, "path": root.join("big.txt").display().to_string(), "text": "xxxxxxxxxx", "bytes": 10, "truncated": true}));
        assert_eq!(read(&config, &root.join("exact.txt"))["truncated"], false);
    }

    #[test]
    fn refusals_follow_original_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state = root.join("cstate");
        fs::create_dir(&state).unwrap();
        fs::write(state.join("reg.json"), "{}").unwrap();
        fs::write(root.join("in.txt"), "in").unwrap();
        fs::write(outside.path().join("out.txt"), "out").unwrap();
        fs::create_dir(root.join("adir")).unwrap();
        std::os::unix::fs::symlink(root.join("in.txt"), root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("out.txt"), root.join("outlink.txt")).unwrap();
        let config = config(&root, &state, 100);
        let unavailable = json!({"ok": false, "error": {"code": "artifact_unavailable", "message": "Coordinator artifact could not be read."}});
        let outside_reason = json!({"ok": false, "reason": "artifact_outside_allowed_roots"});
        assert_eq!(read(&config, &outside.path().join("out.txt")), outside_reason);
        assert_eq!(read(&config, &root.join("outlink.txt")), outside_reason);
        assert_eq!(read(&config, &state.join("reg.json")), unavailable);
        assert_eq!(read(&config, &state), unavailable);
        assert_eq!(read(&config, &root.join("missing")), unavailable);
        assert_eq!(read(&config, &root.join("adir")), unavailable);
        assert_eq!(read(&config, &root.join("link.txt")), unavailable);
        assert_eq!(read_artifact(&config, None, &root), unavailable);
        assert_eq!(read_artifact(&config, Some(&json!(5)), &root), unavailable);
        assert_eq!(read_artifact(&config, Some(&json!("  ")), &root), unavailable);
        let no_roots = Config { allowed_roots: vec![], ..config.clone() };
        assert_eq!(read(&no_roots, &root.join("in.txt")), unavailable);
        // 상대 경로는 서버 cwd 기준이고 `path`는 resolve된 값이다.
        assert_eq!(read_artifact(&config, Some(&json!("./in.txt")), &root)["path"], root.join("in.txt").display().to_string());
    }
}
