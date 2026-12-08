//! Runtime-only IRC observation ledger (upstream `modes/irc-observation-ledger.ts`, `#8227`).
//!
//! Records IRC observations tagged with the session leaf entry ID (`anchor_entry_id`) active at
//! observation time. During transcript rebuilds (branch navigation / `/tree`), inline observations
//! whose `anchor_entry_id` is not on the current branch stay in the sidebar instead of flooding
//! the chat transcript with off-branch IRC messages.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};

use sha2::{Digest, Sha256};

pub const IRC_OBSERVATION_LEDGER_MAX_RECORDS: usize = 10_000;
pub const IRC_OBSERVATION_LEDGER_MAX_RETAINED_UTF8_BYTES: usize = 16 * 1024 * 1024;
pub const IRC_OBSERVATION_LEDGER_MAX_SEEN_IDENTITIES: usize = 100_000;
pub const EPHEMERAL_INLINE_TTL_MS: u64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineMode {
    Persistent,
    Ephemeral,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedIrcMessage {
    pub observation_id: String,
    pub from: String,
    pub to: String,
    pub text: String,
    pub kind: String,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrcObservationRecord {
    pub message: ParsedIrcMessage,
    pub mode: InlineMode,
    pub observed_at_ms: u64,
    pub sequence: u64,
    pub expires_at_ms: Option<u64>,
    pub retained_utf8_bytes: usize,
    /// Entry ID of the session leaf at observation time; `None` if the session was empty.
    pub anchor_entry_id: Option<String>,
}

fn measure_retained_utf8_bytes(msg: &ParsedIrcMessage) -> usize {
    let mut bytes = 4usize;
    for value in [&msg.observation_id, &msg.from, &msg.to, &msg.text, &msg.kind] {
        bytes = bytes.saturating_add(value.len());
        if bytes > IRC_OBSERVATION_LEDGER_MAX_RETAINED_UTF8_BYTES {
            return bytes;
        }
    }
    bytes
}

/// SHA-256 of `"gjc:irc:observation-id:utf16le:v1\0"` + UTF-16LE bytes of `observation_id`,
/// matching upstream `tombstoneIdentity`.
fn tombstone_identity(observation_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"gjc:irc:observation-id:utf16le:v1\0");
    let mut buf = Vec::with_capacity(observation_id.len().saturating_mul(2).min(8192));
    for unit in observation_id.encode_utf16() {
        buf.extend_from_slice(&unit.to_le_bytes());
        if buf.len() >= 8192 {
            hasher.update(&buf);
            buf.clear();
        }
    }
    if !buf.is_empty() {
        hasher.update(&buf);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Default)]
pub struct IrcObservationLedger {
    records: HashMap<String, IrcObservationRecord>,
    order: VecDeque<String>,
    retained_utf8_bytes: usize,
    next_sequence: u64,
    seen_identities: HashSet<String>,
    seen_order: VecDeque<String>,
    identity_capacity_exhausted: bool,
    retired_identities: HashSet<String>,
    retired_order: VecDeque<String>,
    evicted_observation_ids: Vec<String>,
    evicted_set: HashSet<String>,
    mutation_epoch: u64,
}

impl IrcObservationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch
    }

    fn advance_mutation_epoch(&mut self) {
        self.mutation_epoch = self.mutation_epoch.saturating_add(1);
    }

    fn remember_identity(&mut self, observation_id: &str) -> bool {
        let identity = tombstone_identity(observation_id);
        if self.seen_identities.contains(&identity)
            || self.retired_identities.contains(&identity)
            || self.identity_capacity_exhausted
        {
            return false;
        }
        if self.seen_identities.len() >= IRC_OBSERVATION_LEDGER_MAX_SEEN_IDENTITIES {
            self.identity_capacity_exhausted = true;
            return false;
        }
        self.seen_identities.insert(identity.clone());
        self.seen_order.push_back(identity);
        true
    }

    fn retire_current_session_identities(&mut self) {
        while let Some(identity) = self.seen_order.pop_front() {
            if self.retired_identities.remove(&identity) {
                self.retired_order.retain(|existing| existing != &identity);
            }
            self.retired_identities.insert(identity.clone());
            self.retired_order.push_back(identity);
            while self.retired_identities.len() > IRC_OBSERVATION_LEDGER_MAX_SEEN_IDENTITIES {
                if let Some(oldest) = self.retired_order.pop_front() {
                    self.retired_identities.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    fn evict(&mut self, observation_id: &str) {
        let Some(record) = self.records.remove(observation_id) else {
            return;
        };
        self.retained_utf8_bytes = self
            .retained_utf8_bytes
            .saturating_sub(record.retained_utf8_bytes);
        if self.evicted_set.insert(observation_id.to_string()) {
            self.evicted_observation_ids.push(observation_id.to_string());
        }
    }

    fn enforce_bounds(&mut self) {
        while self.records.len() > IRC_OBSERVATION_LEDGER_MAX_RECORDS
            || self.retained_utf8_bytes > IRC_OBSERVATION_LEDGER_MAX_RETAINED_UTF8_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                return;
            };
            self.evict(&oldest);
        }
    }

    /// Observe an IRC message at `observed_at_ms`. Inline observations expire after 10s when the
    /// IRC sidebar panel was visible; closed-panel observations persist inline.
    /// `anchor_entry_id` captures the session leaf ID at observation time (`#8227`).
    pub fn observe(
        &mut self,
        message: ParsedIrcMessage,
        panel_visible_at_observation: bool,
        anchor_entry_id: Option<String>,
        observed_at_ms: u64,
    ) -> Option<IrcObservationRecord> {
        if let Some(existing) = self.records.get(&message.observation_id) {
            return Some(existing.clone());
        }
        let estimated_bytes = measure_retained_utf8_bytes(&message);
        if estimated_bytes > IRC_OBSERVATION_LEDGER_MAX_RETAINED_UTF8_BYTES {
            return None;
        }
        if !self.remember_identity(&message.observation_id) {
            return None;
        }
        let mode = if panel_visible_at_observation {
            InlineMode::Ephemeral
        } else {
            InlineMode::Persistent
        };
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let id = message.observation_id.clone();
        let record = IrcObservationRecord {
            message,
            mode,
            observed_at_ms,
            sequence,
            expires_at_ms: (mode == InlineMode::Ephemeral)
                .then_some(observed_at_ms.saturating_add(EPHEMERAL_INLINE_TTL_MS)),
            retained_utf8_bytes: estimated_bytes,
            anchor_entry_id,
        };
        self.records.insert(id.clone(), record);
        self.order.push_back(id.clone());
        self.retained_utf8_bytes = self.retained_utf8_bytes.saturating_add(estimated_bytes);
        self.enforce_bounds();
        self.advance_mutation_epoch();
        self.records.get(&id).cloned()
    }

    #[allow(dead_code)]
    pub fn get_record(&self, observation_id: &str) -> Option<&IrcObservationRecord> {
        self.records.get(observation_id)
    }

    pub fn get_sidebar_records(&self) -> Vec<&IrcObservationRecord> {
        self.order
            .iter()
            .filter_map(|id| self.records.get(id))
            .collect()
    }

    pub fn get_inline_projection(&self, now_ms: u64) -> Vec<&IrcObservationRecord> {
        self.order
            .iter()
            .filter_map(|id| self.records.get(id))
            .filter(|record| {
                record.mode == InlineMode::Persistent
                    || record.expires_at_ms.is_some_and(|exp| now_ms < exp)
            })
            .collect()
    }

    /// Filter inline records for a chat transcript rebuild (`#8227`):
    /// skips records already persisted, and skips records anchored to an entry ID not on the
    /// active branch (`current_branch_entry_ids`), while keeping unanchored (`anchor_entry_id == None`)
    /// observations from an empty session.
    pub fn get_branch_inline_projection<'a>(
        &'a self,
        now_ms: u64,
        current_branch_entry_ids: &HashSet<String>,
        persisted_observation_ids: &HashSet<String>,
    ) -> Vec<&'a IrcObservationRecord> {
        self.get_inline_projection(now_ms)
            .into_iter()
            .filter(|record| !persisted_observation_ids.contains(&record.message.observation_id))
            .filter(|record| {
                record
                    .anchor_entry_id
                    .as_ref()
                    .is_none_or(|anchor| current_branch_entry_ids.contains(anchor))
            })
            .collect()
    }

    /// Return and clear IDs whose retained payload was evicted.
    pub fn drain_evicted_observation_ids(&mut self) -> Vec<String> {
        self.evicted_set.clear();
        std::mem::take(&mut self.evicted_observation_ids)
    }

    pub fn reset(&mut self, retire_current_session_identities: bool) {
        let retained_changed = !self.records.is_empty();
        if retire_current_session_identities {
            self.retire_current_session_identities();
        } else {
            self.retired_identities.clear();
            self.retired_order.clear();
        }
        if retained_changed {
            for id in self.order.drain(..) {
                if self.records.remove(&id).is_some() && self.evicted_set.insert(id.clone()) {
                    self.evicted_observation_ids.push(id);
                }
            }
            self.records.clear();
            self.retained_utf8_bytes = 0;
        }
        self.next_sequence = 0;
        self.seen_identities.clear();
        self.seen_order.clear();
        self.identity_capacity_exhausted = false;
        if retained_changed {
            self.advance_mutation_epoch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, text: &str) -> ParsedIrcMessage {
        ParsedIrcMessage {
            observation_id: id.into(),
            from: "peer".into(),
            to: "me".into(),
            text: text.into(),
            kind: "incoming".into(),
            timestamp_ms: 1_000,
        }
    }

    #[test]
    fn branch_inline_projection_filters_off_branch_anchored_records() {
        let mut ledger = IrcObservationLedger::new();
        ledger.observe(msg("obs-empty", "from empty session"), false, None, 100);
        ledger.observe(msg("obs-branch-a", "on branch A"), false, Some("entry-a".into()), 200);
        ledger.observe(msg("obs-branch-b", "on branch B"), false, Some("entry-b".into()), 300);

        let branch_a: HashSet<String> = ["entry-root".into(), "entry-a".into()].into_iter().collect();
        let persisted: HashSet<String> = HashSet::new();
        let visible: Vec<&str> = ledger
            .get_branch_inline_projection(400, &branch_a, &persisted)
            .into_iter()
            .map(|r| r.message.observation_id.as_str())
            .collect();
        assert_eq!(visible, vec!["obs-empty", "obs-branch-a"]);
        // Off-branch record still remains in sidebar.
        assert_eq!(ledger.get_sidebar_records().len(), 3);
    }

    #[test]
    fn ephemeral_records_expire_after_ten_seconds_and_dedupe_across_reset() {
        let mut ledger = IrcObservationLedger::new();
        ledger.observe(msg("obs-1", "hi"), true, Some("e1".into()), 1_000);
        assert_eq!(ledger.get_inline_projection(10_999).len(), 1);
        assert_eq!(ledger.get_inline_projection(11_000).len(), 0);

        ledger.reset(true);
        assert_eq!(ledger.drain_evicted_observation_ids(), vec!["obs-1"]);
        // Retired identity is not re-admitted after reset(true).
        assert!(ledger.observe(msg("obs-1", "hi"), false, None, 12_000).is_none());
    }
}
