//! Wave 1 upstream/dev parity tests for gjc-ui components, settings defs, keybindings, and tool renderers.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gjc_core::message::{TextContent, UserContentBlock};
use gjc_core::sanitize::strip_ansi;
use gjc_tui::component::Component;
use gjc_ui::app_keybindings::{all_keybindings, to_keybindings_config};
use gjc_ui::components::hook_input::HookInput;
use gjc_ui::components::hook_selector::{HookSelector, HookSelectorOptions, InlineInput};
use gjc_ui::components::model_selector::{
    ModelItem, ModelSelection, ModelSelector, ModelSelectorData, ScopedCatalogReader,
    is_anthropic_thinking_always_on, model_supports_thinking_off, selectable_thinking_levels,
};
use gjc_ui::components::session_held_warning::{
    CANCEL_OPTION, CONTINUE_OPTION, FORK_OPTION, HeldSessionChoice, HeldSessionWarning,
    HeldSessionWarningOptions, SESSION_HOST_WAITING_MESSAGE, create_held_session_warning,
    held_session_choice, held_session_warning_dialog,
};
use gjc_ui::components::session_selector::{
    HANDING_OVER_MESSAGE, HandOverHandler, HandoverOutcome, HeldSessionInfo, ResumeAction,
    SessionRow, SessionSelection, SessionSelectorComponent, SessionSelectorEnv,
    SessionSelectorHooks, TailInspection,
};
use gjc_ui::components::settings_selector::{
    SettingsCallbacks, SettingsRuntimeContext, SettingsSelector, ThinkingCommitOutcome,
};
use gjc_ui::components::user_message::UserMessageComponent;
use gjc_ui::settings_defs::{DefType, DefValue, SETTING_DEFS};
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_state as st;
use gjc_ui::tool_render::{RenderOptions, ToolResultView, tool_renderer};
use serde_json::json;

fn init_theme() {
    st::configure(
        "/nonexistent-themes",
        st::ThemeEnv {
            get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())),
            is_macos: false,
        },
    );
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    st::set_symbol_preset(SymbolPreset::Unicode);
    st::set_theme("red-claw", None).unwrap();
}

fn sample_row(id: &str, title: &str) -> SessionRow {
    SessionRow {
        path: format!("/tmp/{id}.jsonl"),
        id: id.to_string(),
        cwd: "/tmp/proj".to_string(),
        title: Some(title.to_string()),
        first_message: format!("first message {id}"),
        all_messages_text: format!("all text {id}"),
        modified_ms: 1_700_000_000_000.0,
        size: 1024,
        starred: false,
        recap: None,
    }
}

fn sample_env() -> SessionSelectorEnv {
    SessionSelectorEnv {
        now_ms: Rc::new(|| 1_700_000_060_000.0),
        local_date: Rc::new(|_| "11/14/2023".to_string()),
    }
}

fn sample_warning() -> HeldSessionWarning {
    HeldSessionWarning {
        heading: "This session is open in another terminal.".to_string(),
        lines: vec!["Session abc is held by pid 42.".to_string()],
    }
}

#[test]
fn hook_selector_and_hook_input_treat_bare_lf_as_newline_not_submit() {
    init_theme();

    // HookSelector inline editor: bare \n inserts newline, \r submits.
    let submitted: Rc<RefCell<Vec<String>>> = Rc::default();
    let sub_clone = submitted.clone();
    let mut sel = HookSelector::new(
        "Pick an option",
        vec!["Preset".into(), "Other".into()],
        Box::new(|_| {}),
        Box::new(|| {}),
        HookSelectorOptions {
            custom_input: Some(InlineInput {
                option_label: "Other".into(),
                on_submit: Box::new(move |val| sub_clone.borrow_mut().push(val.to_string())),
                allow_empty: false,
            }),
            ..Default::default()
        },
    );
    sel.handle_input("\x1b[B"); // Down to "Other"
    sel.handle_input("\r"); // Enter inline input mode
    sel.handle_input("a");
    sel.handle_input("\n"); // Bare LF -> newline, NOT submit
    assert!(submitted.borrow().is_empty(), "bare LF must not submit HookSelector inline editor");
    sel.handle_input("b");
    sel.handle_input("\r"); // CR -> submit
    assert_eq!(*submitted.borrow(), vec!["a\nb".to_string()]);

    // HookInput: bare \n must NOT submit, \r submits.
    let input_submitted: Rc<RefCell<Vec<String>>> = Rc::default();
    let isub = input_submitted.clone();
    let mut inp = HookInput::new(
        "Enter value",
        None,
        Box::new(move |v| isub.borrow_mut().push(v.to_string())),
        Box::new(|| {}),
    );
    inp.handle_input("h");
    inp.handle_input("i");
    inp.handle_input("\n");
    assert!(input_submitted.borrow().is_empty(), "bare LF must not submit HookInput");
    inp.handle_input("\r");
    assert_eq!(*input_submitted.borrow(), vec!["hi".to_string()]);
}

#[test]
fn session_held_warning_options_and_accelerators() {
    init_theme();
    let warning = sample_warning();

    let d_basic = held_session_warning_dialog(&warning, &HeldSessionWarningOptions::default());
    assert_eq!(d_basic.options, vec![FORK_OPTION, CANCEL_OPTION]);
    assert_eq!(
        d_basic.title,
        "**This session is open in another terminal.**\nSession abc is held by pid 42."
    );

    let d_cont = held_session_warning_dialog(
        &warning,
        &HeldSessionWarningOptions {
            continue_here: true,
            note: Some("The other host is mid-turn.".into()),
        },
    );
    assert_eq!(d_cont.options, vec![FORK_OPTION, CONTINUE_OPTION, CANCEL_OPTION]);
    assert!(d_cont.title.contains("The other host is mid-turn."));

    assert_eq!(held_session_choice(Some(FORK_OPTION)), HeldSessionChoice::Fork);
    assert_eq!(held_session_choice(Some(CONTINUE_OPTION)), HeldSessionChoice::Continue);
    assert_eq!(held_session_choice(Some(CANCEL_OPTION)), HeldSessionChoice::Cancel);
    assert_eq!(held_session_choice(None), HeldSessionChoice::Cancel);

    // Accelerators: 'h' -> Continue, 'f' -> Fork, 'c' -> Cancel.
    for (key, expected) in [
        ("h", HeldSessionChoice::Continue),
        ("f", HeldSessionChoice::Fork),
        ("c", HeldSessionChoice::Cancel),
    ] {
        let picked: Rc<Cell<Option<HeldSessionChoice>>> = Rc::new(Cell::new(None));
        let p = picked.clone();
        let mut dlg = create_held_session_warning(
            &warning,
            Box::new(move |ch| p.set(Some(ch))),
            &HeldSessionWarningOptions { continue_here: true, note: None },
        );
        dlg.handle_input(key);
        assert_eq!(picked.get(), Some(expected));
    }
}

#[test]
fn session_selector_held_warning_fork_cancel_and_confirm_before_handover() {
    init_theme();

    // 1. Held row renders `  • <marker>` and Cancel returns to browsing; Fork settles ForkHeld.
    let selections: Rc<RefCell<Vec<SessionSelection>>> = Rc::default();
    let sel_log = selections.clone();
    let mut comp = SessionSelectorComponent::new(
        vec![sample_row("s1", "Very Long Session Title For Width Check")],
        sample_env(),
        SessionSelectorHooks {
            inspector: Some(Box::new(|_| TailInspection::Terminal)),
            on_selection: Some(Box::new(move |s| sel_log.borrow_mut().push(s))),
            ..Default::default()
        },
    );
    comp.set_held_sessions(
        vec![("s1".to_string(), "in terminal".to_string())],
        Some(Box::new(|_| {
            Ok(Some(HeldSessionInfo {
                marker: "in terminal".to_string(),
                warning: sample_warning(),
                hand_over: None,
            }))
        })),
    );
    let rendered = comp.render(80).join("\n");
    let plain = strip_ansi(&rendered);
    assert!(plain.contains("in terminal"), "expected held marker in rendered list: {plain}");

    // Choose s1 -> Warning opens.
    comp.handle_input("\r");
    assert!(comp.is_showing_warning());
    assert!(!comp.is_settled());

    // Cancel ('c') -> returns to browsing, not settled.
    comp.handle_input("c");
    assert!(!comp.is_showing_warning());
    assert!(!comp.is_settled());

    // Choose s1 again and pick Fork ('f') -> settles ForkHeld.
    comp.handle_input("\r");
    assert!(comp.is_showing_warning());
    comp.handle_input("f");
    assert!(comp.is_settled());
    assert_eq!(
        *selections.borrow(),
        vec![SessionSelection::ForkHeld {
            path: "/tmp/s1.jsonl".to_string(),
            warning: sample_warning(),
        }]
    );

    // 2. Continue here: confirm-before-handover (Resumable asks Yes/No BEFORE starting handover),
    //    HandingOver ignores Esc and Ctrl+C, Refused re-opens warning with note, Closed re-inspects & settles.
    let handover_started = Rc::new(Cell::new(0usize));
    let hs = handover_started.clone();
    let inspect_calls = Rc::new(Cell::new(0usize));
    let ic = inspect_calls.clone();
    let selections2: Rc<RefCell<Vec<SessionSelection>>> = Rc::default();
    let sel_log2 = selections2.clone();
    let mut comp2 = SessionSelectorComponent::new(
        vec![sample_row("s2", "Held Resumable")],
        sample_env(),
        SessionSelectorHooks {
            inspector: Some(Box::new(move |_| {
                let n = ic.get();
                ic.set(n + 1);
                // First inspection (before handover) is Resumable; post-handover re-inspection is Terminal.
                if n == 0 || n == 1 { TailInspection::Resumable } else { TailInspection::Terminal }
            })),
            on_selection: Some(Box::new(move |s| sel_log2.borrow_mut().push(s))),
            on_handover_start: Some(Box::new(move |_, _| hs.set(hs.get() + 1))),
            ..Default::default()
        },
    );
    comp2.set_held_sessions(
        vec![("s2".to_string(), "in terminal".to_string())],
        Some(Box::new(|_| {
            Ok(Some(HeldSessionInfo {
                marker: "in terminal".to_string(),
                warning: sample_warning(),
                hand_over: Some(HandOverHandler::Async),
            }))
        })),
    );
    comp2.show_waiting_for_host();
    assert!(strip_ansi(&comp2.render(80).join("\n")).contains(SESSION_HOST_WAITING_MESSAGE));

    // Select s2 -> Warning dialog.
    comp2.handle_input("\r");
    assert!(comp2.is_showing_warning());
    // Pick Continue here ('h') -> MUST show "Resume this session?" BEFORE handover starts!
    comp2.handle_input("h");
    assert_eq!(handover_started.get(), 0, "handover must wait for resume confirmation");
    assert!(!comp2.is_handing_over());
    assert!(strip_ansi(&comp2.render(80).join("\n")).contains("Resume this session?"));

    // Confirm Yes ('y') -> enters HandingOver and fires on_handover_start.
    comp2.handle_input("y");
    assert_eq!(handover_started.get(), 1);
    assert!(comp2.is_handing_over());
    assert!(strip_ansi(&comp2.render(80).join("\n")).contains(HANDING_OVER_MESSAGE));

    // Esc and Ctrl+C MUST be ignored while handing over.
    comp2.handle_input("\x1b");
    comp2.handle_input("\x03");
    assert!(comp2.is_handing_over());
    assert!(!comp2.is_settled());

    // Refused -> re-opens held warning with refusal note.
    comp2.finish_handover(HandoverOutcome::Refused("Still running a tool.".into()));
    assert!(comp2.is_showing_warning());
    assert!(strip_ansi(&comp2.render(80).join("\n")).contains("Still running a tool."));

    // Retry Continue here -> Resumable -> Yes -> HandingOver -> Closed (re-inspects -> Terminal -> OpenIdle).
    comp2.handle_input("h");
    comp2.handle_input("y");
    assert!(comp2.is_handing_over());
    comp2.finish_handover(HandoverOutcome::Closed);
    assert!(comp2.is_settled());
    assert_eq!(
        *selections2.borrow(),
        vec![SessionSelection::Selected {
            path: "/tmp/s2.jsonl".to_string(),
            action: ResumeAction::OpenIdle,
        }]
    );
}

#[test]
fn model_selector_fable_52_plus_omits_off_and_scoped_catalog_reader_caches_once() {
    init_theme();

    // #7778: Claude Fable 5.2+ always-on thinking models never offer "off".
    assert!(is_anthropic_thinking_always_on("claude-fable-5-2"));
    assert!(is_anthropic_thinking_always_on("anthropic/claude-fable-5.2-20260501"));
    assert!(is_anthropic_thinking_always_on("claude-fable-5-3"));
    assert!(is_anthropic_thinking_always_on("claude-fable-6"));
    assert!(!is_anthropic_thinking_always_on("claude-fable-5-1"));
    assert!(!is_anthropic_thinking_always_on("claude-opus-4-7"));
    assert!(!is_anthropic_thinking_always_on("claude-sonnet-5-2"));
    assert!(!model_supports_thinking_off("claude-fable-5-2"));
    assert!(model_supports_thinking_off("claude-opus-4-7"));

    assert_eq!(
        selectable_thinking_levels("claude-fable-5-2", &["low", "medium", "high"], None),
        vec!["low", "medium", "high"]
    );
    assert_eq!(
        selectable_thinking_levels("claude-opus-4-7", &["low", "medium", "high"], None),
        vec!["off", "low", "medium", "high"]
    );

    // ModelSelector enforces omission of "off" even if caller left "off" in item.levels.
    let picked: Rc<RefCell<Vec<ModelSelection>>> = Rc::default();
    let p_clone = picked.clone();
    let fable_item = ModelItem {
        provider: "anthropic".into(),
        id: "claude-fable-5-2".into(),
        model_id: "claude-fable-5-2".into(),
        name: "Claude Fable 5.2".into(),
        selector: "anthropic/claude-fable-5-2".into(),
        reasoning_control: true,
        always_explicit: true,
        levels: vec!["off".into(), "low".into(), "medium".into(), "high".into()],
        ..Default::default()
    };
    let data = ModelSelectorData {
        items: vec![fable_item],
        canonical: vec![],
        providers: vec!["anthropic".into()],
        roles: vec![None; 6],
        role_bindings: vec!["(unset)".into(); 6],
        mru: vec![],
        top_hint: "Select model".into(),
        onboarding_hint: String::new(),
        error: None,
        empty_state: HashMap::new(),
        current: None,
        locale_compare: Ord::cmp,
        thinking_meta: Rc::new(|_, lvl| (lvl.to_string(), format!("desc {lvl}"))),
    };
    let mut selector = ModelSelector::new(
        data,
        true,
        None,
        Box::new(move |s| p_clone.borrow_mut().push(s)),
        Box::new(|| {}),
    );
    selector.handle_input("\r"); // opens thinking menu for temporary model
    let rendered = strip_ansi(&selector.render(80).join("\n"));
    assert!(!rendered.contains("off —"), "Fable 5.2 thinking menu must not offer off: {rendered}");
    assert!(rendered.contains("low —"), "Fable 5.2 thinking menu must start at low: {rendered}");
    selector.handle_input("\r"); // picks first level ("low")
    assert_eq!(picked.borrow()[0].thinking_level.as_deref(), Some("low"));

    // #7971: ScopedCatalogReader loads at most once per pass.
    let loads = Rc::new(Cell::new(0usize));
    let l = loads.clone();
    let mut reader = ScopedCatalogReader::new(move || {
        l.set(l.get() + 1);
        vec!["m1".to_string(), "m2".to_string()]
    });
    assert!(!reader.is_loaded());
    assert_eq!(reader.get(), &["m1".to_string(), "m2".to_string()]);
    assert!(reader.is_loaded());
    assert_eq!(reader.get(), &["m1".to_string(), "m2".to_string()]);
    assert_eq!(loads.get(), 1);
}

#[test]
fn settings_selector_async_thinking_commit_guards_double_submit_errors_and_cancel() {
    init_theme();

    let store = Rc::new(RefCell::new(json!({"defaultThinkingLevel": "high"})));
    let errors: Rc<RefCell<Vec<String>>> = Rc::default();
    let commit_calls: Rc<RefCell<Vec<String>>> = Rc::default();
    let render_requests = Rc::new(Cell::new(0usize));
    let (g, e, cc, rr) = (store.clone(), errors.clone(), commit_calls.clone(), render_requests.clone());

    let mut sel = SettingsSelector::new(
        SettingsRuntimeContext {
            get: Rc::new(move |p| {
                let b = g.borrow();
                b.get(p).cloned()
            }),
            available_thinking_levels: vec!["low".into(), "medium".into(), "high".into()],
            available_themes: vec!["red-claw".into()],
            available_model_profiles: vec![],
            image_protocol: false,
        },
        SettingsCallbacks {
            write: Rc::new(|_, _| Ok(())),
            on_change: Rc::new(|_, _| {}),
            on_error: Rc::new(move |msg| e.borrow_mut().push(msg.to_string())),
            on_theme_preview: Rc::new(|_| {}),
            on_theme_preview_cancel: Rc::new(|_| {}),
            on_theme_commit: Rc::new(|_, _, _| true),
            get_status_line_preview: None,
            on_cancel: Rc::new(|| {}),
        },
    );
    sel.set_thinking_commit_hook(Rc::new(move |val| {
        cc.borrow_mut().push(val.to_string());
        ThinkingCommitOutcome::Pending
    }));
    sel.set_on_render_requested(Rc::new(move || rr.set(rr.get() + 1)));

    // Switch to "model" tab (index 1) and navigate to "Thinking Level" (defaultThinkingLevel).
    sel.handle_input("\t");
    for _ in 0..4 {
        sel.handle_input("\x1b[B");
    }
    sel.handle_input("\r"); // open Thinking Level submenu
    assert!(strip_ansi(&sel.render(80).join("\n")).contains("Thinking Level"));

    // Select "low" (press Up twice from "high", then Enter).
    sel.handle_input("\x1b[A");
    sel.handle_input("\x1b[A");
    sel.handle_input("\r");
    assert!(sel.is_thinking_commit_pending());
    assert_eq!(*commit_calls.borrow(), vec!["low".to_string()]);

    // Double-submit while pending is ignored!
    sel.handle_input("\r");
    assert_eq!(commit_calls.borrow().len(), 1);

    // Failed commit reports error, clears pending guard, and keeps submenu open for retry.
    sel.finish_thinking_commit(Err("session busy".into()));
    assert!(!sel.is_thinking_commit_pending());
    assert_eq!(*errors.borrow(), vec!["session busy".to_string()]);
    assert!(strip_ansi(&sel.render(80).join("\n")).contains("No reasoning"));

    // Retry succeeds -> closes submenu and fires on_render_requested.
    sel.handle_input("\r");
    assert!(sel.is_thinking_commit_pending());
    assert_eq!(commit_calls.borrow().len(), 2);
    *store.borrow_mut() = json!({"defaultThinkingLevel": "low"});
    sel.finish_thinking_commit(Ok(()));
    assert!(!sel.is_thinking_commit_pending());
    assert_eq!(render_requests.get(), 1);
    assert!(!strip_ansi(&sel.render(80).join("\n")).contains("No reasoning"));

    // Open again, start pending commit, cancel submenu via Esc -> late Ok(()) is ignored.
    sel.handle_input("\r");
    sel.handle_input("\r");
    assert!(sel.is_thinking_commit_pending());
    sel.handle_input("\x1b"); // cancel submenu
    sel.finish_thinking_commit(Ok(()));
    assert_eq!(render_requests.get(), 1, "late completion after cancel must not fire render");
}

#[test]
fn user_message_omits_osc133_and_preserves_anchors() {
    init_theme();
    let mut comp = UserMessageComponent::new("hello **world**", false, None);
    let lines = comp.render(60);
    assert!(lines.iter().all(|l| !l.contains("\x1b]133;")));

    let mut anchored = UserMessageComponent::new("hello **world**", false, Some("e1".into()));
    let out = anchored.render_with_viewport_anchors(60);
    assert!(out.lines.iter().all(|l| !l.contains("\x1b]133;")));
    assert!(
        out.anchors.iter().any(|a| a.as_ref().is_some_and(|row| row.id == "e1")),
        "viewport anchors must be preserved after removing OSC 133 wrapper"
    );
}

#[test]
fn write_streaming_and_edit_retired_hashline_and_settings_defs_and_keybindings() {
    init_theme();
    let theme = st::theme();

    // #8217: Write streaming preview capped at 6 lines with combined footer.
    let write_r = tool_renderer("write").unwrap();
    let content_10 = (1..=10).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    let opts = RenderOptions { is_partial: true, ..Default::default() };
    let mut comp = write_r.render_call(&json!({"path": "foo.txt", "content": content_10}), &opts, &theme);
    let rendered = strip_ansi(&comp.render(80).join("\n"));
    assert!(rendered.contains("5│line 5"));
    assert!(rendered.contains("10│line 10"));
    assert!(!rendered.contains("4│line 4"), "streaming write must cap preview at 6 lines: {rendered}");
    assert!(rendered.contains("… (4 earlier lines, streaming)"), "expected combined footer: {rendered}");

    // Singular "1 earlier line, streaming" for 7-line streaming file.
    let content_7 = (1..=7).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n");
    let mut comp7 = write_r.render_call(&json!({"path": "bar.txt", "content": content_7}), &opts, &theme);
    let rendered7 = strip_ansi(&comp7.render(80).join("\n"));
    assert!(rendered7.contains("… (1 earlier line, streaming)"), "expected singular footer: {rendered7}");

    // #8103: Edit ignores retired displayErrorText override.
    let edit_r = tool_renderer("edit").unwrap();
    let err_view = ToolResultView {
        content: vec![UserContentBlock::Text(TextContent {
            text: "actual edit failure".into(),
            text_signature: None,
        })],
        details: Some(json!({"displayErrorText": "legacy hashline error"})),
        is_error: true,
    };
    let mut edit_comp = edit_r.render_result(
        &err_view,
        &RenderOptions::default(),
        &theme,
        Some(&json!({"path": "a.rs"})),
    );
    let edit_out = strip_ansi(&edit_comp.render(80).join("\n"));
    assert!(edit_out.contains("actual edit failure"));
    assert!(!edit_out.contains("legacy hashline error"));

    // Settings defs (#8103, #8037, #7160, #8197).
    let find_def = |path: &str| SETTING_DEFS.iter().find(|d| d.path == path);
    assert!(find_def("readHashLines").is_none());
    assert!(find_def("edit.hashlineAutoDropPureInsertDuplicates").is_none());
    let edit_mode = find_def("edit.mode").unwrap();
    assert_eq!(edit_mode.ty, DefType::Enum(&["auto", "apply_patch", "patch", "replace", "vim"]));
    assert!(!edit_mode.description.contains("hashline"));

    let tail = find_def("tools.bashOutputTailBytes").unwrap();
    assert_eq!(tail.tab, "tools");
    assert_eq!(tail.default, DefValue::Num(1.0));
    let head = find_def("tools.bashOutputHeadBytes").unwrap();
    assert_eq!(head.tab, "tools");
    assert_eq!(head.default, DefValue::Num(0.0));
    assert!(find_def("tools.artifactTailBytes").unwrap().description.contains("tools.bashOutputTailBytes"));
    assert!(find_def("tools.artifactHeadBytes").unwrap().description.contains("tools.bashOutputHeadBytes"));

    let DefType::Submenu(ws_opts) = find_def("providers.webSearch").unwrap().ty else {
        panic!("expected submenu for providers.webSearch");
    };
    let gemini = ws_opts.iter().find(|o| o.value == "gemini").unwrap();
    assert_eq!(gemini.description, Some("Google Search grounding via Gemini (uses Google API key or OAuth)"));
    let keenable = ws_opts.iter().find(|o| o.value == "keenable").unwrap();
    assert_eq!(keenable.label, "Keenable");
    assert_eq!(keenable.description, Some("Keyless; optional KEENABLE_API_KEY raises rate limits"));

    // App keybindings (clipboard paste description + removed copy migration).
    let all_kb = all_keybindings("linux");
    let paste = all_kb.iter().find(|k| k.id == "app.clipboard.pasteImage").unwrap();
    assert_eq!(paste.description.as_deref(), Some("Paste image or text from clipboard"));
    assert!(!all_kb.iter().any(|k| k.id == "tui.input.copy"));
    let cfg = to_keybindings_config(&json!({"copy": "ctrl+c", "submit": "enter"}), "linux");
    assert!(!cfg.iter().any(|(k, _)| k == "copy"), "legacy `copy` migration must be removed");
    assert!(cfg.iter().any(|(k, _)| k == "submit"));
}
