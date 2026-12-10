//! The template catalog: user templates, system-wide defaults, and the
//! precedence between them.
//!
//! Lookup order for an entry without an explicit `input_path`:
//!
//! ```text
//! ~/.config/wallflux/templates/<name>[.ext]
//!     ↓ if missing
//! <each $XDG_DATA_DIRS>/wallflux/templates/<name>[.ext]
//!     ↓ if missing
//! an error naming every directory that was tried
//! ```
//!
//! `seed` copies the system examples into the user directory (never
//! overwriting), and `restore` puts one default back, so a deleted or edited
//! template is always recoverable.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::template::render::TemplateError;
use crate::template::TemplateEntry;

/// Where a template file was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The entry named its own `input_path`.
    Explicit,
    /// A copy in the user's template directory.
    User,
    /// A system-wide default example.
    System,
}

impl Origin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::User => "user",
            Self::System => "system",
        }
    }
}

/// A resolved template file.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub path: PathBuf,
    pub origin: Origin,
}

/// One template file in a directory.
#[derive(Debug, Clone)]
pub struct TemplateFile {
    /// File name, e.g. `gtk3.css`.
    pub file: String,
    /// File name without its last extension, e.g. `gtk3`.
    pub name: String,
    pub path: PathBuf,
}

/// Result of seeding the user template directory.
#[derive(Debug, Default)]
pub struct Seeded {
    pub copied: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    /// Files that could not be copied (reported, never silently ignored).
    pub errors: Vec<String>,
}

/// The directories templates are looked up in.
#[derive(Debug, Clone)]
pub struct Catalog {
    user: PathBuf,
    system: Vec<PathBuf>,
}

impl Catalog {
    pub fn new(user: PathBuf, system: Vec<PathBuf>) -> Self {
        Self { user, system }
    }

    pub fn user_dir(&self) -> &Path {
        &self.user
    }

    pub fn system_dirs(&self) -> &[PathBuf] {
        &self.system
    }

    /// `dir/<name>` if it exists, else the first `<dir>/<name>.<ext>` (sorted).
    fn find_in(dir: &Path, name: &str) -> Option<PathBuf> {
        let exact = dir.join(name);
        if exact.is_file() {
            return Some(exact);
        }
        let prefix = format!("{name}.");
        let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|f| f.to_str())
                            .map(|f| f.starts_with(&prefix))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();
        candidates.sort();
        candidates.into_iter().next()
    }

    /// Resolve the source file for `entry`.
    ///
    /// An explicit `input_path` is only a first choice: when it is missing, the
    /// catalog is still consulted by name, so deleting a user template falls
    /// back to the system default instead of disabling the entry.
    pub fn resolve(&self, entry: &TemplateEntry) -> Result<Resolved, TemplateError> {
        let mut tried: Vec<String> = Vec::new();
        if let Some(input) = &entry.input {
            if input.is_file() {
                return Ok(Resolved {
                    path: input.clone(),
                    origin: Origin::Explicit,
                });
            }
            tried.push(input.display().to_string());
        }
        if let Some(path) = Self::find_in(&self.user, &entry.name) {
            return Ok(Resolved {
                path,
                origin: Origin::User,
            });
        }
        tried.push(format!("{}/{}", self.user.display(), entry.name));
        for dir in &self.system {
            if let Some(path) = Self::find_in(dir, &entry.name) {
                return Ok(Resolved {
                    path,
                    origin: Origin::System,
                });
            }
            tried.push(format!("{}/{}", dir.display(), entry.name));
        }
        Err(TemplateError::NotFound {
            name: entry.name.clone(),
            tried: tried.join(", "),
        })
    }

    /// Every template file in the system directories, first directory wins,
    /// deduplicated by file name.
    pub fn system_files(&self) -> Vec<TemplateFile> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for dir in &self.system {
            for file in files_in(dir) {
                if seen.insert(file.file.clone()) {
                    out.push(file);
                }
            }
        }
        out
    }

    /// Copy every system example into the user directory. Existing files are
    /// left alone unless `force` is set.
    pub fn seed(&self, force: bool) -> Seeded {
        let mut out = Seeded::default();
        if let Err(e) = std::fs::create_dir_all(&self.user) {
            out.errors
                .push(format!("cannot create {}: {e}", self.user.display()));
            return out;
        }
        for template in self.system_files() {
            let dest = self.user.join(&template.file);
            if dest.exists() && !force {
                out.skipped.push(dest);
                continue;
            }
            match std::fs::copy(&template.path, &dest) {
                Ok(_) => out.copied.push(dest),
                Err(e) => out.errors.push(format!("{}: {e}", dest.display())),
            }
        }
        out
    }

    /// Put one system default back into the user directory, overwriting the
    /// user's copy (the explicit "restore the default" action).
    pub fn restore(&self, name: &str) -> Result<PathBuf, TemplateError> {
        let system = self.system_files();
        let found = system
            .iter()
            .find(|file| file.file == name || file.name == name)
            .ok_or_else(|| TemplateError::NotFound {
                name: name.to_string(),
                tried: self
                    .system
                    .iter()
                    .map(|d| format!("{}/{}", d.display(), name))
                    .collect::<Vec<_>>()
                    .join(", "),
            })?;
        std::fs::create_dir_all(&self.user).map_err(|e| TemplateError::Io {
            name: found.file.clone(),
            detail: format!("cannot create {}: {e}", self.user.display()),
        })?;
        let dest = self.user.join(&found.file);
        std::fs::copy(&found.path, &dest).map_err(|e| TemplateError::Io {
            name: found.file.clone(),
            detail: format!("cannot write {}: {e}", dest.display()),
        })?;
        Ok(dest)
    }
}

/// Non-hidden files in `dir`, sorted by name.
fn files_in(dir: &Path) -> Vec<TemplateFile> {
    let mut out: Vec<TemplateFile> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .filter_map(|path| {
                    let file = path.file_name()?.to_str()?.to_string();
                    if file.starts_with('.') {
                        return None;
                    }
                    let name = Path::new(&file)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&file)
                        .to_string();
                    Some(TemplateFile { file, name, path })
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.file.cmp(&b.file));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wf-cat-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(name: &str) -> TemplateEntry {
        TemplateEntry {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn user_template_shadows_the_system_default() {
        let root = temp_dir("prec");
        let user = root.join("user");
        let system = root.join("system");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("gtk3.css"), "system").unwrap();
        let catalog = Catalog::new(user.clone(), vec![system.clone()]);

        let resolved = catalog.resolve(&entry("gtk3")).unwrap();
        assert_eq!(resolved.origin, Origin::System);
        assert_eq!(resolved.path, system.join("gtk3.css"));

        std::fs::write(user.join("gtk3.css"), "user").unwrap();
        let resolved = catalog.resolve(&entry("gtk3")).unwrap();
        assert_eq!(resolved.origin, Origin::User);
        assert_eq!(resolved.path, user.join("gtk3.css"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Deleting a user copy falls back to the system default instead of
    /// breaking the apply.
    #[test]
    fn a_deleted_user_copy_falls_back_to_the_system_default() {
        let root = temp_dir("deleted");
        let user = root.join("user");
        let system = root.join("system");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("waybar.css"), "system").unwrap();
        std::fs::write(user.join("waybar.css"), "user").unwrap();
        std::fs::remove_file(user.join("waybar.css")).unwrap();
        let catalog = Catalog::new(user, vec![system.clone()]);
        assert_eq!(
            catalog.resolve(&entry("waybar")).unwrap().path,
            system.join("waybar.css")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_explicit_input_path_wins() {
        let root = temp_dir("explicit");
        let file = root.join("mine.css");
        std::fs::write(&file, "mine").unwrap();
        let catalog = Catalog::new(root.join("user"), vec![root.join("system")]);
        let mut e = entry("anything");
        e.input = Some(file.clone());
        let resolved = catalog.resolve(&e).unwrap();
        assert_eq!(resolved.origin, Origin::Explicit);
        assert_eq!(resolved.path, file);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A missing explicit input falls back by name: a user who deletes their
    /// template (or a config written before `template init` ran) still renders
    /// the system default.
    #[test]
    fn a_missing_explicit_input_falls_back_by_name() {
        let root = temp_dir("explicit-miss");
        let system = root.join("system");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("gtk3.css"), "system").unwrap();
        let catalog = Catalog::new(root.join("user"), vec![system.clone()]);
        let mut e = entry("gtk3");
        e.input = Some(root.join("gone/gtk3.css"));
        let resolved = catalog.resolve(&e).unwrap();
        assert_eq!(resolved.origin, Origin::System);
        assert_eq!(resolved.path, system.join("gtk3.css"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nothing_found_is_an_actionable_error() {
        let root = temp_dir("missing");
        let catalog = Catalog::new(root.join("user"), vec![root.join("system")]);
        let err = catalog.resolve(&entry("ghost")).unwrap_err().to_string();
        assert!(err.contains("'ghost' not found"), "{err}");
        assert!(err.contains("user/ghost"), "{err}");
        assert!(err.contains("system/ghost"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_copies_defaults_without_overwriting() {
        let root = temp_dir("seed");
        let user = root.join("user");
        let system = root.join("system");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("gtk3.css"), "system gtk3").unwrap();
        std::fs::write(system.join("waybar.css"), "system waybar").unwrap();
        std::fs::write(system.join(".hidden"), "not a template").unwrap();
        let catalog = Catalog::new(user.clone(), vec![system]);
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("waybar.css"), "edited").unwrap();

        let seeded = catalog.seed(false);
        assert_eq!(seeded.copied.len(), 1);
        assert_eq!(seeded.skipped.len(), 1);
        assert_eq!(
            std::fs::read_to_string(user.join("gtk3.css")).unwrap(),
            "system gtk3"
        );
        assert_eq!(
            std::fs::read_to_string(user.join("waybar.css")).unwrap(),
            "edited",
            "seed must never overwrite a user template"
        );
        assert!(!user.join(".hidden").exists());

        // Restore is the explicit overwrite.
        let restored = catalog.restore("waybar").unwrap();
        assert_eq!(restored, user.join("waybar.css"));
        assert_eq!(std::fs::read_to_string(&restored).unwrap(), "system waybar");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_names_the_missing_template() {
        let root = temp_dir("restore-miss");
        let catalog = Catalog::new(root.join("user"), vec![root.join("system")]);
        let err = catalog.restore("nope").unwrap_err().to_string();
        assert!(err.contains("'nope' not found"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
