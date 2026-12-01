//! 퍼지 매칭(원본 `packages/tui/src/fuzzy.ts`). 질의 글자가 순서대로만 나오면 일치하고, 점수가 낮을수록 좋다.
//!
//! 원본처럼 UTF-16 코드 단위 위치로 점수를 매긴다(`0.1 * i` 항이 위치에 의존하므로).

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

const ALPHANUMERIC_SWAP_PENALTY: f64 = 5.0;

/// 정규식 `/[\s\-_./:]/`와 같은 집합.
fn is_boundary_char(code: u16) -> bool {
    if matches!(code, 0x2d | 0x5f | 0x2e | 0x2f | 0x3a | 0x20) {
        return true;
    }
    if code < 0x80 {
        return (0x09..=0x0d).contains(&code);
    }
    // JS `\s`: NBSP, 기타 공백, BOM 포함, U+0085는 제외.
    matches!(code, 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

fn is_subsequence(query: &[u16], text: &[u16]) -> bool {
    let mut qi = 0;
    for &t in text {
        if qi >= query.len() {
            break;
        }
        if t == query[qi] {
            qi += 1;
        }
    }
    qi == query.len()
}

fn score_match(query: &[u16], text: &[u16]) -> FuzzyMatch {
    let m = query.len();
    let n = text.len();
    if m == 0 {
        return FuzzyMatch { matches: true, score: 0.0 };
    }
    if m > n || !is_subsequence(query, text) {
        return FuzzyMatch { matches: false, score: 0.0 };
    }
    let inf = f64::INFINITY;
    let position_score: Vec<f64> = (0..n)
        .map(|i| {
            let boundary = i == 0 || is_boundary_char(text[i - 1]);
            i as f64 * 0.1 - if boundary { 10.0 } else { 0.0 }
        })
        .collect();

    let mut by_run = vec![0.0f64; (m + 1) * n];
    let mut next_by_run = vec![0.0f64; (m + 1) * n];
    let mut at_index = vec![0.0f64; n];
    let mut next_at_index = vec![0.0f64; n];
    let mut suffix = vec![0i32; n];
    let mut next_suffix = vec![0i32; n];
    for i in 0..n {
        by_run[i] = inf;
        at_index[i] = inf;
        if text[i] != query[0] {
            continue;
        }
        suffix[i] = 1;
        by_run[n + i] = inf;
        if i == 0 {
            by_run[n] = position_score[0] - 5.0;
        } else {
            by_run[i] = position_score[i];
        }
        at_index[i] = by_run[i].min(by_run[n + i]);
    }

    for &ch in &query[1..m] {
        next_by_run[0] = inf;
        next_at_index[0] = inf;
        next_suffix[0] = 0;
        let mut gap_base = inf;
        for i in 1..n {
            if i >= 2 {
                gap_base = gap_base.min(at_index[i - 2] - 2.0 * (i - 2) as f64);
            }
            if text[i] != ch {
                next_by_run[i] = inf;
                next_at_index[i] = inf;
                next_suffix[i] = 0;
                continue;
            }
            let previous_suffix = suffix[i - 1];
            next_suffix[i] = previous_suffix + 1;
            let mut best_here = gap_base + 2.0 * i as f64 - 2.0 + position_score[i];
            next_by_run[i] = best_here;
            for k in 0..=previous_suffix as usize {
                let run = k + 1;
                let score = by_run[k * n + i - 1] - run as f64 * 5.0 + position_score[i];
                next_by_run[run * n + i] = score;
                if score < best_here {
                    best_here = score;
                }
            }
            next_at_index[i] = best_here;
        }
        std::mem::swap(&mut by_run, &mut next_by_run);
        std::mem::swap(&mut at_index, &mut next_at_index);
        std::mem::swap(&mut suffix, &mut next_suffix);
    }

    let mut score = inf;
    for &v in &at_index {
        if v < score {
            score = v;
        }
    }
    FuzzyMatch { matches: true, score }
}

fn build_alphanumeric_swap_queries(query: &[u16]) -> Vec<Vec<u16>> {
    let is_alpha = |c: u16| (b'a' as u16..=b'z' as u16).contains(&c);
    let is_digit = |c: u16| (b'0' as u16..=b'9' as u16).contains(&c);
    let mut variants: Vec<Vec<u16>> = Vec::new();
    for i in 0..query.len().saturating_sub(1) {
        let (cur, next) = (query[i], query[i + 1]);
        if !((is_alpha(cur) && is_digit(next)) || (is_digit(cur) && is_alpha(next))) {
            continue;
        }
        let mut swapped = query.to_vec();
        swapped.swap(i, i + 1);
        if !variants.contains(&swapped) {
            variants.push(swapped);
        }
    }
    variants
}

fn lower_units(s: &str) -> Vec<u16> {
    s.to_lowercase().encode_utf16().collect()
}

pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let query_lower = lower_units(query);
    let text_lower = lower_units(text);
    let direct = score_match(&query_lower, &text_lower);
    if direct.matches {
        return direct;
    }
    let mut best: Option<FuzzyMatch> = None;
    for variant in build_alphanumeric_swap_queries(&query_lower) {
        let m = score_match(&variant, &text_lower);
        if !m.matches {
            continue;
        }
        let score = m.score + ALPHANUMERIC_SWAP_PENALTY;
        if best.is_none_or(|b| score < b.score) {
            best = Some(FuzzyMatch { matches: true, score });
        }
    }
    best.unwrap_or(direct)
}

/// 퍼지 일치 품질로 거르고 정렬한다(좋은 것 먼저). 공백으로 나눈 토큰이 모두 맞아야 한다.
pub fn fuzzy_filter<T: Clone>(items: &[T], query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    // JS `trim`/`\s+`는 `char::is_whitespace`와 U+FEFF·U+0085 차이만 있다.
    let is_ws = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let trimmed = query.trim_matches(is_ws);
    if trimmed.is_empty() {
        return items.to_vec();
    }
    let tokens: Vec<&str> = trimmed.split(is_ws).filter(|t| !t.is_empty()).collect();
    let mut results: Vec<(usize, f64)> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let text = get_text(item);
        let mut total = 0.0;
        let mut all = true;
        for token in &tokens {
            let m = fuzzy_match(token, &text);
            if m.matches {
                total += m.score;
            } else {
                all = false;
                break;
            }
        }
        if all {
            results.push((idx, total));
        }
    }
    // JS `Array.prototype.sort`는 안정 정렬이다.
    results.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    results.into_iter().map(|(i, _)| items[i].clone()).collect()
}
