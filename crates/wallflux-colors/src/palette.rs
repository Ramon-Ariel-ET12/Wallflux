//! The palette value and its generation.
//!
//! A [`Palette`] is the whole product of the color engine: the sampled source
//! color, both assignments (dark and light), the base16 companion, and the
//! active mode. It is a plain value: it can be cached, exported as JSON, read
//! back, and rendered into any number of templates without touching the image
//! again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::cache::{CacheKey, Cached, PaletteCache};
use crate::error::ColorError;
use crate::extract::{pick_source, sample_bytes, source_bytes};
use crate::rgb::Rgb;
use crate::scheme::{build_base16, build_schemes, mean_luminance, Base16, Mode, Scheme, Variant};

/// How the palette was obtained; kept so `theme set` can regenerate the same
/// image (or color) in another mode without repeating the caller's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Image(PathBuf),
    Color(String),
}

impl Origin {
    /// What templates render for `{{ image }}`.
    pub fn label(&self) -> String {
        match self {
            Self::Image(path) => path.display().to_string(),
            Self::Color(text) => text.clone(),
        }
    }

    /// The source this palette came from, for regenerating it in another mode.
    pub fn source(&self) -> Source {
        match self {
            Self::Image(path) => Source::Image(path.clone()),
            Self::Color(text) => Source::Color(text.clone()),
        }
    }
}

/// A generated palette: everything a template or a consumer needs.
#[derive(Debug, Clone)]
pub struct Palette {
    /// The color extraction selected (or the explicit color).
    pub source: Rgb,
    pub active_mode: Mode,
    pub dark: Scheme,
    pub light: Scheme,
    pub base16: Base16,
    /// Whether the schemes came from the content-addressed cache.
    pub from_cache: bool,
    pub origin: Origin,
    /// Canonical variant name (`default`, `vibrant`, …).
    pub variant: String,
}

impl Palette {
    pub fn scheme_for(&self, mode: Mode) -> &Scheme {
        match mode {
            Mode::Dark => &self.dark,
            Mode::Light => &self.light,
        }
    }

    pub fn base16_for(&self, mode: Mode) -> &BTreeMap<String, Rgb> {
        match mode {
            Mode::Dark => &self.base16.dark,
            Mode::Light => &self.base16.light,
        }
    }

    pub fn active_scheme(&self) -> &Scheme {
        self.scheme_for(self.active_mode)
    }

    pub fn active_base16(&self) -> &BTreeMap<String, Rgb> {
        self.base16_for(self.active_mode)
    }

    /// The template context (and the exported JSON document).
    pub fn to_json(&self) -> Value {
        crate::template::context_json(self)
    }

    /// Read a palette back from the exported JSON.
    pub fn from_json(value: &Value) -> Result<Self, ColorError> {
        let fail = |what: &str| Err(ColorError::PaletteJson(what.to_string()));
        let object = match value.as_object() {
            Some(o) => o,
            None => return fail("expected a JSON object"),
        };
        let mode = object
            .get("mode")
            .and_then(Value::as_str)
            .and_then(Mode::parse)
            .or_else(|| {
                object
                    .get("is_dark_mode")
                    .and_then(Value::as_bool)
                    .map(|d| if d { Mode::Dark } else { Mode::Light })
            });
        let Some(active_mode) = mode else {
            return fail("missing \"mode\" (dark|light) or \"is_dark_mode\"");
        };
        let variant = object
            .get("variant")
            .or_else(|| object.get("scheme"))
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        let image = object
            .get("image")
            .or_else(|| object.get("wallpaper"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let origin = match object.get("color").and_then(Value::as_str) {
            Some(color) => Origin::Color(color.to_string()),
            None => Origin::Image(PathBuf::from(image)),
        };
        let source = match object.get("source") {
            Some(value) => rgb_of(value)
                .ok_or_else(|| ColorError::PaletteJson("invalid \"source\" color".into()))?,
            None => return fail("missing \"source\""),
        };
        let colors = object
            .get("colors")
            .and_then(Value::as_object)
            .ok_or_else(|| ColorError::PaletteJson("missing \"colors\" object".into()))?;
        let base16 = match object.get("base16").and_then(Value::as_object) {
            Some(_) => Base16 {
                dark: side_map(object.get("base16").unwrap(), Mode::Dark, "base16")?,
                light: side_map(object.get("base16").unwrap(), Mode::Light, "base16")?,
            },
            None => return fail("missing \"base16\" object"),
        };
        Ok(Self {
            source,
            active_mode,
            dark: scheme_from(colors, Mode::Dark)?,
            light: scheme_from(colors, Mode::Light)?,
            base16,
            // A palette read back from disk was not generated by this call.
            from_cache: true,
            origin,
            variant,
        })
    }

    /// Write the palette JSON atomically. Returns whether the file changed.
    pub fn export(&self, path: &Path) -> std::io::Result<bool> {
        let text = serde_json::to_string_pretty(&self.to_json()).map_err(std::io::Error::other)?;
        let mut body = text;
        body.push('\n');
        crate::template::fs::write_if_changed(path, body.as_bytes(), false)
    }
}

fn rgb_of(value: &Value) -> Option<Rgb> {
    if let Some(text) = value.as_str() {
        return Rgb::parse(text).ok();
    }
    let object = value.as_object()?;
    if let Some(hex) = object.get("hex").and_then(Value::as_str) {
        return Rgb::parse(hex).ok();
    }
    Some(Rgb::new(
        u8::try_from(object.get("red")?.as_u64()?).ok()?,
        u8::try_from(object.get("green")?.as_u64()?).ok()?,
        u8::try_from(object.get("blue")?.as_u64()?).ok()?,
    ))
}

fn scheme_from(colors: &Map<String, Value>, mode: Mode) -> Result<Scheme, ColorError> {
    let mut roles = BTreeMap::new();
    for (role, entry) in colors {
        let side = entry.get(mode.as_str()).unwrap_or(entry);
        let rgb = rgb_of(side).ok_or_else(|| {
            ColorError::PaletteJson(format!("colors.{role}.{} is not a color", mode.as_str()))
        })?;
        roles.insert(role.clone(), rgb);
    }
    if roles.is_empty() {
        return Err(ColorError::PaletteJson("colors is empty".into()));
    }
    Ok(Scheme { mode, roles })
}

fn side_map(node: &Value, mode: Mode, key: &str) -> Result<BTreeMap<String, Rgb>, ColorError> {
    let object = node
        .as_object()
        .ok_or_else(|| ColorError::PaletteJson(format!("{key} is not an object")))?;
    let mut out = BTreeMap::new();
    for (slot, entry) in object {
        let side = entry.get(mode.as_str()).unwrap_or(entry);
        let rgb = rgb_of(side).ok_or_else(|| {
            ColorError::PaletteJson(format!("{key}.{slot}.{} is not a color", mode.as_str()))
        })?;
        out.insert(slot.clone(), rgb);
    }
    Ok(out)
}

/// Which assignment the caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestedMode {
    #[default]
    Auto,
    Dark,
    Light,
}

impl RequestedMode {
    /// `auto` follows the wallpaper's mean luminance: a bright image yields the
    /// light assignments and vice versa.
    pub fn resolve(self, mean: Rgb) -> Mode {
        match self {
            Self::Dark => Mode::Dark,
            Self::Light => Mode::Light,
            Self::Auto => {
                if mean_luminance(std::slice::from_ref(&mean)) > 0.55 {
                    Mode::Light
                } else {
                    Mode::Dark
                }
            }
        }
    }
}

/// What to turn into a palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Image(PathBuf),
    /// A CSS color (`#4a7ebb` or a name); no image is read.
    Color(String),
}

/// Everything `generate` needs.
#[derive(Debug, Clone)]
pub struct GenerateRequest {
    pub source: Source,
    pub mode: RequestedMode,
    /// Variant name (see [`Variant::from_name`]); empty = default.
    pub variant: String,
    /// -1.0..=1.0 tonal spread adjustment.
    pub contrast: f64,
    /// `Some(dir)` caches by content; `None` always regenerates.
    pub cache_dir: Option<PathBuf>,
}

impl GenerateRequest {
    pub fn image(path: impl Into<PathBuf>) -> Self {
        Self {
            source: Source::Image(path.into()),
            mode: RequestedMode::Auto,
            variant: String::new(),
            contrast: 0.0,
            cache_dir: None,
        }
    }

    pub fn color(text: impl Into<String>) -> Self {
        Self {
            source: Source::Color(text.into()),
            ..Self::image(PathBuf::new())
        }
    }
}

/// Run extraction → schemes → (cache). Rendering is a separate step.
pub fn generate(req: &GenerateRequest) -> Result<Palette, ColorError> {
    let variant = Variant::from_name(&req.variant);
    let contrast = req.contrast.clamp(-1.0, 1.0);
    let (bytes, origin) = match &req.source {
        Source::Color(text) => (text.as_bytes().to_vec(), Origin::Color(text.clone())),
        Source::Image(path) => (source_bytes(path)?, Origin::Image(path.clone())),
    };
    let cache = req.cache_dir.clone().map(PaletteCache::new);
    // The digest is computed here, so the bytes are needed once only.
    let key = cache
        .as_ref()
        .map(|_| CacheKey::new(&bytes, variant.name(), contrast));
    // Cache hit: no decoding, no sampling — the common path once a wallpaper
    // has been seen (desktop switches, theme re-applies).
    if let (Some(cache), Some(key)) = (&cache, &key) {
        if let Some(hit) = cache.load(key)? {
            return Ok(Palette {
                source: hit.source,
                active_mode: req.mode.resolve(hit.mean),
                dark: hit.dark,
                light: hit.light,
                base16: hit.base16,
                from_cache: true,
                origin,
                variant: variant.name().to_string(),
            });
        }
    }

    let (source, mean) = match &req.source {
        Source::Color(text) => {
            let rgb = Rgb::parse(text)?;
            (rgb, rgb)
        }
        Source::Image(path) => {
            let sample = sample_bytes(&bytes, &path.display().to_string())?;
            (pick_source(&sample), sample.mean)
        }
    };

    let (dark, light) = build_schemes(source, variant, contrast);
    let base16 = build_base16(&dark, &light);
    if let (Some(cache), Some(key)) = (&cache, &key) {
        let _ = cache.store(
            key,
            &Cached {
                source,
                mean,
                dark: dark.clone(),
                light: light.clone(),
                base16: base16.clone(),
            },
        );
    }
    Ok(Palette {
        source,
        active_mode: req.mode.resolve(mean),
        dark,
        light,
        base16,
        from_cache: false,
        origin,
        variant: variant.name().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::ROLES;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wf-pal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn patch_image(path: &Path) {
        let mut img = image::RgbImage::new(64, 64);
        for px in img.pixels_mut() {
            *px = image::Rgb([18, 18, 22]);
        }
        for x in 8..24 {
            for y in 8..24 {
                img.put_pixel(x, y, image::Rgb([250, 244, 120]));
            }
        }
        img.save(path).unwrap();
    }

    /// `auto` must resolve the same way on a hit as on a miss, and it follows
    /// the image mean (dark here), not the vivid patch.
    #[test]
    fn auto_mode_is_stable_across_the_cache() {
        let dir = temp_dir("auto");
        let image = dir.join("patch.png");
        patch_image(&image);
        let mut req = GenerateRequest::image(&image);
        req.cache_dir = Some(dir.join("cache"));
        let miss = generate(&req).unwrap();
        let hit = generate(&req).unwrap();
        assert!(!miss.from_cache && hit.from_cache);
        assert_eq!(miss.active_mode, Mode::Dark);
        assert_eq!(miss.active_mode, hit.active_mode);
        assert_eq!(miss.dark.roles, hit.dark.roles);
        assert_eq!(miss.variant, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Extraction and rendering are independent: the exported JSON round-trips
    /// into an identical palette.
    #[test]
    fn palette_json_roundtrip() {
        let dir = temp_dir("json");
        let image = dir.join("w.png");
        patch_image(&image);
        let palette = generate(&GenerateRequest::image(&image)).unwrap();
        let path = dir.join("palette.json");
        assert!(palette.export(&path).unwrap());
        assert!(!palette.export(&path).unwrap(), "unchanged export skipped");

        let text = std::fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let back = Palette::from_json(&value).unwrap();
        assert_eq!(back.source, palette.source);
        assert_eq!(back.active_mode, palette.active_mode);
        assert_eq!(back.variant, palette.variant);
        assert_eq!(back.dark.roles, palette.dark.roles);
        assert_eq!(back.light.roles, palette.light.roles);
        assert_eq!(back.base16.dark, palette.base16.dark);
        assert_eq!(back.origin, palette.origin);
        // Both modes survive the round-trip, so `palette get --mode light`
        // works from the exported file.
        assert_ne!(
            back.light.roles["background"],
            back.dark.roles["background"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_color_needs_no_image() {
        let palette = generate(&GenerateRequest::color("#4a7ebb")).unwrap();
        assert_eq!(palette.source, Rgb::new(74, 126, 187));
        assert_eq!(palette.origin, Origin::Color("#4a7ebb".into()));
        assert_eq!(palette.dark.roles.len(), ROLES.len());
        let json = palette.to_json();
        assert_eq!(json["mode"], "dark");
        assert_eq!(json["image"], "#4a7ebb");
        assert_eq!(json["color"], "#4a7ebb");
        assert_eq!(
            json["colors"]["primary"]["hex"],
            palette.dark.roles["primary"].hex()
        );
        assert_eq!(
            json["colors"]["primary"]["light"]["hex"],
            palette.light.roles["primary"].hex()
        );
    }

    #[test]
    fn invalid_color_is_reported() {
        let err = generate(&GenerateRequest::color("nope")).unwrap_err();
        assert_eq!(err.to_string(), "invalid color 'nope'");
    }

    #[test]
    fn requested_mode_overrides_the_image() {
        let dir = temp_dir("mode");
        let image = dir.join("dark.png");
        patch_image(&image);
        let mut req = GenerateRequest::image(&image);
        req.mode = RequestedMode::Light;
        assert_eq!(generate(&req).unwrap().active_mode, Mode::Light);
        req.mode = RequestedMode::Dark;
        assert_eq!(generate(&req).unwrap().active_mode, Mode::Dark);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_json_reports_missing_parts() {
        let empty = serde_json::json!({});
        assert!(Palette::from_json(&empty)
            .unwrap_err()
            .to_string()
            .contains("mode"));
        let no_colors = serde_json::json!({"mode": "dark", "source": "#000000"});
        assert!(Palette::from_json(&no_colors)
            .unwrap_err()
            .to_string()
            .contains("colors"));
    }
}
