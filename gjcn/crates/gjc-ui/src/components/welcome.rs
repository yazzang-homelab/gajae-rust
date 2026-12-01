//! 시작 화면(원본 `modes/components/welcome.ts`): 발톱 로고·명령 단서·LSP·세션 흔적을 두 칸 상자에 그린다.
//!
//! 원본과 다른 점(이유):
//! - 빌드 라벨(`formatBuildLabel()`)은 빌드 메타데이터를 읽는 모듈이 이 crate에 없어 `build_label`을 호출자가 준다(원본도 옵션으로 덮어쓸 수 있다).
//! - 시작 애니메이션의 `setInterval`은 이식하지 않았다. 시계(`performance.now`)는 `clock`으로 주입하고, 주기 호출은 호출자가 `tick`을 부른다(원본 타이머 본문과 같다).
//! - 트루컬러 여부(`TERMINAL.trueColor`)는 `true_color` 옵션으로 받는다.

use std::rc::Rc;
use std::sync::OnceLock;

use gjc_tui::component::Component;
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::{padding, truncate_to_width, visible_width};
use regex::Regex;

use super::keybinding_hints::{KeyDisplayContext, format_key_hint};
use crate::js::{js_round, js_trim, sanitize_status_text};
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

const APP_NAME: &str = "gjc";
const WELCOME_STATIC_RIGHT_ROWS_EXCLUDING_DYNAMIC_SECTIONS: usize = 9;
const WELCOME_LSP_LABEL_CAP: usize = 256;
const DEFAULT_WHATS_NEW_ROWS: usize = 3;
const MAX_WHATS_NEW_ROWS: usize = 12;
const INTRO_MS: f64 = 3000.0;
const INTRO_SWEEPS: f64 = 2.5;
const INTRO_SHINE_TRAVERSALS: f64 = 3.0;
const SHINE_HALF_WIDTH: f64 = 0.18;

#[derive(Clone, Debug)]
pub struct RecentSession {
    pub name: String,
    pub time_ago: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspStatus {
    Idle,
    Ready,
    Error,
    Connecting,
}

#[derive(Clone, Debug)]
pub struct LspServerInfo {
    pub name: String,
    pub status: LspStatus,
    pub file_types: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WelcomeLogoMode {
    Unicode,
    Square,
    Ascii,
}

#[derive(Clone)]
pub struct WelcomeOptions {
    pub get_viewport_rows: Option<Rc<dyn Fn() -> Option<f64>>>,
    pub get_reserved_bottom_rows: Option<Rc<dyn Fn(usize) -> f64>>,
    pub changelog_markdown: Option<String>,
    pub right_gutter_width: f64,
    pub collapse_changelog: bool,
    pub build_label: String,
    pub key_display_context: KeyDisplayContext,
    pub reduced_motion: bool,
    pub true_color: bool,
    /// 원본 `performance.now()`.
    pub clock: Rc<dyn Fn() -> f64>,
    /// 플랫폼이 win32인지(줄바꿈 키 안내가 달라진다).
    pub win32: bool,
}

const RED_CLAW_LOGO: [&str; 6] = [
    "╭────────────────╮        ╭────────╮",
    "╰──────╮      ╭──╯     ╭──╯  ╭─────╯",
    "       ╰──────╯    ╭───╯  ╭──╯      ",
    "       ╭──────╮    ╰───╮  ╰──╮      ",
    "╭──────╯      ╰──╮     ╰──╮  ╰─────╮",
    "╰────────────────╯        ╰────────╯",
];
const SQUARE_CLAW_LOGO: [&str; 6] = [
    "┌────────────────┐        ┌────────┐",
    "└──────┐      ┌──┘     ┌──┘  ┌─────┘",
    "       └──────┘    ┌───┘  ┌──┘      ",
    "       ┌──────┐    └───┐  └──┐      ",
    "┌──────┘      └──┐     └──┐  └─────┐",
    "└────────────────┘        └────────┘",
];
const ASCII_CLAW_LOGO: [&str; 6] = [
    "+----------------+        +--------+",
    "+------+      +--+     +--+  +-----+",
    "       +------+    +---+  +--+      ",
    "       +------+    +---+  +--+      ",
    "+------+      +--+     +--+  +-----+",
    "+----------------+        +--------+",
];
const GRADIENT_STOPS: [[f64; 3]; 5] = [[127.0, 29.0, 29.0], [220.0, 38.0, 38.0], [249.0, 115.0, 22.0], [255.0, 138.0, 101.0], [255.0, 215.0, 168.0]];
const GRADIENT_RAMP_256: [u32; 7] = [52, 88, 124, 160, 202, 209, 215];

/// 원본 `gradientLogo`: 대각선 다단 그라디언트와 선택적 광택 띠.
fn gradient_logo(lines: &[&str], phase: f64, shine: Option<(f64, f64)>, true_color: bool) -> Vec<String> {
    let reset = "\x1b[0m";
    let rows = lines.len();
    let cols = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let span = (cols + rows - 1).max(1) as f64;
    let (shine_strength, shine_pos) = match shine {
        Some((s, p)) if s > 0.0 => (s, p),
        Some((_, p)) => (0.0, p),
        None => (0.0, 0.0),
    };
    let color_at = |t: f64| -> String {
        if true_color {
            let seg = t * (GRADIENT_STOPS.len() - 1) as f64;
            let i = ((GRADIENT_STOPS.len() - 2) as f64).min(seg.floor()) as usize;
            let f = seg - i as f64;
            let (a, b) = (GRADIENT_STOPS[i], GRADIENT_STOPS[i + 1]);
            let mut c = [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f];
            if shine_strength > 0.0 {
                let dist = (t - shine_pos).abs();
                let intensity = (1.0 - dist / SHINE_HALF_WIDTH).max(0.0) * shine_strength;
                if intensity > 0.0 {
                    for v in &mut c {
                        *v += (255.0 - *v) * intensity;
                    }
                }
            }
            format!("\x1b[38;2;{};{};{}m", js_round(c[0]), js_round(c[1]), js_round(c[2]))
        } else {
            let last = GRADIENT_RAMP_256.len() - 1;
            let mut idx = last.min(((t * last as f64 + 0.5).floor()).max(0.0) as usize);
            if shine_strength > 0.0 {
                let dist = (t - shine_pos).abs();
                let intensity = (1.0 - dist / SHINE_HALF_WIDTH).max(0.0) * shine_strength;
                if intensity > 0.5 {
                    idx = last;
                }
            }
            format!("\x1b[38;5;{}m", GRADIENT_RAMP_256[idx])
        }
    };
    lines
        .iter()
        .enumerate()
        .map(|(y, line)| {
            let mut result = String::new();
            for (x, ch) in line.chars().enumerate() {
                if ch == ' ' {
                    result.push(ch);
                    continue;
                }
                let base = (x + (rows - 1 - y)) as f64 / span;
                let t = (((base + phase) % 1.0) + 1.0) % 1.0;
                result.push_str(&color_at(t));
                result.push(ch);
                result.push_str(reset);
            }
            result
        })
        .collect()
}

fn flow_key_items(win32: bool) -> [(&'static str, &'static str); 10] {
    let newline_key = if win32 { "alt+enter" } else { "ctrl+j" };
    [("/", "commands"), ("#", "actions"), ("!", "shell"), ("$", "python"), ("?", "keymap"), ("ctrl+l", "model"), ("shift+tab", "reasoning"), ("tab", "complete"), (newline_key, "newline"), ("ctrl+c", "clear")]
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub struct WelcomeComponent {
    version: String,
    model_name: String,
    provider_name: String,
    recent_sessions: Vec<RecentSession>,
    lsp_servers: Vec<LspServerInfo>,
    logo_mode: WelcomeLogoMode,
    options: WelcomeOptions,
    anim_start: Option<f64>,
}

impl WelcomeComponent {
    pub fn new(version: &str, model_name: &str, provider_name: &str, recent_sessions: Vec<RecentSession>, lsp_servers: Vec<LspServerInfo>, logo_mode: WelcomeLogoMode, options: WelcomeOptions) -> Self {
        Self { version: version.into(), model_name: model_name.into(), provider_name: provider_name.into(), recent_sessions, lsp_servers, logo_mode, options, anim_start: None }
    }

    /// 한 번 도는 시작 애니메이션을 켠다(다시 부르면 처음부터).
    pub fn play_intro(&mut self, request_render: &dyn Fn()) {
        self.anim_start = None;
        if self.options.reduced_motion {
            request_render();
            return;
        }
        self.anim_start = Some((self.options.clock)());
        request_render();
    }

    /// 원본 `setInterval` 본문: 끝났으면 멈추고 다시 그리게 한다. 애니메이션 중이면 `true`.
    pub fn tick(&mut self, request_render: &dyn Fn()) -> bool {
        let Some(start) = self.anim_start else { return false };
        if (self.options.clock)() - start >= INTRO_MS {
            self.anim_start = None;
        }
        request_render();
        self.anim_start.is_some()
    }

    pub fn set_model(&mut self, model_name: &str, provider_name: &str) {
        self.model_name = model_name.into();
        self.provider_name = provider_name.into();
    }

    pub fn set_recent_sessions(&mut self, sessions: Vec<RecentSession>) {
        self.recent_sessions = sessions;
    }

    pub fn set_lsp_servers(&mut self, servers: Vec<LspServerInfo>) {
        self.lsp_servers = servers;
    }

    fn logo_lines(&self) -> &'static [&'static str; 6] {
        match self.logo_mode {
            WelcomeLogoMode::Ascii => &ASCII_CLAW_LOGO,
            WelcomeLogoMode::Square => &SQUARE_CLAW_LOGO,
            WelcomeLogoMode::Unicode => &RED_CLAW_LOGO,
        }
    }

    fn current_logo_frame(&self, logo_lines: &[&str]) -> Vec<String> {
        let rest = || gradient_logo(logo_lines, 0.0, None, self.options.true_color);
        let Some(start) = self.anim_start else { return rest() };
        let elapsed = (self.options.clock)() - start;
        if elapsed >= INTRO_MS {
            return rest();
        }
        let progress = elapsed / INTRO_MS;
        let eased = 1.0 - (1.0 - progress).powi(3);
        let phase = ((((1.0 - eased) * INTRO_SWEEPS) % 1.0) + 1.0) % 1.0;
        let shine_pos = (((progress * INTRO_SHINE_TRAVERSALS) % 1.0) + 1.0) % 1.0;
        let shine_strength = (1.0 - eased).powf(1.5);
        gradient_logo(logo_lines, phase, Some((shine_strength, shine_pos)), self.options.true_color)
    }

    fn right_gutter_width(&self, term_width: usize) -> usize {
        let configured = self.options.right_gutter_width;
        if !configured.is_finite() || configured <= 0.0 {
            return 0;
        }
        (configured.floor() as usize).min(term_width.saturating_sub(4))
    }

    fn target_rows(&self, term_width: usize) -> Option<usize> {
        let viewport = self.options.get_viewport_rows.as_ref().and_then(|f| f()).filter(|v| v.is_finite() && *v > 0.0)?;
        let reserved = self.options.get_reserved_bottom_rows.as_ref().map_or(0.0, |f| f(term_width)).floor().max(0.0);
        Some((viewport.floor() - reserved).max(0.0) as usize)
    }

    fn loading_line(&self) -> String {
        let t = theme();
        let frames = t.spinner_frames();
        let elapsed = self.anim_start.map_or(0.0, |s| (self.options.clock)() - s);
        let frame = if frames.is_empty() { "*".to_string() } else { frames[(elapsed / 100.0).floor() as usize % frames.len()].clone() };
        let label = if self.anim_start.is_none() { "ready" } else { "warming workspace" };
        format!("{} {}", t.fg(ThemeColor::Warning, &frame), t.fg(ThemeColor::Muted, label))
    }

    fn pill(icon: &str, text: &str, color: ThemeColor) -> String {
        let t = theme();
        let safe = sanitize_status_text(text);
        format!("{} {} {} {}", t.fg(ThemeColor::BorderMuted, "["), t.fg(color, icon), t.fg(ThemeColor::Muted, &safe), t.fg(ThemeColor::BorderMuted, "]"))
    }

    fn center_text(text: &str, width: usize) -> String {
        let vis = visible_width(text);
        if vis >= width {
            return truncate_to_width(text, width, Ellipsis::Unicode, false);
        }
        let left = (width - vis) / 2;
        format!("{}{text}{}", padding(left), padding(width - vis - left))
    }

    fn fit_to_width(s: &str, width: usize) -> String {
        let vis = visible_width(s);
        if vis > width {
            // 원본은 줄임표 인자로 null을 주고, 이는 기본(유니코드 …)이다.
            return truncate_to_width(s, width, Ellipsis::Unicode, true);
        }
        format!("{s}{}", padding(width - vis))
    }

    fn fit_block(lines: Vec<String>, rows: usize, center: bool) -> Vec<String> {
        if rows == 0 {
            return Vec::new();
        }
        let t = theme();
        let clipped: Vec<String> = if lines.len() > rows {
            if rows == 1 { vec![t.fg(ThemeColor::Dim, " …")] } else { lines[..rows - 1].iter().cloned().chain([t.fg(ThemeColor::Dim, " …")]).collect() }
        } else {
            lines
        };
        let missing = rows - clipped.len();
        if missing == 0 {
            return clipped;
        }
        let top = if center { missing / 2 } else { 0 };
        let mut out = vec![String::new(); top];
        out.extend(clipped);
        out.extend(vec![String::new(); missing - top]);
        out
    }

    fn flow_key_item_text(&self, key: &str, label: &str) -> String {
        let t = theme();
        format!("{}{}", t.fg(ThemeColor::Dim, &format_key_hint(key, self.options.key_display_context)), t.fg(ThemeColor::Muted, &format!(" {label}")))
    }

    fn flow_key_rows(&self, width: usize) -> Vec<String> {
        let t = theme();
        let content_width = width.saturating_sub(1).max(1);
        let separator = format!(" {} ", t.fg(ThemeColor::Dim, "·"));
        let mut rows: Vec<String> = Vec::new();
        let mut current = String::new();
        for (key, label) in flow_key_items(self.options.win32) {
            let segment = self.flow_key_item_text(key, label);
            let next = if current.is_empty() { segment.clone() } else { format!("{current}{separator}{segment}") };
            if !current.is_empty() && visible_width(&next) > content_width {
                rows.push(format!(" {current}"));
                current = segment;
            } else {
                current = next;
            }
        }
        if !current.is_empty() {
            rows.push(format!(" {current}"));
        }
        if rows.is_empty() { vec![format!(" {}", t.fg(ThemeColor::Dim, "No flow keys"))] } else { rows }
    }

    fn flow_key_lines(&self, width: usize, max_rows: usize) -> Vec<String> {
        let t = theme();
        let rows = self.flow_key_rows(width);
        let limit = max_rows.max(1);
        if rows.len() <= limit {
            return rows;
        }
        if limit == 1 {
            let (key, label) = flow_key_items(self.options.win32)[0];
            let first = self.flow_key_item_text(key, label);
            return vec![Self::fit_to_width(&format!(" {first} {}{}", t.fg(ThemeColor::Dim, "· … "), t.bold("/help")), width)];
        }
        let mut out: Vec<String> = rows[..limit - 1].to_vec();
        out.push(format!(" {}", t.fg(ThemeColor::Dim, &format!("… {} for more", t.bold("/help")))));
        out
    }

    fn session_baseline_rows(&self) -> usize {
        if self.recent_sessions.is_empty() { 1 } else { self.recent_sessions.len().min(3) }
    }

    fn flow_key_row_limit(&self, target_content_rows: Option<usize>, changelog: usize, lsp: usize, right_width: usize) -> usize {
        let preferred = self.flow_key_rows(right_width).len();
        let Some(target) = target_content_rows else { return preferred };
        let available = target as i64 - WELCOME_STATIC_RIGHT_ROWS_EXCLUDING_DYNAMIC_SECTIONS as i64 - changelog as i64 - lsp as i64 - self.session_baseline_rows() as i64;
        1.max((preferred as i64).min(available)) as usize
    }

    fn whats_new_row_limit(&self, target_content_rows: Option<usize>, lsp: usize, flow: usize) -> usize {
        let Some(target) = target_content_rows else { return 5 };
        let dynamic = 1.max(target as i64 - WELCOME_STATIC_RIGHT_ROWS_EXCLUDING_DYNAMIC_SECTIONS as i64 - flow as i64 - lsp as i64);
        let after_sessions = 1.max(dynamic - self.session_baseline_rows() as i64);
        let spare = 0.max(after_sessions - DEFAULT_WHATS_NEW_ROWS as i64);
        1.max((MAX_WHATS_NEW_ROWS as i64).min(after_sessions).min(DEFAULT_WHATS_NEW_ROWS as i64 + spare / 2)) as usize
    }

    fn session_trail_limit(&self, target_content_rows: Option<usize>, changelog: usize, lsp: usize, flow: usize) -> usize {
        if self.recent_sessions.is_empty() {
            return 0;
        }
        let default_limit = self.recent_sessions.len().min(3);
        let Some(target) = target_content_rows else { return default_limit };
        let with_default = WELCOME_STATIC_RIGHT_ROWS_EXCLUDING_DYNAMIC_SECTIONS + changelog + flow + lsp + default_limit;
        let extra = target.saturating_sub(with_default);
        self.recent_sessions.len().min(default_limit + extra)
    }

    fn session_trail_lines(&self, right_width: usize, limit: usize) -> Vec<String> {
        let t = theme();
        if self.recent_sessions.is_empty() {
            return vec![format!(" {}", t.fg(ThemeColor::Dim, "No saved trails"))];
        }
        let bullet_prefix = format!(" {} ", t.md().bullet);
        let prefix_width = visible_width(&bullet_prefix);
        self.recent_sessions
            .iter()
            .take(limit)
            .map(|s| {
                let time_suffix = format!(" ({})", s.time_ago);
                let budget = right_width.saturating_sub(prefix_width + visible_width(&time_suffix)).max(1);
                let name = if visible_width(&s.name) > budget { truncate_to_width(&s.name, budget, Ellipsis::Unicode, false) } else { s.name.clone() };
                format!("{}{}{}", t.fg(ThemeColor::Dim, &bullet_prefix), t.fg(ThemeColor::Muted, &name), t.fg(ThemeColor::Dim, &time_suffix))
            })
            .collect()
    }

    fn whats_new_lines(&self, width: usize, max_rows: usize) -> Vec<String> {
        let t = theme();
        let row_limit = max_rows.max(1);
        let changelog = self.options.changelog_markdown.as_deref().map(js_trim).unwrap_or("");
        if changelog.is_empty() {
            return vec![format!(" {}", t.fg(ThemeColor::Dim, "Ready for your next prompt"))];
        }
        let version = self.latest_changelog_version(changelog);
        let updated = || vec![format!(" {}", t.fg(ThemeColor::Muted, &format!("Updated to v{version}"))), format!(" {}", t.fg(ThemeColor::Dim, &format!("Use {} for details", t.bold("/changelog"))))];
        if self.options.collapse_changelog {
            return updated().into_iter().take(row_limit).collect();
        }
        let items = changelog_items(changelog);
        if items.is_empty() {
            return updated().into_iter().take(row_limit).collect();
        }
        let prefix = format!(" {} ", t.md().bullet);
        let text_width = width.saturating_sub(visible_width(&prefix)).max(1);
        let visible_count = if items.len() > row_limit { 1.max(row_limit - 1) } else { row_limit };
        let mut visible: Vec<String> = items
            .iter()
            .take(visible_count)
            .map(|item| {
                let text = if visible_width(item) > text_width { truncate_to_width(item, text_width, Ellipsis::Unicode, false) } else { item.clone() };
                format!("{}{}", t.fg(ThemeColor::Dim, &prefix), t.fg(ThemeColor::Muted, &text))
            })
            .collect();
        if items.len() > visible.len() && visible.len() < row_limit {
            visible.push(format!(" {}", t.fg(ThemeColor::Dim, &format!("… {} for full notes", t.bold("/changelog")))));
        }
        visible
    }

    fn latest_changelog_version(&self, markdown: &str) -> String {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r"##\s+\[?(\d+\.\d+\.\d+)\]?").unwrap());
        re.captures(markdown).map_or_else(|| self.version.clone(), |c| c[1].to_string())
    }

    fn with_right_gutter(lines: Vec<String>, gutter: usize) -> Vec<String> {
        if gutter == 0 {
            return lines;
        }
        let pad = padding(gutter);
        lines.into_iter().map(|l| l + &pad).collect()
    }
}

/// 원본 `#changelogItems`.
fn changelog_items(markdown: &str) -> Vec<String> {
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static RULE: OnceLock<Regex> = OnceLock::new();
    static BULLET: OnceLock<Regex> = OnceLock::new();
    static NUMBERED: OnceLock<Regex> = OnceLock::new();
    static QUOTE: OnceLock<Regex> = OnceLock::new();
    let heading = HEADING.get_or_init(|| Regex::new(r"^#{1,6}\s+").unwrap());
    let rule = RULE.get_or_init(|| Regex::new(r"^-{3,}$").unwrap());
    let bullet = BULLET.get_or_init(|| Regex::new(r"^[-*]\s+").unwrap());
    let numbered = NUMBERED.get_or_init(|| Regex::new(r"^\d+\.\s+").unwrap());
    let quote = QUOTE.get_or_init(|| Regex::new(r"^>\s*").unwrap());
    let mut items = Vec::new();
    let mut in_fence = false;
    for raw in markdown.split('\n') {
        let line = js_trim(raw.strip_suffix('\r').unwrap_or(raw));
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() || heading.is_match(line) || rule.is_match(line) {
            continue;
        }
        let a = bullet.replace(line, "");
        let b = numbered.replace(&a, "");
        let c = quote.replace(&b, "");
        let cleaned = strip_markdown(&c);
        if !cleaned.is_empty() {
            items.push(cleaned);
        }
    }
    items
}

/// 원본 `#stripMarkdown`.
fn strip_markdown(text: &str) -> String {
    static RES: OnceLock<[Regex; 5]> = OnceLock::new();
    let res = RES.get_or_init(|| [Regex::new(r"`([^`]+)`").unwrap(), Regex::new(r"\[([^\]]+)\]\([^)]+\)").unwrap(), Regex::new(r"\*\*([^*]+)\*\*").unwrap(), Regex::new(r"__([^_]+)__").unwrap(), Regex::new(r"\*([^*]+)\*").unwrap()]);
    let mut s = text.to_string();
    for re in res {
        s = re.replace_all(&s, "$1").into_owned();
    }
    js_trim(&s.replace(['_', '~'], "")).to_string()
}

impl Component for WelcomeComponent {
    fn render(&mut self, term_width: usize) -> Vec<String> {
        let t = theme();
        let gutter = self.right_gutter_width(term_width);
        let box_width = term_width.saturating_sub(gutter);
        if box_width < 4 {
            return Vec::new();
        }
        let target_rows = self.target_rows(term_width);
        if target_rows == Some(0) {
            return Vec::new();
        }
        let target_content_rows = target_rows.map(|r| r.saturating_sub(2));
        let dual_content_width = box_width as i64 - 3;
        let (min_left, min_right) = (20i64, 24i64);
        let icon = t.icon();
        let model_pill = Self::pill(if icon.model.is_empty() { "model" } else { icon.model }, &self.model_name, ThemeColor::StatusLineModel);
        let provider_pill = Self::pill(if icon.package.is_empty() { "provider" } else { icon.package }, &self.provider_name, ThemeColor::StatusLinePath);
        let logo_src = self.logo_lines();
        let logo_min_width = logo_src.iter().map(|l| visible_width(l)).max().unwrap_or(0) as i64;
        let left_min_content = [min_left, logo_min_width, visible_width("GJC Forge") as i64, visible_width("shape · act · prove") as i64, visible_width(&model_pill) as i64, visible_width(&provider_pill) as i64].into_iter().max().unwrap();
        let even_left = dual_content_width.div_euclid(2);
        let max_left_with_right_min = 1.max(dual_content_width - min_right);
        let desired_left = left_min_content.max(even_left);
        let dual_left = if dual_content_width > min_right { desired_left.min(max_left_with_right_min) } else { 1.max(dual_content_width - 1) };
        let dual_right = 1.max(dual_content_width - dual_left);
        let show_right = dual_left >= left_min_content && dual_right >= min_right;
        let left_col = if show_right { dual_left } else { box_width as i64 - 2 } as usize;
        let right_col = if show_right { dual_right } else { 0 } as usize;

        let logo_colored = self.current_logo_frame(logo_src);
        let mut left_lines: Vec<String> = vec![String::new(), Self::center_text(&t.bold(&t.fg(ThemeColor::Accent, "GJC Forge")), left_col), Self::center_text(&t.fg(ThemeColor::Dim, "shape · act · prove"), left_col), String::new()];
        left_lines.extend(logo_colored.iter().map(|l| Self::center_text(l, left_col)));
        left_lines.push(String::new());
        left_lines.push(Self::center_text(&self.loading_line(), left_col));
        left_lines.push(Self::center_text(&model_pill, left_col));
        left_lines.push(Self::center_text(&provider_pill, left_col));
        left_lines.push(String::new());

        let right_column_width = if show_right { right_col } else { left_col };
        let separator = format!(" {}", t.fg(ThemeColor::Dim, &t.box_round().horizontal.repeat(right_column_width.saturating_sub(2))));
        let mut lsp_lines: Vec<String> = Vec::new();
        if self.lsp_servers.is_empty() {
            lsp_lines.push(format!(" {}", t.fg(ThemeColor::Dim, "No LSP servers")));
        } else {
            for server in self.lsp_servers.iter().take(4) {
                let icon = match server.status {
                    LspStatus::Ready => t.styled_symbol("status.success", ThemeColor::Success),
                    LspStatus::Error => t.styled_symbol("status.error", ThemeColor::Error),
                    _ => t.styled_symbol("status.pending", ThemeColor::Muted),
                };
                let safe_name = if utf16_len(&server.name) > WELCOME_LSP_LABEL_CAP { String::new() } else { sanitize_status_text(&server.name) };
                let safe_types: Vec<String> = server.file_types.iter().take(3).filter(|f| utf16_len(f) <= WELCOME_LSP_LABEL_CAP).map(|f| sanitize_status_text(f)).filter(|f| !f.is_empty()).collect();
                lsp_lines.push(format!(" {icon} {} {}", t.fg(ThemeColor::Muted, &safe_name), t.fg(ThemeColor::Dim, &safe_types.join(" "))));
            }
        }

        let flow_preferred = self.flow_key_rows(right_column_width).len();
        let changelog_limit = self.whats_new_row_limit(target_content_rows, lsp_lines.len(), flow_preferred);
        let changelog_lines = self.whats_new_lines(right_column_width, changelog_limit);
        let flow_limit = self.flow_key_row_limit(target_content_rows, changelog_lines.len(), lsp_lines.len(), right_column_width);
        let flow_lines = self.flow_key_lines(right_column_width, flow_limit);
        let session_limit = self.session_trail_limit(target_content_rows, changelog_lines.len(), lsp_lines.len(), flow_lines.len());
        let session_lines = self.session_trail_lines(right_column_width, session_limit);

        let heading = |s: &str| format!(" {}", t.bold(&t.fg(ThemeColor::Accent, s)));
        let mut right_lines: Vec<String> = vec![String::new(), heading("What's New")];
        right_lines.extend(changelog_lines);
        right_lines.push(separator.clone());
        right_lines.push(heading("Flow keys"));
        right_lines.extend(flow_lines);
        right_lines.push(separator.clone());
        right_lines.push(heading("Project pulse"));
        right_lines.extend(lsp_lines);
        right_lines.push(separator.clone());
        right_lines.push(heading("Session trail"));
        right_lines.extend(session_lines);
        right_lines.push(String::new());

        let content_rows = target_content_rows.unwrap_or(if show_right { left_lines.len().max(right_lines.len()) } else { left_lines.len() + right_lines.len() });
        let output_rows = target_rows.unwrap_or(3.max(content_rows + 2));
        let body_rows = output_rows.saturating_sub(2);

        let round = t.box_round();
        let h_char = round.horizontal;
        let h = t.fg(ThemeColor::Dim, h_char);
        let v = t.fg(ThemeColor::Dim, round.vertical);
        let (tl, tr) = (t.fg(ThemeColor::Dim, round.top_left), t.fg(ThemeColor::Dim, round.top_right));
        let (bl, br) = (t.fg(ThemeColor::Dim, round.bottom_left), t.fg(ThemeColor::Dim, round.bottom_right));

        let mut lines: Vec<String> = Vec::new();
        let title = format!(" {APP_NAME} v{} · {} · GJC Forge ", self.version, self.options.build_label);
        let title_prefix_raw = h_char.repeat(3);
        let title_styled = format!("{}{}", t.fg(ThemeColor::Dim, &title_prefix_raw), t.fg(ThemeColor::Muted, &title));
        let title_vis_len = visible_width(&title_prefix_raw) + visible_width(&title);
        let title_space = box_width - 2;
        if title_vis_len >= title_space {
            lines.push(format!("{tl}{}{tr}", truncate_to_width(&title_styled, title_space, Ellipsis::Unicode, false)));
        } else {
            lines.push(format!("{tl}{title_styled}{}{tr}", t.fg(ThemeColor::Dim, &h_char.repeat(title_space - title_vis_len))));
        }
        if output_rows == 1 {
            return Self::with_right_gutter(lines, gutter);
        }

        if show_right {
            let left_block = Self::fit_block(left_lines, body_rows, true);
            let right_block = Self::fit_block(right_lines, body_rows, false);
            for i in 0..body_rows {
                let left = Self::fit_to_width(left_block.get(i).map_or("", String::as_str), left_col);
                let right = Self::fit_to_width(right_block.get(i).map_or("", String::as_str), right_col);
                lines.push(format!("{v}{left}{v}{right}{v}"));
            }
            lines.push(format!("{bl}{}{}{}{br}", h.repeat(left_col), t.fg(ThemeColor::Dim, t.box_sharp().tee_up), h.repeat(right_col)));
        } else {
            let compact_left: Vec<String> = if body_rows < 14 { vec![Self::center_text(&t.bold(&t.fg(ThemeColor::Accent, "GJC Forge")), left_col), Self::center_text(&self.loading_line(), left_col), Self::center_text(&model_pill, left_col)] } else { left_lines };
            let mut all = compact_left;
            all.push(separator);
            all.extend(right_lines);
            let single = Self::fit_block(all, body_rows, false);
            for i in 0..body_rows {
                lines.push(format!("{v}{}{v}", Self::fit_to_width(single.get(i).map_or("", String::as_str), left_col)));
            }
            lines.push(format!("{bl}{}{br}", h.repeat(left_col)));
        }
        Self::with_right_gutter(lines, gutter)
    }

    fn dispose(&mut self) {
        self.anim_start = None;
    }

    fn name(&self) -> &'static str {
        "WelcomeComponent"
    }
}
