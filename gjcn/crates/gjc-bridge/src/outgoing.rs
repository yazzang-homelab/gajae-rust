//! 세션이 만든 이미지·파일을 채팅 창으로 보낸다. 받는 쪽은 [`crate::image`].
//!
//! 원본 gjc를 고치지 않고 보낼 것을 두 곳에서 찾는다.
//!
//! # 1. 답에 적힌 파일: `![설명](경로)`
//!
//! 채팅 창으로 보내는 답(턴의 최종 assistant 글)에 Markdown 이미지 표기가 있고 그 경로가 작업 폴더 안의 파일이면 그 파일을 붙여 보낸다.
//! 이미지가 아닌 파일도 같은 표기로 보낸다. 글에서는 그 표기를 `[첨부: 이름]`으로 바꾼다(채팅 창은 `![…](…)`를 그림으로 그려 주지 않는다).
//! 코드 블록과 `` ` `` 안의 표기, 웹 주소(`https://…` 등)는 건드리지 않는다.
//!
//! 보낼 수 있는 파일의 경계는 원본 `telegram_send` 도구와 같다(원본 `tools/telegram-send.ts:52-91`): 심볼릭 링크를 다 따라간 실제 경로가
//! 작업 폴더 안의 일반 파일이어야 한다. 크기 한도는 채팅 서비스마다 다르다([`crate::engine::Chat::file_limit`]).
//!
//! 모델이 이 표기를 쓰도록, add-on이 띄우는 세션에는 시스템 프롬프트에 안내([`hint`])를 덧붙인다([`crate::launch`]).
//!
//! # 2. 도구 결과의 이미지
//!
//! 턴 동안 도구가 돌려준 이미지(화면 캡처, 읽은 그림)를 턴이 끝난 뒤 보낸다. 원본 알림 확장도 끝난 메시지의 이미지를 모두 텔레그램으로 보낸다
//! (원본 `sdk/bus/index.ts:11219-11276`, `sdk/bus/helpers.ts:128-152`).
//!
//! 세션 호스트의 조회로는 이미지를 얻을 수 없다(실측 `appclone/bench/host-images-original.txt`): 링 이벤트와 `turn.result`·`session.last_assistant`에는
//! 글만 있고 `transcript.list`는 이미지 블록을 뺀다. `turn_stream` 능력으로 붙으면 `tool_execution_end`와 `message_end`에 base64가 통째로 오지만
//! 그것은 TUI에 부담을 준다([`crate::engine::Feed`]). 그래서 어느 방식으로 붙었든 세션 파일에서 읽는다.
//! 세션 파일에는 턴이 시작된 뒤에 덧붙은 줄만 본다. 큰 이미지는 `blob:sha256:<해시>`로 적혀 있고 내용은 `<agent>/blobs/<해시>`에 있다
//! (원본 `session/session-manager.ts:5331`, `session/blob-store.ts:10`). 1024자보다 짧으면 base64 그대로 적혀 있다.
//!
//! # 원본과 다른 점
//!
//! - 원본은 모델이 `telegram_send` 도구를 불러 파일을 보낸다. 그 도구는 원본의 알림 확장 안에서만 동작하므로, 여기서는 답 글의 표기로 대신한다.
//! - 원본은 user 메시지의 이미지(사용자가 붙인 그림)도 되돌려 보낸다. 여기서는 도구 결과와 assistant 메시지의 이미지만 보낸다.
//! - 한 턴에 [`MAX_FILES`]개, 합쳐서 [`MAX_TOTAL`]까지만 보낸다(원본은 한도가 없다). 답에 적힌 파일이 먼저고, 남은 자리에 도구 결과의 이미지를 뒤에서부터 채운다.
//! - 같은 그림은 한 번만 보낸다. 답에 적힌 파일을 도구로 읽은 적이 있으면 도구 결과 쪽(줄여진 사본)은 보내지 않는다.
//! - 원본은 텔레그램 사진으로 보낼 수 없는 형식(WebP 등)을 JPEG로 바꿔 보낸다(원본 `sdk/bus/telegram-daemon.ts:473-501`). 여기서는 바꾸지 않고 파일로 보낸다.

use crate::image::sniff;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 한 턴에 보내는 파일 수 한도(디스코드 메시지 하나에 붙일 수 있는 수).
pub const MAX_FILES: usize = 10;
/// 한 턴에 보내는 파일 크기의 합 한도.
pub const MAX_TOTAL: u64 = 64 * 1024 * 1024;
/// 세션 파일에서 한 턴의 기록으로 읽는 양의 한도. 넘으면 뒤쪽만 읽는다.
const TURN_BYTES: u64 = 64 * 1024 * 1024;
/// 턴의 마지막 메시지가 세션 파일에 적히기를 기다리는 횟수와 간격.
const SETTLE_TRIES: usize = 5;
const SETTLE_PAUSE: Duration = Duration::from_millis(200);
const MIB: u64 = 1024 * 1024;
/// 세션 디렉터리마다 원본이 두는, 그 디렉터리가 어느 폴더의 것인지 적은 파일.
const SCOPE_FILE: &str = ".gjc-managed-session-scope.v2.json";
/// 세션 파일의 헤더 줄과 [`SCOPE_FILE`]을 읽는 한도.
const HEADER_BYTES: u64 = 64 * 1024;

/// 채팅 창으로 보낼 파일 하나.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub name: String,
    /// 내용의 형식. 이미지는 내용의 앞머리로 알아낸 것이고, 브리지가 만든 글 파일은 `text/plain; charset=utf-8`이다. 모르면 `None`.
    pub mime: Option<&'static str>,
    /// 파일에 붙일 설명(`![설명](경로)`의 설명).
    pub caption: Option<String>,
    pub bytes: Vec<u8>,
}

/// 답에 적힌, 보내기로 한 파일. 내용은 아직 읽지 않았다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// 심볼릭 링크를 다 따라간 실제 경로.
    pub path: PathBuf,
    pub name: String,
    pub caption: Option<String>,
    pub size: u64,
}

/// add-on이 띄우는 세션의 시스템 프롬프트에 덧붙이는 안내. `app`은 채팅 서비스 이름(`Discord`, `Telegram`)이다.
/// 셸 명령에 작은따옴표로 싸서 넣으므로 작은따옴표를 쓰지 않는다.
pub fn hint(app: &str, limit: u64) -> String {
    format!(
        "The user may be reading this conversation in a {app} chat through a bridge that forwards only your final reply of each turn. \
         To send the user an image or any other file, put a Markdown image reference to a file inside the working directory in that final reply, \
         for example ![chart](out/chart.png) or ![report](out/report.pdf). The bridge uploads each referenced file as an attachment \
         (up to {MAX_FILES} files per reply, {} MiB each). Files outside the working directory are not sent, so copy them in first. \
         Images returned by your tools (screenshots, images you read) are forwarded automatically, so do not reference those again.",
        limit / MIB
    )
}

/// 글 안의 `![설명](대상)` 하나. `start..end`는 글에서 차지하는 바이트 범위다.
#[derive(Debug, PartialEq, Eq)]
struct Embed {
    start: usize,
    end: usize,
    alt: String,
    target: String,
}

/// `from`부터 백틱이 정확히 `run`개 이어지는 곳.
fn closing_run(bytes: &[u8], from: usize, run: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes.get(i) != Some(&b'`') {
            i += 1;
            continue;
        }
        let length = bytes.get(i..)?.iter().take_while(|b| **b == b'`').count();
        if length == run {
            return Some(i);
        }
        i += length;
    }
    None
}

/// `line`의 `at`(`![`의 자리)에서 시작하는 표기를 읽는다. `(끝 자리, 설명, 대상)`.
fn parse_embed(line: &str, at: usize) -> Option<(usize, String, String)> {
    let bytes = line.as_bytes();
    let alt_start = at + 2;
    let (mut i, mut depth) = (alt_start, 0usize);
    let alt_end = loop {
        match bytes.get(i)? {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' if depth == 0 => break i,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    };
    if bytes.get(alt_end + 1) != Some(&b'(') {
        return None;
    }
    let target_start = alt_end + 2;
    let (mut i, mut depth, mut angled) = (target_start, 0usize, false);
    let target_end = loop {
        match bytes.get(i)? {
            b'\\' => i += 1,
            b'<' if i == target_start => angled = true,
            b'>' if angled => angled = false,
            b'(' if !angled => depth += 1,
            b')' if !angled && depth == 0 => break i,
            b')' if !angled => depth -= 1,
            _ => {}
        }
        i += 1;
    };
    Some((target_end + 1, line.get(alt_start..alt_end)?.to_string(), line.get(target_start..target_end)?.to_string()))
}

fn scan_line(line: &str, base: usize, out: &mut Vec<Embed>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while let Some(byte) = bytes.get(i) {
        match byte {
            b'`' => {
                let run = bytes.get(i..).map_or(1, |rest| rest.iter().take_while(|b| **b == b'`').count());
                // 닫는 백틱이 있으면 그 사이는 코드다.
                i = closing_run(bytes, i + run, run).map_or(i + run, |close| close + run);
            }
            b'\\' => i += 2,
            b'!' if bytes.get(i + 1) == Some(&b'[') => match parse_embed(line, i) {
                Some((end, alt, target)) => {
                    out.push(Embed { start: base + i, end: base + end, alt, target });
                    i = end;
                }
                None => i += 2,
            },
            _ => i += 1,
        }
    }
}

/// 코드 블록과 `` ` `` 밖에 있는 `![설명](대상)`을 글에 나온 차례로 찾는다.
fn embeds(text: &str) -> Vec<Embed> {
    let mut out = Vec::new();
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let marker = ["```", "~~~"].into_iter().find(|m| line.trim_start().starts_with(m));
        match (fence, marker) {
            (None, Some(open)) => fence = Some(open),
            (Some(open), Some(close)) if open == close => fence = None,
            (None, None) => scan_line(line, offset, &mut out),
            _ => {}
        }
        offset += line.len();
    }
    out
}

fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(byte) = bytes.get(i) {
        if *byte == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(*byte);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 표기의 대상이 이 장비의 파일 경로면 그 경로. 웹 주소 등은 `None`.
fn local_target(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // `<공백 있는 경로>`이거나, 경로 뒤에 `"제목"`이 붙어 있을 수 있다. 꺾쇠 없이 공백이 든 경로도 받는다(모델이 흔히 그렇게 쓴다).
    let path = match raw.strip_prefix('<') {
        Some(rest) => rest.split('>').next()?,
        None => [" \"", " '"].into_iter().filter_map(|title| raw.find(title)).min().map_or(raw, |cut| raw.get(..cut).unwrap_or(raw)).trim_end(),
    };
    if path.is_empty() || path.starts_with('#') || path.starts_with("//") {
        return None;
    }
    if let Some(rest) = path.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        return rest.starts_with('/').then(|| rest.to_string());
    }
    // `scheme:`으로 시작하면 이 장비의 파일이 아니다.
    if let Some((scheme, _)) = path.split_once(':') {
        let mut letters = scheme.chars();
        if scheme.len() >= 2 && letters.next().is_some_and(|c| c.is_ascii_alphabetic()) && letters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')) {
            return None;
        }
    }
    Some(path.to_string())
}

/// 대상에서 사람에게 보여 줄 파일 이름.
fn base_name(target: &str) -> String {
    let name = target.trim_end_matches('/').rsplit('/').next().unwrap_or(target);
    if name.is_empty() { target.to_string() } else { name.to_string() }
}

fn too_big(limit: u64) -> String {
    format!("{} MiB를 넘음", limit / MIB)
}

/// `target`이 `root`(작업 폴더) 안의 보낼 수 있는 파일이면 그 실제 경로와 크기. 아니면 이유.
/// 상대 경로는 `root`에서 시작한다. 그대로는 없고 `%20` 같은 표기가 있으면 풀어서 다시 찾는다.
pub fn resolve(root: &Path, target: &str, limit: u64) -> Result<(PathBuf, u64), String> {
    let root = std::fs::canonicalize(root).map_err(|_| "작업 폴더를 알 수 없음".to_string())?;
    let expand = |target: &str| match (target.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => root.join(target),
    };
    let decoded = percent_decoded(target).filter(|d| d != target);
    let real = [Some(target.to_string()), decoded].into_iter().flatten().find_map(|t| std::fs::canonicalize(expand(&t)).ok()).ok_or("파일 없음")?;
    if real == root || !real.starts_with(&root) {
        return Err("작업 폴더 밖의 파일".into());
    }
    let meta = std::fs::metadata(&real).map_err(|_| "파일 없음".to_string())?;
    if !meta.is_file() {
        return Err("일반 파일이 아님".into());
    }
    match meta.len() {
        0 => Err("빈 파일".into()),
        size if size > limit => Err(too_big(limit)),
        size => Ok((real, size)),
    }
}

/// 답의 글에서 보낼 파일을 찾아 `planned`에 더하고, 표기를 `[첨부: 이름]`(못 보내면 `[첨부 실패: 이름 (이유)]`)으로 바꾼 글을 돌려준다.
/// 파일 내용은 읽지 않는다([`load`]). 이미 `planned`에 있는 파일은 다시 더하지 않는다.
pub fn plan(text: &str, root: &Path, limit: u64, planned: &mut Vec<Reference>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for embed in embeds(text) {
        let Some(target) = local_target(&embed.target) else { continue };
        let name = base_name(&target);
        let total: u64 = planned.iter().map(|r| r.size).sum();
        let verdict = match resolve(root, &target, limit) {
            Ok((path, _)) if planned.iter().any(|r| r.path == path) => Ok(None),
            Ok(_) if planned.len() >= MAX_FILES => Err(format!("한 번에 {MAX_FILES}개까지")),
            Ok((_, size)) if total + size > MAX_TOTAL => Err(format!("한 번에 합쳐서 {} MiB까지", MAX_TOTAL / MIB)),
            Ok((path, size)) => Ok(Some((path, size))),
            Err(why) => Err(why),
        };
        out.push_str(text.get(copied..embed.start).unwrap_or_default());
        copied = embed.end;
        match verdict {
            Ok(added) => {
                if let Some((path, size)) = added {
                    let alt = embed.alt.trim();
                    let caption = (!alt.is_empty() && alt != name).then(|| alt.to_string());
                    planned.push(Reference { path, name: name.clone(), caption, size });
                }
                out.push_str(&format!("[첨부: {name}]"));
            }
            Err(why) => out.push_str(&format!("[첨부 실패: {name} ({why})]")),
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

fn read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("열지 못함 ({})", e.kind()))?;
    let mut bytes = Vec::new();
    // 한도보다 1바이트 더 읽어 보고 넘었는지 안다.
    file.take(limit + 1).read_to_end(&mut bytes).map_err(|e| format!("읽지 못함 ({})", e.kind()))?;
    match bytes.len() as u64 {
        0 => Err("빈 파일".into()),
        size if size > limit => Err(too_big(limit)),
        _ => Ok(bytes),
    }
}

/// 보내기로 한 파일의 내용을 읽는다. 못 읽은 것은 `이름 (이유)`로 돌려준다.
/// 정한 뒤에 파일이 다른 곳을 가리키게 바뀌었으면(실제 경로가 달라졌으면) 보내지 않는다.
pub fn load(planned: Vec<Reference>, limit: u64) -> (Vec<Outgoing>, Vec<String>) {
    let (mut files, mut failed) = (Vec::new(), Vec::new());
    for reference in planned {
        let unchanged = std::fs::canonicalize(&reference.path).is_ok_and(|now| now == reference.path);
        let read = if unchanged { read_capped(&reference.path, limit) } else { Err("파일이 바뀜".to_string()) };
        match read {
            Ok(bytes) => files.push(Outgoing { name: reference.name, mime: sniff(&bytes), caption: reference.caption, bytes }),
            Err(why) => failed.push(format!("{} ({why})", reference.name)),
        }
    }
    (files, failed)
}

/// 세션의 기록 파일. `<세션 폴더>/<시각>_<세션 id>.jsonl`(원본 `session/session-manager.ts`의 파일 이름 규칙). 아직 만들어지지 않았으면 `None`.
///
/// 먼저 `cwd`의 세션 폴더에서 찾고, 없으면 저장소 전체에서 찾는다. 세션을 다른 폴더로 옮기면(TUI `/move`, 모델의 `move_session`,
/// SDK `session.cwd.move`) 세션 파일은 그 폴더의 세션 폴더로 옮겨 가지만 endpoint 파일은 띄운 폴더에 남는다
/// (실측 `appclone/bench/host-move-original.txt`). 그래서 붙어 있는 세션의 파일이 이 add-on이 보는 폴더 밖에 있을 수 있다.
pub fn session_file(paths: &gjc_session::Paths, cwd: &Path, session_id: &str) -> Option<PathBuf> {
    let suffix = format!("_{session_id}.jsonl");
    let within = |dir: PathBuf| {
        let entries = std::fs::read_dir(dir).ok()?;
        entries.flatten().map(|e| e.path()).find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&suffix)))
    };
    std::iter::once(paths.session_dir(cwd)).chain(paths.legacy_session_dirs(cwd)).find_map(within).or_else(|| {
        let folders = std::fs::read_dir(paths.sessions_root()).ok()?;
        folders.flatten().map(|e| e.path()).filter(|p| p.is_dir()).find_map(within)
    })
}

/// 세션 `session_id`를 돌리고 있는 호스트의 endpoint가 있는 폴더(그 세션을 띄운 폴더). 돌고 있지 않거나 찾지 못하면 `None`.
///
/// endpoint 파일은 띄운 폴더에만 있어 세션 id만으로는 어디서 도는지 알 수 없다. 그래서 세션이 있었던 폴더를 모두 살핀다:
/// 원본은 세션 디렉터리마다 그 폴더의 경로를 `.gjc-managed-session-scope.v2.json`의 `canonicalPath`에 적어 둔다
/// (observed, 0.20.0 릴리스가 종단 시험의 격리 HOME에 쓴 것. 세션이 다른 폴더로 옮겨 가 비어도 디렉터리와 이 파일은 남는다).
/// 세션을 한 번도 저장한 적 없는 폴더에서 띄운 세션은 찾지 못한다.
pub fn hosted_in(paths: &gjc_session::Paths, session_id: &str) -> Option<PathBuf> {
    let folders = std::fs::read_dir(paths.sessions_root()).ok()?;
    folders.flatten().find_map(|entry| {
        let scope = std::fs::File::open(entry.path().join(SCOPE_FILE)).ok()?;
        let scope: Value = serde_json::from_reader(scope.take(HEADER_BYTES)).ok()?;
        let folder = PathBuf::from(scope.get("canonicalPath")?.as_str()?);
        crate::host::live_endpoints(&folder).iter().any(|e| e.session_id == session_id).then_some(folder)
    })
}

/// 세션이 지금 일하는 폴더: 세션 파일 첫 줄(헤더)의 `cwd`. 세션을 옮기면 원본이 이 값을 고쳐 쓴다(실측, 위와 같은 파일).
/// 헤더를 읽지 못하거나 그 폴더가 지금 없으면 `None`.
pub fn session_folder(file: &Path) -> Option<PathBuf> {
    let mut line = String::new();
    BufReader::new(std::fs::File::open(file).ok()?.take(HEADER_BYTES)).read_line(&mut line).ok()?;
    let header: Value = serde_json::from_str(&line).ok()?;
    let folder = std::fs::canonicalize(header.get("cwd")?.as_str()?).ok()?;
    folder.is_dir().then_some(folder)
}

/// 끝난 턴의 기록이 있는 곳.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnLog {
    /// 세션 파일.
    pub file: PathBuf,
    /// 턴이 시작됐을 때의 세션 파일 크기. 이 뒤에 덧붙은 줄이 이 턴의 기록이다.
    pub from: u64,
    /// `blob:sha256:<해시>`의 내용이 있는 폴더.
    pub blobs: PathBuf,
}

/// [`tool_images`]의 결과.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub files: Vec<Outgoing>,
    /// 자리가 없어 보내지 않은(앞쪽) 이미지 수.
    pub dropped: usize,
    /// 읽지 못한 이미지: `이름 (이유)`.
    pub failed: Vec<String>,
}

/// 세션 파일에서 `from` 뒤의 메시지 줄을 읽는다. 파일이 아직 없으면 빈 목록.
fn messages_since(log: &TurnLog) -> Result<Vec<Value>, String> {
    recent_messages(log, TURN_BYTES)
}

/// 세션 파일에서 `from` 뒤의 메시지 줄을 읽되 끝에서 `cap`바이트까지만 본다. 파일이 아직 없으면 빈 목록.
pub fn recent_messages(log: &TurnLog, cap: u64) -> Result<Vec<Value>, String> {
    let mut file = match std::fs::File::open(&log.file) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("세션 파일을 열지 못함 ({})", e.kind())),
    };
    let size = file.metadata().map_err(|e| format!("세션 파일을 읽지 못함 ({})", e.kind()))?.len();
    if size < log.from {
        return Err("세션 파일이 턴 도중에 다시 쓰였음".into());
    }
    let start = log.from.max(size.saturating_sub(cap));
    file.seek(SeekFrom::Start(start)).map_err(|e| format!("세션 파일을 읽지 못함 ({})", e.kind()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| format!("세션 파일을 읽지 못함 ({})", e.kind()))?;
    // 줄 가운데에서 읽기 시작했거나 아직 다 적히지 않은 줄은 JSON으로 읽히지 않아 저절로 빠진다.
    Ok(String::from_utf8_lossy(&bytes).lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter_map(|mut entry| entry.get_mut("message").map(Value::take)).collect())
}

fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

/// 이미지 블록 하나: 같은 그림인지 견줄 값, 내용(아직 못 읽었으면 이유), 적혀 있던 형식, 도구가 읽은 파일의 이름.
struct Candidate {
    key: String,
    bytes: Result<Vec<u8>, String>,
    declared: String,
    stem: Option<String>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn candidate(block: &Value, stem: Option<String>, blobs: &Path, limit: u64) -> Option<Candidate> {
    if block.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let data = block.get("data").and_then(Value::as_str)?;
    let declared = block.get("mimeType").and_then(Value::as_str)?.to_string();
    let (key, bytes) = match data.strip_prefix("blob:sha256:") {
        // 해시는 파일 이름으로 쓰이므로 모양을 확인한다.
        Some(hash) if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => (hash.to_string(), read_capped(&blobs.join(hash), limit)),
        Some(_) => return None,
        None => {
            let bytes = STANDARD.decode(data).ok()?;
            (hex(&Sha256::digest(&bytes)), if bytes.len() as u64 > limit { Err(too_big(limit)) } else { Ok(bytes) })
        }
    };
    Some(Candidate { key, bytes, declared, stem })
}

fn extension(mime: Option<&str>, declared: &str) -> String {
    match mime {
        Some("image/png") => "png".into(),
        Some("image/jpeg") => "jpg".into(),
        Some("image/gif") => "gif".into(),
        Some("image/webp") => "webp".into(),
        // 모르는 형식: 적혀 있던 형식의 뒷부분에서 글자와 숫자만 쓴다(`image/svg+xml` → `svg`).
        _ => {
            let sub: String = declared.rsplit('/').next().unwrap_or_default().chars().take_while(char::is_ascii_alphanumeric).collect();
            if sub.is_empty() { "bin".into() } else { sub.to_ascii_lowercase() }
        }
    }
}

/// 끝난 턴에서 도구가 돌려준 이미지. `exclude`의 파일을 읽은 것은 빼고, 같은 그림은 한 번만, 뒤에서부터 `room`개까지 고른다.
/// 턴의 마지막 메시지가 아직 세션 파일에 적히지 않았으면 잠깐 기다린다.
pub fn tool_images(log: &TurnLog, exclude: &[PathBuf], room: usize, limit: u64) -> Result<Found, String> {
    let mut messages = messages_since(log)?;
    for _ in 0..SETTLE_TRIES {
        if messages.last().and_then(role) == Some("assistant") {
            break;
        }
        std::thread::sleep(SETTLE_PAUSE);
        messages = messages_since(log)?;
    }
    // 뺄 것도 같은 그림인지 견줄 수 있게 함께 모은다(앞의 값이 참이면 뺀다).
    let mut candidates: Vec<(bool, Candidate)> = Vec::new();
    for message in messages.iter().filter(|m| matches!(role(m), Some("toolResult" | "assistant"))) {
        // 도구가 파일을 읽어 돌려준 이미지면 그 파일의 경로가 적혀 있다.
        let source = message.pointer("/details/meta/source").filter(|s| s.get("type").and_then(Value::as_str) == Some("path")).and_then(|s| s.get("value")).and_then(Value::as_str).map(PathBuf::from);
        let excluded = source.as_ref().and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|real| exclude.contains(&real));
        let stem = source.as_ref().and_then(|p| p.file_stem()).map(|s| crate::files::safe_name(&s.to_string_lossy()));
        for block in message.get("content").and_then(Value::as_array).into_iter().flatten() {
            if let Some(found) = candidate(block, stem.clone(), &log.blobs, limit).filter(|c| candidates.iter().all(|(_, seen)| seen.key != c.key)) {
                candidates.push((excluded, found));
            }
        }
    }
    let candidates: Vec<Candidate> = candidates.into_iter().filter(|(excluded, _)| !excluded).map(|(_, kept)| kept).collect();
    let dropped = candidates.len().saturating_sub(room);
    let mut out = Found { dropped, ..Found::default() };
    for (index, picked) in candidates.into_iter().enumerate().skip(dropped) {
        let label = picked.stem.unwrap_or_else(|| format!("image-{}", index + 1));
        match picked.bytes {
            Ok(bytes) => {
                let mime = sniff(&bytes);
                out.files.push(Outgoing { name: format!("{label}.{}", extension(mime, &picked.declared)), mime, caption: None, bytes });
            }
            Err(why) => out.failed.push(format!("{label} ({why})")),
        }
    }
    Ok(out)
}

/// 한 메시지에 같은 이름의 파일이 둘 이상이면 뒤의 것 앞에 차례를 붙인다(`2-이름`).
pub fn unique_names(files: &mut [Outgoing]) {
    let mut seen: Vec<String> = Vec::new();
    for file in files {
        if seen.contains(&file.name) {
            let mut n = 2;
            while seen.contains(&format!("{n}-{}", file.name)) {
                n += 1;
            }
            file.name = format!("{n}-{}", file.name);
        }
        seen.push(file.name.clone());
    }
}

/// 한 메시지에 담을 수 있게 나눈다: 묶음마다 `count`개, 합쳐서 `bytes`까지. 한도보다 큰 파일도 혼자서는 한 묶음이 된다.
pub fn batches(files: Vec<Outgoing>, count: usize, bytes: u64) -> Vec<Vec<Outgoing>> {
    let mut out: Vec<Vec<Outgoing>> = Vec::new();
    let mut used = 0u64;
    for file in files {
        let size = file.bytes.len() as u64;
        match out.last_mut() {
            Some(batch) if batch.len() < count && used + size <= bytes => {
                batch.push(file);
                used += size;
            }
            _ => {
                out.push(vec![file]);
                used = size;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-test";

    /// 시험마다 따로 쓰는 빈 폴더(실제 경로).
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-outgoing-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    fn found(text: &str) -> Vec<(String, String)> {
        embeds(text).into_iter().map(|e| (e.alt, e.target)).collect()
    }

    #[test]
    fn 글에서_이미지_표기를_찾는다() {
        assert_eq!(found("결과: ![차트](out/chart.png) 와 ![](b.pdf)"), [("차트".to_string(), "out/chart.png".to_string()), (String::new(), "b.pdf".to_string())]);
        assert_eq!(found("![a [b]](x (1).png)"), [("a [b]".to_string(), "x (1).png".to_string())], "괄호가 짝이 맞으면 안쪽 것은 경로의 일부다");
        assert_eq!(found("![a](<공백 있는 (경로.png>)"), [("a".to_string(), "<공백 있는 (경로.png>".to_string())]);
        assert_eq!(found("[링크](a.png) !느낌표 ![닫히지 않음](a.png"), []);
        let e = &embeds("가 ![a](b)")[0];
        assert_eq!((e.start, e.end), (4, 11), "범위는 바이트로 센다");
    }

    #[test]
    fn 코드_안의_표기는_건드리지_않는다() {
        assert_eq!(found("`![a](b.png)` 와 ``![c](d.png) ` `` 그리고 ![e](f.png)"), [("e".to_string(), "f.png".to_string())]);
        assert_eq!(found("```md\n![a](b.png)\n```\n![c](d.png)\n~~~\n![e](f.png)\n```\n~~~\n"), [("c".to_string(), "d.png".to_string())], "다른 울타리로는 닫히지 않는다");
        assert_eq!(found("\\![a](b.png) ![c](d.png)").len(), 1, "역슬래시로 막은 것은 표기가 아니다");
        assert_eq!(found("닫히지 않은 ` 백틱 뒤의 ![a](b.png)").len(), 1);
    }

    #[test]
    fn 이_장비의_경로만_대상으로_본다() {
        assert_eq!(local_target("out/a.png"), Some("out/a.png".into()));
        assert_eq!(local_target(" ./a.png \"제목\" "), Some("./a.png".into()));
        assert_eq!(local_target("<내 그림.png>"), Some("내 그림.png".into()));
        assert_eq!(local_target("내 그림 (1).png 'x'"), Some("내 그림 (1).png".into()));
        assert_eq!(local_target("file:///tmp/a.png"), Some("/tmp/a.png".into()));
        assert_eq!(local_target("file://localhost/tmp/a.png"), Some("/tmp/a.png".into()));
        for remote in ["https://a.b/c.png", "http://a/b", "data:image/png;base64,AAAA", "attachment://a.png", "//cdn/a.png", "#top", "", "file://다른장비/a.png"] {
            assert_eq!(local_target(remote), None, "{remote}");
        }
        assert_eq!(local_target("C:/a.png"), Some("C:/a.png".into()), "한 글자 뒤의 쌍점은 주소 형식이 아니다");
    }

    #[test]
    fn 작업_폴더_안의_일반_파일만_보낸다() {
        let root = scratch("resolve");
        let outside = scratch("resolve-outside");
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out/a.png"), PNG).unwrap();
        std::fs::write(root.join("내 파일.txt"), "x").unwrap();
        std::fs::write(root.join("빈것"), "").unwrap();
        std::fs::write(outside.join("secret"), "x").unwrap();
        symlink(outside.join("secret"), root.join("link")).unwrap();
        symlink(root.join("out/a.png"), root.join("inner-link")).unwrap();

        assert_eq!(resolve(&root, "out/a.png", 100), Ok((root.join("out/a.png"), PNG.len() as u64)));
        assert_eq!(resolve(&root, root.join("out/a.png").to_str().unwrap(), 100), Ok((root.join("out/a.png"), PNG.len() as u64)), "절대 경로도 된다");
        assert_eq!(resolve(&root, "out/../out/./a.png", 100).map(|r| r.0), Ok(root.join("out/a.png")));
        assert_eq!(resolve(&root, "inner-link", 100).map(|r| r.0), Ok(root.join("out/a.png")), "안을 가리키는 링크는 된다");
        assert_eq!(resolve(&root, "%EB%82%B4%20%ED%8C%8C%EC%9D%BC.txt", 100).map(|r| r.0), Ok(root.join("내 파일.txt")), "주소 표기로 적힌 이름");
        for (target, why) in [("없음.png", "파일 없음"), ("link", "작업 폴더 밖의 파일"), ("../", "작업 폴더 밖의 파일"), (".", "작업 폴더 밖의 파일"), ("/etc/passwd", "작업 폴더 밖의 파일"), ("out", "일반 파일이 아님"), ("빈것", "빈 파일")] {
            assert_eq!(resolve(&root, target, 100), Err(why.to_string()), "{target}");
        }
        assert_eq!(resolve(&root, outside.join("secret").to_str().unwrap(), 100), Err("작업 폴더 밖의 파일".into()));
                std::fs::write(root.join("big"), vec![0u8; 2 * MIB as usize + 1]).unwrap();
        assert_eq!(resolve(&root, "big", 2 * MIB), Err("2 MiB를 넘음".into()));
    }

    #[test]
    fn 답의_표기를_첨부로_바꾼다() {
        let root = scratch("plan");
        std::fs::write(root.join("a.png"), PNG).unwrap();
        std::fs::write(root.join("r.pdf"), "pdf").unwrap();
        let mut planned = Vec::new();
        let text = "그렸습니다 ![매출 차트](a.png)\n보고서: ![r.pdf](r.pdf) 다시 ![같은 것](./a.png)\n웹: ![배지](https://a.b/c.svg) 없음: ![x](no.png)\n`![코드](a.png)`";
        let shown = plan(text, &root, 100, &mut planned);
        assert_eq!(shown, "그렸습니다 [첨부: a.png]\n보고서: [첨부: r.pdf] 다시 [첨부: a.png]\n웹: ![배지](https://a.b/c.svg) 없음: [첨부 실패: no.png (파일 없음)]\n`![코드](a.png)`");
        assert_eq!(planned, [Reference { path: root.join("a.png"), name: "a.png".into(), caption: Some("매출 차트".into()), size: PNG.len() as u64 }, Reference { path: root.join("r.pdf"), name: "r.pdf".into(), caption: None, size: 3 }]);
        // 이어지는 답에서 같은 파일을 또 적어도 한 번만 보낸다.
        assert_eq!(plan("![](a.png)", &root, 100, &mut planned), "[첨부: a.png]");
        assert_eq!(planned.len(), 2);
        assert_eq!(plan("표기 없는 글", &root, 100, &mut planned), "표기 없는 글");
    }

    #[test]
    fn 한_번에_보내는_수를_넘으면_알린다() {
        let root = scratch("plan-many");
        let text: String = (0..MAX_FILES + 1)
            .map(|i| {
                std::fs::write(root.join(format!("{i}.txt")), "x").unwrap();
                format!("![]({i}.txt) ")
            })
            .collect();
        let mut planned = Vec::new();
        let shown = plan(&text, &root, 100, &mut planned);
        assert_eq!(planned.len(), MAX_FILES);
        assert!(shown.ends_with("[첨부: 9.txt] [첨부 실패: 10.txt (한 번에 10개까지)] "), "{shown}");
    }

    #[test]
    fn 정한_파일의_내용을_읽는다() {
        let root = scratch("load");
        std::fs::write(root.join("a.png"), PNG).unwrap();
        std::fs::write(root.join("b.txt"), "글").unwrap();
        std::fs::write(root.join("c.txt"), "곧 사라짐").unwrap();
        std::fs::write(root.join("d.txt"), "곧 커짐").unwrap();
        let mut planned = Vec::new();
        plan("![그림](a.png) ![](b.txt) ![](c.txt) ![](d.txt)", &root, 20, &mut planned);
        std::fs::remove_file(root.join("c.txt")).unwrap();
        std::fs::write(root.join("d.txt"), vec![b'x'; 21]).unwrap();
        let (files, failed) = load(planned, 20);
        assert_eq!(files, [Outgoing { name: "a.png".into(), mime: Some("image/png"), caption: Some("그림".into()), bytes: PNG.to_vec() }, Outgoing { name: "b.txt".into(), mime: None, caption: None, bytes: "글".into() }]);
        assert_eq!(failed, ["c.txt (파일이 바뀜)", "d.txt (0 MiB를 넘음)"]);
    }

    fn entry(message: Value) -> String {
        format!("{}\n", json!({"type": "message", "id": "x", "message": message}))
    }

    /// 세션 파일과 blob 폴더를 꾸민다. 앞의 턴에는 이미지가 하나 있다. `turn`은 만든 폴더를 받아 이번 턴의 메시지를 돌려준다.
    fn session(name: &str, turn: impl FnOnce(&Path) -> Vec<Value>) -> (TurnLog, PathBuf) {
        let dir = scratch(name);
        let blobs = dir.join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        let turn = turn(&dir);
        let before = entry(json!({"role": "toolResult", "content": [{"type": "image", "data": STANDARD.encode(b"\x89PNG\r\n\x1a\n-old"), "mimeType": "image/png"}]}));
        let mut text = format!("{}\n{before}", json!({"type": "session", "id": "s"}));
        let from = text.len() as u64;
        for message in turn {
            text.push_str(&entry(message));
        }
        let file = dir.join("session.jsonl");
        std::fs::write(&file, text).unwrap();
        (TurnLog { file, from, blobs }, dir)
    }

    fn blob(blobs: &Path, bytes: &[u8]) -> String {
        let hash = hex(&Sha256::digest(bytes));
        std::fs::write(blobs.join(&hash), bytes).unwrap();
        format!("blob:sha256:{hash}")
    }

    fn done() -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": "끝"}]})
    }

    #[test]
    fn 이번_턴의_도구_결과_이미지를_찾는다() {
        let jpeg = b"\xff\xd8\xff-jpeg";
        let (log, dir) = session("images", |dir| {
            let reference = blob(&dir.join("blobs"), jpeg);
            let shot = dir.join("화면 캡처.png");
            std::fs::write(&shot, PNG).unwrap();
            vec![
            json!({"role": "user", "content": [{"type": "text", "text": "봐 줘"}, {"type": "image", "data": STANDARD.encode(b"\x89PNG\r\n\x1a\n-user"), "mimeType": "image/png"}]}),
            json!({"role": "toolResult", "toolName": "read", "content": [{"type": "text", "text": "Read image file [image/jpeg]"}, {"type": "image", "data": reference, "mimeType": "image/jpeg"}], "details": {"meta": {"source": {"type": "path", "value": shot}}}}),
            json!({"role": "toolResult", "toolName": "browser", "content": [{"type": "image", "data": STANDARD.encode(PNG), "mimeType": "image/png"}, {"type": "image", "data": reference, "mimeType": "image/jpeg"}]}),
            json!({"role": "toolResult", "content": [{"type": "image", "data": "blob:sha256:../../etc/passwd", "mimeType": "image/png"}, {"type": "image", "data": STANDARD.encode(b"<svg/>"), "mimeType": "image/svg+xml"}]}),
            done(),
            ]
        });
        let shot = dir.join("화면 캡처.png");
        let all = tool_images(&log, &[], MAX_FILES, 100).unwrap();
        let names: Vec<(&str, Option<&str>)> = all.files.iter().map(|f| (f.name.as_str(), f.mime)).collect();
        assert_eq!(names, [("화면_캡처.jpg", Some("image/jpeg")), ("image-2.png", Some("image/png")), ("image-3.svg", None)], "앞 턴과 user 메시지의 이미지, 같은 그림, 이상한 blob 표기는 뺀다");
        assert_eq!(all.files[0].bytes, jpeg);
        assert_eq!((all.dropped, all.failed.len()), (0, 0));

        // 자리가 모자라면 뒤의 것을 고른다.
        let last = tool_images(&log, &[], 2, 100).unwrap();
        assert_eq!(last.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["image-2.png", "image-3.svg"]);
        assert_eq!(last.dropped, 1);

        // 답에 적어 보낸 파일을 읽은 것은 뺀다.
        let without = tool_images(&log, &[std::fs::canonicalize(&shot).unwrap()], MAX_FILES, 100).unwrap();
        assert_eq!(without.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["image-1.png", "image-2.svg"]);
    }

    #[test]
    fn 읽지_못한_이미지는_이유를_돌려준다() {
        let missing = format!("blob:sha256:{}", "0".repeat(64));
        let (log, _) = session("images-bad", |_| vec![json!({"role": "toolResult", "content": [{"type": "image", "data": missing, "mimeType": "image/png"}, {"type": "image", "data": STANDARD.encode(vec![b'x'; 200]), "mimeType": "image/png"}]}), done()]);
        let got = tool_images(&log, &[], MAX_FILES, 100).unwrap();
        assert_eq!(got.files, []);
        assert_eq!(got.failed, ["image-1 (열지 못함 (entity not found))", "image-2 (0 MiB를 넘음)"]);
    }

    #[test]
    fn 세션_파일이_없거나_줄었으면() {
        let (mut log, dir) = session("images-gone", |_| vec![done()]);
        log.from += 10_000;
        assert_eq!(tool_images(&log, &[], MAX_FILES, 100), Err("세션 파일이 턴 도중에 다시 쓰였음".into()));
        log.file = dir.join("없음.jsonl");
        assert_eq!(tool_images(&log, &[], MAX_FILES, 100), Ok(Found::default()), "아직 아무것도 적히지 않은 새 세션");
    }

    #[test]
    fn 세션_폴더에서_세션_파일을_찾는다() {
        let home = scratch("session-file");
        let paths = gjc_session::Paths::with_agent_dir(home.join("agent"));
        let cwd = home.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        assert_eq!(session_file(&paths, &cwd, "abc"), None);
        let dir = paths.session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("2026-01-01T00-00-00-000Z_xabc.jsonl"), "").unwrap();
        std::fs::write(dir.join("2026-01-01T00-00-00-000Z_abc.jsonl"), "").unwrap();
        assert_eq!(session_file(&paths, &cwd, "abc"), Some(dir.join("2026-01-01T00-00-00-000Z_abc.jsonl")));
    }

    #[test]
    fn 이름이_겹치면_차례를_붙이고_한도에_맞춰_묶는다() {
        let file = |name: &str, size: usize| Outgoing { name: name.into(), mime: None, caption: None, bytes: vec![0; size] };
        let mut files = vec![file("a.png", 1), file("a.png", 1), file("2-a.png", 1), file("a.png", 1)];
        unique_names(&mut files);
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["a.png", "2-a.png", "2-2-a.png", "3-a.png"]);

        let sizes = |batches: Vec<Vec<Outgoing>>| batches.iter().map(|b| b.iter().map(|f| f.bytes.len()).collect::<Vec<_>>()).collect::<Vec<_>>();
        assert_eq!(sizes(batches(vec![file("a", 4), file("b", 4), file("c", 4), file("d", 20), file("e", 1)], 10, 10)), [vec![4, 4], vec![4], vec![20], vec![1]]);
        assert_eq!(sizes(batches(vec![file("a", 1), file("b", 1), file("c", 1)], 2, 10)), [vec![1, 1], vec![1]]);
        assert!(batches(Vec::new(), 2, 10).is_empty());
    }

    #[test]
    fn 안내_글은_셸의_작은따옴표_안에_넣을_수_있다() {
        let text = hint("Discord", 20 * MIB);
        assert!(!text.contains('\'') && !text.contains('\n'));
        assert!(text.contains("Discord") && text.contains("20 MiB each") && text.contains("up to 10 files"));
    }
}
