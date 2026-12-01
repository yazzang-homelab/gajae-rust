//! 작업 중 문구의 어른거림(원본 `modes/theme/shimmer.ts`의 classic·kitt·disabled와 `interactive-mode.ts`의 `renderWorkingMessage`).

use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;

const CLASSIC_PADDING: f64 = 10.0;
const CLASSIC_SWEEP_MS: f64 = 1400.0;
const CLASSIC_BAND_HALF_WIDTH: f64 = 6.0;
const KITT_CYCLE_MS: f64 = 1500.0;
const KITT_HEAD_HALF: f64 = 0.6;
const KITT_TRAIL_LEN: f64 = 7.0;
const TIER_HIGH: f64 = 0.65;
const TIER_MID: f64 = 0.22;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Classic,
    Kitt,
    Disabled,
}

impl Mode {
    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("kitt") => Self::Kitt,
            Some("disabled") => Self::Disabled,
            _ => Self::Classic,
        }
    }
}

/// 세 단계 색(원본 `ShimmerPalette`). 각 단계는 테마 색 이름이다.
#[derive(Clone, Copy)]
struct Palette {
    low: ThemeColor,
    mid: ThemeColor,
    high: ThemeColor,
    bold: bool,
}

const DEFAULT_PALETTE: Palette = Palette { low: ThemeColor::Dim, mid: ThemeColor::Muted, high: ThemeColor::Accent, bold: true };
const HINT_PALETTE: Palette = Palette { low: ThemeColor::Dim, mid: ThemeColor::Muted, high: ThemeColor::BorderAccent, bold: false };

fn classic(time: f64, index: f64, length: f64) -> f64 {
    let period = length + CLASSIC_PADDING * 2.0;
    let pos = ((time % CLASSIC_SWEEP_MS) / CLASSIC_SWEEP_MS) * period;
    let dist = (index + CLASSIC_PADDING - pos).abs();
    if dist >= CLASSIC_BAND_HALF_WIDTH {
        return 0.0;
    }
    0.5 * (1.0 + (std::f64::consts::PI * dist / CLASSIC_BAND_HALF_WIDTH).cos())
}

fn kitt(time: f64, index: f64, length: f64) -> f64 {
    let range = length - 1.0;
    if range <= 0.0 {
        return 1.0;
    }
    let phase = (time % KITT_CYCLE_MS) / KITT_CYCLE_MS;
    let going_right = phase < 0.5;
    let head = if going_right { phase * 2.0 * range } else { (1.0 - phase) * 2.0 * range };
    let delta = index - head;
    if delta.abs() <= KITT_HEAD_HALF {
        return 1.0;
    }
    let behind = if going_right { -delta } else { delta };
    if behind <= KITT_HEAD_HALF {
        return 0.0;
    }
    let t = (behind - KITT_HEAD_HALF) / KITT_TRAIL_LEN;
    if t >= 1.0 {
        return 0.0;
    }
    (1.0 - t) * (1.0 - t)
}

/// 원본 `shimmerSegments`: 여러 조각을 한 문자열처럼 놓고 띠를 쓸어 지나가게 한다.
fn shimmer_segments(segments: &[(&str, Palette)], mode: Mode, now_ms: f64) -> String {
    let th = theme();
    let total: usize = segments.iter().map(|(t, _)| t.chars().count()).sum();
    if total == 0 {
        return String::new();
    }
    let open = |c: ThemeColor, bold: bool| if bold { format!("\x1b[1m{}", th.get_fg_ansi(c)) } else { th.get_fg_ansi(c).to_string() };
    let close = |bold: bool| if bold { "\x1b[22m\x1b[39m" } else { "\x1b[39m" };
    let mut out = String::new();
    if mode == Mode::Disabled {
        for (text, p) in segments {
            out.push_str(&format!("{}{text}\x1b[39m", th.get_fg_ansi(p.mid)));
        }
        return out;
    }
    let intensity = if mode == Mode::Kitt { kitt } else { classic };
    let mut index = 0usize;
    for (text, p) in segments {
        let mut run_tier: Option<u8> = None;
        let mut buf = String::new();
        let flush = |out: &mut String, tier: u8, buf: &str| {
            let (color, bold) = match tier {
                2 => (p.high, p.bold),
                1 => (p.mid, false),
                _ => (p.low, false),
            };
            out.push_str(&format!("{}{buf}{}", open(color, bold), close(bold)));
        };
        for ch in text.chars() {
            let v = intensity(now_ms, index as f64, total as f64);
            let tier = if v >= TIER_HIGH { 2 } else if v >= TIER_MID { 1 } else { 0 };
            if Some(tier) != run_tier {
                if let Some(t) = run_tier {
                    flush(&mut out, t, &buf);
                    buf.clear();
                }
                run_tier = Some(tier);
            }
            buf.push(ch);
            index += 1;
        }
        if let Some(t) = run_tier.filter(|_| !buf.is_empty()) {
            flush(&mut out, t, &buf);
        }
    }
    out
}

/// 원본 `renderWorkingMessage`(세션 강조색이 없는 경우): 끝의 중단 힌트(` ⟦esc⟧`)는 따로 칠한다.
pub fn render_working_message(message: &str, hint: &str, mode: Mode, now_ms: f64) -> String {
    match message.strip_suffix(hint) {
        Some(header) if !hint.is_empty() => shimmer_segments(&[(header, DEFAULT_PALETTE), (hint, HINT_PALETTE)], mode, now_ms),
        _ => shimmer_segments(&[(message, DEFAULT_PALETTE)], mode, now_ms),
    }
}
