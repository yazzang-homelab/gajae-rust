//! 실제 프로세스 표준 입출력 터미널(원본 `ProcessTerminal`, `tty_raw_mode.rs`).
//! raw 모드는 libc termios, 크기는 `TIOCGWINSZ`, 크기 변화는 SIGWINCH 플래그, 출력은 `TtyWriter` 펌프.
//! 시간 기반 동작(감시자·디바운스·폴링·진행 표시 유지)은 단일 스레드 `poll`이 처리한다.
//! 이식하지 않은 부분: Windows 콘솔 모드, Apple_Terminal 분기 외의 stdin 오류 구독자 관리(EIO는 `dead`로 처리).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::key_input::set_kitty_protocol_active;
use crate::probe_filter::{Effect, Osc11QuerySource, ProbeFilter, TerminalAppearance};
use crate::stdin_buffer::{Input, StdinBuffer, StdinEvent};
use crate::terminal::*;
use crate::terminal_writer::TtyWriter;

static SIGWINCH_SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigwinch(_: libc::c_int) {
    SIGWINCH_SEEN.store(true, Ordering::Release);
}

/// libuv/node raw 모드와 같은 필드 변경(`tty_raw_mode.rs::make_raw`).
fn make_raw(t: &mut libc::termios) {
    t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
    t.c_oflag |= libc::ONLCR;
    t.c_cflag |= libc::CS8;
    t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    t.c_cc[libc::VMIN] = 1;
    t.c_cc[libc::VTIME] = 0;
}

fn same_raw_fields(a: &libc::termios, b: &libc::termios) -> bool {
    a.c_iflag == b.c_iflag
        && a.c_oflag == b.c_oflag
        && a.c_cflag == b.c_cflag
        && a.c_lflag == b.c_lflag
        && a.c_cc[libc::VMIN] == b.c_cc[libc::VMIN]
        && a.c_cc[libc::VTIME] == b.c_cc[libc::VTIME]
}

fn tcgetattr(fd: i32) -> std::io::Result<libc::termios> {
    // SAFETY: termios는 0으로 초기화해도 유효한 C 구조체이고 tcgetattr가 채운다.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: t는 유효한 가변 참조다.
        if unsafe { libc::tcgetattr(fd, &mut t) } == 0 {
            return Ok(t);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn tcsetattr_now(fd: i32, t: &libc::termios) -> std::io::Result<()> {
    loop {
        // SAFETY: t는 유효한 참조다.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, t) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// raw 모드를 다시 보장한다. 바꿨으면 `true`, 이미 raw면 `false`.
pub fn reassert_raw(fd: i32) -> std::io::Result<bool> {
    let current = tcgetattr(fd)?;
    let mut raw = current;
    make_raw(&mut raw);
    if same_raw_fields(&current, &raw) {
        return Ok(false);
    }
    tcsetattr_now(fd, &raw)?;
    Ok(true)
}

fn is_tty(fd: i32) -> bool {
    // SAFETY: isatty는 어떤 정수든 받는다.
    unsafe { libc::isatty(fd) == 1 }
}

/// `TIOCGWINSZ`로 얻은 (열, 행).
pub fn window_size(fd: i32) -> Option<(usize, usize)> {
    // SAFETY: winsize는 0으로 초기화해도 유효하고 ioctl이 채운다.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: ws는 유효한 가변 참조다.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    (rc == 0 && ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col as usize, ws.ws_row as usize))
}

pub struct ProcessTerminal {
    stdin_fd: i32,
    stdout_fd: i32,
    saved_termios: Option<libc::termios>,
    writer: Option<TtyWriter>,
    stdin_buffer: Option<StdinBuffer>,
    filter: Option<ProbeFilter>,
    started: bool,
    dead: bool,
    mouse_enabled: bool,
    modify_other_keys_deadline: Option<u64>,
    watchdog_deadline: Option<u64>,
    debounce_deadline: Option<u64>,
    poll_deadline: Option<u64>,
    progress_deadline: Option<u64>,
    clock: Instant,
    old_sigwinch: Option<libc::sigaction>,
    events: Vec<TermEvent>,
    keyboard_protocol: bool,
}

impl Default for ProcessTerminal {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessTerminal {
    pub fn new() -> Self {
        let keyboard_protocol = crate::terminal_capabilities::env_flag(&crate::terminal_capabilities::process_env, "GJC_TUI_KEYBOARD_PROTOCOL", true);
        Self {
            stdin_fd: 0,
            stdout_fd: 1,
            saved_termios: None,
            writer: None,
            stdin_buffer: None,
            filter: None,
            started: false,
            dead: false,
            mouse_enabled: false,
            modify_other_keys_deadline: None,
            watchdog_deadline: None,
            debounce_deadline: None,
            poll_deadline: None,
            progress_deadline: None,
            clock: Instant::now(),
            old_sigwinch: None,
            events: Vec::new(),
            keyboard_protocol,
        }
    }

    fn now(&self) -> u64 {
        self.clock.elapsed().as_millis() as u64
    }

    fn safe_write(&mut self, data: &str) {
        if self.dead || !is_tty(self.stdout_fd) {
            return;
        }
        if self.writer.is_none() {
            match TtyWriter::new(self.stdout_fd) {
                Ok(w) => self.writer = Some(w),
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        if let Some(w) = &self.writer {
            w.write(data);
            if w.dead() {
                self.dead = true;
            }
        }
    }

    fn apply(&mut self, effects: Vec<Effect>) {
        let now = self.now();
        for e in effects {
            match e {
                Effect::Input(s) => self.events.push(TermEvent::Input(s)),
                Effect::Write(s) => self.safe_write(&s),
                Effect::ProbeIssued => {
                    if let Some(b) = &mut self.stdin_buffer {
                        b.note_probe_issued(None, now);
                    }
                }
                Effect::ArmWatchdog => self.watchdog_deadline = Some(now + 1000),
                Effect::ClearWatchdog => self.watchdog_deadline = None,
                Effect::ArmMode2031Debounce => self.debounce_deadline = Some(now + 100),
                Effect::ClearModifyOtherKeysTimer => self.modify_other_keys_deadline = None,
                Effect::Appearance(a) => self.events.push(TermEvent::Appearance(a)),
                Effect::RetirePoll => self.poll_deadline = None,
            }
        }
    }

    fn handle_stdin_events(&mut self, evs: Vec<StdinEvent>) {
        let mut effects = Vec::new();
        for ev in evs {
            match ev {
                StdinEvent::Data(seq) => {
                    if let Some(f) = &mut self.filter {
                        f.handle_sequence(seq, &mut effects);
                    }
                }
                StdinEvent::Paste(content) => {
                    self.events.push(TermEvent::Input(format!("\x1b[200~{content}\x1b[201~")));
                }
            }
        }
        self.apply(effects);
    }

    /// 입력·시계를 한 번 돌리고 쌓인 이벤트를 돌려준다. `timeout_ms`까지 입력을 기다린다.
    pub fn poll(&mut self, timeout_ms: u64) -> Vec<TermEvent> {
        if !self.started {
            return Vec::new();
        }
        let now = self.now();
        let mut wait = timeout_ms;
        for d in [
            self.stdin_buffer.as_ref().and_then(|b| b.next_deadline()),
            self.modify_other_keys_deadline,
            self.watchdog_deadline,
            self.debounce_deadline,
            self.poll_deadline,
            self.progress_deadline,
        ]
        .into_iter()
        .flatten()
        {
            wait = wait.min(d.saturating_sub(now));
        }
        if !SIGWINCH_SEEN.load(Ordering::Acquire) {
            let mut pfd = libc::pollfd { fd: self.stdin_fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: pfd는 길이 1의 유효한 배열이다.
            let rc = unsafe { libc::poll(&mut pfd, 1, wait.min(i32::MAX as u64) as i32) };
            if rc > 0 && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut buf = [0u8; 8192];
                // SAFETY: buf는 유효한 가변 슬라이스다.
                let n = unsafe { libc::read(self.stdin_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let now = self.now();
                    let evs = self.stdin_buffer.as_mut().map(|b| b.process(Input::Bytes(&buf[..n as usize]), now)).unwrap_or_default();
                    self.handle_stdin_events(evs);
                } else if n == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EIO) {
                    // 제어 터미널이 사라졌다(EIO) 또는 입력이 닫혔다.
                    self.dead = true;
                }
            }
        }
        if SIGWINCH_SEEN.swap(false, Ordering::AcqRel) {
            self.events.push(TermEvent::Resize);
        }
        self.run_timers();
        std::mem::take(&mut self.events)
    }

    fn run_timers(&mut self) {
        let now = self.now();
        let evs = self.stdin_buffer.as_mut().map(|b| b.advance_to(now)).unwrap_or_default();
        if !evs.is_empty() {
            self.handle_stdin_events(evs);
        }
        let mut effects = Vec::new();
        if self.watchdog_deadline.is_some_and(|d| now >= d) {
            self.watchdog_deadline = None;
            if let Some(f) = &mut self.filter {
                f.on_watchdog(&mut effects);
            }
        }
        if self.debounce_deadline.is_some_and(|d| now >= d) {
            self.debounce_deadline = None;
            if let Some(f) = &mut self.filter {
                f.on_mode2031_debounce(&mut effects);
            }
        }
        if self.poll_deadline.is_some_and(|d| now >= d) {
            self.poll_deadline = Some(now + 2000);
            if self.dead {
                self.poll_deadline = None;
            } else if let Some(f) = &mut self.filter {
                f.query_background_color(Osc11QuerySource::Poll, &mut effects);
            }
        }
        if self.modify_other_keys_deadline.is_some_and(|d| now >= d) {
            self.modify_other_keys_deadline = None;
            if let Some(f) = &mut self.filter
                && !f.kitty_protocol_active
                && !f.modify_other_keys_active
            {
                f.modify_other_keys_active = true;
                effects.push(Effect::Write("\x1b[>4;2m".into()));
            }
        }
        if self.progress_deadline.is_some_and(|d| now >= d) {
            self.progress_deadline = Some(now + PROGRESS_KEEPALIVE_MS);
            effects.push(Effect::Write(TERMINAL_PROGRESS_ACTIVE_SEQUENCE.into()));
        }
        self.apply(effects);
    }

    fn install_sigwinch(&mut self) {
        // SAFETY: sigaction 구조체는 0으로 초기화해 쓰고, 처리기는 비동기 신호 안전한 원자 저장만 한다.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_sigwinch as *const () as usize;
            libc::sigemptyset(&mut act.sa_mask);
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &act, &mut old) == 0 {
                self.old_sigwinch = Some(old);
            }
        }
    }

    fn restore_sigwinch(&mut self) {
        if let Some(old) = self.old_sigwinch.take() {
            // SAFETY: 설치 때 저장한 이전 처리기를 되돌린다.
            unsafe { libc::sigaction(libc::SIGWINCH, &old, std::ptr::null_mut()) };
        }
    }

    /// 상태 위치(`stop`에서 쓰는 종료 쓰기까지 묶은 비활성화 시퀀스).
    fn drain_pending_events(&mut self) -> Vec<TermEvent> {
        std::mem::take(&mut self.events)
    }

    /// 입력이 잠잠해질 때까지 기다린다(종료 전 키 해제 이벤트가 쉘로 새는 것을 막는다).
    pub fn drain_input(&mut self, max_ms: u64, idle_ms: u64) {
        let (kitty, mok) = self.filter.as_ref().map_or((false, false), |f| (f.kitty_protocol_active, f.modify_other_keys_active));
        if let Some(f) = &mut self.filter {
            f.kitty_protocol_active = false;
            f.modify_other_keys_active = false;
        }
        if kitty {
            set_kitty_protocol_active(false);
            self.safe_write("\x1b[<u");
        }
        self.modify_other_keys_deadline = None;
        if mok {
            self.safe_write("\x1b[>4;0m");
        }
        self.wait_quiet(max_ms, idle_ms);
        self.drain_pending_events();
    }

    /// 프로토콜을 바꾸지 않고 입력이 잠잠해질 때까지 기다린다.
    pub fn drain_pending_input(&mut self, max_ms: u64, idle_ms: u64) {
        self.wait_quiet(max_ms, idle_ms);
    }

    fn wait_quiet(&mut self, max_ms: u64, idle_ms: u64) {
        let end = self.now() + max_ms;
        let mut last = self.now();
        loop {
            let now = self.now();
            if now >= end || now - last >= idle_ms {
                break;
            }
            let mut pfd = libc::pollfd { fd: self.stdin_fd, events: libc::POLLIN, revents: 0 };
            let t = idle_ms.min(end - now) as i32;
            // SAFETY: pfd는 유효하다.
            if unsafe { libc::poll(&mut pfd, 1, t) } > 0 && pfd.revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 4096];
                // SAFETY: buf는 유효한 가변 슬라이스다.
                let n = unsafe { libc::read(self.stdin_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                last = self.now();
            }
        }
    }
}

impl Terminal for ProcessTerminal {
    fn set_mouse_enabled(&mut self, enabled: bool) {
        self.mouse_enabled = enabled;
        if self.started {
            let seq = if enabled { "\x1b[?1000l\x1b[?1002h\x1b[?1006h\x1b[?1007l" } else { "\x1b[?1000l\x1b[?1002l\x1b[?1006l\x1b[?1007l" };
            self.safe_write(seq);
        }
    }

    fn start(&mut self) {
        self.started = true;
        self.dead = false;
        self.stdin_buffer = Some(StdinBuffer::new(10));
        let fd = self.stdin_fd;
        let started_flag = true;
        self.filter = Some(ProbeFilter::new(Box::new(move || {
            if !started_flag {
                return false;
            }
            if !is_tty(fd) {
                return true;
            }
            reassert_raw(fd).is_ok()
        })));
        if is_tty(self.stdin_fd) {
            self.saved_termios = tcgetattr(self.stdin_fd).ok();
            if let Some(mut t) = self.saved_termios {
                make_raw(&mut t);
                let _ = tcsetattr_now(self.stdin_fd, &t);
            }
        }
        // 붙여넣기 묶음, 마우스 모드 초기화
        self.safe_write("\x1b[?2004h");
        let mouse = self.mouse_enabled;
        self.safe_write(if mouse {
            "\x1b[?1000l\x1b[?1002h\x1b[?1006h\x1b[?1007l"
        } else {
            "\x1b[?1000l\x1b[?1002l\x1b[?1006l\x1b[?1007l"
        });
        self.install_sigwinch();
        // 일시 정지 중 놓친 SIGWINCH를 보충해 크기를 다시 읽게 한다.
        SIGWINCH_SEEN.store(true, Ordering::Release);

        let now = self.now();
        let mut effects = Vec::new();
        // kitty 키보드 프로토콜 질의(`CSI ? u`)와 modifyOtherKeys 대체 타이머
        if self.keyboard_protocol {
            effects.push(Effect::Write("\x1b[?u".into()));
            effects.push(Effect::ProbeIssued);
            if std::env::var("TERM_PROGRAM").as_deref() != Ok("Apple_Terminal") {
                self.modify_other_keys_deadline = Some(now + 150);
            }
        }
        // 배경색(OSC 11) 질의 + DA1 보초, Mode 2031 알림 구독, 2초 폴링
        if let Some(f) = &mut self.filter {
            f.query_background_color(Osc11QuerySource::Startup, &mut effects);
        }
        effects.push(Effect::Write("\x1b[?2031h".into()));
        effects.push(Effect::ProbeIssued);
        let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some();
        let retired = wsl || crate::terminal_capabilities::env_flag(&crate::terminal_capabilities::process_env, "GJC_TUI_DISABLE_OSC11_POLL", false);
        if let Some(f) = &mut self.filter {
            f.osc11_poll_retired = retired;
        }
        self.poll_deadline = if retired { None } else { Some(now + 2000) };
        self.apply(effects);
    }

    fn stop(&mut self) {
        if self.progress_deadline.take().is_some() {
            self.safe_write(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
        self.started = false;
        self.mouse_enabled = false;
        for s in ["\x1b[?2004l", "\x1b[?1000l", "\x1b[?1002l", "\x1b[?1006l", "\x1b[?1007l", "\x1b[?2031l"] {
            self.safe_write(s);
        }
        self.poll_deadline = None;
        self.debounce_deadline = None;
        self.watchdog_deadline = None;
        let (kitty, mok) = self.filter.as_ref().map_or((false, false), |f| (f.kitty_protocol_active, f.modify_other_keys_active));
        if let Some(f) = &mut self.filter {
            f.reset_for_stop();
            f.kitty_protocol_active = false;
            f.modify_other_keys_active = false;
        }
        if kitty {
            self.safe_write("\x1b[<u");
            set_kitty_protocol_active(false);
        }
        self.modify_other_keys_deadline = None;
        if mok {
            self.safe_write("\x1b[>4;0m");
        }
        if let Some(b) = &mut self.stdin_buffer {
            b.destroy();
        }
        self.stdin_buffer = None;
        self.filter = None;
        self.events.clear();
        self.restore_sigwinch();
        if let Some(t) = self.saved_termios.take() {
            let _ = tcsetattr_now(self.stdin_fd, &t);
        }
        if let Some(w) = &self.writer {
            w.flush_sync(250);
        }
    }

    fn write(&mut self, data: &str) {
        self.safe_write(data);
        if let Ok(path) = std::env::var("GJC_TUI_WRITE_LOG")
            && !path.is_empty()
        {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = f.write_all(data.as_bytes());
            }
        }
    }

    fn available(&mut self) -> bool {
        if self.writer.as_ref().is_some_and(TtyWriter::dead) {
            self.dead = true;
        }
        !self.dead
    }

    fn is_process_terminal(&self) -> Option<bool> {
        Some(true)
    }

    fn columns(&self) -> usize {
        resolve_dimension(window_size(self.stdout_fd).map(|s| s.0), std::env::var("COLUMNS").ok().as_deref(), 80)
    }

    fn rows(&self) -> usize {
        resolve_dimension(window_size(self.stdout_fd).map(|s| s.1), std::env::var("LINES").ok().as_deref(), 24)
    }

    fn kitty_protocol_active(&self) -> bool {
        self.filter.as_ref().is_some_and(|f| f.kitty_protocol_active)
    }

    fn move_by(&mut self, lines: i32) {
        if let Some(s) = move_by_sequence(lines) {
            self.safe_write(&s);
        }
    }
    fn hide_cursor(&mut self) {
        self.safe_write(HIDE_CURSOR);
    }
    fn show_cursor(&mut self) {
        self.safe_write(SHOW_CURSOR);
    }
    fn clear_line(&mut self) {
        self.safe_write(CLEAR_LINE);
    }
    fn clear_from_cursor(&mut self) {
        self.safe_write(CLEAR_FROM_CURSOR);
    }
    fn clear_screen(&mut self) {
        self.safe_write(CLEAR_SCREEN);
    }
    fn set_title(&mut self, title: &str) {
        self.safe_write(&title_sequence(title));
    }
    fn set_progress(&mut self, active: bool) {
        if active {
            self.safe_write(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            if self.progress_deadline.is_none() {
                self.progress_deadline = Some(self.now() + PROGRESS_KEEPALIVE_MS);
            }
        } else {
            self.progress_deadline = None;
            self.safe_write(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
    }
    fn appearance(&self) -> Option<TerminalAppearance> {
        self.filter.as_ref().and_then(|f| f.appearance)
    }
}

impl Drop for ProcessTerminal {
    fn drop(&mut self) {
        if self.started {
            self.stop();
        }
    }
}
