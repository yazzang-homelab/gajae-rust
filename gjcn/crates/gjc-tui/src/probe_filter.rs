//! 터미널 탐침(OSC 11 배경색·DA1·kitty 플래그·Mode 2031) 응답 걸러내기 상태기계.
//! 원본 `packages/tui/src/terminal.ts`의 `#setupStdinBuffer` 데이터 처리부, `PROBE_REPLY_PATTERNS`,
//! OSC 11 질의·감시자 로직을 I/O·타이머 없이 옮겼다. 시각은 호출자가 넘기고, 부수 효과는 `Effect`로 돌려준다.

use std::sync::OnceLock;

use regex::Regex;

use crate::key_input::set_kitty_protocol_active;

/// 터미널 밝기(어두움/밝음).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalAppearance {
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Osc11QuerySource {
    Startup,
    Poll,
    Mode2031,
}

/// 걸러내기 상태기계가 호출자에게 요청하는 부수 효과.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// 입력 처리기에 넘길 시퀀스.
    Input(String),
    /// 터미널에 쓸 바이트.
    Write(String),
    /// StdinBuffer에 `note_probe_issued()`를 알린다.
    ProbeIssued,
    /// OSC 11 질의 감시자(1000ms)를 건다.
    ArmWatchdog,
    ClearWatchdog,
    /// 100ms 뒤 `query_background_color(Mode2031)`을 부르도록 디바운스를 건다(이미 있으면 교체).
    ArmMode2031Debounce,
    /// modifyOtherKeys 대체 활성 타이머 취소.
    ClearModifyOtherKeysTimer,
    /// 밝기가 바뀌었다.
    Appearance(TerminalAppearance),
    /// OSC 11 폴링을 영구 중단한다.
    RetirePoll,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("정규식"))
}

fn kitty_response() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\[\?([0-9]+)u$")
}
fn appearance_dsr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\[\?997;([12])n$")
}
fn osc11_response() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\]11;rgba?:([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})(?:\x07|\x1b\\)$")
}
fn da1_response() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\[\?[0-9;]*c$")
}
fn private_csi_partial() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\[\?[0-9;]*$")
}
fn foreign_cpr() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"^\x1b\[(?:[2-9]|[1-9][0-9]+);[0-9]+R$")
}

/// 이 층만 요청하는 탐침 응답 모양. 응답 대기 창 밖에 오면 사용자 입력이 아니므로 버린다.
/// (DA1은 `Tui`의 sixel 탐침이 따로 소비하므로 여기에 없다.)
pub fn is_unsolicited_probe_reply(sequence: &str) -> bool {
    static OSC: OnceLock<Regex> = OnceLock::new();
    let osc = re(&OSC, r"^\x1b\]11;rgba?:[0-9a-fA-F]{1,4}/[0-9a-fA-F]{1,4}/[0-9a-fA-F]{1,4}(?:\x07|\x1b\\)$");
    osc.is_match(sequence) || appearance_dsr().is_match(sequence) || kitty_response().is_match(sequence)
}

/// 상태기계 본체.
pub struct ProbeFilter {
    pub kitty_protocol_active: bool,
    pub modify_other_keys_active: bool,
    pub dead: bool,
    pub osc11_pending: bool,
    pub osc11_queued_source: Option<Osc11QuerySource>,
    osc11_response_buffer: String,
    private_csi_buffer: String,
    pub pending_da1_sentinels: u32,
    pub osc11_poll_retired: bool,
    pub appearance: Option<TerminalAppearance>,
    /// 탐침 직전 raw 모드를 다시 보장한다. 실패하면 질의를 시작하지 않는다.
    ensure_raw: Box<dyn FnMut() -> bool>,
}

impl ProbeFilter {
    pub fn new(ensure_raw: Box<dyn FnMut() -> bool>) -> Self {
        Self {
            kitty_protocol_active: false,
            modify_other_keys_active: false,
            dead: false,
            osc11_pending: false,
            osc11_queued_source: None,
            osc11_response_buffer: String::new(),
            private_csi_buffer: String::new(),
            pending_da1_sentinels: 0,
            osc11_poll_retired: false,
            appearance: None,
            ensure_raw,
        }
    }

    /// 종료 때 탐침 상태를 비운다(`stop()`의 해당 부분).
    pub fn reset_for_stop(&mut self) {
        self.osc11_pending = false;
        self.osc11_queued_source = None;
        self.osc11_response_buffer.clear();
        self.private_csi_buffer.clear();
        self.pending_da1_sentinels = 0;
        self.appearance = None;
    }

    /// 밝기 질의. 이미 진행 중이면 대기열에 넣는다.
    pub fn query_background_color(&mut self, source: Osc11QuerySource, out: &mut Vec<Effect>) {
        if self.dead {
            return;
        }
        if self.osc11_pending || self.pending_da1_sentinels > 0 {
            if source == Osc11QuerySource::Mode2031
                || (source == Osc11QuerySource::Poll && self.osc11_queued_source.is_none())
            {
                self.osc11_queued_source = Some(source);
            }
            return;
        }
        self.start_osc11_query(out);
    }

    fn start_osc11_query(&mut self, out: &mut Vec<Effect>) {
        if self.dead || !(self.ensure_raw)() {
            return;
        }
        self.osc11_pending = true;
        self.osc11_response_buffer.clear();
        self.pending_da1_sentinels += 1;
        out.push(Effect::Write("\x1b]11;?\x07".into()));
        out.push(Effect::Write("\x1b[c".into())); // DA1 보초
        out.push(Effect::ProbeIssued);
        out.push(Effect::ArmWatchdog);
    }

    /// 감시자 만료: 응답이 영영 안 오면 상태를 풀어 스스로 회복한다.
    pub fn on_watchdog(&mut self, out: &mut Vec<Effect>) {
        if self.dead || (!self.osc11_pending && self.pending_da1_sentinels == 0) {
            return;
        }
        let queued = self.osc11_queued_source.take();
        self.osc11_pending = false;
        self.osc11_response_buffer.clear();
        self.pending_da1_sentinels = 0;
        if queued.is_some() && !self.dead {
            self.start_osc11_query(out);
        }
    }

    /// Mode 2031 디바운스 만료.
    pub fn on_mode2031_debounce(&mut self, out: &mut Vec<Effect>) {
        self.query_background_color(Osc11QuerySource::Mode2031, out);
    }

    /// OSC 11 응답으로 밝기를 판정한다(BT.601 휘도, 1~4자리 16진 성분).
    fn handle_osc11_response(&mut self, r: &str, g: &str, b: &str, out: &mut Vec<Effect>) {
        let norm = |hex: &str| -> f64 {
            let Ok(v) = u32::from_str_radix(hex, 16) else { return 0.0 };
            let max = 16f64.powi(hex.len() as i32) - 1.0;
            if max > 0.0 { f64::from(v) / max } else { 0.0 }
        };
        let lum = 0.299 * norm(r) + 0.587 * norm(g) + 0.114 * norm(b);
        let mode = if lum < 0.5 { TerminalAppearance::Dark } else { TerminalAppearance::Light };
        if Some(mode) == self.appearance {
            return;
        }
        self.appearance = Some(mode);
        out.push(Effect::Appearance(mode));
    }

    /// StdinBuffer가 낸 시퀀스 하나를 처리한다.
    pub fn handle_sequence(&mut self, mut sequence: String, out: &mut Vec<Effect>) {
        // 쪼개져 도착한 비공개 CSI 응답(DA1·kitty·Mode 2031)을 다시 이어 붙인다.
        if !self.private_csi_buffer.is_empty() || private_csi_partial().is_match(&sequence) {
            if !self.private_csi_buffer.is_empty() && sequence.starts_with('\x1b') {
                self.private_csi_buffer.clear();
            } else {
                self.private_csi_buffer.push_str(&sequence);
                if self.private_csi_buffer.encode_utf16().count() > 256 {
                    self.private_csi_buffer.clear();
                    return;
                }
                let last = self.private_csi_buffer.chars().last().map_or(0, |c| c as u32);
                if (0x40..=0x7e).contains(&last) {
                    sequence = std::mem::take(&mut self.private_csi_buffer);
                } else if !private_csi_partial().is_match(&self.private_csi_buffer) {
                    self.private_csi_buffer.clear();
                    return;
                } else {
                    return;
                }
            }
        }

        // kitty 프로토콜 응답(아직 안 켜졌을 때만)
        if !self.kitty_protocol_active && kitty_response().is_match(&sequence) {
            out.push(Effect::ClearModifyOtherKeysTimer);
            self.kitty_protocol_active = true;
            set_kitty_protocol_active(true);
            // flags: 1 모호성 해소, 2 이벤트 종류, 4 대체 키
            out.push(Effect::Write("\x1b[>7u".into()));
            return;
        }

        // DA1 보초 응답은 OSC 11 성공 여부와 무관하게 삼킨다.
        if da1_response().is_match(&sequence) && self.pending_da1_sentinels > 0 {
            self.pending_da1_sentinels -= 1;
            let negative = self.osc11_pending;
            let queued = self.osc11_queued_source.take();
            if negative {
                // OSC 11보다 DA1이 먼저 옴: 이 주기에 OSC 11 미지원이 증명됨.
                self.osc11_pending = false;
                self.osc11_response_buffer.clear();
                out.push(Effect::ClearWatchdog);
                self.osc11_poll_retired = true;
                out.push(Effect::RetirePoll);
                if queued == Some(Osc11QuerySource::Mode2031) && !self.dead {
                    self.start_osc11_query(out);
                }
            } else if queued.is_some() && !self.dead {
                self.start_osc11_query(out);
            }
            return;
        }

        if !self.osc11_response_buffer.is_empty() || sequence.starts_with("\x1b]11;") {
            if !self.osc11_response_buffer.is_empty() && sequence.starts_with('\x1b') && sequence != "\x1b\\" {
                self.osc11_response_buffer.clear();
            } else {
                self.osc11_response_buffer.push_str(&sequence);
                if let Some(c) = osc11_response().captures(&self.osc11_response_buffer) {
                    let (r, g, b) = (c[1].to_string(), c[2].to_string(), c[3].to_string());
                    self.osc11_response_buffer.clear();
                    if !self.osc11_pending {
                        return;
                    }
                    self.osc11_pending = false;
                    out.push(Effect::ClearWatchdog);
                    self.handle_osc11_response(&r, &g, &b, out);
                    return;
                }
                if self.osc11_response_buffer.encode_utf16().count() > 64 {
                    self.osc11_pending = false;
                    self.osc11_response_buffer.clear();
                    out.push(Effect::ClearWatchdog);
                } else {
                    return;
                }
            }
        }

        if appearance_dsr().is_match(&sequence) {
            self.osc11_poll_retired = true;
            out.push(Effect::RetirePoll);
            out.push(Effect::ArmMode2031Debounce);
            return;
        }
        if is_unsolicited_probe_reply(&sequence) || foreign_cpr().is_match(&sequence) {
            return;
        }
        out.push(Effect::Input(sequence));
    }
}
