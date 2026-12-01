//! 터미널 기능 판별(원본 `packages/tui/src/terminal-capabilities.ts`의 감지·표지 부분).
//! 환경 변수는 조회 함수로 주입해 시험에서 임의 환경을 흉내 낸다. 이미지 인코딩(kitty 전송·iTerm2·sixel)과
//! 그림 크기 읽기는 이미지 컴포넌트 층에서 옮긴다.

use std::cell::Cell;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    Iterm2,
    Sixel,
}

impl ImageProtocol {
    /// 원본 enum 값(줄 앞머리에 나타나는 표지).
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Kitty => "\x1b_G",
            Self::Iterm2 => "\x1b]1337;File=",
            Self::Sixel => "\x1bPq",
        }
    }
}

const ITERM2_MULTIPART_IMAGE_PREFIX: &str = "\x1b]1337;MultipartFile=";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyProtocol {
    Bell,
    Osc99,
    Osc9,
}

impl NotifyProtocol {
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Bell => "\x07",
            Self::Osc99 => "\x1b]99;;",
            Self::Osc9 => "\x1b]9;",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalId {
    Kitty,
    Ghostty,
    Wezterm,
    Iterm2,
    Vscode,
    Alacritty,
    Base,
    TrueColor,
}

impl TerminalId {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Kitty => "kitty",
            Self::Ghostty => "ghostty",
            Self::Wezterm => "wezterm",
            Self::Iterm2 => "iterm2",
            Self::Vscode => "vscode",
            Self::Alacritty => "alacritty",
            Self::Base => "base",
            Self::TrueColor => "trueColor",
        }
    }
}

/// 렌더링·프로토콜 선택에 쓰는 터미널 기능 정보.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalInfo {
    pub id: TerminalId,
    pub image_protocol: Option<ImageProtocol>,
    pub true_color: bool,
    pub hyperlinks: bool,
    pub notify_protocol: NotifyProtocol,
}

/// 문자열이 `\x1bP[0-9;]*q` 꼴 sixel DCS 시작을 앞 128 UTF-16 단위 안에 가지는가.
fn has_sixel_dcs_start(head: &str) -> bool {
    let mut rest = head;
    while let Some(i) = rest.find("\x1bP") {
        let after = &rest[i + 2..];
        let digits = after.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
        if after.as_bytes().get(digits) == Some(&b'q') {
            return true;
        }
        rest = after;
    }
    false
}

/// 앞 `n` UTF-16 단위까지의 문자열 머리(코드포인트 경계에 맞춰 자른다).
fn head_units(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        let next = units + c.len_utf16();
        if next > n {
            return &s[..i];
        }
        units = next;
    }
    s
}

impl TerminalInfo {
    pub const fn new(id: TerminalId, image_protocol: Option<ImageProtocol>, true_color: bool, hyperlinks: bool, notify_protocol: NotifyProtocol) -> Self {
        Self { id, image_protocol, true_color, hyperlinks, notify_protocol }
    }

    /// 줄이 터미널 그래픽(이미지) 줄인가.
    pub fn is_image_line(&self, line: &str) -> bool {
        let Some(protocol) = self.image_protocol else { return false };
        match protocol {
            ImageProtocol::Sixel => has_sixel_dcs_start(head_units(line, 128)),
            ImageProtocol::Iterm2 => {
                let prefix = head_units(line, 64);
                prefix.contains(ImageProtocol::Iterm2.prefix()) || prefix.contains(ITERM2_MULTIPART_IMAGE_PREFIX)
            }
            ImageProtocol::Kitty => head_units(line, 64).contains(protocol.prefix()),
        }
    }

    /// 알림 시퀀스. 제어 문자(C0·DEL·C1)는 OSC 문자열을 닫거나 끊을 수 있어 매개변수에서 뺀다.
    pub fn format_notification(&self, message: &str) -> String {
        if self.notify_protocol == NotifyProtocol::Bell {
            return NotifyProtocol::Bell.prefix().to_string();
        }
        let cleaned: String = message.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f..=0x9f)).collect();
        format!("{}{cleaned}\x1b\\", self.notify_protocol.prefix())
    }
}

pub fn is_notification_suppressed(env: &dyn Fn(&str) -> Option<String>) -> bool {
    match env("PI_NOTIFICATIONS") {
        Some(v) if !v.is_empty() => v == "off" || v == "0" || v == "false",
        _ => false,
    }
}

fn multiplexer_env_enabled(value: Option<&str>) -> bool {
    let Some(v) = value else { return false };
    let n = v.trim().to_lowercase();
    !n.is_empty() && !matches!(n.as_str(), "0" | "false" | "off" | "no")
}

/// 출력이 SSH를 건너가는가(애니메이션 바이트가 회선을 앞지를 수 있다).
pub fn is_remote_terminal_session(env: &dyn Fn(&str) -> Option<String>) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|k| env(k).is_some_and(|v| !v.is_empty()))
}

/// tmux·screen·zellij 아래에서 도는가.
pub fn is_under_terminal_multiplexer(env: &dyn Fn(&str) -> Option<String>) -> bool {
    for k in ["TMUX", "TMUX_PANE", "STY", "ZELLIJ", "GJC_TMUX_LAUNCHED"] {
        if multiplexer_env_enabled(env(k).as_deref()) {
            return true;
        }
    }
    let term = env("TERM").map(|t| t.trim().to_lowercase()).unwrap_or_default();
    term.starts_with("tmux") || term.starts_with("screen")
}

/// `GJC_FORCE_IMAGE_PROTOCOL`(또는 `PI_FORCE_IMAGE_PROTOCOL`)이 강제한 프로토콜.
/// 바깥 `None`은 설정 없음, 안쪽 `None`은 명시적 끔.
pub fn forced_image_protocol(env: &dyn Fn(&str) -> Option<String>) -> Option<Option<ImageProtocol>> {
    let raw = env("GJC_FORCE_IMAGE_PROTOCOL").filter(|v| !v.is_empty()).or_else(|| env("PI_FORCE_IMAGE_PROTOCOL"))?;
    let raw = raw.trim().to_lowercase();
    if raw.is_empty() {
        return None;
    }
    Some(match raw.as_str() {
        "kitty" => Some(ImageProtocol::Kitty),
        "iterm2" | "iterm" => Some(ImageProtocol::Iterm2),
        "sixel" => Some(ImageProtocol::Sixel),
        _ => None,
    })
}

fn parse_major_minor(version: Option<&str>) -> Option<(u32, u32)> {
    let v = version?.trim();
    let (maj, rest) = v.split_once('.')?;
    let major: u32 = maj.parse().ok().filter(|_| maj.bytes().all(|b| b.is_ascii_digit()))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((major, digits.parse().ok()?))
}

/// Windows Terminal 프리뷰(1.22+)에서 sixel이 되는가.
pub fn is_windows_terminal_preview_sixel_supported(env: &dyn Fn(&str) -> Option<String>, platform_win32: bool) -> bool {
    if !platform_win32 || !env("WT_SESSION").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if let Some(tp) = env("TERM_PROGRAM").filter(|v| !v.is_empty())
        && tp.to_lowercase() != "windows_terminal"
    {
        return false;
    }
    match parse_major_minor(env("TERM_PROGRAM_VERSION").as_deref()) {
        None => false,
        Some((major, minor)) => major > 1 || (major == 1 && minor >= 22),
    }
}

pub const fn known_terminal(id: TerminalId) -> TerminalInfo {
    use NotifyProtocol::*;
    match id {
        TerminalId::Base => TerminalInfo::new(id, None, false, false, Bell),
        TerminalId::TrueColor => TerminalInfo::new(id, None, true, false, Bell),
        TerminalId::Kitty => TerminalInfo::new(id, Some(ImageProtocol::Kitty), true, true, Osc99),
        TerminalId::Ghostty => TerminalInfo::new(id, Some(ImageProtocol::Kitty), true, true, Osc9),
        TerminalId::Wezterm => TerminalInfo::new(id, Some(ImageProtocol::Kitty), true, true, Osc9),
        TerminalId::Iterm2 => TerminalInfo::new(id, Some(ImageProtocol::Iterm2), true, true, Osc9),
        TerminalId::Vscode => TerminalInfo::new(id, None, true, true, Bell),
        TerminalId::Alacritty => TerminalInfo::new(id, None, true, true, Bell),
    }
}

fn nonempty(env: &dyn Fn(&str) -> Option<String>, k: &str) -> Option<String> {
    env(k).filter(|v| !v.is_empty())
}

/// 환경 변수로 터미널 종류를 알아낸다.
pub fn detect_terminal_id(env: &dyn Fn(&str) -> Option<String>) -> TerminalId {
    if nonempty(env, "KITTY_WINDOW_ID").is_some() {
        return TerminalId::Kitty;
    }
    if nonempty(env, "GHOSTTY_RESOURCES_DIR").is_some() {
        return TerminalId::Ghostty;
    }
    if nonempty(env, "WEZTERM_PANE").is_some() {
        return TerminalId::Wezterm;
    }
    if nonempty(env, "ITERM_SESSION_ID").is_some() {
        return TerminalId::Iterm2;
    }
    if nonempty(env, "VSCODE_PID").is_some() {
        return TerminalId::Vscode;
    }
    if nonempty(env, "ALACRITTY_WINDOW_ID").is_some() {
        return TerminalId::Alacritty;
    }
    if let Some(tp) = nonempty(env, "TERM_PROGRAM") {
        match tp.to_lowercase().as_str() {
            "kitty" => return TerminalId::Kitty,
            "ghostty" => return TerminalId::Ghostty,
            "wezterm" => return TerminalId::Wezterm,
            "iterm.app" => return TerminalId::Iterm2,
            "vscode" => return TerminalId::Vscode,
            "alacritty" => return TerminalId::Alacritty,
            _ => {}
        }
    }
    if nonempty(env, "TERM").is_some_and(|t| t.to_lowercase().contains("ghostty")) {
        return TerminalId::Ghostty;
    }
    if let Some(ct) = nonempty(env, "COLORTERM")
        && matches!(ct.to_lowercase().as_str(), "truecolor" | "24bit")
    {
        return TerminalId::TrueColor;
    }
    TerminalId::Base
}

fn fallback_image_protocol(id: TerminalId, stdout_is_tty: bool, env: &dyn Fn(&str) -> Option<String>) -> Option<ImageProtocol> {
    if !stdout_is_tty || matches!(id, TerminalId::Vscode | TerminalId::Alacritty) {
        return None;
    }
    if env("TERM").unwrap_or_default().to_lowercase().contains("ghostty") {
        return Some(ImageProtocol::Kitty);
    }
    None
}

/// 환경과 표준 출력이 TTY인지로 최종 터미널 정보를 정한다(원본 `TERMINAL` 상수의 계산).
pub fn resolve_terminal(env: &dyn Fn(&str) -> Option<String>, stdout_is_tty: bool) -> TerminalInfo {
    let id = detect_terminal_id(env);
    let terminal = known_terminal(id);
    let forced = forced_image_protocol(env);
    let mut resolved = terminal;
    if let Some(f) = forced {
        resolved.image_protocol = f;
    } else if terminal.image_protocol.is_none()
        && let Some(fb) = fallback_image_protocol(id, stdout_is_tty, env)
    {
        resolved.image_protocol = Some(fb);
    }
    let under_mux = is_under_terminal_multiplexer(env);
    // 멀티플렉서는 OSC 8 하이퍼링크를 바깥 터미널로 안정적으로 넘기지 않는다.
    if resolved.hyperlinks && under_mux {
        resolved.hyperlinks = false;
    }
    // 멀티플렉서는 kitty/iTerm2 그래픽 이스케이프를 삼켜 프레임을 깨므로 강제 지정 외에는 끈다.
    if resolved.image_protocol.is_some() && forced.is_none() && under_mux {
        resolved.image_protocol = None;
    }
    resolved
}

/// 실제 프로세스 환경 조회기.
pub fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// 환경 맵으로 만든 조회기(시험용).
pub fn env_from_map(map: &HashMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
    move |k| map.get(k).cloned()
}

thread_local! {
    static GRAPHICS_FALLBACK_DEPTH: Cell<u32> = const { Cell::new(0) };
    static CURSOR_NEUTRAL_ALLOWED_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// 텍스트 전용 화면을 그리는 동안 터미널 그래픽을 끈다(중첩 가능, 가장 바깥이 끝날 때까지 유지).
pub fn with_terminal_graphics_fallback<T>(allow_cursor_neutral_images: bool, f: impl FnOnce() -> T) -> T {
    GRAPHICS_FALLBACK_DEPTH.with(|d| d.set(d.get() + 1));
    if allow_cursor_neutral_images {
        CURSOR_NEUTRAL_ALLOWED_DEPTH.with(|d| d.set(d.get() + 1));
    }
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.0 {
                CURSOR_NEUTRAL_ALLOWED_DEPTH.with(|d| d.set(d.get() - 1));
            }
            GRAPHICS_FALLBACK_DEPTH.with(|d| d.set(d.get() - 1));
        }
    }
    let _guard = Guard(allow_cursor_neutral_images);
    f()
}

pub fn is_terminal_graphics_fallback_active() -> bool {
    GRAPHICS_FALLBACK_DEPTH.with(|d| d.get() > 0)
}

pub fn is_cursor_neutral_image_permitted_in_fallback() -> bool {
    let depth = GRAPHICS_FALLBACK_DEPTH.with(Cell::get);
    depth > 0 && CURSOR_NEUTRAL_ALLOWED_DEPTH.with(Cell::get) == depth
}

/// `$flag` 의미: 값이 없으면 기본값, 있으면 `1/y/true/yes/on`(대소문자 무관)만 참.
pub fn env_flag(env: &dyn Fn(&str) -> Option<String>, name: &str, default: bool) -> bool {
    match env(name).map(|v| v.trim().to_uppercase()) {
        Some(v) if !v.is_empty() => matches!(v.as_str(), "1" | "Y" | "TRUE" | "YES" | "ON"),
        _ => default,
    }
}

/// `$pickflag` 의미: 값이 있는 첫 키의 진리값, 모두 비면 거짓.
pub fn env_pickflag(env: &dyn Fn(&str) -> Option<String>, names: &[&str]) -> bool {
    for n in names {
        if let Some(v) = env(n).map(|v| v.trim().to_uppercase())
            && !v.is_empty()
        {
            return matches!(v.as_str(), "1" | "Y" | "TRUE" | "YES" | "ON");
        }
    }
    false
}
