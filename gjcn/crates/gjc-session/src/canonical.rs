//! canonical(별칭) 모델 표. 원본 `coding-agent/src/config/model-equivalence.ts`(id 정규화·대표 변형 비교),
//! `config/provider-selection-policy.ts`(provider 순위), `config/model-registry.ts:6703-6998`(`getCanonicalModelSelections`).
//!
//! 미구현: models.yml `equivalence`(`overrides`/`exclude`), 세션 고정(sticky) 변형, `resolveModelByLookupAlias`.
//! 비교 함수 `locale_compare`는 ICU 기본 정렬을 ASCII 범위에서만 흉내 낸다.

use crate::catalog::ListedModel;
use fancy_regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// canonical 표의 한 줄(`list-models.ts`의 `CanonicalRow`).
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalRow {
    pub canonical: String,
    pub selected: String,
    pub variants: usize,
    pub context: u64,
    pub max_out: u64,
    /// 변형들의 (`provider/id`, 이름). selector 순(원본 `compareCanonicalVariants`). 선택기 검색 글에 쓴다.
    pub variant_names: Vec<(String, String)>,
}

// ───────── ICU 흉내 문자열 비교(`String.prototype.localeCompare`) ─────────

fn primary_weight(c: char) -> (u32, u32) {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    if c.is_ascii_whitespace() {
        return (0, c as u32);
    }
    if let Some(i) = PUNCT.find(c) {
        return (1, i as u32);
    }
    if c.is_ascii_digit() {
        return (2, c as u32);
    }
    if c.is_ascii_alphabetic() {
        return (3, c.to_ascii_lowercase() as u32);
    }
    (4, c as u32)
}

/// 1차: 대소문자 무시 가중치 비교, 2차(동률): 소문자가 대문자보다 앞.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let primary = a.chars().map(primary_weight).cmp(b.chars().map(primary_weight));
    if primary != Ordering::Equal {
        return primary;
    }
    for (x, y) in a.chars().zip(b.chars()) {
        if x != y {
            return match (x.is_ascii_uppercase(), y.is_ascii_uppercase()) {
                (false, true) => Ordering::Less,
                (true, false) => Ordering::Greater,
                _ => x.cmp(&y),
            };
        }
    }
    Ordering::Equal
}

// ───────── 정규화 후보 생성 ─────────

const FAMILIES: &str = "claude|gemini|gpt|grok|glm|qwen|minimax|kimi|deepseek|llama|gemma|nova|mistral|ministral|pixtral|codestral|devstral|magistral|ernie|doubao|seed|aion|olmo|molmo|nemotron|palmyra|command|codex|coder";

struct Patterns {
    trailing_marker: Regex,
    synthetic_prefix: Regex,
    latest_suffix: Regex,
    glm_turbo: Regex,
    anthropic_family: Regex,
    provider_version: Regex,
    date_suffix: Regex,
    attached_family: Regex,
    series_dot_to_dash: Regex,
    series_dash_to_dot: Regex,
    compact_series: Regex,
    short_dot_to_dash: Regex,
    short_dash_to_dot: Regex,
    compact_minor: Regex,
    family_extract: [Regex; 2],
    pen_letter_digit_digit: Regex,
    pen_digit_digit: Regex,
    pen_claude_family_dd: Regex,
    pen_claude_leading: Regex,
    pen_claude_legacy_date: Regex,
    claude_family_alias: Regex,
    claude_date: Regex,
}

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("정규식 오류 {p}: {e}"))
}

fn pats() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        trailing_marker: re(r"(?i)[-:](?:thinking|customtools|high|low|medium|minimal|xhigh|max|free|cloud|exacto|nitro|original|optimized|nvfp4|fp8|fp4|bf16|int8|int4)$"),
        synthetic_prefix: re(r"(?i)^hf:"),
        latest_suffix: re(r"(?i)-latest$"),
        glm_turbo: re(r"(?i)^(glm-4(?:\.[0-9]+)?v?)-turbo$"),
        anthropic_family: re(r"(?i)^claude-([0-9]+(?:[.-][0-9]+)+)-(opus|sonnet|haiku)$"),
        provider_version: re(r"(?i)-v[0-9]+(?::[0-9]+)?$"),
        date_suffix: re(r"(?i)-[0-9]{8}$"),
        attached_family: re(&format!(r"(?i)(^|[/:._-])((?:{FAMILIES}))([0-9]+(?:[.-][0-9]+)*)(?=$|[-_/.:a-z])")),
        series_dot_to_dash: re(r"(?i)(^|[/:._-])([a-z])([0-9])\.([0-9])(?=$|[-_/.:a-z])"),
        series_dash_to_dot: re(r"(?i)(^|[/:._-])([a-z])([0-9])-([0-9])(?=$|[-_/.:a-z])"),
        compact_series: re(r"(?i)(^|[/:._-])([a-z])([0-9])([0-9])(?=$|[-_/.:a-z])"),
        short_dot_to_dash: re(r"(?i)(^|[-_/])([0-9]{1,2})\.([0-9]{1,2})(?=$|[-_a-z])"),
        short_dash_to_dot: re(r"(?i)(^|[-_/])([0-9]{1,2})-([0-9]{1,2})(?=$|[-_a-z])"),
        compact_minor: re(r"(^|[-_/])([0-9])([0-9])(?=$|[-_a-z])"),
        family_extract: [
            re(&format!(r"(?i)(?:^|[/:._-])((?:{FAMILIES}|o[1345])[-a-z0-9.]+)(?::|$)")),
            re(&format!(r"(?i)(?:^|[/:._-])((?:{FAMILIES}|o[1345])[-a-z0-9.]+(?:[-_/][a-z0-9.]+)*)(?::|$)")),
        ],
        pen_letter_digit_digit: re(r"(?i)(?:^|[/:._-])[a-z][0-9]-[0-9](?=$|[-_/.:a-z])"),
        pen_digit_digit: re(r"(?:^|[-_/])[0-9]-[0-9](?=$|[-_a-z])"),
        pen_claude_family_dd: re(r"(?i)^claude-(?:opus|sonnet|haiku)-[0-9]-[0-9]"),
        pen_claude_leading: re(r"(?i)^claude-[0-9]"),
        pen_claude_legacy_date: re(r"(?i)^claude-(?:opus|sonnet|haiku)-[0-9]{2}(?=$|[-_a-z])"),
        claude_family_alias: re(r"(?i)^(?:anthropic/)?(claude(?:-[0-9](?:[.-][0-9]+)?)?-(?:haiku|opus|sonnet))(?:-latest)?$"),
        claude_date: re(r"(?i)-[0-9]{8}(?:$|-)"),
    })
}

fn matches(r: &Regex, s: &str) -> bool {
    r.is_match(s).unwrap_or(false)
}

fn replace(r: &Regex, s: &str, with: &str) -> String {
    r.replace_all(s, with).into_owned()
}

fn changed(candidate: &str, out: String) -> Option<String> {
    (out != candidate).then_some(out)
}

fn strip_trailing_marker(c: &str) -> Option<String> {
    let m = pats().trailing_marker.find(c).ok().flatten()?;
    c.get(..m.start()).map(str::to_string)
}

fn has_trailing_marker(c: &str) -> bool {
    matches(&pats().trailing_marker, c)
}

fn reorder_anthropic_family(c: &str) -> Option<String> {
    let caps = pats().anthropic_family.captures(c).ok().flatten()?;
    Some(format!("claude-{}-{}", caps.get(2)?.as_str().to_lowercase(), caps.get(1)?.as_str()))
}

fn toggle_short(c: &str) -> Vec<String> {
    let p = pats();
    let mut out: Vec<String> = Vec::new();
    for v in [changed(c, replace(&p.short_dot_to_dash, c, "${1}${2}-${3}")), changed(c, replace(&p.short_dash_to_dot, c, "${1}${2}.${3}"))].into_iter().flatten() {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn toggle_series(c: &str) -> Vec<String> {
    let p = pats();
    let mut out: Vec<String> = Vec::new();
    for v in [changed(c, replace(&p.series_dot_to_dash, c, "${1}${2}${3}-${4}")), changed(c, replace(&p.series_dash_to_dot, c, "${1}${2}${3}.${4}"))].into_iter().flatten() {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn expand_compact_series(c: &str) -> Vec<String> {
    let p = pats();
    let mut out: Vec<String> = Vec::new();
    for v in [changed(c, replace(&p.compact_series, c, "${1}${2}${3}-${4}")), changed(c, replace(&p.compact_series, c, "${1}${2}${3}.${4}"))].into_iter().flatten() {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn expand_compact_minor(c: &str) -> Vec<String> {
    let p = pats();
    let mut out: Vec<String> = Vec::new();
    for v in [changed(c, replace(&p.compact_minor, c, "${1}${2}-${3}")), changed(c, replace(&p.compact_minor, c, "${1}${2}.${3}"))].into_iter().flatten() {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn qualified_namespace_suffixes(c: &str) -> Vec<String> {
    let chars: Vec<char> = c.chars().collect();
    let mut out: Vec<String> = Vec::new();
    for i in 1..chars.len() {
        if !matches!(chars[i - 1], '/' | ':' | '.') {
            continue;
        }
        let suffix: String = chars[i..].iter().collect();
        if suffix.chars().count() < 4 || !suffix.chars().any(|c| c.is_ascii_alphabetic()) || !suffix.chars().any(|c| c.is_ascii_digit()) {
            continue;
        }
        let s = suffix.trim().to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn extract_family(c: &str) -> Option<String> {
    pats().family_extract.iter().find_map(|p| p.captures(c).ok().flatten().and_then(|m| m.get(1)).map(|m| m.as_str().to_string()))
}

fn wrapper_candidates(c: &str) -> Vec<String> {
    const PREFIX: &str = "duo-chat-";
    if !c.to_lowercase().starts_with(PREFIX) {
        return Vec::new();
    }
    let stripped = c.get(PREFIX.len()..).unwrap_or("").trim().to_string();
    let mut out = Vec::new();
    if !stripped.is_empty() {
        out.push(stripped.clone());
    }
    let lower = stripped.to_lowercase();
    if ["opus-", "sonnet-", "haiku-"].iter().any(|p| lower.starts_with(p)) {
        out.push(format!("claude-{stripped}"));
    }
    out
}

fn heuristic_candidates(model_id: &str) -> Vec<String> {
    let p = pats();
    let mut candidates: Vec<String> = Vec::new();
    let mut cand_set: HashSet<String> = HashSet::new();
    let mut queue: Vec<String> = vec![model_id.to_string()];
    let mut visited: HashSet<String> = HashSet::new();
    let mut qi = 0;
    while qi < queue.len() {
        let normalized = queue[qi].trim().to_string();
        qi += 1;
        if normalized.is_empty() || !visited.insert(normalized.clone()) {
            continue;
        }
        if cand_set.insert(normalized.clone()) {
            candidates.push(normalized.clone());
        }
        // 값싼 확장
        let lowered = normalized.to_lowercase();
        if lowered != normalized {
            queue.push(lowered);
        }
        let segments: Vec<&str> = normalized.split('/').collect();
        for i in 1..segments.len() {
            queue.push(segments[i..].join("/"));
        }
        queue.extend(qualified_namespace_suffixes(&normalized));
        // 무거운 확장
        queue.extend(toggle_short(&normalized));
        if let Some(v) = changed(&normalized, replace(&p.attached_family, &normalized, "${1}${2}-${3}")) {
            queue.push(v);
        }
        queue.extend(toggle_series(&normalized));
        queue.extend(expand_compact_minor(&normalized));
        queue.extend(expand_compact_series(&normalized));
        queue.extend(wrapper_candidates(&normalized));
        for v in [
            changed(&normalized, replace(&p.synthetic_prefix, &normalized, "")),
            changed(&normalized, replace(&p.latest_suffix, &normalized, "")),
            changed(&normalized, replace(&p.glm_turbo, &normalized, "${1}")),
            extract_family(&normalized),
            changed(&normalized, replace(&p.provider_version, &normalized, "")),
            changed(&normalized, replace(&p.date_suffix, &normalized, "")),
            strip_trailing_marker(&normalized),
            reorder_anthropic_family(&normalized),
        ]
        .into_iter()
        .flatten()
        {
            queue.push(v);
        }
    }
    candidates
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn candidate_penalty(c: &str) -> f64 {
    let p = pats();
    let mut penalty = 0.0;
    if c.contains('/') {
        penalty += 100.0;
    }
    if c.contains(':') {
        penalty += 40.0;
    }
    if matches(&p.date_suffix, c) {
        penalty += 25.0;
    }
    if matches(&p.provider_version, c) {
        penalty += 25.0;
    }
    if has_trailing_marker(c) {
        penalty += 20.0;
    }
    if c.chars().any(|ch| ch.is_ascii_uppercase()) {
        penalty += 10.0;
    }
    if matches(&p.pen_claude_leading, c) {
        penalty += 20.0;
    }
    if matches(&p.pen_claude_legacy_date, c) {
        penalty += 10.0;
    }
    if matches(&p.pen_letter_digit_digit, c) {
        penalty += 6.0;
    }
    if matches(&p.pen_digit_digit, c) && !matches(&p.pen_claude_family_dd, c) {
        penalty += 4.0;
    }
    penalty + utf16_len(c) as f64 * 0.01
}

fn compare_candidate_preference(l: &str, r: &str) -> Ordering {
    let d = candidate_penalty(l) - candidate_penalty(r);
    if d != 0.0 {
        return if d < 0.0 { Ordering::Less } else { Ordering::Greater };
    }
    utf16_len(l).cmp(&utf16_len(r)).then_with(|| locale_compare(l, r))
}

fn select_best(candidates: &[String]) -> Option<String> {
    candidates.iter().min_by(|a, b| compare_candidate_preference(a, b)).cloned()
}

fn compare_versions(l: &[u32], r: &[u32]) -> Ordering {
    for i in 0..l.len().max(r.len()) {
        // 없는 자리는 -무한대.
        match (l.get(i), r.get(i)) {
            (Some(a), Some(b)) if a != b => return a.cmp(b),
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            _ => {}
        }
    }
    Ordering::Equal
}

fn parse_claude_version(candidate: &str, prefix: &str) -> Vec<u32> {
    let lc = candidate.to_lowercase();
    let Some(raw) = lc.strip_prefix(&format!("{}-", prefix.to_lowercase())) else { return Vec::new() };
    let mut out = Vec::new();
    for token in raw.split('-') {
        if token.is_empty() || (token.len() == 8 && token.chars().all(|c| c.is_ascii_digit())) {
            break;
        }
        if token.len() == 2 && token.chars().all(|c| c.is_ascii_digit()) {
            out.extend(token.chars().filter_map(|c| c.to_digit(10)));
            continue;
        }
        let parts: Vec<&str> = token.split('.').collect();
        if parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            out.extend(parts.iter().filter_map(|p| p.parse::<u32>().ok()));
            continue;
        }
        break;
    }
    out
}

fn anthropic_alias_official(id: &str, official: &HashSet<String>) -> Option<String> {
    let reordered = reorder_anthropic_family(id)?;
    let mut cands = vec![reordered.clone()];
    cands.extend(toggle_short(&reordered));
    let cands: Vec<String> = cands.into_iter().filter(|c| official.contains(c)).collect();
    select_best(&cands)
}

fn claude_family_alias_official(id: &str, official: &[String]) -> Option<String> {
    let p = pats();
    let caps = p.claude_family_alias.captures(id).ok().flatten()?;
    let family = caps.get(1)?.as_str().to_lowercase();
    let with_dash = format!("{family}-");
    let mut best: Option<(&String, Vec<u32>, bool, bool)> = None;
    for oid in official {
        let norm = oid.to_lowercase();
        if norm != family && !norm.starts_with(&with_dash) {
            continue;
        }
        let version = parse_claude_version(oid, &family);
        let has_date = matches(&p.claude_date, oid);
        let has_marker = has_trailing_marker(oid);
        let Some((b, bv, bd, bm)) = &best else {
            best = Some((oid, version, has_date, has_marker));
            continue;
        };
        let replace_best = match compare_versions(&version, bv) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => {
                if has_date != *bd {
                    !has_date
                } else if has_marker != *bm {
                    !has_marker
                } else {
                    compare_candidate_preference(oid, b) == Ordering::Less
                }
            }
        };
        if replace_best {
            best = Some((oid, version, has_date, has_marker));
        }
    }
    best.map(|(b, ..)| b.clone())
}

fn preferred_fallback(model_id: &str, candidates: &[String]) -> Option<String> {
    if !model_id.contains(['/', ':', '.']) {
        return None;
    }
    let clean: Vec<String> = candidates
        .iter()
        .filter(|c| {
            !c.is_empty()
                && c.as_str() != model_id
                && !c.contains(['/', ':'])
                && c.to_lowercase() == **c
                && extract_family(c).is_some_and(|f| f.to_lowercase() == **c)
        })
        .cloned()
        .collect();
    select_best(&clean)
}

fn normalize_selector_key(selector: &str) -> String {
    selector.trim().to_lowercase()
}

/// 컴파일된 모델 동등성(`models.yml` `equivalence`) 설정과 `(provider, id)` 해상도 캐시.
///
/// 원본 `#7709`(b4029cb80e): 카탈로그를 다시 만들 때마다 새 모델 객체가 들어오므로 객체 정체성이 아닌
/// `(provider, id)`로 결과를 기억해 재빌드마다 정규화 계산을 반복하지 않는다.
/// 원본 `#7972`(54a635d0ad): 같은 내용의 `models.yml`을 다시 읽을 때 직전 컴파일 인스턴스(`Arc`)를
/// 그대로 돌려줘 해상도 캐시를 유지한다.
type ResolutionCache = HashMap<String, HashMap<String, (String, u8)>>;
type LastCompiledEquivalence = Mutex<Option<(String, Arc<CompiledEquivalenceConfig>)>>;

#[derive(Debug)]
pub struct CompiledEquivalenceConfig {
    overrides: HashMap<String, String>,
    exclude: HashSet<String>,
    resolution_cache: Mutex<ResolutionCache>,
}

impl CompiledEquivalenceConfig {
    fn empty() -> Self {
        Self { overrides: HashMap::new(), exclude: HashSet::new(), resolution_cache: Mutex::new(HashMap::new()) }
    }

    /// `(provider, model_id)`의 `(canonical_id, source_rank)`를 푼다.
    /// source_rank: `0` = override, `1` = bundled, `2` = heuristic, `3` = fallback.
    pub fn resolve(&self, provider: &str, model_id: &str) -> (String, u8) {
        if let Some(hit) = self
            .resolution_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider)
            .and_then(|by_id| by_id.get(model_id))
        {
            return hit.clone();
        }
        let resolved = self.resolve_uncached(provider, model_id);
        let mut cache = self.resolution_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry(provider.to_string())
            .or_default()
            .insert(model_id.to_string(), resolved.clone());
        resolved
    }

    fn resolve_uncached(&self, provider: &str, model_id: &str) -> (String, u8) {
        let normalized_selector = normalize_selector_key(&format!("{provider}/{model_id}"));
        if let Some(target) = self.overrides.get(&normalized_selector) {
            return (target.clone(), 0);
        }
        if self.exclude.contains(&normalized_selector) {
            return (model_id.to_string(), 3);
        }
        let (official, official_list) = official_ids();
        resolve_canonical_id(model_id, official, official_list)
    }

    #[cfg(test)]
    fn cache_entry_count(&self) -> usize {
        self.resolution_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(HashMap::len)
            .sum()
    }
}

fn empty_compiled_equivalence() -> Arc<CompiledEquivalenceConfig> {
    static EMPTY: OnceLock<Arc<CompiledEquivalenceConfig>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(CompiledEquivalenceConfig::empty())).clone()
}

/// 원본 `compileEquivalenceConfig`(#7972): 비어 있으면 공유 빈 인스턴스, 비어 있지 않으면 정규화 내용 키가
/// 직전과 같을 때 같은 `Arc<CompiledEquivalenceConfig>`를 재사용해 `(provider, id)` 해상도 캐시를 유지한다.
pub fn compile_equivalence_config(raw: Option<&Value>) -> Arc<CompiledEquivalenceConfig> {
    let mut ordered_overrides: BTreeMap<String, String> = BTreeMap::new();
    let mut ordered_exclude: BTreeSet<String> = BTreeSet::new();
    if let Some(obj) = raw.and_then(Value::as_object) {
        if let Some(ov) = obj.get("overrides").and_then(Value::as_object) {
            for (selector, target) in ov {
                let norm_sel = normalize_selector_key(selector);
                let norm_target = target.as_str().map(str::trim).unwrap_or("");
                if !norm_sel.is_empty() && !norm_target.is_empty() {
                    ordered_overrides.insert(norm_sel, norm_target.to_string());
                }
            }
        }
        if let Some(ex) = obj.get("exclude").and_then(Value::as_array) {
            for item in ex {
                if let Some(sel) = item.as_str() {
                    let norm = normalize_selector_key(sel);
                    if !norm.is_empty() {
                        ordered_exclude.insert(norm);
                    }
                }
            }
        }
    }
    if ordered_overrides.is_empty() && ordered_exclude.is_empty() {
        return empty_compiled_equivalence();
    }
    let key = serde_json::to_string(&(&ordered_overrides, &ordered_exclude)).unwrap_or_default();
    static LAST: OnceLock<LastCompiledEquivalence> = OnceLock::new();
    let mut guard = LAST.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((last_key, compiled)) = guard.as_ref()
        && *last_key == key
    {
        return compiled.clone();
    }
    let compiled = Arc::new(CompiledEquivalenceConfig {
        overrides: ordered_overrides.into_iter().collect(),
        exclude: ordered_exclude.into_iter().collect(),
        resolution_cache: Mutex::new(HashMap::new()),
    });
    *guard = Some((key, compiled.clone()));
    compiled
}

/// 번들 기준 데이터([`official_ids`])로 푼 [`resolve_canonical_id`]를 id별로 기억한다. 기준 데이터가 바뀌지 않으므로 결과도 바뀌지 않는다.
/// 번들 카탈로그 전체(수천 개)를 한 번에 푸는 `canonical_labels`가 `/model`을 열 때마다 다시 돌지 않게 한다.
pub(crate) fn canonical_id_of(model_id: &str) -> (String, u8) {
    empty_compiled_equivalence().resolve("", model_id)
}

/// 원본 `resolveCanonicalIdForModel`: (canonical id, 출처 순위 1=bundled 2=heuristic 3=fallback).
pub(crate) fn resolve_canonical_id(model_id: &str, official: &HashSet<String>, official_list: &[String]) -> (String, u8) {
    let rank = |id: &str, same: bool| if same { (id.to_string(), 1) } else { (id.to_string(), 2) };
    if let Some(a) = anthropic_alias_official(model_id, official) {
        return rank(&a, a == model_id);
    }
    if let Some(a) = claude_family_alias_official(model_id, official_list) {
        return rank(&a, a == model_id);
    }
    let heuristics = heuristic_candidates(model_id);
    let matches_official: Vec<String> = heuristics.iter().filter(|c| official.contains(*c)).cloned().collect();
    let fallback = preferred_fallback(model_id, &heuristics);
    if let Some(m) = select_best(&matches_official) {
        if let Some(f) = &fallback
            && m.contains(['/', ':'])
            && compare_candidate_preference(f, &m) == Ordering::Less
        {
            return (f.clone(), 2);
        }
        return rank(&m, m == model_id);
    }
    if let Some(f) = fallback {
        return (f, 2);
    }
    (model_id.to_string(), 3)
}

// ───────── 표 만들기 ─────────

/// 기준 데이터: 번들 카탈로그의 모든 id(`createCanonicalReferenceData`의 `officialIds`).
pub(crate) fn official_ids() -> &'static (HashSet<String>, Vec<String>) {
    static IDS: OnceLock<(HashSet<String>, Vec<String>)> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut set = HashSet::new();
        let mut list = Vec::new();
        for id in crate::catalog::bundled_ids() {
            if set.insert(id.to_string()) {
                list.push(id.to_string());
            }
        }
        (set, list)
    })
}

/// 같은 canonical 안에서 대표 변형을 고르는 비교(`compareEquivalentModelVariants`, provider 순위 우선, 비용 포함).
fn compare_variants(l: &Variant, r: &Variant, rank: &dyn Fn(&str) -> usize) -> Ordering {
    let (lm, rm) = (l.model, r.model);
    rank(&lm.provider.to_lowercase())
        .cmp(&rank(&rm.provider.to_lowercase()))
        .then_with(|| (!lm.images).cmp(&!rm.images))
        .then_with(|| {
            if l.canonical.to_lowercase() == r.canonical.to_lowercase() {
                let key = l.canonical.trim().to_lowercase();
                (lm.id.trim().to_lowercase() != key).cmp(&(rm.id.trim().to_lowercase() != key))
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| l.source.cmp(&r.source))
        .then_with(|| {
            let lc = lm.cost_input + lm.cost_cache_read;
            let rc = rm.cost_input + rm.cost_cache_read;
            lc.partial_cmp(&rc).unwrap_or(Ordering::Equal)
        })
        .then_with(|| l.order.cmp(&r.order))
        .then_with(|| locale_compare(&l.selector, &r.selector))
}

struct Variant<'a> {
    model: &'a ListedModel,
    canonical: String,
    selector: String,
    source: u8,
    order: usize,
}

/// 원본 `buildCanonicalModelIndex(this.#models)`의 레코드 id: 레지스트리 전체 목록(가용 여부와 무관)에서 그 정규 키를 처음 가진
/// 모델의 정규 id다. 소문자 정규 키 → 표시 id. `all`은 레지스트리 전체 차례(`ModelRegistry::host_listing`).
pub fn canonical_labels(all: &[ListedModel]) -> HashMap<String, String> {
    canonical_labels_with_equivalence(all, None)
}

/// 동등성(`models.yml` `equivalence`) 설정을 적용한 [`canonical_labels`].
pub fn canonical_labels_with_equivalence(all: &[ListedModel], equivalence: Option<&Value>) -> HashMap<String, String> {
    let compiled = compile_equivalence_config(equivalence);
    let mut labels = HashMap::new();
    for m in all {
        let (canonical, _) = compiled.resolve(&m.provider, &m.id);
        labels.entry(canonical.trim().to_lowercase()).or_insert(canonical);
    }
    labels
}

/// `getCanonicalModelSelections({availableOnly, candidates})`를 거쳐 `--list-models`의 canonical 표 줄을 만든다.
/// `models`는 가용·검색 통과 모델이며 카탈로그 순서(대표 변형 동률 처리에 쓰임)로 주어진다.
/// `provider_rank`는 소문자 provider id → 순위(`ProviderSelectionPolicy.rank`).
/// `catalog_order`는 선택자(`provider/id`) → 레지스트리 전체 목록의 첫 자리(원본 `#catalogModelOrder`, 후보 순서가 아니다). 모르면 `usize::MAX`.
/// `labels`는 [`canonical_labels`]의 결과(표의 canonical 열). 없는 키는 그 후보의 정규 id를 쓴다.
pub fn canonical_rows(models: &[&ListedModel], provider_rank: &dyn Fn(&str) -> usize, catalog_order: &dyn Fn(&str) -> usize, labels: &HashMap<String, String>) -> Vec<CanonicalRow> {
    canonical_rows_with_equivalence(models, provider_rank, catalog_order, labels, None)
}

/// 동등성(`models.yml` `equivalence`) 설정을 적용한 [`canonical_rows`].
pub fn canonical_rows_with_equivalence(
    models: &[&ListedModel],
    provider_rank: &dyn Fn(&str) -> usize,
    catalog_order: &dyn Fn(&str) -> usize,
    labels: &HashMap<String, String>,
    equivalence: Option<&Value>,
) -> Vec<CanonicalRow> {
    let compiled = compile_equivalence_config(equivalence);
    let mut index: Vec<(String, Vec<Variant>)> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for model in models {
        let (canonical, source) = compiled.resolve(&model.provider, &model.id);
        let selector = format!("{}/{}", model.provider, model.id);
        let order = catalog_order(&selector);
        let key = canonical.trim().to_lowercase();
        let label = labels.get(&key).cloned().unwrap_or_else(|| canonical.clone());
        let slot = *by_key.entry(key).or_insert_with(|| {
            index.push((label, Vec::new()));
            index.len() - 1
        });
        index[slot].1.push(Variant { model, canonical, selector, source, order });
    }
    let mut rows: Vec<CanonicalRow> = index
        .into_iter()
        .filter_map(|(id, variants)| {
            let best = variants.iter().min_by(|a, b| compare_variants(a, b, provider_rank))?;
            Some(CanonicalRow {
                canonical: id,
                selected: best.selector.clone(),
                variants: variants.len(),
                context: best.model.context_window,
                max_out: best.model.max_tokens,
                variant_names: {
                    let mut names: Vec<(String, String)> = variants.iter().map(|v| (v.selector.clone(), v.model.name.clone())).collect();
                    names.sort_by(|a, b| locale_compare(&a.0, &b.0));
                    names
                },
            })
        })
        .collect();
    rows.sort_by(|a, b| locale_compare(&a.canonical, &b.canonical));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;

    fn rows_for(provider: &str) -> Vec<CanonicalRow> {
        let ms: Vec<&ListedModel> = catalog::bundled().iter().filter(|m| m.provider == provider).collect();
        canonical_rows(&ms, &|_| 1, &|_| usize::MAX, &HashMap::new())
    }

    #[test]
    fn locale_compare는_점보다_하이픈을_앞세우고_대소문자를_무시한다() {
        assert_eq!(locale_compare("claude-fable-5-2", "claude-fable-5.1"), Ordering::Less);
        assert_eq!(locale_compare("claude-fable-5", "claude-fable-5-2"), Ordering::Less);
        assert_eq!(locale_compare("Abc", "abd"), Ordering::Less);
        assert_eq!(locale_compare("a", "A"), Ordering::Less);
        assert_eq!(locale_compare("a1", "a_"), Ordering::Greater);
    }

    #[test]
    fn 날짜_붙은_anthropic_id는_날짜_없는_공식_id로_묶인다() {
        let rows = rows_for("anthropic");
        let r = rows.iter().find(|r| r.canonical == "claude-haiku-4-5").unwrap();
        assert_eq!(r.variants, 2);
        assert_eq!(r.selected, "anthropic/claude-haiku-4-5");
        let opus = rows.iter().find(|r| r.canonical == "claude-opus-4").unwrap();
        assert_eq!(opus.selected, "anthropic/claude-opus-4-20250514");
    }

    #[test]
    fn 점_버전_canonical은_하이픈_id를_대표로_고른다() {
        let rows = rows_for("anthropic");
        let r = rows.iter().find(|r| r.canonical == "claude-fable-5.1").unwrap();
        assert_eq!(r.selected, "anthropic/claude-fable-5-1");
    }

    #[test]
    fn 표는_canonical_id로_정렬된다() {
        let rows = rows_for("anthropic");
        assert!(rows.windows(2).all(|w| locale_compare(&w[0].canonical, &w[1].canonical) != Ordering::Greater));
    }

    #[test]
    fn 동일_동등성_설정은_재로드에도_컴파일_인스턴스와_캐시를_재사용한다() {
        let cfg1 = serde_json::json!({
            "overrides": {"anthropic/claude-haiku-4-5": "custom-haiku"},
            "exclude": ["openai/gpt-6.2-sol"]
        });
        let cfg2 = serde_json::json!({
            "overrides": {"ANTHROPIC/CLAUDE-HAIKU-4-5": " custom-haiku "},
            "exclude": ["OPENAI/GPT-6.2-SOL"]
        });
        let c1 = compile_equivalence_config(Some(&cfg1));
        assert_eq!(c1.resolve("anthropic", "claude-haiku-4-5"), ("custom-haiku".to_string(), 0));
        assert_eq!(c1.resolve("openai", "gpt-6.2-sol"), ("gpt-6.2-sol".to_string(), 3));
        assert_eq!(c1.cache_entry_count(), 2);

        let c2 = compile_equivalence_config(Some(&cfg2));
        assert!(Arc::ptr_eq(&c1, &c2), "같은 내용의 재로드 설정은 같은 컴파일 객체를 재사용해야 한다");
        assert_eq!(c2.cache_entry_count(), 2, "해상도 캐시가 유지되어야 한다");

        let cfg3 = serde_json::json!({
            "overrides": {"anthropic/claude-haiku-4-5": "other-haiku"}
        });
        let c3 = compile_equivalence_config(Some(&cfg3));
        assert!(!Arc::ptr_eq(&c1, &c3));
        assert_eq!(c3.resolve("anthropic", "claude-haiku-4-5"), ("other-haiku".to_string(), 0));
    }
}
