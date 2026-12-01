//! edit 도구의 일치 탐색: 정확 일치 → 공백/따옴표/대시 정규화 줄 단위 슬라이딩 윈도우 fuzzy.
//!
//! 원본 `crates/pi-edit/src/fuzzy.rs`의 `find_match` 흐름과 상수를 따른다. 유사도는
//! 줄 단위 `1 - levenshtein/maxLen`의 평균이며(문자 단위), 들여쓰기 깊이를 포함한 1차 점수가
//! 임계값 미만이고 `FALLBACK_THRESHOLD` 이상이면 깊이를 무시한 2차 점수와 비교해 큰 쪽을 쓴다.

use gjc_hot::{count_newlines, find};

pub const DEFAULT_FUZZY_THRESHOLD: f64 = 0.95;
const FALLBACK_THRESHOLD: f64 = 0.8;
const OCCURRENCE_PREVIEW_CONTEXT: usize = 5;
const OCCURRENCE_PREVIEW_MAX_LEN: usize = 80;
pub const MAX_RECORDED_MATCHES: usize = 5;
const DOMINANT_FUZZY_MIN_CONFIDENCE: f64 = 0.97;
const DOMINANT_FUZZY_DELTA: f64 = 0.08;
/// (파일 줄 수 × 대상 줄 수)가 이 값을 넘으면 fuzzy 탐색을 건너뛴다(입력 상한).
const MAX_FUZZY_LINE_PAIRS: usize = 3_000_000;

/// 일치 후보.
#[derive(Debug, Clone)]
pub struct FuzzyMatch {
    pub actual_text: String,
    pub start_index: usize,
    /// 1 기반 시작 줄.
    pub start_line: usize,
    pub confidence: f64,
}

/// 탐색 결과.
#[derive(Debug, Default)]
pub struct MatchOutcome {
    pub matched: Option<FuzzyMatch>,
    pub closest: Option<FuzzyMatch>,
    /// 정확 일치가 여러 개일 때 그 개수.
    pub occurrences: Option<usize>,
    pub occurrence_previews: Vec<String>,
    pub fuzzy_matches: Option<usize>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn format_preview_window(lines: &[&str], center: usize) -> String {
    let start = center.saturating_sub(OCCURRENCE_PREVIEW_CONTEXT);
    let end = lines.len().min(center + OCCURRENCE_PREVIEW_CONTEXT + 1);
    let mut out = Vec::new();
    for (offset, line) in lines.get(start..end).unwrap_or_default().iter().enumerate() {
        let shown = if utf16_len(line) > OCCURRENCE_PREVIEW_MAX_LEN {
            let mut units = 0;
            let mut text = String::new();
            for ch in line.chars() {
                let w = ch.len_utf16();
                if units + w > OCCURRENCE_PREVIEW_MAX_LEN - 1 {
                    break;
                }
                text.push(ch);
                units += w;
            }
            text.push('…');
            text
        } else {
            (*line).to_string()
        };
        out.push(format!("  {} | {shown}", start + offset + 1));
    }
    out.join("\n")
}

fn line_number_at(content: &str, index: usize) -> usize {
    count_newlines(content.as_bytes().get(..index).unwrap_or_default()) + 1
}

fn exact_outcome(content: &str, target: &str) -> Option<MatchOutcome> {
    let hay = content.as_bytes();
    let needle = target.as_bytes();
    let mut first = None;
    let mut occurrences = 0usize;
    let mut recorded = Vec::new();
    let mut search_start = 0usize;
    while search_start <= hay.len().saturating_sub(needle.len()) {
        let Some(rel) = find(hay.get(search_start..)?, needle) else { break };
        let index = search_start + rel;
        first.get_or_insert(index);
        occurrences += 1;
        if recorded.len() < MAX_RECORDED_MATCHES {
            recorded.push(index);
        }
        search_start = index + needle.len();
    }
    let first = first?;
    if occurrences > 1 {
        let lines: Vec<&str> = content.split('\n').collect();
        let previews = recorded.iter().map(|&i| format_preview_window(&lines, line_number_at(content, i) - 1)).collect();
        return Some(MatchOutcome { occurrences: Some(occurrences), occurrence_previews: previews, ..MatchOutcome::default() });
    }
    Some(MatchOutcome {
        matched: Some(FuzzyMatch { actual_text: target.to_string(), start_index: first, start_line: line_number_at(content, first), confidence: 1.0 }),
        ..MatchOutcome::default()
    })
}

fn leading_ws(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// 따옴표/대시/공백 접기 정규화(앞뒤 공백 제거 포함).
fn normalize_for_fuzzy(line: &str) -> Vec<char> {
    let trimmed = line.trim();
    let mut out = Vec::with_capacity(trimmed.len());
    let mut in_space = false;
    for ch in trimmed.chars() {
        let mapped = match ch {
            '"' | '\u{201E}' | '\u{201F}' | '\u{AB}' | '\u{BB}' => '"',
            '\'' | '\u{201A}' | '\u{201B}' | '`' | '\u{B4}' => '\'',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            ' ' | '\t' => ' ',
            other => other,
        };
        if mapped == ' ' {
            if in_space {
                continue;
            }
            in_space = true;
        } else {
            in_space = false;
        }
        out.push(mapped);
    }
    out
}

struct Prepared {
    indent: usize,
    non_empty: bool,
    body: Vec<char>,
}

fn prepare(lines: &[&str]) -> Vec<Prepared> {
    lines
        .iter()
        .map(|l| {
            let non_empty = !l.trim().is_empty();
            Prepared { indent: leading_ws(l), non_empty, body: if non_empty { normalize_for_fuzzy(l) } else { Vec::new() } }
        })
        .collect()
}

fn relative_depths(lines: &[Prepared], depths: &mut Vec<usize>) {
    depths.clear();
    let min_indent = lines.iter().filter(|l| l.non_empty).map(|l| l.indent).min().unwrap_or(0);
    let unit = lines.iter().filter(|l| l.non_empty && l.indent > min_indent).map(|l| l.indent - min_indent).min().unwrap_or(1);
    depths.extend(lines.iter().map(|l| if l.non_empty { ((l.indent - min_indent) as f64 / unit as f64).round() as usize } else { 0 }));
}

fn levenshtein(a: &[char], b: &[char], row: &mut Vec<usize>) -> usize {
    let (longer, shorter) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if shorter.is_empty() {
        return longer.len();
    }
    row.clear();
    row.extend(0..=shorter.len());
    for (i, &lc) in longer.iter().enumerate() {
        let mut diagonal = row.first().copied().unwrap_or(0);
        if let Some(r0) = row.first_mut() {
            *r0 = i + 1;
        }
        for (j, &sc) in shorter.iter().enumerate() {
            let cell = j + 1;
            let above = row.get(cell).copied().unwrap_or(0);
            let left = row.get(cell - 1).copied().unwrap_or(0);
            let v = if lc == sc { diagonal } else { (above + 1).min(left + 1).min(diagonal + 1) };
            if let Some(slot) = row.get_mut(cell) {
                *slot = v;
            }
            diagonal = above;
        }
    }
    row.get(shorter.len()).copied().unwrap_or(0)
}

/// `"<depth>|body"` 또는 `"|body"` 비교 형태를 `out`에 쓴다.
fn write_norm(out: &mut Vec<char>, line: &Prepared, depth: Option<usize>) {
    out.clear();
    if let Some(d) = depth {
        out.extend(d.to_string().chars());
    }
    out.push('|');
    out.extend_from_slice(&line.body);
}

struct Best {
    best: Option<FuzzyMatch>,
    above_threshold: usize,
    second_best: f64,
}

#[allow(clippy::too_many_arguments)]
fn best_core(content_lines: &[&str], content_prep: &[Prepared], target_prep: &[Prepared], offsets: &[usize], threshold: f64, include_depth: bool) -> Best {
    let tlen = target_prep.len();
    let mut depths = Vec::with_capacity(tlen);
    if include_depth {
        relative_depths(target_prep, &mut depths);
    }
    let mut target_norm: Vec<Vec<char>> = Vec::with_capacity(tlen);
    for (i, line) in target_prep.iter().enumerate() {
        let mut v = Vec::new();
        write_norm(&mut v, line, include_depth.then(|| depths.get(i).copied().unwrap_or(0)));
        target_norm.push(v);
    }
    let mut best: Option<FuzzyMatch> = None;
    let mut best_score = -1.0f64;
    let mut second = -1.0f64;
    let mut above = 0usize;
    let mut scratch: Vec<char> = Vec::new();
    let mut row: Vec<usize> = Vec::new();
    let last_start = content_lines.len().saturating_sub(tlen);
    for start in 0..=last_start {
        let Some(window) = content_prep.get(start..start + tlen) else { break };
        if include_depth {
            relative_depths(window, &mut depths);
        }
        let mut sum = 0.0f64;
        for (i, (tn, line)) in target_norm.iter().zip(window).enumerate() {
            write_norm(&mut scratch, line, include_depth.then(|| depths.get(i).copied().unwrap_or(0)));
            let max_len = tn.len().max(scratch.len());
            let sim = if max_len == 0 || *tn == scratch { 1.0 } else { 1.0 - levenshtein(tn, &scratch, &mut row) as f64 / max_len as f64 };
            sum += sim;
        }
        let score = sum / tlen as f64;
        if score >= threshold {
            above += 1;
        }
        if score > best_score {
            second = best_score;
            best_score = score;
            let start_index = offsets.get(start).copied().unwrap_or(0);
            best = Some(FuzzyMatch {
                actual_text: content_lines.get(start..start + tlen).unwrap_or_default().join("\n"),
                start_index,
                start_line: start + 1,
                confidence: score,
            });
        } else if score > second {
            second = score;
        }
    }
    Best { best, above_threshold: above, second_best: second }
}

fn best_fuzzy(content: &str, target: &str, threshold: f64) -> Best {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let target_lines: Vec<&str> = target.split('\n').collect();
    if target.is_empty() || target_lines.len() > content_lines.len() || content_lines.len().saturating_mul(target_lines.len()) > MAX_FUZZY_LINE_PAIRS {
        return Best { best: None, above_threshold: 0, second_best: 0.0 };
    }
    let mut offsets = Vec::with_capacity(content_lines.len());
    let mut off = 0usize;
    for (i, l) in content_lines.iter().enumerate() {
        offsets.push(off);
        off += l.len() + usize::from(i + 1 < content_lines.len());
    }
    let content_prep = prepare(&content_lines);
    let target_prep = prepare(&target_lines);
    let mut result = best_core(&content_lines, &content_prep, &target_prep, &offsets, threshold, true);
    let try_fallback = result.best.as_ref().is_some_and(|b| b.confidence < threshold && b.confidence >= FALLBACK_THRESHOLD);
    if try_fallback {
        let without = best_core(&content_lines, &content_prep, &target_prep, &offsets, threshold, false);
        let better = match (&without.best, &result.best) {
            (Some(c), Some(b)) => c.confidence > b.confidence,
            (Some(_), None) => true,
            _ => false,
        };
        if better {
            result = without;
        }
    }
    result
}

/// `target`을 `content`에서 찾는다: 정확 일치가 먼저, `allow_fuzzy`이면 fuzzy.
/// 정확 일치가 2개 이상이면 `occurrences`/`occurrence_previews`만 채운다.
pub fn find_match(content: &str, target: &str, allow_fuzzy: bool, threshold: f64) -> MatchOutcome {
    if target.is_empty() {
        return MatchOutcome::default();
    }
    if let Some(exact) = exact_outcome(content, target) {
        return exact;
    }
    let r = best_fuzzy(content, target, threshold);
    let Some(best) = r.best else { return MatchOutcome::default() };
    if allow_fuzzy && best.confidence >= threshold {
        if r.above_threshold == 1 {
            return MatchOutcome { matched: Some(best.clone()), closest: Some(best), ..MatchOutcome::default() };
        }
        if r.above_threshold > 1 && best.confidence >= DOMINANT_FUZZY_MIN_CONFIDENCE && best.confidence - r.second_best >= DOMINANT_FUZZY_DELTA {
            return MatchOutcome {
                matched: Some(best.clone()),
                closest: Some(best),
                fuzzy_matches: Some(r.above_threshold),
                ..MatchOutcome::default()
            };
        }
    }
    MatchOutcome { closest: Some(best), fuzzy_matches: Some(r.above_threshold), ..MatchOutcome::default() }
}

// ─── 들여쓰기 보정 ─────────────────────────────────────────────

struct IndentProfile {
    non_empty: usize,
    mixed: bool,
    /// 들여쓰기 문자(`' '` 또는 `'\t'`)가 하나로 통일되어 있으면 그 문자.
    ch: Option<char>,
}

fn indent_profile(text: &str) -> IndentProfile {
    let mut non_empty = 0;
    let mut spaces = false;
    let mut tabs = false;
    let mut mixed = false;
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        non_empty += 1;
        let ws: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let has_s = ws.contains(' ');
        let has_t = ws.contains('\t');
        if has_s && has_t {
            mixed = true;
        }
        spaces |= has_s;
        tabs |= has_t;
    }
    let ch = match (spaces, tabs) {
        (true, false) => Some(' '),
        (false, true) => Some('\t'),
        _ => None,
    };
    IndentProfile { non_empty, mixed, ch }
}

/// `old_text`(작성자 의도)와 파일에서 실제로 일치한 `actual_text`의 균일한 들여쓰기 차이만큼
/// `new_text`를 이동한다. 탭↔스페이스 변환은 하지 않는다(그 경우 `new_text` 그대로).
pub fn adjust_indentation(old_text: &str, actual_text: &str, new_text: &str) -> String {
    if old_text == actual_text {
        return new_text.to_string();
    }
    let old_lines: Vec<&str> = old_text.split('\n').collect();
    let new_lines: Vec<&str> = new_text.split('\n').collect();
    if old_lines.len() == new_lines.len() && old_lines.iter().zip(&new_lines).all(|(a, b)| a.trim() == b.trim()) {
        return new_text.to_string();
    }
    let old = indent_profile(old_text);
    let actual = indent_profile(actual_text);
    let new = indent_profile(new_text);
    if old.non_empty == 0 || actual.non_empty == 0 || new.non_empty == 0 || old.mixed || actual.mixed || new.mixed {
        return new_text.to_string();
    }
    if let (Some(o), Some(a)) = (old.ch, actual.ch)
        && o != a
    {
        return new_text.to_string();
    }
    let actual_lines: Vec<&str> = actual_text.split('\n').collect();
    let mut delta: Option<isize> = None;
    for (o, a) in old_lines.iter().zip(&actual_lines) {
        if o.trim().is_empty() || a.trim().is_empty() {
            continue;
        }
        let cur = leading_ws(a) as isize - leading_ws(o) as isize;
        match delta {
            None => delta = Some(cur),
            Some(d) if d != cur => return new_text.to_string(),
            _ => {}
        }
    }
    let Some(delta) = delta else { return new_text.to_string() };
    if delta == 0 {
        return new_text.to_string();
    }
    if let (Some(n), Some(a)) = (new.ch, actual.ch)
        && n != a
    {
        return new_text.to_string();
    }
    let indent_char = actual.ch.or(old.ch).unwrap_or(' ');
    new_text
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                return line.to_string();
            }
            if delta > 0 {
                let mut s: String = std::iter::repeat_n(indent_char, delta as usize).collect();
                s.push_str(line);
                s
            } else {
                let remove = ((-delta) as usize).min(leading_ws(line));
                line.chars().skip(remove).collect()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_single_match() {
        let o = find_match("a\nb\nc", "b", false, 0.95);
        let m = o.matched.expect("일치");
        assert_eq!((m.start_index, m.start_line, m.confidence), (2, 2, 1.0));
    }

    #[test]
    fn exact_multiple_reports_occurrences_with_previews() {
        let o = find_match("x\nfoo\ny\nfoo\n", "foo", true, 0.95);
        assert_eq!(o.occurrences, Some(2));
        assert!(o.matched.is_none());
        assert!(o.occurrence_previews[0].contains("  2 | foo"));
    }

    #[test]
    fn fuzzy_matches_whitespace_and_quote_differences() {
        let content = "fn main() {\n    let  x = \u{201E}hi\u{201F};\n}\n";
        let o = find_match(content, "let x = \"hi\";", true, 0.9);
        assert!(o.matched.is_some(), "{o:?}");
    }

    #[test]
    fn fuzzy_disabled_never_matches_inexact() {
        let o = find_match("    let x = 1;\n", "let x = 2;", false, 0.95);
        assert!(o.matched.is_none());
        assert!(o.closest.is_some());
    }

    #[test]
    fn indentation_follows_actual_text() {
        let out = adjust_indentation("foo()\nbar()", "    foo()\n    bar()", "baz()\nqux()");
        assert_eq!(out, "    baz()\n    qux()");
        assert_eq!(adjust_indentation("foo()", "foo()", "bar()"), "bar()");
    }
}
