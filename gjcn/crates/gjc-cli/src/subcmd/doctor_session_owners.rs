//! `gjc doctor` session ownership checks wrapper (`session.owners.holders` & `session.owners.sidecars`).
//!
//! Delegates all sidecar counting and 250ms `holder_gone` recheck logic to
//! `gjc_session::doctor_owners`. Wired into `gjc-cli/src/subcmd/doctor.rs` in Wave 2.

use gjc_session::doctor_owners::{
    DoctorOwnerCheck, DoctorOwnerProbeReceipt, SESSION_OWNER_RECHECK_MS,
    collect_session_owners_doctor_checks, collect_session_owners_probe,
};
use std::path::Path;

/// Collect `session.owners.holders` and `session.owners.sidecars` checks for `gjc doctor`.
pub async fn collect_checks_async(home_dir: Option<&Path>) -> Vec<DoctorOwnerCheck> {
    collect_session_owners_doctor_checks(home_dir, SESSION_OWNER_RECHECK_MS).await
}

/// Run the standalone `session-owners` doctor probe receipt (for subprocess probe invocation).
pub async fn collect_probe_receipt_async() -> DoctorOwnerProbeReceipt {
    collect_session_owners_probe(SESSION_OWNER_RECHECK_MS).await
}

/// Synchronous wrapper for `gjc doctor` collectors running on a sync thread.
pub fn collect_checks(home_dir: Option<&Path>) -> Vec<DoctorOwnerCheck> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(collect_checks_async(home_dir))),
        Err(_) => tokio::runtime::Runtime::new()
            .map(|rt| rt.block_on(collect_checks_async(home_dir)))
            .unwrap_or_default(),
    }
}
