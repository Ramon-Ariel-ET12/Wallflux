//! Durable record of what the daemon has applied.
//!
//! Original design: a single JSON file at `~/.cache/wallflux/state.json` records
//! the currently applied wallpaper per monitor, the active variant, and the last
//! pipeline summaries. Engines keep their own caches; this file only records
//! outcomes so a restarted daemon (and `wallflux status`) can report them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("cannot read state file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse state file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("cannot write state file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Per-stage outcome of the last wallpaper→palette→theme chain.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StageOutcome {
    pub ok: bool,
    pub detail: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PipelineSummary {
    pub wallpaper: StageOutcome,
    pub palette: StageOutcome,
    pub theme: StageOutcome,
    /// Monotonic sequence number of the last completed chain.
    pub seq: u64,
    /// Unix millis when the chain finished.
    pub finished_ms: u64,
}

/// Serializable daemon state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppliedState {
    pub version: u32,
    /// monitor -> workspace id -> wallpaper path.
    pub wallpapers: BTreeMap<String, BTreeMap<String, String>>,
    pub variant: String,
    /// Explicit `theme set light|dark` choice. `None` = follow the config
    /// (`[palette] mode`) or the shell that owns the variant.
    pub variant_override: Option<String>,
    pub last_pipeline: PipelineSummary,
}

/// Serialises the read-modify-write cycles of [`AppliedState::save`].
static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Distinguishes concurrent writers inside one process.
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl AppliedState {
    pub const VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            version: Self::VERSION,
            variant: "dark".to_string(),
            ..Self::default()
        }
    }

    pub fn default_path() -> PathBuf {
        let cache = std::env::var("XDG_CACHE_HOME").unwrap_or_default();
        if !cache.is_empty() {
            return PathBuf::from(cache).join("wallflux/state.json");
        }
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(".cache/wallflux/state.json")
    }

    pub fn load(path: &Path) -> Result<Self, StateError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => {
                return Err(StateError::Read {
                    path: path.to_path_buf(),
                    source: e,
                })
            }
        };
        let mut state: Self = match serde_json::from_str(&text) {
            Ok(state) => state,
            Err(source) => {
                // A corrupt state file must never stop the daemon from starting:
                // keep the evidence and start from defaults (the applied state is
                // a cache of what was last done, not the source of truth).
                let backup = path.with_extension("corrupt");
                let _ = std::fs::rename(path, &backup);
                eprintln!(
                    "wallflux: state file {} is unreadable ({source}); moved to {} and reset",
                    path.display(),
                    backup.display()
                );
                return Ok(Self::new());
            }
        };
        if state.version != Self::VERSION {
            state = Self::new();
        }
        Ok(state)
    }

    /// Read-modify-write under one lock.
    ///
    /// `load`/mutate/`save` as three separate calls let two writers (the paint
    /// thread and an RPC thread) load the same state and then save different
    /// halves, silently dropping the other's update. A read error aborts the
    /// update instead of resetting the file: `save` would otherwise replace a
    /// temporarily unreadable file with an empty state.
    pub fn update(path: &Path, mutate: impl FnOnce(&mut Self)) -> Result<(), StateError> {
        let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = Self::load(path)?;
        mutate(&mut state);
        state.write_locked(path)
    }

    /// Atomic write: temp file in the same directory + rename.
    ///
    /// Saves are serialised process-wide (the paint thread and the RPC threads
    /// all record state) and skipped when the content is unchanged, so a
    /// repeated apply does not rewrite the file for identical bytes.
    pub fn save(&self, path: &Path) -> Result<(), StateError> {
        let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.write_locked(path)
    }

    /// Write assuming [`SAVE_LOCK`] is already held.
    fn write_locked(&self, path: &Path) -> Result<(), StateError> {
        let text = serde_json::to_string_pretty(self).expect("state is serializable");
        if std::fs::read_to_string(path).is_ok_and(|existing| existing == text) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StateError::Write {
                path: path.to_path_buf(),
                source,
            })?;
        }
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
        std::fs::write(&tmp, text).map_err(|source| StateError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        if let Err(source) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(StateError::Write {
                path: path.to_path_buf(),
                source,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_atomic_write() {
        let dir = std::env::temp_dir().join(format!("wf-state-{}", std::process::id()));
        let path = dir.join("state.json");
        let mut s = AppliedState::new();
        s.wallpapers
            .entry("DP-1".into())
            .or_default()
            .insert("1".into(), "/img/a.jpg".into());
        s.last_pipeline.seq = 7;
        s.save(&path).unwrap();
        let back = AppliedState::load(&path).unwrap();
        assert_eq!(back, s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_default() {
        let s = AppliedState::load(Path::new("/nonexistent/state.json")).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
    }

    #[test]
    fn corrupt_file_is_quarantined_and_reset() {
        let dir = std::env::temp_dir().join(format!("wf-state-c{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        std::fs::write(&path, "{not json").unwrap();
        let s = AppliedState::load(&path).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
        assert!(dir.join("state.corrupt").is_file());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent updates must all survive: the save lock used to cover only
    /// the write, so two load-mutate-save pairs lost one mutation each time.
    #[test]
    fn concurrent_updates_do_not_lose_entries() {
        let dir = std::env::temp_dir().join(format!("wf-state-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        AppliedState::update(&path, |_| {}).unwrap();
        let mut handles = Vec::new();
        for i in 0..8 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                AppliedState::update(&p, |s| {
                    s.wallpapers
                        .entry("DP-1".into())
                        .or_default()
                        .insert(i.to_string(), format!("/w/{i}.png"));
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let state = AppliedState::load(&path).unwrap();
        let ws = state.wallpapers.get("DP-1").expect("monitor kept");
        assert_eq!(ws.len(), 8, "lost updates: {ws:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_state_is_not_rewritten() {
        let dir = std::env::temp_dir().join(format!("wf-state-idem-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let s = AppliedState::new();
        s.save(&path).unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        s.save(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_saves_do_not_interleave() {
        let dir = std::env::temp_dir().join(format!("wf-state-par-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let mut handles = Vec::new();
        for i in 0..8 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let mut s = AppliedState::new();
                s.variant = if i % 2 == 0 { "dark" } else { "light" }.into();
                s.save(&p).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Whatever won, the file must be valid JSON for the struct.
        AppliedState::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_mismatch_resets() {
        let dir = std::env::temp_dir().join(format!("wf-state-v{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        std::fs::write(&path, r#"{"version":999}"#).unwrap();
        let s = AppliedState::load(&path).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
