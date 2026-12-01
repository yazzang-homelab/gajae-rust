//! ralplan 검토 충돌·처분 문서(원본 `ralplan-review-conflicts.ts`, #2902).
//!
//! Architect·Critic 지적을 계획 대상(`targetId`)별로 기계가 확인할 수 있게 적는다.
//! 같은 대상에 서로 양립할 수 없는 동작(추가↔삭제, 삭제↔변경)이 다른 역할에서 나오면 충돌이고,
//! 모든 충돌에 처분이 있어야 합류(join)가 깨끗하다. `gjc ralplan --write --stage disposition`이 이 문서를 받는다.
//!
//! 원본과 다른 점: 충돌 정렬은 `localeCompare`(ICU) 대신 바이트 순서다. 충돌 id는 보통 ASCII라 같은 순서가 된다.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::di_stage;

pub(super) const SCHEMA: &str = "ralplan.review_conflicts.v1";
const ACTIONS: [&str; 4] = ["add", "remove", "change", "clarify"];
const ROLES: [&str; 2] = ["architect", "critic"];
const SEVERITIES: [&str; 3] = ["info", "watch", "block"];
const CHOICES: [&str; 5] = ["accept_architect", "accept_critic", "synthesize", "defer_user", "reject_both"];

#[derive(Clone)]
pub(super) struct Receipt {
    pub stage: String,
    pub stage_n: u64,
    pub path: String,
    pub sha256: String,
}

#[derive(Clone)]
pub(super) struct Finding {
    pub finding_id: String,
    pub target_id: String,
    pub action: String,
    pub severity: String,
    pub evidence: String,
    pub source_role: String,
    pub receipt: Receipt,
    pub proposed_owner: Option<String>,
}

#[derive(Clone)]
pub(super) struct Conflict {
    pub conflict_id: String,
    pub target_id: String,
    pub finding_ids: [String; 2],
    actions: [String; 2],
    source_roles: [String; 2],
    dispositioned: bool,
}

#[derive(Clone)]
pub(super) struct Disposition {
    pub conflict_id: String,
    choice: String,
    pub rationale: String,
    pub decision_owner: String,
    pub affected_sections: Vec<String>,
    pub dispositioned_at: Option<String>,
}

pub(super) struct Document {
    planner_stage_n: u64,
    pub findings: Vec<Finding>,
    pub conflicts: Vec<Conflict>,
    pub dispositions: Vec<Disposition>,
}

/// 원본 `IndexedReviewArtifact`: 원장의 (단계, 번호) → (경로, 해시).
pub(super) type IndexedArtifacts = HashMap<(String, u64), (String, String)>;

/// 원본 `DispositionProvenanceContext`.
pub(super) struct Provenance<'a> {
    pub expected_stage_n: u64,
    pub indexed: &'a IndexedArtifacts,
}

type Res<T> = Result<T, String>;

/// `a ?? b`: 없거나 null이면 다음 이름.
fn pick<'a>(o: &'a Map<String, Value>, a: &str, b: &str) -> Option<&'a Value> {
    o.get(a).filter(|v| !v.is_null()).or_else(|| o.get(b))
}

fn non_empty(value: Option<&Value>, field: &str) -> Res<String> {
    match value.and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(format!("{field} must be a non-empty string")),
    }
}

fn positive_int(value: Option<&Value>, field: &str) -> Res<u64> {
    match value.and_then(Value::as_f64) {
        Some(f) if f.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(&f) => Ok(f as u64),
        _ => Err(format!("{field} must be an integer >= 1")),
    }
}

fn one_of(value: Option<&Value>, field: &str, allowed: &[&str]) -> Res<String> {
    let v = non_empty(value, field)?;
    if allowed.contains(&v.as_str()) { Ok(v) } else { Err(format!("{field} must be one of: {}", allowed.join(", "))) }
}

fn as_object<'a>(value: &'a Value, field: &str) -> Res<&'a Map<String, Value>> {
    value.as_object().ok_or_else(|| format!("{field} must be an object"))
}

fn parse_receipt(value: Option<&Value>, field: &str) -> Res<Receipt> {
    let o = value.and_then(Value::as_object).ok_or_else(|| format!("{field} must be an object"))?;
    let stage = non_empty(o.get("stage"), &format!("{field}.stage"))?;
    if stage != "architect" && stage != "critic" {
        return Err(format!("{field}.stage must be architect or critic"));
    }
    Ok(Receipt {
        stage,
        stage_n: positive_int(pick(o, "stageN", "stage_n"), &format!("{field}.stageN"))?,
        path: non_empty(o.get("path"), &format!("{field}.path"))?,
        sha256: non_empty(o.get("sha256"), &format!("{field}.sha256"))?,
    })
}

fn parse_finding(value: &Value, i: usize) -> Res<Finding> {
    let f = format!("findings[{i}]");
    let o = as_object(value, &f)?;
    let mut finding = Finding {
        finding_id: non_empty(pick(o, "findingId", "finding_id"), &format!("{f}.findingId"))?,
        target_id: non_empty(pick(o, "targetId", "target_id"), &format!("{f}.targetId"))?,
        action: one_of(o.get("action"), &format!("{f}.action"), &ACTIONS)?,
        severity: one_of(o.get("severity"), &format!("{f}.severity"), &SEVERITIES)?,
        evidence: non_empty(o.get("evidence"), &format!("{f}.evidence"))?,
        source_role: one_of(pick(o, "sourceRole", "source_role"), &format!("{f}.sourceRole"), &ROLES)?,
        receipt: parse_receipt(pick(o, "sourceReceipt", "source_receipt"), &format!("{f}.sourceReceipt"))?,
        proposed_owner: None,
    };
    if let Some(owner) = pick(o, "proposedOwner", "proposed_owner").filter(|v| !v.is_null()) {
        finding.proposed_owner = Some(non_empty(Some(owner), &format!("{f}.proposedOwner"))?);
    }
    Ok(finding)
}

fn parse_disposition(value: &Value, i: usize) -> Res<Disposition> {
    let f = format!("dispositions[{i}]");
    let o = as_object(value, &f)?;
    let affected = match pick(o, "affectedSections", "affected_sections").and_then(Value::as_array) {
        Some(a) if !a.is_empty() => a,
        _ => return Err(format!("{f}.affectedSections must be a non-empty string array")),
    };
    let affected_sections = affected.iter().enumerate().map(|(j, e)| non_empty(Some(e), &format!("{f}.affectedSections[{j}]"))).collect::<Res<Vec<_>>>()?;
    let mut d = Disposition {
        conflict_id: non_empty(pick(o, "conflictId", "conflict_id"), &format!("{f}.conflictId"))?,
        choice: one_of(o.get("choice"), &format!("{f}.choice"), &CHOICES)?,
        rationale: non_empty(o.get("rationale"), &format!("{f}.rationale"))?,
        decision_owner: non_empty(pick(o, "decisionOwner", "decision_owner"), &format!("{f}.decisionOwner"))?,
        affected_sections,
        dispositioned_at: None,
    };
    if let Some(at) = pick(o, "dispositionedAt", "dispositioned_at").filter(|v| !v.is_null()) {
        d.dispositioned_at = Some(non_empty(Some(at), &format!("{f}.dispositionedAt"))?);
    }
    Ok(d)
}

/// 원본 `actionsAreIncompatible`.
fn incompatible(left: &str, right: &str) -> bool {
    matches!((left, right), ("add", "remove") | ("remove", "add") | ("remove", "change") | ("change", "remove"))
}

/// 원본 `detectReviewConflicts`: 같은 대상의 다른 역할끼리 양립할 수 없는 쌍.
fn detect(findings: &[Finding]) -> Vec<Conflict> {
    let mut order: Vec<&str> = Vec::new();
    let mut groups: HashMap<&str, Vec<&Finding>> = HashMap::new();
    for f in findings {
        if !groups.contains_key(f.target_id.as_str()) {
            order.push(&f.target_id);
        }
        groups.entry(&f.target_id).or_default().push(f);
    }
    let mut conflicts = Vec::new();
    for target in order {
        let group = &groups[target];
        for i in 0..group.len() {
            for j in i + 1..group.len() {
                let (a, b) = (group[i], group[j]);
                if a.source_role == b.source_role || !incompatible(&a.action, &b.action) {
                    continue;
                }
                let (l, r) = if a.finding_id <= b.finding_id { (a, b) } else { (b, a) };
                conflicts.push(Conflict {
                    conflict_id: format!("conflict:{target}:{}:{}", l.finding_id, r.finding_id),
                    target_id: target.to_string(),
                    finding_ids: [l.finding_id.clone(), r.finding_id.clone()],
                    actions: [l.action.clone(), r.action.clone()],
                    source_roles: [l.source_role.clone(), r.source_role.clone()],
                    dispositioned: false,
                });
            }
        }
    }
    conflicts.sort_by(|x, y| x.conflict_id.cmp(&y.conflict_id));
    conflicts
}

fn apply_dispositions(conflicts: Vec<Conflict>, dispositions: &[Disposition]) -> Vec<Conflict> {
    let disposed: HashSet<&str> = dispositions.iter().map(|d| d.conflict_id.as_str()).collect();
    conflicts.into_iter().map(|mut c| {
        c.dispositioned = disposed.contains(c.conflict_id.as_str());
        c
    }).collect()
}

/// 원본 `evaluateReviewJoinGate`(막힌 경우의 문구만).
fn join_gate(conflicts: &[Conflict], dispositions: &[Disposition]) -> Res<()> {
    let known: HashSet<&str> = conflicts.iter().map(|c| c.conflict_id.as_str()).collect();
    let disposed: HashSet<&str> = dispositions.iter().map(|d| d.conflict_id.as_str()).collect();
    let missing: Vec<&str> = conflicts.iter().filter(|c| !c.dispositioned).map(|c| c.conflict_id.as_str()).filter(|id| !disposed.contains(id)).collect();
    let orphan: Vec<&str> = dispositions.iter().map(|d| d.conflict_id.as_str()).filter(|id| !known.contains(id)).collect();
    if !missing.is_empty() {
        return Err(format!("Join blocked: {} open conflict(s) lack disposition: {}.", missing.len(), missing.join(", ")));
    }
    if !orphan.is_empty() {
        return Err(format!("Join blocked: disposition(s) reference unknown conflict id(s): {}.", orphan.join(", ")));
    }
    Ok(())
}

/// 원본 `parseReviewConflictJson`: 선택적 마크다운 울타리를 벗기고 JSON으로 읽는다.
fn parse_json(raw: &str) -> Res<Value> {
    let trimmed = raw.trim();
    let body = fenced_body(trimmed).map_or(trimmed, str::trim);
    di_stage::parse_js_json(body).map_err(|e| format!("disposition artifact must be JSON: {e}"))
}

/// `^```(?:json)?\s*\n([\s\S]*?)\n```\s*$`.
fn fenced_body(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("```")?;
    let rest = rest.strip_prefix("json").unwrap_or(rest);
    // `\s*\n`: 공백을 건너뛰되 마지막 줄바꿈 하나를 남긴다.
    let ws_end = rest.len() - rest.trim_start().len();
    let newline = rest[..ws_end].rfind('\n')?;
    let inner = &rest[newline + 1..];
    let tail_start = inner.trim_end().len();
    let before = inner[..tail_start].strip_suffix("```")?;
    before.strip_suffix('\n')
}

/// 원본 `parseReviewConflictDocument`.
pub(super) fn parse(raw: &str, provenance: Option<&Provenance>) -> Res<Document> {
    parse_value(&parse_json(raw)?, provenance)
}

fn parse_value(value: &Value, provenance: Option<&Provenance>) -> Res<Document> {
    let o = value.as_object().ok_or("disposition document must be a JSON object")?;
    if non_empty(o.get("schema"), "schema")? != SCHEMA {
        return Err(format!("schema must be {SCHEMA}"));
    }
    let planner_stage_n = positive_int(pick(o, "plannerStageN", "planner_stage_n"), "plannerStageN")?;
    let findings = o.get("findings").and_then(Value::as_array).ok_or("findings must be an array")?.iter().enumerate().map(|(i, v)| parse_finding(v, i)).collect::<Res<Vec<_>>>()?;
    if findings.iter().map(|f| f.finding_id.as_str()).collect::<HashSet<_>>().len() != findings.len() {
        return Err("findingId values must be unique".into());
    }
    for (i, f) in findings.iter().enumerate() {
        if f.receipt.stage != f.source_role {
            return Err(format!("findings[{i}].sourceReceipt.stage={} must equal sourceRole={}", f.receipt.stage, f.source_role));
        }
        if f.receipt.stage_n != planner_stage_n {
            return Err(format!("findings[{i}].sourceReceipt.stageN={} must equal plannerStageN={planner_stage_n}", f.receipt.stage_n));
        }
    }
    let dispositions = match o.get("dispositions").and_then(Value::as_array) {
        Some(a) => a.iter().enumerate().map(|(i, v)| parse_disposition(v, i)).collect::<Res<Vec<_>>>()?,
        None => Vec::new(),
    };
    if dispositions.iter().map(|d| d.conflict_id.as_str()).collect::<HashSet<_>>().len() != dispositions.len() {
        return Err("disposition conflictId values must be unique".into());
    }
    let derived = detect(&findings);
    let conflicts = match o.get("conflicts").and_then(Value::as_array) {
        None => apply_dispositions(derived, &dispositions),
        Some(provided) => {
            let mut conflicts = Vec::new();
            for (i, entry) in provided.iter().enumerate() {
                let e = as_object(entry, &format!("conflicts[{i}]"))?;
                let id = non_empty(pick(e, "conflictId", "conflict_id"), &format!("conflicts[{i}].conflictId"))?;
                let found = derived.iter().find(|c| c.conflict_id == id).ok_or_else(|| format!("conflicts[{i}] {id} is not derived from findings"))?;
                conflicts.push(found.clone());
            }
            for d in &derived {
                if !conflicts.iter().any(|c| c.conflict_id == d.conflict_id) {
                    conflicts.push(d.clone());
                }
            }
            apply_dispositions(conflicts, &dispositions)
        }
    };
    join_gate(&conflicts, &dispositions)?;
    let doc = Document { planner_stage_n, findings, conflicts, dispositions };
    if let Some(p) = provenance {
        assert_provenance(&doc, p)?;
    }
    Ok(doc)
}

/// 원본 `assertDispositionProvenance`: 지적의 출처 영수증을 원장의 같은 회차 산출물과 맞춘다.
fn assert_provenance(doc: &Document, p: &Provenance) -> Res<()> {
    if doc.planner_stage_n != p.expected_stage_n {
        return Err(format!("disposition provenance: plannerStageN={} does not match CLI --stage_n={}", doc.planner_stage_n, p.expected_stage_n));
    }
    for (i, f) in doc.findings.iter().enumerate() {
        let r = &f.receipt;
        let field = format!("findings[{i}]");
        if r.stage != f.source_role {
            return Err(format!("{field}.sourceReceipt.stage={} must equal sourceRole={}", r.stage, f.source_role));
        }
        if r.stage_n != doc.planner_stage_n {
            return Err(format!("{field}.sourceReceipt.stageN={} must equal plannerStageN={} (same-pass join)", r.stage_n, doc.planner_stage_n));
        }
        let Some((path, sha)) = p.indexed.get(&(r.stage.clone(), r.stage_n)) else {
            return Err(format!("{field}.sourceReceipt: no persisted {} stage {} artifact in run index", r.stage, r.stage_n));
        };
        if *path != r.path {
            return Err(format!("{field}.sourceReceipt.path does not match indexed {} stage {} path", r.stage, r.stage_n));
        }
        if *sha != r.sha256 {
            return Err(format!("{field}.sourceReceipt.sha256 does not match indexed {} stage {} sha256", r.stage, r.stage_n));
        }
    }
    Ok(())
}

/// 원본 `serializeReviewConflictDocument`의 JSON 값.
fn to_value(doc: &Document, with_conflicts: bool) -> Value {
    let findings: Vec<Value> = doc.findings.iter().map(|f| {
        let mut m = json!({
            "findingId": f.finding_id, "targetId": f.target_id, "action": f.action, "severity": f.severity, "evidence": f.evidence, "sourceRole": f.source_role,
            "sourceReceipt": {"stage": f.receipt.stage, "stageN": f.receipt.stage_n, "path": f.receipt.path, "sha256": f.receipt.sha256},
        });
        if let (Some(owner), Some(o)) = (&f.proposed_owner, m.as_object_mut()) {
            o.insert("proposedOwner".into(), json!(owner));
        }
        m
    }).collect();
    let conflicts: Vec<Value> = doc.conflicts.iter().map(|c| json!({
        "conflictId": c.conflict_id, "targetId": c.target_id, "findingIds": c.finding_ids, "actions": c.actions, "sourceRoles": c.source_roles,
        "status": if c.dispositioned { "dispositioned" } else { "open" },
    })).collect();
    let dispositions: Vec<Value> = doc.dispositions.iter().map(|d| {
        let mut m = json!({"conflictId": d.conflict_id, "choice": d.choice, "rationale": d.rationale, "decisionOwner": d.decision_owner, "affectedSections": d.affected_sections});
        if let (Some(at), Some(o)) = (&d.dispositioned_at, m.as_object_mut()) {
            o.insert("dispositionedAt".into(), json!(at));
        }
        m
    }).collect();
    let mut out = json!({"schema": SCHEMA, "plannerStageN": doc.planner_stage_n, "findings": findings});
    if let Some(o) = out.as_object_mut() {
        if with_conflicts {
            o.insert("conflicts".into(), Value::Array(conflicts));
        }
        o.insert("dispositions".into(), Value::Array(dispositions));
    }
    out
}

pub(super) fn serialize(doc: &Document) -> String {
    format!("{}\n", serde_json::to_string_pretty(&to_value(doc, true)).unwrap_or_default())
}

/// 충돌 목록을 빼고 다시 읽는다(원본 `scrubDispositionDocument`의 마지막 재해석).
pub(super) fn reparse_without_conflicts(doc: &Document) -> Res<Document> {
    parse_value(&to_value(doc, false), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(id: &str, target: &str, action: &str, role: &str) -> Value {
        json!({"findingId": id, "targetId": target, "action": action, "severity": "block", "evidence": "e", "sourceRole": role,
            "sourceReceipt": {"stage": role, "stage_n": 3, "path": format!("/p/{role}"), "sha256": "s"}})
    }

    #[test]
    fn 다른_역할의_양립할_수_없는_동작만_충돌이고_처분이_있어야_통과한다() {
        let doc = json!({"schema": SCHEMA, "plannerStageN": 3, "findings": [finding("b", "t", "remove", "architect"), finding("a", "t", "add", "critic"), finding("c", "t", "clarify", "critic")]});
        let err = parse(&doc.to_string(), None).err().unwrap();
        assert_eq!(err, "Join blocked: 1 open conflict(s) lack disposition: conflict:t:a:b.");
        let mut ok = doc.clone();
        ok["dispositions"] = json!([{"conflictId": "conflict:t:a:b", "choice": "synthesize", "rationale": " r ", "decision_owner": "o", "affectedSections": ["s"]}]);
        let text = format!("```json\n{ok}\n```\n");
        let parsed = parse(&text, None).unwrap();
        let out = serialize(&parsed);
        assert!(out.contains("\"status\": \"dispositioned\""), "{out}");
        assert!(out.contains("\"rationale\": \"r\""));
        let mut orphan = ok.clone();
        orphan["dispositions"][0]["conflictId"] = json!("x");
        assert!(parse(&orphan.to_string(), None).err().unwrap().starts_with("Join blocked: 1 open conflict(s) lack"));
    }

    #[test]
    fn 출처_영수증은_원장과_같은_회차여야_한다() {
        let doc = json!({"schema": SCHEMA, "plannerStageN": 3, "findings": [finding("a", "t", "add", "critic")]}).to_string();
        let mut indexed = IndexedArtifacts::new();
        let p = Provenance { expected_stage_n: 4, indexed: &indexed };
        assert_eq!(parse(&doc, Some(&p)).err().unwrap(), "disposition provenance: plannerStageN=3 does not match CLI --stage_n=4");
        let p = Provenance { expected_stage_n: 3, indexed: &indexed };
        assert_eq!(parse(&doc, Some(&p)).err().unwrap(), "findings[0].sourceReceipt: no persisted critic stage 3 artifact in run index");
        indexed.insert(("critic".into(), 3), ("/p/critic".into(), "s".into()));
        let p = Provenance { expected_stage_n: 3, indexed: &indexed };
        assert!(parse(&doc, Some(&p)).is_ok());
    }

    #[test]
    fn 울타리_본문만_꺼낸다() {
        assert_eq!(fenced_body("```json\n{}\n```"), Some("{}"));
        assert_eq!(fenced_body("```  \n\n{}\n```  "), Some("{}"));
        assert_eq!(fenced_body("```{}```"), None);
    }
}
