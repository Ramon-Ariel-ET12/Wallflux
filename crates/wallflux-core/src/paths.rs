//! Filesystem locations, following the XDG base directory specification.
//!
//! Every path Wallflux reads or writes is derived here, so the standard
//! locations can be overridden in one place (and tests can point the whole
//! workspace at a temporary root through the usual environment variables).

use std::path::{Path, PathBuf};

/// `$HOME`, empty when unset.
fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// One XDG directory: the environment variable when set and non-empty, else
/// `$HOME/<fallback>`.
pub fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    match std::env::var(var) {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

/// Wallflux configuration root: `$XDG_CONFIG_HOME/wallflux`.
pub fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("wallflux")
}

/// The configuration file: `$WALLFLUX_CONFIG`, else
/// `$XDG_CONFIG_HOME/wallflux/config.toml`.
pub fn config_path() -> PathBuf {
    match std::env::var("WALLFLUX_CONFIG") {
        Ok(v) if !v.trim().is_empty() => expand_home(v.trim()),
        _ => config_dir().join("config.toml"),
    }
}

/// Wallflux cache root: `$XDG_CACHE_HOME/wallflux`.
pub fn cache_dir() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join("wallflux")
}

/// Content-addressed palette cache (`<digest>.json` per generated palette).
///
/// The singular name is the historical location; keeping it means an existing
/// install has one cache directory, not a second one that nothing ever prunes.
pub fn palette_cache_dir() -> PathBuf {
    cache_dir().join("palette")
}

/// The exported palette: the JSON every consumer of the colors can read.
pub fn palette_json_path() -> PathBuf {
    cache_dir().join("palette.json")
}

/// Durable applied state (assignments summary, variant, last chain).
pub fn state_path() -> PathBuf {
    cache_dir().join("state.json")
}

/// Fixed wallpapers directory for assignments: `$XDG_CONFIG_HOME/wallflux/wallpapers`.
pub fn wallpapers_dir() -> PathBuf {
    config_dir().join("wallpapers")
}

/// The user's template directory: `$XDG_CONFIG_HOME/wallflux/templates`.
/// `$WALLFLUX_TEMPLATES_DIR` overrides it.
pub fn user_templates_dir() -> PathBuf {
    match std::env::var("WALLFLUX_TEMPLATES_DIR") {
        Ok(v) if !v.trim().is_empty() => expand_home(v.trim()),
        _ => config_dir().join("templates"),
    }
}

/// System-wide template directories, in precedence order.
///
/// `$WALLFLUX_SYSTEM_TEMPLATES_DIR` replaces the list (separated by `:`) for
/// unpackaged installs and tests; otherwise every `$XDG_DATA_DIRS` entry
/// (default `/usr/local/share:/usr/share`) contributes `<dir>/wallflux/templates`.
pub fn system_template_dirs() -> Vec<PathBuf> {
    if let Ok(v) = std::env::var("WALLFLUX_SYSTEM_TEMPLATES_DIR") {
        if !v.trim().is_empty() {
            return std::env::split_paths(&v).collect();
        }
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::env::split_paths(&data_dirs)
        .map(|dir| dir.join("wallflux/templates"))
        .collect()
}

/// Expand a leading `~/` (or a bare `~`) against `$HOME`.
pub fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return home();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(path)
}

/// Resolve a configured path: `~` is expanded, an absolute path is kept, and a
/// relative one is anchored at `base` (the directory holding `config.toml`).
pub fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text.starts_with('~') {
        return expand_home(&text);
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    base.join(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Process environment is global; these tests serialise on one lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvGuard {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(vars: &[(&str, Option<&str>)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = vars
                .iter()
                .map(|(k, _)| ((*k).to_string(), std::env::var_os(k)))
                .collect();
            for (k, v) in vars {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn xdg_locations_follow_the_environment() {
        let _env = EnvGuard::set(&[
            ("XDG_CONFIG_HOME", Some("/tmp/wf-cfg")),
            ("XDG_CACHE_HOME", Some("/tmp/wf-cache")),
            ("WALLFLUX_CONFIG", None),
            ("WALLFLUX_TEMPLATES_DIR", None),
            ("WALLFLUX_SYSTEM_TEMPLATES_DIR", None),
            ("XDG_DATA_DIRS", Some("/opt/share:/usr/share")),
        ]);
        assert_eq!(config_dir(), PathBuf::from("/tmp/wf-cfg/wallflux"));
        assert_eq!(
            config_path(),
            PathBuf::from("/tmp/wf-cfg/wallflux/config.toml")
        );
        assert_eq!(cache_dir(), PathBuf::from("/tmp/wf-cache/wallflux"));
        assert_eq!(
            palette_cache_dir(),
            PathBuf::from("/tmp/wf-cache/wallflux/palette")
        );
        assert_eq!(
            palette_json_path(),
            PathBuf::from("/tmp/wf-cache/wallflux/palette.json")
        );
        assert_eq!(
            user_templates_dir(),
            PathBuf::from("/tmp/wf-cfg/wallflux/templates")
        );
        assert_eq!(
            system_template_dirs(),
            vec![
                PathBuf::from("/opt/share/wallflux/templates"),
                PathBuf::from("/usr/share/wallflux/templates")
            ]
        );
    }

    #[test]
    fn explicit_overrides_win() {
        let _env = EnvGuard::set(&[
            ("WALLFLUX_CONFIG", Some("/tmp/alt/config.toml")),
            ("WALLFLUX_TEMPLATES_DIR", Some("/tmp/tpl")),
            (
                "WALLFLUX_SYSTEM_TEMPLATES_DIR",
                Some("/a/templates:/b/templates"),
            ),
        ]);
        assert_eq!(config_path(), PathBuf::from("/tmp/alt/config.toml"));
        assert_eq!(user_templates_dir(), PathBuf::from("/tmp/tpl"));
        assert_eq!(
            system_template_dirs(),
            vec![PathBuf::from("/a/templates"), PathBuf::from("/b/templates")]
        );
    }

    #[test]
    fn resolve_handles_tilde_absolute_and_relative() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("plain"), PathBuf::from("plain"));
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("~/waves/a.jpg")),
            PathBuf::from(&home).join("waves/a.jpg")
        );
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("/abs/a.jpg")),
            PathBuf::from("/abs/a.jpg")
        );
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("rel/a.jpg")),
            PathBuf::from("/base/rel/a.jpg")
        );
    }
}
