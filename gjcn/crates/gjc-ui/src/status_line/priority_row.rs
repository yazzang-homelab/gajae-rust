//! 좁은 폭에서도 살아남는 우선순위 줄(원본 `status-line/priority-row.ts`).
//! 컨텍스트 %·목표·모델 이름을 전체 → 줄임 → 한 글자 → 제거 순으로 낮춰 가며 폭에 맞춘다.

use gjc_tui::utils::visible_width;

use super::context_thresholds::{get_context_usage_level, get_context_usage_theme_color};
use super::model_name::shorten_model_id;
use super::segments::goal_status_display;
use super::types::SegmentContext;
use crate::js::{format_number, js_round, js_to_fixed};
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

const SEPARATOR: &str = "·";

/// 활성 레이아웃이 실어야 하는 우선순위 항목.
#[derive(Clone, Copy, Debug, Default)]
pub struct PriorityItemSet {
    pub context: bool,
    pub goal: bool,
    pub model: bool,
}

struct Forms2 {
    a: String,
    b: String,
}

fn context_forms(theme: &Theme, ctx: &SegmentContext) -> Option<Forms2> {
    let window = ctx.context_window;
    // NaN은 `window > 0.0`이 거짓이라 여기서 걸러진다. `window <= 0.0`으로 바꾸면 NaN이 통과하므로 부정 비교를 유지한다.
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    if !(window > 0.0) {
        return None;
    }
    let pct = ctx.context_percent.filter(|p| p.is_finite());
    let color = match pct {
        None => ThemeColor::StatusLineContext,
        Some(p) => get_context_usage_theme_color(get_context_usage_level(p, window)),
    };
    let full = match pct {
        None => format!("?/{}", format_number(window)),
        Some(p) => format!("{}%/{}", js_to_fixed(p, 1), format_number(window)),
    };
    let short = match pct {
        None => "?".to_string(),
        Some(p) => format!("{}%", crate::js::js_num_to_string(js_round(p))),
    };
    Some(Forms2 { a: theme.fg(color, &full), b: theme.fg(color, &short) })
}

fn goal_forms(theme: &Theme, ctx: &SegmentContext) -> Option<Forms2> {
    let (icon, color) = goal_status_display(theme, ctx)?;
    let glyph = if icon.is_empty() { "G".to_string() } else { icon.clone() };
    let label = if icon.is_empty() { "Goal".to_string() } else { format!("{icon} Goal") };
    Some(Forms2 { a: theme.fg(color, &label), b: theme.fg(color, &glyph) })
}

fn model_forms(theme: &Theme, ctx: &SegmentContext) -> Forms2 {
    let model = ctx.session.model.as_ref();
    let name = shorten_model_id(model.and_then(|m| m.id.as_deref().or(m.name.as_deref())));
    let icon = theme.icon().model;
    let glyph_src: String = if icon.is_empty() { name.encode_utf16().take(1).map(|u| String::from_utf16_lossy(&[u])).collect() } else { icon.to_string() };
    Forms2 { a: theme.fg(ThemeColor::StatusLineModel, &name), b: theme.fg(ThemeColor::StatusLineModel, &glyph_src) }
}

/// 폭 `width`에 들어가는 가장 넓은 우선순위 줄. 최소형도 안 들어가면 `None`.
pub fn build_priority_row(theme: &Theme, ctx: &SegmentContext, width: f64, include: PriorityItemSet) -> Option<String> {
    if width <= 0.0 {
        return None;
    }
    let context = if include.context { context_forms(theme, ctx) } else { None };
    let goal = if include.goal { goal_forms(theme, ctx) } else { None };
    let model = if include.model { Some(model_forms(theme, ctx)) } else { None };
    if context.is_none() && goal.is_none() {
        return None;
    }
    let c_full = context.as_ref().map(|f| f.a.as_str());
    let c_short = context.as_ref().map(|f| f.b.as_str());
    let g_label = goal.as_ref().map(|f| f.a.as_str());
    let g_glyph = goal.as_ref().map(|f| f.b.as_str());
    let m_short = model.as_ref().map(|f| f.a.as_str());
    let m_glyph = model.as_ref().map(|f| f.b.as_str());
    let ladder: [[Option<&str>; 3]; 6] = [
        [c_full, g_label, m_short],
        [c_full, g_glyph, m_short],
        [c_full, g_glyph, m_glyph],
        [c_short, g_glyph, m_glyph],
        [c_short, g_glyph, None],
        [c_short, None, None],
    ];
    let separator = theme.fg(ThemeColor::Dim, SEPARATOR);
    for candidate in ladder {
        let parts: Vec<&str> = candidate.into_iter().flatten().collect();
        if parts.is_empty() {
            continue;
        }
        let row = parts.join(&separator);
        if (visible_width(&row) as f64) <= width {
            return Some(row);
        }
    }
    None
}
