//! 모델에 줄 이미지를 줄이는 규칙. 원본 `utils/image-resize.ts`(`resizeImageBuffer`)와 같은 값을 쓴다. read 도구와 MCP 결과가 같이 쓴다.
//! `gjc-bridge/src/resize.rs`에도 같은 규칙이 있다(그 크레이트는 움직이는 그림을 가려내고 gjc 설정을 읽지 않는다).
//! 원본과 다른 점: 원본은 첫 시도에서 PNG·JPEG·손실 WebP(품질 80) 가운데 가장 작은 것을 고르고 품질 사다리에도 손실 WebP를 넣는다.
//! 이 구현의 WebP 인코더(`image-webp`)는 무손실만 만들므로 첫 시도에만 무손실 WebP를 후보로 넣는다(`GJC_NO_WEBP`=1/true면 뺀다).

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
use std::io::Cursor;

/// 가로·세로 한도(원본 `maxWidth`·`maxHeight`).
const MAX_SIDE: u32 = 1568;
/// 줄인 결과의 목표 크기(원본 `DEFAULT_IMAGE_RESIZE_MAX_BYTES`).
const TARGET_BYTES: usize = 500 * 1024;
/// 첫 시도의 JPEG 품질(원본 `jpegQuality`).
const FIRST_QUALITY: u8 = 80;
const QUALITY_STEPS: [u8; 4] = [70, 60, 50, 40];
const SCALE_STEPS: [f64; 4] = [0.75, 0.5, 0.35, 0.25];
/// 풀 때 쓰는 메모리 한도. 호스트가 받는 가장 큰 그림(4천만 화소, 원본 `utils/image-limits.ts:9`)을 풀 수 있는 크기다.
const DECODE_LIMIT_BYTES: u64 = 512 * 1024 * 1024;
/// 호스트가 받는 한 변의 한도(원본 `utils/image-limits.ts:8`).
const DECODE_LIMIT_SIDE: u32 = 20_000;

/// 줄인 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fitted {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    /// 다시 만들었으면 (원래 가로, 원래 세로, 결과 가로, 결과 세로). 그대로 뒀으면 `None`.
    pub resized: Option<(u32, u32, u32, u32)>,
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(DECODE_LIMIT_SIDE);
    limits.max_image_height = Some(DECODE_LIMIT_SIDE);
    limits.max_alloc = Some(DECODE_LIMIT_BYTES);
    limits
}

/// 한도에 맞춘 크기. 원본과 같은 차례로 계산한다(가로를 먼저 맞추고 세로를 맞춘다, 반올림).
fn bounded(width: u32, height: u32) -> (u32, u32) {
    let (mut w, mut h) = (f64::from(width), f64::from(height));
    let max = f64::from(MAX_SIDE);
    if w > max {
        h = (h * max / w).round();
        w = max;
    }
    if h > max {
        w = (w * max / h).round();
        h = max;
    }
    // 값은 1 이상 1568 이하다.
    ((w.max(1.0)) as u32, (h.max(1.0)) as u32)
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    // 채널마다 8비트로 맞춘다(16비트 PNG는 받는 쪽이 드물다).
    let eight = if image.color().has_alpha() { DynamicImage::ImageRgba8(image.to_rgba8()) } else { DynamicImage::ImageRgb8(image.to_rgb8()) };
    let mut out = Vec::new();
    eight.write_with_encoder(PngEncoder::new_with_quality(&mut out, CompressionType::Best, PngFilter::Adaptive)).ok()?;
    Some(out)
}

/// 투명한 곳을 흰색으로 채운 RGB 그림. JPEG에는 투명도가 없다.
fn on_white(image: &DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (to, from) in out.pixels_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = from.0;
        let blend = |c: u8| ((u32::from(c) * u32::from(a) + 255 * (255 - u32::from(a)) + 127) / 255) as u8;
        to.0 = [blend(r), blend(g), blend(b)];
    }
    out
}

/// 무손실 WebP(8비트 RGB·RGBA).
fn encode_webp(image: &DynamicImage) -> Option<Vec<u8>> {
    let eight = if image.color().has_alpha() { DynamicImage::ImageRgba8(image.to_rgba8()) } else { DynamicImage::ImageRgb8(image.to_rgb8()) };
    let mut out = Vec::new();
    eight.write_with_encoder(WebPEncoder::new_lossless(&mut out)).ok()?;
    Some(out)
}

/// 원본 `isWebPExcluded`: `GJC_NO_WEBP`가 `1`·`true`(대소문자 무시)일 때만 WebP를 뺀다.
fn webp_excluded() -> bool {
    std::env::var("GJC_NO_WEBP").is_ok_and(|v| v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true"))
}

fn encode_jpeg(rgb: &RgbImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality).encode_image(rgb).ok()?;
    Some(out)
}

/// 이미지를 풀고 사진의 방향 정보를 반영한다.
fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    reader.limits(limits());
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some(image)
}

/// 원본 `formatDimensionNote`.
pub fn dimension_note(original: (u32, u32), now: (u32, u32)) -> Option<String> {
    if original.0 == 0 || original.1 == 0 || now.0 == 0 || now.1 == 0 || original == now {
        return None;
    }
    let scale = f64::from(original.0) / f64::from(now.0);
    Some(format!("[Image: original {}x{}, displayed at {}x{}. Multiply coordinates by {scale:.2} to map to original image.]", original.0, original.1, now.0, now.1))
}

/// 이미지를 모델이 받기 좋은 크기로 맞춘다. `mime`은 내용으로 알아낸 형식이다.
pub fn fit(bytes: Vec<u8>, mime: &'static str) -> Fitted {
    let untouched = |bytes: Vec<u8>| Fitted { bytes, mime, resized: None };
    let header = ImageReader::new(Cursor::new(bytes.as_slice())).with_guessed_format().ok().and_then(|r| r.into_dimensions().ok());
    let Some((width, height)) = header else { return untouched(bytes) };
    let exclude_webp = webp_excluded();
    if width <= MAX_SIDE && height <= MAX_SIDE && bytes.len() <= TARGET_BYTES / 4 && !(exclude_webp && mime == "image/webp") {
        return untouched(bytes);
    }
    let Some(image) = decode(&bytes) else { return untouched(bytes) };
    // 방향 정보를 반영하면 가로와 세로가 바뀔 수 있다.
    let (width, height) = (image.width(), image.height());
    let (target_w, target_h) = bounded(width, height);
    let sized = |w: u32, h: u32| if (w, h) == (width, height) { image.clone() } else { image.resize_exact(w, h, FilterType::Lanczos3) };
    let done = |bytes: Vec<u8>, mime: &'static str, w: u32, h: u32| Fitted { bytes, mime, resized: Some((width, height, w, h)) };

    // 2. 한도에 맞춰 줄이고 PNG·JPEG(·WebP) 가운데 가장 작은 것(같으면 앞 후보, 원본 `pickSmallest`).
    let first = sized(target_w, target_h);
    let rgb = on_white(&first);
    let candidates = [
        encode_png(&first).map(|b| (b, "image/png")),
        encode_jpeg(&rgb, FIRST_QUALITY).map(|b| (b, "image/jpeg")),
        if exclude_webp { None } else { encode_webp(&first).map(|b| (b, "image/webp")) },
    ];
    let mut best: Option<(Vec<u8>, &'static str, u32, u32)> =
        candidates.into_iter().flatten().fold(None, |best, (b, m)| match best {
            Some(cur) if cur.0.len() <= b.len() => Some(cur),
            _ => Some((b, m, target_w, target_h)),
        });
    if let Some((bytes, mime, w, h)) = best.take_if(|b| b.0.len() <= TARGET_BYTES) {
        return done(bytes, mime, w, h);
    }
    // 3. 품질을 낮춘다.
    for quality in QUALITY_STEPS {
        if let Some(jpeg) = encode_jpeg(&rgb, quality) {
            if jpeg.len() <= TARGET_BYTES {
                return done(jpeg, "image/jpeg", target_w, target_h);
            }
            best = Some((jpeg, "image/jpeg", target_w, target_h));
        }
    }
    // 4. 크기를 줄이며 품질을 낮춘다.
    for scale in SCALE_STEPS {
        let (w, h) = ((f64::from(target_w) * scale).round() as u32, (f64::from(target_h) * scale).round() as u32);
        if w < 100 || h < 100 {
            break;
        }
        let rgb = on_white(&sized(w, h));
        for quality in QUALITY_STEPS {
            if let Some(jpeg) = encode_jpeg(&rgb, quality) {
                if jpeg.len() <= TARGET_BYTES {
                    return done(jpeg, "image/jpeg", w, h);
                }
                best = Some((jpeg, "image/jpeg", w, h));
            }
        }
    }
    // 5. 마지막에 만든 것. 하나도 만들지 못했으면 그대로 둔다.
    match best {
        Some((bytes, mime, w, h)) => done(bytes, mime, w, h),
        None => untouched(bytes),
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb};

    fn encoded(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| Rgb([(x * 7 % 256) as u8, (y * 3 % 256) as u8, ((x + y) % 256) as u8])));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    #[test]
    fn 작은_그림은_그대로_두고_큰_그림은_1568에_맞춘다() {
        let small = encoded(16, 12, ImageFormat::Png);
        assert_eq!(fit(small.clone(), "image/png"), Fitted { bytes: small, mime: "image/png", resized: None });
        let huge = fit(encoded(3000, 1000, ImageFormat::Png), "image/png");
        let (ow, oh, w, h) = huge.resized.unwrap();
        assert_eq!((ow, oh, w, h), (3000, 1000, 1568, 523));
        assert!(huge.bytes.len() <= TARGET_BYTES);
        let out = ImageReader::new(Cursor::new(&huge.bytes)).with_guessed_format().unwrap().into_dimensions().unwrap();
        assert_eq!(out, (1568, 523));
        assert_eq!(dimension_note((ow, oh), (w, h)).unwrap(), "[Image: original 3000x1000, displayed at 1568x523. Multiply coordinates by 1.91 to map to original image.]");
    }

    #[test]
    fn 깨진_그림은_그대로_돌려준다() {
        let broken = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 20]].concat();
        assert_eq!(fit(broken.clone(), "image/png").resized, None);
    }
}
