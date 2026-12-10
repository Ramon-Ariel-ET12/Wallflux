//! Source acquisition and color sampling.
//!
//! A wallpaper is reduced to a small set of opaque pixels; the most vivid
//! representative color becomes the palette source. Static images and animated
//! GIFs are decoded by the `image` crate (the GIF's first frame); videos are
//! reduced to their first frame by `ffmpeg` when it is installed.
//!
//! Original algorithm: downscale to a working size, bucket opaque pixels by
//! 5-bit RGB, then score each bucket by population × saturation × mid-lightness
//! preference. Ties and flat images fall back to the mean.

use std::collections::HashMap;
use std::path::Path;

use wallflux_core::{media_kind, MediaKind};

use crate::error::ColorError;
use crate::rgb::Rgb;

/// Working thumbnail width; height follows aspect ratio.
const THUMB_W: u32 = 160;

/// Downscaled opaque pixels plus the image mean.
#[derive(Debug)]
pub struct Sample {
    pub pixels: Vec<Rgb>,
    pub mean: Rgb,
}

/// Read the bytes the sampler decodes: the file itself, or the first frame of a
/// video.
///
/// The bytes also identify the source in the palette cache, so a video gets one
/// cache entry per actual first frame rather than per path.
pub fn source_bytes(path: &Path) -> Result<Vec<u8>, ColorError> {
    match media_kind(path) {
        MediaKind::Video => first_video_frame(path),
        MediaKind::Image | MediaKind::Gif => {
            std::fs::read(path).map_err(|source| ColorError::ImageRead {
                path: path.display().to_string(),
                source,
            })
        }
    }
}

/// Extract the first frame of a video as PNG bytes.
fn first_video_frame(path: &Path) -> Result<Vec<u8>, ColorError> {
    let label = path.display().to_string();
    let unavailable = |detail: String| ColorError::VideoFrame {
        path: label.clone(),
        detail,
    };
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                unavailable(
                    "ffmpeg is not installed (it is needed for a video's first frame)".into(),
                )
            } else {
                unavailable(e.to_string())
            }
        })?;
    if !output.status.success() {
        return Err(unavailable(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    if output.stdout.is_empty() {
        return Err(unavailable("ffmpeg produced no frame".into()));
    }
    Ok(output.stdout)
}

/// Read and sample a wallpaper file.
pub fn sample_path(path: &Path) -> Result<Sample, ColorError> {
    let bytes = source_bytes(path)?;
    sample_bytes(&bytes, &path.display().to_string())
}

/// Sample already-read image bytes (PNG/JPEG/GIF, or a PNG video frame).
pub fn sample_bytes(bytes: &[u8], label: &str) -> Result<Sample, ColorError> {
    let img = image::load_from_memory(bytes).map_err(|e| ColorError::ImageDecode {
        path: label.to_string(),
        detail: e.to_string(),
    })?;
    let thumb = img.thumbnail(THUMB_W, THUMB_W);
    let rgba = thumb.to_rgba8();
    let mut pixels = Vec::with_capacity((rgba.width() * rgba.height()) as usize);
    let (mut acc_r, mut acc_g, mut acc_b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for px in rgba.pixels() {
        if px[3] < 128 {
            continue;
        }
        // `to_rgba8` yields straight alpha, so the sample uses the stored
        // colour as-is; scaling by alpha would only darken translucent pixels.
        let (r, g, b) = (px[0] as u64, px[1] as u64, px[2] as u64);
        pixels.push(Rgb::new(r as u8, g as u8, b as u8));
        acc_r += r;
        acc_g += g;
        acc_b += b;
        n += 1;
    }
    if pixels.is_empty() {
        return Err(ColorError::ImageDecode {
            path: label.to_string(),
            detail: "no opaque pixels".into(),
        });
    }
    let mean = Rgb::new((acc_r / n) as u8, (acc_g / n) as u8, (acc_b / n) as u8);
    Ok(Sample { pixels, mean })
}

/// Pick the source color from a sample.
///
/// Near-gray buckets are ignored while any saturated bucket exists, so a
/// colorful minority still beats a flat background; a fully gray image falls
/// back to its mean.
pub fn pick_source(sample: &Sample) -> Rgb {
    // 5-bit buckets keep near-identical pixels together while staying fast.
    // Bucket = (count, sum_r, sum_g, sum_b, sat_x1000, bonus_x1000).
    type Bucket = (u64, u64, u64, u64, u64, u64);
    let mut buckets: HashMap<(u8, u8, u8), Bucket> = HashMap::new();
    for px in &sample.pixels {
        let key = (px.r >> 3, px.g >> 3, px.b >> 3);
        let e = buckets.entry(key).or_insert((0, 0, 0, 0, 0, 0));
        e.0 += 1;
        e.1 += px.r as u64;
        e.2 += px.g as u64;
        e.3 += px.b as u64;
        let (_, s, l) = px.to_hsl();
        e.4 += (s * 1000.0) as u64;
        e.5 += (mid_bonus(l) * 1000.0) as u64;
    }
    let any_vivid = buckets.values().any(|b| b.4 / b.0 >= 200);
    let total = sample.pixels.len() as f64;
    let mut best: Option<(Rgb, f64)> = None;
    for (_, (count, sr, sg, sb, sat, bonus)) in buckets {
        let avg_sat = sat as f64 / count as f64 / 1000.0;
        if any_vivid && avg_sat < 0.2 {
            continue;
        }
        let n = count as f64;
        let population = n / total;
        let avg_bonus = bonus as f64 / n / 1000.0;
        let score = population * (0.25 + avg_sat + avg_bonus);
        let candidate = Rgb::new((sr / count) as u8, (sg / count) as u8, (sb / count) as u8);
        if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
            best = Some((candidate, score));
        }
    }
    match best {
        Some((c, _)) => c,
        None => sample.mean,
    }
}

/// Prefer colors away from pure black/white (they make dull themes).
fn mid_bonus(l: f64) -> f64 {
    1.0 - (2.0 * (l - 0.5)).abs().min(1.0) * 0.7
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::mean_luminance;

    fn solid_sample(rgb: Rgb, n: usize) -> Sample {
        Sample {
            pixels: vec![rgb; n],
            mean: rgb,
        }
    }

    #[test]
    fn vivid_beats_gray() {
        let mut pixels = vec![Rgb::new(120, 120, 120); 900];
        pixels.extend(vec![Rgb::new(200, 40, 60); 100]);
        let s = Sample {
            pixels,
            mean: Rgb::new(128, 112, 112),
        };
        let picked = pick_source(&s);
        let (_, sat, _) = picked.to_hsl();
        assert!(sat > 0.3, "picked {picked:?}");
    }

    #[test]
    fn solid_image_picks_itself() {
        let s = solid_sample(Rgb::new(10, 120, 200), 50);
        assert_eq!(pick_source(&s), Rgb::new(10, 120, 200));
    }

    #[test]
    fn translucent_pixels_are_ignored() {
        // A fully transparent image has nothing to sample.
        let mut img = image::RgbaImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgba([10, 20, 30, 0]);
        }
        let path = std::env::temp_dir().join(format!("wf-trans-{}.png", std::process::id()));
        img.save(&path).unwrap();
        let err = sample_path(&path).unwrap_err();
        assert!(err.to_string().contains("no opaque pixels"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// An animated GIF is sampled from its first frame.
    #[test]
    fn gif_is_sampled_from_the_first_frame() {
        let mut img = image::RgbaImage::new(16, 16);
        for px in img.pixels_mut() {
            *px = image::Rgba([10, 120, 200, 255]);
        }
        let path = std::env::temp_dir().join(format!("wf-gif-{}.gif", std::process::id()));
        img.save_with_format(&path, image::ImageFormat::Gif)
            .unwrap();
        let sample = sample_path(&path).unwrap();
        // The GIF encoder quantizes the palette, so allow a byte of drift.
        for (got, want) in [
            (sample.mean.r, 10),
            (sample.mean.g, 120),
            (sample.mean.b, 200),
        ] {
            assert!(
                got.abs_diff(want) <= 2,
                "sampled {:?}, expected ~#0a78c8",
                sample.mean
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn luminance_orders() {
        assert!(mean_luminance(&[Rgb::new(255, 255, 255)]) > mean_luminance(&[Rgb::new(0, 0, 0)]));
    }
}
