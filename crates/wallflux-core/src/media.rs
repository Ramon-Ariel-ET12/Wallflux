//! Media classification shared by the engines.
//!
//! The wallpaper engine presents GIFs and videos through the external player;
//! the color engine takes the first frame of either. Keeping the extension
//! table in one place means both engines agree on what a "video" is without
//! depending on each other.

use std::path::Path;

/// What kind of media a wallpaper path is, by extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// A still image (PNG, JPEG, …).
    Image,
    /// An animated GIF: played as-is by the wallpaper engine, first frame by
    /// the color engine.
    Gif,
    /// A video file: played by the wallpaper engine, first frame (via `ffmpeg`)
    /// by the color engine.
    Video,
}

/// Video extensions (lowercase, without the dot).
const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "avi", "mov", "m4v"];

/// Classify `path` by its extension. Unknown or missing extensions are stills.
pub fn media_kind(path: &Path) -> MediaKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext == "gif" {
        MediaKind::Gif
    } else if VIDEO_EXTS.contains(&ext.as_str()) {
        MediaKind::Video
    } else {
        MediaKind::Image
    }
}

/// True when the wallpaper engine must hand this file to the external player.
pub fn is_animated_media(path: &Path) -> bool {
    !matches!(media_kind(path), MediaKind::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_extension() {
        for (path, kind) in [
            ("/w/a.png", MediaKind::Image),
            ("/w/a.JPG", MediaKind::Image),
            ("/w/a", MediaKind::Image),
            ("/w/a.gif", MediaKind::Gif),
            ("/w/a.mp4", MediaKind::Video),
            ("/w/a.WEBM", MediaKind::Video),
        ] {
            assert_eq!(media_kind(Path::new(path)), kind, "{path}");
        }
        assert!(is_animated_media(Path::new("a.gif")));
        assert!(!is_animated_media(Path::new("a.png")));
    }
}
