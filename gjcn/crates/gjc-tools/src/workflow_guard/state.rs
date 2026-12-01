//! 워크플로 변경 가드가 읽는 `.gjc` 세션 상태(원본 `gjc-runtime/session-layout.ts`·`session-resolution.ts`·
//! `state-schema.ts`·`state-writer.ts`의 읽기 부분과 `skill-state/active-state.ts`·`workflow-state-contract.ts`).
//!
//! 경로·형식은 gjc-cli `workflow_state.rs`가 쓰는 것과 같다: `<cwd>/.gjc/_session-<id>/state/` 아래
//! `<skill>-state.json`, `skill-active-state.json`, `active/<skill>.json`, `<세션 루트>/.session-activity.json`.
//!
//! 원본과 다른 점: 비동기 파일 I/O는 동기 `std::fs`다. `readVisibleSkillActiveState`의 security 단계 서명/TTL
//! 캐시(30초)는 같은 규칙으로 둔다. `logger.warn`은 `eprintln!`으로 쓴다.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// 원본 `GJC_SESSION_PREFIX`(`session-layout.ts`).
pub(crate) const GJC_SESSION_PREFIX: &str = "_session-";
/// 원본 `GJC_SESSION_ACTIVITY_FILE`.
const SESSION_ACTIVITY_FILE: &str = ".session-activity.json";
/// 원본 `LATEST_SESSION_TIE_WINDOW_MS`.
const LATEST_SESSION_TIE_WINDOW_MS: i64 = 1000;
/// 원본 `ACTIVITY_FUTURE_SKEW_MS`(2분).
const ACTIVITY_FUTURE_SKEW_MS: i64 = 2 * 60 * 1000;
/// 원본 `SECURITY_VISIBLE_STATE_TTL_MS`(30초).
const SECURITY_VISIBLE_STATE_TTL_MS: u64 = 30_000;

/// 이 가드가 막는 워크플로 스킬(원본 `MutationGatedSkill`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatedSkill {
    DeepInterview,
    Ralplan,
    Ultragoal,
    Autoresearch,
}

impl GatedSkill {
    /// 원본 `isPlanningSkill`.
    pub(crate) fn of(name: &str) -> Option<Self> {
        match name {
            "deep-interview" => Some(Self::DeepInterview),
            "ralplan" => Some(Self::Ralplan),
            "ultragoal" => Some(Self::Ultragoal),
            "autoresearch" => Some(Self::Autoresearch),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::DeepInterview => "deep-interview",
            Self::Ralplan => "ralplan",
            Self::Ultragoal => "ultragoal",
            Self::Autoresearch => "autoresearch",
        }
    }
}

/// 원본 `getSkillManifest(skill).stopReleasingPhases` — 네 스킬 모두 기본 목록이다.
const STOP_RELEASING: [&str; 6] = ["complete", "completed", "failed", "cancelled", "canceled", "inactive"];
/// 원본 `getSkillManifest("ralplan").canonicalOverrides`. 다른 스킬은 빈 목록이다.
const RALPLAN_CANONICAL_OVERRIDES: [&str; 8] = ["final", "handoff", "complete", "completed", "failed", "cancelled", "canceled", "inactive"];

/// 원본 `PLANNING_PIPELINE_SKILLS`·`PLANNING_PIPELINE_RANK`(`active-state.ts`).
fn planning_pipeline_rank(skill: &str) -> Option<i64> {
    match skill {
        "deep-interview" => Some(0),
        "ralplan" => Some(1),
        "ultragoal" => Some(2),
        _ => None,
    }
}

// ───────────────────────────── 경로·인코딩 ─────────────────────────────

/// 원본 `encodeSessionSegment` + `.`→`%2E`(`session-layout.ts`, gjc-cli `encode_session`과 같다).
pub(crate) fn encode_session(id: &str) -> String {
    let mut out = String::new();
    for b in id.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            b'.' => out.push_str("%2E"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 원본 `decodeSessionSegment`: `%2E`를 `.`로 되돌린 뒤 `decodeURIComponent`. 깨진 인코딩은 `None`.
fn decode_session_segment(segment: &str) -> Option<String> {
    let replaced = segment.replace("%2E", ".");
    percent_decode(&replaced)
}

/// `decodeURIComponent`에 대응하는 최소 디코더: `%XX` 바이트가 UTF-8로 해독되지 않으면 `None`.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let h = (bytes[i + 1] as char).to_digit(16)?;
            let l = (bytes[i + 2] as char).to_digit(16)?;
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 원본 `sessionIdFromDirName`.
fn session_id_from_dir_name(name: &str) -> Option<String> {
    let suffix = name.strip_prefix(GJC_SESSION_PREFIX)?;
    if suffix.is_empty() {
        return None;
    }
    let decoded = decode_session_segment(suffix)?;
    (!decoded.trim().is_empty()).then_some(decoded)
}

/// 원본 `sessionDirName`.
pub(crate) fn session_dir_name(gjc_session_id: &str) -> String {
    format!("{GJC_SESSION_PREFIX}{}", encode_session(gjc_session_id))
}

/// 원본 `sessionStateDir`: `<cwd>/.gjc/_session-<id>/state`.
fn session_state_dir(cwd: &Path, gjc_session_id: &str) -> PathBuf {
    cwd.join(".gjc").join(session_dir_name(gjc_session_id)).join("state")
}

/// 원본 `activeSnapshotPath`: `state/skill-active-state.json`.
fn active_snapshot_path(cwd: &Path, gjc_session_id: &str) -> PathBuf {
    session_state_dir(cwd, gjc_session_id).join("skill-active-state.json")
}

/// 원본 `activeStateDir`: `state/active`.
fn active_state_dir(cwd: &Path, gjc_session_id: &str) -> PathBuf {
    session_state_dir(cwd, gjc_session_id).join("active")
}

/// 원본 `modeStatePath`: `state/<skill>-state.json`.
pub(crate) fn mode_state_path(cwd: &Path, gjc_session_id: &str, skill: &str) -> PathBuf {
    session_state_dir(cwd, gjc_session_id).join(format!("{}-state.json", skill.trim()))
}

// ───────────────────────────── 세션 해석 ─────────────────────────────

/// 원본 `isUnsafeResolvedSessionId`/`assertSafeResolvedSessionId`: `.`·`..`·구분자를 품은 id는 거부.
fn is_unsafe_session_id(session_id: &str) -> bool {
    session_id == "." || session_id == ".." || session_id.contains('/') || session_id.contains('\\')
}

/// 원본 `resolveBoundarySessionId`(가드 쪽, `workflow-mutation-guard.ts` 256행): 명시 id가 이기고,
/// 없으면 `GJC_SESSION_ID` → 최근 활동 세션 자동 탐지. 어떤 오류도 `None`이다.
pub(crate) fn resolve_boundary_session_id(cwd: &Path, session_id: Option<&str>) -> Option<String> {
    if let Some(normalized) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(normalized.to_string());
    }
    resolve_gjc_session_for_read(cwd).ok()
}

/// 원본 `resolveGjcSessionForRead({envSessionId: GJC_SESSION_ID})`의 id 부분.
fn resolve_gjc_session_for_read(cwd: &Path) -> Result<String, SessionErr> {
    if let Ok(env) = std::env::var("GJC_SESSION_ID")
        && let Some(trimmed) = Some(env.trim().to_string()).filter(|s| !s.is_empty())
    {
        if is_unsafe_session_id(&trimmed) {
            return Err(SessionErr::Unsafe);
        }
        return Ok(trimmed);
    }
    detect_latest_session(cwd)
}

/// 원본 `SessionResolutionError.code` 수준의 구분.
enum SessionErr {
    Unsafe,
    NoSession,
    Ambiguous,
}

/// 원본 `detectLatestSession`: `.gjc/_session-*` 가운데 활동 표지가 가장 최근인 세션.
fn detect_latest_session(cwd: &Path) -> Result<String, SessionErr> {
    let root = cwd.join(".gjc");
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(_) => return Err(SessionErr::NoSession),
    };
    let mut candidates: Vec<(String, i64)> = Vec::new();
    let mut saw_unsafe = false;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if !kind.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(gjc_session_id) = session_id_from_dir_name(&name) else { continue };
        if is_unsafe_session_id(&gjc_session_id) {
            saw_unsafe = true;
            continue;
        }
        let Some(activity_ms) = read_activity_ms(&entry.path().join(SESSION_ACTIVITY_FILE)) else { continue };
        candidates.push((gjc_session_id, activity_ms));
    }
    if candidates.is_empty() {
        return Err(if saw_unsafe { SessionErr::Unsafe } else { SessionErr::NoSession });
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.1));
    let first = &candidates[0];
    if candidates.get(1).is_some_and(|second| first.1 - second.1 <= LATEST_SESSION_TIE_WINDOW_MS) {
        return Err(SessionErr::Ambiguous);
    }
    Ok(first.0.clone())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// 원본 `readActivityMs`: 표지 `updated_at`(미래 ±2분 거부)가 유효하면 그 값, 아니면 mtime.
fn read_activity_ms(marker: &Path) -> Option<i64> {
    let raw = std::fs::read_to_string(marker).ok()?;
    let mut parsed_ms: Option<i64> = None;
    if let Ok(v) = serde_json::from_str::<Value>(&raw)
        && let Some(stamp) = v.get("updated_at").and_then(Value::as_str)
        && let Some(ms) = iso_ms(stamp)
    {
        if ms > now_ms() + ACTIVITY_FUTURE_SKEW_MS {
            return None;
        }
        parsed_ms = Some(ms);
    }
    if let Some(ms) = parsed_ms {
        return Some(ms);
    }
    let meta = std::fs::metadata(marker).ok()?;
    meta.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_millis() as i64)
}

// ───────────────────────────── 시간 해석 ─────────────────────────────

/// `Date.parse`의 ISO 8601 부분 집합: `YYYY-MM-DD[THH:MM[:SS[.fff]]](Z|±HH:MM)`. 해석이 안 되면 `None`(NaN).
pub(crate) fn iso_ms(ts: &str) -> Option<i64> {
    let t = ts.trim();
    let (date, rest) = t.split_once(['T', ' '])?;
    let mut it = date.split('-');
    let (y, mo, d) = (it.next()?.parse::<i64>().ok()?, it.next()?.parse::<i64>().ok()?, it.next()?.parse::<i64>().ok()?);
    let mut h = 0i64;
    let mut mi = 0i64;
    let mut s = 0i64;
    let mut frac = 0i64;
    let mut offset = 0i64;
    let time = rest.trim();
    if !time.is_empty() {
        let (clock, zone) = match time.find(['Z', 'z', '+', '-']) {
            Some(i) => time.split_at(i),
            None => (time, ""),
        };
        let mut ct = clock.split(':');
        h = ct.next()?.parse().ok()?;
        if let Some(m) = ct.next() {
            mi = m.parse().ok()?;
        }
        if let Some(sec) = ct.next() {
            let (ss, f) = sec.split_once('.').unwrap_or((sec, ""));
            s = ss.parse().ok()?;
            if !f.is_empty() {
                let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).collect();
                frac = digits.parse::<i64>().unwrap_or(0) * 10i64.pow(3u32.saturating_sub(digits.len() as u32));
            }
        }
        if !zone.is_empty() && !zone.eq_ignore_ascii_case("z") {
            let sign = if zone.starts_with('-') { -1i64 } else { 1i64 };
            let z = zone.trim_start_matches(['+', '-']);
            let (zh, zm) = z.split_once(':').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or_else(|| (z.to_string(), "0".into()));
            offset = sign * (zh.parse::<i64>().ok()? * 60 + zm.parse::<i64>().ok()?);
        }
    }
    Some(days_from_civil(y, mo as u32, d as u32) * 86_400_000 + (h * 60 + mi) * 60_000 + s * 1000 + frac - offset * 60_000)
}

/// days-from-civil(Howard Hinnant). `chrono`가 없어 직접 둔다.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp as i64 + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ───────────────────────────── 항목 정규화 ─────────────────────────────

fn jstr<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// 원본 `safeString(...)?.trim() || undefined`: 비어 있으면 `None`.
fn trimmed(v: &Value, key: &str) -> Option<String> {
    jstr(v, key).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `entryKey`: `skill::session_id`.
fn entry_key(entry: &Value) -> String {
    format!("{}::{}", jstr(entry, "skill").unwrap_or(""), jstr(entry, "session_id").map(str::trim).unwrap_or(""))
}

/// 원본 `normalizeEntry`: 스킬 이름이 비어 있지 않은 객체를 정규화한 항목으로 만든다.
/// `active`는 `!== false`로 강제하고, 나열된 문자열 필드는 앞뒤 공백을 걷어 빈 값을 지운다.
/// hud·receipt·active_subskills의 세부 정규화는 가드가 읽지 않으므로 객체면 그대로 둔다.
fn normalize_entry(raw: &Value) -> Option<Value> {
    let record = raw.as_object()?;
    let skill = jstr(raw, "skill")?.trim().to_string();
    if skill.is_empty() {
        return None;
    }
    let mut out = record.clone();
    out.insert("skill".into(), json!(skill));
    for key in ["phase", "activated_at", "updated_at", "session_id", "thread_id", "turn_id", "handoff_from", "handoff_to", "handoff_at"] {
        match trimmed(raw, key) {
            Some(v) => {
                out.insert(key.into(), json!(v));
            }
            None => {
                out.remove(key);
            }
        }
    }
    out.insert("active".into(), json!(raw.get("active") != Some(&json!(false))));
    out.remove("stale");
    Some(Value::Object(out))
}

/// 원본 `rawActiveEntries`: 정규화된 진행 항목 + 레거시 최상위 항목 보완.
fn raw_active_entries(state: Option<&Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Some(state) = state {
        if let Some(skills) = state.get("active_skills").and_then(Value::as_array) {
            for candidate in skills {
                if let Some(normalized) = normalize_entry(candidate) {
                    out.push(normalized);
                }
            }
        }
        if out.is_empty() && state.get("active") == Some(&json!(true)) {
            let skill = jstr(state, "skill").map(str::trim).unwrap_or("").to_string();
            if !skill.is_empty() {
                let mut entry = Map::new();
                entry.insert("skill".into(), json!(skill));
                for key in ["phase", "activated_at", "updated_at", "session_id", "thread_id", "turn_id"] {
                    if let Some(v) = trimmed(state, key) {
                        entry.insert(key.into(), json!(v));
                    }
                }
                entry.insert("active".into(), json!(true));
                out.push(Value::Object(entry));
            }
        }
    }
    out
}

/// 원본 `listActiveSkills`: active_skills를 키로 묶고 `active:false`를 거른 뒤 레거시 보완을 단다.
pub(crate) fn list_active_skills(state: &Value) -> Vec<Value> {
    let mut deduped: Vec<(String, Value)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    if let Some(skills) = state.get("active_skills").and_then(Value::as_array) {
        for candidate in skills {
            let Some(normalized) = normalize_entry(candidate) else { continue };
            if normalized.get("active") == Some(&json!(false)) {
                continue;
            }
            let key = entry_key(&normalized);
            match index.get(&key) {
                Some(&i) => deduped[i].1 = normalized,
                None => {
                    index.insert(key.clone(), deduped.len());
                    deduped.push((key, normalized));
                }
            }
        }
    }
    let top_level = jstr(state, "skill").map(str::trim).unwrap_or("");
    if deduped.is_empty() && state.get("active") == Some(&json!(true)) && !top_level.is_empty() {
        let mut entry = Map::new();
        entry.insert("skill".into(), json!(top_level));
        for key in ["phase", "activated_at", "updated_at", "session_id", "thread_id", "turn_id"] {
            if let Some(v) = trimmed(state, key) {
                entry.insert(key.into(), json!(v));
            }
        }
        entry.insert("active".into(), json!(true));
        deduped.push((entry_key(&Value::Object(entry.clone())), Value::Object(entry)));
    }
    deduped.into_iter().map(|(_, e)| e).collect()
}

/// 원본 `entryRecency`: `handoff_at || updated_at || activated_at`의 `Date.parse`. `None`은 NaN.
fn entry_recency(entry: &Value) -> Option<i64> {
    for key in ["handoff_at", "updated_at", "activated_at"] {
        if let Some(stamp) = jstr(entry, key).filter(|s| !s.is_empty()) {
            return iso_ms(stamp);
        }
    }
    None
}

/// 원본 `sessionScopeRank`.
fn session_scope_rank(entry: &Value, session_id: Option<&str>) -> i64 {
    let Some(scope) = session_id.map(str::trim).filter(|s| !s.is_empty()) else { return 0 };
    let entry_session = jstr(entry, "session_id").map(str::trim).unwrap_or("");
    if entry_session == scope {
        2
    } else if entry_session.is_empty() {
        1
    } else {
        0
    }
}

/// 원본 `moreVisibleEntry`.
fn more_visible_entry<'a>(incumbent: &'a Value, challenger: &'a Value, session_id: Option<&str>) -> &'a Value {
    let scope_delta = session_scope_rank(incumbent, session_id) - session_scope_rank(challenger, session_id);
    if scope_delta != 0 {
        return if scope_delta > 0 { incumbent } else { challenger };
    }
    let (ri, rc) = (entry_recency(incumbent), entry_recency(challenger));
    if ri.is_some() && rc.is_some() && ri != rc {
        return if ri > rc { incumbent } else { challenger };
    }
    if ri.is_some() != rc.is_some() {
        return if ri.is_some() { incumbent } else { challenger };
    }
    let incumbent_active = incumbent.get("active") != Some(&json!(false));
    let challenger_active = challenger.get("active") != Some(&json!(false));
    if incumbent_active != challenger_active {
        return if incumbent_active { incumbent } else { challenger };
    }
    incumbent
}

/// 원본 `dedupeVisibleBySkill`: 스킬별로 `moreVisibleEntry`가 고른 하나만 남긴다(삽입 순).
fn dedupe_visible_by_skill<'a>(entries: &'a [Value], session_id: Option<&str>) -> Vec<&'a Value> {
    let mut winners: Vec<(&'a str, &'a Value)> = Vec::new();
    for entry in entries {
        let skill = jstr(entry, "skill").unwrap_or("");
        match winners.iter_mut().find(|(s, _)| *s == skill) {
            Some(slot) => slot.1 = more_visible_entry(slot.1, entry, session_id),
            None => winners.push((skill, entry)),
        }
    }
    winners.into_iter().map(|(_, e)| e).collect()
}

/// 원본 `comparePipelineEntry`.
fn compare_pipeline_entry(a: &Value, b: &Value) -> std::cmp::Ordering {
    let a_rank = jstr(a, "skill").and_then(planning_pipeline_rank);
    let b_rank = jstr(b, "skill").and_then(planning_pipeline_rank);
    if a_rank.is_some() || b_rank.is_some() {
        return (b_rank.unwrap_or(-1)).cmp(&a_rank.unwrap_or(-1));
    }
    let a_recency = entry_recency(a);
    let b_recency = entry_recency(b);
    if a_recency.is_some() || b_recency.is_some() {
        return b_recency.unwrap_or(0).cmp(&a_recency.unwrap_or(0));
    }
    std::cmp::Ordering::Equal
}

/// 원본 `collapsePlanningPipeline`.
fn collapse_planning_pipeline(entries: Vec<Value>) -> Vec<Value> {
    let pipeline: Vec<usize> = entries.iter().enumerate().filter(|(_, e)| planning_pipeline_rank(jstr(e, "skill").unwrap_or("")).is_some()).map(|(i, _)| i).collect();
    if pipeline.len() <= 1 {
        return entries;
    }
    // 원본은 안정 정렬 뒤 첫 항목을 고른다(`pipeline.toSorted(comparePipelineEntry)[0]`).
    let current = *pipeline.iter().min_by(|&&a, &&b| compare_pipeline_entry(&entries[a], &entries[b])).unwrap_or(&pipeline[0]);
    entries.into_iter().enumerate().filter(|(i, e)| planning_pipeline_rank(jstr(e, "skill").unwrap_or("")).is_none() || *i == current).map(|(_, e)| e).collect()
}

/// 원본 `withCanonicalRalplanPhase`: ralplan 항목의 phase를 정본 단계로 덮는다(hud도 맞춘다).
fn with_canonical_ralplan_phase(entry: Value, canonical_phase: Option<&str>) -> Value {
    let Some(phase) = canonical_phase else { return entry };
    if jstr(&entry, "skill") != Some("ralplan") || !RALPLAN_CANONICAL_OVERRIDES.contains(&phase) || jstr(&entry, "phase") == Some(phase) {
        return entry;
    }
    let mut out = entry.as_object().cloned().unwrap_or_default();
    out.insert("phase".into(), json!(phase));
    if let Some(hud) = out.get_mut("hud").and_then(Value::as_object_mut)
        && let Some(chips) = hud.get_mut("chips").and_then(Value::as_array_mut)
    {
        for chip in chips {
            if chip.get("label") == Some(&json!("stage")) {
                chip.as_object_mut().map(|c| c.insert("value".into(), json!(phase)));
            }
        }
    }
    Value::Object(out)
}

// ───────────────────────────── 서명·봉투 해시 ─────────────────────────────

/// 원본 `canonicalizeJson`: 객체 키를 정렬해 `JSON.stringify`한다.
fn canonical_json(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(canonical_json).collect()),
        Value::Object(m) => {
            let sorted: BTreeMap<&String, &Value> = m.iter().collect();
            Value::Object(sorted.into_iter().map(|(k, v)| (k.clone(), canonical_json(v))).collect())
        }
        other => other.clone(),
    }
}

/// 원본 `workflowEnvelopeContentSha256`: 최상위 `receipt.content_sha256`을 뺀 정규형의 sha256.
pub(crate) fn envelope_content_sha256(v: &Value) -> String {
    let mut copy = v.clone();
    if let Some(receipt) = copy.get_mut("receipt").and_then(Value::as_object_mut) {
        receipt.remove("content_sha256");
    }
    let canon = serde_json::to_string(&canonical_json(&copy)).unwrap_or_default();
    Sha256::digest(canon.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `WorkflowEnvelopeChecksumStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checksum {
    Absent,
    Match,
    Mismatch,
}

/// 원본 `workflowEnvelopeChecksumStatus`.
fn envelope_checksum_status(v: &Value) -> Checksum {
    let expected = v.get("receipt").and_then(|r| r.get("content_sha256")).and_then(|c| c.get("value")).and_then(Value::as_str);
    let Some(expected) = expected.filter(|s| !s.is_empty()) else { return Checksum::Absent };
    if envelope_content_sha256(v) == expected { Checksum::Match } else { Checksum::Mismatch }
}

// ───────────────────────────── 스냅숏·진행 항목 읽기 ─────────────────────────────

#[derive(Clone, PartialEq)]
struct StatSig {
    mtime: Option<Duration>,
    size: u64,
}

#[derive(Default, Clone, PartialEq)]
struct Signature {
    session_path: Option<StatSig>,
    active_dir: Option<StatSig>,
    active_entries: Vec<(String, Option<StatSig>)>,
    ralplan_mode_state: Option<StatSig>,
}

/// 원본 `statSignature`: ENOENT는 `None`, 다른 오류는 던진다.
fn stat_signature(path: &Path) -> io::Result<Option<StatSig>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(StatSig { mtime: m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()), size: m.len() })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

struct CacheEntry {
    signature: Signature,
    value: Option<Value>,
    cached_at: SystemTime,
}

fn active_state_cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 원본 `computeActiveStateSignature`(security 단계).
fn compute_signature(cwd: &Path, session_id: &str) -> io::Result<Signature> {
    let session_path = active_snapshot_path(cwd, session_id);
    let active_dir = active_state_dir(cwd, session_id);
    let mut active_entries: Vec<(String, Option<StatSig>)> = Vec::new();
    match std::fs::read_dir(&active_dir) {
        Ok(entries) => {
            let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".json")).collect();
            names.sort();
            for name in names {
                let sig = stat_signature(&active_dir.join(&name))?;
                active_entries.push((name, sig));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(Signature { session_path: stat_signature(&session_path)?, active_dir: stat_signature(&active_dir)?, active_entries, ralplan_mode_state: stat_signature(&mode_state_path(cwd, session_id, "ralplan"))? })
}

/// 원본 `readRawActiveStateForHandoff(strict=false)`: ENOENT·읽기 오류·깨진 JSON·비객체는 모두 `None`.
fn read_raw_active_state(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) if v.is_object() => Some(v),
        _ => {
            eprintln!("gjc skill-state: invalid skill-active-state at {}: invalid JSON", path.display());
            None
        }
    }
}

/// 원본 `readActiveEntries`(`readActiveEntriesFromDir`, strict=false): 디렉터리가 없으면 빈 목록,
/// 항목 파일의 읽기·JSON 오류는 던지고, `skill` 없는 레코드는 건너뛴다.
fn read_active_entries(cwd: &Path, session_id: &str) -> Result<Vec<Value>, String> {
    let dir = active_state_dir(cwd, session_id);
    let mut names: Vec<String> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        let path = dir.join(&name);
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let skill = jstr(&parsed, "skill").map(str::trim).unwrap_or("");
        if skill.is_empty() {
            continue;
        }
        out.push(parsed);
    }
    Ok(out)
}

/// 원본 `readModeStatePhase`: ralplan 정본 단계를 모드 상태 파일에서 읽는다(모든 실패는 `None`).
fn read_mode_state_phase(cwd: &Path, session_id: &str) -> Option<String> {
    let raw = std::fs::read_to_string(mode_state_path(cwd, session_id, "ralplan")).ok()?;
    let record: Value = serde_json::from_str(&raw).ok()?;
    if !record.is_object() {
        return None;
    }
    let phase = jstr(&record, "current_phase")?.trim().to_string();
    if phase.is_empty() {
        return None;
    }
    if record.get("active") == Some(&json!(false)) && !RALPLAN_CANONICAL_OVERRIDES.contains(&phase.as_str()) {
        return None;
    }
    let claimed = jstr(&record, "session_id").map(str::trim).unwrap_or("");
    if !claimed.is_empty() && claimed != session_id {
        return None;
    }
    match envelope_checksum_status(&record) {
        Checksum::Mismatch => None,
        Checksum::Absent if STOP_RELEASING.contains(&phase.trim().to_lowercase().as_str()) => None,
        _ => Some(phase),
    }
}

/// 원본 `mergeVisibleEntries`: 스냅숏 항목 위에 `active/<skill>.json`을 얹고(파일이 권위),
/// 세션 범위로 스킬별 하나만 남겨 ralplan 정본 단계를 덮고 파이프라인으로 접는다.
fn merge_visible_entries(cwd: &Path, session_state: Option<&Value>, session_id: &str) -> Result<Vec<Value>, String> {
    let mut merged: Vec<(String, Value)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for entry in raw_active_entries(session_state).into_iter().chain(read_active_entries(cwd, session_id)?) {
        let key = entry_key(&entry);
        match index.get(&key) {
            Some(&i) => merged[i].1 = entry,
            None => {
                index.insert(key.clone(), merged.len());
                merged.push((key, entry));
            }
        }
    }
    let canonical_phase = read_mode_state_phase(cwd, session_id);
    let merged_values: Vec<Value> = merged.iter().map(|(_, e)| e.clone()).collect();
    let winners = dedupe_visible_by_skill(&merged_values, Some(session_id));
    let visible: Vec<Value> = winners
        .into_iter()
        .filter(|e| e.get("active") != Some(&json!(false)))
        .cloned()
        .map(|e| with_canonical_ralplan_phase(e, canonical_phase.as_deref()))
        .collect();
    let mut collapsed = collapse_planning_pipeline(visible);
    collapsed.sort_by(compare_pipeline_entry);
    Ok(collapsed)
}

/// 원본 `buildVisibleSkillActiveState`.
fn build_visible_active_state(cwd: &Path, session_state: Option<&Value>, session_id: &str) -> Result<Option<Value>, String> {
    let active_skills = merge_visible_entries(cwd, session_state, session_id)?;
    if active_skills.is_empty() {
        return Ok(None);
    }
    let mut out = session_state.and_then(Value::as_object).cloned().unwrap_or_default();
    out.insert("version".into(), json!(1));
    out.insert("active".into(), json!(true));
    // 원본 `sessionState?.skill ?? primary?.skill ?? ""`: 키가 없거나 null이면 첫 항목 값으로 채운다.
    if out.get("skill").is_none_or(|v| v.is_null()) {
        out.insert("skill".into(), active_skills.first().and_then(|e| e.get("skill").cloned()).unwrap_or(json!("")));
    }
    if out.get("phase").is_none_or(|v| v.is_null()) {
        out.insert("phase".into(), active_skills.first().and_then(|e| e.get("phase").cloned()).unwrap_or(json!("")));
    }
    out.insert("session_id".into(), json!(session_id));
    let subskills: Vec<Value> = active_skills.iter().flat_map(|e| e.get("active_subskills").and_then(Value::as_array).cloned().unwrap_or_default()).collect();
    out.insert("active_skills".into(), json!(active_skills));
    out.insert("active_subskills".into(), json!(subskills));
    Ok(Some(Value::Object(out)))
}

/// 원본 `readVisibleSkillActiveState(cwd, sessionId, { bypassCache: true })`(압축 상태 스냅숏): 캐시 항목을 지우고 새로 읽는다.
pub fn read_visible_skill_active_state_fresh(cwd: &Path, session_id: &str) -> Result<Option<Value>, String> {
    let resolved_cwd = crate::path::lexical_normalize(cwd);
    let key = format!("{}\0{}", resolved_cwd.display(), session_id);
    active_state_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
    let session_state = read_raw_active_state(&active_snapshot_path(&resolved_cwd, session_id));
    build_visible_active_state(&resolved_cwd, session_state.as_ref(), session_id)
}

/// 원본 `readVisibleSkillActiveState`({tier:"security"}): 서명+TTL 캐시 뒤 비캐시 경로.
pub(crate) fn read_visible_skill_active_state(cwd: &Path, session_id: &str) -> Result<Option<Value>, String> {
    let resolved_cwd = crate::path::lexical_normalize(cwd);
    let key = format!("{}\0{}", resolved_cwd.display(), session_id);
    let signature = compute_signature(&resolved_cwd, session_id).map_err(|e| e.to_string())?;
    let now = SystemTime::now();
    {
        let cache = active_state_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.get(&key)
            && cached.signature == signature
            && now.duration_since(cached.cached_at).map(|d| d < Duration::from_millis(SECURITY_VISIBLE_STATE_TTL_MS)).unwrap_or(false)
        {
            return Ok(cached.value.clone());
        }
    }
    let session_state = read_raw_active_state(&active_snapshot_path(&resolved_cwd, session_id));
    let value = build_visible_active_state(&resolved_cwd, session_state.as_ref(), session_id)?;
    active_state_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, CacheEntry { signature, value: value.clone(), cached_at: now });
    Ok(value)
}

// ───────────────────────────── 모드 상태 ─────────────────────────────

/// 원본 `ModeStateSchema`(`.passthrough()`): 객체면 나열된 필드의 형만 맞으면 된다.
fn mode_state_schema_ok(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    for (key, is_str) in [
        ("active", false),
        ("current_phase", true),
        ("skill", true),
        ("session_id", true),
        ("thread_id", true),
        ("cwd", true),
        ("updated_at", true),
        ("handoff_from", true),
        ("handoff_to", true),
        ("handoff_at", true),
    ] {
        if let Some(value) = m.get(key) {
            let ok = if is_str { value.is_string() } else { value.is_boolean() };
            if !ok {
                return false;
            }
        }
    }
    true
}

fn warn_invalid_mode_state(path: &Path, error: &str) {
    eprintln!("gjc skill-state: invalid mode-state at {}: {}", path.display(), error);
}

/// 원본 `readValidatedModeState`: 파일이 없거나 깨졌거나 스키마가 안 맞으면 `None`(warn).
fn read_validated_mode_state(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    let state: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            warn_invalid_mode_state(path, &format!("invalid JSON: {e}"));
            return None;
        }
    };
    if !mode_state_schema_ok(&state) {
        warn_invalid_mode_state(path, "mode-state schema validation failed");
        return None;
    }
    Some(state)
}

/// 원본 `WorkflowGuardContext`.
pub(crate) struct GuardContext {
    pub(crate) session_id: Option<String>,
    pub(crate) active_state: Option<Value>,
    pub(crate) mode_states: HashMap<String, Option<Value>>,
}

/// 원본 `readWorkflowGuardContext`.
pub(crate) fn read_workflow_guard_context(cwd: &Path, session_id: Option<&str>, _thread_id: Option<&str>) -> Result<GuardContext, String> {
    let Some(session_id) = resolve_boundary_session_id(cwd, session_id) else {
        return Ok(GuardContext { session_id: None, active_state: None, mode_states: HashMap::new() });
    };
    let active_state = read_visible_skill_active_state(cwd, &session_id)?;
    let mut seen = HashSet::new();
    let skills: Vec<String> = active_state
        .as_ref()
        .map(|s| list_active_skills(s).into_iter().filter_map(|e| jstr(&e, "skill").map(str::to_string)).filter(|s| seen.insert(s.clone())).collect())
        .unwrap_or_default();
    let mut mode_states = HashMap::new();
    for skill in skills {
        mode_states.insert(skill.clone(), read_validated_mode_state(&mode_state_path(cwd, &session_id, &skill)));
    }
    Ok(GuardContext { session_id: Some(session_id), active_state, mode_states })
}

// ───────────────────────────── 계획 자세 ─────────────────────────────

/// 원본 `entryMatchesContext`.
fn entry_matches_context(entry: &Value, session_id: Option<&str>, thread_id: Option<&str>) -> bool {
    if let Some(sid) = session_id.filter(|s| !s.is_empty())
        && let Some(eid) = jstr(entry, "session_id").filter(|s| !s.is_empty())
        && eid != sid
    {
        return false;
    }
    if let Some(tid) = thread_id.filter(|s| !s.is_empty())
        && let Some(eid) = jstr(entry, "thread_id").filter(|s| !s.is_empty())
        && eid != tid
    {
        return false;
    }
    true
}

/// 원본 `js truthy`: `state.session_id` 같은 날 것의 값이 참이면 비교한다.
fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(&Value::Null) => false,
        Some(&Value::Bool(b)) => b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    }
}

/// 원본 `modeStateMatchesContext`.
fn mode_state_matches_context(state: &Value, session_id: Option<&str>, thread_id: Option<&str>) -> bool {
    if let Some(sid) = session_id.filter(|s| !s.is_empty())
        && js_truthy(state.get("session_id"))
        && state.get("session_id") != Some(&json!(sid))
    {
        return false;
    }
    if let Some(tid) = thread_id.filter(|s| !s.is_empty())
        && js_truthy(state.get("thread_id"))
        && state.get("thread_id") != Some(&json!(tid))
    {
        return false;
    }
    true
}

/// 원본 `isBlockingPlanningPhase`: ultragoal은 `goal-planning`만, 나머지는 비종결 단계 전부.
fn is_blocking_planning_phase(skill: GatedSkill, phase: &str) -> bool {
    let normalized = phase.trim().to_lowercase();
    if skill == GatedSkill::Ultragoal {
        return normalized == "goal-planning";
    }
    !STOP_RELEASING.contains(&normalized.as_str())
}

/// 원본 `resolveCurrentWorkflowEntry`: 가장 최근 갱신을, 동률이면 최상위 skill을 고른다.
pub(crate) fn resolve_current_workflow_entry<'a>(entries: &'a [Value], top_level_skill: &str) -> Option<&'a Value> {
    let ts = |entry: &Value| -> i64 {
        let stamp = jstr(entry, "updated_at").or_else(|| jstr(entry, "activated_at")).unwrap_or("");
        iso_ms(stamp).unwrap_or(-1)
    };
    let mut best = entries.first()?;
    for entry in entries {
        let delta = ts(entry) - ts(best);
        if delta > 0 || (delta == 0 && !top_level_skill.is_empty() && jstr(entry, "skill") == Some(top_level_skill)) {
            best = entry;
        }
    }
    Some(best)
}

struct Posture {
    blocking: bool,
    phase: String,
    tampered: bool,
}

/// 원본 `planningPostureFromModeState`(`workflow-mutation-guard.ts` 455행).
fn planning_posture_from_mode_state(skill: GatedSkill, active_phase: &str, mode_state: &Value, session_id: Option<&str>, thread_id: Option<&str>) -> Posture {
    let status = envelope_checksum_status(mode_state);
    if status == Checksum::Mismatch {
        return Posture { blocking: is_blocking_planning_phase(skill, active_phase), phase: active_phase.to_string(), tampered: true };
    }
    if !mode_state_matches_context(mode_state, session_id, thread_id) {
        return Posture { blocking: is_blocking_planning_phase(skill, active_phase), phase: active_phase.to_string(), tampered: false };
    }
    if status == Checksum::Match {
        if mode_state.get("active") != Some(&json!(true)) {
            return Posture { blocking: false, phase: active_phase.to_string(), tampered: false };
        }
        let phase = jstr(mode_state, "current_phase").unwrap_or(active_phase).trim().to_string();
        return Posture { blocking: is_blocking_planning_phase(skill, &phase), phase, tampered: false };
    }
    if !is_blocking_planning_phase(skill, active_phase) {
        let stricter = jstr(mode_state, "current_phase").unwrap_or("").trim().to_string();
        if mode_state.get("active") == Some(&json!(true)) && !stricter.is_empty() && is_blocking_planning_phase(skill, &stricter) {
            return Posture { blocking: true, phase: stricter, tampered: false };
        }
        return Posture { blocking: false, phase: active_phase.to_string(), tampered: false };
    }
    if mode_state.get("active") != Some(&json!(true)) {
        return Posture { blocking: true, phase: active_phase.to_string(), tampered: false };
    }
    let mode_phase = jstr(mode_state, "current_phase").unwrap_or("").trim().to_string();
    if !mode_phase.is_empty() && !is_blocking_planning_phase(skill, &mode_phase) && !mode_phase.trim().eq_ignore_ascii_case(active_phase.trim()) {
        return Posture { blocking: true, phase: active_phase.to_string(), tampered: false };
    }
    let phase = if mode_phase.is_empty() { active_phase.to_string() } else { mode_phase };
    Posture { blocking: is_blocking_planning_phase(skill, &phase), phase, tampered: false }
}

/// 원본 `ActivePlanningSkill`.
pub(crate) struct ActivePlanningSkill {
    pub(crate) skill: GatedSkill,
    #[allow(dead_code)] // 원본 반환형 `{skill, phase}`의 phase(차단 메시지에는 skill만 들어간다).
    pub(crate) phase: String,
}

/// 원본 `getActivePlanningSkill`.
pub(crate) fn get_active_planning_skill(cwd: &Path, session_id: Option<&str>, thread_id: Option<&str>, context: Option<&GuardContext>) -> Result<Option<ActivePlanningSkill>, String> {
    let owned;
    let guard_context = match context {
        Some(c) => c,
        None => {
            owned = read_workflow_guard_context(cwd, session_id, thread_id)?;
            &owned
        }
    };
    let Some(resolved_session_id) = guard_context.session_id.as_deref() else { return Ok(None) };
    let Some(skill_state) = guard_context.active_state.as_ref() else { return Ok(None) };
    let active_entries: Vec<Value> = list_active_skills(skill_state).into_iter().filter(|e| entry_matches_context(e, Some(resolved_session_id), thread_id)).collect();
    if active_entries.is_empty() {
        return Ok(None);
    }
    let top_level = jstr(skill_state, "skill").map(str::trim).unwrap_or("");
    let Some(current) = resolve_current_workflow_entry(&active_entries, top_level) else { return Ok(None) };
    let Some(skill) = GatedSkill::of(jstr(current, "skill").unwrap_or("")) else { return Ok(None) };
    let Some(mode_state) = guard_context.mode_states.get(skill.name()).and_then(|m| m.as_ref()) else { return Ok(None) };
    let active_phase = jstr(current, "phase").unwrap_or("").trim().to_string();
    let posture = planning_posture_from_mode_state(skill, &active_phase, mode_state, Some(resolved_session_id), thread_id);
    if posture.tampered {
        warn_invalid_mode_state(&mode_state_path(cwd, resolved_session_id, skill.name()), "out-of-band edit detected (content_sha256 mismatch)");
    }
    if !posture.blocking {
        return Ok(None);
    }
    Ok(Some(ActivePlanningSkill { skill, phase: posture.phase }))
}
