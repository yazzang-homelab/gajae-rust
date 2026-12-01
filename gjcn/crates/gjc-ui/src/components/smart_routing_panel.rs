//! 스마트 라우팅 패널(원본 `modes/components/model-selector.ts`의 `smartRoutingOnly` 화면 chrome +
//! `modes/components/smart-routing-panel.ts` `SmartRoutingPanelComponent`).
//!
//! 패널은 표시 전용이다: 임시 draft·커서·허용목록 편집·확인 상태만 갖고, 영속 쓰기는 인텐트로 호스트에 넘긴다
//! (원본 `onSelect` 콜백). 원본의 비동기 부분(커밋 중 `committing`, 상태 불명 `isStateUnknown`·공유 무효화,
//! 카탈로그 변경 감지 힌트 갱신, 미커밋 허용목록 페이징)은 이 동기 재구현에 없다.
//!
//! chrome은 `/model` 선택기와 같은 골격이다: 위 DynamicBorder + 경고 힌트 + "Smart routing" 헤더 + `> ` 검색창
//! + 패널 + DynamicBorder. `smartRoutingOnly`라 검색창은 그리기만 하고 입력은 패널로 간다.

use gjc_tui::component::Component;
use gjc_tui::components::{Input, Text};
use gjc_tui::key_input::matches_key;
use gjc_tui::utils::{replace_tabs, truncate_to_width};

use super::dynamic_border::DynamicBorder;
use super::keybinding_matchers::matches_select_cancel;
use super::transcript_viewer::validate_display_line;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 원본 `MAX_PANEL_LINE_WIDTH`.
const MAX_PANEL_LINE_WIDTH: usize = 200;

/// draft로 층 미리보기를 만드는 콜백(원본 `generatePreview`).
pub type PreviewFn = Box<dyn FnMut(&RoutingSetup) -> Result<PreviewTiers, String>>;

/// 패널이 편집하는 setup 초안(원본 `AutoroutingSetup`의 providers·models).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoutingSetup {
    pub providers: Vec<String>,
    /// `None`이면 허용목록 없음("(all labeled models)").
    pub models: Option<Vec<String>>,
}

/// 패널이 보여 주는 생성 미리보기(층별 선택자 사슬, 빈 층은 빈 목록).
#[derive(Clone, Debug, Default)]
pub struct PreviewTiers {
    pub fast: Vec<String>,
    pub balanced: Vec<String>,
    pub strong: Vec<String>,
}

/// 패널이 호스트에 넘기는 쓰기 인텐트(원본 `SmartRoutingIntent`).
#[derive(Clone, Debug)]
pub enum SmartRoutingIntent {
    /// `a`: draft를 쓴다. `confirm_hand_edit`은 손편집 확인 뒤 재발급이다.
    Apply { draft: RoutingSetup, confirm_hand_edit: bool },
    /// `r`: 기록 전역 setup을 현재 카탈로그로 다시 생성해 쓴다.
    Refresh { confirm_hand_edit: bool },
    /// `c` 확인 뒤: 생성 층·setup·출처를 지운다.
    Clear,
    /// `t`: 전역 enabled를 토글한다.
    Toggle { enabled: bool },
}

/// 손편집 확인이 뜬 인텐트가 Refresh일 때 패널이 보여 주는 자료(원본 hand-edit 확인의 `pendingIntent.preview`).
pub struct PendingRefresh {
    /// 기록 전역 허용목록(`"(all labeled models)"`면 `None`).
    pub models: Option<Vec<String>>,
    /// 기록 전역 공급자를 카탈로그 차례로 건 목록.
    pub providers: Vec<String>,
    /// 재생 미리보기의 층.
    pub tiers: PreviewTiers,
}

/// 호스트가 커밋 뒤 패널에 돌려주는 갱신 상태(원본 `refreshSmartRoutingState`).
pub struct PanelState {
    pub setup: RoutingSetup,
    pub enabled: bool,
    /// `task.autorouting`의 setup·provenance·tiers가 하나라도 있다.
    pub generated_setup: bool,
    pub provenance_recorded: bool,
    pub stale: bool,
    /// 선언 공급자가 현재 우선순위와 상대 순서가 다르다.
    pub order_reordered: bool,
    /// 선언 공급자가 카탈로그에 없다.
    pub order_missing: Vec<String>,
    /// 커밋된 값과 병합 설정이 다르다(프로젝트 계층이 가리는 경우).
    pub effective_differs: bool,
    /// 새 미리보기(생성 실패는 오류 문구).
    pub preview: Result<PreviewTiers, String>,
}

/// 패널 생성 인자(원본 `SmartRoutingPanelOptions` + 선택기 chrome의 힌트).
pub struct PanelOptions {
    pub hint: String,
    pub setup: RoutingSetup,
    pub enabled: bool,
    pub generated_setup: bool,
    pub provenance_recorded: bool,
    pub stale: bool,
    pub order_reordered: bool,
    pub order_missing: Vec<String>,
    pub read_only: bool,
    /// 커밋된 값과 병합 설정이 다르다(프로젝트 계층이 가리는 경우; 열 때는 항상 false).
    pub effective_differs: bool,
    /// 첫 미리보기(열 때 호스트가 만든다).
    pub preview: Result<PreviewTiers, String>,
    /// draft가 바뀔 때 새 미리보기를 만든다(원본 `generatePreview`).
    pub generate_preview: PreviewFn,
    /// 쓰기 인텐트(큐에 실어 호스트가 처리한다).
    pub on_intent: Box<dyn FnMut(SmartRoutingIntent)>,
    pub on_cancel: Box<dyn FnMut()>,
}

/// 원본 `SmartRoutingPanelMode` 중 보이는 것(`committing`은 동기라 안 보인다).
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Editing,
    Confirming,
    Done,
    Error,
}

/// 원본 `SmartRoutingConfirmation`: `clear` 또는 손편집(`hand-edit`).
enum Confirmation {
    Clear,
    /// Enter가 기다리는 인텐트(원본 `pendingIntent`): Apply는 사용자 draft를, Refresh는 기록 재생을 다시 보낸다.
    HandEdit { draft: RoutingSetup, pending_refresh: Option<PendingRefresh> },
}

/// 원본 `displaySafe`: 탭 치환 → 제어열 제거 → 200폭 자르기.
fn display_safe(text: &str) -> String {
    let clean = validate_display_line(&replace_tabs(text));
    truncate_to_width(&clean, MAX_PANEL_LINE_WIDTH, gjc_tui::text::Ellipsis::Unicode, false)
}

/// 원본 `formatTier`.
fn format_tier(tier: &str, selectors: &[String]) -> String {
    display_safe(&format!("{tier}: {}", if selectors.is_empty() { "(empty; manual fallback)".to_string() } else { selectors.join(", ") }))
}

fn is_printable(data: &str) -> bool {
    data.encode_utf16().count() == 1 && data >= " " && data != "\x7f"
}

fn is_backspace(data: &str) -> bool {
    data == "\x7f" || data == "\x08"
}

/// 스마트 라우팅 패널 컴포넌트(선택기 chrome 포함).
pub struct SmartRoutingPanel {
    hint: String,
    search: Input,
    draft: RoutingSetup,
    enabled: bool,
    generated_setup: bool,
    provenance_recorded: bool,
    stale: bool,
    order_reordered: bool,
    order_missing: Vec<String>,
    effective_differs: bool,
    read_only: bool,
    preview: Result<PreviewTiers, String>,
    mode: Mode,
    confirmation: Option<Confirmation>,
    provider_cursor: usize,
    allowlist_editing: bool,
    allowlist_buffer: String,
    status: String,
    error: String,
    generate_preview: PreviewFn,
    on_intent: Box<dyn FnMut(SmartRoutingIntent)>,
    on_cancel: Box<dyn FnMut()>,
}

impl SmartRoutingPanel {
    pub fn new(options: PanelOptions) -> Self {
        Self {
            hint: options.hint,
            search: Input::new(),
            draft: options.setup,
            enabled: options.enabled,
            generated_setup: options.generated_setup,
            provenance_recorded: options.provenance_recorded,
            stale: options.stale,
            order_reordered: options.order_reordered,
            order_missing: options.order_missing,
            effective_differs: options.effective_differs,
            read_only: options.read_only,
            preview: options.preview,
            mode: Mode::Editing,
            confirmation: None,
            provider_cursor: 0,
            allowlist_editing: false,
            allowlist_buffer: String::new(),
            status: String::new(),
            error: String::new(),
            generate_preview: options.generate_preview,
            on_intent: options.on_intent,
            on_cancel: options.on_cancel,
        }
    }

    /// 원본 `#recomputePreview`: draft로 새 미리보기를 만들고 실패는 `#error`로 둔다.
    fn recompute_preview(&mut self) {
        self.error.clear();
        match (self.generate_preview)(&self.draft) {
            Ok(tiers) => {
                self.preview = Ok(tiers);
            }
            Err(message) => {
                self.preview = Err(message.clone());
                self.error = message;
            }
        }
    }

    /// 원본 `refreshState`(`#refreshSmartRoutingUi`): 커밋 뒤 저장 스냅샷으로 draft·지표를 갈고 편집 상태를 푼다.
    fn refresh_state(&mut self, state: PanelState) {
        self.draft = state.setup;
        self.enabled = state.enabled;
        self.generated_setup = state.generated_setup;
        self.provenance_recorded = state.provenance_recorded;
        self.stale = state.stale;
        self.order_reordered = state.order_reordered;
        self.order_missing = state.order_missing;
        self.effective_differs = state.effective_differs;
        self.preview = state.preview;
        self.provider_cursor = self.provider_cursor.min(self.draft.providers.len().saturating_sub(1));
        self.mode = Mode::Editing;
        self.confirmation = None;
        self.status.clear();
        self.error.clear();
    }

    /// 원본 `#emit`의 성공 끝: 갱신 뒤 `done`과 인텐트별 문구.
    pub fn committed(&mut self, state: PanelState, intent: &SmartRoutingIntent) {
        self.refresh_state(state);
        self.mode = Mode::Done;
        self.status = match intent {
            SmartRoutingIntent::Clear => "Global generated setup cleared.".to_string(),
            SmartRoutingIntent::Toggle { enabled } => format!("Global enabled updated: {}.", if *enabled { "yes" } else { "no" }),
            _ => "Global smart-routing settings updated.".to_string(),
        };
    }

    /// 원본 `#emit`의 오류 끝: apply/refresh는 새 미리보기로 편집에 돌아오고 나머지는 `error`로 멈춘다.
    pub fn intent_failed(&mut self, message: &str, intent: &SmartRoutingIntent) {
        match intent {
            SmartRoutingIntent::Apply { .. } | SmartRoutingIntent::Refresh { .. } => {
                self.mode = Mode::Editing;
                match (self.generate_preview)(&self.draft) {
                    Ok(tiers) => {
                        self.preview = Ok(tiers);
                        self.error = format!("{message} A fresh preview is shown; review it before applying again.");
                    }
                    Err(_) => {
                        self.preview = Err(message.to_string());
                        self.error = format!("{message} Preview generation failed; edit the setup to prepare again.");
                    }
                }
                self.status.clear();
            }
            _ => {
                self.mode = Mode::Error;
                self.error = message.to_string();
                self.status.clear();
            }
        }
    }

    /// 원본 hand-edit 확인 진입(`mode="confirming"`, `confirmation="hand-edit"`).
    pub fn ask_hand_edit(&mut self, pending_refresh: Option<PendingRefresh>) {
        self.mode = Mode::Confirming;
        self.confirmation = Some(Confirmation::HandEdit { draft: self.draft.clone(), pending_refresh });
        self.status.clear();
        self.error.clear();
    }

    /// 원본 `handleInput`의 편집 중 키.
    fn handle_editing(&mut self, data: &str) {
        if matches_select_cancel(data) {
            (self.on_cancel)();
            return;
        }
        if self.read_only {
            return;
        }
        if data == "m" || data == "M" {
            self.allowlist_editing = true;
            self.allowlist_buffer = self.draft.models.as_ref().map(|m| m.join(", ")).unwrap_or_default();
            return;
        }
        if data == "x" || data == "X" {
            if self.draft.providers.len() <= 1 {
                self.error = "At least one provider must remain declared.".to_string();
                return;
            }
            self.draft.providers.remove(self.provider_cursor);
            self.provider_cursor = self.provider_cursor.min(self.draft.providers.len() - 1);
            self.recompute_preview();
            return;
        }
        if matches_key(data, "up") {
            if self.provider_cursor > 0 {
                self.draft.providers.swap(self.provider_cursor - 1, self.provider_cursor);
                self.provider_cursor -= 1;
                self.recompute_preview();
            }
            return;
        }
        if matches_key(data, "down") {
            if self.provider_cursor + 1 < self.draft.providers.len() {
                self.draft.providers.swap(self.provider_cursor, self.provider_cursor + 1);
                self.provider_cursor += 1;
                self.recompute_preview();
            }
            return;
        }
        if data == "a" || data == "A" {
            // 원본 `#emit`: 미리보기가 깨져 있으면 쓰기 요청을 보내지 않는다.
            if self.preview.is_err() {
                self.error = "Preview unavailable; edit the setup to generate and review a fresh preview.".to_string();
                return;
            }
            let draft = self.draft.clone();
            (self.on_intent)(SmartRoutingIntent::Apply { draft, confirm_hand_edit: false });
            return;
        }
        if data == "r" || data == "R" {
            (self.on_intent)(SmartRoutingIntent::Refresh { confirm_hand_edit: false });
            return;
        }
        if data == "t" || data == "T" {
            (self.on_intent)(SmartRoutingIntent::Toggle { enabled: !self.enabled });
            return;
        }
        if data == "c" || data == "C" {
            // 원본 `#beginClearConfirmation`.
            self.mode = Mode::Confirming;
            self.confirmation = Some(Confirmation::Clear);
        }
    }

    /// 원본 `handleInput`의 확인 상태: Esc는 편집으로, Enter는 확인된 인텐트 재발급.
    fn handle_confirming(&mut self, data: &str) {
        if matches_select_cancel(data) {
            self.confirmation = None;
            self.mode = Mode::Editing;
            return;
        }
        if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            match self.confirmation.take() {
                Some(Confirmation::Clear) => (self.on_intent)(SmartRoutingIntent::Clear),
                Some(Confirmation::HandEdit { draft, pending_refresh }) => {
                    let intent = if pending_refresh.is_some() {
                        SmartRoutingIntent::Refresh { confirm_hand_edit: true }
                    } else {
                        SmartRoutingIntent::Apply { draft, confirm_hand_edit: true }
                    };
                    (self.on_intent)(intent);
                }
                None => {}
            }
            self.mode = Mode::Editing;
        }
    }

    /// 원본 `handleInput`의 허용목록 편집: Enter 확정(`#commitAllowlistBuffer`), Esc·backspace·인쇄키.
    fn handle_allowlist(&mut self, data: &str) {
        if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            let mut seen = std::collections::HashSet::new();
            let values: Vec<String> = self
                .allowlist_buffer
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty() && seen.insert(v.clone()))
                .collect();
            self.draft.models = (!values.is_empty()).then_some(values);
            self.allowlist_editing = false;
            self.allowlist_buffer.clear();
            self.recompute_preview();
            return;
        }
        if matches_select_cancel(data) {
            self.allowlist_editing = false;
            self.allowlist_buffer.clear();
            return;
        }
        if is_backspace(data) {
            self.allowlist_buffer.pop();
            return;
        }
        if is_printable(data) {
            self.allowlist_buffer.push_str(data);
        }
    }

    /// 패널 본문(원본 `#render`).
    fn lines(&self) -> Vec<String> {
        let t = theme();
        let mut out = vec![t.fg(ThemeColor::Accent, "Smart routing setup")];
        out.push(t.fg(ThemeColor::Muted, "Declare providers in priority order; generated chains are deterministic."));
        if self.read_only {
            out.push(t.fg(ThemeColor::Warning, "Read-only: temporary or --models-scoped sessions cannot write autorouting."));
        }
        if self.effective_differs {
            out.push(t.fg(ThemeColor::Muted, "Committed preview is global; effective settings currently differ."));
        }
        if self.stale {
            out.push(t.fg(ThemeColor::Warning, "Stale generated setup: catalog/map or hand-edited tiers differ from provenance."));
        }
        if self.order_reordered {
            out.push(t.fg(ThemeColor::Muted, "Provider priority changed since this setup was generated. Press r to refresh."));
        }
        if !self.order_missing.is_empty() {
            out.push(t.fg(ThemeColor::Muted, &display_safe(&format!("Declared providers missing from the catalog: {}", self.order_missing.join(", ")))));
        }
        if self.provenance_recorded {
            out.push(t.fg(ThemeColor::Dim, "Provenance recorded for this generated setup."));
        }
        out.push(String::new());
        out.push(t.fg(ThemeColor::Muted, &format!("Effective enabled: {}", if self.enabled { "yes" } else { "no" })));
        out.push(t.fg(ThemeColor::Muted, &format!("Effective generated setup: {}", if self.generated_setup { "present" } else { "absent" })));
        out.push(t.fg(ThemeColor::Muted, "Providers (↑/↓ reorder; x removes; m edits allowlist):"));
        for (index, provider) in self.draft.providers.iter().enumerate() {
            let prefix = if index == self.provider_cursor { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("nav.cursor"))) } else { "  ".to_string() };
            out.push(format!("{prefix}{}", display_safe(provider)));
        }
        if self.draft.providers.is_empty() {
            out.push(t.fg(ThemeColor::Error, "  No providers declared."));
        }
        if self.allowlist_editing {
            out.push(t.fg(ThemeColor::Accent, &display_safe(&format!("Allowlist: {}", if self.allowlist_buffer.is_empty() { "(all models)" } else { &self.allowlist_buffer }))));
            out.push(t.fg(ThemeColor::Muted, "  Type provider/model values separated by commas, then Enter."));
        } else {
            out.push(t.fg(
                ThemeColor::Dim,
                &display_safe(&format!("Allowlist: {}", self.draft.models.as_ref().filter(|m| !m.is_empty()).map(|m| m.join(", ")).unwrap_or_else(|| "(all labeled models)".to_string()))),
            ));
        }
        out.push(String::new());
        let pending_refresh = match &self.confirmation {
            Some(Confirmation::HandEdit { pending_refresh, .. }) => pending_refresh.as_ref(),
            _ => None,
        };
        if let Some(pending) = pending_refresh {
            out.push(t.fg(ThemeColor::Warning, &display_safe(&format!("Pending refresh uses recorded global providers: {}", pending.providers.join(", ")))));
            out.push(t.fg(
                ThemeColor::Warning,
                &display_safe(&format!(
                    "Pending refresh uses recorded global allowlist: {}",
                    pending.models.as_ref().filter(|m| !m.is_empty()).map(|m| m.join(", ")).unwrap_or_else(|| "(all labeled models)".to_string())
                )),
            ));
        }
        // 원본 `#visiblePreview`: refresh 확인 대기 중에는 그 인텐트의 미리보기를 보여 준다.
        let visible: Option<&PreviewTiers> = pending_refresh.map(|p| &p.tiers).or(self.preview.as_ref().ok());
        out.push(t.fg(ThemeColor::Muted, if visible.is_some() { "Preview:" } else { "Preview invalid; regenerate before applying:" }));
        if let Some(tiers) = visible {
            out.push(format!("  {}", format_tier("fast", &tiers.fast)));
            out.push(format!("  {}", format_tier("balanced", &tiers.balanced)));
            out.push(format!("  {}", format_tier("strong", &tiers.strong)));
        }
        if !self.status.is_empty() {
            out.push(t.fg(ThemeColor::Success, &display_safe(&self.status)));
        }
        if !self.error.is_empty() {
            out.push(t.fg(ThemeColor::Error, &display_safe(&self.error)));
        }
        match self.confirmation {
            Some(Confirmation::Clear) => out.push(t.fg(ThemeColor::Warning, "Clear global generated tiers, setup, and provenance? Enter confirms; Esc cancels.")),
            Some(Confirmation::HandEdit { .. }) => out.push(t.fg(ThemeColor::Warning, "Stored tiers were hand-edited. Regenerate and replace them? Enter confirms; Esc cancels.")),
            None => {}
        }
        out.push(String::new());
        out.push(t.fg(ThemeColor::Muted, if self.read_only { "Esc: cancel" } else { "a: apply · r: refresh · t: toggle · c: clear · Esc: cancel" }));
        out
    }
}

impl Component for SmartRoutingPanel {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let t = theme();
        let text = |s: &str| Text::new(s, 0, 0, None).render(width);
        let mut out = DynamicBorder::new(None).render(width);
        out.push(String::new());
        out.extend(text(&t.fg(ThemeColor::Warning, &self.hint)));
        out.push(String::new());
        out.extend(text(&t.fg(ThemeColor::Accent, "Smart routing")));
        out.push(String::new());
        out.extend(self.search.render(width));
        out.push(String::new());
        for line in self.lines() {
            if line.is_empty() {
                out.push(String::new());
            } else {
                out.extend(text(&line));
            }
        }
        out.push(String::new());
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        match self.mode {
            Mode::Done | Mode::Error => {
                if matches_select_cancel(data) {
                    (self.on_cancel)();
                }
            }
            Mode::Confirming => self.handle_confirming(data),
            Mode::Editing => {
                if self.allowlist_editing {
                    self.handle_allowlist(data);
                } else {
                    self.handle_editing(data);
                }
            }
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "SmartRoutingPanelComponent"
    }
}
