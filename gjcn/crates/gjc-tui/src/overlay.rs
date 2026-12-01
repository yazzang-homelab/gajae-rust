//! 오버레이 배치 계산(원본 `tui.ts`의 `parseSizeValue`·`#resolveOverlayLayout`·`#resolveAnchor*`)과 합성
//! (`#compositeOverlays`·`#compositeLineAt`). 순수 계산이라 TUI 본체와 분리했다.

use crate::terminal_capabilities::TerminalInfo;
use crate::utils::{extract_segments, slice_by_column, slice_with_width, visible_width};

const SEGMENT_RESET: &str = "\x1b[0m";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OverlayAnchor {
    #[default]
    Center,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    TopCenter,
    BottomCenter,
    LeftCenter,
    RightCenter,
}

/// 절대값 또는 백분율(`"50%"`). `Invalid`는 해석 불가한 문자열이다.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SizeValue {
    Abs(f64),
    Percent(f64),
    Invalid,
}

impl SizeValue {
    /// `"50%"`, `"12.5%"` 꼴을 파싱한다. 그 밖의 문자열은 `Invalid`.
    pub fn parse_str(s: &str) -> Self {
        match parse_percent(s) {
            Some(p) => Self::Percent(p),
            None => Self::Invalid,
        }
    }
}

/// `^(\d+(?:\.\d+)?)%$`
fn parse_percent(s: &str) -> Option<f64> {
    let body = s.strip_suffix('%')?;
    let (int, frac) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (body, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || frac.is_some_and(|f| !digits(f)) {
        return None;
    }
    body.parse::<f64>().ok()
}

fn parse_size_value(v: Option<SizeValue>, reference: f64) -> Option<f64> {
    match v? {
        SizeValue::Abs(n) => n.is_finite().then_some(n),
        SizeValue::Percent(p) => {
            let parsed = ((reference * p) / 100.0).floor();
            parsed.is_finite().then_some(parsed)
        }
        SizeValue::Invalid => None,
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OverlayMargin {
    pub top: Option<f64>,
    pub right: Option<f64>,
    pub bottom: Option<f64>,
    pub left: Option<f64>,
}

impl OverlayMargin {
    pub fn all(n: f64) -> Self {
        Self { top: Some(n), right: Some(n), bottom: Some(n), left: Some(n) }
    }
}

pub type VisibleFn = std::rc::Rc<dyn Fn(usize, usize) -> bool>;

#[derive(Clone, Default)]
pub struct OverlayOptions {
    pub width: Option<SizeValue>,
    pub min_width: Option<f64>,
    pub max_height: Option<SizeValue>,
    pub anchor: Option<OverlayAnchor>,
    pub offset_x: Option<f64>,
    pub offset_y: Option<f64>,
    pub row: Option<SizeValue>,
    pub col: Option<SizeValue>,
    pub margin: Option<OverlayMargin>,
    pub visible: Option<VisibleFn>,
}

fn finite_number(v: Option<f64>, fallback: f64) -> f64 {
    match v {
        Some(n) if n.is_finite() => n,
        _ => fallback,
    }
}
fn finite_non_negative(v: Option<f64>) -> f64 {
    finite_number(v, 0.0).max(0.0)
}

fn resolve_anchor_row(anchor: OverlayAnchor, height: f64, avail_height: f64, margin_top: f64) -> f64 {
    use OverlayAnchor::*;
    match anchor {
        TopLeft | TopCenter | TopRight => margin_top,
        BottomLeft | BottomCenter | BottomRight => margin_top + avail_height - height,
        LeftCenter | Center | RightCenter => margin_top + ((avail_height - height) / 2.0).floor(),
    }
}

fn resolve_anchor_col(anchor: OverlayAnchor, width: f64, avail_width: f64, margin_left: f64) -> f64 {
    use OverlayAnchor::*;
    match anchor {
        TopLeft | LeftCenter | BottomLeft => margin_left,
        TopRight | RightCenter | BottomRight => margin_left + avail_width - width,
        TopCenter | Center | BottomCenter => margin_left + ((avail_width - width) / 2.0).floor(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayLayout {
    pub width: usize,
    pub row: i64,
    pub col: i64,
    pub max_height: Option<usize>,
}

/// 오버레이 크기·위치를 정한다.
pub fn resolve_overlay_layout(
    options: Option<&OverlayOptions>,
    overlay_height: usize,
    term_width: usize,
    term_height: usize,
) -> OverlayLayout {
    let default = OverlayOptions::default();
    let opt = options.unwrap_or(&default);
    let (tw, th) = (term_width as f64, term_height as f64);
    let margin = opt.margin.unwrap_or_default();
    let margin_top = finite_non_negative(margin.top).min((th - 1.0).max(0.0));
    let margin_right = finite_non_negative(margin.right).min((tw - 1.0).max(0.0));
    let margin_bottom = finite_non_negative(margin.bottom).min((th - 1.0 - margin_top).max(0.0));
    let margin_left = finite_non_negative(margin.left).min((tw - 1.0 - margin_right).max(0.0));

    let avail_width = (tw - margin_left - margin_right).max(1.0);
    let avail_height = (th - margin_top - margin_bottom).max(1.0);

    let mut width = parse_size_value(opt.width, tw).unwrap_or_else(|| 80f64.min(avail_width));
    if let Some(mw) = opt.min_width.filter(|v| v.is_finite()) {
        width = width.max(mw);
    }
    width = width.min(avail_width).max(1.0);

    let parsed_max = parse_size_value(opt.max_height, th);
    let mut max_height = if opt.max_height.is_some() && parsed_max.is_none() { Some(avail_height) } else { parsed_max };
    if let Some(m) = max_height {
        max_height = Some(m.min(avail_height).max(1.0));
    }
    let oh = overlay_height as f64;
    let effective_height = max_height.map_or(oh, |m| oh.min(m));

    let anchor_or_center = opt.anchor.unwrap_or(OverlayAnchor::Center);
    let mut row = match opt.row {
        Some(SizeValue::Percent(p)) => {
            let max_row = (avail_height - effective_height).max(0.0);
            let percent = p / 100.0;
            if percent.is_finite() {
                margin_top + (max_row * percent).floor()
            } else {
                resolve_anchor_row(anchor_or_center, effective_height, avail_height, margin_top)
            }
        }
        Some(SizeValue::Invalid) => resolve_anchor_row(OverlayAnchor::Center, effective_height, avail_height, margin_top),
        Some(SizeValue::Abs(n)) if n.is_finite() => n,
        _ => resolve_anchor_row(anchor_or_center, effective_height, avail_height, margin_top),
    };
    let mut col = match opt.col {
        Some(SizeValue::Percent(p)) => {
            let max_col = (avail_width - width).max(0.0);
            let percent = p / 100.0;
            if percent.is_finite() {
                margin_left + (max_col * percent).floor()
            } else {
                resolve_anchor_col(anchor_or_center, width, avail_width, margin_left)
            }
        }
        Some(SizeValue::Invalid) => resolve_anchor_col(OverlayAnchor::Center, width, avail_width, margin_left),
        Some(SizeValue::Abs(n)) if n.is_finite() => n,
        _ => resolve_anchor_col(anchor_or_center, width, avail_width, margin_left),
    };
    row += finite_number(opt.offset_y, 0.0);
    col += finite_number(opt.offset_x, 0.0);
    row = margin_top.max(row.min(th - margin_bottom - effective_height));
    col = margin_left.max(col.min(tw - margin_right - width));
    OverlayLayout { width: width as usize, row: row as i64, col: col as i64, max_height: max_height.map(|m| m as usize) }
}

/// 기준 줄의 `start_col` 자리에 오버레이 줄을 끼워 넣는다.
pub fn composite_line_at(
    info: &TerminalInfo,
    base_line: &str,
    overlay_line: &str,
    start_col: usize,
    overlay_width: usize,
    total_width: usize,
) -> String {
    if info.is_image_line(base_line) {
        return base_line.to_string();
    }
    let after_start = start_col + overlay_width;
    let after_len = total_width.saturating_sub(after_start);
    let base = extract_segments(base_line, start_col, after_start, after_len, true);
    let overlay = slice_with_width(overlay_line, 0, overlay_width, true);
    let (base_before_w, base_after_w, overlay_w) = (base.before_width as usize, base.after_width as usize, overlay.width as usize);
    let before_pad = start_col.saturating_sub(base_before_w);
    let overlay_pad = overlay_width.saturating_sub(overlay_w);
    let actual_before = start_col.max(base_before_w);
    let actual_overlay = overlay_width.max(overlay_w);
    let after_target = total_width.saturating_sub(actual_before + actual_overlay);
    let after_pad = after_target.saturating_sub(base_after_w);
    let result = format!(
        "{}{}{r}{}{}{r}{}{}",
        base.before,
        " ".repeat(before_pad),
        overlay.text,
        " ".repeat(overlay_pad),
        base.after,
        " ".repeat(after_pad),
        r = SEGMENT_RESET
    );
    if visible_width(&result) <= total_width {
        return result;
    }
    slice_by_column(&result, 0, total_width, true)
}
