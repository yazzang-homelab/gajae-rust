//! `/debug` 보고·로그 도구의 파일 쪽(원본 `debug/report-bundle.ts`와 `debug/report-bundle-parent.ts`).
//!
//! 원본은 `~/.gjc/logs`의 날짜별 `gjc.YYYY-MM-DD.log`를 읽어 최근 로그 뷰어(`View: recent logs`)와
//! 보고 묶음에 쓰고, `~/.gjc/reports`에 `gjc-report-<시각>.tar.gz` 보고 묶음을 만든다.
//! JS 런타임 전용 프로파일(cpuprofile·heapsnapshot·work profile)은 이 이식에 없다.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 한 번에 메모리에 올리는 로그 줄 상한(원본 `MAX_LOG_LINES`).
const MAX_LOG_LINES: usize = 5000;
/// 로그 파일 꼬리에서 읽는 바이트 상한(원본 `MAX_LOG_BYTES`, 2MB).
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

fn is_enoent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// 원본 `readLastLines`: 꼬리 `maxBytes` 안쪽에서 마지막 `n`줄. 잘리면 첫 반줄을 버린다.
pub fn read_last_lines(path: &Path, n: usize, max_bytes: u64) -> io::Result<String> {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if is_enoent(&e) => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    let start = size.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let content = String::from_utf8_lossy(&buf).into_owned();
    let mut lines: Vec<&str> = content.split('\n').collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let kept = if lines.len() > n { &lines[lines.len() - n..] } else { &lines[..] };
    Ok(kept.join("\n"))
}

/// `gjc.YYYY-MM-DD.log`에서 날짜 부분을 돌려준다(원본 `LOG_FILE_PATTERN`).
fn log_file_date(name: &str, app_name: &str) -> Option<String> {
    let rest = name.strip_prefix(&format!("{app_name}."))?.strip_suffix(".log")?;
    let ok = rest.len() == 10
        && rest.as_bytes()[4] == b'-'
        && rest.as_bytes()[7] == b'-'
        && rest.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    ok.then(|| rest.to_string())
}

/// 오늘 날짜의 로그 파일 이름(원본 `datedLogFileName` — UTC 날짜).
pub fn dated_log_file_name(app_name: &str, date: &str) -> String {
    format!("{app_name}.{date}.log")
}

/// 원본 `DebugLogSource`: 오늘 파일 꼬리를 먼저 주고, `load_older_logs`가 그보다 오래된
/// 날짜 파일을 최신 것부터 하나씩(`limit_days`개씩) 더 읽는다.
pub struct DebugLogSource {
    today: PathBuf,
    older: Vec<PathBuf>,
    cursor: usize,
}

impl DebugLogSource {
    /// `dirs`는 effective 로그 폴더 먼저, canonical 로그 폴더 다음(원본 `logSearchDirs`의 중복 제거 순서).
    /// `today`는 `resolveTodayLogPath` 결과(이 프로세스가 쓰는 파일이 있으면 그것, 아니면 canonical 쪽).
    pub fn new(dirs: &[PathBuf], today: PathBuf, app_name: &str) -> Self {
        let today_name = today.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut dated: Vec<(String, PathBuf)> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for dir in dirs {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == today_name {
                    continue;
                }
                let Some(date) = log_file_date(&name, app_name) else { continue };
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                if !seen.insert(path.clone()) {
                    continue;
                }
                dated.push((date, path));
            }
        }
        // 최신 날짜 먼저. 안정 정렬이라 같은 날짜는 위 디렉터리 순서를 지킨다.
        dated.sort_by(|a, b| b.0.cmp(&a.0));
        Self { today, older: dated.into_iter().map(|(_, p)| p).collect(), cursor: 0 }
    }

    /// 원본 `getInitialText`: 오늘 파일 꼬리.
    pub fn initial_text(&self) -> io::Result<String> {
        read_last_lines(&self.today, MAX_LOG_LINES, MAX_LOG_BYTES)
    }

    /// 원본 `hasOlderLogs`.
    pub fn has_older_logs(&self) -> bool {
        self.cursor < self.older.len()
    }

    /// 원본 `loadOlderLogs`: 커서 뒤 `limit_days`개 파일을 읽는다(돌려주는 글은 오래된 것 먼저).
    pub fn load_older_logs(&mut self, limit_days: usize) -> io::Result<String> {
        if !self.has_older_logs() {
            return Ok(String::new());
        }
        let count = limit_days.max(1);
        let mut slice: Vec<PathBuf> = self.older[self.cursor..(self.cursor + count).min(self.older.len())].to_vec();
        self.cursor += slice.len();
        slice.reverse();
        let mut chunks = Vec::new();
        for path in slice {
            match read_last_lines(&path, MAX_LOG_LINES, MAX_LOG_BYTES) {
                Ok(text) if !text.is_empty() => chunks.push(text),
                Ok(_) => {}
                Err(e) if is_enoent(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(chunks.into_iter().filter(|c| !c.is_empty()).collect::<Vec<_>>().join("\n"))
    }
}

/// 원본 `getArtifactCacheStats`: 세션 루트의 디렉터리(산출물 폴더)마다 직속 파일 수·합계 크기와 가장 오래된 mtime.
pub struct ArtifactCacheStats {
    pub count: usize,
    pub total_size: u64,
    pub oldest_ms: Option<u64>,
}

fn mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64)
}

pub fn artifact_cache_stats(sessions_root: &Path) -> ArtifactCacheStats {
    let mut out = ArtifactCacheStats { count: 0, total_size: 0, oldest_ms: None };
    let Ok(rd) = fs::read_dir(sessions_root) else { return out };
    for entry in rd.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir_path = entry.path();
        if let Ok(meta) = fs::metadata(&dir_path)
            && let Ok(files) = fs::read_dir(&dir_path)
        {
            for file in files.flatten() {
                if let Ok(fm) = fs::metadata(file.path())
                    && fm.is_file()
                {
                    out.count += 1;
                    out.total_size += fm.len();
                }
            }
            if let Some(ms) = mtime_ms(&meta)
                && out.oldest_ms.is_none_or(|o| ms < o)
            {
                out.oldest_ms = Some(ms);
            }
        }
    }
    out
}

/// 원본 `clearArtifactCache`: mtime이 `days_old`일보다 오래된 산출물 디렉터리를 지우고 지운 수를 돌려준다.
pub fn clear_artifact_cache(sessions_root: &Path, days_old: u64) -> usize {
    let cutoff = SystemTime::now().checked_sub(std::time::Duration::from_secs(days_old * 24 * 60 * 60));
    let mut removed = 0;
    let Ok(rd) = fs::read_dir(sessions_root) else { return removed };
    for entry in rd.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir_path = entry.path();
        let Ok(meta) = fs::metadata(&dir_path) else { continue };
        let old = cutoff.is_some_and(|c| meta.modified().map(|m| m < c).unwrap_or(false));
        if old && fs::remove_dir_all(&dir_path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 원본 `sessionBelongsToParent`: 첫 줄 JSON의 `parentSession`이 부모 파일 이름(또는 그 basename)을 가리키면 참.
pub fn session_belongs_to_parent(header_line: &str, parent_basename: &str) -> bool {
    let parent: serde_json::Value = match serde_json::from_str(header_line) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(raw) = parent.get("parentSession").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return false;
    };
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("").strip_suffix(".jsonl").unwrap_or_else(|| normalized.rsplit('/').next().unwrap_or(""));
    normalized == parent_basename
        || base == parent_basename
        || normalized.ends_with(&format!("/{parent_basename}"))
        || normalized.ends_with(&format!("/{parent_basename}.jsonl"))
}

// ---------------------------------------------------------------------------
// 보고 묶음 (tar.gz)

/// 세션·로그·산출물·하위 에이전트 사본은 붙일 수 있는 대화라 자격증명을 가린다(원본 `reportEntryCarriesUserText`).
fn report_entry_carries_user_text(archive_path: &str) -> bool {
    archive_path == "logs.txt" || archive_path == "session.jsonl" || archive_path.starts_with("artifacts/") || archive_path.starts_with("subagents/")
}

/// 원본 `addDirectoryToArchive`: 디렉터리 직속 파일을 모두 `<prefix>/<이름>`으로 넣는다(한 단계만).
fn add_directory_to_archive(data: &mut Vec<(String, String)>, files: &mut Vec<String>, dir_path: &Path, prefix: &str) {
    let Ok(rd) = fs::read_dir(dir_path) else { return };
    let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in names {
        let path = dir_path.join(&name);
        let Ok(meta) = fs::metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        if let Ok(content) = fs::read(&path) {
            let archive_path = format!("{prefix}/{name}");
            data.push((archive_path.clone(), String::from_utf8_lossy(&content).into_owned()));
            files.push(archive_path);
        }
    }
}

/// 원본 `addSubagentSessions`: 같은 폴더의 `.jsonl` 가운데 부모를 가리키는 최근 10개(정렬 끝쪽)와 그 산출물.
fn add_subagent_sessions(data: &mut Vec<(String, String)>, files: &mut Vec<String>, session_dir: &Path, parent_basename: &str) {
    let Ok(rd) = fs::read_dir(session_dir) else { return };
    let mut session_files: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl") && n != &format!("{parent_basename}.jsonl"))
        .collect();
    session_files.sort();
    for filename in session_files.iter().skip(session_files.len().saturating_sub(10)) {
        let path = session_dir.join(filename);
        let Ok(content) = fs::read_to_string(&path) else { continue };
        let header = content.split('\n').next().unwrap_or("");
        if !session_belongs_to_parent(header, parent_basename) {
            continue;
        }
        let archive_path = format!("subagents/{filename}");
        data.push((archive_path.clone(), content));
        files.push(archive_path);
        let artifacts_dir = path.with_extension("");
        add_directory_to_archive(data, files, &artifacts_dir, &format!("subagents/{}", filename.strip_suffix(".jsonl").unwrap_or(filename)));
    }
}

pub struct ReportBundleResult {
    pub path: PathBuf,
    pub files: Vec<String>,
}

pub struct ReportBundleOptions<'a> {
    /// 지금 세션 파일(없으면 session.jsonl·artifacts·subagents를 넣지 않는다).
    pub session_file: Option<PathBuf>,
    /// system.json·env.json·config.json처럼 미리 직렬화해 두는 파일(이름, 내용). 넣는 순서가 목록 순서다.
    pub fixed_files: Vec<(String, String)>,
    /// 오늘 로그(최대 1000줄). 비어 있으면 logs.txt를 넣지 않는다.
    pub logs_text: String,
    /// 자격증명 가림(원본 `redactCrashSecrets`; 호출자가 `export_redact::redact_crash_secrets`를 넘긴다).
    pub redact: &'a dyn Fn(&str) -> String,
}

/// 원본 `createReportBundle`: `<reports_dir>/<app>-report-<stamp>.tar.gz`를 만들고 경로와 들어간 파일 목록을 돌려준다.
/// `stamp`은 원본 `toISOString`에 `:`·`.`을 `-`로 바꾼 이름(호출자가 만든다).
pub fn create_report_bundle(reports_dir: &Path, app_name: &str, stamp: &str, opts: &ReportBundleOptions) -> io::Result<ReportBundleResult> {
    fs::create_dir_all(reports_dir)?;
    let output_path = reports_dir.join(format!("{app_name}-report-{stamp}.tar.gz"));

    let mut data: Vec<(String, String)> = Vec::new();
    let mut files: Vec<String> = Vec::new();

    for (name, content) in &opts.fixed_files {
        data.push((name.clone(), content.clone()));
        files.push(name.clone());
    }

    if !opts.logs_text.is_empty() {
        data.push(("logs.txt".to_string(), opts.logs_text.clone()));
        files.push("logs.txt".to_string());
    }

    if let Some(session_file) = &opts.session_file {
        if let Ok(content) = fs::read_to_string(session_file) {
            data.push(("session.jsonl".to_string(), content));
            files.push("session.jsonl".to_string());
        }
        let artifacts_dir = session_file.with_extension("");
        add_directory_to_archive(&mut data, &mut files, &artifacts_dir, "artifacts");
        if let (Some(dir), Some(base)) = (session_file.parent(), session_file.file_stem()) {
            add_subagent_sessions(&mut data, &mut files, dir, &base.to_string_lossy());
        }
    }

    // 대화 사본만 가린다. 디스크 원본은 바꾸지 않는다.
    for (name, content) in data.iter_mut() {
        if report_entry_carries_user_text(name) {
            *content = (opts.redact)(content);
        }
    }

    let mut tar = Vec::new();
    for (name, content) in &data {
        tar_append_file(&mut tar, name, content.as_bytes());
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar)?;
    let bytes = gz.finish()?;
    write_report_bundle_file(&output_path, &bytes)?;

    Ok(ReportBundleResult { path: output_path, files })
}

/// ustar 헤더 한 블록. 이름이 100바이트를 넘으면 GNU 롱네임(`././@LongLink`) 항목을 앞에 둔다.
fn tar_append_file(tar: &mut Vec<u8>, name: &str, body: &[u8]) {
    let name_bytes = name.as_bytes();
    if name_bytes.len() > 100 {
        let mut long = name_bytes.to_vec();
        long.push(0);
        tar_append_file_named(tar, "././@LongLink", &long, b'L', 0o644);
        // GNU tar은 롱네임 뒤 헤더에도 잘린 이름을 둔다(바이트 경계로 자른다).
        let cut = name.char_indices().map(|(i, _)| i).chain(std::iter::once(name.len())).take_while(|&i| i <= 99).last().unwrap_or(0);
        tar_append_file_named(tar, &name[..cut], body, b'0', 0o644);
    } else {
        tar_append_file_named(tar, name, body, b'0', 0o644);
    }
}

fn tar_append_file_named(tar: &mut Vec<u8>, name: &str, body: &[u8], typeflag: u8, mode: u32) {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    header[..name_bytes.len().min(100)].copy_from_slice(&name_bytes[..name_bytes.len().min(100)]);
    write_octal(&mut header[100..108], mode as u64, 7);
    write_octal(&mut header[108..116], 0, 7);
    write_octal(&mut header[116..124], 0, 7);
    write_octal(&mut header[124..136], body.len() as u64, 11);
    write_octal(&mut header[136..148], epoch_secs(), 11);
    header[156] = typeflag;
    if typeflag == b'0' {
        header[257..262].copy_from_slice(b"ustar");
        header[263..265].copy_from_slice(b"00");
    }
    let checksum: u64 = header.iter().map(|b| *b as u64).sum::<u64>() + 8 * b' ' as u64;
    write_octal(&mut header[148..156], checksum, 6);
    header[154] = b'\0';
    header[155] = b' ';
    tar.extend_from_slice(&header);
    tar.extend_from_slice(body);
    let pad = (512 - body.len() % 512) % 512;
    tar.extend_from_slice(&vec![0u8; pad]);
}

fn write_octal(dst: &mut [u8], value: u64, width: usize) {
    let s = format!("{value:0width$o}", width = width);
    dst[..s.len()].copy_from_slice(s.as_bytes());
}

fn epoch_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 원본 `writeReportBundleFile`: 없으면 O_EXCL·0600으로 만들고, 심링크·비정규 파일이면 실패한다.
fn write_report_bundle_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOFOLLOW: i32 = libc::O_NOFOLLOW;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).custom_flags(O_NOFOLLOW);
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::other("report bundle output is not a regular file"));
            }
            let mut f = opts.open(path)?;
            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            f.write_all(bytes)
        }
        Err(e) if is_enoent(&e) => {
            let mut f = opts.create_new(true).mode(0o600).open(path)?;
            f.write_all(bytes)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn 꼬리_읽기는_마지막_n줄과_중간_자르기의_반줄을_버린다() {
        let d = dir();
        let f = d.path().join("a.log");
        let body = (0..10).map(|i| format!("line{i}\n")).collect::<String>();
        fs::write(&f, &body).unwrap();
        assert_eq!(read_last_lines(&f, 3, MAX_LOG_BYTES).unwrap(), "line8\nline9\n");
        // 1바이트 안쪽만 읽으면 "9" 한 줄은 잘려 버리는 게 없다(반줄 하나를 버리면 빈다).
        assert_eq!(read_last_lines(&f, 3, 1).unwrap(), "");
        // 중간에서 잘라도 마지막 n줄.
        assert_eq!(read_last_lines(&f, 2, body.len() as u64 - 4).unwrap(), "line9\n");
        // 없는 파일은 빈 문자열.
        assert_eq!(read_last_lines(&d.path().join("none.log"), 3, MAX_LOG_BYTES).unwrap(), "");
    }

    #[test]
    fn 날짜_파일_패턴과_오래된_로그_순서() {
        assert_eq!(log_file_date("gjc.2026-11-25.log", "gjc").as_deref(), Some("2026-11-25"));
        assert!(log_file_date("gjc.2026-11-25.log.gz", "gjc").is_none());
        assert!(log_file_date("other.2026-11-25.log", "gjc").is_none());
        assert!(log_file_date("gjc.2026-1-25.log", "gjc").is_none());
    }

    #[test]
    fn 로그_출처는_오늘_파일_꼬리를_주고_오래된_것을_최신부터_연다() {
        let d = dir();
        let logs = d.path().join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(logs.join("gjc.2026-11-25.log"), "today1\ntoday2\n").unwrap();
        fs::write(logs.join("gjc.2026-11-24.log"), "y1\n").unwrap();
        fs::write(logs.join("gjc.2026-11-23.log"), "o1\no2\n").unwrap();
        fs::write(logs.join("gjc.2026-11-25.log.gz"), "ignored\n").unwrap();
        fs::write(logs.join("note.txt"), "ignored\n").unwrap();
        let today = logs.join("gjc.2026-11-25.log");
        let mut src = DebugLogSource::new(&[logs.clone()], today, "gjc");
        assert_eq!(src.initial_text().unwrap(), "today1\ntoday2\n");
        assert!(src.has_older_logs());
        // 최신(24일) 먼저.
        assert_eq!(src.load_older_logs(1).unwrap(), "y1\n");
        assert_eq!(src.load_older_logs(1).unwrap(), "o1\no2\n");
        assert!(!src.has_older_logs());
        assert_eq!(src.load_older_logs(1).unwrap(), "");
    }

    #[test]
    fn 산출물_캐시_통계와_오래된_것_지우기() {
        let d = dir();
        let sessions = d.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        // 세션 파일(jsonl)은 디렉터리가 아니라 세지 않는다.
        fs::write(sessions.join("s.jsonl"), "x").unwrap();
        let old = sessions.join("old-artifacts");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("a.log"), "1234").unwrap();
        // 오래된 mtime으로 되돌린다.
        fs::File::open(&old).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let stats = artifact_cache_stats(&sessions);
        assert_eq!(stats.count, 1);
        assert_eq!(stats.total_size, 4);
        assert!(stats.oldest_ms.is_some());
        assert_eq!(clear_artifact_cache(&sessions, 30), 1);
        assert!(!old.exists());
    }

    #[test]
    fn 부모_세션_판정() {
        assert!(session_belongs_to_parent(r#"{"type":"session","parentSession":"parent-1"}"#, "parent-1"));
        assert!(session_belongs_to_parent(r#"{"parentSession":"/x/sessions/parent-1.jsonl"}"#, "parent-1"));
        assert!(!session_belongs_to_parent(r#"{"parentSession":"other"}"#, "parent-1"));
        assert!(!session_belongs_to_parent("not json", "parent-1"));
        assert!(!session_belongs_to_parent(r#"{"parentSession":""}"#, "parent-1"));
    }

    #[test]
    fn 보고_묶음은_tar_gz로_쓰고_파일_목록을_돌려준다() {
        let d = dir();
        let reports = d.path().join("reports");
        let session_dir = d.path().join("sessiondir");
        fs::create_dir(&session_dir).unwrap();
        let session_file = session_dir.join("abc.jsonl");
        fs::write(&session_file, "{\"type\":\"session\"}\n{\"type\":\"message\"}\n").unwrap();
        let art = session_dir.join("abc");
        fs::create_dir(&art).unwrap();
        fs::write(art.join("0.bash.log"), "log-body").unwrap();
        // 하위 에이전트 세션(부모를 가리킨다).
        fs::write(session_dir.join("sub.jsonl"), "{\"type\":\"session\",\"parentSession\":\"abc\"}\n").unwrap();
        let result = create_report_bundle(
            &reports,
            "gjc",
            "2026-11-25T00-00-00-000Z",
            &ReportBundleOptions {
                session_file: Some(session_file),
                fixed_files: vec![("system.json".to_string(), "{}".to_string()), ("env.json".to_string(), "{}".to_string())],
                logs_text: "log-line".to_string(),
                redact: &|s| s.to_string(),
            },
        )
        .unwrap();
        assert!(result.path.exists());
        assert_eq!(result.path.file_name().unwrap(), "gjc-report-2026-11-25T00-00-00-000Z.tar.gz");
        assert_eq!(
            result.files,
            vec!["system.json", "env.json", "logs.txt", "session.jsonl", "artifacts/0.bash.log", "subagents/sub.jsonl"]
        );
        // tar 목록을 풀어 이름이 들어 있는지 확인한다.
        let bytes = fs::read(&result.path).unwrap();
        let mut tar = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut tar).unwrap();
        let text = String::from_utf8_lossy(&tar);
        for name in ["system.json", "env.json", "logs.txt", "session.jsonl", "0.bash.log", "sub.jsonl"] {
            assert!(text.contains(name), "{name}이 묶음에 없다");
        }
        assert!(text.contains("log-body"));
        // 소유자 전용(0600).
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&result.path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
