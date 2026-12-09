//! Template rendering (MiniJinja).
//!
//! A template is a file **and** a destination, both declared in `config.toml`.
//! Nothing about a template is compiled in: this module does not know that GTK,
//! KDE or zellij exist, it only renders `<input_path>` into `<output_path>` and
//! runs the side effects the entry asked for (`in_place`, `kdeglobals`,
//! `zellij_select`). A template with no `output_path` is an include-only
//! partial, available to `{% include %}`.
//!
//! The file type is irrelevant — any UTF-8 text file works (`.css`, `.json`,
//! `.lua`, `.kdl`, no extension); what makes it a template is the `{{ … }}`
//! keywords inside.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use minijinja::{Environment, UndefinedBehavior};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("template '{name}': {detail}")]
    Template { name: String, detail: String },
}

impl RenderError {
    pub fn template(name: &str, detail: impl Into<String>) -> Self {
        Self::Template {
            name: name.to_string(),
            detail: detail.into(),
        }
    }
}

/// Side effects an entry can request after its file is written.
///
/// These are the only things the renderer knows how to do beyond writing a
/// file; every path involved comes from the entry itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Actions {
    /// Rewrite the destination in place (keeps the inode) so a file watcher —
    /// a bar watching a palette — keeps its watch.
    pub in_place: bool,
    /// After writing, point `kdeglobals` at this scheme name.
    pub kdeglobals: Option<&'static str>,
    /// After writing, select this theme name in `zellij/config.kdl`.
    pub zellij_select: Option<&'static str>,
}

/// One `[templates.<name>]` entry as the renderer needs it (paths absolute).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateSpec {
    pub name: String,
    pub input: PathBuf,
    /// `None` = include-only: rendered for `{% include %}`, never written.
    pub output: Option<PathBuf>,
    pub index: i32,
    pub actions: Actions,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
}

/// What to render.
#[derive(Debug, Clone, Default)]
pub struct TemplateSet {
    pub specs: Vec<TemplateSpec>,
}

/// A template resolved to its input file and destination.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub name: String,
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub actions: Actions,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
    /// Read/compile failure, reported instead of aborting the whole apply.
    pub error: Option<String>,
}

impl TemplateSet {
    /// Order by `index` (lower first), ties by name. Never fails as a whole: a
    /// broken entry carries its own `error`.
    pub fn resolve(&self) -> Vec<Prepared> {
        let mut specs: BTreeMap<String, TemplateSpec> = self
            .specs
            .iter()
            .filter(|s| !s.name.trim().is_empty())
            .map(|s| (s.name.clone(), s.clone()))
            .collect();
        let mut ordered: Vec<TemplateSpec> = std::mem::take(&mut specs).into_values().collect();
        ordered.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.name.cmp(&b.name)));
        ordered
            .into_iter()
            .map(|spec| Prepared {
                name: spec.name,
                input: spec.input,
                output: spec.output,
                actions: spec.actions,
                pre_hook: spec.pre_hook,
                post_hook: spec.post_hook,
                error: None,
            })
            .collect()
    }
}

/// Read every template and compile it into one environment, so `{% include %}`
/// can reach any other entry. The filter set is the same one `palette.render`
/// uses.
///
/// An undefined variable is an error: a typo like `{{ colors.primry }}` used to
/// render as an empty string and produce a silently broken theme file.
pub fn prepare(set: &TemplateSet) -> (Environment<'static>, Vec<Prepared>) {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    wf_color::template::install_filters(&mut env);
    let mut prepared = set.resolve();
    for template in prepared.iter_mut() {
        match std::fs::read_to_string(&template.input) {
            Ok(body) => {
                if let Err(e) = env.add_template_owned(template.name.clone(), body) {
                    template.error = Some(format!("{}: {e}", template.input.display()));
                }
            }
            Err(e) => {
                template.error = Some(format!("cannot read {}: {e}", template.input.display()));
            }
        }
    }
    (env, prepared)
}

/// Render one prepared template. Undefined values and syntax errors fail; text
/// that merely contains `{{` (a literal in the target format) is passed through.
pub fn render_named(
    env: &Environment<'_>,
    name: &str,
    ctx: &minijinja::Value,
) -> Result<String, RenderError> {
    let tmpl = env
        .get_template(name)
        .map_err(|e| RenderError::template(name, e.to_string()))?;
    tmpl.render(ctx)
        .map_err(|e| RenderError::template(name, e.to_string()))
}

/// Expand template keywords inside a hook command string (hook compatibility: a
/// `post_hook` may say `hyprctl keyword general:col.active_border
/// "rgba({{ colors.primary.hex_stripped }}ee)"`).
pub fn render_hook(
    env: &Environment<'_>,
    name: &str,
    command: &str,
    ctx: &minijinja::Value,
) -> Result<String, RenderError> {
    env.render_str(command, ctx.clone())
        .map_err(|e| RenderError::template(&format!("{name} hook"), e.to_string()))
}

/// Absolute form of a configured path (relative to the config's directory is
/// resolved by `wf_config`; this exists for the CLI and tests).
pub fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wf-render-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(name: &str, dir: &Path) -> TemplateSpec {
        TemplateSpec {
            name: name.into(),
            input: dir.join(format!("{name}.css")),
            output: Some(dir.join(format!("out/{name}.css"))),
            ..Default::default()
        }
    }

    fn palette() -> wf_color::GeneratedPalette {
        let src = wf_color::Rgb::new(74, 126, 187);
        let (dark, light) =
            wf_color::scheme::build_schemes(src, wf_color::Variant::from_name("default"), 0.0);
        let base16 = wf_color::scheme::build_base16(&dark, &light);
        wf_color::GeneratedPalette {
            source: src,
            active_mode: wf_color::Mode::Dark,
            dark,
            light,
            base16,
            from_cache: false,
            image_label: "/img/w.jpg".into(),
            variant: "default".into(),
        }
    }

    fn ctx() -> minijinja::Value {
        minijinja::Value::from_serialize(wf_color::template::context_json(&palette()))
    }

    /// Order is `index` then name, and only declared entries exist: there is no
    /// list of known template names anywhere.
    #[test]
    fn entries_are_ordered_and_unknown_names_are_fine() {
        let dir = temp_dir("order");
        let mut a = spec("zzz", &dir);
        a.index = -5;
        let mut b = spec("aaa", &dir);
        b.index = 3;
        let set = TemplateSet {
            specs: vec![spec("mid", &dir), a, b],
        };
        let names: Vec<String> = set.resolve().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["zzz", "mid", "aaa"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_only_entries_have_no_output() {
        let dir = temp_dir("include");
        std::fs::write(dir.join("partial.css"), "{{ colors.primary.hex }}").unwrap();
        std::fs::write(dir.join("extra.css"), "{% include \"partial\" %}").unwrap();
        let set = TemplateSet {
            specs: vec![
                TemplateSpec {
                    name: "partial".into(),
                    input: dir.join("partial.css"),
                    ..Default::default()
                },
                spec("extra", &dir),
            ],
        };
        let (env, prepared) = prepare(&set);
        assert!(prepared
            .iter()
            .find(|t| t.name == "partial")
            .unwrap()
            .output
            .is_none());
        assert!(prepared.iter().all(|t| t.error.is_none()), "{prepared:?}");
        assert!(render_named(&env, "extra", &ctx())
            .unwrap()
            .trim()
            .starts_with('#'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_its_own_error() {
        let dir = temp_dir("missing");
        let set = TemplateSet {
            specs: vec![spec("ghost", &dir), spec("real", &dir)],
        };
        std::fs::write(dir.join("real.css"), "ok").unwrap();
        let (_, prepared) = prepare(&set);
        let ghost = prepared.iter().find(|t| t.name == "ghost").unwrap();
        assert!(ghost.error.as_deref().unwrap_or("").contains("cannot read"));
        let real = prepared.iter().find(|t| t.name == "real").unwrap();
        assert!(real.error.is_none(), "{:?}", real.error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file type is not interpreted: `.css`, `.json`, `.lua`, no extension.
    #[test]
    fn the_file_type_is_irrelevant() {
        let dir = temp_dir("anyext");
        for (name, file) in [
            ("conf", "conf"),
            ("json", "json.json"),
            ("lua", "lua.lua"),
            ("scss", "scss.scss"),
        ] {
            std::fs::write(dir.join(file), format!("{name}: {{{{ mode }}}}")).unwrap();
            let mut s = spec(name, &dir);
            s.input = dir.join(file);
            let set = TemplateSet { specs: vec![s] };
            let (env, prepared) = prepare(&set);
            assert!(
                prepared[0].error.is_none(),
                "{name}: {:?}",
                prepared[0].error
            );
            let rendered = render_named(&env, name, &ctx()).unwrap();
            assert!(rendered.contains("dark"), "{name}: {rendered}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hook_keywords_expand() {
        let (env, _) = prepare(&TemplateSet::default());
        let out = render_hook(&env, "t", "echo {{ mode }}", &ctx()).unwrap();
        assert_eq!(out, "echo dark");
    }

    /// A typo is an error, while text that merely contains `{{` (how a template
    /// writes a literal, or a wallpaper path with braces) passes through.
    #[test]
    fn undefined_is_an_error_and_literal_braces_are_allowed() {
        let dir = temp_dir("undefined");
        std::fs::write(dir.join("typo.css"), "{{ colors.primry.hex }}").unwrap();
        std::fs::write(dir.join("literal.css"), "a {{ \"{{\" }} b").unwrap();
        std::fs::write(dir.join("path.css"), "{{ image }}").unwrap();
        let set = TemplateSet {
            specs: vec![
                spec("typo", &dir),
                spec("literal", &dir),
                spec("path", &dir),
            ],
        };
        let (env, prepared) = prepare(&set);
        assert!(prepared.iter().all(|t| t.error.is_none()), "{prepared:?}");
        let err = render_named(&env, "typo", &ctx()).unwrap_err().to_string();
        assert!(err.contains("undefined"), "{err}");
        assert_eq!(render_named(&env, "literal", &ctx()).unwrap(), "a {{ b");
        let mut p = palette();
        p.image_label = "/x/a{{b}}.png".into();
        let path_ctx = minijinja::Value::from_serialize(wf_color::template::context_json(&p));
        assert_eq!(
            render_named(&env, "path", &path_ctx).unwrap(),
            "/x/a{{b}}.png"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
