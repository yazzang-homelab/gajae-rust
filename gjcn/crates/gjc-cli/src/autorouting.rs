//! `task.autorouting`의 유효 상태와 `/routing` 상태 보고(원본 `config/autorouting-contract.ts`의
//! `validateAutoroutingEffective`·`normalizeTierMap`·`matchesRecordedTiersFingerprint`와
//! `slash-commands/helpers/autorouting-status.ts` `buildAutoroutingStatusReport`).
//!
//! 선택자 문법(`isValidAutoroutingSelector`)과 출처 검증(`validateAutoroutingProvenance`의 이슈 유무)은
//! `host::config`(config.patch 검증이 같은 원본 함수를 이미 이식한 것)를 다시 쓴다.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// 원본 `AUTOROUTING_TIERS`.
const TIERS: [&str; 3] = ["fast", "balanced", "strong"];

/// 원본 `AutoroutingEffective`: 켜져 있고 쓸 수 있는 층 사슬이 하나라도 있으면 그 정규화 지도.
pub enum Effective {
    Active { map: Vec<(String, Vec<String>)> },
    Off { detail: Option<String> },
}

/// 원본 `validateAutoroutingEffective`: 병합된 `task.autorouting` 조각 하나를 본다.
pub fn effective(fragment: Option<&Value>) -> Effective {
    let Some(fragment) = fragment.and_then(Value::as_object) else {
        return Effective::Off { detail: None };
    };
    match fragment.get("enabled") {
        None | Some(Value::Bool(false)) => Effective::Off { detail: None },
        Some(Value::Bool(true)) => {
            let map = normalize_tier_map(fragment.get("tiers"));
            if map.is_empty() {
                Effective::Off {
                    detail: Some("Autorouting is enabled but has no usable tiers. Generate them from the /model smart-routing panel.".to_string()),
                }
            } else {
                Effective::Active { map }
            }
        }
        Some(_) => Effective::Off {
            detail: Some("task.autorouting.enabled must be a boolean true to enable autorouting.".to_string()),
        },
    }
}

/// 원본 `normalizeTierMap`: 각 층의 문자열|문자열 배열에서 문법이 맞는 선택자만 남긴다(빈 층은 뺀다).
fn normalize_tier_map(value: Option<&Value>) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let Some(map) = value.and_then(Value::as_object) else { return out };
    for tier in TIERS {
        let raw: Vec<&Value> = match map.get(tier) {
            Some(v @ Value::String(_)) => vec![v],
            Some(Value::Array(items)) => items.iter().collect(),
            _ => Vec::new(),
        };
        let usable: Vec<String> = raw
            .into_iter()
            .filter(|v| crate::host::config::valid_selector(v))
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !usable.is_empty() {
            out.push((tier.to_string(), usable));
        }
    }
    out
}

/// 원본 `canonicalAutoroutingJson`(객체 키 정렬·배열은 저장 순서·배열 안 `undefined`는 `null`).
/// 원본 `canonicalAutoroutingJson`(객체 키 정렬·배열은 저장 순서·배열 안 `undefined`는 `null`).
pub(crate) fn canonical_json(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(v @ (Value::Bool(_) | Value::String(_))) => serde_json::to_string(v).unwrap_or_default(),
        Some(Value::Number(n)) => js_number(n),
        Some(Value::Array(items)) => {
            let inner: Vec<String> = items
                .iter()
                .map(|item| match canonical_json(Some(item)) {
                    s if s == "undefined" => "null".to_string(),
                    s => s,
                })
                .collect();
            format!("[{}]", inner.join(","))
        }
        Some(Value::Object(map)) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .filter_map(|key| {
                    let encoded = canonical_json(map.get(*key));
                    (encoded != "undefined").then(|| format!("{}:{}", serde_json::to_string(key).unwrap_or_default(), encoded))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// JS `JSON.stringify(number)`: 유한 정수는 소수점 없이, 무한·NaN은 `null`.
fn js_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    let Some(f) = n.as_f64().filter(|f| f.is_finite()) else { return "null".to_string() };
    if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
        return format!("{}", f as i64);
    }
    serde_json::to_string(&f).unwrap_or_else(|_| "null".to_string())
}

/// 원본 `autoroutingSha256`: 정준 JSON의 SHA-256 소문자 hex.
pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 원본 `matchesRecordedTiersFingerprint`(원시 tiers 값의 지문과 비교한다).
fn tiers_fingerprint_matches(provenance: &Value, tiers: Option<&Value>) -> bool {
    let expected = sha256_hex(&canonical_json(tiers));
    provenance.get("tiersFingerprint").and_then(Value::as_str) == Some(expected.as_str())
}

/// 원본 `displaySafe`: 탭 치환 → 표시 불가 제어열 제거 → 보이는 폭 200으로 자르기(`MAX_STATUS_LINE_WIDTH`).
fn display_safe(text: &str) -> String {
    let clean = gjc_ui::components::transcript_viewer::validate_display_line(&gjc_tui::utils::replace_tabs(text));
    gjc_tui::utils::truncate_to_width(&clean, 200, gjc_tui::text::Ellipsis::Unicode, false)
}

/// 원본 `buildAutoroutingStatusReport`: 병합된 `task.autorouting` 조각 하나로 그린다
/// (`snapshot.tiers`·`snapshot.provenance`도 같은 병합 값이다).
pub fn status_report(fragment: Option<&Value>) -> String {
    let tiers = fragment.and_then(Value::as_object).and_then(|m| m.get("tiers"));
    let provenance = fragment.and_then(Value::as_object).and_then(|m| m.get("provenance"));
    match effective(fragment) {
        Effective::Off { detail } => {
            let detail = detail.unwrap_or_else(|| "Autorouting is disabled; every Task item uses manual model resolution.".to_string());
            format!("Autorouting: off\n{}", display_safe(&detail))
        }
        Effective::Active { map } => {
            let malformed = provenance.is_some_and(|p| !crate::host::config::provenance_valid(p));
            let generated = !malformed && provenance.is_some_and(|p| tiers_fingerprint_matches(p, tiers));
            let label = if malformed {
                "hand-authored tiers"
            } else if generated {
                "generated"
            } else if provenance.is_none() {
                "hand-authored tiers"
            } else {
                "generated, hand-edited"
            };
            let mut lines = vec![format!("Autorouting: on ({label})")];
            if malformed {
                lines.push("Recorded generation provenance is invalid; treating tiers as hand-authored.".to_string());
            }
            for tier in TIERS {
                let rendered = map
                    .iter()
                    .find(|(name, _)| name == tier)
                    .map(|(_, chain)| display_safe(&chain.join(" -> ")))
                    .unwrap_or_else(|| "(unmapped, falls back to manual)".to_string());
                lines.push(format!("  {tier}: {rendered}"));
            }
            lines.join("\n")
        }
    }
}

/// 원본 `validateAutoroutingLocal`의 "이슈 있음" 판정(경로·문구는 보고가 쓰지 않는다).
/// 스키마가 아는 `task.autorouting` 키는 enabled·tiers·setup·provenance 넷뿐이다.
fn local_invalid(fragment: &Value) -> bool {
    let Some(map) = fragment.as_object() else { return true };
    for key in map.keys() {
        if !matches!(key.as_str(), "enabled" | "tiers" | "setup" | "provenance") {
            return true;
        }
    }
    if let Some(enabled) = map.get("enabled")
        && !enabled.is_boolean()
    {
        return true;
    }
    if let Some(setup) = map.get("setup")
        && !crate::host::config::setup_valid(setup)
    {
        return true;
    }
    if let Some(provenance) = map.get("provenance")
        && !crate::host::config::provenance_valid(provenance)
    {
        return true;
    }
    if let Some(tiers) = map.get("tiers") {
        let Some(tiers) = tiers.as_object() else { return true };
        for (key, value) in tiers {
            if !TIERS.contains(&key.as_str()) {
                return true;
            }
            let selectors: Vec<&Value> = match value {
                v @ Value::String(_) => vec![v],
                Value::Array(items) => items.iter().collect(),
                _ => return true,
            };
            if selectors.is_empty() || selectors.iter().any(|v| !v.is_string() || !crate::host::config::valid_selector(v)) {
                return true;
            }
        }
    }
    false
}

/// 쓰기 뒤 병합 `task.autorouting`이 무효인가(원본 hot-reload `SETTINGS_INVALID`의 자동 라우팅 범위).
/// 다른 설정 경로의 무효는 여기서 보지 않는다(스키마 진단 전체는 미이식).
pub fn invalid(fragment: Option<&Value>) -> bool {
    let Some(fragment) = fragment else { return false };
    local_invalid(fragment)
        || match effective(Some(fragment)) {
            Effective::Off { detail } => detail.is_some(),
            Effective::Active { .. } => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 시험용 출처(`validateAutoroutingProvenance`가 통과하는 모양): 지문만 인자로 채운다.
    fn provenance(tiers_fingerprint: &str) -> Value {
        json!({
            "schema": 1,
            "source": {
                "catalogFingerprint": "a".repeat(64),
                "mapFingerprint": "b".repeat(64),
                "generatorVersion": 1,
            },
            "declarationFingerprint": "c".repeat(64),
            "tiersFingerprint": tiers_fingerprint,
        })
    }

    fn fp(tiers: &Value) -> String {
        sha256_hex(&canonical_json(Some(tiers)))
    }

    #[test]
    fn 꺼짐_기본_문구() {
        let expected = "Autorouting: off\nAutorouting is disabled; every Task item uses manual model resolution.";
        assert_eq!(status_report(None), expected);
        assert_eq!(status_report(Some(&json!({"enabled": false}))), expected);
        assert_eq!(status_report(Some(&json!("x"))), expected);
        assert_eq!(status_report(Some(&json!({}))), expected);
    }

    #[test]
    fn 켜짐_플래그가_bool_true가_아니면_설정_오류_문구() {
        let report = status_report(Some(&json!({"enabled": "yes", "tiers": {"fast": "a/b"}})));
        assert_eq!(report, "Autorouting: off\ntask.autorouting.enabled must be a boolean true to enable autorouting.");
    }

    #[test]
    fn 켜져도_쓸_층이_없으면_map_absent_문구() {
        let report = status_report(Some(&json!({"enabled": true})));
        assert_eq!(report, "Autorouting: off\nAutorouting is enabled but has no usable tiers. Generate them from the /model smart-routing panel.");
        // 문법이 틀린 선택자만 있으면 쓸 수 있는 층이 없는 것과 같다.
        let report = status_report(Some(&json!({"enabled": true, "tiers": {"fast": ["bare-model", "pi/x", "a/*"]}})));
        assert_eq!(report, "Autorouting: off\nAutorouting is enabled but has no usable tiers. Generate them from the /model smart-routing panel.");
    }

    #[test]
    fn 손으로_쓴_층은_tiers를_정규화해_찍는다() {
        let fragment = json!({
            "enabled": true,
            "tiers": {
                "fast": "p/m1:low",
                "balanced": ["p/m2", "bad", "p/m3:high"],
                "unknown": ["p/m9"],
            },
        });
        let report = status_report(Some(&fragment));
        assert_eq!(
            report,
            "Autorouting: on (hand-authored tiers)\n  fast: p/m1:low\n  balanced: p/m2 -> p/m3:high\n  strong: (unmapped, falls back to manual)"
        );
    }

    #[test]
    fn 출처_지문이_맞으면_generated_아니면_hand_edited() {
        let tiers = json!({"fast": ["p/m1"], "balanced": ["p/m2"]});
        let mut fragment = json!({"enabled": true, "tiers": tiers.clone(), "provenance": provenance(&fp(&tiers))});
        assert!(status_report(Some(&fragment)).starts_with("Autorouting: on (generated)\n"));
        // tiers를 손으로 고치면 지문이 어긋나 "generated, hand-edited"다.
        fragment["tiers"] = json!({"fast": ["p/m1"], "strong": ["p/m3"]});
        assert!(status_report(Some(&fragment)).starts_with("Autorouting: on (generated, hand-edited)\n"));
    }

    #[test]
    fn 출처가_깨지면_손글씨_층으로_보고_경고_줄을_단다() {
        let mut bad = provenance(&"0".repeat(64));
        bad["schema"] = json!(2);
        let fragment = json!({"enabled": true, "tiers": {"fast": ["p/m1"]}, "provenance": bad});
        let report = status_report(Some(&fragment));
        assert!(report.starts_with("Autorouting: on (hand-authored tiers)\n"));
        assert!(report.contains("Recorded generation provenance is invalid; treating tiers as hand-authored."));
    }

    #[test]
    fn 정준_json은_키를_정렬하고_배열_순서를_지킨다() {
        let v = json!({"b": 1, "a": [true, "x", null]});
        assert_eq!(canonical_json(Some(&v)), "{\"a\":[true,\"x\",null],\"b\":1}");
        assert_eq!(canonical_json(None), "undefined");
        assert_eq!(canonical_json(Some(&Value::Null)), "null");
        // 정준 표현의 지문은 원본과 같은 SHA-256이다(고정값: sha256("{}")·sha256("undefined")).
        assert_eq!(sha256_hex(&canonical_json(Some(&json!({})))), "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a");
        assert_eq!(sha256_hex("undefined"), "eb045d78d273107348b0300c01d29b7552d622abbc6faf81b3ec55359aa9950c");
        // `{"fast":["a/b"]}`의 지문이 맞는 출처는 generated로 분류된다(고정 지문으로 원본 해시를 잠근다).
        let tiers = json!({"fast": ["a/b"]});
        let fragment = json!({"enabled": true, "tiers": tiers, "provenance": provenance("abb59cd4c88fc90bd618cafcc98a4301feb25dbabaa9bfefda87f2b3de2d239e")});
        assert!(status_report(Some(&fragment)).starts_with("Autorouting: on (generated)\n"));
    }

    #[test]
    fn 표시_안전은_제어열을_지우고_200열에서_자른다() {
        assert_eq!(display_safe("a\tb"), "a   b");
        assert_eq!(display_safe("x\x07y\x1b[2Jz"), "xyz");
        let long = "p/".to_string() + &"m".repeat(300);
        assert_eq!(gjc_tui::utils::visible_width(&display_safe(&long)), 200);
    }

    #[test]
    fn 무효_판정은_로컬_이슈와_유효_이슈를_본다() {
        assert!(!invalid(None));
        assert!(!invalid(Some(&json!({"enabled": false}))));
        assert!(!invalid(Some(&json!({"enabled": true, "tiers": {"fast": "p/m"}}))));
        // enabled=true인데 쓸 층이 없으면 유효 이슈(map_absent)다.
        assert!(invalid(Some(&json!({"enabled": true}))));
        assert!(invalid(Some(&json!({"enabled": "yes"}))));
        // 꺼져 있어도 조각 자체의 로컬 이슈는 무효다.
        assert!(invalid(Some(&json!({"enabled": false, "provenance": {"schema": 2}}))));
        assert!(invalid(Some(&json!({"enabled": false, "tiers": {"x": ["p/m"]}}))));
        assert!(invalid(Some(&json!({"enabled": false, "tiers": {"fast": ["bare"]}}))));
        assert!(invalid(Some(&json!({"enabled": false, "bogus": 1}))));
        assert!(invalid(Some(&json!("text"))));
    }
}
