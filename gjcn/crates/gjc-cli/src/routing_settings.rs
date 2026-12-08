//! 스마트 라우팅 설정 서비스(원본 `sdk/routing-settings.ts` `RoutingSettingsService` +
//! `config/autorouting-generator.ts` `generateTierChains` + `config/autorouting-tier-map.ts`의 라벨·지문).
//!
//! 이 재구현은 같은 프로세스 안에서 동기로만 쓰므로 원본의 비동기 부분을 이렇게 단순화한다:
//! - 서비스 발행 미리보기의 WeakMap 권한·`discardPreview`·`isDeepStrictEqual` 동일성 검사(미리보기 생성과
//!   커밋 사이에 다른 쓰기가 없으므로 커밋 시점에 다시 만들어 같은 결과다).
//! - `commitAtomicBatch`의 CAS·파일 잠금·활성화(`activate`) 알림과 그 롤백·`unknownSettings` 상태 불명
//!   (알림 실패 경로가 없어 항상 상태를 안다).
//! - `assertFresh`의 기준선 비교: 미리보기 시점 스냅샷과 커밋 시점이 사실상 같아(단일 쓰기) 형식으로만 둔다.
//!
//! 층 생성·지문·쓰기 결과와 오류 문구·확인 요구는 원본과 같다(`mapFingerprint`는 실측 상수:
//! 원본 지문은 라벨뿐 아니라 3936개 skip 표까지 해시하므로 skip 표는 옮기지 않는다).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use gjc_session::settings_write::{self, BatchPatch};
use gjc_session::{Paths, Settings};

use crate::autorouting::{canonical_json, sha256_hex};

/// 원본 `AUTOROUTING_TIERS`.
pub const TIERS: [&str; 3] = ["fast", "balanced", "strong"];
/// 원본 `AUTOROUTING_GENERATOR_VERSION`(`TIER_MAP_VERSION`과 같은 갱신이면 1).
const GENERATOR_VERSION: u64 = 1;
/// 원본 `computeMapFingerprint(CURATED_TIER_MAP)`(253a42a8 실측값). 라벨+skip+version의 정준 JSON 지문.
pub const MAP_FINGERPRINT: &str = "5e138d39b0b846419fb9d87bc116b4a650cdca18f1e1172faab2338c0d99dde8";

const SELECTOR_DESCRIPTION: &str = "provider/modelId with an optional valid thinking suffix (:minimal|low|medium|high|xhigh), no globs, no bare model ids, no pi/<role> role aliases.";

/// 원본 `CURATED_TIER_LABELS`(수작업 층 라벨): `(모델 키, [(층 번호, 수준, 순위)])`.
/// (층 번호, 수준, 순위).
type TierLabel = (usize, Option<&'static str>, u32);

const LABELS: &[(&str, &[TierLabel])] = &[
    ("anthropic/claude-haiku-5-5", &[(0, None, 1)]),
    ("anthropic/claude-haiku-4-5", &[(0, None, 2)]),
    ("anthropic/claude-sonnet-5-5", &[(1, None, 1)]),
    ("anthropic/claude-sonnet-5", &[(1, None, 2)]),
    ("anthropic/claude-sonnet-4-6", &[(1, None, 3)]),
    ("anthropic/claude-opus-5-5", &[(2, Some("high"), 1)]),
    ("anthropic/claude-opus-5", &[(2, Some("high"), 2)]),
    ("anthropic/claude-opus-4-8", &[(2, Some("high"), 3)]),
    ("openai-codex/gpt-5.6-terra", &[(0, Some("low"), 2), (1, Some("medium"), 2)]),
    ("openai-codex/gpt-6-sol", &[(2, Some("high"), 1)]),
    ("openai-codex/gpt-6.1-sol", &[(2, Some("high"), 2)]),
    ("openai-codex/gpt-6.2-sol", &[(2, Some("high"), 3)]),
    ("openai-codex/gpt-6.1-terra", &[(0, Some("medium"), 1), (1, Some("high"), 1)]),
    ("google/gemini-3.5-flash-lite", &[(0, None, 1)]),
    ("google/gemini-2.5-flash-lite", &[(0, None, 2)]),
    ("google/gemini-3.5-flash", &[(1, None, 1)]),
    ("google/gemini-2.5-flash", &[(1, None, 2)]),
    ("google/gemini-3.1-pro-preview", &[(2, None, 1)]),
    ("google/gemini-2.5-pro", &[(2, None, 2)]),
    ("xai/grok-4.5", &[(0, Some("low"), 1), (1, Some("medium"), 1), (2, Some("high"), 1)]),
    ("xai/grok-4.3", &[(0, Some("low"), 2), (1, Some("medium"), 2), (2, Some("high"), 2)]),
];

/// 원본 `collectTierMapValidationIssues`(#8237): 모듈 로드 시점이 아니라 테스트·CI 경계에서 명시적으로 검증한다.
#[allow(dead_code)]
pub fn collect_tier_map_validation_issues(catalog: &[(String, String)]) -> Vec<(String, String)> {
    let mut issues = Vec::new();
    let catalog_keys: HashSet<String> = catalog.iter().map(|(p, i)| format!("{p}/{i}")).collect();
    let mut seen_keys = HashSet::new();
    for (key, assignments) in LABELS {
        if !seen_keys.insert(*key) {
            issues.push(((*key).to_string(), "Duplicate curated tier label key.".into()));
        }
        if !catalog_keys.contains(*key) {
            issues.push(((*key).to_string(), "Curated tier label key is missing from catalog.".into()));
        }
        if assignments.is_empty() {
            issues.push(((*key).to_string(), "Curated tier label must assign at least one tier.".into()));
            continue;
        }
        let mut seen_tiers = HashSet::new();
        for &(tier, effort, rank) in *assignments {
            if tier >= TIERS.len() {
                issues.push(((*key).to_string(), format!("Invalid tier index {tier}.")));
                continue;
            }
            if !seen_tiers.insert(tier) {
                issues.push(((*key).to_string(), format!("Duplicate tier assignment for {}.", TIERS[tier])));
            }
            if rank == 0 {
                issues.push(((*key).to_string(), format!("Rank must be >= 1 for {}.", TIERS[tier])));
            }
            let selector = match effort {
                Some(e) => format!("{key}:{e}"),
                None => (*key).to_string(),
            };
            if !crate::host::config::valid_selector(&Value::from(selector.as_str())) {
                issues.push(((*key).to_string(), format!("Invalid generated selector: {selector}")));
            }
        }
    }
    issues
}

/// 원본 `validateCuratedTierMap`(#8237): 명시적 호출 경계(테스트·게이트)에서만 실행한다.
#[allow(dead_code)]
pub fn validate_curated_tier_map(catalog: &[(String, String)]) -> Result<(), String> {
    let issues = collect_tier_map_validation_issues(catalog);
    if issues.is_empty() {
        return Ok(());
    }
    let summary = issues.into_iter().map(|(k, d)| format!("{k}: {d}")).collect::<Vec<_>>().join("; ");
    Err(format!("Invalid curated autorouting tier map: {summary}"))
}

fn get_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// 원본 `rawAutoroutingState`/`#effectiveState`가 읽는 세 필드.
#[derive(Clone, Default, PartialEq)]
pub struct RoutingState {
    pub setup: Option<Value>,
    pub tiers: Option<Value>,
    pub provenance: Option<Value>,
}

impl RoutingState {
    fn of(root: &Value) -> Self {
        Self {
            setup: get_path(root, "task.autorouting.setup").cloned(),
            tiers: get_path(root, "task.autorouting.tiers").cloned(),
            provenance: get_path(root, "task.autorouting.provenance").cloned(),
        }
    }
}

/// 원본 `validateAutoroutingSetup`의 이슈(`(경로, 상세)`; 경로가 비면 "setup"으로 잇는다).
pub fn setup_issues(value: &Value) -> Vec<(String, String)> {
    let Some(map) = value.as_object() else { return vec![(String::new(), "Expected an autorouting setup object.".into())] };
    let mut issues = Vec::new();
    for key in map.keys() {
        if !matches!(key.as_str(), "schema" | "providers" | "models") {
            issues.push((key.clone(), "Unknown autorouting setup key.".into()));
        }
    }
    if map.get("schema") != Some(&Value::from(1)) {
        issues.push(("schema".into(), "Expected schema version 1.".into()));
    }
    match map.get("providers") {
        Some(Value::Array(providers)) if !providers.is_empty() => {
            let mut seen = HashSet::new();
            for (index, provider) in providers.iter().enumerate() {
                match provider.as_str() {
                    Some(p) if !p.is_empty() && p.trim() == p => {
                        if !seen.insert(p.to_string()) {
                            issues.push((format!("providers.{index}"), "Provider declarations must be unique.".into()));
                        }
                    }
                    _ => issues.push((format!("providers.{index}"), "Expected a non-empty provider name.".into())),
                }
            }
        }
        _ => issues.push(("providers".into(), "Expected a non-empty array of provider names.".into())),
    }
    match map.get("models") {
        None => {}
        Some(Value::Array(models)) => {
            for (index, model) in models.iter().enumerate() {
                if !crate::host::config::valid_selector(model) {
                    issues.push((format!("models.{index}"), format!("Expected {SELECTOR_DESCRIPTION}")));
                }
            }
        }
        Some(_) => issues.push(("models".into(), "Expected an array of provider-qualified model selectors.".into())),
    }
    issues
}

/// 원본 `AutoroutingProviderOrderHint`(`autoroutingProviderOrderHint`): 같은 공급자 집합의 상대 순서 어긋남
/// + 카탈로그에서 사라진 선언 공급자(선언 철자 그대로).
pub fn provider_order_hint(declared: &[String], current_order: &[String]) -> (bool, Vec<String>) {
    let current: Vec<String> = current_order.iter().map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect();
    let current_set: HashSet<&String> = current.iter().collect();
    let mut declared_ids = Vec::new();
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    for raw in declared {
        let id = raw.trim().to_lowercase();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        if current_set.contains(&id) { declared_ids.push(id) } else { missing.push(raw.clone()) }
    }
    let expected: Vec<&String> = current.iter().filter(|id| seen.contains(*id)).collect();
    let reordered = declared_ids.len() == expected.len() && declared_ids.iter().zip(expected.iter()).any(|(a, b)| a != *b);
    (reordered, missing)
}

/// 원본 `projectCatalogProviderOrder`(=`autoroutingProviderOrder`): 명시 `modelProviderOrder`가 먼저, 나머지는
/// 카탈로그 첫 등장 차례. 카탈로그에 없는 공급자는 빠지고, 돌려주는 철자는 카탈로그 첫 등장 것이다.
pub fn provider_order(catalog: &[(String, String)], explicit: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ordered: Vec<String> = Vec::new();
    for raw in explicit {
        let id = raw.trim().to_lowercase();
        if !id.is_empty() && seen.insert(id.clone()) {
            ordered.push(id);
        }
    }
    let mut spelling: HashMap<String, String> = HashMap::new();
    let mut catalog_providers = Vec::new();
    for (provider, _) in catalog {
        let id = provider.trim().to_lowercase();
        if id.is_empty() {
            continue;
        }
        spelling.entry(id.clone()).or_insert_with(|| provider.clone());
        if seen.insert(id.clone()) {
            catalog_providers.push(id.clone());
            ordered.push(id);
        }
    }
    ordered.into_iter().filter_map(|id| spelling.get(&id).cloned()).collect()
}

/// 원본 `catalogFingerprint`: 정렬된 `{provider,id}` 쌍 배열의 정준 JSON SHA-256.
pub fn catalog_fingerprint(catalog: &[(String, String)]) -> String {
    let mut pairs: Vec<(&String, &String)> = catalog.iter().map(|(p, i)| (p, i)).collect();
    pairs.sort_by(|a, b| format!("{}/{}", a.0, a.1).cmp(&format!("{}/{}", b.0, b.1)));
    let arr: Vec<Value> = pairs.into_iter().map(|(p, i)| Value::Object(Map::from_iter([(String::from("provider"), Value::from(p.clone())), (String::from("id"), Value::from(i.clone()))]))).collect();
    sha256_hex(&canonical_json(Some(&Value::Array(arr))))
}

/// 원본 `splitAllowlistSelector`: 끝의 `:minimal|low|medium|high|xhigh` 꼬리를 뗀다.
fn split_effort(selector: &str) -> &str {
    for level in ["minimal", "low", "medium", "high", "xhigh"] {
        if let Some(base) = selector.strip_suffix(&format!(":{level}")) {
            return base;
        }
    }
    selector
}

/// 원본 `GeneratedTierChains`+`RoutingSettingsPreview`가 지닌 것 중 쓰기·표시에 필요한 부분.
#[derive(Clone)]
pub struct Generated {
    /// 생성된 층 지도(`{fast:[..],balanced:[..],strong:[..]}`, 비어 있는 층은 없다).
    pub tiers: Value,
    /// 쓸 provenance 객체.
    pub provenance: Value,
    /// `sourceIdentity`의 카탈로그 지문(상대 평가에 쓴다).
    pub catalog_fingerprint: String,
}

/// 원본 `materializeTiers`: 선언 공급자 차례로 큐레이션 라벨을 카탈로그·허용목록으로 걸러 층 후보를 모으고,
/// 층별 (공급자 차례, 라벨 순위, 키)로 정렬해 선택자를 dedup한다.
pub fn generate(catalog: &[(String, String)], setup: &Value) -> Result<Generated, String> {
    let catalog_by_key: HashMap<String, String> = catalog.iter().map(|(p, i)| (format!("{p}/{i}").to_lowercase(), format!("{p}/{i}"))).collect();
    let allowlist: Option<HashSet<String>> = setup.get("models").map(|models| models.as_array().map(|a| a.iter().filter_map(Value::as_str).map(|s| split_effort(s).to_lowercase()).collect()).unwrap_or_default());
    let mut seen = HashSet::new();
    let mut ordered_providers = Vec::new();
    for provider in setup.get("providers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if seen.insert(provider.to_lowercase()) {
            ordered_providers.push(provider);
        }
    }
    struct Candidate {
        selector: String,
        key: String,
        rank: u32,
        provider_index: usize,
    }
    let mut tier_candidates: [Vec<Candidate>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (provider_index, provider) in ordered_providers.iter().enumerate() {
        let prefix = provider.to_lowercase();
        for (key, assignments) in LABELS {
            let key_lower = key.to_lowercase();
            if !key_lower.starts_with(&format!("{prefix}/")) {
                continue;
            }
            let Some(selector) = catalog_by_key.get(&key_lower) else { continue };
            if allowlist.as_ref().is_some_and(|a| !a.contains(&key_lower)) {
                continue;
            }
            for (tier, effort, rank) in *assignments {
                let selector = match effort {
                    Some(e) => format!("{selector}:{e}"),
                    None => selector.clone(),
                };
                if !crate::host::config::valid_selector(&Value::from(selector.as_str())) {
                    return Err(format!("Generated selector does not match autorouting grammar or length bound: {selector}"));
                }
                tier_candidates[*tier].push(Candidate { selector, key: (*key).to_string(), rank: *rank, provider_index });
            }
        }
    }
    let mut tiers = Map::new();
    for (index, tier) in TIERS.iter().enumerate() {
        let mut candidates = std::mem::take(&mut tier_candidates[index]);
        candidates.sort_by(|a, b| {
            a.provider_index.cmp(&b.provider_index).then(a.rank.cmp(&b.rank)).then(a.key.to_lowercase().cmp(&b.key.to_lowercase())).then(a.key.cmp(&b.key))
        });
        let mut seen_sel = HashSet::new();
        let selectors: Vec<Value> = candidates.into_iter().filter(|c| seen_sel.insert(c.selector.clone())).map(|c| Value::from(c.selector)).collect();
        if !selectors.is_empty() {
            tiers.insert(tier.to_string(), Value::Array(selectors));
        }
    }
    let tiers = Value::Object(tiers);
    let mut source = Map::new();
    let catalog_fingerprint = catalog_fingerprint(catalog);
    source.insert("catalogFingerprint".into(), Value::from(catalog_fingerprint.as_str()));
    source.insert("mapFingerprint".into(), Value::from(MAP_FINGERPRINT));
    source.insert("generatorVersion".into(), Value::from(GENERATOR_VERSION));
    let mut provenance = Map::new();
    provenance.insert("schema".into(), Value::from(1));
    provenance.insert("source".into(), Value::Object(source));
    provenance.insert("declarationFingerprint".into(), Value::from(sha256_hex(&canonical_json(Some(setup)))));
    provenance.insert("tiersFingerprint".into(), Value::from(sha256_hex(&canonical_json(Some(&tiers)))));
    Ok(Generated { tiers, provenance: Value::Object(provenance), catalog_fingerprint })
}

/// 원본 `evaluateAutoroutingProvenanceState`: 기록 provenance를 현재 카탈로그·지도·층과 비교한다.
/// `Err`은 원본이 `provenance.source` 부재로 던지는 TypeError에 해당한다(호출자는 stale 취급).
pub fn provenance_state(provenance: &Value, catalog_fp: &str, tiers: Option<&Value>) -> Result<(bool, bool, bool), ()> {
    let source = provenance.get("source").ok_or(())?;
    let stale_map = source.get("mapFingerprint").and_then(Value::as_str) != Some(MAP_FINGERPRINT);
    let stale_catalog = source.get("catalogFingerprint").and_then(Value::as_str) != Some(catalog_fp);
    let hand_edited = provenance.get("tiersFingerprint").and_then(Value::as_str) != Some(sha256_hex(&canonical_json(tiers)).as_str());
    Ok((stale_map, stale_catalog, hand_edited))
}

/// 서비스 거절(원본이 던지는 오류 하나당 한 변형).
pub enum Fail {
    /// 평범한 오류(그대로 보여 준다).
    Message(String),
    /// 원본 `RoutingSettingsConfirmationRequiredError`: 기록 층이 손편집이라 확인이 필요하다.
    /// `pending_refresh`는 Refresh 인텐트가 일으킨 경우에만(패널의 "Pending refresh uses …" 줄과 재생 인텐트).
    ConfirmRequired(Box<Confirmation>),
}

/// `Fail::ConfirmRequired`의 자료(상자에 담아 `Result` 크기를 줄인다).
pub struct Confirmation {
    pub pending_refresh: Option<PendingRefresh>,
    pub global: RoutingState,
    pub effective: RoutingState,
}

/// 손편집 확인으로 다시 실행할 인텐트의 자료.
pub struct PendingRefresh {
    /// 재생할 setup(기록 전역 providers를 카탈로그 차례로 건 것).
    pub setup: Value,
    /// 표시용 생성 미리보기(층).
    pub preview: Generated,
}

/// 확인 뒤 재시도가 받는 가드 스냅샷(확인이 일어난 시점의 전역·유효 상태).
pub struct ConfirmGuard {
    pub global: RoutingState,
    pub effective: RoutingState,
}

/// 서비스가 필요로 하는 컨텍스트(패널이 여는 동안 고정되는 카탈로그·공급자 차례).
pub struct Service {
    /// 원본 `getAll()` 목록(`(공급자, id)` 쌍, 발견 모델은 끝).
    pub catalog: Vec<(String, String)>,
    /// 원본 `autoroutingProviderOrder()`의 현재 공급자 우선순위.
    pub order: Vec<String>,
}

/// 원본 `#smartRoutingSetup`: 기록 전역 setup이 유효하면 그것, 아니면 공급자 우선순위로 심는다.
pub fn stored_or_default_setup(settings: &Settings, order: &[String]) -> Value {
    if let Some(stored) = settings.get("task.autorouting.setup").filter(|v| crate::host::config::setup_valid(v)) {
        return stored.clone();
    }
    let mut setup = Map::new();
    setup.insert("schema".into(), Value::from(1));
    setup.insert("providers".into(), Value::Array(order.iter().map(|p| Value::from(p.clone())).collect()));
    Value::Object(setup)
}

/// 원본 `autoroutingProviderOrder()`를 레지스트리 목록에서 푼다.
pub fn order_of(listing: &[(String, String)], settings: &Settings) -> Vec<String> {
    let explicit: Vec<String> = get_path(settings.global_layer(), "modelProviderOrder").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    provider_order(listing, &explicit)
}

/// 원본 `canWriteDurableConfig`: durable `config.yml`이 읽히지 않으면 쓰기를 거절한다(파일이 없으면 쓸 수 있다).
pub fn durable_ok(paths: &Paths) -> bool {
    match std::fs::read_to_string(paths.config_yml()) {
        Ok(text) => matches!(serde_yaml_ng::from_str::<Value>(&text), Ok(Value::Object(_)) | Ok(Value::Null)),
        Err(_) => true,
    }
}

impl Service {
    /// 원본 `previewSmartRouting`: setup 검증 → 층 생성. 이슈 문구는 `{경로||"setup"}: {상세}`를 `; `로 잇는다.
    pub fn preview(&self, draft: &Value) -> Result<Generated, String> {
        let issues = setup_issues(draft);
        if !issues.is_empty() {
            return Err(issues.iter().map(|(p, d)| format!("{}: {d}", if p.is_empty() { "setup" } else { p.as_str() })).collect::<Vec<_>>().join("; "));
        }
        generate(&self.catalog, draft)
    }

    /// 쓰기 가능 검사(원본 `#assertWritable`; 범위 세션·읽히지 않는 durable 거절).
    pub fn assert_writable(&self, paths: &Paths, scoped: bool) -> Result<(), String> {
        if scoped {
            return Err("Smart-routing settings are read-only in a --models-scoped session.".into());
        }
        if !durable_ok(paths) {
            return Err("Cannot change smart-routing settings while durable config is unavailable.".into());
        }
        Ok(())
    }

    /// 원본 `#assertNotHandEdited` 한 단계: 상태에 provenance·tiers가 있고 층 지문이 어긋나면 확인 요구다.
    /// `provenance.source` 부재는 원본이 던지는 TypeError다.
    fn hand_edited(&self, catalog_fp: &str, state: &RoutingState) -> Result<bool, Fail> {
        let (Some(provenance), Some(tiers)) = (state.provenance.as_ref(), state.tiers.as_ref()) else { return Ok(false) };
        match provenance_state(provenance, catalog_fp, Some(tiers)) {
            Ok((_, _, hand_edited)) => Ok(hand_edited),
            Err(()) => Err(Fail::Message("Cannot read properties of undefined (reading 'mapFingerprint')".into())),
        }
    }

    /// 원본 `applySmartRouting`의 커밋 경로(확인 가드·신선 검사·배치 쓰기).
    /// `refresh_guard`는 원본 `authority.refresh`(기록 setup·공급자 차례 스냅샷)다.
    #[allow(clippy::too_many_arguments)] // 원본 커밋 인자(setup·미리보기·가드·확인 표지) 그대로.
    fn commit_apply(
        &self,
        paths: &Paths,
        settings: &Settings,
        preview: &Generated,
        setup: &Value,
        confirm: Option<ConfirmGuard>,
        refresh_guard: Option<&(Value, Vec<String>)>,
        scoped: bool,
    ) -> Result<(), Fail> {
        self.assert_writable(paths, scoped).map_err(Fail::Message)?;
        let global = RoutingState::of(settings.global_layer());
        let effective = RoutingState::of(settings.raw());
        if let Some((recorded_setup, recorded_order)) = refresh_guard {
            if global.setup.as_ref() != Some(recorded_setup) {
                return Err(Fail::Message("Smart-routing setup changed while refresh was preparing; refresh again.".into()));
            }
            if *recorded_order != self.order {
                return Err(Fail::Message("Smart-routing provider order changed; refresh again before applying.".into()));
            }
        }
        match confirm {
            Some(guard) => {
                if global != guard.global || effective != guard.effective {
                    return Err(Fail::Message("Smart-routing hand-edited settings changed; preview again before applying.".into()));
                }
            }
            None => {
                if self.hand_edited(&preview.catalog_fingerprint, &effective)? || self.hand_edited(&preview.catalog_fingerprint, &global)? {
                    return Err(Fail::ConfirmRequired(Box::new(Confirmation { pending_refresh: None, global, effective })));
                }
            }
        }
        settings_write::batch_global(
            paths,
            &[
                BatchPatch::Set("task.autorouting.tiers", preview.tiers.clone()),
                BatchPatch::Set("task.autorouting.setup", setup.clone()),
                BatchPatch::Set("task.autorouting.provenance", preview.provenance.clone()),
            ],
        )
        .map_err(Fail::Message)
    }

    /// 원본 `applySmartRouting`(draft는 검증된 setup JSON).
    pub fn apply(&self, paths: &Paths, settings: &Settings, draft: &Value, confirm: Option<ConfirmGuard>, scoped: bool) -> Result<Generated, Fail> {
        let preview = self.preview(draft).map_err(Fail::Message)?;
        self.commit_apply(paths, settings, &preview, draft, confirm, None, scoped)?;
        Ok(preview)
    }

    /// 원본 `refreshSmartRouting`: 기록 전역 setup에서 카탈로그에 남은 공급자만 다시 생성해 커밋한다.
    pub fn refresh(&self, paths: &Paths, settings: &Settings, confirm: Option<ConfirmGuard>, scoped: bool) -> Result<Generated, Fail> {
        self.assert_writable(paths, scoped).map_err(Fail::Message)?;
        let setup = get_path(settings.global_layer(), "task.autorouting.setup").cloned().filter(crate::host::config::setup_valid);
        let Some(setup) = setup else {
            return Err(Fail::Message("Cannot refresh smart routing without a valid recorded global setup.".into()));
        };
        let declared: HashSet<String> = setup.get("providers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|p| p.trim().to_lowercase()).collect();
        let providers: Vec<String> = self.order.iter().filter(|p| declared.contains(&p.trim().to_lowercase())).cloned().collect();
        if providers.is_empty() {
            return Err(Fail::Message("No declared providers remain in the catalog; smart routing was not updated.".into()));
        }
        let mut draft = setup.clone();
        if let Some(obj) = draft.as_object_mut() {
            obj.insert("providers".into(), Value::Array(providers.iter().map(|p| Value::from(p.clone())).collect()));
        }
        let preview = match self.preview(&draft) {
            Ok(p) => p,
            Err(message) => return Err(Fail::Message(message)),
        };
        match self.commit_apply(paths, settings, &preview, &draft, confirm, Some(&(setup.clone(), self.order.clone())), scoped) {
            Err(Fail::ConfirmRequired(mut c)) => {
                c.pending_refresh = Some(PendingRefresh { setup: draft, preview });
                Err(Fail::ConfirmRequired(c))
            }
            other => other.map(|_| preview),
        }
    }

    /// 원본 `clearGeneratedSetup`: 생성된 층·setup·출처를 한 배치로 지운다.
    pub fn clear(&self, paths: &Paths, scoped: bool) -> Result<(), Fail> {
        self.assert_writable(paths, scoped).map_err(Fail::Message)?;
        settings_write::batch_global(
            paths,
            &[
                BatchPatch::Unset("task.autorouting.tiers"),
                BatchPatch::Unset("task.autorouting.setup"),
                BatchPatch::Unset("task.autorouting.provenance"),
            ],
        )
        .map_err(Fail::Message)
    }

    /// 원본 `setAutoroutingEnabled`: `task.autorouting.enabled`만 전역에 쓴다.
    pub fn set_enabled(&self, paths: &Paths, scoped: bool, enabled: bool) -> Result<(), Fail> {
        self.assert_writable(paths, scoped).map_err(Fail::Message)?;
        settings_write::set_global(paths, "task.autorouting.enabled", Value::from(enabled)).map_err(Fail::Message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 실측(253a42a8)의 62개 공급자 차례: 번들(`google-antigravity`·`google-gemini-cli` 제외) → models.yml(mock) → grok-build → 발견(llama.cpp·omlx).
    fn providers() -> Vec<String> {
        "alibaba-token-plan amazon-bedrock anthropic azure-openai bizrouter cerebras cloudflare-ai-gateway cursor deepinfra deepseek firepass fireworks fugu github-copilot gitlab-duo glm-zcode google google-vertex groq huggingface jetbrains-junie kilo kimi-code kiro litellm mara minimax minimax-cn minimax-code minimax-code-cn mistral moonshot nanogpt nvidia ollama-cloud openai openai-codex opencode opencode-go opencode-zen opengateway openrouter qianfan qwen-portal synthetic together venice vercel-ai-gateway xai xiaomi xiaomi-token-plan-ams xiaomi-token-plan-cn xiaomi-token-plan-sgp zai zenmux mock grok-build llama.cpp omlx"
            .split(' ')
            .map(str::to_string)
            .collect()
    }

    /// 실측 카탈로그 지문 `54be3271…`를 재현하는 모형 카탈로그: 번들+mock+grok-build+발견 모델.
    fn catalog() -> Vec<(String, String)> {
        let mut c = Vec::new();
        for p in providers() {
            c.push((p.clone(), "m".into()));
        }
        // 라벨이 가리키는 모델만 있으면 된다(지문은 쌍 전체를 해시하므로 모형 수가 실제와 달라 다른 지문이 나온다).
        for (key, _) in LABELS {
            let (p, i) = key.split_once('/').expect("키");
            c.push((p.to_string(), i.to_string()));
        }
        c
    }

    fn setup(providers: &[&str]) -> Value {
        serde_json::json!({"schema": 1, "providers": providers})
    }

    #[test]
    fn 공급자_차례는_카탈로그_첫_등장과_명시_우선순위를_잇는다() {
        let catalog: Vec<(String, String)> = vec![
            ("Anthropic".into(), "x".into()),
            ("mock".into(), "m".into()),
            ("grok-build".into(), "g".into()),
            ("mock".into(), "n".into()),
        ];
        // 명시 우선순위가 카탈로그 차례보다 먼저 오고, 없는 공급자는 빠지며, 철자는 첫 등장 것으로 돌린다.
        let order = provider_order(&catalog, &["GROK-Build".into(), " missing ".into()]);
        assert_eq!(order, vec!["grok-build".to_string(), "Anthropic".to_string(), "mock".to_string()]);
        let order = provider_order(&catalog, &[]);
        assert_eq!(order, vec!["Anthropic".to_string(), "mock".to_string(), "grok-build".to_string()]);
    }

    #[test]
    fn 공급자_차례_힌트는_상대_순서_어긋남과_사라짐을_잡는다() {
        let current = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(provider_order_hint(&["a".into(), "b".into(), "c".into()], &current), (false, vec![]));
        assert_eq!(provider_order_hint(&["b".into(), "a".into(), "c".into()], &current), (true, vec![]));
        assert_eq!(provider_order_hint(&["a".into(), "gone".into()], &current), (false, vec!["gone".to_string()]));
    }

    #[test]
    fn setup_검증_이슈가_원본_문구와_같다() {
        assert_eq!(setup_issues(&serde_json::json!(1)), vec![(String::new(), "Expected an autorouting setup object.".to_string())]);
        let issues = setup_issues(&serde_json::json!({"schema": 1, "providers": ["a", "a", " "], "models": ["pi/x"], "extra": 1}));
        assert_eq!(
            issues,
            vec![
                ("extra".to_string(), "Unknown autorouting setup key.".to_string()),
                ("providers.1".to_string(), "Provider declarations must be unique.".to_string()),
                ("providers.2".to_string(), "Expected a non-empty provider name.".to_string()),
                ("models.0".to_string(), format!("Expected {SELECTOR_DESCRIPTION}")),
            ]
        );
        assert_eq!(setup_issues(&serde_json::json!({"schema": 1, "providers": []})), vec![("providers".to_string(), "Expected a non-empty array of provider names.".to_string())]);
        assert!(setup_issues(&serde_json::json!({"schema": 1, "providers": ["a"], "models": ["a/m:high"]})).is_empty());
    }

    #[test]
    fn 층_생성은_공급자_차례_순위_키로_정렬하고_허용목록을_건른다() {
        let catalog: Vec<(String, String)> = vec![
            ("xai".into(), "grok-4.5".into()),
            ("xai".into(), "grok-4.3".into()),
            ("anthropic".into(), "claude-haiku-5-5".into()),
            ("anthropic".into(), "claude-sonnet-5-5".into()),
        ];
        // xai를 먼저 두면 xai 후보가 anthropic보다 먼저 온다.
        let g = generate(&catalog, &setup(&["xai", "anthropic"])).unwrap();
        assert_eq!(
            g.tiers["fast"],
            serde_json::json!(["xai/grok-4.5:low", "xai/grok-4.3:low", "anthropic/claude-haiku-5-5"])
        );
        assert_eq!(g.tiers["balanced"], serde_json::json!(["xai/grok-4.5:medium", "xai/grok-4.3:medium", "anthropic/claude-sonnet-5-5"]));
        assert_eq!(g.tiers["strong"], serde_json::json!(["xai/grok-4.5:high", "xai/grok-4.3:high"]));
        // 허용목록은 수준 꼬리를 떼고 비교한다.
        let g2 = generate(&catalog, &serde_json::json!({"schema": 1, "providers": ["xai"], "models": ["xai/grok-4.5:high"]})).unwrap();
        assert_eq!(g2.tiers["fast"], serde_json::json!(["xai/grok-4.5:low"]));
        // 카탈로그에 없는 라벨은 빠진다: anthropic 라벨 모델이 카탈로그에 없으면 fast는 xai만 남는다.
        let g3 = generate(&catalog, &setup(&["xai"])).unwrap();
        assert_eq!(g3.tiers["fast"], serde_json::json!(["xai/grok-4.5:low", "xai/grok-4.3:low"]));
    }

    #[test]
    fn 실측_지문을_재현한다() {
        // 253a42a8의 /routing apply가 쓴 provenance의 declaration·tiers 지문을 그대로 재현한다(모형 카탈로그 지문 제외).
        let catalog = catalog();
        let g = generate(&catalog, &serde_json::json!({"schema": 1, "providers": providers()})).unwrap();
        let prov = &g.provenance;
        assert_eq!(prov["source"]["mapFingerprint"], MAP_FINGERPRINT);
        assert_eq!(prov["source"]["generatorVersion"], 1);
        assert_eq!(prov["declarationFingerprint"], "fb6f2273e031c53c9fd9edc65db692a24af83e23235383136aa9676143e03cb7");
        assert_eq!(prov["tiersFingerprint"], "9539b9ef6b9d9486052dd7b96f4dac2fc47414fa073ce5274168d252bb8fab40");
        let strong = g.tiers["strong"].as_array().unwrap();
        assert!(strong.contains(&serde_json::json!("openai-codex/gpt-6.2-sol:high")));
    }

    #[test]
    fn deferred_curated_tier_map_validates_against_bundled_catalog() {
        let bundled: Vec<(String, String)> = gjc_session::catalog::bundled()
            .iter()
            .map(|m| (m.provider.clone(), m.id.clone()))
            .collect();
        assert_eq!(validate_curated_tier_map(&bundled), Ok(()));
        // Missing catalog entries are flagged when explicitly validated.
        assert!(!collect_tier_map_validation_issues(&[]).is_empty());
    }

    #[test]
    fn 출처_상태_평가는_map_catalog_handedit을_구분한다() {
        let prov = serde_json::json!({
            "schema": 1, "source": {"catalogFingerprint": "good", "mapFingerprint": MAP_FINGERPRINT, "generatorVersion": 1},
            "declarationFingerprint": "x", "tiersFingerprint": sha256_hex(&canonical_json(Some(&serde_json::json!({"fast": ["mock/m"]}))))
        });
        let tiers = serde_json::json!({"fast": ["mock/m"]});
        assert_eq!(provenance_state(&prov, "good", Some(&tiers)), Ok((false, false, false)));
        assert_eq!(provenance_state(&prov, "other", Some(&tiers)), Ok((false, true, false)));
        assert_eq!(provenance_state(&prov, "good", Some(&serde_json::json!({"fast": ["other/m"]}))), Ok((false, false, true)));
        // source 부재는 원본의 TypeError 자리다.
        assert!(provenance_state(&serde_json::json!({"schema": 2}), "good", Some(&tiers)).is_err());
    }
}
