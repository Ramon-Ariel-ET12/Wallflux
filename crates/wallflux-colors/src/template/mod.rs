//! Template rendering: the palette context, the color filters, and the
//! render-and-write pass over the configured entries.
//!
//! A template is a UTF-8 text file with `{{ colors.<role>.<format> }}`
//! keywords; where it lives and where the result goes is configuration. The
//! engine itself knows nothing about the technologies the rendered files belong
//! to.
//!
//! Context (and the exported palette JSON — they are the same document):
//!
//! ```json
//! {
//!   "mode": "dark",
//!   "is_dark_mode": true,
//!   "scheme": "default",
//!   "variant": "default",
//!   "image": "/path/to/wallpaper.jpg",
//!   "colors": { "<role>": { "hex": "#…", "hex_stripped": "…", "rgb": "r,g,b",
//!                            "rgba": "r,g,b,1", "hsl": "h,s%,l%", "red": 1,
//!                            "green": 2, "blue": 3,
//!                            "default": { … }, "light": { … }, "dark": { … } } },
//!   "base16": { "base00": { …same shape… }, … },
//!   "source": { …same shape, no modes… }
//! }
//! ```
//!
//! Each color also exposes `default` (the active mode) next to `dark`/`light`,
//! so both `{{ colors.primary.hex }}` and `{{ colors.primary.default.hex }}`
//! work, and a light/dark-agnostic template can read
//! `{{ colors.primary.light.hex }}`.
//!
//! Color filters: `lighten(color, amount?)`, `darken(color, amount?)`,
//! `mix(a, b, t?)`, `text_on(bg)`.

pub mod catalog;
pub mod fs;
pub mod hooks;
pub mod render;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use minijinja::Environment;
use serde_json::{Map, Value};

use crate::palette::Palette;
use crate::rgb::Rgb;
use crate::scheme::Mode;

pub use catalog::{Catalog, Origin, Resolved, Seeded, TemplateFile};
pub use render::{render_hook, TemplateError};

/// One `[templates.<name>]` entry, as the renderer needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateEntry {
    pub name: String,
    /// Explicit source file. `None` = look the name up in the catalog.
    pub input: Option<PathBuf>,
    /// `None` = include-only partial, never written.
    pub output: Option<PathBuf>,
    pub index: i32,
    pub in_place: bool,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
}

/// One stage result of a render pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// What a render pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub components: Vec<Component>,
    /// Every destination that was rendered (changed or already correct).
    pub outputs: Vec<PathBuf>,
    /// The destinations whose bytes were actually rewritten.
    pub written: Vec<PathBuf>,
    /// How many destination files were actually rewritten.
    pub changed: usize,
    /// How many templates rendered (written or include-only).
    pub rendered: usize,
}

impl Applied {
    pub fn all_ok(&self) -> bool {
        self.components.iter().all(|c| c.ok)
    }

    /// Every failure, for status/error reporting.
    pub fn failure_summary(&self) -> String {
        self.components
            .iter()
            .filter(|c| !c.ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// One entry as `wallflux template list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateInfo {
    pub name: String,
    pub input: Option<PathBuf>,
    pub origin: Option<Origin>,
    pub output: Option<PathBuf>,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
    pub error: Option<String>,
}

fn color_value(c: &Rgb) -> Value {
    let hex = c.hex();
    let stripped = hex[1..].to_string();
    serde_json::json!({
        "hex": hex,
        "hex_stripped": stripped,
        "rgb": c.rgb_text(),
        "rgba": c.rgba_text(),
        "hsl": c.hsl_text(),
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
pub fn context_json(palette: &Palette) -> Value {
    let mut colors = Map::new();
    let mut roles: Vec<&String> = palette.dark.roles.keys().collect();
    roles.sort();
    for role in roles {
        let dark = palette.dark.role(role).unwrap_or(Rgb::new(0, 0, 0));
        let light = palette.light.role(role).unwrap_or(Rgb::new(255, 255, 255));
        colors.insert(role.clone(), role_value(&dark, &light, palette.active_mode));
    }
    let mut base16 = Map::new();
    let mut slots: Vec<&String> = palette.base16.dark.keys().collect();
    slots.sort();
    for slot in slots {
        let dark = palette
            .base16
            .dark
            .get(slot)
            .copied()
            .unwrap_or(Rgb::new(0, 0, 0));
        let light = palette
            .base16
            .light
            .get(slot)
            .copied()
            .unwrap_or(Rgb::new(255, 255, 255));
        base16.insert(slot.clone(), role_value(&dark, &light, palette.active_mode));
    }
    // Templates interpolate this into comments and JSON: a newline inside a
    // file name would break every line-oriented output.
    let label = palette.origin.label().replace(['\n', '\r'], " ");
    let mut doc = serde_json::json!({
        "mode": palette.active_mode.as_str(),
        "is_dark_mode": matches!(palette.active_mode, Mode::Dark),
        "scheme": palette.variant,
        "variant": palette.variant,
        "image": label,
        "wallpaper": label,
        "colors": colors,
        "base16": base16,
        "source": color_value(&palette.source),
    });
    // How the palette was obtained, so a reader can regenerate it.
    if let crate::palette::Origin::Color(color) = &palette.origin {
        if let Some(object) = doc.as_object_mut() {
            object.insert("color".into(), Value::String(color.clone()));
        }
    }
    doc
}

/// The context as a MiniJinja value (converted once per render pass).
pub fn context_value(palette: &Palette) -> minijinja::Value {
    minijinja::Value::from_serialize(context_json(palette))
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

/// Register the Wallflux color filters on `env`.
pub fn install_filters(env: &mut Environment<'_>) {
    env.add_filter("lighten", lighten);
    env.add_filter("darken", darken);
    env.add_filter("mix", mix);
    env.add_filter("text_on", text_on);
}

/// Render one template string against the palette context.
///
/// Uses the same strict environment as a configured template, so a typo
/// (`{{ colors.primry.hex }}`) is an error here too instead of an empty string.
pub fn render_string(palette: &Palette, body: &str) -> Result<String, crate::error::ColorError> {
    render::environment()
        .render_str(body, context_value(palette))
        .map_err(|e| crate::error::ColorError::Template(e.to_string()))
}

/// Entries in render order: `index` first, ties by name.
fn ordered(entries: &[TemplateEntry]) -> Vec<&TemplateEntry> {
    let mut ordered: Vec<&TemplateEntry> = entries
        .iter()
        .filter(|e| !e.name.trim().is_empty())
        .collect();
    ordered.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.name.cmp(&b.name)));
    ordered
}

/// A template that could not be resolved or compiled.
struct Job<'a> {
    entry: &'a TemplateEntry,
    error: Option<String>,
}

fn run_hook(
    env: &Environment<'_>,
    ctx: &minijinja::Value,
    name: &str,
    when: &str,
    command: &str,
    cwd: Option<&Path>,
) -> Option<String> {
    let expanded = match render_hook(env, name, command, ctx) {
        Ok(expanded) => expanded,
        Err(e) => return Some(format!("{name} {when}_hook: {e}")),
    };
    match hooks::run(&expanded, cwd) {
        Ok(()) => None,
        Err(detail) => Some(format!("{name} {when}_hook: {detail}: {expanded}")),
    }
}

/// Render every entry against `palette`, write the destinations and run the
/// hooks.
///
/// `cwd` is the directory hooks run from (the one holding `config.toml`).
/// Failures are reported per entry and never abort the remaining templates.
pub fn apply(entries: &[TemplateEntry], catalog: &Catalog, palette: &Palette) -> Applied {
    apply_in(entries, catalog, palette, None)
}

/// [`apply`] with an explicit hook working directory (tests, and the daemon
/// passing the config directory).
pub fn apply_in(
    entries: &[TemplateEntry],
    catalog: &Catalog,
    palette: &Palette,
    cwd: Option<&Path>,
) -> Applied {
    let ctx = context_value(palette);
    let mut env = render::environment();
    let mut jobs: Vec<Job<'_>> = Vec::new();
    for entry in ordered(entries) {
        match catalog.resolve(entry) {
            Err(e) => jobs.push(Job {
                entry,
                error: Some(e.to_string()),
            }),
            Ok(resolved) => {
                let error = match std::fs::read_to_string(&resolved.path) {
                    Ok(body) => env
                        .add_template_owned(entry.name.clone(), body)
                        .err()
                        .map(|e| format!("{}: {e}", resolved.path.display())),
                    Err(e) => Some(format!("cannot read {}: {e}", resolved.path.display())),
                };
                jobs.push(Job { entry, error });
            }
        }
    }

    let mut failures: Vec<String> = Vec::new();
    let mut hook_failures: Vec<String> = Vec::new();
    let mut outputs: Vec<PathBuf> = Vec::new();
    let mut written: Vec<PathBuf> = Vec::new();
    let mut changed = 0usize;
    let mut rendered = 0usize;

    for job in &jobs {
        let name = &job.entry.name;
        if let Some(error) = &job.error {
            failures.push(format!("{name}: {error}"));
            continue;
        }
        let Some(path) = job.entry.output.clone() else {
            // Include-only template: available to `{% include %}`, never written.
            rendered += 1;
            continue;
        };
        let body = match render::render_named(&env, name, &ctx) {
            Ok(body) => body,
            Err(e) => {
                failures.push(e.to_string());
                continue;
            }
        };
        rendered += 1;
        outputs.push(path.clone());
        if !fs::differs(&path, body.as_bytes()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                failures.push(format!("{}: {e}", path.display()));
                continue;
            }
        }
        // `pre_hook` runs before the file is replaced; `post_hook` after.
        if let Some(command) = &job.entry.pre_hook {
            if let Some(failure) = run_hook(&env, &ctx, name, "pre", command, cwd) {
                hook_failures.push(failure);
            }
        }
        match fs::write_if_changed(&path, body.as_bytes(), job.entry.in_place) {
            Ok(_) => {
                changed += 1;
                written.push(path.clone());
            }
            Err(e) => {
                failures.push(format!("{}: {e}", path.display()));
                continue;
            }
        }
        if let Some(command) = &job.entry.post_hook {
            if let Some(failure) = run_hook(&env, &ctx, name, "post", command, cwd) {
                hook_failures.push(failure);
            }
        }
    }

    let mut components = Vec::new();
    components.push(Component {
        name: "render".into(),
        ok: failures.is_empty(),
        detail: if failures.is_empty() {
            if jobs.is_empty() {
                "no templates configured".into()
            } else {
                format!("{rendered} templates, {changed} written")
            }
        } else {
            failures.join("; ")
        },
    });
    if !hook_failures.is_empty() {
        // A hook is a user side effect, not part of producing the theme: a
        // failing one is reported but must not turn the render red.
        components.push(Component {
            name: "hooks".into(),
            ok: true,
            detail: hook_failures.join("; "),
        });
    }
    Applied {
        components,
        outputs,
        written,
        changed,
        rendered,
    }
}

/// Resolve every entry for `wallflux template list`.
pub fn list(entries: &[TemplateEntry], catalog: &Catalog) -> Vec<TemplateInfo> {
    ordered(entries)
        .into_iter()
        .map(|entry| match catalog.resolve(entry) {
            Ok(resolved) => {
                let error = std::fs::read_to_string(&resolved.path)
                    .err()
                    .map(|e| format!("cannot read {}: {e}", resolved.path.display()));
                TemplateInfo {
                    name: entry.name.clone(),
                    input: Some(resolved.path),
                    origin: Some(resolved.origin),
                    output: entry.output.clone(),
                    pre_hook: entry.pre_hook.clone(),
                    post_hook: entry.post_hook.clone(),
                    error,
                }
            }
            Err(e) => TemplateInfo {
                name: entry.name.clone(),
                input: None,
                origin: None,
                output: entry.output.clone(),
                pre_hook: entry.pre_hook.clone(),
                post_hook: entry.post_hook.clone(),
                error: Some(e.to_string()),
            },
        })
        .collect()
}

/// Convenience: build a map of role → hex for the active (or requested) mode.
pub fn flat_colors(palette: &Palette, mode: Option<Mode>) -> BTreeMap<String, String> {
    palette
        .scheme_for(mode.unwrap_or(palette.active_mode))
        .roles
        .iter()
        .map(|(k, v)| (k.clone(), v.hex()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::GenerateRequest;

    fn palette() -> Palette {
        crate::generate(&GenerateRequest::color("#4a7ebb")).unwrap()
    }
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wf-tpl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(name: &str, input: &Path, output: &Path) -> TemplateEntry {
        TemplateEntry {
            name: name.into(),
            input: Some(input.to_path_buf()),
            output: Some(output.to_path_buf()),
            ..Default::default()
        }
    }

    fn ctx() -> minijinja::Value {
        context_value(&palette())
    }

    #[test]
    fn renders_roles_and_filters() {
        let out = render_string(
            &palette(),
            "bg={{ colors.background.hex }} fg={{ colors.on_background.hex }} \
             light={{ colors.primary.hex | lighten(0.2) }} \
             rgb={{ colors.primary.rgb }} hsl={{ colors.primary.hsl }}",
        )
        .unwrap();
        assert!(out.contains("bg=#"), "{out}");
        assert!(out.contains("rgb=") && out.contains(","), "{out}");
        assert!(out.contains("hsl=") && out.contains("%"), "{out}");
        assert!(out.contains("light=#"), "{out}");
    }

    #[test]
    fn active_mode_aliases_match_and_expose_both_modes() {
        let out = render_string(
            &palette(),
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
        assert_eq!(fields[5], "#4a7ebb");
        assert_eq!(fields[6], "default");
    }

    #[test]
    fn base16_slots_visible() {
        let out = render_string(
            &palette(),
            "{% for s in ['base00','base08'] %}{{ base16[s].hex }};{% endfor %}",
        )
        .unwrap();
        assert_eq!(out.matches('#').count(), 2, "{out}");
    }

    #[test]
    fn bad_template_errors() {
        assert!(render_string(&palette(), "{{ colors.background.hex }").is_err());
        // A single-string render is strict too: a typo must not become "".
        let err = render_string(&palette(), "{{ colors.primry.hex }}")
            .unwrap_err()
            .to_string();
        assert!(err.contains("undefined"), "{err}");
    }

    /// Order is `index` then name, and only declared entries exist.
    #[test]
    fn entries_are_ordered() {
        let dir = temp_dir("order");
        let mut a = entry("zzz", &dir.join("a.css"), &dir.join("out"));
        a.index = -5;
        let mut b = entry("aaa", &dir.join("b.css"), &dir.join("out"));
        b.index = 3;
        let mid = entry("mid", &dir.join("c.css"), &dir.join("out"));
        let entries = [mid, a, b];
        let names: Vec<&str> = ordered(&entries)
            .into_iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["zzz", "mid", "aaa"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_only_entries_have_no_output() {
        let dir = temp_dir("include");
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/partial.css"), "{{ colors.primary.hex }}").unwrap();
        std::fs::write(dir.join("t/extra.css"), "{% include \"partial\" %}").unwrap();
        let catalog = Catalog::new(dir.join("t"), Vec::new());
        let entries = vec![
            TemplateEntry {
                name: "partial".into(),
                ..Default::default()
            },
            entry(
                "extra",
                &dir.join("t/extra.css"),
                &dir.join("out/extra.css"),
            ),
        ];
        let applied = apply(&entries, &catalog, &palette());
        assert!(applied.all_ok(), "{:?}", applied.components);
        assert_eq!(applied.rendered, 2);
        let body = std::fs::read_to_string(dir.join("out/extra.css")).unwrap();
        assert!(body.trim().starts_with('#'), "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_template_only_disables_itself() {
        let dir = temp_dir("missing");
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/real.css"), "ok {{ mode }}").unwrap();
        let catalog = Catalog::new(dir.join("t"), Vec::new());
        let entries = vec![
            entry("ghost", &dir.join("t/ghost.css"), &dir.join("out/ghost")),
            entry("real", &dir.join("t/real.css"), &dir.join("out/real")),
        ];
        let applied = apply(&entries, &catalog, &palette());
        assert!(!applied.all_ok());
        let render = &applied.components[0];
        assert!(render.detail.contains("ghost"), "{}", render.detail);
        assert!(dir.join("out/real").is_file(), "the other template ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hooks fire only when the rendered bytes change, and `pre_hook` runs
    /// before the write while `post_hook` runs after it.
    #[test]
    fn hooks_run_on_change_only_and_in_order() {
        let dir = temp_dir("hooks");
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/panel.css"), "bg {{ colors.background.hex }}").unwrap();
        let dest = dir.join("out/panel.css");
        let pre = format!("echo pre >> {}", dir.join("order").display());
        let post = format!("echo post >> {}", dir.join("order").display());
        let spec = TemplateEntry {
            name: "panel".into(),
            input: Some(dir.join("t/panel.css")),
            output: Some(dest.clone()),
            pre_hook: Some(pre),
            post_hook: Some(post),
            ..Default::default()
        };
        let catalog = Catalog::new(dir.join("t"), Vec::new());
        let first = apply(std::slice::from_ref(&spec), &catalog, &palette());
        assert!(first.all_ok(), "{:?}", first.components);
        assert_eq!(first.changed, 1);
        let order = std::fs::read_to_string(dir.join("order")).unwrap();
        assert_eq!(order.lines().collect::<Vec<_>>(), vec!["pre", "post"]);

        let second = apply(&[spec], &catalog, &palette());
        assert!(second.all_ok());
        assert_eq!(second.changed, 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("order"))
                .unwrap()
                .lines()
                .count(),
            2,
            "identical output must not run hooks again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failing hook is reported but does not fail the render.
    #[test]
    fn a_failing_hook_is_reported_but_not_fatal() {
        let dir = temp_dir("hookfail");
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/x.css"), "x {{ mode }}").unwrap();
        let spec = TemplateEntry {
            name: "x".into(),
            input: Some(dir.join("t/x.css")),
            output: Some(dir.join("out/x.css")),
            post_hook: Some("false".into()),
            ..Default::default()
        };
        let catalog = Catalog::new(dir.join("t"), Vec::new());
        let applied = apply(&[spec], &catalog, &palette());
        assert!(applied.all_ok(), "{:?}", applied.components);
        let hooks = applied
            .components
            .iter()
            .find(|c| c.name == "hooks")
            .expect("hooks component");
        assert!(hooks.detail.contains("post_hook"), "{}", hooks.detail);
        assert!(dir.join("out/x.css").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty template list is a no-op, not a failure.
    #[test]
    fn no_templates_is_not_a_failure() {
        let applied = apply(
            &[],
            &Catalog::new(PathBuf::from("/nope"), Vec::new()),
            &palette(),
        );
        assert!(applied.all_ok());
        assert_eq!(applied.components[0].detail, "no templates configured");
    }

    #[test]
    fn list_reports_origin_and_errors() {
        let dir = temp_dir("list");
        std::fs::create_dir_all(dir.join("user")).unwrap();
        std::fs::create_dir_all(dir.join("system")).unwrap();
        std::fs::write(dir.join("system/sys.css"), "sys").unwrap();
        std::fs::write(dir.join("user/mine.css"), "mine").unwrap();
        let catalog = Catalog::new(dir.join("user"), vec![dir.join("system")]);
        let entries = vec![
            TemplateEntry {
                name: "sys".into(),
                ..Default::default()
            },
            TemplateEntry {
                name: "mine".into(),
                ..Default::default()
            },
            TemplateEntry {
                name: "ghost".into(),
                ..Default::default()
            },
        ];
        let infos = list(&entries, &catalog);
        assert_eq!(infos.len(), 3);
        let by_name = |name: &str| infos.iter().find(|i| i.name == name).unwrap();
        assert_eq!(by_name("sys").origin, Some(Origin::System));
        assert_eq!(by_name("mine").origin, Some(Origin::User));
        assert!(by_name("ghost")
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ghost"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn context_value_is_the_json_document() {
        let palette = palette();
        let json = context_json(&palette);
        let value = ctx();
        assert_eq!(
            value.get_attr("mode").unwrap().to_string(),
            json["mode"].as_str().unwrap()
        );
        assert!(json["colors"].as_object().unwrap().len() >= 36);
    }
}
