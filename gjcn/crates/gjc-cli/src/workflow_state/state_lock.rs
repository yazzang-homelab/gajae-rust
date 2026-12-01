//! 워크플로 상태 파일 잠금(원본 `state-writer.ts`의 `withWorkflowStateLock`·`lockResolvedWorkflowTarget`).
//!
//! 원본처럼 대상 파일 옆 `<파일>.lock/` 폴더 잠금(`withFileLock`, 기본 옵션 10초 낡음·100ms×50회)을 쓰므로 원본 프로세스와 서로 존중한다.
//! 원본은 이미 잠근 호출자가 `lockHeld: true`를 넘겨 다시 잠그지 않는다. 여기서는 이 스레드가 쥔 경로를 기억해 같은 경로를 다시 잠그면
//! 그냥 실행한다(폴더 잠금은 재진입하지 않으므로 이렇게 하지 않으면 스스로를 기다린다).

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

use gjc_sdk_state::file_lock::{FileLockGuard, FileLockOptions, acquire};

use super::ralplan::normalize;

thread_local! {
    static HELD: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// 이 스레드가 `path` 잠금을 쥐고 있는지.
fn held(path: &Path) -> bool {
    HELD.with(|h| h.borrow().iter().any(|p| p == path))
}

/// 쥔 잠금. 버리면(패닉 포함) 이 스레드의 기록을 지우고 잠금을 푼다. 이미 쥔 경로를 다시 잡은 것이면 아무것도 하지 않는다.
pub(super) struct Held {
    path: Option<PathBuf>,
    guard: Option<FileLockGuard>,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            HELD.with(|h| {
                let mut h = h.borrow_mut();
                if let Some(i) = h.iter().rposition(|p| *p == path) {
                    h.remove(i);
                }
            });
        }
        if let Some(guard) = self.guard.take() {
            let _ = guard.release();
        }
    }
}

/// `path`(절대 또는 현재 폴더 기준) 잠금을 잡는다. 못 잡으면 원본 잠금 오류 문구를 돌려준다.
pub(super) fn hold(path: &Path) -> Result<Held, String> {
    let path = normalize(&std::env::current_dir().unwrap_or_default().join(path));
    if held(&path) {
        return Ok(Held { path: None, guard: None });
    }
    // 원본: 잠금 폴더는 대상 옆에 재귀 없이 만들므로 부모 폴더를 먼저 만든다.
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let guard = acquire(&path, &FileLockOptions::default()).map_err(|e| e.to_string())?;
    HELD.with(|h| h.borrow_mut().push(path.clone()));
    Ok(Held { path: Some(path), guard: Some(guard) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 같은_경로는_다시_잠그지_않고_끝나면_폴더를_남기지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/state.json");
        {
            let _outer = hold(&file).unwrap();
            assert!(dir.path().join("a/state.json.lock").is_dir(), "잠금 폴더가 있다");
            let _again = hold(&file).unwrap();
            let _other = hold(&dir.path().join("b.json")).unwrap();
            assert!(held(&file));
        }
        assert!(!dir.path().join("a/state.json.lock").exists());
        assert!(!dir.path().join("b.json.lock").exists());
        assert!(!held(&file));
    }

    #[test]
    fn 다른_스레드는_풀릴_때까지_기다린다() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.json");
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let (file, order) = (file.clone(), order.clone());
            std::thread::spawn(move || {
                rx.recv().unwrap();
                let _held = hold(&file).unwrap();
                order.lock().unwrap().push("둘째");
            })
        };
        {
            let _held = hold(&file).unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            order.lock().unwrap().push("첫째");
        }
        worker.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["첫째", "둘째"]);
    }
}
