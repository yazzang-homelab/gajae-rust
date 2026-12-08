//! find/search가 공유하는 파일 순회(`ignore` 크레이트 기반).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use gjc_core::Cancel;
use globset::{Glob, GlobBuilder, GlobMatcher};

/// 순회 옵션.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkOpts {
    pub hidden: bool,
    pub gitignore: bool,
    /// `node_modules` 디렉터리를 순회에 포함한다.
    pub node_modules: bool,
    pub want_mtime: bool,
}

/// 순회 결과.
pub(crate) struct Walked {
    pub files: Vec<(PathBuf, Option<SystemTime>)>,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// glob 문자열을 `/`를 넘지 않는 매처로 컴파일한다.
pub(crate) fn compile_glob(g: &str) -> Result<GlobMatcher, String> {
    let glob: Glob = GlobBuilder::new(g).literal_separator(true).build().map_err(|e| format!("Invalid glob pattern '{g}': {e}"))?;
    Ok(glob.compile_matcher())
}

/// `base` 아래의 일반 파일을 모은다. `base`가 파일이면 그 파일 하나를 돌려준다.
/// `.git`은 항상 건너뛰고, gitignore 규칙은 git 저장소 밖에서도 적용한다.
/// 찾은 파일마다 불리는 콜백(경로, 수정 시각).
pub(crate) type MatchHook<'a> = dyn FnMut(&Path, Option<std::time::SystemTime>) + 'a;

/// `on_match`는 찾을 때마다 불린다(원본 네이티브 glob의 `onMatch` 콜백).
pub(crate) fn collect_files(base: &Path, glob: Option<&GlobMatcher>, opts: WalkOpts, deadline: Instant, cancel: &Cancel, mut on_match: Option<&mut MatchHook>) -> Walked {
    let mut out = Walked { files: Vec::new(), timed_out: false, cancelled: false };
    if cancel.is_cancelled() {
        out.cancelled = true;
        return out;
    }
    if Instant::now() >= deadline {
        out.timed_out = true;
        return out;
    }
    let Ok(meta) = std::fs::metadata(base) else { return out };
    if !meta.is_dir() {
        out.files.push((base.to_path_buf(), meta.modified().ok()));
        return out;
    }
    let node_modules = opts.node_modules;
    let mut wb = ignore::WalkBuilder::new(base);
    wb.hidden(!opts.hidden)
        .git_ignore(opts.gitignore)
        .git_global(opts.gitignore)
        .git_exclude(opts.gitignore)
        .ignore(opts.gitignore)
        .parents(opts.gitignore)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name();
            name != ".git" && (node_modules || name != "node_modules")
        });
    let mut seen = 0usize;
    for entry in wb.build() {
        seen += 1;
        if seen == 1 || seen.is_multiple_of(256) {
            if cancel.is_cancelled() {
                out.cancelled = true;
                break;
            }
            if Instant::now() >= deadline {
                out.timed_out = true;
                break;
            }
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Some(m) = glob {
            let Ok(rel) = entry.path().strip_prefix(base) else { continue };
            if !m.is_match(rel) {
                continue;
            }
        }
        let mtime = if opts.want_mtime { entry.metadata().ok().and_then(|m| m.modified().ok()) } else { None };
        if let Some(f) = on_match.as_mut() {
            f(entry.path(), mtime);
        }
        out.files.push((entry.into_path(), mtime));
    }
    out
}

/// 초 단위 타임아웃을 [0.5, 60]로 클램프해 마감 시각으로 바꾼다.
pub(crate) fn clamp_timeout(secs: f64) -> (f64, Instant) {
    let ms = (secs * 1000.0).round().clamp(500.0, 60_000.0);
    (ms / 1000.0, Instant::now() + Duration::from_millis(ms as u64))
}
