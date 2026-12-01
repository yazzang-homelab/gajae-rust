//! 상태줄의 OAuth 구독 사용량(원본 `tool-status-header.ts`의 `refreshUsageInBackground` + `#normalizeUsageReports`).
//!
//! 원본은 상태줄을 그릴 때마다 백그라운드 조회를 시도하되, 진행 중이거나 마지막 조회(성공·실패 모두)가 5분 안이면 건너뛴다.
//! 조회는 `AuthStorage.fetchUsageReports`(여기서는 `gjc_session::usage_fetch::fetch_usage_reports`)이고, 결과를 지금 모델의 공급자
//! 몫만 골라 `usage` 세그먼트의 창 목록(5h·7d …)으로 바꾼다. 결과가 오면 상태줄을 다시 그린다.
//!
//! 조회는 별도 스레드의 현재 스레드 런타임에서 돈다(그리기 스레드의 `Rc` 상태와 떨어져 있다). 같은 공급자 자격이 쓰는
//! `cache` 표의 보고서 행은 자격 순위(`usage_rank::order_for_request`)도 그대로 읽는다.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use gjc_ui::status_line::types::UsageWindow;
use serde_json::Value;

const REFRESH_TTL_MS: f64 = 5.0 * 60_000.0;

#[derive(Default)]
struct State {
    agent_db: Option<PathBuf>,
    base_urls: HashMap<String, String>,
    /// 사용량 공급자의 환경 키(원본 `getEnvApiKey`): 저장 자격이 없을 때 API 키 자격으로 조회한다.
    env_keys: HashMap<String, String>,
    reports: Option<Vec<Value>>,
    fetched_at: f64,
    in_flight: bool,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

static CHANGED: AtomicBool = AtomicBool::new(false);

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 대화형 시작 때 한 번: 조회를 켜고(원본 `usageProbeMode: network`) `agent.db`와 공급자별 주소(원본 `getProviderBaseUrl`)를 둔다.
pub fn configure(agent_db: PathBuf, registry: &gjc_session::ModelRegistry) {
    gjc_session::usage_fetch::set_network(true);
    let base_urls = gjc_session::usage_fetch::PROVIDERS.iter().filter_map(|p| registry.provider_base_url(p).map(|b| (p.to_string(), b))).collect();
    let env_keys = gjc_session::usage_fetch::PROVIDERS.iter().filter_map(|p| registry.provider_env_key(p).map(|k| (p.to_string(), k))).collect();
    let mut s = lock();
    s.agent_db = Some(agent_db);
    s.base_urls = base_urls;
    s.env_keys = env_keys;
}

/// 원본 `modelRegistry.isUsingOAuth(model)`을 상태줄 세션 값에 채운다. 그릴 때마다 파일을 읽지 않도록 공급자별로 2초 기억한다.
pub fn with_oauth(mut session: gjc_ui::status_line::types::SegmentSession) -> gjc_ui::status_line::types::SegmentSession {
    static MEMO: OnceLock<Mutex<HashMap<String, (f64, bool)>>> = OnceLock::new();
    let Some(provider) = session.model.as_ref().map(|m| m.provider.clone()) else { return session };
    let Some(agent_db) = lock().agent_db.clone() else { return session };
    let now = gjc_session::usage_rank::now_ms();
    let mut memo = MEMO.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let value = match memo.get(&provider) {
        Some((at, v)) if now - at < 2_000.0 => *v,
        _ => {
            let v = crate::account_inventory::has_oauth(&agent_db, &provider);
            memo.insert(provider, (now, v));
            v
        }
    };
    session.using_oauth = value;
    session
}

/// 원본 `refreshUsageInBackground`.
pub fn refresh_in_background() {
    let now = gjc_session::usage_rank::now_ms();
    let (agent_db, base_urls, env_keys) = {
        let mut s = lock();
        let Some(db) = s.agent_db.clone() else { return };
        if s.in_flight || (s.fetched_at > 0.0 && now - s.fetched_at < REFRESH_TTL_MS) {
            return;
        }
        s.in_flight = true;
        (db, s.base_urls.clone(), s.env_keys.clone())
    };
    std::thread::spawn(move || {
        let reports = tokio::runtime::Builder::new_current_thread().enable_all().build().ok().map(|rt| {
            rt.block_on(gjc_session::usage_fetch::fetch_usage_reports(&agent_db, &|p: &str| base_urls.get(p).cloned(), &|p: &str| env_keys.get(p).cloned()))
        });
        let mut s = lock();
        if let Some(r) = reports {
            s.reports = Some(r);
            CHANGED.store(true, Ordering::SeqCst);
        }
        s.fetched_at = gjc_session::usage_rank::now_ms();
        s.in_flight = false;
    });
}

/// 결과가 새로 왔으면 한 번 참(상태줄을 다시 그린다).
pub fn take_changed() -> bool {
    CHANGED.swap(false, Ordering::SeqCst)
}

fn storage_provider(p: &str) -> &str {
    crate::credential_selector::storage_provider(p)
}

/// 원본 `usageReportAccountId`: 보고서 메타데이터의 `accountId`.
fn report_account_id(report: &Value) -> Option<&str> {
    report.get("metadata")?.get("accountId")?.as_str()
}

/// 원본 `#normalizeUsageReports`: 지금 공급자의 5h·7d(Codex는 primary·secondary, grok-build는 weekly) 창.
pub fn segment(active_provider: Option<&str>, active_codex_account: Option<&str>) -> Option<Vec<UsageWindow>> {
    let s = lock();
    normalize(s.reports.as_deref()?, active_provider.map(storage_provider)?, active_codex_account, gjc_session::usage_rank::now_ms())
}

fn normalize(reports: &[Value], active: &str, codex_account: Option<&str>, now: f64) -> Option<Vec<UsageWindow>> {
    let codex_count = match (active, codex_account) {
        ("openai-codex", Some(acc)) => reports
            .iter()
            .filter(|r| r.get("provider").and_then(Value::as_str).map(storage_provider) == Some(active) && report_account_id(r) == Some(acc))
            .count(),
        _ => 0,
    };
    let ambiguous = codex_count > 1;
    let mut windows: Vec<UsageWindow> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |key: String, label: &str, fraction: f64, resets_at: Option<f64>, unit: char| {
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        let div = if unit == 'm' { 60_000.0 } else { 3_600_000.0 };
        windows.push(UsageWindow {
            label: label.to_string(),
            percent: fraction * 100.0,
            reset_value: resets_at.map(|r| ((r - now) / div).round().max(0.0)),
            reset_unit: Some(unit),
        });
    };
    let codex_label = |window_id: Option<&str>, fallback: &str| -> String {
        match window_id {
            Some(w) if w.len() > 1 && w[..w.len() - 1].bytes().all(|b| b.is_ascii_digit()) && (w.ends_with('h') || w.ends_with('d')) => w.to_string(),
            _ => fallback.to_string(),
        }
    };
    for report in reports {
        let Some(provider) = report.get("provider").and_then(Value::as_str).map(storage_provider) else { continue };
        if provider != active {
            continue;
        }
        if provider == "openai-codex" && (codex_account.is_none() || ambiguous || report_account_id(report) != codex_account) {
            continue;
        }
        let Some(limits) = report.get("limits").and_then(Value::as_array) else { continue };
        for l in limits {
            let Some(fraction) = l.get("amount").and_then(|a| a.get("usedFraction")).and_then(Value::as_f64) else { continue };
            let id = l.get("id").and_then(Value::as_str).unwrap_or("");
            let scope = l.get("scope");
            let sget = |k: &str| scope.and_then(|s| s.get(k)).and_then(Value::as_str);
            if let Some(sp) = sget("provider").map(storage_provider)
                && sp != provider
            {
                continue;
            }
            let window_id = sget("windowId").or_else(|| l.get("window").and_then(|w| w.get("id")).and_then(Value::as_str));
            let tier = sget("tier");
            let model_id = sget("modelId");
            let resets_at = l.get("window").and_then(|w| w.get("resetsAt")).and_then(Value::as_f64);
            if provider == "openai-codex" {
                if id == "openai-codex:primary" || (id.is_empty() && window_id.is_some_and(|w| w != "7d") && model_id.is_none()) {
                    let label = codex_label(window_id, "primary");
                    let unit = if label.ends_with('d') { 'h' } else { 'm' };
                    push("codex:primary".into(), &label, fraction, resets_at, unit);
                } else if id == "openai-codex:secondary" || (id.is_empty() && window_id == Some("7d") && model_id.is_none()) {
                    let label = codex_label(window_id, "secondary");
                    let unit = if label.ends_with('d') { 'h' } else { 'm' };
                    push("codex:secondary".into(), &label, fraction, resets_at, unit);
                }
            } else if window_id == Some("5h") && tier.is_none() {
                push(format!("{provider}:5h"), "5h", fraction, resets_at, 'm');
            } else if window_id == Some("7d") && tier.is_none() && provider != "grok-build" && provider != "xai" {
                push(format!("{provider}:7d"), "7d", fraction, resets_at, 'h');
            } else if provider == "grok-build" && id == "grok-build:weekly" && window_id == Some("weekly") && tier.is_none() {
                push("grok-build:weekly".into(), "weekly", fraction, resets_at, 'h');
            }
        }
    }
    (!windows.is_empty()).then_some(windows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 지금_공급자의_5h_7d_창만_고른다() {
        let now = 1_000_000_000_000.0;
        let reports = vec![
            json!({"provider": "anthropic", "limits": [
                {"id": "anthropic:5h", "scope": {"provider": "anthropic", "windowId": "5h", "shared": true}, "window": {"id": "5h", "resetsAt": now + 90.0 * 60_000.0}, "amount": {"usedFraction": 0.25}},
                {"id": "anthropic:7d:opus", "scope": {"provider": "anthropic", "windowId": "7d", "tier": "opus"}, "window": {"id": "7d"}, "amount": {"usedFraction": 0.9}},
                {"id": "anthropic:7d", "scope": {"provider": "anthropic", "windowId": "7d"}, "window": {"id": "7d", "resetsAt": now + 30.0 * 3_600_000.0}, "amount": {"usedFraction": 0.5}}]}),
            json!({"provider": "anthropic", "limits": [{"id": "anthropic:5h", "scope": {"windowId": "5h"}, "amount": {"usedFraction": 0.99}}]}),
            json!({"provider": "zai", "limits": [{"id": "zai:5h", "scope": {"windowId": "5h"}, "amount": {"usedFraction": 0.1}}]}),
        ];
        let w = normalize(&reports, "anthropic", None, now).unwrap();
        // 같은 창은 처음 것만, 계열(tier) 창은 뺀다.
        assert_eq!(w.iter().map(|w| (w.label.as_str(), w.percent, w.reset_value, w.reset_unit)).collect::<Vec<_>>(), vec![("5h", 25.0, Some(90.0), Some('m')), ("7d", 50.0, Some(30.0), Some('h'))]);
        assert!(normalize(&reports, "openai", None, now).is_none());
    }

    #[test]
    fn codex는_세션_계정이_하나로_맞을_때만() {
        let r = |acc: &str| json!({"provider": "openai-codex", "metadata": {"accountId": acc}, "limits": [{"id": "openai-codex:primary", "scope": {"windowId": "5h"}, "amount": {"usedFraction": 0.1}}]});
        assert!(normalize(&[r("a")], "openai-codex", None, 0.0).is_none());
        assert_eq!(normalize(&[r("a"), r("b")], "openai-codex", Some("a"), 0.0).unwrap()[0].label, "5h");
        assert!(normalize(&[r("a"), r("a")], "openai-codex", Some("a"), 0.0).is_none());
    }
}
