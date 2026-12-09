//! `wallflux` — command-line interface to the Wallflux daemon.
//!
//! Every command (except `daemon run`) talks to a running `wallfluxd` over the
//! JSON-RPC socket. Exit codes: 0 ok, 1 engine error, 2 usage, 3 daemon
//! unreachable.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

#[derive(Debug, Parser)]
#[command(
    name = "wallflux",
    version,
    about = "Unified Linux wallpaper and desktop theming"
)]
struct Cli {
    /// Print raw JSON responses (for scripts).
    #[arg(long, global = true)]
    json: bool,
    /// IPC socket path (default: $XDG_RUNTIME_DIR/wallflux/wallflux.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Set a wallpaper (convenience for wallpaper set + theme chain).
    Set(SetArgs),
    Wallpaper(WallpaperCmd),
    Palette(PaletteCmd),
    Theme(ThemeCmd),
    Template(TemplateCmd),
    /// Daemon status.
    Status,
    Cache(CacheCmd),
    Config(ConfigCmd),
    /// Subscribe to daemon events (prints lines until interrupted).
    Events(EventsArgs),
    Daemon(DaemonCmd),
    /// Re-read daemon configuration.
    Reload,
}

#[derive(Debug, Args)]
struct SetArgs {
    path: PathBuf,
    #[arg(short, long)]
    monitor: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
    /// Skip the palette+theme chain (wallpaper only).
    #[arg(long)]
    wallpaper_only: bool,
    /// Seeding helper: do nothing when the workspace already has an assignment.
    #[arg(long)]
    only_if_missing: bool,
}

#[derive(Debug, Args)]
struct WallpaperCmd {
    #[command(subcommand)]
    cmd: WallpaperSub,
}

#[derive(Debug, Subcommand)]
enum WallpaperSub {
    Set(SetArgs),
    Get(GetArgs),
    List,
    Transition(TransitionArgs),
    Preview(PreviewArgs),
    PreviewClear(PreviewClearArgs),
}

#[derive(Debug, Args)]
struct GetArgs {
    #[arg(short, long)]
    monitor: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
}

#[derive(Debug, Args)]
struct TransitionArgs {
    name: Option<String>,
}

#[derive(Debug, Args)]
struct PreviewArgs {
    path: PathBuf,
    #[arg(short, long)]
    monitor: Option<String>,
}

#[derive(Debug, Args)]
struct PreviewClearArgs {
    #[arg(short, long)]
    monitor: Option<String>,
}

#[derive(Debug, Args)]
struct PaletteCmd {
    #[command(subcommand)]
    cmd: PaletteSub,
}

#[derive(Debug, Subcommand)]
enum PaletteSub {
    Get(PaletteGetArgs),
    Render(PaletteRenderArgs),
}

#[derive(Debug, Args)]
struct PaletteGetArgs {
    #[arg(long)]
    mode: Option<String>,
}

#[derive(Debug, Args)]
struct PaletteRenderArgs {
    template: String,
}

#[derive(Debug, Args)]
struct ThemeCmd {
    #[command(subcommand)]
    cmd: ThemeSub,
}

#[derive(Debug, Subcommand)]
enum ThemeSub {
    Get,
    Set(ThemeSetArgs),
    Apply(ThemeApplyArgs),
}

#[derive(Debug, Args)]
struct ThemeSetArgs {
    variant: String,
}

#[derive(Debug, Args)]
struct ThemeApplyArgs {}

#[derive(Debug, Args)]
struct TemplateCmd {
    #[command(subcommand)]
    cmd: TemplateSub,
}

#[derive(Debug, Subcommand)]
enum TemplateSub {
    /// List the templates this configuration declares and where each one goes.
    List,
}

#[derive(Debug, Args)]
struct CacheCmd {
    #[command(subcommand)]
    cmd: CacheSub,
}

#[derive(Debug, Subcommand)]
enum CacheSub {
    Info,
    Clear(CacheClearArgs),
}

#[derive(Debug, Args)]
struct CacheClearArgs {
    scope: String,
}

#[derive(Debug, Args)]
struct ConfigCmd {
    #[command(subcommand)]
    cmd: ConfigSub,
}

#[derive(Debug, Subcommand)]
enum ConfigSub {
    Get(ConfigGetArgs),
    Path,
}

#[derive(Debug, Args)]
struct ConfigGetArgs {
    key: Option<String>,
}

#[derive(Debug, Args)]
struct EventsArgs {
    #[arg(long)]
    event: Vec<String>,
}

#[derive(Debug, Args)]
struct DaemonCmd {
    #[command(subcommand)]
    cmd: DaemonSub,
}

#[derive(Debug, Subcommand)]
enum DaemonSub {
    Run(DaemonRunArgs),
    Status,
    Stop,
}

#[derive(Debug, Args)]
struct DaemonRunArgs {
    #[arg(long)]
    foreground: bool,
}

fn socket_path(override_: Option<PathBuf>) -> PathBuf {
    override_.unwrap_or_else(wf_ipc::socket_path)
}

fn call(socket: &Path, method: &str, params: Value) -> Result<Value, wf_ipc::IpcError> {
    wf_ipc::Client::connect(socket)?.call(method, params)
}

fn render_human(method: &str, value: &Value) -> String {
    match method {
        wf_ipc::methods::STATUS => {
            let up = value.get("uptime_s").and_then(Value::as_u64).unwrap_or(0);
            let engines = value.get("engines");
            format!(
                "wallfluxd {} · up {}s · degraded: {}\nwallpaper: {}\ncolor: {}\ntheme: {}\nlast pipeline seq: {}",
                value.get("version").and_then(Value::as_str).unwrap_or("?"),
                up,
                value.get("degraded").and_then(Value::as_bool).unwrap_or(false),
                engines.and_then(|e| e.get("wallpaper")).and_then(Value::as_str).unwrap_or("?"),
                engines.and_then(|e| e.get("color")).and_then(Value::as_str).unwrap_or("?"),
                engines.and_then(|e| e.get("theme")).and_then(Value::as_str).unwrap_or("?"),
                value.pointer("/last_pipeline/seq").and_then(Value::as_u64).unwrap_or(0),
            )
        }
        wf_ipc::methods::WALLPAPER_GET => pretty_entries(value),
        wf_ipc::methods::WALLPAPER_LIST => pretty_monitors(value),
        wf_ipc::methods::PALETTE_GET => {
            let n = value.get("colors").and_then(Value::as_object).map(|o| o.len()).unwrap_or(0);
            format!(
                "mode={} scheme={} source={} colors={} cached={}",
                value.get("mode").and_then(Value::as_str).unwrap_or("?"),
                value.get("scheme").and_then(Value::as_str).unwrap_or("?"),
                value.get("source_color").and_then(Value::as_str).unwrap_or("?"),
                n,
                value.get("from_cache").and_then(Value::as_bool).unwrap_or(false),
            )
        }
        wf_ipc::methods::THEME_GET => {
            let variant = value.get("variant").and_then(Value::as_str).unwrap_or("?");
            match value.get("override").and_then(Value::as_str) {
                Some(explicit) => format!("variant={variant} (explicit override: {explicit})"),
                None => format!("variant={variant}"),
            }
        }
        wf_ipc::methods::CONFIG_GET => pretty_config(value),
        wf_ipc::methods::TEMPLATE_LIST => pretty_templates(value),
        "config.path" => value.as_str().unwrap_or("?").to_string(),
        wf_ipc::methods::CACHE_INFO => format!(
            "palette: {} entries ({} bytes) · posters: {} ({} bytes) · theme: {} bytes · state: {} bytes",
            value.pointer("/palette/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/palette/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/theme/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.get("state_bytes").and_then(Value::as_u64).unwrap_or(0),
        ),
        _ => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
    }
}

/// `wallflux template list`: name, source file and destination per line. A
/// template that cannot render says why instead of printing a path.
fn pretty_templates(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(templates) = value.get("templates").and_then(Value::as_array) {
        for t in templates {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("?");
            let input = t.get("input").and_then(Value::as_str).unwrap_or("?");
            match t.get("error").and_then(Value::as_str) {
                Some(error) => lines.push(format!("{name}: {input}\n    error: {error}")),
                None => lines.push(format!(
                    "{name}: {input} → {}",
                    t.get("destination")
                        .and_then(Value::as_str)
                        .unwrap_or("(none)")
                )),
            }
            for hook in ["pre_hook", "post_hook"] {
                if let Some(cmd) = t.get(hook).and_then(Value::as_str) {
                    lines.push(format!("    {hook}: {cmd}"));
                }
            }
        }
    }
    if lines.is_empty() {
        return "(no templates configured: add a [templates.<name>] entry to config.toml)".into();
    }
    lines.join("\n")
}

/// `wallflux wallpaper list`: one line per assignment, grouped by monitor.
fn pretty_monitors(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(monitors) = value.get("monitors").and_then(Value::as_array) {
        for m in monitors {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("?");
            match m.get("workspaces").and_then(Value::as_object) {
                Some(ws) if !ws.is_empty() => {
                    let mut entries: Vec<_> = ws.iter().collect();
                    entries.sort_by_key(|(k, _)| k.parse::<i64>().unwrap_or(i64::MAX));
                    for (workspace, path) in entries {
                        lines.push(format!(
                            "{name} workspace {workspace} → {}",
                            path.as_str().unwrap_or("(unset)")
                        ));
                    }
                }
                _ => lines.push(format!("{name} (no assignments)")),
            }
        }
    }
    if lines.is_empty() {
        return "(no wallpapers set)".into();
    }
    lines.join("\n")
}

/// `(value, origin)` from one `config.get` entry. A single-key query returns an
/// object; the whole-config view serialises `BTreeMap<String, (String, String)>`
/// as `[value, origin]` pairs.
fn config_entry(entry: &Value) -> (&str, &str) {
    if let Some(pair) = entry.as_array() {
        return (
            pair.first().and_then(Value::as_str).unwrap_or("?"),
            pair.get(1).and_then(Value::as_str).unwrap_or("?"),
        );
    }
    (
        entry.get("value").and_then(Value::as_str).unwrap_or("?"),
        entry.get("origin").and_then(Value::as_str).unwrap_or("?"),
    )
}

/// `wallflux config get`: `key = value (origin)` per key, or one key.
fn pretty_config(value: &Value) -> String {
    if let Some(key) = value.get("key").and_then(Value::as_str) {
        let (v, origin) = (
            value.get("value").and_then(Value::as_str).unwrap_or("?"),
            value.get("origin").and_then(Value::as_str).unwrap_or("?"),
        );
        return format!("{key} = {v} ({origin})");
    }
    let Some(config) = value.get("config").and_then(Value::as_object) else {
        return serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    };
    config
        .iter()
        .map(|(key, entry)| {
            let (v, origin) = config_entry(entry);
            format!("{key} = {v} ({origin})")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn pretty_entries(value: &Value) -> String {
    let entries = value.get("entries").and_then(Value::as_array);
    if let Some(entries) = entries {
        let mut lines = Vec::new();
        for e in entries {
            lines.push(format!(
                "{} workspace {} → {}",
                e.get("monitor").and_then(Value::as_str).unwrap_or("?"),
                e.get("workspace").and_then(Value::as_str).unwrap_or("?"),
                e.get("path").and_then(Value::as_str).unwrap_or("(unset)")
            ));
        }
        if lines.is_empty() {
            return "(no wallpapers set)".into();
        }
        return lines.join("\n");
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn print_result(as_json: bool, method: &str, value: &Value) {
    if as_json {
        println!("{}", serde_json::to_string_pretty(value).unwrap());
    } else {
        println!("{}", render_human(method, value));
    }
}

fn run(cli: Cli) -> i32 {
    let sock = socket_path(cli.socket.clone());
    // `daemon run` does not need a live socket.
    if let Command::Daemon(d) = &cli.cmd {
        if let DaemonSub::Run(args) = &d.cmd {
            return daemon_run(args, cli.socket);
        }
    }
    let result = dispatch(&sock, cli.cmd);
    match result {
        Ok((method, value)) => {
            print_result(cli.json, method, &value);
            0
        }
        Err(code) => code,
    }
}

fn dispatch(sock: &Path, cmd: Command) -> ActionOutcome {
    let map_err = |e: wf_ipc::IpcError| match e {
        wf_ipc::IpcError::Unreachable(_) => {
            eprintln!(
                "wallflux: daemon unreachable at {} (is wallfluxd running?)",
                sock.display()
            );
            3
        }
        wf_ipc::IpcError::Remote { message, .. } => {
            eprintln!("wallflux: {message}");
            1
        }
        other => {
            eprintln!("wallflux: {other}");
            1
        }
    };
    let (method, params): (&str, Value) = match cmd {
        Command::Set(a) => (
            wf_ipc::methods::WALLPAPER_SET,
            set_params(
                a.path,
                a.monitor,
                a.workspace,
                a.wallpaper_only,
                a.only_if_missing,
            ),
        ),
        Command::Wallpaper(w) => match w.cmd {
            WallpaperSub::Set(a) => (
                wf_ipc::methods::WALLPAPER_SET,
                set_params(
                    a.path,
                    a.monitor,
                    a.workspace,
                    a.wallpaper_only,
                    a.only_if_missing,
                ),
            ),
            WallpaperSub::Get(a) => (
                wf_ipc::methods::WALLPAPER_GET,
                json!({"monitor": a.monitor, "workspace": a.workspace}),
            ),
            WallpaperSub::List => (wf_ipc::methods::WALLPAPER_LIST, json!({})),
            WallpaperSub::Transition(a) => (
                wf_ipc::methods::WALLPAPER_TRANSITION,
                json!({"name": a.name}),
            ),
            WallpaperSub::Preview(a) => (
                wf_ipc::methods::WALLPAPER_PREVIEW,
                json!({"monitor": a.monitor, "path": a.path}),
            ),
            WallpaperSub::PreviewClear(a) => (
                wf_ipc::methods::WALLPAPER_PREVIEW_CLEAR,
                json!({"monitor": a.monitor}),
            ),
        },
        Command::Palette(p) => match p.cmd {
            PaletteSub::Get(a) => {
                if let Some(mode) = &a.mode {
                    if mode != "light" && mode != "dark" {
                        eprintln!("wallflux: --mode must be light or dark");
                        return Err(2);
                    }
                }
                (wf_ipc::methods::PALETTE_GET, json!({"mode": a.mode}))
            }
            PaletteSub::Render(a) => (
                wf_ipc::methods::PALETTE_RENDER,
                json!({"template": a.template}),
            ),
        },
        Command::Theme(t) => match t.cmd {
            ThemeSub::Get => (wf_ipc::methods::THEME_GET, json!({})),
            ThemeSub::Set(a) => {
                if !matches!(a.variant.as_str(), "dark" | "light" | "auto") {
                    eprintln!("wallflux: variant must be dark, light or auto");
                    return Err(2);
                }
                (wf_ipc::methods::THEME_SET, json!({"variant": a.variant}))
            }
            ThemeSub::Apply(_) => (wf_ipc::methods::THEME_APPLY, json!({})),
        },
        Command::Template(t) => match t.cmd {
            TemplateSub::List => (wf_ipc::methods::TEMPLATE_LIST, json!({})),
        },
        Command::Status => (wf_ipc::methods::STATUS, json!({})),
        Command::Cache(c) => match c.cmd {
            CacheSub::Info => (wf_ipc::methods::CACHE_INFO, json!({})),
            CacheSub::Clear(a) => {
                if !matches!(a.scope.as_str(), "palette" | "posters" | "theme" | "all") {
                    eprintln!("wallflux: scope must be palette|posters|theme|all");
                    return Err(2);
                }
                (wf_ipc::methods::CACHE_CLEAR, json!({"scope": a.scope}))
            }
        },
        Command::Config(c) => match c.cmd {
            ConfigSub::Get(a) => (wf_ipc::methods::CONFIG_GET, json!({"key": a.key})),
            // Answered locally: it is a property of the caller's environment,
            // not of the daemon, and it used to be sent as an unimplemented
            // `config.path` RPC (so the command always failed).
            ConfigSub::Path => {
                return Ok((
                    "config.path",
                    json!(wf_config::WallfluxConfig::default_path()
                        .display()
                        .to_string()),
                ))
            }
        },
        Command::Events(a) => return events(sock, a),
        Command::Daemon(d) => match d.cmd {
            DaemonSub::Status => (wf_ipc::methods::STATUS, json!({})),
            DaemonSub::Stop => (wf_ipc::methods::DAEMON_QUIT, json!({})),
            DaemonSub::Run(_) => unreachable!("handled in run()"),
        },
        Command::Reload => (wf_ipc::methods::DAEMON_RELOAD, json!({})),
    };
    call(sock, method, params)
        .map(|v| (method, v))
        .map_err(map_err)
}

fn set_params(
    path: PathBuf,
    monitor: Option<String>,
    workspace: Option<String>,
    wallpaper_only: bool,
    only_if_missing: bool,
) -> Value {
    json!({
        "path": path,
        "monitor": monitor,
        "workspace": workspace,
        "wallpaper_only": wallpaper_only,
        "only_if_missing": only_if_missing,
    })
}

type ActionOutcome = Result<(&'static str, Value), i32>;

fn events(sock: &Path, args: EventsArgs) -> ActionOutcome {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(sock).map_err(|_| {
        eprintln!("wallflux: daemon unreachable at {}", sock.display());
        3
    })?;
    let req = json!({"jsonrpc": "2.0", "id": 1,
        "method": wf_ipc::methods::EVENTS_SUBSCRIBE,
        "params": {"events": args.event}});
    writeln!(stream, "{}", req).map_err(|e| {
        eprintln!("wallflux: {e}");
        1
    })?;
    let reader = std::io::BufReader::new(stream);
    for line in reader.lines() {
        match line {
            // The subscribe ack is a response, not an event: printing it as the
            // first line broke scripts that parse every line as a notification.
            Ok(l) => match serde_json::from_str::<Value>(&l) {
                Ok(v) if v.get("result").is_some() || v.get("error").is_some() => {}
                _ => println!("{l}"),
            },
            Err(_) => break,
        }
    }
    Ok(("events", json!({})))
}

fn daemon_run(args: &DaemonRunArgs, socket: Option<PathBuf>) -> i32 {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("wallfluxd"));
    // Prefer the real daemon binary next to us; fall back to re-exec help.
    let daemon = exe.with_file_name("wallfluxd");
    if !daemon.is_file() {
        eprintln!("wallflux: wallfluxd not found next to {}", exe.display());
        return 1;
    }
    let mut cmd = std::process::Command::new(daemon);
    cmd.arg("run");
    if args.foreground {
        cmd.arg("--foreground");
    }
    if let Some(s) = socket {
        cmd.arg("--socket").arg(s);
    }
    // The daemon's background path only exits once the child reported readiness
    // (or a startup error), so its status is the real outcome. No polling here:
    // a cold start that decoded a large wallpaper used to be reported as a
    // failure after the old 5 s budget.
    match cmd.status() {
        Ok(st) if st.success() => 0,
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("wallflux: cannot start wallfluxd: {e}");
            1
        }
    }
}

fn main() {
    let cli = Cli::parse();
    std::process::exit(run(cli));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_params_shape() {
        let v = set_params(
            PathBuf::from("/a.jpg"),
            Some("DP-1".into()),
            None,
            false,
            false,
        );
        assert_eq!(v["only_if_missing"], serde_json::json!(false));
        assert_eq!(v["path"], json!("/a.jpg"));
        assert_eq!(v["monitor"], json!("DP-1"));
    }

    #[test]
    fn cli_parses_set() {
        let cli = Cli::try_parse_from(["wallflux", "set", "/a.jpg", "-m", "DP-1"]).unwrap();
        assert!(matches!(cli.cmd, Command::Set(_)));
    }

    #[test]
    fn cli_rejects_bad_theme_variant() {
        let cli = Cli::try_parse_from(["wallflux", "theme", "set", "blue"]).unwrap();
        let code = dispatch(&PathBuf::from("/nonexistent.sock"), cli.cmd).unwrap_err();
        assert_eq!(code, 2);
    }

    /// `config path` is a local answer: it must not need a daemon (it used to
    /// send an unimplemented `config.path` RPC and always fail).
    #[test]
    fn config_path_is_answered_without_a_daemon() {
        let cli = Cli::try_parse_from(["wallflux", "config", "path"]).unwrap();
        let (method, value) = dispatch(Path::new("/nonexistent-wallflux.sock"), cli.cmd).unwrap();
        assert_eq!(method, "config.path");
        assert!(
            value
                .as_str()
                .is_some_and(|p| p.ends_with("wallflux/config.toml")),
            "{value}"
        );
    }

    #[test]
    fn cli_rejects_bad_palette_mode() {
        let cli = Cli::try_parse_from(["wallflux", "palette", "get", "--mode", "blue"]).unwrap();
        assert_eq!(
            dispatch(Path::new("/nonexistent.sock"), cli.cmd).unwrap_err(),
            2
        );
    }

    #[test]
    fn cli_rejects_bad_cache_scope() {
        let cli = Cli::try_parse_from(["wallflux", "cache", "clear", "bogus"]).unwrap();
        assert_eq!(
            dispatch(Path::new("/nonexistent.sock"), cli.cmd).unwrap_err(),
            2
        );
    }

    /// Human output for `config get` shows value and origin, not raw JSON.
    /// The daemon serialises the whole view as `[value, origin]` pairs and a
    /// single key as `{key, value, origin}`; both must render.
    #[test]
    fn config_get_human_output_shows_origins() {
        let value = json!({"config": {
            "theme.hypr": ["true", "default"],
            "palette.mode": ["light", "env"],
        }});
        let out = render_human(wf_ipc::methods::CONFIG_GET, &value);
        assert!(out.contains("palette.mode = light (env)"), "{out}");
        assert!(out.contains("theme.hypr = true (default)"), "{out}");

        let single = json!({"key": "palette.mode", "value": "light", "origin": "env"});
        assert_eq!(
            render_human(wf_ipc::methods::CONFIG_GET, &single),
            "palette.mode = light (env)"
        );
        assert_eq!(
            render_human(
                "config.path",
                &json!("/home/u/.config/wallflux/config.toml")
            ),
            "/home/u/.config/wallflux/config.toml"
        );
    }

    #[test]
    fn template_list_renders_name_input_and_destination() {
        let value = json!({"templates": [
            {"name": "gtk3", "input": "/t/gtk3.css", "destination": "/home/u/.config/gtk-3.0/gtk.css", "error": null},
            {"name": "waybar", "input": "/t/waybar.css", "destination": "/home/u/.config/waybar/colors.css",
             "post_hook": "pkill -USR2 waybar", "error": null},
            {"name": "broken", "input": "/t/broken.lua", "destination": "include only", "error": "cannot read /t/broken.lua"}
        ]});
        let out = pretty_templates(&value);
        assert!(
            out.contains("gtk3: /t/gtk3.css → /home/u/.config/gtk-3.0/gtk.css"),
            "{out}"
        );
        assert!(out.contains("post_hook: pkill -USR2 waybar"), "{out}");
        assert!(out.contains("error: cannot read /t/broken.lua"), "{out}");
        assert_eq!(
            pretty_templates(&json!({"templates": []})),
            "(no templates configured: add a [templates.<name>] entry to config.toml)"
        );
    }

    #[test]
    fn unreachable_maps_to_3() {
        let cli = Cli::try_parse_from(["wallflux", "status"]).unwrap();
        let code = dispatch(&PathBuf::from("/nonexistent-wallflux.sock"), cli.cmd).unwrap_err();
        assert_eq!(code, 3);
    }
}
