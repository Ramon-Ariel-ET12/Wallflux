//! Shared foundation for Wallflux: configuration, XDG paths and the few domain
//! types both engines need.
//!
//! Nothing here knows how to paint a wallpaper or build a palette. The two
//! engines ([`wallflux_wallpaper`] and [`wallflux_colors`]) depend on this crate;
//! it depends on neither of them.

pub mod config;
pub mod media;
pub mod paths;

pub use config::{
    Config, ConfigError, PaletteSection, TemplateSection, ThemeSection, TransitionKind,
    VariantMode, WallpaperSection,
};
pub use media::{is_animated_media, media_kind, MediaKind};
pub use paths::{
    cache_dir, config_dir, config_path, expand_home, palette_cache_dir, palette_json_path,
    resolve_path, state_path, system_template_dirs, user_templates_dir,
};
