//! `apply_patch`·`patch` 모드의 엔진. 원본이 네이티브(`crates/pi-edit`)로 돌리는 부분을 그대로 옮겼다:
//! 통합 diff 헝크 파싱(`diff_parse`), 위치 찾기 매처(`fuzzy`), 헝크 적용(`apply`), 텍스트 도구(`text`).
//! 파일 입출력·계획 모드·결과 문구는 `crate::edit_patch`가 맡는다.

pub mod apply;
pub mod diff_parse;
pub mod envelope;
pub mod error;
pub mod fuzzy;
pub mod jsdiff;
pub mod text;
