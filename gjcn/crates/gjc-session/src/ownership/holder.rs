//! Who holds a session, and how that is said: holder types, `SessionHeldError`, and warning text.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-owner-holder.ts`.
//! Leaf module with no lock or storage imports.

use serde::{Deserialize, Serialize};
use std::fmt;

/// All valid base surfaces.
pub const SESSION_OWNER_SURFACES: &[&str] =
    &["app", "terminal", "print", "sdk-host", "acp-host", "sdk"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionOwnerBaseSurface {
    App,
    Terminal,
    Print,
    SdkHost,
    AcpHost,
    Sdk,
}

impl SessionOwnerBaseSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Terminal => "terminal",
            Self::Print => "print",
            Self::SdkHost => "sdk-host",
            Self::AcpHost => "acp-host",
            Self::Sdk => "sdk",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "app" => Some(Self::App),
            "terminal" => Some(Self::Terminal),
            "print" => Some(Self::Print),
            "sdk-host" => Some(Self::SdkHost),
            "acp-host" => Some(Self::AcpHost),
            "sdk" => Some(Self::Sdk),
            _ => None,
        }
    }

    pub const fn noun(self) -> &'static str {
        match self {
            Self::App => "the Gajae Code app",
            Self::Terminal => "another terminal",
            Self::Print => "a gjc -p run",
            Self::SdkHost => "an SDK session host",
            Self::AcpHost => "an ACP session host",
            Self::Sdk => "an application using the gjc SDK",
        }
    }

    pub const fn marker(self) -> &'static str {
        match self {
            Self::App => "in app",
            Self::Terminal => "in terminal",
            Self::Print => "in gjc -p",
            Self::SdkHost | Self::AcpHost => "in session host",
            Self::Sdk => "in SDK app",
        }
    }
}

/// Where the holder runs; a subagent child carries its parent's surface plus ` (subagent)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionOwnerSurface {
    pub base: SessionOwnerBaseSurface,
    pub subagent: bool,
}

impl SessionOwnerSurface {
    pub const fn new(base: SessionOwnerBaseSurface) -> Self {
        Self { base, subagent: false }
    }

    pub const fn subagent(base: SessionOwnerBaseSurface) -> Self {
        Self { base, subagent: true }
    }

    pub fn parse(value: &str) -> Option<Self> {
        if let Some(prefix) = value.strip_suffix(" (subagent)") {
            Some(Self { base: SessionOwnerBaseSurface::parse(prefix)?, subagent: true })
        } else {
            Some(Self { base: SessionOwnerBaseSurface::parse(value)?, subagent: false })
        }
    }

    pub fn as_string(self) -> String {
        if self.subagent {
            format!("{} (subagent)", self.base.as_str())
        } else {
            self.base.as_str().to_string()
        }
    }
}

impl From<SessionOwnerBaseSurface> for SessionOwnerSurface {
    fn from(base: SessionOwnerBaseSurface) -> Self {
        Self::new(base)
    }
}

impl fmt::Display for SessionOwnerSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.base.as_str())?;
        if self.subagent {
            f.write_str(" (subagent)")?;
        }
        Ok(())
    }
}

impl Serialize for SessionOwnerSurface {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_string())
    }
}

impl<'de> Deserialize<'de> for SessionOwnerSurface {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid session owner surface: {s}")))
    }
}

/// Whether `value` is a valid session owner surface string.
pub fn is_session_owner_surface(value: &str) -> bool {
    SessionOwnerSurface::parse(value).is_some()
}

/// A session id that may be quoted in text (`/^[A-Za-z0-9_-]{1,128}$/`).
pub fn is_safe_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A host name that may be shown (`/^[A-Za-z0-9][A-Za-z0-9.-]{0,252}$/`).
pub fn is_safe_session_host(host: &str) -> bool {
    let bytes = host.as_bytes();
    (1..=253).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

/// A verified holder: its lock is held, and (on this host) its pid and incarnation match its record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOwnerHolder {
    pub surface: SessionOwnerSurface,
    pub pid: u32,
    /// Present only when the holder runs on another host, whose pid cannot be checked here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gjc_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
}

/// The holder as a remote client is told it, in a broker lifecycle error: surface and pid only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOwnerHolderSummary {
    pub surface: SessionOwnerSurface,
    pub pid: u32,
}

/// Validate a holder struct and extract `{ surface, pid }` summary (host name stays out).
pub fn session_owner_holder_summary(holder: &SessionOwnerHolder) -> Option<SessionOwnerHolderSummary> {
    if holder.pid == 0 {
        return None;
    }
    Some(SessionOwnerHolderSummary { surface: holder.surface, pid: holder.pid })
}

/// Validate an untrusted JSON value into a `SessionOwnerHolderSummary`.
pub fn session_owner_holder_summary_from_value(
    value: &serde_json::Value,
) -> Option<SessionOwnerHolderSummary> {
    let obj = value.as_object()?;
    let surface = SessionOwnerSurface::parse(obj.get("surface")?.as_str()?)?;
    let pid_f = obj.get("pid")?.as_u64()?;
    if pid_f == 0 || pid_f > u64::from(u32::MAX) {
        return None;
    }
    Some(SessionOwnerHolderSummary { surface, pid: pid_f as u32 })
}

/// How a holder is named to a person (design §3.4).
pub fn session_owner_holder_phrase(holder: Option<&SessionOwnerHolder>) -> String {
    let Some(holder) = holder else {
        return "another gjc process".to_string();
    };
    if holder.pid == 0 {
        return "another gjc process".to_string();
    }
    if let Some(host) = &holder.host {
        return if is_safe_session_host(host) {
            format!("a gjc process on {host} (pid {})", holder.pid)
        } else {
            "another gjc process".to_string()
        };
    }
    let noun = holder.surface.base.noun();
    if holder.surface.subagent {
        format!("a subagent of {noun} (pid {})", holder.pid)
    } else {
        format!("{noun} (pid {})", holder.pid)
    }
}

/// The holder as the SDK message names it (design §3.3).
fn session_owner_holder_label(holder: Option<&SessionOwnerHolder>) -> Option<String> {
    let holder = holder?;
    if holder.pid == 0 {
        return None;
    }
    match &holder.host {
        None => Some(format!("{}, pid {}", holder.surface, holder.pid)),
        Some(host) if is_safe_session_host(host) => {
            Some(format!("a gjc process on {host}, pid {}", holder.pid))
        }
        Some(_) => None,
    }
}

fn is_disallowed_shell_char(c: char) -> bool {
    // Matches JS /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/u
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

/// One shell word for a path in a printed command; `None` for text no terminal should print.
fn shell_word(value: &str) -> Option<String> {
    if value.is_empty() || value.chars().any(is_disallowed_shell_char) {
        return None;
    }
    let plain = !value.starts_with('-')
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b',' | b'-')
        });
    if plain {
        Some(value.to_string())
    } else {
        Some(format!("'{}'", value.replace('\'', "'\\''")))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ForkCommandOptions<'a> {
    pub print: bool,
    pub source: Option<&'a str>,
    pub session_dir: Option<&'a str>,
}

/// The CLI command that continues a held session in a copy (design §3.3).
pub fn session_held_fork_command(session_id: &str, options: ForkCommandOptions<'_>) -> Option<String> {
    if !is_safe_session_id(session_id) {
        return None;
    }
    let source = match options.source {
        None => session_id.to_string(),
        Some(s) => shell_word(s)?,
    };
    let session_dir = match options.session_dir {
        None => None,
        Some(d) => Some(shell_word(d)?),
    };
    let flags = match session_dir {
        None => String::new(),
        Some(d) => format!("--session-dir {d} "),
    };
    if options.print {
        Some(format!("gjc -p {flags}--fork {source} \"<message>\""))
    } else {
        Some(format!("gjc {flags}--fork {source}"))
    }
}

/// Structured terminal warning for a session another process holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeldWarning {
    pub heading: String,
    pub lines: Vec<String>,
}

/// The terminal warning for a session another process holds (design §3.1).
pub fn session_held_warning(error: &SessionHeldError) -> SessionHeldWarning {
    let subject = if is_safe_session_id(&error.session_id) {
        let short: String = error.session_id.chars().take(8).collect();
        format!("Session {short}")
    } else {
        "This session".to_string()
    };
    SessionHeldWarning {
        heading: "This session is open in another process".to_string(),
        lines: vec![
            format!("{subject} is open for writing in {}.", session_owner_holder_phrase(error.holder.as_ref())),
            "Only one process can write a session at a time.".to_string(),
        ],
    }
}

/// What a launch or the TUI says after Fork (design §3.1).
pub fn session_held_forked_notice(error: &SessionHeldError) -> String {
    format!(
        "Forked into a new session. The original stays with {}.",
        session_owner_holder_phrase(error.holder.as_ref())
    )
}

/// The short marker a session list shows on a row another process holds: `in terminal`, etc.
pub fn session_owner_holder_marker(holder: Option<&SessionOwnerHolder>) -> &'static str {
    let Some(holder) = holder else {
        return "in use";
    };
    if holder.host.is_some() {
        return "in use";
    }
    if holder.surface.subagent {
        return "in subagent";
    }
    holder.surface.base.marker()
}

/// A session another live process holds for writing.
/// Display / machine code is `"session_held"`; `operator_message` is fixed and path-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeldError {
    pub session_id: String,
    pub holder: Option<SessionOwnerHolder>,
    pub operator_message: String,
}

impl SessionHeldError {
    pub const CODE: &'static str = "session_held";

    pub fn new(session_id: impl Into<String>, holder: Option<SessionOwnerHolder>) -> Self {
        let session_id = session_id.into();
        let subject = if is_safe_session_id(&session_id) {
            let short: String = session_id.chars().take(8).collect();
            format!("Session {short}")
        } else {
            "This session".to_string()
        };
        let label = session_owner_holder_label(holder.as_ref());
        let where_text = match label {
            Some(l) => format!("another process ({l})"),
            None => "another gjc process".to_string(),
        };
        let operator_message = format!(
            "{subject} is open for writing in {where_text}. Only one process can write a session at a time."
        );
        Self { session_id, holder, operator_message }
    }

    pub const fn code(&self) -> &'static str {
        Self::CODE
    }
}

impl fmt::Display for SessionHeldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::CODE)
    }
}

impl std::error::Error for SessionHeldError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_phrases_and_markers_match_upstream() {
        assert_eq!(session_owner_holder_phrase(None), "another gjc process");
        let term = SessionOwnerHolder {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            pid: 4242,
            host: None,
            gjc_version: None,
            claimed_at: None,
        };
        assert_eq!(session_owner_holder_phrase(Some(&term)), "another terminal (pid 4242)");
        assert_eq!(session_owner_holder_marker(Some(&term)), "in terminal");

        let sub = SessionOwnerHolder {
            surface: SessionOwnerSurface::subagent(SessionOwnerBaseSurface::App),
            pid: 99,
            host: None,
            gjc_version: None,
            claimed_at: None,
        };
        assert_eq!(
            session_owner_holder_phrase(Some(&sub)),
            "a subagent of the Gajae Code app (pid 99)"
        );
        assert_eq!(session_owner_holder_marker(Some(&sub)), "in subagent");

        let remote = SessionOwnerHolder {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            pid: 4242,
            host: Some("build-box".into()),
            gjc_version: None,
            claimed_at: None,
        };
        assert_eq!(
            session_owner_holder_phrase(Some(&remote)),
            "a gjc process on build-box (pid 4242)"
        );
        assert_eq!(session_owner_holder_marker(Some(&remote)), "in use");

        let bad_host = SessionOwnerHolder {
            host: Some("bad host\n".into()),
            ..remote.clone()
        };
        assert_eq!(session_owner_holder_phrase(Some(&bad_host)), "another gjc process");
    }

    #[test]
    fn session_held_error_and_fork_command_match_upstream() {
        let holder = SessionOwnerHolder {
            surface: SessionOwnerBaseSurface::Terminal.into(),
            pid: 4242,
            host: None,
            gjc_version: None,
            claimed_at: None,
        };
        let err = SessionHeldError::new("0198a1b2-3c4d-7e5f", Some(holder));
        assert_eq!(err.to_string(), "session_held");
        assert_eq!(
            err.operator_message,
            "Session 0198a1b2 is open for writing in another process (terminal, pid 4242). Only one process can write a session at a time."
        );
        let warn = session_held_warning(&err);
        assert_eq!(warn.heading, "This session is open in another process");
        assert_eq!(
            warn.lines[0],
            "Session 0198a1b2 is open for writing in another terminal (pid 4242)."
        );

        assert_eq!(
            session_held_fork_command(
                "0198a1b2-3c4d",
                ForkCommandOptions { print: true, source: None, session_dir: None }
            )
            .as_deref(),
            Some("gjc -p --fork 0198a1b2-3c4d \"<message>\"")
        );
        assert_eq!(
            session_held_fork_command(
                "0198a1b2-3c4d",
                ForkCommandOptions {
                    print: false,
                    source: Some("/tmp/my session's.jsonl"),
                    session_dir: Some("/tmp/dir"),
                }
            )
            .as_deref(),
            Some("gjc --session-dir /tmp/dir --fork '/tmp/my session'\\''s.jsonl'")
        );
    }
}
