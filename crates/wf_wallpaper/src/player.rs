//! Animated wallpaper playback and poster-frame cache.
//!
//! Original design: GIF/video files are played by the external `mpvpaper`
//! player (one instance per monitor, matched by exact argv token). Still poster
//! frames bridge transitions and feed palette generation. The [`Player`] trait
//! keeps this testable without the external binary.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::decode::is_animated;

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("mpvpaper is not installed")]
    Missing,
    #[error("poster extraction failed: {0}")]
    Poster(String),
}

/// External animated-wallpaper player, injectable for tests.
pub trait Player: Send + Sync {
    fn name(&self) -> &'static str;
    fn available(&self) -> bool;
    /// Stop any playback on `monitor`.
    fn stop(&self, monitor: &str);
    /// Start playback of `path` fullscreen on `monitor`.
    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError>;
}

/// Production player driving `mpvpaper`, mirroring its documented CLI:
/// `mpvpaper -o "<opts>" <monitor> <path>`.
pub struct MpvpaperPlayer {
    /// Extra mpv options string.
    pub options: String,
    children: std::sync::Mutex<std::collections::HashMap<String, std::process::Child>>,
}

impl Default for MpvpaperPlayer {
    fn default() -> Self {
        Self {
            options: "no-audio --loop --fs --panscan=1.0 --hwdec=auto-safe".into(),
            children: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl Drop for MpvpaperPlayer {
    fn drop(&mut self) {
        // Safety net for paths that do not call `stop_all_players` (tests, a
        // panic in main): never leave a player child behind.
        if let Ok(mut kids) = self.children.lock() {
            for (_, mut child) in kids.drain() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

impl Player for MpvpaperPlayer {
    fn name(&self) -> &'static str {
        "mpvpaper"
    }

    fn available(&self) -> bool {
        which("mpvpaper").is_some()
    }

    fn stop(&self, monitor: &str) {
        // First reap our own child for this monitor, if any.
        let mut kids = crate::locks::lock(&self.children);
        if let Some(mut child) = kids.remove(monitor) {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Then best-effort SIGTERM of any other mpvpaper processes whose exact
        // argv contains the monitor name (covers players we did not spawn).
        // A direct syscall, not `/bin/kill`: the fork+exec per stale pid showed
        // up on the paint thread of every video switch.
        for pid in pids_named("mpvpaper", monitor) {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if !self.available() {
            return Err(PlayerError::Missing);
        }
        self.stop(monitor);
        let mut cmd = std::process::Command::new("mpvpaper");
        cmd.args(["-o", &self.options, monitor, path]);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        match cmd.spawn() {
            Ok(child) => {
                crate::locks::lock(&self.children).insert(monitor.to_string(), child);
                Ok(())
            }
            Err(e) => Err(PlayerError::Poster(e.to_string())),
        }
    }
}

/// PIDs of `mpvpaper` processes whose exact argv contains `monitor`.
#[cfg(unix)]
fn pids_named(name: &str, monitor: &str) -> Vec<i32> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let pid: i32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim() != name {
            continue;
        }
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if cmdline.split(|b| *b == 0).any(|a| a == monitor.as_bytes()) {
            out.push(pid);
        }
    }
    out
}

#[cfg(not(unix))]
fn pids_named(_name: &str, _monitor: &str) -> Vec<i32> {
    Vec::new()
}

/// Test double: records calls, never spawns.
#[derive(Debug, Default)]
pub struct NullPlayer {
    pub calls: std::sync::Mutex<Vec<(String, String)>>,
    /// Monitors passed to `stop`, so tests can assert player release.
    pub stops: std::sync::Mutex<Vec<String>>,
    pub present: bool,
}

impl Player for NullPlayer {
    fn name(&self) -> &'static str {
        "null"
    }

    fn available(&self) -> bool {
        self.present
    }

    fn stop(&self, monitor: &str) {
        crate::locks::lock(&self.stops).push(monitor.to_string());
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if !self.present {
            return Err(PlayerError::Missing);
        }
        crate::locks::lock(&self.calls).push((monitor.to_string(), path.to_string()));
        Ok(())
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| is_executable(p))
    })
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

// ---------------------------------------------------------------------------
// Poster cache
// ---------------------------------------------------------------------------

/// Cache key input for a video path: path + size + mtime (edits invalidate).
pub fn poster_key(video: &Path) -> String {
    let meta = std::fs::metadata(video).ok();
    let (size, secs, nanos) = match meta {
        Some(m) => {
            let (secs, nanos) = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            (m.len(), secs, nanos as u64)
        }
        None => (0, 0, 0),
    };
    let mut h = Sha256::new();
    h.update(video.to_string_lossy().as_bytes());
    h.update([0]);
    h.update(size.to_le_bytes());
    h.update([0]);
    h.update(secs.to_le_bytes());
    h.update(nanos.to_le_bytes());
    format!("{:x}", h.finalize())
}

pub fn poster_path(cache_dir: &Path, video: &Path) -> PathBuf {
    cache_dir.join(format!("{}.jpg", poster_key(video)))
}

/// Ensure a JPEG poster exists for `video`; returns its path.
/// Uses `ffmpeg` (`-ss 1 -vframes 1`); missing ffmpeg or failure → error.
pub fn ensure_poster(cache_dir: &Path, video: &Path) -> Result<PathBuf, PlayerError> {
    let out = poster_path(cache_dir, video);
    if out.is_file() {
        return Ok(out);
    }
    if which("ffmpeg").is_none() {
        return Err(PlayerError::Poster("ffmpeg not installed".into()));
    }
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| PlayerError::Poster(format!("cannot create poster dir: {e}")))?;
    let tmp = out.with_extension(format!("tmp.{}.jpg", std::process::id()));
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-ss",
            "1",
            "-i",
            &video.to_string_lossy(),
            "-vframes",
            "1",
            "-q:v",
            "3",
        ])
        .arg(&tmp)
        // A detached daemon's stdout may be a readiness pipe or /dev/null;
        // never let ffmpeg inherit (and write into) it.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| PlayerError::Poster(e.to_string()))?;
    if !status.success() || !tmp.is_file() {
        let _ = std::fs::remove_file(&tmp);
        return Err(PlayerError::Poster("ffmpeg extraction failed".into()));
    }
    std::fs::rename(&tmp, &out).map_err(|e| PlayerError::Poster(e.to_string()))?;
    Ok(out)
}

/// Path the daemon should use for palette generation for any wallpaper:
/// stills directly, animated items via their poster frame.
pub fn palette_source_for(wallpaper: &str) -> PaletteSource {
    if is_animated(wallpaper) {
        PaletteSource::PosterNeeded(PathBuf::from(wallpaper))
    } else {
        PaletteSource::Still(PathBuf::from(wallpaper))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteSource {
    Still(PathBuf),
    PosterNeeded(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_key_changes_with_content() {
        let dir = std::env::temp_dir().join(format!("wf-poster-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("v.mp4");
        std::fs::write(&f, b"one").unwrap();
        let k1 = poster_key(&f);
        // Bump mtime explicitly (same-second filesystems would otherwise tie).
        filetime_set(&f);
        std::fs::write(&f, b"two!").unwrap();
        let k2 = poster_key(&f);
        assert_ne!(k1, k2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn filetime_set(f: &Path) {
        let _ = std::process::Command::new("touch")
            .args(["-d", "@946684800", &f.to_string_lossy()])
            .status();
    }

    #[cfg(not(unix))]
    fn filetime_set(_f: &Path) {}

    #[test]
    fn palette_source_routing() {
        assert!(matches!(
            palette_source_for("/w/a.jpg"),
            PaletteSource::Still(_)
        ));
        assert!(matches!(
            palette_source_for("/v/b.mp4"),
            PaletteSource::PosterNeeded(_)
        ));
    }

    #[test]
    fn null_player_records() {
        let p = NullPlayer {
            present: true,
            ..Default::default()
        };
        p.play("DP-1", "/v/a.mp4").unwrap();
        assert_eq!(crate::locks::lock(&p.calls).len(), 1);
    }
}
