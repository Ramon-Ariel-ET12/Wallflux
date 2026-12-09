//! End-to-end daemon test in a fully sandboxed environment.
//!
//! A fake `PATH` provides stub `gsettings`/`hyprctl`/`notify-send`/`ffmpeg`
//! binaries so the test never touches the host session. The daemon runs with
//! temp HOME/XDG dirs and a sandboxed theme root.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

fn uid() -> String {
    format!("{}-{}", std::process::id(), wallflux_test_nonce())
}

fn wallflux_test_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

struct Sandbox {
    root: PathBuf,
    sock: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn start() -> Self {
        Self::start_with_hyprctl("#!/bin/sh\nexit 0\n")
    }

    fn start_with_env(key: &str, value: &str) -> Self {
        Self::start_full("#!/bin/sh\nexit 0\n", &[(key, value)])
    }

    /// `hyprctl_script` lets a test present a fake compositor (monitors with an
    /// active workspace) so the workspace-switch path can be driven.
    fn start_with_hyprctl(hyprctl_script: &str) -> Self {
        Self::start_full(hyprctl_script, &[])
    }

    fn start_full(hyprctl_script: &str, extra_env: &[(&str, &str)]) -> Self {
        let extra: Vec<(String, String)> = extra_env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Self::start_full_with(hyprctl_script, move |_root| extra)
    }

    /// Like [`Sandbox::start_full`], but the caller can create root-relative
    /// fixtures and add environment values that depend on the sandbox path
    /// (a fake compositor script that reads per-monitor workspace files, a
    /// logging `gsettings` stub, a fake Hyprland event socket).
    fn start_full_with(
        hyprctl_script: &str,
        prepare: impl FnOnce(&Path) -> Vec<(String, String)>,
    ) -> Self {
        let root = std::env::temp_dir().join(format!("wf-e2e-{}", uid()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "home/.config/wallflux",
            "run",
            "cache",
            "fakebin",
            "walls",
            "theme",
            "templates",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // Fake system binaries: hermetic, always succeed (except ffmpeg).
        fake_bin(
            &root.join("fakebin"),
            "gsettings",
            // Optional call log for tests that must prove a command was (not)
            // run, e.g. "theme set must not flip gsettings before a palette".
            "#!/bin/sh\nif [ -n \"$GSETTINGS_LOG\" ]; then printf '%s\\n' \"$*\" >> \"$GSETTINGS_LOG\"; fi\necho \"'prefer-dark'\"\nexit 0\n",
        );
        fake_bin(&root.join("fakebin"), "hyprctl", hyprctl_script);
        fake_bin(&root.join("fakebin"), "notify-send", "#!/bin/sh\nexit 0\n");
        fake_bin(&root.join("fakebin"), "ffmpeg", "#!/bin/sh\nexit 1\n");

        // Wallpaper fixture: teal image with a vivid patch.
        let wall = root.join("walls/wall.png");
        let mut img = image::RgbImage::new(48, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([40, (100 + x) as u8, (140 + y) as u8]);
        }
        for x in 16..32 {
            for y in 16..32 {
                img.put_pixel(x, y, image::Rgb([200, 50, 70]));
            }
        }
        img.save(&wall).unwrap();

        // Wallflux ships no templates: the sandbox writes its own, exactly as a
        // user would, and declares them below.
        for (file, body) in [
            ("gtk3.css", "@define-color bg {{ colors.background.hex }};\n"),
            ("gtk4.css", "@define-color bg {{ colors.background.hex }};\n"),
            ("qt6ct.conf", "[ColorScheme]\nactive={{ colors.primary.hex }}\n"),
            ("kde.colors", "[Colors:Window]\nBackgroundNormal={{ colors.background.hex }}\n"),
            ("panel.scss", "$bg: {{ colors.background.hex }};\n"),
            ("zellij.kdl", "themes { wallflux { text_unselected { base \"{{ colors.on_background.hex }}\" } } }\n"),
            ("hypr.lua", "return { primary = \"{{ colors.primary.hex }}\" }\n"),
            ("shell.json", "{\"bg\": \"{{ colors.background.hex }}\"}\n"),
        ] {
            std::fs::write(root.join("templates").join(file), body).unwrap();
        }

        // Minimal config pointing everything at the sandbox. Templates are
        // declared here, not in the binary, so the sandbox lists the ones it
        // wants the daemon to render into its own tree.
        let mut config = format!(
            "[wallpaper]\ndir = \"{}\"\ntransition = \"cut\"\n\n[palette]\ncache = true\n\n\
             [theme]\nkdeglobals = \"{}\"\nzellij_config = \"{}\"\n",
            root.join("walls/state").display(),
            root.join("config/kdeglobals").display(),
            root.join("config/zellij/config.kdl").display(),
        );
        for (name, file, out) in [
            ("gtk3", "gtk3.css", "config/gtk-3.0/gtk.css"),
            ("gtk4", "gtk4.css", "config/gtk-4.0/gtk.css"),
            ("qt6ct", "qt6ct.conf", "config/qt6ct/colors/wallflux.conf"),
            ("kde", "kde.colors", "data/color-schemes/wallflux.colors"),
            ("panel_scss", "panel.scss", "cache/colors.scss"),
            ("zellij", "zellij.kdl", "config/zellij/themes/wallflux.kdl"),
            ("hypr", "hypr.lua", "config/hypr/generated/color.lua"),
            ("shell_json", "shell.json", "theme/colors-shell.json"),
        ] {
            config.push_str(&format!(
                "[templates.{name}]\ninput_path = \"{}\"\noutput_path = \"{}\"\n",
                root.join("templates").join(file).display(),
                root.join(out).display()
            ));
        }
        std::fs::write(root.join("home/.config/wallflux/config.toml"), config).unwrap();

        let extra_env = prepare(&root);
        let extra_env: Vec<(&str, &str)> = extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let sock = root.join("run/wallflux.sock");
        let child = spawn_daemon(&root, &sock, &extra_env);
        Self {
            root,
            sock,
            daemon: Some(child),
        }
    }

    /// Stop and start the daemon on the same sandbox: state must be on disk,
    /// not in memory, and the sequence must not restart at 1.
    fn restart(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = wf_ipc::Client::connect(&self.sock)
                .and_then(|mut c| c.call(wf_ipc::methods::DAEMON_QUIT, json!({})));
            std::thread::sleep(Duration::from_millis(300));
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.sock);
        self.daemon = Some(spawn_daemon(&self.root, &self.sock, &[]));
    }

    /// Ask the daemon to quit and wait for the child process, returning its
    /// exit code (None when it had to be killed).
    fn quit_and_wait(&mut self) -> Option<i32> {
        let mut child = self.daemon.take()?;
        let _ = wf_ipc::Client::connect(&self.sock)
            .and_then(|mut c| c.call(wf_ipc::methods::DAEMON_QUIT, json!({})));
        for _ in 0..100 {
            if let Ok(Some(status)) = child.try_wait() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    fn wait_exit(&mut self) -> Option<std::process::ExitStatus> {
        let mut child = self.daemon.take()?;
        for _ in 0..100 {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    fn signal(&self, signal: &str) {
        if let Some(child) = &self.daemon {
            let _ = Command::new("kill")
                .args([format!("-{signal}"), child.id().to_string()])
                .status();
        }
    }

    fn client(&self) -> wf_ipc::Client {
        wf_ipc::Client::connect(&self.sock).expect("connect")
    }

    fn wall(&self) -> String {
        self.root
            .join("walls/wall.png")
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = wf_ipc::Client::connect(&self.sock)
                .and_then(|mut c| c.call(wf_ipc::methods::DAEMON_QUIT, json!({})));
            std::thread::sleep(Duration::from_millis(300));
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Spawn `wallfluxd` against an already-prepared sandbox root and wait until it
/// answers `ping`.
/// The sandboxed environment every spawned daemon gets (paths, fake PATH).
fn daemon_command(root: &Path, sock: &Path, foreground: bool) -> Command {
    let daemon_bin = env!("CARGO_BIN_EXE_wallfluxd");
    let path = format!(
        "{}:{}",
        root.join("fakebin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut command = Command::new(daemon_bin);
    command.arg("run");
    if foreground {
        command.arg("--foreground");
    }
    command
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "--config",
            &root
                .join("home/.config/wallflux/config.toml")
                .to_string_lossy(),
            "--state",
            &root.join("cache/state.json").to_string_lossy(),
        ])
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/.config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("WALLFLUX_THEME_ROOT", root.join("theme"))
        // Templates are files now, not compiled in: seed the sandbox from the
        // repo copy so an apply has something to render.
        .env("WALLFLUX_TEMPLATES", root.join("templates"))
        .env("PATH", path)
        .env("WALLFLUX_DEBUG", "1");
    command
}

/// A minimal sandbox root for testing the detached (`wallfluxd run`) path,
/// which the `Sandbox` helper never exercises.
fn detached_root() -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("wf-e2e-detached-{}", uid()));
    let _ = std::fs::remove_dir_all(&root);
    for d in [
        "home/.config/wallflux",
        "run",
        "cache",
        "fakebin",
        "walls",
        "theme",
    ] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    fake_bin(&root.join("fakebin"), "gsettings", "#!/bin/sh\nexit 0\n");
    fake_bin(&root.join("fakebin"), "hyprctl", "#!/bin/sh\nexit 0\n");
    fake_bin(&root.join("fakebin"), "notify-send", "#!/bin/sh\nexit 0\n");
    fake_bin(&root.join("fakebin"), "ffmpeg", "#!/bin/sh\nexit 1\n");
    let config = format!(
        "[wallpaper]\ndir = \"{}\"\ntransition = \"cut\"\n",
        root.join("walls/state").display()
    );
    std::fs::write(root.join("home/.config/wallflux/config.toml"), config).unwrap();
    let sock = root.join("run/wallflux.sock");
    (root, sock)
}

fn spawn_daemon(root: &Path, sock: &Path, extra_env: &[(&str, &str)]) -> Child {
    let mut command = daemon_command(root, sock, true);
    for (k, v) in extra_env {
        command.env(k, v);
    }
    let mut child = command
        .stdout(Stdio::null())
        // Keep the daemon's log: a failing assertion is much easier to read
        // next to what the daemon actually did.
        .stderr(Stdio::from(
            std::fs::File::create(root.join("daemon.log")).unwrap(),
        ))
        .spawn()
        .expect("spawn wallfluxd");

    let mut live = false;
    for _ in 0..100 {
        if wf_ipc::is_live(sock) {
            live = true;
            break;
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "daemon did not come up");
    child
}

fn fake_bin(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(script.as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Switching workspaces must bring the colours and theme with the wallpaper, by
/// itself: a switch used to leave the palette stale until a client called `set`
/// again (~1 s later), and that call repainted the transition a second time.
#[test]
fn workspace_switch_applies_palette_and_theme_once() {
    let hyprctl = "#!/bin/sh\nif [ \"$1\" = monitors ]; then \
echo '[{\"name\":\"TEST-0\",\"width\":1920,\"height\":1080,\"activeWorkspace\":{\"id\":1}}]'; \
fi\nexit 0\n";
    let sb = Sandbox::start_with_hyprctl(hyprctl);
    let mut c = sb.client();

    // Assign with `wallpaper_only`: it must not generate a palette or rewrite the
    // theme (seeding touches every workspace and used to run a chain for each).
    let _: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert!(
        c.call(wf_ipc::methods::PALETTE_GET, json!({})).is_err(),
        "wallpaper_only must not apply the palette"
    );

    // The compositor is on ws 1, so repainting the active mapping (what the
    // workspace watcher triggers) must follow it with the palette and theme: a
    // switch used to leave them stale until a client called `set` again.
    let _: Value = c.call(wf_ipc::methods::DAEMON_RELOAD, json!({})).unwrap();
    let mut palette = Value::Null;
    for _ in 0..80 {
        if let Ok(p) = c.call(wf_ipc::methods::PALETTE_GET, json!({})) {
            palette = p;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        palette["source_color"].is_string(),
        "the switch must generate the palette, not wait for a client: {palette}\n--- daemon log ---\n{}",
        std::fs::read_to_string(sb.root.join("daemon.log")).unwrap_or_default()
    );

    // The theme is written by the queued repaint, so wait for it to settle.
    let theme_file = sb.root.join("config/gtk-3.0/gtk.css");
    let mut mtime = None;
    for _ in 0..80 {
        if let Ok(meta) = std::fs::metadata(&theme_file) {
            let t = meta.modified().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            if let Ok(again) = std::fs::metadata(&theme_file) {
                if again.modified().unwrap() == t {
                    mtime = Some(t);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let mtime = mtime.expect("the switch must write the theme, not wait for a client");

    // A client echoing the same wallpaper right after (a shell reacting to the
    // switch) is free: no second transition, no rewritten theme.
    std::thread::sleep(Duration::from_millis(20));
    let echo: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(echo["palette"], json!(true), "{echo}");
    assert_eq!(
        mtime,
        std::fs::metadata(&theme_file).unwrap().modified().unwrap(),
        "the echo after a switch must not rewrite the theme (it would repaint the transition)"
    );
}

#[test]
fn daemon_lifecycle_and_chain() {
    let sb = Sandbox::start();
    let mut c = sb.client();

    // status shows a degraded wallpaper engine (no compositor here) but ready others.
    let status: Value = c.call(wf_ipc::methods::STATUS, json!({})).unwrap();
    assert_eq!(status["engines"]["color"], json!("ready"));
    assert_eq!(status["degraded"], json!(true));
    // A shell hides video wallpapers when no player is installed, so the two
    // fields must agree: `player` names the binary exactly when support is true.
    // (Not asserting a fixed value: whether mpvpaper is on the host is not part
    // of the sandbox, and the daemon resolves it from `which`.)
    assert_eq!(
        status["animated_supported"].as_bool(),
        Some(status["player"].is_string()),
        "{status}"
    );

    // Repeating the same set immediately must be free: the daemon memoises the
    // last chain, because a shell applies a wallpaper and then its debounce asks
    // again, which used to rewrite every theme file twice.
    let first: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "9"}),
        )
        .unwrap();
    assert_eq!(first["palette"], json!(true), "{first}");
    let theme_file = sb.root.join("config/gtk-3.0/gtk.css");
    let first_mtime = std::fs::metadata(&theme_file).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let second: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "9"}),
        )
        .unwrap();
    assert_eq!(second["palette"], json!(true), "{second}");
    let second_mtime = std::fs::metadata(&theme_file).unwrap().modified().unwrap();
    assert_eq!(
        first_mtime, second_mtime,
        "an identical repeat must not rewrite the theme files"
    );

    // Set a wallpaper: full chain runs (still image, fake gsettings).
    let set: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(set["palette"], json!(true));
    assert_eq!(set["theme"], json!(true), "{set}");

    // Wallpaper state persisted and queryable.
    let get: Value = c
        .call(wf_ipc::methods::WALLPAPER_GET, json!({"monitor": "TEST-0"}))
        .unwrap();
    assert!(get.to_string().contains("wall.png"), "{get}");

    // Palette exposes roles + base16 for the active mode.
    let pal: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(pal["colors"].as_object().unwrap().len(), 36, "{pal}");
    assert_eq!(pal["base16"].as_object().unwrap().len(), 16);

    // Rendering a user template works through the daemon.
    let rendered: Value = c
        .call(
            wf_ipc::methods::PALETTE_RENDER,
            json!({"template": "bg={{ colors.background.hex }}"}),
        )
        .unwrap();
    assert!(rendered["output"].as_str().unwrap().starts_with("bg=#"));

    // Theme variant round-trips through the fake gsettings.
    let theme: Value = c.call(wf_ipc::methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("dark"));
    let apply: Value = c.call(wf_ipc::methods::THEME_APPLY, json!({})).unwrap();
    assert!(
        apply["components"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["ok"] == json!(true)),
        "{apply}"
    );

    // Theme files landed in the sandbox (never in the real $HOME).
    assert!(sb.root.join("config/gtk-3.0/gtk.css").is_file());
    assert!(sb.root.join("config/gtk-4.0/gtk.css").is_file());

    // Cache reports entries; second set is a palette cache hit.
    let info: Value = c.call(wf_ipc::methods::CACHE_INFO, json!({})).unwrap();
    assert!(info["palette"]["entries"].as_u64().unwrap() >= 1);
    let _ = c.call(
        wf_ipc::methods::WALLPAPER_SET,
        json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
    );
    let pal2: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(pal2["from_cache"], json!(true));

    // Event subscription: the promised notification must actually arrive, and a
    // filter must be honoured (it used to be accepted and ignored).
    let notifications = subscribe_and_collect(&sb, &["wallpaper.changed"], || {
        let _ = c.call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
        );
    });
    assert!(
        notifications
            .iter()
            .any(|n| n["method"] == json!("wallpaper.changed")),
        "no wallpaper.changed notification: {notifications:?}"
    );
    assert!(
        notifications
            .iter()
            .all(|n| n["method"] == json!("wallpaper.changed")),
        "the filter was ignored: {notifications:?}"
    );

    // Unknown method and bad params are typed errors.
    assert!(c.call("nope.nope", json!({})).is_err());
    assert!(c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": "/nonexistent.png"})
        )
        .is_err());
}

/// Subscribe with `events`, run `trigger`, and return every notification read
/// within a short window.
fn subscribe_and_collect(sb: &Sandbox, events: &[&str], trigger: impl FnOnce()) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(&sb.sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1,
                     "method": wf_ipc::methods::EVENTS_SUBSCRIBE,
                     "params": {"events": events}});
    writeln!(stream, "{req}").unwrap();
    let mut reader = BufReader::new(stream);
    let mut ack = String::new();
    reader.read_line(&mut ack).unwrap();
    trigger();
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
            out.push(v);
        }
    }
    out
}

#[test]
fn startup_honours_env_overrides() {
    // `WALLFLUX_*` used to be applied only on reload, so a daemon started with
    // this override still ran the config file's transition.
    let sb = Sandbox::start_with_env("WALLFLUX_TRANSITION", "fade");
    let mut c = sb.client();
    let cfg: Value = c
        .call(
            wf_ipc::methods::CONFIG_GET,
            json!({"key": "wallpaper.transition"}),
        )
        .unwrap();
    assert_eq!(cfg["value"], json!("fade"));
}

#[test]
fn preview_runs_on_the_paint_thread_and_does_not_persist() {
    let sb = Sandbox::start_with_hyprctl(
        "#!/bin/sh\nif [ \"$1\" = monitors ]; then \
echo '[{\"name\":\"TEST-0\",\"width\":1920,\"height\":1080,\"activeWorkspace\":{\"id\":1}}]'; \
fi\nexit 0\n",
    );
    let mut c = sb.client();
    let _: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let preview: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_PREVIEW,
            json!({"path": sb.wall(), "monitor": "TEST-0"}),
        )
        .unwrap();
    assert_eq!(preview["ok"], json!(true));
    let cleared: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_PREVIEW_CLEAR,
            json!({"monitor": "TEST-0"}),
        )
        .unwrap();
    assert_eq!(cleared["ok"], json!(true));
    // Preview must not have changed the assignment.
    let got: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

#[test]
fn wallpaper_only_announces_no_palette_change() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let reply: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(reply["wallpaper_only"], json!(true));
    // Neither stage ran, so the reply must not claim they were applied.
    assert_eq!(reply["palette"], json!(false), "{reply}");
    assert_eq!(reply["theme"], json!(false), "{reply}");
    assert!(
        c.call(wf_ipc::methods::PALETTE_GET, json!({})).is_err(),
        "a wallpaper-only assign must not generate a palette"
    );
    // No `palette.changed` may be published for a palette that was not written.
    let notes = subscribe_and_collect(&sb, &[], || {
        let _: Value = c
            .call(
                wf_ipc::methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2",
                       "wallpaper_only": true}),
            )
            .unwrap();
    });
    assert!(
        notes
            .iter()
            .all(|n| n["method"] != json!("palette.changed")),
        "palette.changed published for a skipped palette: {notes:?}"
    );
}

/// The seed sweep's guard: a workspace that already has an assignment must be
/// left alone. This is the safety property behind the recorded incident where a
/// shell's re-seed overwrote a user's video wallpaper.
#[test]
fn only_if_missing_never_clobbers_an_assignment() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let other = sb.root.join("walls/second.png");
    image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 200, 30, 255]))
        .save(&other)
        .unwrap();

    let first: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(first["applied"].as_array().unwrap().len(), 1);

    let skipped: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": other.to_string_lossy(), "monitor": "TEST-0",
                   "workspace": "1", "only_if_missing": true, "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(skipped["applied"], json!([]), "{skipped}");
    assert_eq!(skipped["skipped"][0]["reason"], json!("already assigned"));

    let got: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

/// A typo in `config get` must fail like a typo in `wallpaper.transition`
/// (INVALID_PARAMS), not return a successful result carrying an `error` field.
#[test]
fn config_get_rejects_unknown_keys() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let err = c
        .call(wf_ipc::methods::CONFIG_GET, json!({"key": "theme.gtkk"}))
        .unwrap_err();
    match err {
        wf_ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
}

/// Assignments and the event sequence must survive a daemon restart: the state
/// is on disk, and `seq` restarted at 1 while the persisted summary was higher.
#[test]
fn state_and_seq_survive_a_restart() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let first: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let seq = first["seq"].as_u64().expect("seq");

    sb.restart();
    let mut c = sb.client();
    let list: Value = c.call(wf_ipc::methods::WALLPAPER_LIST, json!({})).unwrap();
    assert_eq!(
        list["monitors"][0]["workspaces"]["1"],
        json!(sb.wall()),
        "assignments did not survive the restart: {list}"
    );
    let next: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
        )
        .unwrap();
    assert!(
        next["seq"].as_u64().unwrap() > seq,
        "seq went backwards after restart: {next} vs {seq}"
    );
}

/// Templates are data files now, so the daemon must be able to say where each
/// one comes from and where it is installed.
#[test]
fn template_list_reports_inputs_destinations_and_hooks() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let listed: Value = c.call(wf_ipc::methods::TEMPLATE_LIST, json!({})).unwrap();
    let templates = listed["templates"].as_array().expect("templates array");
    let names: Vec<&str> = templates
        .iter()
        .map(|t| t["name"].as_str().unwrap_or(""))
        .collect();
    // Exactly what this sandbox's config declares — no built-in list.
    for name in [
        "gtk3",
        "gtk4",
        "qt6ct",
        "kde",
        "panel_scss",
        "zellij",
        "hypr",
        "shell_json",
    ] {
        assert!(names.contains(&name), "missing {name} in {names:?}");
    }
    assert_eq!(names.len(), 8, "{names:?}");
    for t in templates {
        assert!(t["error"].is_null(), "{}: {}", t["name"], t["error"]);
        assert!(
            t["input"].as_str().unwrap_or("").starts_with("/"),
            "{}: input must be absolute",
            t["name"]
        );
        assert!(
            !t["destination"].as_str().unwrap_or("").is_empty(),
            "{} has no destination",
            t["name"]
        );
    }
    let gtk3 = templates.iter().find(|t| t["name"] == "gtk3").unwrap();
    assert!(
        gtk3["destination"]
            .as_str()
            .unwrap()
            .ends_with("gtk-3.0/gtk.css"),
        "{gtk3}"
    );
}

#[test]
fn config_and_transition_and_quit() {
    let sb = Sandbox::start();
    let mut c = sb.client();

    let cfg: Value = c
        .call(
            wf_ipc::methods::CONFIG_GET,
            json!({"key": "wallpaper.transition"}),
        )
        .unwrap();
    assert_eq!(cfg["value"], json!("none")); // "cut" is accepted as an alias of none

    let tr: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_TRANSITION,
            json!({"name": "fade"}),
        )
        .unwrap();
    assert_eq!(tr["transition"], json!("fade"));
    let tr2: Value = c
        .call(wf_ipc::methods::WALLPAPER_TRANSITION, json!({}))
        .unwrap();
    assert_eq!(tr2["transition"], json!("fade"));

    // cache clear works.
    let cleared: Value = c
        .call(wf_ipc::methods::CACHE_CLEAR, json!({"scope": "posters"}))
        .unwrap();
    assert!(cleared["removed"].is_number());

    // quit unlinks the socket.
    let quit: Value = c.call(wf_ipc::methods::DAEMON_QUIT, json!({})).unwrap();
    assert_eq!(quit["ok"], json!(true));
}

// ---------------------------------------------------------------------------
// Daemon lifecycle and exit status
// ---------------------------------------------------------------------------

#[test]
fn detached_start_blocks_until_ready_and_quits_cleanly() {
    let (root, sock) = detached_root();
    let out = daemon_command(&root, &sock, false).output().unwrap();
    assert!(
        out.status.success(),
        "detached start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        wf_ipc::is_live(&sock),
        "parent exited 0 but no daemon answers"
    );

    let mut c = wf_ipc::Client::connect(&sock).unwrap();
    let _: Value = c.call(wf_ipc::methods::DAEMON_QUIT, json!({})).unwrap();
    // The reply is written before the shutdown side effects run, so poll the
    // socket name itself (the property that matters), not liveness.
    let mut removed = false;
    for _ in 0..100 {
        if !sock.exists() {
            removed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(removed, "quit must remove the socket");
    assert!(!wf_ipc::is_live(&sock), "daemon kept answering after quit");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn detached_start_fails_when_the_socket_is_owned() {
    let (root, sock) = detached_root();
    let mut first = spawn_daemon(&root, &sock, &[]);
    let out = daemon_command(&root, &sock, false).output().unwrap();
    assert!(
        !out.status.success(),
        "a second daemon reported success while another owns the socket"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another daemon"),
        "stderr did not name the conflict: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The running daemon is untouched.
    assert!(wf_ipc::is_live(&sock));
    let _ = wf_ipc::Client::connect(&sock)
        .and_then(|mut c| c.call(wf_ipc::methods::DAEMON_QUIT, json!({})));
    let _ = first.wait();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn detached_start_reports_an_invalid_config() {
    let (root, sock) = detached_root();
    std::fs::write(
        root.join("home/.config/wallflux/config.toml"),
        "[palette]\nmode = \"bogus\"\n",
    )
    .unwrap();
    let out = daemon_command(&root, &sock, false).output().unwrap();
    assert!(!out.status.success(), "invalid config reported success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("config"),
        "stderr did not explain the failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!wf_ipc::is_live(&sock));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quit_exits_zero_and_removes_the_socket() {
    let mut sb = Sandbox::start();
    assert_eq!(sb.quit_and_wait(), Some(0));
    assert!(!sb.sock.exists(), "quit must remove the socket file");
}

#[test]
fn sigterm_exits_zero() {
    let mut sb = Sandbox::start();
    sb.signal("TERM");
    let status = sb.wait_exit().expect("daemon did not exit on SIGTERM");
    assert!(
        status.success(),
        "SIGTERM must be a clean shutdown: {status}"
    );
}

#[test]
fn sigkill_leaves_a_stale_socket_and_a_restart_recovers() {
    let mut sb = Sandbox::start();
    sb.signal("KILL");
    let status = sb.wait_exit().expect("daemon did not die on SIGKILL");
    assert!(!status.success());
    assert!(
        sb.sock.exists(),
        "SIGKILL cannot clean up; the socket stays"
    );
    // A fresh start must remove the stale socket and answer.
    sb.restart();
    let mut c = sb.client();
    let pong: Value = c.call(wf_ipc::methods::PING, json!({})).unwrap();
    assert_eq!(pong, json!({"pong": true}));
}

#[test]
fn status_reports_a_failed_theme_stage_and_the_running_state() {
    let sb = Sandbox::start_full_with("#!/bin/sh\nexit 0\n", |root| {
        // A failing gsettings makes the icons component fail.
        fake_bin(&root.join("fakebin"), "gsettings", "#!/bin/sh\nexit 1\n");
        vec![("WALLFLUX_ICON_THEME".into(), "Definitely-Missing".into())]
    });
    let mut c = sb.client();
    let _: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let status: Value = c.call(wf_ipc::methods::STATUS, json!({})).unwrap();
    assert_eq!(status["state"], json!("running"), "{status}");
    assert_eq!(
        status["engines"]["theme"],
        json!("failed"),
        "a failed theme chain must not be reported as ready: {status}"
    );
    assert_eq!(status["last_pipeline"]["theme"]["ok"], json!(false));
}

// ---------------------------------------------------------------------------
// Explicit variant persistence
// ---------------------------------------------------------------------------

#[test]
fn explicit_variant_persists_across_wallpapers_reload_and_restart() {
    let mut sb = Sandbox::start_full_with("#!/bin/sh\nexit 0\n", |root| {
        vec![(
            "GSETTINGS_LOG".into(),
            root.join("gsettings.log").to_string_lossy().into_owned(),
        )]
    });
    let mut c = sb.client();
    let _: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();

    let set: Value = c
        .call(wf_ipc::methods::THEME_SET, json!({"variant": "light"}))
        .unwrap();
    assert_eq!(set["override"], json!("light"), "{set}");
    let theme: Value = c.call(wf_ipc::methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("light"));
    assert_eq!(theme["override"], json!("light"));
    let palette: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(palette["mode"], json!("light"));
    // An explicit choice writes gsettings even when a shell owns the variant.
    let log = std::fs::read_to_string(sb.root.join("gsettings.log")).unwrap_or_default();
    assert!(
        log.contains("prefer-light"),
        "explicit set did not write gsettings: {log}"
    );

    // A wallpaper change must keep it.
    let _: Value = c
        .call(
            wf_ipc::methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
        )
        .unwrap();
    let palette: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(
        palette["mode"],
        json!("light"),
        "wallpaper change reverted the variant"
    );

    // A reload must keep it.
    let _: Value = c.call(wf_ipc::methods::DAEMON_RELOAD, json!({})).unwrap();
    let theme: Value = c.call(wf_ipc::methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["override"], json!("light"));

    // A restart must keep it (state file, not memory).
    sb.restart();
    let mut c = sb.client();
    let theme: Value = c.call(wf_ipc::methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("light"), "{theme}");
    assert_eq!(theme["override"], json!("light"));
    let palette: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(palette["mode"], json!("light"));

    // `auto` returns to the configured mode and clears the override.
    let auto: Value = c
        .call(wf_ipc::methods::THEME_SET, json!({"variant": "auto"}))
        .unwrap();
    assert_eq!(auto["override"], Value::Null, "{auto}");
    let theme: Value = c.call(wf_ipc::methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["override"], Value::Null);
    assert_eq!(theme["variant"], json!("dark"));
    let palette: Value = c.call(wf_ipc::methods::PALETTE_GET, json!({})).unwrap();
    assert_eq!(palette["mode"], json!("dark"));
}

#[test]
fn theme_set_without_a_palette_does_not_touch_gsettings() {
    let sb = Sandbox::start_full_with("#!/bin/sh\nexit 0\n", |root| {
        vec![(
            "GSETTINGS_LOG".into(),
            root.join("gsettings.log").to_string_lossy().into_owned(),
        )]
    });
    let mut c = sb.client();
    assert!(
        c.call(wf_ipc::methods::THEME_SET, json!({"variant": "light"}))
            .is_err(),
        "theme set must fail without a palette"
    );
    let log = std::fs::read_to_string(sb.root.join("gsettings.log")).unwrap_or_default();
    assert!(
        !log.contains("color-scheme"),
        "an errored theme set flipped the desktop: {log}"
    );
}

// ---------------------------------------------------------------------------
// Multi-monitor event attribution
// ---------------------------------------------------------------------------

#[test]
fn a_bare_workspace_event_is_attributed_by_discovery_not_by_focus() {
    let script = r#"#!/bin/sh
if [ "$1" = monitors ]; then
  a=$(cat "$WF_ROOT/ws_a" 2>/dev/null || echo 1)
  b=$(cat "$WF_ROOT/ws_b" 2>/dev/null || echo 1)
  echo "[{\"name\":\"TEST-0\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$a}},{\"name\":\"TEST-1\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$b}}]"
fi
exit 0
"#;
    let sb = Sandbox::start_full_with(script, |root| {
        std::fs::write(root.join("ws_a"), "1").unwrap();
        std::fs::write(root.join("ws_b"), "1").unwrap();
        vec![
            ("WF_ROOT".into(), root.to_string_lossy().into_owned()),
            ("HYPRLAND_INSTANCE_SIGNATURE".into(), "testsig".into()),
        ]
    });
    let mut c = sb.client();
    for (monitor, workspace) in [("TEST-0", "1"), ("TEST-1", "5")] {
        let _: Value = c
            .call(
                wf_ipc::methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": monitor, "workspace": workspace,
                       "wallpaper_only": true}),
            )
            .unwrap();
        assert!(c.call(wf_ipc::methods::PALETTE_GET, json!({})).is_err());
    }

    // TEST-1 moves to workspace 5 while focus stays on TEST-0. The event carries
    // no monitor; only discovery can attribute it correctly.
    std::fs::write(sb.root.join("ws_b"), "5").unwrap();
    let dir = sb.root.join("run/hypr/testsig");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join(".socket2.sock")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut stream, _)) = listener.accept() {
            // The stale focused-monitor line followed by a bare workspace event
            // is exactly the sequence that used to repaint TEST-0 with ws 5.
            let _ = writeln!(stream, "focusedmon>>TEST-0,1");
            let _ = writeln!(stream, "workspacev2>>5,5");
            let _ = stream.flush();
            let _ = tx.send(());
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the watcher must connect to the fake compositor socket");

    let log = sb.root.join("daemon.log");
    let mut text = String::new();
    let expected = r#"switch -> [("TEST-0", 1), ("TEST-1", 5)]"#;
    for _ in 0..100 {
        text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains(expected) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        text.contains(expected),
        "the bare workspace event was not attributed by discovery:\n{text}"
    );
    assert!(
        !text.contains(r#"("TEST-0", 5)"#),
        "the event was attributed to the focused monitor:\n{text}"
    );
}
