//! #8197: `google-antigravity`와 `google-gemini-cli` 공급자는 제거되었다.
//!
//! `lib.rs`의 `pub(crate) mod descriptor_google;` 선언과의 호환을 위해 빈 공급자 목록만 유지한다.

#[allow(dead_code)]
pub const PROVIDERS: [&str; 0] = [];
