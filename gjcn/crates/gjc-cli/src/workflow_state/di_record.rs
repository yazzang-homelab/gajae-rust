//! 심화 면접 라운드 기록기(원본 `gjc-runtime/deep-interview-recorder.ts`의 `appendOrMergeDeepInterviewRound`).
//!
//! `ask` 도구가 `deepInterview` 메타가 붙은 질문의 답을 받으면 그 답을 라운드 하나로 상태에 적는다.
//! - 라운드 정체는 `round_key`(`interview_id` + `round_id`, 없으면 `round` + 질문 id)다. 키마다 기록은 하나다:
//!   없으면 덧붙이고(`created`), 질문·답 해시가 같으면 아무것도 안 하고(`noop`), 다르면 바꾼다(`replaced`).
//! - 이미 채점된 답을 바꾸면 그 라운드가 세운 사실을 다툼으로 표시하고 모호도 하한을 다시 셈한다.
//! - Round 0 의도 계약 질문의 확인 답은 의도 계약을 잠근다(잠긴 계약은 바뀌지 않는다). 의도 검토 질문은 검토 기록을 쓴다.
//!
//! 해시는 원본과 같다: 글은 NFC로 맞추고, 질문 해시는 sha256 앞 32자, 답 해시는
//! `JSON.stringify({selected, custom})`의 sha256이다.
//!
//! 원본과 다른 점: 원본은 질문마다 답이 정해질 때 바로 적고, gjcn은 도구 결과가 정해진 뒤 질문 차례대로 적는다.
//! 앞 질문으로 돌아가 답을 바꾸면 원본은 `created` 뒤 `replaced`, gjcn은 마지막 답 하나만 `created`로 적는다(상태 리비전이 하나 적다).

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::{Store, di_stage, now_iso};

const SKILL: &str = "deep-interview";
const MAX_STRUCTURED_RESPONSE_LENGTH: usize = 100_000;
const MAX_USER_RESPONSE_LENGTH: usize = 10_000;
const INTENT_CATEGORIES: [&str; 4] = ["artifact", "surface", "integration", "constraint"];

/// `ask` 질문 하나의 답(원본 `DeepInterviewAnswerInput`에서 `ask`가 채우는 칸).
#[derive(Debug, Clone, Default)]
pub struct AnswerInput {
    pub round: f64,
    pub round_id: Option<String>,
    pub question_id: Option<String>,
    pub question_text: String,
    pub component: Option<String>,
    pub dimension: Option<String>,
    pub ambiguity: Option<Value>,
    pub selected_options: Vec<String>,
    pub custom_input: Option<String>,
    pub intent_contract: Option<Value>,
    pub intent_review: Option<Value>,
}

impl AnswerInput {
    /// `ask` 도구 인자의 `deepInterview` 메타와 답으로 입력을 만든다(원본 `#recordDeepInterviewRound`).
    pub fn from_meta(meta: &Value, question_id: &str, question_text: &str, selected: Vec<String>, custom: Option<String>) -> AnswerInput {
        let text = |k: &str| meta.get(k).and_then(Value::as_str).map(str::to_string);
        AnswerInput {
            round: meta.get("round").and_then(Value::as_f64).unwrap_or(f64::NAN),
            round_id: text("round_id"),
            question_id: Some(question_id.to_string()),
            question_text: question_text.to_string(),
            component: text("component"),
            dimension: text("dimension"),
            ambiguity: meta.get("ambiguity").filter(|v| v.is_number()).cloned(),
            selected_options: selected,
            custom_input: custom,
            intent_contract: meta.get("intent_contract").cloned(),
            intent_review: meta.get("intent_review").cloned(),
        }
    }

    /// 의도 계약·검토 질문은 기록 실패가 도구 실패가 된다(원본 `awaitDeepInterviewRecorderPersistence`의 `required`).
    pub fn required(&self) -> bool {
        self.intent_contract.is_some() || self.intent_review.is_some()
    }

    /// 원본 `JSON.stringify(input)`(정의되지 않은 칸은 빠진다).
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("round".into(), di_stage::num(self.round));
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        };
        put("round_id", self.round_id.clone().map(Value::from));
        put("questionId", self.question_id.clone().map(Value::from));
        put("questionText", Some(json!(self.question_text)));
        put("component", self.component.clone().map(Value::from));
        put("dimension", self.dimension.clone().map(Value::from));
        put("ambiguity", self.ambiguity.clone());
        put("selectedOptions", Some(json!(self.selected_options)));
        put("customInput", self.custom_input.clone().map(Value::from));
        put("intent_contract", self.intent_contract.clone());
        put("intent_review", self.intent_review.clone());
        Value::Object(m)
    }
}

/// 기록 결과(원본 `AppendOrMergeAction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Created,
    Noop,
    Replaced,
}

// ───────────────────────────── 해시·정체 ─────────────────────────────

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `canonicalizeDeepInterviewText`: NFC.
fn canonical(text: &str) -> String {
    text.nfc().collect()
}

/// 원본 `questionHash`.
fn question_hash(text: &str) -> String {
    sha256_hex(canonical(text).as_bytes())[..32].to_string()
}

/// 원본 `answerHash`.
pub(super) fn answer_hash(selected: &[String], custom: Option<&str>) -> String {
    let selected: Vec<String> = selected.iter().map(|s| canonical(s)).collect();
    let body = json!({"selected": selected, "custom": custom.map(canonical)});
    sha256_hex(serde_json::to_string(&body).unwrap_or_default().as_bytes())
}

/// JS `String(n)`.
fn js_number(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// 원본 `deriveRoundKey`.
fn round_key(interview_id: Option<&str>, input: &AnswerInput) -> String {
    let interview = interview_id.filter(|s| !s.trim().is_empty()).unwrap_or("nointerview");
    if let Some(rid) = input.round_id.as_deref().filter(|s| !s.trim().is_empty()) {
        return format!("{interview}::rid:{rid}");
    }
    format!("{interview}::r:{}::q:{}", js_number(input.round), input.question_id.as_deref().unwrap_or("noqid"))
}

/// 원본 `buildAnswerShell`(키 차례까지 같다).
fn answer_shell(input: &AnswerInput, interview_id: Option<&str>, custom: Option<&str>, now: &str) -> Map<String, Value> {
    let question_text = canonical(&input.question_text);
    let selected: Vec<String> = input.selected_options.iter().map(|s| canonical(s)).collect();
    let custom = custom.map(canonical);
    let mut m = Map::new();
    m.insert("round_key".into(), json!(round_key(interview_id, input)));
    if let Some(rid) = &input.round_id {
        m.insert("round_id".into(), json!(rid));
    }
    m.insert("round".into(), di_stage::num(input.round));
    if let Some(qid) = &input.question_id {
        m.insert("question_id".into(), json!(qid));
    }
    m.insert("question_hash".into(), json!(question_hash(&question_text)));
    m.insert("question_text".into(), json!(question_text));
    m.insert("answer_hash".into(), json!(answer_hash(&selected, custom.as_deref())));
    m.insert("selected_options".into(), json!(selected));
    if let Some(c) = &custom {
        m.insert("custom_input".into(), json!(c));
    }
    if let Some(c) = &input.component {
        m.insert("component".into(), json!(c));
    }
    if let Some(d) = &input.dimension {
        m.insert("dimension".into(), json!(d));
    }
    if let Some(a) = &input.ambiguity {
        m.insert("ambiguity_at_ask".into(), a.clone());
    }
    m.insert("lifecycle".into(), json!("answered"));
    m.insert("answered_at".into(), json!(now));
    // 원본 객체 리터럴 차례: question_text가 question_hash보다 앞이다.
    reorder(&mut m, &["round_key", "round_id", "round", "question_id", "question_text", "question_hash", "answer_hash", "selected_options", "custom_input", "component", "dimension", "ambiguity_at_ask", "lifecycle", "answered_at"]);
    m
}

fn reorder(m: &mut Map<String, Value>, order: &[&str]) {
    let mut out = Map::new();
    for k in order {
        if let Some(v) = m.shift_remove(*k) {
            out.insert((*k).to_string(), v);
        }
    }
    out.append(m);
    *m = out;
}

// ───────────────────────────── 의도 계약·검토 ─────────────────────────────

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 원본 `canonicalIntentItems`+`assertIntentItem`의 검사를 거친 정규 항목.
fn canonical_items(items: &[Value]) -> Result<Vec<Value>, String> {
    let mut canonical: Vec<(String, Value, String)> = Vec::with_capacity(items.len());
    for item in items {
        let m = item.as_object().ok_or("invalid intent item")?;
        let (Some(id), Some(statement)) = (m.get("id").and_then(Value::as_str), m.get("statement").and_then(Value::as_str)) else { return Err("invalid intent item".into()) };
        canonical.push((id.trim().to_string(), m.get("category").cloned().unwrap_or(Value::Null), statement.trim().to_string()));
    }
    canonical.sort_by(|a, b| super::maint::locale_cmp(&a.0, &b.0));
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(canonical.len());
    for (id, category, statement) in canonical {
        if !super::approval::intent_id_ok(&id) {
            return Err("invalid intent id".into());
        }
        if !category.as_str().filter(|c| INTENT_CATEGORIES.contains(c)).is_some_and(|c| id.starts_with(&format!("{c}:"))) {
            return Err("invalid intent category".into());
        }
        if statement.is_empty() || char_count(&statement) > 1000 {
            return Err(format!("intent item {id} requires a bounded statement"));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("duplicate intent id: {id}"));
        }
        out.push(json!({"id": id, "category": category, "statement": statement}));
    }
    Ok(out)
}

/// 원본 `createDeepInterviewIntentManifest`(확인 라운드는 늘 0).
fn create_manifest(items: &Value, answer: &str) -> Result<Value, String> {
    let items = items.as_array().filter(|a| !a.is_empty() && a.len() <= 64).ok_or("intent manifest requires bounded items")?;
    if !is_hex64(answer) {
        return Err("intent confirmation requires Round 0 canonical answer hash".into());
    }
    let canonical = canonical_items(items)?;
    let digest = sha256_hex(serde_json::to_string(&canonical).unwrap_or_default().as_bytes());
    Ok(json!({"version": 1, "items": canonical, "digest": digest, "confirmation_round": 0, "confirmation_answer_hash": answer, "confirmation_evidence": format!("answer_hash:{answer}")}))
}

/// 원본 `reviewDeepInterviewIntent`. `approval`은 승인 답의 (라운드, 답 해시)다.
fn review_intent(locked: &Value, observed_items: &Value, substitutions: &Value, approval: Option<(f64, &str)>) -> Result<Value, String> {
    super::approval::intent_manifest_check(locked)?;
    let locked_answer = locked.get("confirmation_answer_hash").and_then(Value::as_str).unwrap_or("");
    let observed = create_manifest(observed_items, locked_answer)?;
    let observed_ids: Vec<String> = observed["items"].as_array().into_iter().flatten().filter_map(|i| i.get("id")?.as_str().map(str::to_string)).collect();
    let mut removed: Vec<String> = locked["items"].as_array().into_iter().flatten().filter_map(|i| i.get("id")?.as_str()).filter(|id| !observed_ids.iter().any(|o| o == id)).map(str::to_string).collect();
    removed.sort();
    let subs = substitutions.as_array().ok_or("invalid intent substitutions")?;
    let sub_ids: BTreeSet<String> = subs.iter().map(|s| s.get("removed_id").map(Value::to_string).unwrap_or_default()).collect();
    if sub_ids.len() != subs.len() {
        return Err("duplicate intent substitution".into());
    }
    let mut redacted = Vec::with_capacity(subs.len());
    for sub in subs {
        let removed_id = sub.as_object().and_then(|m| m.get("removed_id")).and_then(Value::as_str).filter(|id| removed.iter().any(|r| r == id));
        let Some(removed_id) = removed_id else { return Err("substitution does not bind removed intent".into()) };
        let replacements = sub.get("replacement_ids").and_then(Value::as_array).filter(|a| !a.is_empty());
        let replacements: Option<Vec<&str>> = replacements.and_then(|a| a.iter().map(|v| v.as_str().filter(|id| observed_ids.iter().any(|o| o == id))).collect());
        let rationale = sub.get("rationale").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty());
        let raw_rationale = sub.get("rationale").and_then(Value::as_str).unwrap_or("");
        let (Some(replacements), Some(rationale)) = (replacements, rationale) else { return Err("invalid intent substitution".into()) };
        if char_count(raw_rationale) > 500 {
            return Err("invalid intent substitution".into());
        }
        let unique: BTreeSet<&str> = replacements.into_iter().collect();
        redacted.push(json!({"removed_id": removed_id, "replacement_ids": unique.into_iter().collect::<Vec<_>>(), "rationale": format!("sha256:{}", sha256_hex(rationale.as_bytes()))}));
    }
    let mut review = Map::new();
    match approval {
        Some((round, answer)) => {
            if removed.iter().any(|id| !subs.iter().any(|s| s.get("removed_id").and_then(Value::as_str) == Some(id))) {
                return Err("approved intent reduction requires every substitution".into());
            }
            if !(round.is_finite() && round.fract() == 0.0 && round > 0.0) || !is_hex64(answer) {
                return Err("approved intent reduction requires durable redacted answer evidence".into());
            }
            review.insert("status".into(), json!("approved"));
            review.insert("supporting_substitutions".into(), Value::Array(redacted));
            review.insert("approval_round".into(), di_stage::num(round));
            review.insert("answer_hash".into(), json!(answer));
            review.insert("user_answer_evidence".into(), json!(format!("answer_hash:{answer}")));
        }
        None => {
            review.insert("status".into(), json!("pending"));
            review.insert("supporting_substitutions".into(), Value::Array(redacted));
        }
    }
    let unique_ids: BTreeSet<&str> = observed_ids.iter().map(String::as_str).collect();
    review.insert("version".into(), json!(1));
    review.insert("locked_digest".into(), locked.get("digest").cloned().unwrap_or(Value::Null));
    review.insert("observed_digest".into(), json!(sha256_hex(serde_json::to_string(&unique_ids.into_iter().collect::<Vec<_>>()).unwrap_or_default().as_bytes())));
    review.insert("removed_locked_ids".into(), json!(removed));
    Ok(Value::Object(review))
}

/// 원본 `disputeFactsFromRetractedRound`: 그 라운드가 세운(아직 다툼·대체되지 않은) 사실을 다툼으로 표시한다.
fn dispute_facts(facts: &[Value], round: f64) -> (Vec<Value>, Vec<String>) {
    let mut ids = Vec::new();
    let next = facts
        .iter()
        .filter_map(Value::as_object)
        .map(|fact| {
            let mut fact = fact.clone();
            let same_round = fact.get("round").and_then(Value::as_f64) == Some(round);
            let superseded = fact.get("superseded_by").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
            if same_round && fact.get("disputed") != Some(&Value::Bool(true)) && !superseded {
                if let Some(id) = fact.get("id").and_then(Value::as_str) {
                    ids.push(id.to_string());
                }
                fact.insert("disputed".into(), json!(true));
            }
            Value::Object(fact)
        })
        .collect();
    (next, ids)
}

// ───────────────────────────── 기록 ─────────────────────────────

/// 원본 `syncDeepInterviewRecorderHud`: 적힌 상태로 HUD 캐시를 다시 맞춘다. `ask`가 기록이 끝날 때마다 한 번 더 부른다
/// (진행 항목은 이미 그 판이라 건너뛰지만 스냅숏은 다시 만든다).
pub fn sync_hud_from_persisted(store: &Store) {
    let Ok((value, _, true)) = di_stage::read_state(store) else { return };
    let persisted = di_stage::normalize(&value);
    di_stage::sync_hud(store, &persisted, &now_iso(), Some(state_revision(&persisted) + 1));
}

/// 원본 `existingStateRevision`.
fn state_revision(envelope: &Map<String, Value>) -> u64 {
    envelope.get("state_revision").and_then(Value::as_f64).filter(|f| f.is_finite()).map_or(0, |f| f as u64)
}

/// 원본 `appendOrMergeDeepInterviewRound`. 상태 파일 잠금 안에서 읽고 고쳐 적는다.
pub fn record_answer(store: &Store, input: &AnswerInput) -> Result<Action, String> {
    let serialized = serde_json::to_string(&input.to_json()).unwrap_or_default();
    if serialized.encode_utf16().count() > MAX_STRUCTURED_RESPONSE_LENGTH {
        return Err(format!("structured deep-interview response exceeds max length {MAX_STRUCTURED_RESPONSE_LENGTH}"));
    }
    if let Some(custom) = &input.custom_input
        && custom.nfc().count() > MAX_USER_RESPONSE_LENGTH
    {
        return Err(format!("user_response exceeds max length {MAX_USER_RESPONSE_LENGTH}"));
    }
    let path = store.mode_path(SKILL);
    let _lock = super::state_lock::hold(&path)?;
    let (value, _revision, _exists) = di_stage::read_state(store).map_err(|e| format!("deep-interview state at {} is corrupt or tampered ({e}); refusing to overwrite", path.display()))?;
    let mut envelope = di_stage::normalize(&value);
    if envelope.get("active") == Some(&Value::Bool(false)) {
        return Err("cannot record a deep-interview turn after handoff or completion".into());
    }
    let mut inner = envelope.get("state").and_then(Value::as_object).cloned().unwrap_or_default();
    if inner.get("crystal").and_then(Value::as_object).is_some_and(|c| c.get("lifecycle").and_then(Value::as_str) == Some("ready")) && inner.get("execution_approval").and_then(Value::as_str) == Some("approved") {
        return Err("cannot record a deep-interview turn after execution approval".into());
    }
    let interview_id = inner.get("interview_id").and_then(Value::as_str).map(str::to_string);
    let now = now_iso();
    let custom = if input.required() { None } else { input.custom_input.as_deref() };
    let shell = answer_shell(input, interview_id.as_deref(), custom, &now);
    let key = shell.get("round_key").cloned();
    let mut rounds: Vec<Value> = inner.get("rounds").and_then(Value::as_array).cloned().unwrap_or_default();
    let index = rounds.iter().position(|r| r.get("round_key") == key.as_ref());
    let prior = index.map(|i| rounds[i].clone());
    let action = match index {
        None => {
            rounds.push(Value::Object(shell.clone()));
            Action::Created
        }
        Some(i) if rounds[i].get("question_hash") == shell.get("question_hash") && rounds[i].get("answer_hash") == shell.get("answer_hash") => Action::Noop,
        Some(i) => {
            rounds[i] = Value::Object(shell.clone());
            Action::Replaced
        }
    };
    let answer = shell.get("answer_hash").and_then(Value::as_str).unwrap_or("").to_string();
    let single_choice = |options: Option<&Value>| input.selected_options.len() == 1 && options.and_then(Value::as_array).is_some_and(|o| o.iter().any(|v| v.as_str() == Some(input.selected_options[0].as_str())));
    let mut intent_changed = false;
    if let Some(contract) = &input.intent_contract {
        if input.round != 0.0 || input.component.as_deref() != Some("review-topology") || input.dimension.as_deref() != Some("topology") {
            return Err("intent contract requires Round 0 topology metadata".into());
        }
        if single_choice(contract.get("confirmation_options")) {
            let manifest = create_manifest(contract.get("items").unwrap_or(&Value::Null), &answer)?;
            match inner.get("intent_contract") {
                Some(existing) => {
                    super::approval::intent_manifest_check(existing)?;
                    if existing.get("digest") != manifest.get("digest") || existing.get("confirmation_answer_hash") != manifest.get("confirmation_answer_hash") {
                        return Err("locked intent contract cannot be replaced".into());
                    }
                }
                None => {
                    inner.insert("intent_contract".into(), manifest);
                    intent_changed = true;
                }
            }
        }
    }
    if let Some(review) = &input.intent_review {
        if input.round.is_nan() || input.round <= 0.0 {
            return Err("intent review requires a post-Round-0 answer".into());
        }
        let locked = inner.get("intent_contract").cloned().unwrap_or(Value::Null);
        super::approval::intent_manifest_check(&locked)?;
        let approval = single_choice(review.get("approval_options")).then_some((input.round, answer.as_str()));
        let written = review_intent(&locked, review.get("observed_items").unwrap_or(&Value::Null), review.get("supporting_substitutions").unwrap_or(&Value::Null), approval)?;
        inner.insert("intent_review".into(), written);
        intent_changed = true;
    }
    if action == Action::Noop && !intent_changed {
        // 원본 `repairRecorderHudFromPersisted`: 아무것도 안 적었으니 적힌 상태로 HUD만 맞춘다.
        if !value.is_empty() {
            let persisted = di_stage::normalize(&value);
            di_stage::sync_hud(store, &persisted, &now, Some(state_revision(&persisted) + 1));
        }
        return Ok(action);
    }
    inner.insert("rounds".into(), Value::Array(rounds));
    if action == Action::Replaced && prior.as_ref().and_then(|p| p.get("lifecycle")).and_then(Value::as_str) == Some("scored") {
        let facts: Vec<Value> = inner.get("established_facts").and_then(Value::as_array).cloned().unwrap_or_default();
        let (facts, disputed) = dispute_facts(&facts, input.round);
        if !disputed.is_empty() {
            inner.insert("established_facts".into(), Value::Array(facts));
            let (floor, disputed_count, unscored, ratio) = di_stage::ambiguity_floor(&inner);
            inner.insert("ambiguity_floor".into(), json!({"floor": di_stage::num(floor), "disputed_fact_count": disputed_count, "unscored_active_component_count": unscored, "auto_answer_ratio": di_stage::num(ratio)}));
            if let Some(current) = inner.get("current_ambiguity").and_then(Value::as_f64) {
                let effective = di_stage::clamp_reported(current, floor).unwrap_or_else(|| current.clamp(0.0, 1.0));
                inner.insert("current_ambiguity".into(), di_stage::num(effective));
            }
        }
    }
    envelope.insert("state".into(), Value::Object(inner));
    // 원본 `persistEnvelope`: 정규화한 봉투에 `updated_at`을 달고, 새 파일이면 필수 칸을 채운다.
    let expected = state_revision(&envelope);
    let mut payload = di_stage::normalize(&envelope);
    payload.insert("updated_at".into(), json!(now));
    for (k, v) in [("skill", json!(SKILL)), ("version", json!(2)), ("active", json!(true)), ("current_phase", json!("interviewing"))] {
        if payload.get(k).is_none_or(Value::is_null) {
            payload.insert(k.into(), v);
        }
    }
    let written = di_stage::write_state(store, payload, expected, "gjc deep-interview record-answer", &now)?;
    di_stage::touch_activity(store, Some(&path), "deep-interview-recorder");
    // 원본 `syncRecorderHud`: 메모리 봉투(갱신된 리비전) 기준이라 `sourceRevision`은 새 리비전 + 1이다.
    envelope.insert("state_revision".into(), json!(written));
    di_stage::sync_hud(store, &envelope, &now, Some(written + 1));
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(dir: &std::path::Path, state: Value) -> Store {
        let store = Store::new(dir, "s-1");
        std::fs::create_dir_all(store.mode_path(SKILL).parent().unwrap()).unwrap();
        let envelope = json!({"skill": SKILL, "version": 2, "active": true, "current_phase": "interviewing", "state_revision": 3, "state": state});
        std::fs::write(store.mode_path(SKILL), serde_json::to_string(&envelope).unwrap()).unwrap();
        store
    }

    fn read(store: &Store) -> Value {
        serde_json::from_str(&std::fs::read_to_string(store.mode_path(SKILL)).unwrap()).unwrap()
    }

    fn input(round: f64, selected: &[&str], custom: Option<&str>) -> AnswerInput {
        AnswerInput { round, question_id: Some("q1".into()), question_text: "무엇을 만드나요?".into(), component: Some("core".into()), dimension: Some("goal".into()), selected_options: selected.iter().map(|s| (*s).into()).collect(), custom_input: custom.map(str::to_string), ..AnswerInput::default() }
    }

    #[test]
    fn 해시와_라운드_키는_원본_형식이다() {
        // 원본 값: questionHash("무엇") / answerHash(["가"], undefined) / answerHash([], "x").
        assert_eq!(question_hash("a"), sha256_hex(b"a")[..32]);
        assert_eq!(answer_hash(&["가".into()], None), sha256_hex(r#"{"selected":["가"],"custom":null}"#.as_bytes()));
        assert_eq!(answer_hash(&[], Some("x")), sha256_hex(br#"{"selected":[],"custom":"x"}"#));
        // NFD 한글은 NFC와 같은 해시다.
        assert_eq!(question_hash("\u{1100}\u{1161}"), question_hash("가"));
        let mut i = input(2.0, &[], None);
        assert_eq!(round_key(Some("iv"), &i), "iv::r:2::q:q1");
        i.round_id = Some("r-9".into());
        assert_eq!(round_key(None, &i), "nointerview::rid:r-9");
    }

    #[test]
    fn 같은_답은_그대로_다른_답은_바꾸고_채점된_답을_바꾸면_사실이_다툼이_된다() {
        let dir = tempfile::tempdir().unwrap();
        let store = seed(dir.path(), json!({"interview_id": "iv", "rounds": [], "established_facts": [{"id": "f1", "round": 1, "statement": "s"}], "current_ambiguity": 0.05}));
        assert_eq!(record_answer(&store, &input(1.0, &["가"], None)).unwrap(), Action::Created);
        let v = read(&store);
        assert_eq!(v["state_revision"], 4);
        let r = &v["state"]["rounds"][0];
        assert_eq!(r["round_key"], "iv::r:1::q:q1");
        assert_eq!(r["lifecycle"], "answered");
        assert_eq!(r["receipt"], Value::Null);
        assert_eq!(v["receipt"]["command"], "gjc deep-interview record-answer");
        let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["round_key", "round", "question_id", "question_text", "question_hash", "answer_hash", "selected_options", "component", "dimension", "lifecycle", "answered_at"]);
        assert_eq!(record_answer(&store, &input(1.0, &["가"], None)).unwrap(), Action::Noop);
        assert_eq!(read(&store)["state_revision"], 4);
        // 채점된 것으로 바꿔 두고 다른 답을 적으면 바뀌고, 그 라운드의 사실이 다툼이 되어 하한이 오른다.
        let mut v = read(&store);
        v["state"]["rounds"][0]["lifecycle"] = json!("scored");
        std::fs::write(store.mode_path(SKILL), serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(record_answer(&store, &input(1.0, &["나"], None)).unwrap(), Action::Replaced);
        let v = read(&store);
        assert_eq!(v["state"]["established_facts"][0]["disputed"], true);
        assert_eq!(v["state"]["ambiguity_floor"]["floor"], json!(0.1));
        assert_eq!(v["state"]["current_ambiguity"], json!(0.1));
        assert_eq!(v["state"]["rounds"][0]["lifecycle"], "answered");
    }

    #[test]
    fn 의도_계약_확인은_계약을_잠그고_검토는_승인을_남긴다() {
        let dir = tempfile::tempdir().unwrap();
        let store = seed(dir.path(), json!({"rounds": []}));
        let items = json!([{"id": "artifact:cli", "category": "artifact", "statement": " CLI를 만든다 "}, {"id": "surface:web", "category": "surface", "statement": "웹"}]);
        let mut i = input(0.0, &["맞다"], Some("무시"));
        i.component = Some("review-topology".into());
        i.dimension = Some("topology".into());
        i.intent_contract = Some(json!({"items": items, "confirmation_options": ["맞다"]}));
        record_answer(&store, &i).unwrap();
        let v = read(&store);
        let contract = &v["state"]["intent_contract"];
        assert!(super::super::approval::intent_manifest_valid(contract));
        assert_eq!(contract["items"][0]["statement"], "CLI를 만든다");
        // 의도 질문의 직접 입력은 라운드에 남기지 않는다.
        assert!(v["state"]["rounds"][0].get("custom_input").is_none());
        // 잠긴 계약과 다른 확인은 거절된다.
        i.intent_contract = Some(json!({"items": [items[0].clone()], "confirmation_options": ["맞다"]}));
        i.question_id = Some("q2".into());
        assert_eq!(record_answer(&store, &i).unwrap_err(), "locked intent contract cannot be replaced");
        // Round 0이 아닌 의도 계약은 거절된다.
        i.round = 1.0;
        assert_eq!(record_answer(&store, &i).unwrap_err(), "intent contract requires Round 0 topology metadata");
        // 검토: 빠진 항목을 대체로 묶고 승인하면 승인 증거가 남는다.
        let mut r = input(2.0, &["승인"], None);
        r.intent_review = Some(json!({"observed_items": [items[0].clone(), {"id": "integration:api", "category": "integration", "statement": "API"}], "supporting_substitutions": [{"removed_id": "surface:web", "replacement_ids": ["integration:api"], "rationale": " 웹 대신 API "}], "approval_options": ["승인"]}));
        record_answer(&store, &r).unwrap();
        let review = read(&store)["state"]["intent_review"].clone();
        let keys: Vec<&str> = review.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["status", "supporting_substitutions", "approval_round", "answer_hash", "user_answer_evidence", "version", "locked_digest", "observed_digest", "removed_locked_ids"]);
        assert_eq!(review["status"], "approved");
        assert_eq!(review["removed_locked_ids"], json!(["surface:web"]));
        assert_eq!(review["supporting_substitutions"][0]["rationale"], format!("sha256:{}", sha256_hex("웹 대신 API".as_bytes())));
        assert_eq!(review["user_answer_evidence"], format!("answer_hash:{}", review["answer_hash"].as_str().unwrap()));
    }

    #[test]
    fn 끝났거나_실행_승인된_면접에는_적지_않는다() {
        let dir = tempfile::tempdir().unwrap();
        let store = seed(dir.path(), json!({"crystal": {"lifecycle": "ready"}, "execution_approval": "approved"}));
        assert_eq!(record_answer(&store, &input(1.0, &["가"], None)).unwrap_err(), "cannot record a deep-interview turn after execution approval");
        let mut v = read(&store);
        v["active"] = json!(false);
        std::fs::write(store.mode_path(SKILL), serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(record_answer(&store, &input(1.0, &["가"], None)).unwrap_err(), "cannot record a deep-interview turn after handoff or completion");
    }
}
