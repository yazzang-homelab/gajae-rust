//! 아카이브 색인과 tar·gzip 읽기. 원본 `tools/archive-reader.ts`(`ArchiveReader`·`readTarEntries`·`inflateToTar`).
//! ZIP은 `read_archive_zip.rs`, read 도구 쪽 연결은 `read_archive_exec.rs`.

use std::collections::HashMap;
use std::io::Read;

use gjc_core::ToolError;

pub(super) const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_ARCHIVE_ENTRY_COUNT: usize = 8192;
pub(super) const MAX_ARCHIVE_PATH_DEPTH: usize = 48;
const MAX_TAR_CONTAINER_BYTES: usize = MAX_ARCHIVE_TOTAL_BYTES + MAX_ARCHIVE_ENTRY_COUNT * 1024 + 1024;
const MAX_GZIP_LAYERS: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Zip,
    Tar,
    TarGz,
}

/// 색인 항목. 파일이면 `data`가 내용이다.
#[derive(Debug, Clone)]
pub(super) struct Entry {
    pub path: String,
    pub is_directory: bool,
    pub size: usize,
    pub data: Option<Vec<u8>>,
}

pub(super) struct DirEntry {
    pub name: String,
    pub is_directory: bool,
    pub size: usize,
}

/// 원본 `archiveLimitError`.
pub(super) fn archive_limit_error(kind: &str, detail: &str) -> ToolError {
    let preview: String = if detail.encode_utf16().count() > 120 {
        let units: Vec<u16> = detail.encode_utf16().take(119).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        detail.to_string()
    };
    match kind {
        "count" => ToolError::new(format!("Archive has too many entries (limit {MAX_ARCHIVE_ENTRY_COUNT}). Extract a subset with a dedicated tool.")),
        "total" => ToolError::new(format!("Archive expands past the total limit ({MAX_ARCHIVE_TOTAL_BYTES} bytes). Extract a subset with a dedicated tool.")),
        "depth" => ToolError::new(format!("Archive entry '{preview}' is nested too deeply (limit {MAX_ARCHIVE_PATH_DEPTH}). Extract a subset with a dedicated tool.")),
        _ => ToolError::new(format!("Archive entry '{preview}' expands past the per-entry limit ({MAX_ARCHIVE_ENTRY_BYTES} bytes). Extract a subset with a dedicated tool.")),
    }
}

/// 원본 `normalizeArchiveLookupPath`: `..`이 있으면 `None`, 비면 빈 글.
pub(super) fn normalize_lookup_path(raw: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in raw.replace('\\', "/").split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        parts.push(part.to_string());
    }
    Some(parts.join("/"))
}

/// 원본 `normalizeArchiveEntryPath`.
pub(super) fn normalize_entry_path(raw: &str) -> Option<String> {
    let normalized = normalize_lookup_path(raw)?;
    if normalized.is_empty() { None } else { Some(normalized) }
}

pub(super) fn is_directory_name(raw: &str) -> bool {
    raw.ends_with('/') || raw.ends_with('\\')
}

pub(super) fn archive_entry_depth(raw: &str) -> usize {
    normalize_entry_path(raw).map_or(0, |n| n.split('/').count())
}

/// 원본 `getArchiveFormatFromPath`.
pub(super) fn format_from_path(path: &str) -> Option<Format> {
    let n = path.to_lowercase();
    if n.ends_with(".tar.gz") || n.ends_with(".tgz") {
        Some(Format::TarGz)
    } else if n.ends_with(".tar") {
        Some(Format::Tar)
    } else if n.ends_with(".zip") {
        Some(Format::Zip)
    } else {
        None
    }
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

/// 원본 `gunzipBounded`.
fn gunzip_bounded(bytes: &[u8], max: usize) -> Result<Vec<u8>, ToolError> {
    let mut out = Vec::new();
    let mut decoder = flate2::read::MultiGzDecoder::new(bytes).take(max as u64 + 1);
    decoder.read_to_end(&mut out).map_err(|e| ToolError::new(e.to_string()))?;
    if out.len() > max {
        return Err(archive_limit_error("total", ""));
    }
    Ok(out)
}

/// 원본 `inflateToTar`.
fn inflate_to_tar(bytes: Vec<u8>, labeled_gzip: bool) -> Result<Vec<u8>, ToolError> {
    let mut payload = bytes;
    let mut layers = 0;
    let mut total_inflated = 0usize;
    let mut saw_gzip = labeled_gzip || is_gzip(&payload);
    while saw_gzip {
        layers += 1;
        if layers > MAX_GZIP_LAYERS {
            return Err(archive_limit_error("total", ""));
        }
        if total_inflated >= MAX_TAR_CONTAINER_BYTES {
            return Err(archive_limit_error("total", ""));
        }
        payload = gunzip_bounded(&payload, MAX_TAR_CONTAINER_BYTES - total_inflated)?;
        total_inflated += payload.len();
        saw_gzip = is_gzip(&payload);
    }
    Ok(payload)
}

fn tar_text(header: &[u8], start: usize, length: usize) -> String {
    let stop = start + length;
    let mut end = start;
    while end < stop && header[end] != 0 {
        end += 1;
    }
    String::from_utf8_lossy(&header[start..end]).into_owned()
}

/// 원본 `tarOctal`: 8진수가 아니면 `None`(NaN).
fn tar_octal(header: &[u8], start: usize, length: usize) -> Option<u64> {
    let text = tar_text(header, start, length);
    let text = crate::hashline::js_trim(&text);
    if text.is_empty() {
        return Some(0);
    }
    if !text.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u64::from_str_radix(text, 8).ok()
}

fn tar_entry_name(header: &[u8]) -> String {
    let name = tar_text(header, 0, 100);
    let prefix = if tar_text(header, 257, 5) == "ustar" { tar_text(header, 345, 155) } else { String::new() };
    if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
}

/// `path`·`size` 덮어쓰기. 바깥 `Option`: 키가 있는가, 안쪽 `None`: 전역 값을 지운다.
#[derive(Default)]
struct Pax {
    path: Option<Option<String>>,
    size: Option<Option<u64>>,
}

/// 원본 `paxOverrides`.
fn pax_overrides(data: &[u8], global: bool) -> Result<Pax, ToolError> {
    let err = || ToolError::new("Unsupported tar pax header");
    let raw: Vec<char> = data.iter().map(|&b| b as char).collect();
    let mut out = Pax::default();
    let mut index = 0;
    while index < raw.len() {
        let space = raw[index..].iter().position(|&c| c == ' ').map(|p| index + p);
        let token: String = space.map_or(String::new(), |s| raw[index..s].iter().collect());
        let length: usize = if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) { token.parse().unwrap_or(0) } else { 0 };
        let end = index + length;
        let eq = space.and_then(|s| raw[s..].iter().position(|&c| c == '=').map(|p| s + p));
        if length < 1 || end > raw.len() {
            return Err(err());
        }
        let (Some(space), Some(eq)) = (space, eq) else { return Err(err()) };
        if space >= end || eq >= end || raw[end - 1] != '\n' {
            return Err(err());
        }
        let key: String = raw[space + 1..eq].iter().collect();
        let value = String::from_utf8_lossy(&data[eq + 1..end - 1]).into_owned();
        if key == "path" {
            out.path = Some(if global && value.is_empty() { None } else { Some(value) });
        } else if key == "size" && global && value.is_empty() {
            out.size = Some(None);
        } else if key == "size" && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<u64>().is_ok_and(|n| n < (1 << 53)) {
            out.size = Some(Some(value.parse().unwrap_or(0)));
        } else if key == "size" {
            return Err(ToolError::new("Unsupported tar size encoding"));
        }
        index = end;
    }
    Ok(out)
}

/// 원본 `readTarEntries`.
fn read_tar_entries(bytes: Vec<u8>, labeled_gzip: bool) -> Result<Vec<Entry>, ToolError> {
    let payload = inflate_to_tar(bytes, labeled_gzip)?;
    if payload.len() > MAX_TAR_CONTAINER_BYTES {
        return Err(archive_limit_error("total", ""));
    }
    let size_err = || ToolError::new("Unsupported tar size encoding");
    let mut entries = Vec::new();
    let (mut entry_count, mut member_bytes, mut offset) = (0usize, 0usize, 0usize);
    let mut long_name: Option<String> = None;
    let mut pending_pax: Option<Pax> = None;
    let (mut global_path, mut global_size): (Option<String>, Option<u64>) = (None, None);
    while offset + 512 <= payload.len() {
        let header = &payload[offset..offset + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let header_size = tar_octal(header, 124, 12).ok_or_else(size_err)?;
        let type_flag = header[156];
        let header_name = tar_entry_name(header);
        let mut size = header_size;
        let mut raw_name = if type_flag == 76 { header_name } else { long_name.clone().unwrap_or(header_name) };
        if type_flag != 120 && type_flag != 103 && type_flag != 76 {
            let pending = pending_pax.take().unwrap_or_default();
            raw_name = pending.path.flatten().or_else(|| global_path.clone()).unwrap_or(raw_name);
            size = pending.size.flatten().or(global_size).unwrap_or(size);
        }
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRY_COUNT {
            return Err(archive_limit_error("count", ""));
        }
        if type_flag < 100 && archive_entry_depth(&raw_name) > MAX_ARCHIVE_PATH_DEPTH {
            return Err(archive_limit_error("depth", &raw_name));
        }
        if size > MAX_ARCHIVE_TOTAL_BYTES as u64 {
            return Err(archive_limit_error("total", ""));
        }
        if size > MAX_ARCHIVE_ENTRY_BYTES as u64 {
            return Err(archive_limit_error("entry", &raw_name));
        }
        let size = size as usize;
        let is_regular = type_flag == 0 || type_flag == 48;
        if is_regular {
            member_bytes += size;
            if member_bytes > MAX_ARCHIVE_TOTAL_BYTES {
                return Err(archive_limit_error("total", ""));
            }
        }
        let data_end = offset + 512 + size;
        if data_end > payload.len() {
            return Err(ToolError::new("Truncated tar entry"));
        }
        let data = &payload[offset + 512..data_end];
        offset += 512 + size.div_ceil(512) * 512;
        if type_flag == 120 || type_flag == 103 {
            if type_flag == 103 {
                let o = pax_overrides(data, true)?;
                match o.path {
                    Some(None) => global_path = None,
                    Some(Some(p)) => global_path = Some(p),
                    None => {}
                }
                match o.size {
                    Some(None) => global_size = None,
                    Some(Some(n)) => global_size = Some(n),
                    None => {}
                }
            } else {
                pending_pax = Some(pax_overrides(data, false)?);
            }
            continue;
        }
        if type_flag == 76 {
            long_name = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_string());
            continue;
        }
        long_name = None;
        let normalized = normalize_entry_path(&raw_name);
        let is_directory = type_flag == 53;
        let Some(path) = normalized.filter(|_| is_regular || is_directory) else { continue };
        entries.push(Entry { path, is_directory, size: if is_directory { 0 } else { size }, data: (!is_directory).then(|| data.to_vec()) });
    }
    Ok(entries)
}

/// 원본 `ICU localeCompare` 근사: 문장부호 < 숫자 < 라틴 글자 < 그 밖(코드포인트 순).
fn collation_key(name: &str) -> Vec<u32> {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    name.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_whitespace() {
                0
            } else if let Some(i) = PUNCT.find(c) {
                1 + i as u32
            } else if c.is_ascii_digit() {
                100 + (c as u32 - '0' as u32)
            } else if c.is_ascii_alphabetic() {
                200 + (c as u32 - 'a' as u32)
            } else {
                1000 + c as u32
            }
        })
        .collect()
}

/// 열린 아카이브.
pub(super) struct Archive {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
}

impl Archive {
    /// 원본 생성자: `upsertArchiveEntry` + `ensureParentDirectories`.
    fn new(input: Vec<Entry>) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for e in input {
            match index.get(&e.path).copied() {
                None => {
                    index.insert(e.path.clone(), entries.len());
                    entries.push(e);
                }
                Some(i) => {
                    if entries[i].is_directory && !e.is_directory {
                        entries[i] = e;
                    }
                }
            }
        }
        let snapshot: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        for path in snapshot {
            let parts: Vec<&str> = path.split('/').collect();
            for i in 1..parts.len() {
                let dir = parts[..i].join("/");
                if dir.is_empty() || index.contains_key(&dir) {
                    continue;
                }
                index.insert(dir.clone(), entries.len());
                entries.push(Entry { path: dir, is_directory: true, size: 0, data: None });
            }
        }
        Self { entries, index }
    }

    /// 원본 `getNode`: `(경로, 디렉터리인가, 크기)`.
    pub fn get_node(&self, sub: &str) -> Option<(String, bool, usize)> {
        let n = normalize_lookup_path(sub)?;
        if n.is_empty() {
            return Some((String::new(), true, 0));
        }
        let e = &self.entries[*self.index.get(&n)?];
        Some((e.path.clone(), e.is_directory, e.size))
    }

    /// 원본 `listDirectory`.
    pub fn list_directory(&self, sub: &str) -> Result<Vec<DirEntry>, ToolError> {
        let n = normalize_lookup_path(sub).ok_or_else(|| ToolError::new("Archive path cannot contain '..'"))?;
        if !n.is_empty() {
            let e = self.index.get(&n).map(|i| &self.entries[*i]).ok_or_else(|| ToolError::new(format!("Archive path '{n}' not found")))?;
            if !e.is_directory {
                return Err(ToolError::new(format!("Archive path '{n}' is not a directory")));
            }
        }
        let prefix = if n.is_empty() { String::new() } else { format!("{n}/") };
        let mut children: Vec<(String, DirEntry)> = Vec::new();
        for e in &self.entries {
            if !n.is_empty() && (!e.path.starts_with(&prefix) || e.path == n) {
                continue;
            }
            let relative = if n.is_empty() { e.path.as_str() } else { &e.path[prefix.len()..] };
            let next = relative.split('/').next().unwrap_or("");
            if next.is_empty() {
                continue;
            }
            let child_path = if n.is_empty() { next.to_string() } else { format!("{n}/{next}") };
            if children.iter().any(|(p, _)| *p == child_path) {
                continue;
            }
            let child = self.index.get(&child_path).map(|i| &self.entries[*i]);
            let is_directory = child.map_or_else(|| relative.contains('/'), |c| c.is_directory);
            let size = if is_directory { 0 } else { child.map_or(e.size, |c| c.size) };
            children.push((child_path, DirEntry { name: next.to_string(), is_directory, size }));
        }
        let mut out: Vec<DirEntry> = children.into_iter().map(|(_, d)| d).collect();
        out.sort_by_key(|d| collation_key(&d.name));
        Ok(out)
    }

    /// 원본 `readFile`: `(경로, 크기, 바이트)`.
    pub fn read_file(&self, sub: &str) -> Result<(String, usize, &[u8]), ToolError> {
        let n = normalize_lookup_path(sub).unwrap_or_default();
        if n.is_empty() {
            return Err(ToolError::new("Archive file path is required"));
        }
        let e = self.index.get(&n).map(|i| &self.entries[*i]).ok_or_else(|| ToolError::new(format!("Archive file '{n}' not found")))?;
        if e.is_directory {
            return Err(ToolError::new(format!("Archive path '{n}' is a directory")));
        }
        let data = e.data.as_deref().ok_or_else(|| ToolError::new(format!("Archive file '{n}' has no readable storage")))?;
        Ok((e.path.clone(), e.size, data))
    }
}

/// 원본 `openArchive`.
pub(super) fn open_archive(path: &std::path::Path) -> Result<Archive, ToolError> {
    let path_text = path.to_string_lossy();
    let format = format_from_path(&path_text).ok_or_else(|| ToolError::new(format!("Unsupported archive format: {path_text}")))?;
    let meta = std::fs::metadata(path).map_err(|e| ToolError::new(e.to_string()))?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(ToolError::new(format!("Archive too large to open: {path_text} is {} bytes (limit {MAX_ARCHIVE_BYTES}). Extract a subset with a dedicated tool.", meta.len())));
    }
    let bytes = std::fs::read(path).map_err(|e| ToolError::new(e.to_string()))?;
    let entries = match format {
        Format::Zip => super::read_archive_zip::read_entries(&bytes)?,
        Format::Tar => read_tar_entries(bytes, false)?,
        Format::TarGz => read_tar_entries(bytes, true)?,
    };
    Ok(Archive::new(entries))
}
