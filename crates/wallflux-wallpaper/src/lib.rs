//! Wallflux wallpaper engine.
//!
//! This crate owns everything about putting pixels on a screen: per-monitor and
//! per-workspace assignments, still-image decoding and preloading, transition
//! blending, animated playback through an external player, the Hyprland
//! workspace watcher, and presentation behind [`SurfaceBackend`]
//! ([`backend::default_backend`] picks the live layer-shell backend when the
//! `live` feature is on and a compositor answers, else [`NullBackend`]:
//! degraded mode, where assignments still work).
//!
//! It does not know what a palette is: the color engine samples the path
//! returned by [`Engine::palette_input`] on its own.

pub mod assign;
pub mod backend;
pub mod decode;
#[cfg(feature = "live")]
pub mod live;
pub mod locks;
pub mod monitor;
pub mod player;
pub mod transition;
pub mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use thiserror::Error;

use crate::assign::Assignments;
use crate::decode::{cover_fit, is_animated, load, Decoded};
use crate::player::{palette_source_for, PaletteSource, Player};

/// Decoded source images kept warm (four 1080p wallpapers ≈ 25 MB).
const PRELOADED_CAP: usize = 4;
/// Cover-fitted frames kept warm (one per monitor plus one in flight).
const FRAME_CACHE_CAP: usize = 3;
/// Video poster frames kept warm (the current video and the previous one).
const POSTER_CAP: usize = 2;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("assignments: {0}")]
    Assign(#[from] assign::AssignError),
    #[error("decode: {0}")]
    Decode(#[from] decode::DecodeError),
    #[error("player: {0}")]
    Player(#[from] player::PlayerError),
    #[error("no compositor: {0}")]
    NoCompositor(String),
    #[error("unknown monitor '{0}'")]
    UnknownMonitor(String),
}

/// Presentation sink for decoded frames.
pub trait SurfaceBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// True when frames actually reach a screen.
    fn available(&self) -> bool;
    /// Present `frame`, already cover-fit to `width`×`height` and in the
    /// engine's frame order: ARGB8888 little-endian (B,G,R,A in memory), which
    /// is what `wl_shm` expects. The live backend writes it directly; other
    /// backends may interpret the bytes freely.
    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32);
}

/// Trace helper: `WALLFLUX_DEBUG=1` makes engine decisions visible on stderr.
pub(crate) fn debug_log(msg: &str) {
    if std::env::var("WALLFLUX_DEBUG")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        eprintln!("wallflux[{:?}]: {msg}", std::thread::current().id());
    }
}

/// Headless backend: records the last frame per monitor. Used in tests and in
/// degraded mode (where [`Engine::degraded`] reports presentation unavailable).
/// A recorded frame: (width, height, B,G,R,A bytes).
type RecordedFrame = (u32, u32, Vec<u8>);

#[derive(Debug, Default)]
pub struct NullBackend {
    frames: std::sync::Mutex<HashMap<String, RecordedFrame>>,
}

impl NullBackend {
    pub fn last(&self, monitor: &str) -> Option<(u32, u32, Vec<u8>)> {
        locks::lock(&self.frames).get(monitor).cloned()
    }
}

impl SurfaceBackend for NullBackend {
    fn name(&self) -> &'static str {
        "null"
    }

    fn available(&self) -> bool {
        false
    }

    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        locks::lock(&self.frames).insert(monitor.to_string(), (width, height, frame.to_vec()));
    }
}

/// What `set_wallpaper` did, for the daemon pipeline.
#[derive(Debug, Clone)]
pub struct SetOutcome {
    pub monitor: String,
    pub workspace: String,
    pub path: PathBuf,
    pub animated: bool,
    /// Image the color engine should use (still path or poster path).
    pub palette_path: PathBuf,
}

/// Insertion-ordered cache with a hard entry cap.
///
/// A decoded 1080p wallpaper is ~6 MB and a cover-fitted frame ~8 MB, so an
/// unbounded map is a memory leak with a friendly name: the daemon used to grow
/// by ~12 MB for every workspace it had ever displayed (measured 54 MB → 164 MB
/// after visiting nine). The caps keep the hot pair — what is on screen and what
/// is coming next — and let everything else be decoded again.
#[derive(Debug)]
struct Bounded<V> {
    cap: usize,
    map: std::collections::HashMap<FrameKey, V>,
    order: std::collections::VecDeque<FrameKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FrameKey {
    monitor: String,
    path: String,
    w: u32,
    h: u32,
    /// Identity of the file's *content* (length + mtime). Without it, replacing
    /// an image in place (`cp new.jpg hero.jpg`) kept serving the old pixels
    /// from every cache until the daemon restarted.
    stamp: u64,
}

/// Cheap content identity for a file: length plus modification time.
fn file_stamp(path: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => {
            m.len() ^ (m.mtime() as u64).rotate_left(24) ^ (m.mtime_nsec() as u64).rotate_left(48)
        }
        Err(_) => 0,
    }
}

impl FrameKey {
    fn new(monitor: &str, path: &str, w: u32, h: u32) -> Self {
        Self {
            monitor: monitor.to_string(),
            path: path.to_string(),
            w,
            h,
            stamp: file_stamp(path),
        }
    }

    /// Key for a cache that is not per-monitor or per-size.
    fn cache(path: &str) -> Self {
        Self {
            monitor: String::new(),
            path: path.to_string(),
            w: 0,
            h: 0,
            stamp: file_stamp(path),
        }
    }
}

impl<V: Clone> Bounded<V> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            map: std::collections::HashMap::with_capacity(cap),
            order: std::collections::VecDeque::with_capacity(cap),
        }
    }

    fn get(&self, key: &FrameKey) -> Option<V> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: FrameKey, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    /// Drop every entry whose key fails `keep` (used when an output disappears).
    fn retain(&mut self, keep: impl Fn(&FrameKey) -> bool) {
        self.map.retain(|key, _| keep(key));
        self.order.retain(|key| keep(key));
    }
}

/// The wallpaper engine.
pub struct Engine {
    assignments: std::sync::Mutex<Assignments>,
    preloaded: RwLock<Bounded<Arc<Decoded>>>,
    posters: RwLock<Bounded<Arc<Decoded>>>,
    poster_dir: PathBuf,
    player: Arc<dyn Player>,
    backend: Arc<dyn SurfaceBackend>,
    effect: std::sync::Mutex<transition::Effect>,
    /// Effect for an event-driven repaint (a workspace switch), which is not
    /// the configured wallpaper-change transition.
    switch_effect: std::sync::Mutex<transition::Effect>,
    /// Switch animation length in milliseconds.
    duration_ms: std::sync::Mutex<u64>,
    /// Known output sizes (pixels). Refreshed from the compositor;
    /// presentation falls back to image size when unknown.
    sizes: std::sync::Mutex<HashMap<String, (u32, u32)>>,
    /// Last cover-fit frame per (monitor, decoded-image identity, w, h):
    /// repeated paints (the workspace watcher repaints several times per
    /// switch) then cost only the SHM upload. Keyed on the `Arc` identity of
    /// the decoded image, so two different images of equal size never collide.
    frame_cache: std::sync::Mutex<Bounded<Arc<Vec<u8>>>>,
    /// Last frame presented per monitor. Transitions animate from what is on
    /// screen rather than from black.
    last_frame: std::sync::Mutex<HashMap<String, Arc<Vec<u8>>>>,
    /// Animated wallpaper currently handed to the external player, per monitor.
    /// Kept so a repaint for the same video does not paint a poster frame over
    /// it and a switch to a still wallpaper stops the player.
    playing: std::sync::Mutex<HashMap<String, String>>,
    /// Workspace each monitor last showed, for slide direction.
    shown_ws: std::sync::Mutex<HashMap<String, i32>>,
    /// Monitors whose last transition was cut short by a newer paint request.
    /// The frame on screen is a partial blend, so the next repaint for the same
    /// target must not be skipped as "already shown".
    incomplete: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Bumped by every paint request and every paint start. A running animation
    /// notices it has been superseded and stops, so a fast second workspace
    /// switch does not queue behind the first animation.
    paint_gen: std::sync::atomic::AtomicU64,
    /// What each monitor is currently showing, so a repaint that catches a
    /// transient/unmapped workspace keeps the current image instead of guessing.
    shown: std::sync::Mutex<HashMap<String, String>>,
}

impl Engine {
    pub fn open(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
    ) -> Result<Self, EngineError> {
        Ok(Self {
            assignments: std::sync::Mutex::new(Assignments::load(dir)?),
            preloaded: RwLock::new(Bounded::new(PRELOADED_CAP)),
            posters: RwLock::new(Bounded::new(POSTER_CAP)),
            poster_dir,
            player,
            backend,
            effect: std::sync::Mutex::new(transition::Effect::Slide),
            switch_effect: std::sync::Mutex::new(transition::Effect::Fade),
            duration_ms: std::sync::Mutex::new(transition::DEFAULT_DURATION_MS),
            sizes: std::sync::Mutex::new(HashMap::new()),
            frame_cache: std::sync::Mutex::new(Bounded::new(FRAME_CACHE_CAP)),
            last_frame: std::sync::Mutex::new(HashMap::new()),
            shown_ws: std::sync::Mutex::new(HashMap::new()),
            incomplete: std::sync::Mutex::new(std::collections::HashSet::new()),
            playing: std::sync::Mutex::new(HashMap::new()),
            paint_gen: std::sync::atomic::AtomicU64::new(0),
            shown: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Re-read output sizes from the compositor (best effort; failures keep
    /// the previous map). Presentation uses these for cover-fit scaling.
    pub fn refresh_sizes(&self) {
        if let Ok(mons) = crate::monitor::discover() {
            let mut sizes = locks::lock(&self.sizes);
            for m in mons {
                if m.width > 0 && m.height > 0 {
                    sizes.insert(m.name, (m.width, m.height));
                }
            }
        }
    }

    /// Stop every external player (daemon shutdown). Child processes are reaped
    /// so no `mpvpaper` is left painting after the daemon is gone.
    pub fn stop_all_players(&self) {
        let mut playing = locks::lock(&self.playing);
        for monitor in playing.keys() {
            self.player.stop(monitor);
        }
        playing.clear();
    }

    /// Forget every per-monitor cache entry for outputs that are no longer
    /// present, and release any player that was running on one.
    ///
    /// Called after a compositor hotplug event. Without it, re-adding an output
    /// with the same connector name reused the old `shown`/frame/size entries:
    /// the engine believed the recreated monitor already showed the wallpaper
    /// and skipped the paint, leaving it blank.
    pub fn retain_monitors(&self, present: &[String]) {
        let keep = |monitor: &str| present.iter().any(|p| p == monitor);
        {
            let mut playing = locks::lock(&self.playing);
            let gone: Vec<String> = playing
                .keys()
                .filter(|monitor| !keep(monitor))
                .cloned()
                .collect();
            for monitor in gone {
                playing.remove(&monitor);
                self.player.stop(&monitor);
            }
        }
        locks::lock(&self.shown).retain(|monitor, _| keep(monitor));
        locks::lock(&self.shown_ws).retain(|monitor, _| keep(monitor));
        locks::lock(&self.incomplete).retain(|monitor| keep(monitor));
        locks::lock(&self.last_frame).retain(|monitor, _| keep(monitor));
        locks::lock(&self.sizes).retain(|monitor, _| keep(monitor));
        locks::lock(&self.frame_cache).retain(|key| keep(&key.monitor));
    }

    pub(crate) fn output_size(&self, monitor: &str) -> Option<(u32, u32)> {
        locks::lock(&self.sizes).get(monitor).copied()
    }

    #[cfg(test)]
    pub(crate) fn assignments_dir(&self) -> PathBuf {
        locks::lock(&self.assignments).dir().to_path_buf()
    }

    /// Re-apply the mapped wallpaper for every currently active workspace.
    /// Used by the workspace watcher and by `daemon.reload`.
    pub fn apply_current(&self) {
        let mons = crate::monitor::discover().unwrap_or_default();
        debug_log(&format!("apply_current: discover -> {mons:?}"));
        let active: Vec<(String, i32)> = mons.into_iter().map(|m| (m.name, m.workspace)).collect();
        self.apply_current_known(&active);
    }

    /// Repaint the mapping for each `(monitor, active_workspace)` pair.
    /// Split out from [`Engine::apply_current`] so the logic is testable
    /// without a compositor.
    ///
    /// Returns the monitors that actually repainted, so the caller can follow
    /// each of them with the matching palette and theme (and skip the ones that
    /// already showed the right wallpaper).
    pub fn apply_current_known(&self, active: &[(String, i32)]) -> Vec<(String, i32)> {
        self.repaint_active(active, None)
    }

    /// [`Engine::apply_current_known`] with an explicit effect.
    ///
    /// The daemon's post-switch re-asserts pass [`transition::Effect::Cut`]:
    /// they exist to correct a frame the compositor replaced with its own
    /// pre-switch snapshot, and replaying the full animation for a correction
    /// would visibly animate the same switch twice.
    ///
    /// A target whose previous transition was interrupted is repainted even
    /// though `shown` already names it: the screen only holds a partial blend.
    ///
    /// An event-driven pass (`effect: None`) cuts, it does not replay the
    /// configured transition: on a workspace switch the compositor is already
    /// animating that change, so our own slide would show the same switch a
    /// second time once the workspace had been replaced. The configured
    /// transition belongs to an explicit `set`, where nothing else animates.
    pub fn repaint_active(
        &self,
        active: &[(String, i32)],
        effect: Option<transition::Effect>,
    ) -> Vec<(String, i32)> {
        let mut painted = Vec::new();
        for (name, workspace) in active {
            let ws = workspace.to_string();
            match self.get(name, &ws) {
                Some(path) => {
                    let previous = locks::lock(&self.shown).get(name).cloned();
                    let previous_ws = locks::lock(&self.shown_ws).get(name).copied();
                    let unfinished = locks::lock(&self.incomplete).contains(name);
                    // An explicit effect means "paint this pass regardless":
                    // it is a correction, not an event-driven repaint.
                    if effect.is_none()
                        && previous.as_deref() == Some(path.as_str())
                        && previous_ws == Some(*workspace)
                        && !unfinished
                    {
                        // Same wallpaper already on this monitor: a compositor
                        // event storm (workspace + layer churn) must not restart
                        // the animation.
                        debug_log(&format!("apply_current: {name} ws {ws} unchanged"));
                        continue;
                    }
                    let dir = transition::direction_for(previous_ws, *workspace);
                    debug_log(&format!(
                        "apply_current: {name} ws {ws} -> {path} (dir {:?}, forced: {})",
                        dir,
                        effect.is_some()
                    ));
                    // A switch has its own effect: replaying the wallpaper-change
                    // transition here is the "extra slide after the swap".
                    let eff = effect.unwrap_or_else(|| self.switch_effect());
                    if let Err(e) = self.present_directed(name, Some(&ws), &path, eff, dir) {
                        debug_log(&format!("apply_current: present failed: {e}"));
                    } else {
                        painted.push((name.clone(), *workspace));
                    }
                }
                None => {
                    // Unmapped workspace (or a transient workspace id seen while
                    // the compositor animates): keep whatever is already on
                    // screen. Guessing another workspace's image would flash the
                    // wrong wallpaper.
                    let shown = locks::lock(&self.shown).get(name).cloned();
                    debug_log(&format!(
                        "apply_current: {name} ws {ws} -> no mapping (showing {shown:?})"
                    ));
                }
            }
        }
        painted
    }

    /// Name of that player ("mpvpaper" when present).
    pub fn player_name(&self) -> Option<&'static str> {
        self.player.available().then(|| self.player.name())
    }

    /// True when frames reach a real screen.
    pub fn degraded(&self) -> bool {
        !self.backend.available()
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn set_transition_ms(&self, ms: u64) {
        *locks::lock(&self.duration_ms) = ms.clamp(50, 2000);
    }

    fn transition_ms(&self) -> u64 {
        *locks::lock(&self.duration_ms)
    }

    /// True when `monitor` is already painting (or has painted) the assignment
    /// for `workspace`.
    ///
    /// The watcher uses this to ignore the redundant lines of one compositor
    /// event burst: cancelling a running animation that is already heading for
    /// the same target only made the switch stutter.
    pub fn shows(&self, monitor: &str, workspace: i32) -> bool {
        let ws = workspace.to_string();
        let Some(path) = self.get(monitor, &ws) else {
            return false;
        };
        let shown = locks::lock(&self.shown).get(monitor).cloned();
        let shown_ws = locks::lock(&self.shown_ws).get(monitor).copied();
        shown.as_deref() == Some(path.as_str()) && shown_ws == Some(workspace)
    }

    /// Tell a running animation that a newer paint is wanted. The switch is
    /// observed within one frame; the caller then presents the new target and
    /// the animation starts again from the frame that is on screen.
    pub fn request_repaint(&self) {
        self.paint_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Effect used when the compositor reports a workspace change.
    pub fn set_switch_effect(&self, effect: transition::Effect) {
        *locks::lock(&self.switch_effect) = effect;
    }

    pub fn switch_effect(&self) -> transition::Effect {
        *locks::lock(&self.switch_effect)
    }

    pub fn set_effect(&self, effect: transition::Effect) {
        *locks::lock(&self.effect) = effect;
    }

    pub fn effect(&self) -> transition::Effect {
        *locks::lock(&self.effect)
    }

    /// Decode every assigned still wallpaper into memory. Returns decoded count.
    pub fn preload_all(&self, threads: usize) -> usize {
        let mut paths: Vec<String> = {
            let a = locks::lock(&self.assignments);
            let mut out = Vec::new();
            for mon in a.monitors() {
                for (_, path) in a.workspaces_for(&mon) {
                    if !is_animated(&path) {
                        out.push(path);
                    }
                }
            }
            out
        };
        let workers = if threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        } else {
            threads
        }
        .max(1);
        // Warming more images than the cache holds would decode them only to
        // evict them again, so the preload is capped at the cache size.
        // One image is routinely assigned to many workspaces; decoding it once
        // per assignment would evict the very entry it just warmed.
        let mut seen = std::collections::HashSet::new();
        paths.retain(|p| seen.insert(p.clone()));
        paths.truncate(PRELOADED_CAP);
        let workers = workers.min(paths.len().max(1));
        let queue = std::sync::Mutex::new(paths.into_iter());
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let next = locks::lock(&queue).next();
                    let Some(path) = next else { break };
                    if let Ok(img) = load(&path) {
                        self.preloaded
                            .write()
                            .unwrap()
                            .insert(FrameKey::cache(&path), img);
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        done.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn preloaded_count(&self) -> usize {
        locks::read(&self.preloaded).len()
    }

    fn still(&self, path: &str) -> Option<Arc<Decoded>> {
        let key = FrameKey::cache(path);
        if let Some(img) = locks::read(&self.preloaded).get(&key) {
            return Some(img);
        }
        let img = load(path).ok()?;
        locks::write(&self.preloaded).insert(key, Arc::clone(&img));
        Some(img)
    }

    fn poster(&self, video: &Path) -> Option<Arc<Decoded>> {
        let key = FrameKey::cache(&video.to_string_lossy());
        if let Some(img) = locks::read(&self.posters).get(&key) {
            return Some(img);
        }
        let path = player::ensure_poster(&self.poster_dir, video).ok()?;
        let img = load(&path.to_string_lossy()).ok()?;
        locks::write(&self.posters).insert(key, Arc::clone(&img));
        Some(img)
    }

    /// Present `path` first, then persist the assignment.
    ///
    /// The order matters: persisting before the image is validated used to leave
    /// a typo'd path permanently mapped to the workspace, so every later switch
    /// painted nothing (and the error appeared only once).
    pub fn set_wallpaper(
        &self,
        monitor: &str,
        workspace: &str,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        let outcome = self.present(monitor, Some(workspace), path)?;
        locks::lock(&self.assignments).set(monitor, workspace, path)?;
        Ok(outcome)
    }

    /// Present `path` on `monitor` without persisting (preview path included).
    pub fn present(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        self.present_directed(
            monitor,
            workspace,
            path,
            self.effect(),
            transition::Direction::Flat,
        )
    }

    /// Present `path`, with an explicit effect and slide direction (workspace
    /// switches slide forward/backward by workspace order).
    ///
    /// The image is remembered as "shown" even when the transition was cut
    /// short, but the monitor is also marked incomplete: the next repaint for
    /// that target must draw a full frame instead of trusting `shown`.
    pub(crate) fn present_directed(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
        effect: transition::Effect,
        dir: transition::Direction,
    ) -> Result<SetOutcome, EngineError> {
        // Supersede any animation still running for another target.
        let gen = self
            .paint_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let animated = is_animated(path);
        if animated {
            if !self.player.available() {
                return Err(EngineError::Player(player::PlayerError::Missing));
            }
            let already_live = locks::lock(&self.playing)
                .get(monitor)
                .map(|p| p == path)
                .unwrap_or(false);
            // Bridge via the poster frame so the switch animates, then hand off.
            // Skipped when this video is already playing: painting a still over
            // it is what hid the video on a workspace switch back.
            if !already_live {
                if let Some(poster) = self.poster(Path::new(path)) {
                    self.show_still(monitor, path, &poster, effect, dir, gen);
                }
                // `play` stops any running player itself; stopping twice used to
                // scan all of /proc and fork `kill` a second time per video switch.
                self.player.play(monitor, path)?;
                locks::lock(&self.playing).insert(monitor.to_string(), path.to_string());
            }
            locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
            // The external player owns the screen for this monitor.
            locks::lock(&self.incomplete).remove(monitor);
            let palette_path = player::ensure_poster(&self.poster_dir, Path::new(path))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| path.to_string());
            Ok(SetOutcome {
                monitor: monitor.to_string(),
                workspace: workspace.unwrap_or("").to_string(),
                path: PathBuf::from(path),
                animated: true,
                palette_path: PathBuf::from(palette_path),
            })
        } else {
            // Leaving a video workspace: stop the player, otherwise it keeps
            // decoding and painting behind (and over) the still frame.
            let was_playing = locks::lock(&self.playing).remove(monitor).is_some();
            if was_playing {
                self.player.stop(monitor);
            }
            let img = self
                .still(path)
                .ok_or_else(|| decode::DecodeError::Decode {
                    path: path.to_string(),
                    detail: "unsupported or corrupt image".into(),
                })?;
            // Record the intent *before* animating: a workspace change emits a
            // burst of events, and the watcher uses `shows()` to avoid aborting
            // an animation that is already heading for this target. The
            // `incomplete` flag below turns that record back into "needs a
            // repaint" if the animation was cut short.
            locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
            if let Some(workspace) = workspace.and_then(|ws| ws.parse::<i32>().ok()) {
                locks::lock(&self.shown_ws).insert(monitor.to_string(), workspace);
            }
            let complete = self.show_still(monitor, path, &img, effect, dir, gen);
            let mut incomplete = locks::lock(&self.incomplete);
            if complete {
                incomplete.remove(monitor);
            } else {
                incomplete.insert(monitor.to_string());
            }
            Ok(SetOutcome {
                monitor: monitor.to_string(),
                workspace: workspace.unwrap_or("").to_string(),
                path: PathBuf::from(path),
                animated: false,
                palette_path: PathBuf::from(path),
            })
        }
    }

    /// Draw `img` on `monitor`. Returns whether the final frame reached the
    /// screen (false when a newer paint request cut the animation short).
    fn show_still(
        &self,
        monitor: &str,
        key_path: &str,
        img: &Arc<Decoded>,
        effect: transition::Effect,
        dir: transition::Direction,
        gen: u64,
    ) -> bool {
        // Cover-fit to the known output size; fall back to image size when the
        // compositor is unreachable (degraded/headless).
        let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
        debug_log(&format!(
            "show_still: {monitor} {w}x{h} effect={:?} dir={:?}",
            effect, dir
        ));
        let new_frame = self.frame_for(monitor, key_path, img, w, h);
        // Cut (or first paint) needs a single frame.
        if matches!(effect, transition::Effect::Cut) || !self.backend.available() {
            // Degraded (no compositor): a multi-frame blend would be pure CPU
            // and allocation churn for a screen that will never see it.
            self.backend.show(monitor, &new_frame, w, h);
            self.remember_frame(monitor, new_frame);
            return true;
        }
        // Animate from what the monitor already shows, so a slide reveals the
        // new wallpaper over the old one instead of over black.
        let previous = locks::lock(&self.last_frame).get(monitor).cloned();
        let blank;
        let old_frame: &[u8] = match previous.as_deref() {
            Some(f) if f.len() == new_frame.len() => f,
            _ => {
                blank = vec![0u8; new_frame.len()];
                &blank
            }
        };
        let n = transition::frame_count(self.transition_ms());
        let mut out = vec![0u8; new_frame.len()];
        // Wall-clock pacing on the caller thread: frame i is due at
        // `start + i * period`, and a slow frame is skipped over rather than
        // stretching the animation past its configured duration.
        let period = transition::frame_period();
        let start = std::time::Instant::now();
        for i in 1..=n {
            if i > 1 && self.paint_gen.load(std::sync::atomic::Ordering::Relaxed) != gen {
                // A newer paint request is waiting: stop here and leave the
                // frame that is on screen as the next transition's source. The
                // caller records the monitor as incomplete, so a repeat of this
                // target paints a full frame instead of trusting `shown`.
                debug_log(&format!("animation: superseded at frame {i}/{n}"));
                self.remember_frame(monitor, Arc::new(out));
                return false;
            }
            let p = i as f64 / n as f64;
            transition::render_into(old_frame, &new_frame, &mut out, w, h, effect, dir, p);
            self.backend.show(monitor, &out, w, h);
            if i < n {
                let due = start + period * i as u32;
                let now = std::time::Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
            }
        }
        debug_log(&format!(
            "animation: {n} frames in {} ms (target {} ms)",
            start.elapsed().as_millis(),
            self.transition_ms()
        ));
        self.remember_frame(monitor, new_frame);
        true
    }

    /// Cover-fitted frame for `(monitor, path, size)`, from the cache when the
    /// file's content has not changed.
    fn frame_for(
        &self,
        monitor: &str,
        path: &str,
        img: &Arc<Decoded>,
        w: u32,
        h: u32,
    ) -> Arc<Vec<u8>> {
        // Keyed by the wallpaper path, not by the `Arc` address of the decoded
        // image: a freed image's address can be reused by the next allocation,
        // and the cache would then serve the previous wallpaper's frame.
        let key = FrameKey::new(monitor, path, w, h);
        let cached = locks::lock(&self.frame_cache).get(&key);
        match cached {
            Some(frame) => frame,
            None => {
                let frame = Arc::new(cover_fit(img, w, h));
                locks::lock(&self.frame_cache).insert(key, Arc::clone(&frame));
                frame
            }
        }
    }

    /// Record the frame a monitor is showing (transition source next time).
    /// Record what is already on screen without painting it.
    ///
    /// Used at startup: the compositor keeps the previous session's wallpaper, so
    /// the first workspace switch must animate *from* it (and in the right
    /// direction) instead of starting from `Flat`.
    pub fn seed_shown(&self, monitor: &str, workspace: i32, path: &str) {
        locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
        locks::lock(&self.shown_ws).insert(monitor.to_string(), workspace);
        locks::lock(&self.incomplete).remove(monitor);
        // Also seed the frame: without it the first switch after a restart
        // animates from black, even though the compositor is still showing the
        // previous session's wallpaper. One decode at startup buys a correct
        // first transition.
        if !is_animated(path) {
            if let Some(img) = self.still(path) {
                let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
                let frame = self.frame_for(monitor, path, &img, w, h);
                self.remember_frame(monitor, frame);
            }
        }
    }

    /// Number of cover-fitted frames currently cached (test/diagnostic).
    #[cfg(test)]
    pub(crate) fn frame_cache_len(&self) -> usize {
        locks::lock(&self.frame_cache).len()
    }

    /// Cut-paint a still in one frame, for tests that only care about the frame
    /// cache (no animation pacing).
    #[cfg(test)]
    fn show_still_cut_for_test(&self, monitor: &str, path: &str) {
        if let Some(img) = self.still(path) {
            let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
            self.frame_for(monitor, path, &img, w, h);
        }
    }

    fn remember_frame(&self, monitor: &str, frame: Arc<Vec<u8>>) {
        let mut map = locks::lock(&self.last_frame);
        if map.len() > 16 {
            map.clear();
        }
        map.insert(monitor.to_string(), frame);
    }

    pub fn get(&self, monitor: &str, workspace: &str) -> Option<String> {
        locks::lock(&self.assignments)
            .get(monitor, workspace)
            .map(str::to_string)
    }

    pub fn workspaces_for(&self, monitor: &str) -> std::collections::BTreeMap<String, String> {
        locks::lock(&self.assignments).workspaces_for(monitor)
    }

    pub fn monitors(&self) -> Vec<String> {
        locks::lock(&self.assignments).monitors()
    }
    /// Image the color engine should read for `path`: the file itself, or the
    /// cached poster frame of an animated wallpaper.
    pub fn palette_input(&self, path: &str) -> PathBuf {
        match palette_source_for(path) {
            PaletteSource::Still(p) => p,
            PaletteSource::PosterNeeded(p) => crate::player::poster_path(&self.poster_dir, &p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::NullPlayer;

    fn engine() -> (Engine, Arc<NullBackend>) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("wf-eng-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(NullBackend::default());
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer {
                present: true,
                ..Default::default()
            }),
            backend.clone(),
        )
        .unwrap();
        eng.set_effect(transition::Effect::Cut); // keep tests fast
        eng.set_switch_effect(transition::Effect::Cut);
        (eng, backend)
    }

    fn png(path: &Path, rgb: [u8; 3]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
        img.save(path).unwrap();
    }

    /// Startup seeding must complete and record a frame: an earlier version
    /// locked the frame cache twice in one call and deadlocked the daemon
    /// before it could open its socket.
    #[test]
    fn seed_shown_records_the_frame() {
        let (eng, _) = engine();
        let dir = std::env::temp_dir().join(format!("wf-seed-{}", std::process::id()));
        let p = dir.join("seed.png");
        png(&p, [10, 20, 30]);
        eng.seed_shown("DP-1", 3, &p.to_string_lossy());
        assert_eq!(eng.get("DP-1", "3"), None, "seeding must not assign");
        assert!(
            eng.frame_cache_len() >= 1,
            "the shown frame was not recorded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Visiting many workspaces must not grow the daemon without bound: every
    /// distinct wallpaper used to add a decoded source (~6 MB) and a fitted
    /// frame (~8 MB) to maps that were never trimmed.
    #[test]
    fn caches_stay_bounded_after_many_workspaces() {
        let (eng, _) = engine();
        let dir = std::env::temp_dir().join(format!("wf-bound-{}", std::process::id()));
        for i in 0..20u8 {
            let p = dir.join(format!("w{i}.png"));
            png(&p, [i * 10, 40, 200 - i]);
            eng.set_wallpaper("DP-1", &(i.to_string()), &p.to_string_lossy())
                .unwrap();
            eng.show_still_cut_for_test("DP-1", &p.to_string_lossy());
        }
        assert!(
            eng.preloaded_count() <= PRELOADED_CAP,
            "preloaded grew to {}",
            eng.preloaded_count()
        );
        assert!(
            eng.frame_cache_len() <= FRAME_CACHE_CAP,
            "frame cache grew to {}",
            eng.frame_cache_len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A freed decoded image's address must never make the frame cache serve the
    /// previous wallpaper (the key used to be the `Arc` pointer).
    #[test]
    fn frame_cache_does_not_alias_two_wallpapers() {
        let (eng, backend) = engine();
        let dir = std::env::temp_dir().join(format!("wf-alias-{}", std::process::id()));
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [255, 0, 0]);
        png(&b, [0, 0, 255]);
        eng.present("DP-1", None, &a.to_string_lossy()).unwrap();
        eng.present("DP-1", None, &b.to_string_lossy()).unwrap();
        let (_, _, frame) = backend.last("DP-1").unwrap();
        // Blue wallpaper, blue pixels.
        // Blue pixels are B,G,R,A = (255,0,0,255) in the engine's frame order.
        assert!(frame[0] > 200 && frame[2] < 32, "wrong frame: {frame:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A newer paint request must cancel a running animation. Without this, two
    /// workspace switches in quick succession queue behind each other's 200 ms
    /// animation and the second one appears ~200 ms late.
    #[test]
    fn newer_request_cancels_the_animation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// Backend that counts frames and signals when the animation started.
        struct CountingBackend {
            frames: AtomicUsize,
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl SurfaceBackend for CountingBackend {
            fn name(&self) -> &'static str {
                "counting"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, _frame: &[u8], _w: u32, _h: u32) {
                let n = self.frames.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    if let Some(tx) = locks::lock(&self.started).take() {
                        let _ = tx.send(());
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(CountingBackend {
            frames: AtomicUsize::new(0),
            started: std::sync::Mutex::new(None),
        });
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        eng.set_effect(transition::Effect::Slide);
        // Long enough that a full run is unmistakable, short enough for a test.
        eng.set_transition_ms(1200);
        let img = dir.join("a.png");
        png(&img, [200, 40, 40]);

        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "1", &img.to_string_lossy())
                    .unwrap();
            })
        };
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("animation must start");
        // Supersede it while it runs.
        eng.request_repaint();
        worker.join().unwrap();

        let painted = backend.frames.load(Ordering::SeqCst);
        let full = transition::frame_count(1200);
        assert!(
            painted < full / 2,
            "expected the animation to be cut short, painted {painted} of {full} frames"
        );
        assert!(painted >= 1, "at least one frame must have been shown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video assignment must survive a repaint for its own workspace (no
    /// poster frame painted over the running player) and must stop the player
    /// when the monitor moves to a still wallpaper.
    #[test]
    fn animated_wallpaper_is_not_painted_over_and_stops_on_still() {
        let dir = std::env::temp_dir().join(format!("wf-video-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let player = Arc::new(NullPlayer {
            present: true,
            ..Default::default()
        });
        let backend = Arc::new(NullBackend::default());
        let eng = Engine::open(&dir, dir.join("posters"), player.clone(), backend.clone()).unwrap();
        eng.set_effect(transition::Effect::Cut);

        let video = dir.join("clip.mp4");
        std::fs::write(&video, b"not a real video").unwrap();
        let still = dir.join("st.png");
        png(&still, [10, 20, 30]);

        let vpath = video.to_string_lossy().into_owned();
        eng.set_wallpaper("DP-1", "10", &vpath).unwrap();
        let plays_after_set = player
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| *p == vpath)
            .count();
        assert_eq!(plays_after_set, 1, "the player must start once");

        // Repainting the same video workspace must not paint a frame (a poster
        // over the video) and must not restart the player.
        locks::lock(&backend.frames).clear();
        eng.apply_current_known(&[("DP-1".to_string(), 10)]);
        let frames = locks::lock(&backend.frames).get("DP-1").cloned();
        assert!(
            frames.is_none(),
            "no still frame may be painted while the video runs"
        );
        assert_eq!(
            player
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| *p == vpath)
                .count(),
            1,
            "the player must not be restarted for the same video"
        );

        // Switching to a still wallpaper stops it.
        eng.set_wallpaper("DP-1", "11", &still.to_string_lossy())
            .unwrap();
        eng.apply_current_known(&[("DP-1".to_string(), 11)]);
        assert!(
            !locks::lock(&eng.playing).contains_key("DP-1"),
            "the player must be released when leaving the video workspace"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_and_show_still() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let img = dir.join("a.png");
        png(&img, [9, 9, 9]);
        let out = eng
            .set_wallpaper("DP-1", "1", &img.to_string_lossy())
            .unwrap();
        assert!(!out.animated);
        assert_eq!(
            eng.get("DP-1", "1"),
            Some(img.to_string_lossy().into_owned())
        );
        let last = backend.last("DP-1").expect("frame shown");
        assert_eq!((last.0, last.1), (16, 16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preload_counts_stills() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [1, 2, 3]);
        png(&b, [4, 5, 6]);
        eng.set_effect(transition::Effect::Cut);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();
        // Already cached via set; preload finds both.
        assert_eq!(eng.preload_all(2), 2);
        assert_eq!(eng.preloaded_count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A removed output must not keep per-monitor state: re-adding the same
    /// connector name would otherwise reuse `shown` and skip the first paint.
    #[test]
    fn hotplug_retain_forgets_removed_outputs() {
        let (eng, _backend) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [1, 2, 3]);
        png(&b, [4, 5, 6]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-2", "1", &b.to_string_lossy())
            .unwrap();
        assert_eq!(eng.frame_cache_len(), 2);

        eng.retain_monitors(&["DP-1".to_string()]);
        assert_eq!(eng.frame_cache_len(), 1, "removed output kept its frame");
        // Repainting DP-2 after it is re-added must paint, not skip.
        let changed = eng.apply_current_known(&[("DP-2".to_string(), 1)]);
        assert_eq!(changed, vec![("DP-2".to_string(), 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same image assigned to many workspaces must be decoded once: the
    /// preload used to spend its whole four-image budget on duplicates.
    #[test]
    fn preload_does_not_decode_one_image_many_times() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("same.png");
        png(&a, [7, 8, 9]);
        for ws in 1..=4 {
            eng.set_wallpaper("DP-1", &ws.to_string(), &a.to_string_lossy())
                .unwrap();
        }
        assert_eq!(eng.preload_all(4), 1, "duplicate paths were decoded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replacing an image in place must repaint the new pixels: the caches used
    /// to key on the path alone and keep serving the old content.
    #[test]
    fn replaced_file_content_is_redecoded() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let p = dir.join("hero.png");
        png(&p, [255, 0, 0]);
        eng.present("DP-1", None, &p.to_string_lossy()).unwrap();
        let first = backend.last("DP-1").unwrap().2;
        // Red is B,G,R,A = (0,0,255,255) in the engine's compositor order.
        assert_eq!(&first[0..4], &[0, 0, 255, 255]);

        png(&p, [0, 0, 255]);
        eng.present("DP-1", None, &p.to_string_lossy()).unwrap();
        let second = backend.last("DP-1").unwrap().2;
        assert_eq!(&second[0..4], &[255, 0, 0, 255], "stale cached pixels");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing file must not be assigned: the workspace would keep failing to
    /// paint until someone edited the TOML by hand.
    #[test]
    fn a_failed_present_does_not_persist_the_assignment() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        assert!(eng
            .set_wallpaper("DP-1", "1", "/nonexistent/typo.png")
            .is_err());
        assert_eq!(eng.get("DP-1", "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A transition cut short by a newer request must not count as applied: the
    /// screen holds a partial blend, so the next repaint for the same target has
    /// to draw a complete frame instead of being skipped as "already shown".
    #[test]
    fn an_interrupted_transition_is_repainted() {
        use std::sync::Arc;

        #[derive(Default)]
        struct Recording {
            shown: std::sync::Mutex<Vec<Vec<u8>>>,
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl SurfaceBackend for Recording {
            fn name(&self) -> &'static str {
                "recording"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, frame: &[u8], _w: u32, _h: u32) {
                let mut shown = locks::lock(&self.shown);
                let n = shown.len();
                shown.push(frame.to_vec());
                drop(shown);
                if n == 0 {
                    if let Some(tx) = locks::lock(&self.started).take() {
                        let _ = tx.send(());
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(Recording::default());
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(1200);
        let img = dir.join("a.png");
        png(&img, [200, 40, 40]);

        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            let path = img.to_string_lossy().into_owned();
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "1", &path).unwrap();
            })
        };
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("animation must start");
        eng.request_repaint();
        worker.join().unwrap();
        let painted = locks::lock(&backend.shown).len();
        assert!(painted < transition::frame_count(1200), "not cut short");

        // The daemon's next pass (a queued event, or a re-assert) must paint.
        let changed = eng.repaint_active(&[("DP-1".into(), 1)], Some(transition::Effect::Cut));
        assert_eq!(
            changed,
            vec![("DP-1".to_string(), 1)],
            "repaint was skipped"
        );
        let last = locks::lock(&backend.shown).last().cloned().unwrap();
        assert_eq!(&last[0..4], &[40, 40, 200, 255], "partial frame left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A workspace switch has its own transition. Replaying the configured
    /// wallpaper-change transition is the "extra slide after the swap"; the
    /// switch effect is independent and defaults to a cross-fade.
    #[test]
    fn a_workspace_switch_uses_the_switch_transition() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counter(AtomicUsize);
        impl SurfaceBackend for Counter {
            fn name(&self) -> &'static str {
                "counter"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, _frame: &[u8], _width: u32, _height: u32) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(Counter(AtomicUsize::new(0)));
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer {
                present: true,
                ..Default::default()
            }),
            backend.clone(),
        )
        .unwrap();
        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(1200);
        let a = dir.join("ws1.png");
        let b = dir.join("ws2.png");
        png(&a, [200, 30, 30]);
        png(&b, [30, 30, 200]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();
        let explicit = backend.0.load(Ordering::SeqCst);
        assert!(
            explicit > 2,
            "an explicit set must still animate with the configured transition"
        );

        // Workspace 2 was the last one set; switching to 1 is event-driven.
        eng.set_switch_effect(transition::Effect::Slide);
        let before = backend.0.load(Ordering::SeqCst);
        let painted = eng.apply_current_known(&[("DP-1".into(), 1)]);
        assert_eq!(painted, vec![("DP-1".to_string(), 1)]);
        assert!(
            backend.0.load(Ordering::SeqCst) - before > 1,
            "the switch transition must run even though `transition` is separate"
        );

        // `none` on a switch snaps: one frame, no animation.
        eng.set_effect(transition::Effect::Slide);
        eng.set_switch_effect(transition::Effect::Cut);
        let before = backend.0.load(Ordering::SeqCst);
        eng.apply_current_known(&[("DP-1".into(), 2)]);
        assert_eq!(
            backend.0.load(Ordering::SeqCst) - before,
            1,
            "switch_transition = none must cut"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_current_paints_active_workspace_mapping() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("ws1.png");
        let b = dir.join("ws2.png");
        png(&a, [200, 30, 30]);
        png(&b, [30, 200, 30]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();

        // Workspace 1 is active: the repaint must paint ws1's image.
        eng.apply_current_known(&[("DP-1".into(), 1)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 30, 200]);

        // Switching to workspace 2 repaints with ws2's image.
        eng.apply_current_known(&[("DP-1".into(), 2)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 200, 30]);

        // An unmapped workspace keeps the current image (no guessing).
        eng.apply_current_known(&[("DP-1".into(), 9)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 200, 30]);

        // Unknown monitor is a no-op, never a panic.
        eng.apply_current_known(&[("HDMI-9".into(), 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animated_without_player_errors() {
        let dir = std::env::temp_dir().join(format!("wf-eng-np-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer::default()), // present=false
            Arc::new(NullBackend::default()),
        )
        .unwrap();
        let err = eng.set_wallpaper("DP-1", "1", "/v/clip.mp4").unwrap_err();
        assert!(matches!(err, EngineError::Player(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
