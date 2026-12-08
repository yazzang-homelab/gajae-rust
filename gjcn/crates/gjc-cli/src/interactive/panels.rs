//! 대화 영역에 붙는 안내 패널(원본 `command-controller.ts`의 `showMarkdownPanel`·`buildHelpMarkdown`과
//! `utils/hotkeys-markdown.ts`의 `buildHotkeysMarkdown`).
//!
//! 키 표시는 전역 바인딩 표(`gjc_ui::app_keybindings`: 기본값 + `keybindings.json` 재매핑)에서 구한다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::components::{Markdown, Spacer, Text};
use gjc_tui::keybindings::with_keybindings;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::keybinding_hints::{KeyDisplayContext, format_key_hint};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_ui::theme_tui::get_markdown_theme;

use super::chat::Chat;

fn join_keys(keys: &[String]) -> String {
    keys.iter().map(|k| format_key_hint(k, KeyDisplayContext::runtime())).collect::<Vec<_>>().join("/")
}

/// 원본 `getAccessibleDisplayString`: 동작의 키를 `/`로 이어 붙인다. 비면 `Disabled`.
pub(super) fn key(action: &str) -> String {
    let s = join_keys(&with_keybindings(|kb| kb.get_keys(action)));
    if s.is_empty() { "Disabled".to_string() } else { s }
}

fn fixed(k: &str) -> String {
    format_key_hint(k, KeyDisplayContext::runtime())
}

/// 원본 `formatHotkeyMarkdownCode`.
pub fn hotkey_code(label: &str, escape_table_pipes: bool) -> String {
    let escaped = if escape_table_pipes { label.replace('|', "\\|") } else { label.to_string() };
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in escaped.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest + 1);
    let padding = if escaped.starts_with('`') || escaped.ends_with('`') { " " } else { "" };
    format!("{fence}{padding}{escaped}{padding}{fence}")
}

/// 원본 `buildHelpMarkdown`.
pub fn build_help_markdown() -> String {
    let code = |a: &str| hotkey_code(&key(a), true);
    let nav = hotkey_code(&format!("{}/{}", key("tui.select.up"), key("tui.select.down")), false);
    let confirm = hotkey_code(&format!("{}/{}", key("tui.input.submit"), key("tui.input.tab")), false);
    [
        "**Beginner actions**".to_string(),
        String::new(),
        "| Action | How |".to_string(),
        "|---|---|".to_string(),
        format!("| Start a fresh session | {} or `/new` |", code("app.session.new")),
        "| Resume another session | `/resume` |".to_string(),
        "| Show session details | `/session info` |".to_string(),
        "| Delete current session transcript/artifacts | `/session delete` |".to_string(),
        "| Fork from an earlier prompt into a new session | `/fork` |".to_string(),
        format!("| Select a model | `/model` or {} |", code("app.model.select")),
        format!("| Queue a message for the next turn | {} |", code("app.message.queue")),
        format!("| Select or edit a queued message | {} |", code("app.message.dequeue")),
        "| Show all shortcuts | `?` on an empty prompt or `/hotkeys` |".to_string(),
        String::new(),
        "**Finding commands**".to_string(),
        String::new(),
        format!("- Type `/` to browse slash commands, then use {nav} and {confirm}."),
        "- Type `#` to browse prompt actions like starting a session, pasting an image, or moving the cursor.".to_string(),
        "- Type `!` for shell commands and `$` for Python snippets.".to_string(),
    ]
    .join("\n")
}

/// 원본 `buildHotkeysMarkdown`.
pub fn build_hotkeys_markdown() -> String {
    let dk = |a: &str| hotkey_code(&key(a), true);
    let keys2 = |labels: &[String]| hotkey_code(&labels.join("/"), true);
    let with_fixed = |action: &str, fixed_key: &str| {
        let configured = key(action);
        let f = fixed(fixed_key);
        let mut labels: Vec<String> = configured.split('/').map(str::to_string).collect();
        if !labels.contains(&f) {
            labels.push(f);
        }
        keys2(&labels)
    };
    let row = |k: String, desc: &str| format!("| {k} | {desc} |");
    let hdr = ["| Key | Action |".to_string(), "|-----|--------|".to_string()];
    let mut out: Vec<String> = vec!["**Navigation**".into()];
    out.extend(hdr.clone());
    out.push(row(keys2(&[key("tui.editor.cursorUp"), key("tui.editor.cursorDown")]), "Move cursor / browse history (Up when empty)"));
    out.push(row(keys2(&[key("tui.editor.cursorWordLeft"), key("tui.editor.cursorWordRight")]), "Move by word"));
    out.push(row(with_fixed("tui.editor.cursorLineStart", "ctrl+a"), "Start of line"));
    out.push(row(with_fixed("tui.editor.cursorLineEnd", "ctrl+e"), "End of line"));
    out.push(String::new());
    out.push("**Editing**".into());
    out.extend(hdr.clone());
    out.push(row(dk("tui.input.submit"), "Send / queue while busy"));
    out.push(row(dk("app.message.queue"), "Queue message for next turn"));
    out.push(row(dk("app.message.dequeue"), "Select queued message to edit"));
    out.push(row(keys2(&[key("tui.input.newLine"), fixed("ctrl+j")]), "New line"));
    out.push(row(keys2(&[fixed("ctrl+w"), fixed("alt+backspace")]), "Delete word backwards"));
    out.push(row(keys2(&[fixed("ctrl+u")]), "Delete to start of line"));
    out.push(row(keys2(&[fixed("ctrl+k")]), "Delete to end of line"));
    out.push(row(dk("app.clipboard.copyLine"), "Copy current line"));
    out.push(row(dk("app.clipboard.copyPrompt"), "Copy whole prompt"));
    out.push(String::new());
    out.push("**Other**".into());
    out.extend(hdr);
    out.push(row(dk("tui.input.tab"), "Path completion / accept autocomplete"));
    for (action, desc) in [
        ("app.interrupt", "Cancel autocomplete / interrupt active work"),
        ("app.clear", "Clear editor (first) / exit (second)"),
        ("app.exit", "Exit (when editor is empty)"),
        ("app.suspend", "Suspend to background"),
        ("app.commandPalette.open", "Open command palette"),
        ("app.session.new", "Start a fresh session"),
        ("app.thinking.cycle", "Cycle thinking level"),
        ("app.model.cycleForward", "Cycle configured model roles"),
        ("app.model.cycleBackward", "Cycle configured model roles temporarily"),
        ("app.model.selectTemporary", "Select model (temporary)"),
        ("app.model.select", "Select default model"),
        ("app.plan.toggle", "Toggle plan mode"),
        ("app.history.search", "Search prompt history"),
        ("app.tools.expand", "Toggle tool output expansion"),
    ] {
        out.push(row(dk(action), desc));
    }
    out.push(format!("| {} twice | Fold supported foreground bash into a background job |", dk("app.tool.backgroundFold")));
    for (action, desc) in [
        ("app.thinking.toggle", "Toggle thinking block visibility"),
        ("app.editor.external", "Edit message in external editor"),
        ("app.clipboard.pasteImage", "Paste image or text from clipboard"),
        ("app.stt.toggle", "Toggle speech-to-text recording"),
        ("app.irc.sidebar.toggle", "Toggle IRC sidebar"),
    ] {
        out.push(row(dk(action), desc));
    }
    for line in [
        "| `?` | Show help / shortcuts |",
        "| `#` | Prompt actions (command-palette style actions) |",
        "| `/` | Slash commands (try `/help` or `/new`) |",
        "| `!` | Run bash command |",
        "| `!!` | Run bash command (excluded from context) |",
        "| `$` | Run Python in shared kernel |",
        "| `$$` | Run Python (excluded from context) |",
    ] {
        out.push(line.to_string());
    }
    out.join("\n")
}

fn push(chat: &mut Chat, c: Rc<RefCell<dyn gjc_tui::component::Component>>) {
    chat.add(c);
}

/// 원본 `showMarkdownPanel`.
pub fn show_markdown_panel(chat: &mut Chat, title: &str, markdown: &str) {
    let t = theme();
    push(chat, Rc::new(RefCell::new(Spacer::new(1))));
    push(chat, Rc::new(RefCell::new(DynamicBorder::new(None))));
    push(chat, Rc::new(RefCell::new(Text::new(t.bold(&t.fg(ThemeColor::Accent, title)), 1, 0, None))));
    push(chat, Rc::new(RefCell::new(Spacer::new(1))));
    push(chat, Rc::new(RefCell::new(Markdown::new(markdown.trim(), 1, 1, get_markdown_theme(), None, 2))));
    push(chat, Rc::new(RefCell::new(DynamicBorder::new(None))));
}

#[cfg(test)]
mod tests {
    use super::build_hotkeys_markdown;

    #[test]
    fn hotkeys_markdown_describes_smart_image_or_text_paste() {
        let md = build_hotkeys_markdown();
        assert!(md.contains("Paste image or text from clipboard"), "{md}");
        assert!(!md.contains("Paste image from clipboard"), "{md}");
    }
}
