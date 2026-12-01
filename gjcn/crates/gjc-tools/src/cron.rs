//! `cron` 도구: 세션 안에서 도는 예약 실행(원본 `tools/cron.ts`). 5필드 cron 식에 맞춰 프롬프트를 턴 사이에 끼워 넣는다.
//!
//! 예약은 도구 하나(= 세션 하나)가 쥐고, 때가 되면 `cron-fire` custom 메시지를 세션의 메시지 줄(`JobHub::push_notice`)에 올린다.
//!
//! # 미구현
//! - 원본은 전달(`sendCustomMessage`)이 끝날 때까지 `firing` 표지를 세우고 그 뒤에 다음 예약을 잡는다. 여기서는 메시지 줄에 올리는 즉시 다음 예약을 잡는다
//!   (줄에 올리는 일은 실패하지 않는다). 소유자(`ownerId`)별 보관소는 두지 않는다: 이 재구현은 최상위 세션 하나뿐이다.
//! - 환경 변수 `CLAUDE_CODE_DISABLE_CRON=1`이면 원본처럼 도구를 만들지 않는다(`runtime.rs`); 만들기도 거절한다.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::jobs::{JobHub, Notice};
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

const DESCRIPTION: &str = include_str!("../prompts/cron.md");

/// 원본 `MAX_CRON_TASKS_PER_OWNER`.
pub const MAX_CRON_TASKS_PER_OWNER: usize = 50;
/// 원본 `CRON_RECURRING_MAX_AGE_MS`.
pub const CRON_RECURRING_MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const CRON_ID_LENGTH: usize = 8;
const MAX_CRON_SCAN_MINUTES: u64 = 366 * 24 * 60;
const MAX_RECURRING_JITTER_MS: u64 = 30 * 60 * 1000;
const MAX_ONE_SHOT_EARLY_JITTER_MS: u64 = 90 * 1000;
const CRON_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// (이름, 최소, 최대): 원본 `CRON_FIELD_BOUNDS`.
const CRON_FIELD_BOUNDS: [(&str, i64, i64); 5] = [("minute", 0, 59), ("hour", 0, 23), ("day-of-month", 1, 31), ("month", 1, 12), ("day-of-week", 0, 7)];

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// JS `Number(raw)`가 정수가 되는 글만 받는다(`Number("")`은 0이라 빈 글도 정수로 본다).
fn js_integer(raw: &str) -> Option<i64> {
    let t = raw.trim();
    if t.is_empty() {
        return Some(0);
    }
    let v: f64 = t.parse().ok()?;
    (v.is_finite() && v.fract() == 0.0).then_some(v as i64)
}

fn validate_field(spec: &str, (name, min, max): (&str, i64, i64)) -> Result<(), ToolError> {
    if spec == "*" {
        return Ok(());
    }
    for part in spec.split(',') {
        let step_split: Vec<&str> = part.split('/').collect();
        if step_split.len() > 2 {
            return Err(ToolError::new(format!("Invalid cron expression: bad step in {name} field '{part}'.")));
        }
        let range_part = step_split[0];
        if range_part.is_empty() {
            return Err(ToolError::new(format!("Invalid cron expression: empty {name} field segment.")));
        }
        if let Some(step_raw) = step_split.get(1) {
            match js_integer(step_raw) {
                Some(step) if step > 0 => {}
                _ => return Err(ToolError::new(format!("Invalid cron expression: step value must be a positive integer in {name} field."))),
            }
        }
        if range_part == "*" {
            continue;
        }
        let range_split: Vec<&str> = range_part.split('-').collect();
        if range_split.len() > 2 {
            return Err(ToolError::new(format!("Invalid cron expression: bad range in {name} field '{range_part}'.")));
        }
        let mut values = Vec::new();
        for raw in &range_split {
            match js_integer(raw) {
                Some(v) if v >= min && v <= max => values.push(v),
                _ => return Err(ToolError::new(format!("Invalid cron expression: value '{raw}' out of range for {name} ({min}-{max})."))),
            }
        }
        if values.len() == 2 && values[0] > values[1] {
            return Err(ToolError::new(format!("Invalid cron expression: range must be ascending in {name} field '{range_part}'.")));
        }
    }
    Ok(())
}

/// 원본 `validateCronExpression`.
pub fn validate_cron_expression(expression: &str) -> Result<(), ToolError> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err(ToolError::new("Invalid cron expression: expression must not be empty."));
    }
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(ToolError::new("Invalid cron expression: expected 5 space-separated fields (minute hour day month weekday)."));
    }
    for (field, bounds) in fields.iter().zip(CRON_FIELD_BOUNDS) {
        validate_field(field, bounds)?;
    }
    Ok(())
}

struct Parsed {
    minute: Vec<bool>,
    hour: Vec<bool>,
    day_of_month: Vec<bool>,
    month: Vec<bool>,
    day_of_week: Vec<bool>,
    dom_restricted: bool,
    dow_restricted: bool,
}

fn expand_field(spec: &str, min: i64, max: i64, normalize_seven: bool) -> Vec<bool> {
    let mut set = vec![false; 64];
    for part in spec.split(',') {
        let mut it = part.split('/');
        let range_part = it.next().unwrap_or_default();
        let step = it.next().map_or(1, |s| js_integer(s).unwrap_or(1)).max(1);
        let (lo, hi) = if range_part == "*" {
            (min, max)
        } else {
            let mut r = range_part.split('-');
            let lo = js_integer(r.next().unwrap_or_default()).unwrap_or(0);
            (lo, r.next().map_or(lo, |h| js_integer(h).unwrap_or(lo)))
        };
        let mut v = lo;
        while v <= hi {
            let at = if normalize_seven && v == 7 { 0 } else { v };
            if let Some(slot) = usize::try_from(at).ok().and_then(|i| set.get_mut(i)) {
                *slot = true;
            }
            v += step;
        }
    }
    set
}

fn parse(expression: &str) -> Result<Parsed, ToolError> {
    validate_cron_expression(expression)?;
    let f: Vec<&str> = expression.split_whitespace().collect();
    Ok(Parsed {
        minute: expand_field(f[0], 0, 59, false),
        hour: expand_field(f[1], 0, 23, false),
        day_of_month: expand_field(f[2], 1, 31, false),
        month: expand_field(f[3], 1, 12, false),
        day_of_week: expand_field(f[4], 0, 7, true),
        // 별표로 시작하는 칸(`*/2` 포함)은 제한이 없는 칸이다(vixie cron).
        dom_restricted: !f[2].starts_with('*'),
        dow_restricted: !f[4].starts_with('*'),
    })
}

/// 지역 시각의 (분, 시, 일, 월 1~12, 요일 0~6).
fn local_fields(ms: u64) -> (usize, usize, usize, usize, usize) {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: `tm`은 0으로 채운 값이고 `localtime_r`는 두 포인터가 유효하면 안전하다.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    (tm.tm_min as usize, tm.tm_hour as usize, tm.tm_mday as usize, (tm.tm_mon + 1) as usize, tm.tm_wday as usize)
}

fn matches_date(p: &Parsed, ms: u64) -> bool {
    let (minute, hour, day, month, wday) = local_fields(ms);
    if !p.minute[minute] || !p.hour[hour] || !p.month[month] {
        return false;
    }
    let (dom, dow) = (p.day_of_month[day], p.day_of_week[wday]);
    if p.dom_restricted && p.dow_restricted { dom || dow } else { dom && dow }
}

/// 원본 `findNextCronMatchMs`: `after_ms` 다음 분부터 366일 안에서 처음 맞는 때(ms).
pub fn find_next_cron_match_ms(expression: &str, after_ms: u64, deadline_ms: Option<u64>) -> Result<Option<u64>, ToolError> {
    let parsed = parse(expression)?;
    let mut cursor = after_ms / 60_000 * 60_000 + 60_000;
    for _ in 0..MAX_CRON_SCAN_MINUTES {
        if deadline_ms.is_some_and(|d| cursor > d) {
            return Ok(None);
        }
        if matches_date(&parsed, cursor) {
            return Ok(Some(cursor));
        }
        cursor += 60_000;
    }
    Ok(None)
}

/// 원본 `hashStringToUint32`(FNV-1a, UTF-16 코드 단위).
fn hash_string(value: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

fn deterministic_jitter_ms(seed: &str, max_ms: u64) -> u64 {
    if max_ms == 0 {
        return 0;
    }
    u64::from(hash_string(seed)) % (max_ms + 1)
}

/// 원본 `calculateCronFireTimeMs`.
pub fn calculate_cron_fire_time_ms(id: &str, expression: &str, base_match_ms: u64, recurring: bool, now: u64, expires_at: Option<u64>) -> Result<u64, ToolError> {
    if recurring {
        let following = find_next_cron_match_ms(expression, base_match_ms, expires_at)?;
        let interval = following.map_or(MAX_RECURRING_JITTER_MS * 2, |f| 60_000.max(f - base_match_ms));
        let max_jitter = MAX_RECURRING_JITTER_MS.min(interval / 2);
        return Ok(base_match_ms + deterministic_jitter_ms(&format!("{id}:{base_match_ms}:late"), max_jitter));
    }
    let (minute, ..) = local_fields(base_match_ms);
    if minute == 0 || minute == 30 {
        let jitter = deterministic_jitter_ms(&format!("{id}:{base_match_ms}:early"), MAX_ONE_SHOT_EARLY_JITTER_MS);
        return Ok(now.max(base_match_ms.saturating_sub(jitter)));
    }
    Ok(base_match_ms)
}

/// 원본 `humanizeCronExpression`.
fn humanize(expression: &str) -> String {
    let f: Vec<&str> = expression.split_whitespace().collect();
    let (minute, hour, dom, month, dow) = (f[0], f[1], f[2], f[3], f[4]);
    if [minute, hour, dom, month, dow].iter().all(|x| *x == "*") {
        return "every minute".into();
    }
    if let Some(step) = minute.strip_prefix("*/").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        && hour == "*"
        && dom == "*"
        && month == "*"
        && dow == "*"
    {
        let n: f64 = step.parse().unwrap_or(0.0);
        return format!("every {} minute{}", crate::fmt_num(n), if n == 1.0 { "" } else { "s" });
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(minute) && digits(hour) && dom == "*" && month == "*" {
        let (hh, mm) = (format!("{hour:0>2}"), format!("{minute:0>2}"));
        if dow == "*" {
            return format!("at {hh}:{mm} every day");
        }
        return format!("at {hh}:{mm} on day-of-week {dow}");
    }
    expression.to_string()
}

fn random_id(taken: &[String]) -> String {
    for _ in 0..16 {
        let mut bytes = [0u8; CRON_ID_LENGTH];
        if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)).is_err() {
            let t = now_ms().to_le_bytes();
            bytes.iter_mut().enumerate().for_each(|(i, b)| *b = t[i % 8].wrapping_add(i as u8 * 37));
        }
        let id: String = bytes.iter().map(|b| CRON_ID_ALPHABET[usize::from(*b) % CRON_ID_ALPHABET.len()] as char).collect();
        if !taken.contains(&id) {
            return id;
        }
    }
    format!("{:012x}-{}", now_ms() * 7919, now_ms())
}

#[derive(Clone)]
struct Snapshot {
    id: String,
    cron_expression: String,
    prompt: String,
    recurring: bool,
    expires_at: Option<u64>,
    next_fire_at: Option<u64>,
    human: String,
    /// 만든 시각(epoch 밀리초). 목록을 새 것부터 보여 주는 `/monitors` 오버레이가 쓴다(원본 `createdAt`).
    created_at: u64,
}

/// `/monitors` 오버레이에 보여 주는 cron 항목(원본 `CronJobView`).
#[derive(Clone, Debug)]
pub struct CronSnapshot {
    pub id: String,
    pub cron_expression: String,
    pub prompt: String,
    pub recurring: bool,
    pub next_fire_at: Option<u64>,
    pub human: String,
    pub created_at: u64,
}

/// 세션 범위 확장 키: `/monitors` 오버레이가 크론 장부를 찾는 자리(원본의 `JobsOverlayController.deleteCronJob` 통로).
pub const EXTENSION_KEY: &str = "cron-store";

/// 크론 장부 손잡이. 도구와 오버레이가 나눠 든다(읽기·지우기만 열어 둔다).
#[derive(Clone, Default)]
pub struct CronStore {
    store: Shared,
}

impl CronStore {
    /// 원본 `listCronSnapshots`: 올린 차례 그대로.
    pub fn snapshots(&self) -> Vec<CronSnapshot> {
        lock(&self.store)
            .jobs
            .iter()
            .map(|r| CronSnapshot {
                id: r.snapshot.id.clone(),
                cron_expression: r.snapshot.cron_expression.clone(),
                prompt: r.snapshot.prompt.clone(),
                recurring: r.snapshot.recurring,
                next_fire_at: r.snapshot.next_fire_at,
                human: r.snapshot.human.clone(),
                created_at: r.snapshot.created_at,
            })
            .collect()
    }

    /// 원본 `deleteCronJobById`(op `delete`와 같은 몸통). 찾으면 지우고 참.
    pub fn delete(&self, id: &str) -> bool {
        delete_record(&self.store, id)
    }
}

struct Record {
    snapshot: Snapshot,
    timer: Option<tokio::task::JoinHandle<()>>,
    expiry: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct Store {
    jobs: Vec<Record>,
}

type Shared = Arc<Mutex<Store>>;

fn lock(m: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn delete_record(store: &Shared, id: &str) -> bool {
    let mut st = lock(store);
    let Some(at) = st.jobs.iter().position(|r| r.snapshot.id == id) else { return false };
    let record = st.jobs.remove(at);
    record.timer.iter().chain(record.expiry.iter()).for_each(|h| h.abort());
    true
}

/// 원본 `formatCronFireContent`.
fn fire_content(s: &Snapshot) -> String {
    [
        "<system-reminder>".to_string(),
        format!("Scheduled task {} fired ({}). The text below is this turn's task instruction: execute it now, using tools as needed. Do not merely restate, summarize, or acknowledge it.", s.id, s.human),
        "</system-reminder>".to_string(),
        String::new(),
        s.prompt.clone(),
    ]
    .join("\n")
}

/// 원본 `scheduleRecord`.
fn schedule_record(store: &Shared, hub: &Arc<JobHub>, id: &str) {
    let now = now_ms();
    let (expression, recurring, expires_at) = {
        let mut st = lock(store);
        let Some(record) = st.jobs.iter_mut().find(|r| r.snapshot.id == id) else { return };
        if let Some(t) = record.timer.take() {
            t.abort();
        }
        (record.snapshot.cron_expression.clone(), record.snapshot.recurring, record.snapshot.expires_at)
    };
    if expires_at.is_some_and(|e| now >= e) {
        delete_record(store, id);
        return;
    }
    let fire_at = match find_next_cron_match_ms(&expression, now, expires_at).and_then(|base| base.map(|b| calculate_cron_fire_time_ms(id, &expression, b, recurring, now, expires_at)).transpose()) {
        Ok(Some(at)) => at,
        _ => {
            delete_record(store, id);
            return;
        }
    };
    let (store2, hub2, id2) = (store.clone(), hub.clone(), id.to_string());
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(fire_at.saturating_sub(now))).await;
        fire_record(&store2, &hub2, &id2);
    });
    let mut st = lock(store);
    match st.jobs.iter_mut().find(|r| r.snapshot.id == id) {
        Some(record) => {
            record.snapshot.next_fire_at = Some(fire_at);
            record.timer = Some(timer);
        }
        None => timer.abort(),
    }
}

/// 원본 `fireRecord`.
fn fire_record(store: &Shared, hub: &Arc<JobHub>, id: &str) {
    let snapshot = {
        let st = lock(store);
        let Some(record) = st.jobs.iter().find(|r| r.snapshot.id == id) else { return };
        record.snapshot.clone()
    };
    if snapshot.expires_at.is_some_and(|e| now_ms() >= e) {
        delete_record(store, id);
        return;
    }
    let details = json!({"id": snapshot.id, "cron_expression": snapshot.cron_expression, "recurring": snapshot.recurring});
    hub.push_notice(Notice { custom_type: "cron-fire".into(), content: fire_content(&snapshot), display: false, details, opens_prompt: false });
    if !snapshot.recurring {
        delete_record(store, id);
        return;
    }
    schedule_record(store, hub, id);
}

/// `cron` 도구. 예약은 도구 하나가 쥔다.
#[derive(Default)]
pub struct CronTool {
    store: Shared,
}

impl CronTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// 크론 장부 손잡이(`SessionScope` 확장으로 `/monitors` 오버레이에 노출한다).
    pub fn registry(&self) -> CronStore {
        CronStore { store: self.store.clone() }
    }
}

fn cron_disabled() -> bool {
    std::env::var("CLAUDE_CODE_DISABLE_CRON").is_ok_and(|v| v == "1")
}

fn text_of(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn create(store: &Shared, args: &Value, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
    let Some(scope) = ctx.scope.as_ref() else {
        return Err(ToolError::new("Async execution is disabled; cron is unavailable in this session."));
    };
    if cron_disabled() {
        return Err(ToolError::new("Cron is disabled by CLAUDE_CODE_DISABLE_CRON=1."));
    }
    let (Some(expression), Some(prompt)) = (text_of(args, "cron_expression"), text_of(args, "prompt")) else {
        return Err(ToolError::new("cron op=create requires both 'cron_expression' and 'prompt'."));
    };
    validate_cron_expression(&expression)?;
    let taken: Vec<String> = {
        let st = lock(store);
        if st.jobs.len() >= MAX_CRON_TASKS_PER_OWNER {
            return Err(ToolError::new(format!("Cron task limit reached ({MAX_CRON_TASKS_PER_OWNER}). Cancel an existing task with cron op=delete first.")));
        }
        st.jobs.iter().map(|r| r.snapshot.id.clone()).collect()
    };
    let id = random_id(&taken);
    let now = now_ms();
    let recurring = args.get("recurring").and_then(Value::as_bool).unwrap_or(true);
    let expression = expression.trim().to_string();
    let snapshot = Snapshot {
        id: id.clone(),
        cron_expression: expression.clone(),
        prompt,
        recurring,
        expires_at: recurring.then_some(now + CRON_RECURRING_MAX_AGE_MS),
        next_fire_at: None,
        human: humanize(&expression),
        created_at: now,
    };
    let human = snapshot.human.clone();
    let expires_at = snapshot.expires_at;
    lock(store).jobs.push(Record { snapshot, timer: None, expiry: None });
    if let Some(expires_at) = expires_at {
        let store2 = store.clone();
        let id2 = id.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(expires_at.saturating_sub(now_ms()))).await;
            delete_record(&store2, &id2);
        });
        if let Some(record) = lock(store).jobs.iter_mut().find(|r| r.snapshot.id == id) {
            record.expiry = Some(handle);
        }
    }
    schedule_record(store, scope.jobs(), &id);
    let next_fire_at = lock(store).jobs.iter().find(|r| r.snapshot.id == id).and_then(|r| r.snapshot.next_fire_at);
    let mut details = Map::new();
    details.insert("op".into(), json!("create"));
    details.insert("id".into(), json!(id));
    details.insert("cron_expression".into(), json!(expression));
    details.insert("recurring".into(), json!(recurring));
    if let Some(next) = next_fire_at {
        details.insert("nextFireAt".into(), json!(next));
    }
    Ok(ToolResult::text(format!("Scheduled {id} ({human})")).with_details(Value::Object(details)))
}

fn list(store: &Shared) -> ToolResult {
    let jobs: Vec<Snapshot> = lock(store).jobs.iter().map(|r| r.snapshot.clone()).collect();
    if jobs.is_empty() {
        return ToolResult::text("No scheduled jobs").with_details(json!({"op": "list", "jobs": []}));
    }
    let lines: Vec<String> = jobs
        .iter()
        .map(|j| {
            let units: Vec<u16> = j.prompt.encode_utf16().collect();
            let preview = if units.len() > 80 { format!("{}...", String::from_utf16_lossy(&units[..77])) } else { j.prompt.clone() };
            format!("{} ({}): {preview}", j.id, j.human)
        })
        .collect();
    let details: Vec<Value> = jobs.iter().map(|j| json!({"id": j.id, "cron": j.cron_expression, "recurring": j.recurring, "prompt": j.prompt, "humanSchedule": j.human})).collect();
    ToolResult::text(lines.join("\n")).with_details(json!({"op": "list", "jobs": details}))
}

fn delete(store: &Shared, args: &Value) -> Result<ToolResult, ToolError> {
    let Some(id) = text_of(args, "id") else {
        return Err(ToolError::new("cron op=delete requires 'id'."));
    };
    let deleted = delete_record(store, &id);
    let text = if deleted { format!("Cancelled {id}") } else { format!("No scheduled task '{id}' found; nothing to cancel.") };
    Ok(ToolResult::text(text).with_details(json!({"op": "delete", "id": id, "deleted": deleted})))
}

impl AgentTool for CronTool {
    fn name(&self) -> &str {
        "cron"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": {"type": "string"},
                "op": {"type": "string", "enum": ["create", "list", "delete"], "description": "operation: 'create' schedules a prompt on a cron expression, 'list' enumerates scheduled tasks, 'delete' cancels a task by id"},
                "cron_expression": {"description": "(op=create, required) Standard 5-field cron expression in the user's local timezone: 'minute hour day-of-month month day-of-week'. Examples: '*/5 * * * *' (every 5 min), '0 9 * * *' (9am daily), '0 9 * * 1-5' (weekdays at 9am). Day-of-week uses 0/7 for Sunday through 6 for Saturday. A day field counts as restricted only when it does not start with '*' (a stepped form like '*/2' starts with '*' and stays unrestricted). When both day-of-month and day-of-week are restricted, a date matches if either field matches (vixie-cron semantics).", "type": "string"},
                "prompt": {"description": "(op=create, required) Prompt to inject between turns when the cron fires. Every firing starts a normal agent turn whose response may be visible; use a persistent monitor, not cron, for ongoing polling that should emit only on state changes.", "type": "string"},
                "recurring": {"description": "(op=create) true to fire on every match of the cron expression (recurring, auto-expires after 7 days); false to fire once at the next match and then self-delete.", "type": "boolean"},
                "id": {"description": "(op=delete, required) The 8-character job ID returned by op=create.", "type": "string"}
            },
            "required": ["op"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            match args.get("op").and_then(Value::as_str) {
                Some("create") => create(&self.store, &args, &ctx),
                Some("list") => Ok(list(&self.store)),
                Some("delete") => delete(&self.store, &args),
                _ => Err(ToolError::new("Invalid cron op")),
            }
        })
    }
}
