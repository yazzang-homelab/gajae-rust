//! `gjc session owners [--json]` core report collection & rendering.
//!
//! 1:1 Rust port of upstream `packages/coding-agent/src/cli/session-owners-cli.ts`.
//! Read-only: probes sidecar locks and reads holder records without claiming,
//! breaking, or rewriting anything, and never creates the owners directory.

use crate::ownership::holder::SessionOwnerHolder;
use crate::ownership::operator_error::OperatorError;
use crate::ownership::{
    OwnersDirectoryPresence, SessionOwnerRecordState, SessionOwnerSidecar,
    SessionOwnerSidecarState, SessionOwnershipError, inspect_session_owners,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ANCESTORS: usize = 64;

/// Walk parent PIDs up to [`MAX_ANCESTORS`] (stopping at PID 1, unreadable `/proc`, or cycle).
pub fn process_ancestors() -> HashSet<u32> {
    let mut ancestors = HashSet::new();
    let mut pid = parent_pid_of_self();
    while let Some(p) = pid {
        if p <= 1 || !ancestors.insert(p) || ancestors.len() >= MAX_ANCESTORS {
            break;
        }
        pid = parent_pid_of(p);
    }
    ancestors
}

#[cfg(unix)]
fn parent_pid_of_self() -> Option<u32> {
    // SAFETY: `getppid` is always safe and infallible on Unix.
    let ppid = unsafe { libc::getppid() };
    u32::try_from(ppid).ok().filter(|&p| p > 1)
}

#[cfg(not(unix))]
fn parent_pid_of_self() -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn parent_pid_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_linux_stat_ppid(&stat)
}

#[cfg(not(target_os = "linux"))]
fn parent_pid_of(_pid: u32) -> Option<u32> {
    None
}

/// Parse field 4 (`ppid`) from Linux `/proc/<pid>/stat`, safely skipping `comm` containing spaces or `)`.
pub(crate) fn parse_linux_stat_ppid(stat: &str) -> Option<u32> {
    let close = stat.rfind(')')?;
    let after = stat.get(close + 1..)?;
    let mut fields = after.split_whitespace();
    let _state = fields.next()?;
    let ppid: i64 = fields.next()?.parse().ok()?;
    u32::try_from(ppid).ok().filter(|&p| p > 0)
}

/// One held session row in [`SessionOwnersReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnerRow {
    pub key: String,
    pub state: SessionOwnerSidecarState,
    #[serde(rename = "self")]
    pub self_held: bool,
    pub record: SessionOwnerRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<SessionOwnerHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone_pid: Option<u32>,
    /// Held by this process or one of its ancestors (a gjc whose shell ran this command).
    pub process_tree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
}

/// Complete report for `gjc session owners [--json]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnersReport {
    pub directory: OwnersDirectoryPresence,
    pub sidecars: usize,
    pub records: usize,
    pub unrecognized: usize,
    pub disk_bytes: u64,
    pub owners: Vec<SessionOwnerRow>,
}

/// Actionable refusal for `gjc session owners`: fixed message + machine code, never a stack or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnersCommandFailure {
    pub code: String,
    pub message: String,
}

impl OwnersCommandFailure {
    pub fn from_ownership_error(err: &SessionOwnershipError) -> Self {
        Self {
            code: err.code.clone(),
            message: err
                .operator_message()
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string()),
        }
    }

    pub fn from_errno(errno: &str) -> Self {
        Self {
            code: errno.to_string(),
            message: format!("gjc could not read the session owners directory ({errno})."),
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn parse_rfc3339_ms(ts: &str) -> Option<u64> {
    let dt = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    u64::try_from(dt.timestamp_millis()).ok()
}

fn sidecar_to_row(
    sidecar: SessionOwnerSidecar,
    ancestors: &HashSet<u32>,
    now_ms: u64,
) -> SessionOwnerRow {
    let age_ms = sidecar
        .holder
        .as_ref()
        .and_then(|h| h.claimed_at.as_deref())
        .and_then(parse_rfc3339_ms)
        .and_then(|claimed| now_ms.checked_sub(claimed));
    let process_tree = sidecar.self_held
        || sidecar
            .holder
            .as_ref()
            .is_some_and(|h| h.host.is_none() && ancestors.contains(&h.pid));
    SessionOwnerRow {
        key: sidecar.key,
        state: sidecar.state,
        self_held: sidecar.self_held,
        record: sidecar.record,
        session_id: sidecar.session_id,
        holder: sidecar.holder,
        gone_pid: sidecar.gone_pid,
        process_tree,
        age_ms,
    }
}

/// Collect a read-only [`SessionOwnersReport`] at `now_ms` (defaults to current wall-clock ms).
pub async fn collect_session_owners_report(
    now_ms: Option<u64>,
) -> Result<SessionOwnersReport, OwnersCommandFailure> {
    let now = now_ms.unwrap_or_else(now_epoch_ms);
    let inventory = inspect_session_owners(None)
        .await
        .map_err(|e| OwnersCommandFailure::from_ownership_error(&e))?;
    let ancestors = process_ancestors();
    let owners = inventory
        .held
        .into_iter()
        .map(|sidecar| sidecar_to_row(sidecar, &ancestors, now))
        .collect();
    Ok(SessionOwnersReport {
        directory: inventory.directory,
        sidecars: inventory.sidecars,
        records: inventory.records,
        unrecognized: inventory.unrecognized,
        disk_bytes: inventory.disk_bytes,
        owners,
    })
}

/// Format byte sizes matching upstream `@gajae-code/utils` `formatBytes`.
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let kib = bytes as f64 / 1024.0;
    if kib < 1024.0 {
        return format!("{kib:.1} KB");
    }
    let mib = kib / 1024.0;
    if mib < 1024.0 {
        return format!("{mib:.1} MB");
    }
    let gib = mib / 1024.0;
    format!("{gib:.1} GB")
}

/// Format elapsed milliseconds matching upstream `@gajae-code/utils` `formatDuration`.
pub fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let total_hours = total_mins / 60;
    let hours = total_hours % 24;
    let days = total_hours / 24;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if total_hours > 0 {
        if mins > 0 {
            format!("{total_hours}h {mins}m")
        } else {
            format!("{total_hours}h")
        }
    } else if total_mins > 0 {
        if secs > 0 {
            format!("{total_mins}m {secs}s")
        } else {
            format!("{total_mins}m")
        }
    } else {
        format!("{secs}s")
    }
}

fn owner_line(owner: &SessionOwnerRow) -> String {
    let mut fields = vec![
        owner
            .session_id
            .as_deref()
            .unwrap_or(owner.key.as_str())
            .to_string(),
    ];
    if owner.state == SessionOwnerSidecarState::Unknown {
        fields.push("lock state unknown".to_string());
    }
    if let Some(holder) = &owner.holder {
        fields.push(holder.surface.to_string());
        fields.push(format!("pid {}", holder.pid));
        if let Some(host) = &holder.host {
            fields.push(format!("host {host}"));
        }
        if let Some(age_ms) = owner.age_ms {
            fields.push(format!("held {}", format_duration(age_ms)));
        }
        if let Some(ver) = &holder.gjc_version {
            fields.push(format!("gjc {ver}"));
        }
        if owner.self_held {
            fields.push("this process".to_string());
        }
    } else if owner.record == SessionOwnerRecordState::HolderGone {
        let pid_str = owner
            .gone_pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        fields.push(format!("holder pid {pid_str} is gone (record is stale)"));
    } else {
        fields.push(format!("another gjc process (record {})", owner.record.as_str()));
    }
    format!("  {}", fields.join("  "))
}

/// Render human-readable output lines for `gjc session owners`.
pub fn render_session_owners_text(report: &SessionOwnersReport) -> Vec<String> {
    if report.directory == OwnersDirectoryPresence::Missing && report.owners.is_empty() {
        return vec![
            "No session owners directory: no session has been claimed under this home.".to_string(),
        ];
    }
    let mut summary = format!(
        "Sidecars: {}, records: {}, on disk: {}",
        report.sidecars,
        report.records,
        format_bytes(report.disk_bytes)
    );
    if report.unrecognized > 0 {
        summary.push_str(&format!(", unrecognized entries: {}", report.unrecognized));
    }
    let mut lines = vec![summary];
    let tree: Vec<&SessionOwnerRow> = report.owners.iter().filter(|o| o.process_tree).collect();
    let others: Vec<&SessionOwnerRow> = report.owners.iter().filter(|o| !o.process_tree).collect();

    lines.push("Held by this process tree:".to_string());
    if tree.is_empty() {
        lines.push("  none".to_string());
    } else {
        lines.extend(tree.into_iter().map(owner_line));
    }

    lines.push("Held by other processes:".to_string());
    if others.is_empty() {
        lines.push("  none".to_string());
    } else {
        lines.extend(others.into_iter().map(owner_line));
    }
    lines
}

/// Render `{ "ok": true, ...report }` pretty JSON for `gjc session owners --json`.
pub fn render_session_owners_json(report: &SessionOwnersReport) -> String {
    let mut obj = serde_json::to_value(report).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(map) = obj.as_object_mut() {
        let mut ordered = serde_json::Map::new();
        ordered.insert("ok".into(), serde_json::Value::Bool(true));
        for (k, v) in map.iter() {
            ordered.insert(k.clone(), v.clone());
        }
        obj = serde_json::Value::Object(ordered);
    }
    serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{\"ok\":true}".to_string())
}

/// Render `{ "ok": false, "reason": "session_owners_unavailable", "code": ... }` pretty JSON.
pub fn render_session_owners_error_json(failure: &OwnersCommandFailure) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "ok": false,
        "reason": "session_owners_unavailable",
        "code": failure.code,
    }))
    .unwrap_or_else(|_| "{\"ok\":false,\"reason\":\"session_owners_unavailable\"}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::holder::{SessionOwnerBaseSurface, SessionOwnerSurface};

    #[test]
    fn parse_linux_stat_ppid_handles_spaces_and_parens_in_comm() {
        let line = "1234 (weird (proc) name) S 42 1234 1234 0 -1 4194304";
        assert_eq!(parse_linux_stat_ppid(line), Some(42));
    }

    #[test]
    fn render_missing_directory_returns_exact_upstream_message() {
        let report = SessionOwnersReport {
            directory: OwnersDirectoryPresence::Missing,
            sidecars: 0,
            records: 0,
            unrecognized: 0,
            disk_bytes: 0,
            owners: Vec::new(),
        };
        assert_eq!(
            render_session_owners_text(&report),
            vec!["No session owners directory: no session has been claimed under this home."]
        );
    }

    #[test]
    fn render_text_and_json_cover_self_other_and_stale_holder() {
        let report = SessionOwnersReport {
            directory: OwnersDirectoryPresence::Present,
            sidecars: 2,
            records: 2,
            unrecognized: 1,
            disk_bytes: 512,
            owners: vec![
                SessionOwnerRow {
                    key: "k1".into(),
                    state: SessionOwnerSidecarState::Held,
                    self_held: true,
                    record: SessionOwnerRecordState::Verified,
                    session_id: Some("sess-self".into()),
                    holder: Some(SessionOwnerHolder {
                        pid: 100,
                        surface: SessionOwnerSurface::new(SessionOwnerBaseSurface::Terminal),
                        host: None,
                        claimed_at: Some("2026-06-01T00:00:00.000Z".into()),
                        gjc_version: Some("0.22.5".into()),
                    }),
                    gone_pid: None,
                    process_tree: true,
                    age_ms: Some(65_000),
                },
                SessionOwnerRow {
                    key: "k2".into(),
                    state: SessionOwnerSidecarState::Held,
                    self_held: false,
                    record: SessionOwnerRecordState::HolderGone,
                    session_id: Some("sess-stale".into()),
                    holder: None,
                    gone_pid: Some(99999),
                    process_tree: false,
                    age_ms: None,
                },
            ],
        };
        let lines = render_session_owners_text(&report);
        assert_eq!(
            lines[0],
            "Sidecars: 2, records: 2, on disk: 512 B, unrecognized entries: 1"
        );
        assert_eq!(lines[1], "Held by this process tree:");
        assert!(lines[2].contains("sess-self") && lines[2].contains("terminal") && lines[2].contains("pid 100") && lines[2].contains("held 1m 5s") && lines[2].contains("gjc 0.22.5") && lines[2].contains("this process"));
        assert_eq!(lines[3], "Held by other processes:");
        assert!(lines[4].contains("sess-stale") && lines[4].contains("holder pid 99999 is gone (record is stale)"));

        let parsed: serde_json::Value = serde_json::from_str(&render_session_owners_json(&report)).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["sidecars"], 2);
        assert_eq!(parsed["owners"][0]["self"], true);
        assert_eq!(parsed["owners"][0]["processTree"], true);
    }
}
