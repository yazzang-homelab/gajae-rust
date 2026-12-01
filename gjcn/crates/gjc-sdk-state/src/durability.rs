//! 상태 디렉터리·원자 쓰기. 원본 `coordinator-mcp/durability.ts`의 `ensureCoordinatorDirectory`·`writeCoordinatorAtomic`.
//! sidecar(`gjc-cli`)와 coordinator MCP(`gjc-coordinator`)가 같은 구현을 쓴다.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::{Result, io};

/// 원본 `ensureCoordinatorDirectory`: 없는 구성 요소를 위에서부터 0700으로 만든다.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    let mut missing: Vec<&Path> = Vec::new();
    let mut current = Some(dir);
    while let Some(path) = current {
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => break,
            Ok(_) => return Err(format!("coordinator directory is not a directory: {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(path),
            Err(e) => return Err(io(e)),
        }
        current = path.parent();
    }
    for path in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(e) => return Err(io(e)),
        }
    }
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// 원본 `writeCoordinatorAtomic`: `<파일>.<pid>.<uuid>.tmp`(0600, 배타 생성)에 쓰고 fsync한 뒤 이름을 바꾼다.
pub fn write_atomic(file: &Path, contents: &str) -> Result<()> {
    let dir = file.parent().ok_or("state file has no parent")?;
    ensure_dir(dir)?;
    let temporary = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), uuid::Uuid::new_v4()));
    let mut handle = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).map_err(io)?;
    let written = handle.write_all(contents.as_bytes()).and_then(|()| handle.sync_all());
    drop(handle);
    let renamed = written.and_then(|()| fs::rename(&temporary, file));
    if let Err(e) = renamed {
        let _ = fs::remove_file(&temporary);
        return Err(io(e));
    }
    sync_dir(dir);
    Ok(())
}
