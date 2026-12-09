//! The wallpaper → palette → theme chain with coalescing.
//!
//! One worker thread owns the chain. Concurrent `wallpaper.set` calls queue;
//! the worker drains the queue and applies only the newest request, then
//! replies to every waiter with that outcome. IPC connection threads never
//! block the accept loop, so a slow stage cannot wedge the daemon.

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wf_config::WallfluxConfig;
use wf_ipc::EventHub;
use wf_state::{AppliedState, StageOutcome};
use wf_wallpaper::player::MpvpaperPlayer;
use wf_wallpaper::{transition::Effect, Engine};

const PALETTE_BUDGET: Duration = Duration::from_secs(15);
const THEME_BUDGET: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Outcome of one chain, shared with the IPC layer.
#[derive(Debug, Clone)]
pub struct ChainReport {
    pub monitor: String,
    pub workspace: String,
    pub path: String,
    pub palette_ok: bool,
    /// False when the palette/theme stages were deliberately skipped
    /// (`wallpaper_only`): the caller must not announce a palette change.
    pub palette_ran: bool,
    pub palette_mode: String,
    pub palette_cached: bool,
    pub theme_ok: bool,
    pub variant: String,
    pub degraded: bool,
    pub failed_stage: String,
    pub failed_detail: String,
}

/// Work for the paint thread. All compositor interaction happens on that one
/// thread: the Wayland connection's event queue is only driven from the thread
/// that created the surfaces, so writes from other threads never reach the
/// screen.
enum Job {
    /// Apply a wallpaper and run the palette/theme chain. With
    /// `wallpaper_only`, stages 2 and 3 are skipped: seeding assigns many
    /// workspaces and must not rewrite the theme (ten chains on startup).
    Set {
        monitor: String,
        workspace: String,
        path: String,
        seq: u64,
        wallpaper_only: bool,
        reply: mpsc::Sender<ChainReport>,
    },
    /// Repaint the currently active workspace mapping. `Switch` carries what the
    /// compositor event already said; when it names a monitor and workspace the
    /// worker needs no `hyprctl` call at all.
    ApplyCurrent { switch: crate::watch::Switch },
    /// Paint a preview on the paint thread. `path: None` re-presents the saved
    /// assignment (preview clear). Painting used to run on the RPC thread, which
    /// both blocked it for the animation and raced the paint thread on the same
    /// Wayland surface.
    Preview {
        monitor: String,
        path: Option<String>,
        reply: mpsc::Sender<Result<(), String>>,
    },
}

pub struct Pipeline {
    inner: Arc<Inner>,
    queue: mpsc::Sender<Job>,
}

struct Inner {
    engine: Engine,
    hub: Arc<EventHub>,
    /// Last reported compositor availability, to publish transitions only.
    backend_was_degraded: AtomicBool,
    /// Explicit `theme set light|dark`; `None` follows the configured mode.
    variant_override: Mutex<Option<String>>,
    /// Rebuilt by `reconfigure` (`wallflux reload`) so `[theme]` changes take
    /// effect without restarting the daemon.
    applier: Mutex<std::sync::Arc<wf_theme::Applier>>,
    cache: PathBuf,
    poster_dir: PathBuf,
    state_path: PathBuf,
    /// Palette and theme are one snapshot: two mutexes written in sequence let
    /// `theme get`/`palette get` disagree for one wallpaper change.
    last_colors: Mutex<LastColors>,
    known_monitors: Mutex<Vec<String>>,
    autostart_theme: Mutex<bool>,
    /// Last completed chain, for idempotence: callers repeat themselves (a shell
    /// applying a wallpaper *and* a debounce timer asking for the palette), and
    /// a second full run rewrites every theme file for identical input.
    last_chain: Mutex<ChainMemo>,
    /// Wallpaper animation settings last taken from the config file. A reload
    /// only re-applies them when they actually changed, so `wallflux wallpaper
    /// transition fade` is not silently reverted to the file's default.
    applied_anim: Mutex<(wf_config::TransitionKind, u64)>,
    palette_cfg: Mutex<PaletteCfg>,
}

#[derive(Debug, Default)]
struct LastColors {
    palette: Option<wf_color::GeneratedPalette>,
}

/// Identity of one `set` request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChainKey {
    monitor: String,
    workspace: String,
    path: String,
    /// Config fingerprint: a reload invalidates the memo.
    config: u64,
}

/// One queued preview: the newest per monitor wins.
struct PreviewJob {
    monitor: String,
    path: Option<String>,
    reply: mpsc::Sender<Result<(), String>>,
}

/// Remembers the last completed chain so an identical repeat costs nothing.
///
/// Callers repeat themselves (a shell applies a wallpaper *and* a debounce timer
/// asks for the palette again ~1 s later), and a second full run rewrote every
/// theme file for identical input — which read as "the colours applied twice".
#[derive(Debug, Default)]
struct ChainMemo {
    /// Newest last: a single slot made every workspace switch on a multi-monitor
    /// setup evict the other monitor's entry, so both regenerated every time.
    entries: Vec<(ChainKey, std::time::Instant, ChainReport)>,
}

/// Entries kept by [`ChainMemo`] (one per monitor, plus a little history).
const CHAIN_MEMO_CAP: usize = 4;

impl ChainMemo {
    fn hit(&self, key: &ChainKey, now: std::time::Instant) -> Option<ChainReport> {
        self.entries
            .iter()
            .find(|(k, at, _)| k == key && now.saturating_duration_since(*at) < IDEMPOTENCE_WINDOW)
            .map(|(_, _, report)| report.clone())
    }

    fn record(&mut self, key: ChainKey, report: ChainReport, now: std::time::Instant) {
        self.entries.retain(|(k, _, _)| k != &key);
        self.entries.push((key, now, report));
        if self.entries.len() > CHAIN_MEMO_CAP {
            self.entries.remove(0);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// How long an identical `set` is treated as already done. Long enough to cover
/// a caller's own retry/debounce (a shell re-asks ~1 s later), short enough that
/// asking again on purpose still re-applies.
const IDEMPOTENCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(2500);

#[derive(Debug, Clone)]
struct PaletteCfg {
    mode: wf_color::RequestedMode,
    variant: String,
    contrast: f64,
    cache: bool,
}

impl Pipeline {
    pub fn new(
        config: &WallfluxConfig,
        state_path: PathBuf,
        hub: Arc<EventHub>,
        variant_override: Option<String>,
    ) -> Result<Self, String> {
        let wallpaper_dir = config.wallpaper_dir();
        std::fs::create_dir_all(&wallpaper_dir).map_err(|e| e.to_string())?;
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        let cache_root = std::env::var("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".cache"))
            .join("wallflux");
        let poster_dir = cache_root.join("posters");
        std::fs::create_dir_all(&poster_dir).map_err(|e| e.to_string())?;

        let applier =
            wf_theme::Applier::new(theme_settings_for(config), Arc::new(wf_theme::RealRunner));
        let engine = Engine::open(
            &wallpaper_dir,
            poster_dir.clone(),
            Arc::new(MpvpaperPlayer::default()),
            wf_wallpaper::backend::default_backend(),
        )
        .map_err(|e| e.to_string())?;
        engine.refresh_sizes();
        engine.set_effect(effect_for(config));
        engine.set_transition_ms(config.wallpaper.duration_ms);
        engine.preload_all(config.wallpaper.preload_threads);

        let known_monitors = discover_monitors(&engine);
        let inner = Arc::new(Inner {
            backend_was_degraded: AtomicBool::new(engine.degraded()),
            hub,
            variant_override: Mutex::new(variant_override),
            engine,
            applier: Mutex::new(std::sync::Arc::new(applier)),
            cache: cache_root.join("palette"),
            poster_dir,
            state_path,
            last_colors: Mutex::new(LastColors::default()),
            known_monitors: Mutex::new(known_monitors),
            autostart_theme: Mutex::new(config.daemon.autostart_theme),
            last_chain: Mutex::new(ChainMemo::default()),
            applied_anim: Mutex::new((config.wallpaper.transition, config.wallpaper.duration_ms)),
            palette_cfg: Mutex::new(PaletteCfg {
                mode: match config.palette.mode {
                    wf_config::PaletteMode::Auto => wf_color::RequestedMode::Auto,
                    wf_config::PaletteMode::Dark => wf_color::RequestedMode::Dark,
                    wf_config::PaletteMode::Light => wf_color::RequestedMode::Light,
                },
                variant: config.palette.scheme.clone(),
                contrast: config.palette.contrast,
                cache: config.palette.cache,
            }),
        });

        *wf_wallpaper::locks::lock(&inner.applied_anim) =
            (config.wallpaper.transition, config.wallpaper.duration_ms);

        let (tx, rx) = mpsc::channel::<Job>();
        let worker = Arc::clone(&inner);
        std::thread::spawn(move || worker_loop(worker, rx));
        Ok(Self { inner, queue: tx })
    }

    /// Enqueue a wallpaper change; newer requests supersede queued ones.
    /// `wallpaper_only` assigns and paints without generating a palette or
    /// rewriting the theme (used by seeding, which touches every workspace).
    pub fn set_wallpaper_with(
        &self,
        monitor: &str,
        workspace: &str,
        path: &str,
        seq: u64,
        wallpaper_only: bool,
    ) -> Result<ChainReport, String> {
        let (tx, rx) = mpsc::channel();
        self.queue
            .send(Job::Set {
                monitor: monitor.into(),
                workspace: workspace.into(),
                path: path.into(),
                seq,
                wallpaper_only,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())
    }

    pub fn wallpaper_degraded(&self) -> bool {
        // The current backend state, not the startup snapshot: after the
        // compositor goes away every paint is a no-op and `status` must say so.
        self.inner.engine.degraded()
    }

    /// Stop every external player (shutdown path). The players are children of
    /// this process; leaving them behind paints over a session with no daemon.
    pub fn stop_players(&self) {
        self.inner.engine.stop_all_players();
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    pub fn note_backend_change(&self) {
        self.inner.note_backend_change();
    }

    /// Assignment currently recorded for `(monitor, workspace)`.
    pub fn wallpaper_for(&self, monitor: &str, workspace: &str) -> Option<String> {
        self.inner.engine.get(monitor, workspace)
    }

    /// Name of the player that animated wallpapers use, when available.
    pub fn player_name(&self) -> Option<&'static str> {
        self.inner.engine.player_name()
    }

    pub fn wallpaper_backend_name(&self) -> &'static str {
        self.inner.engine.backend_name()
    }

    pub fn known_monitors(&self) -> Vec<String> {
        wf_wallpaper::locks::lock(&self.inner.known_monitors).clone()
    }

    pub fn first_monitor(&self) -> Option<String> {
        let mons = self.inner.engine.monitors();
        mons.into_iter().next().or_else(|| {
            wf_wallpaper::locks::lock(&self.inner.known_monitors)
                .first()
                .cloned()
        })
    }

    pub fn transition(&self) -> String {
        self.inner.engine.effect().name().into()
    }

    pub fn set_transition(&self, name: &str) -> Result<(), String> {
        Effect::from_name(name)
            .map(|e| self.inner.engine.set_effect(e))
            .ok_or_else(|| format!("unknown transition '{name}' (slide|fade|cut)"))
    }

    pub fn preview(&self, monitor: &str, path: &str) -> Result<(), String> {
        self.enqueue_preview(monitor, Some(path.to_string()))
    }

    pub fn preview_clear(&self, monitor: &str) -> Result<(), String> {
        self.enqueue_preview(monitor, None)
    }

    fn enqueue_preview(&self, monitor: &str, path: Option<String>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.queue
            .send(Job::Preview {
                monitor: monitor.to_string(),
                path,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// Regenerate the palette for the wallpaper that is currently assigned, so
    /// a restarted daemon can answer `palette get` / `theme get` and flip
    /// variants without waiting for the next `set`. The palette cache makes this
    /// cheap (a file read plus a hash).
    pub fn prime_palette(&self) {
        if self.last_palette().is_some() {
            return;
        }
        // Prime from the *visible* workspace, not the first mapping found: the
        // bar would otherwise open on another workspace's colours (seen live:
        // active ws 3, palette from ws 1).
        let active = wf_wallpaper::monitor::discover().unwrap_or_default();
        let path = active
            .iter()
            .find_map(|m| self.inner.engine.get(&m.name, &m.workspace.to_string()))
            .or_else(|| {
                self.inner
                    .engine
                    .monitors()
                    .into_iter()
                    .find_map(|m| self.inner.engine.workspaces_for(&m).into_values().next())
            });
        let Some(path) = path else {
            return;
        };
        let cfg = wf_wallpaper::locks::lock(&self.inner.palette_cfg).clone();
        let mode = self.inner.requested_mode();
        // The screen still shows the previous session's wallpaper for this
        // workspace; record it so the first switch animates from it and knows
        // its direction (it reported `Flat` otherwise).
        for m in &active {
            if let Some(showing) = self.inner.engine.get(&m.name, &m.workspace.to_string()) {
                self.inner.engine.seed_shown(&m.name, m.workspace, &showing);
            }
        }
        let input = self.inner.engine.palette_input(&path);
        let req = wf_color::PaletteRequest {
            image_path: Some(input.display().to_string()),
            color: None,
            mode,
            variant: cfg.variant.clone(),
            contrast: cfg.contrast,
            use_cache: cfg.cache,
            cache_dir: Some(self.inner.cache.clone()),
        };
        match wf_color::generate(&req) {
            Ok(palette) => {
                wf_wallpaper::locks::lock(&self.inner.last_colors).palette = Some(palette);
                eprintln!("wallfluxd: primed palette from {path}");
            }
            Err(e) => eprintln!("wallfluxd: prime_palette failed for {path}: {e}"),
        }
    }

    pub fn last_palette(&self) -> Option<wf_color::GeneratedPalette> {
        wf_wallpaper::locks::lock(&self.inner.last_colors)
            .palette
            .clone()
    }

    /// The explicit variant override (light/dark), if the user set one.
    pub fn variant_override(&self) -> Option<String> {
        wf_wallpaper::locks::lock(&self.inner.variant_override).clone()
    }

    /// Force the system variant, or return to automatic (`auto`).
    ///
    /// An explicit `light`/`dark` is persisted in the state file and takes
    /// precedence over `[palette] mode` until `theme set auto`, a daemon restart
    /// included. The palette is regenerated *before* `gsettings` is touched: an
    /// explicit set on a fresh daemon used to flip the desktop and then fail.
    pub fn set_variant(&self, variant: &str) -> Result<bool, String> {
        let (forced, override_value) = match variant {
            "light" => (Some(wf_theme::Variant::Light), Some("light")),
            "dark" => (Some(wf_theme::Variant::Dark), Some("dark")),
            "auto" => (None, None),
            other => {
                return Err(format!(
                    "variant must be light, dark or auto (got '{other}')"
                ))
            }
        };
        let target = match forced {
            Some(wf_theme::Variant::Light) => wf_color::RequestedMode::Light,
            Some(wf_theme::Variant::Dark) => wf_color::RequestedMode::Dark,
            None => self.inner.configured_mode(),
        };
        // Requires an existing palette: regenerate_forced reports "no palette
        // yet" before anything is written.
        let palette = self.regenerate_with(target)?;
        // Persist the choice (or its clearing) with the last resolved mode. If
        // the theme apply below fails partially, the user's explicit choice
        // still stands for later chains.
        let persisted_override = override_value.map(str::to_string);
        let mode = palette.active_mode.as_str().to_string();
        if let Err(e) = AppliedState::update(&self.inner.state_path, |state| {
            state.variant_override = persisted_override.clone();
            state.variant = mode.clone();
        }) {
            eprintln!("wallfluxd: cannot persist the variant choice: {e}");
        }
        *wf_wallpaper::locks::lock(&self.inner.variant_override) =
            override_value.map(str::to_string);

        // An explicit choice always writes the desktop preference (documented);
        // `auto` leaves ownership to the configured owner.
        if let Some(forced) = forced {
            let outcome = wf_wallpaper::locks::lock(&self.inner.applier).set_variant(forced);
            if !outcome.ok {
                return Err(outcome.detail);
            }
        }
        let report = self.apply_theme(&palette);
        wf_wallpaper::locks::lock(&self.inner.last_colors).palette = Some(palette);
        Ok(report.all_ok())
    }

    /// Regenerate the current palette in `mode` (used by `theme set`).
    fn regenerate_with(
        &self,
        mode: wf_color::RequestedMode,
    ) -> Result<wf_color::GeneratedPalette, String> {
        let last = self
            .last_palette()
            .ok_or_else(|| "no palette yet".to_string())?;
        let req = wf_color::PaletteRequest {
            image_path: file_or_none(&last.image_label),
            color: color_or_none(&last.image_label),
            mode,
            variant: last.variant.clone(),
            // Same contrast as the chain used, otherwise forcing a variant
            // produces colours the next apply of the same image would not.
            contrast: wf_wallpaper::locks::lock(&self.inner.palette_cfg).contrast,
            use_cache: true,
            cache_dir: Some(self.inner.cache.clone()),
        };
        let palette = wf_color::generate(&req).map_err(|e| e.to_string())?;
        wf_wallpaper::locks::lock(&self.inner.last_colors).palette = Some(palette.clone());
        Ok(palette)
    }

    /// Every effective template (built-in overrides, extras, include-only).
    pub fn template_list(&self) -> Vec<wf_theme::TemplateListEntry> {
        wf_wallpaper::locks::lock(&self.inner.applier).templates()
    }

    /// Re-run render + apply with the last palette.
    pub fn reapply_theme(&self) -> wf_theme::ApplyReport {
        let palette = self.last_palette();
        match palette {
            Some(palette) => self.apply_theme(&palette),
            None => wf_theme::ApplyReport {
                components: vec![wf_theme::ComponentResult {
                    name: "render",
                    ok: false,
                    detail: "no palette generated yet".into(),
                }],
                outputs: Vec::new(),
            },
        }
    }

    pub fn palette_cache_stats(&self) -> (usize, u64) {
        wf_color::PaletteCache::new(self.inner.cache.clone()).stats()
    }

    pub fn clear_palette_cache(&self) -> usize {
        wf_color::PaletteCache::new(self.inner.cache.clone()).clear()
    }

    pub fn poster_stats(&self) -> (usize, u64) {
        dir_stats(&self.inner.poster_dir, "jpg")
    }

    pub fn clear_posters(&self) -> usize {
        clear_dir(&self.inner.poster_dir, "jpg")
    }

    pub fn theme_bytes(&self) -> u64 {
        dir_stats(&wf_theme::theme_cache_dir(), "").1
    }

    pub fn clear_theme(&self) -> usize {
        clear_dir(&wf_theme::theme_cache_dir(), "")
    }

    /// Ask the paint thread to repaint the active workspace mapping
    /// (workspace watcher hook and `daemon.reload`).
    /// Fire-and-forget: the caller must not touch the compositor itself.
    pub fn apply_current(&self) {
        self.request_switch(crate::watch::Switch::default());
    }

    /// Apply a workspace switch reported by the compositor watcher.
    pub fn request_switch(&self, switch: crate::watch::Switch) {
        // Cancel an animation only when it is heading somewhere else: the queued
        // job would otherwise wait for it to finish, which is the delay a user
        // sees when switching twice in quick succession. A burst of events for
        // the switch that is already animating must not abort its own
        // transition (it used to, leaving a half-slid frame for a moment).
        let same_target = match (switch.monitor.as_deref(), switch.workspace) {
            (Some(monitor), Some(workspace)) => self.inner.engine.shows(monitor, workspace),
            _ => false,
        };
        if !same_target {
            self.inner.engine.request_repaint();
        }
        let _ = self.queue.send(Job::ApplyCurrent { switch });
    }

    /// Apply a reloaded config to the live engines.
    /// Apply a theme under the applier lock.
    ///
    /// One rule for every caller: the worker, `theme set` and `theme apply` all
    /// serialise here. The worker alone used to hold the lock for the whole
    /// apply while the RPC paths took a cloned `Arc` and ran concurrently, so
    /// two applies could write the same files (the shell SCSS is written in
    /// place, so a bar could read a half-written palette).
    fn apply_theme(&self, palette: &wf_color::GeneratedPalette) -> wf_theme::ApplyReport {
        wf_wallpaper::locks::lock(&self.inner.applier).apply(palette)
    }

    pub fn reconfigure(&self, config: &WallfluxConfig) {
        // Theme settings are baked into the Applier, so a reload has to rebuild
        // it: otherwise a new or edited `[templates.<name>]` entry keeps the
        // startup values until the daemon is restarted.
        let runner: std::sync::Arc<dyn wf_theme::Runner> =
            std::sync::Arc::new(wf_theme::RealRunner);
        let rebuilt =
            std::sync::Arc::new(wf_theme::Applier::new(theme_settings_for(config), runner));
        *wf_wallpaper::locks::lock(&self.inner.applier) = rebuilt;
        // A reload changes what a chain produces, so the memo must not answer
        // for it.
        wf_wallpaper::locks::lock(&self.inner.last_chain).clear();
        // Only when the file actually changed: a reload for an unrelated key must
        // not undo a transition picked at runtime through the CLI.
        let wanted = (config.wallpaper.transition, config.wallpaper.duration_ms);
        let mut applied = wf_wallpaper::locks::lock(&self.inner.applied_anim);
        if *applied != wanted {
            self.inner.engine.set_effect(effect_for(config));
            self.inner
                .engine
                .set_transition_ms(config.wallpaper.duration_ms);
            *applied = wanted;
        }
        *wf_wallpaper::locks::lock(&self.inner.autostart_theme) = config.daemon.autostart_theme;
        *wf_wallpaper::locks::lock(&self.inner.palette_cfg) = PaletteCfg {
            mode: match config.palette.mode {
                wf_config::PaletteMode::Auto => wf_color::RequestedMode::Auto,
                wf_config::PaletteMode::Dark => wf_color::RequestedMode::Dark,
                wf_config::PaletteMode::Light => wf_color::RequestedMode::Light,
            },
            variant: config.palette.scheme.clone(),
            contrast: config.palette.contrast,
            cache: config.palette.cache,
        };
    }
}

fn effect_for(config: &WallfluxConfig) -> Effect {
    match config.wallpaper.transition {
        wf_config::TransitionKind::Slide => Effect::Slide,
        wf_config::TransitionKind::Fade => Effect::Fade,
        wf_config::TransitionKind::None => Effect::Cut,
    }
}

fn variant_owner(config: &WallfluxConfig) -> Option<&'static str> {
    match config.theme.variant_mode {
        wf_config::VariantMode::Daemon => None,
        wf_config::VariantMode::None => Some("the session"),
        wf_config::VariantMode::Auto => detect_theming_shell(),
    }
}

/// Best-effort process scan for a shell that owns theming.
fn detect_theming_shell() -> Option<&'static str> {
    const SHELLS: [(&str, &str); 4] = [
        ("qs", "quickshell"),
        ("quickshell", "quickshell"),
        ("ags", "ags"),
        ("agsv", "ags"),
    ];
    let dir = std::fs::read_dir("/proc").ok()?;
    for entry in dir.flatten() {
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        for (process, label) in SHELLS {
            if comm == process {
                return Some(label);
            }
        }
    }
    None
}

fn theme_settings_for(config: &WallfluxConfig) -> wf_theme::ThemeSettings {
    let defaults = wf_theme::ThemeSettings::default();
    // Which template is rendered, where it goes and what happens afterwards is
    // the configuration's business: this only translates the keys.
    // Defaults are XDG user config locations, not "next to config.toml": that
    // directory is only the anchor for *relative* paths in the file.
    let xdg = wf_config::config_root();
    let kdeglobals = Some(if config.theme.kdeglobals.trim().is_empty() {
        xdg.join("kdeglobals")
    } else {
        PathBuf::from(config.theme.kdeglobals.trim())
    });
    let zellij_config = Some(if config.theme.zellij_config.trim().is_empty() {
        xdg.join("zellij/config.kdl")
    } else {
        PathBuf::from(config.theme.zellij_config.trim())
    });
    wf_theme::ThemeSettings {
        templates: template_specs(config),
        variant_owner: variant_owner(config),
        kdeglobals,
        zellij_config,
        hooks_cwd: Some(config.config_dir()),
        icon_theme: if config.theme.icons {
            defaults.icon_theme
        } else {
            None
        },
        cursor_theme: if config.theme.cursor {
            defaults.cursor_theme
        } else {
            None
        },
        ..defaults
    }
}

/// `[templates.<name>]` → renderer specs.
///
/// `input_path` defaults to `<templates_dir>/<name>` (or `<name>.<any>`), and a
/// relative path in the entry was already resolved against the config directory.
fn template_specs(config: &WallfluxConfig) -> Vec<wf_theme::TemplateSpec> {
    let dir = config.templates_dir();
    config
        .templates
        .iter()
        .map(|(name, spec)| wf_theme::TemplateSpec {
            name: name.clone(),
            input: spec
                .input_path
                .clone()
                .unwrap_or_else(|| default_template_file(&dir, name)),
            output: spec.output_path.clone(),
            index: spec.index,
            actions: wf_theme::Actions {
                in_place: spec.in_place,
                kdeglobals: spec
                    .kdeglobals
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| leak(s.trim())),
                zellij_select: spec
                    .zellij_select
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| leak(s.trim())),
            },
            pre_hook: spec.pre_hook.clone().filter(|s| !s.trim().is_empty()),
            post_hook: spec.post_hook.clone().filter(|s| !s.trim().is_empty()),
        })
        .collect()
}

/// `<dir>/<name>` if it exists, else the first `<dir>/<name>.<ext>`.
fn default_template_file(dir: &Path, name: &str) -> PathBuf {
    let exact = dir.join(name);
    if exact.is_file() {
        return exact;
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
    candidates.into_iter().next().unwrap_or(exact)
}

/// Scheme/theme names in an action arrive as a `&'static str` (they are read
/// once at startup and live for the process), so intern them here.
fn leak(text: &str) -> &'static str {
    Box::leak(text.to_string().into_boxed_str())
}

fn discover_monitors(engine: &Engine) -> Vec<String> {
    let mut out = engine.monitors();
    if let Ok(live) = wf_wallpaper::monitor::discover() {
        for m in live {
            if !out.contains(&m.name) {
                out.push(m.name);
            }
        }
    }
    out.sort();
    out
}

fn file_or_none(label: &str) -> Option<String> {
    Path::new(label).is_file().then(|| label.to_string())
}

fn color_or_none(label: &str) -> Option<String> {
    (!Path::new(label).exists()).then(|| label.to_string())
}

fn dir_stats(dir: &Path, ext: &str) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if !ext.is_empty() && e.path().extension().and_then(|x| x.to_str()) != Some(ext) {
                continue;
            }
            if e.path().is_file() {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (n, bytes)
}

fn clear_dir(dir: &Path, ext: &str) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if !ext.is_empty() && e.path().extension().and_then(|x| x.to_str()) != Some(ext) {
                continue;
            }
            if e.path().is_file() && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// What a batch of queued jobs asks for.
struct Drain {
    /// Newest `Set` (every other one is answered with its result).
    set_job: Option<Job>,
    superseded: Vec<mpsc::Sender<ChainReport>>,
    /// At least one repaint was queued.
    want_current: bool,
    /// Every switch queued in this batch, in arrival order
    /// (see [`Job::ApplyCurrent`]). One slot could only describe one monitor, so
    /// a simultaneous two-output change lost one side.
    switches: Vec<crate::watch::Switch>,
    /// A monitor was added or removed: re-discover instead of trusting caches.
    monitors_changed: bool,
    /// Newest preview per monitor.
    previews: Vec<PreviewJob>,
}

impl Drain {
    /// True when the batch cannot be attributed from the events alone: a
    /// hotplug, or any switch that does not name both monitor and workspace.
    fn needs_discovery(&self) -> bool {
        // A bare workspace event has no monitor; a default switch is a request
        // to re-read the active mapping (startup/`daemon.reload`). Create or
        // destroy of a workspace is only a hint, handled by
        // [`Drain::has_workspace_list_change`].
        self.monitors_changed
            || self.switches.iter().any(|s| {
                s.monitor.is_none() && (s.workspace.is_some() || !s.workspace_list_changed)
            })
    }

    /// A workspace was created/destroyed. On a single output the workspace
    /// events already describe everything; with several outputs another
    /// monitor's active workspace can change without its own event.
    fn has_workspace_list_change(&self) -> bool {
        self.switches.iter().any(|s| s.workspace_list_changed)
    }
}

/// Collapse queued jobs into the work that must run.
///
/// Split out of the worker loop so the rule that matters is testable: a `Set`
/// is a promise to paint and answer, so it is never dropped in favour of a
/// repaint. Dropping it used to hand the client a bogus channel error while the
/// paint had in fact happened.
fn drain(queued: Vec<Job>) -> Drain {
    let mut out = Drain {
        set_job: None,
        superseded: Vec::new(),
        want_current: false,
        switches: Vec::new(),
        monitors_changed: false,
        previews: Vec::new(),
    };
    for job in queued {
        match job {
            Job::Set { .. } => {
                if let Some(Job::Set { reply, .. }) = out.set_job.replace(job) {
                    out.superseded.push(reply);
                }
            }
            Job::ApplyCurrent { switch } => {
                out.want_current = true;
                out.monitors_changed |= switch.monitors_changed;
                out.switches.push(switch);
            }
            Job::Preview {
                monitor,
                path,
                reply,
            } => {
                if let Some(pos) = out.previews.iter().position(|p| p.monitor == monitor) {
                    let old = out.previews.remove(pos);
                    let _ = old.reply.send(Ok(()));
                }
                out.previews.push(PreviewJob {
                    monitor,
                    path,
                    reply,
                });
            }
        }
    }
    out
}

fn worker_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Job>) {
    // After a workspace repaint the mapping is re-asserted twice, spaced by
    // `settle/2`, to correct a paint that lost a race with the compositor's own
    // workspace animation. Those passes are scheduled here rather than on the
    // watcher thread: sleeping in the reader delayed every later event.
    let settle = crate::watch::settle();
    let mut reasserts_left: u8 = 0;
    let mut next_due: Option<Instant> = None;
    // Monitor list of the last switch, reused by the re-asserts: each discovery
    // is a fork+exec of `hyprctl` plus a JSON parse, and a switch used to spawn
    // it up to six times.
    let mut active: Vec<(String, i32)> = Vec::new();
    loop {
        let job = match next_due {
            None => match rx.recv() {
                Ok(job) => Some(job),
                Err(_) => break,
            },
            Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(job) => Some(job),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        let Some(first) = job else {
            // Deadline reached with nothing queued: re-assert the mapping with a
            // cut. This pass exists to correct a frame the compositor's own
            // workspace animation replaced with its pre-switch snapshot; the
            // engine skips it when the monitor is already showing the target.
            inner.apply_current_repaint(&active, true);
            inner.note_backend_change();
            reasserts_left = reasserts_left.saturating_sub(1);
            next_due = (reasserts_left > 0).then(|| Instant::now() + settle / 2);
            continue;
        };

        // Drain what is already queued. Sets coalesce to the newest one (every
        // waiter receives that result); repaints and previews are idempotent, so
        // the last one wins. A `Set` queued together with a repaint is always
        // run: it is a promise to paint that path and answer, and dropping its
        // reply sender used to hand the client a bogus "receiving on an empty
        // and disconnected channel" error while the paint had happened.
        let mut queued = vec![first];
        while let Ok(job) = rx.try_recv() {
            queued.push(job);
        }
        let plan = drain(queued);
        let needs_discovery = plan.needs_discovery();
        let soft_discovery = plan.has_workspace_list_change();
        let Drain {
            set_job,
            superseded,
            want_current,
            switches,
            monitors_changed,
            previews,
        } = plan;
        let ran_set = set_job.is_some();

        if let Some(job) = set_job {
            let report = match &job {
                Job::Set {
                    monitor,
                    workspace,
                    path,
                    wallpaper_only,
                    ..
                } => match inner.recently_done(&inner.chain_key(monitor, workspace, path)) {
                    Some(previous) => {
                        if std::env::var_os("WALLFLUX_DEBUG").is_some() {
                            eprintln!("wallflux: set skipped: identical chain ran moments ago");
                        }
                        previous
                    }
                    None => {
                        let key = inner.chain_key(monitor, workspace, path);
                        let report = run_chain(&inner, &job);
                        // A wallpaper-only assign says nothing about the palette
                        // or theme, so it must not be memoised as if the whole
                        // chain had run: the next workspace switch still has to
                        // bring the colours.
                        if !*wallpaper_only {
                            inner.record_chain(key, &report);
                        }
                        report
                    }
                },
                _ => unreachable!("set_job only holds Set jobs"),
            };
            if let Job::Set { reply, .. } = &job {
                let _ = reply.send(report.clone());
            }
            for w in superseded {
                let _ = w.send(report.clone());
            }
        }

        for PreviewJob {
            monitor,
            path,
            reply,
        } in previews
        {
            let result = match path {
                Some(path) => inner
                    .engine
                    .present(&monitor, None, &path)
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                // Preview clear: re-present the stored assignment (workspace "1"
                // preferred), or leave the screen alone when there is none.
                None => {
                    let stored = inner
                        .engine
                        .get(&monitor, "1")
                        .or_else(|| inner.engine.workspaces_for(&monitor).into_values().next());
                    match stored {
                        Some(path) => inner
                            .engine
                            .present(&monitor, None, &path)
                            .map(|_| ())
                            .map_err(|e| e.to_string()),
                        None => Ok(()),
                    }
                }
            };
            let _ = reply.send(result);
        }

        if want_current {
            // Only events that *name* their monitor can be attributed without
            // asking the compositor. A bare `workspace>>N` is emitted for every
            // monitor, and using the last focused monitor for it repainted the
            // wrong output (live-confirmed with two outputs). A hotplug changes
            // the monitor set, so it always re-discovers; a workspace
            // create/destroy only matters when there is another output whose
            // active workspace can change without its own event.
            if needs_discovery || (soft_discovery && active.len() > 1) {
                let discovered_now = wf_wallpaper::monitor::discover();
                match discovered_now {
                    Ok(mons) => {
                        active = mons.into_iter().map(|m| (m.name, m.workspace)).collect();
                        if monitors_changed {
                            // Drop sizes/caches for outputs that are gone, then
                            // re-read the sizes of the ones that remain.
                            let present: Vec<String> =
                                active.iter().map(|(m, _)| m.clone()).collect();
                            inner.engine.retain_monitors(&present);
                            inner.engine.refresh_sizes();
                        }
                        inner.set_known_monitors(
                            &active.iter().map(|(m, _)| m.clone()).collect::<Vec<_>>(),
                        );
                        let _ = inner.engine.apply_current_known(&active);
                        sync_theme_to_active(&inner, &active);
                    }
                    Err(e) => {
                        // A transient `hyprctl` failure must not replace the
                        // active mapping with an empty list (that would forget
                        // every monitor's state on the next hotplug event).
                        debug_pipeline(&format!(
                            "discovery failed ({e}); keeping the previous active mapping"
                        ));
                    }
                }
            } else {
                // Several outputs can change in one batch; apply every named
                // switch, newest per monitor last.
                let mut named: Vec<(String, i32)> = Vec::new();
                for switch in &switches {
                    let (Some(monitor), Some(workspace)) = (&switch.monitor, switch.workspace)
                    else {
                        continue;
                    };
                    named.retain(|(m, _)| m != monitor);
                    named.push((monitor.clone(), workspace));
                }
                for (monitor, workspace) in &named {
                    if let Some(entry) = active.iter_mut().find(|(m, _)| m == monitor) {
                        entry.1 = *workspace;
                    } else {
                        active.push((monitor.clone(), *workspace));
                    }
                    let _ = inner
                        .engine
                        .apply_current_known(&[(monitor.clone(), *workspace)]);
                }
                sync_theme_to_active(&inner, &active);
            }
            inner.note_backend_change();
            if std::env::var_os("WALLFLUX_DEBUG").is_some() {
                eprintln!("wallflux[worker]: switch -> {active:?}");
            }
            reasserts_left = 2;
            next_due = Some(Instant::now() + settle / 2);
        } else if ran_set {
            reasserts_left = 0;
            next_due = None;
        }
    }
}

impl Inner {
    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    fn note_backend_change(&self) {
        let degraded = self.engine.degraded();
        if self.backend_was_degraded.swap(degraded, Ordering::SeqCst) != degraded {
            self.hub.publish(
                wf_ipc::events::ENGINE_STATUS_CHANGED,
                serde_json::json!({
                    "engine": "wallpaper",
                    "status": if degraded { "degraded" } else { "ready" },
                }),
            );
        }
    }

    /// Mode configured by `[palette] mode` (ignores an explicit override).
    fn configured_mode(&self) -> wf_color::RequestedMode {
        wf_wallpaper::locks::lock(&self.palette_cfg).mode
    }

    /// Mode a chain must generate: an explicit override beats the config.
    fn requested_mode(&self) -> wf_color::RequestedMode {
        match wf_wallpaper::locks::lock(&self.variant_override).as_deref() {
            Some("light") => wf_color::RequestedMode::Light,
            Some("dark") => wf_color::RequestedMode::Dark,
            _ => self.configured_mode(),
        }
    }

    /// Replace the cached monitor list after a successful discovery, so
    /// `known_monitors`/`first_monitor` do not keep naming an unplugged output.
    fn set_known_monitors(&self, monitors: &[String]) {
        let mut known = wf_wallpaper::locks::lock(&self.known_monitors);
        known.clear();
        known.extend(monitors.iter().cloned());
    }

    /// Config fingerprint for the idempotence memo (any `[theme]`/`[palette]`
    /// change must invalidate it, or a reload would be silently ignored).
    fn config_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let cfg = wf_wallpaper::locks::lock(&self.palette_cfg).clone();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!(
            "{}|{}|{}|{}|{:?}",
            cfg.variant,
            cfg.cache,
            cfg.contrast,
            *wf_wallpaper::locks::lock(&self.autostart_theme),
            *wf_wallpaper::locks::lock(&self.variant_override),
        )
        .hash(&mut h);
        h.finish()
    }

    /// `Some(report)` when this exact job just ran and does not need to run again.
    fn chain_key(&self, monitor: &str, workspace: &str, path: &str) -> ChainKey {
        ChainKey {
            monitor: monitor.to_string(),
            workspace: workspace.to_string(),
            path: path.to_string(),
            config: self.config_fingerprint(),
        }
    }

    /// Mode of the palette currently applied (empty when none yet).
    fn last_mode(&self) -> String {
        wf_wallpaper::locks::lock(&self.last_colors)
            .palette
            .as_ref()
            .map(|p| p.active_mode.as_str().to_string())
            .unwrap_or_default()
    }

    fn recently_done(&self, key: &ChainKey) -> Option<ChainReport> {
        wf_wallpaper::locks::lock(&self.last_chain).hit(key, std::time::Instant::now())
    }

    fn record_chain(&self, key: ChainKey, report: &ChainReport) {
        wf_wallpaper::locks::lock(&self.last_chain).record(
            key,
            report.clone(),
            std::time::Instant::now(),
        );
    }

    /// Repaint the mapping for `active`, which the caller discovered once.
    /// Runs only on the paint thread. `force` repaints even when the monitor is
    /// already showing the target and uses `Cut` (a correction, not a
    /// transition).
    fn apply_current_repaint(&self, active: &[(String, i32)], force: bool) {
        if active.is_empty() {
            // Degraded (no compositor): fall back to whatever the engine knows.
            self.engine.apply_current();
            return;
        }
        self.engine.repaint_active(
            active,
            force.then_some(wf_wallpaper::transition::Effect::Cut),
        );
    }
}

fn run_chain(inner: &Inner, job: &Job) -> ChainReport {
    let Job::Set {
        monitor,
        workspace,
        path,
        seq,
        wallpaper_only,
        ..
    } = job
    else {
        unreachable!("run_chain is only called for Set jobs")
    };
    let t0 = Instant::now();
    let base = ChainReport {
        monitor: monitor.clone(),
        workspace: workspace.clone(),
        path: path.clone(),
        palette_ok: false,
        palette_ran: false,
        palette_mode: String::new(),
        palette_cached: false,
        theme_ok: false,
        variant: String::new(),
        degraded: inner.engine.degraded(),
        failed_stage: String::new(),
        failed_detail: String::new(),
    };

    // Stage 1: wallpaper.
    let outcome = match inner.engine.set_wallpaper(monitor, workspace, path) {
        Ok(o) => o,
        Err(e) => {
            return ChainReport {
                failed_stage: "wallpaper".into(),
                failed_detail: e.to_string(),
                ..base
            };
        }
    };
    let wallpaper_stage = StageOutcome {
        ok: true,
        detail: outcome.path.display().to_string(),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    };

    persist_wallpaper_state(&inner.state_path, monitor, workspace, path);

    if *wallpaper_only {
        // Neither stage ran, so neither may be reported as applied: clients use
        // `palette` to decide whether to reload colours.
        return ChainReport {
            palette_ok: false,
            palette_mode: inner.last_mode(),
            theme_ok: false,
            ..base
        };
    }

    palette_then_theme(
        inner,
        base,
        &outcome.palette_path,
        Some(*seq),
        wallpaper_stage,
    )
}

/// Stages 2 and 3 for a wallpaper that is already on screen: palette from
/// `input`, then the theme chain.
///
/// Split out of [`run_chain`] so a workspace switch can follow its wallpaper with
/// the matching colours in the same job, instead of waiting for a client to call
/// `set` again (that round trip was ~1 s and repainted the transition a second
/// time).
fn palette_then_theme(
    inner: &Inner,
    base: ChainReport,
    input: &Path,
    seq: Option<u64>,
    wallpaper_stage: StageOutcome,
) -> ChainReport {
    if !*wf_wallpaper::locks::lock(&inner.autostart_theme) {
        return ChainReport {
            palette_ok: false,
            failed_stage: "color".into(),
            failed_detail: "autostart_theme disabled".into(),
            ..base
        };
    }
    let cfg = wf_wallpaper::locks::lock(&inner.palette_cfg).clone();
    let req = wf_color::PaletteRequest {
        image_path: Some(input.display().to_string()),
        color: None,
        mode: inner.requested_mode(),
        variant: cfg.variant.clone(),
        contrast: cfg.contrast,
        use_cache: cfg.cache,
        cache_dir: Some(inner.cache.clone()),
    };
    let t1 = Instant::now();
    let palette = match wf_color::generate(&req) {
        Ok(p) => p,
        Err(e) => {
            persist_pipeline(
                &inner.state_path,
                seq,
                None,
                wallpaper_stage,
                failed("color", &e.to_string()),
                failed("theme", "skipped"),
            );
            return ChainReport {
                failed_stage: "color".into(),
                failed_detail: e.to_string(),
                ..base
            };
        }
    };
    if t1.elapsed() > PALETTE_BUDGET {
        persist_pipeline(
            &inner.state_path,
            seq,
            None,
            wallpaper_stage,
            failed("color", "palette budget exceeded"),
            failed("theme", "skipped"),
        );
        return ChainReport {
            failed_stage: "color".into(),
            failed_detail: "palette budget exceeded".into(),
            ..base
        };
    }
    let palette_stage = StageOutcome {
        ok: true,
        detail: format!("{} (cached: {})", palette.source.hex(), palette.from_cache),
        elapsed_ms: t1.elapsed().as_millis() as u64,
    };
    wf_wallpaper::locks::lock(&inner.last_colors).palette = Some(palette.clone());

    // Stage 3: theme.
    let t2 = Instant::now();
    // Same lock every other apply takes; the worker is the single writer of
    // theme files, so this also keeps a concurrent `theme set` out of the way.
    let report = wf_wallpaper::locks::lock(&inner.applier).apply(&palette);
    if t2.elapsed() > THEME_BUDGET {
        persist_pipeline(
            &inner.state_path,
            seq,
            Some(palette.active_mode.as_str()),
            wallpaper_stage,
            palette_stage,
            failed("theme", "theme budget exceeded"),
        );
        return ChainReport {
            palette_ok: true,
            palette_ran: true,
            palette_mode: palette.active_mode.as_str().into(),
            palette_cached: palette.from_cache,
            failed_stage: "theme".into(),
            failed_detail: "theme budget exceeded".into(),
            ..base
        };
    }
    let theme_ok = report.all_ok();
    let theme_stage = StageOutcome {
        ok: theme_ok,
        detail: report
            .components
            .iter()
            .map(|c| format!("{}:{}", c.name, if c.ok { "ok" } else { "fail" }))
            .collect::<Vec<_>>()
            .join(","),
        elapsed_ms: t2.elapsed().as_millis() as u64,
    };
    persist_pipeline(
        &inner.state_path,
        seq,
        Some(palette.active_mode.as_str()),
        wallpaper_stage,
        palette_stage,
        theme_stage,
    );

    ChainReport {
        palette_ok: true,
        palette_mode: palette.active_mode.as_str().into(),
        palette_cached: palette.from_cache,
        theme_ok,
        variant: palette.active_mode.as_str().into(),
        failed_stage: if theme_ok {
            String::new()
        } else {
            "theme".into()
        },
        failed_detail: if theme_ok {
            String::new()
        } else {
            report
                .components
                .iter()
                .filter(|c| !c.ok)
                .map(|c| format!("{}: {}", c.name, c.detail))
                .collect::<Vec<_>>()
                .join("; ")
        },
        ..base
    }
}

/// Follow a workspace repaint with the palette and theme of what is now on
/// screen, and record the chain so a client that reacts to the same switch (a
/// shell calling `wallflux set` for the visible wallpaper) is free: it neither
/// repaints — a second transition — nor regenerates the palette.
fn sync_theme_to_active(inner: &Inner, changed: &[(String, i32)]) {
    for (name, workspace) in changed {
        let ws = workspace.to_string();
        let Some(path) = inner.engine.get(name, &ws) else {
            continue;
        };
        let key = inner.chain_key(name, &ws, &path);
        if inner.recently_done(&key).is_some() {
            continue;
        }
        let input = inner.engine.palette_input(&path);
        let base = ChainReport {
            monitor: name.clone(),
            workspace: ws.clone(),
            path: path.clone(),
            palette_ok: false,
            palette_ran: false,
            palette_mode: String::new(),
            palette_cached: false,
            theme_ok: false,
            variant: String::new(),
            degraded: inner.engine.degraded(),
            failed_stage: String::new(),
            failed_detail: String::new(),
        };
        let wallpaper_stage = StageOutcome {
            ok: true,
            detail: path.clone(),
            elapsed_ms: 0,
        };
        let t0 = Instant::now();
        let report = palette_then_theme(inner, base, &input, None, wallpaper_stage);
        if std::env::var_os("WALLFLUX_DEBUG").is_some() {
            eprintln!(
                "wallflux: ws {ws} palette+theme in {} ms (palette ok: {}, theme ok: {})",
                t0.elapsed().as_millis(),
                report.palette_ok,
                report.theme_ok
            );
        }
        inner.record_chain(key, &report);
    }
}

fn debug_pipeline(msg: &str) {
    if std::env::var_os("WALLFLUX_DEBUG").is_some() {
        eprintln!("wallflux: {msg}");
    }
}

fn failed(stage: &str, detail: &str) -> StageOutcome {
    let _ = stage;
    StageOutcome {
        ok: false,
        detail: detail.into(),
        elapsed_ms: 0,
    }
}

fn persist_wallpaper_state(state_path: &Path, monitor: &str, workspace: &str, path: &str) {
    let _ = AppliedState::update(state_path, |state| {
        state
            .wallpapers
            .entry(monitor.to_string())
            .or_default()
            .insert(workspace.to_string(), path.to_string());
    });
}

fn persist_pipeline(
    state_path: &Path,
    seq: Option<u64>,
    variant: Option<&str>,
    wallpaper: StageOutcome,
    palette: StageOutcome,
    theme: StageOutcome,
) {
    let _ = AppliedState::update(state_path, |state| {
        // A switch-driven chain has no client sequence; leaving the recorded
        // one alone keeps `last_pipeline.seq` monotonic for clients that order
        // by it.
        if let Some(seq) = seq {
            state.last_pipeline = wf_state::PipelineSummary {
                wallpaper,
                palette,
                theme,
                seq,
                finished_ms: now_ms(),
            };
        }
        if let Some(variant) = variant {
            state.variant = variant.to_string();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{ChainKey, ChainMemo, IDEMPOTENCE_WINDOW};
    use std::time::{Duration, Instant};

    fn key(path: &str) -> ChainKey {
        ChainKey {
            monitor: "HDMI-A-1".into(),
            workspace: "5".into(),
            path: path.into(),
            config: 7,
        }
    }

    fn report(path: &str) -> super::ChainReport {
        super::ChainReport {
            monitor: "HDMI-A-1".into(),
            workspace: "5".into(),
            path: path.into(),
            palette_ok: true,
            palette_ran: true,
            palette_mode: "dark".into(),
            palette_cached: true,
            theme_ok: true,
            variant: "dark".into(),
            degraded: false,
            failed_stage: String::new(),
            failed_detail: String::new(),
        }
    }

    /// A `Set` queued with a workspace repaint must still run and still answer:
    /// the repaint used to win and drop the reply sender, so the client saw
    /// "receiving on an empty and disconnected channel" after a successful paint.
    #[test]
    fn a_set_survives_a_queued_repaint() {
        use super::{drain, Job};
        let (tx, _rx) = std::sync::mpsc::channel();
        let jobs = vec![
            Job::Set {
                monitor: "DP-1".into(),
                workspace: "2".into(),
                path: "/a.png".into(),
                seq: 1,
                wallpaper_only: false,
                reply: tx,
            },
            Job::ApplyCurrent {
                switch: crate::watch::Switch::default(),
            },
        ];
        let plan = drain(jobs);
        assert!(plan.set_job.is_some(), "the Set must not be dropped");
        assert!(plan.want_current, "the repaint must still happen");
        assert!(plan.superseded.is_empty());
    }

    /// Several queued sets collapse to the newest, and every waiter is answered.
    #[test]
    fn queued_sets_collapse_and_all_waiters_are_answered() {
        use super::{drain, Job};
        let mk = |path: &str| {
            let (tx, _rx) = std::sync::mpsc::channel();
            Job::Set {
                monitor: "DP-1".into(),
                workspace: "2".into(),
                path: path.into(),
                seq: 1,
                wallpaper_only: false,
                reply: tx,
            }
        };
        let plan = drain(vec![mk("/a.png"), mk("/b.png")]);
        assert_eq!(plan.superseded.len(), 1, "the older set is superseded");
        match plan.set_job.unwrap() {
            Job::Set { path, .. } => assert_eq!(path, "/b.png"),
            _ => panic!("expected the newest set"),
        }
    }

    /// A bare `workspace>>N` must not be folded into an older named switch: it
    /// can describe another output, and the worker has to re-discover instead.
    #[test]
    fn a_bare_workspace_event_forces_discovery() {
        use super::{drain, Job};
        use crate::watch::Switch;
        let jobs = vec![
            Job::ApplyCurrent {
                switch: Switch {
                    monitor: Some("DP-1".into()),
                    workspace: Some(1),
                    monitors_changed: false,
                    workspace_list_changed: false,
                },
            },
            Job::ApplyCurrent {
                switch: Switch {
                    monitor: None,
                    workspace: Some(5),
                    monitors_changed: false,
                    workspace_list_changed: false,
                },
            },
        ];
        let plan = drain(jobs);
        assert!(
            plan.needs_discovery(),
            "bare workspace event was coalesced away"
        );
        assert!(!plan.monitors_changed);
    }

    /// A workspace create/destroy is a soft hint: it only forces discovery when
    /// more than one output exists (the worker checks `active.len()`).
    #[test]
    fn a_workspace_list_change_is_a_soft_discovery_hint() {
        use super::{drain, Job};
        use crate::watch::Switch;
        let plan = drain(vec![Job::ApplyCurrent {
            switch: Switch {
                monitor: None,
                workspace: None,
                monitors_changed: false,
                workspace_list_changed: true,
            },
        }]);
        assert!(plan.has_workspace_list_change());
        assert!(!plan.needs_discovery());
    }

    /// A monitor hotplug always re-discovers, even without a workspace.
    #[test]
    fn a_monitor_event_forces_discovery() {
        use super::{drain, Job};
        use crate::watch::Switch;
        let plan = drain(vec![Job::ApplyCurrent {
            switch: Switch {
                monitor: None,
                workspace: None,
                monitors_changed: true,
                workspace_list_changed: false,
            },
        }]);
        assert!(plan.monitors_changed);
        assert!(plan.needs_discovery());
    }

    /// The single-monitor fast path stays available: a switch that names its
    /// monitor needs no `hyprctl` call.
    #[test]
    fn a_named_switch_does_not_force_discovery() {
        use super::{drain, Job};
        use crate::watch::Switch;
        let plan = drain(vec![Job::ApplyCurrent {
            switch: Switch {
                monitor: Some("DP-1".into()),
                workspace: Some(3),
                monitors_changed: false,
                workspace_list_changed: false,
            },
        }]);
        assert!(!plan.needs_discovery());
        assert_eq!(plan.switches.first().and_then(|s| s.workspace), Some(3));
    }

    #[test]
    fn memo_keeps_one_entry_per_monitor() {
        let now = Instant::now();
        let mut memo = ChainMemo::default();
        memo.record(key("/a.png"), report("/a.png"), now);
        let other = ChainKey {
            monitor: "DP-2".into(),
            ..key("/b.png")
        };
        memo.record(other.clone(), report("/b.png"), now);
        // Recording the second monitor must not evict the first.
        assert!(memo.hit(&key("/a.png"), now).is_some());
        assert!(memo.hit(&other, now).is_some());
    }

    /// A shell applies a wallpaper and its debounce re-asks ~1 s later; the
    /// second call must not rewrite every theme file again.
    #[test]
    fn identical_chain_is_free_within_the_window() {
        let now = Instant::now();
        let mut memo = ChainMemo::default();
        assert!(memo.hit(&key("/w/a.jpg"), now).is_none());
        memo.record(key("/w/a.jpg"), report("/w/a.jpg"), now);

        let later = now + Duration::from_millis(900);
        let hit = memo.hit(&key("/w/a.jpg"), later).expect("repeat is a hit");
        assert_eq!(hit.path, "/w/a.jpg");
        assert!(hit.palette_ok && hit.theme_ok);
    }

    #[test]
    fn memo_expires_and_ignores_other_targets() {
        let now = Instant::now();
        let mut memo = ChainMemo::default();
        memo.record(key("/w/a.jpg"), report("/w/a.jpg"), now);

        // Past the window: asking again on purpose must re-apply.
        let stale = now + IDEMPOTENCE_WINDOW + Duration::from_millis(1);
        assert!(memo.hit(&key("/w/a.jpg"), stale).is_none());
        // Different wallpaper, workspace or config: never a hit.
        assert!(memo.hit(&key("/w/b.jpg"), now).is_none());
        let mut other_ws = key("/w/a.jpg");
        other_ws.workspace = "6".into();
        assert!(memo.hit(&other_ws, now).is_none());
        let mut other_cfg = key("/w/a.jpg");
        other_cfg.config = 8;
        assert!(memo.hit(&other_cfg, now).is_none());

        // A reload clears it.
        memo.clear();
        assert!(memo.hit(&key("/w/a.jpg"), now).is_none());
    }
}
