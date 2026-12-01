//! 결정화 본체: 원본 `deep-interview-crystallize.ts`의 `crystallizeDeepInterview`·`crystalMarkdown`·
//! `crystalSnapshotDigest`와 그 검증(`validateSnapshot`·`validateItems`·`validateResolutionAnchors`·
//! `validateRemovalAnchors`·`validateStoredRemovalAnchors`·`validateRemovedIds`·`requirementBearingClauses`).
//!
//! 오류는 원본 `Error` 문구 그대로 돌려준다(명령은 종료 코드 1로 낸다).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::di_crystal_text::{
    CONFLICT_STATUS_TERMS, RESOLUTION_GENERIC_TERMS, SEMANTIC_EVIDENCE_TERMS, Terms, anchored_clause, anchored_text_span, authored_text_spans, case_sensitive_identifier_terms, code_points, contains_non_text_marker, evidence_terms, f_split, fre,
    has_cjk_topic_overlap, has_later_superseding_correction, has_verbatim_token_boundaries, in_list, is_context_free_acknowledgement, is_unsafe_confirmed_statement, js_trim, locale_compare, nfc, preserves_evidence_order, quantitative_evidence_sequence,
    quantitative_evidence_terms, re, semantic_profile, topic_terms,
};

const MAX_MESSAGES: usize = 200;
const MAX_ITEMS: usize = 128;
const MAX_TEXT: usize = 10_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub(super) const ITEM_KINDS: [&str; 5] = ["goal", "constraint", "decision", "acceptance_criterion", "non_goal"];
pub(super) const CLASSIFICATIONS: [&str; 3] = ["confirmed", "inferred", "disputed"];
pub(super) const ROLES: [&str; 6] = ["user", "assistant", "system", "tool", "toolResult", "developer"];

type R<T> = Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Message {
    pub index: u64,
    pub role: String,
    pub content: String,
}

impl Message {
    pub(super) fn to_value(&self) -> Value {
        json!({"index": self.index, "role": self.role, "content": self.content})
    }
}

#[derive(Clone, Debug)]
pub(super) struct Snapshot {
    pub revision: u64,
    pub start: u64,
    pub end: u64,
    pub digest: String,
    pub messages: Vec<Message>,
}

impl Snapshot {
    fn message(&self, index: u64) -> Option<&Message> {
        self.messages.iter().find(|m| m.index == index)
    }
}

#[derive(Clone, Debug)]
struct Item {
    id: String,
    kind: String,
    classification: String,
    statement: String,
    anchor: Option<(u64, String)>,
}

impl Item {
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("kind".into(), json!(self.kind));
        m.insert("classification".into(), json!(self.classification));
        m.insert("statement".into(), json!(self.statement));
        if let Some((index, quote)) = &self.anchor {
            m.insert("anchor".into(), json!({"message_index": index, "quote": quote}));
        }
        Value::Object(m)
    }
    fn confirmed(&self) -> bool {
        self.classification == "confirmed"
    }
}

/// 원본 `sameIntent`(근거는 보지 않는다).
fn same_intent(left: &Item, right: &Item) -> bool {
    left.id == right.id && left.kind == right.kind && left.statement == right.statement && left.classification == right.classification
}

#[derive(Clone, Debug)]
struct Anchor {
    item: String,
    message_index: u64,
    quote: String,
    resolution: String,
}

impl Anchor {
    fn to_value(&self) -> Value {
        json!({"item": self.item, "message_index": self.message_index, "quote": self.quote, "resolution": self.resolution})
    }
}

fn is_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// JS 안전 정수(`Number.isSafeInteger`)이고 0 이상인 값.
pub(super) fn safe_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64).filter(|n| *n <= MAX_SAFE_INTEGER)
}

/// 원본 `text`: 비지 않은 글(NFC·앞뒤 공백 제거)이고 `max` 글자 이하.
fn text(value: Option<&Value>, name: &str, max: usize) -> R<String> {
    let Some(s) = value.and_then(Value::as_str).filter(|s| !js_trim(s).is_empty()) else { return Err(format!("{name} must be non-empty text")) };
    let result = js_trim(&nfc(s)).to_string();
    if code_points(&result) > max {
        return Err(format!("{name} exceeds max length {max}"));
    }
    Ok(result)
}

fn snapshot_text(value: Option<&Value>, name: &str) -> R<String> {
    let Some(s) = value.and_then(Value::as_str) else { return Err(format!("{name} must be text")) };
    let result = js_trim(&nfc(s)).to_string();
    if code_points(&result) > MAX_TEXT {
        return Err(format!("{name} exceeds max length {MAX_TEXT}"));
    }
    Ok(result)
}

fn integer(value: Option<&Value>, name: &str) -> R<u64> {
    safe_u64(value).ok_or_else(|| format!("{name} must be a non-negative integer"))
}

fn is_item_id(id: &str) -> bool {
    re!(r"^[A-Za-z0-9][A-Za-z0-9._:-]*$").is_match(id)
}

fn is_hex64(s: &str) -> bool {
    re!(r"^[a-f0-9]{64}$").is_match(s)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `crystalSnapshotDigest`.
pub(super) fn snapshot_digest(revision: u64, start: u64, end: u64, messages: &[Message]) -> String {
    let messages: Vec<Value> = messages.iter().map(|m| json!({"index": m.index, "role": m.role, "content": js_trim(&nfc(&m.content))})).collect();
    let body = json!({"revision": revision, "start": start, "end": end, "messages": messages});
    sha256_hex(serde_json::to_string(&body).unwrap_or_default().as_bytes())
}

/// 원본 `validateSnapshot`.
fn validate_snapshot(value: Option<&Value>) -> R<Snapshot> {
    let Some(o) = is_record(value) else { return Err("crystallize snapshot is required".into()) };
    let revision = integer(o.get("revision"), "snapshot.revision")?;
    let start = integer(o.get("start"), "snapshot.start")?;
    let end = integer(o.get("end"), "snapshot.end")?;
    if end < start {
        return Err("snapshot.end must be >= snapshot.start".into());
    }
    let Some(raw) = o.get("messages").and_then(Value::as_array).filter(|a| a.len() <= MAX_MESSAGES) else { return Err("snapshot.messages must be bounded".into()) };
    let mut messages = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let Some(e) = entry.as_object() else { return Err(format!("snapshot.messages[{index}] is invalid")) };
        let message_index = integer(e.get("index"), &format!("snapshot.messages[{index}].index"))?;
        if message_index < start || message_index > end {
            return Err("snapshot message is outside its declared range".into());
        }
        let Some(role) = e.get("role").and_then(Value::as_str).filter(|r| ROLES.contains(r)) else { return Err("snapshot message role is invalid".into()) };
        let content = snapshot_text(e.get("content"), &format!("snapshot.messages[{index}].content"))?;
        messages.push(Message { index: message_index, role: role.to_string(), content });
    }
    if messages.windows(2).any(|w| w[1].index <= w[0].index) {
        return Err("snapshot messages must be ordered and unique".into());
    }
    if end - start + 1 > MAX_MESSAGES as u64 {
        return Err("snapshot range is too large".into());
    }
    if messages.len() as u64 != end - start + 1 || messages.iter().enumerate().any(|(i, m)| m.index != start + i as u64) {
        return Err("snapshot messages must cover the declared range".into());
    }
    let digest = text(o.get("digest"), "snapshot.digest", 64)?;
    if !is_hex64(&digest) || digest != snapshot_digest(revision, start, end, &messages) {
        return Err("snapshot digest mismatch".into());
    }
    Ok(Snapshot { revision, start, end, digest, messages })
}

/// 원본 `validateItems`(`snapshot`이 있으면 확정 항목의 근거 인용을 대화와 맞대어 본다).
fn validate_items(value: Option<&Value>, snapshot: Option<&Snapshot>) -> R<Vec<Item>> {
    let Some(raw) = value.and_then(Value::as_array).filter(|a| a.len() <= MAX_ITEMS) else { return Err("crystallize items must be a bounded array".into()) };
    let mut ids: Vec<String> = Vec::new();
    let mut out = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let Some(e) = entry.as_object() else { return Err(format!("crystallize item {index} is invalid")) };
        let id = text(e.get("id"), &format!("items[{index}].id"), 128)?;
        if !is_item_id(&id) {
            return Err(format!("items[{index}].id is invalid"));
        }
        if ids.contains(&id) {
            return Err(format!("duplicate crystallize item: {id}"));
        }
        ids.push(id.clone());
        let Some(kind) = e.get("kind").and_then(Value::as_str).filter(|k| ITEM_KINDS.contains(k)) else { return Err(format!("items[{index}].kind is invalid")) };
        let Some(classification) = e.get("classification").and_then(Value::as_str).filter(|c| CLASSIFICATIONS.contains(c)) else { return Err(format!("items[{index}].classification is invalid")) };
        let mut item = Item { id: id.clone(), kind: kind.into(), classification: classification.into(), statement: text(e.get("statement"), &format!("items[{index}].statement"), MAX_TEXT)?, anchor: None };
        if item.confirmed() {
            let Some(anchor) = is_record(e.get("anchor")) else { return Err(format!("confirmed item {id} requires a verbatim anchor")) };
            let message_index = integer(anchor.get("message_index"), &format!("items[{index}].anchor.message_index"))?;
            let quote = text(anchor.get("quote"), &format!("items[{index}].anchor.quote"), MAX_TEXT)?;
            item.anchor = Some((message_index, quote));
            if let Some(snapshot) = snapshot {
                check_confirmed_anchor(&item, snapshot)?;
            }
        }
        out.push(item);
    }
    Ok(out)
}

/// `validateItems`의 확정 항목 근거 검사(보수적 도출).
fn check_confirmed_anchor(item: &Item, snapshot: &Snapshot) -> R<()> {
    let (index, quote) = item.anchor.as_ref().expect("확정 항목 근거");
    let Some(message) = snapshot.message(*index) else { return Err(format!("confirmed item {} anchor message {index} is missing", item.id)) };
    let statement_terms = evidence_terms(&item.statement);
    let quote_terms = evidence_terms(quote);
    let statement_quantitative = quantitative_evidence_terms(&item.statement);
    let quote_quantitative = quantitative_evidence_terms(quote);
    let statement_identifiers = case_sensitive_identifier_terms(&item.statement);
    let quote_identifiers = case_sensitive_identifier_terms(quote);
    let statement_semantics = semantic_profile(&item.statement);
    let full_anchor_clause = anchored_clause(&message.content, quote);
    let quote_semantics = semantic_profile(&full_anchor_clause);
    let authenticated_non_goal = item.kind != "non_goal" || quote_semantics.negative || re!(r"\b(?:non[- ]?goal|out\s+of\s+scope|excluded?|do\s+not|don't|dont|won't|will\s+not|must\s+not)\b", i).is_match(quote);
    let quote_clauses: Vec<&str> = f_split(fre!(r"(?:[!?。！？;]|\.(?=\s|$)|\n)+\s*"), &full_anchor_clause).into_iter().filter(|c| !c.is_empty()).collect();
    let partial_multi_directive = full_anchor_clause != js_trim(quote) && (quote_clauses.len() > 1 || re!(r":|\b(?:and|plus|as\s+well\s+as)\b", i).is_match(&full_anchor_clause));
    let mixed_polarity = quote_clauses.len() > 1 && {
        let polarities: Vec<bool> = quote_clauses.iter().map(|c| semantic_profile(c).negative).collect();
        polarities.iter().any(|p| *p != polarities[0])
    };
    let failed = message.role != "user"
        || contains_non_text_marker(quote)
        || !message.content.contains(quote.as_str())
        || !has_verbatim_token_boundaries(&message.content, quote)
        || has_later_superseding_correction(&message.content, quote, &item.statement)
        || quote_terms.is_empty()
        || is_context_free_acknowledgement(&item.statement)
        || is_context_free_acknowledgement(quote)
        || statement_terms.is_empty()
        || !statement_terms.all_in(&quote_terms)
        || !quote_terms.all_in(&statement_terms)
        || !statement_quantitative.same_set(&quote_quantitative)
        || !statement_identifiers.same_set(&quote_identifiers)
        || (!statement_quantitative.is_empty() && quantitative_evidence_sequence(&item.statement) != quantitative_evidence_sequence(quote))
        || mixed_polarity
        || partial_multi_directive
        || !authenticated_non_goal
        || !preserves_evidence_order(&item.statement, quote)
        || is_unsafe_confirmed_statement(&statement_semantics)
        || statement_semantics != quote_semantics;
    if failed {
        return Err(format!("confirmed item {} has no statement-bound verbatim user anchor (conservative derivation failed)", item.id));
    }
    Ok(())
}

/// 원본 `normalizedGaps`(오류 이름은 늘 `open_gaps`).
fn normalized_gaps(value: Option<&Value>) -> R<Vec<String>> {
    let Some(v) = value else { return Ok(Vec::new()) };
    let Some(raw) = v.as_array().filter(|a| a.len() <= 16) else { return Err("open_gaps must be a bounded array".into()) };
    raw.iter().enumerate().map(|(i, gap)| text(Some(gap), &format!("open_gaps[{i}]"), 500)).collect()
}

/// 원본 `hasConcreteResolutionValue`.
fn has_concrete_resolution_value(value: &str, item: &str, conflict: bool) -> bool {
    let item_terms = evidence_terms(item);
    let new_terms = evidence_terms(value).iter().filter(|t| !item_terms.has(t) && !in_list(SEMANTIC_EVIDENCE_TERMS, t) && !in_list(RESOLUTION_GENERIC_TERMS, t) && !(conflict && in_list(CONFLICT_STATUS_TERMS, t))).count();
    new_terms > 0 || re!(r"\b(?:yes|no|on|off|true|false|enabled|disabled)\b", i).is_match(value) || re!(r"(?:예|네|아니요|아니|是|否|はい|いいえ)").is_match(value) || re!(r"\d").is_match(value)
}

/// 원본 `isUnsafeResolution`.
fn is_unsafe_resolution(value: &str, item: &str, conflict: bool) -> bool {
    let profile = semantic_profile(value);
    let standalone_binary = re!(r"^(?:yes|no|true|false|enabled|disabled|예|네|아니요|아니|是|否|はい|いいえ)[.!。！？]?$", i).is_match(js_trim(value));
    let item_terms = topic_terms(item, conflict);
    let value_terms = evidence_terms(value);
    let statement_bound_negative = profile.negative
        && !item_terms.is_empty()
        && item_terms.all_in(&value_terms)
        && re!(r"\b(?:should|must|will|is|are)\s+not\s+(?:be\s+)?(?:enabled|disabled|allowed|permitted|required|needed|used|supported)\b", i).is_match(value);
    (profile.negative && !standalone_binary && !statement_bound_negative)
        || re!(r"\b(?:different\s+from|other\s+than|not\s+equal\s+to|anything\s+but|except\s+for)\b", i).is_match(value)
        || ((re!(r"\b(?:less\s+than|greater\s+than|at\s+most|at\s+least|no\s+more\s+than|no\s+less\s+than|under|over|below|above)\b", i).is_match(value) || re!(r"(?:<=|>=|<|>)").is_match(value)) && !re!(r"[0-9]").is_match(value))
        || profile.interrogative
        || profile.conditional
        || profile.hedged
        || profile.alternative
        || profile.contradictory
        || profile.refusal
        || profile.unresolved
}

/// 원본 `validateResolutionAnchors`.
fn validate_resolution_anchors(resolutions: &[String], value: Option<&Value>, snapshot: &Snapshot, field: &str, after_index: i64) -> R<Vec<Anchor>> {
    if resolutions.is_empty() && value.is_none() {
        return Ok(Vec::new());
    }
    let Some(raw) = value.and_then(Value::as_array).filter(|a| a.len() == resolutions.len()) else { return Err(format!("{field} must contain one anchor per resolution")) };
    let mut seen: Vec<String> = Vec::new();
    let mut anchors = Vec::new();
    for (index, entry) in raw.iter().enumerate() {
        let Some(e) = entry.as_object() else { return Err(format!("{field}[{index}] must be an object")) };
        let item = text(e.get("item"), &format!("{field}[{index}].item"), 500)?;
        let message_index = integer(e.get("message_index"), &format!("{field}[{index}].message_index"))?;
        let quote = text(e.get("quote"), &format!("{field}[{index}].quote"), 500)?;
        let resolution = text(e.get("resolution"), &format!("{field}[{index}].resolution"), 500)?;
        let message = snapshot.message(message_index);
        let conflict = field == "resolved_conflict_anchors";
        let item_terms = topic_terms(&item, conflict);
        let resolution_terms = evidence_terms(&resolution);
        let concise_boolean = re!(r"^(?:yes|no|true|false)[.!]?$", i).is_match(js_trim(&resolution)) && re!(r"^(?:should|is|are|can|could|do|does|did|will|would)\b", i).is_match(js_trim(&item));
        let concise_state = re!(r"^(?:on|off)[.!]?$", i).is_match(js_trim(&resolution)) && re!(r"\b(?:enabled|disabled|enable|disable|state|toggle)\b", i).is_match(&item);
        let addresses_item = (!item_terms.is_empty() && item_terms.all_in(&resolution_terms)) || has_cjk_topic_overlap(&item, &resolution) || (resolutions.len() == 1 && (concise_boolean || concise_state));
        let concrete = has_concrete_resolution_value(&resolution, &item, conflict);
        let unsafe_resolution = is_unsafe_resolution(&resolution, &item, conflict)
            || is_unsafe_resolution(&quote, &item, conflict)
            || message.is_none_or(|m| is_unsafe_resolution(&anchored_clause(&m.content, &quote), &item, conflict))
            || message.is_none_or(|m| is_unsafe_resolution(&anchored_clause(&m.content, &resolution), &item, conflict));
        let fresh = resolutions.contains(&item)
            && !seen.contains(&item)
            && message_index as i64 > after_index
            && message.is_some_and(|m| {
                m.role == "user"
                    && !contains_non_text_marker(&quote)
                    && !contains_non_text_marker(&resolution)
                    && m.content.contains(quote.as_str())
                    && anchored_text_span(&m.content, &quote).is_some_and(|span| span.contains(resolution.as_str()))
                    && has_verbatim_token_boundaries(&m.content, &quote)
                    && has_verbatim_token_boundaries(&m.content, &resolution)
                    && !has_later_superseding_correction(&m.content, &quote, &resolution)
                    && !has_later_superseding_correction(&m.content, &resolution, &resolution)
            })
            && !unsafe_resolution
            && resolution != item;
        if !fresh {
            return Err(format!("{field}[{index}] has no fresh verbatim user anchor"));
        }
        if !addresses_item {
            return Err(format!("{field}[{index}] has no relevant verbatim user anchor"));
        }
        if !concrete {
            return Err(format!("{field}[{index}] has no fresh verbatim user anchor"));
        }
        seen.push(item.clone());
        anchors.push(Anchor { item, message_index, quote, resolution });
    }
    Ok(anchors)
}

fn has_removal_flags(p: &super::di_crystal_text::Profile, explicit_negated_removal: bool) -> bool {
    (p.negative && !explicit_negated_removal) || p.interrogative || p.conditional || p.hedged || p.refusal || p.alternative || p.contradictory || p.unresolved
}

/// 원본 `validateRemovalAnchors`.
fn validate_removal_anchors(value: Option<&Value>, requested: &[String], prior_pending: &[String], prior_items: &[Item], snapshot: &Snapshot, after_index: i64) -> R<Vec<Anchor>> {
    let mut removal_ids: Vec<String> = requested.iter().chain(prior_pending).cloned().collect();
    removal_ids.sort();
    removal_ids.dedup();
    let Some(value) = value else { return Ok(Vec::new()) };
    let Some(raw) = value.as_array().filter(|a| a.len() <= removal_ids.len()) else { return Err("removed_item_anchors must contain one anchor per resolved removal".into()) };
    let mut seen: Vec<String> = Vec::new();
    let mut anchors = Vec::new();
    for (index, entry) in raw.iter().enumerate() {
        let Some(e) = entry.as_object() else { return Err(format!("removed_item_anchors[{index}] must be an object")) };
        let item_id = text(e.get("item"), &format!("removed_item_anchors[{index}].item"), 128)?;
        if !removal_ids.contains(&item_id) || seen.contains(&item_id) {
            return Err(format!("removed_item_anchors[{index}] does not identify a pending removal"));
        }
        let Some(previous) = prior_items.iter().find(|i| i.id == item_id) else { return Err(format!("removed_item_anchors[{index}] references unknown prior material")) };
        let message_index = integer(e.get("message_index"), &format!("removed_item_anchors[{index}].message_index"))?;
        let quote = text(e.get("quote"), &format!("removed_item_anchors[{index}].quote"), 500)?;
        let resolution = text(e.get("resolution"), &format!("removed_item_anchors[{index}].resolution"), 500)?;
        let message = snapshot.message(message_index);
        let statement_terms = topic_terms(&previous.statement, false);
        let resolution_terms = evidence_terms(&resolution);
        let references_statement = !statement_terms.is_empty() && statement_terms.all_in(&resolution_terms);
        let removal_language = re!(r"\b(?:remove|drop|delete|discard|omit|exclude|retire|cancel|stop|no\s+longer|do\s+not\s+need|don't\s+need|not\s+needed)\b", i).is_match(&resolution)
            || re!(r"(?:삭제|제거|버리|제외|취소|중단|더\s+이상\s+필요\s+없|없애|削除|取り除|除外|破棄|取り消|停止|不要|删除|移除|去掉|丢弃|丟棄|排除|取消|停止|不再需要)").is_match(&resolution);
        let explicit_negated_removal = re!(r"\b(?:no\s+longer|do\s+not\s+need|don't\s+need|not\s+needed)\b", i).is_match(&resolution) || re!(r"(?:더\s+이상\s+필요\s+없|不要|不再需要)").is_match(&resolution);
        let competing_keep = |text: &str| -> bool {
            re!(r"[.!?。！？;\n]+").split(text).any(|clause| {
                let directive = re!(r"\b(?:do\s+not|don['’]t|never)\s+(?:remove|drop|delete|discard|omit|exclude|retire|cancel|stop)\b", i).is_match(clause)
                    || re!(r"\b(?:keep|retain|restore|preserve|maintain)\b", i).is_match(clause)
                    || re!(r"(?:삭제|제거|제외|취소|중단)(?:하지\s*마|하지\s*않)|(?:유지|보존|복원|保持|保留|恢复|恢復|復元)").is_match(clause);
                if !directive {
                    return false;
                }
                if re!(r"\b(?:it|this|that|them|these|those)\b", i).is_match(clause) {
                    return true;
                }
                statement_terms.any_in(&evidence_terms(clause)) || has_cjk_topic_overlap(&previous.statement, clause)
            })
        };
        let competing = competing_keep(&resolution) || competing_keep(&quote) || competing_keep(message.map_or("", |m| m.content.as_str()));
        let failed = match message {
            Some(m) if m.role == "user" => {
                message_index as i64 <= after_index
                    || contains_non_text_marker(&quote)
                    || contains_non_text_marker(&resolution)
                    || !m.content.contains(quote.as_str())
                    || anchored_text_span(&m.content, &quote).is_none_or(|span| !span.contains(resolution.as_str()))
                    || !has_verbatim_token_boundaries(&m.content, &quote)
                    || !has_verbatim_token_boundaries(&m.content, &resolution)
                    || resolution == previous.statement
                    || !removal_language
                    || competing
                    || !references_statement
                    || has_removal_flags(&semantic_profile(&resolution), explicit_negated_removal)
                    || has_removal_flags(&semantic_profile(&quote), explicit_negated_removal)
                    || has_removal_flags(&semantic_profile(&anchored_clause(&m.content, &quote)), explicit_negated_removal)
            }
            _ => true,
        };
        if failed {
            return Err(format!("removed_item_anchors[{index}] has no fresh statement-bound user removal evidence"));
        }
        seen.push(item_id.clone());
        anchors.push(Anchor { item: item_id, message_index, quote, resolution });
    }
    anchors.sort_by(|a, b| locale_compare(&a.item, &b.item));
    Ok(anchors)
}

/// 원본 `validateStoredRemovalAnchors`.
fn validate_stored_removal_anchors(value: Option<&Value>, removed_ids: &[String], prior_snapshot: &Snapshot) -> R<Vec<Anchor>> {
    let invalid = || "prior crystal removal evidence is invalid".to_string();
    if removed_ids.is_empty() && value.is_none() {
        return Ok(Vec::new());
    }
    let Some(raw) = value.and_then(Value::as_array).filter(|a| a.len() == removed_ids.len()) else { return Err(invalid()) };
    let mut anchors = Vec::new();
    for (index, entry) in raw.iter().enumerate() {
        let Some(e) = entry.as_object() else { return Err(invalid()) };
        let item = text(e.get("item"), &format!("prior.removed_item_anchors[{index}].item"), 128)?;
        let message_index = integer(e.get("message_index"), &format!("prior.removed_item_anchors[{index}].message_index"))?;
        let quote = text(e.get("quote"), &format!("prior.removed_item_anchors[{index}].quote"), 500)?;
        let resolution = text(e.get("resolution"), &format!("prior.removed_item_anchors[{index}].resolution"), 500)?;
        let message = prior_snapshot.message(message_index);
        let rolled_out = message_index < prior_snapshot.start;
        if !removed_ids.contains(&item) || message_index > prior_snapshot.end || (!rolled_out && message.is_none_or(|m| m.role != "user" || !m.content.contains(quote.as_str()))) {
            return Err(invalid());
        }
        anchors.push(Anchor { item, message_index, quote, resolution });
    }
    let mut items: Vec<&String> = anchors.iter().map(|a| &a.item).collect();
    items.sort();
    items.dedup();
    if items.len() != anchors.len() {
        return Err(invalid());
    }
    anchors.sort_by(|a, b| locale_compare(&a.item, &b.item));
    Ok(anchors)
}

/// 원본 `validateRemovedIds`.
fn validate_removed_ids(value: Option<&Value>) -> R<Vec<String>> {
    let Some(raw) = value.and_then(Value::as_array).filter(|a| a.len() <= MAX_ITEMS) else { return Err("removed_ids must be a bounded array".into()) };
    let mut ids = raw.iter().enumerate().map(|(i, id)| text(Some(id), &format!("removed_ids[{i}]"), 128)).collect::<R<Vec<String>>>()?;
    if ids.iter().any(|id| !is_item_id(id)) {
        return Err("removed_ids must contain valid item identifiers".into());
    }
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != ids.len() {
        return Err("removed_ids must be unique".into());
    }
    ids.sort();
    Ok(ids)
}

struct Directive {
    message_index: u64,
    clause: String,
    clause_offset: i64,
}

/// 원본 `requirementBearingClauses`: 사용자 말에서 요구가 담긴 마디.
fn requirement_bearing_clauses(snapshot: &Snapshot) -> Vec<Directive> {
    let mut out = Vec::new();
    for message in snapshot.messages.iter().filter(|m| m.role == "user") {
        for (span, span_offset) in authored_text_spans(&message.content) {
            let mut search_offset: i64 = 0;
            for raw in f_split(fre!(r"(?:(?:[!?。！？;]|\.(?=\s|$)|\n)+|,(?=\s*(?:actually|instead|rather|replace|replaced|no longer|not)\b))\s*", i), span) {
                let clause = js_trim(raw);
                let local_offset: i64 = if clause.is_empty() {
                    search_offset
                } else {
                    let from = (search_offset.max(0) as usize).min(span.len());
                    span.get(from..).and_then(|rest| rest.find(clause)).map_or(-1, |p| (p + from) as i64)
                };
                search_offset = search_offset.max(local_offset + clause.len() as i64);
                if clause.is_empty()
                    || re!(r"^(?:what|why|how|when|where|who|which)\b", i).is_match(clause)
                    || re!(r#"\basked\b[^"“”]*["“”][^"“”]*(?:should|could|would|can|will)\b"#, i).is_match(clause)
                    || re!(r"^(?:no further changes|nothing else|another question remains|the ambiguity remains open|continue (?:again|with the remaining goal)|yes|no|ok|okay|done|acknowledged|understood|got it|thanks|thank you)$", i).is_match(clause)
                {
                    continue;
                }
                if !evidence_terms(clause).is_empty() {
                    out.push(Directive { message_index: message.index, clause: clause.to_string(), clause_offset: span_offset as i64 + local_offset });
                }
            }
        }
    }
    out
}

fn str_index(haystack: &str, needle: &str) -> i64 {
    haystack.find(needle).map_or(-1, |p| p as i64)
}

fn strip_terminal_punct(value: &str) -> String {
    re!(r"[.!?。！？]+$").replace(value, "").into_owned()
}

fn same_quantities(answer: &str, statement: &str) -> bool {
    quantitative_evidence_terms(answer).same_set(&quantitative_evidence_terms(statement)) && quantitative_evidence_sequence(answer) == quantitative_evidence_sequence(statement)
}

/// 원본 `crystallizeDeepInterview`: 입력(`snapshot`·`items`…·저장된 이전 결정 `prior`)으로 새 결정을 만든다.
pub(super) fn crystallize(value: &Value) -> R<Value> {
    let Some(input) = value.as_object() else { return Err("crystallize input must be an object".into()) };
    let prior = input.get("prior");
    let snapshot = validate_snapshot(input.get("snapshot"))?;
    let Some(current) = input.get("current_revision") else { return Err("authoritative current revision is required".into()) };
    if integer(Some(current), "current_revision")? != snapshot.revision {
        return Err("conversation snapshot is stale".into());
    }
    let items = validate_items(input.get("items"), Some(&snapshot))?;
    if snapshot.messages.is_empty() {
        return Err("crystallize requires material conversation evidence".into());
    }
    let requested_removed = match input.get("removed_ids") {
        None => Vec::new(),
        v => validate_removed_ids(v)?,
    };
    if requested_removed.iter().any(|id| items.iter().any(|i| &i.id == id)) {
        return Err("removed_ids must be disjoint from submitted items".into());
    }
    let gaps = normalized_gaps(input.get("open_gaps"))?;
    if gaps.len() > 2 {
        return Err("broad ambiguity requires the full deep-interview flow".into());
    }
    let conflicts = normalized_gaps(input.get("conflicts"))?;
    let resolved_gaps = normalized_gaps(input.get("resolved_open_gaps"))?;
    let resolved_conflicts = normalized_gaps(input.get("resolved_conflicts"))?;
    let prior = match prior {
        None => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return Err("prior crystal is invalid".into()),
    };
    let mut canonical_prior: Vec<Item> = Vec::new();
    let mut prior_snapshot: Option<Snapshot> = None;
    if let Some(p) = prior {
        let spec_version = safe_u64(p.get("spec_version"));
        if p.get("schema_version").and_then(Value::as_f64) != Some(1.0) || spec_version.is_none_or(|v| v < 1) {
            return Err("prior crystal is invalid".into());
        }
        if spec_version.is_some_and(|v| v >= MAX_SAFE_INTEGER) {
            return Err("prior crystal spec_version cannot be safely incremented".into());
        }
        let source = is_record(p.get("source"));
        if source.is_none_or(|s| s.get("revision").and_then(Value::as_f64).is_some_and(|r| snapshot.revision as f64 <= r)) {
            return Err("conversation snapshot is stale".into());
        }
        let source = source.expect("원천");
        if !source.get("messages").is_some_and(Value::is_array) {
            return Err("prior crystal source evidence is missing".into());
        }
        let ps = validate_snapshot(Some(&Value::Object(source.clone())))?;
        if !p.get("items").is_some_and(Value::is_array) {
            return Err("prior crystal is invalid".into());
        }
        let digest_ok = source.get("digest").and_then(Value::as_str).is_some_and(is_hex64);
        if !(["revision", "start", "end"].iter().all(|k| safe_u64(source.get(*k)).is_some())) || !digest_ok || !p.get("delta").is_some_and(Value::is_object) || p.get("execution_approval").and_then(Value::as_str) != Some("not-approved") {
            return Err("prior crystal is invalid".into());
        }
        canonical_prior = validate_items(p.get("items"), None)?;
        let in_window: Vec<Value> = p["items"]
            .as_array()
            .expect("항목")
            .iter()
            .filter(|item| item.get("anchor").is_some_and(|a| !a.is_null() && a != &json!(false)) && item["anchor"].get("message_index").and_then(Value::as_f64).is_some_and(|i| i >= ps.start as f64 && i <= ps.end as f64))
            .cloned()
            .collect();
        validate_items(Some(&Value::Array(in_window)), Some(&ps))?;
        prior_snapshot = Some(ps);
    }
    let prior_end: i64 = prior.and_then(|p| p.get("source")).and_then(|s| s.get("end")).and_then(Value::as_f64).map_or(-1, |e| e as i64);
    if prior.is_some() && snapshot.start as i64 > prior_end + 1 {
        return Err("conversation snapshot must include every message after the prior Crystal boundary".into());
    }
    if gaps.iter().any(|g| resolved_gaps.contains(g)) {
        return Err("open_gaps and resolved_open_gaps must be disjoint".into());
    }
    if conflicts.iter().any(|c| resolved_conflicts.contains(c)) {
        return Err("conflicts and resolved_conflicts must be disjoint".into());
    }
    let resolved_gap_anchors = validate_resolution_anchors(&resolved_gaps, input.get("resolved_open_gap_anchors"), &snapshot, "resolved_open_gap_anchors", prior_end)?;
    let resolved_conflict_anchors = validate_resolution_anchors(&resolved_conflicts, input.get("resolved_conflict_anchors"), &snapshot, "resolved_conflict_anchors", prior_end)?;
    let prior_item = |id: &str| canonical_prior.iter().rev().find(|i| i.id == id);
    let prior_removed = match prior.and_then(|p| p.get("removed_ids")) {
        None => Vec::new(),
        v => validate_removed_ids(v)?,
    };
    let prior_removed_anchors = match (prior, &prior_snapshot) {
        (Some(p), Some(ps)) => validate_stored_removal_anchors(p.get("removed_item_anchors"), &prior_removed, ps)?,
        _ => Vec::new(),
    };
    let prior_pending = match prior.and_then(|p| p.get("pending_removals")) {
        None => Vec::new(),
        v => validate_removed_ids(v)?,
    };
    if prior_pending.iter().any(|id| prior_item(id).is_none()) {
        return Err("prior crystal contains an unresolved removal for unknown material".into());
    }
    if prior_removed.iter().any(|id| prior_item(id).is_some()) {
        return Err("prior crystal contains removed material in its active items".into());
    }
    if prior_removed.iter().any(|id| prior_pending.contains(id)) {
        return Err("prior crystal contains both resolved and pending removal tombstones".into());
    }
    if items.iter().any(|i| prior_removed.contains(&i.id)) {
        return Err("submitted items must not resurrect a permanently removed item".into());
    }
    if requested_removed.iter().any(|id| prior_removed.contains(id)) {
        return Err("removed crystallize item is permanently removed".into());
    }
    if requested_removed.iter().any(|id| prior_item(id).is_none()) {
        return Err("removed crystallize item is not present in prior crystal".into());
    }
    let resolved_removal_anchors = validate_removal_anchors(input.get("removed_item_anchors"), &requested_removed, &prior_pending, &canonical_prior, &snapshot, prior_end)?;
    let resolved_removed: Vec<String> = resolved_removal_anchors.iter().map(|a| a.item.clone()).collect();
    let cancelled_pending: Vec<String> = prior_pending
        .iter()
        .filter(|id| {
            let submitted = items.iter().find(|i| &i.id == *id);
            let previous = prior_item(id);
            let Some((sub, prev)) = submitted.zip(previous) else { return false };
            let Some((anchor_index, quote)) = &sub.anchor else { return false };
            let Some(message) = snapshot.message(*anchor_index) else { return false };
            let clause = anchored_clause(&message.content, quote);
            let keep_clause = re!(r"[,，、]").split(&clause).find(|c| c.contains(quote.as_str())).map_or_else(|| clause.clone(), str::to_string);
            sub.confirmed()
                && message.role == "user"
                && *anchor_index as i64 > prior_end
                && message.content.contains(quote.as_str())
                && message.content.find(quote.as_str()) == message.content.rfind(quote.as_str())
                && has_verbatim_token_boundaries(&message.content, quote)
                && (re!(r"\b(?:keep|retain|restore|preserve|maintain)\b", i).is_match(&keep_clause) || re!(r"(?:유지|보존|복원|保持|保留|恢复|恢復|復元)").is_match(&keep_clause))
                && (topic_terms(&prev.statement, false).any_in(&evidence_terms(&keep_clause)) || has_cjk_topic_overlap(&prev.statement, &keep_clause))
        })
        .cloned()
        .collect();
    let mut unresolved_removals: Vec<String> = prior_pending.iter().chain(&requested_removed).filter(|id| !resolved_removed.contains(id) && !cancelled_pending.contains(id)).cloned().collect();
    unresolved_removals.sort();
    unresolved_removals.dedup();
    if items.iter().any(|i| unresolved_removals.contains(&i.id) || resolved_removed.contains(&i.id)) {
        return Err("submitted items must not silently resurrect unresolved removals".into());
    }
    let mut all_removed: Vec<String> = prior_removed.iter().chain(&resolved_removed).cloned().collect();
    all_removed.sort();
    all_removed.dedup();
    for item in &items {
        let previous = prior_item(&item.id);
        if item.confirmed() && previous.is_none_or(|p| !same_intent(item, p)) && item.anchor.as_ref().is_none_or(|(i, _)| *i as i64 <= prior_end) {
            return Err(format!("changed confirmed item {} requires fresh user evidence", item.id));
        }
    }
    let mut merged: Vec<Item> = items.clone();
    let cross_id_superseded: Vec<&String> = canonical_prior
        .iter()
        .filter(|previous| {
            items.iter().any(|candidate| {
                let Some((anchor_index, quote)) = &candidate.anchor else { return false };
                if candidate.id == previous.id || candidate.kind != previous.kind {
                    return false;
                }
                let message = snapshot.message(*anchor_index);
                *anchor_index as i64 > prior_end
                    && message.is_some_and(|m| m.role == "user")
                    && re!(r"\b(?:actually\s+use|instead\s+use|switch|change|replace)\b", i).is_match(quote)
                    && re!(r"\buse\b", i).is_match(&previous.statement)
                    && re!(r"\buse\b", i).is_match(&candidate.statement)
                    && topic_terms(&previous.statement, false).any_in(&evidence_terms(&candidate.statement))
            })
        })
        .map(|i| &i.id)
        .filter(|id| !all_removed.contains(id))
        .collect();
    if !cross_id_superseded.is_empty() {
        return Err("cross-ID replacement requires explicit removal of the superseded item".into());
    }
    for item in &canonical_prior {
        if !all_removed.contains(&item.id) && !merged.iter().any(|c| c.id == item.id) {
            merged.push(item.clone());
        }
    }
    for anchor in resolved_gap_anchors.iter().chain(&resolved_conflict_anchors) {
        let answer_terms = evidence_terms(&anchor.resolution);
        let resolution_id = format!("resolution:{}", &sha256_hex(format!("{}\0{}", anchor.item, anchor.resolution).as_bytes())[..16]);
        let answer_semantics = semantic_profile(&anchor.resolution);
        let represented = merged.iter().any(|item| item.confirmed() && answer_terms.all_in(&evidence_terms(&item.statement)) && answer_semantics == semantic_profile(&item.statement) && same_quantities(&anchor.resolution, &item.statement));
        if !represented {
            if merged.iter().any(|i| i.id == resolution_id) {
                return Err(format!("promoted resolution item ID collides with submitted item: {resolution_id}"));
            }
            merged.push(Item { id: resolution_id, kind: "constraint".into(), classification: "confirmed".into(), statement: anchor.resolution.clone(), anchor: Some((anchor.message_index, anchor.resolution.clone())) });
        }
    }
    let current = merged;
    if current.len() > MAX_ITEMS {
        return Err("merged crystallize items exceed the bounded limit".into());
    }
    if current.is_empty() {
        return Err("crystallize requires material conversation evidence".into());
    }
    for directive in requirement_bearing_clauses(&snapshot) {
        check_directive(&directive, &snapshot, &items, &current, &canonical_prior, &prior_removed_anchors, &resolved_removal_anchors, &gaps, &conflicts)?;
    }
    if !current.iter().any(|i| i.confirmed() && i.kind != "non_goal") {
        return Err("crystallize requires a confirmed user requirement".into());
    }
    check_contradictions(&current)?;
    let mut changed: Vec<String> = current.iter().filter(|i| prior_item(&i.id).is_some_and(|p| !same_intent(i, p))).map(|i| i.id.clone()).collect();
    changed.sort();
    let mut added: Vec<String> = current.iter().filter(|i| prior_item(&i.id).is_none()).map(|i| i.id.clone()).collect();
    added.sort();
    let mut preserved: Vec<String> = current.iter().filter(|i| prior_item(&i.id).is_some() && !changed.contains(&i.id)).map(|i| i.id.clone()).collect();
    preserved.sort();
    let goal_changed = changed.iter().any(|id| current.iter().find(|i| &i.id == id).is_some_and(|i| i.kind == "goal") || prior_item(id).is_some_and(|p| p.kind == "goal"));
    let removed_goal = resolved_removed.iter().any(|id| prior_item(id).is_some_and(|p| p.kind == "goal"));
    let removed_intent = !resolved_removed.is_empty() || !unresolved_removals.is_empty();
    let prior_list = |key: &str| -> Vec<String> { prior.and_then(|p| p.get(key)).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default() };
    let mut all_gaps: Vec<String> = Vec::new();
    for gap in prior_list("open_gaps").into_iter().chain(gaps.iter().cloned()) {
        if !resolved_gaps.contains(&gap) && !all_gaps.contains(&gap) {
            all_gaps.push(gap);
        }
    }
    if all_gaps.len() > 2 {
        return Err("broad ambiguity requires the full deep-interview flow".into());
    }
    let mut all_conflicts: Vec<String> = Vec::new();
    for conflict in prior_list("conflicts").into_iter().chain(conflicts.iter().cloned()) {
        if !resolved_conflicts.contains(&conflict) && !all_conflicts.contains(&conflict) {
            all_conflicts.push(conflict);
        }
    }
    let has_disputed = current.iter().any(|i| i.classification == "disputed");
    let has_inferred = current.iter().any(|i| i.classification == "inferred");
    let intent_changed = goal_changed || changed.iter().any(|id| items.iter().find(|i| &i.id == id).is_some_and(|i| ["constraint", "decision", "acceptance_criterion", "non_goal"].contains(&i.kind.as_str())));
    let stale = !all_conflicts.is_empty() || has_disputed;
    let delta_kind = if stale {
        "stale"
    } else if goal_changed || removed_goal {
        "goal-replaced"
    } else if intent_changed || removed_intent || has_inferred {
        "intent-changed"
    } else if !added.is_empty() {
        "additive"
    } else {
        "none"
    };
    let approval_invalidated = (prior.is_some() && !added.is_empty()) || intent_changed || removed_intent || has_inferred || stale;
    let mut all_removed_anchors = prior_removed_anchors.clone();
    for anchor in &resolved_removal_anchors {
        if !all_removed_anchors.iter().any(|a| a.item == anchor.item) {
            all_removed_anchors.push(anchor.clone());
        }
    }
    all_removed_anchors.sort_by(|a, b| locale_compare(&a.item, &b.item));
    let lifecycle = if stale {
        "stale"
    } else if goal_changed || removed_goal {
        "superseded"
    } else if intent_changed || removed_intent || has_inferred || !all_gaps.is_empty() {
        "needs-questions"
    } else {
        "ready"
    };
    let spec_version = prior.and_then(|p| safe_u64(p.get("spec_version"))).unwrap_or(0) + 1;
    let mut out = Map::new();
    out.insert("schema_version".into(), json!(1));
    out.insert("spec_version".into(), json!(spec_version));
    out.insert("lifecycle".into(), json!(lifecycle));
    out.insert(
        "source".into(),
        json!({"revision": snapshot.revision, "start": snapshot.start, "end": snapshot.end, "digest": snapshot.digest, "messages": snapshot.messages.iter().map(Message::to_value).collect::<Vec<_>>()}),
    );
    out.insert("items".into(), Value::Array(current.iter().map(Item::to_value).collect()));
    if !all_removed.is_empty() {
        out.insert("removed_ids".into(), json!(all_removed));
    }
    if !all_removed_anchors.is_empty() {
        out.insert("removed_item_anchors".into(), Value::Array(all_removed_anchors.iter().map(Anchor::to_value).collect()));
    }
    if !unresolved_removals.is_empty() {
        out.insert("pending_removals".into(), json!(unresolved_removals));
    }
    out.insert("open_gaps".into(), json!(all_gaps));
    out.insert("conflicts".into(), json!(all_conflicts));
    out.insert("delta".into(), json!({"kind": delta_kind, "changed_ids": changed, "added_ids": added, "preserved_ids": preserved, "approval_invalidated": approval_invalidated}));
    out.insert("execution_approval".into(), json!("not-approved"));
    Ok(Value::Object(out))
}

/// 요구 마디 하나가 항목·정정·보존·제거·남은 물음 가운데 하나로 드러나는가.
#[allow(clippy::too_many_arguments)]
fn check_directive(directive: &Directive, snapshot: &Snapshot, items: &[Item], current: &[Item], canonical_prior: &[Item], prior_removed_anchors: &[Anchor], resolved_removal_anchors: &[Anchor], gaps: &[String], conflicts: &[String]) -> R<()> {
    let clause = directive.clause.as_str();
    let directive_terms = topic_terms(clause, false);
    let clause_semantics = semantic_profile(clause);
    let represented = current.iter().any(|item| directive_terms.all_in(&evidence_terms(&item.statement)) && preserves_evidence_order(&item.statement, clause) && clause_semantics == semantic_profile(&item.statement));
    let snapshot_replacement = || {
        items.iter().any(|replacement| {
            let Some((anchor_index, quote)) = &replacement.anchor else { return false };
            if !replacement.confirmed() {
                return false;
            }
            let Some(message) = snapshot.message(*anchor_index) else { return false };
            if *anchor_index < directive.message_index
                || (*anchor_index == directive.message_index && str_index(&message.content, quote) <= directive.clause_offset)
                || !re!(r"\b(?:actually|instead|rather|correction|replace|switch|change)\b", i).is_match(quote)
                || re!(r"\b(?:also|too|additionally|as\s+well|in\s+addition)\b", i).is_match(quote)
            {
                return false;
            }
            let Some(target) = re!(r"\buse\s+([A-Za-z0-9][A-Za-z0-9+#.-]*)", i).captures(clause).map(|c| c[1].to_string()) else { return false };
            if !re!(r"\buse\s+", i).is_match(quote) {
                return false;
            }
            let replacement_semantics = semantic_profile(&replacement.statement);
            let mut directive_semantics = clause_semantics.clone();
            directive_semantics.contradictory = replacement_semantics.contradictory;
            if directive_semantics != replacement_semantics {
                return false;
            }
            let mut remaining = topic_terms(clause, false);
            remaining.remove(&target.to_lowercase());
            for term in ["actually", "correction"] {
                remaining.remove(term);
            }
            remaining.all_in(&evidence_terms(quote)) && has_later_superseding_correction(&format!("{clause}. {quote}"), clause, clause)
        })
    };
    let prior_replacement = || {
        canonical_prior.iter().any(|previous| {
            let Some(replacement) = items.iter().find(|i| i.id == previous.id) else { return false };
            let Some((anchor_index, quote)) = &replacement.anchor else { return false };
            let later = directive.message_index < *anchor_index || (directive.message_index == *anchor_index && snapshot.message(directive.message_index).map_or(-1, |m| str_index(&m.content, quote)) > directive.clause_offset);
            !same_intent(replacement, previous) && later && re!(r"\b(?:actually|instead|rather|replace|replaced|no longer|not)\b", i).is_match(quote) && directive_terms.all_in(&evidence_terms(&previous.statement))
        })
    };
    let preserved = || {
        re!(r"(?:\b(?:keep|retain|restore|preserve|maintain)\b|유지|보존|복원|保持|保留|恢复|恢復|復元)", i).is_match(clause)
            && current.iter().any(|item| item.anchor.as_ref().is_some_and(|(i, _)| *i == directive.message_index) && (topic_terms(&item.statement, false).any_in(&directive_terms) || has_cjk_topic_overlap(&item.statement, clause)))
    };
    let removal = || {
        prior_removed_anchors.iter().chain(resolved_removal_anchors).any(|anchor| {
            let quote = strip_terminal_punct(&anchor.quote);
            let resolution = strip_terminal_punct(&anchor.resolution);
            anchor.message_index == directive.message_index && (clause.contains(quote.as_str()) || clause.contains(resolution.as_str()) || directive_terms.all_in(&evidence_terms(&resolution)))
        })
    };
    let unresolved = || {
        gaps.iter().chain(conflicts).any(|item| {
            let item_terms: Terms = topic_terms(item, false);
            directive_terms.same_set(&item_terms)
        })
    };
    if !represented && !snapshot_replacement() && !prior_replacement() && !preserved() && !removal() && !unresolved() {
        return Err(format!("unrepresented user directive requires an item or unresolved gap: {clause}"));
    }
    Ok(())
}

const OPPOSING_ACTIONS: [(&[&str], &[&str]); 6] = [
    (&["enable", "enables", "enabled"], &["disable", "disables", "disabled"]),
    (&["allow", "allows", "allowed", "permit", "permits", "permitted"], &["deny", "denies", "denied", "prohibit", "prohibits", "prohibited", "forbid", "forbids", "forbidden"]),
    (&["include", "includes", "included"], &["exclude", "excludes", "excluded"]),
    (&["start", "starts", "started"], &["stop", "stops", "stopped"]),
    (&["add", "adds", "added"], &["remove", "removes", "removed"]),
    (&["require", "requires", "required"], &["forbid", "forbids", "forbidden", "prohibit", "prohibits", "prohibited"]),
];

/// 확정 항목끼리 서로 반대인가(원본 `opposingActions` 검사와 같은 주제·다른 부정).
fn check_contradictions(current: &[Item]) -> R<()> {
    let confirmed: Vec<&Item> = current.iter().filter(|i| i.confirmed()).collect();
    for (left_index, left) in confirmed.iter().enumerate() {
        let left_terms = topic_terms(&left.statement, false);
        for right in &confirmed[left_index + 1..] {
            let right_terms = topic_terms(&right.statement, false);
            let opposing = OPPOSING_ACTIONS.iter().any(|(positive_terms, negative_terms)| {
                let signed = |statement: &str, terms: &Terms| -> Option<(i32, Vec<String>)> {
                    let action_terms = evidence_terms(statement);
                    let positive = positive_terms.iter().any(|t| action_terms.has(t));
                    let negative = negative_terms.iter().any(|t| action_terms.has(t));
                    if positive == negative {
                        return None;
                    }
                    let negated = re!(r"\b(?:do\s+not|don['’]t|never|not)\b", i).is_match(statement);
                    let subject = terms.iter().filter(|t| !positive_terms.contains(&t.as_str()) && !negative_terms.contains(&t.as_str())).cloned().collect();
                    Some(((if positive { 1 } else { -1 }) * (if negated { -1 } else { 1 }), subject))
                };
                let (Some(l), Some(r)) = (signed(&left.statement, &left_terms), signed(&right.statement, &right_terms)) else { return false };
                l.0 != r.0 && !l.1.is_empty() && l.1.len() == r.1.len() && l.1.iter().all(|t| r.1.contains(t))
            });
            if opposing || (!left_terms.is_empty() && left_terms.same_set(&right_terms) && semantic_profile(&left.statement).negative != semantic_profile(&right.statement).negative) {
                return Err(format!("contradictory confirmed items require an explicit conflict: {}, {}", left.id, right.id));
            }
        }
    }
    Ok(())
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().map(|s| s.as_str().map_or_else(|| s.to_string(), str::to_string)).collect()).unwrap_or_default()
}

/// 원본 `crystalMarkdown`.
pub(super) fn crystal_markdown(crystal: &Value) -> String {
    let s = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let joined = |v: Option<&Value>, sep: &str| -> String {
        let items = str_list(v);
        if items.is_empty() { "none".into() } else { items.join(sep) }
    };
    let source = &crystal["source"];
    let delta = &crystal["delta"];
    let removal_evidence = crystal
        .get("removed_item_anchors")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|x| format!("{}@{}: {}", s(&x["item"]), s(&x["message_index"]), s(&x["quote"]))).collect::<Vec<_>>().join("; "))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "none".into());
    let mut lines = vec![
        format!("# Deep Interview Crystal v{}", s(&crystal["spec_version"])),
        String::new(),
        format!("- Readiness: {}", s(&crystal["lifecycle"])),
        format!("- Source: revision {}, messages {}–{}, digest {}", s(&source["revision"]), s(&source["start"]), s(&source["end"]), s(&source["digest"])),
        format!("- Execution approval: {}", s(&crystal["execution_approval"])),
        String::new(),
        "## Delta".into(),
        format!("- Kind: {}", s(&delta["kind"])),
        format!("- Changed IDs: {}", joined(delta.get("changed_ids"), ", ")),
        format!("- Added IDs: {}", joined(delta.get("added_ids"), ", ")),
        format!("- Preserved IDs: {}", joined(delta.get("preserved_ids"), ", ")),
        format!("- Removed IDs: {}", joined(crystal.get("removed_ids"), ", ")),
        format!("- Removal evidence: {removal_evidence}"),
        format!("- Pending removals: {}", joined(crystal.get("pending_removals"), ", ")),
        format!("- Approval invalidated: {}", s(&delta["approval_invalidated"])),
        String::new(),
        "## Classified material".into(),
    ];
    let items = crystal.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    for classification in CLASSIFICATIONS {
        lines.push(format!("### {classification}"));
        for item in items.iter().filter(|i| i.get("classification").and_then(Value::as_str) == Some(classification)) {
            let anchor = match item.get("anchor") {
                Some(a) if a.is_object() => format!(" _(verbatim anchor {}: {})_", s(&a["message_index"]), s(&a["quote"])),
                _ => String::new(),
            };
            lines.push(format!("- **{}** ({}): {}{anchor}", s(&item["kind"]), s(&item["id"]), s(&item["statement"])));
        }
    }
    let bullets = |key: &str| -> Vec<String> {
        let list = str_list(crystal.get(key));
        if list.is_empty() { vec!["- None".into()] } else { list.into_iter().map(|g| format!("- {g}")).collect() }
    };
    lines.push(String::new());
    lines.push("## Open gaps".into());
    lines.extend(bullets("open_gaps"));
    lines.push(String::new());
    lines.push("## Conflicts".into());
    lines.extend(bullets("conflicts"));
    lines.push(String::new());
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_of(messages: &[(&str, &str)]) -> Value {
        let msgs: Vec<Message> = messages.iter().enumerate().map(|(i, (r, c))| Message { index: i as u64, role: r.to_string(), content: c.to_string() }).collect();
        let end = msgs.len() as u64 - 1;
        json!({"revision": msgs.len(), "start": 0, "end": end, "digest": snapshot_digest(msgs.len() as u64, 0, end, &msgs), "messages": msgs.iter().map(Message::to_value).collect::<Vec<_>>()})
    }

    #[test]
    fn 확정_요구로_결정을_만든다() {
        let input = json!({"snapshot": snapshot_of(&[("user", "Build a CLI tool in Rust.")]), "current_revision": 1, "items": [{"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": {"message_index": 0, "quote": "Build a CLI tool in Rust."}}]});
        let crystal = crystallize(&input).unwrap();
        assert_eq!(crystal["lifecycle"], "ready");
        assert_eq!(crystal["delta"]["kind"], "additive");
        let md = crystal_markdown(&crystal);
        assert!(md.starts_with("# Deep Interview Crystal v1\n\n- Readiness: ready\n"));
        assert!(md.contains("- **goal** (g1): Build a CLI tool in Rust. _(verbatim anchor 0: Build a CLI tool in Rust.)_"));
    }

    #[test]
    fn 근거_없는_확정과_빠진_요구는_막힌다() {
        let input = json!({"snapshot": snapshot_of(&[("user", "Build a CLI tool in Rust. Add a TUI.")]), "current_revision": 1, "items": [{"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Rust.", "anchor": {"message_index": 0, "quote": "Build a CLI tool in Rust."}}]});
        assert_eq!(crystallize(&input).unwrap_err(), "unrepresented user directive requires an item or unresolved gap: Add a TUI");
        let input = json!({"snapshot": snapshot_of(&[("user", "Build a CLI tool in Rust.")]), "current_revision": 1, "items": [{"id": "g1", "kind": "goal", "classification": "confirmed", "statement": "Build a CLI tool in Go.", "anchor": {"message_index": 0, "quote": "Build a CLI tool in Rust."}}]});
        assert_eq!(crystallize(&input).unwrap_err(), "confirmed item g1 has no statement-bound verbatim user anchor (conservative derivation failed)");
    }
}
