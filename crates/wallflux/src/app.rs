//! Configuration → engine glue.
//!
//! These are the only functions that know both engines' types. Keeping them
//! here (instead of in either engine) is what keeps the engines independent.

use std::path::{Path, PathBuf};

use wallflux_colors::{
    Applied, Catalog, ColorError, Component, GenerateRequest, Palette, RequestedMode, Seeded,
    Source, TemplateEntry,
};
use wallflux_core::{paths, Config, VariantMode};

/// Template lookup for a configuration (user directory, then system defaults).
pub fn catalog(config: &Config) -> Catalog {
    Catalog::new(config.templates_dir(), config.system_template_dirs())
}

/// `[templates.<name>]` → renderer entries.
pub fn template_entries(config: &Config) -> Vec<TemplateEntry> {
    config
        .templates
        .iter()
        .map(|(name, spec)| TemplateEntry {
            name: name.clone(),
            input: spec.input_path.clone(),
            output: spec.output_path.clone(),
            index: spec.index,
            in_place: spec.in_place,
            pre_hook: spec.pre_hook.clone().filter(|s| !s.trim().is_empty()),
            post_hook: spec.post_hook.clone().filter(|s| !s.trim().is_empty()),
        })
        .collect()
}

/// The configured variant mode as the color engine's request.
pub fn variant_mode(config: &Config) -> RequestedMode {
    match config.theme.variant_mode {
        VariantMode::Auto => RequestedMode::Auto,
        VariantMode::Dark => RequestedMode::Dark,
        VariantMode::Light => RequestedMode::Light,
    }
}

/// Generate a palette using the configured scheme, contrast and cache policy.
/// `cache` overrides `[palette] cache` for one call.
pub fn generate(
    config: &Config,
    source: Source,
    mode: RequestedMode,
    cache: Option<bool>,
) -> Result<Palette, ColorError> {
    let use_cache = cache.unwrap_or(config.palette.cache);
    wallflux_colors::generate(&GenerateRequest {
        source,
        mode,
        variant: config.palette.scheme.clone(),
        contrast: config.palette.contrast,
        cache_dir: use_cache.then(paths::palette_cache_dir),
    })
}

/// Render every configured template from an existing palette.
pub fn render(config: &Config, palette: &Palette) -> Applied {
    wallflux_colors::apply_in(
        &template_entries(config),
        &catalog(config),
        palette,
        Some(&config.config_dir()),
    )
}

/// Result of publishing a palette: the JSON export plus the rendered files.
#[derive(Debug, Clone, Default)]
pub struct Published {
    pub json: PathBuf,
    pub components: Vec<Component>,
    pub outputs: Vec<PathBuf>,
}

impl Published {
    pub fn all_ok(&self) -> bool {
        self.components.iter().all(|c| c.ok)
    }

    pub fn failure_summary(&self) -> String {
        self.components
            .iter()
            .filter(|c| !c.ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Export the palette JSON (the standard output, always written) and render the
/// configured templates.
pub fn publish(config: &Config, palette: &Palette) -> Published {
    publish_to(&paths::palette_json_path(), config, palette)
}

/// [`publish`] with an explicit JSON destination (used by tests and by callers
/// that keep their own palette document).
pub fn publish_to(json: &Path, config: &Config, palette: &Palette) -> Published {
    let json = json.to_path_buf();
    let mut components = Vec::new();
    match palette.export(&json) {
        Ok(_) => components.push(Component {
            name: "palette-json".into(),
            ok: true,
            detail: json.display().to_string(),
        }),
        Err(e) => components.push(Component {
            name: "palette-json".into(),
            ok: false,
            detail: format!("{}: {e}", json.display()),
        }),
    }
    let applied = render(config, palette);
    components.extend(applied.components);
    Published {
        json,
        components,
        outputs: applied.outputs,
    }
}

/// Read a palette back from an exported JSON file.
pub fn read_palette(path: &Path) -> Result<Palette, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read palette {}: {e}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("cannot parse palette {}: {e}", path.display()))?;
    Palette::from_json(&value).map_err(|e| e.to_string())
}

/// First-run convenience: when the user template directory does not exist yet,
/// copy the system examples into it. Existing files are never touched.
///
/// Returns the seed report when it ran (the application logs it).
pub fn seed_user_templates(config: &Config) -> Option<Seeded> {
    if config.templates_dir().exists() {
        return None;
    }
    Some(catalog(config).seed(false))
}

/// Wallpapers directory from the configuration (creating it if needed).
pub fn wallpapers_dir(config: &Config) -> std::io::Result<PathBuf> {
    let dir = config.wallpapers_dir();
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sandbox tests point the system template directories at their own
    /// fixture; process env is serialised by this lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn sandbox(tag: &str) -> (PathBuf, Config, std::sync::MutexGuard<'static, ()>) {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("wf-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("system")).unwrap();
        std::fs::write(
            root.join("system/hero.css"),
            "bg {{ colors.background.hex }}",
        )
        .unwrap();
        std::env::set_var("WALLFLUX_SYSTEM_TEMPLATES_DIR", root.join("system"));
        std::env::remove_var("WALLFLUX_TEMPLATES_DIR");
        let mut config = Config::default();
        config.theme.templates_dir = Some(root.join("config/templates"));
        config.templates.insert(
            "hero".into(),
            wallflux_core::TemplateSection {
                output_path: Some(root.join("out/hero.css")),
                ..Default::default()
            },
        );
        (root, config, lock)
    }

    fn finish(root: &Path) {
        std::env::remove_var("WALLFLUX_SYSTEM_TEMPLATES_DIR");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn entries_and_catalog_come_from_the_config() {
        let (root, config, _guard) = sandbox("catalog");
        let entries = template_entries(&config);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hero");
        assert_eq!(entries[0].input, None);
        let catalog = catalog(&config);
        assert_eq!(catalog.user_dir(), root.join("config/templates"));
        finish(&root);
    }

    #[test]
    fn publish_exports_json_and_renders_templates() {
        let (root, config, _guard) = sandbox("publish");
        let palette = generate(
            &config,
            Source::Color("#4a7ebb".into()),
            RequestedMode::Dark,
            Some(false),
        )
        .unwrap();
        assert_eq!(
            palette.origin,
            wallflux_colors::Origin::Color("#4a7ebb".into())
        );
        let json = root.join("cache/palette.json");
        let published = publish_to(&json, &config, &palette);
        assert!(published.all_ok(), "{:?}", published.components);
        assert_eq!(published.json, json);
        assert!(published.json.is_file());
        let rendered = std::fs::read_to_string(root.join("out/hero.css")).unwrap();
        assert!(rendered.starts_with("bg #"), "{rendered}");
        let back = read_palette(&published.json).unwrap();
        assert_eq!(back.source, palette.source);
        finish(&root);
    }

    #[test]
    fn seeding_only_runs_when_the_user_directory_is_absent() {
        let (root, config, _guard) = sandbox("seed");
        let first = seed_user_templates(&config).expect("seeded on first run");
        assert_eq!(first.copied.len(), 1);
        assert!(config.templates_dir().join("hero.css").is_file());
        assert!(
            seed_user_templates(&config).is_none(),
            "second run is a no-op"
        );
        finish(&root);
    }
}
