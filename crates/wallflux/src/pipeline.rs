//! The application workflow: wallpaper → palette → JSON → templates.
//!
//! One worker thread owns the chain. Painting must happen on the thread that
//! created the Wayland surfaces (a paint from another thread never reaches the
//! screen), so every wallpaper job is queued to it. Concurrent `wallpaper.set`
//! calls coalesce: the worker drains the queue, applies the newest request and
//! answers every waiter. A slow palette render therefore never wedges the IPC
//! accept loop.
//!
//! The worker also schedules the two post-switch re-asserts: painting during
//! the compositor's own workspace animation can lose the frame, so the mapping
//! is re-applied with a cut once the animation settled.

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wallflux_colors::{Palette, RequestedMode, Source};
use wallflux_core::{Config, TransitionKind};
use wallflux_wallpaper::player::MpvpaperPlayer;
use wallflux_wallpaper::transition::Effect;
use wallflux_wallpaper::{watch::Switch, Engine};

use crate::app;
use crate::ipc::EventHub;
use crate::state::{AppliedState, PipelineSummary, StageOutcome};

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
    /// False when the palette/templates were deliberately skipped
    /// (`wallpaper_only`): the caller must not announce a palette change.
    pub palette_ran: bool,
    pub palette_ok: bool,
    pub palette_mode: String,
    pub palette_cached: bool,
    pub theme_ok: bool,
    pub variant: String,
    pub degraded: bool,
    pub failed_stage: String,
    pub failed_detail: String,
}

/// Work for the paint thread.
enum Job {
    /// Apply a wallpaper and run the palette/template chain. With
    /// `wallpaper_only`, the color stages are skipped: seeding assigns many
    /// workspaces and must not rewrite themes ten times.
    Set {
        monitor: String,
        workspace: String,
        path: String,
        seq: u64,
        wallpaper_only: bool,
        reply: mpsc::Sender<ChainReport>,
    },
    /// Repaint the currently active workspace mapping. `switch` carries what the
    /// compositor event already said; when it names a monitor and workspace the
    /// worker needs no `hyprctl` call at all.
    ApplyCurrent { switch: Switch },
    /// Paint the active mapping unconditionally (daemon startup): a fresh
    /// process owns no layer surface, so the previous instance's wallpaper is
    /// gone even though the assignments already name the target.
    StartupPaint,
    /// Paint a preview on the paint thread. `path: None` re-presents the saved
    /// assignment (preview clear).
    Preview {
        monitor: String,
        path: Option<String>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    /// Shutdown: stop after the job that is running, so no paint can start
    /// after the players were stopped (which would orphan a player).
    Stop,
}

pub struct Pipeline {
    inner: Arc<Inner>,
    queue: mpsc::Sender<Job>,
}

struct Inner {
    engine: Engine,
    hub: Arc<EventHub>,
    /// The live configuration; `daemon.reload` replaces it.
    config: Mutex<Config>,
    state_path: PathBuf,
    poster_dir: PathBuf,
    /// The palette currently published (set by any chain).
    last_palette: Mutex<Option<Palette>>,
    /// Serialises "decide the palette and publish it": the worker, the startup
    /// pass and `theme set` (an RPC thread) all generate, export and render.
    /// Without it two publishes interleave, leaving `palette.json` and
    /// `last_palette` describing different wallpapers and running hooks twice.
    publish_lock: Mutex<()>,
    /// Explicit `theme set light|dark`; `None` follows `[theme] variant_mode`.
    variant_override: Mutex<Option<String>>,
    known_monitors: Mutex<Vec<String>>,
    /// Animation settings last applied to the engine, so a reload only
    /// re-applies them when the file actually changed (a runtime
    /// `wallpaper transition` choice must survive an unrelated reload).
    applied_anim: Mutex<(TransitionKind, u64)>,
    /// Last reported compositor availability, to publish transitions only.
    backend_was_degraded: AtomicBool,
    /// The worker thread, observed on shutdown so it does not paint after the
    /// players were stopped (which would orphan one).
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Shutdown was requested: the worker must not start another paint.
    stopping: AtomicBool,
}

/// One queued preview: the newest per monitor wins.
struct PreviewJob {
    monitor: String,
    path: Option<String>,
    reply: mpsc::Sender<Result<(), String>>,
}

impl Pipeline {
    pub fn new(
        config: &Config,
        state_path: PathBuf,
        hub: Arc<EventHub>,
        variant_override: Option<String>,
    ) -> Result<Self, String> {
        app::wallpapers_dir(config).map_err(|e| e.to_string())?;
        let poster_dir = wallflux_core::paths::cache_dir().join("posters");
        std::fs::create_dir_all(&poster_dir).map_err(|e| e.to_string())?;

        let engine = Engine::open(
            &config.wallpapers_dir(),
            poster_dir.clone(),
            Arc::new(MpvpaperPlayer::default()),
            wallflux_wallpaper::backend::default_backend(),
        )
        .map_err(|e| e.to_string())?;
        engine.refresh_sizes();
        engine.set_effect(effect_for(config.wallpaper.transition));
        engine.set_transition_ms(config.wallpaper.duration_ms);
        engine.preload_all(config.wallpaper.preload_threads);

        let known_monitors = discover_monitors(&engine);
        let inner = Arc::new(Inner {
            backend_was_degraded: AtomicBool::new(engine.degraded()),
            hub,
            config: Mutex::new(config.clone()),
            engine,
            state_path,
            poster_dir,
            last_palette: Mutex::new(None),
            publish_lock: Mutex::new(()),
            variant_override: Mutex::new(variant_override),
            known_monitors: Mutex::new(known_monitors),
            applied_anim: Mutex::new((config.wallpaper.transition, config.wallpaper.duration_ms)),
            worker: Mutex::new(None),
            stopping: AtomicBool::new(false),
        });

        let (tx, rx) = mpsc::channel::<Job>();
        let worker = Arc::clone(&inner);
        let handle = std::thread::spawn(move || worker_loop(worker, rx));
        *wallflux_wallpaper::locks::lock(&inner.worker) = Some(handle);
        Ok(Self { inner, queue: tx })
    }

    /// Enqueue a wallpaper change; newer requests supersede queued ones.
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

    /// Stop the paint thread, then every external player (shutdown path).
    ///
    /// The worker is joined first: a paint that started before the stop could
    /// otherwise spawn a player after it, and nothing would ever reap it.
    /// Everything queued behind the current job is dropped (the process is
    /// going away; waiters get a channel error).
    pub fn stop_players(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        let handle = wallflux_wallpaper::locks::lock(&self.inner.worker).take();
        let _ = self.queue.send(Job::Stop);
        // Give a paint that is already running the chance to finish, but never
        // block shutdown behind a hook (which can take its 10 s timeout). A
        // paint that starts after the flag is set is skipped, so the final
        // sweep below cannot miss a player.
        if let Some(handle) = &handle {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.inner.engine.stop_all_players();
        // The worker exits on its own; its final sweep reaps anything it
        // managed to start in the window above.
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    pub fn note_backend_change(&self) {
        self.inner.note_backend_change();
    }

    /// Assignments recorded by the wallpaper engine.
    pub fn monitors(&self) -> Vec<String> {
        self.inner.engine.monitors()
    }

    pub fn workspaces_for(&self, monitor: &str) -> std::collections::BTreeMap<String, String> {
        self.inner.engine.workspaces_for(monitor)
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
        wallflux_wallpaper::locks::lock(&self.inner.known_monitors).clone()
    }

    pub fn first_monitor(&self) -> Option<String> {
        let mons = self.inner.engine.monitors();
        mons.into_iter().next().or_else(|| {
            wallflux_wallpaper::locks::lock(&self.inner.known_monitors)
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
            .ok_or_else(|| format!("unknown transition '{name}' (slide|fade|none)"))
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

    /// Regenerate and publish the palette for what is on screen, so a restarted
    /// daemon can answer `theme get` and flip variants before the next `set`.
    /// The palette cache makes this cheap (a file read plus a hash).
    pub fn prime_palette(&self) {
        // The whole decision is made under the publish lock: a client `set`
        // that wins the race must not be overwritten by the priming pass with
        // the pre-`set` wallpaper's palette.
        let _publish = wallflux_wallpaper::locks::lock(&self.inner.publish_lock);
        if self.last_palette().is_some() {
            return;
        }
        // Prime from the *visible* workspace, not the first mapping found: the
        // bar would otherwise open on another workspace's colours.
        let active = wallflux_wallpaper::monitor::discover().unwrap_or_default();
        let visible =
            |name: &str, workspace: i32| self.inner.engine.get(name, &workspace.to_string());
        let path = active
            .iter()
            .find_map(|m| visible(&m.name, m.workspace))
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
        // Record what the compositor is showing: the first forced paint then
        // has a frame cache entry instead of decoding twice, and a redundant
        // repaint of the same mapping is skipped. (A switch does not animate:
        // the compositor animates it, and the paint cuts.) Also under the lock:
        // the worker must not have painted a newer target in between.
        for m in &active {
            if let Some(showing) = visible(&m.name, m.workspace) {
                self.inner.engine.seed_shown(&m.name, m.workspace, &showing);
            }
        }
        let config = self.inner.config_snapshot();
        let mode = self.inner.requested_mode(&config);
        let input = self.inner.engine.palette_input(&path);
        match app::generate(&config, Source::Image(input), mode, None) {
            Ok(palette) => {
                let published = app::publish(&config, &palette);
                eprintln!(
                    "wallfluxd: primed palette from {path} ({} templates, theme ok: {})",
                    published.outputs.len(),
                    published.all_ok()
                );
                *wallflux_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
            }
            Err(e) => eprintln!("wallfluxd: cannot prime the palette from {path}: {e}"),
        }
    }

    /// First pass of a new process: regenerate the palette for what is on
    /// screen and paint the active mapping (the previous instance's layer
    /// surfaces died with it). Runs after the socket is ready so a slow decode
    /// or hook cannot delay startup.
    pub fn startup_chain(&self) {
        self.prime_palette();
        let _ = self.queue.send(Job::StartupPaint);
    }

    pub fn last_palette(&self) -> Option<Palette> {
        wallflux_wallpaper::locks::lock(&self.inner.last_palette).clone()
    }

    /// The explicit variant override (light/dark), if the user set one.
    pub fn variant_override(&self) -> Option<String> {
        wallflux_wallpaper::locks::lock(&self.inner.variant_override).clone()
    }

    /// The configured variant mode (`auto`/`dark`/`light`).
    pub fn variant_mode(&self) -> String {
        self.inner
            .config_snapshot()
            .theme
            .variant_mode
            .as_str()
            .into()
    }

    /// Force the light or dark variant, or return to automatic (`auto`).
    ///
    /// An explicit choice is persisted in the state file and takes precedence
    /// over `[theme] variant_mode` until `theme set auto`, a restart included.
    /// The palette is regenerated and published before anything is persisted, so
    /// a failed publish cannot leave the state claiming a variant that was never
    /// written.
    pub fn set_variant(&self, variant: &str) -> Result<bool, String> {
        let forced = match variant {
            "light" => Some(RequestedMode::Light),
            "dark" => Some(RequestedMode::Dark),
            "auto" => None,
            other => {
                return Err(format!(
                    "variant must be light, dark or auto (got '{other}')"
                ))
            }
        };
        let config = self.inner.config_snapshot();
        let _publish = wallflux_wallpaper::locks::lock(&self.inner.publish_lock);
        let last = self
            .last_palette()
            .ok_or_else(|| "no palette yet; set a wallpaper first".to_string())?;
        let mode = forced.unwrap_or_else(|| app::variant_mode(&config));
        let palette = app::generate(&config, last.origin.source(), mode, Some(true))
            .map_err(|e| e.to_string())?;
        let published = app::publish(&config, &palette);
        let resolved = palette.active_mode.as_str().to_string();
        if let Err(e) = AppliedState::update(&self.inner.state_path, |state| {
            state.variant_override = forced.map(|_| variant.to_string());
            state.variant = resolved.clone();
        }) {
            eprintln!("wallfluxd: cannot persist the variant choice: {e}");
        }
        *wallflux_wallpaper::locks::lock(&self.inner.variant_override) =
            forced.map(|_| variant.to_string());
        *wallflux_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
        Ok(published.all_ok())
    }

    /// The live configuration (a snapshot for the caller).
    pub fn config(&self) -> Config {
        self.inner.config_snapshot()
    }

    /// Re-render the templates from the last palette (used by `daemon.reload`:
    /// a template edit must take effect without waiting for the next wallpaper
    /// change). Returns `None` when no palette has been published yet.
    pub fn republish(&self) -> Option<wallflux_colors::Applied> {
        let _publish = wallflux_wallpaper::locks::lock(&self.inner.publish_lock);
        let palette = self.last_palette()?;
        let config = self.inner.config_snapshot();
        Some(app::render(&config, &palette))
    }

    pub fn palette_cache_stats(&self) -> (usize, u64) {
        wallflux_colors::PaletteCache::new(wallflux_core::paths::palette_cache_dir()).stats()
    }

    pub fn clear_palette_cache(&self) -> usize {
        wallflux_colors::PaletteCache::new(wallflux_core::paths::palette_cache_dir()).clear()
    }

    pub fn poster_stats(&self) -> (usize, u64) {
        dir_stats(&self.inner.poster_dir)
    }

    pub fn clear_posters(&self) -> usize {
        clear_dir(&self.inner.poster_dir)
    }

    /// Ask the paint thread to repaint the active workspace mapping
    /// (workspace watcher hook and `daemon.reload`). Fire-and-forget: the
    /// caller must not touch the compositor itself.
    pub fn apply_current(&self) {
        self.request_switch(Switch::default());
    }

    /// Apply a workspace switch reported by the compositor watcher.
    pub fn request_switch(&self, switch: Switch) {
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

    /// Apply a reloaded configuration to the live engines.
    pub fn reconfigure(&self, config: &Config) {
        // A reload changes what a chain produces, so the next switch must use
        // the new template set and variant mode.
        *wallflux_wallpaper::locks::lock(&self.inner.config) = config.clone();
        // Only when the file actually changed: a reload for an unrelated key
        // must not undo a transition picked at runtime through the CLI.
        let wanted = (config.wallpaper.transition, config.wallpaper.duration_ms);
        let mut applied = wallflux_wallpaper::locks::lock(&self.inner.applied_anim);
        if *applied != wanted {
            self.inner.engine.set_effect(effect_for(wanted.0));
            self.inner.engine.set_transition_ms(wanted.1);
            *applied = wanted;
        }
    }
}

fn effect_for(kind: TransitionKind) -> Effect {
    match kind {
        TransitionKind::Slide => Effect::Slide,
        TransitionKind::Fade => Effect::Fade,
        TransitionKind::None => Effect::Cut,
    }
}

fn discover_monitors(engine: &Engine) -> Vec<String> {
    let mut out = engine.monitors();
    if let Ok(live) = wallflux_wallpaper::monitor::discover() {
        for m in live {
            if !out.contains(&m.name) {
                out.push(m.name);
            }
        }
    }
    out.sort();
    out
}

fn dir_stats(dir: &Path) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (n, bytes)
}

fn clear_dir(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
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
    /// Paint even when the engine believes the monitor already shows the
    /// target (used by the startup pass).
    force_current: bool,
    /// Every switch queued in this batch, in arrival order. One slot could
    /// only describe one monitor, so a simultaneous two-output change lost one
    /// side.
    switches: Vec<Switch>,
    /// A monitor was added or removed: re-discover instead of trusting caches.
    monitors_changed: bool,
    /// Newest preview per monitor.
    previews: Vec<PreviewJob>,
}

impl Drain {
    /// True when the batch cannot be attributed from the events alone: a
    /// hotplug, or any switch that does not name both monitor and workspace.
    fn needs_discovery(&self) -> bool {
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
/// repaint.
fn drain(queued: Vec<Job>) -> Drain {
    let mut out = Drain {
        set_job: None,
        superseded: Vec::new(),
        want_current: false,
        force_current: false,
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
            Job::StartupPaint => {
                // A default switch forces discovery (it names no monitor), and
                // `force_current` makes the repaint unconditional.
                out.want_current = true;
                out.force_current = true;
                out.switches.push(Switch::default());
            }
            Job::Stop => {}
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
    // workspace animation.
    let settle = wallflux_wallpaper::watch::settle();
    let mut reasserts_left: u8 = 0;
    let mut next_due: Option<Instant> = None;
    // Monitor list of the last switch, reused by the re-asserts: each discovery
    // is a fork+exec of `hyprctl` plus a JSON parse.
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
        if matches!(job, Some(Job::Stop)) || inner.stopping.load(Ordering::SeqCst) {
            break;
        }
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
            force_current,
            switches,
            monitors_changed,
            previews,
        } = plan;
        let ran_set = set_job.is_some();

        if let Some(Job::Set {
            monitor,
            workspace,
            path,
            ..
        }) = &set_job
        {
            debug_log(&format!("set: {monitor} ws {workspace} -> {path}"));
        }
        if let Some(job) = set_job {
            let report = run_chain(&inner, &job);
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
            let result = if inner.stopping.load(Ordering::SeqCst) {
                Err("daemon is stopping".to_string())
            } else {
                match path {
                    Some(path) => {
                        debug_log(&format!("preview: {monitor} -> {path}"));
                        inner
                            .engine
                            .present(&monitor, None, &path)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    }
                    // Preview clear: re-present the stored assignment (workspace "1"
                    // preferred), or leave the screen alone when there is none.
                    None => {
                        let stored = inner
                            .engine
                            .get(&monitor, "1")
                            .or_else(|| inner.engine.workspaces_for(&monitor).into_values().next());
                        match stored {
                            Some(path) => {
                                debug_log(&format!("preview-clear: {monitor} -> {path}"));
                                inner
                                    .engine
                                    .present(&monitor, None, &path)
                                    .map(|_| ())
                                    .map_err(|e| e.to_string())
                            }
                            None => Ok(()),
                        }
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
                let discovered_now = wallflux_wallpaper::monitor::discover();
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
                        let painted = inner
                            .engine
                            .repaint_active(&active, force_current.then_some(Effect::Cut));
                        sync_colors_to_active(&inner, &painted);
                    }
                    Err(e) => {
                        // A transient `hyprctl` failure must not replace the
                        // active mapping with an empty list (that would forget
                        // every monitor's state on the next hotplug event).
                        debug_log(&format!(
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
                let mut painted: Vec<(String, i32)> = Vec::new();
                let force = force_current && !ran_set;
                let stopping = inner.stopping.load(Ordering::SeqCst);
                for (monitor, workspace) in &named {
                    if stopping {
                        break;
                    }
                    if let Some(entry) = active.iter_mut().find(|(m, _)| m == monitor) {
                        entry.1 = *workspace;
                    } else {
                        active.push((monitor.clone(), *workspace));
                    }
                    painted.extend(inner.engine.repaint_active(
                        &[(monitor.clone(), *workspace)],
                        force.then_some(Effect::Cut),
                    ));
                }
                sync_colors_to_active(&inner, &painted);
            }
            inner.note_backend_change();
            debug_log(&format!("switch -> {active:?}"));
            reasserts_left = 2;
            next_due = Some(Instant::now() + settle / 2);
        } else if ran_set {
            reasserts_left = 0;
            next_due = None;
        }
    }
    // Final sweep: a paint that was already running when shutdown was
    // requested may have started a player.
    inner.engine.stop_all_players();
}

impl Inner {
    fn config_snapshot(&self) -> Config {
        wallflux_wallpaper::locks::lock(&self.config).clone()
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    fn note_backend_change(&self) {
        let degraded = self.engine.degraded();
        if self.backend_was_degraded.swap(degraded, Ordering::SeqCst) != degraded {
            self.hub.publish(
                crate::ipc::events::ENGINE_STATUS_CHANGED,
                serde_json::json!({
                    "engine": "wallpaper",
                    "status": if degraded { "degraded" } else { "ready" },
                }),
            );
        }
    }

    /// Mode a chain must generate: an explicit override beats the config.
    fn requested_mode(&self, config: &Config) -> RequestedMode {
        match wallflux_wallpaper::locks::lock(&self.variant_override).as_deref() {
            Some("light") => RequestedMode::Light,
            Some("dark") => RequestedMode::Dark,
            _ => app::variant_mode(config),
        }
    }

    /// Replace the cached monitor list after a successful discovery, so
    /// `known_monitors`/`first_monitor` do not keep naming an unplugged output.
    fn set_known_monitors(&self, monitors: &[String]) {
        let mut known = wallflux_wallpaper::locks::lock(&self.known_monitors);
        known.clear();
        known.extend(monitors.iter().cloned());
    }

    /// Repaint the mapping for `active`, which the caller discovered once.
    /// Runs only on the paint thread. `force` repaints even when the monitor is
    /// already showing the target and uses `Cut` (a correction, not a
    /// transition).
    fn apply_current_repaint(&self, active: &[(String, i32)], force: bool) {
        if active.is_empty() {
            // A forced pass is a correction: a transient discovery failure at
            // startup must not leave the outputs blank (the engine would skip
            // the paint because `prime_palette` recorded `shown`).
            if force {
                let discovered: Vec<(String, i32)> = wallflux_wallpaper::monitor::discover()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| (m.name, m.workspace))
                    .collect();
                if !discovered.is_empty() {
                    self.engine.repaint_active(&discovered, Some(Effect::Cut));
                    return;
                }
            }
            // Degraded (no compositor): fall back to whatever the engine knows.
            self.engine.apply_current();
            return;
        }
        self.engine
            .repaint_active(active, force.then_some(Effect::Cut));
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
        palette_ran: false,
        palette_ok: false,
        palette_mode: String::new(),
        palette_cached: false,
        theme_ok: false,
        variant: String::new(),
        degraded: inner.engine.degraded(),
        failed_stage: String::new(),
        failed_detail: String::new(),
    };

    if inner.stopping.load(Ordering::SeqCst) {
        return ChainReport {
            failed_stage: "wallpaper".into(),
            failed_detail: "daemon is stopping".into(),
            ..base
        };
    }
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

    persist_pipeline(
        &inner.state_path,
        Some(*seq),
        None,
        wallpaper_stage.clone(),
        failed("skipped"),
        failed("skipped"),
    );

    if *wallpaper_only {
        // Neither color stage ran, so neither may be reported as applied:
        // clients use `palette` to decide whether to reload colors.
        return ChainReport {
            palette_mode: wallflux_wallpaper::locks::lock(&inner.last_palette)
                .as_ref()
                .map(|p| p.active_mode.as_str().to_string())
                .unwrap_or_default(),
            ..base
        };
    }

    colors_then_templates(
        inner,
        base,
        &outcome.palette_path,
        Some(*seq),
        wallpaper_stage,
    )
}

/// Stages 2 and 3 for a wallpaper that is already on screen: palette, JSON
/// export, templates.
fn colors_then_templates(
    inner: &Inner,
    base: ChainReport,
    input: &Path,
    seq: Option<u64>,
    wallpaper_stage: StageOutcome,
) -> ChainReport {
    let config = inner.config_snapshot();
    // See `Inner::publish_lock`: one palette is published at a time.
    let _publish = wallflux_wallpaper::locks::lock(&inner.publish_lock);
    let t1 = Instant::now();
    let palette = match app::generate(
        &config,
        Source::Image(input.to_path_buf()),
        inner.requested_mode(&config),
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            persist_pipeline(
                &inner.state_path,
                seq,
                None,
                wallpaper_stage,
                failed(&e.to_string()),
                failed("skipped"),
            );
            return ChainReport {
                failed_stage: "color".into(),
                failed_detail: e.to_string(),
                ..base
            };
        }
    };
    let palette_stage = StageOutcome {
        ok: true,
        detail: format!("{} (cached: {})", palette.source.hex(), palette.from_cache),
        elapsed_ms: t1.elapsed().as_millis() as u64,
    };
    *wallflux_wallpaper::locks::lock(&inner.last_palette) = Some(palette.clone());

    // Stage 3: JSON export + templates.
    let t2 = Instant::now();
    let published = app::publish(&config, &palette);
    let theme_ok = published.all_ok();
    let theme_stage = StageOutcome {
        ok: theme_ok,
        detail: published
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
        palette_ran: true,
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
            published.failure_summary()
        },
        ..base
    }
}

/// Follow a workspace repaint with the palette and templates of what is now on
/// screen, so the visible workspace's colors are the ones applied.
fn sync_colors_to_active(inner: &Inner, changed: &[(String, i32)]) {
    for (name, workspace) in changed {
        let ws = workspace.to_string();
        let Some(path) = inner.engine.get(name, &ws) else {
            continue;
        };
        let input = inner.engine.palette_input(&path);
        let base = ChainReport {
            monitor: name.clone(),
            workspace: ws.clone(),
            path: path.clone(),
            palette_ran: false,
            palette_ok: false,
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
        let report = colors_then_templates(inner, base, &input, None, wallpaper_stage);
        debug_log(&format!(
            "ws {ws} palette+templates in {} ms (palette ok: {}, theme ok: {})",
            t0.elapsed().as_millis(),
            report.palette_ok,
            report.theme_ok
        ));
    }
}

fn debug_log(msg: &str) {
    if std::env::var_os("WALLFLUX_DEBUG").is_some() {
        eprintln!("wallflux: {msg}");
    }
}

fn failed(detail: &str) -> StageOutcome {
    StageOutcome {
        ok: false,
        detail: detail.into(),
        elapsed_ms: 0,
    }
}

fn persist_pipeline(
    state_path: &Path,
    seq: Option<u64>,
    variant: Option<&str>,
    wallpaper: StageOutcome,
    palette: StageOutcome,
    theme: StageOutcome,
) {
    if let Err(e) = AppliedState::update(state_path, |state| {
        // A switch-driven chain has no client sequence; leaving the recorded
        // one alone keeps `last_pipeline.seq` monotonic for clients that order
        // by it.
        if let Some(seq) = seq {
            state.last_pipeline = PipelineSummary {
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
    }) {
        eprintln!("wallfluxd: cannot persist the pipeline summary: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch(monitor: Option<&str>, workspace: Option<i32>) -> Switch {
        Switch {
            monitor: monitor.map(str::to_string),
            workspace,
            monitors_changed: false,
            workspace_list_changed: false,
        }
    }

    fn set_job(path: &str) -> Job {
        let (tx, _rx) = mpsc::channel();
        Job::Set {
            monitor: "DP-1".into(),
            workspace: "2".into(),
            path: path.into(),
            seq: 1,
            wallpaper_only: false,
            reply: tx,
        }
    }

    /// A `Set` queued with a workspace repaint must still run and still answer:
    /// the repaint used to win and drop the reply sender.
    #[test]
    fn a_set_survives_a_queued_repaint() {
        let plan = drain(vec![
            set_job("/a.png"),
            Job::ApplyCurrent {
                switch: Switch::default(),
            },
        ]);
        assert!(plan.set_job.is_some(), "the Set must not be dropped");
        assert!(plan.want_current, "the repaint must still happen");
        assert!(plan.superseded.is_empty());
    }

    /// Several queued sets collapse to the newest, and every waiter is answered.
    #[test]
    fn queued_sets_collapse_and_all_waiters_are_answered() {
        let plan = drain(vec![set_job("/a.png"), set_job("/b.png")]);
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
        let plan = drain(vec![
            Job::ApplyCurrent {
                switch: switch(Some("DP-1"), Some(1)),
            },
            Job::ApplyCurrent {
                switch: switch(None, Some(5)),
            },
        ]);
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
        let plan = drain(vec![Job::ApplyCurrent {
            switch: switch(Some("DP-1"), Some(3)),
        }]);
        assert!(!plan.needs_discovery());
        assert_eq!(plan.switches.first().and_then(|s| s.workspace), Some(3));
    }

    /// The startup paint is a repaint that ignores the engine's "already
    /// shown" knowledge, and it carries a default switch so it forces
    /// discovery.
    #[test]
    fn startup_paint_is_forced_and_discovers() {
        let plan = drain(vec![Job::StartupPaint]);
        assert!(plan.want_current);
        assert!(plan.force_current, "the startup pass must not be skipped");
        assert!(plan.needs_discovery(), "it must re-read the active mapping");
    }

    /// The newest preview per monitor wins and the superseded one is answered.
    #[test]
    fn previews_collapse_per_monitor() {
        let (a, _ra) = mpsc::channel();
        let (b, rb) = mpsc::channel();
        let plan = drain(vec![
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/a.png".into()),
                reply: a,
            },
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/b.png".into()),
                reply: b,
            },
        ]);
        assert_eq!(plan.previews.len(), 1);
        assert_eq!(plan.previews[0].path.as_deref(), Some("/b.png"));
        assert!(
            rb.try_recv().is_err(),
            "the winner is answered by the worker"
        );
    }
}
