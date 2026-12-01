//! 색 해석: `Bun.color(문자열, "ansi-16m" | "ansi-256")`와 `@gajae-code/utils`의 `color.ts`(HSV 조정).
//!
//! 지원 입력: `#rgb` `#rgba` `#rrggbb` `#rrggbbaa`(앞뒤 공백 허용). 테마 색 경로에는 이 형식만 닿는다.

use crate::js::js_round;

/// 색 모드: 트루컬러(`ansi-16m`) 또는 256색(`ansi-256`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    Truecolor,
    Color256,
}

impl ColorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ColorMode::Truecolor => "truecolor",
            ColorMode::Color256 => "256color",
        }
    }
}

fn is_css_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

fn parse_hex(body: &str) -> Option<[u8; 3]> {
    if !body.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let h = |s: &str| u8::from_str_radix(s, 16).ok();
    match body.len() {
        3 | 4 => {
            let d = |i: usize| h(&body[i..i + 1]).map(|v| v * 17);
            Some([d(0)?, d(1)?, d(2)?])
        }
        6 | 8 => Some([h(&body[0..2])?, h(&body[2..4])?, h(&body[4..6])?]),
        _ => None,
    }
}

/// 색 문자열을 `[r, g, b]`로. 알 수 없으면 `None`(Bun.color의 `null`).
/// 테마 경로에서 `Bun.color`에 닿는 문자열은 `#`으로 시작하는 것뿐이다
/// (원본 `resolveVarRefs`가 `#` 아닌 문자열은 변수 이름으로만 풀고, 못 찾으면 오류를 던진다).
pub fn parse_color(input: &str) -> Option<[u8; 3]> {
    let s = input.trim_matches(is_css_space);
    parse_hex(s.strip_prefix('#')?)
}

/// 256색 변환. 6×6×6 색 정육면체(16..=231)와 회색 단계(232..=255)에서 각각 가장 가까운 후보를 고르고
/// (정육면체 축 동률은 큰 단계, 회색 동률은 큰 번호), 회색이 **엄격히** 더 가까울 때만 회색을 택한다
/// (Bun `ansi-256` 출력을 16.7만 건 넘게 견주어 확인한 규칙).
pub fn rgb_to_ansi256(rgb: [u8; 3]) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let axis = |v: u8| -> usize {
        let mut best = 0usize;
        let mut best_d = i32::MAX;
        for (i, l) in LEVELS.iter().enumerate() {
            let d = (l - v as i32).abs();
            if d <= best_d {
                best_d = d;
                best = i;
            }
        }
        best
    };
    let (ri, gi, bi) = (axis(rgb[0]), axis(rgb[1]), axis(rgb[2]));
    let cube_idx = 16 + 36 * ri + 6 * gi + bi;
    let dist = |p: [i32; 3]| (p[0] - rgb[0] as i32).pow(2) + (p[1] - rgb[1] as i32).pow(2) + (p[2] - rgb[2] as i32).pow(2);
    let cube_d = dist([LEVELS[ri], LEVELS[gi], LEVELS[bi]]);
    let mut gray_idx = 232usize;
    let mut gray_d = i32::MAX;
    for i in 232..=255usize {
        let g = 8 + (i as i32 - 232) * 10;
        let d = dist([g, g, g]);
        if d <= gray_d {
            gray_d = d;
            gray_idx = i;
        }
    }
    (if gray_d < cube_d { gray_idx } else { cube_idx }) as u8
}

/// 원본 `colorToAnsi`: 전경색 이스케이프. 해석 못 하면 `Err("Invalid color value: …")`.
pub fn color_to_ansi(color: &str, mode: ColorMode) -> Result<String, String> {
    let rgb = parse_color(color).ok_or_else(|| format!("Invalid color value: {color}"))?;
    Ok(match mode {
        ColorMode::Truecolor => format!("\x1b[38;2;{};{};{}m", rgb[0], rgb[1], rgb[2]),
        ColorMode::Color256 => format!("\x1b[38;5;{}m", rgb_to_ansi256(rgb)),
    })
}

/// 256색 번호 → `#rrggbb`(원본 `ansi256ToHex`, HTML 내보내기용 근사 팔레트).
pub fn ansi256_to_hex(index: u8) -> String {
    const BASIC: [&str; 16] = [
        "#000000", "#800000", "#008000", "#808000", "#000080", "#800080", "#008080", "#c0c0c0", "#808080", "#ff0000", "#00ff00", "#ffff00", "#0000ff", "#ff00ff", "#00ffff",
        "#ffffff",
    ];
    if index < 16 {
        return BASIC[index as usize].to_string();
    }
    if index < 232 {
        let c = (index - 16) as u32;
        let to_hex = |n: u32| if n == 0 { 0 } else { 55 + n * 40 };
        return format!("#{:02x}{:02x}{:02x}", to_hex(c / 36), to_hex((c % 36) / 6), to_hex(c % 6));
    }
    let gray = 8 + (index as u32 - 232) * 10;
    format!("#{:02x}{:02x}{:02x}", gray, gray, gray)
}

// ── utils/color.ts: HSV ──

#[derive(Clone, Copy, Debug)]
pub struct Hsv {
    pub h: f64,
    pub s: f64,
    pub v: f64,
}

/// `#RGB`/`#RRGGBB`(앞 `#` 선택)를 원본 `hexToRgb`처럼 푼다. 잘못된 숫자는 `NaN`이 되어 아래로 전파된다.
fn hex_to_rgb(hex: &str) -> [f64; 3] {
    let h = hex.strip_prefix('#').unwrap_or(hex);
    let pi = |s: &str| -> f64 {
        // parseInt(s, 16): 앞쪽 유효 16진 숫자만 읽는다.
        let digits: String = s.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if digits.is_empty() { f64::NAN } else { u32::from_str_radix(&digits, 16).map(|v| v as f64).unwrap_or(f64::NAN) }
    };
    let chars: Vec<char> = h.chars().collect();
    if chars.len() == 3 {
        let d = |c: char| pi(&format!("{c}{c}"));
        return [d(chars[0]), d(chars[1]), d(chars[2])];
    }
    let sl = |a: usize, b: usize| -> String { chars.iter().skip(a).take(b - a).collect() };
    [pi(&sl(0, 2)), pi(&sl(2, 4)), pi(&sl(4, 6))]
}

fn rgb_to_hsv(rgb: [f64; 3]) -> Hsv {
    let (r, g, b) = (rgb[0] / 255.0, rgb[1] / 255.0, rgb[2] / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = 0.0;
    if d != 0.0 {
        if max == r {
            h = ((g - b) / d + if g < b { 6.0 } else { 0.0 }) / 6.0;
        } else if max == g {
            h = ((b - r) / d + 2.0) / 6.0;
        } else {
            h = ((r - g) / d + 4.0) / 6.0;
        }
    }
    Hsv { h: h * 360.0, s: if max == 0.0 { 0.0 } else { d / max }, v: max }
}

fn hsv_to_rgb(hsv: Hsv) -> [f64; 3] {
    let (s, v) = (hsv.s, hsv.v);
    let h = ((hsv.h % 360.0) + 360.0) % 360.0;
    let i = (h / 60.0).floor();
    let f = h / 60.0 - i;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);
    let (r, g, b) = match (i as i64).rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [js_round(r * 255.0), js_round(g * 255.0), js_round(b * 255.0)]
}

fn rgb_to_hex(rgb: [f64; 3]) -> String {
    // NaN은 JS처럼 "NaN"으로 적혀 이후 색 해석에서 오류가 된다.
    let t = |n: f64| -> String {
        let r = js_round(n);
        if r.is_nan() { "NaN".to_string() } else { format!("{:02x}", r.clamp(0.0, 255.0) as u8) }
    };
    format!("#{}{}{}", t(rgb[0]), t(rgb[1]), t(rgb[2]))
}

/// 원본 `adjustHsv`: 색조는 더하고(도), 채도·명도는 곱한다.
pub fn adjust_hsv(hex: &str, h: Option<f64>, s: Option<f64>, v: Option<f64>) -> String {
    let mut hsv = rgb_to_hsv(hex_to_rgb(hex));
    if let Some(dh) = h {
        hsv.h = (hsv.h + dh) % 360.0;
        if hsv.h < 0.0 {
            hsv.h += 360.0;
        }
    }
    if let Some(ms) = s {
        hsv.s = (hsv.s * ms).clamp(0.0, 1.0);
    }
    if let Some(mv) = v {
        hsv.v = (hsv.v * mv).clamp(0.0, 1.0);
    }
    rgb_to_hex(hsv_to_rgb(hsv))
}
