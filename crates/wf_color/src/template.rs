//! Template rendering for generated palettes (MiniJinja-based).
//!
//! Original design. Templates receive a JSON context:
//!
//! ```json
//! {
//!   "mode": "dark",
//!   "scheme": "default",
//!   "image": "/path/to/wallpaper.jpg",
//!   "colors": { "<role>": { "hex": "#…", "rgb": "r,g,b", "rgba": "r,g,b,1",
//!                            "hsl": "h,s%,l%", "red": 1, "green": 2, "blue": 3,
//!                            "light": { … }, "dark": { … }, "default": { … } } },
//!   "base16": { "base00": { …same shape… } }
//! }
//! ```
//!
//! Each color also exposes `default` (the active mode) next to `dark`/`light`,
//! so both `{{ colors.primary.hex }}` and mode-explicit
//! `{{ colors.primary.default.hex }}` work.
//!
//! Plus Wallflux color filters: `lighten(color, amount?)`,
//! `darken(color, amount?)`, `mix(a, b, t?)`, `text_on(bg)`.

use minijinja::Environment;
use serde_json::{Map, Value};

use crate::scheme::{Base16, ColorError, Mode, Rgb, Scheme};

/// A generated palette ready for rendering.
#[derive(Debug, Clone)]
pub struct GeneratedPalette {
    pub source: Rgb,
    pub active_mode: Mode,
    pub dark: Scheme,
    pub light: Scheme,
    pub base16: Base16,
    pub from_cache: bool,
    pub image_label: String,
    pub variant: String,
}

fn color_value(c: &Rgb) -> Value {
    let (h, s, l) = c.to_hsl();
    let hex = c.hex();
    let stripped = hex[1..].to_string();
    serde_json::json!({
        "hex": hex,
        "hex_stripped": stripped,
        "rgb": format!("{},{},{}", c.r, c.g, c.b),
        "rgba": format!("{},{},{},1", c.r, c.g, c.b),
        "hsl": format!("{:.0},{:.0}%,{:.0}%", h, s * 100.0, l * 100.0),
        "red": c.r,
        "green": c.g,
        "blue": c.b,
    })
}

fn role_value(dark: &Rgb, light: &Rgb, active: Mode) -> Value {
    let mut m = Map::new();
    m.insert("light".into(), color_value(light));
    m.insert("dark".into(), color_value(dark));
    let def = match active {
        Mode::Dark => dark,
        Mode::Light => light,
    };
    let flat = color_value(def);
    if let Value::Object(flat) = &flat {
        m.extend(flat.clone());
    }
    // Mode-explicit templates address the active mode through `default`.
    m.insert("default".into(), flat);
    Value::Object(m)
}

/// Build the template context for `palette`.
pub fn context_json(palette: &GeneratedPalette) -> Value {
    let mut colors = Map::new();
    let mut roles: Vec<String> = palette.dark.roles.keys().cloned().collect();
    roles.sort();
    for role in roles {
        let d = palette
            .dark
            .roles
            .get(&role)
            .copied()
            .unwrap_or(Rgb::new(0, 0, 0));
        let l = palette
            .light
            .roles
            .get(&role)
            .copied()
            .unwrap_or(Rgb::new(255, 255, 255));
        colors.insert(role, role_value(&d, &l, palette.active_mode));
    }
    let mut base16 = Map::new();
    let mut slots: Vec<String> = palette.base16.dark.keys().cloned().collect();
    slots.sort();
    for slot in slots {
        let d = palette
            .base16
            .dark
            .get(&slot)
            .copied()
            .unwrap_or(Rgb::new(0, 0, 0));
        let l = palette
            .base16
            .light
            .get(&slot)
            .copied()
            .unwrap_or(Rgb::new(255, 255, 255));
        base16.insert(slot, role_value(&d, &l, palette.active_mode));
    }
    // Templates interpolate this into comments and JSON: a newline inside a
    // file name would break every line-oriented output, and braces would look
    // like an unsubstituted placeholder afterwards.
    let image = palette.image_label.replace(['\n', '\r'], " ");
    serde_json::json!({
        "mode": palette.active_mode.as_str(),
        "is_dark_mode": matches!(palette.active_mode, Mode::Dark),
        "scheme": palette.variant,
        "variant": palette.variant,
        "image": image,
        "wallpaper": image,
        "colors": colors,
        "base16": base16,
        "source": color_value(&palette.source),
    })
}

fn parse_filter_color(arg: &str) -> Result<Rgb, minijinja::Error> {
    Rgb::parse(arg).map_err(|_| {
        minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!("bad color '{arg}'"),
        )
    })
}

fn lighten(color: String, amount: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&color)?
        .shift_lightness(amount.unwrap_or(0.1))
        .hex())
}

fn darken(color: String, amount: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&color)?
        .shift_lightness(-amount.unwrap_or(0.1))
        .hex())
}

fn mix(a: String, b: String, t: Option<f64>) -> Result<String, minijinja::Error> {
    Ok(parse_filter_color(&a)?
        .mix(&parse_filter_color(&b)?, t.unwrap_or(0.5))
        .hex())
}

fn text_on(bg: String) -> Result<String, minijinja::Error> {
    Ok(crate::scheme::best_text_on(&parse_filter_color(&bg)?).hex())
}

/// The filter set never changes; building it per render allocated an
/// `Environment` for every `palette.render` call.
static ENVIRONMENT: std::sync::OnceLock<Environment<'static>> = std::sync::OnceLock::new();

/// Register the Wallflux color filters on `env`.
///
/// The theme renderer uses the same set, so a user template behaves the same
/// whether it is rendered by `palette.render` or by a theme apply.
pub fn install_filters(env: &mut Environment<'_>) {
    env.add_filter("lighten", lighten);
    env.add_filter("darken", darken);
    env.add_filter("mix", mix);
    env.add_filter("text_on", text_on);
}

fn environment() -> &'static Environment<'static> {
    ENVIRONMENT.get_or_init(|| {
        let mut env = Environment::new();
        install_filters(&mut env);
        env
    })
}

/// Render one template string against the palette context.
pub fn render_string(palette: &GeneratedPalette, body: &str) -> Result<String, ColorError> {
    environment()
        .render_str(body, context_json(palette))
        .map_err(|e| ColorError::Template(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::{build_base16, build_schemes, Variant};

    fn palette() -> GeneratedPalette {
        let src = Rgb::new(74, 126, 187);
        let (dark, light) = build_schemes(src, Variant::Default, 0.0);
        let base16 = build_base16(&dark, &light);
        GeneratedPalette {
            source: src,
            active_mode: Mode::Dark,
            dark,
            light,
            base16,
            from_cache: false,
            image_label: "/img/w.jpg".into(),
            variant: "default".into(),
        }
    }

    #[test]
    fn renders_roles_and_filters() {
        let p = palette();
        let out = render_string(
            &p,
            "bg={{ colors.background.hex }} fg={{ colors.on_background.hex }} \
             light={{ colors.primary.hex | lighten(0.2) }}",
        )
        .unwrap();
        assert!(out.contains("bg=#"), "{out}");
        assert!(out.contains("fg=#"), "{out}");
        assert!(out.contains("light=#"), "{out}");
    }

    #[test]
    fn active_mode_aliases_match_and_expose_both_modes() {
        let p = palette();
        let out = render_string(
            &p,
            "{{ colors.primary.hex }} {{ colors.primary.default.hex }} \
             {{ colors.primary.dark.hex }} {{ colors.primary.light.hex }} \
             {{ is_dark_mode }} {{ image }} {{ scheme }}",
        )
        .unwrap();
        let fields: Vec<&str> = out.split(' ').collect();
        assert_eq!(fields[0], fields[1], "default alias: {out}");
        assert_eq!(fields[0], fields[2], "dark mode = active: {out}");
        assert_ne!(fields[2], fields[3], "light must differ: {out}");
        assert_eq!(fields[4], "True", "minijinja renders booleans capitalised");
        assert_eq!(fields[5], "/img/w.jpg");
        assert_eq!(fields[6], "default");
    }

    #[test]
    fn base16_slots_visible() {
        let p = palette();
        let out = render_string(
            &p,
            "{% for s in ['base00','base08'] %}{{ base16[s].hex }};{% endfor %}",
        )
        .unwrap();
        assert_eq!(out.matches('#').count(), 2, "{out}");
    }

    #[test]
    fn bad_template_errors() {
        let p = palette();
        assert!(render_string(&p, "{{ colors.background.hex }").is_err());
    }
}
