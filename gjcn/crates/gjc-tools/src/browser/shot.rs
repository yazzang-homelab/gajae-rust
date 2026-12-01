//! 스크린샷(원본 `tab-worker.ts` `#captureScreenshot` 855-905, `screenshot-format.ts`, `utils/image-resize.ts`).
//! 원본 변환기는 PNG·JPEG·WebP 가운데 가장 작은 것을 고른다. 여기에는 WebP 인코더가 없어 PNG·JPEG만 겨룬다(결과 바이트·형식이 다를 수 있다).


use base64::Engine as _;
use gjc_core::{ImageContent, UserContentBlock};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageEncoder};
use serde_json::{Value, json};

use super::tab::{R, Tab};

const MAX_SIDE: u32 = 1024;
const MAX_BYTES: usize = 150 * 1024;
const FIRST_QUALITY: u8 = 70;

struct Encoded {
    bytes: Vec<u8>,
    mime: &'static str,
}

fn encode_png(img: &DynamicImage) -> Option<Encoded> {
    let rgba = img.to_rgba8();
    let mut out = Vec::new();
    PngEncoder::new(&mut out).write_image(rgba.as_raw(), rgba.width(), rgba.height(), image::ExtendedColorType::Rgba8).ok()?;
    Some(Encoded { bytes: out, mime: "image/png" })
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Option<Encoded> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality).write_image(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8).ok()?;
    Some(Encoded { bytes: out, mime: "image/jpeg" })
}

fn smallest(c: Vec<Option<Encoded>>) -> Option<Encoded> {
    c.into_iter().flatten().min_by_key(|e| e.bytes.len())
}

/// 원본 `resizeImageBuffer`의 순서: 한도 안이고 `maxBytes/4` 이하면 그대로, 아니면 목표 크기로 줄여 가장 작은 것, 안 되면 JPEG 품질 사다리, 그다음 크기 사다리.
fn resize(png: &[u8]) -> (Vec<u8>, &'static str, u32, u32, u32, u32, bool) {
    let Ok(img) = image::load_from_memory(png) else { return (png.to_vec(), "image/png", 0, 0, 0, 0, false) };
    let (ow, oh) = (img.width(), img.height());
    if ow <= MAX_SIDE && oh <= MAX_SIDE && png.len() <= MAX_BYTES / 4 {
        return (png.to_vec(), "image/png", ow, oh, ow, oh, false);
    }
    let (mut tw, mut th) = (ow, oh);
    if tw > MAX_SIDE {
        th = ((th as f64) * MAX_SIDE as f64 / tw as f64).round() as u32;
        tw = MAX_SIDE;
    }
    if th > MAX_SIDE {
        tw = ((tw as f64) * MAX_SIDE as f64 / th as f64).round() as u32;
        th = MAX_SIDE;
    }
    let at = |w: u32, h: u32| img.resize_exact(w.max(1), h.max(1), FilterType::Lanczos3);
    let scaled = at(tw, th);
    let mut best = smallest(vec![encode_png(&scaled), encode_jpeg(&scaled, FIRST_QUALITY)]).expect("encode");
    let done = |b: Encoded, w, h| (b.bytes, b.mime, ow, oh, w, h, true);
    if best.bytes.len() <= MAX_BYTES {
        return done(best, tw, th);
    }
    for q in [70u8, 60, 50, 40] {
        best = encode_jpeg(&scaled, q).expect("encode");
        if best.bytes.len() <= MAX_BYTES {
            return done(best, tw, th);
        }
    }
    let (mut fw, mut fh) = (tw, th);
    for scale in [1.0f64, 0.75, 0.5, 0.35, 0.25] {
        fw = ((tw as f64) * scale).round() as u32;
        fh = ((th as f64) * scale).round() as u32;
        if fw < 100 || fh < 100 {
            break;
        }
        let s = at(fw, fh);
        for q in [70u8, 60, 50, 40] {
            best = encode_jpeg(&s, q).expect("encode");
            if best.bytes.len() <= MAX_BYTES {
                return done(best, fw, fh);
            }
        }
    }
    done(best, fw, fh)
}

fn kb(n: usize) -> String {
    format!("{:.2}", n as f64 / 1024.0)
}

/// 화면을 찍어 모델에 줄 그림과 안내 글을 `displays`에 넣고, 세부 정보(`details.screenshots[]`)를 돌려준다.
pub async fn capture(tab: &Tab, displays: &mut Vec<UserContentBlock>) -> R<Value> {
    let r = tab.cmd("Page.captureScreenshot", json!({"format": "png"})).await?;
    let raw = base64::engine::general_purpose::STANDARD.decode(r["data"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
    let (bytes, mime, ow, oh, w, h, was_resized) = resize(&raw);
    let dest = write_private(&bytes).map_err(|e| e.to_string())?;
    let mut lines = vec!["Screenshot captured".to_string(), format!("Format: {mime} ({} KB)", kb(bytes.len())), format!("Dimensions: {w}x{h}")];
    if was_resized && ow != 0 && oh != 0 && w != 0 && h != 0 && !(w == ow && h == oh) {
        lines.push(format!("[Image: original {ow}x{oh}, displayed at {w}x{h}. Multiply coordinates by {:.2} to map to original image.]", ow as f64 / w as f64));
    }
    displays.push(UserContentBlock::text(lines.join("\n")));
    displays.push(UserContentBlock::Image(ImageContent { data: base64::engine::general_purpose::STANDARD.encode(&bytes), mime_type: mime.to_string() }));
    Ok(json!({"dest": dest, "mimeType": mime, "bytes": bytes.len(), "width": w, "height": h}))
}

/// 임시 폴더에 전용(0700) 폴더를 만들어 0600 파일로 쓴다(원본 `writePrivateScreenshot`).
fn write_private(bytes: &[u8]) -> std::io::Result<String> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let root = std::env::temp_dir();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let dir = root.join(format!("gjc-sshots-{:x}{:x}", std::process::id(), nanos & 0xffff_ffff));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let dest = dir.join("screenshot.png");
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&dest)?;
    f.write_all(bytes)?;
    Ok(dest.to_string_lossy().into_owned())
}
