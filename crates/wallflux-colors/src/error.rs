//! Color engine errors.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ColorError {
    #[error("cannot read image {path}: {source}")]
    ImageRead {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot decode {path}: {detail}")]
    ImageDecode { path: String, detail: String },
    #[error("cannot read a frame from video {path}: {detail}")]
    VideoFrame { path: String, detail: String },
    #[error("invalid color '{0}'")]
    InvalidColor(String),
    #[error("palette cache: {0}")]
    Cache(String),
    #[error("template: {0}")]
    Template(String),
    #[error("palette JSON: {0}")]
    PaletteJson(String),
}
