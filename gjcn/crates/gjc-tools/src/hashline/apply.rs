//! hashline 편집 적용과 앵커 불일치 오류. 원본 `hashline/apply.ts`, `hashline/anchors.ts`.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::{
    Anchor, Cursor, HL_BODY_SEP, HashMismatch, HashlineEdit, MISMATCH_CONTEXT, MISMATCH_RELOCATE_WINDOW, RANGE_INTERIOR_HASH, compute_line_hash, js_trim,
};

/// 적용 옵션.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplyOptions {
    /// 원본 설정 `edit.hashlineAutoDropPureInsertDuplicates`(기본 false).
    pub auto_drop_pure_insert_duplicates: bool,
}

/// 적용 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    pub lines: String,
    pub first_changed_line: Option<usize>,
    pub warnings: Vec<String>,
}

/// 적용 오류. `Display`가 원본 오류 메시지와 같다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    /// 일반 오류(범위 밖 줄 등).
    Message(String),
    /// 앵커 해시 불일치(`HashlineMismatchError`). 파일 줄들을 함께 들고 있다.
    Mismatch { mismatches: Vec<HashMismatch>, file_lines: Vec<String> },
}

impl ApplyError {
    pub fn message(&self) -> String {
        match self {
            Self::Message(m) => m.clone(),
            Self::Mismatch { mismatches, file_lines } => format_mismatch_message(mismatches, file_lines),
        }
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

fn line_at(file_lines: &[String], line: usize) -> &str {
    line.checked_sub(1).and_then(|i| file_lines.get(i)).map_or("", String::as_str)
}

/// 오래된 앵커의 내용이 옮겨 간 줄: 창 안에서 앵커 해시와 같은 해시를 가진 줄이 정확히 하나일 때만.
fn find_relocated_line(m: &HashMismatch, file_lines: &[String]) -> Option<usize> {
    let lo = m.line.saturating_sub(MISMATCH_RELOCATE_WINDOW).max(1);
    let hi = (m.line + MISMATCH_RELOCATE_WINDOW).min(file_lines.len());
    let mut found: Option<usize> = None;
    for n in lo..=hi {
        if n == m.line || compute_line_hash(line_at(file_lines, n)) != m.expected {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(n);
    }
    found
}

struct MismatchView {
    relocations: HashMap<usize, usize>,
    display_lines: Vec<usize>,
}

fn build_mismatch_view(mismatches: &[HashMismatch], file_lines: &[String]) -> MismatchView {
    let mut relocations = HashMap::new();
    let mut display: BTreeSet<usize> = BTreeSet::new();
    for m in mismatches {
        let lo = m.line.saturating_sub(MISMATCH_CONTEXT).max(1);
        let hi = (m.line + MISMATCH_CONTEXT).min(file_lines.len());
        display.extend(lo..=hi);
        if let Some(r) = find_relocated_line(m, file_lines) {
            relocations.insert(m.line, r);
            display.insert(r);
        }
    }
    MismatchView { relocations, display_lines: display.into_iter().collect() }
}

fn rejection_header(mismatches: &[HashMismatch], relocations: &HashMap<usize, usize>) -> Vec<String> {
    let noun = if mismatches.len() > 1 { "anchors do" } else { "anchor does" };
    let mut header = vec![
        format!("Edit rejected: {} {noun} not match the current file (marked *).", mismatches.len()),
        "The edit was NOT applied, please use the updated file content shown below, and issue another edit tool-call.".to_string(),
    ];
    if !relocations.is_empty() {
        let mut moves: Vec<String> = Vec::new();
        for m in mismatches {
            if let Some(target) = relocations.get(&m.line) {
                let s = format!("{}{} -> {}{}", m.line, m.expected, target, m.expected);
                if !moves.contains(&s) {
                    moves.push(s);
                }
            }
        }
        header.push(format!("Likely moved (marked >; verify the content before reusing): {}.", moves.join(", ")));
    }
    header
}

/// 원본 `HashlineMismatchError.formatMessage`.
pub fn format_mismatch_message(mismatches: &[HashMismatch], file_lines: &[String]) -> String {
    let mismatch_set: HashSet<usize> = mismatches.iter().map(|m| m.line).collect();
    let view = build_mismatch_view(mismatches, file_lines);
    let relocated: HashSet<usize> = view.relocations.values().copied().collect();
    let mut lines = rejection_header(mismatches, &view.relocations);
    let mut previous: Option<usize> = None;
    for n in view.display_lines {
        if previous.is_some_and(|p| n > p + 1) {
            lines.push("...".to_string());
        }
        previous = Some(n);
        let text = line_at(file_lines, n);
        let marker = if mismatch_set.contains(&n) {
            '*'
        } else if relocated.contains(&n) {
            '>'
        } else {
            ' '
        };
        lines.push(format!("{marker}{n}{}{HL_BODY_SEP}{text}", compute_line_hash(text)));
    }
    lines.join("\n")
}

fn edit_anchors(edit: &HashlineEdit) -> Option<&Anchor> {
    match edit {
        HashlineEdit::Delete { anchor, .. } => Some(anchor),
        HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(a) | Cursor::AfterAnchor(a), .. } => Some(a),
        HashlineEdit::Insert { .. } => None,
    }
}

/// 모든 앵커의 해시를 검증한다. 불일치는 모아서 돌려주고, 범위 밖 줄은 즉시 오류다.
fn validate_anchors(edits: &[HashlineEdit], file_lines: &[String]) -> Result<Vec<HashMismatch>, ApplyError> {
    let mut mismatches = Vec::new();
    for edit in edits {
        let Some(anchor) = edit_anchors(edit) else { continue };
        if anchor.line < 1 || anchor.line > file_lines.len() {
            return Err(ApplyError::Message(format!("Line {} does not exist (file has {} lines)", anchor.line, file_lines.len())));
        }
        if anchor.hash == RANGE_INTERIOR_HASH {
            continue;
        }
        let actual = compute_line_hash(line_at(file_lines, anchor.line));
        if actual != anchor.hash {
            mismatches.push(HashMismatch { line: anchor.line, expected: anchor.hash.clone(), actual: actual.to_string() });
        }
    }
    Ok(mismatches)
}

/// 앵커 하나를 파일에 대고 검증한다(원본 `validateLineRef`).
pub fn validate_line_ref(line: usize, hash: &str, file_lines: &[String]) -> Result<(), ApplyError> {
    if line < 1 || line > file_lines.len() {
        return Err(ApplyError::Message(format!("Line {line} does not exist (file has {} lines)", file_lines.len())));
    }
    let actual = compute_line_hash(line_at(file_lines, line));
    if actual != hash {
        return Err(ApplyError::Mismatch {
            mismatches: vec![HashMismatch { line, expected: hash.to_string(), actual: actual.to_string() }],
            file_lines: file_lines.to_vec(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 경계 중복 흡수(원본 `absorbReplacementBoundaryDuplicates`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DelimiterBalance {
    paren: i64,
    bracket: i64,
    brace: i64,
}

/// 닫는 구분자만 있는 줄(`^\s*[\])}]+[;,]?\s*$`).
fn is_structural_closing_boundary_line(line: &str) -> bool {
    let t = js_trim(line);
    let body = t.strip_suffix(';').or_else(|| t.strip_suffix(',')).unwrap_or(t);
    !body.is_empty() && body.chars().all(|c| matches!(c, ']' | ')' | '}'))
}

/// 문자열·주석을 건너뛰지 않는 단순 괄호 계수기. 안전한 쪽(흡수하지 않는 쪽)으로 치우치도록 쓴다.
fn compute_delimiter_balance<'a>(lines: impl IntoIterator<Item = &'a str>) -> DelimiterBalance {
    let mut b = DelimiterBalance::default();
    for line in lines {
        for c in line.chars() {
            match c {
                '(' => b.paren += 1,
                ')' => b.paren -= 1,
                '[' => b.bracket += 1,
                ']' => b.bracket -= 1,
                '{' => b.brace += 1,
                '}' => b.brace -= 1,
                _ => {}
            }
        }
    }
    b
}

/// 경계 줄을 뺀 페이로드가 기대 균형을 회복하고, 경계 줄을 포함한 페이로드는 그렇지 않을 때만 버린다.
fn should_drop_single_structural_boundary(full: &[String], kept: &[String], expected: DelimiterBalance) -> bool {
    compute_delimiter_balance(kept.iter().map(String::as_str)) == expected && compute_delimiter_balance(full.iter().map(String::as_str)) != expected
}

struct ReplacementGroup {
    end_index: usize,
    source_line_num: usize,
    replacement: Vec<String>,
    /// 삭제되는 줄 번호(연속).
    delete_lines: Vec<usize>,
}

fn find_replacement_group(edits: &[HashlineEdit], start_index: usize) -> Option<ReplacementGroup> {
    let Some(HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(first_anchor), line_num: source_line_num, .. }) = edits.get(start_index) else {
        return None;
    };
    let source_line_num = *source_line_num;
    let mut replacement: Vec<String> = Vec::new();
    let mut index = start_index;
    while let Some(HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(_), text, line_num }) = edits.get(index) {
        if *line_num != source_line_num {
            break;
        }
        replacement.push(text.clone());
        index += 1;
    }
    let mut delete_lines: Vec<usize> = Vec::new();
    while let Some(HashlineEdit::Delete { anchor, line_num }) = edits.get(index) {
        if *line_num != source_line_num {
            break;
        }
        delete_lines.push(anchor.line);
        index += 1;
    }
    let start_line = *delete_lines.first()?;
    for (offset, line) in delete_lines.iter().enumerate() {
        if *line != start_line + offset {
            return None;
        }
    }
    if first_anchor.line != start_line {
        return None;
    }
    Some(ReplacementGroup { end_index: index - 1, source_line_num, replacement, delete_lines })
}

fn count_matching_prefix_block(file_lines: &[String], start_line: usize, replacement: &[String]) -> usize {
    let max = replacement.len().min(start_line.saturating_sub(1));
    for count in (2..=max).rev() {
        let base = start_line - count - 1;
        if (0..count).all(|o| file_lines.get(base + o) == replacement.get(o)) {
            return count;
        }
    }
    0
}

fn count_matching_suffix_block(file_lines: &[String], end_line: usize, replacement: &[String]) -> usize {
    let max = replacement.len().min(file_lines.len().saturating_sub(end_line));
    for count in (2..=max).rev() {
        if (0..count).all(|o| file_lines.get(end_line + o) == replacement.get(replacement.len() - count + o)) {
            return count;
        }
    }
    0
}

fn count_single_structural_prefix_boundary(file_lines: &[String], start_line: usize, replacement: &[String], expected: DelimiterBalance) -> usize {
    let Some(line) = replacement.first() else { return 0 };
    if start_line <= 1 || !is_structural_closing_boundary_line(line) {
        return 0;
    }
    if file_lines.get(start_line - 2) != Some(line) {
        return 0;
    }
    usize::from(should_drop_single_structural_boundary(replacement, replacement.get(1..).unwrap_or_default(), expected))
}

fn count_single_structural_suffix_boundary(file_lines: &[String], end_line: usize, replacement: &[String], expected: DelimiterBalance) -> usize {
    let Some(line) = replacement.last() else { return 0 };
    if end_line >= file_lines.len() || !is_structural_closing_boundary_line(line) {
        return 0;
    }
    if file_lines.get(end_line) != Some(line) {
        return 0;
    }
    usize::from(should_drop_single_structural_boundary(replacement, replacement.get(..replacement.len() - 1).unwrap_or_default(), expected))
}

struct PureInsertGroup {
    end_index: usize,
    source_line_num: usize,
    cursor: Cursor,
    payload: Vec<String>,
}

/// 같은 `line_num`·같은 커서의 연속 삽입 묶음. 바로 뒤에 같은 `line_num`의 삭제가 오면(교체 묶음) 거절한다.
fn find_pure_insert_group(edits: &[HashlineEdit], start_index: usize) -> Option<PureInsertGroup> {
    let Some(HashlineEdit::Insert { cursor, line_num: source_line_num, .. }) = edits.get(start_index) else { return None };
    let mut payload: Vec<String> = Vec::new();
    let mut index = start_index;
    while let Some(HashlineEdit::Insert { cursor: c, text, line_num }) = edits.get(index) {
        if line_num != source_line_num || c != cursor {
            break;
        }
        payload.push(text.clone());
        index += 1;
    }
    if let Some(HashlineEdit::Delete { line_num, .. }) = edits.get(index)
        && line_num == source_line_num
    {
        return None;
    }
    Some(PureInsertGroup { end_index: index - 1, source_line_num: *source_line_num, cursor: cursor.clone(), payload })
}

/// 삽입 지점 바로 위 줄 인덱스(없으면 -1)와 바로 아래 줄 인덱스.
fn pure_insert_neighborhood(cursor: &Cursor, file_len: usize) -> (isize, isize) {
    match cursor {
        Cursor::Bof => (-1, 0),
        Cursor::Eof => (file_len as isize - 1, file_len as isize),
        Cursor::BeforeAnchor(a) => (a.line as isize - 2, a.line as isize - 1),
        Cursor::AfterAnchor(a) => (a.line as isize - 1, a.line as isize),
    }
}

struct PureInsertAbsorb {
    kept: Vec<String>,
    absorbed_leading: usize,
    absorbed_trailing: usize,
    leading_range: Option<(usize, usize)>,
    trailing_range: Option<(usize, usize)>,
}

fn file_line(file_lines: &[String], idx: isize) -> Option<&String> {
    usize::try_from(idx).ok().and_then(|i| file_lines.get(i))
}

fn try_absorb_pure_insert_group(group: &PureInsertGroup, file_lines: &[String], allow_generic: bool) -> PureInsertAbsorb {
    let unchanged = || PureInsertAbsorb { kept: group.payload.clone(), absorbed_leading: 0, absorbed_trailing: 0, leading_range: None, trailing_range: None };
    let payload = &group.payload;
    let (Some(first), Some(_)) = (payload.first(), payload.last()) else { return unchanged() };
    let (above_end, below_start) = pure_insert_neighborhood(&group.cursor, file_lines.len());

    let mut absorbed_leading = 0usize;
    if allow_generic {
        let max_lead = payload.len().min(usize::try_from(above_end + 1).unwrap_or(0));
        for count in (2..=max_lead).rev() {
            let base = above_end - count as isize + 1;
            if (0..count).all(|o| file_line(file_lines, base + o as isize) == payload.get(o)) {
                absorbed_leading = count;
                break;
            }
        }
    }
    if absorbed_leading == 0
        && allow_generic
        && matches!(group.cursor, Cursor::AfterAnchor(_))
        && above_end >= 0
        && !is_structural_closing_boundary_line(first)
        && file_line(file_lines, above_end) == Some(first)
    {
        absorbed_leading = 1;
    }
    if absorbed_leading == 0
        && above_end >= 0
        && is_structural_closing_boundary_line(first)
        && file_line(file_lines, above_end) == Some(first)
        && should_drop_single_structural_boundary(payload, payload.get(1..).unwrap_or_default(), DelimiterBalance::default())
    {
        absorbed_leading = 1;
    }

    // 이미 앞에서 흡수한 줄은 뒤쪽 계산에서 다시 세지 않는다.
    let remaining_payload = payload.get(absorbed_leading..).unwrap_or_default();
    let remaining = remaining_payload.len();
    let below_len = usize::try_from(below_start).unwrap_or(0);
    let mut absorbed_trailing = 0usize;
    if allow_generic {
        let max_trail = remaining.min(file_lines.len().saturating_sub(below_len));
        for count in (2..=max_trail).rev() {
            if (0..count).all(|o| file_lines.get(below_len + o) == payload.get(payload.len() - count + o)) {
                absorbed_trailing = count;
                break;
            }
        }
    }
    if let Some(last_remaining) = remaining_payload.last() {
        if absorbed_trailing == 0
            && matches!(group.cursor, Cursor::BeforeAnchor(_))
            && allow_generic
            && below_len < file_lines.len()
            && !is_structural_closing_boundary_line(last_remaining)
            && file_lines.get(below_len) == Some(last_remaining)
        {
            absorbed_trailing = 1;
        }
        if absorbed_trailing == 0
            && below_len < file_lines.len()
            && is_structural_closing_boundary_line(last_remaining)
            && file_lines.get(below_len) == Some(last_remaining)
            && should_drop_single_structural_boundary(remaining_payload, remaining_payload.get(..remaining - 1).unwrap_or_default(), DelimiterBalance::default())
        {
            absorbed_trailing = 1;
        }
    }

    if absorbed_leading == 0 && absorbed_trailing == 0 {
        return unchanged();
    }
    let kept = payload.get(absorbed_leading..payload.len() - absorbed_trailing).unwrap_or_default().to_vec();
    PureInsertAbsorb {
        kept,
        absorbed_leading,
        absorbed_trailing,
        leading_range: (absorbed_leading > 0).then(|| ((above_end - absorbed_leading as isize + 2) as usize, (above_end + 1) as usize)),
        trailing_range: (absorbed_trailing > 0).then(|| (below_len + 1, below_len + absorbed_trailing)),
    }
}

fn absorb_replacement_boundary_duplicates(edits: &[HashlineEdit], file_lines: &[String], warnings: &mut Vec<String>, options: ApplyOptions) -> Vec<HashlineEdit> {
    let mut absorbed: Vec<HashlineEdit> = Vec::new();
    // 다른 연산이 목표로 삼은 줄은 훔쳐서 흡수하지 않는다.
    let all_target_lines: HashSet<usize> = edits.iter().filter_map(edit_anchors).map(|a| a.line).collect();
    let mut emitted: HashSet<String> = HashSet::new();

    let mut index = 0usize;
    while index < edits.len() {
        let Some(group) = find_replacement_group(edits, index) else {
            if let Some(pure) = find_pure_insert_group(edits, index) {
                let result = try_absorb_pure_insert_group(&pure, file_lines, options.auto_drop_pure_insert_duplicates);
                if result.absorbed_leading > 0 || result.absorbed_trailing > 0 {
                    if let Some((start, end)) = result.leading_range
                        && emitted.insert(format!("pure-insert-leading:{start}..{end}"))
                    {
                        warnings.push(format!(
                            "Auto-dropped {} duplicate line(s) at the start of insert at line {} (file lines {start}..{end} already match the payload's leading lines).",
                            result.absorbed_leading, pure.source_line_num
                        ));
                    }
                    if let Some((start, end)) = result.trailing_range
                        && emitted.insert(format!("pure-insert-trailing:{start}..{end}"))
                    {
                        warnings.push(format!(
                            "Auto-dropped {} duplicate line(s) at the end of insert at line {} (file lines {start}..{end} already match the payload's trailing lines).",
                            result.absorbed_trailing, pure.source_line_num
                        ));
                    }
                    for text in result.kept {
                        absorbed.push(HashlineEdit::Insert { cursor: pure.cursor.clone(), text, line_num: pure.source_line_num });
                    }
                } else {
                    absorbed.extend(edits.get(index..=pure.end_index).unwrap_or_default().iter().cloned());
                }
                index = pure.end_index + 1;
                continue;
            }
            if let Some(e) = edits.get(index) {
                absorbed.push(e.clone());
            }
            index += 1;
            continue;
        };

        let (Some(&start_line), Some(&end_line)) = (group.delete_lines.first(), group.delete_lines.last()) else {
            index = group.end_index + 1;
            continue;
        };
        let deleted_balance = compute_delimiter_balance(group.delete_lines.iter().map(|&l| line_at(file_lines, l)));
        let mut prefix_count = count_matching_prefix_block(file_lines, start_line, &group.replacement);
        if prefix_count == 0 {
            prefix_count = count_single_structural_prefix_boundary(file_lines, start_line, &group.replacement, deleted_balance);
        }
        let mut suffix_count = count_matching_suffix_block(file_lines, end_line, &group.replacement);
        if suffix_count == 0 {
            suffix_count = count_single_structural_suffix_boundary(file_lines, end_line, &group.replacement, deleted_balance);
        }
        let prefix_lines: Vec<usize> = (start_line - prefix_count..start_line).collect();
        let suffix_lines: Vec<usize> = (end_line + 1..end_line + 1 + suffix_count).collect();
        let safe_prefix = if prefix_lines.iter().any(|l| all_target_lines.contains(l)) { 0 } else { prefix_count };
        let safe_suffix = if suffix_lines.iter().any(|l| all_target_lines.contains(l)) { 0 } else { suffix_count };

        if safe_prefix > 0 {
            let absorb_start = start_line - safe_prefix;
            if emitted.insert(format!("prefix:{absorb_start}..{}", start_line - 1)) {
                warnings.push(format!(
                    "Auto-absorbed {safe_prefix} duplicate line(s) above replacement at line {} (file lines {absorb_start}..{} matched the payload's leading lines; widened the deletion to absorb them).",
                    group.source_line_num,
                    start_line - 1
                ));
            }
        }
        if safe_suffix > 0 {
            let absorb_end = end_line + safe_suffix;
            if emitted.insert(format!("suffix:{}..{absorb_end}", end_line + 1)) {
                warnings.push(format!(
                    "Auto-absorbed {safe_suffix} duplicate line(s) below replacement at line {} (file lines {}..{absorb_end} matched the payload's trailing lines; widened the deletion to absorb them).",
                    group.source_line_num,
                    end_line + 1
                ));
            }
        }

        let synthetic_delete = |line: usize| HashlineEdit::Delete {
            anchor: Anchor { line, hash: compute_line_hash(line_at(file_lines, line)).to_string() },
            line_num: group.source_line_num,
        };
        for line in start_line - safe_prefix..start_line {
            absorbed.push(synthetic_delete(line));
        }
        absorbed.extend(edits.get(index..=group.end_index).unwrap_or_default().iter().cloned());
        for line in end_line + 1..end_line + 1 + safe_suffix {
            absorbed.push(synthetic_delete(line));
        }
        index = group.end_index + 1;
    }
    absorbed
}

// ---------------------------------------------------------------------------
// 적용
// ---------------------------------------------------------------------------

fn insert_at_start(file_lines: &mut Vec<String>, lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    if file_lines.len() == 1 && file_lines.first().is_some_and(String::is_empty) {
        file_lines.splice(0..1, lines);
        return;
    }
    file_lines.splice(0..0, lines);
}

/// 파일 끝에 삽입하고 첫 삽입 줄 번호를 돌려준다.
fn insert_at_end(file_lines: &mut Vec<String>, lines: Vec<String>) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    if file_lines.len() == 1 && file_lines.first().is_some_and(String::is_empty) {
        file_lines.splice(0..1, lines);
        return Some(1);
    }
    let has_trailing_newline = file_lines.last().is_some_and(String::is_empty);
    let insert_index = if has_trailing_newline { file_lines.len() - 1 } else { file_lines.len() };
    file_lines.splice(insert_index..insert_index, lines);
    Some(insert_index + 1)
}

/// 편집을 적용한다(원본 `applyHashlineEdits`). `text`는 LF로 정규화된 파일 내용이다.
pub fn apply_hashline_edits(text: &str, edits: &[HashlineEdit], options: ApplyOptions) -> Result<ApplyResult, ApplyError> {
    if edits.is_empty() {
        return Ok(ApplyResult { lines: text.to_string(), first_changed_line: None, warnings: Vec::new() });
    }
    let mut file_lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut warnings: Vec<String> = Vec::new();
    let mut first_changed: Option<usize> = None;
    let mut track = |line: usize| {
        if first_changed.is_none_or(|f| line < f) {
            first_changed = Some(line);
        }
    };

    let mismatches = validate_anchors(edits, &file_lines)?;
    if !mismatches.is_empty() {
        return Err(ApplyError::Mismatch { mismatches, file_lines });
    }

    let mut normalized = absorb_replacement_boundary_duplicates(edits, &file_lines, &mut warnings, options);

    // after_anchor 삽입은 다음 줄의 before_anchor로(마지막 줄이면 EOF로) 바꿔 아래 버킷 로직이 세 가지 커서만 알면 되게 한다.
    for edit in &mut normalized {
        let HashlineEdit::Insert { cursor, .. } = edit else { continue };
        let Cursor::AfterAnchor(a) = cursor else { continue };
        let anchor_line = a.line;
        if anchor_line >= file_lines.len() {
            *cursor = Cursor::Eof;
            continue;
        }
        let next = anchor_line + 1;
        *cursor = Cursor::BeforeAnchor(Anchor { line: next, hash: compute_line_hash(line_at(&file_lines, next)).to_string() });
    }

    let mut bof_lines: Vec<String> = Vec::new();
    let mut eof_lines: Vec<String> = Vec::new();
    // 줄 번호 → (삽입 텍스트들, 삭제 여부). 각 줄의 묶음을 한 번의 splice로 적용한다.
    let mut by_line: HashMap<usize, (Vec<String>, bool)> = HashMap::new();
    for edit in normalized {
        match edit {
            HashlineEdit::Insert { cursor: Cursor::Bof, text, .. } => bof_lines.push(text),
            HashlineEdit::Insert { cursor: Cursor::Eof, text, .. } => eof_lines.push(text),
            HashlineEdit::Insert { cursor: Cursor::BeforeAnchor(a), text, .. } => by_line.entry(a.line).or_default().0.push(text),
            HashlineEdit::Insert { cursor: Cursor::AfterAnchor(_), .. } => {}
            HashlineEdit::Delete { anchor, .. } => by_line.entry(anchor.line).or_default().1 = true,
        }
    }

    // 아래 줄부터 적용해 위쪽 인덱스가 유지되게 한다.
    let mut lines_desc: Vec<usize> = by_line.keys().copied().collect();
    lines_desc.sort_unstable_by(|a, b| b.cmp(a));
    for line in lines_desc {
        let Some((before, delete_line)) = by_line.remove(&line) else { continue };
        let idx = line - 1;
        if before.is_empty() && !delete_line {
            continue;
        }
        let mut replacement = before;
        if !delete_line {
            replacement.push(file_lines.get(idx).cloned().unwrap_or_default());
        }
        if idx < file_lines.len() {
            file_lines.splice(idx..=idx, replacement);
        } else {
            file_lines.extend(replacement);
        }
        track(line);
    }

    if !bof_lines.is_empty() {
        insert_at_start(&mut file_lines, bof_lines);
        track(1);
    }
    if let Some(line) = insert_at_end(&mut file_lines, eof_lines) {
        track(line);
    }

    Ok(ApplyResult { lines: file_lines.join("\n"), first_changed_line: first_changed, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashline::parser::parse_hashline;

    fn a(line: usize, text: &str) -> String {
        format!("{line}{}", compute_line_hash(text))
    }

    fn apply(text: &str, diff: &str) -> Result<ApplyResult, ApplyError> {
        apply_hashline_edits(text, &parse_hashline(diff).unwrap(), ApplyOptions::default())
    }

    #[test]
    fn replace_single_line_and_range_and_delete() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(apply(text, &format!("≔{}\nB", a(2, "b"))).unwrap().lines, "a\nB\nc\nd\n");
        assert_eq!(apply(text, &format!("≔{}..{}\nX\nY\nZ", a(2, "b"), a(3, "c"))).unwrap().lines, "a\nX\nY\nZ\nd\n");
        assert_eq!(apply(text, &format!("≔{}..{}", a(2, "b"), a(3, "c"))).unwrap().lines, "a\nd\n");
        let r = apply(text, &format!("≔{}\nB", a(2, "b"))).unwrap();
        assert_eq!(r.first_changed_line, Some(2));
    }

    #[test]
    fn insert_before_after_and_edges() {
        let text = "a\nb\n";
        assert_eq!(apply(text, &format!("»{}\nX", a(1, "a"))).unwrap().lines, "a\nX\nb\n");
        assert_eq!(apply(text, &format!("«{}\nX", a(2, "b"))).unwrap().lines, "a\nX\nb\n");
        assert_eq!(apply(text, "«BOF\nTOP").unwrap().lines, "TOP\na\nb\n");
        // 마지막 빈 줄(끝 개행) 앞에 붙는다.
        assert_eq!(apply(text, "»EOF\nEND").unwrap().lines, "a\nb\nEND\n");
        // 마지막 줄 뒤 삽입 = EOF.
        assert_eq!(apply("a\nb", &format!("»{}\nEND", a(2, "b"))).unwrap().lines, "a\nb\nEND");
        // 빈 파일에는 그대로 채운다.
        assert_eq!(apply("", "»EOF\nonly").unwrap().lines, "only");
    }

    #[test]
    fn mismatch_error_has_exact_message_and_relocation_hint() {
        let text = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\n";
        // 3번 줄 앵커인데 해시는 beta(2번 줄)의 것 → 불일치 + 이동 힌트.
        let err = apply(text, &format!("≔3{}", compute_line_hash("beta"))).unwrap_err();
        let h = |l: &str| compute_line_hash(l);
        let want = [
            "Edit rejected: 1 anchor does not match the current file (marked *).".to_string(),
            "The edit was NOT applied, please use the updated file content shown below, and issue another edit tool-call.".to_string(),
            format!("Likely moved (marked >; verify the content before reusing): 3{b} -> 2{b}.", b = h("beta")),
            format!(" 1{}|alpha", h("alpha")),
            format!(">2{}|beta", h("beta")),
            format!("*3{}|gamma", h("gamma")),
            format!(" 4{}|delta", h("delta")),
            format!(" 5{}|epsilon", h("epsilon")),
        ]
        .join("\n");
        assert_eq!(err.message(), want);
        assert!(matches!(err, ApplyError::Mismatch { .. }));
    }

    #[test]
    fn plural_mismatch_header_and_gap_marker() {
        let lines: Vec<String> = (1..=12).map(|i| format!("l{i}")).collect();
        let text = lines.join("\n");
        let err = apply(&text, "≔1zz\n≔12zz").unwrap_err().message();
        assert!(err.starts_with("Edit rejected: 2 anchors do not match the current file (marked *).\n"), "{err}");
        assert!(err.contains("\n...\n"), "{err}");
    }

    #[test]
    fn out_of_range_anchor_is_plain_error() {
        let e = apply("a\nb", "≔9ab\nx").unwrap_err();
        assert_eq!(e.message(), "Line 9 does not exist (file has 2 lines)");
        assert!(matches!(e, ApplyError::Message(_)));
    }

    #[test]
    fn duplicate_closing_boundary_is_absorbed_with_warning() {
        let text = "fn a() {\n    x();\n}\nfn b() {}\n";
        // 3번 줄 `}` 앞까지만 교체했는데 페이로드가 `}`로 끝난다 → 중복 `}`를 흡수한다.
        let r = apply(text, &format!("≔{}\n    y();\n}}", a(2, "    x();"))).unwrap();
        assert_eq!(r.lines, "fn a() {\n    y();\n}\nfn b() {}\n");
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].starts_with("Auto-absorbed 1 duplicate line(s) below replacement at line 1 (file lines 3..3 matched"), "{:?}", r.warnings);
    }

    #[test]
    fn multiple_edits_apply_against_original_line_numbers() {
        let text = "1\n2\n3\n4\n5";
        let diff = format!("≔{}\nTWO\nTWO-B\n≔{}\nFOUR", a(2, "2"), a(4, "4"));
        assert_eq!(apply(text, &diff).unwrap().lines, "1\nTWO\nTWO-B\n3\nFOUR\n5");
    }
}
