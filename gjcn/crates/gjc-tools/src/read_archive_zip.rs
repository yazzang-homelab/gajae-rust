//! ZIP 읽기(원본 `archive-reader.ts`의 `readZipDirectory`·`validateZipLocalEntry`·`readZipEntries`, 같은 검증 순서와 같은 오류 문구).
//! 압축 풀기는 `flate2`의 raw deflate를 쓴다(원본은 fflate).

use std::io::Read;

use gjc_core::ToolError;

use super::read_archive::{
    Entry, MAX_ARCHIVE_ENTRY_BYTES, MAX_ARCHIVE_ENTRY_COUNT, MAX_ARCHIVE_PATH_DEPTH, MAX_ARCHIVE_TOTAL_BYTES, archive_entry_depth, archive_limit_error, is_directory_name, normalize_entry_path,
};

const EOCD: u32 = 0x0605_4b50;
const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const ZIP64_EOCD: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;
const DIGITAL_SIGNATURE: u32 = 0x0505_4b50;
const U16_MAX: u64 = 0xffff;
const U32_MAX: u64 = 0xffff_ffff;
const MAX_SAFE: u64 = (1 << 53) - 1;

fn invalid() -> ToolError {
    ToolError::new("Invalid ZIP archive")
}

struct DirEntry {
    name: String,
    name_bytes: Vec<u8>,
    flags: u16,
    compression: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_offset: u64,
}

struct View<'a>(&'a [u8]);

impl View<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn u16(&self, at: u64) -> u16 {
        let a = at as usize;
        u16::from_le_bytes([self.0[a], self.0[a + 1]])
    }
    fn u32(&self, at: u64) -> u32 {
        let a = at as usize;
        u32::from_le_bytes([self.0[a], self.0[a + 1], self.0[a + 2], self.0[a + 3]])
    }
    fn u64(&self, at: u64) -> u64 {
        let a = at as usize;
        let mut b = [0u8; 8];
        b.copy_from_slice(&self.0[a..a + 8]);
        u64::from_le_bytes(b)
    }
    /// 원본 `requireZipRange`.
    fn require(&self, offset: u64, length: u64, end: Option<u64>) -> Result<(), ToolError> {
        let end = end.unwrap_or(self.len());
        match offset.checked_add(length) {
            Some(stop) if stop <= end && offset <= MAX_SAFE && length <= MAX_SAFE => Ok(()),
            _ => Err(invalid()),
        }
    }
    /// 원본 `zipUint64`.
    fn zip_u64(&self, offset: u64, end: u64) -> Result<u64, ToolError> {
        self.require(offset, 8, Some(end))?;
        let v = self.u64(offset);
        if v > MAX_SAFE { Err(invalid()) } else { Ok(v) }
    }
}

#[derive(Default, Clone, Copy)]
struct Needs {
    uncompressed: bool,
    compressed: bool,
    local_offset: bool,
    disk: bool,
}

#[derive(Default)]
struct Zip64Values {
    uncompressed: Option<u64>,
    compressed: Option<u64>,
    local_offset: Option<u64>,
    disk: Option<u32>,
}

/// 원본 `parseZip64Extra`.
fn parse_zip64_extra(view: &View, start: u64, length: u64, needs: Needs) -> Result<Zip64Values, ToolError> {
    let end = start + length;
    view.require(start, length, None)?;
    let mut zip64: Option<(u64, u64)> = None;
    let mut offset = start;
    while offset < end {
        view.require(offset, 4, Some(end))?;
        let id = view.u16(offset);
        let field_length = u64::from(view.u16(offset + 2));
        let field_start = offset + 4;
        view.require(field_start, field_length, Some(end))?;
        if id == 0x0001 {
            if zip64.is_some() {
                return Err(invalid());
            }
            zip64 = Some((field_start, field_start + field_length));
        }
        offset = field_start + field_length;
    }
    let needs_zip64 = needs.uncompressed || needs.compressed || needs.local_offset || needs.disk;
    let Some((zstart, zend)) = zip64 else {
        if needs_zip64 {
            return Err(invalid());
        }
        return Ok(Zip64Values::default());
    };
    let mut values = Zip64Values::default();
    let mut offset = zstart;
    if needs.uncompressed {
        values.uncompressed = Some(view.zip_u64(offset, zend)?);
        offset += 8;
    }
    if needs.compressed {
        values.compressed = Some(view.zip_u64(offset, zend)?);
        offset += 8;
    }
    if needs.local_offset {
        values.local_offset = Some(view.zip_u64(offset, zend)?);
        offset += 8;
    }
    if needs.disk {
        view.require(offset, 4, Some(zend))?;
        values.disk = Some(view.u32(offset));
    }
    Ok(values)
}

/// 원본 `decodeZipName`: UTF-8 플래그가 없으면 바이트를 그대로 글자(Latin-1)로 본다.
fn decode_name(bytes: &[u8], flags: u16) -> String {
    if flags & 0x0800 != 0 { String::from_utf8_lossy(bytes).into_owned() } else { bytes.iter().map(|&b| b as char).collect() }
}

/// 원본 `zipDescriptorEnd`.
fn descriptor_end(view: &View, start: u64, end: u64, entry: &DirEntry, zip64_sizes: bool) -> Result<u64, ToolError> {
    let matches = |has_signature: bool| -> Option<u64> {
        let mut offset = start;
        if has_signature {
            if offset + 4 > end || view.u32(offset) != DESCRIPTOR {
                return None;
            }
            offset += 4;
        }
        let size_length = if zip64_sizes { 8 } else { 4 };
        if offset + 4 + size_length * 2 > end {
            return None;
        }
        if view.u32(offset) != entry.crc32 {
            return None;
        }
        let read = |at: u64| if zip64_sizes { view.u64(at) } else { u64::from(view.u32(at)) };
        if read(offset + 4) != entry.compressed_size || read(offset + 4 + size_length) != entry.uncompressed_size {
            return None;
        }
        Some(offset + 4 + size_length * 2)
    };
    matches(true).or_else(|| matches(false)).ok_or_else(invalid)
}

/// 원본 `validateZipLocalEntry`: `(수정한 항목의 local_offset, 끝 위치)`.
fn validate_local(view: &View, entry: &DirEntry, correction: u64, central_start: u64) -> Result<(u64, u64), ToolError> {
    let local_offset = entry.local_offset + correction;
    view.require(local_offset, 30, Some(central_start))?;
    if view.u32(local_offset) != LOCAL {
        return Err(invalid());
    }
    let flags = view.u16(local_offset + 6);
    let compression = view.u16(local_offset + 8);
    let crc32 = view.u32(local_offset + 14);
    let compressed32 = u64::from(view.u32(local_offset + 18));
    let uncompressed32 = u64::from(view.u32(local_offset + 22));
    let name_length = u64::from(view.u16(local_offset + 26));
    let extra_length = u64::from(view.u16(local_offset + 28));
    let name_start = local_offset + 30;
    let extra_start = name_start + name_length;
    view.require(name_start, name_length + extra_length, Some(central_start))?;
    if flags != entry.flags || compression != entry.compression || view.0[name_start as usize..extra_start as usize] != entry.name_bytes[..] {
        return Err(invalid());
    }
    let zip64_sizes = compressed32 == U32_MAX || uncompressed32 == U32_MAX;
    let zip64 = parse_zip64_extra(view, extra_start, extra_length, Needs { uncompressed: uncompressed32 == U32_MAX, compressed: compressed32 == U32_MAX, ..Needs::default() })?;
    let compressed = if compressed32 == U32_MAX { zip64.compressed } else { Some(compressed32) };
    let uncompressed = if uncompressed32 == U32_MAX { zip64.uncompressed } else { Some(uncompressed32) };
    let (Some(compressed), Some(uncompressed)) = (compressed, uncompressed) else { return Err(invalid()) };
    let has_descriptor = flags & 0x0008 != 0;
    if has_descriptor {
        if crc32 != 0 && crc32 != entry.crc32 {
            return Err(invalid());
        }
        if compressed != 0 && compressed != entry.compressed_size {
            return Err(invalid());
        }
        if uncompressed != 0 && uncompressed != entry.uncompressed_size {
            return Err(invalid());
        }
    } else if crc32 != entry.crc32 || compressed != entry.compressed_size || uncompressed != entry.uncompressed_size {
        return Err(invalid());
    }
    let data_start = extra_start + extra_length;
    let data_end = data_start + entry.compressed_size;
    if data_end > central_start {
        return Err(invalid());
    }
    let end_offset = if has_descriptor { descriptor_end(view, data_end, central_start, entry, zip64_sizes)? } else { data_end };
    Ok((local_offset, end_offset))
}

/// 원본 `readZipDirectory`.
fn read_directory(bytes: &[u8]) -> Result<Vec<DirEntry>, ToolError> {
    let view = View(bytes);
    let len = view.len();
    let search_start = len.saturating_sub(22 + U16_MAX);
    let mut last_error: Option<ToolError> = None;
    if len >= 22 {
        for offset in search_start..=len - 22 {
            if view.u32(offset) != EOCD {
                continue;
            }
            let comment_length = u64::from(view.u16(offset + 20));
            if offset + 22 + comment_length != len {
                continue;
            }
            match parse_directory_at(bytes, &view, offset) {
                Ok(v) => return Ok(v),
                Err(e) => last_error = Some(e),
            }
        }
    }
    Err(last_error.unwrap_or_else(invalid))
}

/// 원본 `parseZipDirectoryAt`.
fn parse_directory_at(bytes: &[u8], view: &View, end_offset: u64) -> Result<Vec<DirEntry>, ToolError> {
    let disk = view.u16(end_offset + 4);
    let central_disk = view.u16(end_offset + 6);
    let entries_on_disk16 = u64::from(view.u16(end_offset + 8));
    let entry_count16 = u64::from(view.u16(end_offset + 10));
    let central_size32 = u64::from(view.u32(end_offset + 12));
    let central_offset32 = u64::from(view.u32(end_offset + 16));
    if disk != 0 || central_disk != 0 || (entries_on_disk16 != U16_MAX && entries_on_disk16 != entry_count16) {
        return Err(invalid());
    }
    let needs_zip64 = entries_on_disk16 == U16_MAX || entry_count16 == U16_MAX || central_size32 == U32_MAX || central_offset32 == U32_MAX;
    let has_locator = end_offset >= 20 && view.u32(end_offset - 20) == ZIP64_LOCATOR;
    let locator_offset = end_offset.wrapping_sub(20);
    if needs_zip64 && !has_locator {
        return Err(invalid());
    }
    let (entry_count, central_size, central_offset, central_end);
    if has_locator {
        let locator_disk = view.u32(locator_offset + 4);
        let zip64_end = view.zip_u64(locator_offset + 8, locator_offset + 20)?;
        let total_disks = view.u32(locator_offset + 16);
        if locator_disk != 0 || total_disks != 1 {
            return Err(invalid());
        }
        view.require(zip64_end, 56, Some(locator_offset))?;
        if view.u32(zip64_end) != ZIP64_EOCD {
            return Err(invalid());
        }
        let record_size = view.zip_u64(zip64_end + 4, locator_offset)?;
        if record_size < 44 || zip64_end + 12 + record_size != locator_offset {
            return Err(invalid());
        }
        if view.u32(zip64_end + 16) != 0 || view.u32(zip64_end + 20) != 0 {
            return Err(invalid());
        }
        let entries_on_disk = view.zip_u64(zip64_end + 24, locator_offset)?;
        entry_count = view.zip_u64(zip64_end + 32, locator_offset)?;
        central_size = view.zip_u64(zip64_end + 40, locator_offset)?;
        central_offset = view.zip_u64(zip64_end + 48, locator_offset)?;
        if entries_on_disk != entry_count {
            return Err(invalid());
        }
        if (entries_on_disk16 != U16_MAX && entries_on_disk16 != entries_on_disk)
            || (entry_count16 != U16_MAX && entry_count16 != entry_count)
            || (central_size32 != U32_MAX && central_size32 != central_size)
            || (central_offset32 != U32_MAX && central_offset32 != central_offset)
        {
            return Err(invalid());
        }
        central_end = zip64_end;
    } else {
        entry_count = entry_count16;
        central_size = central_size32;
        central_offset = central_offset32;
        central_end = end_offset;
    }
    if entry_count > MAX_ARCHIVE_ENTRY_COUNT as u64 {
        return Err(archive_limit_error("count", ""));
    }
    if central_size > central_end {
        return Err(invalid());
    }
    let central_start = central_end - central_size;
    if central_start < central_offset {
        return Err(invalid());
    }
    let correction = central_start - central_offset;

    let mut entries: Vec<DirEntry> = Vec::new();
    let mut total_uncompressed = 0u64;
    let mut offset = central_start;
    for _ in 0..entry_count {
        view.require(offset, 46, Some(central_end))?;
        if view.u32(offset) != CENTRAL {
            return Err(invalid());
        }
        let flags = view.u16(offset + 8);
        let compression = view.u16(offset + 10);
        let crc32 = view.u32(offset + 16);
        let compressed32 = u64::from(view.u32(offset + 20));
        let uncompressed32 = u64::from(view.u32(offset + 24));
        let name_length = u64::from(view.u16(offset + 28));
        let extra_length = u64::from(view.u16(offset + 30));
        let comment_length = u64::from(view.u16(offset + 32));
        let disk_start16 = u64::from(view.u16(offset + 34));
        let local_offset32 = u64::from(view.u32(offset + 42));
        let name_start = offset + 46;
        let extra_start = name_start + name_length;
        let record_length = 46 + name_length + extra_length + comment_length;
        view.require(offset, record_length, Some(central_end))?;
        let z = parse_zip64_extra(
            view,
            extra_start,
            extra_length,
            Needs { uncompressed: uncompressed32 == U32_MAX, compressed: compressed32 == U32_MAX, local_offset: local_offset32 == U32_MAX, disk: disk_start16 == U16_MAX },
        )?;
        let uncompressed = if uncompressed32 == U32_MAX { z.uncompressed } else { Some(uncompressed32) };
        let compressed = if compressed32 == U32_MAX { z.compressed } else { Some(compressed32) };
        let local_offset = if local_offset32 == U32_MAX { z.local_offset } else { Some(local_offset32) };
        let disk_start = if disk_start16 == U16_MAX { z.disk.map(u64::from) } else { Some(disk_start16) };
        let (Some(uncompressed_size), Some(compressed_size), Some(local_offset), Some(0)) = (uncompressed, compressed, local_offset, disk_start) else { return Err(invalid()) };
        let name_bytes = bytes[name_start as usize..extra_start as usize].to_vec();
        let name = decode_name(&name_bytes, flags);
        if uncompressed_size > MAX_ARCHIVE_ENTRY_BYTES as u64 {
            return Err(archive_limit_error("entry", &name));
        }
        total_uncompressed += uncompressed_size;
        if total_uncompressed > MAX_ARCHIVE_TOTAL_BYTES as u64 {
            return Err(archive_limit_error("total", ""));
        }
        entries.push(DirEntry { name, name_bytes, flags, compression, crc32, compressed_size, uncompressed_size, local_offset });
        offset += record_length;
    }
    if offset < central_end {
        view.require(offset, 6, Some(central_end))?;
        let signature_length = u64::from(view.u16(offset + 4));
        if view.u32(offset) != DIGITAL_SIGNATURE || offset + 6 + signature_length != central_end {
            return Err(invalid());
        }
        offset = central_end;
    }
    if offset != central_end {
        return Err(invalid());
    }
    let mut local: Vec<(DirEntry, u64)> = Vec::new();
    for e in entries {
        let (local_offset, end) = validate_local(view, &e, correction, central_start)?;
        local.push((DirEntry { local_offset, ..e }, end));
    }
    local.sort_by_key(|(e, _)| e.local_offset);
    for i in 1..local.len() {
        if local[i].0.local_offset < local[i - 1].1 {
            return Err(invalid());
        }
    }
    Ok(local.into_iter().map(|(e, _)| e).collect())
}

/// 원본 `readZipEntries`: 검증한 항목을 풀어 `Entry` 목록으로(같은 경로는 뒤가 이긴다).
pub(super) fn read_entries(bytes: &[u8]) -> Result<Vec<Entry>, ToolError> {
    let directory = read_directory(bytes)?;
    let view = View(bytes);
    let mut total_uncompressed = 0usize;
    let mut entries: Vec<Entry> = Vec::new();
    for expected in &directory {
        let Some(path) = normalize_entry_path(&expected.name) else { continue };
        if archive_entry_depth(&expected.name) > MAX_ARCHIVE_PATH_DEPTH {
            return Err(archive_limit_error("depth", &expected.name));
        }
        let is_dir = is_directory_name(&expected.name);
        let name_length = u64::from(view.u16(expected.local_offset + 26));
        let extra_length = u64::from(view.u16(expected.local_offset + 28));
        let data_start = expected.local_offset + 30 + name_length + extra_length;
        let data_end = data_start + expected.compressed_size;
        if data_end > view.len() {
            return Err(invalid());
        }
        let compressed = &bytes[data_start as usize..data_end as usize];
        let data: Vec<u8> = match expected.compression {
            0 => {
                check_budget(compressed.len(), 0, total_uncompressed, &path)?;
                compressed.to_vec()
            }
            8 => {
                let mut out: Vec<u8> = Vec::new();
                let mut decoder = flate2::read::DeflateDecoder::new(compressed);
                let mut buf = [0u8; 8192];
                loop {
                    let n = decoder.read(&mut buf).map_err(|e| ToolError::new(e.to_string()))?;
                    if n == 0 {
                        break;
                    }
                    check_budget(n, out.len(), total_uncompressed, &path)?;
                    out.extend_from_slice(&buf[..n]);
                }
                out
            }
            _ => return Err(invalid()),
        };
        total_uncompressed += data.len();
        if data.len() as u64 != expected.uncompressed_size {
            return Err(invalid());
        }
        let size = if is_dir { 0 } else { data.len() };
        entries.push(Entry { path, is_directory: is_dir, size, data: (!is_dir).then_some(data) });
    }
    // 같은 경로는 마지막 항목이 이긴다(원본 `reduce(map.set)`: 처음 자리, 마지막 값).
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::HashMap<String, Entry> = std::collections::HashMap::new();
    for e in entries {
        if !map.contains_key(&e.path) {
            order.push(e.path.clone());
        }
        map.insert(e.path.clone(), e);
    }
    Ok(order.into_iter().filter_map(|p| map.remove(&p)).collect())
}

/// 원본 `take`의 한도 검사.
fn check_budget(size: usize, entry_bytes: usize, total: usize, path: &str) -> Result<(), ToolError> {
    if entry_bytes + size > MAX_ARCHIVE_ENTRY_BYTES {
        return Err(archive_limit_error("entry", path));
    }
    if total + entry_bytes + size > MAX_ARCHIVE_TOTAL_BYTES {
        return Err(archive_limit_error("total", ""));
    }
    Ok(())
}
