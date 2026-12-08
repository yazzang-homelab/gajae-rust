//! `/login`·`/logout`(원본 `slash-commands/builtin-registry.ts` 2184–2290의 `handleTui`와 `controllers/selector-controller.ts`의
//! `showOAuthSelector`·`#handleOAuthLogin`·`#handleLogout`·`#handlePostLoginModelProfileRecommendation`, `oauth-manual-input.ts`, `shared/oauth-url-copy.ts`).
//!
//! 로그인 자체(`oauth_login.rs`의 `acquire`)는 헤드리스와 같은 코드이고, 여기서는 안내·진행·코드 입력을 화면으로 보내는 `LoginUi`만 다르다.
//! 로그인 흐름은 `Runtime` 없이 돌아 `Cmd::Auth`로 큐에 들어가 메인 루프가 `exec`로 돌린다.
//!
//! 이식하지 않은 것(이유): 외부 자격 자동 가져오기(`credential-import`: 이 재구현에 가져오기가 없다), 모델 프로필 활성화(`activateModelProfile`: 프로필 적용이
//! 없다. "Apply … now?"에서 Yes를 고르면 알린다), 영속 계정 핀 해제(`clearPersistentPinForRemovedRows`: 영속 핀이 없다), 레지스트리 새로고침
//! (`modelRegistry.refresh`: 레지스트리를 쓸 때마다 다시 읽는다), SQLite 오류별 안내문(`credentialStoreOperationError`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gjc_session::ModelRegistry;
use gjc_session::auth_store::AuthDb;
use gjc_tui::component::ComponentRef;
use gjc_tui::components::{Spacer, Text};
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use tokio::sync::{mpsc, oneshot};

use super::commands::Cmd;
use super::driver::{App, Flow};
use super::oauth_selector::{Mode, OAuthSelector, ValidationMailbox};
use super::selector::SelectorEvent;
use crate::oauth_login::{self, LoginUi, MANUAL_CODE_PROVIDERS, Paste, PROVIDERS};

/// 원본 `CALLBACK_SERVER_PROVIDERS`: 붙여넣기 입력을 함께 받는 공급자(`#8197`: google-gemini-cli·google-antigravity 제거).
const CALLBACK_SERVER_PROVIDERS: [&str; 5] = ["anthropic", "openai-codex", "gitlab-duo", "xai", "grok-build"];
const MANUAL_LOGIN_TIP: &str = "Tip: You can complete pairing with /login <redirect URL>.";
const MANUAL_CODE_LOGIN_TIP: &str = "Tip: You can complete pairing with /login <code>.";
/// 원본 selector-controller 2696~2699: 복사 키가 있으면 키와 함께, 없으면 명령 팔레트만 안내한다.
fn copy_url_hint() -> String {
    let key = gjc_ui::components::keybinding_hints::display_string("app.clipboard.copyOAuthUrl", gjc_ui::components::keybinding_hints::KeyDisplayContext::runtime());
    if key.is_empty() { "Command palette → Copy OAuth URL copies the URL exactly.".to_string() } else { format!("{key} or command palette → Copy OAuth URL copies the URL exactly.") }
}
/// 원본 `PROFILE_RECOMMENDATIONS`(`config/model-profiles.ts` 706).
const PROFILE_RECOMMENDATIONS: [(&str, &str); 16] = [
    ("openai-codex", "codex-medium"),
    ("anthropic", "claude-opus"),
    ("opencode-go", "opencodego"),
    ("commandcode-goat", "commandcode-goat"),
    ("zai", "glm-medium"),
    ("kimi-code", "kimi-coding-plan-medium"),
    ("xiaomi", "mimo-medium"),
    ("xiaomi-token-plan-sgp", "mimo-medium"),
    ("xiaomi-token-plan-ams", "mimo-medium"),
    ("xiaomi-token-plan-cn", "mimo-medium"),
    ("xai", "grok-46-medium"),
    ("grok-build", "grok-build-pro"),
    ("cursor", "cursor-medium"),
    ("omlx", "macos-omlx-balanced"),
    ("minimax-code", "minimax-medium"),
    ("alibaba-token-plan", "alibaba-token-plan-balanced"),
];
use gjc_session::profile_names::BUILTIN_PROFILES_JSON as BUILTIN_PROFILES;

/// 큐에 들어가는 로그인·로그아웃 일.
pub enum AuthCmd {
    /// 원본 `showOAuthSelector(mode, providerId, options)`.
    Show { mode: Mode, provider: Option<String>, manual_code: bool },
    /// 선택기가 낸 값(`oauth_selector.rs`의 값 규약).
    Picked { mode: Mode, provider: Option<String>, value: String },
}

/// 원본 `OAuthManualInputManager`: 로그인이 기다리는 붙여넣기 창구.
struct Pending {
    provider: String,
    tx: mpsc::UnboundedSender<String>,
}

thread_local! {
    static MANUAL: RefCell<Option<Pending>> = const { RefCell::new(None) };
    /// 원본 `#oauthUrlForCopyLeases`: 복사 키가 가져갈 인증 주소(마지막이 현재).
    static URLS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// 원본 `hasOAuthUrlForCopy`.
pub fn has_oauth_url() -> bool {
    URLS.with(|u| !u.borrow().is_empty())
}

pub fn current_oauth_url() -> Option<String> {
    URLS.with(|u| u.borrow().last().cloned())
}

fn warn(app: &mut App, msg: &str) {
    app.shared.chat.borrow_mut().show_warning(msg);
}

fn chat_text(app: &mut App, spacer: bool, text: String) {
    let mut chat = app.shared.chat.borrow_mut();
    if spacer {
        chat.add(Rc::new(RefCell::new(Spacer::new(1))));
    }
    chat.add(Rc::new(RefCell::new(Text::new(text, 1, 0, None))));
}

fn provider_list() -> Vec<(String, String)> {
    // `grok-build`는 번들 확장(`grok-cli-vendor`)이 `registerOAuthProvider`로 더하는 항목이다.
    PROVIDERS.iter().map(|(i, n)| (i.to_string(), n.to_string())).chain(std::iter::once(("grok-build".to_string(), "Grok Build".to_string()))).collect()
}

fn is_oauth_provider(id: &str) -> bool {
    provider_list().iter().any(|(p, _)| p == id)
}

fn storage_provider(id: &str) -> &str {
    if id == "openai-codex-device" { "openai-codex" } else { id }
}

fn profile_names(registry: &ModelRegistry) -> HashSet<String> {
    let mut names: HashSet<String> = serde_json::from_str::<serde_json::Value>(BUILTIN_PROFILES)
        .ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|p| p.get("id")?.as_str().map(str::to_string)).collect()))
        .unwrap_or_default();
    if let Some(user) = registry.profiles().and_then(|p| p.as_object()) {
        names.extend(user.keys().cloned());
    }
    names
}

impl App {
    /// `/login [공급자|주소] [--manual]`(원본 `login.handleTui`).
    pub(super) fn cmd_login(&mut self, args: &str) {
        let args = args.trim();
        let pending_message = || {
            let who = MANUAL.with(|m| m.borrow().as_ref().map(|p| p.provider.clone()));
            match who {
                Some(p) => format!("OAuth login already in progress for {p}. Paste the redirect URL with /login <url>."),
                None => "OAuth login already in progress. Paste the redirect URL with /login <url>.".to_string(),
            }
        };
        let has_pending = || MANUAL.with(|m| m.borrow().is_some());
        if !args.is_empty() {
            let tokens: Vec<&str> = args.split_whitespace().collect();
            if tokens.contains(&"--manual") {
                let rest: Vec<&str> = tokens.iter().copied().filter(|t| *t != "--manual").collect();
                let provider = if rest.len() == 1 { rest.first().filter(|p| is_oauth_provider(p)).copied() } else { None };
                let Some(provider) = provider else {
                    return warn(self, "Usage: /login <provider> --manual");
                };
                if has_pending() {
                    return warn(self, &pending_message());
                }
                self.cmds.push_back(Cmd::Auth(AuthCmd::Show { mode: Mode::Login, provider: Some(provider.to_string()), manual_code: true }));
                return;
            }
            if is_oauth_provider(args) {
                if has_pending() {
                    return warn(self, &pending_message());
                }
                self.cmds.push_back(Cmd::Auth(AuthCmd::Show { mode: Mode::Login, provider: Some(args.to_string()), manual_code: false }));
                return;
            }
            let sent = MANUAL.with(|m| m.borrow_mut().take().map(|p| p.tx.send(args.to_string()).is_ok())).unwrap_or(false);
            if sent {
                self.shared.chat.borrow_mut().show_status("OAuth callback received; completing login…");
            } else {
                warn(self, "No OAuth login is waiting for a manual callback.");
            }
            return;
        }
        if has_pending() {
            return warn(self, &pending_message());
        }
        self.cmds.push_back(Cmd::Auth(AuthCmd::Show { mode: Mode::Login, provider: None, manual_code: false }));
    }

    /// `/logout [공급자]`(원본 `logout.handleTui`).
    pub(super) fn cmd_logout(&mut self, args: &str) {
        let provider = args.trim();
        self.cmds.push_back(Cmd::Auth(AuthCmd::Show { mode: Mode::Logout, provider: (!provider.is_empty()).then(|| provider.to_string()), manual_code: false }));
    }
}

/// 큐에서 꺼낸 일 하나.
pub async fn exec(app: &mut App, cmd: AuthCmd) {
    match cmd {
        AuthCmd::Show { mode, provider, manual_code } => show(app, mode, provider, manual_code).await,
        AuthCmd::Picked { mode, provider, value } => picked(app, mode, provider, &value).await,
    }
}

/// 원본은 `AuthStorage`를 열 때 스키마를 만든다(`#initializeSchema`).
fn db(app: &App) -> Result<AuthDb, String> {
    let db = AuthDb::new(&app.paths.agent_db());
    db.ensure_schema()?;
    Ok(db)
}

/// 원본 `showOAuthSelector`.
async fn show(app: &mut App, mode: Mode, provider: Option<String>, manual_code: bool) {
    if let Some(requested) = provider {
        let selected = if mode == Mode::Logout { storage_provider(&requested).to_string() } else { requested };
        let known = is_oauth_provider(&selected) || ModelRegistry::load(&app.paths).is_ok_and(|r| profile_names(&r).contains(&selected));
        if !known {
            return app.shared.chat.borrow_mut().show_error(&format!("Unknown OAuth provider: {selected}"));
        }
        let inventory = match db(app).and_then(|d| d.list_all(&selected)) {
            Ok(i) => i,
            Err(e) => return app.shared.chat.borrow_mut().show_error(&format!("{} failed: {e}", if mode == Mode::Login { "Login" } else { "Logout" })),
        };
        let has_oauth = inventory.iter().any(|r| r.kind == "oauth");
        if has_oauth && !manual_code {
            return open_accounts(app, mode, &selected, inventory);
        }
        if mode == Mode::Login {
            return login(app, &selected, manual_code, None).await;
        }
        return logout(app, &selected, None);
    }
    let registry = ModelRegistry::load(&app.paths).ok();
    let providers = provider_list();
    let logged_in: HashSet<String> = providers.iter().filter(|(id, _)| registry.as_ref().is_some_and(|r| r.has_auth(id))).map(|(id, _)| id.clone()).collect();
    if mode == Mode::Logout && logged_in.is_empty() {
        return app.shared.chat.borrow_mut().show_status("No OAuth providers logged in. Use /login first.");
    }
    open_providers(app, mode, providers, logged_in);
}

fn selector_handler(mode: Mode, provider: Option<String>) -> super::selector::SelectorHandler {
    Box::new(move |app, ev| match ev {
        SelectorEvent::Select(value) => {
            app.close_selector();
            app.cmds.push_back(Cmd::Auth(AuthCmd::Picked { mode, provider: provider.clone(), value }));
        }
        SelectorEvent::Cancel => app.close_selector(),
        SelectorEvent::Preview(_) => {}
    })
}

fn open_providers(app: &mut App, mode: Mode, providers: Vec<(String, String)>, logged_in: HashSet<String>) {
    let mailbox: ValidationMailbox = Arc::new(Mutex::new(Vec::new()));
    let request = app.shared.request.clone();
    let t0 = app.t0;
    let mut selector = OAuthSelector::providers(mode, providers, logged_in, app.selector_events(), mailbox.clone(), app.shared.scheduler.clone(), request, Rc::new(move || t0.elapsed().as_millis() as u64));
    // 원본 `validateAuth`: 저장된 자격으로 API 키를 얻을 수 있는가(`getApiKeyForProvider`). 갱신이 네트워크를 타므로 별도 스레드다.
    for id in selector.start_validation() {
        let (mailbox, paths) = (mailbox.clone(), app.paths.clone());
        std::thread::spawn(move || {
            let ok = validate(&paths, &id);
            mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((id, ok));
        });
    }
    let comp: ComponentRef = Rc::new(RefCell::new(selector));
    app.open_selector(comp.clone(), comp, selector_handler(mode, None));
}

fn validate(paths: &gjc_session::Paths, provider: &str) -> bool {
    let storage = storage_provider(provider);
    let db = AuthDb::new(&paths.agent_db());
    match db.list_active(storage) {
        Ok(rows) if rows.iter().any(|r| r.kind == "api_key") => return true,
        Ok(rows) if rows.iter().any(|r| r.kind == "oauth") => return crate::oauth_refresh::refresh_api_key(&paths.agent_db(), storage, &[]).is_some(),
        _ => {}
    }
    ModelRegistry::load(paths).is_ok_and(|r| r.has_auth(provider))
}

fn open_accounts(app: &mut App, mode: Mode, provider: &str, inventory: Vec<gjc_session::auth_store::InventoryRow>) {
    let registry = ModelRegistry::load(&app.paths).ok();
    let api_key_override = registry.as_ref().is_some_and(|r| r.has_auth(provider) && !r.stored_or_env_auth(provider)) || gjc_session::models::provider_env_names(provider).iter().any(|n| std::env::var(n).is_ok_and(|v| !v.is_empty()));
    let request = app.shared.request.clone();
    let t0 = app.t0;
    let selector = OAuthSelector::accounts(mode, provider, inventory, api_key_override, app.selector_events(), app.shared.scheduler.clone(), request, Rc::new(move || t0.elapsed().as_millis() as u64));
    let comp: ComponentRef = Rc::new(RefCell::new(selector));
    app.open_selector(comp.clone(), comp, selector_handler(mode, Some(provider.to_string())));
}

/// 선택기가 고른 것(원본 선택기 콜백들).
async fn picked(app: &mut App, mode: Mode, provider: Option<String>, value: &str) {
    let Some(provider) = provider else {
        // 공급자 선택기: `p:<id>` → 그 공급자로 `showOAuthSelector`.
        if let Some(id) = value.strip_prefix("p:") {
            show(app, mode, Some(id.to_string()), false).await;
        }
        return;
    };
    if value == "auto" {
        oauth_refresh_pin(&provider, None);
        app.shared.chat.borrow_mut().show_status(&format!("Using AUTO (ranked) OAuth accounts for {provider}."));
    } else if value == "add" {
        login(app, &provider, false, None).await;
    } else if let Some(id) = value.strip_prefix("a:").and_then(|v| v.parse::<i64>().ok()) {
        oauth_refresh_pin(&provider, Some(id));
        app.shared.chat.borrow_mut().show_status(&format!("Pinned OAuth account for {provider} to this session."));
    } else if let Some(id) = value.strip_prefix("relogin:").and_then(|v| v.parse::<i64>().ok()) {
        let target = db(app)
            .ok()
            .and_then(|d| d.list_all(&provider).ok())
            .and_then(|rows| rows.into_iter().find(|r| r.id == id))
            .map(|r| (r.id, r.revision));
        // Defer removing the old disabled credential until AFTER re-login succeeds so cancelling
        // or failing login never leaves the account deleted.
        login(app, &provider, false, target).await;
    } else if let Some(list) = value.strip_prefix("rm:") {
        let targets: Vec<(i64, i64)> = list.split(',').filter_map(|t| t.split_once('@').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))).collect();
        logout(app, &provider, Some(targets));
    }
}

fn oauth_refresh_pin(provider: &str, id: Option<i64>) {
    let mut pins = crate::oauth_refresh::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match id {
        Some(id) => pins.insert(storage_provider(provider).to_string(), id),
        None => pins.remove(storage_provider(provider)),
    };
}

/// 원본 `#handleLogout`.
fn logout(app: &mut App, provider: &str, targets: Option<Vec<(i64, i64)>>) {
    let storage = storage_provider(provider).to_string();
    let db = match db(app) {
        Ok(d) => d,
        Err(e) => return app.shared.chat.borrow_mut().show_error(&format!("Logout failed: {e}")),
    };
    let inventory = match db.list_all(&storage) {
        Ok(i) => i,
        Err(e) => return app.shared.chat.borrow_mut().show_error(&format!("Logout failed: {e}")),
    };
    let selected = targets.unwrap_or_else(|| inventory.iter().map(|r| (r.id, r.revision)).collect());
    if selected.is_empty() {
        return app.shared.chat.borrow_mut().show_error(&format!("No stored credentials to remove for {provider}."));
    }
    match db.remove_hard(&storage, &selected) {
        Ok(Some(ids)) => {
            // 원본 `#handleLogout`: 지운 행을 가리키던 전역 `auth.credentialPins` 고정도 지운다.
            if let Err(e) = crate::subcmd::accounts::clear_persistent_pin_for_removed_rows(&app.paths, &storage, &inventory, &ids) {
                return app.shared.chat.borrow_mut().show_error(&format!("Logout failed: {e}"));
            }
            let pinned = crate::oauth_refresh::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&storage).copied();
            if pinned.is_some_and(|p| ids.contains(&p)) {
                oauth_refresh_pin(&storage, None);
            }
            app.shared.chat.borrow_mut().show_status(&format!("Successfully removed {} stored credential{} from {provider}.", ids.len(), if ids.len() == 1 { "" } else { "s" }));
        }
        Ok(None) => app.shared.chat.borrow_mut().show_error("Logout failed: account inventory changed; no credentials were removed. Retry /logout."),
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Logout failed: {e}")),
    }
}

/// 원본 `openInBrowser`(`utils/open.ts`): http(s)만, 실패는 조용히 넘긴다.
fn open_in_browser(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.chars().any(char::is_control) {
        return;
    }
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener).arg(url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

/// 원본 `buildOAuthLoginAnchor`: 하이퍼링크를 쓰는 터미널이면 OSC 8로 감싼다.
fn anchor(url: &str, label: &str, hyperlinks: bool) -> String {
    if hyperlinks { format!("\x1b]8;;{url}\x07{label}\x1b]8;;\x07") } else { label.to_string() }
}

fn hyperlinks_enabled(app: &App) -> bool {
    let settings = gjc_session::Settings::load(&app.paths, &app.cwd);
    match settings.get_str("tui.hyperlinks").unwrap_or("auto") {
        "off" => false,
        "always" => true,
        _ => std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()) && gjc_tui::terminal_capabilities::resolve_terminal(&gjc_tui::terminal_capabilities::process_env, true).hyperlinks,
    }
}

enum Msg {
    Auth { url: String, instructions: Option<String> },
    Progress(String),
    Prompt { message: String, placeholder: Option<String>, reply: oneshot::Sender<String> },
}

/// 화면으로 안내를 보내고 `/login <주소>`로 들어온 붙여넣기를 받는 로그인 제어기.
struct TuiLogin {
    tx: mpsc::UnboundedSender<Msg>,
    paste: mpsc::UnboundedReceiver<String>,
}

impl LoginUi for TuiLogin {
    fn on_auth(&mut self, url: &str, instructions: Option<&str>) {
        let _ = self.tx.send(Msg::Auth { url: url.to_string(), instructions: instructions.map(str::to_string) });
    }
    fn on_progress(&mut self, msg: &str) {
        let _ = self.tx.send(Msg::Progress(msg.to_string()));
    }
    async fn prompt(&mut self, message: &str, placeholder: Option<&str>) -> Result<String, String> {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(Msg::Prompt { message: message.to_string(), placeholder: placeholder.map(str::to_string), reply });
        rx.await.map_err(|_| "Login cancelled".to_string())
    }
    async fn next_paste(&mut self) -> Paste {
        self.paste.recv().await.map_or(Paste::Closed, Paste::Line)
    }
}

/// 원본 `#handleOAuthLogin`.
async fn login(app: &mut App, provider: &str, manual_code: bool, remove_after_login: Option<(i64, i64)>) {
    if manual_code && !MANUAL_CODE_PROVIDERS.contains(&provider) {
        return app.shared.chat.borrow_mut().show_error(&format!("{provider} has no paste-a-code login. Supported: {}.", MANUAL_CODE_PROVIDERS.join(", ")));
    }
    app.shared.chat.borrow_mut().show_status(&format!("Logging in to {provider}…"));
    let use_manual = CALLBACK_SERVER_PROVIDERS.contains(&provider);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (paste_tx, paste_rx) = mpsc::unbounded_channel();
    if use_manual {
        MANUAL.with(|m| *m.borrow_mut() = Some(Pending { provider: provider.to_string(), tx: paste_tx }));
    }
    let mut ui = TuiLogin { tx, paste: paste_rx };
    let hyperlinks = hyperlinks_enabled(app);
    let leases_before = URLS.with(|u| u.borrow().len());
    let result = {
        let fut = oauth_login::acquire(&mut ui, provider, manual_code);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                r = &mut fut => break r,
                _ = tokio::time::sleep(Duration::from_millis(8)) => {
                    if matches!(app.pump(0, true), Flow::Exit) {
                        app.exiting = true;
                        app.cancel.cancel();
                        break Err("Login cancelled".to_string());
                    }
                    while let Ok(msg) = rx.try_recv() {
                        handle_msg(app, msg, hyperlinks, use_manual, manual_code).await;
                    }
                }
            }
        }
    };
    while let Ok(msg) = rx.try_recv() {
        handle_msg(app, msg, hyperlinks, use_manual, manual_code).await;
    }
    URLS.with(|u| u.borrow_mut().truncate(leases_before));
    MANUAL.with(|m| *m.borrow_mut() = None);
    match result.and_then(|(creds, storage)| crate::oauth_login::save_oauth(&app.paths, storage, creds)) {
        Ok(()) => {
            if let Some(target) = remove_after_login {
                let removed = db(app).and_then(|d| d.remove_hard(storage_provider(provider), &[target]));
                if removed.is_err() {
                    warn(app, "Failed to remove old disabled credential after login. You may see duplicate accounts.");
                }
            }
            let t = theme();
            chat_text(app, true, t.fg(ThemeColor::Success, &format!("{} Successfully logged in to {provider}", t.symbol("status.success"))));
            chat_text(app, false, t.fg(ThemeColor::Dim, &format!("Credentials saved to {}", app.paths.agent_db().display())));
            recommend_profile(app, provider).await;
        }
        Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Login failed: {e}")),
    }
}

async fn handle_msg(app: &mut App, msg: Msg, hyperlinks: bool, use_manual: bool, manual_code: bool) {
    let t = theme();
    match msg {
        Msg::Auth { url, instructions } => {
            URLS.with(|u| u.borrow_mut().push(url.clone()));
            chat_text(app, true, t.fg(ThemeColor::Dim, &anchor(&url, &url, hyperlinks)));
            chat_text(app, false, t.fg(ThemeColor::Accent, &anchor(&url, "Click here to login", hyperlinks)));
            chat_text(app, false, t.fg(ThemeColor::Muted, &copy_url_hint()));
            if let Some(i) = instructions {
                chat_text(app, true, t.fg(ThemeColor::Warning, &i));
            }
            if use_manual {
                chat_text(app, true, t.fg(ThemeColor::Dim, if manual_code { MANUAL_CODE_LOGIN_TIP } else { MANUAL_LOGIN_TIP }));
            }
            open_in_browser(&url);
        }
        Msg::Progress(m) => chat_text(app, false, t.fg(ThemeColor::Dim, &m)),
        Msg::Prompt { message, placeholder, reply } => {
            chat_text(app, true, t.fg(ThemeColor::Warning, &message));
            if let Some(p) = placeholder {
                chat_text(app, false, t.fg(ThemeColor::Dim, &p));
            }
            if let Some(code) = app.read_code_line().await {
                let _ = reply.send(code);
            }
        }
    }
}

/// 원본 `#handlePostLoginModelProfileRecommendation`.
async fn recommend_profile(app: &mut App, provider: &str) {
    let Some(name) = PROFILE_RECOMMENDATIONS.iter().find(|(p, _)| *p == provider).map(|(_, n)| *n) else { return };
    let exists = ModelRegistry::load(&app.paths).is_ok_and(|r| profile_names(&r).contains(name));
    if !exists {
        return;
    }
    let settings = gjc_session::Settings::load(&app.paths, &app.cwd);
    if settings.get_str("modelProfile.default").is_some_and(|s| !s.is_empty()) {
        return app.shared.chat.borrow_mut().show_status(&format!("Preset {name} is available in /model."));
    }
    if app.hook_confirm(&format!("Apply {name} now?"), "").await {
        warn(app, "Activating a model profile is not available in this build; use /model.");
    }
}

/// Alt+Shift+U(원본 `copyOAuthUrl`).
pub fn copy_oauth_url(app: &mut App) {
    let Some(url) = current_oauth_url() else {
        return app.shared.chat.borrow_mut().show_status("No OAuth URL is available to copy.");
    };
    // 원본 `copyOAuthUrl`(interactive-mode.ts 2144): 전송 결과에 따라 알림이 갈린다.
    use crate::clipboard::Outcome;
    match super::cmd_session::copy_to_clipboard(app, &url) {
        Ok(Outcome::Verified) => app.shared.chat.borrow_mut().show_status("OAuth URL copied to clipboard."),
        Ok(Outcome::Attempted { transport, reason }) if reason.contains("failed") || reason.contains("rejected") => app
            .shared
            .chat
            .borrow_mut()
            .show_warning(&format!("OAuth URL delivery was not confirmed ({transport}). Use the visible link or copy it manually.")),
        Ok(Outcome::Attempted { transport, .. }) => app
            .shared
            .chat
            .borrow_mut()
            .show_status(&format!("OAuth URL delivery attempted via {transport}; verify it arrived before pasting.")),
        Err(_) => app.shared.chat.borrow_mut().show_warning("Failed to copy OAuth URL to clipboard."),
    }
}

#[cfg(test)]
mod tests {
    use super::CALLBACK_SERVER_PROVIDERS;

    #[test]
    fn callback_server_providers_exclude_removed_google_oauth_providers() {
        assert!(!CALLBACK_SERVER_PROVIDERS.contains(&"google-gemini-cli"));
        assert!(!CALLBACK_SERVER_PROVIDERS.contains(&"google-antigravity"));
        assert!(CALLBACK_SERVER_PROVIDERS.contains(&"anthropic"));
        assert!(CALLBACK_SERVER_PROVIDERS.contains(&"openai-codex"));
    }
}
