//! 프롬프트의 `@경로` 파일 멘션 자동 첨부(원본 `packages/coding-agent/src/utils/file-mentions.ts`).
//!
//! 사용자 프롬프트에서 `@path` 멘션을 추출해(`extract_file_mentions`) 파일 본문을 담은
//! `fileMention` 메시지 JSON(`generate`)을 만들고, 모델에 보낼 때는 `convertToLlm`처럼
//! `<system-reminder>` 안 `<file path=…>` 블록으로 바꾼 사용자 메시지(`to_llm_message`)로 변환한다.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::Path;
use std::sync::LazyLock;
use std::time::SystemTime;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};

use gjc_core::dirtree::format_age;
use gjc_core::{ImageContent, Message, UserContent, UserContentBlock, UserMessage, now_ms};

use crate::hashline::format_hash_line;
use crate::path::resolve_read_path;
use crate::prompt_text::escape_prompt_metadata;
use crate::trunc::{self, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncationResult};
use crate::truncate::format_bytes;

/// 원본 `DEFAULT_FILE_MENTION_INLINE_BYTES`(읽기 도구의 10 KiB 짧은 영수증과 같은 상한).
pub const DEFAULT_FILE_MENTION_INLINE_BYTES: usize = 10 * 1024;
/// 원본 `DEFAULT_DIR_LIMIT`.
const DEFAULT_DIR_LIMIT: usize = 500;
/// 원본 `MIN_FUZZY_QUERY_LENGTH`.
const MIN_FUZZY_QUERY_LENGTH: usize = 5;
/// 원본 `MAX_RESOLUTION_CANDIDATES`.
const MAX_RESOLUTION_CANDIDATES: usize = 20_000;
/// 원본 `MAX_AUTO_READ_TEXT_BYTES`: 이 이상이면 자동 읽기를 건너뛰고 경로만 싣는다.
const MAX_AUTO_READ_TEXT_BYTES: u64 = 5 * 1024 * 1024;
/// 원본 `MAX_AUTO_READ_IMAGE_BYTES`.
const MAX_AUTO_READ_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

static FILE_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@([^\s@\u{feff}\u{85}]+)").unwrap());
static PATH_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/._\-\s]+").unwrap());
/// 원본 `LEADING_PUNCTUATION_REGEX`의 문자 집합.
const LEADING_PUNCT: &[char] = &['`', '"', '\'', '(', '[', '{', '<'];
/// 원본 `TRAILING_PUNCTUATION_REGEX`의 문자 집합.
const TRAILING_PUNCT: &[char] = &[')', ']', '}', '>', '.', ',', ';', ':', '!', '?', '"', '\'', '`'];
/// 원본 `MENTION_BOUNDARY_REGEX`의 문자 집합(공백은 [`is_js_whitespace`]로 본다).
const MENTION_BOUNDARY: &[char] = &['(', '[', '{', '<', '"', '\'', '`'];

/// JS `\s`의 문자 집합(Rust `is_whitespace`보다 넓다: U+FEFF 포함, U+0085 제외).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
            | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// JS `String.prototype.trim`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// 원본 `isMentionBoundary`.
fn is_mention_boundary(text: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let Some(prev) = text.get(..index).and_then(|s| s.chars().last()) else { return false };
    is_js_whitespace(prev) || MENTION_BOUNDARY.contains(&prev)
}

/// 원본 `sanitizeMentionPath`: 양끝 공백과 구두점을 벗겨낸다.
fn sanitize_mention_path(raw: &str) -> Option<String> {
    let cleaned = js_trim(raw).trim_start_matches(LEADING_PUNCT).trim_end_matches(TRAILING_PUNCT);
    let cleaned = js_trim(cleaned);
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// 원본 `extractFileMentions`: `extract_file_mentions`은 등장 차례대로 한 번씩만 낸다.
pub fn extract_file_mentions(text: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    for m in FILE_MENTION_RE.captures_iter(text) {
        let whole = m.get(0).unwrap();
        if !is_mention_boundary(text, whole.start()) {
            continue;
        }
        if let Some(cleaned) = sanitize_mention_path(m.get(1).unwrap().as_str()) {
            mentions.push(cleaned);
        }
    }
    // 원본 `[...new Set(mentions)]`: 같은 철자는 첫 위치만 남긴다.
    let mut seen = HashSet::new();
    mentions.retain(|m| seen.insert(m.clone()));
    mentions
}

/// 원본 `normalizeMentionQuery`.
fn normalize_mention_query(query: &str) -> String {
    PATH_SEPARATOR_RE.replace_all(&query.to_lowercase(), "").into_owned()
}

/// 원본 `MentionCandidate`.
struct MentionCandidate {
    path: String,
    path_lower: String,
    normalized_path: String,
    segments: Vec<Vec<u16>>,
}

/// 원본 `listMentionCandidates`: glob `**/*`(숨김 포함·gitignore 존중·node_modules 포함, 최대 2만)의 상대 경로.
/// 파일과 디렉터리가 모두 후보다(원본은 `fileType` 필터를 두지 않는다).
fn list_mention_candidates(cwd: &Path) -> Vec<MentionCandidate> {
    let mut entries = Vec::new();
    let mut wb = ignore::WalkBuilder::new(cwd);
    wb.hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    for entry in wb.build().flatten() {
        if entry.depth() == 0 || entries.len() >= MAX_RESOLUTION_CANDIDATES {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(cwd) else { continue };
        let path = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        if !path.is_empty() {
            entries.push(path);
        }
    }
    entries.sort_by_key(|a| a.to_lowercase());
    let mut candidates = Vec::with_capacity(entries.len());
    for path in entries {
        let path_lower = path.to_lowercase();
        let normalized_path = normalize_mention_query(&path);
        if normalized_path.is_empty() {
            continue;
        }
        let segments = PATH_SEPARATOR_RE.split(&path_lower).filter(|s| !s.is_empty()).map(|s| s.encode_utf16().collect()).collect();
        candidates.push(MentionCandidate { path, path_lower, normalized_path, segments });
    }
    candidates
}

/// 원본 `matchesSegmentPrefixes`: 질의를 차례대로 경로 조각들의 앞부분으로 쓸 수 있으면 참
/// (조각은 건너뛸 수 있다). 질의·조각은 UTF-16 단위 비교다.
fn matches_segment_prefixes(query: &[u16], segments: &[Vec<u16>]) -> bool {
    fn visit(query: &[u16], segments: &[Vec<u16>], seg_idx: usize, q_idx: usize, failed: &mut HashSet<usize>) -> bool {
        if q_idx == query.len() {
            return true;
        }
        if seg_idx == segments.len() {
            return false;
        }
        let key = seg_idx * (query.len() + 1) + q_idx;
        if failed.contains(&key) {
            return false;
        }
        let segment = &segments[seg_idx];
        for taken in 1..=segment.len().min(query.len() - q_idx) {
            if segment[taken - 1] != query[q_idx + taken - 1] {
                break;
            }
            if visit(query, segments, seg_idx + 1, q_idx + taken, failed) {
                return true;
            }
        }
        if visit(query, segments, seg_idx + 1, q_idx, failed) {
            return true;
        }
        failed.insert(key);
        false
    }
    visit(query, segments, 0, 0, &mut HashSet::new())
}

/// 원본 `resolveMentionPath`: 디스크에 있으면 원문, 앞부분 접두 일치가 하나면 그 후보,
/// 아니면 조각-접두 + 퍼지 점수가 가장 좋은 후보. 없거나 애매하면 `None`.
fn resolve_mention_path(file_path: &str, cwd: &Path, candidates: &mut Option<Vec<MentionCandidate>>) -> Option<String> {
    let absolute = resolve_read_path(file_path, cwd);
    if Path::new(&absolute).exists() {
        return Some(file_path.to_string());
    }
    let query_lower = file_path.to_lowercase();
    let candidates = candidates.get_or_insert_with(|| list_mention_candidates(cwd));
    let prefix: Vec<&MentionCandidate> = candidates.iter().filter(|c| c.path_lower.starts_with(&query_lower)).collect();
    match prefix.len() {
        1 => return Some(prefix[0].path.clone()),
        n if n > 1 => return None,
        _ => {}
    }
    let normalized_query = normalize_mention_query(file_path);
    if normalized_query.encode_utf16().count() < MIN_FUZZY_QUERY_LENGTH {
        return None;
    }
    let query_units: Vec<u16> = normalized_query.encode_utf16().collect();
    let mut scored: Vec<(f64, &MentionCandidate)> = candidates
        .iter()
        .filter(|c| matches_segment_prefixes(&query_units, &c.segments))
        .filter_map(|c| {
            let m = gjc_tui::fuzzy::fuzzy_match(&normalized_query, &c.normalized_path);
            m.matches.then_some((m.score, c))
        })
        .collect();
    scored.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.path.cmp(&b.1.path)));
    scored.first().map(|(_, c)| c.path.clone())
}

/// 원본 `formatHeadTruncationNotice`.
fn format_head_truncation_notice(t: &TruncationResult, start_line: usize, total_file_lines: usize) -> String {
    if !t.is_truncated() {
        return String::new();
    }
    let end = start_line + t.output_lines.unwrap_or(t.total_lines) - 1;
    format!("\n\n[Showing lines {start_line}-{end} of {total_file_lines}. Use :{} to continue]", end + 1)
}

/// 원본 `buildTextOutput`: `cap`은 인라인 바이트 상한(0이하면 기본 10 KiB). `(출력, 전체 줄 수)`.
fn build_text_output(text: &str, max_inline_bytes: Option<usize>) -> (String, usize) {
    let cap = max_inline_bytes.filter(|b| *b > 0).unwrap_or(DEFAULT_FILE_MENTION_INLINE_BYTES);
    let total_file_lines = trunc::count_lines(text);
    let truncation = trunc::truncate_head(text, DEFAULT_MAX_LINES, cap);

    if truncation.first_line_exceeds_limit == Some(true) {
        let first_line = text.split('\n').next().unwrap_or("");
        let first_line_bytes = first_line.len();
        let (snippet, snippet_bytes) = trunc::truncate_head_bytes_raw(first_line.as_bytes(), cap);
        let output = if !snippet.is_empty() {
            format!(
                "{snippet}\n\n[Line 1 is {}, exceeds {} limit. Showing first {} of the line.]",
                format_bytes(first_line_bytes),
                format_bytes(cap),
                format_bytes(snippet_bytes)
            )
        } else {
            format!("[Line 1 is {}, exceeds {} limit. Unable to display a valid UTF-8 snippet.]", format_bytes(first_line_bytes), format_bytes(cap))
        };
        return (output, total_file_lines);
    }

    let mut output = truncation.content.clone();
    if truncation.is_truncated() {
        output.push_str(&format_head_truncation_notice(&truncation, 1, total_file_lines));
    }
    (output, total_file_lines)
}

/// 원본 `buildDirectoryListing`: 한 단계 항목을 `이름[/] (나이)` 줄로 늘어놓는다.
fn build_directory_listing(absolute: &Path) -> (String, usize) {
    let mut names: Vec<String> = match std::fs::read_dir(absolute) {
        Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => return ("(empty directory)".to_string(), 1),
    };
    names.sort_by_key(|a| a.to_lowercase());

    let now = SystemTime::now();
    let mut results: Vec<String> = Vec::new();
    let mut entry_limit_reached = false;
    for name in &names {
        if results.len() >= DEFAULT_DIR_LIMIT {
            entry_limit_reached = true;
            break;
        }
        let Ok(meta) = std::fs::metadata(absolute.join(name)) else { continue };
        let suffix = if meta.is_dir() { "/" } else { "" };
        let age = match meta.modified().ok().and_then(|m| now.duration_since(m).ok()) {
            Some(d) => format_age(d.as_secs()),
            // 원본 `formatAge`는 음수(미래 시각)를 `just now`로 낸다.
            None => "just now".to_string(),
        };
        results.push(if age.is_empty() { format!("{name}{suffix}") } else { format!("{name}{suffix} ({age})") });
    }

    if results.is_empty() {
        return ("(empty directory)".to_string(), 1);
    }

    let raw = results.join("\n");
    let truncation = trunc::truncate_head(&raw, usize::MAX, DEFAULT_MAX_BYTES);
    let mut output = truncation.content.clone();
    let mut notices: Vec<String> = Vec::new();
    if entry_limit_reached {
        notices.push(format!("{DEFAULT_DIR_LIMIT} entries limit reached. Use limit={} for more", DEFAULT_DIR_LIMIT * 2));
    }
    if truncation.is_truncated() {
        notices.push(format!("{} limit reached", format_bytes(DEFAULT_MAX_BYTES)));
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    let line_count = trunc::count_lines(&output);
    (output, line_count)
}

/// 원본 `generateFileMentionMessages`의 옵션.
pub struct MentionOptions {
    /// `images.autoResize`(기본 true).
    pub auto_resize_images: bool,
    /// `resolveFileDisplayMode(this).hashLines`.
    pub use_hash_lines: bool,
    /// `tools.fileMentionInlineBytes`×1024. `None`·0이면 기본 상한.
    pub max_inline_bytes: Option<usize>,
    /// 최근 창에서 이미 보인 절대 경로(`resolveReadPath` 철자).
    pub recently_shown: HashSet<String>,
}

/// 원본 `generateFileMentionMessages`: 읽을 수 있는 파일이 하나도 없으면 `None`.
/// 돌려주는 값은 `{"role":"fileMention","files":[…],"timestamp":…}` 모양이다.
pub fn generate(file_paths: &[String], cwd: &Path, options: &MentionOptions) -> Option<Value> {
    if file_paths.is_empty() {
        return None;
    }
    let mut files: Vec<Value> = Vec::new();
    let mut candidates: Option<Vec<MentionCandidate>> = None;
    let mut shown_in_batch: HashSet<String> = HashSet::new();
    for file_path in file_paths {
        let Some(resolved) = resolve_mention_path(file_path, cwd, &mut candidates) else { continue };
        let absolute = resolve_read_path(&resolved, cwd);
        // `..`·`~`·밖의 절대 경로는 건너뛴다(실제 경로로 읽어 멘션 심링크 바꿔치기를 막는다).
        let canonical = crate::path_trust::resolve_equivalent_path(Path::new(&absolute));
        if !crate::path_trust::path_is_within(cwd, &canonical) {
            continue;
        }
        // 같은 배치·최근 창에서 이미 보인 경로는 본문을 다시 싣지 않고 짧은 안내만 낸다.
        if shown_in_batch.contains(&absolute) || options.recently_shown.contains(&absolute) {
            let mut f = Map::new();
            f.insert("path".into(), json!(resolved));
            f.insert("content".into(), json!(format!("(already shown in this conversation; not re-read — use the read tool to fetch `{resolved}` again)")));
            f.insert("duplicate".into(), json!(true));
            files.push(Value::Object(f));
            continue;
        }
        shown_in_batch.insert(absolute);
        let Ok(meta) = std::fs::metadata(&canonical) else { continue };
        if meta.is_dir() {
            let (output, line_count) = build_directory_listing(&canonical);
            files.push(json!({"path": resolved, "content": output, "lineCount": line_count}));
            continue;
        }
        let mime = image_mime(&canonical);
        if let Some(mime) = mime {
            if meta.len() > MAX_AUTO_READ_IMAGE_BYTES {
                files.push(json!({
                    "path": resolved,
                    "content": format!("(skipped auto-read: too large, {})", format_bytes(meta.len() as usize)),
                    "byteSize": meta.len(),
                    "skippedReason": "tooLarge",
                }));
                continue;
            }
            let Ok(bytes) = std::fs::read(&canonical) else { continue };
            if bytes.is_empty() {
                continue;
            }
            let (data, out_mime, note) = if options.auto_resize_images {
                let fitted = crate::image_resize::fit(bytes, mime);
                let note = fitted.resized.and_then(|(ow, oh, w, h)| crate::image_resize::dimension_note((ow, oh), (w, h)));
                (base64::engine::general_purpose::STANDARD.encode(&fitted.bytes), fitted.mime, note)
            } else {
                (base64::engine::general_purpose::STANDARD.encode(&bytes), mime, None)
            };
            let mut f = Map::new();
            f.insert("path".into(), json!(resolved));
            f.insert("content".into(), json!(note.unwrap_or_default()));
            f.insert("image".into(), json!({"type": "image", "mimeType": out_mime, "data": data}));
            files.push(Value::Object(f));
            continue;
        }
        if meta.len() > MAX_AUTO_READ_TEXT_BYTES {
            files.push(json!({
                "path": resolved,
                "content": format!("(skipped auto-read: too large, {})", format_bytes(meta.len() as usize)),
                "byteSize": meta.len(),
                "skippedReason": "tooLarge",
            }));
            continue;
        }
        let Ok(bytes) = std::fs::read(&canonical) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        let (mut output, line_count) = build_text_output(&text, options.max_inline_bytes);
        if options.use_hash_lines {
            output = output.split('\n').enumerate().map(|(i, line)| format_hash_line(i + 1, line)).collect::<Vec<_>>().join("\n");
        }
        files.push(json!({"path": resolved, "content": output, "lineCount": line_count}));
    }
    if files.is_empty() {
        return None;
    }
    Some(json!({"role": "fileMention", "files": files, "timestamp": now_ms()}))
}

/// 원본 `readImageMetadata`의 형식 판별 부분(파일 머리 매직).
fn image_mime(path: &Path) -> Option<&'static str> {
    let mut head = [0u8; 256];
    let n = std::fs::File::open(path).ok()?.read(&mut head).unwrap_or(0);
    crate::read::sniff_image(&head[..n])
}

/// 원본 `convertToLlm`의 `fileMention` 분기: `<system-reminder>` 안 `<file path=…>` 블록과 이미지를 단
/// 사용자 메시지로 바꾼다(attribution `"user"`). 변환할 `files`가 없으면 `None`.
pub fn to_llm_message(m: &Value, fallback_ts: u64) -> Option<Message> {
    let files = m.get("files")?.as_array()?;
    let file_contents = files
        .iter()
        .map(|file| {
            let path = file.get("path").and_then(Value::as_str).unwrap_or("");
            let content = file.get("content").and_then(Value::as_str).unwrap_or("");
            let inner = if !content.is_empty() { format!("\n{}\n", escape_prompt_metadata(content, true)) } else { "\n".to_string() };
            format!("<file path=\"{}\">{}</file>", escape_prompt_metadata(path, false), inner)
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut blocks = vec![UserContentBlock::text(format!("<system-reminder>\n{file_contents}\n</system-reminder>"))];
    for file in files {
        if let Some(image) = file.get("image") {
            let data = image.get("data").and_then(Value::as_str).unwrap_or("");
            let mime = image.get("mimeType").and_then(Value::as_str).unwrap_or("");
            blocks.push(UserContentBlock::Image(ImageContent { data: data.to_string(), mime_type: mime.to_string() }));
        }
    }
    Some(Message::User(UserMessage {
        provider_payload: None,
        content: UserContent::Blocks(blocks),
        synthetic: None,
        custom: None,
        attribution: Some("user".to_string()),
        timestamp: m.get("timestamp").and_then(Value::as_u64).unwrap_or(fallback_ts),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> MentionOptions {
        MentionOptions { auto_resize_images: true, use_hash_lines: false, max_inline_bytes: None, recently_shown: HashSet::new() }
    }

    #[test]
    fn 멘션_추출은_경계와_구두점과_중복을_원본처럼_처리한다() {
        assert_eq!(extract_file_mentions("see @a.txt and @sub/b.rs"), vec!["a.txt", "sub/b.rs"]);
        assert_eq!(extract_file_mentions("(@a.txt)"), vec!["a.txt"]);
        assert_eq!(extract_file_mentions("@a.txt,"), vec!["a.txt"]);
        assert_eq!(extract_file_mentions("`@a.txt`"), vec!["a.txt"]);
        assert_eq!(extract_file_mentions("@a.txt @a.txt"), vec!["a.txt"], "같은 철자는 한 번");
        // 비경계(@ 앞이 일반 글자): 이메일·중간 삽입은 멘션이 아니다.
        assert!(extract_file_mentions("mail foo@bar.com").is_empty());
        assert!(extract_file_mentions("x@a.txt").is_empty());
        assert!(extract_file_mentions("no mentions").is_empty());
        // `@` 뒤에 바로 공백이면 잡히지 않는다.
        assert!(extract_file_mentions("hello @ world").is_empty());
        // 문장 부호로 감싼 여러 멘션.
        assert_eq!(extract_file_mentions("[@a.txt], \"@b.txt\";"), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn 정리는_앞뒤_구두점만_벗긴다() {
        assert_eq!(sanitize_mention_path("(`a.txt`)"), Some("a.txt".into()));
        assert_eq!(sanitize_mention_path(""), None);
        assert_eq!(sanitize_mention_path("()"), None);
        assert_eq!(sanitize_mention_path("a.txt!"), Some("a.txt".into()));
    }

    #[test]
    fn 조각_접두_일치() {
        let segs: Vec<Vec<u16>> = ["src", "http", "server", "api", "tests", "rs"].iter().map(|s| s.encode_utf16().collect()).collect();
        assert!(matches_segment_prefixes(&"serverapi".encode_utf16().collect::<Vec<_>>(), &segs));
        assert!(matches_segment_prefixes(&"httpserap".encode_utf16().collect::<Vec<_>>(), &segs), "원본 예시: httpserap → http_server_api_tests");
        assert!(!matches_segment_prefixes(&"zzz".encode_utf16().collect::<Vec<_>>(), &segs));
        // 흩어진 글자(중간에서 자른 조각)는 허락하지 않는다.
        assert!(!matches_segment_prefixes(&"rctsrs".encode_utf16().collect::<Vec<_>>(), &segs));
    }

    #[test]
    fn 해석은_존재_접두_퍼지_차례다() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/http_server_api_tests.rs"), "x").unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        let mut c = None;
        assert_eq!(resolve_mention_path("a.txt", dir.path(), &mut c).as_deref(), Some("a.txt"));
        let mut c = None;
        assert_eq!(resolve_mention_path("src/http_server_api", dir.path(), &mut c).as_deref(), Some("src/http_server_api_tests.rs"), "유일 접두 일치");
        let mut c = None;
        assert_eq!(resolve_mention_path("serverapitests", dir.path(), &mut c).as_deref(), Some("src/http_server_api_tests.rs"), "퍼지 해석");
        let mut c = None;
        assert_eq!(resolve_mention_path("zzzzzzzz", dir.path(), &mut c), None, "없는 파일은 해석되지 않는다");
        // 정규화 길이가 5 미만이면 퍼지는 돌지 않는다.
        let mut c = None;
        assert_eq!(resolve_mention_path("api", dir.path(), &mut c), None);
    }

    #[test]
    fn 인라인_상한_절단과_첫_줄_초과() {
        let text = (1..=100).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (out, lines) = build_text_output(&text, Some(40));
        assert_eq!(lines, 100);
        assert!(out.ends_with(". Use :6 to continue]"), "{out}");
        let (out, _) = build_text_output(&"x".repeat(100), Some(10));
        assert_eq!(out, format!("{}\n\n[Line 1 is 100B, exceeds 10B limit. Showing first 10B of the line.]", "x".repeat(10)));
        let (out, _) = build_text_output("short", None);
        assert_eq!(out, "short");
    }

    #[test]
    fn 생성은_종류별_항목과_중복_표지를_낸다() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/nested.txt"), "n\n").unwrap();
        let mut o = opts();
        let m = generate(&["a.txt".into(), "sub".into(), "gone.txt".into()], dir.path(), &o).unwrap();
        let files = m["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "a.txt");
        assert_eq!(files[0]["content"], "alpha\n");
        assert_eq!(files[0]["lineCount"], 2);
        assert_eq!(files[1]["path"], "sub");
        assert!(files[1]["content"].as_str().unwrap().contains("nested.txt"));
        // 최근 창에 있으면 중복 안내.
        o.recently_shown.insert(resolve_read_path("a.txt", dir.path()));
        let m = generate(&["a.txt".into()], dir.path(), &o).unwrap();
        assert_eq!(m["files"][0]["duplicate"], true);
        assert!(m["files"][0]["content"].as_str().unwrap().contains("already shown"));
        // 같은 프롬프트에 둘 이상이면 배치 안에서도 중복이다.
        let m = generate(&["a.txt".into(), "sub/nested.txt".into(), "a.txt".into()], dir.path(), &opts()).unwrap();
        assert_eq!(m["files"].as_array().unwrap().len(), 3);
        assert_eq!(m["files"][2]["duplicate"], true);
        // 해석 불가만 있으면 메시지가 없다.
        assert!(generate(&["gone.txt".into()], dir.path(), &opts()).is_none());
    }

    #[test]
    fn 해시줄_모드는_줄마다_앵커를_붙인다() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("h.txt"), "one\ntwo\n").unwrap();
        let o = MentionOptions { use_hash_lines: true, ..opts() };
        let m = generate(&["h.txt".into()], dir.path(), &o).unwrap();
        let content = m["files"][0]["content"].as_str().unwrap();
        assert!(content.contains("one") && content.contains('|'), "{content}");
    }

    #[test]
    fn llm_변환은_파일_태그와_이미지를_단다() {
        let m = json!({
            "role": "fileMention",
            "files": [
                {"path": "a.txt", "content": "alpha\n"},
                {"path": "p.png", "content": "", "image": {"type": "image", "mimeType": "image/png", "data": "QUJD"}},
            ],
            "timestamp": 5,
        });
        let Some(Message::User(u)) = to_llm_message(&m, 9) else { panic!() };
        assert_eq!(u.attribution.as_deref(), Some("user"));
        assert_eq!(u.timestamp, 5);
        let UserContent::Blocks(blocks) = &u.content else { panic!() };
        let UserContentBlock::Text(t) = &blocks[0] else { panic!() };
        assert_eq!(t.text, "<system-reminder>\n<file path=\"a.txt\">\nalpha\n\n</file>\n\n<file path=\"p.png\">\n</file>\n</system-reminder>");
        assert!(matches!(&blocks[1], UserContentBlock::Image(i) if i.mime_type == "image/png" && i.data == "QUJD"));
        assert!(to_llm_message(&json!({"role": "fileMention"}), 0).is_none());
    }
}
