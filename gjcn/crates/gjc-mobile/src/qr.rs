//! 페어링 링크의 QR 코드: 터미널에 그리는 글과 PNG 파일. 원본은 npm `qrcode`를 쓴다(`cli.ts:92`, `cli.ts:101`).
//!
//! 오류 정정 수준은 원본과 같은 L이다. 그림의 바이트는 원본과 같지 않다(마스크 선택과 PNG 부호화가 다르다). 계약은 "앱의 카메라가
//! 읽으면 그 링크가 나온다"이고, 시험이 PNG를 다시 읽어 확인한다.
//!
//! - 터미널: 두 줄을 한 글자(반 블록)로 그린다(원본의 `small: true`). 흰 바탕에 검은 점을 ANSI 색으로 못 박는다(어두운 터미널에서도 읽힌다).
//! - PNG: 한 변 `size` 픽셀의 1비트 흑백. 압축하지 않은 zlib 블록으로 쓴다(512픽셀이면 약 33KB).

use qrcode::{Color, EcLevel, QrCode};

/// 표준이 요구하는 둘레의 빈 칸 수.
const QUIET_ZONE: usize = 4;

/// QR을 만들지 못했다(링크가 너무 길다 등).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrError(pub String);

impl std::fmt::Display for QrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "QR 코드를 만들지 못했습니다: {}", self.0)
    }
}

impl std::error::Error for QrError {}

/// 둘레의 빈 칸까지 넣은 점 격자. `true`가 검은 점이다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matrix {
    /// 한 변의 칸 수(빈 칸 포함).
    pub side: usize,
    cells: Vec<bool>,
}

impl Matrix {
    /// 링크의 QR 격자(오류 정정 수준 L).
    pub fn new(text: &str) -> Result<Matrix, QrError> {
        let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L).map_err(|error| QrError(error.to_string()))?;
        let width = code.width();
        let colors = code.to_colors();
        let side = width + QUIET_ZONE * 2;
        let mut cells = vec![false; side * side];
        for (index, color) in colors.iter().enumerate() {
            let (x, y) = (index % width + QUIET_ZONE, index / width + QUIET_ZONE);
            if let Some(cell) = cells.get_mut(y * side + x) {
                *cell = *color == Color::Dark;
            }
        }
        Ok(Matrix { side, cells })
    }

    /// 그 칸이 검은가. 격자 밖은 희다.
    pub fn dark(&self, x: usize, y: usize) -> bool {
        x < self.side && y < self.side && self.cells.get(y * self.side + x).copied().unwrap_or(false)
    }

    /// 터미널에 찍을 글. 줄마다 흰 바탕·검은 글자색을 켜고 끝에서 끈다.
    pub fn terminal(&self) -> String {
        let mut out = String::new();
        for top in (0..self.side).step_by(2) {
            out.push_str("\x1b[47m\x1b[30m");
            for x in 0..self.side {
                out.push(match (self.dark(x, top), self.dark(x, top + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            out.push_str("\x1b[0m\n");
        }
        out
    }

    /// 한 변 `size` 픽셀의 PNG. `size`가 격자보다 작으면 칸마다 한 픽셀로 그린다.
    pub fn png(&self, size: usize) -> Vec<u8> {
        let size = size.max(self.side);
        let row_bytes = size.div_ceil(8);
        let mut raw = Vec::with_capacity((row_bytes + 1) * size);
        for y in 0..size {
            raw.push(0); // 줄 필터: 없음
            let mut row = vec![0u8; row_bytes];
            for x in 0..size {
                // 1비트 회색조에서 1이 흰색이다.
                if !self.dark(x * self.side / size, y * self.side / size)
                    && let Some(byte) = row.get_mut(x / 8) {
                        *byte |= 0x80 >> (x % 8);
                    }
            }
            raw.extend_from_slice(&row);
        }
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let side = u32::try_from(size).unwrap_or(u32::MAX).to_be_bytes();
        let mut header = Vec::with_capacity(13);
        header.extend_from_slice(&side);
        header.extend_from_slice(&side);
        header.extend_from_slice(&[1, 0, 0, 0, 0]); // 비트 깊이 1, 회색조, 압축 0, 필터 0, 인터레이스 없음
        chunk(&mut png, *b"IHDR", &header);
        chunk(&mut png, *b"IDAT", &zlib_stored(&raw));
        chunk(&mut png, *b"IEND", &[]);
        png
    }
}

fn chunk(png: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    png.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(&kind);
    png.extend_from_slice(data);
    let crc = crc32(png.get(start..).unwrap_or(&[]));
    png.extend_from_slice(&crc.to_be_bytes());
}

/// 압축하지 않은(stored) 블록만으로 된 zlib 흐름.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(0xffff).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        out.push(u8::from(blocks.peek().is_none()));
        let len = u16::try_from(block.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "gjcm://pair?o=eyJ2IjoxLCJob3N0SWQiOiJoLTEyMzQiLCJuYW1lIjoicHZlMyIsImhvc3RLZXkiOiJBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBIiwiZW5kcG9pbnRzIjpbIndzOi8vMTAwLjg1LjIxNS4xMTY6Nzc4Ny93cyJdLCJwYWlyaW5nSWQiOiJwLTEiLCJzZWNyZXQiOiJzZWNyZXQiLCJleHAiOiIyMDI2LTExLTEwVDAwOjAwOjAwLjAwMFoifQ";

    /// 시험용 PNG 읽기: 이 모듈이 쓰는 꼴(1비트 회색조, 압축 안 한 블록)만 안다.
    fn read_png(png: &[u8]) -> (usize, Vec<bool>) {
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let mut at = 8;
        let (mut size, mut zlib) = (0usize, Vec::new());
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind = &png[at + 4..at + 8];
            let data = &png[at + 8..at + 8 + len];
            let crc = u32::from_be_bytes(png[at + 8 + len..at + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&png[at + 4..at + 8 + len]), "조각의 CRC가 맞는다");
            match kind {
                b"IHDR" => {
                    size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
                    assert_eq!(&data[4..8], &data[..4]);
                    assert_eq!(&data[8..], &[1, 0, 0, 0, 0]);
                }
                b"IDAT" => zlib.extend_from_slice(data),
                _ => {}
            }
            at += 12 + len;
        }
        assert_eq!(&zlib[..2], &[0x78, 0x01]);
        let mut raw = Vec::new();
        let mut at = 2;
        loop {
            let last = zlib[at] == 1;
            let len = u16::from_le_bytes([zlib[at + 1], zlib[at + 2]]) as usize;
            assert_eq!(u16::from_le_bytes([zlib[at + 3], zlib[at + 4]]), !(len as u16));
            raw.extend_from_slice(&zlib[at + 5..at + 5 + len]);
            at += 5 + len;
            if last {
                break;
            }
        }
        assert_eq!(u32::from_be_bytes(zlib[at..at + 4].try_into().unwrap()), adler32(&raw));
        let row_bytes = size.div_ceil(8);
        let mut dark = Vec::with_capacity(size * size);
        for y in 0..size {
            let row = &raw[y * (row_bytes + 1)..(y + 1) * (row_bytes + 1)];
            assert_eq!(row[0], 0);
            for x in 0..size {
                dark.push(row[1 + x / 8] & (0x80 >> (x % 8)) == 0);
            }
        }
        (size, dark)
    }

    fn decode(side: usize, dark: impl Fn(usize, usize) -> bool) -> String {
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| if dark(x, y) { 0 } else { 255 });
        let grids = image.detect_grids();
        assert_eq!(grids.len(), 1, "QR 하나가 보인다");
        grids[0].decode().unwrap().1
    }

    #[test]
    fn png를_다시_읽으면_링크가_나온다() {
        let matrix = Matrix::new(LINK).unwrap();
        let png = matrix.png(512);
        let (size, dark) = read_png(&png);
        assert_eq!(size, 512);
        assert_eq!(decode(size, |x, y| dark[y * size + x]), LINK);
        assert!(png.len() < 40_000, "{}바이트", png.len());
    }

    #[test]
    fn 터미널_글을_다시_읽으면_링크가_나온다() {
        let matrix = Matrix::new(LINK).unwrap();
        let text = matrix.terminal();
        let lines: Vec<Vec<char>> = text.lines().map(|line| line.trim_start_matches("\x1b[47m\x1b[30m").trim_end_matches("\x1b[0m").chars().collect()).collect();
        assert_eq!(lines.len(), matrix.side.div_ceil(2));
        assert!(lines.iter().all(|line| line.len() == matrix.side));
        let cell = |x: usize, y: usize| match lines[y / 2][x] {
            '█' => true,
            '▀' => y.is_multiple_of(2),
            '▄' => y % 2 == 1,
            _ => false,
        };
        // 칸 하나를 8픽셀로 키워 읽는다.
        assert_eq!(decode(matrix.side * 8, |x, y| cell(x / 8, y / 8)), LINK);
    }

    #[test]
    fn 둘레는_네_칸이_비고_작은_크기는_칸마다_한_픽셀이다() {
        let matrix = Matrix::new("gjcm://pair?o=a").unwrap();
        assert_eq!(matrix.side, 21 + 8, "가장 작은 판(21칸)에 둘레 4칸씩");
        assert!((0..matrix.side).all(|i| !matrix.dark(i, 3) && !matrix.dark(3, i)));
        assert!(matrix.dark(4, 4), "왼쪽 위 위치 찾기 무늬");
        let (size, _) = read_png(&matrix.png(1));
        assert_eq!(size, matrix.side);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn 너무_긴_글은_오류다() {
        assert!(Matrix::new(&"가".repeat(4000)).is_err());
    }
}
