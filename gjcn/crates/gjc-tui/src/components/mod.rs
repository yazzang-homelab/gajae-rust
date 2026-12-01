//! 기본 컴포넌트(원본 `packages/tui/src/components`): text, truncated-text, spacer, box, loader,
//! cancellable-loader, input(+single-line-editor), select-list.

pub mod box_;
pub mod cancellable_loader;
pub mod editor;
pub mod image;
pub mod input;
pub mod loader;
pub mod markdown;
pub mod secret_input;
pub mod select_list;
pub mod settings_list;
pub mod single_line_editor;
pub mod spacer;
pub mod tab_bar;
pub mod text;
pub mod truncated_text;

pub use box_::Box;
pub use cancellable_loader::CancellableLoader;
pub use editor::{Editor, EditorTheme};
pub use image::{Image, ImageOptions, ImageTheme};
pub use input::Input;
pub use loader::{Loader, LoaderOptions};
pub use markdown::{DefaultTextStyle, HighlightFn, LinkContext, Markdown, MarkdownTheme, MermaidResolveFn, ViewportAnchorSpan, render_inline_markdown};
pub use secret_input::{SecretInput, SecretValue};
pub use select_list::{SelectItem, SelectList, SelectListTheme};
pub use settings_list::{SettingItem, SettingsList, SettingsListTheme, SubmenuDone, SubmenuFactory};
pub use spacer::Spacer;
pub use tab_bar::{Tab, TabBar, TabBarTheme};
pub use text::Text;
pub use truncated_text::TruncatedText;

/// 줄 문자열 변환 함수(배경색·색칠). 폭을 바꾸지 않아야 한다.
pub type StyleFn = std::rc::Rc<dyn Fn(&str) -> String>;
