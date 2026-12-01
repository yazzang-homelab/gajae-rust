//! 그림 컴포넌트(원본 `components/image.ts`)와 그림 전송 부호화(원본 `terminal-capabilities.ts`의 kitty·iTerm2 부호화·그림 크기 읽기).
//!
//! SIXEL 부호화는 원본이 네이티브 애드온(`encodeSixel`: 그림 풀기+크기 조정+icy_sixel)에 맡긴다. 이 저장소의 `Cargo.lock`에
//! `icy_sixel`이 없어 여기서는 부호화기를 주입받는다(`set_sixel_encoder`). 주입하지 않으면 원본이 부호화 실패를 만났을 때와
//! 같이 대체 문구 줄을 그린다.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use super::StyleFn;
use crate::component::Component;
use crate::terminal_capabilities::{
    ImageProtocol, TerminalId, TerminalInfo, is_cursor_neutral_image_permitted_in_fallback, is_terminal_graphics_fallback_active, known_terminal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellDimensions {
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width_px: u32,
    pub height_px: u32,
}

/// SIXEL 부호화기: `(그림 바이트, 목표 폭 px, 목표 높이 px) -> 이스케이프열`.
pub type SixelEncoder = Rc<dyn Fn(&[u8], u32, u32) -> Result<String, String>>;

/// 킷티 이미지 전송 바이트를 터미널로 보내는 쓰기 콜백.
pub type KittyWriter = Rc<dyn Fn(&str)>;

thread_local! {
    static CELL_DIMENSIONS: Cell<CellDimensions> = const { Cell::new(CellDimensions { width_px: 9, height_px: 18 }) };
    static KITTY_TRANSMITTED: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
    static KITTY_WRITER: RefCell<Option<KittyWriter>> = const { RefCell::new(None) };
    static SIXEL_ENCODER: RefCell<Option<SixelEncoder>> = const { RefCell::new(None) };
    static NEXT_PLACEMENT_ID: Cell<u32> = const { Cell::new(1) };
}

pub fn get_cell_dimensions() -> CellDimensions {
    CELL_DIMENSIONS.with(Cell::get)
}

pub fn set_cell_dimensions(dims: CellDimensions) {
    CELL_DIMENSIONS.with(|c| c.set(dims));
}

/// kitty 그림 자료 전송을 받을 곳을 바꾼다(기본은 표준 출력). 시험은 여기로 전송을 붙잡는다.
pub fn set_kitty_transmit_writer(writer: Rc<dyn Fn(&str)>) {
    KITTY_WRITER.with(|w| *w.borrow_mut() = Some(writer));
}

/// 시험용: 이미 올린 kitty 그림 번호 기록을 지운다.
pub fn reset_kitty_transmissions() {
    KITTY_TRANSMITTED.with(|s| s.borrow_mut().clear());
}

pub fn set_sixel_encoder(encoder: Option<SixelEncoder>) {
    SIXEL_ENCODER.with(|e| *e.borrow_mut() = encoder);
}

fn allocate_placement_id() -> u32 {
    NEXT_PLACEMENT_ID.with(|n| {
        let id = n.get();
        n.set(if id >= 0x7fff_ffff { 1 } else { id + 1 });
        id
    })
}

/// 내용에서 얻는 0이 아닌 32비트 kitty 그림 번호(base64 본문에 대한 FNV-1a).
pub fn kitty_image_id(base64_data: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in base64_data.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if hash == 0 { 1 } else { hash }
}

const KITTY_MAX_ESCAPE_CHARS: usize = 4096;
const KITTY_ESCAPE_FRAME_CHARS: usize = 3 + 1 + 2;
const KITTY_CHUNK_FLAG_CHARS: usize = ",m=1".len();

fn is_base64_alphabet(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

/// RFC 4648 base64인가(원본 `isRfc4648Base64`). 길이는 4의 배수, 패딩은 끝에 `=` 하나나 둘.
pub fn is_rfc4648_base64(value: &str) -> bool {
    let b = value.as_bytes();
    let len = b.len();
    if !len.is_multiple_of(4) {
        return false;
    }
    let mut body = len;
    if len > 0 && b[len - 1] == b'=' {
        body = if b[len - 2] == b'=' { len - 2 } else { len - 1 };
    }
    b[..body].iter().all(|c| is_base64_alphabet(*c))
}

/// kitty 한 번의 전송을 상한(4096자)과 4바이트 단위에 맞춰 조각낸다(원본 `encodeKittyTransmission`).
/// base64가 아니면 원본처럼 오류다.
pub fn encode_kitty_transmission(header: &str, base64_data: &str) -> Result<String, String> {
    if !is_rfc4648_base64(base64_data) {
        return Err("Invalid RFC 4648 base64".into());
    }
    let whole = format!("\x1b_G{header};{base64_data}\x1b\\");
    if whole.len() <= KITTY_MAX_ESCAPE_CHARS {
        return Ok(whole);
    }
    let mut chunks = String::new();
    let mut offset = 0;
    let mut first = true;
    while offset < base64_data.len() {
        let budget = KITTY_MAX_ESCAPE_CHARS as isize - KITTY_ESCAPE_FRAME_CHARS as isize - KITTY_CHUNK_FLAG_CHARS as isize - if first { header.len() as isize } else { 0 };
        let chunk_size = (budget - budget.rem_euclid(4)).max(4) as usize;
        let end = (offset + chunk_size).min(base64_data.len());
        let chunk = &base64_data[offset..end];
        offset = end;
        let more = u8::from(offset < base64_data.len());
        let control = if first { format!("{header},m={more}") } else { format!("m={more}") };
        chunks.push_str(&format!("\x1b_G{control};{chunk}\x1b\\"));
        first = false;
    }
    Ok(chunks)
}

#[derive(Clone, Copy, Default)]
pub struct KittyOptions {
    pub columns: Option<u32>,
    pub rows: Option<u32>,
    pub image_id: Option<u32>,
    pub placement_id: Option<u32>,
}

pub fn encode_kitty(base64_data: &str, options: KittyOptions) -> Result<String, String> {
    let mut params = vec!["a=T".to_string(), "f=100".into(), "q=2".into()];
    if let Some(c) = options.columns.filter(|c| *c != 0) {
        params.push(format!("c={c}"));
    }
    if let Some(r) = options.rows.filter(|r| *r != 0) {
        params.push(format!("r={r}"));
    }
    if let Some(id) = options.image_id.filter(|i| *i != 0) {
        params.push(format!("i={id}"));
        if let Some(p) = options.placement_id.filter(|p| *p != 0) {
            params.push(format!("p={p}"));
        }
    }
    encode_kitty_transmission(&params.join(","), base64_data)
}

/// 위치를 만들지 않고 자료만 올리는 kitty 전송(`a=t`).
pub fn encode_kitty_transmit(base64_data: &str, image_id: u32) -> Result<String, String> {
    encode_kitty_transmission(&format!("a=t,f=100,q=2,i={image_id}"), base64_data)
}

/// 이미 올린 자료를 가리키는 kitty 배치(`a=p`, 커서 고정 `C=1`).
pub fn encode_kitty_placement(image_id: u32, placement_id: u32, columns: u32, rows: u32) -> String {
    format!("\x1b_Ga=p,i={image_id},p={placement_id},c={columns},r={rows},C=1,q=2\x1b\\")
}

#[derive(Clone, Debug, Default)]
pub struct ITerm2Options {
    pub width: Option<String>,
    pub height: Option<String>,
    pub name: Option<String>,
    pub preserve_aspect_ratio: Option<bool>,
    pub inline: Option<bool>,
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn encode_iterm2(base64_data: &str, options: &ITerm2Options) -> Result<String, String> {
    if !is_rfc4648_base64(base64_data) {
        return Err("Invalid RFC 4648 base64".into());
    }
    let mut params = vec![format!("inline={}", u8::from(options.inline != Some(false)))];
    if let Some(w) = &options.width {
        params.push(format!("width={w}"));
    }
    if let Some(h) = &options.height {
        params.push(format!("height={h}"));
    }
    if let Some(name) = options.name.as_ref().filter(|n| !n.is_empty()) {
        params.push(format!("name={}", base64_encode(name.as_bytes())));
    }
    if options.preserve_aspect_ratio == Some(false) {
        params.push("preserveAspectRatio=0".into());
    }
    Ok(format!("\x1b]1337;File={}:{base64_data}\x07", params.join(";")))
}

pub fn calculate_image_rows(image: ImageDimensions, target_width_cells: u32, cell: CellDimensions) -> u32 {
    let target_width_px = f64::from(target_width_cells) * f64::from(cell.width_px);
    let scale = target_width_px / f64::from(image.width_px);
    let scaled_height = f64::from(image.height_px) * scale;
    ((scaled_height / f64::from(cell.height_px)).ceil() as u32).max(1)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ImageRenderOptions {
    pub max_width_cells: Option<f64>,
    pub max_height_cells: Option<f64>,
    pub preserve_aspect_ratio: Option<bool>,
    pub placement_id: Option<u32>,
    pub image_id: Option<u32>,
}

fn calculate_image_fit(image: ImageDimensions, options: &ImageRenderOptions, cell: CellDimensions) -> (u32, u32) {
    let max_columns = options.max_width_cells.map(|v| v.floor().max(1.0));
    let max_rows = options.max_height_cells.map(|v| v.floor().max(1.0));
    let (iw, ih) = (f64::from(image.width_px), f64::from(image.height_px));
    let (cw, ch) = (f64::from(cell.width_px), f64::from(cell.height_px));
    if max_columns.is_none() && max_rows.is_none() {
        return (((iw / cw).ceil() as u32).max(1), ((ih / ch).ceil() as u32).max(1));
    }
    let max_w = max_columns.map_or(f64::INFINITY, |c| c * cw);
    let max_h = max_rows.map_or(f64::INFINITY, |r| r * ch);
    let scale = (max_w / iw).min(max_h / ih);
    let columns = ((iw * scale / cw).floor() as i64).max(1) as f64;
    let rows = ((ih * scale / ch).ceil() as i64).max(1) as f64;
    (max_columns.map_or(columns, |m| columns.min(m)) as u32, max_rows.map_or(rows, |m| rows.min(m)) as u32)
}

/// `Buffer.from(s, "base64")`처럼 느슨하게 푼다(알파벳 밖 문자는 건너뛰고 `=`에서 멈춘다).
fn decode_base64_lenient(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
fn be16(b: &[u8], i: usize) -> u32 {
    u32::from(u16::from_be_bytes([b[i], b[i + 1]]))
}
fn le16(b: &[u8], i: usize) -> u32 {
    u32::from(u16::from_le_bytes([b[i], b[i + 1]]))
}
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

pub fn get_png_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let b = decode_base64_lenient(base64_data);
    if b.len() < 24 || b[0] != 0x89 || b[1] != 0x50 || b[2] != 0x4e || b[3] != 0x47 {
        return None;
    }
    Some(ImageDimensions { width_px: be32(&b, 16), height_px: be32(&b, 20) })
}

pub fn get_jpeg_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let b = decode_base64_lenient(base64_data);
    if b.len() < 2 || b[0] != 0xff || b[1] != 0xd8 {
        return None;
    }
    let mut offset = 2usize;
    while offset + 9 < b.len() {
        if b[offset] != 0xff {
            offset += 1;
            continue;
        }
        let marker = b[offset + 1];
        if (0xc0..=0xc2).contains(&marker) {
            return Some(ImageDimensions { height_px: be16(&b, offset + 5), width_px: be16(&b, offset + 7) });
        }
        if offset + 3 >= b.len() {
            return None;
        }
        let length = be16(&b, offset + 2) as usize;
        if length < 2 {
            return None;
        }
        offset += 2 + length;
    }
    None
}

pub fn get_gif_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let b = decode_base64_lenient(base64_data);
    if b.len() < 10 || !(&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
        return None;
    }
    Some(ImageDimensions { width_px: le16(&b, 6), height_px: le16(&b, 8) })
}

pub fn get_webp_dimensions(base64_data: &str) -> Option<ImageDimensions> {
    let b = decode_base64_lenient(base64_data);
    if b.len() < 30 || &b[..4] != b"RIFF" || &b[8..12] != b"WEBP" {
        return None;
    }
    match &b[12..16] {
        b"VP8 " => Some(ImageDimensions { width_px: le16(&b, 26) & 0x3fff, height_px: le16(&b, 28) & 0x3fff }),
        b"VP8L" => {
            let bits = le32(&b, 21);
            Some(ImageDimensions { width_px: (bits & 0x3fff) + 1, height_px: ((bits >> 14) & 0x3fff) + 1 })
        }
        b"VP8X" => {
            let w = u32::from(b[24]) | (u32::from(b[25]) << 8) | (u32::from(b[26]) << 16);
            let h = u32::from(b[27]) | (u32::from(b[28]) << 8) | (u32::from(b[29]) << 16);
            Some(ImageDimensions { width_px: w + 1, height_px: h + 1 })
        }
        _ => None,
    }
}

pub fn get_image_dimensions(base64_data: &str, mime_type: &str) -> Option<ImageDimensions> {
    match mime_type {
        "image/png" => get_png_dimensions(base64_data),
        "image/jpeg" => get_jpeg_dimensions(base64_data),
        "image/gif" => get_gif_dimensions(base64_data),
        "image/webp" => get_webp_dimensions(base64_data),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedImage {
    pub sequence: String,
    pub rows: u32,
    /// 커서를 움직이지 않고 그림 자료도 싣지 않는 배치(kitty `a=p,C=1`)인가.
    pub cursor_neutral: bool,
}

/// 터미널 프로토콜에 맞는 그림 이스케이프열을 만든다(원본 `renderImage`). 지원하지 않거나 부호화에 실패하면 `None`.
pub fn render_image(terminal: &TerminalInfo, base64_data: &str, image: ImageDimensions, options: &ImageRenderOptions) -> Option<RenderedImage> {
    let protocol = terminal.image_protocol?;
    let cell = get_cell_dimensions();
    let (columns, rows) = calculate_image_fit(image, options, cell);
    match protocol {
        ImageProtocol::Kitty => {
            if !is_rfc4648_base64(base64_data) {
                return None;
            }
            let image_id = options.image_id.unwrap_or_else(|| kitty_image_id(base64_data));
            let placement_id = options.placement_id.unwrap_or(1);
            let first = KITTY_TRANSMITTED.with(|s| !s.borrow().contains(&image_id));
            if first {
                let seq = encode_kitty_transmit(base64_data, image_id).ok()?;
                let writer = KITTY_WRITER.with(|w| w.borrow().clone());
                match writer {
                    Some(w) => w(&seq),
                    None => {
                        use std::io::Write;
                        let mut out = std::io::stdout();
                        let _ = out.write_all(seq.as_bytes());
                        let _ = out.flush();
                    }
                }
                KITTY_TRANSMITTED.with(|s| s.borrow_mut().insert(image_id));
            }
            Some(RenderedImage { sequence: encode_kitty_placement(image_id, placement_id, columns, rows), rows, cursor_neutral: true })
        }
        ImageProtocol::Sixel => {
            let target_w = (columns * cell.width_px).max(1);
            let target_h = (rows * cell.height_px).max(1);
            let encoder = SIXEL_ENCODER.with(|e| e.borrow().clone())?;
            let decoded = decode_base64_lenient(base64_data);
            let sequence = encoder(&decoded, target_w, target_h).ok()?;
            Some(RenderedImage { sequence, rows, cursor_neutral: false })
        }
        ImageProtocol::Iterm2 => {
            let sequence = encode_iterm2(
                base64_data,
                &ITerm2Options { width: Some(columns.to_string()), height: Some("auto".into()), preserve_aspect_ratio: Some(options.preserve_aspect_ratio.unwrap_or(true)), ..Default::default() },
            )
            .ok()?;
            Some(RenderedImage { sequence, rows, cursor_neutral: false })
        }
    }
}

/// 한 줄로 보여 줄 비신뢰 문자열 정리(원본 `sanitizeDisplayLine`).
fn sanitize_display_line(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut in_break = false;
    for c in text.chars() {
        if c == '\r' || c == '\n' {
            if !in_break {
                flat.push(' ');
            }
            in_break = true;
        } else {
            flat.push(c);
            in_break = false;
        }
    }
    gjc_core::sanitize::sanitize_text(&flat)
        .chars()
        .filter(|c| !matches!(*c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

/// 그림을 그릴 수 없을 때 보이는 대체 문구(원본 `imageFallback`).
pub fn image_fallback(mime_type: &str, dimensions: Option<ImageDimensions>, filename: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(name) = filename {
        let safe = sanitize_display_line(name);
        if !safe.is_empty() {
            parts.push(safe);
        }
    }
    parts.push(format!("[{}]", sanitize_display_line(mime_type)));
    if let Some(d) = dimensions {
        parts.push(format!("{}x{}", d.width_px, d.height_px));
    }
    format!("[Image: {}]", parts.join(" "))
}

pub struct ImageTheme {
    pub fallback_color: StyleFn,
}

#[derive(Clone, Default)]
pub struct ImageOptions {
    pub max_width_cells: Option<f64>,
    pub max_height_cells: Option<f64>,
    pub filename: Option<String>,
    /// 그림 자료를 비운 뒤 다시 필요할 때 가져오는 콜백.
    pub refetch: Option<Rc<dyn Fn() -> String>>,
}

pub struct Image {
    base64_data: Option<String>,
    mime_type: String,
    dimensions: ImageDimensions,
    theme: ImageTheme,
    options: ImageOptions,
    terminal: TerminalInfo,
    cached: Option<(Vec<String>, usize, bool, Option<ImageProtocol>)>,
    kitty_image_id: Option<u32>,
    kitty_placement_id: u32,
}

impl Image {
    pub fn new(base64_data: &str, mime_type: &str, theme: ImageTheme, options: ImageOptions, dimensions: Option<ImageDimensions>) -> Self {
        let dimensions = dimensions.or_else(|| get_image_dimensions(base64_data, mime_type)).unwrap_or(ImageDimensions { width_px: 800, height_px: 600 });
        Self {
            base64_data: Some(base64_data.to_string()),
            mime_type: mime_type.to_string(),
            dimensions,
            theme,
            options,
            terminal: known_terminal(TerminalId::Base),
            cached: None,
            kitty_image_id: None,
            kitty_placement_id: allocate_placement_id(),
        }
    }

    /// 그림 프로토콜을 정하는 터미널 정보(원본은 전역 `TERMINAL`).
    pub fn set_terminal_info(&mut self, info: TerminalInfo) {
        self.terminal = info;
    }

    pub fn retained_base64_data(&self) -> Option<&str> {
        self.base64_data.as_deref()
    }

    fn fallback_lines(&self) -> Vec<String> {
        vec![(self.theme.fallback_color)(&image_fallback(&self.mime_type, Some(self.dimensions), self.options.filename.as_deref()))]
    }

    fn get_base64_data(&mut self) -> Option<String> {
        if let Some(d) = self.base64_data.as_ref().filter(|d| !d.is_empty()) {
            return Some(d.clone());
        }
        if let Some(refetch) = &self.options.refetch {
            let r = refetch();
            if !r.is_empty() {
                self.base64_data = Some(r);
            }
        }
        self.base64_data.clone().filter(|d| !d.is_empty())
    }
}

impl Component for Image {
    fn render(&mut self, width: usize) -> Vec<String> {
        let protocol = self.terminal.image_protocol;
        let suppressed = is_terminal_graphics_fallback_active() && !(protocol == Some(ImageProtocol::Kitty) && is_cursor_neutral_image_permitted_in_fallback());
        if let Some((lines, w, s, p)) = &self.cached
            && *w == width
            && *s == suppressed
            && *p == protocol
        {
            return lines.clone();
        }
        let cap = self.options.max_width_cells;
        let max_width = match cap {
            Some(c) if c > 0.0 => (width as f64 - 2.0).min(c),
            _ => width as f64 - 2.0,
        };

        let lines: Vec<String>;
        if protocol.is_some() && !suppressed {
            match self.get_base64_data() {
                None => lines = self.fallback_lines(),
                Some(data) => {
                    if protocol == Some(ImageProtocol::Kitty) && self.kitty_image_id.is_none() {
                        self.kitty_image_id = Some(kitty_image_id(&data));
                    }
                    let opts = ImageRenderOptions {
                        max_width_cells: Some(max_width),
                        max_height_cells: self.options.max_height_cells,
                        preserve_aspect_ratio: None,
                        placement_id: Some(self.kitty_placement_id),
                        image_id: self.kitty_image_id,
                    };
                    match render_image(&self.terminal, &data, self.dimensions, &opts) {
                        Some(result) => {
                            let mut l: Vec<String>;
                            if result.cursor_neutral {
                                l = vec![result.sequence.clone()];
                                l.extend((0..result.rows.saturating_sub(1)).map(|_| String::new()));
                            } else {
                                l = (0..result.rows.saturating_sub(1)).map(|_| String::new()).collect();
                                let move_up = if result.rows > 1 { format!("\x1b[{}A", result.rows - 1) } else { String::new() };
                                l.push(format!("{move_up}{}", result.sequence));
                            }
                            self.base64_data = None;
                            lines = l;
                        }
                        None => lines = self.fallback_lines(),
                    }
                }
            }
        } else {
            lines = self.fallback_lines();
        }
        self.cached = Some((lines.clone(), width, suppressed, protocol));
        lines
    }

    fn invalidate(&mut self) {
        self.cached = None;
    }

    fn name(&self) -> &'static str {
        "Image"
    }
}
