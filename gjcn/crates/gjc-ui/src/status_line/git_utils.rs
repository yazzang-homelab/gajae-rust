//! 깃 원격·가지 해석 도우미(원본 `status-line/git-utils.ts`).

use regex::Regex;
use std::sync::OnceLock;

/// GitHub 원격 URL에서 `owner/repo`를 뽑는다(HTTPS·scp식 SSH·git://).
pub fn parse_github_repo(remote_url: &str) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let re = R.get_or_init(|| Regex::new(r"github\.com[:/]([^/]+/[^/]+)").unwrap());
    let m = re.captures(remote_url)?;
    let repo = &m[1];
    Some(repo.strip_suffix(".git").unwrap_or(repo).to_string())
}

/// `origin/main` 같은 원격 HEAD 참조에서 첫 `/` 뒤를 돌려준다(없으면 전체).
pub fn parse_default_branch(r: &str) -> String {
    match r.find('/') {
        Some(i) => r[i + 1..].to_string(),
        None => r.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrCacheContext {
    pub branch: String,
    pub repo_id: Option<String>,
}

pub fn create_pr_cache_context(branch: &str, repo_id: Option<&str>) -> PrCacheContext {
    PrCacheContext { branch: branch.to_string(), repo_id: repo_id.map(str::to_string) }
}

pub fn is_same_pr_cache_context(a: Option<&PrCacheContext>, b: Option<&PrCacheContext>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedPr {
    pub number: u64,
    pub url: String,
}

/// 원본 `canReuseCachedPr`. `cached_pr`는 "캐시 항목 있음"(`Some`)과 그 값(`None` = PR 없음으로 캐시됨)을 구분한다.
pub fn can_reuse_cached_pr(cached_pr: Option<&Option<CachedPr>>, cached_context: Option<&PrCacheContext>, current_context: Option<&PrCacheContext>) -> bool {
    cached_pr.is_some() && current_context.is_some() && is_same_pr_cache_context(cached_context, current_context)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentBranchState {
    pub branch: Option<String>,
    pub repo_id: Option<String>,
}

/// 깃 HEAD 상태(원본 `GitHeadState`에서 이 함수가 읽는 필드).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitHeadState {
    Ref { branch_name: Option<String>, r#ref: String, head_path: String },
    Detached { head_path: String },
}

/// 원본 `resolveCurrentBranch`. `resolve_head`가 `Err`이면 원본의 `Error` 던짐을 잡은 것과 같이 가지 없음으로 돌린다.
pub fn resolve_current_branch<E>(cwd: &str, resolve_head: impl Fn(&str) -> Result<Option<GitHeadState>, E>) -> CurrentBranchState {
    match resolve_head(cwd) {
        Ok(Some(GitHeadState::Ref { branch_name, r#ref, head_path })) => CurrentBranchState { branch: Some(branch_name.unwrap_or(r#ref)), repo_id: Some(head_path) },
        Ok(Some(GitHeadState::Detached { head_path })) => CurrentBranchState { branch: Some("detached".into()), repo_id: Some(head_path) },
        Ok(None) | Err(_) => CurrentBranchState { branch: None, repo_id: None },
    }
}
