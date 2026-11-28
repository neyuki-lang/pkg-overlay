//! Image bytes to scaled, premultiplied BGRA frames.

use crate::Frame;
use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use image::imageops::FilterType;
use image::{AnimationDecoder, ImageFormat, RgbaImage};
use std::io::Cursor;
use std::time::Duration;

pub struct Decoded {
    pub w: u32,
    pub h: u32,
    pub frames: Vec<Frame>,
}

const MAX_FRAMES: usize = 1000;
/// Memory for every scaled frame together.
const MAX_BYTES: usize = 384 << 20;

fn delay_of(d: image::Delay) -> Duration {
    let (n, den) = d.numer_denom_ms();
    let ms = if den == 0 { 0 } else { n / den };
    // Browsers read 0-10 ms as 100 ms; so do we.
    Duration::from_millis(if ms <= 10 { 100 } else { ms as u64 })
}

fn collect(frames: image::Frames<'_>) -> Result<Vec<(RgbaImage, Duration)>, String> {
    let mut out = Vec::new();
    for f in frames.take(MAX_FRAMES) {
        let f = f.map_err(|e| format!("cannot decode frame: {e}"))?;
        let delay = delay_of(f.delay());
        out.push((f.into_buffer(), delay));
    }
    if out.is_empty() {
        return Err("image has no frames".into());
    }
    Ok(out)
}

fn raw_frames(bytes: &[u8]) -> Result<Vec<(RgbaImage, Duration)>, String> {
    let format = image::guess_format(bytes)
        .map_err(|_| "not a supported image (GIF, PNG, WebP, JPEG, BMP)".to_string())?;
    let err = |e: image::ImageError| format!("cannot decode image: {e}");
    match format {
        ImageFormat::Gif => collect(
            GifDecoder::new(Cursor::new(bytes))
                .map_err(err)?
                .into_frames(),
        ),
        ImageFormat::WebP => {
            let d = WebPDecoder::new(Cursor::new(bytes)).map_err(err)?;
            if d.has_animation() {
                collect(d.into_frames())
            } else {
                still(bytes)
            }
        }
        ImageFormat::Png => {
            let d = PngDecoder::new(Cursor::new(bytes)).map_err(err)?;
            if d.is_apng().map_err(err)? {
                collect(d.apng().map_err(err)?.into_frames())
            } else {
                still(bytes)
            }
        }
        _ => still(bytes),
    }
}

fn still(bytes: &[u8]) -> Result<Vec<(RgbaImage, Duration)>, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("cannot decode image: {e}"))?;
    Ok(vec![(img.to_rgba8(), Duration::from_secs(3600))])
}

/// Premultiplied BGRA, the byte order of little-endian ARGB8888 on Wayland
/// and of 32-bit ZPixmaps on X11.
fn to_bgra_premul(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.as_raw().len());
    for px in img.as_raw().chunks_exact(4) {
        let a = px[3] as u32;
        let m = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        out.extend_from_slice(&[m(px[2]), m(px[1]), m(px[0]), px[3]]);
    }
    out
}

/// Width, height and frame count, read from the headers without decoding
/// any pixels, so it is cheap enough to call on the script thread.
pub fn probe(bytes: &[u8]) -> Result<(u32, u32, usize), String> {
    let format = image::guess_format(bytes)
        .map_err(|_| "not a supported image (GIF, PNG, WebP, JPEG, BMP)".to_string())?;
    let (w, h, n) = match format {
        ImageFormat::Gif => {
            let mut opts = gif::DecodeOptions::new();
            opts.skip_frame_decoding(true);
            let mut d = opts
                .read_info(Cursor::new(bytes))
                .map_err(|e| format!("cannot decode image: {e}"))?;
            let (w, h) = (d.width() as u32, d.height() as u32);
            let mut n = 0usize;
            while n < MAX_FRAMES {
                match d.read_next_frame() {
                    Ok(Some(_)) => n += 1,
                    Ok(None) => break,
                    // A truncated tail: browsers show what is there, and so does `decode`.
                    Err(_) if n > 0 => break,
                    Err(e) => return Err(format!("cannot decode image: {e}")),
                }
            }
            (w, h, n)
        }
        ImageFormat::Png => {
            let r = png::Decoder::new(Cursor::new(bytes))
                .read_info()
                .map_err(|e| format!("cannot decode image: {e}"))?;
            let info = r.info();
            let n = info.animation_control.map_or(1, |a| a.num_frames.max(1) as usize);
            (info.width, info.height, n)
        }
        ImageFormat::WebP => {
            let d = image_webp::WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("cannot decode image: {e}"))?;
            let (w, h) = d.dimensions();
            let n = d.num_frames().max(1) as usize; // 0 for a still
            (w, h, n)
        }
        _ => {
            let (w, h) = image::ImageReader::with_format(Cursor::new(bytes), format)
                .into_dimensions()
                .map_err(|e| format!("cannot decode image: {e}"))?;
            (w, h, 1)
        }
    };
    if w == 0 || h == 0 {
        return Err("image is empty".into());
    }
    if n == 0 {
        return Err("image has no frames".into());
    }
    Ok((w, h, n.min(MAX_FRAMES)))
}

/// Decodes `bytes` and fits every frame within `max_w` x `max_h`, keeping
/// the aspect ratio (images are scaled up as well as down, so the width the
/// sender asked for is the width shown).
pub fn decode(bytes: &[u8], max_w: u32, max_h: u32) -> Result<Decoded, String> {
    let raw = raw_frames(bytes)?;
    let (iw, ih) = raw[0].0.dimensions();
    if iw == 0 || ih == 0 {
        return Err("image is empty".into());
    }
    let scale = (max_w as f64 / iw as f64).min(max_h as f64 / ih as f64);
    let w = ((iw as f64 * scale).round() as u32).max(1);
    let h = ((ih as f64 * scale).round() as u32).max(1);
    let per_frame = w as usize * h as usize * 4;
    let keep = (MAX_BYTES / per_frame.max(1)).max(1).min(raw.len());
    if keep < raw.len() {
        return Err(format!(
            "animation too large: {} frames at {w}x{h} would need {} MiB",
            raw.len(),
            raw.len() * per_frame >> 20
        ));
    }
    let frames = raw
        .into_iter()
        .map(|(img, delay)| {
            let img = if img.dimensions() == (w, h) {
                img
            } else {
                image::imageops::resize(&img, w, h, FilterType::Triangle)
            };
            Frame {
                data: to_bgra_premul(&img),
                delay,
            }
        })
        .collect();
    Ok(Decoded { w, h, frames })
}
