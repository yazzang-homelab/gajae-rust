//! `/context`(원본 `command-controller.ts`의 `handleContextCommand`, `modes/utils/context-usage.ts`의 `computeContextBreakdown`·`renderContextUsage`,
//! `session/context-estimation.ts`의 `computeNonMessageBreakdown`).
//!
//! 원본과 다른 점: 도구 몫은 이 구현이 싣는 도구와 그 `parameters`로 센다(원본은 도구의 전송용 스키마, `non_message_tokens`와 같은 근사).
//! 메시지 몫은 이력(LLM 메시지)으로 센다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_core::message::Message;
use gjc_session::compaction::{self as c, CompactionSettings, Strategy};
use gjc_tui::components::{Spacer, Text};
use gjc_ui::components::dynamic_border::DynamicBorder;
use gjc_ui::js::format_number;
use gjc_ui::theme_keys::ThemeColor;
use gjc_ui::theme_state::theme;
use serde_json::Value;

use super::driver::App;
use crate::runtime::Runtime;

const GRID_COLS: usize = 20;
const GRID_ROWS: usize = 10;
const GRID_CELLS: usize = GRID_COLS * GRID_ROWS;
const GRID_GUTTER: &str = "   ";

const CELL_FILLED: &str = "⛁";
const CELL_FILLED_MESSAGES: &str = "⛃";
const CELL_FREE: &str = "⛶";
const CELL_BUFFER: &str = "⛝";

struct Category {
    label: &'static str,
    tokens: u64,
    color: ThemeColor,
    glyph: &'static str,
}

struct Breakdown {
    model_name: String,
    model_id: String,
    window: u64,
    categories: Vec<Category>,
    estimated_total: u64,
    used: Option<u64>,
    source: String,
    buffer: u64,
    free: u64,
}

/// 원본 `computeNonMessageBreakdown`의 입력으로 `(skills, tools)`를 따로 준다.
struct Fixed {
    rules: u64,
    skills: u64,
    tools: u64,
    system_context: u64,
    system_prompt: u64,
}

fn fixed(system_prompt: &[String], tools: &[gjc_core::ToolSpec], skills: &[(String, String)]) -> Fixed {
    let skill_fragments: Vec<&str> = skills.iter().flat_map(|(n, d)| [n.as_str(), d.as_str()]).collect();
    let skills_tokens = c::estimate_text_tokens(&skill_fragments);
    let mut tool_fragments: Vec<String> = Vec::new();
    for tool in tools {
        tool_fragments.push(tool.name.clone());
        tool_fragments.push(tool.description.clone());
        // 원본은 도구 상태의 스키마로 센다. `_i`(의도 필드)는 요청을 만들 때 `agent-loop.ts`가 끼우는 것이라 상태에는 없다.
        let mut parameters = tool.parameters.clone();
        if let Some(properties) = parameters.get_mut("properties").and_then(Value::as_object_mut) {
            properties.remove("_i");
        }
        if let Some(required) = parameters.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|name| name != "_i");
        }
        tool_fragments.push(parameters.to_string());
    }
    let mut rules: Vec<&str> = Vec::new();
    for part in system_prompt {
        let mut rest = part.as_str();
        while let Some(open) = rest.find("<rules>") {
            let from = rest.get(open..).unwrap_or("");
            let Some(close) = from.find("</rules>") else { break };
            let end = close + "</rules>".len();
            rules.push(from.get(..end).unwrap_or(""));
            rest = from.get(end..).unwrap_or("");
        }
    }
    let rules_tokens = if rules.is_empty() { 0 } else { c::estimate_text_tokens(&rules) };
    let first = system_prompt.first().map_or(0, |p| c::estimate_text_tokens(&[p.as_str()]));
    Fixed {
        rules: rules_tokens,
        skills: skills_tokens,
        tools: c::estimate_text_tokens(&tool_fragments),
        system_context: c::estimate_text_tokens(system_prompt.get(1..).unwrap_or_default()),
        system_prompt: first.saturating_sub(skills_tokens).saturating_sub(rules_tokens),
    }
}

fn breakdown(rt: &Runtime, settings: &CompactionSettings, skills: &[(String, String)]) -> Breakdown {
    let window = rt.cfg.model.context_window;
    // 요청마다 붙는 휘발 컨텍스트는 뺀다(원본 `session.messages`에는 없다).
    let history = rt.dump_messages();
    let last_user = history.iter().rposition(|m| matches!(m, Message::User(u) if u.custom.is_none()));
    let (mut regular, mut last_turn) = (0u64, 0u64);
    for (i, m) in history.iter().enumerate() {
        let tokens = c::estimate_llm_message_tokens(m);
        if Some(i) == last_user {
            last_turn = tokens;
        } else {
            regular += tokens;
        }
    }
    // 원본 `agent.state.tools`·`session.systemPrompt`: 요청과 같은 실시간 값(활성화한 도구·다시 만든 프롬프트 포함).
    let specs: Vec<gjc_core::ToolSpec> = rt.active_tools().iter().map(|t| gjc_core::ToolSpec::from_tool(t.as_ref())).collect();
    let f = fixed(&rt.live_system_prompt(), &specs, skills);
    let categories = vec![
        Category { label: "System", tokens: f.system_prompt, color: ThemeColor::Accent, glyph: CELL_FILLED },
        Category { label: "Rules", tokens: f.rules, color: ThemeColor::Warning, glyph: CELL_FILLED },
        Category { label: "Tools", tokens: f.tools, color: ThemeColor::Warning, glyph: CELL_FILLED },
        Category { label: "Context files", tokens: f.system_context, color: ThemeColor::CustomMessageLabel, glyph: CELL_FILLED },
        Category { label: "Skills", tokens: f.skills, color: ThemeColor::Success, glyph: CELL_FILLED },
        Category { label: "Messages", tokens: regular, color: ThemeColor::UserMessageText, glyph: CELL_FILLED_MESSAGES },
        Category { label: "Last user turn", tokens: last_turn, color: ThemeColor::UserMessageText, glyph: CELL_FILLED_MESSAGES },
    ];
    let estimated_total: u64 = categories.iter().map(|c| c.tokens).sum();
    let usage = rt.context_usage();
    let source = usage.as_ref().and_then(|u| u.get("source")).and_then(Value::as_str).unwrap_or("heuristic").to_string();
    // 닻이 없는 어림은 원본에서 범주 합과 같은 계산이다(여기서는 `_i` 몫만큼 달라서 합을 쓴다).
    let used = match source.as_str() {
        "unknown" => None,
        "heuristic" => Some(estimated_total),
        _ => Some(usage.as_ref().and_then(|u| u.get("tokens")).and_then(Value::as_u64).unwrap_or(estimated_total)),
    };
    let for_free = used.unwrap_or(estimated_total);
    let mut buffer = 0u64;
    if window > 0 {
        if settings.enabled && settings.strategy != Strategy::Off {
            // 원본 `getAutoCompactionThresholdTokens(tokensForFreeSpace)`: 적응형이면 지금 호출 빈도 상태를 싣는다.
            let adaptive = CompactionSettings { adaptive_state: rt.adaptive_compaction_state(), ..settings.clone() };
            let threshold = c::resolve_threshold_tokens(window, &adaptive, 0, Some(for_free));
            buffer = (window as i64 - threshold).max(0) as u64;
        }
        if buffer == 0 && settings.enabled {
            buffer = c::effective_reserve_tokens(window, settings, 0);
        }
    }
    buffer = buffer.min(window.saturating_sub(for_free));
    let free = window.saturating_sub(for_free).saturating_sub(buffer);
    Breakdown {
        model_name: if rt.cfg.model.name.is_empty() { rt.cfg.model.id.clone() } else { rt.cfg.model.name.clone() },
        model_id: rt.cfg.model.id.clone(),
        window,
        categories,
        estimated_total,
        used,
        source,
        buffer,
        free,
    }
}

/// JS `Math.round`(0.5는 올림).
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// 원본 `planCells`.
fn plan_cells(b: &Breakdown) -> Vec<(&'static str, ThemeColor)> {
    let mut cells: Vec<(&'static str, ThemeColor)> = Vec::new();
    if b.window == 0 {
        return vec![(CELL_FREE, ThemeColor::Dim); GRID_CELLS];
    }
    let per_cell = b.window as f64 / GRID_CELLS as f64;
    let ratio = |tokens: u64| -> usize {
        if tokens == 0 {
            0
        } else {
            (js_round(tokens as f64 / per_cell) as usize).max(1)
        }
    };
    let mut counts: Vec<usize> = b.categories.iter().map(|c| ratio(c.tokens)).collect();
    let mut buffer = ratio(b.buffer);
    let mut used: usize = counts.iter().sum();
    let max_usable = GRID_CELLS.saturating_sub(buffer);
    if used > max_usable {
        let mut overflow = used - max_usable;
        // 큰 범주부터 줄인다(JS의 안정 정렬: 같은 값은 원래 차례).
        let mut order: Vec<usize> = (0..counts.len()).collect();
        order.sort_by(|a, b| counts[*b].cmp(&counts[*a]));
        for i in order {
            while overflow > 0 && counts[i] > 1 {
                counts[i] -= 1;
                overflow -= 1;
            }
        }
        used = counts.iter().sum();
        if used + buffer > GRID_CELLS {
            buffer = GRID_CELLS.saturating_sub(used);
        }
    }
    for (cat, count) in b.categories.iter().zip(&counts) {
        for _ in 0..*count {
            cells.push((cat.glyph, cat.color));
        }
    }
    let free = GRID_CELLS.saturating_sub(cells.len()).saturating_sub(buffer);
    cells.extend(std::iter::repeat_n((CELL_FREE, ThemeColor::Dim), free));
    cells.extend(std::iter::repeat_n((CELL_BUFFER, ThemeColor::Warning), buffer));
    while cells.len() < GRID_CELLS {
        cells.push((CELL_FREE, ThemeColor::Dim));
    }
    cells.truncate(GRID_CELLS);
    cells
}

/// 원본 `percentString`(소수 한 자리).
fn percent(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0%".into();
    }
    let pct = part as f64 / whole as f64 * 100.0;
    if pct > 0.0 && pct < 0.05 {
        return "<0.1%".into();
    }
    format!("{}%", gjc_ui::js::js_to_fixed(pct, 1))
}

/// 원본 `buildLegendLines`.
fn legend(b: &Breakdown) -> Vec<String> {
    let t = theme();
    let mut lines: Vec<String> = Vec::new();
    let window_label = format_number(b.window as f64).to_lowercase();
    let source_label = match b.source.as_str() {
        "provider_anchor" => "provider-reported",
        "unknown" => "estimated; exact count unknown until next response",
        _ => "estimated",
    };
    lines.push(format!("{}{}", t.bold(&b.model_name), t.fg(ThemeColor::Dim, &format!(" ({window_label} context)"))));
    lines.push(t.fg(ThemeColor::Muted, &format!("{}[{window_label}]", b.model_id)));
    match b.used {
        None => lines.push(format!("{}{}{}", t.bold("unknown"), t.fg(ThemeColor::Dim, &format!("/{window_label} tokens")), t.fg(ThemeColor::Muted, " (exact count unknown until next response)"))),
        Some(used) => lines.push(format!(
            "{}{}{}",
            t.bold(&format_number(used as f64)),
            t.fg(ThemeColor::Dim, &format!("/{window_label} tokens")),
            t.fg(ThemeColor::Muted, &format!(" ({}) ({source_label})", percent(used, b.window)))
        )),
    }
    if b.source != "unknown"
        && let Some(used) = b.used
        && b.estimated_total != used
    {
        lines.push(t.fg(ThemeColor::Muted, &format!("Estimated category total: {} tokens (composition below is estimated)", format_number(b.estimated_total as f64))));
    }
    lines.push(String::new());
    lines.push(t.fg(ThemeColor::Muted, "Estimated usage by category"));
    for cat in &b.categories {
        lines.push(format!(
            "{} {}: {} {}",
            t.fg(cat.color, cat.glyph),
            cat.label,
            t.bold(&format_number(cat.tokens as f64)),
            t.fg(ThemeColor::Dim, &format!("tokens ({})", percent(cat.tokens, b.window)))
        ));
    }
    let free_label = if b.used.is_none() { "Free space (estimated)" } else { "Free space" };
    lines.push(format!("{} {free_label}: {} {}", t.fg(ThemeColor::Dim, CELL_FREE), t.bold(&format_number(b.free as f64)), t.fg(ThemeColor::Dim, &format!("({})", percent(b.free, b.window)))));
    if b.buffer > 0 {
        lines.push(format!(
            "{} Autocompact buffer: {} {}",
            t.fg(ThemeColor::Warning, CELL_BUFFER),
            t.bold(&format_number(b.buffer as f64)),
            t.fg(ThemeColor::Dim, &format!("tokens ({})", percent(b.buffer, b.window)))
        ));
    }
    lines
}

/// 원본 `renderContextUsage`.
fn render(b: &Breakdown) -> String {
    let t = theme();
    let cells = plan_cells(b);
    let legend = legend(b);
    let total = GRID_ROWS.max(legend.len());
    let mut lines: Vec<String> = Vec::new();
    for row in 0..total {
        let grid = if row < GRID_ROWS {
            (0..GRID_COLS).map(|col| {
                let (glyph, color) = cells[row * GRID_COLS + col];
                t.fg(color, glyph)
            }).collect::<Vec<_>>().join(" ")
        } else {
            " ".repeat(GRID_COLS * 2 - 1)
        };
        let legend_segment = legend.get(row).map(String::as_str).unwrap_or("");
        lines.push(if legend_segment.is_empty() { grid } else { format!("{grid}{GRID_GUTTER}{legend_segment}") });
    }
    lines.join("\n")
}

fn push(app: &App, c: gjc_tui::component::ComponentRef) {
    app.shared.chat.borrow_mut().add(c);
}

/// `/context`.
pub async fn context(app: &mut App, rt: &mut Runtime) {
    if rt.cfg.model.context_window == 0 {
        app.shared.chat.borrow_mut().show_warning("Context usage is unavailable: no model is selected for this session.");
        return;
    }
    let settings = gjc_session::Settings::load(&app.paths, &app.cwd);
    let compaction = CompactionSettings::from_settings(&settings);
    // 스킬 목록은 파일시스템을 걷는 일이라 UI 스레드를 막지 않게 따로 돌린다.
    let (cwd, paths) = (app.cwd.clone(), app.paths.clone());
    let raw = settings.raw().clone();
    let layer = settings.global_layer().clone();
    let skills: Vec<(String, String)> = tokio::task::spawn_blocking(move || {
        let policy = gjc_tools::skill::discovery::SkillPolicy::from_settings(&raw, &layer);
        gjc_tools::skill::discovery::session_skills(&cwd, paths.home(), paths.config_dir_name(), paths.agent_dir(), &policy).into_iter().map(|s| (s.name, s.description)).collect()
    })
    .await
    .unwrap_or_default();
    let b = breakdown(rt, &compaction, &skills);
    let t = theme();
    push(app, Rc::new(RefCell::new(Spacer::new(1))));
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    push(app, Rc::new(RefCell::new(Text::new(t.bold(&t.fg(ThemeColor::Accent, "Context Usage")), 1, 0, None))));
    push(app, Rc::new(RefCell::new(Spacer::new(1))));
    push(app, Rc::new(RefCell::new(Text::new(render(&b), 1, 0, None))));
    push(app, Rc::new(RefCell::new(DynamicBorder::new(None))));
    app.dirty.set(true);
}
