//! Per-manager claim set and refusal gates.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/internal/session-claim-set.ts`:
//! - `SessionOwnershipDecision` / `ResolvedSessionOwnership`
//! - `attempt_session_claim` / `claim_refusal`
//! - `with_scoped_session_claim` (picker star/unstar/delete & `drop_session`)
//! - `probe_held_sessions` (warning/marker probes)
//! - `SessionClaimSet` (per-manager claims, nested transitions, write gate, write-path detector,
//!   turn-start reclaim with exponential backoff, deferred holds with cap, abandonment tracking)

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::ownership::{
    ClaimRepeat, ClaimRequest, FailOpenReason, OperatorError, SessionHeldError, SessionOwnerClaim,
    SessionOwnerHolder, SessionOwnerProbe, SessionOwnerSurface, SessionOwnershipCounter,
    SessionOwnershipError, SessionOwnershipMode, claim_session_owner,
    count_session_ownership_event, live_session_ownership_mode_for,
    note_session_ownership_fail_open, probe_session_owners, record_session_transcript,
    release_session_admissions, session_owner_holder_phrase, session_owner_surface,
    session_ownership_mode,
};

/// How long a deferred owner shutdown may keep its predecessor's claim (60s).
pub const DEFERRED_RELEASE_CAP_MS: u64 = 60_000;
/// Turn-start re-attempt backoff constants.
pub const RECLAIM_HELD_FLOOR_MS: u64 = 5_000;
pub const RECLAIM_BACKOFF_BASE_MS: u64 = 10_000;
pub const RECLAIM_BACKOFF_CAP_MS: u64 = 300_000;

/// A factory's ownership decision: claim under `surface`, or never claim (`Exempt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOwnershipDecision {
    Exempt,
    Claim { surface: SessionOwnerSurface, mode: Option<SessionOwnershipMode> },
}

impl Default for SessionOwnershipDecision {
    fn default() -> Self {
        Self::Claim { surface: session_owner_surface().into(), mode: None }
    }
}

/// The resolved ownership decision a persisting `SessionManager` is constructed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedSessionOwnership {
    Exempt,
    Claim { surface: SessionOwnerSurface, mode: SessionOwnershipMode },
}

impl ResolvedSessionOwnership {
    pub fn mode(self) -> SessionOwnershipMode {
        match self {
            Self::Exempt => SessionOwnershipMode::Off,
            Self::Claim { mode, .. } => mode,
        }
    }
}

/// Resolve a factory ownership decision, reading process mode once if unspecified.
pub fn resolve_session_ownership(decision: SessionOwnershipDecision) -> ResolvedSessionOwnership {
    match decision {
        SessionOwnershipDecision::Exempt => ResolvedSessionOwnership::Exempt,
        SessionOwnershipDecision::Claim { surface, mode } => ResolvedSessionOwnership::Claim {
            surface,
            mode: mode.unwrap_or_else(session_ownership_mode),
        },
    }
}

/// Whether `ownership` takes claims at all (`off` and `Exempt` take no locks and add no await).
pub fn claims_under(ownership: ResolvedSessionOwnership) -> bool {
    matches!(ownership, ResolvedSessionOwnership::Claim { mode, .. } if mode != SessionOwnershipMode::Off)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClaimStatus {
    Claimed,
    None,
    Held,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionClaimOutcome {
    Claimed,
    None { skipped: Option<FailOpenReason> },
    Held { holder: Option<SessionOwnerHolder> },
    Failed(SessionOwnershipError),
}

impl SessionClaimOutcome {
    pub fn status(&self) -> SessionClaimStatus {
        match self {
            Self::Claimed => SessionClaimStatus::Claimed,
            Self::None { .. } => SessionClaimStatus::None,
            Self::Held { .. } => SessionClaimStatus::Held,
            Self::Failed(_) => SessionClaimStatus::Failed,
        }
    }
}

#[derive(Debug)]
pub enum SessionClaimAttempt {
    Claimed(SessionOwnerClaim),
    None { skipped: Option<FailOpenReason> },
    Held { holder: Option<SessionOwnerHolder> },
    Failed(SessionOwnershipError),
}

impl SessionClaimAttempt {
    pub fn outcome(&self) -> SessionClaimOutcome {
        match self {
            Self::Claimed(_) => SessionClaimOutcome::Claimed,
            Self::None { skipped } => SessionClaimOutcome::None { skipped: *skipped },
            Self::Held { holder } => SessionClaimOutcome::Held { holder: holder.clone() },
            Self::Failed(err) => SessionClaimOutcome::Failed(err.clone()),
        }
    }
}

/// Enforce refusal error: either another live process holds the session (`Held`), or a fail-closed
/// ownership/directory/protocol error occurred (`Ownership`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimRefusalError {
    Held(SessionHeldError),
    Ownership(SessionOwnershipError),
}

impl ClaimRefusalError {
    pub fn operator_message(&self) -> &str {
        match self {
            Self::Held(e) => &e.operator_message,
            Self::Ownership(e) => &e.operator_message,
        }
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Held(_) => SessionHeldError::CODE,
            Self::Ownership(e) => &e.code,
        }
    }
}

impl fmt::Display for ClaimRefusalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held(e) => fmt::Display::fmt(e, f),
            Self::Ownership(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for ClaimRefusalError {}

impl OperatorError for ClaimRefusalError {
    fn machine_code(&self) -> &str {
        self.code()
    }
    fn operator_message(&self) -> Option<&str> {
        Some(self.operator_message())
    }
}

/// Error returned by `with_scoped_session_claim` when enforce refuses a picker/drop write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedClaimRefusalError {
    pub message: String,
    pub cause: ClaimRefusalError,
}

impl fmt::Display for ScopedClaimRefusalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ScopedClaimRefusalError {}

/// Thrown only under the strict test seam for a write caught by the write-path detector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWriteWithoutClaimError {
    pub site: String,
}

impl SessionWriteWithoutClaimError {
    pub const CODE: &'static str = "session_write_without_claim";

    pub fn new(site: impl Into<String>) -> Self {
        Self { site: site.into() }
    }
}

impl fmt::Display for SessionWriteWithoutClaimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", Self::CODE, self.site)
    }
}

impl std::error::Error for SessionWriteWithoutClaimError {}

/// One claim attempt under `ownership`, never throwing: errors are captured as `Failed`.
pub async fn attempt_session_claim(
    ownership: ResolvedSessionOwnership,
    session_id: &str,
    previous: Option<&SessionClaimOutcome>,
    admission: bool,
) -> SessionClaimAttempt {
    let ResolvedSessionOwnership::Claim { surface, mode } = ownership else {
        return SessionClaimAttempt::None { skipped: None };
    };
    if mode == SessionOwnershipMode::Off {
        return SessionClaimAttempt::None { skipped: None };
    }
    let repeat = match previous {
        Some(SessionClaimOutcome::Held { .. }) => Some(ClaimRepeat::Held),
        Some(SessionClaimOutcome::None { skipped: Some(FailOpenReason::TimedOut) }) => {
            Some(ClaimRepeat::TimedOut)
        }
        _ => None,
    };
    match claim_session_owner(session_id, ClaimRequest { surface, repeat, admission }).await {
        Ok(crate::ownership::SessionOwnerClaimResult::Claimed(claim)) => {
            SessionClaimAttempt::Claimed(claim)
        }
        Ok(crate::ownership::SessionOwnerClaimResult::Held { holder }) => {
            SessionClaimAttempt::Held { holder }
        }
        Ok(crate::ownership::SessionOwnerClaimResult::Skipped { reason, code }) => {
            if mode == SessionOwnershipMode::Enforce
                && !(reason == FailOpenReason::TimedOut && previous.is_some())
            {
                note_session_ownership_fail_open(reason, code.as_deref(), surface, || {
                    live_session_ownership_mode_for(SessionOwnershipMode::Enforce)
                        == SessionOwnershipMode::Enforce
                });
            }
            SessionClaimAttempt::None { skipped: Some(reason) }
        }
        Err(err) => {
            if !matches!(previous, Some(SessionClaimOutcome::Failed(_))) {
                count_session_ownership_event(SessionOwnershipCounter::ClaimFailed, 1);
            }
            SessionClaimAttempt::Failed(err)
        }
    }
}

/// The single refusal decision: returns `Some` ONLY for `Held`/`Failed` when BOTH the factory
/// mode AND the live config mode are `Enforce`.
pub fn claim_refusal(
    ownership: ResolvedSessionOwnership,
    session_id: &str,
    outcome: Option<&SessionClaimOutcome>,
) -> Option<ClaimRefusalError> {
    let ResolvedSessionOwnership::Claim { mode: SessionOwnershipMode::Enforce, .. } = ownership
    else {
        return None;
    };
    let outcome = outcome?;
    if !matches!(outcome, SessionClaimOutcome::Held { .. } | SessionClaimOutcome::Failed(_)) {
        return None;
    }
    if live_session_ownership_mode_for(SessionOwnershipMode::Enforce)
        != SessionOwnershipMode::Enforce
    {
        return None;
    }
    match outcome {
        SessionClaimOutcome::Held { holder } => {
            Some(ClaimRefusalError::Held(SessionHeldError::new(session_id, holder.clone())))
        }
        SessionClaimOutcome::Failed(err) => Some(ClaimRefusalError::Ownership(err.clone())),
        _ => None,
    }
}

/// Run a short write to another session (picker star/unstar/delete, `dropSession`) under a
/// scoped claim: claim, write, release.
#[allow(clippy::result_large_err)]
pub async fn with_scoped_session_claim<T, E, F, Fut>(
    ownership: ResolvedSessionOwnership,
    session_id: &str,
    action: &str,
    write: F,
) -> Result<Result<T, E>, ScopedClaimRefusalError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    if !claims_under(ownership) {
        return Ok(write().await);
    }
    let attempt = attempt_session_claim(ownership, session_id, None, false).await;
    let outcome = attempt.outcome();
    let claim = match attempt {
        SessionClaimAttempt::Claimed(c) => Some(c),
        _ => None,
    };
    struct ReleaseOnDrop(Option<SessionOwnerClaim>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(c) = self.0.take() {
                c.release();
            }
        }
    }
    let _guard = ReleaseOnDrop(claim);
    if let Some(refusal) = claim_refusal(ownership, session_id, Some(&outcome)) {
        let reason = match &refusal {
            ClaimRefusalError::Held(h) => {
                format!("it is open in {}", session_owner_holder_phrase(h.holder.as_ref()))
            }
            ClaimRefusalError::Ownership(_) => {
                "gjc could not check whether another process has it open".to_string()
            }
        };
        return Err(ScopedClaimRefusalError {
            message: format!("Can't {action} this session: {reason}."),
            cause: refusal,
        });
    }
    Ok(write().await)
}

/// Probe which sessions enforce would refuse because another live process holds them.
/// Returns `None` outside `Enforce`.
pub async fn probe_held_sessions(
    ownership: ResolvedSessionOwnership,
    session_ids: &[String],
) -> Option<HashMap<String, SessionHeldError>> {
    if !matches!(
        ownership,
        ResolvedSessionOwnership::Claim { mode: SessionOwnershipMode::Enforce, .. }
    ) {
        return None;
    }
    let mut held = HashMap::new();
    let non_empty: Vec<String> =
        session_ids.iter().filter(|id| !id.is_empty()).cloned().collect();
    let Ok(probes) = probe_session_owners(&non_empty).await else {
        return Some(held);
    };
    for (session_id, probe) in probes {
        let SessionOwnerProbe::Held { self_held: false, holder } = probe else { continue };
        let outcome = SessionClaimOutcome::Held { holder };
        if let Some(ClaimRefusalError::Held(err)) =
            claim_refusal(ownership, &session_id, Some(&outcome))
        {
            held.insert(session_id, err);
        }
    }
    Some(held)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionReclaimStatus {
    Claimed,
    None,
    Held,
    Failed,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReclaim {
    pub status: SessionReclaimStatus,
    pub refusal: Option<ClaimRefusalError>,
}

#[derive(Debug, Clone)]
struct ReclaimBackoff {
    attempts: u32,
    not_before: Instant,
}

type TranscriptResolver = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

struct ClaimSetInner {
    ownership: ResolvedSessionOwnership,
    transcript_of: Option<TranscriptResolver>,
    claims: HashMap<String, SessionOwnerClaim>,
    holds: HashSet<String>,
    pending: HashMap<String, Arc<tokio::sync::Notify>>,
    covered_by_pending: HashMap<String, String>,
    outcomes: HashMap<String, SessionClaimOutcome>,
    current: Option<String>,
    transitions: usize,
    transition_entry: Option<String>,
    closed: bool,
    reported: HashSet<String>,
    reclaims: HashMap<String, ReclaimBackoff>,
    reclaim_queued: HashSet<String>,
}

impl ClaimSetInner {
    fn mode(&self) -> SessionOwnershipMode {
        self.ownership.mode()
    }

    fn record(&mut self, session_id: &str, outcome: SessionClaimOutcome) {
        let retried = matches!(
            outcome,
            SessionClaimOutcome::Held { .. }
                | SessionClaimOutcome::Failed(_)
                | SessionClaimOutcome::None { skipped: Some(FailOpenReason::TimedOut) }
        );
        self.outcomes.insert(session_id.to_string(), outcome.clone());
        if !retried {
            self.reclaims.remove(session_id);
            return;
        }
        if matches!(outcome, SessionClaimOutcome::Held { .. }) {
            self.reclaims.insert(
                session_id.to_string(),
                ReclaimBackoff {
                    attempts: 0,
                    not_before: Instant::now() + Duration::from_millis(RECLAIM_HELD_FLOOR_MS),
                },
            );
            return;
        }
        let attempts = self.reclaims.get(session_id).map_or(0, |r| r.attempts);
        let shift = attempts.min(20);
        let delay = RECLAIM_BACKOFF_BASE_MS
            .saturating_mul(1u64 << shift)
            .min(RECLAIM_BACKOFF_CAP_MS);
        self.reclaims.insert(
            session_id.to_string(),
            ReclaimBackoff {
                attempts: attempts.saturating_add(1),
                not_before: Instant::now() + Duration::from_millis(delay),
            },
        );
    }

    fn record_transcript(&self, session_id: Option<&str>) {
        let Some(sid) = session_id.or(self.current.as_deref()) else { return };
        let Some(claim) = self.claims.get(sid) else { return };
        let Some(resolver) = &self.transcript_of else { return };
        if let Some(path) = resolver(sid) {
            record_session_transcript(claim, &path);
        }
    }

    fn settle(&mut self) -> Vec<SessionOwnerClaim> {
        if self.transitions > 0 || self.current.is_none() {
            return Vec::new();
        }
        let current = self.current.as_deref();
        let to_release: Vec<String> = self
            .claims
            .keys()
            .filter(|id| Some(id.as_str()) != current && !self.holds.contains(id.as_str()))
            .cloned()
            .collect();
        let mut released = Vec::with_capacity(to_release.len());
        for id in to_release {
            if let Some(c) = self.claims.remove(&id) {
                released.push(c);
            }
        }
        released
    }

    #[allow(clippy::result_large_err)]
    fn admit(&self, session_id: &str) -> Result<SessionClaimStatus, ClaimRefusalError> {
        let outcome = self.outcomes.get(session_id);
        if self.transitions == 0
            && let Some(refusal) = claim_refusal(self.ownership, session_id, outcome)
        {
            return Err(refusal);
        }
        Ok(outcome.map_or(SessionClaimStatus::None, SessionClaimOutcome::status))
    }

    fn report_without_claim(&mut self, site: &str, session_id: &str, held: bool) {
        let counter = if held {
            SessionOwnershipCounter::WriteWhileHeld
        } else {
            SessionOwnershipCounter::WriteWithoutClaim
        };
        count_session_ownership_event(counter, 1);
        let key = format!("{session_id} {site}");
        self.reported.insert(key);
    }
}

/// RAII transition guard returned by [`SessionClaimSet::transition`].
/// Dropping the outermost guard settles the claim set so only the current session stays claimed.
pub struct TransitionGuard {
    inner: Arc<Mutex<ClaimSetInner>>,
    open: bool,
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        let to_release = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.transitions = g.transitions.saturating_sub(1);
            if g.transitions == 0 {
                g.transition_entry = None;
            }
            g.settle()
        };
        for claim in to_release {
            claim.release();
        }
    }
}

/// Per-SessionManager claim set tracking active claims, transitions, write gates, and reclaims.
pub struct SessionClaimSet {
    inner: Arc<Mutex<ClaimSetInner>>,
}

impl std::fmt::Debug for SessionClaimSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("SessionClaimSet")
            .field("ownership", &g.ownership)
            .field("current", &g.current)
            .field("claims", &g.claims.keys().collect::<Vec<_>>())
            .field("transitions", &g.transitions)
            .field("closed", &g.closed)
            .finish()
    }
}

impl Drop for SessionClaimSet {
    fn drop(&mut self) {
        // Only count abandoned claims when the last owner of the set drops without calling release_all().
        if Arc::strong_count(&self.inner) != 1 {
            return;
        }
        let leftover: Vec<SessionOwnerClaim> = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let claims: Vec<SessionOwnerClaim> = g.claims.drain().map(|(_, c)| c).collect();
            let active = claims.iter().filter(|c| !c.is_released()).count() as u64;
            if active > 0 && !g.closed {
                count_session_ownership_event(SessionOwnershipCounter::ClaimsAbandoned, active);
            }
            claims
        };
        for claim in leftover {
            claim.release();
        }
    }
}

impl SessionClaimSet {
    pub fn new(
        ownership: ResolvedSessionOwnership,
        transcript_of: Option<TranscriptResolver>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClaimSetInner {
                ownership,
                transcript_of,
                claims: HashMap::new(),
                holds: HashSet::new(),
                pending: HashMap::new(),
                covered_by_pending: HashMap::new(),
                outcomes: HashMap::new(),
                current: None,
                transitions: 0,
                transition_entry: None,
                closed: false,
                reported: HashSet::new(),
                reclaims: HashMap::new(),
                reclaim_queued: HashSet::new(),
            })),
        }
    }

    pub fn exempt() -> Self {
        Self::new(ResolvedSessionOwnership::Exempt, None)
    }

    pub fn claiming(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.mode() != SessionOwnershipMode::Off
    }

    pub fn ownership(&self) -> ResolvedSessionOwnership {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.ownership
    }

    pub fn current_session_id(&self) -> Option<String> {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.current.clone()
    }

    pub fn session_ids(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.claims.keys().cloned().collect()
    }

    pub fn has(&self, session_id: &str) -> bool {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.claims.contains_key(session_id)
    }

    /// Record the manager's current session id. First bind settles; id change outside transition
    /// counts `bind_outside_transition`.
    pub fn bind(&self, session_id: &str) {
        let to_release = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = g.current.replace(session_id.to_string());
            let mut released = Vec::new();
            if previous.is_none() {
                released = g.settle();
            }
            if g.mode() != SessionOwnershipMode::Off
                && previous.as_deref().is_some_and(|p| p != session_id)
                && g.transitions == 0
            {
                count_session_ownership_event(SessionOwnershipCounter::BindOutsideTransition, 1);
            }
            released
        };
        for claim in to_release {
            claim.release();
        }
    }

    /// Claim `session_id` into this set.
    #[allow(clippy::result_large_err)]
    pub async fn claim(&self, session_id: &str) -> Result<SessionClaimStatus, ClaimRefusalError> {
        Self::claim_inner(&self.inner, session_id, false).await
    }

    #[allow(clippy::result_large_err)]
    async fn claim_inner(
        inner: &Arc<Mutex<ClaimSetInner>>,
        session_id: &str,
        reattempt: bool,
    ) -> Result<SessionClaimStatus, ClaimRefusalError> {
        enum ClaimStep {
            Ready(SessionClaimStatus),
            Wait(Arc<tokio::sync::Notify>),
            Proceed(ResolvedSessionOwnership, Option<SessionClaimOutcome>, Arc<tokio::sync::Notify>),
        }

        let step = {
            let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.mode() == SessionOwnershipMode::Off || g.closed {
                ClaimStep::Ready(SessionClaimStatus::None)
            } else if g.claims.contains_key(session_id) {
                ClaimStep::Ready(SessionClaimStatus::Claimed)
            } else if let Some(in_flight) = g.pending.get(session_id).cloned() {
                ClaimStep::Wait(in_flight)
            } else {
                let prev = if reattempt { g.outcomes.get(session_id).cloned() } else { None };
                let n = Arc::new(tokio::sync::Notify::new());
                g.pending.insert(session_id.to_string(), n.clone());
                ClaimStep::Proceed(g.ownership, prev, n)
            }
        };

        let (ownership, previous, notify) = match step {
            ClaimStep::Ready(status) => return Ok(status),
            ClaimStep::Wait(in_flight) => {
                in_flight.notified().await;
                let g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                return g.admit(session_id);
            }
            ClaimStep::Proceed(ownership, previous, notify) => (ownership, previous, notify),
        };

        let result = attempt_session_claim(ownership, session_id, previous.as_ref(), false).await;
        let outcome = result.outcome();
        let status = outcome.status();

        let (to_release, admit_res) = {
            let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.record(session_id, outcome);
            let mut extra_release = None;
            if let SessionClaimAttempt::Claimed(claim) = result {
                if reattempt && g.current.as_deref() != Some(session_id) && g.transitions == 0 {
                    g.outcomes.remove(session_id);
                    extra_release = Some(claim);
                } else {
                    extra_release = Self::add_locked(&mut g, claim).ok().flatten();
                }
            }
            g.pending.remove(session_id);
            notify.notify_waiters();
            if let Some(site) = g.covered_by_pending.remove(session_id)
                && status == SessionClaimStatus::Held
            {
                g.report_without_claim(&format!("claim in flight: {site}"), session_id, true);
            }
            (extra_release, g.admit(session_id))
        };
        if let Some(c) = to_release {
            c.release();
        }
        admit_res
    }

    /// Start a claim in the background (for sync `create` factories).
    pub fn claim_in_background(&self, session_id: String) {
        if !self.claiming() {
            return;
        }
        let inner = self.inner.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = Self::claim_inner(&inner, &session_id, false).await;
                let to_release = {
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if g.current.as_deref() != Some(session_id.as_str()) && g.transitions == 0 {
                        g.settle()
                    } else {
                        Vec::new()
                    }
                };
                for c in to_release {
                    c.release();
                }
            });
        }
    }

    pub fn note_outcome(&self, session_id: &str, outcome: SessionClaimOutcome) {
        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.record(session_id, outcome);
    }

    /// Wait for all in-flight claims and return the recorded status for the current session.
    pub async fn settled(&self) -> Option<SessionClaimStatus> {
        let waiters: Vec<Arc<tokio::sync::Notify>> = {
            let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.pending.values().cloned().collect()
        };
        for w in waiters {
            w.notified().await;
        }
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cur = g.current.as_deref()?;
        g.outcomes.get(cur).map(SessionClaimOutcome::status)
    }

    /// Gate for a manager about to be used for writing: waits for in-flight claims and returns
    /// enforce's refusal for the current id, if any.
    pub async fn refusal(&self) -> Option<ClaimRefusalError> {
        let waiters: Vec<Arc<tokio::sync::Notify>> = {
            let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.pending.values().cloned().collect()
        };
        for w in waiters {
            w.notified().await;
        }
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let cur = g.current.as_deref()?;
        claim_refusal(g.ownership, cur, g.outcomes.get(cur))
    }

    /// Turn-start re-attempt of the current session's claim (design §2.7, §13.1).
    /// Returns `None` immediately when there is nothing to wait for; under `Observe` runs in the
    /// background and returns `None`; under `Enforce` awaits and returns `Some(SessionReclaim)`.
    pub async fn reclaim_current(&self) -> Option<SessionReclaim> {
        let (session_id, enforced, in_flight) = {
            let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let session_id = g.current.clone()?;
            if g.mode() == SessionOwnershipMode::Off
                || g.closed
                || g.transitions > 0
                || g.claims.contains_key(&session_id)
            {
                return None;
            }
            let in_flight = g.pending.get(&session_id).cloned();
            let outcome = g.outcomes.get(&session_id);
            if in_flight.is_none() {
                match outcome {
                    None | Some(SessionClaimOutcome::Claimed) => return None,
                    Some(SessionClaimOutcome::None { skipped })
                        if *skipped != Some(FailOpenReason::TimedOut) =>
                    {
                        return None;
                    }
                    _ => {}
                }
            }
            let live = live_session_ownership_mode_for(g.mode());
            if live == SessionOwnershipMode::Off {
                return None;
            }
            let enforced = g.mode() == SessionOwnershipMode::Enforce
                && live == SessionOwnershipMode::Enforce;
            if let Some(waiter) = in_flight {
                if !enforced {
                    return None;
                }
                (session_id, enforced, Some(waiter))
            } else {
                let outcome = outcome?;
                let checks_every_turn = enforced
                    && matches!(
                        outcome,
                        SessionClaimOutcome::Held { .. } | SessionClaimOutcome::Failed(_)
                    );
                if !checks_every_turn
                    && let Some(backoff) = g.reclaims.get(&session_id)
                    && Instant::now() < backoff.not_before
                {
                    return None;
                }
                (session_id, enforced, None)
            }
        };

        if let Some(waiter) = in_flight {
            waiter.notified().await;
            return Some(Self::reclaim_result(&self.inner, &session_id));
        }

        if enforced {
            let _ = Self::claim_inner(&self.inner, &session_id, true).await;
            Some(Self::reclaim_result(&self.inner, &session_id))
        } else {
            let inner = self.inner.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = Self::claim_inner(&inner, &session_id, true).await;
                });
            }
            None
        }
    }

    fn reclaim_result(inner: &Arc<Mutex<ClaimSetInner>>, session_id: &str) -> SessionReclaim {
        let g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.current.as_deref() != Some(session_id) {
            return SessionReclaim { status: SessionReclaimStatus::None, refusal: None };
        }
        let outcome = g.outcomes.get(session_id);
        let status = match outcome {
            Some(SessionClaimOutcome::Claimed) => SessionReclaimStatus::Claimed,
            Some(SessionClaimOutcome::Held { .. }) => SessionReclaimStatus::Held,
            Some(SessionClaimOutcome::Failed(_)) => SessionReclaimStatus::Failed,
            Some(SessionClaimOutcome::None { skipped: Some(FailOpenReason::TimedOut) }) => {
                SessionReclaimStatus::TimedOut
            }
            _ => SessionReclaimStatus::None,
        };
        SessionReclaim { status, refusal: claim_refusal(g.ownership, session_id, outcome) }
    }

    /// Enforce's write gate for writes outside turns (title, rename, star, compaction, `/clear`,
    /// MCP controls, tool selection, `/drop`, extension/SDK append).
    #[allow(clippy::result_large_err)]
    pub fn refuse_write_if_refused(&self, session_id: Option<&str>) -> Result<(), ClaimRefusalError> {
        let (sid_to_reclaim, refusal) = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.mode() != SessionOwnershipMode::Enforce {
                return Ok(());
            }
            let Some(sid) = session_id.or(g.current.as_deref()).map(str::to_string) else {
                return Ok(());
            };
            if g.transitions > 0 && g.transition_entry.as_deref() != Some(sid.as_str()) {
                return Ok(());
            }
            if g.claims.contains_key(&sid) {
                return Ok(());
            }
            let outcome = g.outcomes.get(&sid);
            if !matches!(
                outcome,
                Some(SessionClaimOutcome::Held { .. } | SessionClaimOutcome::Failed(_))
            ) {
                return Ok(());
            }
            let Some(refusal) = claim_refusal(g.ownership, &sid, outcome) else {
                return Ok(());
            };
            let should_queue = !g.reclaim_queued.contains(&sid);
            if should_queue {
                g.reclaim_queued.insert(sid.clone());
            }
            (should_queue.then_some(sid), refusal)
        };
        if let Some(sid) = sid_to_reclaim {
            let inner = self.inner.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let should_run = {
                        let mut g =
                            inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        g.reclaim_queued.remove(&sid);
                        let backed_off =
                            g.reclaims.get(&sid).is_some_and(|b| Instant::now() < b.not_before);
                        !g.closed
                            && g.transitions == 0
                            && !g.pending.contains_key(&sid)
                            && !g.claims.contains_key(&sid)
                            && !backed_off
                    };
                    if should_run {
                        let _ = Self::claim_inner(&inner, &sid, true).await;
                    }
                });
            }
        }
        Err(refusal)
    }

    pub fn record_transcript(&self, session_id: Option<&str>) {
        let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        g.record_transcript(session_id);
    }

    /// Write-path detector called before a transcript write.
    /// Returns `Err(WriteCheckError::Refused(..))` under enforce, or
    /// `Err(WriteCheckError::StrictWithoutClaim(..))` under the strict test seam.
    #[allow(clippy::result_large_err)]
    pub fn check_write(
        &self,
        site: &str,
        session_id: Option<&str>,
    ) -> Result<(), WriteCheckError> {
        {
            let g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.mode() == SessionOwnershipMode::Off {
                return Ok(());
            }
            let Some(sid) = session_id.or(g.current.as_deref()) else {
                return Ok(());
            };
            if g.claims.contains_key(sid) {
                g.record_transcript(Some(sid));
                return Ok(());
            }
        }
        self.refuse_write_if_refused(session_id).map_err(WriteCheckError::Refused)?;

        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(sid) = session_id.or(g.current.as_deref()).map(str::to_string) else {
            return Ok(());
        };
        let outcome = g.outcomes.get(&sid).map(SessionClaimOutcome::status);
        if matches!(outcome, Some(SessionClaimStatus::None | SessionClaimStatus::Failed)) {
            return Ok(());
        }
        if g.pending.contains_key(&sid) {
            g.covered_by_pending.entry(sid).or_insert_with(|| site.to_string());
            return Ok(());
        }
        let held = outcome == Some(SessionClaimStatus::Held);
        g.report_without_claim(site, &sid, held);
        drop(g);
        if crate::ownership::mode::test_strict_write_detection() {
            return Err(WriteCheckError::StrictWithoutClaim(SessionWriteWithoutClaimError::new(
                site,
            )));
        }
        Ok(())
    }

    fn add_locked(
        g: &mut ClaimSetInner,
        claim: SessionOwnerClaim,
    ) -> Result<Option<SessionOwnerClaim>, &'static str> {
        if claim.is_released() {
            return Err("session_claim_released");
        }
        let sid = claim.session_id().to_string();
        if g.claims.contains_key(&sid) || g.closed {
            return Ok(Some(claim));
        }
        release_session_admissions(&claim);
        g.claims.insert(sid.clone(), claim);
        g.record_transcript(Some(&sid));
        if g.mode() != SessionOwnershipMode::Off
            && g.current.as_deref().is_some_and(|c| c != sid)
            && g.transitions == 0
        {
            count_session_ownership_event(
                SessionOwnershipCounter::TargetStagedOutsideTransition,
                1,
            );
        }
        Ok(None)
    }

    /// Take ownership of a claim (one claim per session id).
    pub fn add(&self, claim: SessionOwnerClaim) -> Result<(), &'static str> {
        let extra = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::add_locked(&mut g, claim)?
        };
        if let Some(c) = extra {
            c.release();
        }
        Ok(())
    }

    /// Open a nested transition; dropping the outermost guard settles the claim set.
    pub fn transition(&self) -> TransitionGuard {
        let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.transitions == 0 {
            g.transition_entry = g.current.clone();
        }
        g.transitions += 1;
        TransitionGuard { inner: self.inner.clone(), open: true }
    }

    pub fn settle(&self) {
        let to_release = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.settle()
        };
        for c in to_release {
            c.release();
        }
    }

    /// Deferred owner shutdown: keep `session_id` claimed while `finalization` runs, capped at
    /// `cap_ms` (default 60s). Reaching the cap counts `release_after_deferred_timeout`.
    pub fn hold_until<F>(&self, session_id: String, finalization: F, cap_ms: u64)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !g.claims.contains_key(&session_id) || g.holds.contains(&session_id) {
                return;
            }
            g.holds.insert(session_id.clone());
        }
        let inner = self.inner.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let timed_out =
                    tokio::time::timeout(Duration::from_millis(cap_ms), finalization).await.is_err();
                if timed_out {
                    count_session_ownership_event(
                        SessionOwnershipCounter::ReleaseAfterDeferredTimeout,
                        1,
                    );
                }
                let to_release = {
                    let mut g = inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !g.holds.remove(&session_id) {
                        None
                    } else if g.closed
                        || (g.transitions == 0 && g.current.as_deref() != Some(session_id.as_str()))
                    {
                        g.claims.remove(&session_id)
                    } else {
                        None
                    }
                };
                if let Some(c) = to_release {
                    c.release();
                }
            });
        }
    }

    /// `close()`: release every non-held claim immediately; held claims release when their hold ends.
    pub fn release_all(&self) {
        let to_release: Vec<SessionOwnerClaim> = {
            let mut g = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.closed = true;
            let keys: Vec<String> =
                g.claims.keys().filter(|k| !g.holds.contains(k.as_str())).cloned().collect();
            keys.into_iter().filter_map(|k| g.claims.remove(&k)).collect()
        };
        for c in to_release {
            c.release();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteCheckError {
    Refused(ClaimRefusalError),
    StrictWithoutClaim(SessionWriteWithoutClaimError),
}

impl fmt::Display for WriteCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(e) => fmt::Display::fmt(e, f),
            Self::StrictWithoutClaim(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteCheckError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{
        SessionOwnerBaseSurface, mode, reset_session_ownership_for_tests,
        session_ownership_counters,
    };
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn setup_home(m: SessionOwnershipMode) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        mode::with_test_hooks(|h| {
            h.home_override = Some(dir.path().to_path_buf());
            h.mode = Some(m);
            h.strict_write_detection = false;
            h.stats_db_path = None;
            h.prune_delay_ms = None;
        });
        crate::ownership::set_lock_backend_for_tests(None);
        let _ = reset_session_ownership_for_tests();
        dir
    }

    #[tokio::test]
    async fn transition_keeps_predecessor_until_settle_and_releases_on_commit_or_rollback() {
        let _guard =
            crate::ownership::tests::TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home(SessionOwnershipMode::Enforce);
        let ownership = ResolvedSessionOwnership::Claim {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            mode: SessionOwnershipMode::Enforce,
        };
        let set = SessionClaimSet::new(ownership, None);
        set.bind("sess-a");
        assert_eq!(set.claim("sess-a").await.unwrap(), SessionClaimStatus::Claimed);
        assert!(set.has("sess-a"));

        // Commit rotation: sess-a -> sess-b.
        {
            let _t = set.transition();
            assert_eq!(set.claim("sess-b").await.unwrap(), SessionClaimStatus::Claimed);
            assert!(set.has("sess-a") && set.has("sess-b"));
            set.bind("sess-b");
            assert!(set.has("sess-a") && set.has("sess-b"), "predecessor stays until transition drops");
        }
        assert!(!set.has("sess-a"), "predecessor released on commit");
        assert!(set.has("sess-b"));

        // Rollback rotation: target sess-c claimed, bind stays on sess-b.
        {
            let _t = set.transition();
            assert_eq!(set.claim("sess-c").await.unwrap(), SessionClaimStatus::Claimed);
            assert!(set.has("sess-b") && set.has("sess-c"));
        }
        assert!(set.has("sess-b"));
        assert!(!set.has("sess-c"), "rolled-back target released");

        set.release_all();
        reset_session_ownership_for_tests().unwrap();
    }

    #[tokio::test]
    async fn detector_splits_write_while_held_and_write_without_claim() {
        let _guard =
            crate::ownership::tests::TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home(SessionOwnershipMode::Observe);
        let ownership = ResolvedSessionOwnership::Claim {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            mode: SessionOwnershipMode::Observe,
        };
        let set = SessionClaimSet::new(ownership, None);
        set.bind("unclaimed-1");
        set.check_write("append", None).unwrap();
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::WriteWithoutClaim], 1);
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::WriteWhileHeld], 0);

        set.note_outcome("held-1", SessionClaimOutcome::Held { holder: None });
        set.check_write("append", Some("held-1")).unwrap();
        assert_eq!(session_ownership_counters()[&SessionOwnershipCounter::WriteWhileHeld], 1);

        // Strict test seam rejects writes without claim.
        mode::with_test_hooks(|h| h.strict_write_detection = true);
        let err = set.check_write("append", None).unwrap_err();
        assert!(matches!(err, WriteCheckError::StrictWithoutClaim(_)));
        mode::with_test_hooks(|h| h.strict_write_detection = false);

        set.release_all();
        reset_session_ownership_for_tests().unwrap();
    }

    #[tokio::test]
    async fn write_gate_refuses_held_session_in_enforce_but_allows_transition_target() {
        let _guard =
            crate::ownership::tests::TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _dir = setup_home(SessionOwnershipMode::Enforce);
        let ownership = ResolvedSessionOwnership::Claim {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            mode: SessionOwnershipMode::Enforce,
        };
        let set = SessionClaimSet::new(ownership, None);
        set.bind("held-sess");
        set.note_outcome("held-sess", SessionClaimOutcome::Held { holder: None });

        let err = set.refuse_write_if_refused(None).unwrap_err();
        assert!(matches!(err, ClaimRefusalError::Held(_)));

        // Inside a transition, the entry session is still refused, while the new target is allowed.
        {
            let _t = set.transition();
            assert!(set.refuse_write_if_refused(Some("held-sess")).is_err());
            assert!(set.refuse_write_if_refused(Some("new-target")).is_ok());
        }

        // Lowering live mode to observe drops refusal immediately.
        mode::with_test_hooks(|h| h.mode = Some(SessionOwnershipMode::Observe));
        assert!(set.refuse_write_if_refused(None).is_ok());

        set.release_all();
        reset_session_ownership_for_tests().unwrap();
    }
}
