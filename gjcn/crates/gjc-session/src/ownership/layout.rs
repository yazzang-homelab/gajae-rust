//! Where session claims live and how their files are named.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/session-owners-layout.ts`.
//! Leaf module with no native lock or storage imports so `gjc doctor` and the ownership core
//! share one definition.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The owners directory, relative to the trusted home.
pub const SESSION_OWNERS_RELATIVE_DIR: &str = ".gjc/runtime/session-owners";
pub const SESSION_OWNER_SIDECAR_SUFFIX: &str = ".session-owner";
pub const SESSION_OWNER_RECORD_SUFFIX: &str = ".owner.json";

/// Relative path helper using platform path separators.
pub fn session_owners_relative_path() -> PathBuf {
    PathBuf::from(".gjc").join("runtime").join("session-owners")
}

/// Whether `key` matches `SESSION_OWNER_KEY_NAME` (`/^(?:h-[0-9a-f]{32}|(?!h-)[a-z0-9_-]{1,128})$/`).
pub fn is_valid_session_owner_key_name(key: &str) -> bool {
    if let Some(hex) = key.strip_prefix("h-") {
        return hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    (1..=128).contains(&key.len())
        && key.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwnerEntryKind {
    Sidecar { key: String },
    Record { key: String },
    Unrecognized,
}

/// Classify one directory entry. Only a regular file with a well-formed key is a sidecar or record.
pub fn classify_session_owner_entry(name: &str, is_file: bool) -> SessionOwnerEntryKind {
    if is_file {
        if let Some(key) = name.strip_suffix(SESSION_OWNER_SIDECAR_SUFFIX)
            && is_valid_session_owner_key_name(key)
        {
            return SessionOwnerEntryKind::Sidecar { key: key.to_string() };
        }
        if let Some(key) = name.strip_suffix(SESSION_OWNER_RECORD_SUFFIX)
            && is_valid_session_owner_key_name(key)
        {
            return SessionOwnerEntryKind::Record { key: key.to_string() };
        }
    }
    SessionOwnerEntryKind::Unrecognized
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionOwnerEntryCounts {
    pub sidecars: usize,
    pub records: usize,
    pub unrecognized: usize,
}

/// Count a directory's entries from `readdir` file types alone: no lock, no stat per entry.
pub fn count_session_owner_entries(directory: &Path) -> io::Result<SessionOwnerEntryCounts> {
    let mut counts = SessionOwnerEntryCounts::default();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        let name = entry.file_name();
        let kind = classify_session_owner_entry(&name.to_string_lossy(), is_file);
        match kind {
            SessionOwnerEntryKind::Sidecar { .. } => counts.sidecars += 1,
            SessionOwnerEntryKind::Record { .. } => counts.records += 1,
            SessionOwnerEntryKind::Unrecognized => counts.unrecognized += 1,
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_name_validation_matches_upstream_regex() {
        assert!(is_valid_session_owner_key_name("abc_123-def"));
        assert!(is_valid_session_owner_key_name("h-0123456789abcdef0123456789abcdef"));
        assert!(!is_valid_session_owner_key_name(""));
        assert!(!is_valid_session_owner_key_name("ABC"));
        assert!(!is_valid_session_owner_key_name("h-short"));
        assert!(!is_valid_session_owner_key_name("h-0123456789abcdef0123456789abcdeG"));
        assert!(!is_valid_session_owner_key_name("h-not-a-hash"));
        assert!(!is_valid_session_owner_key_name(&"a".repeat(129)));
        assert!(is_valid_session_owner_key_name(&"a".repeat(128)));
    }

    #[test]
    fn classify_and_count_entries() {
        assert_eq!(
            classify_session_owner_entry("abc.session-owner", true),
            SessionOwnerEntryKind::Sidecar { key: "abc".into() }
        );
        assert_eq!(
            classify_session_owner_entry("abc.session-owner", false),
            SessionOwnerEntryKind::Unrecognized
        );
        assert_eq!(
            classify_session_owner_entry("abc.owner.json", true),
            SessionOwnerEntryKind::Record { key: "abc".into() }
        );
        assert_eq!(
            classify_session_owner_entry("required-protocol", true),
            SessionOwnerEntryKind::Unrecognized
        );
    }
}
