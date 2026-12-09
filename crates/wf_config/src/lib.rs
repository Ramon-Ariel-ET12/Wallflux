//! Wallflux unified configuration.
//!
//! Original design: a single TOML file at
//! `$WALLFLUX_CONFIG` or `~/.config/wallflux/config.toml` coordinates the three
//! engines. Engine-native configs (if any) remain authoritative for keys Wallflux
//! does not set; `effective_view` reports where each value came from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse config file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid value for {key}: {detail}")]
    Invalid { key: String, detail: String },
}

impl ConfigError {
    fn invalid(key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Invalid {
            key: key.into(),
            detail: detail.into(),
        }
    }
}

/// Workspace-switch animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    #[default]
    Slide,
    Fade,
    #[serde(alias = "cut")]
    None,
}

/// Which Material-style assignment to apply.
/// Who owns the desktop's light/dark preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VariantMode {
    /// Let a shell that manages theming (quickshell, ags, …) do it; the daemon
    /// only writes it when no such shell is running.
    #[default]
    Auto,
    /// The daemon always writes `gsettings color-scheme`.
    Daemon,
    /// Never write it (a shell or the user owns it unconditionally).
    None,
}

impl VariantMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Daemon => "daemon",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PaletteMode {
    /// Follow the color engine's recommendation (brightness-based).
    Auto,
    /// Always build the dark scheme (the default: a bright wallpaper must not
    /// turn a dark desktop light).
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DaemonSection {
    pub autostart_theme: bool,
}

impl Default for DaemonSection {
    fn default() -> Self {
        Self {
            autostart_theme: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WallpaperSection {
    /// Wallpaper directory. `None` means `$XDG_CONFIG_HOME/wallflux/wallpapers`.
    pub dir: Option<PathBuf>,
    /// Decode threads at startup. 0 = number of CPUs.
    pub preload_threads: usize,
    pub transition: TransitionKind,
    /// Switch animation length in milliseconds (50..2000).
    pub duration_ms: u64,
}

fn default_duration_ms() -> u64 {
    200
}

impl Default for WallpaperSection {
    fn default() -> Self {
        Self {
            dir: None,
            preload_threads: 0,
            transition: TransitionKind::default(),
            // `derive(Default)` would give 0 and the engine clamps that to
            // 50 ms, so a config file without the key would animate at the
            // floor instead of the documented default.
            duration_ms: default_duration_ms(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PaletteSection {
    pub mode: PaletteMode,
    /// Scheme variant name, e.g. "tonal-spot". Empty = engine default.
    pub scheme: String,
    pub contrast: f64,
    pub cache: bool,
}

impl Default for PaletteSection {
    fn default() -> Self {
        Self {
            mode: PaletteMode::Dark,
            scheme: String::new(),
            contrast: 0.0,
            cache: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ThemeSection {
    /// Ownership of the light/dark preference (see [`VariantMode`]).
    pub variant_mode: VariantMode,
    pub icons: bool,
    pub cursor: bool,
    /// Where `kdeglobals` lives, for entries with `kdeglobals = "<scheme>"`.
    /// Empty = `$XDG_CONFIG_HOME/kdeglobals`.
    pub kdeglobals: String,
    /// Where `zellij/config.kdl` lives, for entries with `zellij_select = "<theme>"`.
    /// Empty = `$XDG_CONFIG_HOME/zellij/config.kdl`.
    pub zellij_config: String,
}

impl Default for ThemeSection {
    fn default() -> Self {
        Self {
            variant_mode: VariantMode::Auto,
            icons: true,
            cursor: true,
            kdeglobals: String::new(),
            zellij_config: String::new(),
        }
    }
}

/// One `[templates.<name>]` entry: a source file, a destination, and what to do
/// around the write.
///
/// Wallflux knows nothing about the tools these files belong to — a template for
/// GTK, kitty, quickshell or anything else is just an entry here. `name` is only
/// a label (and the `{% include %}` key).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct TemplateSection {
    /// Source template; empty = `<templates_dir>/<name>` (or `<name>.<any>`).
    #[serde(deserialize_with = "optional_path")]
    pub input_path: Option<PathBuf>,
    /// Rendered destination; empty = include-only (never written).
    #[serde(deserialize_with = "optional_path")]
    pub output_path: Option<PathBuf>,
    /// Render order (lower runs first; ties by name).
    pub index: i32,
    /// Rewrite in place, keeping the inode, so a file watcher keeps its watch.
    pub in_place: bool,
    /// After writing, set `ColorScheme=<scheme>` (and `Name`) in kdeglobals.
    pub kdeglobals: Option<String>,
    /// After writing, select `theme "<name>"` in zellij's config.kdl.
    pub zellij_select: Option<String>,
    /// Shell command run before the template is rendered.
    pub pre_hook: Option<String>,
    /// Shell command run after the rendered file is written.
    pub post_hook: Option<String>,
}

/// `""` is an absent path, not a path named "".
fn optional_path<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from))
}

/// Where each value came from, for `wallflux config get`.
///
/// Filled in by [`WallfluxConfig::load`] (file keys) and [`WallfluxConfig::apply_env`]
/// (env overrides). Without it the origin column was a constant `file:<path>`
/// for every key, which is actively misleading when debugging an env override.
#[derive(Debug, Clone, Default)]
struct Provenance {
    file_keys: BTreeSet<String>,
    env_keys: BTreeSet<String>,
}

/// Root of `config.toml`. All sections are optional on disk; missing sections or
/// keys fall back to [`Default`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WallfluxConfig {
    #[serde(default)]
    pub daemon: DaemonSection,
    #[serde(default)]
    pub wallpaper: WallpaperSection,
    #[serde(default)]
    pub palette: PaletteSection,
    #[serde(default)]
    pub theme: ThemeSection,
    /// Per-template overrides and extra outputs, keyed by template name.
    #[serde(default)]
    pub templates: BTreeMap<String, TemplateSection>,
    #[serde(skip)]
    provenance: Provenance,
    /// Directory of the loaded `config.toml`; relative template paths resolve
    /// against it (relative-path compatibility semantics).
    #[serde(skip)]
    base_dir: PathBuf,
}

/// The user's template directory: `$XDG_CONFIG_HOME/wallflux/templates`.
///
/// Wallflux ships no templates of its own — this is only the conventional place
/// to keep the files an entry's `input_path` points at.
pub fn user_templates_dir() -> PathBuf {
    config_root().join("wallflux/templates")
}

/// `$HOME`, empty when unset (callers fall back to relative defaults).
fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// `$XDG_CONFIG_HOME`, else `$HOME/.config`.
pub fn config_root() -> PathBuf {
    match std::env::var("XDG_CONFIG_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".config"),
    }
}

/// Expand a leading `~/` (or a bare `~`) against `$HOME`.
/// Every configured path is expanded here, once: `[wallpaper] dir = "~/Walls"`
/// used to be taken literally, so the daemon created a `./~/Walls` directory
/// relative to its working directory and the user's assignments vanished.
pub fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return home();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(path)
}

/// Dotted keys present in a TOML document (for provenance).
fn file_keys(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(value) = text.parse::<toml::Value>() else {
        return out;
    };
    fn walk(prefix: &str, value: &toml::Value, out: &mut BTreeSet<String>) {
        if let toml::Value::Table(table) = value {
            for (key, value) in table {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                out.insert(dotted.clone());
                walk(&dotted, value, out);
            }
        }
    }
    walk("", &value, &mut out);
    out
}

impl WallfluxConfig {
    /// Standard location: `$WALLFLUX_CONFIG`, else `$XDG_CONFIG_HOME/wallflux/config.toml`.
    pub fn default_path() -> PathBuf {
        if let Ok(p) = std::env::var("WALLFLUX_CONFIG") {
            if !p.is_empty() {
                return expand_home(&p);
            }
        }
        config_root().join("wallflux/config.toml")
    }

    /// Load from `path`, or return defaults when the file does not exist.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source: e,
                })
            }
        };
        let mut cfg: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        cfg.provenance.file_keys = file_keys(&text);
        // Relative template paths resolve against the file that declared them;
        // falling back to $PWD made them depend on where the daemon happened to
        // be started from.
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                cfg.base_dir = parent.to_path_buf();
            }
        }
        cfg.normalize_paths();
        // `WALLFLUX_*` overrides apply at startup too, not only on reload: a
        // daemon started with `WALLFLUX_TRANSITION=fade` used to ignore it.
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load from the standard location.
    pub fn load_default() -> Result<Self, ConfigError> {
        Self::load(&Self::default_path())
    }

    /// Expand `~` in configured paths exactly once, so every consumer (engine,
    /// theme applier, `config get`) sees the same absolute path.
    fn normalize_paths(&mut self) {
        if let Some(dir) = self.wallpaper.dir.clone() {
            let text = dir.to_string_lossy().into_owned();
            if text.is_empty() {
                self.wallpaper.dir = None;
            } else {
                self.wallpaper.dir = Some(expand_home(&text));
            }
        }
        if !self.theme.kdeglobals.trim().is_empty() {
            self.theme.kdeglobals = self
                .resolve_against_base(Path::new(self.theme.kdeglobals.trim()))
                .to_string_lossy()
                .into_owned();
        }
        if !self.theme.zellij_config.trim().is_empty() {
            self.theme.zellij_config = self
                .resolve_against_base(Path::new(self.theme.zellij_config.trim()))
                .to_string_lossy()
                .into_owned();
        }
        let specs: Vec<(String, Option<PathBuf>, Option<PathBuf>)> = self
            .templates
            .iter()
            .map(|(n, s)| (n.clone(), s.input_path.clone(), s.output_path.clone()))
            .collect();
        for (name, input, output) in specs {
            let input = input.map(|p| self.resolve_against_base(&p));
            let output = output.map(|p| self.resolve_against_base(&p));
            let Some(spec) = self.templates.get_mut(&name) else {
                continue;
            };
            spec.input_path = input;
            spec.output_path = output;
        }
    }

    /// Absolute base for relative template paths: the directory holding the
    /// loaded `config.toml`, else the standard Wallflux config directory.
    fn base_dir(&self) -> PathBuf {
        if self.base_dir.as_os_str().is_empty() {
            config_root().join("wallflux")
        } else {
            self.base_dir.clone()
        }
    }

    fn resolve_against_base(&self, path: &Path) -> PathBuf {
        let text = path.to_string_lossy();
        if text.starts_with('~') {
            return expand_home(&text);
        }
        if path.is_absolute() {
            return path.to_path_buf();
        }
        self.base_dir().join(path)
    }

    /// Where a template's `input_path` is found when the entry leaves it empty:
    /// `$WALLFLUX_TEMPLATES`, else `~/.config/wallflux/templates`.
    pub fn templates_dir(&self) -> PathBuf {
        if let Ok(v) = std::env::var("WALLFLUX_TEMPLATES") {
            if !v.trim().is_empty() {
                return expand_home(v.trim());
            }
        }
        user_templates_dir()
    }

    /// The directory holding the loaded `config.toml` (hooks run from here).
    pub fn config_dir(&self) -> PathBuf {
        self.base_dir()
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !(-1.0..=1.0).contains(&self.palette.contrast) {
            return Err(ConfigError::invalid(
                "palette.contrast",
                format!("expected -1.0..=1.0, got {}", self.palette.contrast),
            ));
        }
        for (name, spec) in &self.templates {
            let key = format!("templates.{name}");
            if name.trim().is_empty() {
                return Err(ConfigError::invalid("templates", "empty template name"));
            }
            if spec.input_path.is_none() && !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                // An entry is either a built-in name override or an extra file;
                // a name is also a default file stem, so keep it path-safe.
                return Err(ConfigError::invalid(
                    key,
                    "template names may only contain letters, digits and _",
                ));
            }
        }
        Ok(())
    }

    /// Apply `$WALLFLUX_*` environment overrides on top of the file.
    /// Supported: `WALLFLUX_TRANSITION`, `WALLFLUX_PALETTE_MODE`,
    /// `WALLFLUX_WALLPAPER_DIR` (`WALLFLUX_CONFIG` picks the file itself).
    ///
    /// A bad value is reported, not silently ignored: `WALLFLUX_TRANSITION=cut`
    /// (a documented alias) used to be dropped on the floor.
    pub fn apply_env(&mut self) {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        if let Some(v) = env("WALLFLUX_TRANSITION") {
            let parsed = match v.trim().to_ascii_lowercase().as_str() {
                "slide" => Some(TransitionKind::Slide),
                "fade" => Some(TransitionKind::Fade),
                "none" | "cut" => Some(TransitionKind::None),
                _ => None,
            };
            match parsed {
                Some(kind) => {
                    self.wallpaper.transition = kind;
                    self.provenance
                        .env_keys
                        .insert("wallpaper.transition".into());
                }
                None => eprintln!(
                    "wallflux: ignoring WALLFLUX_TRANSITION={v:?} (expected slide|fade|cut)"
                ),
            }
        }
        if let Some(v) = env("WALLFLUX_PALETTE_MODE") {
            let parsed = match v.trim().to_ascii_lowercase().as_str() {
                "auto" => Some(PaletteMode::Auto),
                "dark" => Some(PaletteMode::Dark),
                "light" => Some(PaletteMode::Light),
                _ => None,
            };
            match parsed {
                Some(mode) => {
                    self.palette.mode = mode;
                    self.provenance.env_keys.insert("palette.mode".into());
                }
                None => eprintln!(
                    "wallflux: ignoring WALLFLUX_PALETTE_MODE={v:?} (expected auto|dark|light)"
                ),
            }
        }
        if let Some(v) = env("WALLFLUX_WALLPAPER_DIR") {
            self.wallpaper.dir = Some(expand_home(v.trim()));
            self.provenance.env_keys.insert("wallpaper.dir".into());
        }
    }

    /// Wallpaper engine dir: explicit `wallpaper.dir`, else the Wallflux
    /// default.
    pub fn wallpaper_dir(&self) -> PathBuf {
        if let Some(dir) = &self.wallpaper.dir {
            return dir.clone();
        }
        config_root().join("wallflux/wallpapers")
    }

    /// Flat `dotted.key -> (value, origin)` view for `wallflux config get`.
    /// Origin is `"env"`, `"file:<path>"`, or `"default"`.
    pub fn effective_view(&self, file: &Path) -> BTreeMap<String, (String, String)> {
        let file_label = format!("file:{}", file.display());
        let origin = |key: &str| -> String {
            if self.provenance.env_keys.contains(key) {
                "env".into()
            } else if self.provenance.file_keys.contains(key) {
                file_label.clone()
            } else {
                "default".into()
            }
        };
        let mut m = BTreeMap::new();
        let mut put = |k: &str, v: String| {
            m.insert(k.to_string(), (v, origin(k)));
        };
        put(
            "daemon.autostart_theme",
            self.daemon.autostart_theme.to_string(),
        );
        put("wallpaper.dir", self.wallpaper_dir().display().to_string());
        put(
            "wallpaper.preload_threads",
            self.wallpaper.preload_threads.to_string(),
        );
        put(
            "wallpaper.duration_ms",
            self.wallpaper.duration_ms.to_string(),
        );
        put(
            "wallpaper.transition",
            match self.wallpaper.transition {
                TransitionKind::Slide => "slide",
                TransitionKind::Fade => "fade",
                TransitionKind::None => "none",
            }
            .to_string(),
        );
        put(
            "palette.mode",
            match self.palette.mode {
                PaletteMode::Auto => "auto",
                PaletteMode::Dark => "dark",
                PaletteMode::Light => "light",
            }
            .to_string(),
        );
        put(
            "palette.scheme",
            if self.palette.scheme.is_empty() {
                "(default)".into()
            } else {
                self.palette.scheme.clone()
            },
        );
        put("palette.contrast", self.palette.contrast.to_string());
        put("palette.cache", self.palette.cache.to_string());
        put(
            "theme.variant_mode",
            self.theme.variant_mode.as_str().to_string(),
        );
        put(
            "theme.kdeglobals",
            if self.theme.kdeglobals.is_empty() {
                config_root().join("kdeglobals").display().to_string()
            } else {
                self.theme.kdeglobals.clone()
            },
        );
        put(
            "theme.zellij_config",
            if self.theme.zellij_config.is_empty() {
                config_root()
                    .join("zellij/config.kdl")
                    .display()
                    .to_string()
            } else {
                self.theme.zellij_config.clone()
            },
        );
        put("theme.icons", self.theme.icons.to_string());
        put("theme.cursor", self.theme.cursor.to_string());
        put(
            "theme.templates_dir",
            self.templates_dir().display().to_string(),
        );
        for (name, spec) in &self.templates {
            let path = |p: &Option<PathBuf>| {
                p.as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(default)".into())
            };
            let key = format!("templates.{name}");
            put(&format!("{key}.input_path"), path(&spec.input_path));
            put(&format!("{key}.output_path"), path(&spec.output_path));
            put(&format!("{key}.index"), spec.index.to_string());
            put(&format!("{key}.in_place"), spec.in_place.to_string());
            put(
                &format!("{key}.kdeglobals"),
                spec.kdeglobals.clone().unwrap_or_default(),
            );
            put(
                &format!("{key}.zellij_select"),
                spec.zellij_select.clone().unwrap_or_default(),
            );
            put(
                &format!("{key}.pre_hook"),
                spec.pre_hook.clone().unwrap_or_default(),
            );
            put(
                &format!("{key}.post_hook"),
                spec.post_hook.clone().unwrap_or_default(),
            );
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let cfg = WallfluxConfig::load(Path::new("/nonexistent/wallflux.toml")).unwrap();
        assert!(cfg.palette.cache);
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Slide);
    }

    /// A white wallpaper must not turn a dark desktop light: the default palette
    /// mode is dark and the light/dark switch is opt-in.
    #[test]
    fn defaults_keep_the_desktop_dark() {
        let cfg = WallfluxConfig::default();
        assert_eq!(cfg.palette.mode, PaletteMode::Dark);
        assert_eq!(cfg.theme.variant_mode, VariantMode::Auto);
    }

    /// The variant is owned by the shell when one is running; the config only
    /// overrides that explicitly.
    #[test]
    fn variant_ownership_defaults_to_auto() {
        assert_eq!(
            WallfluxConfig::default().theme.variant_mode,
            VariantMode::Auto
        );
        let cfg: WallfluxConfig = toml::from_str("[theme]\nvariant_mode = \"daemon\"\n").unwrap();
        assert_eq!(cfg.theme.variant_mode, VariantMode::Daemon);
        let cfg: WallfluxConfig = toml::from_str("[theme]\nvariant_mode = \"none\"\n").unwrap();
        assert_eq!(cfg.theme.variant_mode, VariantMode::None);
    }

    /// The removed `autovariant` key must not break an old config file: unknown
    /// keys are ignored, and `variant_mode` is the one source of truth.
    #[test]
    fn legacy_keys_are_ignored() {
        let cfg: WallfluxConfig = toml::from_str(
            "[palette]\nmode = \"auto\"\n[theme]\nautovariant = true\nautocolor = false\n",
        )
        .unwrap();
        assert_eq!(cfg.palette.mode, PaletteMode::Auto);
        assert_eq!(cfg.theme.variant_mode, VariantMode::Auto);
    }

    #[test]
    fn startup_applies_env_overrides() {
        let dir = std::env::temp_dir().join(format!("wf-cfg-env-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(&path, "[wallpaper]\ntransition = \"cut\"\n").unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("WALLFLUX_TRANSITION");
        std::env::set_var("WALLFLUX_TRANSITION", "fade");
        let cfg = WallfluxConfig::load(&path).unwrap();
        match previous {
            Some(v) => std::env::set_var("WALLFLUX_TRANSITION", v),
            None => std::env::remove_var("WALLFLUX_TRANSITION"),
        }
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Fade);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contrast_out_of_range_rejected() {
        let cfg: WallfluxConfig = toml::from_str("[palette]\ncontrast = 2.0\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    /// Process env is shared with every other test in this binary.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn env_overrides_transition() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("WALLFLUX_TRANSITION");
        std::env::set_var("WALLFLUX_TRANSITION", "fade");
        let mut cfg = WallfluxConfig::default();
        cfg.apply_env();
        match previous {
            Some(v) => std::env::set_var("WALLFLUX_TRANSITION", v),
            None => std::env::remove_var("WALLFLUX_TRANSITION"),
        }
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Fade);
    }

    /// Sections are `#[serde(default)]`: a section present with only one key
    /// must still get the documented defaults for the others (this is the bug
    /// class that once made `duration_ms` 0 instead of 200).
    #[test]
    fn partial_sections_keep_documented_defaults() {
        let cfg: WallfluxConfig = toml::from_str("[daemon]\n[theme]\nicons = false\n").unwrap();
        assert!(cfg.daemon.autostart_theme);
        assert!(!cfg.theme.icons);
        assert!(cfg.theme.cursor);
        assert_eq!(cfg.wallpaper.duration_ms, default_duration_ms());
        assert!(toml::from_str::<WallfluxConfig>("").unwrap().palette.cache);
    }

    /// `~/` in a configured path is expanded once, at load time.
    #[test]
    fn config_paths_expand_home() {
        let dir = std::env::temp_dir().join(format!("wf-cfg-tilde-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[wallpaper]\ndir = \"~/Walls\"\n[theme]\nkdeglobals = \"~/kdeglobals\"\n",
        )
        .unwrap();
        let cfg = WallfluxConfig::load(&path).unwrap();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            cfg.wallpaper_dir(),
            std::path::PathBuf::from(&home).join("Walls")
        );
        assert_eq!(cfg.theme.kdeglobals, format!("{home}/kdeglobals"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `config get` must report where a value came from: env, file or default.
    #[test]
    fn effective_view_reports_real_origins() {
        let dir = std::env::temp_dir().join(format!("wf-cfg-origin-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(&path, "[palette]\nmode = \"light\"\n").unwrap();
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("WALLFLUX_TRANSITION");
        std::env::set_var("WALLFLUX_TRANSITION", "cut");
        let cfg = WallfluxConfig::load(&path).unwrap();
        match previous {
            Some(v) => std::env::set_var("WALLFLUX_TRANSITION", v),
            None => std::env::remove_var("WALLFLUX_TRANSITION"),
        }
        let view = cfg.effective_view(&path);
        let file_origin = format!("file:{}", path.display());
        assert_eq!(view["palette.mode"].1, file_origin);
        assert_eq!(view["wallpaper.transition"].1, "env");
        assert_eq!(view["wallpaper.transition"].0, "none", "cut alias");
        assert_eq!(view["wallpaper.duration_ms"].1, "default");
        assert_eq!(view["theme.kdeglobals"].1, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `WALLFLUX_TRANSITION=cut` is a documented alias and must not be dropped.
    #[test]
    fn env_cut_alias_is_honoured() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os("WALLFLUX_TRANSITION");
        std::env::set_var("WALLFLUX_TRANSITION", "cut");
        let mut cfg = WallfluxConfig::default();
        cfg.apply_env();
        match previous {
            Some(v) => std::env::set_var("WALLFLUX_TRANSITION", v),
            None => std::env::remove_var("WALLFLUX_TRANSITION"),
        }
        assert_eq!(cfg.wallpaper.transition, TransitionKind::None);
    }

    /// `XDG_CONFIG_HOME` is honoured, like every other crate already does for
    /// its own XDG directory.
    #[test]
    fn xdg_config_home_picks_the_default_locations() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = (
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::var_os("WALLFLUX_CONFIG"),
            std::env::var_os("WALLFLUX_WALLPAPER_DIR"),
        );
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/wf-xdg-test");
        std::env::remove_var("WALLFLUX_CONFIG");
        std::env::remove_var("WALLFLUX_WALLPAPER_DIR");
        let path = WallfluxConfig::default_path();
        let dir = WallfluxConfig::default().wallpaper_dir();
        match &saved.0 {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        for (k, v) in [
            ("WALLFLUX_CONFIG", &saved.1),
            ("WALLFLUX_WALLPAPER_DIR", &saved.2),
        ] {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert_eq!(
            path,
            std::path::PathBuf::from("/tmp/wf-xdg-test/wallflux/config.toml")
        );
        // With no explicit directory, the documented Wallflux default is used.
        assert!(dir.ends_with("wallflux/wallpapers"), "{}", dir.display());
    }

    /// Relative template paths resolve against the config file's directory, and
    /// `~` still expands (relative-path compatibility semantics).
    #[test]
    fn template_paths_resolve_against_the_config_dir() {
        let dir = std::env::temp_dir().join(format!("wf-cfg-tpl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[templates.gtk3]\ninput_path = \"mine/gtk3.css\"\n\
             [templates.waybar]\ninput_path = \"~/wb.css\"\noutput_path = \"/tmp/wb.css\"\nindex = 2\n\
             in_place = true\n",
        )
        .unwrap();
        let cfg = WallfluxConfig::load(&path).unwrap();
        let gtk3 = &cfg.templates["gtk3"];
        assert_eq!(
            gtk3.input_path.as_deref(),
            Some(dir.join("mine/gtk3.css").as_path())
        );
        assert_eq!(gtk3.output_path, None);
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            cfg.templates["waybar"].input_path,
            Some(PathBuf::from(&home).join("wb.css"))
        );
        assert_eq!(cfg.templates["waybar"].index, 2);
        assert!(cfg.templates["waybar"].in_place);
        // A relative `theme.kdeglobals` resolves against the same directory.
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `config get templates` must show the entry, its paths and its origin.
    #[test]
    fn template_entries_appear_in_the_effective_view() {
        let dir = std::env::temp_dir().join(format!("wf-cfg-tplview-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[templates.waybar]\ninput_path = \"wb.css\"\noutput_path = \"out.css\"\npost_hook = \"true\"\n",
        )
        .unwrap();
        let cfg = WallfluxConfig::load(&path).unwrap();
        let view = cfg.effective_view(&path);
        let origin = format!("file:{}", path.display());
        assert_eq!(view["templates.waybar.input_path"].1, origin);
        assert_eq!(
            view["templates.waybar.input_path"].0,
            dir.join("wb.css").display().to_string()
        );
        assert_eq!(view["templates.waybar.post_hook"].0, "true");
        assert_eq!(view["templates.waybar.in_place"].0, "false");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name is also a default file stem, so a path-like one is refused unless
    /// the entry names its own input file.
    #[test]
    fn path_like_template_names_need_an_explicit_input() {
        let cfg: WallfluxConfig =
            toml::from_str("[templates.\"../evil\"]\ninput_path = \"/tmp/x.css\"\n").unwrap();
        assert!(cfg.validate().is_ok(), "explicit input_path is fine");
        let cfg: WallfluxConfig =
            toml::from_str("[templates.\"../evil\"]\noutput_path = \"/tmp/x\"\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn effective_view_covers_all_keys() {
        let cfg = WallfluxConfig::default();
        let view = cfg.effective_view(Path::new("/tmp/x.toml"));
        for key in [
            "wallpaper.transition",
            "palette.mode",
            "theme.icons",
            "theme.cursor",
            "theme.kdeglobals",
            "theme.zellij_config",
            "wallpaper.duration_ms",
        ] {
            assert!(view.contains_key(key), "missing {key}");
        }
    }
}
