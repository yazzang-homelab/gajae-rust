//! 경로 해석: `~`·`file://`·`@` 접두 확장, cwd 기준 해석, `path:selector` 분리, glob 패턴 분해.

use std::path::{Path, PathBuf};

/// 1 기반 포함 줄 범위. `end == None`이면 열린 범위(`:50`, `:50-`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub end: Option<usize>,
}

/// 사용자 경로 확장. 원본 `expandPath`의 지원 범위: `@` 접두(뒤가 `/`·`~`일 때만),
/// `file://`, `~`·`~/`.
pub fn expand_path(p: &str) -> String {
    let mut s = p;
    if let Some(rest) = s.strip_prefix('@')
        && (rest.starts_with('/') || rest.starts_with('~'))
    {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("file://") {
        s = rest;
    }
    if s == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return home.to_string_lossy().into_owned();
        }
    } else if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        let mut out = home.to_string_lossy().into_owned();
        if !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(rest);
        return out;
    }
    s.to_string()
}

/// cwd 기준으로 경로를 해석한다(정규화·심볼릭 링크 해석은 하지 않는다).
pub fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    let expanded = expand_path(p);
    let pb = PathBuf::from(&expanded);
    if pb.is_absolute() { pb } else { cwd.join(pb) }
}

/// 출력용 경로: cwd 안이면 상대 경로, 밖이면 절대 경로.
pub fn display_path(cwd: &Path, p: &Path) -> String {
    match p.strip_prefix(cwd) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => p.to_string_lossy().into_owned(),
    }
}

/// 원본 `path.resolve`처럼 `.`·`..`·겹친 `/`를 글자만으로 정리한다(파일 시스템을 보지 않는다).
pub fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in p.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // 뿌리 위로는 올라가지 않는다.
                if out.parent().is_some() {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 원본 `formatPathRelativeToCwd`(`tools/path-utils.ts:317`): cwd 안이면 상대 경로(`cwd` 자신은 `.`), 밖이면 절대 경로.
/// `trailing_slash`면 `.`이 아닌 경로 끝에 `/`를 붙인다.
///
/// 원본과 다른 점: 내부 주소(`agent://` 등)를 그대로 돌려주는 가지는 없다(내부 주소 읽기 미구현).
pub fn format_path_relative_to_cwd(cwd: &Path, file_path: &str, trailing_slash: bool) -> String {
    let resolved_cwd = lexical_normalize(cwd);
    let resolved = lexical_normalize(&resolve_path(cwd, file_path));
    let mut display = match resolved.strip_prefix(&resolved_cwd) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => resolved.to_string_lossy().into_owned(),
    };
    if trailing_slash && display != "." && !display.ends_with('/') {
        display.push('/');
    }
    display
}

/// 원본 `toScopeDisplay`: 여러 경로를 cwd 기준 표시 경로로 바꿔 `, `로 잇는다.
pub fn scope_display(cwd: &Path, items: &[String]) -> String {
    items.iter().map(|item| format_path_relative_to_cwd(cwd, item, item.ends_with('/') || item.ends_with('\\'))).collect::<Vec<_>>().join(", ")
}

/// 줄 범위 토큰(`50`, `50-`, `50-200`, `50+150`, 앞의 `L` 허용) 해석.
/// 토큰 모양이 아니면 `None`, 모양은 맞지만 값이 잘못되면 `Some(Err(원문 오류 메시지))`.
pub fn parse_range_token(tok: &str) -> Option<Result<LineRange, String>> {
    let t = tok.strip_prefix(['L', 'l']).unwrap_or(tok);
    let digits_end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    if digits_end == 0 {
        return None;
    }
    let start: usize = t.get(..digits_end)?.parse().ok()?;
    let rest = t.get(digits_end..)?;
    let open = |start: usize| -> Option<Result<LineRange, String>> {
        if start == 0 {
            Some(Err("Line selector 0 is invalid; lines are 1-indexed. Use :1.".to_string()))
        } else {
            Some(Ok(LineRange { start, end: None }))
        }
    };
    if rest.is_empty() {
        return open(start);
    }
    let op = rest.chars().next()?;
    if op != '-' && op != '+' {
        return None;
    }
    let tail = rest.get(1..)?;
    let tail = tail.strip_prefix(['L', 'l']).unwrap_or(tail);
    if tail.is_empty() {
        // 원본 `parseLineRangeChunk`: `50-`는 열린 범위지만 `50+`는 개수가 없으므로 오류다.
        if op == '+' && start > 0 {
            return Some(Err(format!("Invalid range {start}+0: count must be >= 1.")));
        }
        return open(start);
    }
    if !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = tail.parse().ok()?;
    if start == 0 {
        return Some(Err("Line selector 0 is invalid; lines are 1-indexed. Use :1.".to_string()));
    }
    if op == '+' {
        if n == 0 {
            return Some(Err(format!("Invalid range {start}+{n}: count must be >= 1.")));
        }
        Some(Ok(LineRange { start, end: Some(start.saturating_add(n - 1)) }))
    } else {
        if n < start {
            return Some(Err(format!("Invalid range {start}-{n}: end must be >= start.")));
        }
        Some(Ok(LineRange { start, end: Some(n) }))
    }
}

fn is_selector_segment(seg: &str) -> bool {
    if seg.eq_ignore_ascii_case("raw") || seg.eq_ignore_ascii_case("conflicts") {
        return true;
    }
    !seg.is_empty() && seg.split(',').all(|tok| parse_range_token(tok).is_some())
}

/// `path:50-100:raw` 같은 입력을 `(경로, 선택자 문자열)`로 나눈다. 선택자 세그먼트는 최대 2개
/// (`범위`+`raw` 합성). 선택자가 없으면 두 번째 값은 빈 문자열이다.
pub fn split_path_and_sel(raw: &str) -> (&str, &str) {
    let mut path_end = raw.len();
    let mut taken = 0;
    while taken < 2 {
        let Some(head) = raw.get(..path_end) else { break };
        let Some(colon) = head.rfind(':') else { break };
        let seg = head.get(colon + 1..).unwrap_or("");
        if colon == 0 || !is_selector_segment(seg) {
            break;
        }
        path_end = colon;
        taken += 1;
    }
    (raw.get(..path_end).unwrap_or(raw), raw.get(path_end + 1..).unwrap_or(""))
}

/// glob 메타문자(`*?[{`) 포함 여부.
pub fn has_glob_chars(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}
/// 원본 `normalizeLocalScheme`: `local:/x`를 `local://x`로 바꾼다(`local://`는 그대로).
fn normalize_local_scheme(path: &str) -> String {
    if path.starts_with("local:/") && !path.starts_with("local://") {
        format!("local://{}", &path["local:/".len()..])
    } else {
        path.to_string()
    }
}

/// 원본 `normalizeAtPrefix`: 선행 `@`는 알려진 축약(절대·`~`·내부 URL)에서만 뗀다.
fn normalize_at_prefix(path: &str) -> String {
    let Some(rest) = path.strip_prefix('@') else { return path.to_string() };
    let win32_absolute = {
        let b = rest.as_bytes();
        (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || rest.starts_with("\\\\")
    };
    if rest.starts_with('/')
        || rest == "~"
        || rest.starts_with("~/")
        || win32_absolute
        || rest.starts_with("agent://")
        || rest.starts_with("artifact://")
        || rest.starts_with("rule://")
        || rest.starts_with("local:")
    {
        return rest.to_string();
    }
    path.to_string()
}

/// 원본 `stripFileUrl`: `file://` URL을 지역 경로로 되돌린다(못 바꾸면 그대로).
fn strip_file_url(path: &str) -> String {
    if !path.to_lowercase().starts_with("file://") {
        return path.to_string();
    }
    url::Url::parse(path).ok().and_then(|u| u.to_file_path().ok()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
}

/// 원본 `expandTilde`.
fn expand_tilde(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if path == "~" {
        return home;
    }
    if path.starts_with("~/") || path.starts_with("~\\") {
        return format!("{home}{}", &path[1..]);
    }
    if let Some(rest) = path.strip_prefix('~') {
        return Path::new(&home).join(rest).to_string_lossy().into_owned();
    }
    path.to_string()
}

/// 원본 `resolveToCwd`: 로컬 스킴을 바로잡고 `@`·특수 공백·`file://`·`~`를 풀어 상대를 cwd에 붙인다.
/// 원본의 `assertNotInternalUrl`은 던지는데, 파일 언급에는 지역 경로만 오므로 여기서는 해석한 채로 둔다.
pub fn resolve_to_cwd(file_path: &str, cwd: &Path) -> String {
    let mut expanded = normalize_at_prefix(file_path);
    expanded = expanded
        .chars()
        .map(|c| if matches!(c, '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}') { ' ' } else { c })
        .collect();
    let expanded = strip_file_url(&expanded);
    let expanded = expand_tilde(&expanded);
    let expanded = normalize_local_scheme(&expanded);
    if !expanded.is_empty() && expanded.bytes().all(|b| b == b'/') {
        return cwd.to_string_lossy().into_owned();
    }
    if Path::new(&expanded).is_absolute() {
        expanded
    } else {
        cwd.join(&expanded).to_string_lossy().into_owned()
    }
}

/// 원본 `resolveReadPath`의 존재 확인 부분: `resolveToCwd` 뒤 디스크에서 확인되는 변형까지 견준다.
pub fn resolve_read_path(file_path: &str, cwd: &Path) -> String {
    let check = |candidate: &str| -> Option<String> {
        let resolved = resolve_to_cwd(candidate, cwd);
        Path::new(&resolved).exists().then_some(resolved)
    };
    let resolved = resolve_to_cwd(file_path, cwd);
    if file_path != resolved && Path::new(&resolved).exists() {
        return resolved;
    }
    // 셸 이스케이프(`\ `).
    if file_path.contains("\\ ")
        && let Some(r) = check(&file_path.replace("\\ ", " "))
    {
        return r;
    }
    // macOS 스크린샷 경로의 AM/PM 앞 좁은 줄 바꿈 없는 공백(U+202F).
    let am_pm = regex::Regex::new(r"([0-9]) (AM|PM)\.").unwrap();
    if let Some(m) = am_pm.find(file_path) {
        let variant = format!("{}\u{202F}{}", &file_path[..m.start() + 1], &file_path[m.start() + 2..]);
        if let Some(r) = check(&variant) {
            return r;
        }
    }
    // NFD 유니코드 분해.
    use unicode_normalization::UnicodeNormalization as _;
    let nfd: String = file_path.nfd().collect();
    if let Some(r) = check(&nfd) {
        return r;
    }
    // 곱슬 따옴표.
    let curly = file_path.replace('\'', "\u{2019}");
    if let Some(r) = check(&curly) {
        return r;
    }
    // NFD + 곱슬 따옴표.
    let nfd_curly = nfd.replace('\'', "\u{2019}");
    if let Some(r) = check(&nfd_curly) {
        return r;
    }
    resolved
}

/// 중괄호 밖에 `,`가 있는지(배열 원소를 쉼표로 이어 붙인 실수 감지).
pub fn has_top_level_comma(s: &str) -> bool {
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth <= 0 => return true,
            _ => {}
        }
    }
    false
}

/// 패턴 정리: 양끝 공백·따옴표 제거, `\` → `/`.
pub fn clean_pattern(p: &str) -> String {
    let t = p.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
        .unwrap_or(t);
    t.replace('\\', "/")
}

/// 원본 `parseFindPattern`: glob 문자가 처음 나오는 세그먼트 기준으로 `(기준 경로, glob)`로 분리.
/// glob이 없으면 `glob`은 `None`.
pub fn parse_find_pattern(pattern: &str) -> (String, Option<String>) {
    if !has_glob_chars(pattern) {
        return (pattern.to_string(), None);
    }
    let segs: Vec<&str> = pattern.split('/').collect();
    let idx = segs.iter().position(|s| has_glob_chars(s)).unwrap_or(0);
    if idx == 0 {
        let glob = if pattern.starts_with("**/") { pattern.to_string() } else { format!("**/{pattern}") };
        return (".".to_string(), Some(glob));
    }
    let base = segs.get(..idx).map(|s| s.join("/")).unwrap_or_default();
    let base = if base.is_empty() { "/".to_string() } else { base };
    let glob = segs.get(idx..).map(|s| s.join("/")).unwrap_or_default();
    (base, Some(glob))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_split() {
        assert_eq!(split_path_and_sel("src/foo.ts"), ("src/foo.ts", ""));
        assert_eq!(split_path_and_sel("src/foo.ts:50-100"), ("src/foo.ts", "50-100"));
        assert_eq!(split_path_and_sel("src/foo.ts:raw"), ("src/foo.ts", "raw"));
        assert_eq!(split_path_and_sel("a.ts:2-4:raw"), ("a.ts", "2-4:raw"));
        assert_eq!(split_path_and_sel("a.ts:raw:2-4"), ("a.ts", "raw:2-4"));
        assert_eq!(split_path_and_sel("a.ts:5-16,960-973"), ("a.ts", "5-16,960-973"));
        assert_eq!(split_path_and_sel("a:b"), ("a:b", ""));
    }

    #[test]
    fn range_tokens() {
        assert_eq!(parse_range_token("50"), Some(Ok(LineRange { start: 50, end: None })));
        assert_eq!(parse_range_token("50-"), Some(Ok(LineRange { start: 50, end: None })));
        assert_eq!(parse_range_token("50-200"), Some(Ok(LineRange { start: 50, end: Some(200) })));
        assert_eq!(parse_range_token("L50+150"), Some(Ok(LineRange { start: 50, end: Some(199) })));
        assert_eq!(parse_range_token("20+1"), Some(Ok(LineRange { start: 20, end: Some(20) })));
        assert!(parse_range_token("abc").is_none());
        assert_eq!(
            parse_range_token("0"),
            Some(Err("Line selector 0 is invalid; lines are 1-indexed. Use :1.".to_string()))
        );
        assert_eq!(parse_range_token("9-3"), Some(Err("Invalid range 9-3: end must be >= start.".to_string())));
        assert_eq!(parse_range_token("9+0"), Some(Err("Invalid range 9+0: count must be >= 1.".to_string())));
    }

    #[test]
    fn find_pattern_split() {
        assert_eq!(parse_find_pattern("src"), ("src".to_string(), None));
        assert_eq!(parse_find_pattern("*.rs"), (".".to_string(), Some("**/*.rs".to_string())));
        assert_eq!(parse_find_pattern("**/*.rs"), (".".to_string(), Some("**/*.rs".to_string())));
        assert_eq!(parse_find_pattern("src/a/*.rs"), ("src/a".to_string(), Some("*.rs".to_string())));
        assert_eq!(parse_find_pattern("/abs/x/*.rs"), ("/abs/x".to_string(), Some("*.rs".to_string())));
    }

    #[test]
    fn scope_paths_are_relative_to_cwd() {
        let cwd = Path::new("/w/proj");
        assert_eq!(format_path_relative_to_cwd(cwd, ".", false), ".");
        assert_eq!(format_path_relative_to_cwd(cwd, "many", false), "many");
        assert_eq!(format_path_relative_to_cwd(cwd, "./a/../b/", false), "b");
        assert_eq!(format_path_relative_to_cwd(cwd, "b/", true), "b/");
        assert_eq!(format_path_relative_to_cwd(cwd, "/w/proj", true), ".");
        assert_eq!(format_path_relative_to_cwd(cwd, "../other/x", false), "/w/other/x");
        assert_eq!(format_path_relative_to_cwd(cwd, "/w/project2", false), "/w/project2", "이름이 앞부분만 같은 형제 폴더는 밖이다");
        assert_eq!(scope_display(cwd, &["src/*.ts".to_string(), "docs/".to_string()]), "src/*.ts, docs/");
    }

    #[test]
    fn comma_detection_ignores_braces() {
        assert!(has_top_level_comma("a,b"));
        assert!(!has_top_level_comma("*.{rs,toml}"));
    }

    #[test]
    fn tilde_and_file_scheme() {
        assert_eq!(expand_path("file:///tmp/x"), "/tmp/x");
        assert_eq!(expand_path("@/tmp/x"), "/tmp/x");
        assert_eq!(expand_path("@foo"), "@foo");
        assert_eq!(resolve_path(Path::new("/w"), "a/b"), PathBuf::from("/w/a/b"));
        assert_eq!(resolve_path(Path::new("/w"), "/a"), PathBuf::from("/a"));
    }
}
