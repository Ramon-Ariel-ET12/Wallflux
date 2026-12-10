//! Durable record of the daemon's outcomes.
//!
//! A single JSON file at `$XDG_CACHE_HOME/wallflux/state.json` records the
//! resolved variant, the explicit light/dark override, the event sequence and
//! the last chain summary.
//!
//! It deliberately does **not** store the assignments: the wallpaper engine owns
//! them (`<wallpapers>/<monitor>.toml`), and a second copy here could only drift
//! from it.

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
    /// The resolved variant of the last published palette ("dark"/"light").
    pub variant: String,
    /// Explicit `theme set light|dark` choice; `None` = follow
    /// `[theme] variant_mode`.
    pub variant_override: Option<String>,
    pub last_pipeline: PipelineSummary,
}

/// Serialises the read-modify-write cycles of [`AppliedState::update`].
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
        wallflux_core::paths::state_path()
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

    /// Atomic write (temp file in the same directory + rename), skipped when the
    /// content is unchanged. Saves are serialised process-wide: the paint thread
    /// and the RPC threads all record state.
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

    fn path(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("wf-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.clone(), dir.join("state.json"))
    }

    #[test]
    fn roundtrip_atomic_write() {
        let (dir, path) = path("rt");
        AppliedState::update(&path, |state| {
            state.variant = "light".into();
            state.variant_override = Some("light".into());
            state.last_pipeline.seq = 7;
        })
        .unwrap();
        let back = AppliedState::load(&path).unwrap();
        assert_eq!(back.version, AppliedState::VERSION);
        assert_eq!(back.variant, "light");
        assert_eq!(back.variant_override.as_deref(), Some("light"));
        assert_eq!(back.last_pipeline.seq, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_default() {
        let s = AppliedState::load(Path::new("/nonexistent/state.json")).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
    }

    #[test]
    fn corrupt_file_is_quarantined_and_reset() {
        let (dir, path) = path("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        let s = AppliedState::load(&path).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
        assert!(dir.join("state.corrupt").is_file());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent updates must all survive: a lock that covered only the write
    /// let two load-mutate-save pairs lose one mutation each time.
    #[test]
    fn concurrent_updates_do_not_lose_entries() {
        let (dir, path) = path("upd");
        std::fs::create_dir_all(&dir).unwrap();
        let mut handles = Vec::new();
        for i in 0..8u64 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                AppliedState::update(&p, |s| {
                    s.variant = if i.is_multiple_of(2) { "dark" } else { "light" }.into();
                    // Every update must see the previous one, not a stale copy.
                    s.last_pipeline.seq += 1;
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let state = AppliedState::load(&path).unwrap();
        assert_eq!(state.last_pipeline.seq, 8, "lost updates: {state:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_state_is_not_rewritten() {
        let (dir, path) = path("idem");
        std::fs::create_dir_all(&dir).unwrap();
        AppliedState::update(&path, |_| {}).unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        AppliedState::update(&path, |_| {}).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_mismatch_resets() {
        let (dir, path) = path("version");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, r#"{"version":999}"#).unwrap();
        let s = AppliedState::load(&path).unwrap();
        assert_eq!(s.version, AppliedState::VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An old state file that still carries `wallpapers` must load (and the map
    /// is simply ignored: the engine is the source of truth for assignments).
    #[test]
    fn legacy_assignment_map_is_ignored() {
        let (dir, path) = path("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &path,
            r#"{"version":1,"variant":"light","wallpapers":{"DP-1":{"1":"/a.png"}}}"#,
        )
        .unwrap();
        let s = AppliedState::load(&path).unwrap();
        assert_eq!(s.variant, "light");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
