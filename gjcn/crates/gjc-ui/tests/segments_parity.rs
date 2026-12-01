//! 세그먼트·우선순위 줄 대조: 사양 360개 × 세그먼트 32개 × 기호 3종 = 34,560건 + 우선순위 줄 7,200건.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_status`

mod common;

use common::{Tally, fixture, s};
use gjc_ui::status_line::command::StatusLineCommandOptions;
use gjc_ui::status_line::priority_row::{PriorityItemSet, build_priority_row};
use gjc_ui::status_line::segments::render_segment;
use gjc_ui::status_line::types::*;
use gjc_ui::theme::{CreateThemeOptions, Theme, load_theme};
use gjc_ui::theme_json::SymbolPreset;
use serde_json::Value;
use std::path::Path;

fn dec(v: &Value) -> f64 {
    match v {
        Value::String(x) if x == "NaN" => f64::NAN,
        Value::String(x) if x == "Infinity" => f64::INFINITY,
        Value::String(x) if x == "-Infinity" => f64::NEG_INFINITY,
        other => other.as_f64().unwrap_or_else(|| panic!("수 아님: {other}")),
    }
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn mode_state(v: &Value) -> Option<ModeState> {
    if v.is_null() { None } else { Some(ModeState { enabled: v["enabled"].as_bool().unwrap(), paused: v["paused"].as_bool().unwrap() }) }
}

fn options(o: &Value) -> SegmentOptions {
    let b = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_bool());
    let f = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_f64());
    SegmentOptions {
        model: o.get("model").map(|m| ModelOptions { show_thinking_level: b(m, "showThinkingLevel"), show_context_percent: b(m, "showContextPercent") }),
        path: o.get("path").map(|m| PathOptions { abbreviate: b(m, "abbreviate"), max_length: f(m, "maxLength"), strip_work_prefix: b(m, "stripWorkPrefix") }),
        git: o.get("git").map(|m| GitOptions { show_branch: b(m, "showBranch"), show_staged: b(m, "showStaged"), show_unstaged: b(m, "showUnstaged"), show_untracked: b(m, "showUntracked") }),
        time: o.get("time").map(|m| TimeOptions { format: m.get("format").and_then(opt_str), show_seconds: b(m, "showSeconds") }),
        usage: o.get("usage").map(|m| UsageOptions { mode: m.get("mode").and_then(opt_str) }),
        command: o.get("command").map(|m| StatusLineCommandOptions { command: m.get("command").and_then(opt_str), timeout_ms: f(m, "timeoutMs"), refresh_ms: f(m, "refreshMs"), max_length: f(m, "maxLength") }),
    }
}

fn context(sp: &Value) -> SegmentContext {
    let model = if sp["model"].is_null() {
        None
    } else {
        let m = &sp["model"];
        Some(ModelInfo { id: opt_str(&m["id"]), name: opt_str(&m["name"]), provider: s(&m["provider"]).into(), api: s(&m["api"]).into(), base_url: s(&m["baseUrl"]).into(), thinking: m["thinking"].as_bool().unwrap() })
    };
    let goal = if sp["goal"].is_null() { None } else { Some(GoalState { status: opt_str(&sp["goal"]["status"]), tokens_used: dec(&sp["goal"]["tokensUsed"]) }) };
    let u = &sp["usageStats"];
    let j = &sp["jobs"];
    let g = &sp["git"];
    SegmentContext {
        session: SegmentSession {
            model,
            thinking_level: opt_str(&sp["thinkingLevel"]),
            unavailable_model_profile: opt_str(&sp["unavailable"]),
            fast_mode_active: sp["fast"].as_bool().unwrap(),
            goal,
            goal_status_in_footer: sp["goalFooter"].as_bool().unwrap(),
            using_oauth: sp["oauth"].as_bool().unwrap(),
            session_id: opt_str(&sp["sessionId"]),
            session_name: opt_str(&sp["sessionName"]),
        },
        width: sp["width"].as_f64().unwrap(),
        options: options(&sp["options"]),
        plan_mode: mode_state(&sp["plan"]),
        goal_mode: mode_state(&sp["goalMode"]),
        usage_stats: UsageStats {
            input: dec(&u["input"]),
            output: dec(&u["output"]),
            cache_read: dec(&u["cacheRead"]),
            cache_write: dec(&u["cacheWrite"]),
            premium_requests: dec(&u["premiumRequests"]),
            cost: dec(&u["cost"]),
            tokens_per_second: if u["tokensPerSecond"].is_null() { None } else { Some(dec(&u["tokensPerSecond"])) },
        },
        context_percent: if sp["contextPercent"].is_null() { None } else { Some(dec(&sp["contextPercent"])) },
        context_window: dec(&sp["contextWindow"]),
        context_pct_segment_active: sp["contextPctSegmentActive"].as_bool(),
        auto_compact_enabled: sp["autoCompact"].as_bool().unwrap(),
        subagent_count: sp["subagentCount"].as_f64().unwrap(),
        jobs: JobsSnapshot {
            active_monitor_count: j["activeMonitorCount"].as_f64().unwrap(),
            active_cron_count: j["activeCronCount"].as_f64().unwrap(),
            folded_jobs: j["foldedJobs"].as_array().map(|a| a.iter().map(|x| x.as_bool().unwrap()).collect()),
            worst_state: s(&j["worstState"]).into(),
        },
        session_start_time: sp["now"].as_f64().unwrap() - sp["sessionStartDelta"].as_f64().unwrap(),
        git: GitInfo {
            branch: opt_str(&g["branch"]),
            status: g["status"].as_object().map(|st| GitStatus { staged: st["staged"].as_f64().unwrap(), unstaged: st["unstaged"].as_f64().unwrap(), untracked: st["untracked"].as_f64().unwrap() }),
            pr: g["pr"].as_object().map(|p| (p["number"].as_u64().unwrap(), s(&p["url"]).to_string())),
        },
        usage: sp["usage"].as_array().map(|a| {
            a.iter()
                .map(|w| UsageWindow { label: s(&w["label"]).into(), percent: dec(&w["percent"]), reset_value: w["resetValue"].as_f64(), reset_unit: w["resetUnit"].as_str().and_then(|u| u.chars().next()) })
                .collect()
        }),
        command: sp["command"].as_object().map(|c| CommandState { output: c["output"].as_str().map(str::to_string), failed: c["failed"].as_bool().unwrap(), pending: c["pending"].as_bool().unwrap() }),
    }
}

fn theme(preset: SymbolPreset) -> Theme {
    load_theme("red-claw", Path::new("/nonexistent"), CreateThemeOptions { mode: Some(gjc_ui::color::ColorMode::Truecolor), symbol_preset_override: Some(preset), color_blind_mode: false }, &|_| None).unwrap()
}

fn env_of(sp: &Value, e: &Value) -> SegmentEnv {
    SegmentEnv {
        project_dir: s(&e["projectDir"]).into(),
        home_dir: s(&e["home"]).into(),
        tmp_dir: s(&e["tmp"]).into(),
        hostname: s(&e["host"]).into(),
        hyperlinks: sp["hyperlinks"].as_bool().unwrap(),
        now_ms: sp["now"].as_f64().unwrap(),
        local_hours: e["h"].as_u64().unwrap() as u32,
        local_minutes: e["mi"].as_u64().unwrap() as u32,
        local_seconds: e["se"].as_u64().unwrap() as u32,
    }
}

#[test]
fn 세그먼트_출력이_일치한다() {
    let fx = fixture("ui_status_segments");
    let specs = fx["specs"].as_array().unwrap();
    let ids: Vec<&str> = fx["ids"].as_array().unwrap().iter().map(s).collect();
    let envs = fx["envs"].as_array().unwrap();
    let mut t = Tally::default();
    for block in fx["results"].as_array().unwrap() {
        let preset = SymbolPreset::parse(s(&block[0])).unwrap();
        let th = theme(preset);
        for (i, per) in block[1].as_array().unwrap().iter().enumerate() {
            let sp = &specs[i];
            let ctx = context(sp);
            let env = env_of(sp, &envs[i][1]);
            for (k, id) in ids.iter().enumerate() {
                let want = &per[k];
                let got = render_segment(id, &th, &ctx, &env);
                t.check(|| format!("{preset:?} 사양{i} {id:?} 내용"), s(&want["content"]).to_string(), got.content);
                t.check(|| format!("{preset:?} 사양{i} {id:?} 표시"), want["visible"].as_bool().unwrap(), got.visible);
            }
        }
    }
    t.finish("ui_status_segments");
}

#[test]
fn 우선순위_줄이_일치한다() {
    let fx = fixture("ui_status_segments");
    let specs = fx["specs"].as_array().unwrap();
    let envs: Vec<&Value> = fx["envs"].as_array().unwrap().iter().map(|r| &r[1]).collect();
    let th = theme(SymbolPreset::Unicode);
    let mut t = Tally::default();
    let _ = envs;
    for r in fx["priority"].as_array().unwrap() {
        let i = r[0].as_u64().unwrap() as usize;
        let inc = PriorityItemSet { context: r[2]["context"].as_bool().unwrap(), goal: r[2]["goal"].as_bool().unwrap(), model: r[2]["model"].as_bool().unwrap() };
        let got = build_priority_row(&th, &context(&specs[i]), r[1].as_f64().unwrap(), inc);
        t.check(|| format!("사양{i} 폭{} {inc:?}", r[1]), r[3].as_str().map(str::to_string), got);
    }
    t.finish("ui_status_priority");
}
