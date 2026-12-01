//! 자바스크립트 수·문자열 의미를 그대로 재현하는 작은 도구들.
//! 원본 `@gajae-code/utils`의 `format.ts`(formatNumber·formatDuration)와 `modes/shared.ts`(sanitizeStatusText)를 포함한다.

use regex::Regex;
use std::sync::OnceLock;

/// `Math.round`: 반올림 경계(`.5`)는 +∞ 쪽으로 올린다(러스트 `round`는 0에서 먼 쪽).
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 { f + 1.0 } else { f }
}

/// 수를 자바스크립트 `String(n)`처럼 적는다(NaN·무한대, 10^21 이상·10^-7 미만의 지수 표기 포함).
pub fn js_num_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == f64::INFINITY {
        return "Infinity".into();
    }
    if n == f64::NEG_INFINITY {
        return "-Infinity".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    let sign = if n < 0.0 { "-" } else { "" };
    // 가장 짧게 되돌아오는 유효숫자와 10의 지수(`{:e}`는 러스트의 최단 표현)
    let sci = format!("{:e}", n.abs());
    let (mant, exp) = sci.split_once('e').expect("과학 표기");
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let e: i32 = exp.parse().expect("지수");
    let k = digits.len() as i32;
    let point = e + 1; // 소수점 위치(자릿수 기준)
    let body = if k <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - k) as usize))
    } else if 0 < point && point <= 21 {
        format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let sign_e = if point - 1 < 0 { '-' } else { '+' };
        let ex = (point - 1).abs();
        if k == 1 { format!("{digits}e{sign_e}{ex}") } else { format!("{}.{}e{sign_e}{ex}", &digits[..1], &digits[1..]) }
    };
    format!("{sign}{body}")
}

/// `Number.prototype.toFixed(digits)`: 정확한 이진 값 기준으로 가장 가까운 수를 고르고,
/// 정확히 중간이면 더 큰 쪽(절댓값)을 택한다(러스트 `{:.N}`은 짝수 쪽).
pub fn js_to_fixed(x: f64, digits: u32) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return js_num_to_string(x);
    }
    let neg = x < 0.0;
    let ax = x.abs();
    // 정확한 중간값이 되려면 x = 홀수 / 2^(digits+1)이어야 한다.
    let scaled = ax * 2f64.powi(digits as i32 + 1);
    let tie = scaled.fract() == 0.0 && (scaled as u128) % 2 == 1;
    let body = if tie {
        let p = 10f64.powi(digits as i32);
        let n = (ax * p + 0.5).floor();
        let s = format!("{:.0}", n);
        if digits == 0 {
            s
        } else {
            let d = digits as usize;
            let padded = if s.len() <= d { format!("{}{}", "0".repeat(d + 1 - s.len()), s) } else { s };
            format!("{}.{}", &padded[..padded.len() - d], &padded[padded.len() - d..])
        }
    } else {
        format!("{:.*}", digits as usize, ax)
    };
    // 자바스크립트는 반올림 결과가 0이어도 음수면 "-0.0"을 적지 않는다(`(-0.04).toFixed(1)`은 "-0.0").
    // 원본은 x < 0이면 접두 "-"를 붙인다.
    if neg { format!("-{body}") } else { body }
}

fn trim1(n: f64) -> String {
    let s = js_to_fixed(n, 1);
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

fn round_below(n: f64, next_unit: f64) -> f64 {
    js_round(n).min(next_unit - 1.0)
}

/// 원본 `formatNumber`: K/M/B 접미 압축 표기.
pub fn format_number(n: f64) -> String {
    if n < 1_000.0 {
        js_num_to_string(n)
    } else if n < 10_000.0 {
        format!("{}K", trim1(n / 1_000.0))
    } else if n < 1_000_000.0 {
        format!("{}K", js_num_to_string(round_below(n / 1_000.0, 1_000.0)))
    } else if n < 10_000_000.0 {
        format!("{}M", trim1(n / 1_000_000.0))
    } else if n < 1_000_000_000.0 {
        format!("{}M", js_num_to_string(round_below(n / 1_000_000.0, 1_000.0)))
    } else if n < 10_000_000_000.0 {
        format!("{}B", trim1(n / 1_000_000_000.0))
    } else {
        format!("{}B", js_num_to_string(js_round(n / 1_000_000_000.0)))
    }
}

const SEC: f64 = 1_000.0;
const MIN: f64 = 60.0 * SEC;
const HOUR: f64 = 60.0 * MIN;
const DAY: f64 = 24.0 * HOUR;

/// 원본 `formatDuration`: 밀리초를 짧은 사람이 읽는 문자열로.
pub fn format_duration(ms: f64) -> String {
    if ms < SEC {
        return format!("{}ms", js_num_to_string(ms));
    }
    if ms < MIN {
        return format!("{}s", js_to_fixed(round_below(ms / 100.0, 600.0) / 10.0, 1));
    }
    if ms < HOUR {
        let mins = (ms / MIN).floor();
        let secs = ((ms % MIN) / SEC).floor();
        return if secs > 0.0 { format!("{}m{}s", mins, secs) } else { format!("{}m", mins) };
    }
    if ms < DAY {
        let hours = (ms / HOUR).floor();
        let mins = ((ms % HOUR) / MIN).floor();
        return if mins > 0.0 { format!("{}h{}m", hours, mins) } else { format!("{}h", hours) };
    }
    let days = (ms / DAY).floor();
    let hours = ((ms % DAY) / HOUR).floor();
    if hours > 0.0 { format!("{}d{}h", days, hours) } else { format!("{}d", days) }
}

struct StatusRegexes {
    osc: Regex,
    string: Regex,
    csi: Regex,
    single: Regex,
    ctl: Regex,
}

fn status_regexes() -> &'static StatusRegexes {
    static R: OnceLock<StatusRegexes> = OnceLock::new();
    R.get_or_init(|| StatusRegexes {
        osc: Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x{9d}[^\x07\x{9c}]*(?:\x07|\x{9c})").unwrap(),
        string: Regex::new(r"(?s)\x1b(?:P|_|\^).*?\x1b\\|[\x{90}\x{9e}\x{9f}].*?\x{9c}").unwrap(),
        csi: Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x{9b}[0-?]*[ -/]*[@-~]").unwrap(),
        single: Regex::new(r"\x1b[@-Z\\-_]").unwrap(),
        ctl: Regex::new(r"[\x00-\x1f\x{7f}-\x{9f}]").unwrap(),
    })
}

/// 자바스크립트 `String.prototype.trim`의 공백 집합.
fn is_js_trim_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// 자바스크립트 `trim()`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_trim_space)
}

/// 자바스크립트 `trimStart()`.
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_trim_space)
}

/// 자바스크립트 `trimEnd()`.
pub fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_trim_space)
}

/// 원본 `sanitizeStatusText`: 한 줄 상태 표시용으로 ANSI·제어 문자를 없애고 공백을 접는다.
pub fn sanitize_status_text(text: &str) -> String {
    let r = status_regexes();
    let t = r.osc.replace_all(text, "");
    let t = r.string.replace_all(&t, "");
    let t = r.csi.replace_all(&t, "");
    let t = r.single.replace_all(&t, "");
    let t = r.ctl.replace_all(&t, " ");
    let mut out = String::with_capacity(t.len());
    let mut prev_space = false;
    for c in t.chars() {
        if c == ' ' {
            if !prev_space {
                out.push(c);
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    js_trim(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed는_절반_경계에서_큰_쪽() {
        assert_eq!(js_to_fixed(0.25, 1), "0.3");
        assert_eq!(js_to_fixed(0.125, 2), "0.13");
        assert_eq!(js_to_fixed(1.0, 1), "1.0");
        assert_eq!(js_to_fixed(1.005, 2), "1.00");
        assert_eq!(js_to_fixed(2.5, 0), "3");
    }

    #[test]
    fn round는_양의_무한대_쪽() {
        assert_eq!(js_round(-0.5), 0.0);
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(0.49999999999999994), 0.0);
    }
}
