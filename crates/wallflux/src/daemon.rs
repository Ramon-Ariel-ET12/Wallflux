//! `wallfluxd` — the Wallflux daemon.
//!
//! Only the work that genuinely needs a persistent process lives here: owning a
//! layer-shell surface per output, driving animated wallpapers, and following
//! workspace switches so the visible workspace's wallpaper (and therefore its
//! palette) is the one applied. Everything else — palette generation, JSON
//! export, template rendering, configuration reads — is a plain function the
//! CLI runs without a daemon.
//!
//! A wallpaper change is one chain: wallpaper engine → color engine → palette
//! JSON → templates. The engines never call each other; this file's
//! [`Pipeline`] is what sequences them.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use wallflux_core::{paths, Config};

use crate::app;
use crate::ipc::{methods, EventHub, Handler, Response, RpcError};
use crate::pipeline::Pipeline;
use crate::state::AppliedState;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared daemon state behind the IPC handler.
pub struct Daemon {
    config_path: PathBuf,
    state_path: PathBuf,
    socket_path: Mutex<Option<PathBuf>>,
    pipeline: Pipeline,
    hub: Arc<EventHub>,
    start_ms: u64,
    seq: AtomicU64,
    /// A shutdown was requested (quit RPC or a termination signal). The accept
    /// loop and connection threads observe this and leave cleanly.
    stopping: AtomicBool,
    /// The shutdown side effects (players, final event, accept wake-up) ran.
    shutdown_done: AtomicBool,
}

impl Daemon {
    pub fn from_config(
        config: Config,
        config_path: PathBuf,
        state_path: PathBuf,
    ) -> Result<Arc<Self>, String> {
        // The sequence number is persisted with the last summary; restarting at
        // 1 would make events go backwards for a client that orders by `seq`.
        let state = AppliedState::load(&state_path).map_err(|e| e.to_string())?;
        let hub = EventHub::new();
        let pipeline = Pipeline::new(
            &config,
            state_path.clone(),
            Arc::clone(&hub),
            state.variant_override.clone(),
        )?;
        Ok(Arc::new(Self {
            config_path,
            state_path,
            socket_path: Mutex::new(None),
            pipeline,
            hub,
            start_ms: now_ms(),
            seq: AtomicU64::new(state.last_pipeline.seq.saturating_add(1).max(1)),
            stopping: AtomicBool::new(false),
            shutdown_done: AtomicBool::new(false),
        }))
    }

    /// Fresh state from disk. The pipeline persists every chain, so disk — not
    /// the startup snapshot — is the source of truth.
    fn load_state(&self) -> AppliedState {
        AppliedState::load(&self.state_path).unwrap_or_else(|e| {
            eprintln!("wallfluxd: cannot read state: {e}; reporting empty state");
            AppliedState::new()
        })
    }

    /// Reload configuration from disk and apply it to the live engine.
    fn reload(&self) -> Result<Value, RpcError> {
        let config = Config::load(&self.config_path).map_err(|e| RpcError {
            code: Response::ENGINE_FAILED,
            message: e.to_string(),
            data: None,
        })?;
        self.pipeline.reconfigure(&config);
        self.pipeline.apply_current();
        // A template edit in the reloaded config must take effect now, not on
        // the next wallpaper change (the repaint above is queued and may find
        // nothing to do when the active mapping is already painted).
        match self.pipeline.republish() {
            Some(applied) if !applied.all_ok() => {
                eprintln!(
                    "wallfluxd: reload rendered with failures: {}",
                    applied.failure_summary()
                );
            }
            Some(_) => {}
            None => {}
        }
        self.pipeline.note_backend_change();
        self.hub.publish(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "reloaded"}),
        );
        Ok(json!({"ok": true}))
    }

    /// Announce that the daemon finished starting (called after the socket is
    /// bound). A subscriber that connects later misses it; `status` is the
    /// authoritative snapshot.
    fn publish_ready(&self) {
        self.hub.publish(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "ready"}),
        );
        self.pipeline.note_backend_change();
    }

    fn begin_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Stop external work, publish the final state and wake the accept loop.
    /// Idempotent; safe to call from a connection thread or the signal thread.
    fn perform_shutdown(&self) {
        if self.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        self.hub.publish(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "stopping"}),
        );
        // External players are children of this process; without this they are
        // re-parented and keep painting after the daemon is gone.
        self.pipeline.stop_players();
        // Wake the accept loop: it checks `stopping()` after every accept.
        if let Some(path) = wallflux_wallpaper::locks::lock(&self.socket_path).clone() {
            let _ = std::os::unix::net::UnixStream::connect(path);
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst)
    }
}

impl Handler for Daemon {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn on_shutdown(&self) {
        self.perform_shutdown();
    }

    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            methods::PING => Ok(json!({"pong": true})),
            methods::STATUS => Ok(self.status()),
            methods::WALLPAPER_SET => self.wallpaper_set(params),
            methods::WALLPAPER_GET => Ok(self.wallpaper_get(params)),
            methods::WALLPAPER_LIST => Ok(self.wallpaper_list()),
            methods::WALLPAPER_TRANSITION => self.transition(params),
            methods::WALLPAPER_PREVIEW => self.preview(params, false),
            methods::WALLPAPER_PREVIEW_CLEAR => self.preview(params, true),
            methods::THEME_GET => Ok(self.theme_get()),
            methods::THEME_SET => self.theme_set(params),
            methods::CACHE_INFO => Ok(self.cache_info()),
            methods::CACHE_CLEAR => self.cache_clear(params),
            methods::DAEMON_RELOAD => self.reload(),
            methods::DAEMON_QUIT => {
                // The reply is written by the connection thread first; the
                // shutdown side effects run afterwards (see `Handler::on_shutdown`).
                self.begin_stop();
                Ok(json!({"ok": true}))
            }
            _ => Err(RpcError {
                code: Response::METHOD_NOT_FOUND,
                message: format!("unknown method {method}"),
                data: None,
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Method implementations
// ---------------------------------------------------------------------------

impl Daemon {
    fn status(&self) -> Value {
        let state = self.load_state();
        // One availability probe (a PATH scan) feeds both fields.
        let player = self.pipeline.player_name();
        let degraded = self.pipeline.wallpaper_degraded();
        let stage = |outcome: &crate::state::StageOutcome| -> &'static str {
            // An empty detail means "no chain ran yet": the engine itself is
            // available. `wallpaper_only` records the color stages as skipped,
            // and a finished-with-error stage is reported as failed.
            if outcome.detail.starts_with("skipped") {
                "skipped"
            } else if !outcome.ok && !outcome.detail.is_empty() {
                "failed"
            } else {
                "ready"
            }
        };
        let wallpaper = if degraded {
            "degraded (no compositor)"
        } else {
            stage(&state.last_pipeline.wallpaper)
        };
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "state": if self.stopping.load(Ordering::SeqCst) { "stopping" } else { "running" },
            "uptime_s": now_ms().saturating_sub(self.start_ms) / 1000,
            "degraded": degraded,
            // Animated wallpapers need an external player (mpvpaper); a client
            // can hide video entries when this is false.
            "animated_supported": player.is_some(),
            "player": player,
            "engines": {
                "wallpaper": wallpaper,
                "wallpaper_backend": self.pipeline.wallpaper_backend_name(),
                "color": stage(&state.last_pipeline.palette),
                "theme": stage(&state.last_pipeline.theme),
            },
            "last_pipeline": {
                "seq": state.last_pipeline.seq,
                "wallpaper": {"ok": state.last_pipeline.wallpaper.ok,
                              "detail": state.last_pipeline.wallpaper.detail},
                "palette": {"ok": state.last_pipeline.palette.ok,
                            "detail": state.last_pipeline.palette.detail,
                            "elapsed_ms": state.last_pipeline.palette.elapsed_ms},
                "theme": {"ok": state.last_pipeline.theme.ok,
                          "detail": state.last_pipeline.theme.detail,
                          "elapsed_ms": state.last_pipeline.theme.elapsed_ms},
            },
        })
    }

    fn wallpaper_set(&self, params: &Value) -> Result<Value, RpcError> {
        let path = crate::ipc::req_str(params, "path")?;
        let expanded = paths::expand_home(&path).to_string_lossy().into_owned();
        if !Path::new(&expanded).is_file() {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: format!("no such file: {expanded}"),
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        let monitor = crate::ipc::opt_str(params, "monitor")
            .or_else(|| self.pipeline.first_monitor())
            .ok_or_else(|| RpcError {
                code: Response::INVALID_PARAMS,
                message: "no monitor known; pass \"monitor\" explicitly".into(),
                data: Some(json!({"stage": "wallpaper"})),
            })?;
        let workspace = crate::ipc::opt_str(params, "workspace").unwrap_or_else(|| "1".into());
        // Seeding calls pass this so a workspace that already has an assignment
        // (for example a video) is never overwritten with the default wallpaper.
        if params
            .get("only_if_missing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && self.pipeline.wallpaper_for(&monitor, &workspace).is_some()
        {
            let seq = self.next_seq();
            let existing = self.pipeline.wallpaper_for(&monitor, &workspace);
            self.hub.publish(
                crate::ipc::events::WALLPAPER_CHANGED,
                json!({"monitor": monitor, "workspace": workspace,
                       "path": existing, "skipped": "assigned", "seq": seq}),
            );
            return Ok(json!({
                "applied": [],
                "skipped": [{"monitor": monitor, "workspace": workspace, "reason": "already assigned"}],
                "seq": seq,
            }));
        }
        // `wallpaper_only`: assign and paint, but leave the palette and templates
        // alone (seeding touches every workspace; ten chains on startup is both
        // slow and pointless).
        let wallpaper_only = params
            .get("wallpaper_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let seq = self.next_seq();
        match self
            .pipeline
            .set_wallpaper_with(&monitor, &workspace, &expanded, seq, wallpaper_only)
        {
            Ok(report) => {
                // A failed wallpaper stage is not a success: nothing was
                // painted and nothing was assigned (the engine validates and
                // presents before persisting). Report it as an engine failure
                // instead of a reply that only lacks `palette`/`theme`.
                if report.failed_stage == "wallpaper" {
                    self.hub.publish(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": "wallpaper", "seq": seq,
                               "detail": report.failed_detail}),
                    );
                    return Err(RpcError {
                        code: Response::ENGINE_FAILED,
                        message: report.failed_detail,
                        data: Some(json!({"stage": "wallpaper", "seq": seq})),
                    });
                }
                self.hub.publish(
                    crate::ipc::events::WALLPAPER_CHANGED,
                    json!({"monitor": report.monitor, "workspace": report.workspace,
                           "path": report.path, "seq": seq}),
                );
                if !report.palette_ran {
                    // Nothing was generated, so nothing may be announced (a bogus
                    // `palette.changed` made bars re-read a palette that had not
                    // been written).
                } else if !report.palette_ok {
                    self.hub.publish(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": report.failed_stage, "seq": seq,
                               "detail": report.failed_detail}),
                    );
                } else {
                    self.hub.publish(
                        crate::ipc::events::PALETTE_CHANGED,
                        json!({"mode": report.palette_mode, "from_cache": report.palette_cached,
                               "seq": seq}),
                    );
                    self.hub.publish(
                        crate::ipc::events::THEME_CHANGED,
                        json!({"variant": report.variant, "partial": !report.theme_ok, "seq": seq}),
                    );
                    if !report.theme_ok {
                        self.hub.publish(
                            crate::ipc::events::PIPELINE_FAILED,
                            json!({"stage": "theme", "seq": seq, "detail": report.failed_detail}),
                        );
                    }
                }
                Ok(json!({
                    "applied": [{"monitor": report.monitor, "workspace": report.workspace}],
                    "palette": report.palette_ok,
                    "theme": report.theme_ok,
                    // What the caller asked for, not "the palette did not run"
                    // (a failed chain also has not run one).
                    "wallpaper_only": wallpaper_only,
                    "degraded": report.degraded,
                    "seq": seq,
                }))
            }
            Err(e) => Err(RpcError {
                code: Response::ENGINE_FAILED,
                message: e,
                data: Some(json!({"stage": "wallpaper", "seq": seq})),
            }),
        }
    }

    fn wallpaper_get(&self, params: &Value) -> Value {
        // The engine's assignments are the only source of truth (the state file
        // records outcomes, not mappings).
        match crate::ipc::opt_str(params, "monitor") {
            Some(mon) => {
                let ws = self.pipeline.workspaces_for(&mon);
                match crate::ipc::opt_str(params, "workspace") {
                    Some(w) => json!({"entries": [{"monitor": mon, "workspace": w,
                        "path": ws.get(&w)}]}),
                    None => json!({"entries": ws.iter().map(|(w, p)|
                        json!({"monitor": mon, "workspace": w, "path": p})).collect::<Vec<_>>()}),
                }
            }
            None => json!({"entries": self.pipeline
                .monitors()
                .into_iter()
                .flat_map(|m| self.pipeline.workspaces_for(&m).into_iter().map(move |(w, p)|
                    json!({"monitor": m, "workspace": w, "path": p})))
                .collect::<Vec<_>>()}),
        }
    }

    fn wallpaper_list(&self) -> Value {
        json!({"monitors": self.pipeline
            .monitors()
            .into_iter()
            .map(|m| json!({"name": m.clone(), "workspaces": self.pipeline.workspaces_for(&m)}))
            .collect::<Vec<_>>(),
            "known_monitors": self.pipeline.known_monitors()})
    }

    fn transition(&self, params: &Value) -> Result<Value, RpcError> {
        match crate::ipc::opt_str(params, "name") {
            Some(name) => match self.pipeline.set_transition(&name) {
                Ok(()) => Ok(json!({"transition": name})),
                // An unknown transition is a bad request, not a successful
                // reply carrying an `error` field.
                Err(e) => Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: e,
                    data: Some(json!({"stage": "wallpaper"})),
                }),
            },
            None => Ok(json!({"transition": self.pipeline.transition()})),
        }
    }

    fn preview(&self, params: &Value, clear: bool) -> Result<Value, RpcError> {
        let monitor = crate::ipc::opt_str(params, "monitor")
            .or_else(|| self.pipeline.first_monitor())
            .ok_or_else(|| RpcError {
                code: Response::INVALID_PARAMS,
                message: "no monitor known; pass \"monitor\" explicitly".into(),
                data: None,
            })?;
        if clear {
            self.pipeline
                .preview_clear(&monitor)
                .map_err(|e| RpcError {
                    code: Response::ENGINE_FAILED,
                    message: e,
                    data: None,
                })?;
            return Ok(json!({"ok": true}));
        }
        let path = crate::ipc::req_str(params, "path")?;
        self.pipeline
            .preview(&monitor, &paths::expand_home(&path).to_string_lossy())
            .map_err(|e| RpcError {
                code: Response::ENGINE_FAILED,
                message: e,
                data: None,
            })?;
        Ok(json!({"ok": true}))
    }

    fn theme_get(&self) -> Value {
        let state = self.load_state();
        json!({
            "variant": state.variant,
            // The explicit choice, or null while the config owns it.
            "override": self.pipeline.variant_override(),
            "variant_mode": self.pipeline.variant_mode(),
        })
    }

    fn theme_set(&self, params: &Value) -> Result<Value, RpcError> {
        let variant = crate::ipc::req_str(params, "variant")?;
        if !matches!(variant.as_str(), "dark" | "light" | "auto") {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: "variant must be \"dark\", \"light\" or \"auto\"".into(),
                data: None,
            });
        }
        // `set_variant` regenerates and publishes the palette first and persists
        // the override itself (`auto` clears it), so a failed apply cannot leave
        // the state claiming a variant that was never written.
        let applied = self.pipeline.set_variant(&variant).map_err(|e| RpcError {
            code: Response::ENGINE_FAILED,
            message: e,
            data: Some(json!({"stage": "theme"})),
        })?;
        let report = self.theme_get();
        self.hub.publish(
            crate::ipc::events::THEME_CHANGED,
            json!({"variant": report["variant"], "partial": !applied,
                   "seq": self.next_seq()}),
        );
        Ok(json!({"variant": variant, "applied": applied,
                  "resolved": report["variant"], "override": report["override"]}))
    }

    fn cache_info(&self) -> Value {
        let (entries, bytes) = self.pipeline.palette_cache_stats();
        let (posters, poster_bytes) = self.pipeline.poster_stats();
        let json_path = paths::palette_json_path();
        let json_bytes = std::fs::metadata(&json_path).map(|m| m.len()).unwrap_or(0);
        let state_bytes = std::fs::metadata(&self.state_path)
            .map(|m| m.len())
            .unwrap_or(0);
        json!({"palette": {"entries": entries, "bytes": bytes},
               "posters": {"entries": posters, "bytes": poster_bytes},
               "palette_json": {"path": json_path, "bytes": json_bytes},
               "state_bytes": state_bytes})
    }

    fn cache_clear(&self, params: &Value) -> Result<Value, RpcError> {
        let scope = crate::ipc::opt_str(params, "scope").unwrap_or_else(|| "all".into());
        let removed = match scope.as_str() {
            "palette" => self.pipeline.clear_palette_cache(),
            "posters" => self.pipeline.clear_posters(),
            "all" => self.pipeline.clear_palette_cache() + self.pipeline.clear_posters(),
            _ => {
                return Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: "scope must be palette|posters|all".into(),
                    data: None,
                })
            }
        };
        Ok(json!({"removed": removed}))
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// The daemon has no command surface: it is started and managed by the
/// `wallflux` CLI (`wallflux daemon run|restart|status|stop`), which is also
/// what the user service and the compositor autostart call. The flags below
/// are a transport detail of that launcher, not a second interface.
fn print_usage() {
    eprintln!(
        "wallfluxd [--foreground] [--socket PATH] [--config PATH] [--state PATH]\n\
         \n\
         This is the Wallflux daemon. Start it with `wallflux daemon run`\n\
         (or `wallflux daemon restart`), and inspect it with `wallflux status`.\n\
         \n\
         --foreground  stay attached (default when stdout is not a terminal)\n\
         --socket PATH override the IPC socket path\n\
         --config PATH override the config path\n\
         --state PATH  override the state file path"
    );
}

pub fn main() {
    let mut args = std::env::args().skip(1);
    let mut foreground = false;
    let mut socket: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut state: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--foreground" => foreground = true,
            "--socket" => socket = args.next().map(PathBuf::from),
            "--config" => config = args.next().map(PathBuf::from),
            "--state" => state = args.next().map(PathBuf::from),
            "-h" | "--help" => {
                print_usage();
                return;
            }
            other => {
                eprintln!(
                    "wallfluxd: unexpected argument '{other}' \
                     (start it with `wallflux daemon run`)"
                );
                std::process::exit(2);
            }
        }
    }

    // Background by default: re-spawn detached with --foreground and block
    // until the child reports that it actually started (socket bound, engines
    // open). Otherwise `wallflux daemon run && wallflux status` raced, and every
    // startup failure was written to /dev/null while the wrapper exited 0.
    if !foreground {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("wallfluxd: cannot locate own binary: {e}");
                std::process::exit(1);
            }
        };
        let (reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                eprintln!("wallfluxd: cannot create the readiness pipe: {e}");
                std::process::exit(1);
            }
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--foreground");
        if let Some(s) = &socket {
            cmd.arg("--socket").arg(s);
        }
        if let Some(c) = &config {
            cmd.arg("--config").arg(c);
        }
        if let Some(s) = &state {
            cmd.arg("--state").arg(s);
        }
        cmd.stdin(std::process::Stdio::null())
            // stdout is the one-line readiness channel (see `Ready`).
            .stdout(std::process::Stdio::from(writer))
            .stderr(std::process::Stdio::null())
            .env("WALLFLUX_READY", "1");
        match cmd.spawn() {
            Ok(child) => std::process::exit(wait_for_ready(child, reader)),
            Err(e) => {
                eprintln!("wallfluxd: cannot detach: {e}");
                std::process::exit(1);
            }
        }
    }

    let mut ready = Ready::detect();
    if let Err(e) = serve(socket, config, state, &mut ready) {
        eprintln!("wallfluxd: {e}");
        ready.fail(&e);
        std::process::exit(1);
    }
}

/// How long the background parent waits for the child's readiness line.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// One-shot readiness channel for the background path.
///
/// The parent spawns the child with stdout on a pipe and `WALLFLUX_READY=1`;
/// the child writes exactly one line (`ready` or `error <message>`) once it has
/// bound the socket. This makes startup failures visible to the caller's exit
/// code and stderr without `fork` or fd surgery.
struct Ready {
    out: Option<std::io::Stdout>,
    sent: bool,
}

impl Ready {
    fn detect() -> Self {
        Self {
            out: std::env::var_os("WALLFLUX_READY").map(|_| std::io::stdout()),
            sent: false,
        }
    }

    fn ready(&mut self) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "ready");
            let _ = out.flush();
            self.sent = true;
        }
    }

    fn fail(&mut self, message: &str) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "error {message}");
            let _ = out.flush();
            self.sent = true;
        }
    }
}

/// Wait for the child's readiness line and translate it into an exit code.
/// A dead child (EOF before a line) contributes its own exit code.
fn wait_for_ready(mut child: std::process::Child, reader: std::io::PipeReader) -> i32 {
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn({
        use std::io::BufRead;
        let mut lines = std::io::BufReader::new(reader).lines();
        move || loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if tx.send(Some(line)).is_err() {
                        break;
                    }
                }
                Some(Err(_)) | None => {
                    let _ = tx.send(None);
                    break;
                }
            }
        }
    });
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            eprintln!(
                "wallfluxd: no readiness signal within {}s; stopping the daemon",
                READY_TIMEOUT.as_secs()
            );
            let _ = child.kill();
            let _ = child.wait();
            return 1;
        }
        match rx.recv_timeout(left) {
            Ok(Some(line)) => {
                let line = line.trim();
                if line == "ready" {
                    return 0;
                }
                if let Some(message) = line.strip_prefix("error ") {
                    eprintln!("wallfluxd: {message}");
                    let _ = child.wait();
                    return 1;
                }
                // A descendant (ffmpeg, a player) can write to the inherited
                // stdout; the protocol is prefix-matched and noise is ignored.
            }
            Ok(None) => {
                let status = child.wait();
                eprintln!("wallfluxd: daemon exited before reporting readiness");
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait();
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
        }
    }
}

fn serve(
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    state: Option<PathBuf>,
    ready: &mut Ready,
) -> Result<(), String> {
    let socket_path = socket.unwrap_or_else(crate::ipc::socket_path);
    // Fail fast, before opening engines/caches or starting threads: a losing
    // second instance should not touch the running daemon's state.
    if crate::ipc::is_live(&socket_path) {
        return Err(format!(
            "another daemon owns {} (is another daemon running?)",
            socket_path.display()
        ));
    }
    let config_path = config.unwrap_or_else(Config::default_path);
    let state_path = state.unwrap_or_else(paths::state_path);
    let config = Config::load(&config_path).map_err(|e| e.to_string())?;
    // First run: populating the user template directory is safe (copies only
    // missing files) and keeps the system examples discoverable. This runs
    // before the first render, so a fresh install does not spend its first
    // startup reporting unresolved templates.
    if let Some(seeded) = app::seed_user_templates(&config) {
        eprintln!(
            "wallfluxd: seeded {} default templates into {} ({} already present)",
            seeded.copied.len(),
            config.templates_dir().display(),
            seeded.skipped.len()
        );
        for error in &seeded.errors {
            eprintln!("wallfluxd: cannot seed a template: {error}");
        }
    }
    let daemon = Daemon::from_config(config, config_path, state_path)?;
    *wallflux_wallpaper::locks::lock(&daemon.socket_path) = Some(socket_path.clone());

    // Signals: reload on HUP, orderly shutdown on TERM/INT. Calling
    // `process::exit` from this thread would skip player teardown and the
    // `daemon.quit` reply.
    {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        use signal_hook::iterator::Signals;
        let d = Arc::clone(&daemon);
        let mut signals =
            Signals::new([SIGTERM, SIGINT, SIGHUP]).map_err(|e| format!("signals: {e}"))?;
        std::thread::spawn(move || {
            for sig in signals.forever() {
                if sig == SIGHUP {
                    // A broken config edit must be visible, not silently ignored.
                    if let Err(e) = d.reload() {
                        eprintln!("wallfluxd: reload failed: {}", e.message);
                    }
                } else {
                    d.begin_stop();
                    d.perform_shutdown();
                }
            }
        });
    }

    // Follow workspace switches (best effort; the daemon works without it).
    {
        let daemon = Arc::clone(&daemon);
        wallflux_wallpaper::watch::watch(move |switch| daemon.pipeline.request_switch(switch));
    }

    let server = crate::ipc::Server::bind(&socket_path).map_err(|e| match e {
        crate::ipc::IpcError::Protocol(msg) => format!("{msg} (is another daemon running?)"),
        other => other.to_string(),
    })?;
    // Restrict socket permissions to the owner.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    // Startup succeeded: tell the parent (background path) and subscribers.
    daemon.publish_ready();
    ready.ready();

    // The first palette + paint run after readiness: a cold decode or a slow
    // hook must not make `wallflux daemon run` look like a startup failure, and the
    // socket is already bound so a client can connect and wait.
    {
        let daemon = Arc::clone(&daemon);
        std::thread::spawn(move || {
            // A panic here would otherwise leave a daemon that reports
            // `running` with no palette and no wallpaper.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                daemon.pipeline.startup_chain();
            }));
            if result.is_err() {
                eprintln!("wallfluxd: the startup chain panicked; reporting no palette");
            }
        });
    }

    let hub = Arc::clone(&daemon.hub);
    let result = server.run(daemon, hub).map_err(|e| format!("ipc: {e}"));
    // The accept loop returns after a shutdown request; remove the socket here,
    // not from a worker thread that could exit before the reply was flushed.
    let _ = std::fs::remove_file(&socket_path);
    result
}
