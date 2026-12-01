//! 터미널 UI 기반 층. 원본 `packages/tui`와 `packages/natives`의 text·keys·tty 대응.

pub mod animation_scheduler;
pub mod autocomplete;
pub mod bracketed_paste;
pub mod component;
pub mod components;
pub mod copy_annotation;
pub mod fuzzy;
pub mod highlight;
pub mod key_input;
pub mod keybindings;
pub mod keys;
pub mod overlay;
pub mod kill_ring;
pub mod marked;
pub mod mouse;
pub mod stdin_buffer;
pub mod probe_filter;
pub mod process_terminal;
pub mod symbols;
pub mod terminal;
pub mod terminal_capabilities;
pub mod terminal_writer;
pub mod tui;
pub mod viewport_anchor;
pub mod text;
pub use gjc_unicode as unicode;
pub mod utils;
