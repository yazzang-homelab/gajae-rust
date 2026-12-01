//! `gjcn autoresearch …`: 원본 `gjc-runtime/autoresearch-runtime.ts`의 `runNativeAutoresearchCommand`와 `commands/autoresearch.ts`.
//!
//! 세션 범위 연구 임무(`.gjc/_session-<id>/autoresearch/`)의 임무 파일(`mission.json`), 덧붙이기 전용 장부(`ledger.jsonl`),
//! 실행 기록(`runs.jsonl`, 원본 `autoresearch/runs.ts`의 `AutoresearchRunsStore`)을 다룬다.
//!
//! - 들이기: `intake --spec`·맨 `--spec`(명세 들이기, 질문 없음), 위치 목표·맨 호출(찬 들이기, 아무것도 쓰지 않음), `write`.
//! - `read`·`clear`(은퇴 폴더로 옮김)·`log-run`·`critic`·`verdict`.
//! - 성공한 쓰기 뒤에는 진행 항목(`state/active/autoresearch.json`)과 HUD를 다시 맞춘다(원본 `reconcileAutoresearchState`, 실패해도 결과는 그대로).

use std::fs;
use std::path::{Component, Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{AuditLine, CliOutcome, Store, now_iso};

const SKILL: &str = "autoresearch";
const MODES: [&str; 3] = ["web", "mixed", "data"];
const RUN_STATUSES: [&str; 4] = ["keep", "discard", "crash", "checks_failed"];
const MISSION_ARTIFACTS: [&str; 4] = ["mission.json", "ledger.jsonl", "runs.jsonl", "experiment.json"];
const COLD_NEXT: &str = "run goal, constraints, and deliverables clarification before research begins";
/// 원본 `LATEST_SESSION_TIE_WINDOW_MS`·`ACTIVITY_FUTURE_SKEW_MS`.
const TIE_WINDOW_MS: f64 = 1000.0;
const FUTURE_SKEW_MS: f64 = 120_000.0;
/// 원본 `HUD_TEXT_LIMIT`·`HUD_CHIP_LIMIT`.
const HUD_TEXT: usize = 80;
const HUD_CHIPS: usize = 6;

/// 원본 `renderAutoresearchHelp`.
const HELP: &str = r#"Run native GJC Autoresearch workflow commands

USAGE
  $ gjc autoresearch [--spec <path>] [--json] [goal...]
  $ gjc autoresearch intake --spec <path> [--json]
  $ gjc autoresearch read [--json]
  $ gjc autoresearch clear [--json]
  $ gjc autoresearch write --goal <goal> --mode <web|mixed|data> --slug <slug> [--deliverable <text>] [--constraint <text>] [--json]
  $ gjc autoresearch log-run --run-id <id> --status <status> --description <text> [--metric <number>] [--json]
  $ gjc autoresearch verdict --status-json <object> --evidence <text> --evaluator <id> [--caveat <text>] [--json]
  $ gjc autoresearch critic --status-json <object> --evidence <text> --evaluator <id> [--caveat <text>] [--json]

INTAKE
  intake --spec    Spec intake: read a persisted deep-interview spec and start research
                   with zero clarification questions. The spec must declare its mission
                   mode explicitly (a line like `autoresearch-mode: web`).
  positional goal  Cold intake: signals that goal/constraints/deliverables clarification
                   must run before research begins.
  bare invocation  Cold intake (no goal text).
  write            Persist a clarified cold-intake mission. Mode and slug are required.
  read             Read the current mission and append-only ledger.
  clear            Clear the mission artifact and retire its working set.
  log-run          Append one research run receipt to the mission ledger.
  verdict          Append the structured mission verdict receipt.
  critic           Append an optional structured critic receipt.
      --json       Output a machine-readable receipt.

STATE
  Mission/ledger/verdict state persists under .gjc/_session-{sessionid}/autoresearch/.
  The global autoresearch store is not written.

EXAMPLES
  $ gjc autoresearch --spec .gjc/_session-abc/specs/deep-interview-my-mission.md --json
  $ gjc autoresearch "Optimize the tokenizer throughput"
  $ gjc autoresearch
"#;

/// 실패: (종료 코드, 표준 오류 글). 원본 `CommandError`는 그 코드, 세션·그 밖의 오류는 1.
type Res<T> = Result<T, (i32, String)>;

fn cmd_err<T>(msg: impl Into<String>) -> Res<T> {
    Err((2, msg.into()))
}

fn other_err(msg: impl Into<String>) -> (i32, String) {
    (1, msg.into())
}

// ───────────────────────────── JS 흉내 ─────────────────────────────

/// JS 공백(`String.prototype.trim`): 유니코드 공백 + BOM, 다만 U+0085는 아니다.
fn is_js_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// `JSON.stringify`가 내는 수: 소수점 아래가 없으면 정수로 쓴다(`1.0` → `1`, `-0` → `0`).
fn js_value(v: Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 => json!(f as i64),
            _ => Value::Number(n),
        },
        Value::Array(a) => Value::Array(a.into_iter().map(js_value).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, js_value(v))).collect()),
        other => other,
    }
}

fn num(f: f64) -> Value {
    js_value(json!(f))
}

fn compact(v: &Value) -> String {
    serde_json::to_string(&js_value(v.clone())).unwrap_or_default()
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(&js_value(v.clone())).unwrap_or_default())
}

/// 원본 `renderCliWriteReceipt`.
fn receipt_line(v: Value) -> String {
    format!("{}\n", compact(&v))
}

/// `JSON.stringify(value)`(값이 없으면 `undefined`).
fn js_stringify(v: Option<&Value>) -> String {
    v.map_or_else(|| "undefined".into(), compact)
}

/// Bun `JSON.parse` 오류 문구.
fn js_parse_error(text: &str) -> String {
    gjc_ai::jsc_parse_error(text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".into())
}

fn parse_json(text: &str) -> Res<Value> {
    serde_json::from_str(text).map_err(|_| other_err(js_parse_error(text)))
}

/// Bun `Bun.file(p).json()`: 틀린 JSON이면 문구가 `JSON.parse`와 다르다.
fn parse_file_json(text: &str) -> Res<Value> {
    serde_json::from_str(text).map_err(|_| other_err("Failed to parse JSON"))
}

/// `Number(text)`: 맞지 않으면 NaN.
fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = t.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return digits.chars().fold(0.0, |acc, c| acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0)));
        }
    }
    let decimal = Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").expect("수 정규식");
    if decimal.is_match(t) { t.parse().unwrap_or(f64::NAN) } else { f64::NAN }
}

/// 원본 `dedupeStrings`: 다듬고 빈 것·겹친 것을 뺀다.
fn dedupe(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let t = js_trim(v);
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// 원본 `requireStringArray`.
fn require_string_array(value: &Value, field: &str) -> Res<Vec<String>> {
    let items = value.as_array().filter(|a| a.iter().all(Value::is_string)).ok_or_else(|| (2, format!("autoresearch {field} must be a string array")))?;
    Ok(dedupe(&items.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()))
}

/// `path.resolve(cwd, p)`: 글자로만 `.`·`..`를 푼다.
fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    let joined = if Path::new(p).is_absolute() { PathBuf::from(p) } else { cwd.join(p) };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

/// 원본 `AUTORESEARCH_*`·`HEADING_RE` 등을 한 번만 만든다.
struct Patterns {
    mode: Regex,
    metric: Regex,
    unit: Regex,
    direction: Regex,
    heading: Regex,
    bullet: Regex,
    criteria: Regex,
    interview: Regex,
    h1: Regex,
}

impl Patterns {
    fn new() -> Patterns {
        let r = |p: &str| Regex::new(p).expect("명세 정규식");
        Patterns {
            mode: r(r"(?i)^(?:[-*]\s+)?autoresearch-mode\s*:\s*(web|mixed|data)\s*$"),
            metric: r(r"(?i)^(?:[-*]\s+)?autoresearch-metric\s*:\s*(.+?)\s*$"),
            unit: r(r"(?i)^(?:[-*]\s+)?autoresearch-metric-unit\s*:\s*(.+?)\s*$"),
            direction: r(r"(?i)^(?:[-*]\s+)?autoresearch-metric-direction\s*:\s*(.+?)\s*$"),
            heading: r(r"^#{1,6}\s+(.+)$"),
            bullet: r(r"^[-*]\s+(.+)$"),
            criteria: r(r"^[-*]\s+\[[ xX]\]\s+(.+)$"),
            interview: r(r"(?i)^[-*]\s*Interview ID:\s*(.+)$"),
            h1: r(r"^#\s+\S"),
        }
    }
}

// ───────────────────────────── 세션·경로 ─────────────────────────────

fn unsafe_session(id: &str) -> bool {
    id == "." || id == ".." || id.contains('/') || id.contains('\\')
}

const UNSAFE_SESSION: &str = "session id must be a single path component (no separators or traversal)";

/// 원본 `resolveSessionIdFromSources`(이 명령은 `GJC_SESSION_ID`만 쓴다).
fn env_session(env: Option<&str>) -> Res<Option<String>> {
    match env.map(js_trim).filter(|s| !s.is_empty()) {
        Some(id) if unsafe_session(id) => Err(other_err(UNSAFE_SESSION)),
        Some(id) => Ok(Some(id.to_string())),
        None => Ok(None),
    }
}

/// 원본 `resolveGjcSessionForWrite`.
fn session_for_write(env: Option<&str>) -> Res<String> {
    env_session(env)?.ok_or_else(|| other_err("a session id is required to write state: pass --session-id, payload session_id, or set GJC_SESSION_ID"))
}

/// 원본 `decodeSessionSegment`(`decodeURIComponent`, 잘못된 꼴이면 `None`).
fn decode_segment(segment: &str) -> Option<String> {
    let s = segment.replace("%2E", ".");
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 원본 `readActivityMs`: 표지의 `updated_at`(미래로 2분 넘으면 후보 아님), 못 읽으면 파일 수정 시각.
fn activity_ms(marker: &Path) -> Option<f64> {
    let raw = fs::read_to_string(marker).ok()?;
    if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&raw)
        && let Some(ts) = o.get("updated_at").and_then(Value::as_str)
    {
        let parsed = chrono::DateTime::parse_from_rfc3339(ts)
            .map(|d| d.timestamp_millis() as f64)
            .ok()
            .or_else(|| chrono::NaiveDate::parse_from_str(ts, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp_millis() as f64));
        if let Some(ms) = parsed {
            let now = chrono::Utc::now().timestamp_millis() as f64;
            return (ms <= now + FUTURE_SKEW_MS).then_some(ms);
        }
    }
    let modified = fs::metadata(marker).ok()?.modified().ok()?;
    Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64() * 1000.0)
}

/// 원본 `resolveGjcSessionForRead`: 명시 id가 없으면 활동 표지가 가장 새로운 세션(1초 안 동률이면 거절).
fn session_for_read(cwd: &Path, env: Option<&str>) -> Res<String> {
    if let Some(id) = env_session(env)? {
        return Ok(id);
    }
    let mut candidates: Vec<(String, f64)> = Vec::new();
    let mut saw_unsafe = false;
    if let Ok(entries) = fs::read_dir(cwd.join(".gjc")) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(suffix) = name.strip_prefix("_session-").filter(|s| !s.is_empty()) else { continue };
            let Some(id) = decode_segment(suffix).filter(|d| !js_trim(d).is_empty()) else { continue };
            if unsafe_session(&id) {
                saw_unsafe = true;
                continue;
            }
            if let Some(ms) = activity_ms(&entry.path().join(".session-activity.json")) {
                candidates.push((id, ms));
            }
        }
    }
    if candidates.is_empty() {
        return Err(other_err(if saw_unsafe { UNSAFE_SESSION } else { "no active GJC session found: pass --session-id or set GJC_SESSION_ID" }));
    }
    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let first = candidates[0].1;
    if candidates.len() > 1 && first - candidates[1].1 <= TIE_WINDOW_MS {
        let tied: Vec<&str> = candidates.iter().filter(|c| first - c.1 <= TIE_WINDOW_MS).map(|c| c.0.as_str()).collect();
        return Err(other_err(format!("ambiguous latest session among [{}]: pass --session-id or set GJC_SESSION_ID", tied.join(", "))));
    }
    Ok(candidates.swap_remove(0).0)
}

/// 원본 `AutoresearchPaths` + 실행 기록 경로.
struct Ctx {
    store: Store,
    dir: PathBuf,
    mission: PathBuf,
    ledger: PathBuf,
    retired: PathBuf,
    runs: PathBuf,
    config: PathBuf,
}

impl Ctx {
    fn new(cwd: &Path, session: &str) -> Ctx {
        let store = Store::new(cwd, session);
        let dir = store.state_dir().parent().map_or_else(|| cwd.join(".gjc"), Path::to_path_buf).join(SKILL);
        Ctx { mission: dir.join("mission.json"), ledger: dir.join("ledger.jsonl"), retired: dir.join("retired"), runs: dir.join("runs.jsonl"), config: dir.join("experiment.json"), dir, store }
    }

    fn paths_json(&self) -> Value {
        json!({"dir": display(&self.dir), "missionPath": display(&self.mission), "ledgerPath": display(&self.ledger), "retiredRoot": display(&self.retired)})
    }

    /// 상태 쓰개 감사 한 줄(스킬 `autoresearch`).
    fn audit(&self, category: &str, verb: &str, path: &Path) {
        let id = uuid::Uuid::new_v4().to_string();
        self.store.audit_line(AuditLine { skill: Some(SKILL), category, verb, owner: "gjc-runtime", mutation_id: &id, extra: Map::new(), forced: false, paths: &[path.to_path_buf()] });
    }

    /// 원본 `writeSessionActivityMarker`(쓴 파일의 절대 경로).
    fn touch_activity(&self, path: &Path) -> Res<()> {
        let marker = json!({"session_id": self.store.session_id, "updated_at": now_iso(), "writer": "autoresearch-runtime", "path": display(path)});
        let root = self.dir.parent().unwrap_or(&self.dir);
        fs::create_dir_all(root).map_err(|e| other_err(e.to_string()))?;
        fs::write(root.join(".session-activity.json"), pretty(&marker)).map_err(|e| other_err(e.to_string()))
    }
}

fn io_err(e: std::io::Error) -> (i32, String) {
    other_err(e.to_string())
}

fn write_atomic(path: &Path, text: &str) -> Res<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_err)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, text).map_err(io_err)?;
    fs::rename(&tmp, path).map_err(io_err)
}

fn append_line(path: &Path, line: &str) -> Res<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_err)?;
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).map_err(io_err)?;
    use std::io::Write;
    writeln!(f, "{line}").map_err(io_err)
}

fn read_optional(path: &Path) -> Res<Option<String>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(e)),
    }
}

// ───────────────────────────── 임무·장부 ─────────────────────────────

/// 원본 `assertAutoresearchMode`.
fn assert_mode(value: Option<&Value>, source: &str) -> Res<String> {
    match value.and_then(Value::as_str) {
        Some(m) if MODES.contains(&m) => Ok(m.to_string()),
        _ => cmd_err(format!(
            "autoresearch mission mode must be one of web, mixed, or data ({source}); received {}. Mode is never inferred from the presence of a data file — declare it explicitly at intake.",
            js_stringify(value)
        )),
    }
}

/// 원본 `normalizeAutoresearchMission`: 저장 꼴에서 임무 필드만 골라 다듬는다.
fn normalize_mission(value: &Value) -> Res<Map<String, Value>> {
    let Some(record) = value.as_object() else { return cmd_err("autoresearch mission.json must contain a JSON object") };
    let text = |k: &str| record.get(k).and_then(Value::as_str);
    let objective = text("objective").map(js_trim).unwrap_or("");
    let slug = text("slug").map(js_trim).unwrap_or("");
    if objective.is_empty() {
        return cmd_err("autoresearch mission.json is missing objective");
    }
    if slug.is_empty() {
        return cmd_err("autoresearch mission.json is missing slug");
    }
    let mode = assert_mode(record.get("mode"), "mission.json")?;
    let created = text("createdAt").unwrap_or("").to_string();
    let updated = text("updatedAt").map_or_else(|| created.clone(), str::to_string);
    let intake = if text("intake") == Some("handoff") { "handoff" } else { "cold" };
    let list = |k: &str| record.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(json!([]));
    let deliverables = require_string_array(&list("deliverables"), "mission.json deliverables")?;
    let constraints = require_string_array(&list("constraints"), "mission.json constraints")?;
    let mut m = Map::new();
    m.insert("objective".into(), json!(objective));
    m.insert("mode".into(), json!(mode));
    m.insert("deliverables".into(), json!(deliverables));
    m.insert("constraints".into(), json!(constraints));
    m.insert("slug".into(), json!(slug));
    m.insert("intake".into(), json!(intake));
    m.insert("createdAt".into(), json!(created));
    m.insert("updatedAt".into(), json!(updated));
    for key in ["specPath", "handedOffAt"] {
        if let Some(v) = text(key).filter(|v| !js_trim(v).is_empty()) {
            m.insert(key.into(), json!(v));
        }
    }
    for key in ["primaryMetric", "metricUnit"] {
        if let Some(v) = text(key).map(js_trim).filter(|v| !v.is_empty()) {
            m.insert(key.into(), json!(v));
        }
    }
    if let Some(d) = text("metricDirection").filter(|d| *d == "higher" || *d == "lower") {
        m.insert("metricDirection".into(), json!(d));
    }
    Ok(m)
}

/// 원본 `readAutoresearchMission`: 없으면 `None`.
fn read_mission(ctx: &Ctx) -> Res<Option<Map<String, Value>>> {
    match read_optional(&ctx.mission)? {
        None => Ok(None),
        Some(text) => normalize_mission(&parse_file_json(&text)?).map(Some),
    }
}

/// 원본 `readAutoresearchLedger`.
fn read_ledger(ctx: &Ctx) -> Res<Vec<Value>> {
    let Some(text) = read_optional(&ctx.ledger)? else { return Ok(Vec::new()) };
    text.split('\n').map(|l| js_trim(l.strip_suffix('\r').unwrap_or(l))).filter(|l| !l.is_empty()).map(parse_json).collect()
}

/// 원본 `appendAutoresearchLedger`: `eventId`가 앞, `timestamp`가 뒤.
fn append_ledger(ctx: &Ctx, payload: Vec<(&str, Value)>) -> Res<Map<String, Value>> {
    let mut entry = Map::new();
    entry.insert("eventId".into(), json!(uuid::Uuid::new_v4().to_string()));
    for (k, v) in payload {
        entry.insert(k.into(), v);
    }
    entry.insert("timestamp".into(), json!(now_iso()));
    append_line(&ctx.ledger, &compact(&Value::Object(entry.clone())))?;
    ctx.audit("ledger", "append", &ctx.ledger);
    ctx.touch_activity(&ctx.ledger)?;
    Ok(entry)
}

/// 원본 `persistAutoresearchMission`: 저장 꼴에 `state_revision`을 하나 올려 붙인다(원본 `policy: "source"`).
fn persist_mission(ctx: &Ctx, mission: &Map<String, Value>) -> Res<()> {
    let current = match read_optional(&ctx.mission)? {
        None => 0.0,
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(o)) => o.get("state_revision").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(0.0),
            Ok(_) => return cmd_err(format!("existing autoresearch mission is corrupt or tampered (state file must contain a JSON object); refusing to overwrite {}", display(&ctx.mission))),
            Err(_) => return cmd_err(format!("existing autoresearch mission is corrupt or tampered ({}); refusing to overwrite {}", js_parse_error(&text), display(&ctx.mission))),
        },
    };
    let mut stored = mission.clone();
    stored.insert("state_revision".into(), num(current + 1.0));
    write_atomic(&ctx.mission, &pretty(&Value::Object(stored)))?;
    ctx.audit("state", "write", &ctx.mission);
    ctx.touch_activity(&ctx.mission)
}

/// 원본 `normalizeMetricContract`.
fn metric_contract(primary: Option<&str>, unit: Option<&str>, direction: Option<&str>, context: &str) -> Res<Vec<(&'static str, String)>> {
    let mut out = Vec::new();
    if let Some(p) = primary.map(js_trim).filter(|p| !p.is_empty()) {
        out.push(("primaryMetric", p.to_string()));
    }
    if let Some(u) = unit.map(js_trim).filter(|u| !u.is_empty()) {
        out.push(("metricUnit", u.to_string()));
    }
    if let Some(raw) = direction {
        let d = js_trim(raw).to_lowercase();
        if !d.is_empty() {
            if d != "higher" && d != "lower" {
                return cmd_err(format!("{context} metric direction must be \"higher\" or \"lower\"; received {}. It is never inferred.", js_stringify(Some(&json!(raw)))));
            }
            out.push(("metricDirection", d));
        }
    }
    Ok(out)
}

/// 임무를 새로 쓰고 장부에 생성·모드 변경을 남긴다(원본 `autoresearchWrite`·`autoresearchIntake`의 뒷부분).
fn store_mission(ctx: &Ctx, existing: Option<&Map<String, Value>>, mission: &Map<String, Value>, spec_path: Option<&str>) -> Res<Option<Map<String, Value>>> {
    persist_mission(ctx, mission)?;
    let s = |k: &str| mission.get(k).cloned().unwrap_or(Value::Null);
    match existing {
        None => {
            let mut payload = vec![("event", json!("mission_created")), ("slug", s("slug")), ("mode", s("mode")), ("objective", s("objective"))];
            if let Some(p) = spec_path {
                payload.push(("specPath", json!(p)));
            }
            append_ledger(ctx, payload).map(Some)
        }
        Some(prev) if prev.get("mode") != mission.get("mode") => append_ledger(ctx, vec![("event", json!("mode_set")), ("slug", s("slug")), ("mode", s("mode")), ("previousMode", prev.get("mode").cloned().unwrap_or(Value::Null))]).map(Some),
        Some(_) => Ok(None),
    }
}

// ───────────────────────────── 실행 기록 ─────────────────────────────

/// 원본 `normalizeRunRecord`: 모양이 틀리면 `None`.
fn normalize_run(value: &Value) -> Option<Map<String, Value>> {
    let r = value.as_object()?;
    let run_id = r.get("runId").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let status = match r.get("status") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if RUN_STATUSES.contains(&s.as_str()) => json!(s),
        Some(_) => return None,
    };
    let number = |k: &str| r.get(k).filter(|v| v.is_number()).cloned();
    let finite = |k: &str| r.get(k).filter(|v| v.as_f64().is_some_and(f64::is_finite)).cloned();
    let string = |k: &str| r.get(k).filter(|v| v.is_string()).cloned();
    let strings = |k: &str| Value::Array(r.get(k).and_then(Value::as_array).map(|a| a.iter().filter(|v| v.is_string()).cloned().collect()).unwrap_or_default());
    let metrics: Map<String, Value> = r
        .get("metrics")
        .and_then(Value::as_object)
        .map(|o| o.iter().filter(|(k, v)| !matches!(k.as_str(), "__proto__" | "constructor" | "prototype") && v.as_f64().is_some_and(f64::is_finite)).map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let mut m = Map::new();
    m.insert("runId".into(), json!(run_id));
    m.insert("runNumber".into(), number("runNumber").unwrap_or(json!(0)));
    m.insert("segment".into(), number("segment").unwrap_or(json!(0)));
    m.insert("command".into(), string("command").unwrap_or(json!("")));
    m.insert("startedAt".into(), number("startedAt").unwrap_or(json!(0)));
    m.insert("completedAt".into(), number("completedAt").unwrap_or(Value::Null));
    m.insert("durationMs".into(), number("durationMs").unwrap_or(Value::Null));
    m.insert("exitCode".into(), number("exitCode").unwrap_or(Value::Null));
    m.insert("timedOut".into(), json!(r.get("timedOut") == Some(&Value::Bool(true))));
    m.insert("status".into(), status);
    m.insert("description".into(), string("description").unwrap_or(Value::Null));
    m.insert("metric".into(), finite("metric").unwrap_or(Value::Null));
    m.insert("metrics".into(), Value::Object(metrics));
    m.insert("asi".into(), r.get("asi").filter(|v| v.is_object() || v.is_array()).cloned().unwrap_or(Value::Null));
    m.insert("commitHash".into(), string("commitHash").unwrap_or(Value::Null));
    m.insert("confidence".into(), finite("confidence").unwrap_or(Value::Null));
    m.insert("preRunDirtyPaths".into(), strings("preRunDirtyPaths"));
    m.insert("modifiedPaths".into(), strings("modifiedPaths"));
    m.insert("scopeDeviations".into(), strings("scopeDeviations"));
    m.insert("justification".into(), string("justification").unwrap_or(Value::Null));
    m.insert("flagged".into(), json!(r.get("flagged") == Some(&Value::Bool(true))));
    m.insert("flaggedReason".into(), string("flaggedReason").unwrap_or(Value::Null));
    m.insert("loggedAt".into(), number("loggedAt").unwrap_or(Value::Null));
    m.insert("abandonedAt".into(), number("abandonedAt").unwrap_or(Value::Null));
    Some(m)
}

/// 원본 `readRunRecords`.
fn read_runs(ctx: &Ctx) -> Res<Vec<Map<String, Value>>> {
    let Some(text) = read_optional(&ctx.runs)? else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for line in text.split('\n') {
        let t = js_trim(line.strip_suffix('\r').unwrap_or(line));
        if !t.is_empty()
            && let Some(r) = normalize_run(&parse_json(t)?)
        {
            out.push(r);
        }
    }
    Ok(out)
}

/// 원본 `autoresearchRunsStore`의 실험 설정 유무와 현재 구간: `experiment.json`, 없으면 임무에서 만든 기본값(구간 0).
fn experiment_segment(ctx: &Ctx) -> Res<Option<Value>> {
    if let Some(text) = read_optional(&ctx.config)? {
        let v = parse_file_json(&text)?;
        if let Some(o) = v.as_object().filter(|o| o.get("name").and_then(Value::as_str).is_some_and(|n| !n.is_empty())) {
            return Ok(Some(o.get("currentSegment").filter(|s| s.is_number()).cloned().unwrap_or(json!(0))));
        }
    }
    Ok(read_mission(ctx)?.map(|_| json!(0)))
}

fn now_ms() -> Value {
    json!(chrono::Utc::now().timestamp_millis())
}

/// 원본 `#rewrite`: 다시 읽어 고친 뒤 통째로 쓴다.
fn rewrite_runs(ctx: &Ctx, run_id: &str, patch: impl FnOnce(&mut Map<String, Value>)) -> Res<()> {
    let _lock = super::state_lock::hold(&ctx.runs).map_err(other_err)?;
    let mut runs = read_runs(ctx)?;
    let Some(run) = runs.iter_mut().find(|r| r.get("runId").and_then(Value::as_str) == Some(run_id)) else {
        return Err(other_err(format!("Autoresearch run {run_id} not found")));
    };
    patch(run);
    let text: Vec<String> = runs.iter().map(|r| compact(&Value::Object(r.clone()))).collect();
    let body = text.join("\n");
    write_atomic(&ctx.runs, &if body.is_empty() { String::new() } else { format!("{body}\n") })?;
    ctx.audit("ledger", "run_updated", &ctx.runs);
    Ok(())
}

/// 원본 `autoresearchLogRun`.
fn log_run(ctx: &Ctx, run_id: &str, status: &str, description: &str, metric: Option<f64>, slug: Option<&str>) -> Res<Map<String, Value>> {
    let Some(segment) = experiment_segment(ctx)? else { return cmd_err("autoresearch run logging requires an active mission") };
    let runs = read_runs(ctx)?;
    let pending = runs.iter().find(|r| r.get("runId").and_then(Value::as_str) == Some(run_id)).filter(|r| r.get("status").is_some_and(Value::is_null) && r.get("abandonedAt").is_some_and(Value::is_null));
    let target = match pending {
        Some(_) => run_id.to_string(),
        None => {
            let next = runs.iter().filter_map(|r| r.get("runNumber").and_then(Value::as_f64)).fold(0.0, f64::max) + 1.0;
            let id = uuid::Uuid::new_v4().to_string();
            let mut record = Map::new();
            record.insert("runId".into(), json!(id));
            record.insert("runNumber".into(), num(next));
            record.insert("segment".into(), segment);
            record.insert("command".into(), json!("research observation"));
            record.insert("startedAt".into(), now_ms());
            for key in ["completedAt", "durationMs", "exitCode"] {
                record.insert(key.into(), Value::Null);
            }
            record.insert("timedOut".into(), json!(false));
            for key in ["status", "description", "metric"] {
                record.insert(key.into(), Value::Null);
            }
            record.insert("metrics".into(), json!({}));
            for key in ["asi", "commitHash", "confidence"] {
                record.insert(key.into(), Value::Null);
            }
            for key in ["preRunDirtyPaths", "modifiedPaths", "scopeDeviations"] {
                record.insert(key.into(), json!([]));
            }
            record.insert("justification".into(), Value::Null);
            record.insert("flagged".into(), json!(false));
            for key in ["flaggedReason", "loggedAt", "abandonedAt"] {
                record.insert(key.into(), Value::Null);
            }
            append_line(&ctx.runs, &compact(&Value::Object(record)))?;
            ctx.audit("ledger", "run_started", &ctx.runs);
            id
        }
    };
    let failed = status == "crash" || status == "checks_failed";
    rewrite_runs(ctx, &target, |r| {
        r.insert("exitCode".into(), json!(if failed { 1 } else { 0 }));
        r.insert("timedOut".into(), json!(false));
        r.insert("completedAt".into(), now_ms());
    })?;
    rewrite_runs(ctx, &target, |r| {
        r.insert("status".into(), json!(status));
        r.insert("description".into(), json!(description));
        if let Some(m) = metric {
            r.insert("metric".into(), num(m));
        }
        r.insert("loggedAt".into(), now_ms());
    })?;
    let mut payload = vec![("event", json!("run_logged")), ("run_id", json!(target)), ("status", json!(status)), ("description", json!(description))];
    if let Some(s) = slug.map(js_trim).filter(|s| !s.is_empty()) {
        payload.push(("slug", json!(s)));
    }
    if let Some(m) = metric.filter(|m| m.is_finite()) {
        payload.push(("metric", num(m)));
    }
    let event = append_ledger(ctx, payload)?;
    if let Some(mission) = read_mission(ctx)? {
        reconcile(ctx, Some(&mission), "research", true);
    }
    Ok(event)
}

// ───────────────────────────── 진행 항목·HUD ─────────────────────────────

/// 원본 `sanitizeHudString`.
fn hud_text(value: &str, limit: usize) -> Option<String> {
    let ansi = Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ANSI 정규식");
    let breaks = Regex::new(r"[\r\n\t]+").expect("줄바꿈 정규식");
    let cleaned = breaks.replace_all(&ansi.replace_all(value, ""), " ").to_string();
    let t = js_trim(&cleaned);
    if t.is_empty() {
        return None;
    }
    let mut units = 0;
    let mut out = String::new();
    for c in t.chars() {
        units += c.len_utf16();
        if units > limit {
            break;
        }
        out.push(c);
    }
    Some(out)
}

/// 원본 `buildAutoresearchHudSummary` + `normalizeWorkflowHudSummary`.
fn build_hud(mission: &Map<String, Value>, phase: &str, verdict: Option<String>, statuses: &[String]) -> Value {
    let total = statuses.len();
    let count = |s: &str| statuses.iter().filter(|x| *x == s).count();
    let chip = |label: &str, value: Option<String>, priority: u64| value.filter(|v| !v.is_empty()).map(|v| (label.to_string(), v, priority, None::<&str>));
    let text = |k: &str| mission.get(k).and_then(Value::as_str).map(str::to_string);
    let mut chips = Vec::new();
    if phase == "verdict" {
        chips.push(chip("verdict", Some(verdict.unwrap_or_else(|| "issued".into())), 5));
    }
    chips.push(chip("phase", Some(phase.to_string()), 10));
    // 실행 기록이 없고 판정 전이면 단계 칩만 보인다.
    let visible = if total == 0 && phase != "verdict" {
        chips
    } else {
        if total > 0 {
            chips.push(chip("exp", Some(format!("{}/{total}", count("keep"))), 20));
        }
        let crash = count("crash");
        let checks = count("checks_failed");
        chips.push((crash > 0).then(|| ("crash".to_string(), crash.to_string(), 4, Some("warning"))));
        chips.push((checks > 0).then(|| ("checks_failed".to_string(), checks.to_string(), 5, Some("warning"))));
        chips.push(chip("mode", text("mode"), 30));
        chips.push(chip("intake", text("intake"), 40));
        chips.push(chip("spec", text("specPath"), 45));
        chips
    };
    let chips: Vec<Value> = visible
        .into_iter()
        .flatten()
        .filter_map(|(label, value, priority, severity)| {
            let label = hud_text(&label, 32)?;
            let mut c = Map::new();
            c.insert("label".into(), json!(label));
            if let Some(v) = hud_text(&value, HUD_TEXT) {
                c.insert("value".into(), json!(v));
            }
            c.insert("priority".into(), json!(priority));
            if let Some(s) = severity {
                c.insert("severity".into(), json!(s));
            }
            Some(Value::Object(c))
        })
        .take(HUD_CHIPS)
        .collect();
    let mut hud = Map::new();
    hud.insert("version".into(), json!(1));
    if let Some(s) = text("slug").and_then(|s| hud_text(&format!("autoresearch mission {s}"), HUD_TEXT)) {
        hud.insert("summary".into(), json!(s));
    }
    if !chips.is_empty() {
        hud.insert("chips".into(), Value::Array(chips));
    }
    hud.insert("updated_at".into(), json!(now_iso()));
    Value::Object(hud)
}

/// 원본 `reconcileAutoresearchState` → `syncSkillActiveState`: 진행 항목을 쓰거나(비활성이면 지우고) 스냅숏을 다시 만든다. 실패는 삼킨다.
fn reconcile(ctx: &Ctx, mission: Option<&Map<String, Value>>, phase: &str, active: bool) {
    let _ = try_reconcile(ctx, mission, phase, active);
}

fn try_reconcile(ctx: &Ctx, mission: Option<&Map<String, Value>>, phase: &str, active: bool) -> Res<()> {
    let ledger = read_ledger(ctx)?;
    let statuses: Vec<String> = read_runs(ctx)?.iter().filter_map(|r| r.get("status").and_then(Value::as_str).map(str::to_string)).collect();
    let verdict = ledger.iter().rev().find(|e| e.get("event").and_then(Value::as_str) == Some("verdict_issued") && e.get("verdictReceipt").is_some_and(|r| !r.is_null())).and_then(|e| {
        let status = e.get("verdictReceipt")?.get("status").filter(|s| !s.is_null())?;
        status.get("verdict").and_then(Value::as_str).or_else(|| status.get("status").and_then(Value::as_str)).map(str::to_string)
    });
    let store = &ctx.store;
    if active {
        let now = now_iso();
        let mut extra = Map::new();
        extra.insert("activated_at".into(), json!(now));
        let hud = mission.map_or_else(|| json!({"version": 1, "summary": "autoresearch mission cleared", "updated_at": now_iso()}), |m| build_hud(m, phase, verdict, &statuses));
        extra.insert("hud".into(), hud);
        if store.upsert_entry(SKILL, phase, true, &now, extra).map_err(other_err)? {
            store.audit(None, "write-active-entry", "gjc-runtime", false, &[store.entry_path(SKILL)]);
        }
    } else {
        store.remove_entry(SKILL, "gjc-runtime");
    }
    store.rebuild_snapshot(Some(SKILL), None, false).map_err(other_err)?;
    store.audit(None, "rebuild-active-snapshot", "gjc-runtime", false, &[store.snapshot_path()]);
    Ok(())
}

// ───────────────────────────── 명세 들이기 ─────────────────────────────

/// 원본 `sectionBullets`.
fn section_bullets(p: &Patterns, lines: &[&str], names: &[&str]) -> Vec<String> {
    let mut current: Option<String> = None;
    let mut bullets = Vec::new();
    for line in lines {
        let t = js_trim(line);
        if let Some(h) = p.heading.captures(t) {
            current = Some(js_trim(&h[1]).to_lowercase());
            continue;
        }
        if !current.as_deref().is_some_and(|c| names.contains(&c)) {
            continue;
        }
        if let Some(b) = p.bullet.captures(t) {
            let text = js_trim(&b[1]);
            if !text.is_empty() {
                bullets.push(text.to_string());
            }
        }
    }
    dedupe(&bullets)
}

/// 원본 `sanitizeSpecSlug`.
fn sanitize_slug(value: &str) -> Res<String> {
    let lowered = js_trim(value).to_lowercase();
    let replaced = Regex::new(r"[^a-z0-9._-]+").expect("이름 정규식").replace_all(&lowered, "-").to_string();
    let slug = replaced.trim_matches('-').to_string();
    if slug.is_empty() {
        return cmd_err("autoresearch spec intake could not derive a mission slug from the spec");
    }
    Ok(slug)
}

/// node `path.basename(p, path.extname(p))`.
fn stem(path: &Path) -> String {
    let base = path.file_name().map(|b| b.to_string_lossy().to_string()).unwrap_or_default();
    match base.rfind('.') {
        Some(i) if i > 0 => base[..i].to_string(),
        _ => base,
    }
}

/// 원본 `parseAutoresearchSpec`: 임무 모드는 명세가 꼭 밝혀야 한다.
fn parse_spec(text: &str, spec_path: &Path) -> Res<Map<String, Value>> {
    let p = Patterns::new();
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let shown = display(spec_path);
    let Some(mode) = lines.iter().find_map(|l| p.mode.captures(js_trim(l)).map(|c| c[1].to_lowercase())) else {
        return cmd_err(format!(
            "autoresearch spec intake requires the spec to declare its mission mode explicitly with a line like \"autoresearch-mode: web\" (one of web, mixed, data) at {shown}. Mode is never inferred from the presence of a data file."
        ));
    };
    let first = |re: &Regex| lines.iter().find_map(|l| re.captures(js_trim(l)).map(|c| c[1].to_string()));
    let metric = metric_contract(first(&p.metric).as_deref(), first(&p.unit).as_deref(), first(&p.direction).as_deref(), &format!("autoresearch spec intake at {shown}"))?;
    let h1 = lines.iter().find(|l| p.h1.is_match(js_trim(l)));
    let objective = match h1.or_else(|| lines.iter().find(|l| !js_trim(l).is_empty())) {
        Some(l) => Regex::new(r"^#\s+").expect("제목 정규식").replace(js_trim(l), "").to_string(),
        None => spec_path.file_name().map(|b| b.to_string_lossy().to_string()).unwrap_or_default(),
    };
    let deliverables = section_bullets(&p, &lines, &["deliverables"]);
    let final_deliverables = if deliverables.is_empty() {
        section_bullets(&p, &lines, &["acceptance criteria"]).into_iter().map(|t| p.criteria.captures(&t).map_or_else(|| t.clone(), |c| js_trim(&c[1]).to_string())).collect()
    } else {
        deliverables
    };
    let constraints = section_bullets(&p, &lines, &["constraints"]);
    let interview = lines.iter().find(|l| p.interview.is_match(js_trim(l))).and_then(|l| p.interview.captures(js_trim(l)).map(|c| js_trim(&c[1]).to_string()));
    let slug = sanitize_slug(&interview.unwrap_or_else(|| stem(spec_path)))?;
    let mut m = Map::new();
    m.insert("objective".into(), json!(objective));
    m.insert("mode".into(), json!(mode));
    m.insert("deliverables".into(), json!(final_deliverables));
    m.insert("constraints".into(), json!(constraints));
    m.insert("slug".into(), json!(slug));
    for (k, v) in metric {
        m.insert(k.into(), json!(v));
    }
    Ok(m)
}

/// Bun `fs.readFile`의 오류 문구.
fn read_error(e: &std::io::Error, path: &Path) -> String {
    match e.raw_os_error() {
        Some(libc::ENOENT) => format!("ENOENT: no such file or directory, open '{}'", display(path)),
        Some(libc::EISDIR) => "EISDIR: illegal operation on a directory, read".into(),
        Some(libc::EACCES) => format!("EACCES: permission denied, open '{}'", display(path)),
        _ => e.to_string(),
    }
}

/// 명세 들이기 결과: 경로 묶음, 새 임무, 명세 절대 경로, 남긴 장부 사건.
type Intake = (Ctx, Map<String, Value>, String, Option<Map<String, Value>>);

/// 원본 `autoresearchIntake`.
fn intake(cwd: &Path, env: Option<&str>, spec: &str) -> Res<Intake> {
    let spec_path = resolve_path(cwd, spec);
    let shown = display(&spec_path);
    let text = fs::read(&spec_path).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| (2, format!("autoresearch spec intake could not read spec at {shown}: {}", read_error(&e, &spec_path))))?;
    let parsed = parse_spec(&text, &spec_path)?;
    let ctx = Ctx::new(cwd, &session_for_write(env)?);
    let now = now_iso();
    let existing = read_mission(&ctx)?;
    let mut mission = Map::new();
    for key in ["objective", "mode", "deliverables", "constraints", "slug"] {
        mission.insert(key.into(), parsed[key].clone());
    }
    mission.insert("intake".into(), json!("handoff"));
    mission.insert("createdAt".into(), existing.as_ref().and_then(|e| e.get("createdAt").cloned()).unwrap_or_else(|| json!(now)));
    mission.insert("updatedAt".into(), json!(now));
    mission.insert("specPath".into(), json!(shown));
    mission.insert("handedOffAt".into(), json!(now));
    for key in ["primaryMetric", "metricUnit", "metricDirection"] {
        if let Some(v) = parsed.get(key) {
            mission.insert(key.into(), v.clone());
        }
    }
    let event = store_mission(&ctx, existing.as_ref(), &mission, Some(&shown))?;
    Ok((ctx, mission, shown, event))
}

fn spec_receipt(ctx: &Ctx, mission: &Map<String, Value>, spec: &str, event: Option<&Map<String, Value>>, json_out: bool) -> String {
    if json_out {
        let mut r = Map::new();
        r.insert("ok".into(), json!(true));
        r.insert("intake".into(), json!("handoff"));
        r.insert("mission".into(), Value::Object(mission.clone()));
        r.insert("mission_path".into(), json!(display(&ctx.mission)));
        r.insert("spec_path".into(), json!(spec));
        if let Some(e) = event {
            r.insert("ledger_event".into(), e["event"].clone());
        }
        return receipt_line(Value::Object(r));
    }
    let s = |k: &str| mission.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    format!(
        "autoresearch intake=handoff slug={}\nmode={}\nobjective={}\nspec_path={spec}\nmission_path={}\nresearch may begin; zero clarification questions.\n",
        s("slug"),
        s("mode"),
        s("objective"),
        display(&ctx.mission)
    )
}

// ───────────────────────────── 지우기 ─────────────────────────────

fn move_if_present(from: &Path, to: &Path) -> Res<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(e)),
    }
}

/// 원본 `retireAutoresearchMissionArtifacts`: `retired/<slug>.<시각>`(겹치면 `-2`, `-3`…)으로 옮긴다.
fn retire(ctx: &Ctx, slug: &str) -> Res<PathBuf> {
    let stamp = now_iso().replace([':', '.'], "-");
    fs::create_dir_all(&ctx.retired).map_err(io_err)?;
    let base = ctx.retired.join(format!("{slug}.{stamp}"));
    let mut attempt = 1;
    let target = loop {
        let candidate = if attempt == 1 { base.clone() } else { PathBuf::from(format!("{}-{attempt}", display(&base))) };
        match fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(io_err(e)),
        }
    };
    for name in MISSION_ARTIFACTS {
        move_if_present(&ctx.dir.join(name), &target.join(name))?;
    }
    move_if_present(&ctx.dir.join("runs"), &target.join("runs"))?;
    Ok(target)
}

// ───────────────────────────── 인자 ─────────────────────────────

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).map(String::as_str)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// 원본 `assertOnlyAutoresearchFlags`.
fn only_flags(args: &[String], allowed: &[&str]) -> Res<()> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.starts_with("--") {
            if !allowed.contains(&arg.as_str()) {
                return cmd_err(format!("unknown flag for gjc autoresearch: {arg}"));
            }
            if arg != "--json" {
                i += 1;
            }
        }
        i += 1;
    }
    Ok(())
}

/// 원본 `requiredFlagValue`.
fn required(args: &[String], flag: &str) -> Res<String> {
    match flag_value(args, flag).map(js_trim).filter(|v| !v.is_empty()) {
        Some(v) => Ok(v.to_string()),
        None => cmd_err(format!("{flag} requires a non-empty value")),
    }
}

/// 원본 `repeatedFlagValues`.
fn repeated(args: &[String], flag: &str) -> Res<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            match args.get(i + 1) {
                Some(v) if !v.is_empty() && !v.starts_with("--") => out.push(v.clone()),
                _ => return cmd_err(format!("{flag} requires a non-empty value")),
            }
            i += 1;
        }
        i += 1;
    }
    Ok(out)
}

/// 원본 `assertStructuredStatus`.
fn structured(v: &Value, source: &str) -> Res<Map<String, Value>> {
    match v {
        Value::Object(o) => Ok(o.clone()),
        other => cmd_err(format!("autoresearch {source} must be a structured object; received {}", compact(other))),
    }
}

/// 원본 `jsonObjectFlag`.
fn json_object_flag(args: &[String], flag: &str) -> Res<Map<String, Value>> {
    let raw = required(args, flag)?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) => structured(&v, flag),
        Err(_) => cmd_err(format!("{flag} must be a JSON object")),
    }
}

/// 원본 `extractPositionalGoal`.
fn positional_goal(args: &[String]) -> Res<String> {
    let mut parts: Vec<&str> = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if arg == "--spec" {
            skip = true;
            continue;
        }
        if arg == "--json" {
            continue;
        }
        if arg.starts_with('-') {
            return cmd_err(format!("unknown flag for gjc autoresearch: {arg}"));
        }
        parts.push(arg);
    }
    Ok(js_trim(&parts.join(" ")).to_string())
}

/// 원본 `assertSafePathComponent`.
fn safe_component(value: &str, label: &str) -> Res<()> {
    let ok = Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$").expect("경로 조각 정규식").is_match(value) && !value.contains("..");
    if ok { Ok(()) } else { cmd_err(format!("invalid path component for --{label}: {value}")) }
}

// ───────────────────────────── 동사 ─────────────────────────────

/// 원본 `autoresearchWrite` + CLI `write`.
fn write_verb(cwd: &Path, env: Option<&str>, args: &[String]) -> Res<String> {
    only_flags(&args[1..], &["--goal", "--mode", "--slug", "--deliverable", "--constraint", "--primary-metric", "--metric-unit", "--metric-direction", "--json"])?;
    let (Some(goal), Some(mode), Some(slug)) = (flag_value(args, "--goal"), flag_value(args, "--mode"), flag_value(args, "--slug")) else {
        return cmd_err("write requires --goal, --mode, and --slug");
    };
    let deliverables = repeated(args, "--deliverable")?;
    let constraints = repeated(args, "--constraint")?;
    let objective = js_trim(goal);
    if objective.is_empty() {
        return cmd_err("autoresearch mission objective is required");
    }
    let slug = js_trim(slug);
    if slug.is_empty() {
        return cmd_err("autoresearch mission slug is required");
    }
    safe_component(slug, "slug")?;
    let mode = assert_mode(Some(&json!(mode)), "write intake")?;
    let metric = metric_contract(flag_value(args, "--primary-metric"), flag_value(args, "--metric-unit"), flag_value(args, "--metric-direction"), "write intake")?;
    let ctx = Ctx::new(cwd, &session_for_write(env)?);
    let now = now_iso();
    let existing = read_mission(&ctx)?;
    let mut mission = Map::new();
    mission.insert("objective".into(), json!(objective));
    mission.insert("mode".into(), json!(mode));
    mission.insert("deliverables".into(), json!(dedupe(&deliverables)));
    mission.insert("constraints".into(), json!(dedupe(&constraints)));
    mission.insert("slug".into(), json!(slug));
    mission.insert("intake".into(), json!("cold"));
    mission.insert("createdAt".into(), existing.as_ref().and_then(|e| e.get("createdAt").cloned()).unwrap_or_else(|| json!(now)));
    mission.insert("updatedAt".into(), json!(now));
    for (k, v) in metric {
        mission.insert(k.into(), json!(v));
    }
    let event = store_mission(&ctx, existing.as_ref(), &mission, None)?;
    reconcile(&ctx, Some(&mission), "research", true);
    Ok(if has_flag(args, "--json") {
        let mut r = Map::new();
        r.insert("ok".into(), json!(true));
        r.insert("intake".into(), json!("cold"));
        r.insert("mission".into(), Value::Object(mission.clone()));
        r.insert("mission_path".into(), json!(display(&ctx.mission)));
        if let Some(e) = &event {
            r.insert("ledger_event".into(), e["event"].clone());
        }
        receipt_line(Value::Object(r))
    } else {
        format!("autoresearch intake=cold slug={slug}\nmode={mode}\nmission_path={}\n", display(&ctx.mission))
    })
}

/// 원본 `autoresearchRecordCritic`·`autoresearchIssueVerdict` + CLI.
fn receipt_verb(cwd: &Path, env: Option<&str>, args: &[String], verdict: bool) -> Res<String> {
    only_flags(&args[1..], &["--status-json", "--evidence", "--caveat", "--evaluator", "--slug", "--json"])?;
    let status = json_object_flag(args, "--status-json")?;
    let evidence = dedupe(&repeated(args, "--evidence")?);
    let caveats = dedupe(&repeated(args, "--caveat")?);
    let evaluator = required(args, "--evaluator")?;
    let slug = flag_value(args, "--slug").map(js_trim).filter(|s| !s.is_empty());
    let ctx = Ctx::new(cwd, &session_for_write(env)?);
    let mut receipt = Map::new();
    receipt.insert(if verdict { "receiptId" } else { "criticId" }.into(), json!(uuid::Uuid::new_v4().to_string()));
    receipt.insert("status".into(), Value::Object(status));
    receipt.insert("evidence".into(), json!(evidence));
    receipt.insert("caveats".into(), json!(caveats));
    receipt.insert("evaluator".into(), json!(evaluator));
    if verdict {
        let ledger = read_ledger(&ctx)?;
        let critic = ledger.iter().rev().find(|e| e.get("event").and_then(Value::as_str) == Some("critic_recorded") && e.get("criticReceipt").is_some_and(|r| !r.is_null())).and_then(|e| e.get("criticReceipt").cloned());
        receipt.insert("issuedAt".into(), json!(now_iso()));
        if let Some(c) = critic {
            receipt.insert("criticReceipt".into(), c);
        }
    } else {
        receipt.insert("recordedAt".into(), json!(now_iso()));
    }
    let mut payload = vec![("event", json!(if verdict { "verdict_issued" } else { "critic_recorded" }))];
    if let Some(s) = slug {
        payload.push(("slug", json!(s)));
    }
    payload.push((if verdict { "verdictReceipt" } else { "criticReceipt" }, Value::Object(receipt.clone())));
    append_ledger(&ctx, payload)?;
    if verdict && let Some(mission) = read_mission(&ctx)? {
        reconcile(&ctx, Some(&mission), "verdict", true);
    }
    Ok(receipt_line(json!({"ok": true, "receipt": receipt})))
}

fn dispatch(cwd: &Path, env: Option<&str>, args: &[String]) -> Res<String> {
    let verb = args.first().map(String::as_str);
    let json_out = has_flag(args, "--json");
    match verb {
        Some("read") => {
            only_flags(&args[1..], &["--json"])?;
            let ctx = Ctx::new(cwd, &session_for_read(cwd, env)?);
            let mission = read_mission(&ctx)?;
            let ledger = read_ledger(&ctx)?;
            if json_out {
                let mut r = Map::new();
                r.insert("ok".into(), json!(true));
                r.insert("exists".into(), json!(mission.is_some()));
                if let Some(m) = mission {
                    r.insert("mission".into(), Value::Object(m));
                }
                r.insert("ledger".into(), Value::Array(ledger));
                r.insert("paths".into(), ctx.paths_json());
                return Ok(receipt_line(Value::Object(r)));
            }
            Ok(format!("autoresearch exists={}\nmission_path={}\nledger_path={}\n", mission.is_some(), display(&ctx.mission), display(&ctx.ledger)))
        }
        Some("clear") => {
            only_flags(&args[1..], &["--json"])?;
            let ctx = Ctx::new(cwd, &session_for_write(env)?);
            let existing = read_mission(&ctx)?;
            let slug = existing.as_ref().and_then(|m| m.get("slug").cloned()).unwrap_or(json!(""));
            let event = append_ledger(&ctx, vec![("event", json!("mission_cleared")), ("slug", slug.clone())])?;
            let retired = match &existing {
                Some(_) => Some(retire(&ctx, slug.as_str().unwrap_or(""))?),
                None => None,
            };
            reconcile(&ctx, existing.as_ref(), "complete", false);
            let cleared = existing.is_some();
            if json_out {
                let mut r = Map::new();
                r.insert("ok".into(), json!(true));
                r.insert("cleared".into(), json!(cleared));
                r.insert("mission_path".into(), json!(display(&ctx.mission)));
                if let Some(t) = &retired {
                    r.insert("retired_to".into(), json!(display(t)));
                }
                r.insert("ledger_event".into(), event["event"].clone());
                return Ok(receipt_line(Value::Object(r)));
            }
            Ok(format!("autoresearch cleared={cleared}\nmission_path={}\n{}", display(&ctx.mission), retired.map(|t| format!("retired_to={}\n", display(&t))).unwrap_or_default()))
        }
        Some("write") => write_verb(cwd, env, args),
        Some("log-run") => {
            only_flags(&args[1..], &["--run-id", "--status", "--description", "--metric", "--slug", "--json"])?;
            let metric = flag_value(args, "--metric").map(js_number);
            if metric.is_some_and(|m| !m.is_finite()) {
                return cmd_err("--metric must be a finite number");
            }
            let run_id = required(args, "--run-id")?;
            let status = required(args, "--status")?;
            let description = required(args, "--description")?;
            if !RUN_STATUSES.contains(&status.as_str()) {
                return cmd_err("autoresearch run status must be keep, discard, crash, or checks_failed");
            }
            let ctx = Ctx::new(cwd, &session_for_write(env)?);
            let event = log_run(&ctx, &run_id, &status, &description, metric, flag_value(args, "--slug"))?;
            Ok(receipt_line(json!({"ok": true, "ledger_event": event})))
        }
        Some(v @ ("critic" | "verdict")) => receipt_verb(cwd, env, args, v == "verdict"),
        Some("report") => cmd_err("unknown verb \"report\" — the report verb was removed; missions end at verdict and the ledger is the record"),
        Some("handoff") => cmd_err(
            "unknown verb \"handoff\" — for spec intake use `gjc autoresearch intake --spec <path>`; for workflow handoff invoke the next skill directly (/skill:<callee>) or run `gjc state autoresearch handoff --to <callee>`",
        ),
        Some("intake") => {
            only_flags(&args[1..], &["--spec", "--json"])?;
            let spec = required(args, "--spec")?;
            let (ctx, mission, shown, event) = intake(cwd, env, &spec)?;
            reconcile(&ctx, Some(&mission), "research", true);
            Ok(spec_receipt(&ctx, &mission, &shown, event.as_ref(), json_out))
        }
        _ => {
            if let Some(spec) = flag_value(args, "--spec") {
                let spec = js_trim(spec);
                if spec.is_empty() {
                    return cmd_err("--spec requires a non-empty path");
                }
                let (ctx, mission, shown, event) = intake(cwd, env, spec)?;
                reconcile(&ctx, Some(&mission), "research", true);
                return Ok(spec_receipt(&ctx, &mission, &shown, event.as_ref(), json_out));
            }
            let goal = positional_goal(args)?;
            if json_out {
                let mut r = Map::new();
                r.insert("ok".into(), json!(true));
                r.insert("intake".into(), json!("cold"));
                r.insert("clarification_required".into(), json!(true));
                if !goal.is_empty() {
                    r.insert("goal".into(), json!(goal));
                }
                r.insert("next".into(), json!(COLD_NEXT));
                return Ok(receipt_line(Value::Object(r)));
            }
            Ok(format!("autoresearch intake=cold clarification_required=true\n{}next={COLD_NEXT}\n", if goal.is_empty() { String::new() } else { format!("goal={goal}\n") }))
        }
    }
}

/// `gjcn autoresearch …`(원본 `runNativeAutoresearchCommand` + `commands/autoresearch.ts`).
pub fn run(args: &[String], cwd: &Path, env_session: Option<&str>) -> CliOutcome {
    if args.iter().any(|a| a == "--help" || a == "-h") || args.first().map(String::as_str) == Some("help") {
        return CliOutcome::ok(HELP.to_string());
    }
    match dispatch(cwd, env_session, args) {
        Ok(out) => CliOutcome::ok(out),
        Err((code, msg)) => CliOutcome::fail_with(code, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn 수_읽기는_js_number와_같다() {
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number(" 12 "), 12.0);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert_eq!(js_number(".5"), 0.5);
        assert!(js_number("inf").is_nan());
        assert!(js_number("1_0").is_nan());
        assert!(js_number("Infinity").is_infinite());
        assert_eq!(compact(&num(-0.0)), "0");
    }

    #[test]
    fn 명세에서_임무를_읽는다() {
        let spec = "# Tokenizer speed\n\n- Interview ID: Abc Def!\nautoresearch-mode: DATA\nautoresearch-metric-direction: Higher\n\n## Deliverables\n- report\n- report\n## Constraints\n* no net\n";
        let m = parse_spec(spec, Path::new("/x/spec.md")).unwrap();
        assert_eq!(m["objective"], "Tokenizer speed");
        assert_eq!(m["mode"], "data");
        assert_eq!(m["slug"], "abc-def");
        assert_eq!(m["deliverables"], json!(["report"]));
        assert_eq!(m["constraints"], json!(["no net"]));
        assert_eq!(m["metricDirection"], "higher");
        let err = parse_spec("# t\n", Path::new("/x/s.md")).unwrap_err();
        assert_eq!(err.0, 2);
    }

    #[test]
    fn 쓰기_실행_판정_지우기_흐름() {
        let t = tempfile::tempdir().unwrap();
        let env = Some("s1");
        let out = run(&s(&["write", "--goal", "G", "--mode", "web", "--slug", "m1", "--json"]), t.path(), env);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("\"ledger_event\":\"mission_created\""));
        let out = run(&s(&["log-run", "--run-id", "r1", "--status", "keep", "--description", "d", "--metric", "2.0"]), t.path(), env);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("\"metric\":2,"));
        let out = run(&s(&["verdict", "--status-json", "{\"verdict\":\"pass\"}", "--evaluator", "e"]), t.path(), env);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let entry: Value = serde_json::from_str(&fs::read_to_string(t.path().join(".gjc/_session-s1/state/active/autoresearch.json")).unwrap()).unwrap();
        assert_eq!(entry["phase"], "verdict");
        assert_eq!(entry["hud"]["chips"][0]["value"], "pass");
        let out = run(&s(&["clear"]), t.path(), env);
        assert!(out.stdout.contains("retired_to="), "{}", out.stdout);
        assert!(!t.path().join(".gjc/_session-s1/autoresearch/mission.json").exists());
        assert!(!t.path().join(".gjc/_session-s1/state/active/autoresearch.json").exists());
        let out = run(&s(&["log-run", "--run-id", "r", "--status", "keep", "--description", "d"]), t.path(), env);
        assert_eq!((out.code, out.stderr.as_str()), (2, "autoresearch run logging requires an active mission"));
    }

    #[test]
    fn 읽기는_최근_세션을_고른다() {
        let t = tempfile::tempdir().unwrap();
        let out = run(&s(&["read"]), t.path(), None);
        assert_eq!((out.code, out.stderr.as_str()), (1, "no active GJC session found: pass --session-id or set GJC_SESSION_ID"));
        run(&s(&["write", "--goal", "G", "--mode", "web", "--slug", "m1"]), t.path(), Some("a%b"));
        let out = run(&s(&["read"]), t.path(), None);
        assert!(out.stdout.starts_with("autoresearch exists=true\n"), "{}", out.stdout);
    }
}
