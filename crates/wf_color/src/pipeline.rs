//! Source-color extraction from wallpaper images.
//!
//! Original algorithm, documented here: downscale to a working size, bucket
//! opaque pixels by 5-bit RGB, then score each bucket by population ×
//! saturation × mid-lightness preference. The winner is the most vivid
//! representative color; ties and flat images fall back to the mean.

use std::collections::HashMap;

use crate::cache::{CacheKey, Cached, PaletteCache};
use crate::scheme::{build_base16, build_schemes, mean_luminance, ColorError, Mode, Rgb, Variant};
use crate::template::GeneratedPalette;

/// Working thumbnail width; height follows aspect ratio.
const THUMB_W: u32 = 160;

/// Downscaled opaque pixels plus the image mean.
pub struct Sample {
    pub pixels: Vec<Rgb>,
    pub mean: Rgb,
}

/// Sample already-read image bytes. [`crate::generate`] uses this so the file is
/// read once for both the cache key and the colour extraction.
pub fn sample_bytes(bytes: &[u8], path: &str) -> Result<Sample, ColorError> {
    let img = image::load_from_memory(bytes).map_err(|e| ColorError::ImageDecode {
        path: path.to_string(),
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
            path: path.to_string(),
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
        // The vivid minority should still win over flat gray.
        let (_, sat, _) = picked.to_hsl();
        assert!(sat > 0.3, "picked {picked:?}");
    }

    #[test]
    fn auto_mode_matches_on_hit_and_miss_for_a_bright_patch() {
        let dir = std::env::temp_dir().join(format!("wf-auto-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Mostly dark, with a saturated bright patch: mean is dark, the picked
        // source is bright. Version 1 of the cache flipped these two.
        let mut img = image::RgbImage::new(64, 64);
        for px in img.pixels_mut() {
            *px = image::Rgb([18, 18, 22]);
        }
        for x in 8..24 {
            for y in 8..24 {
                img.put_pixel(x, y, image::Rgb([250, 244, 120]));
            }
        }
        let path = dir.join("patch.png");
        img.save(&path).unwrap();
        let req = PaletteRequest {
            image_path: Some(path.to_string_lossy().into_owned()),
            mode: RequestedMode::Auto,
            cache_dir: Some(dir.join("cache")),
            ..Default::default()
        };
        let miss = generate(&req).unwrap();
        let hit = generate(&req).unwrap();
        assert!(!miss.from_cache && hit.from_cache);
        assert_eq!(miss.active_mode, hit.active_mode);
        assert_eq!(miss.active_mode, Mode::Dark, "mean is dark: {hit:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn solid_image_picks_itself() {
        let s = solid_sample(Rgb::new(10, 120, 200), 50);
        assert_eq!(pick_source(&s), Rgb::new(10, 120, 200));
    }

    #[test]
    fn generate_from_real_image_uses_cache() {
        let dir = std::env::temp_dir().join(format!("wf-gen-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Teal landscape-ish gradient with a vivid patch.
        let mut img = image::RgbImage::new(64, 64);
        for (x, y, px) in img.enumerate_pixels_mut() {
            let t = (x + y) as f32 / 128.0;
            *px = image::Rgb([
                (30.0 + 40.0 * t) as u8,
                (120.0 + 60.0 * t) as u8,
                (150.0 + 30.0 * t) as u8,
            ]);
        }
        for x in 20..44 {
            for y in 20..44 {
                img.put_pixel(x, y, image::Rgb([210, 60, 80]));
            }
        }
        let path = dir.join("wall.jpg");
        img.save(&path).unwrap();
        let req = PaletteRequest {
            image_path: Some(path.to_string_lossy().into_owned()),
            mode: RequestedMode::Auto,
            cache_dir: Some(dir.join("cache")),
            ..Default::default()
        };
        let first = generate(&req).unwrap();
        assert!(!first.from_cache);
        assert_eq!(first.dark.roles.len(), crate::scheme::ROLES.len());
        let second = generate(&req).unwrap();
        assert!(second.from_cache);
        assert_eq!(first.dark.roles, second.dark.roles);
        // `auto` must resolve the same way on a hit as on a miss: the hit used
        // to substitute the vivid source colour for the image mean and could
        // flip the whole desktop from dark to light once the cache warmed.
        assert_eq!(first.active_mode, second.active_mode);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn luminance_orders() {
        assert!(mean_luminance(&[Rgb::new(255, 255, 255)]) > mean_luminance(&[Rgb::new(0, 0, 0)]));
    }
}

// ---------------------------------------------------------------------------
// Generation orchestration
// ---------------------------------------------------------------------------

/// Which assignment the caller wants applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestedMode {
    #[default]
    Auto,
    Dark,
    Light,
}

/// Everything `generate` needs.
#[derive(Debug, Clone)]
pub struct PaletteRequest {
    /// Wallpaper image path (takes part in the cache key).
    pub image_path: Option<String>,
    /// Explicit source color (CSS hex or name). Beats image sampling.
    pub color: Option<String>,
    pub mode: RequestedMode,
    /// Variant name (see [`Variant::from_name`]); empty = default.
    pub variant: String,
    /// -1.0..1.0 tonal spread adjustment.
    pub contrast: f64,
    pub use_cache: bool,
    pub cache_dir: Option<std::path::PathBuf>,
}

impl Default for PaletteRequest {
    fn default() -> Self {
        Self {
            image_path: None,
            color: None,
            mode: RequestedMode::Auto,
            variant: String::new(),
            contrast: 0.0,
            use_cache: true,
            cache_dir: None,
        }
    }
}

/// Read the image bytes only (cheap; needed for the cache key).
fn acquire_bytes(req: &PaletteRequest) -> Result<(Vec<u8>, String), ColorError> {
    if let Some(color) = &req.color {
        return Ok((format!("color:{color}").into_bytes(), color.clone()));
    }
    let path = req
        .image_path
        .as_deref()
        .ok_or_else(|| ColorError::ImageRead {
            path: "(none)".into(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "no image or color"),
        })?;
    let bytes = std::fs::read(path).map_err(|source| ColorError::ImageRead {
        path: path.to_string(),
        source,
    })?;
    Ok((bytes, path.to_string()))
}

/// Decode + score the image (the expensive part; skipped on a cache hit).
fn sample_for(req: &PaletteRequest, bytes: &[u8], label: &str) -> Result<(Rgb, Rgb), ColorError> {
    match &req.color {
        Some(color) => {
            let rgb = Rgb::parse(color)?;
            Ok((rgb, rgb))
        }
        None => {
            let sample = sample_bytes(bytes, label)?;
            Ok((pick_source(&sample), sample.mean))
        }
    }
}

/// Run the full pipeline: acquire → cache → schemes → custom colors.
pub fn generate(req: &PaletteRequest) -> Result<GeneratedPalette, ColorError> {
    let (image_bytes, label) = acquire_bytes(req)?;
    let variant = Variant::from_name(&req.variant);
    let contrast = req.contrast.clamp(-1.0, 1.0);

    let cache = PaletteCache::new(
        req.cache_dir
            .clone()
            .unwrap_or_else(PaletteCache::default_dir),
    );
    // The digest is computed here, so the bytes are needed once only.
    let key = CacheKey::new(&image_bytes, &req.variant, contrast);
    // Cache hit: no decoding, no sampling — this is the common path once a
    // wallpaper has been seen (desktop switches, theme re-applies).
    if req.use_cache {
        if let Some(hit) = cache
            .load(&key)
            .map_err(|e| ColorError::Cache(e.to_string()))?
        {
            let active_mode = resolve_mode(req.mode, &hit.mean);
            return Ok(GeneratedPalette {
                source: hit.source,
                active_mode,
                dark: hit.dark,
                light: hit.light,
                base16: hit.base16,
                from_cache: true,
                image_label: label,
                variant: req.variant.clone(),
            });
        }
    }

    let (source, mean) = sample_for(req, &image_bytes, &label)?;

    let (dark, light) = build_schemes(source, variant, contrast);
    let base16 = build_base16(&dark, &light);
    if req.use_cache {
        let _ = cache.store(
            &key,
            &Cached {
                source,
                mean,
                dark: dark.clone(),
                light: light.clone(),
                base16: base16.clone(),
            },
        );
    }
    let active_mode = resolve_mode(req.mode, &mean);
    Ok(GeneratedPalette {
        source,
        active_mode,
        dark,
        light,
        base16,
        from_cache: false,
        image_label: label,
        variant: req.variant.clone(),
    })
}

fn resolve_mode(requested: RequestedMode, mean: &Rgb) -> Mode {
    match requested {
        RequestedMode::Dark => Mode::Dark,
        RequestedMode::Light => Mode::Light,
        RequestedMode::Auto => {
            // Bright images read better on light assignments and vice versa.
            if mean_luminance(std::slice::from_ref(mean)) > 0.55 {
                Mode::Light
            } else {
                Mode::Dark
            }
        }
    }
}
