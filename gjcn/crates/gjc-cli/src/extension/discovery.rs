//! 확장 경로 발견. 원본 `discoverAndLoadExtensions`(`extensibility/extensions/loader.ts` 758–873)의 1단 범위:
//! 사용자 범위 `<agentDir>/extensions`와 설정 `extensions` 경로만 싣는다. 프로젝트 범위(`.gjc/extensions`)와
//! 설치된 플러그인의 경로는 원본의 프로젝트 모듈 제외 규칙과 같게 싣지 않는다.
//!
//! 원본의 발견 차례: 능력 스캔(사용자 `<agentDir>/extensions`) → 플러그인(미구현) → 설정·명시 경로.
//! `disabledExtensions`의 `extension-module:<이름>`은 원본 `getExtensionNameFromPath`의 이름으로 걸러낸다.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// 원본 `getExtensionNameFromPath`: `index.ts|index.js`는 부모 폴더 이름, 아니면 확장자를 뗀 파일 이름.
pub fn extension_name_from_path(path: &Path) -> String {
    let base = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string_lossy().to_string());
    if base == "index.ts" || base == "index.js" {
        if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
            return parent.to_string_lossy().to_string();
        }
        return base;
    }
    match base.rfind('.') {
        Some(dot) if dot > 0 => base[..dot].to_string(),
        _ => base,
    }
}

fn is_extension_file(name: &str) -> bool {
    name.ends_with(".ts") || name.ends_with(".js")
}

/// Plugin/extension manifests are tiny; refuse symlinks and oversized files (`MAX_PLUGIN_MANIFEST_BYTES`).
const MAX_EXTENSION_MANIFEST_BYTES: u64 = 256 * 1024;

/// 원본 `readExtensionManifest`: `package.json`의 `gjc`/`pi` 칸의 `extensions` 목록.
fn read_manifest(dir: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    let manifest_path = dir.join("package.json");
    let meta = std::fs::symlink_metadata(&manifest_path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_EXTENSION_MANIFEST_BYTES {
        return None;
    }
    let file = std::fs::File::open(&manifest_path).ok()?;
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.len() > MAX_EXTENSION_MANIFEST_BYTES {
        return None;
    }
    let mut text = String::new();
    let mut limited = file.take(MAX_EXTENSION_MANIFEST_BYTES + 1);
    limited.read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_EXTENSION_MANIFEST_BYTES {
        return None;
    }
    let pkg: Value = serde_json::from_str(&text).ok()?;
    let manifest = pkg.get("gjc").or_else(|| pkg.get("pi"))?;
    let list = manifest.get("extensions")?.as_array()?;
    let entries: Vec<String> = list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    if entries.is_empty() { None } else { Some(entries) }
}

/// 원본 `resolveExtensionEntries`: 폴더의 진입점들. 매니페스트가 있으면 그것, 아니면 `index.ts` → `index.js`.
/// 매니페스트 항목이 폴더면 그 안의 `index.ts|index.js`로 푼다(원본 `discoverExtensionModulePaths`의 같은 규칙).
fn resolve_entries(dir: &Path) -> Option<Vec<PathBuf>> {
    if let Some(declared) = read_manifest(dir) {
        let mut entries = Vec::new();
        for item in &declared {
            let mut candidate = dir.join(item);
            if candidate.is_dir() {
                let index_ts = candidate.join("index.ts");
                let index_js = candidate.join("index.js");
                if index_ts.is_file() {
                    candidate = index_ts;
                } else if index_js.is_file() {
                    candidate = index_js;
                }
            }
            if candidate.is_file() {
                entries.push(candidate);
            }
        }
        if !entries.is_empty() {
            return Some(entries);
        }
    }
    let index_ts = dir.join("index.ts");
    if index_ts.is_file() {
        return Some(vec![index_ts]);
    }
    let index_js = dir.join("index.js");
    if index_js.is_file() {
        return Some(vec![index_js]);
    }
    None
}

/// 원본 `discoverExtensionModulePaths`(`discovery/helpers.ts` 1246): `<agentDir>/extensions`의 한 단계 스캔.
/// 차례: 직접 `*.ts|*.js` 파일 → `package.json` 매니페스트가 선언한 진입점(폴더면 그 안의 `index.ts|index.js`, 있는 파일만) →
/// 매니페스트가 없는 하위 폴더의 `index.ts`(없으면 `index.js`). 각 묶음 안은 이름 차례다.
fn discover_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut discovered = Vec::new();
    let Ok(read) = std::fs::read_dir(dir) else { return discovered };
    let mut entries: Vec<_> = read.filter_map(std::result::Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    let mut subdirs = Vec::new();
    for entry in &entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        } else if path.is_file() && is_extension_file(&name) {
            discovered.push(path);
        }
    }
    let mut declared = std::collections::HashSet::new();
    for subdir in &subdirs {
        let Some(items) = read_manifest(subdir) else { continue };
        declared.insert(subdir.clone());
        for item in &items {
            let mut candidate = subdir.join(item);
            if candidate.is_dir() {
                let index = ["index.ts", "index.js"].iter().map(|n| candidate.join(n)).find(|p| p.is_file());
                if let Some(index) = index {
                    candidate = index;
                }
            }
            if candidate.is_file() {
                discovered.push(candidate);
            }
        }
    }
    for subdir in &subdirs {
        if declared.contains(subdir) {
            continue;
        }
        if let Some(index) = ["index.ts", "index.js"].iter().map(|n| subdir.join(n)).find(|p| p.is_file()) {
            discovered.push(index);
        }
    }
    discovered
}

/// 원본 `resolvePath`: `~` 펼침과 cwd 기준 상대 경로 풀기.
fn resolve_configured(raw: &str, cwd: &Path, home: &Path) -> PathBuf {
    let expanded = if raw == "~" {
        home.to_string_lossy().to_string()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        format!("{}/{rest}", home.to_string_lossy())
    } else {
        raw.to_string()
    };
    let path = PathBuf::from(&expanded);
    if path.is_absolute() { path } else { cwd.join(path) }
}

/// 설정 `extensions`에 적은 경로 하나를 원본 `discoverAndLoadExtensions`의 3번 갈래로 푼다:
/// 폴더면 진입점(매니페스트·index) 또는 한 단계 스캔, 파일이면 그대로.
fn resolve_configured_path(raw: &str, cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let resolved = resolve_configured(raw, cwd, home);
    if resolved.is_dir() {
        if let Some(entries) = resolve_entries(&resolved) {
            return entries;
        }
        return discover_in_dir(&resolved);
    }
    vec![resolved]
}

/// 세션이 싣는 확장 경로를 차례대로 모은다. 반환은 (경로, 발견 오류)다.
/// `disabled`는 설정 `disabledExtensions`의 원문 목록이다.
pub fn discover(agent_dir: &Path, cwd: &Path, home: &Path, settings_extensions: &[String], disabled: &[String]) -> (Vec<PathBuf>, Vec<(String, String)>) {
    let disabled_names: std::collections::HashSet<&str> = disabled
        .iter()
        .filter_map(|entry| entry.strip_prefix("extension-module:"))
        .collect();
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let errors = Vec::new();
    let mut add = |path: PathBuf| {
        if disabled_names.contains(extension_name_from_path(&path).as_str()) {
            return;
        }
        // 원본 `addPath`: 풀린 경로로 처음 이기는 중복 걸러내기.
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            paths.push(path);
        }
    };
    // 1. 사용자 범위 `<agentDir>/extensions`(원본 능력 스캔의 native user 항목).
    for path in discover_in_dir(&agent_dir.join("extensions")) {
        add(path);
    }
    // 2. 플러그인 경로는 이 쪼개기에 없다(설치된 플러그인 레지스트리가 없는 설치에서는 늘 비어 있다).
    // 3. 설정 `extensions`(원본은 전역 계층만 읽는다).
    for raw in settings_extensions {
        for path in resolve_configured_path(raw, cwd, home) {
            add(path);
        }
    }
    (paths, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 이름은_index의_부모_폴더다() {
        assert_eq!(extension_name_from_path(Path::new("/a/b/index.ts")), "b");
        assert_eq!(extension_name_from_path(Path::new("/a/b/index.js")), "b");
        assert_eq!(extension_name_from_path(Path::new("/a/tool.js")), "tool");
        assert_eq!(extension_name_from_path(Path::new("/a/tool.ts")), "tool");
        assert_eq!(extension_name_from_path(Path::new("/a/noext")), "noext");
    }

    #[test]
    fn 발견은_직접파일_먼저_하위폴더_다음() {
        let dir = std::env::temp_dir().join(format!("gjcn-ext-disc-{}", std::process::id()));
        let ext = dir.join("extensions");
        std::fs::create_dir_all(ext.join("pack")).unwrap();
        std::fs::write(ext.join("b.js"), "").unwrap();
        std::fs::write(ext.join("a.ts"), "").unwrap();
        std::fs::write(ext.join("pack").join("index.ts"), "").unwrap();
        std::fs::write(ext.join("note.txt"), "").unwrap();
        let found = discover_in_dir(&ext);
        assert_eq!(found, vec![ext.join("a.ts"), ext.join("b.js"), ext.join("pack").join("index.ts")]);
        // 매니페스트 꾸러미는 이름이 뒤여도 index 폴더보다 먼저다(원본 실측 `parity/extension_probe.py` layout).
        std::fs::create_dir_all(ext.join("zpkg")).unwrap();
        std::fs::write(ext.join("zpkg").join("entry.ts"), "").unwrap();
        std::fs::write(ext.join("zpkg").join("package.json"), r#"{"gjc":{"extensions":["./entry.ts"]}}"#).unwrap();
        let found = discover_in_dir(&ext);
        assert_eq!(found, vec![ext.join("a.ts"), ext.join("b.js"), ext.join("zpkg").join("entry.ts"), ext.join("pack").join("index.ts")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn 매니페스트가_index보다_앞선다() {
        let dir = std::env::temp_dir().join(format!("gjcn-ext-manifest-{}", std::process::id()));
        let pack = dir.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join("index.ts"), "").unwrap();
        std::fs::write(pack.join("main.js"), "").unwrap();
        std::fs::write(pack.join("package.json"), r#"{"gjc":{"extensions":["./main.js"]}}"#).unwrap();
        assert_eq!(resolve_entries(&pack), Some(vec![pack.join("main.js")]));
        // 매니페스트가 없거나 비면 index로 떨어진다.
        std::fs::write(pack.join("package.json"), r#"{"name":"x"}"#).unwrap();
        assert_eq!(resolve_entries(&pack), Some(vec![pack.join("index.ts")]));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disabled는_이름으로_건른다() {
        let dir = std::env::temp_dir().join(format!("gjcn-ext-dis-{}", std::process::id()));
        let ext = dir.join("extensions");
        std::fs::create_dir_all(ext.join("pack")).unwrap();
        std::fs::write(ext.join("keep.js"), "").unwrap();
        std::fs::write(ext.join("pack").join("index.js"), "").unwrap();
        let (paths, _) = discover(&dir, &dir, &dir, &[], &["extension-module:pack".to_string()]);
        assert_eq!(paths, vec![ext.join("keep.js")]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
