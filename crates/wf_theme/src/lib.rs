//! Wallflux theme engine (render templates, run the side effects they declare).
//!
//! Wallflux has no built-in theme targets: every file it writes comes from a
//! `[templates.<name>]` entry in `config.toml`. [`render`] reads those templates
//! and renders them against a `wf_color` palette; [`applier::Applier`] writes the
//! outputs, runs the entry's hooks and performs the actions an entry asked for
//! (`in_place`, `kdeglobals`, `zellij_select`).

pub mod applier;
pub mod fs;
pub mod render;

#[cfg(test)]
pub use applier::RecordingRunner;
pub use applier::{
    Applier, ApplyReport, CommandOutcome, ComponentResult, RealRunner, Runner, TemplateListEntry,
    ThemeSettings, Variant,
};
pub use render::{Actions, Prepared, TemplateSet, TemplateSpec};

/// Where wallflux's own scratch files live (`cache.info`, `cache clear theme`).
pub fn theme_cache_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let cache = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{home}/.cache"));
    std::path::PathBuf::from(cache).join("wallflux/theme")
}
