//! 세션 산출물(artifact) 파일. 원본 `SessionManager.allocateArtifactPath`·`saveArtifact`(`session/session-manager.ts`).
//!
//! 산출물은 세션 파일 옆 디렉터리에 `{id}.{도구 종류}.log`로 남고, 본문에서는 `artifact://{id}`로 가리킨다.
//! id는 0부터 시작하고, 디렉터리에 이미 산출물이 있으면 가장 큰 번호 다음 수다(원본 `ArtifactManager`의 `#nextId = 0`과
//! `#nextId = maxId + 1`, `session/artifacts.ts:126,372`). 디렉터리는 0700, 파일은 0600으로 만든다(원본 `publishManagedFileNoReplaceSync`).

use sha2::Digest as _;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;

use crate::trunc::truncate_head_bytes_raw;

/// 원본 `DEFAULT_ARTIFACT_MAX_BYTES`.
pub const ARTIFACT_MAX_BYTES: usize = 10 * 1024 * 1024;

/// 도구 종류 이름이 파일 이름에 넣어도 되는 글자(`[a-zA-Z0-9_-]+`)뿐인가.
fn is_safe_tool_type(tool_type: &str) -> bool {
    !tool_type.is_empty() && tool_type.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 다음 번호: 디렉터리의 `{id}.{종류}.log`와 예약 표식 `.artifact-id-{id}` 가운데 가장 큰 번호 다음 수(없으면 0). 디렉터리가 없으면 만든다.
fn next_id(dir: &Path) -> std::io::Result<u64> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut max: Option<u64> = None;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let number = match name.strip_prefix(".artifact-id-") {
            Some(rest) => rest.parse::<u64>().ok(),
            None => name.split('.').next().and_then(|s| s.parse::<u64>().ok()),
        };
        if let Some(n) = number {
            max = Some(max.map_or(n, |m| m.max(n)));
        }
    }
    Ok(max.map_or(0, |m| m.saturating_add(1)))
}

/// 번호 하나를 예약한다(원본 `ArtifactManager.allocatePath`가 남기는 `.artifact-id-{id}` 표식). 파일은 만들지 않지만, 쓰이지 않아도 번호는 소비된다.
/// `ssh` 도구가 호출마다 하나씩 예약한다(`tools/ssh.ts:365`).
pub fn reserve(dir: &Path) -> std::io::Result<String> {
    let first = next_id(dir)?;
    for id in first..first.saturating_add(1000) {
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(format!(".artifact-id-{id}"))) {
            Ok(_) => return Ok(id.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free artifact id"))
}

/// 새 산출물 파일을 만들고 `(id, 파일)`을 돌려준다. 번호 표식이 이미 있으면 다음 번호로 넘어간다.
pub fn allocate(dir: &Path, tool_type: &str) -> std::io::Result<(String, std::fs::File)> {
    if !is_safe_tool_type(tool_type) {
        return Err(std::io::Error::other("Unsafe artifact tool type"));
    }
    let first = next_id(dir)?;
    for id in first..first.saturating_add(1000) {
        // 원본 `allocatePath`/`save`는 번호를 먼저 `.artifact-id-{id}` 표식으로 차지한 다음 파일을 낸다(`session/artifacts.ts` `#claimNextId`).
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(format!(".artifact-id-{id}"))) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        return std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(format!("{id}.{tool_type}.log"))).map(|f| (id.to_string(), f));
    }
    Err(std::io::Error::other("no free artifact id"))
}

/// 글 전체를 산출물로 저장하고 id를 돌려준다. 10 MiB를 넘으면 앞부분만 남기고 끝에 잘렸다는 줄을 붙인다.
pub fn save(dir: &Path, content: &str, tool_type: &str) -> std::io::Result<String> {
    let (id, mut file) = allocate(dir, tool_type)?;
    if content.len() > ARTIFACT_MAX_BYTES {
        let (text, bytes) = truncate_head_bytes_raw(content.as_bytes(), ARTIFACT_MAX_BYTES);
        file.write_all(text.as_bytes())?;
        file.write_all(format!("\n[artifact truncated after {bytes} bytes; omitted at least {} bytes]\n", content.len() - bytes).as_bytes())?;
    } else {
        file.write_all(content.as_bytes())?;
    }
    Ok(id)
}


/// `publishExactText`의 결과(원본 `ArtifactPublishOutcome`). `persist:false`는 이 호출 경로에 없다.
#[derive(Debug, Clone, PartialEq)]
pub enum PublishOutcome {
    /// `{id}.{tool_type}.log`로 정확히 적고 되읽어 해시를 확인했다.
    Saved { artifact_id: String, uri: String, bytes: u64, sha256: String },
    /// `ARTIFACT_MAX_BYTES`를 넘어 싣지 않는다(원본 `incomplete`).
    Incomplete { bytes: u64, max_bytes: u64 },
    /// 쓰기·검증 실패(원본 `failed`). 남긴 파일은 거둔다.
    Failed { diagnostic: String },
}

/// 원본 `ArtifactManager.publishExactText`: 글 그대로를 산출물로 낸다(자른 본문이 아니다).
/// 10 MiB를 넘으면 `Incomplete`, 쓰고 되읽어 sha256이 같지 않거나 입출력이 실패하면 `Failed`다.
pub fn publish_exact_text(dir: &Path, text: &str, tool_type: &str) -> PublishOutcome {
    let bytes = text.as_bytes();
    if bytes.len() > ARTIFACT_MAX_BYTES {
        return PublishOutcome::Incomplete { bytes: bytes.len() as u64, max_bytes: ARTIFACT_MAX_BYTES as u64 };
    }
    match (|| -> std::io::Result<(String, String, u64)> {
        let (id, mut file) = allocate(dir, tool_type)?;
        let filename = format!("{id}.{tool_type}.log");
        let write = (|| -> std::io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            let written = std::fs::read(dir.join(&filename))?;
            if written != bytes {
                return Err(std::io::Error::other("artifact publication verification failed"));
            }
            Ok(())
        })();
        if let Err(e) = write {
            let _ = std::fs::remove_file(dir.join(&filename));
            return Err(e);
        }
        Ok((id, filename, bytes.len() as u64))
    })() {
        Ok((id, _filename, n)) => PublishOutcome::Saved { artifact_id: id.clone(), uri: format!("artifact://{id}"), bytes: n, sha256: sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect() },

        Err(e) => PublishOutcome::Failed { diagnostic: e.to_string() },
    }
}

/// 원본 `ArtifactManager.removeNamedBestEffort`: 거절된 게시를 거두는 최선 노력 삭제. 없거나 못 지우면 `false`.
pub fn remove_named_best_effort(dir: &Path, filename: &str) -> bool {
    if filename.is_empty() || !filename.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
        return false;
    }
    std::fs::remove_file(dir.join(filename)).is_ok()
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn 번호는_0부터_시작해_가장_큰_것_다음으로_가고_파일은_소유자만_읽는다() {
        let dir = tempfile::tempdir().unwrap();
        let art = dir.path().join("art");
        assert_eq!(save(&art, "하나", "read").unwrap(), "0");
        assert_eq!(save(&art, "하나 더", "read").unwrap(), "1");
        std::fs::write(art.join("7.bash.log"), "x").unwrap();
        assert_eq!(save(&art, "둘", "search").unwrap(), "8");
        assert_eq!(std::fs::read_to_string(art.join("8.search.log")).unwrap(), "둘");
        assert_eq!(std::fs::metadata(art.join("1.read.log")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&art).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn 파일_이름에_넣을_수_없는_도구_종류는_거절한다() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save(dir.path(), "x", "../evil").is_err());
        assert!(save(dir.path(), "x", "").is_err());
    }
}
