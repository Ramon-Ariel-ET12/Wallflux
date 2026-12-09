//! System theme application behind an injectable [`Runner`].
//!
//! Original design. [`Applier`] installs rendered files into toolkit locations
//! and flips the system light/dark preference. Every external command goes
//! through [`Runner`], so tests use [`RecordingRunner`] and never touch the
//! session. Components report per-component results; a failing component never
//! blocks the others.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::render::{self, Prepared, TemplateSet, TemplateSpec};
use wf_color::GeneratedPalette;

/// Hooks are user commands; a wedged one must not block the theme apply.
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub ok: bool,
    pub detail: String,
}

/// Runs external commands. Implemented by [`RealRunner`] and [`RecordingRunner`].
pub trait Runner: Send + Sync {
    fn run(&self, argv: &[&str]) -> CommandOutcome;

    /// Same as [`Runner::run`], but the command is killed after `timeout`.
    ///
    /// The default implementation ignores the timeout so a test double keeps
    /// recording instead of spawning processes.
    fn run_timeout(&self, argv: &[&str], timeout: Duration) -> CommandOutcome {
        let _ = timeout;
        self.run(argv)
    }

    /// [`Runner::run_timeout`] with an explicit working directory.
    fn run_timeout_in(
        &self,
        argv: &[&str],
        timeout: Duration,
        cwd: Option<&Path>,
    ) -> CommandOutcome {
        let _ = cwd;
        self.run_timeout(argv, timeout)
    }
}

/// Production runner: spawns real processes, captures failure text.
#[derive(Debug, Default)]
pub struct RealRunner;

impl Runner for RealRunner {
    fn run(&self, argv: &[&str]) -> CommandOutcome {
        if argv.is_empty() {
            return CommandOutcome {
                ok: false,
                detail: "empty argv".into(),
            };
        }
        match std::process::Command::new(argv[0])
            .args(&argv[1..])
            .output()
        {
            Ok(out) if out.status.success() => CommandOutcome {
                ok: true,
                detail: String::from_utf8_lossy(&out.stdout).into_owned(),
            },
            Ok(out) => CommandOutcome {
                ok: false,
                detail: format!(
                    "exit {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            },
            Err(e) => CommandOutcome {
                ok: false,
                detail: format!("cannot run {}: {e}", argv[0]),
            },
        }
    }

    fn run_timeout(&self, argv: &[&str], timeout: Duration) -> CommandOutcome {
        self.run_timeout_in(argv, timeout, None)
    }

    fn run_timeout_in(
        &self,
        argv: &[&str],
        timeout: Duration,
        cwd: Option<&Path>,
    ) -> CommandOutcome {
        if argv.is_empty() {
            return CommandOutcome {
                ok: false,
                detail: "empty argv".into(),
            };
        }
        let mut command = std::process::Command::new(argv[0]);
        command
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(dir) = cwd.filter(|d| d.is_dir()) {
            command.current_dir(dir);
        }
        // Own process group: killing on timeout must take the whole tree, not
        // just `sh` (a `cmd &` grandchild used to survive).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                return CommandOutcome {
                    ok: false,
                    detail: format!("cannot run {}: {e}", argv[0]),
                }
            }
        };
        // Drain both pipes on their own threads: a hook writing more than a pipe
        // buffer used to block until the timeout, which looked like a hung hook.
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let deadline = Instant::now() + timeout;
        let mut pause = Duration::from_millis(1);
        let timed_out = loop {
            match child.try_wait() {
                Ok(Some(_)) => break false,
                Ok(None) if Instant::now() >= deadline => {
                    kill_group(&mut child);
                    break true;
                }
                Ok(None) => {
                    std::thread::sleep(pause);
                    // Short commands must not pay 20 ms per poll; long ones must
                    // not spin.
                    pause = (pause * 2).min(Duration::from_millis(20));
                }
                Err(e) => {
                    kill_group(&mut child);
                    return CommandOutcome {
                        ok: false,
                        detail: format!("cannot wait for {}: {e}", argv[0]),
                    };
                }
            }
        };
        let status = child.wait().ok();
        let out = stdout
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        let err = stderr
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        let out = String::from_utf8_lossy(&out).into_owned();
        let err = String::from_utf8_lossy(&err).trim().to_string();
        if timed_out {
            return CommandOutcome {
                ok: false,
                detail: format!("{} timed out after {}s", argv[0], timeout.as_secs()),
            };
        }
        match status {
            Some(status) if status.success() => CommandOutcome {
                ok: true,
                detail: out,
            },
            Some(status) => CommandOutcome {
                ok: false,
                detail: format!("exit {status}: {err}"),
            },
            None => CommandOutcome {
                ok: false,
                detail: format!("cannot read the exit status of {}: {err}", argv[0]),
            },
        }
    }
}

/// Read a child pipe to EOF on its own thread.
fn drain<R: std::io::Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Kill a timed-out child's whole process group, then reap it.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // The group id is the child's pid (see `process_group(0)` above).
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Test double: records argv, answers scripted outcomes.
#[derive(Debug, Default)]
pub struct RecordingRunner {
    pub calls: std::sync::Mutex<Vec<Vec<String>>>,
    pub fail_prefix: std::sync::Mutex<Vec<String>>,
}

#[cfg(test)]
impl RecordingRunner {
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
impl Runner for RecordingRunner {
    fn run(&self, argv: &[&str]) -> CommandOutcome {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(argv.iter().map(|s| s.to_string()).collect());
        let fail = self
            .fail_prefix
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|p| argv.first().map(|a| a == p).unwrap_or(false));
        CommandOutcome {
            ok: !fail,
            detail: if fail {
                "scripted failure".into()
            } else {
                String::new()
            },
        }
    }
}

/// Everything the apply needs that the configuration decides.
///
/// There is deliberately **no** list of known theme targets here: which files
/// are produced, where they go and what happens after the write is declared by
/// `[templates.<name>]` entries in `config.toml`. The applier only performs
/// those entries plus the two settings a theme file cannot express (the
/// light/dark preference and an icon/cursor command).
#[derive(Debug, Clone)]
pub struct ThemeSettings {
    /// The `[templates.<name>]` entries, in configuration order.
    pub templates: Vec<TemplateSpec>,
    /// Optional explicit theme names (env `WALLFLUX_ICON_THEME` /
    /// `WALLFLUX_CURSOR_THEME`); without them the components report "skipped".
    pub icon_theme: Option<String>,
    pub cursor_theme: Option<String>,
    pub cursor_size: String,
    /// Whether this apply may write the desktop's light/dark preference.
    /// A shell that manages theming (quickshell, ags, …) owns it; the daemon is
    /// the fallback for setups without one. `None` means "always".
    pub variant_owner: Option<&'static str>,
    /// Where `kdeglobals` lives, for entries that ask for the merge.
    pub kdeglobals: Option<PathBuf>,
    /// Where `zellij/config.kdl` lives, for entries that ask to be selected.
    pub zellij_config: Option<PathBuf>,
    /// Working directory for hooks (the directory holding `config.toml`).
    pub hooks_cwd: Option<PathBuf>,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            templates: Vec::new(),
            icon_theme: std::env::var("WALLFLUX_ICON_THEME")
                .ok()
                .filter(|s| !s.is_empty()),
            cursor_theme: std::env::var("WALLFLUX_CURSOR_THEME")
                .ok()
                .filter(|s| !s.is_empty()),
            cursor_size: "24".into(),
            variant_owner: None,
            // Deliberately unset: a bare `ThemeSettings::default()` must not
            // read from (or write to) a live `$HOME`. The daemon fills these in.
            kdeglobals: None,
            zellij_config: None,
            hooks_cwd: None,
        }
    }
}

impl ThemeSettings {
    pub fn template_set(&self) -> TemplateSet {
        TemplateSet {
            specs: self.templates.clone(),
        }
    }
}

/// Accumulated side effects of rendering the template set.
#[derive(Debug, Default)]
struct RenderOutcome {
    outputs: Vec<PathBuf>,
    /// Templates that could not render at all (their outputs are missing).
    failures: Vec<String>,
    /// Problems that did not stop the output (bad override, skipped extra).
    warnings: Vec<String>,
    /// Hooks that exited non-zero; reported, never fatal.
    hook_failures: Vec<String>,
}

/// How one template appears in `wallflux template list`.
#[derive(Debug, Clone)]
pub struct TemplateListEntry {
    pub name: String,
    pub input: PathBuf,
    /// Human-readable destination(s), `"; "`-joined.
    pub destination: String,
    pub pre_hook: Option<String>,
    pub post_hook: Option<String>,
    /// Why it cannot render (missing file, bad output_path, ...).
    pub error: Option<String>,
}

/// Light or dark system variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Dark,
    Light,
}

impl Variant {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn gsettings_value(&self) -> &'static str {
        match self {
            Self::Dark => "prefer-dark",
            Self::Light => "prefer-light",
        }
    }
}

/// One component's result.
#[derive(Debug, Clone)]
pub struct ComponentResult {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// Full application report.
#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub components: Vec<ComponentResult>,
    pub outputs: Vec<PathBuf>,
}

impl ApplyReport {
    pub fn all_ok(&self) -> bool {
        self.components.iter().all(|c| c.ok)
    }
}

fn debug_log(msg: &str) {
    if std::env::var_os("WALLFLUX_DEBUG").is_some() {
        eprintln!("wallflux: {msg}");
    }
}

/// Command values this applier last wrote successfully.
///
/// Theme application runs on every workspace switch. The file writes were
/// already skipped when the content matched (so a repeat apply touched
/// nothing), but `gsettings set color-scheme`, `gsettings set icon-theme` and
/// `hyprctl setcursor` were forked every time even for identical values.
#[derive(Debug, Default)]
struct AppliedCommands {
    variant: Option<String>,
    icons: Option<String>,
    cursor: Option<(String, String)>,
}

pub struct Applier {
    settings: ThemeSettings,
    runner: std::sync::Arc<dyn Runner>,
    commands: std::sync::Mutex<AppliedCommands>,
}

impl Applier {
    pub fn new(settings: ThemeSettings, runner: std::sync::Arc<dyn Runner>) -> Self {
        Self {
            settings,
            runner,
            commands: std::sync::Mutex::new(AppliedCommands::default()),
        }
    }

    /// Apply `palette` to every declared template, then the two preferences a
    /// theme file cannot carry (light/dark, icon/cursor).
    ///
    /// Components are independent: each records its own result and a failure
    /// never aborts the rest.
    pub fn apply(&self, palette: &GeneratedPalette) -> ApplyReport {
        let mut components = Vec::new();
        let mut outputs: Vec<PathBuf> = Vec::new();
        // Converted once: rendering ten templates against a `serde_json::Value`
        // cost ~1.6 ms per apply, against a `minijinja::Value` ~60 µs.
        let ctx = minijinja::Value::from_serialize(wf_color::template::context_json(palette));
        let (env, prepared) = render::prepare(&self.settings.template_set());
        if prepared.is_empty() {
            components.push(ComponentResult {
                name: "render",
                ok: false,
                detail: "no [templates.<name>] entries in the configuration".into(),
            });
        } else {
            let mut out = RenderOutcome::default();
            for template in &prepared {
                self.apply_template(&env, &ctx, template, &mut out);
            }
            let RenderOutcome {
                outputs: rendered_paths,
                failures,
                warnings,
                hook_failures,
            } = out;
            outputs = rendered_paths;
            for warning in &warnings {
                eprintln!("wallflux: template: {warning}");
            }
            components.push(ComponentResult {
                name: "render",
                ok: failures.is_empty(),
                detail: if failures.is_empty() {
                    let mut detail = format!("{} templates", prepared.len());
                    if !warnings.is_empty() {
                        detail.push_str(&format!("; {}", warnings.join("; ")));
                    }
                    detail
                } else {
                    failures.join("; ")
                },
            });
            if !hook_failures.is_empty() {
                // Always `ok`: a hook is a user command with a side effect (reload
                // a bar), not part of producing the theme. A failing one is logged
                // and reported, but must not turn `theme apply` red and re-notify
                // on every workspace switch.
                eprintln!("wallflux: hook failed: {}", hook_failures.join("; "));
                components.push(ComponentResult {
                    name: "hooks",
                    ok: true,
                    detail: hook_failures.join("; "),
                });
            }
            components.extend(self.apply_actions(&prepared));
        }

        match self.settings.variant_owner {
            Some(owner) => components.push(ComponentResult {
                name: "variant",
                ok: true,
                detail: format!("left to {owner}"),
            }),
            None => components.push(self.apply_variant(palette)),
        }
        if self.settings.icon_theme.is_some() {
            components.push(self.apply_icons());
        }
        if self.settings.cursor_theme.is_some() {
            components.push(self.apply_cursor());
        }
        // Errors only: a notification on every successful apply is noise (the
        // desktop already changed colour, which is the feedback). Best-effort —
        // a missing notify-send never affects the report.
        let failures: Vec<String> = components
            .iter()
            .filter(|c| !c.ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect();
        if !failures.is_empty() {
            let _ = self.runner.run(&[
                "notify-send",
                "-u",
                "critical",
                "Wallflux: theme not fully applied",
                &failures.join("\n"),
            ]);
        } else {
            debug_log("theme applied");
        }

        ApplyReport {
            components,
            outputs,
        }
    }

    /// The `kdeglobals` / zellij steps an entry asked for, one component each.
    /// A path the configuration did not provide is reported, not guessed.
    fn apply_actions(&self, prepared: &[Prepared]) -> Vec<ComponentResult> {
        let mut out = Vec::new();
        for template in prepared {
            if let Some(scheme) = template.actions.kdeglobals {
                let result = match &self.settings.kdeglobals {
                    Some(path) => match merge_kdeglobals(path, scheme) {
                        Ok(()) => ComponentResult {
                            name: "kdeglobals",
                            ok: true,
                            detail: format!("{}: ColorScheme={scheme}", path.display()),
                        },
                        Err(e) => ComponentResult {
                            name: "kdeglobals",
                            ok: false,
                            detail: e,
                        },
                    },
                    None => ComponentResult {
                        name: "kdeglobals",
                        ok: false,
                        detail: "kdeglobals path not configured".into(),
                    },
                };
                out.push(result);
            }
            if let Some(theme) = template.actions.zellij_select {
                let result = match &self.settings.zellij_config {
                    Some(config) => match select_zellij_theme(config, theme) {
                        Ok(ZellijSelection::Changed(previous)) => ComponentResult {
                            name: "zellij",
                            ok: true,
                            detail: format!("{}: {previous} -> {theme}", config.display()),
                        },
                        Ok(ZellijSelection::Unchanged) => ComponentResult {
                            name: "zellij",
                            ok: true,
                            detail: format!("{} already selects {theme}", config.display()),
                        },
                        Ok(ZellijSelection::NoThemeLine) => ComponentResult {
                            name: "zellij",
                            ok: true,
                            detail: format!(
                                "{} has no theme line (add `theme \"{theme}\"`)",
                                config.display()
                            ),
                        },
                        Ok(ZellijSelection::Missing) => ComponentResult {
                            name: "zellij",
                            ok: true,
                            detail: format!("no {} (theme not selected)", config.display()),
                        },
                        Err(e) => ComponentResult {
                            name: "zellij",
                            ok: false,
                            detail: format!("{}: {e}", config.display()),
                        },
                    },
                    None => ComponentResult {
                        name: "zellij",
                        ok: false,
                        detail: "zellij config path not configured".into(),
                    },
                };
                out.push(result);
            }
        }
        out
    }

    /// Render one template, write its destination and run its hooks.
    ///
    /// Hooks fire on change only: `theme apply` runs on every workspace switch,
    /// and a `post_hook = "hyprctl reload"` must not fork there.
    fn apply_template(
        &self,
        env: &minijinja::Environment<'_>,
        ctx: &minijinja::Value,
        template: &Prepared,
        out: &mut RenderOutcome,
    ) {
        let RenderOutcome {
            outputs,
            failures,
            warnings,
            hook_failures,
        } = out;
        let _ = &warnings;
        if let Some(error) = &template.error {
            failures.push(format!("{}: {error}", template.name));
        }
        let Some(path) = template.output.clone() else {
            // Include-only template: available to `{% include %}`, never written.
            return;
        };
        if template.error.is_some() {
            return;
        }
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                failures.push(format!("{}: {e}", path.display()));
                return;
            }
        }
        let body = match render::render_named(env, &template.name, ctx) {
            Ok(body) => body,
            Err(e) => {
                failures.push(e.to_string());
                return;
            }
        };
        let changed =
            match crate::fs::write_if_changed(&path, body.as_bytes(), template.actions.in_place) {
                Ok(changed) => changed,
                Err(e) => {
                    failures.push(format!("{}: {e}", path.display()));
                    return;
                }
            };
        outputs.push(path);
        if !changed {
            return;
        }
        if let Some(command) = &template.pre_hook {
            if let Some(failure) = self.run_hook(env, ctx, &template.name, "pre", command) {
                hook_failures.push(failure);
            }
        }
        if let Some(command) = &template.post_hook {
            if let Some(failure) = self.run_hook(env, ctx, &template.name, "post", command) {
                hook_failures.push(failure);
            }
        }
    }

    /// Expand template keywords in a hook command, then run it through `sh -c`.
    /// Returns the failure text, or `None` when the hook succeeded.
    fn run_hook(
        &self,
        env: &minijinja::Environment<'_>,
        ctx: &minijinja::Value,
        template: &str,
        when: &str,
        command: &str,
    ) -> Option<String> {
        let expanded = match render::render_hook(env, template, command, ctx) {
            Ok(expanded) => expanded,
            Err(e) => return Some(format!("{template} {when}_hook: {e}")),
        };
        // A hook belongs to the config that declared it: run it from the
        // templates directory, not from the daemon's cwd (usually `/`).
        let out = self.runner.run_timeout_in(
            &["sh", "-c", &expanded],
            HOOK_TIMEOUT,
            self.settings.hooks_cwd.as_deref(),
        );
        (!out.ok).then(|| format!("{template} {when}_hook: {}: {expanded}", out.detail))
    }

    /// What `wallflux template list` shows: every declared template, its
    /// source file, its destination, and why it cannot render (if it cannot).
    pub fn templates(&self) -> Vec<TemplateListEntry> {
        let (_, prepared) = render::prepare(&self.settings.template_set());
        prepared
            .into_iter()
            .map(|template| TemplateListEntry {
                destination: match &template.output {
                    Some(path) => path.display().to_string(),
                    None => "include only".into(),
                },
                name: template.name,
                input: template.input,
                pre_hook: template.pre_hook,
                post_hook: template.post_hook,
                error: template.error,
            })
            .collect()
    }

    fn apply_variant(&self, palette: &GeneratedPalette) -> ComponentResult {
        let value = if matches!(palette.active_mode, wf_color::Mode::Light) {
            Variant::Light.gsettings_value()
        } else {
            Variant::Dark.gsettings_value()
        };
        let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        if commands.variant.as_deref() == Some(value) {
            return ComponentResult {
                name: "variant",
                ok: true,
                detail: format!("{value} (unchanged)"),
            };
        }
        let out = self.runner.run(&[
            "gsettings",
            "set",
            "org.gnome.desktop.interface",
            "color-scheme",
            value,
        ]);
        commands.variant = out.ok.then(|| value.to_string());
        ComponentResult {
            name: "variant",
            ok: out.ok,
            detail: if out.ok { value.into() } else { out.detail },
        }
    }

    fn apply_icons(&self) -> ComponentResult {
        match &self.settings.icon_theme {
            Some(theme) => {
                let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
                if commands.icons.as_deref() == Some(theme.as_str()) {
                    return ComponentResult {
                        name: "icons",
                        ok: true,
                        detail: format!("{theme} (unchanged)"),
                    };
                }
                let out = self.runner.run(&[
                    "gsettings",
                    "set",
                    "org.gnome.desktop.interface",
                    "icon-theme",
                    theme,
                ]);
                commands.icons = out.ok.then(|| theme.clone());
                ComponentResult {
                    name: "icons",
                    ok: out.ok,
                    detail: if out.ok { theme.clone() } else { out.detail },
                }
            }
            None => ComponentResult {
                name: "icons",
                ok: true,
                detail: "skipped: WALLFLUX_ICON_THEME not set".into(),
            },
        }
    }

    fn apply_cursor(&self) -> ComponentResult {
        match &self.settings.cursor_theme {
            Some(theme) => {
                let size = self.settings.cursor_size.clone();
                let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = (theme.clone(), size.clone());
                if commands.cursor.as_ref() == Some(&wanted) {
                    return ComponentResult {
                        name: "cursor",
                        ok: true,
                        detail: format!("{} size {} (unchanged)", theme, size),
                    };
                }
                let a = self.runner.run(&[
                    "gsettings",
                    "set",
                    "org.gnome.desktop.interface",
                    "cursor-theme",
                    theme,
                ]);
                let b = self.runner.run(&["hyprctl", "setcursor", theme, &size]);
                let ok = a.ok && b.ok;
                commands.cursor = ok.then_some(wanted);
                ComponentResult {
                    name: "cursor",
                    ok,
                    // Both failures must be visible: a failing gsettings used to
                    // be reported as "Adwaita; hyprctl: " with the cause dropped.
                    detail: if a.ok {
                        format!("{}; hyprctl: {}", theme, b.detail)
                    } else {
                        format!("gsettings: {}; hyprctl: {}", a.detail, b.detail)
                    },
                }
            }
            None => ComponentResult {
                name: "cursor",
                ok: true,
                detail: "skipped: WALLFLUX_CURSOR_THEME not set".into(),
            },
        }
    }

    /// Set the system variant. Returns the runner outcome.
    pub fn set_variant(&self, variant: Variant) -> CommandOutcome {
        let out = self.runner.run(&[
            "gsettings",
            "set",
            "org.gnome.desktop.interface",
            "color-scheme",
            variant.gsettings_value(),
        ]);
        let mut commands = self.commands.lock().unwrap_or_else(|e| e.into_inner());
        commands.variant = out.ok.then(|| variant.gsettings_value().to_string());
        out
    }
}

/// Point `kdeglobals` at the Wallflux scheme: set `ColorScheme=Wallflux` and
/// `Name=wallflux` in `[General]`, creating/preserving the rest of the file.
fn merge_kdeglobals(path: &Path, scheme: &str) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    // Find or create the [General] section.
    let mut general_at = lines.iter().position(|l| l.trim() == "[General]");
    if general_at.is_none() {
        if !lines.is_empty() && !lines.last().map(|l| l.is_empty()).unwrap_or(true) {
            lines.push(String::new());
        }
        lines.push("[General]".into());
        general_at = Some(lines.len() - 1);
    }
    let start = general_at.unwrap() + 1;
    let end = lines[start..]
        .iter()
        .position(|l| l.trim().starts_with('['))
        .map(|i| start + i)
        .unwrap_or(lines.len());
    let mut has_scheme = false;
    let mut has_name = false;
    for line in &mut lines[start..end] {
        let key = line.split('=').next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("ColorScheme") {
            *line = format!("ColorScheme={scheme}");
            has_scheme = true;
        } else if key.eq_ignore_ascii_case("Name") {
            *line = format!("Name={}", scheme.to_ascii_lowercase());
            has_name = true;
        }
    }
    if !has_scheme {
        lines.insert(end, format!("ColorScheme={scheme}"));
    }
    if !has_name {
        lines.insert(
            end + usize::from(!has_scheme),
            format!("Name={}", scheme.to_ascii_lowercase()),
        );
    }
    let mut text = lines.join("\n");
    text.push('\n');
    crate::fs::write_if_changed(path, text.as_bytes(), false).map_err(|e| e.to_string())?;
    Ok(())
}

/// What happened while selecting the zellij theme.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ZellijSelection {
    /// No `config.kdl` at all.
    Missing,
    /// The file exists but has no `theme` line; nothing was touched.
    NoThemeLine,
    /// The line already named the theme.
    Unchanged,
    /// The line was rewritten; carries its previous value.
    Changed(String),
}

/// Point `config.kdl` at `theme "name"`.
///
/// Only the theme line is touched (the rest of the file is preserved byte for
/// byte). The three "nothing changed" cases stay distinct so the apply report
/// can tell "already selected" from "you have no theme line".
fn select_zellij_theme(config: &Path, name: &str) -> Result<ZellijSelection, String> {
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ZellijSelection::Missing),
        Err(e) => return Err(e.to_string()),
    };
    let replacement = format!("theme \"{name}\"");
    let mut previous = None;
    let mut has_theme_line = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("theme ") || trimmed.starts_with("theme\t") {
            has_theme_line = true;
            let indent = &line[..line.len() - trimmed.len()];
            let current = trimmed.trim().to_string();
            if current != replacement {
                previous = Some(current);
                out.push(format!("{indent}{replacement}"));
            } else {
                out.push(line.to_string());
            }
        } else {
            out.push(line.to_string());
        }
    }
    if !has_theme_line {
        return Ok(ZellijSelection::NoThemeLine);
    }
    let Some(previous) = previous else {
        return Ok(ZellijSelection::Unchanged);
    };
    if !text.ends_with('\n') {
        out.push(String::new());
    }
    let mut body = out.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let tmp = config.with_extension("kdl.tmp");
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, config).map_err(|e| e.to_string())?;
    Ok(ZellijSelection::Changed(previous))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A tiny template set written by the test itself: wallflux ships none, so
    /// a test that wants files must declare them, exactly like a user.
    fn write_templates(dir: &Path) -> Vec<(&'static str, &'static str, &'static str)> {
        std::fs::create_dir_all(dir).unwrap();
        let files = [
            (
                "gtk3",
                "gtk3.css",
                "@define-color bg {{ colors.background.hex }};\n",
            ),
            (
                "gtk4",
                "gtk4.css",
                "@define-color bg {{ colors.background.hex }};\n",
            ),
            (
                "qt6ct",
                "qt6ct.conf",
                "[ColorScheme]\nactive_colors={{ colors.primary.hex }}\n",
            ),
            (
                "kde",
                "kde.colors",
                "[Colors:Window]\nBackgroundNormal={{ colors.background.hex }}\n",
            ),
            ("panel", "panel.scss", "$bg: {{ colors.background.hex }};\n"),
            (
                "hypr",
                "hypr.lua",
                "return { primary = \"{{ colors.primary.hex }}\" }\n",
            ),
            (
                "shell",
                "shell.json",
                "{\"bg\": \"{{ colors.background.hex }}\"}\n",
            ),
        ];
        for (_, file, body) in files {
            std::fs::write(dir.join(file), body).unwrap();
        }
        files.to_vec()
    }

    /// Settings that render the test's own templates into a temp root.
    fn settings(root: &Path) -> ThemeSettings {
        let dir = root.join("templates");
        if !dir.is_dir() {
            write_templates(&dir);
        }
        let out = |rel: &str| Some(root.join(rel));
        let entry = |name: &str, file: &str, output: Option<PathBuf>| TemplateSpec {
            name: name.into(),
            input: dir.join(file),
            output,
            ..Default::default()
        };
        ThemeSettings {
            templates: vec![
                entry("gtk3", "gtk3.css", out("config/gtk-3.0/gtk.css")),
                entry("gtk4", "gtk4.css", out("config/gtk-4.0/gtk.css")),
                entry(
                    "qt6ct",
                    "qt6ct.conf",
                    out("config/qt6ct/colors/wallflux.conf"),
                ),
                entry(
                    "kde",
                    "kde.colors",
                    out("data/color-schemes/wallflux.colors"),
                ),
                entry("panel", "panel.scss", out("watch/colors.scss")),
                entry("hypr", "hypr.lua", out("config/hypr/generated/color.lua")),
                entry("shell", "shell.json", out("cache/colors-shell.json")),
            ],
            kdeglobals: Some(root.join("config/kdeglobals")),
            zellij_config: Some(root.join("config/zellij/config.kdl")),
            hooks_cwd: Some(dir.clone()),
            ..ThemeSettings::default()
        }
    }

    fn palette(mode: &str) -> GeneratedPalette {
        let source = wf_color::Rgb::new(74, 126, 187);
        let variant = wf_color::Variant::from_name("default");
        let (dark, light) = wf_color::scheme::build_schemes(source, variant, 0.0);
        let base16 = wf_color::scheme::build_base16(&dark, &light);
        GeneratedPalette {
            source,
            active_mode: if mode == "light" {
                wf_color::Mode::Light
            } else {
                wf_color::Mode::Dark
            },
            dark,
            light,
            base16,
            from_cache: false,
            image_label: "/img/w.jpg".into(),
            variant: "default".into(),
        }
    }

    fn applier(root: &Path) -> (Applier, Arc<RecordingRunner>) {
        let runner = Arc::new(RecordingRunner::default());
        let app = Applier::new(settings(root), runner.clone());
        (app, runner)
    }

    #[test]
    fn full_apply_records_per_component_results() {
        let root = std::env::temp_dir().join(format!("wf-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (app, runner) = applier(&root);
        let report = app.apply(&palette("dark"));
        assert!(report.all_ok(), "{:?}", report.components);
        assert_eq!(report.outputs.len(), 7);
        assert!(root.join("config/gtk-3.0/gtk.css").is_file());
        assert!(root.join("config/qt6ct/colors/wallflux.conf").is_file());
        assert!(root.join("data/color-schemes/wallflux.colors").is_file());
        // Variant write went through the runner.
        assert!(runner
            .calls()
            .iter()
            .any(|c| c.contains(&"color-scheme".to_string())));
        // A clean apply must not notify: the desktop changing colour is the
        // feedback, a toast per wallpaper is noise.
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| c.first().is_some_and(|a| a == "notify-send")),
            "unexpected notification on a successful apply: {:?}",
            runner.calls()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Nothing is compiled in: a configuration with no entries renders nothing
    /// and says so instead of inventing outputs.
    #[test]
    fn an_empty_configuration_reports_no_templates() {
        let app = Applier::new(
            ThemeSettings::default(),
            Arc::new(RecordingRunner::default()),
        );
        let report = app.apply(&palette("dark"));
        let render = report
            .components
            .iter()
            .find(|c| c.name == "render")
            .unwrap();
        assert!(!render.ok);
        assert!(
            render.detail.contains("no [templates."),
            "{}",
            render.detail
        );
        assert!(report.outputs.is_empty());
    }

    #[test]
    fn failures_notify_once() {
        let root = std::env::temp_dir().join(format!("wf-apply-n{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        runner
            .fail_prefix
            .lock()
            .unwrap()
            .push("gsettings".to_string());
        let app = Applier::new(settings(&root), runner.clone());
        let report = app.apply(&palette("dark"));
        assert!(!report.all_ok());
        let notifications: Vec<_> = runner
            .calls()
            .into_iter()
            .filter(|c| c.first().is_some_and(|a| a == "notify-send"))
            .collect();
        assert_eq!(notifications.len(), 1, "expected exactly one error toast");
        assert!(notifications[0].iter().any(|a| a == "critical"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bare `ThemeSettings::default()` must not point at the user's home:
    /// tests build it, and a live daemon writes the same files.
    #[test]
    fn default_settings_do_not_touch_the_home_directory() {
        let settings = ThemeSettings::default();
        assert!(settings.templates.is_empty());
        assert!(settings.kdeglobals.is_none());
        assert!(settings.zellij_config.is_none());
    }

    /// The point of file templates: a user file replaces the shipped body, an
    /// extra entry writes its own output, and the hooks run around the write.
    #[test]
    fn user_templates_override_extras_and_hooks() {
        let root = std::env::temp_dir().join(format!("wf-apply-tpl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tdir = root.join("templates");
        std::fs::create_dir_all(&tdir).unwrap();
        std::fs::write(
            tdir.join("gtk3.css"),
            "/* custom */\n@define-color background {{ colors.background.hex }};\n",
        )
        .unwrap();
        std::fs::write(
            tdir.join("waybar.css"),
            "@define-color bg {{ colors.background.hex }};\n",
        )
        .unwrap();
        let out = root.join("out/waybar.css");
        let marker = root.join("hook-ran");
        let runner = Arc::new(RecordingRunner::default());
        let settings = ThemeSettings {
            templates: vec![
                TemplateSpec {
                    name: "gtk3".into(),
                    input: tdir.join("gtk3.css"),
                    output: Some(root.join("gtk.css")),
                    ..Default::default()
                },
                TemplateSpec {
                    name: "waybar".into(),
                    input: tdir.join("waybar.css"),
                    output: Some(out.clone()),
                    // Absolute: the RecordingRunner ignores `cwd`, so a
                    // relative path would land in the test process's cwd.
                    post_hook: Some(format!("touch {}", marker.display())),
                    ..Default::default()
                },
            ],
            hooks_cwd: Some(tdir),
            ..ThemeSettings::default()
        };
        let app = Applier::new(settings, runner.clone());
        let report = app.apply(&palette("dark"));
        assert!(report.all_ok(), "{:?}", report.components);
        assert!(
            runner
                .calls()
                .iter()
                .any(|c| c.len() == 3 && c[0] == "sh" && c[1] == "-c"),
            "hook was not run through sh -c: {:?}",
            runner.calls()
        );

        let gtk3 = std::fs::read_to_string(root.join("gtk.css")).unwrap();
        assert!(gtk3.starts_with("/* custom */"), "{gtk3}");
        assert!(out.is_file(), "extra template output missing");
        assert!(report.outputs.contains(&out));
        // The hook is a command, not a side effect the test double performs:
        // what must hold is that it was expanded and handed to `sh -c`.
        let expected = format!("touch {}", marker.display());
        assert!(
            runner
                .calls()
                .iter()
                .any(|c| c.len() == 3 && c[0] == "sh" && c[1] == "-c" && c[2] == expected),
            "post_hook was not run: {:?}",
            runner.calls()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `in_place` keeps the inode so a bar's file watcher survives the rewrite.
    #[test]
    fn in_place_keeps_the_watcher_inode() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("wf-apply-ino-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("templates")).unwrap();
        std::fs::write(
            root.join("templates/panel.scss"),
            "$bg: {{ colors.background.hex }};\n",
        )
        .unwrap();
        let dest = root.join("watch/colors.scss");
        let spec = TemplateSpec {
            name: "panel".into(),
            input: root.join("templates/panel.scss"),
            output: Some(dest.clone()),
            actions: crate::render::Actions {
                in_place: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let app = Applier::new(
            ThemeSettings {
                templates: vec![spec],
                ..ThemeSettings::default()
            },
            Arc::new(RecordingRunner::default()),
        );
        assert!(app.apply(&palette("dark")).all_ok());
        let ino_before = std::fs::metadata(&dest).unwrap().ino();
        let text_before = std::fs::read_to_string(&dest).unwrap();
        assert!(text_before.contains("$bg:"));

        let mut other = palette("dark");
        other
            .dark
            .roles
            .insert("background".into(), wf_color::Rgb::new(1, 2, 3));
        assert!(app.apply(&other).all_ok());
        assert_eq!(
            std::fs::metadata(&dest).unwrap().ino(),
            ino_before,
            "in_place must keep the inode"
        );
        assert_ne!(text_before, std::fs::read_to_string(&dest).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A template file that is missing disables its own output only.
    #[test]
    fn a_missing_template_does_not_abort_the_other_templates() {
        let root = std::env::temp_dir().join(format!("wf-apply-miss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut s = settings(&root);
        s.templates[0].input = root.join("templates/does-not-exist.css");
        let app = Applier::new(s, Arc::new(RecordingRunner::default()));
        let report = app.apply(&palette("dark"));
        assert!(!report.all_ok());
        let render = report
            .components
            .iter()
            .find(|c| c.name == "render")
            .unwrap();
        assert!(render.detail.contains("gtk3"), "{}", render.detail);
        // The others were still written.
        assert!(root.join("config/qt6ct/colors/wallflux.conf").is_file());
        assert!(root.join("data/color-schemes/wallflux.colors").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A failing hook is reported but must not turn the theme stage red: the
    /// files are correct and `theme apply` runs on every workspace switch.
    #[test]
    fn a_failing_hook_is_reported_but_not_fatal() {
        let root = std::env::temp_dir().join(format!("wf-apply-hookfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        runner.fail_prefix.lock().unwrap().push("sh".to_string());
        std::fs::create_dir_all(root.join("templates")).unwrap();
        std::fs::write(
            root.join("templates/waybar.css"),
            "bg {{ colors.background.hex }}",
        )
        .unwrap();
        let settings = ThemeSettings {
            templates: vec![TemplateSpec {
                name: "waybar".into(),
                input: root.join("templates/waybar.css"),
                output: Some(root.join("out/waybar.css")),
                post_hook: Some("false".into()),
                ..Default::default()
            }],
            ..ThemeSettings::default()
        };
        let app = Applier::new(settings, runner);
        let report = app.apply(&palette("dark"));
        let hooks = report
            .components
            .iter()
            .find(|c| c.name == "hooks")
            .expect("hooks component");
        assert!(hooks.ok, "hook failures must not fail the stage");
        assert!(hooks.detail.contains("post_hook"), "{}", hooks.detail);
        assert!(root.join("out/waybar.css").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `theme apply` runs on every workspace switch: an unchanged render must
    /// not fork a single hook.
    #[test]
    fn hooks_run_only_when_the_output_changes() {
        let root = std::env::temp_dir().join(format!("wf-apply-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tdir = root.join("templates");
        std::fs::create_dir_all(&tdir).unwrap();
        std::fs::write(tdir.join("waybar.css"), "bg {{ colors.background.hex }}").unwrap();
        let runner = Arc::new(RecordingRunner::default());
        let settings = ThemeSettings {
            templates: vec![TemplateSpec {
                name: "waybar".into(),
                input: tdir.join("waybar.css"),
                output: Some(root.join("out/waybar.css")),
                pre_hook: Some("true".into()),
                post_hook: Some("true".into()),
                ..Default::default()
            }],
            hooks_cwd: Some(tdir),
            ..ThemeSettings::default()
        };
        let app = Applier::new(settings, runner.clone());
        let hooks = |r: &RecordingRunner| {
            r.calls()
                .iter()
                .filter(|c| c.first().is_some_and(|a| a == "sh"))
                .count()
        };
        assert!(app.apply(&palette("dark")).all_ok());
        let after_first = hooks(&runner);
        assert_eq!(after_first, 2, "pre + post on the first apply");
        assert!(app.apply(&palette("dark")).all_ok());
        assert_eq!(
            hooks(&runner),
            after_first,
            "identical output must not run hooks again"
        );
        let mut other = palette("dark");
        other
            .dark
            .roles
            .insert("background".into(), wf_color::Rgb::new(1, 2, 3));
        assert!(app.apply(&other).all_ok());
        assert_eq!(hooks(&runner), after_first + 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hook may write more than a pipe buffer without looking like a timeout,
    /// and a timed-out hook takes its whole process group with it.
    #[test]
    fn hook_runs_are_drained_and_killed_as_a_group() {
        let outcome = RealRunner.run_timeout(
            &["sh", "-c", "head -c 200000 /dev/zero | tr '\\0' x"],
            Duration::from_secs(10),
        );
        assert!(outcome.ok, "{outcome:?}");

        let started = Instant::now();
        let outcome = RealRunner.run_timeout(
            &["sh", "-c", "sleep 30 & echo started; wait"],
            Duration::from_millis(300),
        );
        assert!(!outcome.ok);
        assert!(outcome.detail.contains("timed out"), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout was not enforced"
        );
    }

    /// A quick hook must not pay a polling floor: twenty identical applies used
    /// to add ~400 ms of pure sleep.
    #[test]
    fn a_quick_hook_returns_promptly() {
        let started = Instant::now();
        let outcome = RealRunner.run_timeout(&["sh", "-c", "true"], Duration::from_secs(5));
        assert!(outcome.ok, "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "a trivial hook took {:?}",
            started.elapsed()
        );
    }

    /// When a shell owns the light/dark preference the apply must not write
    /// `gsettings color-scheme` at all — it only reports who owns it.
    #[test]
    fn variant_owned_by_a_shell_is_not_written() {
        let root = std::env::temp_dir().join(format!("wf-apply-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        let mut s = settings(&root);
        s.variant_owner = Some("quickshell");
        let app = Applier::new(s, runner.clone());
        let report = app.apply(&palette("light"));
        assert!(report.all_ok());
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| c.contains(&"color-scheme".to_string())),
            "the daemon must not touch color-scheme while a shell owns it: {:?}",
            runner.calls()
        );
        let variant = report
            .components
            .iter()
            .find(|c| c.name == "variant")
            .expect("variant component reported");
        assert!(variant.detail.contains("quickshell"), "{}", variant.detail);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn component_failure_does_not_abort() {
        let root = std::env::temp_dir().join(format!("wf-apply-f{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        runner
            .fail_prefix
            .lock()
            .unwrap()
            .push("gsettings".to_string());
        let app = Applier::new(settings(&root), runner);
        let report = app.apply(&palette("light"));
        assert!(!report.all_ok());
        // Files were still installed despite the gsettings failure.
        assert!(root.join("config/gtk-4.0/gtk.css").is_file());
        assert_eq!(report.outputs.len(), 7);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repeated_apply_leaves_every_file_untouched() {
        let root = std::env::temp_dir().join(format!("wf-apply-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (app, _) = applier(&root);
        let first = app.apply(&palette("dark"));
        assert!(first.all_ok());
        let before: Vec<_> = first
            .outputs
            .iter()
            .map(|p| (p.clone(), std::fs::metadata(p).unwrap().modified().unwrap()))
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let second = app.apply(&palette("dark"));
        assert!(second.all_ok());
        for (path, mtime) in before {
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                mtime,
                "{} was rewritten with identical content",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The variant stage always matches the palette it was given: a dark palette
    /// must put the desktop back on `prefer-dark`, even if something else had
    /// left it light.
    #[test]
    fn variant_follows_the_resolved_palette() {
        let root = std::env::temp_dir().join(format!("wf-apply-var-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (mode, expected) in [("dark", "prefer-dark"), ("light", "prefer-light")] {
            let runner = Arc::new(RecordingRunner::default());
            let app = Applier::new(settings(&root), runner.clone());
            let report = app.apply(&palette(mode));
            assert!(report.all_ok());
            assert!(
                runner
                    .calls()
                    .iter()
                    .any(|c| c.contains(&expected.to_string())),
                "{mode} palette must set {expected}: {:?}",
                runner.calls()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_repeated_apply_skips_unchanged_commands() {
        let root = std::env::temp_dir().join(format!("wf-apply-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        let app = Applier::new(settings(&root), runner.clone());
        assert!(app.apply(&palette("dark")).all_ok());
        let after_first = runner.calls().len();
        assert!(after_first > 0, "the first apply must run the commands");
        assert!(app.apply(&palette("dark")).all_ok());
        let commands: Vec<_> = runner
            .calls()
            .into_iter()
            .filter(|c| {
                c.first()
                    .is_some_and(|a| a == "gsettings" || a == "hyprctl")
            })
            .collect();
        assert_eq!(
            commands.len(),
            after_first,
            "repeat apply forked commands for unchanged values: {commands:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A gsettings failure must carry its own detail, not just the hyprctl one.
    #[test]
    fn cursor_failure_keeps_the_gsettings_detail() {
        let root = std::env::temp_dir().join(format!("wf-apply-cur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runner = Arc::new(RecordingRunner::default());
        runner
            .fail_prefix
            .lock()
            .unwrap()
            .push("gsettings".to_string());
        let mut s = settings(&root);
        s.cursor_theme = Some("Adwaita".into());
        let app = Applier::new(s, runner);
        let report = app.apply(&palette("dark"));
        let cursor = report
            .components
            .iter()
            .find(|c| c.name == "cursor")
            .unwrap();
        assert!(!cursor.ok);
        assert!(
            cursor.detail.contains("gsettings"),
            "cause dropped: {}",
            cursor.detail
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kdeglobals_merge_is_idempotent_and_takes_the_scheme_name() {
        let root = std::env::temp_dir().join(format!("wf-kde-{}", std::process::id()));
        let path = root.join("kdeglobals");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            &path,
            "[General]\nColorScheme=Breeze\nName=breeze\n\n[Other]\nx=1\n",
        )
        .unwrap();
        merge_kdeglobals(&path, "Wallflux").unwrap();
        merge_kdeglobals(&path, "Wallflux").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("ColorScheme=Wallflux").count(), 1);
        assert_eq!(text.matches("Name=wallflux").count(), 1);
        assert!(text.contains("[Other]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The three "nothing to do" cases must stay distinguishable.
    #[test]
    fn zellij_selection_reports_what_it_did() {
        let root = std::env::temp_dir().join(format!("wf-zellij-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let config = root.join("config.kdl");

        assert_eq!(
            select_zellij_theme(&config, "wallflux").unwrap(),
            ZellijSelection::Missing
        );
        std::fs::write(&config, "layout {\n}\n").unwrap();
        assert_eq!(
            select_zellij_theme(&config, "wallflux").unwrap(),
            ZellijSelection::NoThemeLine
        );
        std::fs::write(&config, "theme \"default\"\n").unwrap();
        assert_eq!(
            select_zellij_theme(&config, "wallflux").unwrap(),
            ZellijSelection::Changed("theme \"default\"".into())
        );
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("theme \"wallflux\""));
        assert_eq!(
            select_zellij_theme(&config, "wallflux").unwrap(),
            ZellijSelection::Unchanged
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An action the configuration did not give a path for is reported, not
    /// guessed: wallflux must not know where zellij or KDE keep their config.
    #[test]
    fn actions_without_a_configured_path_are_reported() {
        let root = std::env::temp_dir().join(format!("wf-apply-act-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut s = settings(&root);
        s.kdeglobals = None;
        s.zellij_config = None;
        s.templates[3].actions.kdeglobals = Some("Wallflux");
        s.templates[0].actions.zellij_select = Some("wallflux");
        let app = Applier::new(s, Arc::new(RecordingRunner::default()));
        let report = app.apply(&palette("dark"));
        let kde = report
            .components
            .iter()
            .find(|c| c.name == "kdeglobals")
            .unwrap();
        assert!(!kde.ok);
        assert!(kde.detail.contains("not configured"), "{}", kde.detail);
        let zellij = report
            .components
            .iter()
            .find(|c| c.name == "zellij")
            .unwrap();
        assert!(!zellij.ok);
        assert!(
            zellij.detail.contains("not configured"),
            "{}",
            zellij.detail
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
