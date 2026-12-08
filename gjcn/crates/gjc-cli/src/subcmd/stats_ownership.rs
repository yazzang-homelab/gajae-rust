//! `gjc stats` session ownership telemetry summary wrapper.
//!
//! Delegates SQLite reads and summary formatting to `gjc_session::ownership_stats`.
//! Wired into `gjc-cli/src/subcmd/stats.rs` in Wave 2.

use gjc_session::ownership_stats::{
    SessionOwnershipStats, format_session_ownership_summary, read_session_ownership_stats,
};
use std::path::Path;

/// Read session ownership stats from `stats.db` since `cutoff_ms` (0 for all time).
pub fn read_stats(db_path: &Path, cutoff_ms: i64) -> Option<SessionOwnershipStats> {
    read_session_ownership_stats(db_path, cutoff_ms)
}

/// Format human-readable ownership telemetry lines for `gjc stats`.
pub fn format_summary(stats: &SessionOwnershipStats) -> Vec<String> {
    format_session_ownership_summary(stats)
}
