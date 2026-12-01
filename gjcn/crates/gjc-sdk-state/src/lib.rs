//! SDK 공유 상태층(S1). 원본 `config/file-lock.ts`·`sdk/broker/session-index.ts` 등을 Linux 기준으로 옮겼다.
//!
//! 원본 gjc 프로세스와 같은 파일(`<file>.lock/`, `sdk/sessions/index.jsonl`, `sdk/event-generations/*.json`)을
//! 같은 형식·체크섬·잠금 프로토콜로 읽고 쓴다. 동기(blocking) API이므로 비동기 호출부는 `spawn_blocking`에서 부른다.

pub mod durability;
pub mod file_lock;
pub mod generation;
pub mod host_identity;
pub mod index;
pub mod js;
pub mod process;
pub mod state_lock;

pub type Result<T> = std::result::Result<T, String>;

pub(crate) fn io(error: std::io::Error) -> String {
    error.to_string()
}

/// `Date.now()`.
pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}
