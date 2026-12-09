//! Hyprland workspace watcher (best-effort, no hard dependency).
//!
//! Connects to the compositor's event socket (`socket2.sock`), and whenever a
//! line mentions a workspace change, asks the pipeline to re-apply the mapped
//! wallpaper for every known monitor. When the socket is unreachable the
//! watcher sleeps and retries; the daemon works fine without it (explicit
//! `wallpaper.set` still applies).

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// How long the pipeline waits before re-asserting the mapping, so a repaint
/// that landed mid-compositor-animation gets corrected. Override with
/// `WALLFLUX_SETTLE_MS` for tuning.
pub fn settle() -> Duration {
    let ms = std::env::var("WALLFLUX_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(500);
    Duration::from_millis(ms)
}

/// Locate the Hyprland event socket from public env vars.
///
/// Hyprland names the event socket `.socket2.sock`; some builds expose
/// `socket2.sock` instead, so both candidates are tried.
pub fn socket_path() -> Option<PathBuf> {
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())?;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|s| !s.is_empty())?;
    let dir = PathBuf::from(runtime).join("hypr").join(sig);
    let dotted = dir.join(".socket2.sock");
    if dotted.exists() {
        return Some(dotted);
    }
    Some(dir.join("socket2.sock"))
}

/// A workspace change (or monitor hotplug) as reported by the compositor.
///
/// `focusedmon`/`moveworkspace` name the monitor they describe, so those need no
/// `hyprctl` call. A bare `workspace>>N` does **not**: Hyprland emits it for
/// workspace changes on any monitor, so attributing it to the last focused
/// monitor painted the wrong output on multi-monitor setups. The worker now
/// discovers the per-monitor mapping for those events instead.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Switch {
    pub monitor: Option<String>,
    pub workspace: Option<i32>,
    /// A monitor was added or removed: per-monitor state must be re-discovered.
    pub monitors_changed: bool,
    /// A workspace was created or destroyed. Hyprland does not always emit a
    /// `workspace` line for the *other* monitors when a workspace moves away or
    /// is destroyed, so with more than one output this also needs discovery.
    pub workspace_list_changed: bool,
}

/// Parse one compositor event line into a [`Switch`], if it is relevant.
///
/// Recognised: `focusedmon[ v2]>>MON,WS`, `workspace[ v2]>>WS[,NAME]`,
/// `moveworkspace*>>WS[,MON]`, `monitoradded*`/`monitorremoved*`.
/// `createworkspace*`/`destroyworkspace*` are *not* switches: they describe
/// other workspaces, and treating them as switches repainted the screen two
/// extra times per change.
pub fn parse_switch(line: &str) -> Option<Switch> {
    let (event, payload) = line.split_once(">>")?;
    let first_i32 = |s: &str| s.trim().parse::<i32>().ok();
    fn next_monitor<'a>(parts: &mut std::str::Split<'a, char>) -> Option<String> {
        parts
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    }
    let mut parts = payload.split(',');
    match event {
        "focusedmon" | "focusedmonv2" => {
            let monitor = parts.next()?.trim().to_string();
            Some(Switch {
                monitor: (!monitor.is_empty()).then_some(monitor),
                workspace: first_i32(parts.next().unwrap_or("")),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        }
        "workspace" | "workspacev2" => {
            // Named/special workspaces do not have an id we can map; ignoring
            // the line is better than asking `hyprctl` for a workspace we can
            // never paint.
            let workspace = first_i32(parts.next().unwrap_or(""))?;
            Some(Switch {
                monitor: None,
                workspace: Some(workspace),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        }
        // v1 is `NAME,MONITOR`; v2 is `ID,NAME,MONITOR`. Reading part 1 as the
        // monitor for v2 fabricated a monitor named after the workspace id.
        "moveworkspace" => Some(Switch {
            workspace: first_i32(parts.next().unwrap_or("")),
            monitor: next_monitor(&mut parts),
            monitors_changed: false,
            workspace_list_changed: false,
        }),
        "moveworkspacev2" => {
            let workspace = first_i32(parts.next().unwrap_or(""))?;
            let _name = parts.next(); // workspace name, not a monitor
            Some(Switch {
                monitor: next_monitor(&mut parts),
                workspace: Some(workspace),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        }
        // Hotplug changes the monitor set; the worker re-discovers sizes and
        // active workspaces and drops per-monitor state for removed outputs.
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" => Some(Switch {
            monitor: None,
            workspace: None,
            monitors_changed: true,
            workspace_list_changed: false,
        }),
        // A workspace moving away or being destroyed can change another
        // monitor's active workspace without a `workspace` event for it.
        "createworkspace" | "createworkspacev2" | "destroyworkspace" | "destroyworkspacev2" => {
            Some(Switch {
                monitor: None,
                workspace: None,
                monitors_changed: false,
                workspace_list_changed: true,
            })
        }
        _ => None,
    }
}

/// Reconnect backoff bounds.
const BACKOFF_MIN: Duration = Duration::from_millis(200);
const BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Whether a closed connection earned a backoff reset.
///
/// Resetting the backoff on *every* received line defeated the throttle: a
/// socket that accepts a connection, delivers one line and hangs up (the stale
/// signature case the loop already documents) reconnected at ~5 Hz forever.
fn session_was_healthy(elapsed: Duration, lines: usize) -> bool {
    elapsed >= Duration::from_secs(1) || lines >= 8
}

fn grow_backoff(current: Duration) -> Duration {
    (current * 2).min(BACKOFF_MAX)
}

/// Blocking watcher loop. Calls `on_change()` on every workspace line.
/// Reconnects forever; returns only on fatal internal error (never, today).
pub fn watch(on_change: impl Fn(Switch) + Send + 'static) {
    std::thread::spawn(move || {
        // Fast backoff until the first successful connect: a missed connect at
        // startup would silently drop the first workspace switches.
        let mut backoff = BACKOFF_MIN;
        loop {
            match socket_path() {
                Some(path) => match UnixStream::connect(&path) {
                    Ok(stream) => {
                        // No read timeout: a timeout closed the socket once a
                        // minute, and the reconnect gap silently dropped the
                        // switches that happened while it was closed.
                        let reader = BufReader::new(stream);
                        let connected_at = std::time::Instant::now();
                        let mut lines = 0usize;
                        for line in reader.lines().map_while(Result::ok) {
                            lines += 1;
                            let Some(change) = parse_switch(&line) else {
                                continue;
                            };
                            // One switch emits a burst of events
                            // (workspace/workspacev2/createworkspace/…). Signal at
                            // once and keep reading: never sleep on this thread.
                            // A sleep here blocked the reader, so during fast
                            // switching the later events were not even parsed until
                            // it finished. The pipeline schedules the post-settle
                            // re-asserts itself (see `worker_loop`).
                            if std::env::var("WALLFLUX_DEBUG").is_ok() {
                                eprintln!("wallflux: watch trigger: {line}");
                            }
                            on_change(change);
                        }
                        // The socket closed (Hyprland restarting, or a stale
                        // signature that accepts the connection then hangs up).
                        // Without this sleep the loop reconnects immediately and
                        // spins a core at 100%.
                        if session_was_healthy(connected_at.elapsed(), lines) {
                            backoff = BACKOFF_MIN;
                        }
                        std::thread::sleep(backoff);
                        backoff = grow_backoff(backoff);
                    }
                    Err(_) => {
                        std::thread::sleep(backoff);
                        backoff = grow_backoff(backoff);
                    }
                },
                None => {
                    std::thread::sleep(backoff);
                    backoff = grow_backoff(backoff);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_switch_events() {
        // Focus switch: both monitor and workspace are known.
        assert_eq!(
            parse_switch("focusedmonv2>>DP-1,4"),
            Some(Switch {
                monitor: Some("DP-1".into()),
                workspace: Some(4),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );
        assert_eq!(
            parse_switch("focusedmon>>HDMI-A-1,2"),
            Some(Switch {
                monitor: Some("HDMI-A-1".into()),
                workspace: Some(2),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );
        // Workspace-only events carry no monitor: the worker discovers it.
        assert_eq!(
            parse_switch("workspacev2>>7,7"),
            Some(Switch {
                monitor: None,
                workspace: Some(7),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );

        assert_eq!(
            parse_switch("moveworkspace>>5,DP-2"),
            Some(Switch {
                monitor: Some("DP-2".into()),
                workspace: Some(5),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );
        // v2 has an extra workspace-name field before the monitor.
        assert_eq!(
            parse_switch("moveworkspacev2>>5,five,DP-2"),
            Some(Switch {
                monitor: Some("DP-2".into()),
                workspace: Some(5),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );
        // Workspace lifecycle lines carry no active-workspace information for
        // this monitor; the worker re-discovers when several outputs exist.
        assert_eq!(
            parse_switch("createworkspacev2>>9,9"),
            Some(Switch {
                monitor: None,
                workspace: None,
                monitors_changed: false,
                workspace_list_changed: true,
            })
        );
        assert_eq!(
            parse_switch("destroyworkspace>>9"),
            Some(Switch {
                monitor: None,
                workspace: None,
                monitors_changed: false,
                workspace_list_changed: true,
            })
        );
        // Named/special workspaces cannot be mapped: ignore instead of forking.
        assert_eq!(parse_switch("workspace>>special:scratch"), None);
        assert_eq!(
            parse_switch("workspacev2>>-99,special:scratch"),
            Some(Switch {
                monitor: None,
                workspace: Some(-99),
                monitors_changed: false,
                workspace_list_changed: false,
            })
        );
        assert_eq!(
            parse_switch("activespecialv2>>0x55,special:scratch,DP-1"),
            None
        );
        // Unrelated events are ignored.
        assert_eq!(parse_switch("activewindow>>kitty,123"), None);
        assert_eq!(parse_switch(""), None);
        assert_eq!(parse_switch("workspacev2>>x,y"), None);
        // Hotplug is a switch with no workspace: it forces re-discovery.
        for line in [
            "monitoradded>>HEADLESS-1",
            "monitoraddedv2>>1,HEADLESS-1,Headless",
            "monitorremoved>>HEADLESS-1",
            "monitorremovedv2>>1,HEADLESS-1,Headless",
        ] {
            let sw = parse_switch(line).expect(line);
            assert!(sw.monitors_changed, "{line}");
            assert_eq!((sw.monitor, sw.workspace), (None, None), "{line}");
        }
    }

    /// The reconnect throttle must survive a socket that accepts, sends one
    /// line and hangs up: that was the one busy loop left in the daemon.
    #[test]
    fn a_one_line_session_does_not_reset_the_backoff() {
        assert!(!session_was_healthy(Duration::from_millis(20), 1));
        assert!(!session_was_healthy(Duration::from_millis(900), 7));
        assert!(session_was_healthy(Duration::from_secs(1), 1));
        assert!(session_was_healthy(Duration::from_millis(10), 8));
        assert_eq!(grow_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(grow_backoff(Duration::from_secs(2)), Duration::from_secs(2));
    }

    #[test]
    fn socket_path_needs_env() {
        // Must not panic regardless of environment.
        let _ = socket_path();
    }

    /// Process env is global: this test must not delete a developer's own
    /// values, and it must not race another test in the same binary.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_env<T>(vars: &[(&str, &str)], body: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous: Vec<(String, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|(k, _)| ((*k).to_string(), std::env::var_os(k)))
            .collect();
        for (k, v) in vars {
            std::env::set_var(k, v);
        }
        let out = body();
        for (k, v) in previous {
            match v {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
        out
    }

    #[test]
    fn prefers_dotted_socket_name() {
        let root = std::env::temp_dir().join(format!("wf-sock2-{}", std::process::id()));
        let dir = root.join("hypr/sig");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".socket2.sock"), b"").unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let p = with_env(
            &[
                ("XDG_RUNTIME_DIR", &root_s),
                ("HYPRLAND_INSTANCE_SIGNATURE", "sig"),
            ],
            || socket_path().unwrap(),
        );
        assert!(p.ends_with(".socket2.sock"), "{}", p.display());
        let _ = std::fs::remove_dir_all(&root);
    }
}
