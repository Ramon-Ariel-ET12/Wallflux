//! Wallflux color engine (independent Material-style palette pipeline).
//!
//! See `docs/palette-mapping.md` for the palette mapping.
//! This crate owns source
//! color selection, scheme generation, template rendering and the palette cache.
//!
//! Pipeline: [`pipeline::generate`] acquires a source color (image sampling or
//! explicit value), [`scheme::build_schemes`] + [`scheme::build_base16`] build
//! the assignments, [`cache`] makes repeat runs cheap, and [`template`] renders
//! user templates against the result.

pub mod cache;
pub mod pipeline;
pub mod scheme;
pub mod template;

pub use cache::{CacheKey, Cached, PaletteCache};
pub use pipeline::{generate, PaletteRequest, RequestedMode};
pub use scheme::{Base16, ColorError, Mode, Rgb, Scheme, Variant};

/// Canonical role names every [`Scheme`] carries (stable order).
pub fn scheme_keys() -> &'static [&'static str] {
    scheme::ROLES
}
pub use template::GeneratedPalette;
