//! The 8-bit sRGB color value every stage speaks.
//!
//! Conversions are standard textbook formulas (sRGB transfer function,
//! RGB↔HSL, WCAG 2.x relative luminance/contrast).

use serde::{Deserialize, Serialize};

use crate::error::ColorError;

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
    /// `#`/`0x` prefix, plus a small set of CSS color names.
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

    /// `r,g,b` — what a template asks for with `.rgb`.
    pub fn rgb_text(&self) -> String {
        format!("{},{},{}", self.r, self.g, self.b)
    }

    /// `r,g,b,1` — the opaque form of `.rgba`.
    pub fn rgba_text(&self) -> String {
        format!("{},{},{},1", self.r, self.g, self.b)
    }

    /// `h,s%,l%` — what a template asks for with `.hsl`.
    pub fn hsl_text(&self) -> String {
        let (h, s, l) = self.to_hsl();
        format!("{h:.0},{:.0}%,{:.0}%", s * 100.0, l * 100.0)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let c = Rgb::parse("#1a2b3c").unwrap();
        assert_eq!((c.r, c.g, c.b), (0x1a, 0x2b, 0x3c));
        assert_eq!(c.hex(), "#1a2b3c");
        assert_eq!(Rgb::parse("fff").unwrap(), Rgb::new(255, 255, 255));
        assert_eq!(Rgb::parse("0x00ff00").unwrap(), Rgb::new(0, 255, 0));
        assert_eq!(
            Rgb::parse("teal").unwrap_err().to_string(),
            "invalid color 'teal'"
        );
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
    fn text_representations() {
        let c = Rgb::new(74, 126, 187);
        assert_eq!(c.hex(), "#4a7ebb");
        assert_eq!(c.rgb_text(), "74,126,187");
        assert_eq!(c.rgba_text(), "74,126,187,1");
        assert_eq!(c.hsl_text(), "212,45%,51%");
    }
}
