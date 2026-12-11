//! End-to-end tests for the application layer: the daemon chain, the exported
//! palette, the template distribution and the CLI's local commands.
//!
//! Everything runs in a sandbox: temp HOME/XDG roots, a fake `PATH` for
//! `hyprctl`/`ffmpeg`, and system templates pointed at this repository's
//! `assets/templates`. Nothing touches the host session.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use wallflux::ipc::{self, methods};

fn assets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/templates")
}

/// One sandbox root, its socket and the running daemon.
struct Sandbox {
    root: PathBuf,
    sock: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn start() -> Self {
        Self::start_with(|_root| {})
    }

    fn start_with(prepare: impl FnOnce(&Path)) -> Self {
        Self::start_full("#!/bin/sh\nexit 0\n", prepare)
    }

    /// `hyprctl_script` is installed as the fake compositor before the config is
    /// written; `prepare` may add more fixtures.
    fn start_full(hyprctl_script: &str, prepare: impl FnOnce(&Path)) -> Self {
        let root = std::env::temp_dir().join(format!("wf-e2e-{}-{}", std::process::id(), unique()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "home/.config/wallflux",
            "run",
            "cache",
            "fakebin",
            "walls",
            "data",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        fake_bin(&root.join("fakebin"), "hyprctl", hyprctl_script);
        // A video's first frame is not available in the sandbox.
        fake_bin(&root.join("fakebin"), "ffmpeg", "#!/bin/sh\nexit 1\n");

        // Wallpaper fixture: a teal gradient with one vivid patch.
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

        let config = format!(
            "[wallpaper]\ndir = \"{}\"\ntransition = \"none\"\n\n[palette]\ncache = true\n\n\
             [templates.gtk3]\noutput_path = \"{}\"\n\n\
             [templates.kde]\noutput_path = \"{}\"\n\n\
             [templates.panel]\ninput_path = \"{}\"\noutput_path = \"{}\"\nin_place = true\n",
            root.join("walls/assignments").display(),
            root.join("out/gtk-3.0/gtk.css").display(),
            root.join("out/color-schemes/wallflux.colors").display(),
            root.join("fixtures/panel.scss").display(),
            root.join("out/panel.scss").display(),
        );
        std::fs::create_dir_all(root.join("fixtures")).unwrap();
        std::fs::write(
            root.join("fixtures/panel.scss"),
            "$bg: {{ colors.background.hex }};\n",
        )
        .unwrap();
        std::fs::write(root.join("home/.config/wallflux/config.toml"), config).unwrap();

        prepare(&root);
        let sock = root.join("run/wallflux.sock");
        let daemon = spawn_daemon(&root, &sock);
        Self {
            root,
            sock,
            daemon: Some(daemon),
        }
    }

    fn wall(&self) -> String {
        self.root.join("walls/wall.png").display().to_string()
    }

    fn client(&self) -> ipc::Client {
        ipc::Client::connect(&self.sock).expect("connect to the daemon")
    }

    fn palette_json(&self) -> PathBuf {
        self.root.join("cache/wallflux/palette.json")
    }

    fn user_templates(&self) -> PathBuf {
        self.root.join("home/.config/wallflux/templates")
    }

    /// Stop and start the daemon on the same root: state and outputs must be on
    /// disk, not in memory.
    fn restart(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.sock);
        self.daemon = Some(spawn_daemon(&self.root, &self.sock));
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = ipc::Client::connect(&self.sock)
                .and_then(|mut c| c.call(methods::DAEMON_QUIT, json!({})));
            for _ in 0..100 {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

fn daemon_command(root: &Path, sock: &Path, foreground: bool) -> Command {
    // The daemon takes options only: the CLI is its interface.
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallfluxd"));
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
        // The shipped examples are the system-wide defaults.
        .env("WALLFLUX_SYSTEM_TEMPLATES_DIR", assets())
        .env(
            "WALLFLUX_TEMPLATES_DIR",
            root.join("home/.config/wallflux/templates"),
        )
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("fakebin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("WALLFLUX_DEBUG", "1")
        // The fake compositor's event socket lives under this signature.
        .env("HYPRLAND_INSTANCE_SIGNATURE", "testsig");
    command
}

fn spawn_daemon(root: &Path, sock: &Path) -> Child {
    let mut child = daemon_command(root, sock, true)
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("daemon.log")).unwrap(),
        ))
        .spawn()
        .expect("spawn wallfluxd");
    for _ in 0..200 {
        if ipc::is_live(sock) {
            return child;
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "daemon did not come up\n--- log ---\n{}",
        std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
    );
}

fn fake_bin(dir: &Path, name: &str, script: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(script.as_bytes()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A CLI command in the sandbox environment (same roots as the daemon).
fn cli(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_wallflux"))
        .args(args)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/.config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("WALLFLUX_SYSTEM_TEMPLATES_DIR", assets())
        .env(
            "WALLFLUX_TEMPLATES_DIR",
            root.join("home/.config/wallflux/templates"),
        )
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("fakebin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .expect("run wallflux")
}

/// The wallpaper → palette JSON → templates chain, and the degraded-mode status.
#[test]
fn wallpaper_set_publishes_the_palette_and_renders_templates() {
    let sb = Sandbox::start();
    let mut c = sb.client();

    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["engines"]["color"], json!("ready"));
    assert_eq!(
        status["degraded"],
        json!(true),
        "no compositor in the sandbox"
    );
    assert_eq!(
        status["animated_supported"].as_bool(),
        Some(status["player"].is_string()),
        "{status}"
    );

    let set: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(set["palette"], json!(true), "{set}");
    assert_eq!(set["theme"], json!(true), "{set}");

    // The JSON palette is the standard output and always written.
    let json_path = sb.palette_json();
    let text = std::fs::read_to_string(&json_path).expect("palette.json written");
    let palette: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(palette["mode"], json!("dark"));
    assert_eq!(palette["image"], json!(sb.wall()));
    assert_eq!(palette["colors"].as_object().unwrap().len(), 36);
    assert_eq!(palette["base16"].as_object().unwrap().len(), 16);

    // A system-default template was seeded and rendered into its destination.
    let gtk = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    let primary = palette["colors"]["primary"]["hex"].as_str().unwrap();
    assert!(gtk.contains(primary), "gtk.css did not use the palette");
    assert!(!gtk.contains("{{"), "unsubstituted keyword in gtk.css");
    assert!(sb.user_templates().join("gtk3.css").is_file(), "seeded");
    assert!(sb.root.join("out/panel.scss").is_file());
    assert!(sb.root.join("out/color-schemes/wallflux.colors").is_file());

    // State is queryable and the theme variant is the resolved one.
    let get: Value = c
        .call(methods::WALLPAPER_GET, json!({"monitor": "TEST-0"}))
        .unwrap();
    assert!(get.to_string().contains("wall.png"), "{get}");
    let theme: Value = c.call(methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("dark"));
    assert_eq!(theme["variant_mode"], json!("auto"));
    assert_eq!(theme["override"], Value::Null);

    // A second set of the same wallpaper is a cache hit but still correct.
    let second: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
        )
        .unwrap();
    assert_eq!(second["palette"], json!(true));
    let palette2: Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(
        palette2["colors"], palette["colors"],
        "same image must yield the same palette"
    );

    let info: Value = c.call(methods::CACHE_INFO, json!({})).unwrap();
    assert!(info["palette"]["entries"].as_u64().unwrap() >= 1, "{info}");
    assert!(info["palette_json"]["bytes"].as_u64().unwrap() > 0);
}

/// `wallpaper_only` assigns and paints but must not publish a palette or
/// announce one.
#[test]
fn wallpaper_only_publishes_nothing() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(reply["wallpaper_only"], json!(true));
    assert_eq!(reply["palette"], json!(false), "{reply}");
    assert_eq!(reply["theme"], json!(false), "{reply}");
    assert!(
        !sb.palette_json().exists(),
        "a skipped palette was exported"
    );
    assert!(!sb.root.join("out/gtk-3.0/gtk.css").exists());

    let notes = subscribe_and_collect(&sb, &[], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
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

/// The chain emits the three notifications a client waits for.
#[test]
fn events_are_published_in_order_and_filtered() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let notes = subscribe_and_collect(&sb, &[], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
            )
            .unwrap();
    });
    let names: Vec<&str> = notes.iter().filter_map(|n| n["method"].as_str()).collect();
    for expected in ["wallpaper.changed", "palette.changed", "theme.changed"] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    assert!(
        names.iter().position(|n| *n == "wallpaper.changed")
            < names.iter().position(|n| *n == "palette.changed"),
        "wallpaper.changed must come before palette.changed: {names:?}"
    );

    // A filter is honoured, not merely accepted.
    let filtered = subscribe_and_collect(&sb, &["theme.changed"], || {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
            )
            .unwrap();
    });
    assert!(!filtered.is_empty(), "no events under a filter");
    assert!(
        filtered
            .iter()
            .all(|n| n["method"] == json!("theme.changed")),
        "the filter was ignored: {filtered:?}"
    );
}

fn subscribe_and_collect(sb: &Sandbox, events: &[&str], trigger: impl FnOnce()) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(&sb.sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1,
                     "method": methods::EVENTS_SUBSCRIBE,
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
        if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
            out.push(value);
        }
    }
    out
}

/// Assignments, the exported palette and the sequence number survive a restart.
#[test]
fn state_palette_and_seq_survive_a_restart() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let first: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let seq = first["seq"].as_u64().expect("seq");
    let palette = std::fs::read_to_string(sb.palette_json()).unwrap();

    sb.restart();
    let mut c = sb.client();
    let list: Value = c.call(methods::WALLPAPER_LIST, json!({})).unwrap();
    assert_eq!(
        list["monitors"][0]["workspaces"]["1"],
        json!(sb.wall()),
        "assignments did not survive the restart: {list}"
    );
    // The palette is republished from the assignments at startup, and it is the
    // same palette as before (cache-backed, no re-extraction).
    assert_eq!(
        std::fs::read_to_string(sb.palette_json()).unwrap(),
        palette,
        "the primed palette differs from the published one"
    );
    let next: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "3"}),
        )
        .unwrap();
    assert!(
        next["seq"].as_u64().unwrap() > seq,
        "seq went backwards after a restart: {next} vs {seq}"
    );
}

/// The explicit variant is persisted, survives a restart, and `auto` clears it.
#[test]
fn variant_override_persists_and_auto_restores_the_config() {
    let mut sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();

    let set: Value = c
        .call(methods::THEME_SET, json!({"variant": "light"}))
        .unwrap();
    assert_eq!(set["override"], json!("light"), "{set}");
    assert_eq!(set["resolved"], json!("light"));
    let published: Value =
        serde_json::from_str(&std::fs::read_to_string(sb.palette_json()).unwrap()).unwrap();
    assert_eq!(published["mode"], json!("light"), "{published}");

    sb.restart();
    let mut c = sb.client();
    let theme: Value = c.call(methods::THEME_GET, json!({})).unwrap();
    assert_eq!(theme["variant"], json!("light"), "{theme}");
    assert_eq!(theme["override"], json!("light"));

    let auto: Value = c
        .call(methods::THEME_SET, json!({"variant": "auto"}))
        .unwrap();
    assert_eq!(auto["override"], Value::Null, "{auto}");
    let published: Value =
        serde_json::from_str(&std::fs::read_to_string(sb.palette_json()).unwrap()).unwrap();
    assert_eq!(published["mode"], json!("dark"));
}

/// `theme set` before any palette must fail without publishing anything.
#[test]
fn theme_set_without_a_palette_fails_cleanly() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let err = c
        .call(methods::THEME_SET, json!({"variant": "light"}))
        .unwrap_err();
    assert!(err.to_string().contains("no palette"), "{err}");
    assert!(
        !sb.palette_json().exists(),
        "a failed set published a palette"
    );
    assert!(!sb.root.join("out/gtk-3.0/gtk.css").exists());
}

/// The seed sweep must never overwrite an existing assignment.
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
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1",
                   "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(first["applied"].as_array().unwrap().len(), 1);

    let skipped: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": other.display().to_string(), "monitor": "TEST-0",
                   "workspace": "1", "only_if_missing": true, "wallpaper_only": true}),
        )
        .unwrap();
    assert_eq!(skipped["applied"], json!([]), "{skipped}");
    assert_eq!(skipped["skipped"][0]["reason"], json!("already assigned"));

    let got: Value = c
        .call(
            methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

/// A file that exists but cannot be decoded must be an error, and must not
/// replace the existing assignment (a `set` that failed to paint is not a set).
#[test]
fn an_undecodable_wallpaper_is_an_error_and_keeps_the_assignment() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let empty = sb.root.join("walls/empty.png");
    std::fs::write(&empty, b"").unwrap();
    let err = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": empty.display().to_string(), "monitor": "TEST-0",
                   "workspace": "1"}),
        )
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, message, .. } => {
            assert_eq!(code, -32000, "{message}");
            assert!(
                message.contains("decode") || message.contains("empty"),
                "{message}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
    let got: Value = c
        .call(
            methods::WALLPAPER_GET,
            json!({"monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(got["entries"][0]["path"], json!(sb.wall()));
}

/// A wallpaper path that does not exist is a bad request, not a chain failure.
#[test]
fn a_missing_wallpaper_is_rejected() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let err = c
        .call(methods::WALLPAPER_SET, json!({"path": "/nonexistent.png"}))
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
}

/// An unknown method is a typed error and an unknown transition a bad request.
#[test]
fn protocol_errors_are_typed() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    assert!(c.call("nope.nope", json!({})).is_err());
    let err = c
        .call(methods::WALLPAPER_TRANSITION, json!({"name": "spin"}))
        .unwrap_err();
    match err {
        ipc::IpcError::Remote { code, .. } => assert_eq!(code, -32602),
        other => panic!("unexpected error: {other}"),
    }
    let tr: Value = c
        .call(methods::WALLPAPER_TRANSITION, json!({"name": "fade"}))
        .unwrap();
    assert_eq!(tr["transition"], json!("fade"));
    let current: Value = c.call(methods::WALLPAPER_TRANSITION, json!({})).unwrap();
    assert_eq!(current["transition"], json!("fade"));
}

/// The user copy wins, and deleting it falls back to the system default.
#[test]
fn user_template_precedence_and_fallback_are_live() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let user = sb.user_templates().join("gtk3.css");

    // Make the user copy identifiable, then render.
    std::fs::write(
        &user,
        "/* mine */\n@define-color bg {{ colors.background.hex }};\n",
    )
    .unwrap();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let rendered = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    assert!(rendered.starts_with("/* mine */"), "{rendered}");

    // Deleting it falls back to the shipped default instead of failing.
    std::fs::remove_file(&user).unwrap();
    let applied: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "2"}),
        )
        .unwrap();
    assert_eq!(applied["theme"], json!(true), "{applied}");
    let rendered = std::fs::read_to_string(sb.root.join("out/gtk-3.0/gtk.css")).unwrap();
    assert!(
        rendered.contains("GTK 3"),
        "fallback did not render: {rendered}"
    );
    assert!(
        !user.exists(),
        "the fallback must not write into the user dir"
    );
}

/// A broken template fails only its own output and is reported in status.
#[test]
fn a_broken_template_fails_only_itself() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    std::fs::write(
        sb.user_templates().join("gtk3.css"),
        "bg {{ colors.primry.hex }}\n",
    )
    .unwrap();
    let reply: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    assert_eq!(reply["palette"], json!(true), "{reply}");
    assert_eq!(
        reply["theme"],
        json!(false),
        "a typo must fail the theme stage"
    );
    // The other outputs still landed.
    assert!(sb.root.join("out/panel.scss").is_file());
    assert!(sb.root.join("out/color-schemes/wallflux.colors").is_file());

    let status: Value = c.call(methods::STATUS, json!({})).unwrap();
    assert_eq!(status["engines"]["theme"], json!("failed"), "{status}");
    let detail = status["last_pipeline"]["theme"]["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(detail.contains("render:fail"), "{detail}");
}

/// The detached start blocks until the daemon is ready, reports startup errors
/// and refuses a socket another daemon owns.
#[test]
fn detached_start_reports_readiness_and_failures() {
    let sb = Sandbox::start();
    // A second instance must fail and say why, leaving the first alone.
    let out = daemon_command(&sb.root, &sb.sock, false).output().unwrap();
    assert!(!out.status.success(), "a second daemon claimed success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another daemon"),
        "stderr did not name the conflict: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ipc::is_live(&sb.sock), "the running daemon was disturbed");

    // An invalid config fails the detached start with a readable error.
    let root = sb.root.join("invalid");
    std::fs::create_dir_all(root.join("home/.config/wallflux")).unwrap();
    std::fs::write(
        root.join("home/.config/wallflux/config.toml"),
        "[palette]\ncontrast = 9.0\n",
    )
    .unwrap();
    let out = daemon_command(&root, &root.join("run/socket"), false)
        .output()
        .unwrap();
    assert!(!out.status.success(), "an invalid config reported success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("contrast"),
        "stderr did not explain the failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A clean quit removes the socket; SIGTERM is a clean shutdown too; a SIGKILLed
/// daemon leaves a stale socket that a restart recovers from.
#[test]
fn shutdown_and_stale_socket_recovery() {
    let mut sb = Sandbox::start();
    {
        let child = sb.daemon.as_ref().unwrap();
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }
    let mut exited = None;
    for _ in 0..100 {
        if let Some(child) = sb.daemon.as_mut() {
            if let Ok(Some(st)) = child.try_wait() {
                exited = Some(st);
                sb.daemon = None;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let exited = exited.expect("daemon did not exit on SIGTERM");
    assert!(
        exited.success(),
        "SIGTERM must be a clean shutdown: {exited}"
    );
    assert!(!sb.sock.exists(), "SIGTERM must remove the socket");

    // SIGKILL: the socket stays, and a fresh start takes it over.
    sb.restart();
    let child = sb.daemon.as_ref().unwrap();
    Command::new("kill")
        .args(["-KILL", &child.id().to_string()])
        .status()
        .unwrap();
    for _ in 0..100 {
        if let Some(child) = sb.daemon.as_mut() {
            if child.try_wait().ok().flatten().is_some() {
                sb.daemon = None;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(sb.sock.exists(), "SIGKILL cannot clean up the socket");
    sb.restart();
    let mut c = sb.client();
    let pong: Value = c.call(methods::PING, json!({})).unwrap();
    assert_eq!(pong, json!({"pong": true}));
}

/// `daemon.reload` re-reads the configuration and repaints.
#[test]
fn reload_applies_a_changed_template_configuration() {
    let sb = Sandbox::start();
    let mut c = sb.client();
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-0", "workspace": "1"}),
        )
        .unwrap();
    let extra = sb.root.join("fixtures/extra.css");
    let extra_out = sb.root.join("out/extra.css");
    std::fs::write(&extra, "extra {{ colors.tertiary.hex }}\n").unwrap();
    let mut config =
        std::fs::read_to_string(sb.root.join("home/.config/wallflux/config.toml")).unwrap();
    config.push_str(&format!(
        "\n[templates.extra]\ninput_path = \"{}\"\noutput_path = \"{}\"\n",
        extra.display(),
        extra_out.display()
    ));
    std::fs::write(sb.root.join("home/.config/wallflux/config.toml"), config).unwrap();

    let reload: Value = c.call(methods::DAEMON_RELOAD, json!({})).unwrap();
    assert_eq!(reload["ok"], json!(true));
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !extra_out.exists() {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        extra_out.exists(),
        "the reload did not render the new entry\n--- log ---\n{}",
        sb.log()
    );
}

// ---------------------------------------------------------------------------
// CLI: the local commands need no daemon
// ---------------------------------------------------------------------------

#[test]
fn cli_generates_a_palette_without_a_daemon() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(&sb.root, &["palette", "generate", &sb.wall(), "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["mode"], json!("dark"));
    assert!(!value["source_color"].as_str().unwrap().is_empty());
    assert!(sb.palette_json().is_file(), "palette.json was not exported");
    // Templates were rendered as part of the generate.
    assert!(sb.root.join("out/gtk-3.0/gtk.css").is_file());
}

#[test]
fn cli_renders_templates_from_an_existing_palette_without_extraction() {
    let mut sb = Sandbox::start();
    sb.stop();
    let generate = cli(&sb.root, &["palette", "generate", &sb.wall(), "--json"]);
    assert!(generate.status.success());
    let json = sb.palette_json();
    let before = std::fs::metadata(&json).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));

    // The wallpaper is gone: rendering must not need it.
    std::fs::remove_file(sb.wall()).unwrap();
    let rendered = cli(&sb.root, &["template", "render", "--json"]);
    assert!(
        rendered.status.success(),
        "{}",
        String::from_utf8_lossy(&rendered.stderr)
    );
    let value: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    assert_eq!(value["mode"], json!("dark"));
    assert!(
        value["components"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ok"] == json!(true)),
        "{value}"
    );

    // The exported JSON is untouched: no extraction, no rewrite.
    assert_eq!(
        std::fs::metadata(&json).unwrap().modified().unwrap(),
        before,
        "rendering rewrote the palette JSON"
    );
    // A CLI-rendered string uses the same palette.
    let out = cli(
        &sb.root,
        &["palette", "render", "primary={{ colors.primary.hex }}"],
    );
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("primary=#"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cli_lists_restores_and_seeds_templates() {
    let mut sb = Sandbox::start();
    sb.stop();

    // Start from an empty user directory so the entries resolve to the shipped
    // defaults (the daemon seeded a copy at startup).
    let _ = std::fs::remove_dir_all(sb.user_templates());
    let listed = cli(&sb.root, &["template", "list", "--defaults", "--json"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let value: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let names: Vec<&str> = value["defaults"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "gtk3.css",
        "gtk4.css",
        "kde.colors",
        "waybar.css",
        "zellij.kdl",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    let entries = value["templates"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{value}");
    let gtk3 = entries.iter().find(|e| e["name"] == json!("gtk3")).unwrap();
    assert_eq!(gtk3["origin"], json!("system"));

    // A clean user directory is seeded by init; a second init skips everything.
    let seeded = cli(&sb.root, &["template", "init", "--json"]);
    assert!(seeded.status.success());
    let value: Value = serde_json::from_slice(&seeded.stdout).unwrap();
    assert!(value["copied"].as_array().unwrap().len() >= 15, "{value}");
    let again = cli(&sb.root, &["template", "init", "--json"]);
    let value: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(value["copied"], json!([]));
    assert!(!value["skipped"].as_array().unwrap().is_empty());

    // Restore puts a default back over an edited copy.
    let user = sb.user_templates().join("gtk3.css");
    std::fs::write(&user, "/* edited */\n").unwrap();
    let restored = cli(&sb.root, &["template", "restore", "gtk3", "--json"]);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(
        std::fs::read_to_string(&user).unwrap().contains("GTK 3"),
        "restore did not put the default back"
    );
    let missing = cli(&sb.root, &["template", "restore", "nope"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));
}

/// A missing system-wide default is a clear, actionable error — never a silent
/// empty file.
#[test]
fn a_missing_template_is_a_clear_error() {
    let mut sb = Sandbox::start();
    sb.stop();
    let _ = std::fs::remove_dir_all(sb.user_templates());
    let out = Command::new(env!("CARGO_BIN_EXE_wallflux"))
        .args(["template", "list", "--json"])
        .env("HOME", sb.root.join("home"))
        .env("XDG_CONFIG_HOME", sb.root.join("home/.config"))
        .env("XDG_CACHE_HOME", sb.root.join("cache"))
        .env(
            "WALLFLUX_SYSTEM_TEMPLATES_DIR",
            sb.root.join("nothing-here"),
        )
        .env(
            "WALLFLUX_TEMPLATES_DIR",
            sb.root.join("home/.config/wallflux/templates"),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "listing must still answer");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let gtk3 = value["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == json!("gtk3"))
        .unwrap();
    let error = gtk3["error"].as_str().unwrap_or_default();
    assert!(error.contains("not found"), "{error}");
    assert!(
        error.contains("templates"),
        "the error names no directory: {error}"
    );

    // Rendering reports it per template instead of failing everything.
    let rendered = Command::new(env!("CARGO_BIN_EXE_wallflux"))
        .args(["palette", "generate", &sb.wall(), "--json"])
        .env("HOME", sb.root.join("home"))
        .env("XDG_CONFIG_HOME", sb.root.join("home/.config"))
        .env("XDG_CACHE_HOME", sb.root.join("cache"))
        .env(
            "WALLFLUX_SYSTEM_TEMPLATES_DIR",
            sb.root.join("nothing-here"),
        )
        .env(
            "WALLFLUX_TEMPLATES_DIR",
            sb.root.join("home/.config/wallflux/templates"),
        )
        .output()
        .unwrap();
    assert!(
        rendered.status.success(),
        "the palette itself must still work"
    );
    let value: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    let render = value["templates"]["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == json!("render"))
        .unwrap();
    assert_eq!(render["ok"], json!(false), "{render}");
}

#[test]
fn cli_config_get_reports_value_and_origin() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(
        &sb.root,
        &["config", "get", "wallpaper.transition", "--json"],
    );
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["value"], json!("none"));
    assert!(
        value["origin"].as_str().unwrap().starts_with("file:"),
        "{value}"
    );
    let typed = cli(&sb.root, &["config", "get", "theme.gtkk"]);
    assert!(!typed.status.success(), "a typo must fail");
    let path = cli(&sb.root, &["config", "path", "--json"]);
    let value: Value = serde_json::from_slice(&path.stdout).unwrap();
    assert!(value.as_str().unwrap().ends_with("wallflux/config.toml"));
}

/// `wallfluxd` is a daemon, not a CLI: it takes options only, and the error for
/// the old `run` verb points at the command that does exist.
#[test]
fn the_daemon_rejects_a_command_verb() {
    let out = Command::new(env!("CARGO_BIN_EXE_wallfluxd"))
        .arg("run")
        .output()
        .expect("run wallfluxd");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unexpected argument 'run'"), "{stderr}");
    assert!(stderr.contains("wallflux daemon run"), "{stderr}");

    let help = Command::new(env!("CARGO_BIN_EXE_wallfluxd"))
        .arg("--help")
        .output()
        .expect("wallfluxd --help");
    assert!(help.status.success());
    let usage =
        String::from_utf8_lossy(&help.stderr).to_string() + &String::from_utf8_lossy(&help.stdout);
    assert!(usage.contains("wallfluxd [--foreground]"), "{usage}");
    // No verb in the usage line: the daemon has no command surface.
    assert!(!usage.contains("wallfluxd run"), "{usage}");
}

/// The daemon commands report an unreachable daemon with exit code 3.
#[test]
fn cli_reports_an_unreachable_daemon() {
    let mut sb = Sandbox::start();
    sb.stop();
    let out = cli(&sb.root, &["status"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unreachable"));
    // The CLI is the interface: it tells you how to start the daemon instead of
    // naming a second binary at the user.
    assert!(stderr.contains("wallflux daemon run"));
}

// ---------------------------------------------------------------------------
// Workspace switches
// ---------------------------------------------------------------------------

/// A compositor event that carries no monitor (a bare `workspace>>5`) must be
/// attributed by discovery: attributing it to the focused monitor repainted the
/// wrong output on a multi-monitor setup.
#[test]
fn a_bare_workspace_event_is_attributed_by_discovery() {
    let script = r#"#!/bin/sh
if [ "$1" = monitors ]; then
  root=$(dirname "$0")/..
  a=$(cat "$root/ws_a" 2>/dev/null || echo 1)
  b=$(cat "$root/ws_b" 2>/dev/null || echo 1)
  echo "[{\"name\":\"TEST-0\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$a}},{\"name\":\"TEST-1\",\"width\":800,\"height\":600,\"activeWorkspace\":{\"id\":$b}}]"
fi
exit 0
"#;
    let sb = Sandbox::start_full(script, |root| {
        std::fs::write(root.join("ws_a"), "1").unwrap();
        std::fs::write(root.join("ws_b"), "1").unwrap();
    });
    let mut c = sb.client();
    for (monitor, workspace) in [("TEST-0", "1"), ("TEST-1", "1")] {
        let _: Value = c
            .call(
                methods::WALLPAPER_SET,
                json!({"path": sb.wall(), "monitor": monitor, "workspace": workspace,
                       "wallpaper_only": true}),
            )
            .unwrap();
    }
    // The visible workspace already has its colors, so a switch repaints and
    // republishes without waiting for a client.
    let _: Value = c
        .call(
            methods::WALLPAPER_SET,
            json!({"path": sb.wall(), "monitor": "TEST-1", "workspace": "1"}),
        )
        .unwrap();

    std::fs::write(sb.root.join("ws_b"), "5").unwrap();
    let dir = sb.root.join("run/hypr/testsig");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join(".socket2.sock")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = writeln!(stream, "focusedmon>>TEST-0,1");
            let _ = writeln!(stream, "workspacev2>>5,5");
            let _ = stream.flush();
            let _ = tx.send(());
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the watcher must connect to the fake compositor socket");

    let expected = r#"switch -> [("TEST-0", 1), ("TEST-1", 5)]"#;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    while Instant::now() < deadline {
        text = sb.log();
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
