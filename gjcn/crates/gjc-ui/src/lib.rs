//! 코딩 에이전트 화면 층. 원본 `packages/coding-agent/src/modes`의 theme와 components 일부.
//! 설정 값은 이 층에서 인자로 받는다(config.yml 연결은 gjc-cli 층에서 한다).

pub mod app_keybindings;
pub mod chalk;
pub mod color;
pub mod diff_words;
pub mod js;
pub mod symbol_data;
pub mod symbol_groups;
pub mod theme;
pub mod theme_json;
pub mod theme_keys;
pub mod theme_state;
pub mod theme_tui;
pub mod settings_defs;
pub mod ui_language;
pub mod status_line;
pub mod components;
pub use components::session_held_warning::{
    CANCEL_OPTION, CONTINUE_OPTION, FORK_OPTION, HeldSessionChoice, HeldSessionWarning,
    HeldSessionWarningDialog, HeldSessionWarningOptions, SESSION_HOST_WAITING_MESSAGE,
    create_held_session_warning, held_session_choice, held_session_warning_dialog,
};
pub mod deep_interview;
pub mod tool_render;
