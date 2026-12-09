//! Color model: parsing, conversion, contrast, and scheme construction.
//!
//! Original implementation. All conversions are standard textbook formulas
//! (sRGB transfer function, RGB↔HSL, WCAG 2.x relative luminance/contrast),
//! re-derived here rather than taken from any reference project.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ColorError {
    #[error("cannot read image {path}: {source}")]
    ImageRead {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot decode image {path}: {detail}")]
    ImageDecode { path: String, detail: String },
    #[error("invalid color '{0}'")]
    InvalidColor(String),
    #[error("cache: {0}")]
    Cache(String),
    #[error("template: {0}")]
    Template(String),
}

/// 8-bit sRGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn hex(&self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Parse `#rgb`, `#rrggbb`, `#rrggbbaa` (alpha ignored), with or without
    /// `#`/`0x` prefix, plus a small set of CSS names.
    pub fn parse(s: &str) -> Result<Self, ColorError> {
        let t = s.trim().to_ascii_lowercase();
        if let Some(named) = named(&t) {
            return Ok(named);
        }
        let h = t
            .strip_prefix('#')
            .or_else(|| t.strip_prefix("0x"))
            .unwrap_or(&t);
        // `h.len()` is a byte count: slicing it would panic on a multibyte
        // character straddling a pair boundary, so non-ASCII input is rejected
        // before any slicing happens.
        if !h.is_ascii() {
            return Err(ColorError::InvalidColor(s.to_string()));
        }
        let expand = |ch: char| -> Result<u8, ColorError> {
            u8::from_str_radix(&format!("{ch}{ch}"), 16)
                .map_err(|_| ColorError::InvalidColor(s.to_string()))
        };
        let bytes: Vec<u8> = match h.len() {
            3 => {
                let c: Vec<char> = h.chars().collect();
                vec![expand(c[0])?, expand(c[1])?, expand(c[2])?]
            }
            6 | 8 => (0..6)
                .step_by(2)
                .map(|i| {
                    u8::from_str_radix(&h[i..i + 2], 16)
                        .map_err(|_| ColorError::InvalidColor(s.to_string()))
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(ColorError::InvalidColor(s.to_string())),
        };
        Ok(Self::new(bytes[0], bytes[1], bytes[2]))
    }

    /// Relative luminance per WCAG 2.x (linearized sRGB).
    pub fn luminance(&self) -> f64 {
        fn lin(c: u8) -> f64 {
            let v = c as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    /// WCAG contrast ratio between 1.0 and 21.0.
    pub fn contrast_against(&self, other: &Self) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// sRGB → HSL (h in degrees, s/l in 0..1).
    pub fn to_hsl(&self) -> (f64, f64, f64) {
        let (r, g, b) = (
            self.r as f64 / 255.0,
            self.g as f64 / 255.0,
            self.b as f64 / 255.0,
        );
        let (mx, mn) = (r.max(g).max(b), r.min(g).min(b));
        let l = (mx + mn) / 2.0;
        if (mx - mn).abs() < f64::EPSILON {
            return (0.0, 0.0, l);
        }
        let d = mx - mn;
        let s = if l > 0.5 {
            d / (2.0 - mx - mn)
        } else {
            d / (mx + mn)
        };
        let h = if mx == r {
            ((g - b) / d + if g < b { 6.0 } else { 0.0 }) * 60.0
        } else if mx == g {
            ((b - r) / d + 2.0) * 60.0
        } else {
            ((r - g) / d + 4.0) * 60.0
        };
        (h, s, l)
    }

    /// HSL → sRGB (h degrees, s/l clamped to 0..1).
    pub fn from_hsl(h: f64, s: f64, l: f64) -> Self {
        let h = ((h % 360.0) + 360.0) % 360.0 / 360.0;
        let (s, l) = (s.clamp(0.0, 1.0), l.clamp(0.0, 1.0));
        if s == 0.0 {
            let v = (l * 255.0).round() as u8;
            return Self::new(v, v, v);
        }
        let q = if l < 0.5 {
            l * (1.0 + s)
        } else {
            l + s - l * s
        };
        let p = 2.0 * l - q;
        let conv = |t: f64| {
            let mut t = t;
            if t < 0.0 {
                t += 1.0;
            }
            if t > 1.0 {
                t -= 1.0;
            }
            if t < 1.0 / 6.0 {
                p + (q - p) * 6.0 * t
            } else if t < 0.5 {
                q
            } else if t < 2.0 / 3.0 {
                p + (q - p) * (2.0 / 3.0 - t) * 6.0
            } else {
                p
            }
        };
        Self::new(
            (conv(h + 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8,
            (conv(h) * 255.0).round().clamp(0.0, 255.0) as u8,
            (conv(h - 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8,
        )
    }

    /// Linear mix of two colors, `t` = weight of `other`.
    pub fn mix(&self, other: &Self, t: f64) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self::new(
            (self.r as f64 + (other.r as f64 - self.r as f64) * t).round() as u8,
            (self.g as f64 + (other.g as f64 - self.g as f64) * t).round() as u8,
            (self.b as f64 + (other.b as f64 - self.b as f64) * t).round() as u8,
        )
    }

    /// Shift HSL lightness by `delta` (-1..1).
    pub fn shift_lightness(&self, delta: f64) -> Self {
        let (h, s, l) = self.to_hsl();
        Self::from_hsl(h, s, l + delta)
    }
}

fn named(name: &str) -> Option<Rgb> {
    Some(match name {
        "black" => Rgb::new(0, 0, 0),
        "white" => Rgb::new(255, 255, 255),
        "red" => Rgb::new(255, 0, 0),
        "green" => Rgb::new(0, 128, 0),
        "lime" => Rgb::new(0, 255, 0),
        "blue" => Rgb::new(0, 0, 255),
        "yellow" => Rgb::new(255, 255, 0),
        "cyan" => Rgb::new(0, 255, 255),
        "magenta" => Rgb::new(255, 0, 255),
        "orange" => Rgb::new(255, 165, 0),
        "purple" => Rgb::new(128, 0, 128),
        "gray" | "grey" => Rgb::new(128, 128, 128),
        _ => return None,
    })
}

/// Light or dark assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Dark,
    Light,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// A full generated assignment: every role in `ROLES`, for one mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scheme {
    pub mode: Mode,
    pub roles: BTreeMap<String, Rgb>,
}

/// Canonical role order (stable for tests and template output).
pub const ROLES: &[&str] = &[
    "primary",
    "on_primary",
    "primary_container",
    "on_primary_container",
    "secondary",
    "on_secondary",
    "secondary_container",
    "on_secondary_container",
    "tertiary",
    "on_tertiary",
    "tertiary_container",
    "on_tertiary_container",
    "error",
    "on_error",
    "error_container",
    "on_error_container",
    "surface_dim",
    "surface",
    "surface_bright",
    "surface_container_lowest",
    "surface_container_low",
    "surface_container",
    "surface_container_high",
    "surface_container_highest",
    "on_surface",
    "surface_variant",
    "on_surface_variant",
    "background",
    "on_background",
    "outline",
    "outline_variant",
    "inverse_surface",
    "inverse_on_surface",
    "inverse_primary",
    "shadow",
    "scrim",
];

/// 16-slot companion palette (dark and light), derived from the schemes.
/// Documented mapping (see `docs/palette-mapping.md`): background ramp from the
/// surface roles, foreground ramp from on-surface, accents from error (red),
/// primary (blue), tertiary (green) and hue rotations for the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Base16 {
    pub dark: BTreeMap<String, Rgb>,
    pub light: BTreeMap<String, Rgb>,
}

pub const BASE16_SLOTS: &[&str] = &[
    "base00", "base01", "base02", "base03", "base04", "base05", "base06", "base07", "base08",
    "base09", "base0A", "base0B", "base0C", "base0D", "base0E", "base0F",
];

/// Readable text (`#ffffff` or near-black) over `bg`, preferring the candidate
/// with the better WCAG contrast.
pub fn best_text_on(bg: &Rgb) -> Rgb {
    const WHITE: Rgb = Rgb::new(255, 255, 255);
    const INK: Rgb = Rgb::new(26, 28, 30);
    if WHITE.contrast_against(bg) >= INK.contrast_against(bg) {
        WHITE
    } else {
        INK
    }
}

/// Scheme variant knobs. Wallflux-original set, documented in `docs/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Default,
    Vibrant,
    Expressive,
    Neutral,
    Monochrome,
}

impl Variant {
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "tonal-spot" | "tonalspot" | "content" | "fidelity" | "smart" => {
                Self::Default
            }
            "vibrant" => Self::Vibrant,
            "expressive" | "rainbow" | "fruitsalad" | "fruit-salad" => Self::Expressive,
            "neutral" => Self::Neutral,
            "monochrome" | "mono" => Self::Monochrome,
            _ => Self::Default,
        }
    }

    /// Canonical name of this variant (what `variant` in the shell palette
    /// reports, and what `[palette] scheme` accepts).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Vibrant => "vibrant",
            Self::Expressive => "expressive",
            Self::Neutral => "neutral",
            Self::Monochrome => "monochrome",
        }
    }

    /// (chroma scale for accents, hue offset for secondary, hue offset for tertiary)
    fn knobs(&self) -> (f64, f64, f64) {
        match self {
            Self::Default => (1.0, 30.0, 60.0),
            Self::Vibrant => (1.35, 40.0, 80.0),
            Self::Expressive => (1.2, 60.0, 120.0),
            Self::Neutral => (0.35, 20.0, 40.0),
            Self::Monochrome => (0.05, 0.0, 0.0),
        }
    }
}

/// Build the dark and light assignments from `source`.
/// `contrast` (-1..1) widens (positive) or narrows (negative) the tonal spread.
pub fn build_schemes(source: Rgb, variant: Variant, contrast: f64) -> (Scheme, Scheme) {
    let (chroma, sec_off, ter_off) = variant.knobs();
    let (h, s, l) = source.to_hsl();
    let sat = (s * chroma).clamp(0.0, 1.0);

    // Readability floors are scaled by the variant's chroma. Applying a fixed
    // floor *after* the variant scaling made `neutral` (0.35) and `monochrome`
    // (0.05) collapse onto the same colour for every source: both clamped to
    // exactly 0.45 (and then 0.55) instead of being less saturated than the
    // default. Scaling the floor too keeps the documented order
    // `vibrant > expressive > default > neutral > monochrome` even when the
    // source is less saturated than the floor itself.
    let floor = chroma.max(0.05);
    let accent = Rgb::from_hsl(h, sat.max(0.45 * floor), l.clamp(0.35, 0.75));
    let secondary = Rgb::from_hsl(
        h + sec_off,
        (sat * 0.8).max(0.2 * floor),
        l.clamp(0.35, 0.7),
    );
    let tertiary = Rgb::from_hsl(
        h + ter_off,
        (sat * 0.9).max(0.25 * floor),
        l.clamp(0.35, 0.7),
    );
    let error = Rgb::from_hsl(4.0, 0.72, 0.55);

    let primary_floor = 0.55 * floor;
    let dark = build_one(
        Mode::Dark,
        accent.with_dark_primary(primary_floor),
        secondary,
        tertiary,
        error,
        contrast,
    );
    let light = build_one(
        Mode::Light,
        accent.with_light_primary(primary_floor),
        secondary,
        tertiary,
        error,
        contrast,
    );
    (dark, light)
}

trait PrimaryTone {
    /// `floor` is the minimum saturation the caller's variant allows (0.55 for
    /// the default and more vivid variants, less for neutral/monochrome).
    fn with_dark_primary(&self, floor: f64) -> Rgb;
    fn with_light_primary(&self, floor: f64) -> Rgb;
}

impl PrimaryTone for Rgb {
    /// Dark-mode primary: luminous enough to read on near-black.
    fn with_dark_primary(&self, floor: f64) -> Self {
        let (h, s, l) = self.to_hsl();
        Self::from_hsl(h, s.max(floor), l.clamp(0.62, 0.85))
    }
    /// Light-mode primary: deep enough to read on near-white.
    fn with_light_primary(&self, floor: f64) -> Self {
        let (h, s, l) = self.to_hsl();
        Self::from_hsl(h, s.max(floor), l.clamp(0.2, 0.42))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_one(
    mode: Mode,
    primary: Rgb,
    secondary: Rgb,
    tertiary: Rgb,
    error: Rgb,
    contrast: f64,
) -> Scheme {
    let dark = mode == Mode::Dark;
    // Background / surface ramp.
    let spread = 1.0 + contrast.clamp(-1.0, 1.0) * 0.4;
    let bg_l = if dark {
        0.055 * spread
    } else {
        0.965 / spread.max(0.4)
    };
    let bg = Rgb::from_hsl(primary_hue(&primary), 0.10, bg_l.clamp(0.02, 0.985));
    let on_bg = best_text_on(&bg);
    let surface = bg;
    let on_surface = on_bg;
    let lift = |amt: f64| {
        if dark {
            bg.shift_lightness(amt * spread)
        } else {
            bg.shift_lightness(-amt * spread)
        }
    };
    let dim = lift(0.015);
    let bright = if dark { lift(0.06) } else { lift(0.005) };
    let lowest = lift(0.0);
    let low = lift(0.03);
    let container = lift(0.055);
    let high = lift(0.085);
    let highest = lift(0.12);
    let surface_variant = lift(0.09);
    let on_surface_variant = best_text_on(&surface_variant);

    let error_toned = if dark {
        error.with_dark_primary(0.55)
    } else {
        error.with_light_primary(0.55)
    };

    let mut roles = BTreeMap::new();
    let mut put = |k: &str, v: Rgb| {
        roles.insert(k.to_string(), v);
    };

    put("primary", primary);
    put("on_primary", best_text_on(&primary));
    let pc = primary.mix(&bg, if dark { 0.72 } else { 0.82 });
    put("primary_container", pc);
    put("on_primary_container", best_text_on(&pc));

    let sec = secondary;
    put("secondary", sec);
    put("on_secondary", best_text_on(&sec));
    let sc = sec.mix(&bg, if dark { 0.72 } else { 0.82 });
    put("secondary_container", sc);
    put("on_secondary_container", best_text_on(&sc));

    let ter = tertiary;
    put("tertiary", ter);
    put("on_tertiary", best_text_on(&ter));
    let tc = ter.mix(&bg, if dark { 0.72 } else { 0.82 });
    put("tertiary_container", tc);
    put("on_tertiary_container", best_text_on(&tc));

    put("error", error_toned);
    put("on_error", best_text_on(&error_toned));
    let ec = error_toned.mix(&bg, if dark { 0.72 } else { 0.85 });
    put("error_container", ec);
    put("on_error_container", best_text_on(&ec));

    put("surface_dim", dim);
    put("surface", surface);
    put("surface_bright", bright);
    put("surface_container_lowest", lowest);
    put("surface_container_low", low);
    put("surface_container", container);
    put("surface_container_high", high);
    put("surface_container_highest", highest);
    put("on_surface", on_surface);
    put("surface_variant", surface_variant);
    put("on_surface_variant", on_surface_variant);
    put("background", bg);
    put("on_background", on_bg);
    put(
        "outline",
        on_surface.mix(&bg, if dark { 0.55 } else { 0.45 }),
    );
    put(
        "outline_variant",
        on_surface.mix(&bg, if dark { 0.75 } else { 0.68 }),
    );
    let inv_surface = if dark {
        Rgb::from_hsl(primary_hue(&primary), 0.08, 0.9)
    } else {
        Rgb::from_hsl(primary_hue(&primary), 0.12, 0.12)
    };
    put("inverse_surface", inv_surface);
    put("inverse_on_surface", best_text_on(&inv_surface));
    put(
        "inverse_primary",
        if dark {
            primary.with_light_primary(0.55)
        } else {
            primary.with_dark_primary(0.55)
        },
    );
    put("shadow", Rgb::new(0, 0, 0));
    put("scrim", Rgb::new(0, 0, 0));

    Scheme { mode, roles }
}

fn primary_hue(c: &Rgb) -> f64 {
    c.to_hsl().0
}

/// Derive the 16-slot palettes from the two schemes.
pub fn build_base16(dark: &Scheme, light: &Scheme) -> Base16 {
    Base16 {
        dark: base16_for(dark),
        light: base16_for(light),
    }
}

fn role(s: &Scheme, name: &str) -> Rgb {
    s.roles
        .get(name)
        .copied()
        .unwrap_or(Rgb::new(128, 128, 128))
}

fn base16_for(s: &Scheme) -> BTreeMap<String, Rgb> {
    let bg = role(s, "background");
    let fg = role(s, "on_background");
    let err = role(s, "error");
    let primary = role(s, "primary");
    let tertiary = role(s, "tertiary");
    let secondary = role(s, "secondary");
    let dark_mode = s.mode == Mode::Dark;

    // Grayscale ramp between background and foreground.
    let ramp = |t: f64| bg.mix(&fg, t);
    // Accent slots: red/yellow/green/cyan/blue/magenta from engine roles.
    let orange = err.mix(&tertiary, 0.45);
    let yellow = tertiary.mix(&err, 0.35).shift_lightness(0.06);
    let green = tertiary;
    let cyan = tertiary.mix(&primary, 0.5);
    let blue = primary;
    let magenta = primary.mix(&err, 0.45);

    let (base00, base07) = (bg, fg);
    let mut m = BTreeMap::new();
    m.insert("base00".into(), base00);
    m.insert("base01".into(), ramp(if dark_mode { 0.10 } else { 0.06 }));
    m.insert("base02".into(), ramp(if dark_mode { 0.22 } else { 0.12 }));
    m.insert("base03".into(), role(s, "outline"));
    m.insert("base04".into(), ramp(0.55));
    // base04..base07 is documented as a background->foreground ramp; base05
    // used to be the foreground itself, which made it identical to base07 and
    // left the ramp non-monotonic (0.55, 1.0, 0.85, 1.0).
    m.insert("base05".into(), ramp(0.72));
    m.insert("base06".into(), ramp(0.85));
    m.insert("base07".into(), base07);
    m.insert("base08".into(), err);
    m.insert("base09".into(), orange);
    m.insert("base0A".into(), yellow);
    m.insert("base0B".into(), green);
    m.insert("base0C".into(), cyan);
    m.insert("base0D".into(), blue);
    m.insert("base0E".into(), magenta);
    m.insert(
        "base0F".into(),
        err.mix(&secondary, 0.5)
            .shift_lightness(if dark_mode { 0.03 } else { -0.03 }),
    );
    m
}

/// Mean relative luminance of the image (0..1), for smart mode selection.
pub fn mean_luminance(pixels: &[Rgb]) -> f64 {
    if pixels.is_empty() {
        return 0.5;
    }
    pixels.iter().map(Rgb::luminance).sum::<f64>() / pixels.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let c = Rgb::parse("#1a2b3c").unwrap();
        assert_eq!((c.r, c.g, c.b), (0x1a, 0x2b, 0x3c));
        assert_eq!(c.hex(), "#1a2b3c");
        assert_eq!(Rgb::parse("fff").unwrap(), Rgb::new(255, 255, 255));
        assert!(Rgb::parse("zzz").is_err());
    }

    #[test]
    fn multibyte_input_is_rejected_not_panicked() {
        // Six bytes, three chars: slicing this as hex pairs used to panic on a
        // char boundary (reachable from template filters and `--color`).
        assert!(Rgb::parse("aααa").is_err());
        assert!(Rgb::parse("ﬀﬀ").is_err());
        assert!(Rgb::parse("#αβγδεζ").is_err());
    }

    #[test]
    fn white_black_contrast_is_21() {
        let w = Rgb::new(255, 255, 255);
        let b = Rgb::new(0, 0, 0);
        assert!((w.contrast_against(&b) - 21.0).abs() < 0.01);
    }

    #[test]
    fn hsl_roundtrip() {
        for c in [
            Rgb::new(200, 30, 90),
            Rgb::new(10, 200, 150),
            Rgb::new(128, 128, 128),
        ] {
            let (h, s, l) = c.to_hsl();
            let back = Rgb::from_hsl(h, s, l);
            assert!(
                (back.r as i16 - c.r as i16).abs() <= 1
                    && (back.g as i16 - c.g as i16).abs() <= 1
                    && (back.b as i16 - c.b as i16).abs() <= 1,
                "{c:?} -> {back:?}"
            );
        }
    }

    #[test]
    fn schemes_have_all_roles_and_readable_text() {
        let src = Rgb::parse("#4a7ebb").unwrap();
        let (dark, light) = build_schemes(src, Variant::Default, 0.0);
        for name in ROLES {
            assert!(dark.roles.contains_key(*name), "dark missing {name}");
            assert!(light.roles.contains_key(*name), "light missing {name}");
        }
        let dbg = dark.roles["background"].contrast_against(&dark.roles["on_background"]);
        let lbg = light.roles["background"].contrast_against(&light.roles["on_background"]);
        assert!(dbg >= 7.0, "dark bg/fg {dbg}");
        assert!(lbg >= 7.0, "light bg/fg {lbg}");
        assert!(dark.roles["background"].contrast_against(&dark.roles["primary"]) >= 3.0);
        assert!(light.roles["background"].contrast_against(&light.roles["primary"]) >= 3.0);
    }

    #[test]
    fn base16_has_sixteen_distinct_slots() {
        let src = Rgb::parse("#7ebb4a").unwrap();
        let (dark, light) = build_schemes(src, Variant::Default, 0.0);
        let b16 = build_base16(&dark, &light);
        assert_eq!(b16.dark.len(), 16);
        assert_eq!(b16.light.len(), 16);
        for slot in BASE16_SLOTS {
            assert!(b16.dark.contains_key(*slot));
        }
        // base05 is the ramp's upper grey and base07 the foreground; they used
        // to be the same colour, leaving only 15 usable slots.
        assert_ne!(b16.dark["base05"], b16.dark["base07"]);
        assert_ne!(b16.light["base05"], b16.light["base07"]);
        let unique: std::collections::HashSet<_> = b16.dark.values().collect();
        assert!(unique.len() >= 15, "muddy base16 ramp: {unique:?}");
    }

    /// The documented variant order must hold for accent saturation:
    /// vibrant > expressive > default > neutral > monochrome.
    #[test]
    fn variants_scale_accent_saturation() {
        let src = Rgb::parse("#4a7ebb").unwrap();
        let saturation = |v| {
            let (d, _) = build_schemes(src, v, 0.0);
            d.roles["primary"].to_hsl().1
        };
        let (vib, exp, def, neu, mono) = (
            saturation(Variant::Vibrant),
            saturation(Variant::Expressive),
            saturation(Variant::Default),
            saturation(Variant::Neutral),
            saturation(Variant::Monochrome),
        );
        assert!(vib > exp, "vibrant {vib} !> expressive {exp}");
        assert!(exp > def, "expressive {exp} !> default {def}");
        assert!(def > neu, "default {def} !> neutral {neu}");
        assert!(neu > mono, "neutral {neu} !> monochrome {mono}");
        assert!(mono < 0.2, "monochrome is not grey enough: {mono}");

        // The bug this replaces: neutral and monochrome were bit-identical.
        let (neu_d, _) = build_schemes(src, Variant::Neutral, 0.0);
        let (mono_d, _) = build_schemes(src, Variant::Monochrome, 0.0);
        assert_ne!(neu_d.roles["primary"], mono_d.roles["primary"]);
    }
}
