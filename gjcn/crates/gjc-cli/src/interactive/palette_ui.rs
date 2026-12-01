//! 명령 팔레트(원본 `command-palette.ts` `CommandPaletteComponent`, `input-controller.ts` `openCommandPalette`·
//! `#dispatchPaletteSlashCommand`, `selector-controller.ts` `showCommandPalette`).
//!
//! 항목은 원본 `#registerCommandPaletteAction` 등록 차례의 앱 동작(가용성 확인이 붙은 것은 지금 쓸 수 있을 때만) 뒤에 이름 중복을 뺀
//! 슬래시 명령이다. 팔레트에서 고른 앱 동작은 키와 달리 가용성 확인 없이 처리기를 바로 부른다(원본 `action.handler`): 그래서
//! 생각을 못 하는 모델에서 Shift+Tab은 아무 일도 없지만 팔레트의 같은 동작은 "Current model does not support thinking"을 낸다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef};
use gjc_tui::components::Input;
use gjc_tui::key_input::matches_key;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, truncate_to_width, visible_width};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::components::keybinding_hints::{KeyDisplayContext, display_string};
use gjc_ui::js::sanitize_status_text;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use gjc_tui::autocomplete::CommandEntry;

use super::commands::Cmd;
use super::driver::App;
use super::editor::Action;
use super::selector::{SelectorEvent, SelectorEvents};

/// 원본 `#registerCommandPaletteAction` 등록 차례(`Map` 삽입 순서). `true`는 가용성 확인이 붙은 것
/// (`#availabilityGatedPaletteActions`: 지금 쓸 수 없으면 목록에서 빠지고, 고르면 다시 확인한다).
const PALETTE_ACTIONS: [(&str, bool); 30] = [
    ("app.clear", false),
    ("app.exit", false),
    ("app.suspend", false),
    ("app.thinking.cycle", false),
    ("app.model.cycleForward", false),
    ("app.model.cycleBackward", false),
    ("app.model.selectTemporary", false),
    ("app.model.select", false),
    ("app.history.search", false),
    ("app.thinking.toggle", false),
    ("app.editor.external", false),
    ("app.clipboard.pasteImage", false),
    ("app.clipboard.pasteText", false),
    ("app.clipboard.copyPrompt", false),
    ("app.clipboard.copyOAuthUrl", true),
    ("app.tools.expand", false),
    ("app.message.dequeue", false),
    ("app.message.queue", true),
    ("app.plan.toggle", false),
    ("app.session.new", false),
    ("app.session.tree", false),
    ("app.session.fork", false),
    ("app.session.resume", false),
    ("app.session.dashboard", true),
    ("app.transcript.browse", true),
    ("app.transcript.prevTurn", true),
    ("app.transcript.nextTurn", true),
    ("app.queue.togglePane", true),
    ("app.message.sendNow", true),
    ("app.todo.toggle", true),
];

const MAX_VISIBLE: usize = 8;
const IN_FLIGHT: &str = "A palette command is still running.";

#[derive(Clone)]
enum Target {
    Action(&'static str),
    Command(String),
}

/// 원본 `CommandPaletteEntry`(생성 때 `sanitizePaletteText`를 거친 값).
#[derive(Clone)]
struct Entry {
    id: String,
    label: String,
    description: String,
    keybinding: Option<String>,
    search_text: String,
    target: Target,
}

/// 원본 `isSafePaletteEntryId`: 비어 있지 않고 공백·제어 문자가 없다.
fn is_safe_entry_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || ('\u{0}'..='\u{1f}').contains(&c) || ('\u{7f}'..='\u{9f}').contains(&c))
}

/// 원본 `CommandPaletteList` + `CommandPaletteComponent`(위아래 `DynamicBorder`, 줄마다 폭으로 자른다).
pub struct CommandPalette {
    entries: Vec<Entry>,
    filtered: Vec<Entry>,
    selected: usize,
    input: Input,
    events: SelectorEvents,
}

impl CommandPalette {
    fn new(entries: Vec<Entry>, events: SelectorEvents) -> Self {
        Self { filtered: entries.clone(), entries, selected: 0, input: Input::new(), events }
    }

    fn filter(&mut self, query: &str) {
        self.filtered = gjc_tui::fuzzy::fuzzy_filter(&self.entries, query, |e| {
            [e.label.as_str(), e.description.as_str(), e.keybinding.as_deref().unwrap_or(""), e.search_text.as_str()].join(" ")
        });
        // 원본 `Math.max(0, Math.min(i, len - 1))`.
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    fn render_list(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let mut lines = vec![t.fg(ThemeColor::Muted, "  Search commands")];
        lines.extend(self.input.render(width));
        lines.push(String::new());
        if self.filtered.is_empty() {
            lines.push(t.fg(ThemeColor::Muted, "  No matching commands"));
            return lines;
        }
        let len = self.filtered.len();
        let start = (self.selected as i64 - (MAX_VISIBLE / 2) as i64).min(len as i64 - MAX_VISIBLE as i64).max(0) as usize;
        let end = (start + MAX_VISIBLE).min(len);
        let cursor = format!("{} ", t.nav().cursor);
        for (index, entry) in self.filtered.iter().enumerate().take(end).skip(start) {
            let selected = index == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &cursor) } else { padding(visible_width(&cursor)) };
            let keybinding = entry.keybinding.as_deref().map(|k| t.fg(ThemeColor::Muted, k)).unwrap_or_default();
            let gap = usize::from(!keybinding.is_empty());
            let available = width.saturating_sub(visible_width(&prefix) + visible_width(&keybinding) + gap).max(1);
            let label = truncate_to_width(&entry.label, available, Ellipsis::Unicode, false);
            let label_padding = padding(available.saturating_sub(visible_width(&label)));
            let rendered = if selected { t.bold(&label) } else { label };
            let suffix = if keybinding.is_empty() { String::new() } else { format!(" {keybinding}") };
            lines.push(format!("{prefix}{rendered}{label_padding}{suffix}"));
            lines.push(t.fg(ThemeColor::Dim, &truncate_to_width(&format!("  {}", entry.description), width, Ellipsis::Unicode, false)));
        }
        if start > 0 || end < len {
            lines.push(t.fg(ThemeColor::Muted, &format!("  ({}/{len})", self.selected + 1)));
        }
        lines.push(String::new());
        lines.push(t.fg(ThemeColor::Muted, "  [Enter to run, Esc to close]"));
        lines
    }
}

impl Component for CommandPalette {
    fn render(&mut self, width: usize) -> Vec<String> {
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(self.render_list(width));
        out.extend(DynamicBorder::new(None).render(width));
        out.into_iter().map(|l| truncate_to_width(&l, width, Ellipsis::Unicode, false)).collect()
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if matches_key(data, "escape") {
            self.events.borrow_mut().push_back(SelectorEvent::Cancel);
            return true;
        }
        if matches_key(data, "up") {
            self.selected = self.selected.saturating_sub(1);
            return true;
        }
        if matches_key(data, "down") {
            self.selected = (self.selected + 1).min(self.filtered.len().saturating_sub(1));
            return true;
        }
        if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(entry) = self.filtered.get(self.selected)
                && is_safe_entry_id(&entry.id)
            {
                self.events.borrow_mut().push_back(SelectorEvent::Select(entry.id.clone()));
            }
            return true;
        }
        self.input.handle_input(data);
        let query = self.input.value().to_string();
        self.filter(&query);
        true
    }

    fn invalidate(&mut self) {
        self.input.invalidate();
    }

    fn name(&self) -> &'static str {
        "CommandPalette"
    }

    fn is_focusable(&self) -> bool {
        true
    }
}

/// 원본 `KEYBINDINGS[action].description`.
fn action_label(id: &str) -> String {
    gjc_ui::app_keybindings::all_keybindings(gjc_ui::app_keybindings::platform())
        .into_iter()
        .find(|d| d.id == id)
        .and_then(|d| d.description)
        .unwrap_or_else(|| id.to_string())
}

impl App {
    /// 원본 `openCommandPalette` → `showCommandPalette`.
    pub(super) fn open_command_palette(&mut self) {
        if self.palette_in_flight {
            self.shared.chat.borrow_mut().show_status(IN_FLIGHT);
            return;
        }
        let mut entries: Vec<Entry> = PALETTE_ACTIONS
            .iter()
            .filter(|(id, gated)| !gated || self.palette_action_available(id))
            .map(|(id, _)| {
                let keys = display_string(id, KeyDisplayContext::runtime());
                Entry {
                    id: format!("action:{id}"),
                    label: sanitize_status_text(&action_label(id)),
                    description: sanitize_status_text(id),
                    keybinding: (!keys.is_empty()).then(|| sanitize_status_text(&keys)),
                    search_text: sanitize_status_text(id),
                    target: Target::Action(id),
                }
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        for command in super::slash::command_entries(&self.skill_commands, &self.file_commands, &self.extension_commands) {
            let CommandEntry::Slash(c) = command else { continue };
            if !seen.insert(c.name.clone()) {
                continue;
            }
            entries.push(Entry {
                id: format!("command:{}", c.name),
                label: sanitize_status_text(&format!("/{}", c.name)),
                description: sanitize_status_text(c.description.as_deref().unwrap_or("Slash command")),
                keybinding: None,
                search_text: sanitize_status_text(&c.name),
                target: Target::Command(c.name.clone()),
            });
        }
        let targets: Vec<(String, Target)> = entries.iter().map(|e| (e.id.clone(), e.target.clone())).collect();
        let component: ComponentRef = Rc::new(RefCell::new(CommandPalette::new(entries, self.selector_events())));
        self.open_selector(
            component.clone(),
            component,
            Box::new(move |app, ev| match ev {
                SelectorEvent::Select(id) => {
                    app.close_selector();
                    match targets.iter().find(|(i, _)| *i == id).map(|(_, t)| t.clone()) {
                        Some(Target::Action(action)) => app.run_palette_action(action),
                        Some(Target::Command(name)) => app.dispatch_palette_slash(&name),
                        None => {}
                    }
                }
                SelectorEvent::Cancel => app.close_selector(),
                SelectorEvent::Preview(_) => {}
            }),
        );
    }

    /// 가용성 확인이 붙은 팔레트 동작(원본 `actionRegistry.isAvailable`)의 이 실행기 몫.
    fn palette_action_available(&self, id: &str) -> bool {
        match id {
            "app.clipboard.copyOAuthUrl" => super::cmd_login::has_oauth_url(),
            "app.message.queue" => {
                let busy = self.shared.busy.get() || self.shared.compacting.get() || self.bash.is_some();
                busy && !self.editor.borrow().inner.get_text().trim().is_empty()
            }
            other => self.editor.borrow().is_available(other),
        }
    }

    /// 원본 `#dispatchPaletteSlashCommand`: 입력창에 글이 남아 있으면 실행하지 않는다. 비어 있으면 그 명령을 입력한 것처럼 보낸다.
    fn dispatch_palette_slash(&mut self, name: &str) {
        if self.palette_in_flight {
            self.shared.chat.borrow_mut().show_status(IN_FLIGHT);
            return;
        }
        if !self.editor.borrow().inner.get_text().is_empty() {
            self.shared.chat.borrow_mut().show_status("Send or clear the draft before running a palette command.");
            return;
        }
        self.palette_in_flight = true;
        self.actions.borrow_mut().push_back(Action::Submit(format!("/{name}")));
        self.dirty.set(true);
    }

    /// 팔레트에서 고른 앱 동작(원본 `action.handler`): 키 경로와 같은 처리기를 가용성 확인 없이 부른다.
    /// 가용성 확인이 붙은 것은 원본 `executeFresh`처럼 다시 확인한다.
    fn run_palette_action(&mut self, id: &'static str) {
        if PALETTE_ACTIONS.iter().any(|(a, gated)| *a == id && *gated) && !self.palette_action_available(id) {
            return;
        }
        let action = match id {
            "app.clear" => Action::Clear,
            "app.exit" => Action::Exit,
            "app.tools.expand" => Action::ToolsExpand,
            "app.message.queue" => Action::Queue,
            "app.clipboard.copyOAuthUrl" => Action::CopyOAuthUrl,
            "app.message.dequeue" => {
                self.handle_dequeue();
                return;
            }
            "app.clipboard.copyPrompt" => {
                // 원본 `handleCopyPrompt`: 글이 없으면 알린다(키 경로는 가용성 확인으로 조용히 넘어간다).
                if self.editor.borrow().inner.get_text().is_empty() {
                    self.shared.chat.borrow_mut().show_status("Nothing to copy");
                    return;
                }
                Action::Key(id)
            }
            "app.thinking.cycle" | "app.thinking.toggle" | "app.model.cycleForward" | "app.model.cycleBackward" => {
                self.cmds.push_back(Cmd::KeyAction { id, direct: true });
                return;
            }
            "app.editor.external" => {
                self.open_external_editor(true);
                return;
            }
            // 원본 `showTreeSelector`·`showUserMessageSelector`: 팔레트는 메시지가 없어도 연다.
            "app.session.tree" => {
                self.cmds.push_back(Cmd::TreeSelector);
                return;
            }
            "app.session.fork" => {
                self.cmds.push_back(Cmd::ForkSelector);
                return;
            }
            other => Action::Key(other),
        };
        self.actions.borrow_mut().push_back(action);
        self.dirty.set(true);
    }
}
