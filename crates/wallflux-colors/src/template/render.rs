//! Template compilation and rendering (MiniJinja).
//!
//! All entries are compiled into one environment so `{% include "name" %}` can
//! reach any other entry. Undefined variables and syntax errors are errors: a
//! typo like `{{ colors.primry }}` must not silently produce a broken theme
//! file. The filter set is shared with [`crate::template::render_string`], so a
//! template behaves identically wherever it is rendered.

use minijinja::{Environment, UndefinedBehavior};
use thiserror::Error;

/// Where a template problem came from.
#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("template '{name}': {detail}")]
    Render { name: String, detail: String },
    #[error("template '{name}' not found (looked in {tried})")]
    NotFound { name: String, tried: String },
    #[error("template '{name}': {detail}")]
    Io { name: String, detail: String },
}

impl TemplateError {
    pub fn render(name: &str, detail: impl Into<String>) -> Self {
        Self::Render {
            name: name.to_string(),
            detail: detail.into(),
        }
    }
}

/// A fresh environment for one render pass: strict undefined, Wallflux filters.
pub fn environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    super::install_filters(&mut env);
    env
}

/// Render one compiled template.
pub fn render_named(
    env: &Environment<'_>,
    name: &str,
    ctx: &minijinja::Value,
) -> Result<String, TemplateError> {
    let template = env
        .get_template(name)
        .map_err(|e| TemplateError::render(name, e.to_string()))?;
    template
        .render(ctx)
        .map_err(|e| TemplateError::render(name, e.to_string()))
}

/// Expand template keywords inside a hook command.
///
/// A `post_hook` may say
/// `hyprctl keyword general:col.active_border "rgba({{ colors.primary.hex_stripped }}ee)"`.
pub fn render_hook(
    env: &Environment<'_>,
    name: &str,
    command: &str,
    ctx: &minijinja::Value,
) -> Result<String, TemplateError> {
    env.render_str(command, ctx.clone())
        .map_err(|e| TemplateError::render(&format!("{name} hook"), e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::{GenerateRequest, Palette};
    use crate::template::context_value;

    fn palette() -> Palette {
        crate::generate(&GenerateRequest::color("#4a7ebb")).unwrap()
    }

    fn ctx() -> minijinja::Value {
        context_value(&palette())
    }

    #[test]
    fn hook_keywords_expand() {
        let env = environment();
        let out = render_hook(&env, "t", "echo {{ mode }}", &ctx()).unwrap();
        assert_eq!(out, "echo dark");
    }

    /// A typo is an error, while text that merely contains `{{` (how a template
    /// writes a literal, or a wallpaper path with braces) passes through.
    #[test]
    fn undefined_is_an_error_and_literal_braces_are_allowed() {
        let mut env = environment();
        env.add_template_owned("typo", "{{ colors.primry.hex }}")
            .unwrap();
        env.add_template_owned("literal", "a {{ \"{{\" }} b")
            .unwrap();
        let err = render_named(&env, "typo", &ctx()).unwrap_err().to_string();
        assert!(err.contains("undefined"), "{err}");
        assert_eq!(render_named(&env, "literal", &ctx()).unwrap(), "a {{ b");
    }

    #[test]
    fn syntax_errors_name_the_template() {
        let mut env = environment();
        let err = env
            .add_template_owned("broken", "{{ colors.primary.hex ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("broken"), "{err}");
    }
}
