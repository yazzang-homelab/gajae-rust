//! 상태줄 대조: 원본 status-line/*를 bun으로 돌려 만든 픽스처(ui_status_*)와 바이트까지 견준다.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_status`

mod common;

use common::{Tally, fixture, s};
use gjc_ui::js::*;
use gjc_ui::status_line::command::*;
use gjc_ui::status_line::context_thresholds::*;
use gjc_ui::status_line::gh::*;
use gjc_ui::status_line::git_utils::*;
use gjc_ui::status_line::model_name::shorten_model_id;
use gjc_ui::status_line::presets::*;
use gjc_ui::status_line::segments::ALL_SEGMENT_IDS;
use gjc_ui::status_line::separators::*;
use gjc_ui::status_line::support::*;
use gjc_ui::status_line::token_rate::*;
use gjc_ui::status_line::types::ModelInfo;
use gjc_ui::theme::{CreateThemeOptions, Theme, load_theme};
use gjc_ui::theme_json::SymbolPreset;
use serde_json::Value;
use std::path::Path;

/// 픽스처가 문자열 표식으로 적은 NaN·±Infinity를 수로 되돌린다.
pub fn dec(v: &Value) -> f64 {
    match v {
        Value::String(x) if x == "NaN" => f64::NAN,
        Value::String(x) if x == "Infinity" => f64::INFINITY,
        Value::String(x) if x == "-Infinity" => f64::NEG_INFINITY,
        other => other.as_f64().unwrap_or_else(|| panic!("수 아님: {other}")),
    }
}

fn dec_opt(v: &Value) -> Option<f64> {
    if v.is_null() { None } else { Some(dec(v)) }
}

fn theme(preset: SymbolPreset) -> Theme {
    load_theme("red-claw", Path::new("/nonexistent"), CreateThemeOptions { mode: Some(gjc_ui::color::ColorMode::Truecolor), symbol_preset_override: Some(preset), color_blind_mode: false }, &|_| None).unwrap()
}

#[test]
fn 보조_함수가_일치한다() {
    let fx = fixture("ui_status_helpers");
    let mut t = Tally::default();
    for r in fx["formatNumber"].as_array().unwrap() {
        let n = dec(&r[0]);
        t.check(|| format!("formatNumber {n}"), s(&r[1]).to_string(), format_number(n));
    }
    for r in fx["formatDuration"].as_array().unwrap() {
        let n = dec(&r[0]);
        t.check(|| format!("formatDuration {n}"), s(&r[1]).to_string(), format_duration(n));
    }
    for r in fx["toFixed"].as_array().unwrap() {
        let (n, d) = (dec(&r[0]), r[1].as_u64().unwrap() as u32);
        t.check(|| format!("toFixed {n} {d}"), s(&r[2]).to_string(), js_to_fixed(n, d));
    }
    for r in fx["sanitize"].as_array().unwrap() {
        t.check(|| format!("sanitize {:?}", r[0]), s(&r[1]).to_string(), sanitize_status_text(s(&r[0])));
    }
    for r in fx["shorten"].as_array().unwrap() {
        t.check(|| format!("shortenPath {:?} {:?}", r[0], r[1]), s(&r[2]).to_string(), shorten_path(s(&r[0]), s(&r[1])));
    }
    for r in fx["accent"].as_array().unwrap() {
        let hex = get_session_accent_hex(s(&r[0]));
        t.check(|| format!("accentHex {:?}", r[0]), s(&r[1]).to_string(), hex.clone());
        t.check(|| format!("accentAnsi {:?}", r[0]), r[2].as_str().map(str::to_string), get_session_accent_ansi(&hex));
    }
    for r in fx["accentAnsi"].as_array().unwrap() {
        t.check(|| format!("accentAnsi {:?}", r[0]), r[1].as_str().map(str::to_string), get_session_accent_ansi(s(&r[0])));
    }
    t.finish("ui_status_helpers");
}

#[test]
fn 모델_이름_토큰속도_임계값이_일치한다() {
    let fx = fixture("ui_status_small");
    let mut t = Tally::default();
    for r in fx["names"].as_array().unwrap() {
        t.check(|| format!("shortenModelId {:?}", r[0]), s(&r[1]).to_string(), shorten_model_id(r[0].as_str()));
    }
    for r in fx["rates"].as_array().unwrap() {
        let msgs: Vec<RateMessage> = r[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| RateMessage {
                role: m["role"].as_str().map(str::to_string),
                timestamp: dec_opt(&m["timestamp"]),
                duration: dec_opt(&m["duration"]),
                output: if m["outputNaN"].as_bool().unwrap_or(false) { Some(f64::NAN) } else { dec_opt(&m["output"]) },
            })
            .collect();
        let got = calculate_tokens_per_second(&msgs, r[1].as_bool().unwrap(), dec(&r[2]));
        let want = dec_opt(&r[3]);
        t.check(|| format!("tokensPerSecond {}", r[0]), format!("{want:?}"), format!("{got:?}"));
    }
    for r in fx["thresholds"].as_array().unwrap() {
        let (p, w) = (dec(&r[0]), dec(&r[1]));
        let level = get_context_usage_level(p, w);
        t.check(|| format!("level {p} {w}"), s(&r[2]).to_string(), level.as_str().to_string());
        t.check(|| format!("color {p} {w}"), s(&r[3]).to_string(), get_context_usage_theme_color(level).as_str().to_string());
    }
    t.finish("ui_status_small");
}

fn sep_json(d: &SeparatorDef) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("left".into(), d.left.clone().into());
    m.insert("right".into(), d.right.clone().into());
    if let Some(c) = &d.end_caps {
        m.insert("endCaps".into(), serde_json::json!({"left": c.left, "right": c.right, "useBgAsFg": c.use_bg_as_fg}));
    }
    Value::Object(m)
}

fn opt_json<T: Clone + Into<Value>>(m: &mut serde_json::Map<String, Value>, k: &str, v: &Option<T>) {
    if let Some(x) = v {
        m.insert(k.into(), x.clone().into());
    }
}

fn seg_opts_json(o: &gjc_ui::status_line::types::SegmentOptions) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(x) = &o.model {
        let mut s = serde_json::Map::new();
        opt_json(&mut s, "showThinkingLevel", &x.show_thinking_level);
        opt_json(&mut s, "showContextPercent", &x.show_context_percent);
        m.insert("model".into(), Value::Object(s));
    }
    if let Some(x) = &o.path {
        let mut s = serde_json::Map::new();
        opt_json(&mut s, "abbreviate", &x.abbreviate);
        opt_json(&mut s, "maxLength", &x.max_length.map(|v| v as i64));
        opt_json(&mut s, "stripWorkPrefix", &x.strip_work_prefix);
        m.insert("path".into(), Value::Object(s));
    }
    if let Some(x) = &o.git {
        let mut s = serde_json::Map::new();
        opt_json(&mut s, "showBranch", &x.show_branch);
        opt_json(&mut s, "showStaged", &x.show_staged);
        opt_json(&mut s, "showUnstaged", &x.show_unstaged);
        opt_json(&mut s, "showUntracked", &x.show_untracked);
        m.insert("git".into(), Value::Object(s));
    }
    if let Some(x) = &o.time {
        let mut s = serde_json::Map::new();
        opt_json(&mut s, "format", &x.format);
        opt_json(&mut s, "showSeconds", &x.show_seconds);
        m.insert("time".into(), Value::Object(s));
    }
    Value::Object(m)
}

#[test]
fn 구분자_프리셋_명령옵션이_일치한다() {
    let fx = fixture("ui_status_defs");
    let mut t = Tally::default();
    for r in fx["seps"].as_array().unwrap() {
        let preset = SymbolPreset::parse(s(&r[0])).unwrap();
        let got = get_separator(&SeparatorStyle::parse(s(&r[1])), &theme(preset));
        t.check(|| format!("separator {} {:?}", r[0], r[1]), r[2].clone(), sep_json(&got));
    }
    for r in fx["presetDefs"].as_array().unwrap() {
        let name = s(&r[0]);
        let d = get_preset(name);
        let want = &r[1];
        let strs = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect() };
        t.check(|| format!("preset {name} left"), strs(&want["leftSegments"]), d.left_segments.iter().map(|x| x.to_string()).collect());
        t.check(|| format!("preset {name} right"), strs(&want["rightSegments"]), d.right_segments.iter().map(|x| x.to_string()).collect());
        t.check(|| format!("preset {name} separator"), s(&want["separator"]).to_string(), d.separator.to_string());
        t.check(|| format!("preset {name} options"), want["segmentOptions"].clone(), seg_opts_json(&d.segment_options));
    }
    for r in fx["cmds"].as_array().unwrap() {
        let input: Value = match s(&r[0]) {
            "\"__undef__\"" => Value::Null,
            raw => serde_json::from_str(raw).unwrap(),
        };
        let opts = input.as_object().map(|o| StatusLineCommandOptions {
            command: o.get("command").and_then(|v| v.as_str()).map(str::to_string),
            timeout_ms: o.get("timeoutMs").and_then(|v| v.as_f64()),
            refresh_ms: o.get("refreshMs").and_then(|v| v.as_f64()),
            max_length: o.get("maxLength").and_then(|v| v.as_f64()),
        });
        let got = normalize_status_line_command_options(opts.as_ref());
        let want = &r[1];
        t.check(|| format!("command {} 명령", r[0]), s(&want["command"]).to_string(), got.command.clone());
        t.check(|| format!("command {} timeout", r[0]), dec(&want["timeoutMs"]), got.timeout_ms);
        t.check(|| format!("command {} refresh", r[0]), dec(&want["refreshMs"]), got.refresh_ms);
        t.check(|| format!("command {} maxLength", r[0]), dec(&want["maxLength"]), got.max_length);
    }
    let ids: Vec<String> = fx["allIds"].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
    t.check(|| "ALL_SEGMENT_IDS".into(), ids, ALL_SEGMENT_IDS.iter().map(|x| x.to_string()).collect());
    let names: Vec<&str> = fx["presetDefs"].as_array().unwrap().iter().map(|r| s(&r[0])).take(PRESET_NAMES.len()).collect();
    t.check(|| "PRESET_NAMES".into(), names.iter().map(|x| x.to_string()).collect::<Vec<_>>(), PRESET_NAMES.iter().map(|x| x.to_string()).collect());
    t.finish("ui_status_defs");
}

#[test]
fn 깃_보조와_gh_조회가_일치한다() {
    let fx = fixture("ui_status_git");
    let mut t = Tally::default();
    for r in fx["remotes"].as_array().unwrap() {
        t.check(|| format!("parseGitHubRepo {:?}", r[0]), r[1].as_str().map(str::to_string), parse_github_repo(s(&r[0])));
    }
    for r in fx["refs"].as_array().unwrap() {
        t.check(|| format!("parseDefaultBranch {:?}", r[0]), s(&r[1]).to_string(), parse_default_branch(s(&r[0])));
    }
    for r in fx["reuse"].as_array().unwrap() {
        let c1 = &r[0];
        let cached_ctx = Some(create_pr_cache_context(s(&c1[0]), c1[1].as_str()));
        let cur = match &r[1] {
            Value::String(x) if x == "none" => None,
            Value::Null => None,
            c => Some(create_pr_cache_context(s(&c[0]), c[1].as_str())),
        };
        let cached: Option<Option<CachedPr>> = match &r[2] {
            Value::String(x) if x == "undef" => None,
            Value::Null => Some(None),
            p => Some(Some(CachedPr { number: p["number"].as_u64().unwrap(), url: s(&p["url"]).to_string() })),
        };
        t.check(|| format!("canReuseCachedPr {r:?}"), r[3].as_bool().unwrap(), can_reuse_cached_pr(cached.as_ref(), cached_ctx.as_ref(), cur.as_ref()));
    }
    for r in fx["heads"].as_array().unwrap() {
        let head: Result<Option<GitHeadState>, ()> = match &r[0] {
            Value::Null => Ok(None),
            Value::String(_) => Err(()),
            h if h["kind"] == "ref" => Ok(Some(GitHeadState::Ref { branch_name: h["branchName"].as_str().map(str::to_string), r#ref: s(&h["ref"]).to_string(), head_path: s(&h["headPath"]).to_string() })),
            h => Ok(Some(GitHeadState::Detached { head_path: s(&h["headPath"]).to_string() })),
        };
        let got = resolve_current_branch("/x", |_| head.clone());
        t.check(|| format!("resolveCurrentBranch {:?}", r[0]), r[1]["branch"].as_str().map(str::to_string), got.branch);
        t.check(|| format!("resolveCurrentBranch repoId {:?}", r[0]), r[1]["repoId"].as_str().map(str::to_string), got.repo_id);
    }
    for r in fx["ghResults"].as_array().unwrap() {
        let c = &r[0];
        let res = GhResult { exit_code: c["exitCode"].as_i64().unwrap(), stdout: s(&c["stdout"]).to_string(), timed_out: c["timedOut"].as_bool().unwrap() };
        let got = lookup_current_pr(&|_, _| res.clone());
        let want = r[1].as_object().map(|o| (o["number"].as_u64().unwrap(), s(&o["url"]).to_string()));
        t.check(|| format!("lookupCurrentPr {}", c["stdout"]), want, got.map(|p| (p.number, p.url)));
    }
    let mut cache = PrCache::new();
    let calls = std::cell::Cell::new(0u64);
    for r in fx["cacheLog"].as_array().unwrap() {
        let (key, now, n) = (s(&r[0]), dec(&r[1]), r[2].as_u64().unwrap());
        let run = |_: &[&str], _: u64| {
            calls.set(calls.get() + 1);
            GhResult { exit_code: 0, stdout: format!("{{\"number\":{n},\"url\":\"https://github.com/o/r/pull/{n}\"}}"), timed_out: false }
        };
        let got = cache.lookup(key, &run, now);
        let want = r[3].as_object().map(|o| (o["number"].as_u64().unwrap(), s(&o["url"]).to_string()));
        t.check(|| format!("cache {key} {now}"), want, got.map(|p| (p.number, p.url)));
        t.check(|| format!("cache calls {key} {now}"), r[4].as_u64().unwrap(), calls.get());
    }
    t.finish("ui_status_git");
}

fn model_of(v: &Value) -> ModelInfo {
    ModelInfo { id: v["id"].as_str().map(str::to_string), name: None, provider: s(&v["provider"]).to_string(), api: s(&v["api"]).to_string(), base_url: s(&v["baseUrl"]).to_string(), thinking: true }
}

#[test]
fn minimax_생각_방식과_라벨이_일치한다() {
    let fx = fixture("ui_status_minimax");
    let mut t = Tally::default();
    for r in fx["mm"].as_array().unwrap() {
        let got = get_mini_max_thinking_mode(&model_of(&r[0])).map(|m| if m == MiniMaxMode::Toggle { "toggle" } else { "always-on" });
        t.check(|| format!("minimax {}", r[0]), r[1].as_str(), got);
    }
    for r in fx["labels"].as_array().unwrap() {
        let model = if r[0].is_null() { None } else { Some(model_of(&r[0])) };
        let got = thinking_level_label(s(&r[1]), model.as_ref());
        t.check(|| format!("label {} {}", r[0], r[1]), Some(s(&r[2])), got);
    }
    t.finish("ui_status_minimax");
}
