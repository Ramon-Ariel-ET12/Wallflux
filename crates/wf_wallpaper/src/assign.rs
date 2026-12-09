//! Per-monitor × per-workspace wallpaper assignments.
//!
//! Original format: one TOML file per monitor, `<dir>/<monitor>.toml`:
//!
//! ```toml
//! [workspaces]
//! "1" = "/home/u/walls/a.jpg"
//! "3" = "/home/u/walls/b.png"
//! ```
//!
//! Keys are workspace ids as strings (Hyprland ids are integers, including
//! negatives for special workspaces). Writes are atomic (tmp + rename).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AssignError {
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid monitor name '{0}'")]
    InvalidMonitor(String),
}

/// A monitor name becomes a file name (`<monitor>.toml`), so it must not be
/// able to escape the assignments directory.
fn valid_monitor(monitor: &str) -> bool {
    !monitor.is_empty() && monitor != "." && monitor != ".." && !monitor.contains(['/', '\\', '\0'])
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MonitorFile {
    #[serde(default)]
    workspaces: BTreeMap<String, String>,
}

/// In-memory assignments backed by `<dir>/<monitor>.toml` files.
#[derive(Debug, Default)]
pub struct Assignments {
    dir: PathBuf,
    maps: HashMap<String, BTreeMap<String, String>>,
}

impl Assignments {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Load every `*.toml` in `dir`. A missing dir loads empty.
    ///
    /// One unreadable or malformed monitor file is skipped with a warning: a
    /// hand-edited `<monitor>.toml` used to abort `Engine::open`, which meant the
    /// daemon refused to start (no degraded mode, no diagnostic beyond one line).
    pub fn load(dir: &Path) -> Result<Self, AssignError> {
        let mut maps = HashMap::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    dir: dir.to_path_buf(),
                    maps,
                })
            }
            Err(e) => {
                return Err(AssignError::Io {
                    path: dir.to_path_buf(),
                    source: e,
                })
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let name = match path.file_stem().and_then(|s| s.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            if name == "wallflux" {
                continue; // reserved for future engine metadata
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(source) => {
                    eprintln!(
                        "wallflux: skipping assignments {}: {source}",
                        path.display()
                    );
                    continue;
                }
            };
            let file: MonitorFile = match toml::from_str(&text) {
                Ok(f) => f,
                Err(source) => {
                    eprintln!(
                        "wallflux: skipping assignments {}: {source}",
                        path.display()
                    );
                    continue;
                }
            };
            maps.insert(name, file.workspaces);
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            maps,
        })
    }

    pub fn monitors(&self) -> Vec<String> {
        let mut out: Vec<String> = self.maps.keys().cloned().collect();
        out.sort();
        out
    }

    pub fn get(&self, monitor: &str, workspace: &str) -> Option<&str> {
        self.maps
            .get(monitor)
            .and_then(|m| m.get(workspace))
            .map(String::as_str)
    }

    pub fn workspaces_for(&self, monitor: &str) -> BTreeMap<String, String> {
        self.maps.get(monitor).cloned().unwrap_or_default()
    }

    /// Assign and persist immediately.
    pub fn set(&mut self, monitor: &str, workspace: &str, path: &str) -> Result<(), AssignError> {
        if !valid_monitor(monitor) {
            return Err(AssignError::InvalidMonitor(monitor.to_string()));
        }
        self.maps
            .entry(monitor.to_string())
            .or_default()
            .insert(workspace.to_string(), path.to_string());
        self.persist(monitor)
    }

    pub fn remove(&mut self, monitor: &str, workspace: &str) -> Result<bool, AssignError> {
        let removed = self
            .maps
            .get_mut(monitor)
            .map(|m| m.remove(workspace).is_some())
            .unwrap_or(false);
        if removed {
            self.persist(monitor)?;
        }
        Ok(removed)
    }

    fn file_path(&self, monitor: &str) -> PathBuf {
        self.dir.join(format!("{monitor}.toml"))
    }

    fn persist(&self, monitor: &str) -> Result<(), AssignError> {
        std::fs::create_dir_all(&self.dir).map_err(|source| AssignError::Io {
            path: self.dir.clone(),
            source,
        })?;
        let file = MonitorFile {
            workspaces: self.maps.get(monitor).cloned().unwrap_or_default(),
        };
        let text = toml::to_string_pretty(&file).map_err(|source| AssignError::Io {
            path: self.file_path(monitor),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, source.to_string()),
        })?;
        let path = self.file_path(monitor);
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, text).map_err(|source| AssignError::Io {
            path: path.clone(),
            source,
        })?;
        std::fs::rename(&tmp, &path).map_err(|source| AssignError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("wf-assign-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn set_get_roundtrip() {
        let dir = tmpdir("rt");
        let mut a = Assignments::load(&dir).unwrap();
        a.set("DP-1", "1", "/img/a.jpg").unwrap();
        assert_eq!(a.get("DP-1", "1"), Some("/img/a.jpg"));
        let b = Assignments::load(&dir).unwrap();
        assert_eq!(b.get("DP-1", "1"), Some("/img/a.jpg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn monitors_sorted() {
        let dir = tmpdir("mon");
        let mut a = Assignments::load(&dir).unwrap();
        a.set("HDMI-1", "1", "/x").unwrap();
        a.set("DP-1", "2", "/y").unwrap();
        assert_eq!(a.monitors(), vec!["DP-1", "HDMI-1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_persists() {
        let dir = tmpdir("rm");
        let mut a = Assignments::load(&dir).unwrap();
        a.set("DP-1", "1", "/img/a.jpg").unwrap();
        assert!(a.remove("DP-1", "1").unwrap());
        assert!(!a.remove("DP-1", "1").unwrap());
        assert_eq!(Assignments::load(&dir).unwrap().get("DP-1", "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hand-edited monitor file must not stop the daemon from loading the
    /// others: the engine used to fail `Engine::open` and exit.
    #[test]
    fn malformed_monitor_file_is_skipped() {
        let dir = tmpdir("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = Assignments::load(&dir).unwrap();
        a.set("DP-1", "1", "/ok.jpg").unwrap();
        std::fs::write(dir.join("HDMI-A-1.toml"), "[workspaces\nbroken").unwrap();
        let loaded = Assignments::load(&dir).unwrap();
        assert_eq!(loaded.get("DP-1", "1"), Some("/ok.jpg"));
        assert_eq!(loaded.get("HDMI-A-1", "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The monitor name is a file name: it must not escape the directory.
    #[test]
    fn monitor_names_cannot_escape_the_directory() {
        let dir = tmpdir("trav");
        let mut a = Assignments::load(&dir).unwrap();
        for bad in ["../x", "a/b", "..", "", "a\\b"] {
            assert!(a.set(bad, "1", "/img/a.jpg").is_err(), "{bad:?}");
        }
        assert!(a.set("DP-1", "1", "/img/a.jpg").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
