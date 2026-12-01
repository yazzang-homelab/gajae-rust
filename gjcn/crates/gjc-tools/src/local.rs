//! `local://` 주소 풀이와 계획 모드 쓰기 가드. 원본 `internal-urls/local-protocol.ts`·`tools/plan-mode-guard.ts`·
//! `tools/path-utils.ts`의 `normalizeLocalScheme`.
//!
//! 원본과 다른 점: 루트는 늘 관리되는 세션 폴더(`<임시 폴더>/gjc-local/<세션 id>`)다. 명시한 세션 폴더(artifacts 아래)와
//! 루트의 심볼릭 링크·권한 검사, 이관 표지는 두지 않았다.

use crate::path::{lexical_normalize, resolve_path};
use gjc_core::{SessionScope, ToolError};
use std::path::{Path, PathBuf};

/// 원본 `normalizeLocalScheme`: `local:/x`를 `local://x`로 맞춘다.
pub fn normalize_local_scheme(p: &str) -> String {
    match p.strip_prefix("local:/") {
        Some(rest) if !rest.starts_with('/') => format!("local://{rest}"),
        _ => p.to_string(),
    }
}

pub fn is_local(p: &str) -> bool {
    normalize_local_scheme(p).starts_with("local:")
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 원본 `extractRelativePath` + `validateRelativePath`: 주소에서 루트 기준 상대 경로를 뽑는다(루트 자체는 빈 글).
pub fn local_relative(url: &str) -> Result<String, String> {
    let url = normalize_local_scheme(url);
    let rest = url.strip_prefix("local://").or_else(|| url.strip_prefix("local:")).unwrap_or(&url);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, pathname) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // 원본: 권한부(첫 조각)를 풀어 본 값이 원 글과 다르면(`%20` 등) 인코딩 오류다. 경로부만 풀린다.
    let bad = || format!("Invalid URL encoding in local:// path: {url}");
    if !host.is_empty() && percent_decode(host).is_none_or(|d| d != host) {
        return Err(bad());
    }
    let decoded = percent_decode(&pathname.replace('\\', "/")).ok_or_else(bad)?;
    let has_path = !decoded.is_empty() && decoded != "/";
    let combined = match (host.is_empty(), has_path) {
        (false, true) => format!("{host}{decoded}"),
        (false, false) => host.to_string(),
        (true, true) => decoded.get(1..).unwrap_or("").to_string(),
        (true, false) => String::new(),
    };
    if combined.is_empty() {
        return Ok(combined);
    }
    if combined.starts_with('/') {
        return Err("Absolute paths are not allowed in local:// URLs".into());
    }
    // `path.normalize` 뒤 `..`로 시작하거나 `/..`을 품으면 거부: 뿌리 위로 올라가는 `..`이 한 번이라도 있으면 거부한다.
    let (_, climbs) = combined.split('/').fold((0i64, false), |(depth, bad), part| match part {
        ".." => (depth - 1, bad || depth <= 0),
        "" | "." => (depth, bad),
        _ => (depth + 1, bad),
    });
    if climbs {
        return Err("Path traversal (..) is not allowed in local:// URLs".into());
    }
    Ok(lexical_normalize(Path::new(&combined)).to_string_lossy().into_owned())
}

/// 원본 `resolveLocalUrlToPath`.
pub fn resolve_local(scope: Option<&SessionScope>, url: &str) -> Result<PathBuf, ToolError> {
    let Some(scope) = scope else { return Err(ToolError::new("No session - local:// unavailable")) };
    let relative = local_relative(url).map_err(ToolError::new)?;
    let root = scope.local_root();
    if relative.is_empty() { Ok(root) } else { Ok(root.join(relative)) }
}

/// 원본 `resolveRawPath`.
fn resolve_raw(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    let normalized = normalize_local_scheme(p);
    if normalized.starts_with("local:") { resolve_local(scope, &normalized) } else { Ok(resolve_path(cwd, &normalized)) }
}

/// 원본 `resolvePlanPath`: 쓰기·고치기 대상의 절대 경로. 계획 모드에서는 계획 파일과 이름이 같은 대상(`PLAN.md`·`./PLAN.md`)을
/// 계획 파일로 돌린다.
pub fn resolve_plan_path(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    let resolved = resolve_raw(cwd, scope, p)?;
    let Some(plan) = scope.and_then(SessionScope::plan_file) else { return Ok(resolved) };
    let plan_resolved = resolve_raw(cwd, scope, &plan)?;
    if resolved == plan_resolved || resolved.file_name() != plan_resolved.file_name() {
        return Ok(resolved);
    }
    Ok(plan_resolved)
}

/// 원본 `enforcePlanModeWrite`(작성·수정): 계획 모드에서는 계획 파일 밖을 못 쓴다.
pub fn enforce_plan_write(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<(), ToolError> {
    let Some(plan) = scope.and_then(SessionScope::plan_file) else { return Ok(()) };
    let target = resolve_plan_path(cwd, scope, p)?;
    let plan_path = resolve_plan_path(cwd, scope, &plan)?;
    if target != plan_path {
        return Err(ToolError::new(format!("Plan mode: only the plan file may be modified ({plan}).")));
    }
    Ok(())
}

/// 원본 `enforcePlanModeWrite`(`move`·`op` 옵션 포함): 계획 모드에서는 이름 바꾸기와 삭제도 막는다. 검사 차례는 이름 바꾸기 → 삭제 → 대상이다.
pub fn enforce_plan_write_op(cwd: &Path, scope: Option<&SessionScope>, p: &str, op: &str, moved: bool) -> Result<(), ToolError> {
    if scope.and_then(SessionScope::plan_file).is_none() {
        return Ok(());
    }
    if moved {
        return Err(ToolError::new("Plan mode: renaming files is not allowed."));
    }
    if op == "delete" {
        return Err(ToolError::new("Plan mode: deleting files is not allowed."));
    }
    enforce_plan_write(cwd, scope, p)
}

/// 쓰기·고치기 도구가 쓰는 대상 풀이: 가드, 그다음 `local://`·계획 파일 돌리기를 거친 절대 경로.
pub fn target_for_write(cwd: &Path, scope: Option<&SessionScope>, p: &str) -> Result<PathBuf, ToolError> {
    enforce_plan_write(cwd, scope, p)?;
    resolve_plan_path(cwd, scope, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(id: &str) -> SessionScope {
        SessionScope::new(id)
    }

    #[test]
    fn local_스킴을_맞추고_상대_경로를_뽑는다() {
        assert_eq!(normalize_local_scheme("local:/PLAN.md"), "local://PLAN.md");
        assert_eq!(normalize_local_scheme("local://PLAN.md"), "local://PLAN.md");
        assert_eq!(local_relative("local://PLAN.md").unwrap(), "PLAN.md");
        assert_eq!(local_relative("local://sub/x.md").unwrap(), "sub/x.md");
        assert_eq!(local_relative("local:///a/b").unwrap(), "a/b");
        assert_eq!(local_relative("local://").unwrap(), "");
        assert_eq!(local_relative("local://d/a%20b.md").unwrap(), "d/a b.md", "경로부의 퍼센트 인코딩은 풀린다");
    }

    #[test]
    fn local_경로의_상위_이동과_깨진_인코딩은_거부한다() {
        assert_eq!(local_relative("local://../x.md").unwrap_err(), "Path traversal (..) is not allowed in local:// URLs");
        assert_eq!(local_relative("local://a/../../x").unwrap_err(), "Path traversal (..) is not allowed in local:// URLs");
        assert_eq!(local_relative("local://a/../b").unwrap(), "b");
        assert!(local_relative("local://a%20b").unwrap_err().starts_with("Invalid URL encoding"), "권한부는 풀어 본 값이 달라도 오류다");
        assert!(local_relative("local://d/a%zz").unwrap_err().starts_with("Invalid URL encoding in local:// path:"));
    }

    #[test]
    fn local_풀이는_세션_루트_밑이다_세션이_없으면_거부한다() {
        let s = scope("sid-1");
        let p = resolve_local(Some(&s), "local://PLAN.md").unwrap();
        assert!(p.ends_with("gjc-local/sid-1/PLAN.md"), "{p:?}");
        assert_eq!(resolve_local(None, "local://x").unwrap_err().0, "No session - local:// unavailable");
    }

    #[test]
    fn 계획_모드는_계획_파일_밖_쓰기를_거부하고_이름이_같으면_계획_파일로_돌린다() {
        let s = scope("sid-2");
        let cwd = Path::new("/work");
        // 계획 모드가 아니면 아무 데나 쓸 수 있다.
        assert_eq!(target_for_write(cwd, Some(&s), "other.txt").unwrap(), PathBuf::from("/work/other.txt"));
        s.set_plan_file(Some("local://PLAN.md".into()));
        let plan = resolve_local(Some(&s), "local://PLAN.md").unwrap();
        assert_eq!(target_for_write(cwd, Some(&s), "local://PLAN.md").unwrap(), plan);
        assert_eq!(target_for_write(cwd, Some(&s), "PLAN.md").unwrap(), plan);
        assert_eq!(target_for_write(cwd, Some(&s), "./PLAN.md").unwrap(), plan);
        let msg = "Plan mode: only the plan file may be modified (local://PLAN.md).";
        for denied in ["other.txt", "local://sub/x.md", "/tmp/gjc-local/other-sid/PLAN2.md"] {
            assert_eq!(target_for_write(cwd, Some(&s), denied).unwrap_err().0, msg, "{denied}");
        }
    }
}
