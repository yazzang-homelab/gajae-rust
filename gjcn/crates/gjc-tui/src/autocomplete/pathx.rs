//! Node `path`(posix)의 자동완성에 쓰이는 부분(`join`·`resolve`·`dirname`·`basename`·`relative`·`parse().root`).
//! 문자열만 다루며 파일 시스템을 읽지 않는다. 윈도 경로는 `is_absolute_path_like`의 판정에만 쓴다.

/// `path.isAbsolute(v) || path.win32.isAbsolute(v)`.
pub fn is_absolute_path_like(v: &str) -> bool {
    if v.starts_with('/') || v.starts_with('\\') {
        return true;
    }
    let b = v.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

/// `path.normalize`(posix).
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut joined = out.join("/");
    if joined.is_empty() {
        if abs {
            return "/".into();
        }
        return if trailing { "./".into() } else { ".".into() };
    }
    if trailing {
        joined.push('/');
    }
    if abs { format!("/{joined}") } else { joined }
}

/// `path.join`.
pub fn join(parts: &[&str]) -> String {
    let joined: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    if joined.is_empty() {
        return ".".into();
    }
    normalize(&joined.join("/"))
}

/// `path.resolve(p)`: 상대 경로는 현재 작업 디렉터리 기준, 끝 `/`는 없앤다.
pub fn resolve(p: &str) -> String {
    let full = if p.starts_with('/') {
        p.to_string()
    } else {
        let cwd = std::env::current_dir().map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        format!("{cwd}/{p}")
    };
    let n = normalize(&full);
    if n.len() > 1 { n.trim_end_matches('/').to_string() } else { n }
}

/// `path.dirname`.
pub fn dirname(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".into();
    }
    match trimmed.rfind('/') {
        None => ".".into(),
        Some(0) => "/".into(),
        Some(i) => {
            let d = trimmed[..i].trim_end_matches('/');
            if d.is_empty() { if abs { "/".into() } else { ".".into() } } else { d.to_string() }
        }
    }
}

/// `path.basename`.
pub fn basename(p: &str) -> String {
    let trimmed = p.trim_end_matches('/');
    match trimmed.rfind('/') {
        None => trimmed.to_string(),
        Some(i) => trimmed[i + 1..].to_string(),
    }
}

/// `path.relative(from, to)`(둘 다 resolve한 뒤).
pub fn relative(from: &str, to: &str) -> String {
    let f = resolve(from);
    let t = resolve(to);
    if f == t {
        return String::new();
    }
    let fs: Vec<&str> = f.split('/').filter(|s| !s.is_empty()).collect();
    let ts: Vec<&str> = t.split('/').filter(|s| !s.is_empty()).collect();
    let common = fs.iter().zip(&ts).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; fs.len() - common];
    parts.extend(&ts[common..]);
    parts.join("/")
}

/// 절대 경로를 (뿌리, 뿌리 아래 요소들)로 나눈다(`path.parse().root` + `relative(root, abs).split(sep)`).
pub fn components_below_root(abs: &str) -> Vec<String> {
    abs.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_path_동작() {
        assert_eq!(join(&["/a/b", "c/"]), "/a/b/c/");
        assert_eq!(join(&["/a/b", ""]), "/a/b");
        assert_eq!(join(&["/a/b", "../x"]), "/a/x");
        assert_eq!(join(&["/a", "./"]), "/a/");
        assert_eq!(dirname("src/foo"), "src");
        assert_eq!(dirname("foo"), ".");
        assert_eq!(dirname("/foo"), "/");
        assert_eq!(dirname("/a/b/"), "/a");
        assert_eq!(basename("a/b/c.txt"), "c.txt");
        assert_eq!(basename("a/b/"), "b");
        assert_eq!(relative("/a/b", "/a/b/c/d"), "c/d");
        assert_eq!(relative("/a/b", "/a/x"), "../x");
        assert_eq!(relative("/a", "/a"), "");
        assert!(is_absolute_path_like("C:\\x") && is_absolute_path_like("/x") && !is_absolute_path_like("x/y"));
    }
}
