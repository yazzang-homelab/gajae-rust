//! 작업 폴더 옮기기(`/cd`): 고를 폴더 목록, 친 경로 풀기, 입력 중 경로 제안, 고른 폴더 기억하기.
//!
//! 여기서 옮기는 것은 세션이 아니라 이 add-on이 보는 폴더다: 세션 호스트의 endpoint 파일(`<cwd>/.gjc/state/sdk/`),
//! 지난 세션 목록, `/new`·`/resume`으로 gjc를 띄우는 자리가 그 폴더로 바뀐다. 떠난 폴더의 세션은 그대로 돈다.
//! 도는 세션 자체를 다른 폴더로 옮기는 원본의 `/move`(`session.cwd.move`)와는 다른 일이다
//! (그쪽은 세션 파일을 옮기고 도구가 도는 폴더를 바꾸지만 endpoint 파일은 띄운 폴더에 남는다: `appclone/bench/host-move-original.txt`).
//!
//! 고를 폴더는 세션 저장소에서 찾는다([`gjc_session::session::folders`]). 메뉴와 버튼에는 경로 대신 경로의 지문([`key`])을 싣는다.
//! 버튼 값은 64바이트를 넘을 수 없고(텔레그램) 경로는 그보다 길 수 있기 때문이다.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// 고를 수 있는 작업 폴더 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// 정규화된 경로.
    pub path: PathBuf,
    /// 그 폴더의 세션을 마지막으로 고친 시각(`MM-DD HH:MM`, 이 장비의 시간대).
    pub when: String,
    /// 메뉴와 버튼에 싣는 값([`key`]).
    pub key: String,
}

/// 경로의 지문: SHA-256의 앞 8바이트(16진수 16자).
pub fn key(path: &Path) -> String {
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// 이 사용자의 홈 폴더(`~` 풀기에 쓴다).
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// 세션이 있는 폴더를 최근에 쓴 것부터 `limit`개. 지금은 없는 폴더는 뺀다.
pub fn known(paths: &gjc_session::Paths, limit: usize) -> Vec<Folder> {
    let mut out: Vec<Folder> = Vec::new();
    for (cwd, modified) in gjc_session::session::folders(paths) {
        if out.len() >= limit {
            break;
        }
        let Ok(path) = std::fs::canonicalize(&cwd) else { continue };
        if !path.is_dir() || out.iter().any(|f| f.path == path) {
            continue;
        }
        let when = jiff::Timestamp::try_from(modified).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%m-%d %H:%M").to_string()).unwrap_or_default();
        out.push(Folder { key: key(&path), path, when });
    }
    out
}

/// `~`와 상대 경로를 푼 절대 경로(정규화하지 않는다). 상대 경로는 `current`에서 본다.
fn absolute(current: &Path, home: Option<&Path>, typed: &str) -> Option<PathBuf> {
    if typed == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = typed.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    let path = Path::new(typed);
    Some(if path.is_absolute() { path.to_path_buf() } else { current.join(path) })
}

/// 친 글을 옮길 폴더로 푼다. 없는 경로나 폴더가 아닌 것은 까닭을 돌려준다(카드에 그대로 싣는 글).
pub fn resolve(current: &Path, home: Option<&Path>, typed: &str) -> Result<PathBuf, String> {
    let typed = typed.trim();
    let shown = typed.replace('`', "'");
    let wanted = absolute(current, home, typed).ok_or("홈 폴더를 알 수 없어 `~`를 풀지 못했습니다. 절대 경로로 적으세요.")?;
    let path = std::fs::canonicalize(&wanted).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("`{shown}` 폴더가 없습니다."),
        _ => format!("`{shown}` 폴더를 열지 못했습니다: {e}"),
    })?;
    if path.is_dir() { Ok(path) } else { Err(format!("`{shown}`은 폴더가 아닙니다.")) }
}

/// 친 글이 경로를 적는 중인 것으로 보이는지(`/`, `~`, `.`로 시작).
pub fn path_like(typed: &str) -> bool {
    let typed = typed.trim_start();
    typed.starts_with('/') || typed.starts_with('~') || typed.starts_with('.')
}

/// 입력 중인 경로를 잇는 하위 폴더 `(보이는 글, 값)`. 값은 절대 경로다. 경로를 적는 중이 아니면 빈 목록.
/// 이름이 `.`로 시작하는 폴더는 `.`까지 쳤을 때만 보인다.
pub fn complete(current: &Path, home: Option<&Path>, typed: &str, limit: usize) -> Vec<(String, String)> {
    let typed = typed.trim_start();
    if !path_like(typed) {
        return Vec::new();
    }
    // 마지막 `/` 뒤가 아직 치는 중인 이름이다. `/`로 끝나면 그 폴더 안을 전부 보인다.
    let (parent, prefix) = match typed.rsplit_once('/') {
        Some(split) => split,
        // `/` 없이 폴더 자체를 가리키는 글.
        None if matches!(typed, "~" | "." | "..") => (typed, ""),
        None => return Vec::new(),
    };
    let dir = if parent.is_empty() { Some(PathBuf::from("/")) } else { absolute(current, home, parent) };
    let Some(dir) = dir else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let wanted = name.starts_with(prefix) && (prefix.starts_with('.') || !name.starts_with('.'));
            // 폴더를 가리키는 심볼릭 링크도 넣는다.
            (wanted && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())).then_some(name)
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .take(limit)
        .filter_map(|name| {
            let full = dir.join(name).to_str()?.to_string();
            Some((full.clone(), full))
        })
        .collect()
}

/// 고른 작업 폴더를 적어 두는 자리. 브리지를 다시 띄워도 그 폴더에서 이어 가게 한다.
#[derive(Debug, Clone)]
pub struct Memo {
    /// 적어 두는 파일.
    pub file: PathBuf,
    /// 띄울 때 받은 작업 폴더(`--cwd`, 정규화된 경로). 적어 둔 폴더는 이 값이 같을 때만 쓴다. `--cwd`를 바꿔 띄우면 그쪽을 따른다.
    pub base: PathBuf,
}

impl Memo {
    /// 적어 둔 폴더. 적어 둔 것이 없거나, 다른 `--cwd`에서 적었거나, 그 폴더가 지금은 없으면 `None`.
    pub fn load(&self) -> Option<PathBuf> {
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&self.file).ok()?).ok()?;
        if saved.get("base")?.as_str()? != self.base.to_str()? {
            return None;
        }
        let folder = std::fs::canonicalize(saved.get("folder")?.as_str()?).ok()?;
        folder.is_dir().then_some(folder)
    }

    /// 지금 폴더를 적어 둔다. 쓰다 만 파일이 남지 않게 옆에 쓴 뒤 이름을 바꾼다.
    pub fn save(&self, folder: &Path) -> Result<(), String> {
        let (Some(base), Some(folder)) = (self.base.to_str(), folder.to_str()) else { return Err("경로에 UTF-8이 아닌 글자가 있어 적어 두지 못했습니다".to_string()) };
        let content = serde_json::json!({"base": base, "folder": folder}).to_string();
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let side = self.file.with_extension("json.tmp");
            std::fs::write(&side, content)?;
            std::fs::rename(&side, &self.file)
        };
        write().map_err(|e| format!("{}: {e}", self.file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-folder-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn 친_경로를_폴더로_푼다() {
        let root = scratch("resolve");
        for dir in ["work/app", "home/proj"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("work/file.txt"), "x").unwrap();
        let (current, home) = (root.join("work"), root.join("home"));
        let resolve = |typed: &str| resolve(&current, Some(&home), typed);
        assert_eq!(resolve(" app "), Ok(root.join("work/app")), "상대 경로는 지금 폴더에서 본다");
        assert_eq!(resolve("../home/proj/"), Ok(root.join("home/proj")), "정규화한 경로를 돌려준다");
        assert_eq!(resolve("~"), Ok(home.clone()));
        assert_eq!(resolve("~/proj"), Ok(root.join("home/proj")));
        assert_eq!(resolve(root.join("work/app").to_str().unwrap()), Ok(root.join("work/app")));
        assert_eq!(resolve("없는 것"), Err("`없는 것` 폴더가 없습니다.".to_string()));
        assert_eq!(resolve("file.txt"), Err("`file.txt`은 폴더가 아닙니다.".to_string()));
        assert_eq!(resolve("a`b"), Err("`a'b` 폴더가 없습니다.".to_string()), "카드 글에 넣을 수 있게 백틱을 바꾼다");
        assert!(super::resolve(&current, None, "~/proj").unwrap_err().contains("홈 폴더를 알 수 없어"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 입력_중인_경로를_하위_폴더로_잇는다() {
        let root = scratch("complete");
        for dir in ["work/alpha", "work/alto", "work/beta", "work/.hidden", "home/proj"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("work/also.txt"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("work/beta"), root.join("work/alink")).unwrap();
        let (current, home) = (root.join("work"), root.join("home"));
        let names = |typed: &str, limit: usize| -> Vec<String> { complete(&current, Some(&home), typed, limit).into_iter().map(|(_, value)| value.strip_prefix(root.to_str().unwrap()).unwrap().to_string()).collect() };
        let base = root.to_str().unwrap();
        assert_eq!(names(&format!("{base}/work/al"), 9), ["/work/alink", "/work/alpha", "/work/alto"], "파일은 빼고 폴더를 가리키는 링크는 넣는다");
        assert_eq!(names(&format!("{base}/work/"), 9), ["/work/alink", "/work/alpha", "/work/alto", "/work/beta"], "숨은 폴더는 보이지 않는다");
        assert_eq!(names(&format!("{base}/work/."), 9), ["/work/.hidden"], "`.`을 치면 숨은 폴더를 보인다");
        assert_eq!(names(&format!("{base}/work/"), 2), ["/work/alink", "/work/alpha"], "한도까지만");
        assert_eq!(names("~/p", 9), ["/home/proj"]);
        assert_eq!(names("~", 9), ["/home/proj"]);
        assert_eq!(names("./be", 9), ["/work/./beta"], "값은 절대 경로다(정규화는 고른 뒤에 한다)");
        assert_eq!(names("../home/", 9), ["/work/../home/proj"]);
        assert!(names("al", 9).is_empty(), "경로를 적는 중이 아니면 잇지 않는다");
        assert!(names(&format!("{base}/없음/"), 9).is_empty());
        assert!(names(".x", 9).is_empty());
        assert!(!complete(&current, Some(&home), "/", 3).is_empty(), "루트의 폴더");
        assert!(path_like(" /a") && path_like("~") && path_like("./a") && !path_like("proj") && !path_like(""));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 고른_폴더를_적어_두고_같은_시작_폴더에서만_되살린다() {
        let root = scratch("memo");
        for dir in ["base", "other", "picked"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let memo = Memo { file: root.join("state/deep/folder.json"), base: root.join("base") };
        assert_eq!(memo.load(), None, "적어 둔 것이 없다");
        memo.save(&root.join("picked")).unwrap();
        assert_eq!(memo.load(), Some(root.join("picked")));
        assert!(!root.join("state/deep/folder.json.tmp").exists(), "쓰다 만 파일을 남기지 않는다");
        let elsewhere = Memo { file: memo.file.clone(), base: root.join("other") };
        assert_eq!(elsewhere.load(), None, "다른 --cwd로 띄웠으면 그쪽을 따른다");
        std::fs::remove_dir(root.join("picked")).unwrap();
        assert_eq!(memo.load(), None, "적어 둔 폴더가 없어졌다");
        std::fs::write(&memo.file, "{깨진").unwrap();
        assert_eq!(memo.load(), None);
        let blocked = Memo { file: root.join("base/x/folder.json"), base: root.join("base") };
        std::fs::write(root.join("base/x"), "파일").unwrap();
        assert!(blocked.save(&root.join("other")).is_err(), "적지 못하면 알린다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 세션이_있는_폴더_가운데_지금_있는_것만_고른다() {
        let root = scratch("known");
        let paths = gjc_session::Paths::with_agent_dir(root.join(".gjc/agent"));
        let put = |dir: &str, cwd: &Path| {
            std::fs::create_dir_all(paths.sessions_root().join(dir)).unwrap();
            let header = serde_json::json!({"type": "session", "version": 5, "id": "s", "cwd": cwd.to_str().unwrap()});
            std::fs::write(paths.sessions_root().join(dir).join("s.jsonl"), format!("{header}\n")).unwrap();
        };
        for dir in ["a", "b"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("a"), root.join("a-link")).unwrap();
        put("v2-1", &root.join("a"));
        put("v2-2", &root.join("b"));
        put("v2-3", &root.join("gone"));
        put("v2-4", &root.join("a-link"));
        let found = known(&paths, 10);
        let mut listed: Vec<&Path> = found.iter().map(|f| f.path.as_path()).collect();
        listed.sort();
        assert_eq!(listed, [root.join("a"), root.join("b")], "없는 폴더는 빼고, 링크로 같은 폴더를 가리키면 한 번만 넣는다");
        assert!(found.iter().all(|f| f.key == key(&f.path) && f.key.len() == 16 && f.when.len() == 11), "{found:?}");
        assert_ne!(key(&root.join("a")), key(&root.join("b")));
        assert_eq!(known(&paths, 1).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
