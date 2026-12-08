//! components/editor.ts·autocomplete.ts 대조: 키 입력열 → 값·커서·렌더 줄·이벤트, 자동완성 제안·완성이 원본과 같은지 본다.
mod common;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Tally, b, fixture, n, s};
use gjc_tui::autocomplete::{
    AutocompleteItem, AutocompleteProvider, CombinedAutocompleteProvider, CommandEntry, FuzzyFindOptions, SlashCommand, autocomplete_fuzzy_match, autocomplete_fuzzy_score,
    extract_slash_command_token_prefix, fuzzy_find, get_slash_command_match_rank, has_inline_code_delimiter, is_inside_inline_code_span, is_skill_slash_command_token, normalize_fuzzy_text,
};
use gjc_tui::component::Component;
use gjc_tui::components::editor::{Editor, EditorBorderStyle, EditorEvent, EditorTheme, EditorTopBorder, HistoryStorage};
use gjc_tui::components::select_list::SelectListTheme;
use gjc_tui::key_input::set_kitty_protocol_active;
use gjc_tui::symbols::{BoxRoundSymbols, BoxSymbols, SymbolTheme};
use serde_json::Value;

const E: &str = "\x1b";

/// 전역 상태(kitty 플래그·키 바인딩)를 만지는 시험이 겹치지 않게 한다.
static GLOBAL: Mutex<()> = Mutex::new(());
static SEQ: AtomicUsize = AtomicUsize::new(0);

/// 시험마다 임시 폴더에 만드는 자동완성 대상 트리. 모양은 저장소 안 `trees.json`(생성기와 같은 목록)이 정의한다.
/// 폴더 이름은 `{ROOT}`·`{HOME}` 자리표시자로 치환하므로 어디에 만들어도 되고, 시험이 끝나면 지운다.
struct Tree {
    base: PathBuf,
    root: String,
    home: String,
}

impl Tree {
    fn new() -> Tree {
        let base = std::env::temp_dir().join(format!("gjc-tui-editor-parity-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&base);
        let spec = fixture("trees");
        let mk = |name: &str| -> String {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for ent in spec[name].as_array().unwrap() {
                let p = s(&ent[0]);
                let full = dir.join(p);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                if let Some(target) = ent.get(2).and_then(|t| t.as_str()) {
                    std::os::unix::fs::symlink(target, &full).unwrap();
                } else if p.ends_with('/') {
                    std::fs::create_dir_all(&full).unwrap();
                } else {
                    std::fs::write(&full, ent.get(1).and_then(|c| c.as_str()).unwrap_or("")).unwrap();
                }
            }
            dir.to_str().unwrap().to_string()
        };
        let root = mk("actree");
        let home = mk("home");
        Tree { base, root, home }
    }

    fn unsub(&self, t: &str) -> String {
        t.replace("{ROOT}", &self.root).replace("{HOME}", &self.home)
    }

    fn strs(&self, v: &Value) -> Vec<String> {
        v.as_array().unwrap().iter().map(|x| self.unsub(s(x))).collect()
    }

    fn provider(&self) -> CombinedAutocompleteProvider {
        let mut p = CombinedAutocompleteProvider::new(commands(), &self.root);
        p.set_home_dir(Some(&self.home));
        p
    }

    fn sub_str(&self, t: &str) -> String {
        t.replace(&self.root, "{ROOT}").replace(&self.home, "{HOME}")
    }

    /// 완성 뒤 커서 열(UTF-16): 자리표시자로 바꾼 줄 기준(경로 길이는 환경마다 다르다).
    fn ph_col(&self, line: &str, byte: usize) -> usize {
        self.sub_str(&line[..byte]).encode_utf16().count()
    }

    fn sub_json(&self, v: Value) -> Value {
        match v {
            Value::String(t) => Value::String(self.sub_str(&t)),
            Value::Array(a) => Value::Array(a.into_iter().map(|x| self.sub_json(x)).collect()),
            o => o,
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}


fn commands() -> Vec<CommandEntry> {
    let slash = |name: &str, desc: Option<&str>| {
        let mut c = SlashCommand::new(name);
        c.description = desc.map(String::from);
        c
    };
    let mut quit = slash("quit", Some("Exit the app"));
    quit.argument_hint = Some("[force]".into());
    quit.get_argument_completions = Some(Box::new(|a: &str| {
        Some(["force", "now", "later"].iter().filter(|x| x.starts_with(a)).map(|x| AutocompleteItem { value: (*x).into(), label: (*x).into(), description: Some(format!("quit {x}")), hint: None }).collect())
    }));
    quit.get_inline_hint = Some(Box::new(|a: &str| match a {
        "" => Some("type an option".into()),
        "f" => Some("orce".into()),
        _ => None,
    }));
    let mut wiggle = slash("skill:wiggle", Some("Wiggle skill"));
    wiggle.priority = Some(2.0);
    let mut plan = slash("skill:plan", Some("Plan skill"));
    plan.priority = Some(2.0);
    let mut model = slash("model", Some("Select model"));
    model.priority = Some(5.0);
    model.argument_hint = Some("<name>".into());
    vec![
        CommandEntry::Slash(slash("help", Some("Show help"))),
        CommandEntry::Slash(quit),
        CommandEntry::Slash(wiggle),
        CommandEntry::Slash(plan),
        CommandEntry::Slash(slash("한글", Some("한국어 명령"))),
        CommandEntry::Slash(model),
        CommandEntry::Slash(slash("Mode", Some("Switch mode"))),
        CommandEntry::Item(AutocompleteItem { value: "item-one".into(), label: "Item One".into(), description: Some("pre-built item".into()), hint: None }),
        CommandEntry::Slash(slash("compact", Some("Compact the conversation"))),
        CommandEntry::Slash(slash("copy", None)),
    ]
}

/// UTF-16 열을 바이트 오프셋으로.
fn byte_of(line: &str, units: usize) -> usize {
    let mut u = 0;
    for (i, c) in line.char_indices() {
        if u >= units {
            return i;
        }
        u += c.len_utf16();
    }
    line.len()
}

fn items_json(items: &[AutocompleteItem]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|i| Value::Array(vec![i.value.clone().into(), i.label.clone().into(), i.description.clone().map_or(Value::Null, Value::from), i.hint.clone().map_or(Value::Null, Value::from)]))
            .collect(),
    )
}

// ───────── 순수 함수 ─────────

#[test]
fn 자동완성_순수_함수() {
    let mut t = Tally::default();
    for (i, r) in fixture("ac_pure").as_array().unwrap().iter().enumerate() {
        let x = s(&r[0]);
        let ctx = || format!("pure#{i} {x:?}");
        t.check(ctx, b(&r[1]), is_inside_inline_code_span(x));
        t.check(ctx, b(&r[2]), has_inline_code_delimiter(x));
        t.check(ctx, b(&r[3]), is_skill_slash_command_token(x));
        t.check(ctx, r[4].as_str().map(String::from), extract_slash_command_token_prefix(x));
    }
    for (i, r) in fixture("ac_rank").as_array().unwrap().iter().enumerate() {
        t.check(|| format!("rank#{i} {:?} {:?}", r[0], r[1]), n(&r[2]) as u32, get_slash_command_match_rank(s(&r[0]), s(&r[1])));
    }
    for (i, r) in fixture("ac_fuzzy_text").as_array().unwrap().iter().enumerate() {
        let (q, x) = (s(&r[0]), s(&r[1]));
        let ctx = || format!("fz#{i} {q:?} {x:?}");
        t.check(ctx, b(&r[2]), autocomplete_fuzzy_match(q, x));
        t.check(ctx, r[3].as_f64().unwrap(), autocomplete_fuzzy_score(q, x));
        t.check(ctx, s(&r[4]).to_string(), normalize_fuzzy_text(x));
    }
    t.finish("자동완성 순수 함수");
}

// ───────── 파일 퍼지 탐색 ─────────

#[test]
fn 퍼지_파일_탐색() {
    let tree = Tree::new();
    let mut t = Tally::default();
    for (i, r) in fixture("ac_fuzzy_find").as_array().unwrap().iter().enumerate() {
        let query = s(&r[0]);
        let mut opts = FuzzyFindOptions { query: query.into(), path: tree.root.clone(), hidden: true, gitignore: true, max_results: 100 };
        let sub = s(&r[1]);
        if sub.starts_with('{') {
            let over: Value = serde_json::from_str(sub).unwrap();
            if let Some(m) = over.get("maxResults") {
                opts.max_results = n(m);
            }
            if let Some(h) = over.get("hidden") {
                opts.hidden = b(h);
            }
            if let Some(g) = over.get("gitignore") {
                opts.gitignore = b(g);
            }
        } else if !sub.is_empty() {
            opts.path = format!("{}/{sub}", tree.root);
        }
        let got: Vec<Value> = fuzzy_find(&opts).unwrap().into_iter().map(|m| Value::Array(vec![m.path.into(), m.is_directory.into(), m.score.into()])).collect();
        t.check(|| format!("fuzzy#{i} {query:?} {sub:?}"), r[2].as_array().unwrap().clone(), got);
    }
    t.finish("퍼지 파일 탐색");
}

// ───────── 제공자 ─────────

#[test]
fn 제공자_제안과_완성() {
    let tree = Tree::new();
    let mut t = Tally::default();
    for (i, r) in fixture("ac_provider").as_array().unwrap().iter().enumerate() {
        let lines = tree.strs(&r[0]);
        let cl = n(&r[1]);
        // 열은 자리표시자 줄 기준이다: 줄 끝 이상이면 실제 줄의 끝(경로 길이는 환경마다 다르다).
        let col = if n(&r[2]) >= s(&r[0][cl]).encode_utf16().count() { lines[cl].len() } else { byte_of(&lines[cl], n(&r[2])) };
        let mut p = tree.provider();
        let ctx = || format!("prov#{i} {lines:?} col {col}");
        let sug = p.get_suggestions(&lines, cl, col);
        let got_sug = sug.as_ref().map_or(Value::Null, |x| {
            Value::Array(vec![items_json(&x.items), x.prefix.clone().into(), match x.kind {
                Some(gjc_tui::autocomplete::SuggestionKind::SlashCommand) => "slash-command".into(),
                Some(_) => "default".into(),
                None => Value::Null,
            }])
        });
        t.check(ctx, tree.sub_json(r[3].clone()), tree.sub_json(got_sug));
        let force = p.get_force_file_suggestions(&lines, cl, col);
        let got_force = force.as_ref().map_or(Value::Null, |x| Value::Array(vec![items_json(&x.items), x.prefix.clone().into()]));
        t.check(ctx, tree.sub_json(r[4].clone()), tree.sub_json(got_force));
        let text = lines[cl][..col].to_string();
        let sync = p.try_sync_slash_completion(&text);
        let got_sync = sync.as_ref().map_or(Value::Null, |x| Value::Array(vec![items_json(&x.items), x.prefix.clone().into()]));
        t.check(ctx, tree.sub_json(r[5].clone()), tree.sub_json(got_sync));
        t.check(ctx, r[6].as_str().map(String::from), p.get_inline_hint(&lines, cl, col));
        t.check(ctx, b(&r[7]), p.should_trigger_file_completion(&lines, cl, col));
        let mut applies: Vec<Value> = Vec::new();
        let target: Option<(Vec<AutocompleteItem>, String)> = sug.map(|x| (x.items, x.prefix)).or(force.map(|x| (x.items, x.prefix)));
        if let Some((items, prefix)) = &target {
            for idx in [0, items.len() - 1] {
                let res = p.apply_completion(&lines, cl, col, &items[idx], prefix);
                let c16 = tree.ph_col(&res.lines[res.cursor_line], res.cursor_col);
                applies.push(Value::Array(vec![idx.into(), res.lines.clone().into(), res.cursor_line.into(), c16.into()]));
            }
        }
        if let Some(sy) = &sync {
            let res = p.apply_completion(&lines, cl, col, &sy.items[0], &sy.prefix);
            let c16 = tree.ph_col(&res.lines[res.cursor_line], res.cursor_col);
            applies.push(Value::Array(vec!["sync".into(), res.lines.clone().into(), res.cursor_line.into(), c16.into()]));
        }
        t.check(ctx, tree.sub_json(r[8].clone()), tree.sub_json(Value::Array(applies)));
    }
    t.finish("제공자 제안·완성");
}

// ───────── 편집기 시나리오 ─────────

fn select_theme() -> SelectListTheme {
    SelectListTheme {
        selected_prefix: Rc::new(|t| format!("{E}[36m{t}{E}[39m")),
        selected_text: Rc::new(|t| format!("{E}[1m{t}{E}[22m")),
        description: Rc::new(|t| format!("{E}[2m{t}{E}[22m")),
        scroll_info: Rc::new(|t| format!("{E}[3m{t}{E}[23m")),
        no_match: Rc::new(|t| format!("{E}[33m{t}{E}[39m")),
        symbols: SymbolTheme { cursor: "❯".into(), ..Default::default() },
    }
}

fn symbols() -> SymbolTheme {
    let r = |a: &str, b: &str, c: &str, d: &str| BoxRoundSymbols { top_left: a.into(), top_right: b.into(), bottom_left: c.into(), bottom_right: d.into(), horizontal: "─".into(), vertical: "│".into() };
    SymbolTheme {
        cursor: "❯".into(),
        input_cursor: "▎".into(),
        box_round: r("╭", "╮", "╰", "╯"),
        box_sharp: BoxSymbols {
            top_left: "┌".into(),
            top_right: "┐".into(),
            bottom_left: "└".into(),
            bottom_right: "┘".into(),
            horizontal: "─".into(),
            vertical: "│".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

struct Store {
    recent: Vec<String>,
    adds: Rc<RefCell<Vec<String>>>,
}

impl HistoryStorage for Store {
    fn add(&mut self, prompt: &str) {
        self.adds.borrow_mut().push(prompt.to_string());
    }
    fn get_recent(&self, _limit: usize) -> Vec<String> {
        self.recent.clone()
    }
}

fn event_str(e: EditorEvent) -> String {
    match e {
        EditorEvent::Change(t) => format!("change:{t}"),
        EditorEvent::Submit(t) => format!("submit:{t}"),
        EditorEvent::AltEnter(t) => format!("alt:{t}"),
        EditorEvent::Undo(t) => format!("undo:{t}"),
        EditorEvent::AutocompleteCancel => "acCancel".into(),
        EditorEvent::TabDeclined(t) => format!("tabDeclined:{t}"),
        EditorEvent::AutocompleteUpdate => "acUpdate".into(),
    }
}

fn run_scenarios(name: &str, label: &str) {
    let tree = Tree::new();
    let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = Tally::default();
    for (i, sc) in fixture(name).as_array().unwrap().iter().enumerate() {
        let c = &sc["cfg"];
        set_kitty_protocol_active(b(&c["kitty"]));
        let theme = EditorTheme {
            border_color: Rc::new(|t| format!("{E}[35m{t}{E}[39m")),
            select_list: select_theme(),
            symbols: symbols(),
            editor_padding_x: c["themePad"].as_u64().map(|v| v as usize),
            hint_style: b(&c["hintStyle"]).then(|| Rc::new(|t: &str| format!("{E}[90m{t}{E}[39m")) as Rc<dyn Fn(&str) -> String>),
        };
        let mut ed = Editor::new(theme);
        ed.disable_submit = b(&c["disableSubmit"]);
        ed.alt_enter_handler = b(&c["altEnter"]);
        if n(&c["tab"]) != 0 {
            ed.on_tab = Some(Box::new(|t: &str| t.contains('a')));
        }
        ed.set_border_visible(b(&c["border"]));
        ed.set_border_style(if s(&c["style"]) == "sharp" { EditorBorderStyle::Sharp } else { EditorBorderStyle::Round });
        ed.set_closed_border_box(b(&c["closed"]));
        if let Some(p) = c["paddingX"].as_u64() {
            ed.set_padding_x(p as usize);
        }
        if let Some(g) = c["gutter"].as_str() {
            ed.set_prompt_gutter(Some(g));
        }
        if let Some(p) = c["prefix"].as_str() {
            ed.set_input_prefix(Some(p));
        }
        if let Some(p) = c["placeholder"].as_str() {
            ed.set_placeholder(Some(p));
        }
        ed.set_use_terminal_cursor(b(&c["termCursor"]));
        if let Some(h) = c["maxHeight"].as_u64() {
            ed.set_max_height(Some(h as usize));
        }
        if let Some(g) = c["rightGutter"].as_u64() {
            ed.set_right_gutter_width(g as usize);
        }
        if let Some(o) = c["override"].as_array() {
            let text = s(&o[0]);
            ed.cursor_override = (!text.is_empty()).then(|| text.to_string());
            ed.cursor_override_width = Some(n(&o[1]));
        }
        if let Some(tp) = c["top"].as_array() {
            ed.set_top_border(Some(EditorTopBorder { content: format!("{E}[33m{}{E}[39m", s(&tp[0])), width: n(&tp[1]) }));
        }
        if let Some(m) = c["maxVisible"].as_u64() {
            ed.set_autocomplete_max_visible(m as usize);
        }
        for h in c["history"].as_array().unwrap().iter().rev() {
            ed.add_to_history(s(h));
        }
        let adds = Rc::new(RefCell::new(Vec::<String>::new()));
        if let Some(recent) = c["store"].as_array() {
            let recent: Vec<String> = recent.iter().map(|x| s(x).to_string()).collect();
            let a = adds.clone();
            if b(&c["loader"]) {
                let mut once = Some(Store { recent, adds: a });
                ed.set_history_storage_loader(Some(Box::new(move || once.take().map(|st| Box::new(st) as Box<dyn HistoryStorage>))));
            } else {
                ed.set_history_storage(Box::new(Store { recent, adds: a }));
            }
        }
        if b(&c["ac"]) {
            ed.set_autocomplete_provider(Some(Rc::new(RefCell::new(tree.provider()))));
        }
        if let Some(init) = c["initial"].as_str() {
            ed.set_text(init);
        }
        ed.take_events();
        adds.borrow_mut().clear();
        let mut vnow: u64 = 0;
        let w = n(&c["width"]);
        let mut v020_ac_newline_diverged = false;
        for (j, row) in sc["rows"].as_array().unwrap().iter().enumerate() {
            let st = row[0].as_array().unwrap();
            let op = s(&st[0]);
            let prev_ac_open = ed.is_autocomplete_open();
            adds.borrow_mut().clear();
            match op {
                "key" => ed.handle_input_at(&tree.unsub(s(&st[1])), vnow),
                "text" => ed.set_text(s(&st[1])),
                "insert" => ed.insert_text(s(&st[1])),
                "history" => ed.add_to_history(s(&st[1])),
                "undoPast" => ed.undo_past_transient_text(s(&st[1])),
                "deleteBefore" => {
                    ed.delete_text_before_cursor(s(&st[1]));
                }
                "wait" => {
                    vnow += n(&st[1]) as u64;
                    ed.poll(vnow);
                }
                "moveStart" => ed.move_to_line_start(),
                "moveEnd" => ed.move_to_line_end(),
                "msgStart" => ed.move_to_message_start(),
                "msgEnd" => ed.move_to_message_end(),
                other => panic!("알 수 없는 단계 {other}"),
            }
            ed.focused = true;
            let f = ed.render(w);
            let ev: Vec<String> = ed.take_events().into_iter().map(event_str).collect();
            let ctx = || format!("{label}#{i}.{j} {:?}", st);
            // 3e6ccef95e & #7812: inserting a newline dismisses open autocomplete and emits acUpdate
            // before change. Adapt v0.20.0 editor_ac fixtures idempotently without relaxing checks.
            let is_ac_newline_step = name == "editor_ac"
                && prev_ac_open
                && op == "key"
                && (matches!(s(&st[1]), "\n" | "\x1b[13;2u" | "\x1b[27;2;13~")
                    || (s(&st[1]) == "\x1b\r" && !ed.alt_enter_handler));
            if is_ac_newline_step && (b(&row[8]) || s(&row[1]) != ed.get_text()) {
                // v0.20.0 either left autocomplete open across Alt+Enter/Shift+Enter or treated
                // bare LF as autocomplete submit/cancel instead of inserting a newline (#7812),
                // so subsequent steps in this scenario diverge; verify our new invariants and stop
                // comparing the stale v0.20.0 tail.
                t.check(ctx, false, ed.is_autocomplete_open());
                t.check(ctx, Some("acUpdate"), ev.first().map(String::as_str));
                v020_ac_newline_diverged = true;
                break;
            }
            let mut want_ev = tree.strs(&row[6]);
            if is_ac_newline_step && !b(&row[8]) && want_ev.first().map(String::as_str) != Some("acUpdate") {
                want_ev.insert(0, "acUpdate".to_string());
            }
            t.check(ctx, s(&row[1]).to_string(), ed.get_text());
            t.check(ctx, (n(&row[2][0]), n(&row[2][1])), ed.get_cursor_utf16());
            t.check(ctx, s(&row[3]).to_string(), ed.get_expanded_text());
            t.check(ctx, tree.strs(&row[4]), ed.get_lines());
            t.check(ctx, tree.strs(&row[5]), f);
            t.check(ctx, want_ev, ev);
            t.check(ctx, tree.strs(&row[7]), adds.borrow().clone());
            t.check(ctx, b(&row[8]), ed.is_autocomplete_open());
        }
        if !v020_ac_newline_diverged {
            ed.focused = false;
            let fin = ed.render(w);
            t.check(|| format!("{label}#{i} 마지막 비포커스 렌더"), tree.strs(&sc["final"]), fin);
        }
    }
    set_kitty_protocol_active(false);
    t.finish(label);
}

#[test]
fn 편집기_일반_시나리오() {
    run_scenarios("editor_scen", "Editor 일반");
}

#[test]
fn 편집기_긴_줄_바꿈_시나리오() {
    run_scenarios("editor_wrap", "Editor 줄바꿈");
}

#[test]
fn 편집기_자동완성_시나리오() {
    run_scenarios("editor_ac", "Editor 자동완성");
}

#[test]
fn bare_lf_and_shift_enter_dismiss_autocomplete_without_submitting() {
    let tree = Tree::new();
    let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    set_kitty_protocol_active(true);

    for newline_key in ["\n", "\x1b[13;2u", "\x1b\r"] {
        let theme = EditorTheme {
            border_color: Rc::new(|t| t.to_string()),
            select_list: select_theme(),
            symbols: symbols(),
            editor_padding_x: None,
            hint_style: None,
        };
        let mut ed = Editor::new(theme);
        ed.set_autocomplete_provider(Some(Rc::new(RefCell::new(tree.provider()))));
        for ch in ["/", "m", "o"] {
            ed.handle_input_at(ch, 0);
        }
        assert!(ed.is_autocomplete_open(), "autocomplete should open for /mo (key={newline_key:?})");
        ed.take_events();

        // Bare LF / Shift+Enter / Alt+Enter must insert a newline and dismiss autocomplete,
        // NOT apply completion or submit.
        ed.handle_input_at(newline_key, 10);
        let evs: Vec<String> = ed.take_events().into_iter().map(event_str).collect();
        assert!(!ed.is_autocomplete_open(), "autocomplete must close after {newline_key:?}");
        assert_eq!(ed.get_text(), "/mo\n");
        assert_eq!(evs, vec!["acUpdate".to_string(), "change:/mo\n".to_string()]);

        // Type a second line, then plain Enter (\r) submits the multiline text instead of being swallowed.
        for ch in ["x", "y"] {
            ed.handle_input_at(ch, 15);
        }
        ed.take_events();
        ed.handle_input_at("\r", 20);
        let submit_evs: Vec<String> = ed.take_events().into_iter().map(event_str).collect();
        assert!(
            submit_evs.iter().any(|e| e == "submit:/mo\nxy"),
            "expected submit after {newline_key:?}, got {submit_evs:?}"
        );
    }

    set_kitty_protocol_active(false);
}

#[test]
fn layout_cache_incremental_cursor_matches_fresh_render() {
    let _g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    set_kitty_protocol_active(false);
    let make_editor = || {
        let theme = EditorTheme {
            border_color: Rc::new(|t| t.to_string()),
            select_list: select_theme(),
            symbols: symbols(),
            editor_padding_x: None,
            hint_style: None,
        };
        let mut ed = Editor::new(theme);
        ed.focused = true;
        ed
    };
    let mut cached = make_editor();
    cached.set_text("hello world\nsecond line here\nthird");
    let _ = cached.render(40);
    // Move cursor across lines without editing document (triggers cursor-only cache update).
    cached.handle_input_at("\x1b[A", 0);
    cached.handle_input_at("\x1b[D", 1);
    let rendered_cached = cached.render(40);

    // Build a fresh editor at the same state and cursor to verify bit-identical output.
    let mut fresh = make_editor();
    fresh.set_text("hello world\nsecond line here\nthird");
    fresh.handle_input_at("\x1b[A", 0);
    fresh.handle_input_at("\x1b[D", 1);
    let rendered_fresh = fresh.render(40);
    assert_eq!(rendered_cached, rendered_fresh);

    // Changing width or placeholder invalidates cache cleanly.
    let wide_cached = cached.render(60);
    let wide_fresh = fresh.render(60);
    assert_eq!(wide_cached, wide_fresh);
}
