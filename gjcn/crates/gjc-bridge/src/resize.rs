//! 세션에 넣기 전에 이미지를 모델이 받기 좋은 크기로 줄인다.
//!
//! 원본 TUI는 붙여 넣은 이미지를 기본 설정(`images.autoResize`)에서 줄여서 넣는다(원본 `utils/image-resize.ts:77-296`).
//! 그런데 세션 호스트의 올리기 절차(`turn.image.finish`)는 줄이지 않는다(원본 `sdk/host/control/dispatch.ts:274-276`이
//! `autoResize` 없이 부른다). 줄이지 않으면 휴대폰 사진이나 큰 화면 갈무리가 그대로 프로바이더로 가서 비용이 늘고,
//! 한 장 5 MB 같은 프로바이더 한도에 걸려 턴이 실패한다. 그래서 올리기 전에 여기서 원본과 같은 규칙으로 줄인다.
//!
//! 규칙(원본과 같은 값):
//!
//! 1. 가로·세로가 1568 이하이고 크기가 125 KiB(목표의 1/4) 이하면 그대로 둔다.
//! 2. 긴 쪽이 1568을 넘으면 비율을 지켜 줄이고, PNG와 JPEG(품질 80) 가운데 작은 것을 고른다. 500 KiB 이하면 끝.
//! 3. 아직 크면 JPEG 품질을 70·60·50·40으로 낮춘다.
//! 4. 아직 크면 크기를 0.75·0.5·0.35·0.25배로 줄이며 3을 되풀이한다(한 변이 100 미만이 되면 멈춘다).
//! 5. 그래도 크면 마지막에 만든 것을 쓴다.
//!
//! # 원본과 다른 점
//!
//! - WebP로는 다시 만들지 않는다(원본은 PNG·JPEG·WebP 가운데 가장 작은 것을 고른다). 그래서 결과가 원본보다 조금 클 수 있다.
//! - 설정 `images.autoResize`를 읽지 않고 늘 줄인다(이 add-on은 gjc 설정을 읽지 않는다).
//! - JPEG로 만들 때 투명한 곳은 흰색으로 채운다. 사진의 방향 정보(EXIF)는 다시 만들 때 그림에 반영한다(다시 만든 파일에는 그 정보가 없다).
//! - 움직이는 그림(GIF, WebP, APNG)은 여기서 가려낸다([`Fit::Animated`]). 원본 호스트가 받지 않는다(원본 `sdk/host/prompt-image-upload.ts:313-314`).
//! - 4의 첫 단계(1배)는 3과 같은 일이어서 건너뛴다. 결과는 같다.
//!
//! 읽지 못하는 이미지는 그대로 돌려준다(원본 `utils/image-resize.ts:275-295`). 받을지는 호스트가 정한다.

use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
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

/// 움직이는 그림인지. 알 수 없으면(읽지 못하면) 아니라고 본다. 받을지는 호스트가 정한다.
fn animated(bytes: &[u8], mime: &str) -> bool {
    match mime {
        "image/gif" => GifDecoder::new(Cursor::new(bytes)).is_ok_and(|d| d.into_frames().take(2).filter(Result::is_ok).count() > 1),
        "image/webp" => WebPDecoder::new(Cursor::new(bytes)).is_ok_and(|d| d.has_animation()),
        "image/png" => PngDecoder::new(Cursor::new(bytes)).is_ok_and(|d| d.is_apng().unwrap_or(false)),
        _ => false,
    }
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
    eight.write_with_encoder(PngEncoder::new(&mut out)).ok()?;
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

/// [`fit`]의 결과.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fit {
    /// 이미지로 올릴 수 있다.
    Image(Fitted),
    /// 움직이는 그림이라 이미지로 올릴 수 없다. 받은 내용을 그대로 돌려준다.
    Animated(Vec<u8>),
}

/// 이미지를 모델이 받기 좋은 크기로 맞춘다. `mime`은 내용으로 알아낸 형식이다.
pub fn fit(bytes: Vec<u8>, mime: &'static str) -> Fit {
    if animated(&bytes, mime) {
        return Fit::Animated(bytes);
    }
    let untouched = |bytes: Vec<u8>| Fit::Image(Fitted { bytes, mime, resized: None });
    let header = ImageReader::new(Cursor::new(bytes.as_slice())).with_guessed_format().ok().and_then(|r| r.into_dimensions().ok());
    let Some((width, height)) = header else { return untouched(bytes) };
    if width <= MAX_SIDE && height <= MAX_SIDE && bytes.len() <= TARGET_BYTES / 4 {
        return untouched(bytes);
    }
    let Some(image) = decode(&bytes) else { return untouched(bytes) };
    // 방향 정보를 반영하면 가로와 세로가 바뀔 수 있다.
    let (width, height) = (image.width(), image.height());
    let (target_w, target_h) = bounded(width, height);
    let sized = |w: u32, h: u32| if (w, h) == (width, height) { image.clone() } else { image.resize_exact(w, h, FilterType::Lanczos3) };
    let done = |bytes: Vec<u8>, mime: &'static str, w: u32, h: u32| Fit::Image(Fitted { bytes, mime, resized: Some((width, height, w, h)) });

    // 2. 한도에 맞춰 줄이고 PNG와 JPEG 가운데 작은 것.
    let first = sized(target_w, target_h);
    let rgb = on_white(&first);
    let mut best: Option<(Vec<u8>, &'static str, u32, u32)> = match (encode_png(&first), encode_jpeg(&rgb, FIRST_QUALITY)) {
        (Some(png), Some(jpeg)) if png.len() <= jpeg.len() => Some((png, "image/png", target_w, target_h)),
        (_, Some(jpeg)) => Some((jpeg, "image/jpeg", target_w, target_h)),
        (Some(png), None) => Some((png, "image/png", target_w, target_h)),
        (None, None) => None,
    };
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
    use image::codecs::gif::GifEncoder;
    use image::{Frame, ImageFormat, Rgba, RgbaImage};

    /// 압축이 잘 안 되는 그림(결정적 난수).
    fn noisy(width: u32, height: u32) -> RgbImage {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        RgbImage::from_fn(width, height, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            image::Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8])
        })
    }

    /// 사진처럼 부드럽게 변하는 그림.
    fn smooth(width: u32, height: u32) -> RgbImage {
        RgbImage::from_fn(width, height, |x, y| image::Rgb([(x * 255 / width) as u8, (y * 255 / height) as u8, ((x + y) * 255 / (width + height)) as u8]))
    }

    fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    fn image(fit: Fit) -> Fitted {
        match fit {
            Fit::Image(fitted) => fitted,
            Fit::Animated(_) => panic!("움직이는 그림으로 봤다"),
        }
    }

    fn size_of(fitted: &Fitted) -> (u32, u32) {
        let image = image::load_from_memory(&fitted.bytes).unwrap();
        (image.width(), image.height())
    }

    #[test]
    fn 작은_그림은_그대로_둔다() {
        let png = encoded(&DynamicImage::ImageRgb8(smooth(300, 200)), ImageFormat::Png);
        assert!(png.len() <= TARGET_BYTES / 4);
        assert_eq!(fit(png.clone(), "image/png"), Fit::Image(Fitted { bytes: png, mime: "image/png", resized: None }));
    }

    #[test]
    fn 큰_사진은_긴_쪽을_1568로_줄인다() {
        let jpeg = encoded(&DynamicImage::ImageRgb8(smooth(3000, 2000)), ImageFormat::Jpeg);
        let fitted = image(fit(jpeg, "image/jpeg"));
        assert_eq!(fitted.resized, Some((3000, 2000, 1568, 1045)));
        assert_eq!(size_of(&fitted), (1568, 1045));
        assert!(fitted.bytes.len() <= TARGET_BYTES, "{}", fitted.bytes.len());
        assert_eq!(crate::image::sniff(&fitted.bytes), Some(fitted.mime), "형식 표시는 실제 내용과 같다");
    }

    #[test]
    fn 세로로_긴_그림도_비율을_지킨다() {
        assert_eq!(bounded(1000, 4000), (392, 1568));
        assert_eq!(bounded(4032, 3024), (1568, 1176));
        assert_eq!(bounded(1568, 1568), (1568, 1568));
        assert_eq!(bounded(20000, 10), (1568, 1), "아주 가는 그림도 한 변이 0이 되지 않는다");
    }

    #[test]
    fn 한도_안이어도_큰_파일은_다시_만든다() {
        // 색이 몇 가지뿐인 화면 갈무리 같은 그림은 PNG가 가장 작다.
        let flat = RgbImage::from_fn(1500, 1000, |x, _| if x < 750 { image::Rgb([255, 255, 255]) } else { image::Rgb([20, 20, 20]) });
        // JPEG 끝 뒤에 군더더기를 붙여 파일만 크게 만든다.
        let padded = [encoded(&DynamicImage::ImageRgb8(flat), ImageFormat::Jpeg), vec![0; TARGET_BYTES / 4]].concat();
        let fitted = image(fit(padded, "image/jpeg"));
        assert_eq!((fitted.mime, fitted.resized), ("image/png", Some((1500, 1000, 1500, 1000))), "크기는 그대로, 형식만 작은 쪽으로");
        assert!(fitted.bytes.len() <= TARGET_BYTES, "{}", fitted.bytes.len());
    }

    #[test]
    fn 압축이_안_되는_그림은_품질과_크기를_낮춰_목표에_맞춘다() {
        let png = encoded(&DynamicImage::ImageRgb8(noisy(1568, 1568)), ImageFormat::Png);
        assert!(png.len() > 5_000_000);
        let fitted = image(fit(png, "image/png"));
        let (_, _, w, h) = fitted.resized.unwrap();
        assert_eq!(fitted.mime, "image/jpeg");
        assert!(fitted.bytes.len() <= TARGET_BYTES, "{}", fitted.bytes.len());
        assert!(w < 1568 && w == h && w >= 100, "크기를 줄여서야 맞는다: {w}x{h}");
        assert_eq!(size_of(&fitted), (w, h));
    }

    #[test]
    fn 투명한_곳은_흰색으로_채운다() {
        let half = RgbaImage::from_fn(4, 1, |x, _| match x {
            0 => Rgba([0, 0, 0, 0]),
            1 => Rgba([0, 0, 0, 255]),
            2 => Rgba([200, 100, 0, 128]),
            _ => Rgba([10, 20, 30, 255]),
        });
        let rgb = on_white(&DynamicImage::ImageRgba8(half));
        assert_eq!(rgb.pixels().map(|p| p.0).collect::<Vec<_>>(), [[255, 255, 255], [0, 0, 0], [227, 177, 127], [10, 20, 30]]);
    }

    #[test]
    fn 사진의_방향_정보를_그림에_반영한다() {
        // 가로 2000×1000으로 저장됐지만 "시계 방향으로 90도 돌려 보라"(방향 6)는 표시가 붙은 사진.
        let jpeg = encoded(&DynamicImage::ImageRgb8(smooth(2000, 1000)), ImageFormat::Jpeg);
        let exif = [b"Exif\0\0".as_slice(), b"MM\0\x2a\0\0\0\x08", &[0, 1], &[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0], &[0, 0, 0, 0]].concat();
        let segment = [&[0xff, 0xe1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif].concat();
        let tagged = [&jpeg[..2], &segment, &jpeg[2..]].concat();
        let fitted = image(fit(tagged, "image/jpeg"));
        assert_eq!(fitted.resized, Some((1000, 2000, 784, 1568)), "세로 사진으로 다룬다");
        assert_eq!(size_of(&fitted), (784, 1568));
    }

    #[test]
    fn 움직이는_그림은_가려낸다() {
        let frame = |shade: u8| Frame::new(RgbaImage::from_pixel(8, 8, Rgba([shade, 0, 0, 255])));
        let mut moving = Vec::new();
        GifEncoder::new(&mut moving).encode_frames([frame(0), frame(200)]).unwrap();
        assert_eq!(fit(moving.clone(), "image/gif"), Fit::Animated(moving));
        let mut still = Vec::new();
        GifEncoder::new(&mut still).encode_frames([frame(0)]).unwrap();
        assert_eq!(fit(still.clone(), "image/gif"), Fit::Image(Fitted { bytes: still, mime: "image/gif", resized: None }));
    }

    #[test]
    fn 읽지_못하는_것은_그대로_돌려준다() {
        let broken = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
        assert_eq!(fit(broken.clone(), "image/png"), Fit::Image(Fitted { bytes: broken, mime: "image/png", resized: None }), "받을지는 호스트가 정한다");
        // 머리말은 맞지만 내용이 잘린 큰 그림.
        let png = encoded(&DynamicImage::ImageRgb8(noisy(1600, 400)), ImageFormat::Png);
        let cut = png[..png.len() / 2].to_vec();
        assert_eq!(image(fit(cut.clone(), "image/png")), Fitted { bytes: cut, mime: "image/png", resized: None });
    }
}
