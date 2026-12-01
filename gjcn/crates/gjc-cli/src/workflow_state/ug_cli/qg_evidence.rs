//! 품질 게이트 `executorQa` 증거 검사(원본 `ultragoal-runtime.ts`의 행·링크 검사 도우미와 `ultragoal-evidence.ts`).
//!
//! 원본 배포판(컴파일된 Bun 바이너리)처럼 CLI 재생은 실행하지 않는다: 재생 기록을 다 검사한 뒤
//! "compiled GJC runtime" 오류로 멈춘다(`resolveCliReplayCommand`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value};

use crate::workflow_state::ralplan;

pub(super) type Obj = Map<String, Value>;
pub(super) type Res<T> = Result<T, String>;

pub(super) const PASSED: &str = "passed";
const NOT_APPLICABLE: &str = "not_applicable";
const MIN_SUBSTANTIVE_EVIDENCE_WORDS: usize = 5;
const MIN_SUBSTANTIVE_EVIDENCE_CHARS: usize = 32;

// ───────────────────────────── 값 도우미 ─────────────────────────────

/// 원본 `qualityGateObject`.
pub(super) fn obj(v: Option<&Value>) -> Option<&Obj> {
    v.and_then(Value::as_object)
}

/// 원본 `nonEmptyString`(앞뒤 공백을 깎는다).
pub(super) fn nes(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `exactNonEmptyString`.
pub(super) fn exact_nes(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 원본 `stringArray`(모두 글이면 깎아서).
pub(super) fn string_array(v: Option<&Value>) -> Option<Vec<String>> {
    let a = v?.as_array()?;
    a.iter().map(|x| x.as_str().map(|s| s.trim().to_string())).collect()
}

/// 원본 `nonEmptyStringArray`(깎지 않은 글을 돌려준다).
pub(super) fn nes_array(v: Option<&Value>) -> Option<Vec<String>> {
    let a = v?.as_array()?;
    let strings: Vec<String> = a.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string).collect();
    (strings.len() == a.len() && !strings.is_empty()).then_some(strings)
}

/// JS `=== 1`(1.0도 1이다).
pub(super) fn is_one(v: Option<&Value>) -> bool {
    v.and_then(Value::as_f64) == Some(1.0)
}

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub(super) fn require_non_empty_string(v: Option<&Value>, field: &str) -> Res<()> {
    if nes(v).is_none() {
        return Err(format!("qualityGate {field} must be a non-empty string"));
    }
    Ok(())
}

pub(super) fn require_empty_blockers(v: Option<&Value>, field: &str) -> Res<()> {
    if !v.and_then(Value::as_array).is_some_and(Vec::is_empty) {
        return Err(format!("qualityGate {field} must be an empty blockers array"));
    }
    Ok(())
}

pub(super) fn require_object<'a>(v: Option<&'a Value>, field: &str) -> Res<&'a Obj> {
    obj(v).ok_or_else(|| format!("qualityGate {field} must be an object"))
}

pub(super) fn require_object_array<'a>(v: Option<&'a Value>, field: &str) -> Res<Vec<&'a Obj>> {
    let Some(a) = v.and_then(Value::as_array).filter(|a| !a.is_empty()) else {
        return Err(format!("qualityGate {field} must be a non-empty object array"));
    };
    a.iter().enumerate().map(|(i, item)| require_object(Some(item), &format!("{field}[{i}]"))).collect()
}

/// 원본 `requiredStringField`.
pub(super) fn required_string_field(row: &Obj, key: &str, field: &str) -> Res<String> {
    if let Some(v) = nes(row.get(key)) {
        return Ok(v);
    }
    let hint = if key == "obligation" && nes(row.get("description")).is_some() { "; found description, but complete-checkpoint contractCoverage rows require obligation" } else { "" };
    Err(format!("qualityGate {field}.{key} must be a non-empty string{hint}"))
}

fn optional_status_field(row: &Obj, field: &str) -> Res<Option<String>> {
    if row.get("status").is_none() {
        return Ok(None);
    }
    let status = required_string_field(row, "status", field)?.to_lowercase();
    if status == "todo" {
        return Err(format!("qualityGate {field}.status must not be todo"));
    }
    Ok(Some(status))
}

fn require_proof_status(status: &str, field: &str) -> Res<()> {
    if !["covered", "passed", "verified", NOT_APPLICABLE].contains(&status) {
        return Err(format!("qualityGate {field}.status must be covered, passed, verified, or not_applicable"));
    }
    Ok(())
}

fn require_success_status(status: &str, field: &str) -> Res<()> {
    require_proof_status(status, field)?;
    if status == NOT_APPLICABLE {
        return Err(format!("qualityGate {field}.status must be covered, passed, or verified"));
    }
    Ok(())
}

fn require_successful_row_outcome(row: &Obj, field: &str) -> Res<()> {
    let mut statuses = Vec::new();
    if let Some(s) = optional_status_field(row, field)? {
        statuses.push(s);
    }
    for key in ["verdict", "result"] {
        if let Some(s) = nes(row.get(key)) {
            statuses.push(s.to_lowercase());
        }
    }
    if statuses.is_empty() {
        return Err(format!("qualityGate {field}.verdict must be a non-empty string"));
    }
    statuses.iter().try_for_each(|s| require_success_status(s, field))
}

pub(super) fn require_string_links(v: Option<&Value>, field: &str) -> Res<Vec<String>> {
    nes_array(v).map(|a| a.iter().map(|s| s.trim().to_string()).collect()).ok_or_else(|| format!("qualityGate {field} must be a non-empty string array"))
}

fn optional_string_links(row: &Obj, key: &str, field: &str) -> Res<Option<Vec<String>>> {
    if row.get(key).is_none() {
        return Ok(None);
    }
    require_string_links(row.get(key), &format!("{field}.{key}")).map(Some)
}

type IdMap<'a> = HashMap<String, &'a Obj>;

fn build_row_id_map<'a>(rows: &[&'a Obj], field: &str) -> Res<IdMap<'a>> {
    let mut ids = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        let id = required_string_field(row, "id", &format!("{field}[{i}]"))?;
        if ids.contains_key(&id) {
            return Err(format!("qualityGate {field} contains duplicate id {id}"));
        }
        ids.insert(id, *row);
    }
    Ok(ids)
}

fn require_resolved_links(ids: &[String], map: &IdMap, field: &str) -> Res<()> {
    match ids.iter().find(|id| !map.contains_key(*id)) {
        Some(id) => Err(format!("qualityGate {field} references unknown id {id}")),
        None => Ok(()),
    }
}

fn successful_linked_rows<'a>(ids: &[String], map: &IdMap<'a>, field: &str, contract_ref: &str) -> Res<Vec<&'a Obj>> {
    let mut rows = Vec::new();
    for id in ids {
        let row = map.get(id).ok_or_else(|| format!("qualityGate {field} references unknown id {id}"))?;
        require_successful_row_outcome(row, &format!("{field}.{id}"))?;
        if required_string_field(row, "contractRef", &format!("{field}.{id}"))? != contract_ref {
            return Err(format!("qualityGate {field}.{id}.contractRef must match {contract_ref}"));
        }
        rows.push(*row);
    }
    Ok(rows)
}

fn normalized_kind(row: &Obj) -> Res<String> {
    Ok(required_string_field(row, "kind", "executorQa.artifactRefs[]")?.to_lowercase().replace('_', "-"))
}

fn kind_matches(kind: &str, words: &[&str]) -> bool {
    words.iter().any(|w| kind.contains(w))
}

// ───────────────────────────── 표면 ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Family {
    Web,
    Cli,
    Native,
    ApiPackage,
    AlgorithmMath,
    Unknown,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Family::Web => "web",
            Family::Cli => "cli",
            Family::Native => "native",
            Family::ApiPackage => "api-package",
            Family::AlgorithmMath => "algorithm-math",
            Family::Unknown => "unknown",
        }
    }
    fn live(self) -> bool {
        matches!(self, Family::Web | Family::Cli | Family::Native)
    }
}

fn surface_token(value: &str) -> String {
    value.to_lowercase().replace('_', "-").trim().to_string()
}

/// 원본 `surfaceFamily`.
pub(super) fn surface_family(value: &str) -> Family {
    let n = surface_token(value);
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&["computer", "computer-use", "desktop-input", "native-input", "native", "desktop", "tui"]) {
        Family::Native
    } else if has(&["gui", "web", "browser", "ui", "visual"]) {
        Family::Web
    } else if has(&["cli", "terminal", "command"]) {
        Family::Cli
    } else if has(&["api", "package", "library", "sdk"]) {
        Family::ApiPackage
    } else if has(&["algorithm", "math", "mathematical", "equation"]) {
        Family::AlgorithmMath
    } else {
        Family::Unknown
    }
}

fn format_kinds(ids: &[String], kinds: &[String]) -> String {
    if ids.is_empty() {
        return "none".into();
    }
    ids.iter().enumerate().map(|(i, id)| format!("{id}={}", kinds.get(i).map_or("<missing-kind>", String::as_str))).collect::<Vec<_>>().join(", ")
}

fn format_words(words: &[&str]) -> String {
    words.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(", ")
}

fn surface_compatibility(surface: &str, ids: &[String], refs: &IdMap, field: &str) -> Res<()> {
    let family = surface_family(surface);
    let kinds: Vec<String> = ids.iter().map(|id| normalized_kind(refs[id])).collect::<Res<_>>()?;
    if family == Family::Web {
        let browser = ["browser", "playwright", "pandawright", "automation"];
        let visual = ["screenshot", "image", "visual"];
        if !kinds.iter().any(|k| kind_matches(k, &browser)) || !kinds.iter().any(|k| kind_matches(k, &visual)) {
            return Err(format!(
                "qualityGate {field} for GUI/web surfaces must reference browser automation plus screenshot or image-verdict artifacts; surface \"{surface}\" expected one artifact kind containing one of {} and one containing one of {}; actual artifact kinds: {}",
                format_words(&browser),
                format_words(&visual),
                format_kinds(ids, &kinds)
            ));
        }
        return Ok(());
    }
    let (evidence, label): (&[&str], &str) = match family {
        Family::Cli => (&["cli", "log", "transcript", "terminal", "command", "test-report"], "CLI"),
        Family::Native => (&["native", "desktop", "tui", "terminal", "pty", "transcript", "screenshot", "image", "automation"], "native"),
        Family::ApiPackage => (&["api", "package", "consumer", "black-box", "test-report"], "API/package"),
        Family::AlgorithmMath => (&["property", "boundary", "edge", "adversarial", "failure", "math", "algorithm", "test-report"], "algorithm/math"),
        _ => return Ok(()),
    };
    if !kinds.iter().any(|k| kind_matches(k, evidence)) {
        return Err(format!(
            "qualityGate {field} for {label} surfaces must reference compatible artifact kinds; surface \"{surface}\" expected at least one artifact kind containing one of {}; actual artifact kinds: {}",
            format_words(evidence),
            format_kinds(ids, &kinds)
        ));
    }
    Ok(())
}

/// 원본 `isSubstantiveEvidence`.
fn is_substantive(value: &str) -> bool {
    let trimmed = value.trim();
    if js_len(trimmed) < MIN_SUBSTANTIVE_EVIDENCE_CHARS {
        return false;
    }
    let words = trimmed.split_whitespace().filter(|w| w.chars().any(|c| c.is_ascii_alphanumeric())).count();
    if words < MIN_SUBSTANTIVE_EVIDENCE_WORDS {
        return false;
    }
    !["todo", "tbd", "n/a", "na", "none", "placeholder", "empty", "stub"].contains(&trimmed.to_lowercase().as_str())
}

/// 원본 `hasTypedVerifiedReceipt`.
fn has_typed_verified_receipt(v: Option<&Value>) -> bool {
    let Some(r) = obj(v) else { return false };
    let first = |keys: &[&str]| keys.iter().find_map(|k| nes(r.get(*k)));
    let status = first(&["status", "verdict"]).unwrap_or_default().to_lowercase();
    first(&["type", "kind", "receiptType"]).is_some() && first(&["id", "receiptId", "ref"]).is_some() && (status == "verified" || status == "passed")
}

// ───────────────────────────── 산출물 파일 ─────────────────────────────

/// 원본 `resolveExistingArtifactPathUnderCwd`: 없으면 `None`.
fn resolve_artifact(cwd: &Path, value: Option<&Value>, field: &str) -> Res<Option<PathBuf>> {
    let Some(rel) = nes(value) else { return Ok(None) };
    let root = ralplan::normalize(cwd);
    let lexical = ralplan::normalize(&root.join(&rel));
    if !lexical.starts_with(&root) {
        return Err(format!("qualityGate {field} artifact path must resolve under the repository cwd"));
    }
    let (Ok(real_root), Ok(resolved)) = (fs::canonicalize(&root), fs::canonicalize(&lexical)) else { return Ok(None) };
    if !resolved.starts_with(&real_root) {
        return Err(format!("qualityGate {field} artifact path must not escape the repository cwd through symlinks"));
    }
    match fs::metadata(&resolved) {
        Ok(m) if m.is_file() => Ok(Some(resolved)),
        Ok(_) => Err(format!("qualityGate {field} artifact path must reference a regular file")),
        Err(_) => Ok(None),
    }
}

fn has_existing_non_empty(cwd: &Path, value: Option<&Value>) -> Res<bool> {
    Ok(resolve_artifact(cwd, value, "artifact")?.and_then(|p| fs::metadata(p).ok()).is_some_and(|m| m.len() > 0))
}

fn read_artifact_bytes(cwd: &Path, row: &Obj, field: &str) -> Res<Option<Vec<u8>>> {
    let Some(path) = resolve_artifact(cwd, row.get("path"), field)? else { return Ok(None) };
    match fs::read(&path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("qualityGate {field} artifact could not be read: {e}")),
    }
}

// ───────────────────────────── 화면 갈무리 ─────────────────────────────

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xedb8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    crc ^ 0xffff_ffff
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn be16(b: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([b[at], b[at + 1]]))
}

/// zlib 흐름을 끝까지 풀어야 성공(Node `inflateSync`).
fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut d = flate2::Decompress::new(true);
    let mut out = Vec::with_capacity(data.len().saturating_mul(4).max(64));
    loop {
        if out.len() == out.capacity() {
            out.reserve(out.capacity());
        }
        let (before_in, before_out) = (d.total_in(), d.total_out());
        let consumed = usize::try_from(before_in).ok()?;
        if d.decompress_vec(&data[consumed..], &mut out, flate2::FlushDecompress::None).ok()? == flate2::Status::StreamEnd {
            return Some(out);
        }
        // 출력 자리가 남았는데 더 나아가지 못하면 입력이 잘린 것이다.
        if out.len() < out.capacity() && d.total_in() == before_in && d.total_out() == before_out {
            return None;
        }
    }
}

struct Dims {
    width: usize,
    height: usize,
    header: usize,
    sample: Option<Vec<u8>>,
}

/// 원본 `parsePngDimensions`.
fn parse_png(b: &[u8]) -> Option<Dims> {
    if b.len() < 45 || b[..8] != [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] {
        return None;
    }
    let mut off = 8;
    let (mut width, mut height) = (0usize, 0usize);
    let (mut saw_ihdr, mut saw_idat) = (false, false);
    let mut idat = Vec::new();
    while off + 12 <= b.len() {
        let start = off;
        let len = be32(b, off) as usize;
        off += 4;
        let kind = &b[off..off + 4];
        off += 4;
        if off + len + 4 > b.len() {
            return None;
        }
        let data = &b[off..off + len];
        off += len;
        let expected = be32(b, off);
        off += 4;
        if crc32(&b[start + 4..off - 4]) != expected {
            return None;
        }
        if !saw_ihdr {
            if kind != b"IHDR" || len != 13 {
                return None;
            }
            width = be32(data, 0) as usize;
            height = be32(data, 4) as usize;
            if width == 0 || height == 0 || data[8] != 8 || ![2, 6].contains(&data[9]) || data[10] != 0 || data[11] != 0 || data[12] != 0 {
                return None;
            }
            saw_ihdr = true;
        } else if kind == b"IHDR" {
            return None;
        }
        if kind == b"IDAT" {
            if len == 0 {
                return None;
            }
            saw_idat = true;
            idat.extend_from_slice(data);
        }
        if kind == b"IEND" {
            if len != 0 || !saw_idat || off != b.len() {
                return None;
            }
            return inflate(&idat).map(|s| Dims { width, height, header: 8, sample: Some(s) });
        }
    }
    None
}

fn jpeg_standalone(m: u8) -> bool {
    matches!(m, 0x01 | 0xd0..=0xd7)
}

/// 원본 `parseJpegDimensions`.
fn parse_jpeg(b: &[u8]) -> Option<Dims> {
    if b.len() < 8 || b[0] != 0xff || b[1] != 0xd8 {
        return None;
    }
    let mut off = 2;
    let mut dims: Option<(usize, usize)> = None;
    let mut scan_start = None;
    while off < b.len() {
        if b[off] != 0xff {
            return None;
        }
        while off < b.len() && b[off] == 0xff {
            off += 1;
        }
        if off >= b.len() {
            return None;
        }
        let marker = b[off];
        off += 1;
        if marker == 0x00 || marker == 0xd9 {
            return None;
        }
        if jpeg_standalone(marker) {
            continue;
        }
        if off + 2 > b.len() {
            return None;
        }
        let seg = be16(b, off);
        if seg < 2 || off + seg > b.len() {
            return None;
        }
        let end = off + seg;
        if matches!(marker, 0xc0..=0xc2) {
            if seg < 8 {
                return None;
            }
            dims = Some((be16(b, off + 5), be16(b, off + 3)));
        }
        if marker == 0xda {
            if dims.is_none() || end >= b.len() {
                return None;
            }
            scan_start = Some(end);
            break;
        }
        off += seg;
    }
    let ((width, height), start) = (dims?, scan_start?);
    let mut at = start;
    let mut entropy = 0usize;
    while at < b.len() {
        let byte = b[at];
        at += 1;
        if byte != 0xff {
            entropy += 1;
            continue;
        }
        if at >= b.len() {
            return None;
        }
        let marker = b[at];
        at += 1;
        if marker == 0x00 {
            entropy += 1;
            continue;
        }
        if jpeg_standalone(marker) {
            continue;
        }
        if marker == 0xd9 {
            if at != b.len() || entropy < 32 {
                return None;
            }
            return Some(Dims { width, height, header: 0, sample: Some(b[start..at - 2].to_vec()) });
        }
        return None;
    }
    None
}

fn unsupported_format(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("GIF")
    } else if b.starts_with(b"BM") {
        Some("BMP")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("WebP")
    } else {
        None
    }
}

/// 원본 `hasNonUniformImageBytes`.
fn non_uniform(bytes: &[u8], dims: &Dims) -> bool {
    let (source, start) = match &dims.sample {
        Some(s) => (s.as_slice(), 0),
        None => (bytes, dims.header.min(bytes.len())),
    };
    let len = source.len() - start;
    if len < 32 {
        return false;
    }
    let windows: Vec<&[u8]> = (0..64).map(|i| &source[start + (len - 32) * i / 63..][..32]).collect();
    let mut counts = [0usize; 256];
    for w in &windows {
        for &b in *w {
            counts[b as usize] += 1;
        }
    }
    let distinct = counts.iter().filter(|c| **c > 0).count();
    let differing = windows[1..].iter().filter(|w| **w != windows[0]).count();
    let max = counts.iter().copied().max().unwrap_or(0);
    distinct >= 16 && differing >= 8 && (max as f64) / 2048.0 <= 0.95
}

fn validate_screenshot(cwd: &Path, row: &Obj, field: &str) -> Res<bool> {
    let bytes = read_artifact_bytes(cwd, row, field)?.ok_or_else(|| format!("qualityGate {field} screenshot artifact path must resolve to an existing file"))?;
    if bytes.len() < 4096 {
        return Err(format!("qualityGate {field} screenshot artifact must be at least 4096 bytes"));
    }
    if let Some(f) = unsupported_format(&bytes) {
        return Err(format!("qualityGate {field} unsupported/undecodable screenshot format {f}; use PNG or fully marker-validated JPEG"));
    }
    let dims = parse_png(&bytes).or_else(|| parse_jpeg(&bytes)).ok_or_else(|| format!("qualityGate {field} screenshot artifact must be a decodable PNG or JPEG image"))?;
    if dims.width < 320 || dims.height < 180 {
        return Err(format!("qualityGate {field} screenshot artifact must be at least 320x180 pixels"));
    }
    if !non_uniform(&bytes, &dims) {
        return Err(format!("qualityGate {field} screenshot artifact must be non-uniform, not blank, solid, tiny, or placeholder imagery"));
    }
    Ok(true)
}

// ───────────────────────────── 자동화 기록 ─────────────────────────────

/// JS `Number(text)`가 유한한지.
fn js_number(text: &str) -> Option<f64> {
    let t = text.trim();
    let radix = |p: &str, r: u32| t.strip_prefix(p).or_else(|| t.strip_prefix(&p.to_uppercase())).and_then(|d| u64::from_str_radix(d, r).ok()).map(|n| n as f64);
    let n = radix("0x", 16).or_else(|| radix("0o", 8)).or_else(|| radix("0b", 2)).or_else(|| {
        if t.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
            return None;
        }
        t.parse::<f64>().ok()
    })?;
    n.is_finite().then_some(n)
}

/// JS `Date.parse`의 흔한 꼴(ISO·RFC 2822).
fn js_date(text: &str) -> Option<f64> {
    let t = text.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(d.timestamp_millis() as f64);
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc2822(t) {
        return Some(d.timestamp_millis() as f64);
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(t, f) {
            return Some(d.and_local_timezone(chrono::Local).single()?.timestamp_millis() as f64);
        }
    }
    chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp_millis() as f64)
}

fn transcript_timestamp(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) if !s.trim().is_empty() => js_number(s).or_else(|| js_date(s)),
        _ => None,
    }
}

fn validate_automation(cwd: &Path, row: &Obj, field: &str, family: Family) -> Res<bool> {
    let bytes = read_artifact_bytes(cwd, row, field)?.ok_or_else(|| format!("qualityGate {field} automation transcript path must resolve to an existing file"))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let parsed: Value = serde_json::from_str(&text).map_err(|_| format!("qualityGate {field} automation transcript must be valid JSON: SyntaxError: {}", super::js_parse_error(&text)))?;
    let transcript = obj(Some(&parsed)).ok_or_else(|| format!("qualityGate {field} automation transcript must be valid JSON: Error: qualityGate {field}.transcript must be an object"))?;
    if !is_one(transcript.get("schemaVersion")) || !transcript.get("schemaVersion").is_some_and(Value::is_number) {
        return Err(format!("qualityGate {field} automation transcript schemaVersion must be 1"));
    }
    if let Some(surface) = nes(transcript.get("surface"))
        && family != Family::Unknown
        && surface_family(&surface) != family
    {
        return Err(format!("qualityGate {field} automation transcript surface is not compatible with {}", family.name()));
    }
    if nes(transcript.get("tool")).is_none() {
        return Err(format!("qualityGate {field} automation transcript tool must be non-empty"));
    }
    let actions = require_object_array(transcript.get("actions"), &format!("{field}.actions"))?;
    let assertions = match transcript.get("assertions") {
        None => Vec::new(),
        v => require_object_array(v, &format!("{field}.assertions"))?,
    };
    let mut stamps = Vec::new();
    let mut selector_bearing = false;
    for (i, action) in actions.iter().enumerate() {
        let af = format!("{field}.actions[{i}]");
        let kind = required_string_field(action, "type", &af)?.to_lowercase();
        stamps.push(transcript_timestamp(action.get("timestamp")).ok_or_else(|| format!("qualityGate {af}.timestamp must be present and parseable"))?);
        let selector = nes(action.get("selector"));
        if ["click", "fill", "press", "assert", "screenshot", "observe"].contains(&kind.as_str()) && selector.is_none() {
            return Err(format!("qualityGate {af}.selector must be non-empty"));
        }
        if kind == "goto" && nes(action.get("url")).is_none() {
            return Err(format!("qualityGate {af}.url must be non-empty"));
        }
        if kind == "custom" && selector.is_none() && nes(action.get("target")).is_none() {
            return Err(format!("qualityGate {af}.selector or target must be non-empty"));
        }
        selector_bearing |= selector.is_some();
    }
    for (i, assertion) in assertions.iter().enumerate() {
        let af = format!("{field}.assertions[{i}]");
        stamps.push(transcript_timestamp(assertion.get("timestamp")).ok_or_else(|| format!("qualityGate {af}.timestamp must be present and parseable"))?);
        if nes(assertion.get("status")).map(|s| s.to_lowercase()).as_deref() != Some(PASSED) {
            return Err(format!("qualityGate {af}.status must be passed"));
        }
        selector_bearing |= nes(assertion.get("selector")).is_some();
    }
    if stamps.windows(2).any(|w| w[1] < w[0]) {
        return Err(format!("qualityGate {field} automation transcript timestamps must be monotonic non-decreasing"));
    }
    if !selector_bearing {
        return Err(format!("qualityGate {field} automation transcript must include at least one selector-bearing action or assertion"));
    }
    Ok(true)
}

fn validate_pty(cwd: &Path, row: &Obj, field: &str) -> Res<bool> {
    let bytes = read_artifact_bytes(cwd, row, field)?.ok_or_else(|| format!("qualityGate {field} PTY capture path must resolve to an existing file"))?;
    if bytes.len() < 512 {
        return Err(format!("qualityGate {field} PTY capture must be at least 512 bytes"));
    }
    let text = String::from_utf8_lossy(&bytes);
    let re = |p: &str| Regex::new(p).expect("정규식");
    let csi = re(r"\x1b\[[0-?]*[ -/]*[@-~]").is_match(&text);
    let osc = re(r"\x1b\][^\x07]*(?:\x07|\x1b\\)").is_match(&text);
    let alt = re(r"\x1b\[\?1049[hl]|\x1b\[H|\x1b\[2J").is_match(&text);
    let redraw = re(r"[\r\x08]").is_match(&text) && csi;
    if !csi && !osc && !alt && !redraw {
        return Err(format!("qualityGate {field} PTY capture must contain terminal control sequences"));
    }
    if !re(r"[\x20-\x7e]{10,}").is_match(&text) {
        return Err(format!("qualityGate {field} PTY capture must contain a printable text run of at least 10 characters"));
    }
    Ok(true)
}

#[derive(PartialEq, Eq)]
enum Structural {
    Screenshot,
    Automation,
    Pty,
}

fn structural_kind(row: &Obj) -> Res<Option<Structural>> {
    let kind = normalized_kind(row)?;
    Ok(if kind_matches(&kind, &["screenshot", "image", "visual"]) {
        Some(Structural::Screenshot)
    } else if kind_matches(&kind, &["browser", "playwright", "pandawright", "automation", "app-automation"]) {
        Some(Structural::Automation)
    } else if kind_matches(&kind, &["pty", "tui", "terminal-capture"]) {
        Some(Structural::Pty)
    } else {
        None
    })
}

/// 원본 `validateStructuralArtifact`.
fn validate_structural(cwd: &Path, row: &Obj, field: &str, family: Family) -> Res<bool> {
    match structural_kind(row)? {
        Some(Structural::Screenshot) => validate_screenshot(cwd, row, field),
        Some(Structural::Automation) => validate_automation(cwd, row, field, family),
        Some(Structural::Pty) => validate_pty(cwd, row, field),
        None => Ok(false),
    }
}

// ───────────────────────────── CLI 재생 ─────────────────────────────

const EXEMPT_REASON_CODES: [&str; 7] = ["unsafe_side_effect", "requires_credentials", "requires_network", "non_deterministic_external", "destructive", "interactive_only", "platform_unavailable"];
const REPLAY_INLINE_FIELDS: [&str; 12] = ["schemaVersion", "replaySafe", "command", "cwd", "env", "timeoutMs", "expectedExitCode", "recordedStdout", "recordedStderr", "normalization", "invariants", "replayExempt"];

/// 원본 `readCliReplayRecord`.
fn read_replay_record(cwd: &Path, row: &Obj, field: &str) -> Res<Option<Obj>> {
    let nested = obj(row.get("replay"));
    if row.get("replay").is_some() && nested.is_none() {
        return Err(format!("qualityGate {field}.replay must be an object when provided"));
    }
    let inline = REPLAY_INLINE_FIELDS.iter().any(|k| row.get(*k).is_some());
    let has_path = row.get("path").is_some();
    if nested.is_some() && (has_path || inline) {
        return Err(format!("qualityGate {field} must not mix nested replay, artifact path, or top-level replay fields"));
    }
    if inline && has_path {
        return Err(format!("qualityGate {field} must not mix inline replay fields with an artifact path"));
    }
    if let Some(n) = nested {
        return Ok(Some(n.clone()));
    }
    if row.get("kind").and_then(Value::as_str) == Some("cli-replay") && inline {
        return Ok(Some(row.clone()));
    }
    if !kind_matches(&normalized_kind(row)?, &["cli-replay", "command-replay"]) {
        return Ok(None);
    }
    if !has_path {
        return Err(format!("qualityGate {field} CLI replay artifact must provide either replay fields or path"));
    }
    let bytes = read_artifact_bytes(cwd, row, field)?.ok_or_else(|| format!("qualityGate {field} CLI replay artifact path must reference a readable file"))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let parsed: Value = serde_json::from_str(&text).map_err(|_| format!("qualityGate {field} CLI replay artifact must be valid JSON: SyntaxError: {}", super::js_parse_error(&text)))?;
    obj(Some(&parsed)).cloned().map(Some).ok_or_else(|| format!("qualityGate {field} CLI replay artifact must be valid JSON: Error: qualityGate {field}.replay must be an object"))
}

fn redirection_token(v: &str) -> bool {
    Regex::new(r"^(?:[<>]|[0-9]?[<>]|[0-9]?>&[0-9]|\|\|?|&&|;)$").expect("정규식").is_match(v) || Regex::new(r"(?:^|[^0-9A-Za-z_])-?>").expect("정규식").is_match(v)
}

fn deterministic_console_log(code: &str) -> bool {
    let re = Regex::new(r#"^console\.log\(\s*("(?:\\[\s\S]|[^"\\])*"|'(?:\\[\s\S]|[^'\\])*'|`(?:\\[\s\S]|[^`\\$])*`)\s*\)\s*;?\s*"#).expect("정규식");
    let mut rest = code.trim();
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let Some(c) = re.captures(rest) else { return false };
        let literal = &c[1];
        if literal.starts_with('`') && literal.contains("${") {
            return false;
        }
        rest = &rest[c[0].len()..];
    }
    true
}

fn allowed_replay_command(command: &[String]) -> bool {
    if command.is_empty() || command.iter().any(|a| a.trim() != a || a.is_empty() || redirection_token(a)) {
        return false;
    }
    let exe = &command[0];
    let bare = !exe.contains('/') && !exe.contains('\\') && *exe == exe.to_lowercase();
    if !bare || exe != "bun" {
        return false;
    }
    let args = &command[1..];
    (args.len() == 1 && args[0] == "--version") || (args.len() == 2 && args[0] == "-e" && deterministic_console_log(&args[1]))
}

fn basename_lower(v: &str) -> String {
    v.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_lowercase()
}

/// 원본 `parseCliReplayRecord`: 실행할 작업 폴더 값을 돌려준다.
fn parse_replay_record(record: &Obj, field: &str) -> Res<Option<Value>> {
    if !is_one(record.get("schemaVersion")) {
        return Err(format!("qualityGate {field}.schemaVersion must be 1"));
    }
    if record.get("kind").and_then(Value::as_str) != Some("cli-replay") {
        return Err(format!("qualityGate {field}.kind must be cli-replay"));
    }
    if record.get("command").is_some_and(Value::is_string) {
        return Err(format!("qualityGate {field}.command must be an argv string array, not a shell string"));
    }
    let command = nes_array(record.get("command")).ok_or_else(|| format!("qualityGate {field}.command must be a non-empty string array"))?;
    if record.get("replaySafe") != Some(&Value::Bool(true)) {
        return Err(format!("qualityGate {field}.replaySafe must be true before CLI replay executes"));
    }
    if !allowed_replay_command(&command) {
        let argc = command.len().saturating_sub(1);
        return Err(format!(
            "qualityGate {field}.command is not in the deterministic CLI replay allowlist; command {} with {argc} arg{} is blocked. Allowed replay commands: `bun --version` or deterministic `bun -e \"console.log(...)\"`; focused bun test execution is blocked and replayExempt still requires an existing screenshot, automation, or PTY structural fallback. For other commands, provide audited replayExempt metadata with reasonCode, reason, approvedBy, and fallbackArtifactRefs that point to a structurally valid fallback artifact.",
            serde_json::to_string(&basename_lower(&command[0])).unwrap_or_default(),
            if argc == 1 { "" } else { "s" }
        ));
    }
    if record.get("normalization").is_some_and(|n| n.as_str() != Some("default")) {
        return Err(format!("qualityGate {field}.normalization must be default when provided"));
    }
    if !record.get("recordedStdout").is_some_and(Value::is_string) {
        return Err(format!("qualityGate {field}.recordedStdout must be a string"));
    }
    if record.get("recordedStderr").is_some_and(|v| !v.is_string()) {
        return Err(format!("qualityGate {field}.recordedStderr must be a string when provided"));
    }
    if let Some(code) = record.get("expectedExitCode")
        && !code.as_f64().is_some_and(|f| f.fract() == 0.0 && f.is_finite())
    {
        return Err(format!("qualityGate {field}.expectedExitCode must be an integer"));
    }
    if record.get("invariants").is_some() {
        require_object_array(record.get("invariants"), &format!("{field}.invariants"))?;
    }
    if let Some(env) = record.get("env") {
        let env = require_object(Some(env), &format!("{field}.env"))?;
        let key_re = Regex::new(r"^[A-Z_][A-Z0-9_]*$").expect("정규식");
        let danger = Regex::new(r"^(?:NODE_OPTIONS|GIT_EXTERNAL_DIFF|GIT_SSH|GIT_SSH_COMMAND|GIT_PAGER|PATH|LD_PRELOAD|LD_LIBRARY_PATH)$|^(?:GIT_CONFIG|DYLD_|BUN_|NPM_CONFIG_)|(?:^|_)OPTIONS$|PRELOAD$").expect("정규식");
        for (key, value) in env {
            if !key_re.is_match(key) {
                return Err(format!("qualityGate {field}.env.{key} must be an uppercase environment key"));
            }
            if danger.is_match(key) || !["LANG", "LC_ALL", "LC_CTYPE", "TZ"].contains(&key.as_str()) {
                return Err(format!("qualityGate {field}.env.{key} is not in the CLI replay safe environment allowlist"));
            }
            if !value.is_string() {
                return Err(format!("qualityGate {field}.env.{key} must be a string"));
            }
        }
    }
    if record.get("timeoutMs").is_some_and(|t| !t.as_f64().is_some_and(f64::is_finite)) {
        return Err("qualityGate CLI replay timeoutMs must be a finite number".into());
    }
    Ok(record.get("cwd").cloned())
}

/// 원본 `resolveUnderCwd`.
fn resolve_replay_cwd(cwd: &Path, replay_cwd: Option<&Value>, field: &str) -> Res<()> {
    let rel = match replay_cwd {
        None => ".".to_string(),
        v => nes(v).ok_or_else(|| format!("qualityGate {field}.cwd must be a non-empty string when provided"))?,
    };
    let root = ralplan::normalize(cwd);
    let lexical = ralplan::normalize(&root.join(&rel));
    if !lexical.starts_with(&root) {
        return Err(format!("qualityGate {field}.cwd must resolve under the repository cwd"));
    }
    let (Ok(real_root), Ok(resolved)) = (fs::canonicalize(&root), fs::canonicalize(&lexical)) else {
        return Err(format!("qualityGate {field}.cwd must reference an existing directory under the repository cwd"));
    };
    if !resolved.starts_with(&real_root) {
        return Err(format!("qualityGate {field}.cwd must resolve under the repository cwd without symlink escape"));
    }
    if !fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
        return Err(format!("qualityGate {field}.cwd must reference a directory"));
    }
    Ok(())
}

/// 원본 `validateCliReplay`: 기록이 바르면 컴파일된 배포판처럼 실행할 수 없다고 멈춘다.
fn validate_cli_replay(cwd: &Path, row: &Obj, field: &str) -> Res<bool> {
    let Some(record) = read_replay_record(cwd, row, field)? else { return Ok(false) };
    if record.get("replayExempt").is_some() {
        return Err(format!("qualityGate {field}.replayExempt can only be validated from surfaceEvidence with fallback context"));
    }
    let replay_cwd = parse_replay_record(&record, field)?;
    resolve_replay_cwd(cwd, replay_cwd.as_ref(), field)?;
    Err("CLI replay execution is unavailable in the compiled GJC runtime because process.execPath is the GJC application, not a Bun CLI executable".into())
}

/// 원본 `validateReplayExemptFallback`.
fn validate_replay_exempt(cwd: &Path, record: &Obj, field: &str, refs: &IdMap, family: Family) -> Res<bool> {
    let Some(exempt) = obj(record.get("replayExempt")) else { return Ok(false) };
    let ef = format!("{field}.replayExempt");
    let code = required_string_field(exempt, "reasonCode", &ef)?;
    if !EXEMPT_REASON_CODES.contains(&code.as_str()) {
        return Err(format!("qualityGate {field}.replayExempt.reasonCode must be one of: {}", EXEMPT_REASON_CODES.join(", ")));
    }
    let reason = required_string_field(exempt, "reason", &ef)?;
    if !is_substantive(&reason) || js_len(&reason) < 30 {
        return Err(format!("qualityGate {field}.replayExempt.reason must be audited and substantive"));
    }
    required_string_field(exempt, "approvedBy", &ef)?;
    let fallbacks = require_string_links(exempt.get("fallbackArtifactRefs"), &format!("{ef}.fallbackArtifactRefs"))?;
    require_resolved_links(&fallbacks, refs, &format!("{ef}.fallbackArtifactRefs"))?;
    let mut valid = false;
    for fallback in &fallbacks {
        if *fallback == required_string_field(record, "id", field)? {
            return Err(format!("qualityGate {field}.replayExempt fallback must not reference the replay record itself"));
        }
        if validate_structural(cwd, refs[fallback], &format!("executorQa.artifactRefs.{fallback}"), family)? {
            valid = true;
        }
    }
    if !valid {
        return Err(format!("qualityGate {field}.replayExempt requires at least one structurally-valid fallback artifact"));
    }
    Ok(true)
}

fn live_surface_proof_presence(cwd: &Path, family: Family, ids: &[String], refs: &IdMap) -> Res<()> {
    if !family.live() {
        return Ok(());
    }
    for id in ids {
        let row = refs[id];
        if has_existing_non_empty(cwd, row.get("path"))? {
            return Ok(());
        }
        if family == Family::Cli && read_replay_record(cwd, row, &format!("executorQa.artifactRefs.{id}"))?.is_some() {
            return Ok(());
        }
    }
    Err(format!(
        "qualityGate {} must reference a live proof artifact, structural capture, or CLI replay; inlineEvidence and typed verifiedReceipt do not prove live surfaces",
        ids.iter().map(|id| format!("executorQa.artifactRefs.{id}")).collect::<Vec<_>>().join(", ")
    ))
}

fn surface_structural_requirement(cwd: &Path, family: Family, ids: &[String], refs: &IdMap, field: &str) -> Res<()> {
    if family != Family::Web && family != Family::Native {
        return Ok(());
    }
    let (mut shot, mut auto, mut pty) = (false, false, false);
    for id in ids {
        let row = refs[id];
        let Some(kind) = structural_kind(row)? else { continue };
        let valid = validate_structural(cwd, row, &format!("executorQa.artifactRefs.{id}"), family)?;
        match kind {
            Structural::Screenshot => shot |= valid,
            Structural::Automation => auto |= valid,
            Structural::Pty => pty |= valid,
        }
    }
    if family == Family::Web && (!shot || !auto) {
        return Err(format!("qualityGate {field} for GUI/web surfaces must include a valid automation transcript and non-uniform screenshot"));
    }
    if family == Family::Native && !shot && !auto && !pty {
        return Err(format!("qualityGate {field} for native surfaces must include a valid screenshot, PTY capture, or app-automation transcript"));
    }
    Ok(())
}

/// 원본 `validateArtifactProof`.
fn artifact_proof(cwd: &Path, row: &Obj, field: &str, family: Family, live: bool) -> Res<()> {
    if has_existing_non_empty(cwd, row.get("path"))? || validate_structural(cwd, row, field, family)? {
        return Ok(());
    }
    if family == Family::Cli && validate_cli_replay(cwd, row, field)? {
        return Ok(());
    }
    if !live && (has_typed_verified_receipt(row.get("verifiedReceipt")) || has_typed_verified_receipt(row.get("receipt"))) {
        return Ok(());
    }
    let label = if live {
        "a live proof artifact, structural capture, or CLI replay; inlineEvidence and typed verifiedReceipt do not prove live surfaces"
    } else {
        "an existing non-empty artifact path or a typed verifiedReceipt; inlineEvidence alone is not sufficient"
    };
    Err(format!("qualityGate {field} must reference {label}"))
}

// ───────────────────────────── executorQa ─────────────────────────────

fn validate_artifact_refs<'a>(qa: &'a Obj) -> Res<IdMap<'a>> {
    let rows = require_object_array(qa.get("artifactRefs"), "executorQa.artifactRefs")?;
    let map = build_row_id_map(&rows, "executorQa.artifactRefs")?;
    for (i, row) in rows.iter().enumerate() {
        let f = format!("executorQa.artifactRefs[{i}]");
        required_string_field(row, "kind", &f)?;
        required_string_field(row, "description", &f)?;
    }
    Ok(map)
}

fn validate_surface_evidence<'a>(cwd: &Path, qa: &'a Obj, refs: &IdMap) -> Res<IdMap<'a>> {
    let rows = require_object_array(qa.get("surfaceEvidence"), "executorQa.surfaceEvidence")?;
    let map = build_row_id_map(&rows, "executorQa.surfaceEvidence")?;
    for (i, row) in rows.iter().enumerate() {
        let f = format!("executorQa.surfaceEvidence[{i}]");
        let status = optional_status_field(row, &f)?;
        required_string_field(row, "contractRef", &f)?;
        if status.as_deref() == Some(NOT_APPLICABLE) {
            required_string_field(row, "reason", &f)?;
            continue;
        }
        let surface = required_string_field(row, "surface", &f)?;
        let family = surface_family(&surface);
        require_successful_row_outcome(row, &f)?;
        required_string_field(row, "invocation", &f)?;
        if nes(row.get("verdict")).is_none() {
            required_string_field(row, "result", &f)?;
        }
        let ids = require_string_links(row.get("artifactRefs"), &format!("{f}.artifactRefs"))?;
        require_resolved_links(&ids, refs, &format!("{f}.artifactRefs"))?;
        if !family.live() {
            for id in &ids {
                if !has_existing_non_empty(cwd, refs[id].get("path"))? {
                    return Err(format!("qualityGate executorQa.artifactRefs.{id} non-live surface evidence requires an existing non-empty file"));
                }
            }
        }
        live_surface_proof_presence(cwd, family, &ids, refs)?;
        surface_compatibility(&surface, &ids, refs, &format!("{f}.artifactRefs"))?;
        surface_structural_requirement(cwd, family, &ids, refs, &format!("{f}.artifactRefs"))?;
        if family == Family::Cli {
            let mut passing = false;
            for id in &ids {
                let af = format!("executorQa.artifactRefs.{id}");
                let Some(record) = read_replay_record(cwd, refs[id], &af)? else { continue };
                if record.get("replayExempt").is_some() {
                    let mut with_id = record.clone();
                    with_id.insert("id".into(), Value::String(id.clone()));
                    passing |= validate_replay_exempt(cwd, &with_id, &af, refs, family)?;
                } else {
                    passing |= validate_cli_replay(cwd, refs[id], &af)?;
                }
            }
            if !passing {
                return Err(format!("qualityGate {f} for CLI surfaces must include a passing argv CLI replay or valid replayExempt fallback"));
            }
        }
        for id in &ids {
            let af = format!("executorQa.artifactRefs.{id}");
            if family == Family::Cli && read_replay_record(cwd, refs[id], &af)?.is_some_and(|r| r.get("replayExempt").is_some()) {
                continue;
            }
            artifact_proof(cwd, refs[id], &af, family, family.live())?;
        }
    }
    Ok(map)
}

fn validate_adversarial_cases<'a>(qa: &'a Obj, refs: &IdMap) -> Res<IdMap<'a>> {
    let rows = require_object_array(qa.get("adversarialCases"), "executorQa.adversarialCases")?;
    let map = build_row_id_map(&rows, "executorQa.adversarialCases")?;
    for (i, row) in rows.iter().enumerate() {
        let f = format!("executorQa.adversarialCases[{i}]");
        if optional_status_field(row, &f)?.as_deref() == Some(NOT_APPLICABLE) {
            return Err(format!("qualityGate {f}.status must not be not_applicable"));
        }
        require_successful_row_outcome(row, &f)?;
        for key in ["contractRef", "scenario", "expectedBehavior"] {
            required_string_field(row, key, &f)?;
        }
        if nes(row.get("verdict")).is_none() {
            required_string_field(row, "result", &f)?;
        }
        let ids = require_string_links(row.get("artifactRefs"), &format!("{f}.artifactRefs"))?;
        require_resolved_links(&ids, refs, &format!("{f}.artifactRefs"))?;
    }
    Ok(map)
}

const MANDATORY_COMPUTER_CASES: [&str; 7] = ["kill-switch-bypass", "suspended-enforcement", "permission-revoked", "display-stale", "out-of-bounds-drift", "runaway-loop-halt", "blast-radius"];

fn mandatory_computer_cases(cwd: &Path, coverage: &[&Obj], cases: &IdMap, refs: &IdMap) -> Res<()> {
    let mut linked = std::collections::HashSet::new();
    let ws = Regex::new(r"\s+").expect("정규식");
    for (i, row) in coverage.iter().enumerate() {
        for id in optional_string_links(row, "adversarialCaseRefs", &format!("executorQa.contractCoverage[{i}]"))?.unwrap_or_default() {
            linked.insert(ws.replace_all(&surface_token(&id), "-").into_owned());
        }
    }
    for case in MANDATORY_COMPUTER_CASES {
        let row = cases.get(case).ok_or_else(|| format!("COMPUTER_REDTEAM_CASE_MISSING: qualityGate executorQa.adversarialCases must include {case}"))?;
        if optional_status_field(row, &format!("executorQa.adversarialCases.{case}"))?.as_deref() == Some(NOT_APPLICABLE) {
            return Err(format!("COMPUTER_REDTEAM_CASE_NOT_APPLICABLE: mandatory computer adversarial case {case} must not be not_applicable"));
        }
        if !linked.contains(case) {
            return Err(format!("COMPUTER_REDTEAM_CASE_UNLINKED: mandatory computer adversarial case {case} must be linked from contractCoverage.adversarialCaseRefs"));
        }
        let ids = require_string_links(row.get("artifactRefs"), &format!("executorQa.adversarialCases.{case}.artifactRefs"))?;
        let (mut valid, mut inline_only, mut receipt_only, mut metadata_only) = (false, false, false, false);
        for id in &ids {
            let artifact = refs.get(id).ok_or_else(|| format!("qualityGate executorQa.adversarialCases.{case}.artifactRefs references unknown id {id}"))?;
            let f = format!("executorQa.artifactRefs.{id}");
            let no_path = nes(artifact.get("path")).is_none();
            let has_receipt = artifact.get("verifiedReceipt").is_some() || artifact.get("receipt").is_some();
            inline_only |= artifact.get("inlineEvidence").is_some() && no_path;
            receipt_only |= has_receipt && no_path;
            metadata_only |= no_path && artifact.get("inlineEvidence").is_none() && !has_receipt;
            if artifact_proof(cwd, artifact, &f, Family::Native, true).is_ok() && validate_structural(cwd, artifact, &f, Family::Native).unwrap_or(false) {
                valid = true;
            }
        }
        if !valid {
            return Err(if inline_only {
                format!("COMPUTER_REDTEAM_INLINE_ONLY: mandatory computer adversarial case {case} requires live structural native proof")
            } else if receipt_only {
                format!("COMPUTER_REDTEAM_RECEIPT_ONLY: mandatory computer adversarial case {case} requires live structural native proof")
            } else if metadata_only {
                format!("COMPUTER_REDTEAM_ARTIFACT_METADATA_ONLY: mandatory computer adversarial case {case} requires durable live structural native proof")
            } else {
                format!("COMPUTER_REDTEAM_ARTIFACT_MISSING: mandatory computer adversarial case {case} requires at least one valid live structural native proof artifact")
            });
        }
    }
    Ok(())
}

fn require_existing_proof(cwd: &Path, refs: &IdMap, id: &str, what: &str) -> Res<()> {
    let artifact = refs[id];
    if !has_existing_non_empty(cwd, artifact.get("path"))? {
        return Err(format!("qualityGate executorQa.artifactRefs.{id} {what} requires an existing non-empty file"));
    }
    artifact_proof(cwd, artifact, &format!("executorQa.artifactRefs.{id}"), Family::Native, false)
}

fn validate_contract_coverage<'a>(cwd: &Path, qa: &'a Obj, surfaces: &IdMap, cases: &IdMap, refs: &IdMap) -> Res<Vec<&'a Obj>> {
    let rows = require_object_array(qa.get("contractCoverage"), "executorQa.contractCoverage")?;
    build_row_id_map(&rows, "executorQa.contractCoverage")?;
    let mut any_success = false;
    for (i, row) in rows.iter().enumerate() {
        let f = format!("executorQa.contractCoverage[{i}]");
        let contract_ref = required_string_field(row, "contractRef", &f)?;
        let status = optional_status_field(row, &f)?;
        if status.as_deref() == Some(NOT_APPLICABLE) {
            required_string_field(row, "reason", &f)?;
            continue;
        }
        required_string_field(row, "obligation", &f)?;
        let Some(status) = status else { return Err(format!("qualityGate {f}.status must be a non-empty string")) };
        require_success_status(&status, &f)?;
        any_success = true;
        let surface_ids = optional_string_links(row, "surfaceEvidenceRefs", &f)?;
        let case_ids = optional_string_links(row, "adversarialCaseRefs", &f)?;
        let artifact_ids = optional_string_links(row, "artifactRefs", &f)?;
        if surface_ids.is_none() && case_ids.is_none() && artifact_ids.is_none() {
            return Err(format!("qualityGate {f} must link to surfaceEvidenceRefs, adversarialCaseRefs, or artifactRefs"));
        }
        let mut links = 0;
        if let Some(ids) = &surface_ids {
            links += successful_linked_rows(ids, surfaces, &format!("{f}.surfaceEvidenceRefs"), &contract_ref)?.len();
        }
        if let Some(ids) = &case_ids {
            let linked = successful_linked_rows(ids, cases, &format!("{f}.adversarialCaseRefs"), &contract_ref)?;
            for case in &linked {
                for id in require_string_links(case.get("artifactRefs"), &format!("{f}.adversarialCaseRefs.artifactRefs"))? {
                    require_existing_proof(cwd, refs, &id, "adversarial coverage")?;
                }
            }
            links += linked.len();
        }
        if let Some(ids) = &artifact_ids {
            require_resolved_links(ids, refs, &format!("{f}.artifactRefs"))?;
            for id in ids {
                require_existing_proof(cwd, refs, id, "artifact-only coverage")?;
            }
            links += ids.len();
        }
        if links == 0 {
            return Err(format!("qualityGate {f} must link to at least one successful proof row or artifact"));
        }
    }
    if !any_success {
        return Err("qualityGate executorQa.contractCoverage must include at least one row with status covered, passed, or verified".into());
    }
    Ok(rows)
}

/// 원본 `validateExecutorQaRedTeamEvidenceInternal`. `computer_suite`는 `requiresComputerRedTeamSuite`의 변경 집합 몫.
pub(super) fn validate_executor_qa(cwd: &Path, qa: &Obj, change_set_requires_computer: bool) -> Res<()> {
    let refs = validate_artifact_refs(qa)?;
    let surfaces = validate_surface_evidence(cwd, qa, &refs)?;
    let cases = validate_adversarial_cases(qa, &refs)?;
    let coverage = validate_contract_coverage(cwd, qa, &surfaces, &cases, &refs)?;
    let declared = qa.get("changedPaths").and_then(Value::as_array).is_some_and(|a| a.iter().filter_map(Value::as_str).any(|p| matches!(crate::workflow_state::ug_change_set::categorize(p), "code" | "tool" | "settings-registry")));
    if change_set_requires_computer || declared {
        mandatory_computer_cases(cwd, &coverage, &cases, &refs)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 표면_가족은_원본_순서로_가른다() {
        assert_eq!(surface_family("Desktop TUI"), Family::Native);
        assert_eq!(surface_family("web_ui"), Family::Web);
        assert_eq!(surface_family("terminal"), Family::Cli);
        assert_eq!(surface_family("SDK"), Family::ApiPackage);
        assert_eq!(surface_family("math"), Family::AlgorithmMath);
        assert_eq!(surface_family("docs"), Family::Unknown);
    }

    #[test]
    fn 재생_명령_허용_목록() {
        let c = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(allowed_replay_command(&c(&["bun", "--version"])));
        assert!(allowed_replay_command(&c(&["bun", "-e", "console.log(\"hi\"); console.log('x')"])));
        assert!(!allowed_replay_command(&c(&["bun", "-e", "console.log(`${x}`)"])));
        assert!(!allowed_replay_command(&c(&["node", "--version"])));
        assert!(!allowed_replay_command(&c(&["bun", "test"])));
        assert!(!allowed_replay_command(&c(&["bun", ">", "x"])));
    }

    #[test]
    fn 실질_증거는_길이와_낱말을_본다() {
        assert!(is_substantive("this replay needs credentials for the remote api"));
        assert!(!is_substantive("todo"));
        assert!(!is_substantive("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn 숫자와_날짜_시각을_읽는다() {
        assert_eq!(transcript_timestamp(Some(&Value::from(5))), Some(5.0));
        assert_eq!(transcript_timestamp(Some(&Value::from(" 0x10 "))), Some(16.0));
        assert!(transcript_timestamp(Some(&Value::from("2026-01-01T00:00:00Z"))).is_some());
        assert_eq!(transcript_timestamp(Some(&Value::from("abc"))), None);
    }

    #[test]
    fn crc는_png_표준값과_같다() {
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
    }
}
