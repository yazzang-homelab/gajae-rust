//! `/login`·`/logout` 선택기(원본 `components/oauth-selector.ts`의 `OAuthSelectorComponent`): 공급자 목록(검색·순위·로그인 상태·검증 스피너)과
//! 공급자 하나의 계정 목록(고르기·AUTO·추가·재로그인·삭제 확인).
//!
//! 원본은 `onSelect`·`onAccountSelect` 같은 콜백을 직접 부른다. 여기서는 선택기 호스트(`selector.rs`)의 규약대로 [`SelectorEvent::Select`]에
//! 값을 실어 큐에 싣는다: 공급자 `p:<id>`, 계정 `a:<행 id>`·`auto`·`add`·`relogin:<행 id>`, 삭제 `rm:<id>@<revision>,…`.
//! 공급자 검증(`validateAuth`)은 호출한 쪽이 비동기로 돌려 [`ValidationMailbox`]에 넣고, 80ms 애니메이션 틱이 우편함을 비워 목록을 다시 그린다.
//!
//! 이식하지 않은 것: 외부 자격 자동 가져오기 줄(`externalCredentialCandidates`: 이 재구현에 자격 가져오기가 없다), `recordProviderAuthHealth`(건강 캐시 쓰기).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gjc_session::auth_store::InventoryRow;
use gjc_tui::animation_scheduler::{AnimationCadence, AnimationScheduler};
use gjc_tui::component::{Component, Container};
use gjc_tui::components::{Input, Spacer, TruncatedText};
use gjc_tui::fuzzy::fuzzy_filter;
use gjc_tui::key_input::matches_key;
use gjc_ui::components::keybinding_matchers::matches_select_cancel;
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;

use super::selector::{SelectorEvent, SelectorEvents};

const MAX_VISIBLE: usize = 10;
const SAFE_LABEL_MAX: usize = 160;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Login,
    Logout,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AuthState {
    Checking,
    Valid,
    Invalid,
}

/// 검증 결과를 선택기로 나르는 우편함: `(공급자, 유효 여부)`.
pub type ValidationMailbox = Arc<Mutex<Vec<(String, bool)>>>;

#[derive(Clone)]
enum Entry {
    Account { row: InventoryRow, selectable: bool },
    Auto,
    Add { selectable: bool },
    All { selectable: bool },
}

/// 원본 `safeLabel`: 비밀처럼 보이는 값을 가리고 제어 문자를 공백으로 바꿔 한 줄로 줄인다.
pub fn safe_label(value: &str, fallback: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static RES: OnceLock<[Regex; 2]> = OnceLock::new();
    let res = RES.get_or_init(|| [Regex::new(r"(?i)bearer\s+[^\s,;]+").unwrap(), Regex::new(r"(?i)(api[_-]?key|token|secret|authorization)[=:]\s*[^\s,;]+").unwrap()]);
    let s = res[0].replace_all(value, "Bearer [redacted]");
    let s = res[1].replace_all(&s, "$1=[redacted]");
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s: String = s.chars().take(SAFE_LABEL_MAX).collect();
    if s.is_empty() { fallback.to_string() } else { s }
}

/// 원본 `formatOAuthIdentityLabel`.
fn identity_label(data: &serde_json::Value) -> Option<String> {
    let text = |k: &str| data.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    let base = text("email").or_else(|| text("accountId")).or_else(|| text("projectId"));
    let org = data.get("organizationName").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    match (org, base) {
        (None, base) => base,
        (Some(org), Some(base)) => Some(format!("{base} ({org})")),
        (Some(org), None) => Some(org.to_string()),
    }
}

struct State {
    mode: Mode,
    /// `(id, 이름)`: 공급자 모드의 전체 목록.
    all: Vec<(String, String)>,
    /// 공급자 모드에서 이미 자격이 있는 공급자(원본 `authStorage.hasAuth`).
    logged_in: std::collections::HashSet<String>,
    filtered: Vec<(String, String)>,
    entries: Vec<Entry>,
    filtered_entries: Vec<Entry>,
    account_provider: Option<String>,
    selected: usize,
    status: Option<String>,
    auth_state: HashMap<String, AuthState>,
    spinner_frame: usize,
    pending_removal: Option<Vec<(i64, i64)>>,
    list: Rc<RefCell<Container>>,
    search: Rc<RefCell<Input>>,
    events: SelectorEvents,
    mailbox: ValidationMailbox,
    request: Rc<dyn Fn()>,
}

/// 원본 `compareRankedProviders`의 순위 단계(`provider-ranking.ts`): 이미 쓰는 것 → 문제 있는 것 → 유명 목록 → 나머지.
fn tier(state: Option<AuthState>, id: &str) -> (u8, usize) {
    const FAMOUS: [&str; 25] = [
        "openai-codex", "openai-codex-device", "anthropic", "xai", "opencode-go", "zai", "glm-zcode", "cline-pass", "commandcode-goat", "alibaba-token-plan", "qwen-portal", "kimi-code", "moonshot",
        "minimax-code", "minimax-code-cn", "xiaomi", "xiaomi-token-plan-sgp", "xiaomi-token-plan-ams", "xiaomi-token-plan-cn", "opengateway", "bizrouter", "mara", "github-copilot", "jetbrains-junie", "cursor",
    ];
    let famous = FAMOUS.iter().position(|f| *f == id);
    let t = match state {
        Some(AuthState::Valid | AuthState::Checking) => 0,
        Some(AuthState::Invalid) => 1,
        None if famous.is_some() => 2,
        None => 3,
    };
    (t, famous.unwrap_or(usize::MAX))
}

impl State {
    fn indicator(&self, id: &str) -> String {
        let t = theme();
        match self.auth_state.get(id) {
            Some(AuthState::Checking) => {
                let frames = t.spinner_frames();
                let spinner = if frames.is_empty() { t.symbol("status.pending").to_string() } else { frames[self.spinner_frame % frames.len()].clone() };
                t.fg(ThemeColor::Warning, &format!(" {spinner} checking"))
            }
            Some(AuthState::Invalid) => t.fg(ThemeColor::Error, &format!(" {} invalid", t.symbol("status.error"))),
            Some(AuthState::Valid) => t.fg(ThemeColor::Success, &format!(" {} logged in", t.symbol("status.success"))),
            None => if self.logged_in.contains(id) { t.fg(ThemeColor::Success, &format!(" {} logged in", t.symbol("status.success"))) } else { String::new() },
        }
    }

    fn account_label(&self, e: &Entry) -> String {
        match e {
            Entry::Auto => "AUTO (ranked)".into(),
            Entry::Add { .. } => "Add new account".into(),
            Entry::All { .. } => "Remove all accounts".into(),
            Entry::Account { row, .. } => {
                let identity = if row.kind == "oauth" { safe_label(&identity_label(&row.data).unwrap_or_default(), &format!("OAuth account · row {}", row.id)) } else { format!("API key · row {}", row.id) };
                let status = match &row.disabled_cause {
                    Some(c) => format!("disabled{}", if c.is_empty() { String::new() } else { format!(": {}", safe_label(c, "disabled")) }),
                    None => "active".to_string(),
                };
                format!("{identity} ({status})")
            }
        }
    }

    fn selectable(e: &Entry) -> bool {
        match e {
            Entry::Auto => true,
            Entry::Account { selectable, .. } | Entry::Add { selectable } | Entry::All { selectable } => *selectable,
        }
    }

    fn windowed(&self, total: usize) -> (usize, usize) {
        let start = if total <= MAX_VISIBLE { 0 } else { (self.selected as i64 - (MAX_VISIBLE / 2) as i64).min((total - MAX_VISIBLE) as i64).max(0) as usize };
        (start, (start + MAX_VISIBLE).min(total))
    }

    fn update_list(&mut self) {
        if self.account_provider.is_some() {
            return self.update_account_list();
        }
        let selected_id = self.filtered.get(self.selected).map(|p| p.0.clone());
        let mut ranked = self.all.clone();
        ranked.sort_by(|a, b| {
            tier(self.auth_state.get(&a.0).copied(), &a.0)
                .cmp(&tier(self.auth_state.get(&b.0).copied(), &b.0))
                .then_with(|| gjc_session::locale_compare(&a.1, &b.1))
                .then_with(|| gjc_session::locale_compare(&a.0, &b.0))
        });
        let query = self.search.borrow().value().to_string();
        self.filtered = fuzzy_filter(&ranked, &query, |p| format!("{} {}", p.1, p.0));
        if let Some(id) = selected_id
            && let Some(i) = self.filtered.iter().position(|p| p.0 == id)
        {
            self.selected = i;
        }
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
        let t = theme();
        let mut list = self.list.borrow_mut();
        list.clear();
        let total = self.filtered.len();
        let (start, end) = self.windowed(total);
        for (i, (id, name)) in self.filtered.iter().enumerate().take(end).skip(start) {
            let selected = i == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            let text = if selected { t.fg(ThemeColor::Accent, name) } else { name.clone() };
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(format!("{prefix}{text}{}", self.indicator(id)), 0, 0))));
        }
        if start > 0 || end < total {
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Muted, &format!("  ({}/{})", self.selected + 1, total)), 0, 0))));
        }
        if total == 0 {
            let message = if !query.trim().is_empty() {
                "No providers match the filter"
            } else if self.mode == Mode::Login {
                "No OAuth providers available"
            } else {
                "No OAuth providers logged in. Use /login first."
            };
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Muted, &format!("  {message}")), 0, 0))));
        }
        if let Some(m) = &self.status {
            list.add_child(Rc::new(RefCell::new(Spacer::new(1))));
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Warning, &format!("  {}", safe_label(m, "Unable to select provider"))), 0, 0))));
        }
    }

    fn update_account_list(&mut self) {
        let query = self.search.borrow().value().trim().to_lowercase();
        self.filtered_entries = self.entries.iter().filter(|e| self.account_label(e).to_lowercase().contains(&query)).cloned().collect();
        if self.selected >= self.filtered_entries.len() {
            self.selected = self.filtered_entries.len().saturating_sub(1);
        }
        let t = theme();
        let mut list = self.list.borrow_mut();
        list.clear();
        let total = self.filtered_entries.len();
        let (start, end) = self.windowed(total);
        for (i, e) in self.filtered_entries.iter().enumerate().take(end).skip(start) {
            let selected = i == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            let label = self.account_label(e);
            let text = if !State::selectable(e) { t.fg(ThemeColor::Dim, &label) } else if selected { t.fg(ThemeColor::Accent, &label) } else { label };
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(format!("{prefix}{text}"), 0, 0))));
        }
        if start > 0 || end < total {
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Muted, &format!("  ({}/{})", self.selected + 1, total)), 0, 0))));
        }
        if total == 0 {
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Muted, "  No accounts available"), 0, 0))));
        }
        if let Some(m) = &self.status {
            list.add_child(Rc::new(RefCell::new(Spacer::new(1))));
            list.add_child(Rc::new(RefCell::new(TruncatedText::new(t.fg(ThemeColor::Warning, &format!("  {}", safe_label(m, "Unable to select account"))), 0, 0))));
        }
    }

    fn removal_targets(&self) -> Vec<(i64, i64)> {
        self.entries.iter().filter_map(|e| match e {
            Entry::Account { row, selectable: true } => Some((row.id, row.revision)),
            _ => None,
        }).collect()
    }

    fn emit(&self, value: String) {
        self.events.borrow_mut().push_back(SelectorEvent::Select(value));
    }

    fn encode_targets(targets: &[(i64, i64)]) -> String {
        format!("rm:{}", targets.iter().map(|(id, rev)| format!("{id}@{rev}")).collect::<Vec<_>>().join(","))
    }

    fn confirm_or_arm_removal(&mut self, targets: Vec<(i64, i64)>, prompt: &str) {
        if let Some(pending) = self.pending_removal.take() {
            self.status = None;
            self.emit(Self::encode_targets(&pending));
            return;
        }
        if targets.is_empty() {
            self.status = Some("No accounts available to remove.".into());
        } else {
            self.pending_removal = Some(targets);
            self.status = Some(format!("{prompt} Enter to confirm, Esc to cancel"));
        }
        self.update_list();
    }

    fn clear_pending(&mut self) -> bool {
        if self.pending_removal.take().is_none() {
            return false;
        }
        self.status = None;
        true
    }

    /// 원본 `#selectCurrent`. 돌려주는 값은 검증을 멈춰야 하는가.
    fn select_current(&mut self) -> bool {
        if self.account_provider.is_some() {
            let Some(selected) = self.filtered_entries.get(self.selected).cloned() else { return false };
            if !State::selectable(&selected) {
                self.status = Some("This account is not selectable.".into());
                self.update_list();
                return false;
            }
            self.status = None;
            match selected {
                Entry::Account { row, .. } => {
                    if self.mode == Mode::Login {
                        if row.kind != "oauth" {
                            return true;
                        }
                        self.emit(if row.disabled_cause.is_some() { format!("relogin:{}", row.id) } else { format!("a:{}", row.id) });
                    } else {
                        self.confirm_or_arm_removal(vec![(row.id, row.revision)], "Remove this account?");
                    }
                }
                Entry::Auto => self.emit("auto".into()),
                Entry::Add { .. } => self.emit("add".into()),
                Entry::All { .. } => {
                    if let Some(targets) = self.pending_removal.take() {
                        self.emit(Self::encode_targets(&targets));
                    } else {
                        let targets = self.removal_targets();
                        let prompt = format!("Remove all {} accounts?", targets.len());
                        self.confirm_or_arm_removal(targets, &prompt);
                    }
                }
            }
            return true;
        }
        let Some((id, _)) = self.filtered.get(self.selected).cloned() else { return false };
        self.status = None;
        self.emit(format!("p:{id}"));
        true
    }
}

pub struct OAuthSelector {
    container: Container,
    state: Rc<RefCell<State>>,
    scheduler: Rc<RefCell<AnimationScheduler>>,
    animation: Rc<RefCell<Option<u64>>>,
    now: Rc<dyn Fn() -> u64>,
}

impl OAuthSelector {
    /// 공급자 선택기. `providers`는 `(id, 이름)`, `logged_in`은 이미 자격이 있는 공급자.
    #[allow(clippy::too_many_arguments)]
    pub fn providers(mode: Mode, providers: Vec<(String, String)>, logged_in: std::collections::HashSet<String>, events: SelectorEvents, mailbox: ValidationMailbox, scheduler: Rc<RefCell<AnimationScheduler>>, request: Rc<dyn Fn()>, now: Rc<dyn Fn() -> u64>) -> Self {
        let title = if mode == Mode::Login { "Select provider to login:".to_string() } else { "Select provider to logout:".to_string() };
        Self::build(mode, providers, logged_in, None, Vec::new(), title, events, mailbox, scheduler, request, now)
    }

    /// 공급자 하나의 계정 선택기(`inventory`는 그 공급자의 모든 행).
    #[allow(clippy::too_many_arguments)]
    pub fn accounts(mode: Mode, provider: &str, inventory: Vec<InventoryRow>, api_key_override: bool, events: SelectorEvents, scheduler: Rc<RefCell<AnimationScheduler>>, request: Rc<dyn Fn()>, now: Rc<dyn Fn() -> u64>) -> Self {
        let title = format!("{} {}:", if mode == Mode::Login { "Select account to login for" } else { "Select account to logout from" }, safe_label(provider, "provider"));
        let rows: Vec<InventoryRow> = inventory.into_iter().filter(|r| r.provider == provider).collect();
        let rows: Vec<InventoryRow> = if mode == Mode::Logout { rows } else { rows.into_iter().filter(|r| r.kind == "oauth").collect() };
        let mut entries: Vec<Entry> = rows
            .into_iter()
            .map(|row| {
                let selectable = if mode == Mode::Login { row.kind == "oauth" && !api_key_override } else { true };
                Entry::Account { row, selectable }
            })
            .collect();
        if mode == Mode::Login {
            entries.push(Entry::Auto);
            entries.push(Entry::Add { selectable: true });
        } else if entries.iter().any(|e| matches!(e, Entry::Account { selectable: true, .. })) {
            entries.push(Entry::All { selectable: true });
        }
        Self::build(mode, Vec::new(), Default::default(), Some(provider.to_string()), entries, title, events, Arc::new(Mutex::new(Vec::new())), scheduler, request, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(mode: Mode, all: Vec<(String, String)>, logged_in: std::collections::HashSet<String>, account_provider: Option<String>, entries: Vec<Entry>, title: String, events: SelectorEvents, mailbox: ValidationMailbox, scheduler: Rc<RefCell<AnimationScheduler>>, request: Rc<dyn Fn()>, now: Rc<dyn Fn() -> u64>) -> Self {
        let list = Rc::new(RefCell::new(Container::new()));
        let search = Rc::new(RefCell::new(Input::new()));
        let state = Rc::new(RefCell::new(State {
            mode, all, logged_in, filtered: Vec::new(), entries, filtered_entries: Vec::new(), account_provider, selected: 0, status: None, auth_state: HashMap::new(), spinner_frame: 0, pending_removal: None, list: list.clone(), search: search.clone(), events, mailbox, request,
        }));
        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(DynamicBorder::new(None))));
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))));
        container.add_child(Rc::new(RefCell::new(TruncatedText::new(theme().bold(&title), 0, 0))));
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))));
        container.add_child(search);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))));
        container.add_child(list);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))));
        container.add_child(Rc::new(RefCell::new(DynamicBorder::new(None))));
        state.borrow_mut().update_list();
        Self { container, state, scheduler, animation: Rc::new(RefCell::new(None)), now }
    }

    /// 원본 `#startValidation`: 자격이 있는 공급자마다 `checking`으로 두고 스피너를 돌린다. 호출한 쪽이 공급자별 검증을 띄우고 우편함에 결과를 넣는다.
    /// 돌려주는 값은 검증할 공급자.
    pub fn start_validation(&mut self) -> Vec<String> {
        let mut s = self.state.borrow_mut();
        if s.account_provider.is_some() {
            return Vec::new();
        }
        let mut pending = Vec::new();
        let all: Vec<String> = s.all.iter().map(|p| p.0.clone()).collect();
        for id in all {
            if !s.logged_in.contains(&id) {
                s.auth_state.remove(&id);
                continue;
            }
            s.auth_state.insert(id.clone(), AuthState::Checking);
            pending.push(id);
        }
        if !pending.is_empty() {
            s.update_list();
            (s.request)();
            drop(s);
            self.start_spinner();
        }
        pending
    }

    fn start_spinner(&mut self) {
        if self.animation.borrow().is_some() {
            return;
        }
        let state = self.state.clone();
        // 콜백은 스케줄러가 빌려 쥔 채 불리므로 안에서 등록을 풀 수 없다. 검증이 끝나면 일을 하지 않고, 선택기를 닫을 때 풀린다.
        let id = self.scheduler.borrow_mut().register(
            Box::new(move |_| {
                let mut s = state.borrow_mut();
                let results: Vec<(String, bool)> = std::mem::take(&mut *s.mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                let checking = s.auth_state.values().any(|v| *v == AuthState::Checking);
                if !checking && results.is_empty() {
                    return;
                }
                for (provider, ok) in results {
                    s.auth_state.insert(provider, if ok { AuthState::Valid } else { AuthState::Invalid });
                }
                let frames = theme().spinner_frames().len();
                if frames > 0 {
                    s.spinner_frame = (s.spinner_frame + 1) % frames;
                }
                s.update_list();
                (s.request)();
            }),
            AnimationCadence::Ms80,
            (self.now)(),
        );
        *self.animation.borrow_mut() = Some(id);
    }

    /// 원본 `stopValidation`: 스피너를 멈추고 오는 결과를 버린다.
    pub fn stop_validation(&mut self) {
        if let Some(id) = self.animation.borrow_mut().take() {
            self.scheduler.borrow_mut().unregister(id);
        }
        let s = self.state.borrow();
        s.mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
}

impl Component for OAuthSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let is_confirm = matches_key(data, "enter") || matches_key(data, "return") || data == "\n";
        let is_cancel = matches_select_cancel(data);
        let cleared = if !is_confirm && !is_cancel { self.state.borrow_mut().clear_pending() } else { false };
        let request = self.state.borrow().request.clone();
        let mut s = self.state.borrow_mut();
        let count = if s.account_provider.is_some() { s.filtered_entries.len() } else { s.filtered.len() };
        let moved = |s: &mut State, f: &dyn Fn(usize) -> usize| {
            s.clear_pending();
            if count > 0 {
                s.selected = f(s.selected);
            }
            s.status = None;
            s.update_list();
        };
        if matches_key(data, "up") {
            moved(&mut s, &|i| if i == 0 { count - 1 } else { i - 1 });
        } else if matches_key(data, "down") {
            moved(&mut s, &|i| if i == count - 1 { 0 } else { i + 1 });
        } else if matches_key(data, "pageUp") {
            moved(&mut s, &|i| i.saturating_sub(MAX_VISIBLE));
        } else if matches_key(data, "pageDown") {
            moved(&mut s, &|i| (i + MAX_VISIBLE).min(count - 1));
        } else if is_confirm {
            let stop = s.select_current();
            drop(s);
            if stop {
                self.stop_validation();
            }
        } else if is_cancel {
            let pending = s.clear_pending();
            if pending {
                s.update_list();
            }
            s.events.borrow_mut().push_back(SelectorEvent::Cancel);
            drop(s);
            self.stop_validation();
        } else {
            let search = s.search.clone();
            let before = search.borrow().value().to_string();
            drop(s);
            search.borrow_mut().handle_input(data);
            let mut s = self.state.borrow_mut();
            if cleared || search.borrow().value() != before {
                s.selected = 0;
                s.status = None;
                s.update_list();
            }
        }
        request();
        true
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn dispose(&mut self) {
        self.stop_validation();
    }

    fn name(&self) -> &'static str {
        "OAuthSelectorComponent"
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn set_focused(&mut self, focused: bool) {
        self.state.borrow().search.borrow_mut().focused = focused;
    }
}
