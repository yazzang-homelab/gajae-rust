//! read의 아카이브 가지: 경로 후보(`parseArchivePathCandidates`)·해석(`#resolveArchiveReadPath`, `read.ts:1508`)·읽기(`#readArchive`·`#readArchiveDirectory`, `read.ts:2126-2265`).

use std::path::{Path, PathBuf};

use gjc_core::{ToolError, ToolResult};
use serde_json::{Map, Value, json};

use super::read_archive::{Archive, open_archive};
use super::read_mem::{MemOpts, Source, build_multi, build_text};
use super::read_resolve::{SuffixResolution, find_unique_suffix_match, prepend_suffix_notice};
use super::{DisplayMode, ParsedSel, parse_sel, render_read_window};
use crate::meta::{Direction as MetaDirection, ResultBuilder, TruncationOptions, WindowOptions};
use crate::path::{expand_path, resolve_path, split_path_and_sel};
use crate::trunc::{DEFAULT_MAX_BYTES, WindowKind, select_read_window};
use crate::truncate::{Direction, format_bytes};

struct Candidate {
    archive_path: String,
    sub_path: String,
}

/// 원본 `parseArchivePathCandidates`: `.tar.gz`·`.tgz`·`.zip`·`.tar` 뒤가 `:`·끝인 자리마다 후보. 경로가 긴 쪽이 먼저.
fn parse_candidates(file_path: &str) -> Vec<Candidate> {
    let normalized = file_path.replace('\\', "/");
    let pattern = regex::Regex::new(r"(?i)\.(?:tar\.gz|tgz|zip|tar)(?:$|:)").expect("정적 정규식");
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<Candidate> = Vec::new();
    let mut from = 0;
    while let Some(m) = pattern.find_at(&normalized, from) {
        let len = if m.as_str().ends_with(':') { m.len() - 1 } else { m.len() };
        let end = m.start() + len;
        from = m.start() + 1;
        let archive_path = file_path[..end].to_string();
        let sub_path = normalized[end..].trim_start_matches(':').to_string();
        if !seen.insert(format!("{archive_path}\0{sub_path}")) {
            continue;
        }
        out.push(Candidate { archive_path, sub_path });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.archive_path.encode_utf16().count()));
    out
}

struct Resolved {
    absolute: PathBuf,
    sub_path: String,
    suffix: Option<SuffixResolution>,
}

fn is_not_found(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::NotFound) || e.raw_os_error() == Some(20)
}

/// 원본 `#resolveArchiveReadPath`.
fn resolve(cwd: &Path, read_path: &str) -> Option<Resolved> {
    for cand in parse_candidates(read_path) {
        let sub = if cand.archive_path == read_path { String::new() } else { cand.sub_path.clone() };
        let absolute = resolve_path(cwd, &expand_path(&cand.archive_path));
        match std::fs::metadata(&absolute) {
            Ok(m) => {
                if m.is_dir() {
                    continue;
                }
                return Some(Resolved { absolute, sub_path: sub, suffix: None });
            }
            Err(e) if is_not_found(&e) => {
                let Some((abs, display)) = find_unique_suffix_match(&cand.archive_path, cwd) else { continue };
                match std::fs::metadata(&abs) {
                    Ok(m) if !m.is_dir() => return Some(Resolved { absolute: abs, sub_path: sub, suffix: Some(SuffixResolution { from: cand.archive_path, to: display }) }),
                    _ => continue,
                }
            }
            Err(_) => continue,
        }
    }
    None
}

/// read 도구가 SQLite·로컬 파일보다 먼저 부르는 아카이브 가지. 아카이브가 아니면 `None`.
pub(super) fn try_read(cwd: &Path, read_path: &str, explicit: Option<Direction>, display: DisplayMode) -> Option<Result<ToolResult, ToolError>> {
    let resolved = resolve(cwd, read_path)?;
    Some(read_archive(read_path, &resolved, explicit, display))
}

/// 원본 `decodeUtf8Text`: NUL이 있거나 UTF-8이 아니면 `None`.
fn decode_utf8_text(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

fn base_details(r: &Resolved) -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("resolvedPath".into(), json!(r.absolute.to_string_lossy()));
    if let Some(s) = &r.suffix {
        s.insert_into(&mut d);
    }
    d
}

fn read_archive(read_path: &str, r: &Resolved, explicit: Option<Direction>, display: DisplayMode) -> Result<ToolResult, ToolError> {
    let archive = open_archive(&r.absolute)?;
    let (sub, sel) = split_path_and_sel(&r.sub_path);
    let parsed = parse_sel(sel)?;
    let Some((_, node_is_dir, _)) = archive.get_node(sub) else {
        return Err(ToolError::new(format!("Path '{read_path}' not found inside archive")));
    };
    let multi = matches!(&parsed, ParsedSel::Lines { ranges, .. } if ranges.len() > 1);
    // 원본 `resolveEffectiveDirection`: 선택자 없는 항목 읽기만 `read.truncation`(기본 `last`)을 따르고 나머지는 `head`.
    let direction = explicit.unwrap_or(if !node_is_dir && parsed == ParsedSel::None { Direction::Last } else { Direction::Head });
    if node_is_dir {
        if multi {
            return Err(ToolError::new("Multi-range line selectors are not supported for archive directory listings."));
        }
        let (_, limit) = parsed.offset_limit();
        return read_directory(&archive, r, sub, limit, direction);
    }
    let (_, size, bytes) = archive.read_file(sub)?;
    let entry_path = archive.get_node(sub).map(|n| n.0).unwrap_or_default();
    let Some(text) = decode_utf8_text(bytes) else {
        if explicit.is_some_and(|d| d != Direction::Head) {
            return Err(ToolError::new("Explicit truncation for binary archive entries is not yet supported."));
        }
        let body = prepend_suffix_notice(format!("[Cannot read binary archive entry '{entry_path}' ({})]", format_bytes(size)), r.suffix.as_ref());
        return Ok(ResultBuilder::new(base_details(r)).text(body).source_path(r.absolute.to_string_lossy().into_owned()).done());
    };
    let raw = parsed.is_raw();
    let mut opts = MemOpts::new("archive entry");
    opts.details = base_details(r);
    opts.source = Source::Path(r.absolute.to_string_lossy().into_owned());
    opts.raw = raw;
    opts.direction = direction;
    let mut result = match &parsed {
        ParsedSel::Lines { ranges, .. } if multi => build_multi(&text, ranges, opts, display),
        _ => {
            let (offset, limit) = parsed.offset_limit();
            if parsed == ParsedSel::None {
                opts.body_footer_path = Some(read_path);
            }
            build_text(&text, offset, limit, opts, display)
        }
    };
    if let Some(suffix) = &r.suffix
        && let Some(gjc_core::UserContentBlock::Text(t)) = result.content.iter_mut().find(|c| matches!(c, gjc_core::UserContentBlock::Text(_)))
    {
        t.text = prepend_suffix_notice(std::mem::take(&mut t.text), Some(suffix));
    }
    Ok(result)
}

/// 원본 `#readArchiveDirectory`.
fn read_directory(archive: &Archive, r: &Resolved, sub: &str, limit: Option<usize>, direction: Direction) -> Result<ToolResult, ToolError> {
    let effective_limit = limit.unwrap_or(500);
    let entries = archive.list_directory(sub)?;
    // 원본 `applyListLimit`: 항목 수가 한도 이상이면 자르고 `resultLimit`를 남긴다.
    let reached = (effective_limit > 0 && entries.len() >= effective_limit).then_some(effective_limit);
    let limited = entries.iter().take(reached.unwrap_or(usize::MAX));
    let results: Vec<String> = limited
        .map(|e| {
            if e.is_directory {
                format!("{}/", e.name)
            } else if e.size > 0 {
                format!("{} ({})", e.name, format_bytes(e.size))
            } else {
                e.name.clone()
            }
        })
        .collect();
    let output = if results.is_empty() { "(empty archive directory)".to_string() } else { results.join("\n") };
    let line_refs: Vec<&str> = results.iter().map(String::as_str).collect();
    let window = select_read_window(&output, &line_refs, direction, usize::MAX, DEFAULT_MAX_BYTES);
    let rendered = prepend_suffix_notice(render_read_window(&window, false, false, 0), r.suffix.as_ref());
    let mut details = base_details(r);
    details.insert("isDirectory".into(), json!(true));
    let full = window.kind == WindowKind::Full;
    if !full {
        details.insert("truncation".into(), window.to_result(&output).to_json());
    }
    let mut b = ResultBuilder::new(details).text(rendered).source_path(r.absolute.to_string_lossy().into_owned());
    if let Some(n) = reached {
        b = b.result_limit(n);
    }
    if !full {
        b = if direction == Direction::Head {
            b.truncation(&window.to_result(&output), MetaDirection::Head, &TruncationOptions::default())
        } else {
            b.truncation_windows(&window, &WindowOptions { max_bytes: Some(DEFAULT_MAX_BYTES), ..Default::default() })
        };
    }
    Ok(b.done())
}

