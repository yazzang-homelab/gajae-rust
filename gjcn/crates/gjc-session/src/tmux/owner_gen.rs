//! 소유자 세대(generation) 기준선·발행. 원본 `tmux-owner-isolation.ts`의 `captureOwnerGenerationBaselineSync`·
//! `isOwnerGenerationBaselineCurrentSync`·`replaceOwnerGenerationSync`·`assertOwnerGenerationReplaceable`·`scanManagedOwnerPredecessor`.
//!
//! 선행 소유자 증거(`scanManagedOwnerPredecessor`, Linux)는 감독자 묶음(`child-*.binding.json`)·SIGABRT 영수증의 내용까지 검증한다
//! (`managed_owner_supervisor.rs`). macOS의 `assertPriorOwnerExited` 경로는 옮기지 않았다.

use super::owner::{self, Paths, is_canonical_utc, lifecycle_paths, parse_ms};
use serde_json::{Value, json};
use std::fs;

/// 원본 `OwnerGenerationBaseline`.
#[derive(Clone, Debug, PartialEq)]
pub enum Baseline {
    Absent,
    Current { generation: String, session_id: String, published_at: String },
}

impl Baseline {
    /// 원본 `launchBaselineToken`·`generationToken`.
    #[allow(dead_code)]
    pub fn token(&self) -> String {
        match self {
            Baseline::Absent => "absent".into(),
            Baseline::Current { generation, .. } => format!("current:{generation}"),
        }
    }
    /// 원본 직렬화(`{state:"absent"}` 또는 현재 세대 기록).
    pub fn to_json(&self) -> Value {
        match self {
            Baseline::Absent => json!({"state": "absent"}),
            Baseline::Current { generation, session_id, published_at } => {
                json!({"state": "current", "schema_version": 1, "generation": generation, "session_id": session_id, "published_at": published_at})
            }
        }
    }
    #[allow(dead_code)] // 원본 isOwnerGenerationBaseline의 격리 요청 검증 경로 미연결(보고 참조)
    pub fn from_json(v: &Value) -> Option<Baseline> {
        let o = v.as_object()?;
        match o.get("state")?.as_str()? {
            "absent" if o.len() == 1 => Some(Baseline::Absent),
            "current" => {
                const KEYS: [&str; 5] = ["state", "schema_version", "generation", "session_id", "published_at"];
                if !o.keys().all(|k| KEYS.contains(&k.as_str())) || o.get("schema_version")?.as_i64()? != 1 {
                    return None;
                }
                let g = non_empty(o.get("generation"))?;
                let s = non_empty(o.get("session_id"))?;
                let p = non_empty(o.get("published_at"))?;
                if !is_canonical_utc(&p) {
                    return None;
                }
                Some(Baseline::Current { generation: g, session_id: s, published_at: p })
            }
            _ => None,
        }
    }
}

pub fn non_empty(v: Option<&Value>) -> Option<String> {
    v?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `captureOwnerGenerationBaselineSync`.
pub fn capture_baseline(state_dir: &str, session_id: &str) -> Result<Baseline, String> {
    let paths = lifecycle_paths(state_dir, session_id, "baseline");
    if fs::metadata(&paths.generation_file).is_err() {
        return Ok(Baseline::Absent);
    }
    let corrupt = || "baseline_generation_corrupt".to_string();
    let record: Value = serde_json::from_str(&fs::read_to_string(&paths.generation_file).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let o = record.as_object().ok_or_else(corrupt)?;
    const KEYS: [&str; 4] = ["schema_version", "generation", "session_id", "published_at"];
    if !o.keys().all(|k| KEYS.contains(&k.as_str())) || o.get("schema_version").and_then(Value::as_i64) != Some(1) || o.get("session_id").and_then(Value::as_str) != Some(session_id) {
        return Err(corrupt());
    }
    let generation = non_empty(o.get("generation")).ok_or_else(corrupt)?;
    let published_at = non_empty(o.get("published_at")).filter(|p| is_canonical_utc(p)).ok_or_else(corrupt)?;
    Ok(Baseline::Current { generation, session_id: session_id.to_string(), published_at })
}

/// 원본 `isOwnerGenerationBaselineCurrentSync`.
pub fn baseline_current(state_dir: &str, session_id: &str, baseline: &Baseline) -> bool {
    capture_baseline(state_dir, session_id).map(|c| c == *baseline).unwrap_or(false)
}

/// 원본 `monotonicGenerationPublishedAt`.
fn monotonic_published_at(paths: &Paths, previous: &Baseline) -> String {
    let mut floor: Option<i64> = match previous {
        Baseline::Current { published_at, .. } => parse_ms(published_at),
        Baseline::Absent => None,
    };
    if let Some(alias) = owner::read_json(&paths.verdict_alias_file)
        && let Some(observed) = alias.get("observed_at").and_then(Value::as_str).filter(|s| is_canonical_utc(s)) {
            let t = parse_ms(observed);
            floor = match (floor, t) {
                (None, t) => t,
                (Some(f), Some(t)) => Some(f.max(t)),
                (f, None) => f,
            };
        }
    let now = chrono::Utc::now().timestamp_millis();
    owner::iso_from_ms(match floor {
        Some(f) if now <= f => f + 1,
        _ => now,
    })
}

/// 원본 `ManagedOwnerPredecessorEvidence`.
pub struct Evidence {
    pub generation: String,
    pub run_id: String,
    pub incarnation: String,
    pub predecessor_token: String,
}

/// 원본 `exactManagedOwnerJson`: 같은 파일을 두 번 읽어 같아야 한다.
fn exact_owner_json(file: &str) -> Result<Value, String> {
    let first = owner::read_secure_owner_json(file).map_err(|_| "managed_owner_replacement_evidence_unavailable".to_string())?;
    let second = owner::read_secure_owner_json(file).map_err(|_| "managed_owner_replacement_evidence_unavailable".to_string())?;
    if first != second {
        return Err("managed_owner_replacement_evidence_changed".into());
    }
    Ok(first)
}

/// 원본 `resolveManagedOwnerPredecessorSync`/`scanManagedOwnerPredecessor`(Linux): 보존된 이전 세대 루트에서 SIGABRT 선행 소유자 하나를 찾는다.
/// 묶음·영수증이 없으면 `None`(증거 없음), 정확히 한 쌍이면 그 증거, 그 밖은 닫힌 쪽 오류.
pub fn resolve_predecessor(state_dir: &str, session_id: &str, baseline: &Baseline) -> Result<Option<Evidence>, String> {
    let Baseline::Current { generation: baseline_generation, .. } = baseline else { return Ok(None) };
    let root = lifecycle_paths(state_dir, session_id, "").root;
    let entries: Vec<String> = match fs::read_dir(&root) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => return Err("managed_owner_replacement_evidence_unavailable".into()),
    };
    let bind = regex::Regex::new(r"^child-([^/]+)\.binding\.json$").unwrap();
    let recv = regex::Regex::new(r"^sigabrt-([^/]+)\.receipt\.json$").unwrap();
    let mut bindings = std::collections::BTreeSet::new();
    let mut receipts = std::collections::BTreeSet::new();
    for e in &entries {
        let (b, r) = (bind.captures(e), recv.captures(e));
        if (e.starts_with("child-") && b.is_none()) || (e.starts_with("sigabrt-") && r.is_none()) {
            return Err("managed_owner_replacement_evidence_untrusted".into());
        }
        if let Some(c) = b {
            bindings.insert(c[1].to_string());
        }
        if let Some(c) = r {
            receipts.insert(c[1].to_string());
        }
    }
    if bindings.is_empty() && receipts.is_empty() {
        return Ok(None);
    }
    let tokens: Vec<&String> = bindings.iter().filter(|t| receipts.contains(*t)).collect();
    if tokens.len() != 1 || receipts.len() != 1 {
        return Err("managed_owner_replacement_evidence_ambiguous".into());
    }
    let token = tokens[0];
    if !regex::Regex::new(r"^[A-Za-z0-9._-]+$").unwrap().is_match(token) {
        return Err("managed_owner_replacement_evidence_untrusted".into());
    }
    let binding = exact_owner_json(&format!("{root}/child-{token}.binding.json"))?;
    let receipt = exact_owner_json(&format!("{root}/sigabrt-{token}.receipt.json"))?;
    let untrusted = || "managed_owner_replacement_evidence_untrusted".to_string();
    if !crate::tmux::binding::is_binding(&binding)
        || binding["binding_kind"] != json!("recoverable")
        || binding["generation"].as_str() != Some(baseline_generation.as_str())
        || binding["session_id"].as_str() != Some(session_id)
        || binding["child_token"].as_str() != Some(token.as_str())
        || !crate::tmux::binding::is_sigabrt_receipt(&receipt, &binding)
    {
        return Err(untrusted());
    }
    Ok(Some(Evidence {
        generation: baseline_generation.clone(),
        run_id: binding["run_id"].as_str().unwrap_or_default().to_string(),
        incarnation: binding["endpoint_incarnation"].as_str().unwrap_or_default().to_string(),
        predecessor_token: token.clone(),
    }))
}

/// 원본 `publishImmutableGenerationMarkerSync`: 이미 있으면 `generation_replay`.
fn publish_marker(file: &str, record: &Value) -> Result<(), String> {
    match owner::create_new_json(file, record, false) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err("generation_replay".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// 원본 `ensureGenerationMarkerSync`: 있으면 내용이 같아야 한다.
fn ensure_marker(file: &str, record: &Value) -> Result<(), String> {
    match publish_marker(file, record) {
        Err(e) if e == "generation_replay" => {
            let existing: Option<Value> = fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok());
            if existing.as_ref().map(|v| serde_json::to_string(v).ok()) == Some(serde_json::to_string(record).ok()) { Ok(()) } else { Err(e) }
        }
        other => other,
    }
}

/// 원본 `replaceOwnerGenerationSync`: SQLite 쓰기 잠금 안에서 기준선을 다시 확인하고 새 세대를 발행한다.
pub fn replace_generation(state_dir: &str, session_id: &str, generation: &str, expected: &Baseline) -> Result<String, String> {
    let paths = lifecycle_paths(state_dir, session_id, generation);
    let lock = owner::acquire_lock(&paths, 7_000, false).ok_or_else(|| "generation_lock_contended".to_string())?;
    let temporary = format!("{}.{}.tmp", paths.generation_file, uuid::Uuid::new_v4());
    let result = (|| -> Result<(), String> {
        if !baseline_current(state_dir, session_id, expected) {
            return Err("baseline_generation_changed".into());
        }
        let previous = capture_baseline(state_dir, session_id)?;
        if !matches!(&previous, Baseline::Current { generation: g, .. } if g == generation) {
            resolve_predecessor(state_dir, session_id, &previous)?;
        }
        let published = json!({"schema_version": 1, "generation": generation, "session_id": session_id, "published_at": monotonic_published_at(&paths, &previous)});
        publish_marker(&paths.generation_marker_file, &published)?;
        let prior = match &previous {
            Baseline::Current { generation: g, session_id: s, published_at } if g != generation => Some((g.clone(), json!({"schema_version": 1, "generation": g, "session_id": s, "published_at": published_at}))),
            _ => None,
        };
        if let Some((g, record)) = &prior {
            ensure_marker(&lifecycle_paths(state_dir, session_id, g).generation_marker_file, record)?;
        }
        owner::create_new_json(&temporary, &published, false).map_err(|e| e.to_string())?;
        fs::rename(&temporary, &paths.generation_file).map_err(|e| e.to_string())?;
        if let Some((g, _)) = &prior {
            let prior_intent = lifecycle_paths(state_dir, session_id, g).intent_file;
            if let Some(intent) = fs::read_to_string(&prior_intent).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
                && intent.get("state").and_then(Value::as_str) == Some("pending") {
                    let _ = fs::rename(&prior_intent, format!("{prior_intent}.invalidated"));
                }
        }
        Ok(())
    })();
    let _ = fs::remove_file(&temporary);
    drop(lock);
    result.map(|()| generation.to_string())
}
