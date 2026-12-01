//! 아카이브·SQLite 경로 해석이 같이 쓰는 도우미. 원본 `findUniqueSuffixMatch`·`prependSuffixResolutionNotice`(`read.ts:1153-1220`).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// 접미 일치로 풀린 경로(`suffixResolution`).
#[derive(Debug, Clone)]
pub(super) struct SuffixResolution {
    pub from: String,
    pub to: String,
}

impl SuffixResolution {
    /// `details.suffixResolution`.
    pub fn insert_into(&self, details: &mut Map<String, Value>) {
        details.insert("suffixResolution".into(), json!({ "from": self.from, "to": self.to }));
    }
}

/// 원본 `prependSuffixResolutionNotice`.
pub(super) fn prepend_suffix_notice(text: String, suffix: Option<&SuffixResolution>) -> String {
    let Some(s) = suffix else { return text };
    let notice = format!("[Path '{}' not found; resolved to '{}' via suffix match]", s.from, s.to);
    if text.is_empty() { notice } else { format!("{notice}\n{text}") }
}

/// 원본 `findUniqueSuffixMatch`: `**/<경로>`에 맞는 항목이 정확히 하나일 때만 돌려준다(파일·디렉터리 모두, 숨김 포함, gitignore 존중).
/// 5초 안에 못 끝내면 조용히 포기한다.
pub(super) fn find_unique_suffix_match(raw_path: &str, cwd: &Path) -> Option<(PathBuf, String)> {
    let mut normalized = raw_path.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    let normalized = normalized.trim_end_matches('/').to_string();
    if normalized.is_empty() {
        return None;
    }
    let matcher = globset::GlobBuilder::new(&format!("**/{normalized}")).literal_separator(true).build().ok()?.compile_matcher();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut wb = ignore::WalkBuilder::new(cwd);
    wb.hidden(false).require_git(false).follow_links(false).filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    let mut found: Vec<String> = Vec::new();
    for entry in wb.build() {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(cwd) else { continue };
        if matcher.is_match(rel) {
            found.push(rel.to_string_lossy().into_owned());
            if found.len() > 1 {
                return None;
            }
        }
    }
    let only = found.pop()?;
    Some((cwd.join(&only), only))
}
