//! `gjcn deep-interview "<idea>"`: 심화 면접 상태를 심는다(원본 `gjc-runtime/deep-interview-runtime.ts`의
//! `resolveDeepInterviewArgs`·`seedDeepInterviewState`·`buildDeepInterviewTraceSummary`).
//!
//! - 모드 상태(`deep-interview-state.json`, 단계 `interviewing`)를 영수증과 함께 새로 적고, 활동 표식·진행 항목·스냅숏·HUD를 맞춘다.
//! - 모호도 기준값: `--threshold` → 설정 `gjc.deepInterview.ambiguityThreshold`(관대 정책) → `--quick`·`--standard`·`--deep` → 0.05.
//! - `--trace`는 작업 폴더를 경로 수준으로만 훑어 요약을 남긴다(파일 내용은 읽지 않는다, `package.json`만 예외).
//!
//! 심기는 상태 파일 잠금(`state_lock`) 안에서 한다. 같은 점수 경로의 정렬은 ICU `localeCompare` 근사(`maint::locale_cmp`)다.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::ralplan::{Res, assert_safe_component, fail, flag_value, has_flag, read_existing, resolve_session, Existing};
use super::{CliOutcome, ReceiptSpec, Store, di_stage, maint, now_iso, ralplan_write};

const SKILL: &str = "deep-interview";
/// 원본 `DEFAULT_DEEP_INTERVIEW_AMBIGUITY_THRESHOLD`.
pub const DEFAULT_AMBIGUITY_THRESHOLD: f64 = 0.05;
const MAX_INITIAL_CONTEXT_LENGTH: usize = 50_000;
/// 원본 `DEEP_INTERVIEW_VALUE_FLAGS`: 값을 하나 받는 플래그(아이디어 문장에서 뺀다).
pub const DEEP_INTERVIEW_VALUE_FLAGS: [&str; 7] = ["--session-id", "--threshold", "--threshold-source", "--stage", "--slug", "--spec", "--handoff"];
/// 원본 `DEEP_INTERVIEW_BOOLEAN_FLAGS`: 아이디어 앞에 올 수 있는 값 없는 플래그.
pub const DEEP_INTERVIEW_BOOLEAN_FLAGS: [&str; 5] = ["--trace", "--json", "--quick", "--standard", "--deep"];
/// 원본 `DEEP_INTERVIEW_RESERVED_OPTIONS`: 플러그인 하위 스킬 `activation_arg`로 예약할 수 없는 옵션 이름.
#[allow(dead_code)]
pub const DEEP_INTERVIEW_RESERVED_OPTIONS: [&str; 12] = ["trace", "json", "quick", "standard", "deep", "session-id", "threshold", "threshold-source", "stage", "slug", "spec", "handoff"];

/// 원본 `DEEP_INTERVIEW_RESERVED_OPTIONS.has(name)`.
#[allow(dead_code)]
pub fn is_reserved_deep_interview_option(name: &str) -> bool {
    DEEP_INTERVIEW_RESERVED_OPTIONS.contains(&name)
}

/// 원본 `LeadingThresholdOptions`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LeadingThresholdOptions {
    pub threshold: Option<f64>,
    pub threshold_source: Option<String>,
    pub resolutions: Vec<&'static str>,
}

/// 원본 `parseLeadingThresholdOptions`: 앞쪽 `[options]` 구간에서만 기준값 옵션을 읽고 아이디어 본문에서 멈춘다(#8075).
pub fn parse_leading_threshold_options(args: Option<&str>) -> LeadingThresholdOptions {
    let tokens: Vec<&str> = args.map(str::trim).unwrap_or("").split_whitespace().collect();
    let mut result = LeadingThresholdOptions::default();
    let mut index = 0;
    while let Some(&token) = tokens.get(index) {
        if DEEP_INTERVIEW_BOOLEAN_FLAGS.contains(&token) {
            let resolution = match token {
                "--quick" => Some("quick"),
                "--standard" => Some("standard"),
                "--deep" => Some("deep"),
                _ => None,
            };
            if let Some(res) = resolution
                && !result.resolutions.contains(&res)
            {
                result.resolutions.push(res);
            }
            index += 1;
            continue;
        }
        let (name, inline_val) = match token.split_once('=') {
            Some((n, v)) if !n.is_empty() => (n, Some(v)),
            _ => (token, None),
        };
        if !DEEP_INTERVIEW_VALUE_FLAGS.contains(&name) {
            break;
        }
        let value = match inline_val {
            Some(v) => Some(v),
            None => {
                index += 1;
                tokens.get(index).copied()
            }
        };
        if name == "--threshold-source"
            && let Some(trimmed) = value.map(str::trim).filter(|s| !s.is_empty())
        {
            result.threshold_source = Some(trimmed.to_string());
        }
        if name == "--threshold"
            && let Some(raw) = value
            && let Some(parsed) = crate::subcmd::config::js_to_number(raw).filter(|f| f.is_finite() && *f > 0.0 && *f <= 1.0)
        {
            result.threshold = Some(parsed);
        }
        index += 1;
    }
    result
}

/// 원본 `resolveConfiguredAmbiguityThreshold`: 프로젝트 `.gjc/config.yml` → 사용자 `<agentDir>/config.yml`.
pub fn resolve_configured_ambiguity_threshold(cwd: &Path, agent_dir: Option<&Path>) -> Option<(f64, String)> {
    let parse = |v: &Value| v.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f <= 1.0);
    ralplan_write::resolve_setting_lenient_with_agent_dir(cwd, agent_dir, "gjc.deepInterview.ambiguityThreshold", parse)
}

/// 원본 `resolveSkillActivationAmbiguityThreshold`:
/// `--threshold` > 설정 > 단일 해상도 플래그(`--quick`/`--standard`/`--deep`) > `0.05` (`"default"`).
pub fn resolve_skill_activation_ambiguity_threshold(cwd: &Path, args: Option<&str>, agent_dir: Option<&Path>) -> (f64, String) {
    let leading = parse_leading_threshold_options(args);
    if let Some(threshold) = leading.threshold {
        let source = leading.threshold_source.unwrap_or_else(|| "flag:--threshold".to_string());
        return (threshold, source);
    }
    if let Some(configured) = resolve_configured_ambiguity_threshold(cwd, agent_dir) {
        return configured;
    }
    if let [resolution] = leading.resolutions.as_slice() {
        return (resolution_threshold(resolution), format!("flag:--{resolution}"));
    }
    (DEFAULT_AMBIGUITY_THRESHOLD, "default".to_string())
}

const TRACE_MAX_RELEVANT_PATHS: usize = 12;
const TRACE_MAX_PACKAGE_HINTS: usize = 8;
const TRACE_MAX_DIRECTORY_VISITS: usize = 1200;
const TRACE_MAX_ENTRY_VISITS: usize = 5000;
const TRACE_MAX_PENDING_DIRECTORIES: usize = 1200;
const TRACE_SKIP_DIRS: [&str; 19] = [
    ".git", ".gjc", "node_modules", "dist", "build", "coverage", ".next", ".turbo", ".cache", "vendor", "target", ".venv", "venv", "__pycache__", ".pytest_cache", "tmp", "temp", "logs", "out",
];
const TRACE_SOURCE_EXTENSIONS: [&str; 16] = ["ts", "tsx", "js", "jsx", "mts", "cts", "py", "rs", "go", "java", "kt", "swift", "md", "json", "yml", "yaml"];
const STOP_WORDS: [&str; 10] = ["the", "and", "for", "with", "that", "this", "from", "into", "should", "would"];

struct Resolved {
    resolution: &'static str,
    threshold: f64,
    threshold_source: String,
    session_id: String,
    idea: String,
    language: Option<Value>,
    trace: Option<Value>,
    json: bool,
}

// ───────────────────────────── 인자 ─────────────────────────────

/// 원본 `resolveDeepInterviewArgs`.
fn resolve_args(args: &[String], cwd: &Path, env_session: Option<&str>) -> Res<Resolved> {
    let session_id = resolve_session(args, env_session)?;
    assert_safe_component(&session_id, "session-id")?;
    let explicit: Vec<&'static str> = ["quick", "standard", "deep"].into_iter().filter(|n| has_flag(args, &format!("--{n}"))).collect();
    if explicit.len() > 1 {
        return Err(fail(2, "pass at most one of --quick, --standard, --deep"));
    }
    let resolution = explicit.first().copied();
    // 우선순위: --threshold > 설정(프로젝트 → 사용자) > 해상도 플래그 > 0.05.
    let (threshold, threshold_source) = match flag_value(args, "--threshold") {
        Some(raw) => {
            let parsed = crate::subcmd::config::js_to_number(raw).filter(|f| f.is_finite() && *f > 0.0 && *f <= 1.0);
            let Some(t) = parsed else {
                return Err(fail(2, format!("invalid --threshold: {raw}. Expected 0 < threshold <= 1.")));
            };
            let source = flag_value(args, "--threshold-source").map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| "flag:--threshold".to_string(), str::to_string);
            (t, source)
        }
        None => match resolve_configured_ambiguity_threshold(cwd, None) {
            Some(found) => found,
            None => match resolution {
                Some(r) => (resolution_threshold(r), format!("flag:--{r}")),
                None => (DEFAULT_AMBIGUITY_THRESHOLD, "default".to_string()),
            },
        },
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if DEEP_INTERVIEW_VALUE_FLAGS.contains(&arg.as_str()) {
            skip = true;
            continue;
        }
        if matches!(arg.as_str(), "--trace" | "--quick" | "--standard" | "--deep" | "--json") {
            continue;
        }
        if arg.starts_with('-') {
            return Err(fail(2, format!("unknown flag for gjc deep-interview: {arg}")));
        }
        parts.push(arg);
    }
    let idea = parts.join(" ").trim().to_string();
    assert_idea_limit(&idea)?;
    let trace = (has_flag(args, "--trace") && !idea.is_empty()).then(|| trace_summary(cwd, &idea));
    Ok(Resolved { resolution: resolution.unwrap_or("standard"), threshold, threshold_source, session_id, language: language_preference(&idea), idea, trace, json: has_flag(args, "--json") })
}

/// 원본 `RESOLUTION_THRESHOLDS`.
fn resolution_threshold(resolution: &str) -> f64 {
    match resolution {
        "quick" => 0.6,
        "deep" => 0.35,
        _ => 0.5,
    }
}

/// 원본 `assertDeepInterviewInputWithinLimit(idea, MAX_INITIAL_CONTEXT_LENGTH, "initial_idea")`: 일반 오류라 종료 1.
fn assert_idea_limit(idea: &str) -> Res<()> {
    di_stage::assert_text_limit(&json!(idea), MAX_INITIAL_CONTEXT_LENGTH, "initial_idea").map_err(|e| fail(1, e))
}

/// 원본 `resolveDeepInterviewLanguagePreference`.
fn language_preference(idea: &str) -> Option<Value> {
    let english = Regex::new(r"(?i)(?-u:\b)(?:answer|ask|respond|reply|write|use|speak)\s+(?:only\s+)?in\s+English(?-u:\b)").expect("정규식");
    if english.is_match(idea) {
        return Some(json!({"code": "en", "label": "English", "source": "explicit-user-request", "instruction": "Ask every user-facing deep-interview question in English because the user explicitly requested English."}));
    }
    let non_latin = Regex::new(r"[^\p{sc=Latin}\p{sc=Common}\p{sc=Inherited}]").expect("정규식");
    non_latin.is_match(idea).then(|| json!({"code": "user", "label": "User language", "source": "initial-idea", "instruction": "Ask every user-facing deep-interview question in the user/session language inferred from the initial idea unless the user explicitly requests another language. Keep code identifiers, file paths, commands, settings/JSON keys, library/API names, and quoted source text unchanged when appropriate."}))
}

// ───────────────────────────── 추적 요약 ─────────────────────────────

/// 원본 `traceTerms`: 소문자 ASCII 낱말(3자 이상) 중 불용어를 빼고 앞 12개.
fn trace_terms(idea: &str) -> Vec<String> {
    let word = Regex::new(r"[a-z0-9][a-z0-9_-]{2,}").expect("정규식");
    let lower = idea.to_lowercase();
    let mut terms: Vec<String> = Vec::new();
    for m in word.find_iter(&lower) {
        let value = m.as_str();
        if STOP_WORDS.contains(&value) || terms.iter().any(|t| t == value) {
            continue;
        }
        terms.push(value.to_string());
        if terms.len() >= 12 {
            break;
        }
    }
    terms
}

static SURFACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)deep[-_]?interview|skill|workflow|runtime|state").expect("정규식"));
static DEEP_INTERVIEW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)deep[-_]?interview").expect("정규식"));
static WORKFLOW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)skill|workflow|runtime|state").expect("정규식"));

/// 원본 `relativePathReason`.
fn path_reason(relative: &str, terms: &[String]) -> Option<String> {
    let lower = relative.to_lowercase();
    if let Some(t) = terms.iter().find(|t| lower.contains(t.as_str())) {
        return Some(format!("path matches idea term \"{t}\""));
    }
    if DEEP_INTERVIEW.is_match(relative) {
        return Some("path matches deep-interview workflow surface".into());
    }
    WORKFLOW.is_match(relative).then(|| "path matches workflow/runtime surface".into())
}

/// JS 참·거짓 판정.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// 원본 `readPackageHints`: 뿌리 `package.json`의 이름·작업 공간·스크립트·눈에 띄는 의존성.
fn package_hints(cwd: &Path) -> Vec<String> {
    let Some(manifest) = fs::read_to_string(cwd.join("package.json")).ok().and_then(|t| di_stage::parse_js_json(&t).ok()) else {
        return Vec::new();
    };
    let keys = |field: &str| -> Vec<String> { manifest.get(field).and_then(Value::as_object).map(|m| m.keys().cloned().collect()).unwrap_or_default() };
    let mut hints = Vec::new();
    if let Some(name) = manifest.get("name").and_then(Value::as_str) {
        hints.push(format!("package: {name}"));
    }
    if manifest.get("workspaces").is_some_and(truthy) {
        hints.push("workspace: package.json declares workspaces".into());
    }
    let scripts: Vec<String> = keys("scripts").into_iter().take(TRACE_MAX_PACKAGE_HINTS).collect();
    if !scripts.is_empty() {
        hints.push(format!("scripts: {}", scripts.join(", ")));
    }
    let notable = Regex::new(r"(?i)typescript|bun|react|vite|zod|winston|commander|oclif").expect("정규식");
    let deps: Vec<String> = keys("dependencies").into_iter().chain(keys("devDependencies")).filter(|n| notable.is_match(n)).take(TRACE_MAX_PACKAGE_HINTS).collect();
    if !deps.is_empty() {
        hints.push(format!("notable dependencies: {}", deps.join(", ")));
    }
    hints.truncate(TRACE_MAX_PACKAGE_HINTS);
    hints
}

/// 원본 `collectRelevantTracePaths`: 너비 우선(깊이 6까지)으로 소스·문서 경로를 훑어 점수순 12개.
fn relevant_paths(cwd: &Path, terms: &[String]) -> Vec<(String, String)> {
    let mut results: Vec<(String, String, usize)> = Vec::new();
    let mut pending: VecDeque<(PathBuf, usize)> = VecDeque::from([(cwd.to_path_buf(), 0)]);
    let (mut dirs, mut entries) = (0usize, 0usize);
    while dirs < TRACE_MAX_DIRECTORY_VISITS && entries < TRACE_MAX_ENTRY_VISITS {
        let Some((dir, depth)) = pending.pop_front() else { break };
        dirs += 1;
        let Ok(read) = fs::read_dir(&dir) else { continue };
        for entry in read {
            let Ok(entry) = entry else { break };
            entries += 1;
            if entries > TRACE_MAX_ENTRY_VISITS {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if TRACE_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let absolute = dir.join(&name);
            let relative = absolute.strip_prefix(cwd).map(|r| r.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")).unwrap_or_default();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                if depth < 6 && pending.len() < TRACE_MAX_PENDING_DIRECTORIES {
                    pending.push_back((absolute, depth + 1));
                }
                continue;
            }
            let ext = Path::new(&name).extension().map(|e| e.to_string_lossy().into_owned());
            if !kind.is_file() || !ext.is_some_and(|e| TRACE_SOURCE_EXTENSIONS.contains(&e.as_str())) {
                continue;
            }
            let Some(reason) = path_reason(&relative, terms) else { continue };
            let lower = relative.to_lowercase();
            let score = terms.iter().filter(|t| lower.contains(t.as_str())).count() * 2 + usize::from(SURFACE.is_match(&relative));
            results.push((relative, reason, score));
        }
    }
    results.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| maint::locale_cmp(&a.0, &b.0)));
    results.into_iter().take(TRACE_MAX_RELEVANT_PATHS).map(|(p, r, _)| (p, r)).collect()
}

/// 원본 `buildDeepInterviewTraceSummary`.
fn trace_summary(cwd: &Path, idea: &str) -> Value {
    let terms = trace_terms(idea);
    let hints = package_hints(cwd);
    let paths = relevant_paths(cwd, &terms);
    let findings = [
        if hints.is_empty() { "No readable package.json manifest was found at the project root.".to_string() } else { "Project manifest was summarized into bounded package/script/dependency hints.".to_string() },
        if paths.is_empty() {
            "Relevant path scan found no matching source/documentation paths before interview questions.".to_string()
        } else {
            format!("Relevant path scan captured {} bounded path hint(s) before interview questions.", paths.len())
        },
        "Trace summary intentionally stores path-level evidence only; raw files and logs are excluded.".to_string(),
    ];
    json!({
        "enabled": true,
        "generated_at": now_iso(),
        "bounded": true,
        "limits": {
            "max_relevant_paths": TRACE_MAX_RELEVANT_PATHS,
            "max_package_hints": TRACE_MAX_PACKAGE_HINTS,
            "max_directory_visits": TRACE_MAX_DIRECTORY_VISITS,
            "max_entry_visits": TRACE_MAX_ENTRY_VISITS,
            "max_pending_directories": TRACE_MAX_PENDING_DIRECTORIES,
        },
        "idea_terms": terms,
        "project_hints": hints,
        "relevant_paths": paths.iter().map(|(p, r)| json!({"path": p, "reason": r})).collect::<Vec<_>>(),
        "findings": findings,
    })
}

// ───────────────────────────── 심기 ─────────────────────────────

/// JS `String(value)`(미래 판 거절 문구용).
pub(super) fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), ralplan_write::js_number),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// 원본 `assertNoFutureDeepInterviewEnvelope`: `version`이 있으면 안전한 정수이고 2 이하여야 한다.
pub(super) fn assert_no_future(existing: &Map<String, Value>, surface: &str) -> Res<()> {
    let Some(version) = existing.get("version") else { return Ok(()) };
    let ok = version.as_f64().is_some_and(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 && f <= 2.0);
    if ok {
        return Ok(());
    }
    Err(fail(2, format!("{surface} has unsupported future deep-interview state version {}; refusing downgrade", js_string(version))))
}

/// 원본 `seedDeepInterviewStateUnlocked`: 상태 경로를 돌려준다.
fn seed_state(store: &Store, r: &Resolved) -> Res<PathBuf> {
    let path = store.mode_path(SKILL);
    assert_idea_limit(&r.idea)?;
    if let Existing::Valid(existing) = read_existing(&path) {
        assert_no_future(&existing, "seed state")?;
        if existing.get("state").and_then(Value::as_object).is_some_and(|s| s.contains_key("crystal")) {
            return Err(fail(2, "deep-interview seed cannot replace canonical Crystal state"));
        }
    }
    let now = now_iso();
    let threshold = ralplan_write::js_value(r.threshold);
    let mut state = Map::new();
    state.insert("initial_idea".into(), json!(r.idea));
    state.insert("intent_contract_required".into(), json!(true));
    state.insert("rounds".into(), json!([]));
    state.insert("established_facts".into(), json!([]));
    state.insert("current_ambiguity".into(), json!(1));
    state.insert("threshold".into(), threshold.clone());
    state.insert("threshold_source".into(), json!(r.threshold_source));
    let mut payload = Map::new();
    payload.insert("active".into(), json!(true));
    payload.insert("current_phase".into(), json!("interviewing"));
    payload.insert("skill".into(), json!(SKILL));
    payload.insert("version".into(), json!(2));
    payload.insert("resolution".into(), json!(r.resolution));
    payload.insert("threshold".into(), threshold);
    payload.insert("threshold_source".into(), json!(r.threshold_source));
    if let Some(trace) = &r.trace {
        state.insert("trace".into(), trace.clone());
        state.insert("trace_summary".into(), trace.clone());
        state.insert("codebase_context".into(), json!({"source": "trace", "summary": trace["findings"], "relevant_paths": trace["relevant_paths"], "project_hints": trace["project_hints"]}));
    }
    if let Some(language) = &r.language {
        state.insert("language".into(), language.clone());
    }
    payload.insert("state".into(), Value::Object(state));
    payload.insert("updated_at".into(), json!(now));
    if let Some(trace) = &r.trace {
        payload.insert("trace".into(), trace.clone());
    }
    if let Some(language) = &r.language {
        payload.insert("language".into(), language.clone());
    }
    payload.insert("session_id".into(), json!(r.session_id));
    ralplan_write::note_invalid_transition(store, SKILL, &payload);
    let mutation_id = format!("{SKILL}:{now}");
    let spec = ReceiptSpec { owner: "gjc-runtime", command: "gjc deep-interview seed", mutation_id: &mutation_id, now: &now, forced: None };
    store.write_mode(SKILL, payload.clone(), &spec).map_err(|e| fail(1, e))?;
    store.audit(Some(SKILL), "write", "gjc-runtime", false, std::slice::from_ref(&path));
    touch_activity(store, &path);
    sync_hud(store, &payload, "interviewing");
    Ok(path)
}

/// 원본 `writeSessionActivityMarker`(작성자 `deep-interview-runtime`).
pub(super) fn touch_activity(store: &Store, path: &Path) {
    let marker = json!({"session_id": store.session_id, "updated_at": now_iso(), "writer": "deep-interview-runtime", "path": Store::display(path)});
    if let Some(dir) = store.state_dir().parent() {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(dir.join(".session-activity.json"), format!("{}\n", serde_json::to_string_pretty(&marker).unwrap_or_default()));
    }
}

/// 원본 `syncDeepInterviewHud`: 실패해도 명령 결과는 그대로다. `spec_status`는 봉투에 넣어 넘긴다.
pub(super) fn sync_hud(store: &Store, payload: &Map<String, Value>, phase: &str) {
    let mut extra = Map::new();
    extra.insert("hud".into(), di_stage::derive_hud(payload, Some(phase)));
    if store.upsert_entry(SKILL, phase, phase != "complete", &now_iso(), extra).is_err() {
        return;
    }
    store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
    if store.rebuild_snapshot(Some(SKILL), None, false).is_ok() {
        store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    }
}

fn handle(args: &[String], cwd: &Path, env_session: Option<&str>) -> Res<String> {
    let r = resolve_args(args, cwd, env_session)?;
    if r.idea.is_empty() {
        return Err(fail(2, "gjc deep-interview requires an idea, e.g. `gjc deep-interview \"<idea>\"`."));
    }
    let store = Store::new(cwd, &r.session_id);
    let path = {
        let _lock = super::state_lock::hold(&store.mode_path(SKILL))?;
        seed_state(&store, &r)?
    };
    let state_path = Store::display(&path);
    if r.json {
        let mut summary = Map::new();
        summary.insert("skill".into(), json!(SKILL));
        summary.insert("resolution".into(), json!(r.resolution));
        summary.insert("threshold".into(), ralplan_write::js_value(r.threshold));
        summary.insert("threshold_source".into(), json!(r.threshold_source));
        summary.insert("idea".into(), json!(r.idea));
        if let Some(language) = r.language {
            summary.insert("language".into(), language);
        }
        if let Some(trace) = r.trace {
            summary.insert("trace".into(), trace);
        }
        summary.insert("state_path".into(), json!(state_path));
        summary.insert("handoff".into(), json!("/skill:deep-interview"));
        return Ok(format!("{}\n", Value::Object(summary)));
    }
    let trace_line = r.trace.as_ref().map_or_else(String::new, |t| format!("trace=enabled bounded_paths={}", t["relevant_paths"].as_array().map_or(0, Vec::len)));
    Ok(format!(
        "deep-interview seed state_path={state_path}\nresolution={} threshold={} threshold_source={}\n{trace_line}\nhandoff=/skill:deep-interview\n",
        r.resolution,
        ralplan_write::js_number(r.threshold),
        r.threshold_source
    ))
}

/// `gjcn deep-interview [--quick|--standard|--deep] [--threshold N] [--trace] [--json] "<idea>"`.
/// `cwd`는 원본 `physicalPathIdentity`처럼 실제 경로로 바꿔 상태 뿌리로 쓴다.
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    match handle(args, &root, env_session) {
        Ok(stdout) => CliOutcome::ok(stdout),
        Err(f) => CliOutcome::fail_with(f.code, f.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 추적_낱말은_불용어를_빼고_겹치지_않는다() {
        assert_eq!(trace_terms("The CLI tool and the cli state ok"), vec!["cli", "tool", "state"]);
        let many = (0..20).map(|i| format!("word{i:02}")).collect::<Vec<_>>().join(" ");
        assert_eq!(trace_terms(&many).len(), 12);
    }

    #[test]
    fn 언어_선호는_영어_요청과_비라틴_문자를_가린다() {
        assert_eq!(language_preference("please answer only in english").unwrap()["code"], "en");
        assert_eq!(language_preference("한국어 아이디어").unwrap()["code"], "user");
        assert_eq!(language_preference("café naïve – plain"), None);
        assert_eq!(language_preference("misuse in Englishman"), None);
    }

    #[test]
    fn 기준값은_플래그_설정_해상도_순이다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let r = resolve_args(&argv(&["--deep", "x"]), &cwd, Some("s")).ok().unwrap();
        assert_eq!((r.threshold, r.threshold_source.as_str()), (0.35, "flag:--deep"));
        fs::create_dir_all(cwd.join(".gjc")).unwrap();
        fs::write(cwd.join(".gjc/config.yml"), "gjc:\n  deepInterview:\n    ambiguityThreshold: '0.25'\n").unwrap();
        let r = resolve_args(&argv(&["--deep", "x"]), &cwd, Some("s")).ok().unwrap();
        assert_eq!(r.threshold, 0.25);
        let r = resolve_args(&argv(&["--threshold", "0x1", "x"]), &cwd, Some("s")).ok().unwrap();
        assert_eq!((r.threshold, r.threshold_source.as_str()), (1.0, "flag:--threshold"));
        fs::write(cwd.join(".gjc/config.yml"), "gjc:\n  deepInterview:\n    ambiguityThreshold: 2\n").unwrap();
        let r = resolve_args(&argv(&["x"]), &cwd, Some("s")).ok().unwrap();
        assert_eq!(r.threshold_source, "default");
        assert_eq!(resolve_args(&argv(&["--threshold", "", "x"]), &cwd, Some("s")).err().map(|f| f.code), Some(2));
    }

    #[test]
    fn 심기는_상태와_항목을_적고_결정화_상태는_덮지_않는다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let out = run(&argv(&["--json", "--quick", "아이디어"]), &cwd, Some("s1"));
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["threshold"], json!(0.6));
        assert_eq!(v["language"]["code"], "user");
        let store = Store::new(&cwd, "s1");
        let state = store.read_mode(SKILL).unwrap();
        assert_eq!(state["current_phase"], "interviewing");
        assert_eq!(state["state"]["current_ambiguity"], json!(1));
        assert_eq!(state["receipt"]["command"], "gjc deep-interview seed");
        let snap = store.snapshot().unwrap();
        assert_eq!(snap["active_skills"][0]["hud"]["chips"][1]["value"], "100%/60%");
        let mut m = state.as_object().unwrap().clone();
        m.insert("state".into(), json!({"crystal": null}));
        fs::write(store.mode_path(SKILL), serde_json::to_string(&Value::Object(m)).unwrap()).unwrap();
        let again = run(&argv(&["둘째"]), &cwd, Some("s1"));
        assert_eq!((again.code, again.stderr.as_str()), (2, "deep-interview seed cannot replace canonical Crystal state"));
    }

    #[test]
    fn 추적은_깊이와_건너뛸_폴더를_지킨다() {
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        for rel in ["src/cli.ts", "node_modules/cli.ts", "a/b/c/d/e/f/g/cli.ts", "a/b/c/d/e/f/cli.ts", "src/cli.txt"] {
            let p = cwd.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        let paths: Vec<String> = relevant_paths(&cwd, &["cli".to_string()]).into_iter().map(|(p, _)| p).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"src/cli.ts".to_string()) && paths.contains(&"a/b/c/d/e/f/cli.ts".to_string()));
    }

    #[test]
    fn 스킬_활성화_앞쪽_옵션_파서와_우선순위는_8075와_같다() {
        // 아이디어 본문 안의 플래그는 무시한다.
        let p = parse_leading_threshold_options(Some("--trace --session-id s1 --threshold=0.22 --threshold-source cli-test build --quick --threshold 0.9"));
        assert_eq!(p.threshold, Some(0.22));
        assert_eq!(p.threshold_source.as_deref(), Some("cli-test"));
        assert!(p.resolutions.is_empty());

        // 충돌 해상도 플래그와 범위 밖 --threshold는 다음 층으로 넘긴다.
        let t = tempfile::tempdir().unwrap();
        let cwd = fs::canonicalize(t.path()).unwrap();
        let agent = tempfile::tempdir().unwrap();
        let agent_dir = fs::canonicalize(agent.path()).unwrap();

        assert_eq!(resolve_skill_activation_ambiguity_threshold(&cwd, Some("--quick --deep build"), Some(&agent_dir)), (0.05, "default".to_string()));
        assert_eq!(resolve_skill_activation_ambiguity_threshold(&cwd, Some("--threshold 2 --quick build"), Some(&agent_dir)), (0.6, "flag:--quick".to_string()));
        assert_eq!(resolve_skill_activation_ambiguity_threshold(&cwd, Some("--standard build"), Some(&agent_dir)), (0.5, "flag:--standard".to_string()));
        assert_eq!(resolve_skill_activation_ambiguity_threshold(&cwd, Some("--deep build"), Some(&agent_dir)), (0.35, "flag:--deep".to_string()));

        // 사용자 agentDir 설정은 해상도 플래그를 이긴다.
        let user_cfg = agent_dir.join("config.yml");
        fs::write(&user_cfg, "gjc:\n  deepInterview:\n    ambiguityThreshold: 0.2\n").unwrap();
        let (th, src) = resolve_skill_activation_ambiguity_threshold(&cwd, Some("--quick build"), Some(&agent_dir));
        assert_eq!((th, src), (0.2, fs::canonicalize(&user_cfg).unwrap().display().to_string()));

        // 프로젝트 설정은 사용자 설정을 이긴다.
        fs::create_dir_all(cwd.join(".gjc")).unwrap();
        let proj_cfg = cwd.join(".gjc/config.yml");
        fs::write(&proj_cfg, "gjc:\n  deepInterview:\n    ambiguityThreshold: 0.12\n").unwrap();
        let (th, src) = resolve_skill_activation_ambiguity_threshold(&cwd, Some("--quick build"), Some(&agent_dir));
        assert_eq!((th, src), (0.12, fs::canonicalize(&proj_cfg).unwrap().display().to_string()));

        // 명시 --threshold는 프로젝트 설정을 이긴다.
        assert_eq!(resolve_skill_activation_ambiguity_threshold(&cwd, Some("--threshold 0.3 build"), Some(&agent_dir)), (0.3, "flag:--threshold".to_string()));
        assert_eq!(
            resolve_skill_activation_ambiguity_threshold(&cwd, Some("--threshold=0.3 --threshold-source custom-flag build"), Some(&agent_dir)),
            (0.3, "custom-flag".to_string())
        );

        // 예약 옵션 이름 확인.
        assert!(is_reserved_deep_interview_option("threshold"));
        assert!(is_reserved_deep_interview_option("quick"));
        assert!(!is_reserved_deep_interview_option("custom-subskill"));
    }
}
