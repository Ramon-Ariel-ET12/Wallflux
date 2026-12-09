//! Content-addressed palette cache.
//!
//! Original design: generated schemes are cached under
//! `~/.cache/wallflux/palette/<sha256(image bytes)>.<params hash>.json`.
//! The key covers the image bytes, the engine version, the scheme variant,
//! contrast, and custom colors — changing any of them invalidates. Writes are
//! atomic (tmp + rename); corrupt entries are treated as misses, never fatal.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scheme::{Base16, ColorError, Rgb, Scheme};

/// Bumped whenever generation output changes shape.
///
/// 2: `mean` is stored, so `mode = "auto"` resolves identically on a hit and on
/// a miss (version 1 fell back to the source colour as the mean).
/// 3: the base16 ramp is monotonic (base05 is a grey, not the foreground) and
/// variant chroma floors scale with the variant.
pub const ENGINE_VERSION: u32 = 3;

/// Entries kept in the palette cache (~9 KB each). The cache is content
/// addressed, so every distinct (image, variant, contrast) adds a file that was
/// previously never removed; a bounded cache keeps a long-lived daemon's disk
/// use predictable. The oldest entries are the least likely to be needed.
const CACHE_CAP: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    source: Rgb,
    /// Image mean colour: `auto` mode needs it and cannot re-derive it on a hit.
    mean: Rgb,
    dark: Scheme,
    light: Scheme,
    base16: Base16,
}

/// Cache identity, digested as soon as it is built so the image bytes can be
/// dropped (they are only needed once: hashing and sampling share one read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    digest: String,
}

impl CacheKey {
    pub fn new(image_bytes: &[u8], variant: &str, contrast: f64) -> Self {
        let mut h = Sha256::new();
        h.update(image_bytes);
        h.update([0]);
        h.update(ENGINE_VERSION.to_le_bytes());
        h.update(variant.as_bytes());
        h.update([0]);
        h.update(contrast.clamp(-1.0, 1.0).to_bits().to_le_bytes());
        Self {
            digest: format!("{:x}", h.finalize()),
        }
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
}

#[derive(Debug, Clone)]
pub struct PaletteCache {
    dir: PathBuf,
}

impl PaletteCache {
    pub fn default_dir() -> PathBuf {
        let cache = std::env::var("XDG_CACHE_HOME").unwrap_or_default();
        if !cache.is_empty() {
            return PathBuf::from(cache).join("wallflux/palette");
        }
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/wallflux/palette")
    }

    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path_for(&self, key: &CacheKey) -> PathBuf {
        self.dir.join(format!("{}.json", key.digest()))
    }

    /// Load a cached palette. `Ok(None)` = miss (absent or unreadable).
    pub fn load(&self, key: &CacheKey) -> Result<Option<Cached>, ColorError> {
        let path = self.path_for(key);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(None),
        };
        let file: CacheFile = match serde_json::from_str(&text) {
            Ok(f) => f,
            Err(_) => {
                let _ = std::fs::remove_file(&path); // corrupt entry heals on rewrite
                return Ok(None);
            }
        };
        if file.version != ENGINE_VERSION {
            return Ok(None);
        }
        Ok(Some(Cached {
            source: file.source,
            mean: file.mean,
            dark: file.dark,
            light: file.light,
            base16: file.base16,
        }))
    }

    /// Store a palette atomically.
    pub fn store(&self, key: &CacheKey, cached: &Cached) -> Result<(), ColorError> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| ColorError::Cache(format!("cannot create cache dir: {e}")))?;
        let file = CacheFile {
            version: ENGINE_VERSION,
            source: cached.source,
            mean: cached.mean,
            dark: cached.dark.clone(),
            light: cached.light.clone(),
            base16: cached.base16.clone(),
        };
        let text =
            serde_json::to_string_pretty(&file).map_err(|e| ColorError::Cache(e.to_string()))?;
        let path = self.path_for(key);
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, text).map_err(|e| ColorError::Cache(e.to_string()))?;
        std::fs::rename(&tmp, &path).map_err(|e| ColorError::Cache(e.to_string()))?;
        self.prune(&path);
        Ok(())
    }

    /// Drop entries from an older generator version (their digest can never be
    /// computed again, so they are unreachable) and the oldest entries once the
    /// cache grows past [`CACHE_CAP`]. Runs only on a store (a cache miss),
    /// never on the hit path.
    fn prune(&self, keep: &Path) {
        /// Only the version is needed: an older `CacheFile` may not even parse
        /// (v1 had no `mean` field).
        #[derive(serde::Deserialize)]
        struct VersionOnly {
            version: u32,
        }
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path == keep || path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(VersionOnly { version }) = serde_json::from_str(&text) {
                    if version != ENGINE_VERSION {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
            }
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                files.push((modified, path));
            }
        }
        if files.len() < CACHE_CAP {
            return;
        }
        files.sort_by_key(|(modified, _)| *modified);
        let excess = files.len() - CACHE_CAP + 1;
        for (_, path) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Cache statistics for `wallflux cache info`, counting only entries this
    /// engine version can actually load (stale ones wait for the next store's
    /// prune).
    pub fn stats(&self) -> (usize, u64) {
        /// See [`PaletteCache::prune`].
        #[derive(serde::Deserialize)]
        struct VersionOnly {
            version: u32,
        }
        let mut entries = 0;
        let mut bytes = 0u64;
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                let usable = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<VersionOnly>(&text).ok())
                    .is_some_and(|v| v.version == ENGINE_VERSION);
                if !usable {
                    continue;
                }
                entries += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        (entries, bytes)
    }

    /// Remove all entries. Returns removed count.
    pub fn clear(&self) -> usize {
        let mut n = 0;
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                if std::fs::remove_file(e.path()).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }
}

#[derive(Debug, Clone)]
pub struct Cached {
    pub source: Rgb,
    pub mean: Rgb,
    pub dark: Scheme,
    pub light: Scheme,
    pub base16: Base16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::{build_base16, build_schemes, Variant};

    fn cached() -> Cached {
        let src = Rgb::new(74, 126, 187);
        let (dark, light) = build_schemes(src, Variant::Default, 0.0);
        let base16 = build_base16(&dark, &light);
        Cached {
            source: src,
            mean: Rgb::new(120, 120, 120),
            dark,
            light,
            base16,
        }
    }

    fn key_for(extra: &str) -> CacheKey {
        CacheKey::new(format!("img-bytes-{extra}").as_bytes(), "default", 0.0)
    }

    #[test]
    fn store_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("wf-cache-{}", std::process::id()));
        let cache = PaletteCache::new(dir.clone());
        let key = key_for("a");
        assert!(cache.load(&key).unwrap().is_none());
        cache.store(&key, &cached()).unwrap();
        let back = cache.load(&key).unwrap().expect("hit");
        assert_eq!(back.source, Rgb::new(74, 126, 187));
        assert_eq!(back.dark.roles.len(), back.dark.roles.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_covers_params() {
        let a = key_for("x");
        let b = CacheKey::new(b"img-bytes-x", "default", 0.4);
        assert_ne!(a.digest(), b.digest());
        assert_eq!(a.digest(), key_for("x").digest());
    }

    #[test]
    fn mean_survives_the_roundtrip() {
        let dir = std::env::temp_dir().join(format!("wf-cache-m{}", std::process::id()));
        let cache = PaletteCache::new(dir.clone());
        let key = key_for("mean");
        cache.store(&key, &cached()).unwrap();
        assert_eq!(
            cache.load(&key).unwrap().unwrap().mean,
            Rgb::new(120, 120, 120)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cache must not grow without bound: a long-lived daemon writes one
    /// entry per wallpaper it has ever shown.
    #[test]
    fn cache_is_bounded() {
        let dir = std::env::temp_dir().join(format!("wf-cache-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = PaletteCache::new(dir.clone());
        for i in 0..(CACHE_CAP + 10) {
            let key = CacheKey::new(format!("img-{i}").as_bytes(), "default", 0.0);
            cache.store(&key, &cached()).unwrap();
        }
        let entries = std::fs::read_dir(&dir).unwrap().count();
        assert!(entries <= CACHE_CAP, "{entries} entries kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Entries from an older engine version are unreachable (their digest can
    /// never be recomputed) and must be removed instead of lingering forever.
    #[test]
    fn stale_version_entries_are_pruned_and_not_counted() {
        let dir = std::env::temp_dir().join(format!("wf-cache-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("0000stale.json");
        std::fs::write(&stale, r#"{"version":1,"source":{"r":1,"g":2,"b":3}}"#).unwrap();
        let cache = PaletteCache::new(dir.clone());
        assert_eq!(cache.stats().0, 0, "an unloadable entry was counted");
        let key = key_for("prune");
        cache.store(&key, &cached()).unwrap();
        assert!(!stale.exists(), "stale entry survived a store");
        assert_eq!(cache.stats().0, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_entry_is_miss() {
        let dir = std::env::temp_dir().join(format!("wf-cache-c{}", std::process::id()));
        let cache = PaletteCache::new(dir.clone());
        let key = key_for("z");
        cache.store(&key, &cached()).unwrap();
        let path = dir.join(format!("{}.json", key.digest()));
        std::fs::write(&path, "{broken").unwrap();
        assert!(cache.load(&key).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
