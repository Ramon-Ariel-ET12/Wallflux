//! The shipped templates must render.
//!
//! This is the test that keeps `assets/templates` honest: every default example
//! is compiled and rendered against a real palette, so a typo in a keyword or a
//! filter fails CI instead of a user's desktop.

use std::path::{Path, PathBuf};

use wallflux_colors::template::{apply_in, render_string};
use wallflux_colors::{Catalog, GenerateRequest, Palette, TemplateEntry};

fn assets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/templates")
}

fn palette() -> Palette {
    wallflux_colors::generate(&GenerateRequest::color("#4a7ebb")).unwrap()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wf-assets-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every file in `assets/templates` is a template: rendering it must succeed
/// and leave no unsubstituted `{{` behind.
#[test]
fn every_shipped_template_renders() {
    let dir = assets();
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    assert!(files.len() >= 15, "the default set shrank unexpectedly");
    let palette = palette();
    for path in files {
        let body = std::fs::read_to_string(&path).unwrap();
        let rendered = render_string(&palette, &body)
            .unwrap_or_else(|e| panic!("{} does not render: {e}", path.display()));
        assert!(
            !rendered.contains("{{"),
            "{} has an unsubstituted keyword",
            path.display()
        );
        assert!(
            rendered.contains('#'),
            "{} rendered without a color",
            path.display()
        );
    }
}

/// The JSON palette example must produce valid JSON with the expected keys.
#[test]
fn the_json_palette_example_is_valid_json() {
    let body = std::fs::read_to_string(assets().join("palette.json")).unwrap();
    let rendered = render_string(&palette(), &body).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&rendered).expect("palette.json must render valid JSON");
    assert_eq!(value["mode"], "dark");
    assert_eq!(value["colors"]["primary"].as_str().unwrap().len(), 7);
    assert_eq!(value["base16"].as_object().unwrap().len(), 16);
    assert!(value["wallpaper"].is_string());
}

/// The whole shipped set can be rendered through the normal entry pipeline,
/// with the user directory empty and the system directory pointing at the
/// assets: that is the documented fallback.
#[test]
fn the_shipped_set_renders_through_the_catalog() {
    let root = temp_dir("catalog");
    let entries: Vec<TemplateEntry> = [
        ("gtk3", "gtk3.css"),
        ("gtk4", "gtk4.css"),
        ("qt6ct", "qt6ct.conf"),
        ("kde", "kde.colors"),
        ("hyprland", "hyprland.conf"),
        ("waybar", "waybar.css"),
        ("kitty", "kitty.conf"),
        ("foot", "foot.ini"),
        ("alacritty", "alacritty.toml"),
        ("zellij", "zellij.kdl"),
        ("tmux", "tmux.conf"),
        ("shell", "shell.scss"),
        ("palette", "palette.json"),
        ("css_vars", "css_vars.css"),
    ]
    .into_iter()
    .map(|(name, file)| TemplateEntry {
        name: name.into(),
        input: Some(assets().join(file)),
        output: Some(root.join(format!("out/{file}"))),
        ..Default::default()
    })
    .chain(std::iter::once(TemplateEntry {
        // Include-only partial: rendered but never written.
        name: "partial".into(),
        input: Some(assets().join("css_vars.css")),
        ..Default::default()
    }))
    .collect();
    let catalog = Catalog::new(root.join("user"), vec![assets()]);
    let applied = apply_in(&entries, &catalog, &palette(), Some(&root));
    assert!(applied.all_ok(), "{}", applied.failure_summary());
    assert_eq!(applied.changed, 14);
    for (_, file) in [
        ("gtk3", "gtk3.css"),
        ("gtk4", "gtk4.css"),
        ("qt6ct", "qt6ct.conf"),
        ("kde", "kde.colors"),
        ("hyprland", "hyprland.conf"),
        ("waybar", "waybar.css"),
        ("kitty", "kitty.conf"),
        ("foot", "foot.ini"),
        ("alacritty", "alacritty.toml"),
        ("zellij", "zellij.kdl"),
        ("tmux", "tmux.conf"),
        ("shell", "shell.scss"),
        ("palette", "palette.json"),
        ("css_vars", "css_vars.css"),
    ] {
        assert!(root.join("out").join(file).is_file(), "{file} missing");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The assets are also the system defaults: seeding copies them into the user
/// directory and a later edit to the user copy wins.
#[test]
fn seeding_the_shipped_set_produces_user_templates() {
    let root = temp_dir("seed");
    let catalog = Catalog::new(root.join("user"), vec![assets()]);
    let seeded = catalog.seed(false);
    assert!(seeded.copied.len() >= 15, "{} copied", seeded.copied.len());
    let gtk3 = root.join("user/gtk3.css");
    assert!(gtk3.is_file());
    std::fs::write(&gtk3, "/* mine */").unwrap();
    let seeded_again = catalog.seed(false);
    assert_eq!(seeded_again.copied.len(), 0);
    assert!(!seeded_again.skipped.is_empty());
    assert_eq!(std::fs::read_to_string(&gtk3).unwrap(), "/* mine */");
    let _ = std::fs::remove_dir_all(&root);
}
