//! Wallflux color engine.
//!
//! One engine with one job: turn a wallpaper (or an explicit color) into a
//! structured palette, then render user templates from that palette and write
//! the results. It knows nothing about GTK, KDE, Qt, Hyprland, bars or any
//! other desktop technology — a template is a text file and a destination.
//!
//! The stages are deliberately independent values, not a pipeline object:
//!
//! ```text
//! Source (image | gif | video | color)
//!   → extract::sample        (first frame, sampled pixels)
//!   → scheme::build          (dark + light assignments, base16 companion)
//!   → Palette                (a plain value: serialize, cache, render)
//!   → template::apply        (render + write every configured template)
//! ```
//!
//! A [`Palette`] can be exported as JSON and read back, so templates can be
//! regenerated from an existing palette without repeating the extraction.

pub mod cache;
pub mod error;
pub mod extract;
pub mod palette;
pub mod rgb;
pub mod scheme;
pub mod template;

pub use cache::{Cached, PaletteCache};
pub use error::ColorError;
pub use extract::{pick_source, sample_bytes, sample_path, Sample};
pub use palette::{generate, GenerateRequest, Origin, Palette, RequestedMode, Source};
pub use rgb::Rgb;
pub use scheme::{build_base16, build_schemes, Base16, Mode, Scheme, Variant};
pub use template::{
    apply, apply_in, Applied, Catalog, Component, Seeded, TemplateEntry, TemplateError,
    TemplateInfo,
};
