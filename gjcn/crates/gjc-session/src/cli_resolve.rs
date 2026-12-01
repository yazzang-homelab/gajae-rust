//! `--model`·`--provider`·브로커 `model.resolve`의 선택자 해석. 원본 `resolveCliModel`(`config/model-resolver.ts:1605`)의 이식이다.
//!
//! 원본은 후보로 `modelRegistry.getAll()`(번들 + 레지스트리 + models.yml **전부**, 자격 유무·끈 공급자와 무관)을 쓴다. 자격이 있는 모델만 담은
//! `ModelRegistry::all()`과 섞지 않으려고 `host_listing()`(같은 `getAll()`의 목록 표현)을 후보로 쓰는 별도 경로다.
//! 자격은 해석 뒤 시작 단계(`main.ts` `applyStartupModelProfilesForRoot` → `setModelTemporary`)가 따로 확인한다.
//!
//! 단계(`resolveSelector`, `model-resolver.ts:649`): 정확(공급자/id → 정식(canonical) id → 동등 id → bare id → 공급자 고정) → 퍼지 → glob →
//! thinking 접미사를 한 번 떼고 같은 단계. 동점은 `pickPreferredModel`(사용 순서 → 공급자 사용 순서 → 이미지 입력 → openrouter 후순위 →
//! 후보 순서 → selector 문자열)로 고른다. 정식 id 해석은 `model-equivalence.ts`(`canonical.rs`)와 `ProviderSelectionPolicy.rank`를 쓴다.
//!
//! 원본과 다른 점: 해석 결과의 `selector`(정식 id로 쓴 기본 역할 문자열)는 만들지 않는다(호출자가 쓰지 않는다).
//! models.yml 모델 중 지원하지 않는 API의 것은 `host_listing()`에 없다(`unsupported()` 목록으로만 있다).
//! 닫히지 않은 `{`처럼 깨진 glob은 `Bun.Glob`이 첫 대안만 맞추지만 여기서는 맞는 모델이 없는 것으로 본다.

use crate::canonical::{canonical_id_of, locale_compare};
use crate::catalog::{self, ListedModel};
use crate::models::ModelRegistry;
use fancy_regex::Regex;
use gjc_core::Effort;
use serde_json::Value;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const NO_MODELS: &str = "No models available. Check your installation or add models to models.json.";
/// 원본 `IMAGE_ONLY_CHAT_MESSAGE`(`ai/src/models.ts:152`).
pub const IMAGE_ONLY_CHAT_MESSAGE: &str = "This model is image-only. Use it as the image role, not as the chat model.";

/// `resolveCliModel`이 고른 모델과 selector의 thinking 접미사(`off`·`inherit` 포함, 없으면 `None`).
#[derive(Debug, Clone)]
pub struct CliPick {
    pub model: ListedModel,
    pub thinking: Option<String>,
    /// 고른 모델이 이미지 전용인가(`resolveCliModel`은 오류로 돌려주지만, 늦춘 해석 `parseModelPattern`은 그대로 쓴다).
    pub image_only: bool,
}

impl CliPick {
    /// 요청에 실을 thinking 단계(`off`·`inherit`은 `None`).
    pub fn effort(&self) -> Option<Effort> {
        self.thinking.as_deref().and_then(Effort::parse)
    }
}

fn is_thinking_level(s: &str) -> bool {
    matches!(s, "inherit" | "off") || Effort::parse(s).is_some()
}

/// `splitSelectorThinkingSuffix`(`thinking.ts:86`): 마지막 `:` 뒤를 한 번만 뗀다.
enum Suffix<'a> {
    None,
    Level(&'a str, &'a str),
    Invalid,
}

fn split_suffix(selector: &str) -> Suffix<'_> {
    match selector.rfind(':') {
        None => Suffix::None,
        Some(i) => {
            let (head, level) = (&selector[..i], &selector[i + 1..]);
            if is_thinking_level(level) { Suffix::Level(head, level) } else { Suffix::Invalid }
        }
    }
}

fn selector_of(m: &ListedModel) -> String {
    format!("{}/{}", m.provider, m.id)
}

// ───────── 동등 변형 비교(`compareEquivalentModelVariants`, `model-equivalence.ts:145`) ─────────

#[derive(Default)]
struct CmpOpts<'a> {
    provider_rank_first: bool,
    provider_rank: Option<&'a dyn Fn(&str) -> usize>,
    canonical_id: Option<&'a str>,
    source_rank: Option<(u8, u8)>,
    model_order: Option<&'a dyn Fn(&ListedModel) -> usize>,
    include_cost: bool,
    /// 원본 `finalize !== false`: 끝에서 selector 문자열로 가른다.
    finalize: bool,
}

fn compare_equivalent(l: &ListedModel, r: &ListedModel, o: &CmpOpts) -> Ordering {
    let (lv, rv) = (u8::from(!l.images), u8::from(!r.images));
    let provider = || match o.provider_rank {
        Some(rank) => rank(&l.provider.to_lowercase()).cmp(&rank(&r.provider.to_lowercase())),
        None => Ordering::Equal,
    };
    if o.provider_rank_first {
        let d = provider();
        if d != Ordering::Equal {
            return d;
        }
        if lv != rv {
            return lv.cmp(&rv);
        }
    } else {
        if lv != rv {
            return lv.cmp(&rv);
        }
        let d = provider();
        if d != Ordering::Equal {
            return d;
        }
    }
    if let Some(key) = o.canonical_id {
        let key = key.trim().to_lowercase();
        let (le, re) = (u8::from(l.id.trim().to_lowercase() != key), u8::from(r.id.trim().to_lowercase() != key));
        if le != re {
            return le.cmp(&re);
        }
    }
    if let Some((ls, rs)) = o.source_rank
        && ls != rs
    {
        return ls.cmp(&rs);
    }
    if o.include_cost {
        let (lc, rc) = (l.cost_input + l.cost_cache_read, r.cost_input + r.cost_cache_read);
        if lc != rc {
            return lc.partial_cmp(&rc).unwrap_or(Ordering::Equal);
        }
    }
    if let Some(order) = o.model_order {
        let (lo, ro) = (order(l), order(r));
        if lo != ro {
            return lo.cmp(&ro);
        }
    }
    if o.finalize { locale_compare(&selector_of(l), &selector_of(r)) } else { Ordering::Equal }
}

// ───────── 정식(canonical) 색인(`buildCanonicalModelIndex`, `model-equivalence.ts:866`) ─────────

struct Variant {
    canonical_id: String,
    selector: String,
    /// 전체 목록에서의 위치.
    idx: usize,
    /// 출처 순위: override·bundled 1, heuristic 2, fallback 3.
    source: u8,
}

struct Canon {
    by_id: HashMap<String, Vec<Variant>>,
    /// 소문자 selector → 정식 id(같은 selector가 둘 이상이면 모호해 뺀다).
    by_selector: HashMap<String, String>,
    /// `#catalogModelOrder`: selector → 처음 나온 위치.
    catalog_order: HashMap<String, usize>,
}

impl Canon {
    fn build(all: &[ListedModel], equivalence: Option<&Value>) -> Canon {
        let overrides: HashMap<String, String> = equivalence
            .and_then(|e| e.get("overrides"))
            .and_then(Value::as_object)
            .map(|o| o.iter().filter_map(|(k, v)| Some((k.trim().to_lowercase(), v.as_str()?.trim().to_string()))).filter(|(k, v)| !k.is_empty() && !v.is_empty()).collect())
            .unwrap_or_default();
        let exclude: HashSet<String> = equivalence
            .and_then(|e| e.get("exclude"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| Some(v.as_str()?.trim().to_lowercase())).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let mut by_id: HashMap<String, Vec<Variant>> = HashMap::new();
        let mut by_selector: HashMap<String, String> = HashMap::new();
        let mut ambiguous: HashSet<String> = HashSet::new();
        let mut catalog_order: HashMap<String, usize> = HashMap::new();
        for (idx, m) in all.iter().enumerate() {
            let selector = selector_of(m);
            let key = selector.trim().to_lowercase();
            let (canonical_id, source) = if let Some(id) = overrides.get(&key) {
                (id.clone(), 1)
            } else if exclude.contains(&key) {
                (m.id.clone(), 3)
            } else {
                canonical_id_of(&m.id)
            };
            by_id.entry(canonical_id.trim().to_lowercase()).or_default().push(Variant { canonical_id: canonical_id.clone(), selector: selector.clone(), idx, source });
            if by_selector.contains_key(&key) || ambiguous.contains(&key) {
                by_selector.remove(&key);
                ambiguous.insert(key);
            } else {
                by_selector.insert(key, canonical_id);
            }
            catalog_order.entry(selector).or_insert(idx);
        }
        for variants in by_id.values_mut() {
            variants.sort_by(|a, b| locale_compare(&a.selector, &b.selector));
        }
        Canon { by_id, by_selector, catalog_order }
    }
}

// ───────── 해석 ─────────

struct Ctx<'a> {
    reg: &'a ModelRegistry,
    all: &'a [ListedModel],
    equivalence: Option<&'a Value>,
    canon: OnceCell<Canon>,
}

impl Ctx<'_> {
    fn canon(&self) -> &Canon {
        self.canon.get_or_init(|| Canon::build(self.all, self.equivalence))
    }
}

struct Resolver<'a> {
    ctx: &'a Ctx<'a>,
    /// 정식 id 단계를 쓰는가(원본 `modelRegistry`가 주어졌는가).
    use_canonical: bool,
    cands: Vec<&'a ListedModel>,
    usage_rank: HashMap<String, usize>,
    provider_usage_rank: HashMap<String, usize>,
    /// `formatModelString` → 후보 안의 위치(나중 것이 이긴다, 원본 `modelOrder.set`).
    order: HashMap<String, usize>,
    cand_keys: HashSet<String>,
    index: OnceCell<HashMap<(String, String), Option<usize>>>,
}

type Pick = (ListedModel, Option<String>);

impl<'a> Resolver<'a> {
    fn new(ctx: &'a Ctx<'a>, use_canonical: bool, cands: Vec<&'a ListedModel>, usage_order: &[String]) -> Resolver<'a> {
        let mut usage_rank = HashMap::new();
        let mut provider_usage_rank = HashMap::new();
        for (i, key) in usage_order.iter().enumerate() {
            usage_rank.entry(key.to_lowercase()).or_insert(i);
            // `parseModelString`: `/`가 첫 글자가 아닐 때만 공급자가 있다.
            if let Some(slash) = key.find('/').filter(|s| *s > 0) {
                provider_usage_rank.entry(key[..slash].to_lowercase()).or_insert(i);
            }
        }
        let order = cands.iter().enumerate().map(|(i, m)| (selector_of(m), i)).collect();
        let cand_keys = cands.iter().map(|m| selector_of(m)).collect();
        Resolver { ctx, use_canonical, cands, usage_rank, provider_usage_rank, order, cand_keys, index: OnceCell::new() }
    }

    /// `pickPreferredModel`(`model-resolver.ts:354`).
    fn pick_preferred<'b>(&self, cands: &[&'b ListedModel]) -> Option<&'b ListedModel> {
        if cands.len() <= 1 {
            return cands.first().copied();
        }
        let order = |m: &ListedModel| self.order.get(&selector_of(m)).copied().unwrap_or(usize::MAX);
        cands.iter().copied().min_by(|a, b| {
            let (au, bu) = (self.usage_rank.get(&selector_of(a).to_lowercase()), self.usage_rank.get(&selector_of(b).to_lowercase()));
            if au.is_some() || bu.is_some() {
                return au.copied().unwrap_or(usize::MAX).cmp(&bu.copied().unwrap_or(usize::MAX));
            }
            let (ap, bp) = (self.provider_usage_rank.get(&a.provider.to_lowercase()), self.provider_usage_rank.get(&b.provider.to_lowercase()));
            if ap.is_some() || bp.is_some() {
                return ap.copied().unwrap_or(usize::MAX).cmp(&bp.copied().unwrap_or(usize::MAX));
            }
            let variant = compare_equivalent(a, b, &CmpOpts::default());
            if variant != Ordering::Equal {
                return variant;
            }
            let (ad, bd) = (a.provider.eq_ignore_ascii_case("openrouter"), b.provider.eq_ignore_ascii_case("openrouter"));
            if ad != bd {
                return if ad { Ordering::Greater } else { Ordering::Less };
            }
            compare_equivalent(a, b, &CmpOpts { model_order: Some(&order), finalize: true, ..Default::default() })
        })
    }

    /// `resolveProviderModelReference`(`model-resolver.ts:215`).
    fn provider_reference(&self, provider: &str, model_id: &str) -> Option<ListedModel> {
        let (provider, id) = (provider.trim(), model_id.trim());
        let (lp, li) = (provider.to_lowercase(), id.to_lowercase());
        if lp.is_empty() || li.is_empty() {
            return None;
        }
        if let Some(m) = self.cands.iter().find(|m| m.provider == provider && m.id == id) {
            return Some((*m).clone());
        }
        let index = self.index.get_or_init(|| {
            let mut index: HashMap<(String, String), Option<usize>> = HashMap::new();
            for (i, m) in self.cands.iter().enumerate() {
                let key = (m.provider.to_lowercase(), m.id.to_lowercase());
                match index.get(&key) {
                    Some(_) => {
                        index.insert(key, None);
                    }
                    None => {
                        index.insert(key, Some(i));
                    }
                }
            }
            index
        });
        match index.get(&(lp.clone(), li)) {
            Some(None) => return None,
            Some(Some(i)) => return Some(self.cands[*i].clone()),
            None => {}
        }
        if lp != "openrouter" {
            return None;
        }
        for fallback in openrouter_fallback_ids(model_id).into_iter().skip(1) {
            match index.get(&(lp.clone(), fallback.to_lowercase())) {
                Some(None) => return None,
                Some(Some(i)) => {
                    let mut clone = self.cands[*i].clone();
                    if clone.name == clone.id {
                        clone.name = model_id.to_string();
                    }
                    if let Some(m) = clone.model.as_mut() {
                        if m.name == m.id {
                            m.name = model_id.to_string();
                        }
                        m.id = model_id.to_string();
                    }
                    clone.id = model_id.to_string();
                    return Some(clone);
                }
                None => {}
            }
        }
        None
    }

    /// `resolveCanonicalModel(id, { availableOnly: false, candidates })`(`model-registry.ts:6971`).
    fn canonical_model(&self, canonical_id: &str) -> Option<ListedModel> {
        let canon = self.ctx.canon();
        let variants: Vec<&Variant> = canon.by_id.get(&canonical_id.trim().to_lowercase())?.iter().filter(|v| self.cand_keys.contains(&v.selector)).collect();
        let rank = |p: &str| self.ctx.reg.provider_rank(p);
        let catalog_order = |m: &ListedModel| canon.catalog_order.get(&selector_of(m)).copied().unwrap_or(usize::MAX);
        let best = variants.iter().copied().min_by(|l, r| {
            let (lm, rm) = (&self.ctx.all[l.idx], &self.ctx.all[r.idx]);
            compare_equivalent(
                lm,
                rm,
                &CmpOpts {
                    provider_rank_first: true,
                    provider_rank: Some(&rank),
                    canonical_id: (l.canonical_id == r.canonical_id).then_some(l.canonical_id.as_str()),
                    source_rank: Some((l.source, r.source)),
                    model_order: Some(&catalog_order),
                    include_cost: true,
                    finalize: true,
                },
            )
        })?;
        Some(self.ctx.all[best.idx].clone())
    }

    /// `findStrictExactModelMatch`(`model-resolver.ts:481`).
    fn strict_exact(&self, pattern: &str) -> Option<ListedModel> {
        let trimmed = pattern.trim();
        // 명시한 provider/model은 정식 id 합치기를 건너뛴다.
        if let Some(slash) = trimmed.find('/') {
            let (provider, id) = (trimmed[..slash].trim(), trimmed[slash + 1..].trim());
            if !provider.is_empty()
                && !id.is_empty()
                && let Some(m) = self.provider_reference(provider, id)
            {
                return Some(m);
            }
        }
        if self.use_canonical && !trimmed.is_empty() && !trimmed.contains('/') {
            if let Some(m) = self.canonical_model(trimmed) {
                return Some(m);
            }
            // `findExactEquivalentModelMatch`: 같은 id의 모델들이 한 정식 id로 모일 때 그 정식 모델.
            let lower = trimmed.to_lowercase();
            let exact: Vec<&&ListedModel> = self.cands.iter().filter(|m| m.id.to_lowercase() == lower).collect();
            if !exact.is_empty() {
                let canon = self.ctx.canon();
                let ids: HashSet<&String> = exact.iter().filter_map(|m| canon.by_selector.get(&selector_of(m).to_lowercase())).filter(|id| !id.is_empty()).collect();
                if ids.len() == 1
                    && let Some(m) = self.canonical_model(ids.into_iter().next()?)
                {
                    return Some(m);
                }
            }
        }
        // 정확한 id(대소문자 무시): 공급자 없는 id와 경로 접미 id(`openai/gpt-4o:extended`)만 공급자를 넘나든다.
        let slash = pattern.find('/');
        let thinking = matches!(split_suffix(pattern), Suffix::Level(..));
        let route_suffix_id = slash.is_some_and(|s| !pattern[..s].contains(':') && pattern[s + 1..].contains(':')) && !thinking;
        let lower = pattern.to_lowercase();
        if slash.is_none() || route_suffix_id {
            let exact: Vec<&ListedModel> = self.cands.iter().copied().filter(|m| m.id.to_lowercase() == lower).collect();
            if !exact.is_empty() {
                return self.pick_preferred(&exact).cloned();
            }
        }
        // 공급자를 명시한 선택자는 정확 일치만 한다.
        if let Some(slash) = slash {
            let provider = pattern[..slash].trim().to_lowercase();
            let model_id = pattern[slash + 1..].trim().to_lowercase();
            let exact: Vec<&ListedModel> = self.cands.iter().copied().filter(|m| m.provider.to_lowercase() == provider && m.id.to_lowercase() == model_id).collect();
            return self.pick_preferred(&exact).cloned();
        }
        None
    }

    /// `findFuzzyModelMatch`(`model-resolver.ts:565`).
    fn fuzzy(&self, pattern: &str) -> Option<ListedModel> {
        if pattern.contains('/') {
            return None;
        }
        let lower = pattern.to_lowercase();
        let matches: Vec<&ListedModel> = self.cands.iter().copied().filter(|m| m.id.to_lowercase().contains(&lower) || m.name.to_lowercase().contains(&lower)).collect();
        if matches.is_empty() {
            return None;
        }
        let aliases: Vec<&ListedModel> = matches.iter().copied().filter(|m| is_alias(&m.id)).collect();
        if !aliases.is_empty() {
            return self.pick_preferred(&aliases).cloned();
        }
        let mut dated: Vec<&ListedModel> = matches;
        if dated.len() == 1 {
            return dated.pop().cloned();
        }
        dated.sort_by(|a, b| locale_compare(&b.id, &a.id));
        let top = dated.first()?.id.clone();
        let top_candidates: Vec<&ListedModel> = dated.into_iter().filter(|m| m.id == top).collect();
        self.pick_preferred(&top_candidates).cloned()
    }

    /// `findGlobMatch`(`model-resolver.ts:794`): `Bun.Glob`(`*`은 `/`를 넘지 않는다)로 `provider/id`와 id를 본다.
    fn glob(&self, selector: &str) -> Option<ListedModel> {
        if !selector.contains(['*', '?', '[']) {
            return None;
        }
        let glob = compile_glob(&selector.to_lowercase())?;
        let matched: Vec<&ListedModel> = self.cands.iter().copied().filter(|m| glob.is_match(selector_of(m).to_lowercase()) || glob.is_match(m.id.to_lowercase())).collect();
        self.pick_preferred(&matched).cloned()
    }

    fn try_match(&self, pattern: &str) -> Option<ListedModel> {
        self.strict_exact(pattern).or_else(|| self.fuzzy(pattern))
    }

    /// `resolveSelector`(`model-resolver.ts:649`). `allowInvalidThinkingSelectorFallback: false`(CLI)다.
    fn resolve(&self, selector: &str) -> Option<Pick> {
        if let Some(m) = self.strict_exact(selector).or_else(|| self.fuzzy(selector)).or_else(|| self.glob(selector)) {
            return Some((m, None));
        }
        let (slash, colon) = (selector.find('/'), selector.rfind(':'));
        if let (Some(s), Some(c)) = (slash, colon)
            && c < s
        {
            return None;
        }
        let Suffix::Level(head, level) = split_suffix(selector) else { return None };
        let m = self.strict_exact(head).or_else(|| self.try_match(head)).or_else(|| self.glob(head))?;
        Some((m, Some(level.to_string())))
    }
}

/// `Bun.Glob`과 같은 규칙: `*`·`?`는 `/`를 넘지 않고 `**`는 넘는다. `[...]`·`[!...]`·`{a,b}`·`\\`이스케이프를 지원한다.
fn compile_glob(pattern: &str) -> Option<globset::GlobMatcher> {
    Some(globset::GlobBuilder::new(pattern).literal_separator(true).build().ok()?.compile_matcher())
}

/// `isAlias`(`model-resolver.ts:390`): `-latest`로 끝나거나 `-YYYYMMDD` 날짜 접미가 없는 id.
fn is_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let b = id.as_bytes();
    let dated = b.len() >= 9 && b[b.len() - 9] == b'-' && b[b.len() - 8..].iter().all(u8::is_ascii_digit);
    !dated
}

/// `getOpenRouterFallbackModelIds`(`model-resolver.ts:150`): 경로 접미(`:nitro` 등)와 날짜 접미를 벗긴 후보를 너비 우선으로 모은다.
fn openrouter_fallback_ids(model_id: &str) -> Vec<String> {
    static DATE: OnceLock<Regex> = OnceLock::new();
    let date = DATE.get_or_init(|| Regex::new(r"(?i)-\d{8}(?=$|:)").expect("정규식"));
    let mut ordered: Vec<String> = Vec::new();
    let mut queue = std::collections::VecDeque::from([model_id.to_string()]);
    let mut seen: HashSet<String> = HashSet::new();
    while let Some(candidate) = queue.pop_front() {
        if candidate.is_empty() || !seen.insert(candidate.clone()) {
            continue;
        }
        ordered.push(candidate.clone());
        if let Some(colon) = candidate.rfind(':') {
            let suffix = candidate[colon + 1..].trim();
            if !suffix.is_empty() && !is_thinking_level(suffix) {
                queue.push_back(candidate[..colon].to_string());
            }
        }
        if let Ok(Some(m)) = date.find(&candidate) {
            let stripped = format!("{}{}", &candidate[..m.start()], &candidate[m.end()..]);
            if stripped != candidate {
                queue.push_back(stripped);
            }
        }
    }
    ordered
}

impl ModelRegistry {
    /// 원본 `resolveCliModel`(`model-resolver.ts:1605`)에서 이미지 전용 검사만 뺀 것. 공급자도 `:`도 없는 `--model`이 풀리지 않으면 원본은
    /// 해석을 확장 등록 뒤로 미루고(`main.ts:1620`) 이 검사가 없는 `parseModelPattern`(`sdk/session.ts:4727`)으로 같은 목록을 다시 푼다.
    /// `extensions`는 번들 확장(`grok-build`)이 모델을 등록한 뒤인가: `resolveCliModel`은 `createAgentSession`이 확장을 싣기 전에 돌므로 `false`,
    /// 늦춘 해석은 그 뒤이므로 `true`다.
    pub fn resolve_cli_pick(&self, provider: Option<&str>, model: &str, usage_order: &[String], extensions: bool) -> Result<CliPick, String> {
        self.resolve_cli_inner(provider, model, usage_order, extensions)
    }

    /// 원본 `resolveCliModel`(`model-resolver.ts:1605`). `usage_order`는 `AgentStorage.getModelUsageOrder()`(없으면 빈 목록, 브로커 호출은 항상 빈 목록).
    /// 오류 문구는 원본과 같다: `Unknown provider "<p>". …`, `Model "<선택자>" not found. …`, 이미지 전용 모델 안내.
    pub fn resolve_cli_all(&self, provider: Option<&str>, model: &str, usage_order: &[String]) -> Result<CliPick, String> {
        let pick = self.resolve_cli_inner(provider, model, usage_order, false)?;
        if pick.image_only { Err(IMAGE_ONLY_CHAT_MESSAGE.to_string()) } else { Ok(pick) }
    }

    fn resolve_cli_inner(&self, provider: Option<&str>, model: &str, usage_order: &[String], extensions: bool) -> Result<CliPick, String> {
        if model.is_empty() {
            // 원본은 `--model`이 비면 아무것도 해석하지 않는다(`model`·`error` 모두 `undefined`). 호출자는 모델 없음으로 안내한다.
            return Err(NO_MODELS.to_string());
        }
        let mut all = self.host_listing();
        if !extensions {
            all.retain(|m| m.provider != gjc_ai::grok_build::PROVIDER || self.is_configured(&m.provider, &m.id));
        }
        if all.is_empty() {
            return Err(NO_MODELS.to_string());
        }
        let found_provider = match provider {
            Some(p) => match all.iter().find(|m| m.provider.to_lowercase() == p.to_lowercase()) {
                Some(m) => Some(m.provider.clone()),
                None => return Err(format!("Unknown provider \"{p}\". Use --list-models to see available providers/models.")),
            },
            None => None,
        };
        let input = model.trim();
        let pattern: String = match &found_provider {
            Some(p) => {
                let prefix = format!("{p}/");
                if input.to_lowercase().starts_with(&prefix.to_lowercase()) { input.chars().skip(prefix.chars().count()).collect() } else { input.to_string() }
            }
            None => input.to_string(),
        };
        let candidates: Vec<&ListedModel> = match &found_provider {
            Some(p) => all.iter().filter(|m| m.provider.to_lowercase() == p.to_lowercase()).collect(),
            None => all.iter().collect(),
        };
        let selector_input = match &found_provider {
            Some(p) => format!("{p}/{pattern}"),
            None => pattern.clone(),
        };
        let ctx = Ctx { reg: self, all: &all, equivalence: self.equivalence(), canon: OnceCell::new() };
        let exact_provider = found_provider.as_ref().and_then(|_| Resolver::new(&ctx, false, candidates.clone(), usage_order).resolve(&selector_input));
        let resolved = exact_provider.or_else(|| {
            let sel = if found_provider.is_some() { pattern.as_str() } else { selector_input.as_str() };
            Resolver::new(&ctx, found_provider.is_none(), candidates.clone(), usage_order).resolve(sel)
        });
        let Some((picked, thinking)) = resolved else {
            return Err(format!("Model \"{selector_input}\" not found. Use --list-models to see available models."));
        };
        let image_only = catalog::is_image_only(&picked.provider, &picked.id);
        Ok(CliPick { model: picked, thinking, image_only })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CredentialEnv;

    /// 자격이 하나도 없는 레지스트리(원본 실측: 키 없는 격리 HOME의 `gjc --model … -p`).
    fn bare() -> ModelRegistry {
        ModelRegistry::from_yaml("", CredentialEnv::from_map(Default::default())).expect("빈 레지스트리")
    }

    fn pick(provider: Option<&str>, model: &str) -> Result<(String, Option<String>), String> {
        bare().resolve_cli_all(provider, model, &[]).map(|p| (format!("{}/{}", p.model.provider, p.model.id), p.thinking))
    }

    #[test]
    fn 자격이_없어도_전체_목록에서_원본과_같은_모델을_고른다() {
        // 아래 기대값은 원본 gjc-0.20.0을 키 없는 HOME에서 돌린 실측(`No API key for <선택>`)이다.
        let cases = [
            ("anthropic/claude-sonnet-4-5", "anthropic/claude-sonnet-4-5"),
            ("claude-sonnet-4-5", "google-antigravity/claude-sonnet-4-5"),
            ("claude-sonnet", "kilo/~anthropic/claude-sonnet-latest"),
            ("sonnet", "amazon-bedrock/anthropic.claude-3-5-sonnet-20240620-v1:0"),
            ("gpt-5", "github-copilot/gpt-5"),
            ("ANTHROPIC/Claude-Sonnet-4-5", "anthropic/claude-sonnet-4-5"),
            ("anthropic/*sonnet-4-5", "anthropic/claude-sonnet-4-5"),
            ("*sonnet-4-5*", "amazon-bedrock/au.anthropic.claude-sonnet-4-5-20250929-v1:0"),
        ];
        for (selector, expected) in cases {
            assert_eq!(pick(None, selector).map(|p| p.0), Ok(expected.to_string()), "{selector}");
        }
    }

    #[test]
    fn thinking_접미는_떼어_돌려주고_잘못된_접미는_못_찾는다() {
        assert_eq!(pick(None, "claude-sonnet:high"), Ok(("kilo/~anthropic/claude-sonnet-latest".to_string(), Some("high".to_string()))));
        assert_eq!(pick(None, "anthropic/claude-sonnet-4-5:off").map(|p| p.1), Ok(Some("off".to_string())));
        assert_eq!(pick(None, "claude-sonnet-4-5:bogus").unwrap_err(), "Model \"claude-sonnet-4-5:bogus\" not found. Use --list-models to see available models.");
    }

    #[test]
    fn 공급자_지정과_오류_문구는_원본과_같다() {
        assert_eq!(pick(Some("Anthropic"), "claude-sonnet-4-5").map(|p| p.0), Ok("anthropic/claude-sonnet-4-5".to_string()));
        assert_eq!(pick(Some("anthropic"), "anthropic/claude-sonnet-4-5").map(|p| p.0), Ok("anthropic/claude-sonnet-4-5".to_string()));
        assert_eq!(pick(Some("anthropic"), "nope").unwrap_err(), "Model \"anthropic/nope\" not found. Use --list-models to see available models.");
        assert_eq!(pick(Some("nope"), "x").unwrap_err(), "Unknown provider \"nope\". Use --list-models to see available providers/models.");
        assert_eq!(pick(None, "nope/x").unwrap_err(), "Model \"nope/x\" not found. Use --list-models to see available models.");
        assert_eq!(pick(None, "").unwrap_err(), NO_MODELS);
    }

    #[test]
    fn 이미지_전용_모델은_오류이고_늦춘_해석은_그대로_쓴다() {
        assert_eq!(pick(Some("openai"), "gpt-image-2").unwrap_err(), IMAGE_ONLY_CHAT_MESSAGE);
        let deferred = bare().resolve_cli_pick(None, "openai/gpt-image-2", &[], true).expect("해석");
        assert!(deferred.image_only);
        assert_eq!((deferred.model.provider.as_str(), deferred.model.id.as_str()), ("openai", "gpt-image-2"));
    }

    #[test]
    fn 사용_순서가_동점_선호를_바꾼다() {
        let usage = vec!["anthropic/claude-sonnet-4-5".to_string()];
        let picked = bare().resolve_cli_all(None, "sonnet", &usage).expect("해석");
        assert_eq!((picked.model.provider.as_str(), picked.model.id.as_str()), ("anthropic", "claude-sonnet-4-5"));
    }

    #[test]
    fn openrouter_경로_접미_id는_요청한_id로_복제한다() {
        let picked = bare().resolve_cli_all(None, "openrouter/openai/gpt-4o:nitro", &[]).expect("해석");
        assert_eq!((picked.model.provider.as_str(), picked.model.id.as_str()), ("openrouter", "openai/gpt-4o:nitro"));
        assert_eq!(picked.model.model.as_ref().map(|m| m.id.as_str()), Some("openai/gpt-4o:nitro"));
    }

    /// 기대값은 `Bun.Glob(패턴).match(문자열)`(bun 1.4.0)을 직접 돌려 만든 표다.
    #[test]
    fn glob은_bun_glob과_같다() {
        let strs = ["anthropic/claude-sonnet-4-5", "claude-sonnet-4-5", "claude-sonnet-4-4", "gpt-4o", "gpt-5", "abc", "a*b", "a/b", "x/y", "x/m/y", "a.c", "claude-a", "[abc", "kilo/~anthropic/claude-sonnet-latest", "gpt-5.5", "a", "}", ".", "x/a/b/y", "a]"];
        let table: &[(&str, &[&str])] = &[
            ("*", &["claude-sonnet-4-5", "claude-sonnet-4-4", "gpt-4o", "gpt-5", "abc", "a*b", "a.c", "claude-a", "[abc", "gpt-5.5", "a", "}", ".", "a]"]),
            ("**", &["anthropic/claude-sonnet-4-5", "claude-sonnet-4-5", "claude-sonnet-4-4", "gpt-4o", "gpt-5", "abc", "a*b", "a/b", "x/y", "x/m/y", "a.c", "claude-a", "[abc", "kilo/~anthropic/claude-sonnet-latest", "gpt-5.5", "a", "}", ".", "x/a/b/y", "a]"]),
            ("*sonnet*", &["claude-sonnet-4-5", "claude-sonnet-4-4"]),
            ("anthropic/*", &["anthropic/claude-sonnet-4-5"]),
            ("anthropic/**", &["anthropic/claude-sonnet-4-5"]),
            ("*/claude-*", &["anthropic/claude-sonnet-4-5"]),
            ("claude-?", &["claude-a"]),
            ("claude-sonnet-4-[45]", &["claude-sonnet-4-5", "claude-sonnet-4-4"]),
            ("claude-sonnet-4-[!5]", &["claude-sonnet-4-4"]),
            ("claude-sonnet-4-[^5]", &["claude-sonnet-4-4"]),
            ("{claude,gpt}-*", &["claude-sonnet-4-5", "claude-sonnet-4-4", "gpt-4o", "gpt-5", "claude-a", "gpt-5.5"]),
            ("gpt-{4,5}*", &["gpt-4o", "gpt-5", "gpt-5.5"]),
            ("a?c", &["abc", "a.c"]),
            ("[a-c]*", &["claude-sonnet-4-5", "claude-sonnet-4-4", "abc", "a*b", "a.c", "claude-a", "a", "a]"]),
            ("*.5", &["gpt-5.5"]),
            ("anthropic/claude-sonnet-4-5", &["anthropic/claude-sonnet-4-5"]),
            ("*sonnet-4-5*", &["claude-sonnet-4-5"]),
            ("[abc", &[]),
            ("a\\*b", &["a*b"]),
            ("x/**/y", &["x/y", "x/m/y", "x/a/b/y"]),
            ("**/claude-*", &["anthropic/claude-sonnet-4-5", "claude-sonnet-4-5", "claude-sonnet-4-4", "claude-a", "kilo/~anthropic/claude-sonnet-latest"]),
            ("?*", &["claude-sonnet-4-5", "claude-sonnet-4-4", "gpt-4o", "gpt-5", "abc", "a*b", "a.c", "claude-a", "[abc", "gpt-5.5", "a", "}", ".", "a]"]),
            ("[a-z]?", &["a]"]),
            ("[]a]", &["a"]),
            ("[!]a]", &["}", "."]),
            ("a}", &[]),
            ("*{5,6}", &["claude-sonnet-4-5", "gpt-5", "gpt-5.5"]),
            ("claude-*-{4,5}-?", &["claude-sonnet-4-5", "claude-sonnet-4-4"]),
            (".", &["."]),
        ];
        let mut wrong = Vec::new();
        for (pattern, matching) in table {
            let compiled = compile_glob(pattern);
            for s in strs {
                let got = compiled.as_ref().is_some_and(|g| g.is_match(s));
                if got != matching.contains(&s) {
                    wrong.push(format!("패턴 {pattern:?} 문자열 {s:?} 기대 {}", !got));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
