//! 인터랙티브 TUI(원본 `modes/interactive-mode.ts`·`controllers/event-controller.ts`·`controllers/input-controller.ts`).
//!
//! 화면 순서는 원본과 같다: 시작 화면, 대화, 대기 메시지, 활동 표시줄, 상태줄, 입력창. 모델이 도는 동안 입력은 steer/follow-up 줄에
//! 서고(원본 기본 `busyPromptMode=steer`), `!cmd`는 사용자 bash로 돌며, Esc는 중단, Ctrl+C는 비우기(두 번이면 종료), Ctrl+D는 종료다.
//!
//! 슬래시 명령 실행은 `commands.rs`(진입·큐)·`cmd_session.rs`·`cmd_effort.rs`·`panels.rs`가 맡는다. 실행하는 명령: /help·/hotkeys·/theme·/clear·/new·
//! /session·/compact·/copy·/export·/move·/rename [제목](제목 없으면 숨은 모델 호출로 생성)·/effort(모델·세션·트리 선택기는 `pickers.rs`).
//!
//! 그 밖의 명령: /login·/logout(`cmd_login.rs`, `oauth_selector.rs`, `dialogs.rs`)·/goal(`cmd_goal.rs`)·/context(`cmd_context.rs`)·/btw·/btw-handoff
//! (`cmd_btw.rs`). `/plan`·`/todo`는 0.20.0 원본에서 내장 슬래시 명령이 아니라 번들 스킬이라 따로 없다.
//!
//! 이식하지 않은 것(이유): 위에 없는 슬래시 명령 실행(선택기·대화상자가 함께 필요한 나머지는 이 층에 없다), 최근 세션
//! 목록(`Session trail`은 비어 있다), LSP 상태, 훅·확장 위젯, TODO 패널, IRC 사이드바, 이미지 붙여넣기, 키 재매핑, 사용자 bash
//! 결과의 세션 영속(`host.rs`의 같은 미구현), 자동 재시도 카운트다운, 압축 뒤 대화 전체 재구성(요약 상자를 덧붙인다).

mod activity_indicator;
mod app;
mod ask_ui;
mod pty_ui;
mod chat;
mod driver;
mod cmd_effort;
mod cmd_background;
mod cmd_btw;
mod cmd_context;
mod cmd_goal;
mod cmd_login;
mod cmd_fork;
mod cmd_info;
mod cmd_session;
mod cmd_routing;
mod routing_panel;
mod cmd_notify;
mod cmd_settings;
mod cmd_ssh;
mod cmd_usage;
mod cmd_mcp;
mod cmd_extensions;
mod commands;
mod cmd_debug;
mod cmd_monitors;
mod cmd_memory;
mod cmd_pet;
mod dialogs;
mod history_ui;
mod idle_compaction;
mod irc_ledger;
mod key_actions;
mod ownership_ui;
mod palette_ui;
mod editor;
mod endpoint;
mod input;
mod model_picker;
mod model_presets;
mod oauth_selector;
mod panels;
mod pickers;
mod prompt_actions;
mod queue_ui;
mod selector;
mod cmd_tutorial;
mod shimmer;
mod cmd_fast;
mod sessions_ui;
mod transcript_turns;
mod transcript_ui;
pub(crate) mod skill_cmd;
pub(crate) mod slash;
mod slash_table;
mod status;
mod term;
mod title;
mod usage_live;

pub(crate) use title::TitleState;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gjc_core::message::Message;
use gjc_session::{Paths, Settings};
use gjc_tui::animation_scheduler::AnimationScheduler;
use gjc_tui::component::{Component, Container};
use gjc_tui::terminal::Terminal;
use gjc_tui::components::editor::{Editor, EditorBorderStyle, EditorTheme};
use gjc_tui::tui::{Tui, TuiOptions};
use gjc_ui::components::keybinding_hints::KeyDisplayContext;
use gjc_ui::components::welcome::{WelcomeComponent, WelcomeLogoMode, WelcomeOptions};
use gjc_ui::status_line::types::{GitStatus, ModelInfo};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::{self, ThemeEnv, theme};
use gjc_ui::theme_tui::{fg_fn, get_select_list_theme, get_symbol_theme};

use crate::args::Args;
use crate::print::{process_file_args, user_message};
use crate::runtime::{Runtime, Selection};
use crate::host::SteerBox;
use app::{Shared, SharedQueues, TuiPort, lock};
use chat::Chat;
use crate::host::hostcore::{Dispatch, HostCore, Run};
use app::TeePort;
use driver::{App, Flow};
use editor::{Actions, CustomEditor};
use shimmer::Mode;
use status::{StatusData, StatusLine};
use term::{SharedTerminal, supports_color_level};

/// 시작 화면이 대화·상태 영역 높이를 셀 때 한 컨테이너가 이 수보다 많은 자식을 가지면 0으로 친다(원본 `WELCOME_RESERVED_CONTAINER_CHILD_LIMIT`).
const WELCOME_RESERVED_CONTAINER_CHILD_LIMIT: usize = 8;
const COMPOSER_RIGHT_GUTTER_WIDTH: usize = 1;

enum Start {
    Prompt(Message),
    Queued(Message),
    Continuation(Message),
    /// 계획 모드 빈 실행(`quiet`이면 호스트가 `agent_start`·`agent_end`를 내지 않는다).
    Enforce(Message, bool),
    /// 원격(SDK 연결)이 연 실행: 줄에 섰던 프롬프트·steer, 다시 돌기, 알림 글로 모델을 다시 부르는 실행.
    Remote(Dispatch),
    /// `/retry`: 실패한 응답을 빼고 프롬프트 없이 다시 돈다.
    Retry,
}

pub fn run(args: Args, paths: Paths, cwd: PathBuf) -> Result<u8, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| format!("cannot start runtime: {e}"))?;
    runtime.block_on(run_async(args, paths, cwd))
}

/// `.git/HEAD`를 위로 거슬러 올라가 읽는다(원본은 `git` 호출 대신 HEAD 파일을 감시한다).
pub(super) fn git_branch(cwd: &Path) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let head = d.join(".git").join("HEAD");
        if let Ok(text) = std::fs::read_to_string(&head) {
            let text = text.trim();
            return Some(text.strip_prefix("ref: refs/heads/").map_or_else(|| text.chars().take(7).collect(), str::to_string));
        }
        dir = d.parent();
    }
    None
}

pub(super) fn git_status(cwd: &Path) -> Option<GitStatus> {
    git_branch(cwd)?;
    let out = std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(cwd).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut s = GitStatus::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let b = line.as_bytes();
        if b.len() < 2 {
            continue;
        }
        if line.starts_with("??") {
            s.untracked += 1.0;
            continue;
        }
        if b[0] != b' ' {
            s.staged += 1.0;
        }
        if b[1] != b' ' {
            s.unstaged += 1.0;
        }
    }
    Some(s)
}

fn short_container_rows(c: &Rc<RefCell<Container>>, width: usize) -> usize {
    let n = c.borrow().children.len();
    if n == 0 || n > WELCOME_RESERVED_CONTAINER_CHILD_LIMIT { 0 } else { c.borrow_mut().rendered_rows(width) }
}

async fn run_async(args: Args, paths: Paths, cwd: PathBuf) -> Result<u8, String> {
    ownership_ui::configure_terminal_surface();
    // 시작할 때의 자격 선택도 끝점을 조회해 순위를 매긴다(원본 `usageProbeMode: network`).
    gjc_session::usage_fetch::set_network(true);
    let settings = Settings::load(&paths, &cwd);
    let selection = Selection::resolve_interactive(&args, &paths, &cwd)?;
    let (file_text, file_images) = process_file_args(&args.file_args, &cwd, paths.home(), settings.get_bool("images.autoResize").unwrap_or(true))?;
    let mut backlog: VecDeque<Message> = VecDeque::new();
    let mut messages: VecDeque<String> = args.messages.iter().cloned().collect();
    if file_text.is_some() || !file_images.is_empty() {
        let mut body = file_text.unwrap_or_default();
        if let Some(first) = messages.pop_front() {
            body.push_str(&first);
        }
        backlog.push_back(user_message(body, file_images));
    }
    backlog.extend(messages.into_iter().map(|m| user_message(m, Vec::new())));

    gjc_ui::chalk::set_enabled(supports_color_level() > 0);
    theme_state::configure(paths.agent_dir().join("themes"), ThemeEnv::from_process());
    theme_state::init_theme(false, None, None, settings.get_str("theme.dark"), settings.get_str("theme.light"), true);
    gjc_tui::marked::warm_up();

    // 원본 `KeybindingsManager.create()`: `<agentDir>/keybindings.json`을 읽어 전역 바인딩 표로 설치한다(입력창·선택기·힌트가 모두 이 표를 본다).
    gjc_ui::app_keybindings::create(paths.agent_dir());

    let mut rt = Runtime::start(selection, &args, &paths, &cwd, true);
    rt.sidecar_in_background();
    // 원본 대화형은 사용량 끝점을 조회한다(`usageProbeMode: network`): 상태줄 사용량·자격 순위가 쓴다.
    if let Ok(registry) = gjc_session::ModelRegistry::load(&paths) {
        usage_live::configure(paths.agent_db(), &registry);
    }
    let queues: SharedQueues = Arc::new(std::sync::Mutex::new(SteerBox::default()));
    lock(&queues).set_modes(settings.get_str("steeringMode") == Some("all"), settings.get_str("followUpMode") == Some("all"));
    let steer = queues.clone();
    rt.set_steering(Arc::new(move || lock(&steer).take_steering()));
    let follow = queues.clone();
    rt.cfg.follow_up = Some(Arc::new(move || lock(&follow).take_follow()));

    // 상태줄 판 표기는 `--version`과 같은 원본 판(`crate::VERSION`)이다. 워크스페이스 판(0.1.0)을 쓰면 둘이 어긋난다.
    let version = crate::VERSION.to_string();
    let t0 = Instant::now();
    let clock: Rc<dyn Fn() -> u64> = Rc::new(move || t0.elapsed().as_millis() as u64);
    let dirty = Rc::new(Cell::new(false));
    let request: Rc<dyn Fn()> = {
        let d = dirty.clone();
        Rc::new(move || d.set(true))
    };
    let scheduler = Rc::new(RefCell::new(AnimationScheduler::new()));
    let busy = Rc::new(Cell::new(false));
    let home = paths.home().display().to_string();
    let cwd_text = cwd.display().to_string();

    // 컨테이너와 컴포넌트.
    let chat_container = Rc::new(RefCell::new(Container::new()));
    let pending = Rc::new(RefCell::new(Container::new()));
    let status_container = Rc::new(RefCell::new(Container::new()));
    let chat = Rc::new(RefCell::new(Chat::new(chat_container.clone(), scheduler.clone(), request.clone(), clock.clone(), &cwd_text, &home, settings.get_bool("hideThinkingBlock").unwrap_or(false))));
    chat.borrow_mut().read_result_preview = settings.get_bool("read.toolResultPreview").unwrap_or(false);
    let shared = Rc::new(Shared {
        chat,
        pending: pending.clone(),
        status: status_container.clone(),
        pending_bash: RefCell::new(Vec::new()),
        queues,
        loader: RefCell::new(None),
        retry_loader: RefCell::new(None),
        retry_countdown: Cell::new(None),
        retry_esc_stage: Cell::new(0),
        live_context_percent: Cell::new(None),
        retry_text: Rc::new(RefCell::new(None)),
        retry_gate: rt.retry_gate.clone(),
        compacting: Cell::new(false),
        chrome_idle_run: Cell::new(false),
        after_handoff: RefCell::new(None),
        transcript_replaced: Cell::new(false),
        transcript_rebuild: RefCell::new(None),
        compaction_chrome_busy: Cell::new(false),
        idle_compaction_requested: Cell::new(false),
        idle_compaction: Cell::new(None),
        compaction_queue: RefCell::new(Vec::new()),
        scheduler: scheduler.clone(),
        request: request.clone(),
        clock: clock.clone(),
        shimmer: std::cell::Cell::new(Mode::parse(settings.get_str("display.shimmer"))),
        hint: Shared::interrupt_hint(),
        busy: busy.clone(),
        queue_sig: Cell::new((0, 0)),
        transcript: Default::default(),
        sessions_dashboard: Default::default(),
        loader_clear_after_paint: Cell::new(false),
        assistant_stream_started: Cell::new(None),
        assistant_painted: Cell::new(false),
        last_agent_end: Default::default(),
        jobs_hub: RefCell::new(None),
        subs_hub: RefCell::new(None),
        cron_store: RefCell::new(None),
        jobs_rx: RefCell::new(None),
        subs_rx: RefCell::new(None),
        foreground: Cell::new(false),
        foreground_settled: Cell::new(true),
        working_base: RefCell::new(None),
        fold_announced: RefCell::new(std::collections::HashSet::new()),
        fold_scan_due: Cell::new(false),
        feed_dirty: Cell::new(false),
        activity_sig: Cell::new((usize::MAX, 0, 0, 0, 0, 0, false)),
        fold_key_at: Cell::new(None),
        steer_consume_session: RefCell::new(None),
        irc_ledger: RefCell::new(irc_ledger::IrcObservationLedger::new()),
    });
    // 활동 표시줄·상태줄 작업 칸의 장부(`activity_indicator.rs`): 세션 스코프의 JobHub·하위 에이전트 장부·크론 장부.
    shared.bind_activity(
        rt.cfg.scope.as_ref().map(|s| s.jobs().clone()),
        rt.subagent_hub(),
        rt.cfg.scope.as_ref().and_then(|s| s.extension(gjc_tools::cron::EXTENSION_KEY)).and_then(|a| a.downcast::<gjc_tools::cron::CronStore>().ok()).map(|c| (*c).clone()),
    );

    let status_data = Rc::new(RefCell::new(StatusData::default()));
    let status_line = Rc::new(RefCell::new(StatusLine::new(status_data.clone(), &version)));

    let actions: Actions = Rc::new(RefCell::new(VecDeque::new()));
    let editor_theme = EditorTheme {
        border_color: Rc::new(|s: &str| theme().fg(ThemeColor::BorderMuted, s)),
        select_list: get_select_list_theme(),
        symbols: get_symbol_theme(),
        editor_padding_x: None,
        hint_style: Some(fg_fn(ThemeColor::Dim)),
    };
    let mut inner = Editor::new(editor_theme);
    inner.set_border_visible(true);
    inner.set_border_style(EditorBorderStyle::Round);
    inner.set_closed_border_box(true);
    inner.set_prompt_gutter(None);
    inner.set_padding_x(1);
    inner.set_right_gutter_width(COMPOSER_RIGHT_GUTTER_WIDTH);
    inner.set_top_border(None);
    let show_hardware_cursor = settings.get_bool("showHardwareCursor").unwrap_or(true);
    inner.set_use_terminal_cursor(show_hardware_cursor);
    // 원본 `setHistoryStorageLoader(() => this.ensureHistoryStorage())`: 처음 기록을 쓰거나 넘길 때 `history.db`를 연다.
    inner.set_history_storage_loader(Some(history_ui::editor_loader(paths.clone(), cwd.clone())));
    // 원본 `refreshSlashCommandState`: 내장 명령 뒤에 파일 명령(`commands/*.md`·내장 `init`)을 붙인다.
    let file_commands = crate::file_commands::FileCommands::load(&paths, &cwd, &settings);
    let skill_commands = skill_cmd::resolve(crate::host::discover_skills(&paths, &cwd), settings.get_bool("skills.enableSkillCommands") != Some(false));
    // 원본 `getRegisteredCommands(builtinCommandNames)`: 내장 이름과 겹친 확장 명령은 `extension:<이름>`으로 보인다.
    let extension_commands: Vec<slash::ExtensionCommand> = rt.extensions.registered_commands(&slash::is_builtin_command_name).into_iter().map(|(name, description)| (name, description, rt.extensions.clone())).collect();
    inner.set_autocomplete_provider(Some(slash::provider(&skill_commands, &file_commands, &extension_commands, &cwd_text)));
    // 원본 `#isActionAvailable` 중 이 실행기가 가진 동작: 대기열 창은 늘 쓸 수 있고, follow-up은 모델이 돌거나 압축 중일 때만 쓸 수 있다.
    // 나머지 가용성 확인이 붙은 동작(보내기·할 일·백그라운드 접기·전사 이동 등)은 이 실행기에 기능이 없어 쓸 수 없다.
    let availability: editor::Availability = {
        let (busy, shared) = (busy.clone(), shared.clone());
        Rc::new(move |id| match id {
            "app.queue.togglePane" => true,
            // 메시지가 있어야 쓸 수 있다. 판정은 런타임을 쥔 명령 실행기(`Cmd::KeyGated`)가 한다.
            "app.transcript.browse" => true,
            "app.message.followUp" => busy.get() || shared.compacting.get(),
            // 원본: `getUserMessageViewportAnchorIds(session.messages).length > 0`. 여기서는 화면에 보이는 사용자 턴 앵커로 판정한다.
            "app.transcript.prevTurn" | "app.transcript.nextTurn" => !shared.chat.borrow().user_turn_anchor_ids().is_empty(),
            // 원본 `hasForegroundBashBackgroundRequestHandler`: 접을 수 있는 앞마당 명령이 도는 중일 때만.
            "app.tool.backgroundFold" => shared.has_foldable(),
            _ => false,
        })
    };
    let editor = Rc::new(RefCell::new(CustomEditor::new(inner, actions.clone(), busy.clone(), availability)));

    let term = SharedTerminal::new();
    let mut tui = Tui::new(Box::new(term.clone()), TuiOptions {
            stdout_is_tty: true,
            show_hardware_cursor: Some(show_hardware_cursor),
            enable_mouse: settings.get_bool("mouse.enabled").unwrap_or(false),
            copy_selection: true,
            ..Default::default()
        });

    // 원본 `#installGlobalInterruptListener`(clear 키): 도는 중의 clear 키(`app.clear`, 기본 Ctrl+C)는 포커스와 무관하게 중단 갈래로 간다.
    // 쉴 때는 포커스한 쪽이 받는다. 원본 `#installOAuthCopyListener`: 인증 주소가 떠 있으면 `app.clipboard.copyOAuthUrl`은 포커스와 무관하게
    // 주소를 복사한다(Ctrl+C·중단 키는 위저드의 취소라서 가로채지 않는다).
    {
        let (listener_actions, listener_busy) = (actions.clone(), busy.clone());
        tui.add_input_listener(Box::new(move |data| {
            if listener_busy.get() && gjc_ui::components::keybinding_matchers::matches_app_clear(data) {
                listener_actions.borrow_mut().push_back(editor::Action::InterruptBusy);
                return Some(gjc_tui::tui::InputListenerResult { consume: true, data: None });
            }
            None
        }));
        let oauth_actions = actions.clone();
        tui.add_input_listener(Box::new(move |data| {
            if !cmd_login::has_oauth_url() || data == "\x03" || gjc_ui::components::keybinding_matchers::matches_app_interrupt(data) {
                return None;
            }
            let keys = gjc_tui::keybindings::with_keybindings(|kb| kb.get_keys("app.clipboard.copyOAuthUrl"));
            if keys.iter().any(|k| gjc_tui::key_input::matches_key(data, k)) {
                oauth_actions.borrow_mut().push_back(editor::Action::CopyOAuthUrl);
                return Some(gjc_tui::tui::InputListenerResult { consume: true, data: None });
            }
            None
        }));
    }
    let editor_container = Rc::new(RefCell::new(Container::new()));
    // 시작 화면.
    let model = rt.cfg.model.clone();
    let reduced_motion = settings.get_bool("startup.skipLogoAnimation").unwrap_or(false);
    let welcome = if settings.get_bool("startup.quiet").unwrap_or(false) {
        None
    } else {
        // 원본 `#getWelcomeReservedRows`: 대화 + 보류·상태·btw 컨테이너 + 바닥 고정 영역(상태줄·입력창 컨테이너 — 선택기가 뜨면 선택기 줄도 센다).
        let (c, p, st, e) = (chat_container.clone(), pending.clone(), status_container.clone(), (status_line.clone(), editor_container.clone()));
        let btw = cmd_btw::container();
        let reserved: Rc<dyn Fn(usize) -> f64> = Rc::new(move |width| {
            let rows = short_container_rows(&c, width) + short_container_rows(&p, width) + short_container_rows(&st, width) + btw.borrow_mut().rendered_rows(width) + e.0.borrow_mut().render(width).len() + e.1.borrow_mut().rendered_rows(width);
            rows as f64
        });
        let tt = term.clone();
        let mode = match settings.get_str("startup.welcomeBannerMode") {
            Some("square") => WelcomeLogoMode::Square,
            Some("ascii") => WelcomeLogoMode::Ascii,
            _ => WelcomeLogoMode::Unicode,
        };
        let options = WelcomeOptions {
            get_viewport_rows: Some(Rc::new(move || Some(tt.0.borrow().rows() as f64))),
            get_reserved_bottom_rows: Some(reserved),
            changelog_markdown: Some(include_str!("changelog.md").to_string()),
            right_gutter_width: COMPOSER_RIGHT_GUTTER_WIDTH as f64,
            collapse_changelog: settings.get_bool("collapseChangelog").unwrap_or(false),
            build_label: if cfg!(debug_assertions) { "dev build" } else { "release build" }.to_string(),
            key_display_context: KeyDisplayContext::runtime(),
            reduced_motion,
            true_color: tui.terminal_info().true_color,
            clock: Rc::new(move || t0.elapsed().as_secs_f64() * 1000.0),
            win32: false,
        };
        Some(Rc::new(RefCell::new(WelcomeComponent::new(&version, crate::runtime::welcome_model_labels(&model).0, crate::runtime::welcome_model_labels(&model).1, Vec::new(), Vec::new(), mode, options))))
    };

    if let Some(w) = &welcome {
        tui.add_child(w.clone());
    }
    tui.add_child(chat_container.clone());
    // 원본 `setViewportAnchorComponent(chatContainer)`: 대화 컨테이너가 뷰포트 앵커 원천이다(사용자 메시지의 턴 앵커가 여기서 수집된다).
    tui.set_viewport_anchor_component(Some(chat_container.clone()));
    tui.add_child(pending.clone());
    tui.add_child(status_container.clone());
    tui.add_child(cmd_btw::container());
    tui.add_child(status_line.clone());
    editor_container.borrow_mut().add_child(editor.clone());
    // 가재 펫(원본 `petWidget = new GajaePetWidget(...); petWidget.setMode(settings.get("pet.mode"))`): 프레임 편집기와
    // 위젯을 만들어 둔다. 모드는 `App`이 선 뒤 `apply_pet_mode`로 적용한다.
    let pet = {
        let art: gjc_ui::components::pet_framed_editor::PetArtState = Rc::new(RefCell::new(None));
        let pet_editor = Rc::new(RefCell::new(gjc_ui::components::pet_framed_editor::PetFramedEditor::new(editor.clone(), tui.terminal_info().true_color, art.clone())));
        let framed: gjc_tui::component::ComponentRef = pet_editor.clone();
        let is_working = {
            let shared = shared.clone();
            Rc::new(move || shared.loader.borrow().is_some()) as Rc<dyn Fn() -> bool>
        };
        Rc::new(RefCell::new(cmd_pet::PetWidget::new(pet_editor, framed, art, editor.clone(), is_working)))
    };
    tui.add_child(editor_container.clone());
    tui.set_bottom_pinned_component(Some(status_line.clone()));
    tui.set_focus(Some(editor.clone()));
    // 원본 `main.ts`의 첫 그리기(`renderInitialMessages(undefined, { preserveExistingChat: true })`): 이어 연 세션(`-c`·`--resume`)의 대화를 그린다.
    render_initial_messages(&shared.chat, &rt);
    // 원본 `runInteractiveMode`의 시작 알림(`notifs`): 모델 레지스트리 오류(`main.ts:2810`)는 오류로 보인다.
    if let Some(error) = &rt.config_error {
        shared.chat.borrow_mut().show_error(error);
    }

    // 원본 `startDeferredMcpConfig`(main.ts): 세션(관습) MCP 자동연결 세션은 첫 화면 뒤 서버에 붙으며
    // `Connecting MCP tools…`를 보이고 정착 뒤 결과를 알린다. 정확한 파일(`--mcp-config`) 세션에는 이 안내가 없다.
    // gjcn은 시작 때 이미 붙이므로 두 안내를 순서대로 곧바로 보인다. 선언된 자동연결 서버가 없으면 관리자도 없어 아무것도 안 보인다.
    if rt.mcp_controls() == crate::runtime::McpControls::Session
        && let Some(mcp) = rt.mcp()
    {
        let mut chat = shared.chat.borrow_mut();
        chat.show_status("Connecting MCP tools…");
        let loaded = mcp.manager.tools().len();
        let connecting = mcp.manager.server_names().iter().filter(|n| mcp.manager.live_state(n) == Some(gjc_mcp::LiveState::Connecting)).count();
        if !mcp.manager.errors().is_empty() || (loaded == 0 && connecting == 0) {
            chat.show_warning(if loaded > 0 { "Some MCP tools could not be loaded." } else { "MCP tools could not be loaded." });
        } else {
            chat.show_status(&format!("{loaded} MCP tool{} connected", if loaded == 1 { "" } else { "s" }));
        }
    }
    // 원본 `openModelSelectorWithFallback`(`main.ts` 1102): 모델 없이 열었으면 시작 알림 뒤에 안내를 경고로 보이고 모델 선택기를 연다.
    let open_model_selector = match rt.startup_fallback.take() {
        Some(message) => {
            shared.chat.borrow_mut().show_warning(&message);
            true
        }
        None => false,
    };

    let thinking_level = rt.cfg.options.reasoning.map_or("off", |e| e.as_str()).to_string();
    let thinking_label = match args.thinking {
        Some(None) => "off".to_string(),
        Some(Some(e)) => e.as_str().to_string(),
        None => "inherit".to_string(),
    };
    {
        let mut d = status_data.borrow_mut();
        d.session.model = Some(ModelInfo { id: Some(model.id.clone()), name: Some(model.name.clone()), provider: model.provider.clone(), api: model.api.as_str().to_string(), base_url: model.base_url.clone(), thinking: model.thinking.is_some() });
        d.session.thinking_level = Some(thinking_level.clone());
        d.session.session_id = rt.session.as_ref().map(|s| s.session_id().to_string());
        d.context_window = model.context_window as f64;
        d.session_start_time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |t| t.as_millis() as f64);
        d.project_dir = cwd_text.clone();
        d.home_dir = home.clone();
        d.git_branch = git_branch(&cwd);
        d.git_status = git_status(&cwd);
        d.auto_compact_enabled = true;
    }

    let mut app = App {
        tui,
        term,
        shared,
        editor,
        status_data,
        welcome,
        actions,
        dirty,
        cancel: gjc_core::Cancel::new(),
        bash: None,
        bash_records: Vec::new(),
        t0,
        cwd: cwd.clone(),
        paths: paths.clone(),
        busy_queue_mode: settings.get_str("busyPromptMode") == Some("queue"),
        extensions: None,
        pending_input: None,
        pending_images: Vec::new(),
        ext_ui: None,
        ext_ops: None,
        thinking_level,
        thinking_label,
        bash_mode: false,
        bash_no_context: false,
        python_mode: false,
        last_sigint: None,
        last_escape: None,
        draft_clear: None,
        default_model_change_pending: false,
        current_session_id: rt.session.as_ref().map(|s| s.session_id().to_string()),
        branch_generation: rt.session.as_ref().map_or(0, |s| s.branch_generation()),
        interrupt_counts: std::collections::HashMap::new(),
        follow_up_claims: std::collections::HashMap::new(),
        next_welcome_tick: 0,
        welcome_animating: !reduced_motion,
        pending_recent: None,
        exiting: false,
        sel: selector::SelectorState::new(editor_container),
        queue_pane: None,
        chrome_compacting: false,
        queue_pane_events: Default::default(),
        cmds: VecDeque::new(),
        retry_requested: false,
        backgrounded: false,
        session_accent: settings.get_bool("statusLine.sessionAccent") != Some(false),
        session_name: None,
        title_slot: rt.title.slot.clone(),
        ask_ui: ask_ui::AskUi::new(),
        pty_ui: pty_ui::PtyUi::new(),
        host: None,
        inbox: None,
        shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        shutdown_exit: Arc::new(std::sync::atomic::AtomicI32::new(0)),
        git_slot: Arc::new(std::sync::Mutex::new(None)),
        api_key: args.api_key.clone(),
        pet,
        external_editor: None,
        temp_cycle_scope: None,
        palette_in_flight: false,
        file_commands,
        skill_commands,
        extension_commands,
        turns: transcript_turns::TranscriptTurns::new(),
    };
    app.set_session_name(rt.session_name());
    app.update_chrome();
    if open_model_selector {
        app.cmds.push_back(commands::Cmd::ModelSelector { temporary: false });
    }
    // 원본 `petWidget.setMode(settings.get("pet.mode"))`(interactive-mode.ts 구성 시점).
    app.apply_pet_mode(gjc_ui::components::pet_data::resolve_pet_mode(settings.get_str("pet.mode").unwrap_or("off")), true);
    // 원본 `startMemoryBackend`→`runMemoryStartup`(local 백엔드만): 표 보장·스레드 적재·phase2 시도.
    // 실패는 원본과 같이 삼킨다(원본은 logger.warn).
    if crate::memories::memory_backend_id(&settings) == "local"
        && let Some(session) = rt.session.as_ref().filter(|s| !s.is_memory())
    {
        let _ = crate::memories::run_session_startup(&app.paths, rt.cwd(), session);
    }
    app.sync_terminal_title();
    // 부트스트랩 문구(`… warming workspace\r\n\r\n> `)가 커서를 2열에 두었다. 원본은 첫 화면이 그 자리에서 시작해 머리줄이
    // 접힌 뒤 다시 그려지면서 결국 다음 줄 0열부터 화면이 놓인다. 같은 자리에 놓이도록 첫 그리기 전에 줄을 바꾼다.
    if crate::BOOTSTRAP_PRINTED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\r\n");
        let _ = out.flush();
    }
    app.tui.start();
    // Claim the initial persisted session under interactive terminal ownership; if another host
    // holds it under Enforce, offer Fork / Continue here / Cancel cleanly right on startup.
    if let Some(session) = rt.session.as_mut().filter(|s| !s.is_memory()) {
        let startup_path = session.file().to_string_lossy().into_owned();
        if let Err(refusal) = ownership_ui::attach_session_ownership(session, None).await {
            match refusal {
                gjc_session::claim_set::ClaimRefusalError::Held(_) => {
                    app.cmds.push_back(commands::Cmd::Resume {
                        path: startup_path,
                        options: pickers::ResumeOptions {
                            fork_held: false,
                            continue_here: true,
                            cancelled_status: Some(ownership_ui::TURN_REFUSAL_CANCELLED_STATUS.to_string()),
                        },
                    });
                }
                gjc_session::claim_set::ClaimRefusalError::Ownership(err) => {
                    app.shared.chat.borrow_mut().show_error(&err.operator_message);
                }
            }
        }
    }
    if let Some(w) = &app.welcome {
        let request = app.shared.request.clone();
        w.borrow_mut().play_intro(&*request);
        // 원본: 대화 기록 읽기는 표시 전용이라 입력을 막지 않게 첫 그리기 뒤에 따로 읽는다.
        let (tx, rx) = std::sync::mpsc::channel();
        let (paths, cwd) = (app.paths.clone(), rt.cwd().to_path_buf());
        std::thread::Builder::new()
            .name("gjcn-welcome-recent".into())
            .spawn(move || {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
                let _ = tx.send(pickers::welcome_recent_sessions(&paths, &cwd, now));
            })
            .ok();
        app.pending_recent = Some(rx);
    }
    app.refresh_status(&rt);

    endpoint::watch_signals(&app);
    // 원본 `session_start`: 루트 세션이 endpoint를 연다.
    app.open_endpoint(&mut rt).await;
    // 확장 `session_start`(원본 `extension-ui-controller`: 대화형은 화면이 있다).
    rt.start_extensions(true).await;
    app.extensions = Some(rt.extensions.clone());
    app.shared.chat.borrow_mut().ext_labels = rt.extensions.tools.iter().map(|t| (t.name.clone(), t.label.clone())).collect();
    if rt.extensions.active() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        rt.extensions.set_ui_sink(std::sync::Arc::new(move |event| {
            let _ = tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send(event);
        }));
        app.ext_ui = Some(rx);
        let (op_tx, op_rx) = std::sync::mpsc::channel();
        let op_tx = std::sync::Mutex::new(op_tx);
        rt.extensions.set_op_sink(Some(std::sync::Arc::new(move |op| {
            let _ = op_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send(op);
        })));
        app.ext_ops = Some(op_rx);
    }
    rt.lazy_session_flush = true;
    // 원본 `main.ts`의 자동 온보딩 제안(`shouldOfferAutomaticOnboarding`+`shouldOfferOnboarding`): 미결정이면 `/tutorial` 흐름을 연다.
    cmd_tutorial::maybe_offer(&mut app, backlog.is_empty(), args.resume.is_some() || args.resume_picker || args.continue_recent || args.fork.is_some());
    let result = main_loop(&mut app, &mut rt, backlog).await;
    rt.shutdown_extensions().await;
    // 원본 `onStop`: 온보딩 언어 선택이 미결인 채 나가면 `en`을 저장한다.
    cmd_tutorial::flush_pending_language(&app.paths);
    // 종료 순서(설계 S3-6): 실행은 이미 끊겼다 → 수락기 중단·파일 삭제 → 화면 복구.
    app.close_endpoint(&mut rt).await;
    app.tui.stop();
    let resume_id = rt.session.as_ref().filter(|s| !s.is_memory()).map(|s| s.session_id().to_string());
    if let Some(mut session) = rt.session.take() {
        ownership_ui::flush_before_leaving(&mut session, rt.lazy_session_flush);
        session.claim_set().release_all();
    }
    rt.flush();
    // 원본 `shutdown`: 세션 파일을 가진 세션이면 이어받기 안내를 stderr에 흐리게 남긴다(`--no-session`은 없다).
    if let Some(id) = resume_id {
        eprint!("\n\x1b[2mResume this session with:\x1b[22m\n\x1b[2mgjc --resume {id}\x1b[22m\n");
    }
    result.map(|()| app.shutdown_exit.load(std::sync::atomic::Ordering::Relaxed) as u8)
}

async fn main_loop(app: &mut App, rt: &mut Runtime, mut backlog: VecDeque<Message>) -> Result<(), String> {
    cmd_goal::schedule(app, rt);
    loop {
        // 원본: 모델 없이 열었으면 시작 프롬프트는 모델을 고를 때까지 미룬다(`deferredInitialMessages`).
        if rt.has_model()
            && let Some(first) = backlog.pop_front()
        {
            run_session(app, rt, Start::Prompt(first), &mut backlog, None).await;
        }
        if app.exiting {
            return Ok(());
        }
        if !backlog.is_empty() && rt.has_model() {
            continue;
        }
        while let Some(cmd) = app.cmds.pop_front() {
            let before = rt.session.as_ref().map(|s| s.session_id().to_string());
            let text = commands::exec(app, rt, cmd).await;
            app.rotate_endpoint(rt, before).await;
            if let Some(text) = text {
                let draft = driver::SubmittedDraft { text: text.clone(), images: Vec::new() };
                app.shared.chat.borrow_mut().add_user_message(&text, false);
                app.shared.chat.borrow_mut().optimistic = Some(text.clone());
                run_session(app, rt, Start::Prompt(user_message(text, Vec::new())), &mut backlog, Some(draft)).await;
            }
            if app.exiting {
                return Ok(());
            }
        }
        // 팔레트가 보낸 명령은 앞 바퀴의 입력 처리에서 큐에 들어가 위에서 다 돌았다.
        app.palette_in_flight = false;
        if let Some(m) = cmd_btw::take_pending() {
            run_session(app, rt, Start::Prompt(m), &mut backlog, None).await;
            if app.exiting {
                return Ok(());
            }
        }
        if let Some(m) = cmd_goal::take_due_continuation(app, rt) {
            run_session(app, rt, Start::Prompt(m), &mut backlog, None).await;
            if app.exiting {
                return Ok(());
            }
        }
        if std::mem::take(&mut app.retry_requested) {
            run_session(app, rt, Start::Retry, &mut backlog, None).await;
            if app.exiting {
                return Ok(());
            }
            continue;
        }
        // 쉴 때의 호스트 일: 원격 제어 반영·압축·줄에 선 원격 프롬프트(설계 S3-2·4).
        if app.host.is_some()
            && let Some(dispatch) = app.host_idle(rt).await
        {
            run_session(app, rt, Start::Remote(dispatch), &mut backlog, None).await;
            if app.exiting {
                return Ok(());
            }
            continue;
        }
        // 확장이 쉴 때 턴 없이 보낸 메시지(원본 `agent.appendMessage` + `custom_message` 엔트리): 맥락·세션에 붙이고 `display`면 보인다.
        // 쉴 때 `display`인 메시지는 원본 `#applyCustomMessageDisplay`처럼 대화 영역을 세션으로 다시 짓는다(입력창의 확장 명령 줄은 사라진다).
        let appends = rt.extensions.take_appends();
        let redisplay = rt.extensions.take_idle_display();
        if !appends.is_empty() || redisplay {
            for message in appends {
                rt.append_custom_message(message);
            }
            if redisplay {
                app.shared.chat.borrow_mut().rebuild(&rt.display_items());
            }
            continue;
        }
        // 확장 명령의 `ctx.compact`(원본 `#handleInteractiveCompact` → `executeCompaction`): `/compact`와 같은 화면으로 압축하고,
        // 실패는 대화 영역에 보이며 확장 쪽은 그대로 끝난다. 압축 대기열의 첫 입력은 새 프롬프트로 이어 간다.
        if let Some(op) = app.ext_ops.as_ref().and_then(|rx| rx.try_recv().ok()) {
            let queued = if op.op == "compact" {
                let instructions = op.args.get("instructions").and_then(serde_json::Value::as_str).filter(|i| !i.is_empty()).map(str::to_string);
                let queued = cmd_session::compact(app, rt, instructions).await;
                rt.extensions.reply_op(op.id, Ok(serde_json::json!({"usage": rt.context_usage()})));
                queued
            } else if op.op == "navigateTree" {
                // 원본 대화형 `navigateTree`는 옮기기만 하고 대화 영역은 다시 그리지 않는다.
                let target = op.args.get("targetId").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                let summarize = op.args.get("summarize").and_then(serde_json::Value::as_bool).unwrap_or(false);
                let cancel = app.cancel.clone();
                let reply = match app.drive(rt.navigate_tree(&target, summarize, None, &cancel)).await {
                    Ok(nav) => {
                        if !nav.cancelled && !nav.aborted {
                            app.bump_branch_generation(rt);
                        }
                        Ok(serde_json::json!({"cancelled": nav.cancelled, "usage": rt.context_usage()}))
                    }
                    Err(e) => Err(e),
                };
                app.refresh_status(rt);
                rt.extensions.reply_op(op.id, reply);
                None
            } else if op.op == "reload" {
                // 원본 대화형 `reload`: 다시 연 세션으로 대화 영역을 다시 짓고 `Reloaded session`을 알린다.
                let reply = match app.drive(rt.reload_session()).await {
                    Ok(reloaded) => {
                        if reloaded {
                            if let Some(s) = rt.session.as_mut() {
                                let _ = ownership_ui::attach_session_ownership(s, None).await;
                            }
                            app.sync_session_tracking(rt);
                            app.shared.irc_ledger.borrow_mut().reset(true);
                            app.shared.chat.borrow_mut().rebuild(&rt.display_items());
                            app.refresh_status(rt);
                            app.shared.chat.borrow_mut().show_status("Reloaded session");
                        }
                        Ok(serde_json::json!({"usage": rt.context_usage()}))
                    }
                    Err(e) => Err(e),
                };
                rt.extensions.reply_op(op.id, reply);
                None
            } else {
                rt.extensions.reply_op(op.id, Err(format!("{} has no AgentSession implementation.", op.op)));
                None
            };
            if let Some(text) = queued {
                let draft = driver::SubmittedDraft { text: text.clone(), images: Vec::new() };
                app.shared.chat.borrow_mut().add_user_message(&text, false);
                app.shared.chat.borrow_mut().optimistic = Some(text.clone());
                run_session(app, rt, Start::Prompt(user_message(text, Vec::new())), &mut backlog, Some(draft)).await;
                if app.exiting {
                    return Ok(());
                }
            }
            continue;
        }
        if idle_compaction::due(app) {
            if let Some(text) = idle_compaction::run(app, rt).await {
                let draft = driver::SubmittedDraft { text: text.clone(), images: Vec::new() };
                app.shared.chat.borrow_mut().add_user_message(&text, false);
                app.shared.chat.borrow_mut().optimistic = Some(text.clone());
                run_session(app, rt, Start::Prompt(user_message(text, Vec::new())), &mut backlog, Some(draft)).await;
                if app.exiting {
                    return Ok(());
                }
            }
            continue;
        }
        rt.drain_titles();
        app.title_slot = rt.title.slot.clone();
        let flow = app.pump(if app.inbox.is_some() { 10 } else { 50 }, false);
        // 쉬는 동안 끝난 사용자 bash를 다음 프롬프트보다 먼저 이력과 세션에 남긴다.
        for message in app.take_bash_records() {
            rt.record_user_bash(message);
        }
        match flow {
            Flow::Exit => return Ok(()),
            Flow::Run(text, images, draft) => {
                cmd_goal::on_user_submission();
                let mimes: Vec<&str> = images.iter().map(|i| i.mime_type.as_str()).collect();
                app.shared.chat.borrow_mut().add_user_message(&chat::with_image_markers(&text, &mimes), false);
                app.shared.chat.borrow_mut().optimistic = Some(text.clone());
                // 원본 `prompt()`: 파일 명령·프롬프트 템플릿을 펼친 글을 보낸다(화면에는 입력한 글이 먼저 선다).
                let sent = app.file_commands.expand(&text);
                run_session(app, rt, Start::Prompt(user_message(sent, images)), &mut backlog, Some(draft)).await;
                if app.exiting {
                    return Ok(());
                }
            }
            Flow::RunSkill(mut messages, draft) => {
                // 원본 `#invokeSkillCommand`(쉬는 중): 마지막이 아닌 호출은 `sendCustomMessage`로 맥락·세션에만 넣고, 마지막 호출이 실행을 연다.
                cmd_goal::on_user_submission();
                let Some(last) = messages.pop() else { continue };
                // Check ownership before recording intermediate skill prompts so a refused turn records nothing.
                if let Some(session) = rt.session.as_ref().filter(|s| !s.is_memory()) {
                    let _ = session.claim_set().reclaim_current().await;
                    if let Some(refusal) = session.claim_set().refusal().await {
                        handle_refused_session_turn(app, rt, refusal, Some(draft)).await;
                        continue;
                    }
                }
                for message in messages {
                    rt.append_custom_message(message);
                }
                run_session(app, rt, Start::Prompt(last), &mut backlog, Some(draft)).await;
                if app.exiting {
                    return Ok(());
                }
            }
            Flow::Continue => {}
        }
    }
}

/// Handle a turn refused at start due to session ownership (held by another host or lock failure):
/// remove the unpersisted optimistic bubble, hand back the composer draft (including images/skill
/// draft), and launch the Fork / Cancel held-session warning when the current session is held.
async fn handle_refused_session_turn(
    app: &mut App,
    rt: &mut Runtime,
    refusal: gjc_session::claim_set::ClaimRefusalError,
    draft: Option<driver::SubmittedDraft>,
) {
    {
        let mut chat = app.shared.chat.borrow_mut();
        chat.optimistic = None;
        chat.rebuild(&rt.display_items());
    }
    if let Some(draft) = draft {
        app.hand_back_draft(&draft.text, draft.images);
    }
    if let gjc_session::claim_set::ClaimRefusalError::Held(err) = &refusal
        && let Some(session) = rt.session.as_ref().filter(|s| !s.is_memory() && s.session_id() == err.session_id)
    {
        let path = session.file().to_string_lossy().into_owned();
        pickers::resume(
            app,
            rt,
            &path,
            pickers::ResumeOptions {
                fork_held: false,
                continue_here: false,
                cancelled_status: Some(ownership_ui::TURN_REFUSAL_CANCELLED_STATUS.to_string()),
            },
        )
        .await;
        return;
    }
    app.shared.chat.borrow_mut().show_error(&ownership_ui::refusal_message(&refusal));
}

/// 실행 하나와 그 뒤에 이어지는 것(계획 모드 빈 실행·줄에 선 입력·남은 시작 프롬프트·목표 이어가기)을 쉴 때까지 돈다.
async fn run_session(
    app: &mut App,
    rt: &mut Runtime,
    first: Start,
    backlog: &mut VecDeque<Message>,
    mut pending_draft: Option<driver::SubmittedDraft>,
) {
    // 원본 `prompt()`의 `NoModelSelectedError`: 모델 없이 보낸 입력은 화면에 선 채 오류로 끝난다(세션에 적지 않는다).
    if !rt.has_model() {
        let mut chat = app.shared.chat.borrow_mut();
        chat.optimistic = None;
        chat.show_error(&crate::model_fallback::no_model_selected());
        return;
    }
    let mut next = Some(first);
    while let Some(start) = next.take() {
        let current_draft = pending_draft.take();
        // Turn-start ownership reclaim: refuse before recording if another host now holds this session.
        if matches!(start, Start::Prompt(_) | Start::Queued(_) | Start::Retry)
            && let Some(session) = rt.session.as_ref().filter(|s| !s.is_memory())
        {
            let _ = session.claim_set().reclaim_current().await;
            if let Some(refusal) = session.claim_set().refusal().await {
                handle_refused_session_turn(app, rt, refusal, current_draft).await;
                return;
            }
        }
        app.bind_asks(&rt.asks, &rt.plan);
        app.bind_pty(&rt.pty);
        app.begin_run();
        app.title_slot = rt.title.slot.clone();
        // 시작 종류를 (실행 종류, 메시지, 원격이 정한 실행)으로 편다.
        let (kind, message, remote, quiet) = match start {
            Start::Prompt(m) => (Run::Prompt, m, None, false),
            Start::Queued(m) => (Run::Queued, m, None, false),
            Start::Continuation(m) => (Run::Goal, m, None, false),
            Start::Enforce(m, quiet) => (Run::Enforce, m, None, quiet),
            Start::Retry => (Run::Retry, user_message(String::new(), Vec::new()), None, false),
            Start::Remote(d) => (HostCore::kind(&d), HostCore::dispatch_message(&d).clone(), Some(d), false),
        };
        // 첫 입력으로 제목을 요청한다(원본은 제출 경로와 시작 입력 경로에서 부른다. 계획 모드 빈 실행·목표 이어가기는 사용자 입력이 아니고,
        // 원격 입력(`applyInjectedUserSubmission`)도 제목을 요청하지 않는다: 실측 `wire-orig.txt`에 제목 요청 도구가 없다).
        let skip_title = cmd_goal::take_skip_title();
        if remote.is_none()
            && matches!(kind, Run::Prompt | Run::Queued)
            && let Message::User(u) = &message
            && u.custom.is_none()
            && !skip_title
        {
            let text = match &u.content {
                gjc_core::message::UserContent::Text(t) => t.clone(),
                gjc_core::message::UserContent::Blocks(b) => b.iter().filter_map(|b| if let gjc_core::message::UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n"),
            };
            rt.maybe_generate_title(&app.paths, &text);
        }
        let cancel = app.cancel.clone();
        // 호스트가 있으면 이 실행을 장부에 올리고(로컬 입력은 기록 없는 실행) 호스트 포트를 화면 포트와 묶는다. 실행 동안 코어는 `app`에서 떼어 쓴다.
        let mut core = app.host.take();
        let mut port = TeePort { tui: TuiPort { shared: app.shared.clone() }, host: core.as_mut().map(HostCore::take_port) };
        let (kind, message) = match core.as_mut() {
            Some(core) => core.begin_run(rt, remote.unwrap_or_else(|| HostCore::local_dispatch(kind, message, quiet)), &cancel),
            None => (kind, message),
        };
        let plain = !matches!(kind, Run::Goal | Run::Enforce);
        let _ = app.drive(HostCore::start(kind, message, rt, &cancel, &mut port)).await;
        if let (Some(core), Some(host_port)) = (core.as_mut(), port.host.take()) {
            core.put_port(host_port);
        }
        app.end_run(rt);
        if rt.take_handed_off() {
            cmd_session::after_auto_handoff(app, rt).await;
        } else {
            cmd_session::flush_after_handoff(app, rt);
        }
        // 실행이 도는 중에 끝난 사용자 bash는 실행이 끝난 뒤 남긴다(원본 `agent_end`의 `#flushPendingBashMessages`).
        for message in app.take_bash_records() {
            rt.record_user_bash(message);
        }
        rt.drain_titles();
        app.set_session_name(rt.session_name());
        app.after_agent_end(rt);
        let cancelled = cancel.is_cancelled();
        // 호스트가 있으면 장부(`agent_end` 마무리·기록 번호·색인 활동)와 함께 이어가기·계획 모드 빈 실행을 정한다.
        let (continuation, enforce) = match core.as_mut() {
            Some(core) => {
                core.end_run(rt, &cancel, app.exiting);
                (core.take_continuation(), core.take_enforce())
            }
            None if app.exiting => (None, None),
            None => (rt.goal_after_run(cancelled, true), if plain { rt.plan_after_run(cancelled) } else { None }),
        };
        app.host = core;
        if app.exiting {
            return;
        }
        rt.flush_goal_effects(&mut port);
        rt.flush_plan_effects();
        if let Some(core) = app.host.as_mut() {
            core.sync_from_runtime(rt);
        }
        app.refresh_status(rt);
        cmd_goal::schedule(app, rt);
        next = if let Some((m, quiet)) = enforce {
            Some(Start::Enforce(m, quiet))
        } else if let Some(m) = rt.extensions.take_next_turn_trigger() {
            // 확장이 실행 중 `nextTurn`+`triggerTurn`으로 맡긴 메시지로 새 턴을 연다(원본 `#queueHiddenNextTurnMessage`의 실행 뒤 작업).
            Some(Start::Prompt(m))
        } else if let Some(m) = backlog.pop_front() {
            Some(Start::Prompt(m))
        } else if let Some(text) = app.take_queued() {
            Some(Start::Queued(user_message(text, Vec::new())))
        } else {
            continuation.map(Start::Continuation)
        };
        if next.is_none() {
            idle_compaction::arm(app, rt);
        }
    }
}

/// 원본 `renderInitialMessages`(`utils/ui-helpers.ts`): 대화를 세션의 현재 가지 메시지로 다시 짓고,
/// 파일에 압축 항목이 있으면 `Session compacted N time(s)` 상태 줄을 붙인다.
pub fn render_initial_messages(chat: &RefCell<Chat>, rt: &Runtime) {
    let mut chat = chat.borrow_mut();
    chat.rebuild(&rt.display_items());
    let count = rt.session.as_ref().map_or(0, |s| s.entries().iter().filter(|e| e.kind == "compaction").count());
    if count > 0 {
        let times = if count == 1 { "1 time".to_string() } else { format!("{count} times") };
        chat.show_status(&format!("Session compacted {times}"));
    }
}

/// Branch-filtered chat rebuild used on `/tree` navigation (`#8227`): collects the active branch's
/// entry IDs and passes them to [`Chat::rebuild_with_branch`] so off-branch IRC observations do
/// not leak into the active chat view.
pub fn render_branch_messages(
    chat: &RefCell<Chat>,
    irc_ledger: &RefCell<irc_ledger::IrcObservationLedger>,
    rt: &Runtime,
) {
    let branch_ids: std::collections::HashSet<String> = rt
        .session
        .as_ref()
        .map(|s| s.get_branch(None).into_iter().map(|e| e.id.clone()).collect())
        .unwrap_or_default();
    let ledger = irc_ledger.borrow();
    chat.borrow_mut()
        .rebuild_with_branch(&rt.display_items(), Some(&ledger), &branch_ids);
}
