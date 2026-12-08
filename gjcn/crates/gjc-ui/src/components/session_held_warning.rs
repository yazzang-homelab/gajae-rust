//! Held-session warning dialog (upstream `modes/components/session-held-warning.ts`,
//! session single-owner design §3.1, §12, §13 L1/H3).
//!
//! A session another process holds is never opened here; the user can fork it or cancel,
//! and when the holder is a broker-launched session host, can also continue here.
//! Uses plain owned strings so `gjc-ui` does not depend on `gjc-session`.

use std::cell::RefCell;
use std::rc::Rc;

use super::hook_selector::{HookSelector, HookSelectorOptions};

/// Choice returned by the held-session warning dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldSessionChoice {
    Fork,
    Continue,
    Cancel,
}

/// Plain owned warning copy produced by session ownership (`sessionHeldWarning(error)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSessionWarning {
    pub heading: String,
    pub lines: Vec<String>,
}

/// Options controlling the held-session warning dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldSessionWarningOptions {
    /// Offer Continue here: the holder is a broker-launched session host.
    pub continue_here: bool,
    /// Why the last Continue here did not go through, shown under the warning.
    pub note: Option<String>,
}

/// Markdown title and option list for the held-session warning selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSessionWarningDialog {
    pub title: String,
    pub options: Vec<String>,
}

/// Shown while the warning waits for a launched session host to publish (design §13 H3).
pub const SESSION_HOST_WAITING_MESSAGE: &str = "Waiting for the session host…";

pub const FORK_OPTION: &str = "Fork into a new session — copy the conversation and continue there";
pub const CONTINUE_OPTION: &str = "Continue here — close the session host and open it here";
pub const CANCEL_OPTION: &str = "Cancel";

/// The selector title (Markdown, as `HookSelector` renders it) and its options, Fork first.
pub fn held_session_warning_dialog(
    warning: &HeldSessionWarning,
    options: &HeldSessionWarningOptions,
) -> HeldSessionWarningDialog {
    let mut title_lines = Vec::with_capacity(1 + warning.lines.len() + usize::from(options.note.is_some()) * 2);
    title_lines.push(format!("**{}**", warning.heading));
    title_lines.extend(warning.lines.iter().cloned());
    if let Some(note) = options.note.as_deref().filter(|n| !n.is_empty()) {
        title_lines.push(String::new());
        title_lines.push(note.to_string());
    }
    let mut opts = Vec::with_capacity(if options.continue_here { 3 } else { 2 });
    opts.push(FORK_OPTION.to_string());
    if options.continue_here {
        opts.push(CONTINUE_OPTION.to_string());
    }
    opts.push(CANCEL_OPTION.to_string());
    HeldSessionWarningDialog { title: title_lines.join("\n"), options: opts }
}

/// The choice a selected option means; anything else (Escape, a closed dialog) cancels.
pub fn held_session_choice(option: Option<&str>) -> HeldSessionChoice {
    match option {
        Some(FORK_OPTION) => HeldSessionChoice::Fork,
        Some(CONTINUE_OPTION) => HeldSessionChoice::Continue,
        _ => HeldSessionChoice::Cancel,
    }
}

/// The warning as a focused selector: Enter on Fork forks, Enter on Cancel or Escape cancels,
/// and accelerators `f` (Fork), `h` (Continue here, when offered), and `c` (Cancel) select directly.
pub fn create_held_session_warning(
    warning: &HeldSessionWarning,
    on_choice: Box<dyn FnMut(HeldSessionChoice)>,
    options: &HeldSessionWarningOptions,
) -> HookSelector {
    let dialog = held_session_warning_dialog(warning, options);
    let cb = Rc::new(RefCell::new(on_choice));
    let cb_select = cb.clone();
    let cb_cancel = cb;
    HookSelector::new(
        &dialog.title,
        dialog.options,
        Box::new(move |option| (cb_select.borrow_mut())(held_session_choice(Some(option)))),
        Box::new(move || (cb_cancel.borrow_mut())(HeldSessionChoice::Cancel)),
        HookSelectorOptions {
            accelerator_map: vec![
                ("f".into(), FORK_OPTION.into()),
                ("h".into(), CONTINUE_OPTION.into()),
                ("c".into(), CANCEL_OPTION.into()),
            ],
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_state::{self, ThemeEnv};
    use gjc_tui::component::Component;

    fn init() {
        theme_state::configure("/nonexistent-themes", ThemeEnv { get: Rc::new(|_| None), is_macos: false });
        theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn sample_warning() -> HeldSessionWarning {
        HeldSessionWarning {
            heading: "This session is open in another process".into(),
            lines: vec![
                "Session abcd1234 is open for writing in another terminal (pid 4242).".into(),
                "Only one process can write a session at a time.".into(),
            ],
        }
    }

    #[test]
    fn dialog_copy_and_options_match_upstream() {
        let w = sample_warning();
        let d = held_session_warning_dialog(&w, &HeldSessionWarningOptions::default());
        assert_eq!(
            d.title,
            "**This session is open in another process**\nSession abcd1234 is open for writing in another terminal (pid 4242).\nOnly one process can write a session at a time."
        );
        assert_eq!(d.options, vec![FORK_OPTION, CANCEL_OPTION]);

        let d_host = held_session_warning_dialog(
            &w,
            &HeldSessionWarningOptions { continue_here: true, note: Some("The session host is mid-turn.".into()) },
        );
        assert!(d_host.title.ends_with("\n\nThe session host is mid-turn."));
        assert_eq!(d_host.options, vec![FORK_OPTION, CONTINUE_OPTION, CANCEL_OPTION]);
    }

    #[test]
    fn held_session_choice_maps_options_and_unknown_to_cancel() {
        assert_eq!(held_session_choice(Some(FORK_OPTION)), HeldSessionChoice::Fork);
        assert_eq!(held_session_choice(Some(CONTINUE_OPTION)), HeldSessionChoice::Continue);
        assert_eq!(held_session_choice(Some(CANCEL_OPTION)), HeldSessionChoice::Cancel);
        assert_eq!(held_session_choice(Some("other")), HeldSessionChoice::Cancel);
        assert_eq!(held_session_choice(None), HeldSessionChoice::Cancel);
    }

    #[test]
    fn accelerators_and_escape_dispatch_expected_choices() {
        init();
        let w = sample_warning();

        // Without continue_here, `h` is ignored while `f` forks and `c` cancels.
        let picked = Rc::new(RefCell::new(Vec::new()));
        let p = picked.clone();
        let mut sel = create_held_session_warning(&w, Box::new(move |c| p.borrow_mut().push(c)), &HeldSessionWarningOptions::default());
        sel.handle_input("h");
        assert!(picked.borrow().is_empty(), "`h` must not fire when continue_here is false");
        sel.handle_input("f");
        assert_eq!(*picked.borrow(), vec![HeldSessionChoice::Fork]);
        sel.handle_input("c");
        assert_eq!(*picked.borrow(), vec![HeldSessionChoice::Fork, HeldSessionChoice::Cancel]);
        sel.handle_input("\x1b");
        assert_eq!(*picked.borrow(), vec![HeldSessionChoice::Fork, HeldSessionChoice::Cancel, HeldSessionChoice::Cancel]);

        // With continue_here, `h` selects Continue.
        let picked2 = Rc::new(RefCell::new(Vec::new()));
        let p2 = picked2.clone();
        let mut sel2 = create_held_session_warning(
            &w,
            Box::new(move |c| p2.borrow_mut().push(c)),
            &HeldSessionWarningOptions { continue_here: true, note: None },
        );
        sel2.handle_input("h");
        assert_eq!(*picked2.borrow(), vec![HeldSessionChoice::Continue]);
    }
}
