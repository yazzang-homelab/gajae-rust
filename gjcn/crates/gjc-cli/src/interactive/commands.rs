//! 내장 슬래시 명령 실행(원본 `slash-commands/builtin-registry.ts`의 `handleTui`와 `command-controller.ts`).
//!
//! 화면만 건드리는 명령은 `App::run_builtin`이 바로 처리하고, 실행기(`Runtime`)가 쉬어야 하는 명령은 `Cmd`로 큐에 넣어
//! 메인 루프가 `exec`로 돌린다(모델이 도는 동안 낸 명령은 그 실행이 끝난 뒤 돈다).

use gjc_tui::components::SelectItem;
use gjc_ui::theme_state;

use super::driver::{App, Flow};
use super::panels;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;

/// 실행기가 필요한 명령.
pub enum Cmd {
    /// `/clear`: 세션은 그대로, 컨텍스트만 비운다.
    Clear,
    /// `/new`: 새 세션.
    New,
    Drop,
    Progress,
    SessionDelete,
    /// `/fork` 선택기에서 고른 사용자 메시지 엔트리 id.
    Fork(String),
    ForkSelector,
    /// `/session [info]`.
    SessionInfo,
    /// `/compact [지침]`.
    Compact(Option<String>),
    /// `/handoff [초점 지침]`.
    Handoff(String),
    /// `/copy`.
    Copy,
    /// `/rename [제목]`(제목이 없으면 대화로 새로 만든다).
    Rename(String),
    /// `/export [경로]`.
    Export(String),
    /// `/move <경로>`.
    Move(String),
    /// `/effort <단계>`: 인자로 바로 바꾼다.
    Effort(String),
    /// `/effort`: 선택기를 연다(실행기의 모델이 지원하는 단계가 필요하다).
    EffortSelector,
    /// `/retry`.
    Retry,
    /// `/jobs`.
    Jobs,
    /// `/tools`.
    Tools,
    /// `/dump`.
    Dump,
    /// `/settings`: 설정 선택기를 연다.
    SettingsSelector,
    /// 설정 선택기에서 값이 바뀌었다(실행 중 부수 효과).
    SettingChange { id: String, value: serde_json::Value },
    /// 설정 선택기에서 생각 수준을 비동기 커밋한다(`#7778` `SettingsSelector::finish_thinking_commit`).
    SettingThinkingCommit(String),
    /// 선택기에서 고른 생각 수준.
    SetThinking { level: String, persist: bool },
    /// `/resume`: 세션 선택기를 연다.
    SessionSelector,
    /// 선택기에서 고른 세션을 이어받는다(파일 경로 + 점유 세션 처리 옵션).
    Resume { path: String, options: super::pickers::ResumeOptions },
    /// 여러 이미지 파일 경로를 붙여넣었을 때 첨부 여부를 묻는 확인 대화상자(`1b19bd0d7d`).
    ConfirmPastedImages { paths: Vec<String>, raw_paste: String },
    /// `/memory`(원본 `handleMemoryCommand`): 인자 문자열.
    Memory(String),
    /// `/tree`: 트리 선택기를 연다.
    TreeSelector,
    /// 단축키 `app.session.tree`·`app.session.fork`: 원본 가용성(`session.messages.length > 0`)이 거짓이면 아무것도 하지 않는다.
    KeyGated(&'static str),
    /// 실행기가 필요한 입력창 앱 동작(`key_actions.rs`): 생각 단계 순환·생각 블록 보이기·역할 모델 순환. `direct`면 팔레트에서 골라
    /// 가용성 확인 없이 처리기를 부른다(원본 `action.handler`).
    KeyAction { id: &'static str, direct: bool },
    /// 트리 선택기에서 고른 항목으로 leaf를 옮긴다.
    TreeGo(String),
    /// 세션 선택기에서 지금 세션의 별 표시를 바꿨다(열린 세션 파일에는 실행기만 쓴다).
    StarActive(bool),
    /// `/star`·`/unstar`(인자는 쓰임새 오류 판정용).
    Star { starred: bool, args: String },
    /// `/fast [on|off|status]`(`cmd_fast.rs`).
    Fast(String),
    /// `/ssh`(`cmd_ssh.rs`): 원문 전체.
    Ssh(String),
    /// `/transcript`(`transcript_ui.rs`).
    Transcript,
    /// 트리 선택기에서 항목 라벨을 바꿨다.
    TreeLabel { id: String, label: Option<String> },
    /// `/model`·Ctrl+L(`temporary`면 Alt+P): 모델 선택기를 연다.
    ModelSelector { temporary: bool },
    /// 모델 선택기에서 고른 결과를 반영한다.
    ModelApply(gjc_ui::components::model_selector::ModelSelection),
    /// 프리셋 첫 화면의 동작(적용·만들기·이름 바꾸기·지우기·스마트 라우팅).
    ModelPreset(gjc_ui::components::model_preset_landing::PresetAction),
    /// 프리셋 첫 화면에서 연 스마트 라우팅 패널을 닫았다: 첫 화면으로 돌아간다.
    ModelPresetsBack,
    /// `/login`·`/logout`과 그 선택기가 낸 일(`cmd_login.rs`).
    Auth(super::cmd_login::AuthCmd),
    /// `/goal [인자]`(`cmd_goal.rs`).
    Goal(String),
    /// `/context`(`cmd_context.rs`).
    Context,
    /// `/btw [질문]`(`cmd_btw.rs`).
    Btw(String),
    /// `/btw-handoff`.
    BtwHandoff(String),
    /// `/credential [선택자]`(`credential_selector::session_command`).
    Credential(String),
    /// `/import-session <파일> [--provider codex|claude]`(`session_import` 모듈).
    ImportSession(String),
    /// `/provider [status|help|login|add]`(`crate::provider_cmd` + 아래 `provider_exec`).
    Provider(String),
    /// `/routing [on|off|status]`(`cmd_routing.rs`).
    Routing(String),
    /// `/contribute-pr [지침]`(`crate::contribution_prep`).
    ContributePr(String),
    /// `/aside [exec|repl|mcp|account|help|<prompt>]`(`crate::aside`).
    Aside(String),
    /// `/notify [on|off|status|health|test|recovery|setup]`(`cmd_notify.rs` + `crate::notify`).
    Notify(String),
    /// `/usage [check]`(`cmd_usage.rs`).
    Usage(String),
    /// `/mcp [status|list|…]`(`cmd_mcp.rs`): 인자 문자열을 옮긴다.
    Mcp(String),
    /// `/debug` 선택기 항목 가운데 실행기·비동기 확인이 필요한 것(`cmd_debug.rs`).
    Debug(super::cmd_debug::DebugCmd),
    /// `/tutorial`(`cmd_tutorial.rs`): 프리크션리스 온보딩을 연다.
    Tutorial,
    /// 온보딩 언어 선택이 끝났다(저장할 언어 코드; 취소는 "en").
    TutorialLanguage(String),
    /// 온보딩 Analyze: 루트 존재 스냅샷을 읽어 프로필을 파생한다.
    TutorialAnalyze { roots: std::rc::Rc<Vec<super::cmd_tutorial::RootPresence>>, os_locale: std::rc::Rc<str>, preferred: std::rc::Rc<str> },
    /// 온보딩 preview의 apply(hook 확인 → 도움말 → 완료 기록).
    TutorialApply { profile: super::cmd_tutorial::OnboardingProfile, os_locale: std::rc::Rc<str>, preferred: std::rc::Rc<str> },
    /// 온보딩 skip(언어는 상태 문구용).
    TutorialSkip(String),
    /// `/monitors`와 `app.jobs.open`(Alt+J) 키: monitor·cron·뒤로 넘긴 작업 오버레이(`cmd_monitors.rs`).
    Monitors,
}

impl App {
    /// 내장 명령 하나를 실행한다(`canon`은 별칭을 푼 이름).
    pub(super) fn run_builtin(&mut self, canon: &str, args: &str) -> Flow {
        match canon {
            "help" => panels::show_markdown_panel(&mut self.shared.chat.borrow_mut(), "GJC Help", &panels::build_help_markdown()),
            "hotkeys" => panels::show_markdown_panel(&mut self.shared.chat.borrow_mut(), "Keyboard Shortcuts", &panels::build_hotkeys_markdown()),
            "theme" => self.cmd_theme(args),
            "clear" => self.cmds.push_back(Cmd::Clear),
            "drop" => self.cmds.push_back(Cmd::Drop),
            "fork" => self.cmds.push_back(Cmd::ForkSelector),
            "new" => self.cmds.push_back(Cmd::New),
            "session" => match args.trim().to_lowercase().as_str() {
                "delete" => self.cmds.push_back(Cmd::SessionDelete),
                _ => self.cmds.push_back(Cmd::SessionInfo),
            },
            "compact" => self.cmds.push_back(Cmd::Compact((!args.is_empty()).then(|| args.to_string()))),
            "handoff" => self.cmds.push_back(Cmd::Handoff(args.to_string())),
            "copy" => {
                if args.trim().is_empty() {
                    self.cmds.push_back(Cmd::Copy);
                } else {
                    self.shared.chat.borrow_mut().show_error("Usage: /copy");
                }
            }
            "rename" => {
                self.cmds.push_back(Cmd::Rename(args.to_string()));
            }
            "export" => self.cmds.push_back(Cmd::Export(args.to_string())),
            "move" => {
                if args.trim().is_empty() {
                    self.shared.chat.borrow_mut().show_error("Usage: /move <path>");
                } else {
                    self.cmds.push_back(Cmd::Move(args.to_string()));
                }
            }
            "fast" => self.cmds.push_back(Cmd::Fast(args.to_string())),
            "ssh" => self.cmds.push_back(Cmd::Ssh(if args.is_empty() { "/ssh".to_string() } else { format!("/ssh {args}") })),
            "transcript" => self.cmds.push_back(Cmd::Transcript),
            "background" => self.handle_background_command(),
            "sessions" => self.show_sessions_dashboard(),
            "extensions" => self.show_customization_dashboard(),
            "credential" => self.cmds.push_back(Cmd::Credential(args.to_string())),
            "star" | "unstar" => self.cmds.push_back(Cmd::Star { starred: canon == "star", args: args.to_string() }),
            "progress" => self.cmds.push_back(Cmd::Progress),
            "changelog" => super::cmd_info::changelog(self, args),
            "retry" => self.cmds.push_back(Cmd::Retry),
            "jobs" => self.cmds.push_back(Cmd::Jobs),
            "monitors" => self.cmds.push_back(Cmd::Monitors),
            "tools" => self.cmds.push_back(Cmd::Tools),
            "dump" => self.cmds.push_back(Cmd::Dump),
            "settings" => self.cmds.push_back(Cmd::SettingsSelector),
            "language" => super::cmd_settings::language(self, args),
            "model" => self.cmds.push_back(Cmd::ModelSelector { temporary: false }),
            "resume" => self.cmds.push_back(Cmd::SessionSelector),
            "tree" => self.cmds.push_back(Cmd::TreeSelector),
            "btw-handoff" => self.cmds.push_back(Cmd::BtwHandoff(args.to_string())),
            "btw" => self.cmds.push_back(Cmd::Btw(args.to_string())),
            "context" => self.cmds.push_back(Cmd::Context),
            "goal" => self.cmds.push_back(Cmd::Goal(args.to_string())),
            "import-session" => self.cmds.push_back(Cmd::ImportSession(args.to_string())),
            "provider" => self.cmds.push_back(Cmd::Provider(args.to_string())),
            "routing" => self.cmds.push_back(Cmd::Routing(args.to_string())),
            "contribute-pr" => self.cmds.push_back(Cmd::ContributePr(args.to_string())),
            "aside" => self.cmds.push_back(Cmd::Aside(args.to_string())),
            "notify" => self.cmds.push_back(Cmd::Notify(args.to_string())),
            "usage" => self.cmds.push_back(Cmd::Usage(args.to_string())),
            "mcp" => self.cmds.push_back(Cmd::Mcp(args.to_string())),
            "tutorial" => self.cmds.push_back(Cmd::Tutorial),
            "debug" => self.show_debug_selector(),
            "login" => self.cmd_login(args),
            "logout" => self.cmd_logout(args),
            "effort" => self.cmds.push_back(if args.trim().is_empty() { Cmd::EffortSelector } else { Cmd::Effort(args.trim().to_string()) }),
            "pet" => super::cmd_pet::pet(self, args),
            "memory" => self.cmds.push_back(Cmd::Memory(args.to_string())),
            _ => self.shared.chat.borrow_mut().show_warning(&format!("/{canon} is not available in this build")),
        }
        Flow::Continue
    }

    fn refresh_theme_ui(&mut self) {
        self.tui.invalidate();
        self.dirty.set(true);
    }

    /// 원본 `/theme [이름]`(`builtin-registry.ts` 1063)과 `showThemeSelector`(`selector-controller.ts` 1183).
    fn cmd_theme(&mut self, args: &str) {
        let themes_dir = self.paths.agent_dir().join("themes");
        let available = gjc_ui::theme::get_available_themes(&themes_dir);
        let name = args.trim();
        if name.is_empty() {
            self.show_theme_selector(available);
            return;
        }
        if !available.iter().any(|t| t == name) {
            self.shared.chat.borrow_mut().show_error(&format!("Unknown theme \"{name}\". Available themes: {}", available.join(", ")));
            return;
        }
        let path = theme_state::get_detected_theme_settings_path();
        if let Err(e) = gjc_session::settings_write::set_global(&self.paths, path, serde_json::json!(name)) {
            self.shared.chat.borrow_mut().show_error(&e);
            return;
        }
        let result = theme_state::set_theme(name, None);
        self.refresh_theme_ui();
        match result {
            Ok(()) => self.shared.chat.borrow_mut().show_status(&format!("Theme changed to {name}")),
            Err(e) => self.shared.chat.borrow_mut().show_error(&format!("Failed to load theme \"{name}\": {e}\nFell back to dark theme.")),
        }
    }

    fn show_theme_selector(&mut self, available: Vec<String>) {
        let initial = theme_state::get_current_theme_name().unwrap_or_else(|| "red-claw".to_string());
        let items: Vec<SelectItem> = available.iter().map(|n| SelectItem { value: n.clone(), label: n.clone(), description: (*n == initial).then(|| "(current)".to_string()), ..Default::default() }).collect();
        let selected = initial.clone();
        self.open_framed_select(
            Some("Select theme"),
            &items,
            10,
            Some(&selected),
            Box::new(move |app, ev| match ev {
                SelectorEvent::Preview(name) => {
                    if let Err(e) = theme_state::preview_theme(&name) {
                        app.shared.chat.borrow_mut().show_error(&format!("Failed to preview theme: {e}"));
                    }
                    app.refresh_theme_ui();
                }
                SelectorEvent::Cancel => {
                    if let Err(e) = theme_state::restore_theme_preview(&initial) {
                        app.shared.chat.borrow_mut().show_error(&format!("Failed to restore theme preview: {e}"));
                    }
                    app.refresh_theme_ui();
                    app.close_selector();
                }
                SelectorEvent::Select(name) => {
                    let path = theme_state::get_detected_theme_settings_path();
                    if let Err(e) = gjc_session::settings_write::set_global(&app.paths, path, serde_json::json!(name)) {
                        app.shared.chat.borrow_mut().show_error(&e);
                        let _ = theme_state::restore_theme_preview(&initial);
                        app.refresh_theme_ui();
                        app.close_selector();
                        return;
                    }
                    if let Err(e) = theme_state::restore_theme_preview(&name) {
                        app.shared.chat.borrow_mut().show_error(&format!("Failed to apply theme: {e}"));
                    }
                    app.refresh_theme_ui();
                    app.close_selector();
                }
            }),
        );
    }
}

/// 큐에 쌓인 명령을 하나 돌린다. 돌려준 글이 있으면 메인 루프가 그 프롬프트로 실행을 연다(압축 중에 줄 선 입력).
pub async fn exec(app: &mut App, rt: &mut Runtime, cmd: Cmd) -> Option<String> {
    match cmd {
        Cmd::Clear => super::cmd_session::clear(app, rt),
        Cmd::New => super::cmd_session::new_session(app, rt).await,
        Cmd::Progress => super::cmd_info::progress(app, rt),
        Cmd::Drop => super::cmd_session::drop_session(app, rt).await,
        Cmd::SessionDelete => super::cmd_session::session_delete(app, rt).await,
        Cmd::ForkSelector => app.show_fork_selector(rt),
        Cmd::Fork(id) => super::cmd_fork::fork(app, rt, &id).await,
        Cmd::SessionInfo => super::cmd_session::session_info(app, rt),
        Cmd::Compact(instructions) => return super::cmd_session::compact(app, rt, instructions).await,
        Cmd::Handoff(args) => super::cmd_session::handoff(app, rt, &args).await,
        Cmd::Rename(title) => super::cmd_session::rename(app, rt, &title).await,
        Cmd::Copy => super::cmd_session::copy(app, rt),
        Cmd::Export(arg) => super::cmd_session::export(app, rt, &arg),
        Cmd::Move(path) => super::cmd_session::move_session(app, rt, &path),
        Cmd::Effort(arg) => super::cmd_effort::effort(app, rt, &arg),
        Cmd::EffortSelector => super::cmd_effort::selector(app, rt),
        Cmd::Memory(args) => super::cmd_memory::memory(app, rt, &args),
        Cmd::Retry => super::cmd_info::retry(app, rt),
        Cmd::Jobs => super::cmd_info::jobs(app, rt),
        Cmd::Monitors => super::cmd_monitors::monitors(app, rt),
        Cmd::Tools => super::cmd_info::tools(app, rt),
        Cmd::Dump => super::cmd_info::dump(app, rt),
        Cmd::SettingsSelector => super::cmd_settings::open(app, rt),
        Cmd::SettingChange { id, value } => super::cmd_settings::apply(app, rt, &id, &value),
        Cmd::SettingThinkingCommit(level) => super::cmd_settings::commit_thinking(app, rt, &level),
        Cmd::SetThinking { level, persist } => super::cmd_effort::set_thinking(app, rt, &level, persist),
        Cmd::SessionSelector => app.show_session_selector(rt),
        Cmd::Resume { path, options } => super::pickers::resume(app, rt, &path, options).await,
        Cmd::ConfirmPastedImages { paths, raw_paste } => app.confirm_pasted_images(paths, raw_paste).await,
        Cmd::TreeSelector => app.show_tree_selector(rt),
        Cmd::KeyGated(_) if rt.history().is_empty() => {}
        Cmd::KeyGated("app.session.fork") => app.show_fork_selector(rt),
        Cmd::KeyGated("app.transcript.browse") => app.show_transcript_viewer(rt),
        Cmd::KeyGated(_) => app.show_tree_selector(rt),
        Cmd::KeyAction { id, direct } => super::key_actions::exec(app, rt, id, direct),
        Cmd::TreeGo(id) => super::pickers::tree_go(app, rt, &id).await,
        Cmd::ModelSelector { temporary } => super::model_picker::open(app, rt, temporary),
        Cmd::BtwHandoff(args) => super::cmd_btw::handoff(app, &args),
        Cmd::Btw(args) => super::cmd_btw::start(app, rt, &args),
        Cmd::Context => super::cmd_context::context(app, rt).await,
        Cmd::Goal(args) => return super::cmd_goal::handle(app, rt, &args).await,
        Cmd::Auth(cmd) => super::cmd_login::exec(app, cmd).await,
        Cmd::ModelApply(selection) => super::model_picker::apply(app, rt, selection),
        Cmd::ModelPreset(action) => super::model_picker::preset_action(app, rt, action).await,
        Cmd::ModelPresetsBack => super::model_picker::open_presets_at_smart_routing(app, rt),
        Cmd::StarActive(starred) => super::pickers::star_active(app, rt, starred),
        Cmd::Star { starred, args } => super::pickers::star_command(app, rt, starred, &args),
        Cmd::Fast(args) => super::cmd_fast::fast(app, rt, &args),
        Cmd::Ssh(text) => super::cmd_ssh::ssh(app, rt, &text),
        Cmd::Usage(args) => super::cmd_usage::usage(app, rt, &args),
        Cmd::Transcript => app.show_transcript_viewer(rt),
        Cmd::Credential(args) => {
            // 원본 `handleTui`: 결과(오류 포함)를 상태 줄에 띄우고 상태 표시줄을 새로 그린다.
            let text = match gjc_session::ModelRegistry::load(&app.paths) {
                Ok(registry) => crate::credential_selector::session_command(&registry, &args, Some(&rt.cfg.model.provider), rt.runtime_key_provider()),
                Err(e) => e.to_string(),
            };
            app.shared.chat.borrow_mut().show_status(&text);
            app.refresh_status(rt);
        }
        Cmd::TreeLabel { id, label } => super::pickers::tree_label(app, rt, &id, label.as_deref()),
        Cmd::ImportSession(args) => {
            // 원본은 `handleTui`가 없어 `handle`로 어댑트된다: `runtime.output`가 `ctx.showStatus`이므로
            // 성공 요약도 오류 문구도 같은 상태 줄로 나간다(원본은 streaming 중이면 거절하지만
            // 여기선 실행기가 쉴 때만 큐가 돌아 이미 그 조건을 만족한다).
            let text = match crate::session_import::run_session_import_command(&args, &app.paths, rt.cwd()) {
                crate::session_import::ImportOutcome::Imported(result) => crate::session_import::format_import_summary(&result),
                crate::session_import::ImportOutcome::Error(message) => message,
            };
            app.shared.chat.borrow_mut().show_status(&text);
        }
        Cmd::Provider(args) => provider_exec(app, rt, &args).await,
        Cmd::Routing(args) => super::cmd_routing::routing(app, rt, &args),
        Cmd::ContributePr(args) => contribute_pr(app, rt, &args),
        Cmd::Aside(args) => {
            // 원본은 `handle`만 있어 `runtime.output`(= 상태 줄)으로 낸다. CLI 실행(최대 10분)은 막는 일이라 따로 스레드에서 기다린다.
            let (home, cwd) = (app.paths.home().to_path_buf(), rt.cwd().to_path_buf());
            let (text, _) = tokio::task::spawn_blocking(move || crate::aside::handle(&args, &cwd, &home)).await.unwrap_or_else(|e| (format!("Aside CLI failed: {e}"), None));
            app.shared.chat.borrow_mut().show_status(&text);
        }
        Cmd::Notify(args) => super::cmd_notify::notify_cmd(app, rt, &args),
        // `/mcp`: 프롬프트로 돌릴 입력(제어 면이 없을 때)을 `Some`으로 돌려줄 수 있다.
        Cmd::Mcp(args) => return super::cmd_mcp::mcp(app, rt, &args).await,
        Cmd::Debug(action) => super::cmd_debug::exec(app, rt, action).await,
        Cmd::Tutorial => super::cmd_tutorial::tutorial(app, rt).await,
        Cmd::TutorialLanguage(language) => super::cmd_tutorial::after_language(app, rt, &language).await,
        Cmd::TutorialAnalyze { roots, os_locale, preferred } => super::cmd_tutorial::analyze(app, rt, roots, os_locale, preferred).await,
        Cmd::TutorialApply { profile, os_locale, preferred } => super::cmd_tutorial::apply(app, rt, profile, os_locale, preferred).await,
        Cmd::TutorialSkip(language) => super::cmd_tutorial::skip(app, rt, &language).await,
    }
    None
}

/// `/provider [status|help|login|add]`의 `handleTui` 이식(원본 `builtin-registry.ts` 2093~).
/// `runtime.output`는 `ctx.showStatus`, `runtime.usage`는 `ctx.showError`에 맞춘다.
async fn provider_exec(app: &mut App, rt: &mut Runtime, args: &str) {
    use crate::provider_cmd as pc;
    let args = args.trim();
    if args.is_empty() {
        provider_onboarding(app);
        return;
    }
    if args == "status" {
        let env = gjc_session::CredentialEnv::from_paths(&app.paths);
        let text = pc::build_status_text(&app.paths, &env, rt.runtime_key_provider());
        app.shared.chat.borrow_mut().show_status(&text);
        return;
    }
    if args == "help" {
        app.shared
            .chat
            .borrow_mut()
            .show_status(&pc::provider_setup_usage());
        return;
    }
    if args == "login" || args.starts_with("login ") {
        // 원본은 `showOAuthSelector("login", providerId)`로 곧바로 넘긴다.
        let provider = args["login".len()..].trim();
        app.cmds
            .push_back(Cmd::Auth(super::cmd_login::AuthCmd::Show {
                mode: super::oauth_selector::Mode::Login,
                provider: (!provider.is_empty()).then(|| provider.to_string()),
                manual_code: false,
            }));
        return;
    }
    if let Some(rest) = args.strip_prefix("add ") {
        let parsed = pc::parse_setup_args(rest);
        let result = if parsed.rejected_raw_api_key {
            Err(
                "Provider setup rejects raw --api-key values; use --api-key-env <ENV> instead."
                    .to_string(),
            )
        } else {
            let input = pc::AddInput {
                compatibility: parsed.compat,
                preset: parsed.preset,
                provider_id: parsed.provider,
                base_url: parsed.base_url,
                api_key_env: parsed.api_key_env,
                models: parsed.models,
                force: parsed.force,
                discover: parsed.discover,
                models_path: None,
            };
            let paths = app.paths.clone();
            let env = gjc_session::CredentialEnv::from_paths(&app.paths);
            // 파일 잠금·YAML 쓰기·`--discover` HTTP 탐침은 동기라 블로킹 풀에 맡긴다.
            match tokio::task::spawn_blocking(move || {
                pc::add_api_compatible_provider(&input, &paths, &env)
            })
            .await
            {
                Ok(r) => r,
                Err(e) => Err(format!("Provider setup task failed: {e}")),
            }
        };
        match result {
            Ok(result) => {
                // 원본 `reloadAndRefreshDiscoveryCatalog`: 프리셋 아닌 디스커버리 공급자만
                // 온라인 새로 고침을 시도하고 실패하면 회복 힌트를 붙인다.
                let hint = if result.discovery_enabled && result.preset.is_none() {
                    let result2 = result.clone();
                    let env = gjc_session::CredentialEnv::from_paths(&app.paths);
                    tokio::task::spawn_blocking(move || pc::discovery_recovery_hint(&result2, &env))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let text = match hint {
                    Some(h) => format!("{}\n{h}", pc::format_setup_result(&result)),
                    None => pc::format_setup_result(&result),
                };
                app.shared.chat.borrow_mut().show_status(&text);
            }
            Err(e) => app
                .shared
                .chat
                .borrow_mut()
                .show_error(&format!("Provider setup failed: {e}")),
        }
        return;
    }
    // 그 밖의 인자는 쓰임새로 돌린다(원본 `handleTui`의 마지막 갈래).
    app.shared
        .chat
        .borrow_mut()
        .show_status(&pc::provider_setup_usage());
}

/// 원본 `showProviderOnboarding`(`selector-controller.ts` 564 + `provider-onboarding-selector.ts`의
/// 제목·네 항목·설명). 대화형 마법사(`showCustomProviderWizard`)와 자격 가져오기(`credential-import`)는
/// 이 재구현에 없어 그 선택지는 `api-guide`와 같은 명령 안내/불가 안내를 띄운다(머리말 참고).
fn provider_onboarding(app: &mut App) {
    let events = app.selector_events();
    let (e_sel, e_cancel) = (events.clone(), events);
    let selector = gjc_ui::components::provider_onboarding_selector::ProviderOnboardingSelector::new(
        crate::model_fallback::onboarding_guidance(),
        Box::new(move |v| e_sel.borrow_mut().push_back(SelectorEvent::Select(v.to_string()))),
        Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
    );
    let component: gjc_tui::component::ComponentRef = std::rc::Rc::new(std::cell::RefCell::new(selector));
    app.open_selector(
        component.clone(),
        component,
        Box::new(move |app, event| match event {
            SelectorEvent::Select(value) => {
                app.close_selector();
                match value.as_str() {
                    "oauth-login" => {
                        app.cmds
                            .push_back(Cmd::Auth(super::cmd_login::AuthCmd::Show {
                                mode: super::oauth_selector::Mode::Login,
                                provider: None,
                                manual_code: false,
                            }))
                    }
                    "import-credentials" => app
                        .shared
                        .chat
                        .borrow_mut()
                        .show_status("Credential import is not available in this build."),
                    // "custom-provider-wizard"·"api-guide": 마법사가 없어 명령 안내를 띄운다.
                    _ => app
                        .shared
                        .chat
                        .borrow_mut()
                        .show_status(&crate::provider_cmd::onboarding_guide()),
                }
            }
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Preview(_) => {}
        }),
    );
}

/// 원본 `handleContributionPrepCommand`(`command-controller.ts` 1808): 산출물을 쓰고 상태 줄과 완료 표시를 단다.
fn contribute_pr(app: &mut App, rt: &Runtime, args: &str) {
    let messages = rt.dump_messages();
    let session_id = rt.session.as_ref().map(|s| s.session_id().to_string()).unwrap_or_default();
    let session_file = rt.session.as_ref().map(|s| s.file().to_path_buf());
    let ctx = crate::contribution_prep::Context {
        session_id: &session_id,
        cwd: rt.cwd(),
        session_file: session_file.as_deref(),
        messages: &messages,
        custom_instructions: (!args.is_empty()).then_some(args),
        artifact_root: None,
    };
    match crate::contribution_prep::prepare(&ctx) {
        Ok(result) => {
            let worker = result.worker_prompt_path.display().to_string();
            app.shared.chat.borrow_mut().show_status(&format!(
                "Contribution prep artifacts written.\nManifest: {}\nWorker prompt: {worker}\nOpen the worker prompt from a separate terminal to keep this TUI session stable.",
                result.manifest_path.display()
            ));
            let t = gjc_ui::theme_state::theme();
            let text = format!("{}\nWorker prompt: {worker}", t.fg(gjc_ui::theme_keys::ThemeColor::Accent, &format!("{} Contribution prep ready", t.status().success)));
            app.shared.chat.borrow_mut().add(std::rc::Rc::new(std::cell::RefCell::new(gjc_tui::components::Text::new(text, 1, 1, None))));
        }
        Err(message) => app.shared.chat.borrow_mut().show_error(&format!("Contribution prep failed: {message}")),
    }
}
