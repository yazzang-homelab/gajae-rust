//! 현재 가지의 PR 조회와 캐시(원본 `status-line/gh.ts`).
//! `gh` 실행은 호출자가 주는 함수(`RunGh`)로 갈음한다. 원본의 진행 중 조회 합치기(`prLookupsInFlight`)는
//! 동기 호출에는 겹칠 일이 없어 두지 않았다.

use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;
use url::Url;

use super::git_utils::CachedPr;

const STATUS_LINE_GH_TIMEOUT_MS: u64 = 5_000;
const STATUS_LINE_PR_CACHE_TTL_MS: f64 = 60_000.0;

/// `gh` 실행 결과(원본 `GhResult`).
#[derive(Clone, Debug)]
pub struct GhResult {
    pub exit_code: i64,
    pub stdout: String,
    pub timed_out: bool,
}

fn control_chars() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[\x00-\x1f\x{7f}-\x{9f}]").unwrap())
}

fn canonical_pr_url(value: &Value, number: u64) -> Option<String> {
    let s = value.as_str()?;
    if control_chars().is_match(s) {
        return None;
    }
    let url = Url::parse(s).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    if url.host_str().is_none_or(str::is_empty) || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some_and(|q| !q.is_empty()) || url.fragment().is_some_and(|f| !f.is_empty()) {
        return None;
    }
    let suffix = format!("/pull/{number}");
    let path = url.path();
    if !path.ends_with(&suffix) {
        return None;
    }
    let end = path.len() - suffix.len();
    let repository = if end >= 1 { &path[1..end] } else { "" };
    let parts: Vec<&str> = repository.split('/').collect();
    if parts.len() != 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(url.as_str().to_string())
}

/// 원본 `lookupCurrentPr`.
pub fn lookup_current_pr(run_gh: &dyn Fn(&[&str], u64) -> GhResult) -> Option<CachedPr> {
    let result = run_gh(&["pr", "view", "--json", "number,url"], STATUS_LINE_GH_TIMEOUT_MS);
    if result.exit_code != 0 || result.timed_out {
        return None;
    }
    let pr: Value = serde_json::from_str(&result.stdout).ok()?;
    let n = pr.get("number")?.as_f64()?;
    if n.fract() != 0.0 || n <= 0.0 || n > 9_007_199_254_740_991.0 {
        return None;
    }
    let number = n as u64;
    let url = canonical_pr_url(pr.get("url")?, number)?;
    Some(CachedPr { number, url })
}

struct PrCacheEntry {
    value: Option<CachedPr>,
    expires_at: f64,
}

/// 가지별 PR 조회 결과 캐시(60초).
#[derive(Default)]
pub struct PrCache {
    entries: HashMap<String, PrCacheEntry>,
}

impl PrCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 원본 `lookupCurrentPrCached`.
    pub fn lookup(&mut self, cache_key: &str, run_gh: &dyn Fn(&[&str], u64) -> GhResult, now: f64) -> Option<CachedPr> {
        if let Some(c) = self.entries.get(cache_key)
            && c.expires_at > now
        {
            return c.value.clone();
        }
        let value = lookup_current_pr(run_gh);
        // 메모리 상한: 삽입 때마다 만료된 항목을 모두 버린다(조회 중 시계가 움직였을 수 있어 다시 읽는 대신 같은 `now`를 쓴다).
        self.entries.retain(|_, e| e.expires_at > now);
        self.entries.insert(cache_key.to_string(), PrCacheEntry { value: value.clone(), expires_at: now + STATUS_LINE_PR_CACHE_TTL_MS });
        value
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
