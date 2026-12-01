//! 파일 경로 퍼지 탐색(원본 `crates/pi-natives/src/fd.rs`의 `fuzzyFind`).
//! 원본은 `pi-walker`로 걷는다. 여기서는 `ignore` 꾸러미로 같은 조건(숨김 포함·`.git`·`node_modules` 건너뜀·
//! 심볼릭 링크 따라감·경로순)으로 걷는다. 차이: `.gitignore`는 탐색 뿌리 아래 것만 적용하고(원본은 저장소 안이면 윗 디렉터리 것도),
//! 전역 gitignore·공유 탐색 캐시는 없다.

use std::borrow::Cow;
use std::path::Path;

use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuzzyFindMatch {
    /// 탐색 뿌리 기준 상대 경로(`/` 구분, 디렉터리는 끝에 `/`).
    pub path: String,
    pub is_directory: bool,
    pub score: u32,
}

pub struct FuzzyFindOptions {
    pub query: String,
    pub path: String,
    pub hidden: bool,
    pub gitignore: bool,
    pub max_results: usize,
}

fn nfc_normalize(value: &str) -> Cow<'_, str> {
    match is_nfc_quick(value.chars()) {
        IsNormalized::Yes => Cow::Borrowed(value),
        _ => Cow::Owned(value.nfc().collect()),
    }
}

fn normalize_fuzzy_text(value: &str) -> String {
    nfc_normalize(value)
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '/' | '\\' | '.' | '_' | '-'))
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

const HANGUL_SYLLABLE_BASE: u32 = 0xac00;
const HANGUL_SYLLABLE_COUNT: u32 = 11_172;
const SYLLABLES_PER_INITIAL: u32 = 588;

const INITIAL_COMPAT_JAMO: [char; 19] =
    ['ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ'];

fn hangul_initial_jamo(ch: char) -> Option<char> {
    let offset = (ch as u32).checked_sub(HANGUL_SYLLABLE_BASE)?;
    if offset >= HANGUL_SYLLABLE_COUNT {
        return None;
    }
    Some(INITIAL_COMPAT_JAMO[(offset / SYLLABLES_PER_INITIAL) as usize])
}

fn fuzzy_char_matches(query_ch: char, target_ch: char) -> bool {
    query_ch == target_ch || hangul_initial_jamo(target_ch) == Some(query_ch)
}

fn fuzzy_subsequence_score(query_chars: &[char], target: &str) -> u32 {
    if query_chars.is_empty() {
        return 1;
    }
    let mut query_index = 0usize;
    let mut gaps = 0u32;
    let mut last_match_index: Option<usize> = None;
    for (target_index, target_ch) in target.chars().enumerate() {
        if query_index >= query_chars.len() {
            break;
        }
        if fuzzy_char_matches(query_chars[query_index], target_ch) {
            if let Some(last) = last_match_index
                && target_index > last + 1
            {
                gaps = gaps.saturating_add(1);
            }
            last_match_index = Some(target_index);
            query_index += 1;
        }
    }
    if query_index != query_chars.len() {
        return 0;
    }
    40u32.saturating_sub(gaps.saturating_mul(5)).max(1)
}

fn score_fuzzy_path(path: &str, is_directory: bool, query_lower: &str, normalized_query: &str, query_chars: &[char]) -> u32 {
    if query_lower.is_empty() {
        return if is_directory { 11 } else { 1 };
    }
    // 경로 모양 질의(구분자 포함)일 때만 전체 경로와 견준다. 일반 질의는 파일 이름만 본다.
    let query_has_slash = query_lower.contains('/') || query_lower.contains('\\');
    let file_name = Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path);
    let lower_file_name = nfc_normalize(file_name).to_lowercase();

    let mut score = if lower_file_name == query_lower {
        120
    } else if lower_file_name.starts_with(query_lower) {
        100
    } else if lower_file_name.contains(query_lower) {
        80
    } else if !query_has_slash {
        let f = fuzzy_subsequence_score(query_chars, &normalize_fuzzy_text(file_name));
        if f > 0 { 50 + f } else { 0 }
    } else {
        let lower_path = nfc_normalize(path).to_lowercase();
        if lower_path.contains(query_lower) {
            60
        } else {
            let f = fuzzy_subsequence_score(query_chars, &normalize_fuzzy_text(file_name));
            if f > 0 {
                50 + f
            } else {
                let normalized_path = normalize_fuzzy_text(path);
                let path_fuzzy = if normalized_path == normalized_query { 40 } else { fuzzy_subsequence_score(query_chars, &normalized_path) };
                if path_fuzzy > 0 { 30 + path_fuzzy } else { 0 }
            }
        }
    };
    if is_directory && score > 0 {
        score += 10;
    }
    score
}

/// 질의에 맞는 파일·디렉터리를 점수 내림차순·경로 오름차순으로 최대 `max_results`개 돌려준다.
/// 탐색 뿌리가 디렉터리가 아니면 `None`(원본은 약속 거부).
pub fn fuzzy_find(options: &FuzzyFindOptions) -> Option<Vec<FuzzyFindMatch>> {
    let root = Path::new(&options.path);
    if !root.is_dir() {
        return None;
    }
    if options.max_results == 0 {
        return Some(Vec::new());
    }
    let query_lower = nfc_normalize(options.query.trim()).to_lowercase().replace('\\', "/");
    let normalized_query = normalize_fuzzy_text(&query_lower);
    let query_chars: Vec<char> = normalized_query.chars().collect();
    if !query_lower.is_empty() && normalized_query.is_empty() {
        return Some(Vec::new());
    }

    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!options.hidden)
        .follow_links(true)
        .ignore(options.gitignore)
        .git_ignore(options.gitignore)
        .git_exclude(options.gitignore)
        .git_global(false)
        .parents(false)
        .require_git(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| {
            let name = e.file_name();
            name != ".git" && name != "node_modules"
        });
    let mut scored: Vec<FuzzyFindMatch> = Vec::new();
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Some(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let is_directory = ft.is_dir();
        let Ok(rel) = entry.path().strip_prefix(root) else { continue };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let score = score_fuzzy_path(&rel, is_directory, &query_lower, &normalized_query, &query_chars);
        if score == 0 {
            continue;
        }
        let path = if is_directory { format!("{rel}/") } else { rel };
        scored.push(FuzzyFindMatch { path, is_directory, score });
    }
    scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    scored.truncate(options.max_results);
    Some(scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 초성_인접이_간격보다_앞선다() {
        let q: Vec<char> = "ㅎㄱ".chars().collect();
        let q2: Vec<char> = "ㅎ모".chars().collect();
        let adjacent = fuzzy_subsequence_score(&q, "한글모음txt");
        let gapped = fuzzy_subsequence_score(&q2, "한글모음txt");
        assert!(adjacent > gapped && gapped > 0);
    }

    #[test]
    fn 한글_초성_19개() {
        for (i, j) in INITIAL_COMPAT_JAMO.iter().enumerate() {
            let c = char::from_u32(HANGUL_SYLLABLE_BASE + i as u32 * SYLLABLES_PER_INITIAL).unwrap();
            assert_eq!(hangul_initial_jamo(c), Some(*j));
        }
        assert_eq!(hangul_initial_jamo('a'), None);
    }
}
