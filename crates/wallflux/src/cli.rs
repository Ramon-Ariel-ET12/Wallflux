//! `wallflux` — the command-line interface.
//!
//! Commands split in two:
//!
//! - **local**: palette generation, palette JSON export and inspection,
//!   template listing/rendering/restoring, configuration reads. They run in the
//!   caller's process and need no daemon.
//! - **daemon**: painting a wallpaper, previews, transitions, the light/dark
//!   override, status, cache stats and events. They speak JSON-RPC to
//!   `wallfluxd`.
//!
//! Exit codes: 0 ok, 1 engine error, 2 usage, 3 daemon unreachable.

use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

use wallflux_colors::{Applied, Palette, RequestedMode, Source, TemplateEntry};
use wallflux_core::{paths, Config, VariantMode};

use crate::app;

#[derive(Debug, Parser)]
#[command(
    name = "wallflux",
    version,
    about = "Linux wallpaper, palette and template engine"
)]
struct Cli {
    /// Print raw JSON (for scripts).
    #[arg(long, global = true)]
    json: bool,
    /// Configuration file (default: $XDG_CONFIG_HOME/wallflux/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// IPC socket path (default: $XDG_RUNTIME_DIR/wallflux/wallflux.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Paint a wallpaper and publish its palette and templates.
    Set(SetArgs),
    Wallpaper(WallpaperCmd),
    Palette(PaletteCmd),
    Template(TemplateCmd),
    Theme(ThemeCmd),
    /// Daemon status.
    Status,
    Cache(CacheCmd),
    Config(ConfigCmd),
    /// Subscribe to daemon events (prints lines until interrupted).
    Events(EventsArgs),
    Daemon(DaemonCmd),
    /// Re-read the daemon's configuration.
    Reload,
}

#[derive(Debug, Args)]
struct SetArgs {
    path: PathBuf,
    #[arg(short, long)]
    monitor: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
    /// Paint only; do not generate a palette or render templates.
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
    /// Extract colors from a wallpaper (or a color) and publish the palette.
    Generate(GenerateArgs),
    /// Show the exported palette (no image is read).
    Show(ShowArgs),
    /// Render one template string against the exported palette.
    Render(RenderStringArgs),
}

#[derive(Debug, Args)]
struct GenerateArgs {
    /// Wallpaper (image, GIF or video).
    path: Option<PathBuf>,
    /// Use an explicit color instead of an image (#rrggbb or a CSS name).
    #[arg(long, conflicts_with = "path")]
    color: Option<String>,
    /// Palette variant: auto (follow the image), dark or light.
    #[arg(long)]
    mode: Option<String>,
    /// Ignore the palette cache.
    #[arg(long)]
    no_cache: bool,
    /// Export the JSON only; do not render templates.
    #[arg(long)]
    no_templates: bool,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Palette JSON (default: the exported palette).
    #[arg(long)]
    path: Option<PathBuf>,
    /// Which assignment to show: dark or light (default: the active one).
    #[arg(long)]
    mode: Option<String>,
}

#[derive(Debug, Args)]
struct RenderStringArgs {
    /// Template source, e.g. 'bg={{ colors.background.hex }}'.
    template: String,
    #[arg(long)]
    path: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct TemplateCmd {
    #[command(subcommand)]
    cmd: TemplateSub,
}

#[derive(Debug, Subcommand)]
enum TemplateSub {
    /// Show every configured template, where it comes from and where it goes.
    List(ListArgs),
    /// Render configured templates from the exported palette.
    Render(TemplateRenderArgs),
    /// Copy the system default templates into your template directory.
    Init(InitArgs),
    /// Put one system default back (overwrites your copy).
    Restore(RestoreArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Also list the system default templates that are available.
    #[arg(long)]
    defaults: bool,
}

#[derive(Debug, Args)]
struct TemplateRenderArgs {
    /// Only these template names (default: all configured).
    names: Vec<String>,
    /// Palette JSON (default: the exported palette).
    #[arg(long)]
    palette: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Overwrite existing user templates with the default examples.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct RestoreArgs {
    /// Template file name (e.g. gtk3.css) or entry name (e.g. gtk3).
    name: String,
}

#[derive(Debug, Args)]
struct ThemeCmd {
    #[command(subcommand)]
    cmd: ThemeSub,
}

#[derive(Debug, Subcommand)]
enum ThemeSub {
    /// Show the active variant and who owns it.
    Get,
    /// Force a variant (persisted) or return to [theme] variant_mode.
    Set(ThemeSetArgs),
}

#[derive(Debug, Args)]
struct ThemeSetArgs {
    /// auto, dark or light.
    variant: String,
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
    /// Print the configuration file path.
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
    /// Start the daemon (detached unless --foreground)
    Run(DaemonRunArgs),
    /// Stop the daemon if it is running, then start it again
    Restart(DaemonRunArgs),
    /// Ask the running daemon for its version, uptime and engine state
    Status,
    /// Stop the running daemon and its external players
    Stop,
}

#[derive(Debug, Args)]
struct DaemonRunArgs {
    #[arg(long)]
    foreground: bool,
}

/// Where a local command's answer comes from.
type Outcome = Result<(&'static str, Value), i32>;

const EXIT_ENGINE: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_UNREACHABLE: i32 = 3;

fn socket_path(override_: Option<PathBuf>) -> PathBuf {
    override_.unwrap_or_else(crate::ipc::socket_path)
}

fn call(socket: &Path, method: &str, params: Value) -> Result<Value, crate::ipc::IpcError> {
    crate::ipc::Client::connect(socket)?.call(method, params)
}

fn load_config(override_: Option<&Path>) -> Result<(Config, PathBuf), i32> {
    let path = override_
        .map(Path::to_path_buf)
        .unwrap_or_else(Config::default_path);
    match Config::load(&path) {
        Ok(config) => Ok((config, path)),
        Err(e) => {
            eprintln!("wallflux: {e}");
            Err(EXIT_ENGINE)
        }
    }
}

fn request_mode(text: Option<&str>, config: &Config) -> Result<RequestedMode, i32> {
    match text {
        // No flag: whatever the daemon would use, including an explicit
        // `wallflux theme set light|dark` recorded in the state file. Otherwise
        // `palette generate` would flip the variant back on every workspace
        // switch while the daemon keeps the chosen one.
        None => Ok(persisted_mode().unwrap_or_else(|| app::variant_mode(config))),
        Some(text) => match wallflux_colors::Mode::parse(text) {
            Some(wallflux_colors::Mode::Dark) => Ok(RequestedMode::Dark),
            Some(wallflux_colors::Mode::Light) => Ok(RequestedMode::Light),
            None => {
                eprintln!("wallflux: --mode must be auto, dark or light");
                Err(EXIT_USAGE)
            }
        },
    }
}

/// The variant override persisted by `wallflux theme set`, if any.
fn persisted_mode() -> Option<RequestedMode> {
    let state = crate::state::AppliedState::load(&paths::state_path()).ok()?;
    match state.variant_override.as_deref() {
        Some("light") => Some(RequestedMode::Light),
        Some("dark") => Some(RequestedMode::Dark),
        _ => None,
    }
}

/// Read the exported palette (or an explicit file).
fn read_palette(path: Option<&Path>) -> Result<Palette, i32> {
    let path = path
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::palette_json_path);
    app::read_palette(&path).map_err(|e| {
        eprintln!("wallflux: {e}");
        if !path.exists() {
            eprintln!("wallflux: run `wallflux palette generate <wallpaper>` first");
        }
        EXIT_ENGINE
    })
}

fn palette_summary(palette: &Palette) -> Value {
    let colors = wallflux_colors::template::flat_colors(palette, None);
    let base16: std::collections::BTreeMap<String, String> = palette
        .active_base16()
        .iter()
        .map(|(k, v)| (k.clone(), v.hex()))
        .collect();
    json!({
        "mode": palette.active_mode.as_str(),
        "scheme": palette.variant,
        "source_color": palette.source.hex(),
        "image": palette.origin.label(),
        "from_cache": palette.from_cache,
        "colors": colors,
        "base16": base16,
        "palette_json": paths::palette_json_path(),
    })
}

fn applied_json(applied: &Applied) -> Value {
    json!({
        "components": applied.components.iter().map(|c|
            json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>(),
        "outputs": applied.outputs,
        "changed": applied.changed,
        // The destinations that were actually rewritten, so `wrote …` is not
        // printed for files whose content was already correct.
        "written": applied.written,
    })
}

fn run(cli: Cli) -> i32 {
    // `daemon run` starts the daemon; it needs no socket.
    if let Command::Daemon(d) = &cli.cmd {
        match &d.cmd {
            DaemonSub::Run(args) => return daemon_run(args, cli.socket),
            DaemonSub::Restart(args) => return daemon_restart(args, cli.socket),
            _ => {}
        }
    }
    let outcome = dispatch(&cli);
    match outcome {
        Ok((method, value)) => {
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else {
                println!("{}", render_human(method, &value));
            }
            0
        }
        Err(code) => code,
    }
}

fn dispatch(cli: &Cli) -> Outcome {
    let sock = socket_path(cli.socket.clone());
    let config_override = cli.config.as_deref();
    match &cli.cmd {
        Command::Set(a) => {
            let (method, params) = (crate::ipc::methods::WALLPAPER_SET, set_params(a));
            remote(&sock, method, params)
        }
        Command::Wallpaper(w) => match &w.cmd {
            WallpaperSub::Set(a) => {
                remote(&sock, crate::ipc::methods::WALLPAPER_SET, set_params(a))
            }
            WallpaperSub::Get(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_GET,
                json!({"monitor": a.monitor, "workspace": a.workspace}),
            ),
            WallpaperSub::List => remote(&sock, crate::ipc::methods::WALLPAPER_LIST, json!({})),
            WallpaperSub::Transition(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_TRANSITION,
                json!({"name": a.name}),
            ),
            WallpaperSub::Preview(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_PREVIEW,
                json!({"monitor": a.monitor, "path": a.path}),
            ),
            WallpaperSub::PreviewClear(a) => remote(
                &sock,
                crate::ipc::methods::WALLPAPER_PREVIEW_CLEAR,
                json!({"monitor": a.monitor}),
            ),
        },
        Command::Palette(p) => match &p.cmd {
            PaletteSub::Generate(a) => palette_generate(config_override, a),
            PaletteSub::Show(a) => {
                let palette = read_palette(a.path.as_deref())?;
                let mode = match a.mode.as_deref() {
                    None => None,
                    Some(text) => match wallflux_colors::Mode::parse(text) {
                        Some(mode) => Some(mode),
                        None => {
                            eprintln!("wallflux: --mode must be dark or light");
                            return Err(EXIT_USAGE);
                        }
                    },
                };
                let colors = wallflux_colors::template::flat_colors(&palette, mode);
                let base16: std::collections::BTreeMap<String, String> = palette
                    .base16_for(mode.unwrap_or(palette.active_mode))
                    .iter()
                    .map(|(k, v)| (k.clone(), v.hex()))
                    .collect();
                Ok((
                    "palette.show",
                    json!({
                        "mode": mode.unwrap_or(palette.active_mode).as_str(),
                        "scheme": palette.variant,
                        "source_color": palette.source.hex(),
                        "image": palette.origin.label(),
                        "colors": colors,
                        "base16": base16,
                    }),
                ))
            }
            PaletteSub::Render(a) => {
                let palette = read_palette(a.path.as_deref())?;
                match wallflux_colors::template::render_string(&palette, &a.template) {
                    Ok(output) => Ok(("palette.render", json!({"output": output}))),
                    Err(e) => {
                        eprintln!("wallflux: {e}");
                        Err(EXIT_ENGINE)
                    }
                }
            }
        },
        Command::Template(t) => match &t.cmd {
            TemplateSub::List(a) => template_list(config_override, a),
            TemplateSub::Render(a) => template_render(config_override, a, cli.json),
            TemplateSub::Init(a) => template_init(config_override, a),
            TemplateSub::Restore(a) => template_restore(config_override, a),
        },
        Command::Theme(t) => match &t.cmd {
            ThemeSub::Get => remote(&sock, crate::ipc::methods::THEME_GET, json!({})),
            ThemeSub::Set(a) => {
                if VariantMode::parse(&a.variant).is_none()
                    && !matches!(a.variant.as_str(), "auto" | "dark" | "light")
                {
                    eprintln!("wallflux: variant must be auto, dark or light");
                    return Err(EXIT_USAGE);
                }
                remote(
                    &sock,
                    crate::ipc::methods::THEME_SET,
                    json!({"variant": a.variant}),
                )
            }
        },
        Command::Status => remote(&sock, crate::ipc::methods::STATUS, json!({})),
        Command::Cache(c) => match &c.cmd {
            CacheSub::Info => remote(&sock, crate::ipc::methods::CACHE_INFO, json!({})),
            CacheSub::Clear(a) => {
                if !matches!(a.scope.as_str(), "palette" | "posters" | "all") {
                    eprintln!("wallflux: scope must be palette|posters|all");
                    return Err(EXIT_USAGE);
                }
                remote(
                    &sock,
                    crate::ipc::methods::CACHE_CLEAR,
                    json!({"scope": a.scope}),
                )
            }
        },
        Command::Config(c) => match &c.cmd {
            ConfigSub::Get(a) => config_get(config_override, a),
            // Answered locally: it is a property of the caller's environment.
            ConfigSub::Path => Ok((
                "config.path",
                json!(Config::default_path().display().to_string()),
            )),
        },
        Command::Events(a) => events(&sock, a),
        Command::Daemon(d) => match &d.cmd {
            DaemonSub::Status => remote(&sock, crate::ipc::methods::STATUS, json!({})),
            DaemonSub::Stop => remote(&sock, crate::ipc::methods::DAEMON_QUIT, json!({})),
            DaemonSub::Run(_) | DaemonSub::Restart(_) => {
                unreachable!("handled in run()")
            }
        },
        Command::Reload => remote(&sock, crate::ipc::methods::DAEMON_RELOAD, json!({})),
    }
}

fn remote(socket: &Path, method: &'static str, params: Value) -> Outcome {
    call(socket, method, params)
        .map(|value| (method, value))
        .map_err(|e| match e {
            crate::ipc::IpcError::Unreachable(_) => {
                eprintln!(
                    "wallflux: daemon unreachable at {} (start it with `wallflux daemon run`)",
                    socket.display()
                );
                EXIT_UNREACHABLE
            }
            crate::ipc::IpcError::Remote { message, .. } => {
                eprintln!("wallflux: {message}");
                EXIT_ENGINE
            }
            other => {
                eprintln!("wallflux: {other}");
                EXIT_ENGINE
            }
        })
}

fn set_params(a: &SetArgs) -> Value {
    json!({
        "path": a.path,
        "monitor": a.monitor,
        "workspace": a.workspace,
        "wallpaper_only": a.wallpaper_only,
        "only_if_missing": a.only_if_missing,
    })
}

fn palette_generate(config_override: Option<&Path>, args: &GenerateArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let mode = request_mode(args.mode.as_deref(), &config)?;
    let source = match (&args.path, &args.color) {
        (Some(path), None) => Source::Image(path.clone()),
        (None, Some(color)) => Source::Color(color.clone()),
        (None, None) => {
            eprintln!("wallflux: pass a wallpaper path or --color <HEX>");
            return Err(EXIT_USAGE);
        }
        (Some(_), Some(_)) => unreachable!("clap conflicts_with"),
    };
    // `--no-cache` skips the palette cache for this call; otherwise the
    // configured `[palette] cache` decides.
    let cache = if args.no_cache { Some(false) } else { None };
    let palette = match app::generate(&config, source, mode, cache) {
        Ok(palette) => palette,
        Err(e) => {
            eprintln!("wallflux: {e}");
            return Err(EXIT_ENGINE);
        }
    };
    let json_path = paths::palette_json_path();
    if let Err(e) = palette.export(&json_path) {
        eprintln!("wallflux: cannot export {}: {e}", json_path.display());
        return Err(EXIT_ENGINE);
    }
    let applied = if args.no_templates {
        None
    } else {
        Some(app::render(&config, &palette))
    };
    let mut summary = palette_summary(&palette);
    if let Some(applied) = &applied {
        summary["templates"] = applied_json(applied);
    }
    Ok(("palette.generate", summary))
}

fn template_list(config_override: Option<&Path>, args: &ListArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    let entries = app::template_entries(&config);
    let infos = wallflux_colors::template::list(&entries, &catalog);
    let mut out = json!({
        "templates_dir": catalog.user_dir(),
        "system_dirs": catalog.system_dirs(),
        "templates": infos.iter().map(|i| json!({
            "name": i.name,
            "input": i.input,
            "origin": i.origin.map(|o| o.as_str()),
            "output": i.output,
            "pre_hook": i.pre_hook,
            "post_hook": i.post_hook,
            "error": i.error,
        })).collect::<Vec<_>>(),
    });
    if args.defaults {
        out["defaults"] = json!(catalog
            .system_files()
            .iter()
            .map(|f| f.file.clone())
            .collect::<Vec<_>>());
    }
    Ok(("template.list", out))
}

fn template_render(
    config_override: Option<&Path>,
    args: &TemplateRenderArgs,
    _json: bool,
) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let palette = read_palette(args.palette.as_deref())?;
    let mut entries: Vec<TemplateEntry> = app::template_entries(&config);
    if !args.names.is_empty() {
        let wanted: Vec<&str> = args.names.iter().map(String::as_str).collect();
        let missing: Vec<&str> = wanted
            .iter()
            .copied()
            .filter(|name| !entries.iter().any(|e| e.name == *name))
            .collect();
        if !missing.is_empty() {
            eprintln!(
                "wallflux: no such template entry: {} (see `wallflux template list`)",
                missing.join(", ")
            );
            return Err(EXIT_USAGE);
        }
        entries.retain(|e| wanted.contains(&e.name.as_str()));
    }
    let applied = wallflux_colors::apply_in(
        &entries,
        &app::catalog(&config),
        &palette,
        Some(&config.config_dir()),
    );
    let mut out = applied_json(&applied);
    out["mode"] = json!(palette.active_mode.as_str());
    Ok(("template.render", out))
}

fn template_init(config_override: Option<&Path>, args: &InitArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    let seeded = catalog.seed(args.force);
    if !seeded.errors.is_empty() {
        for error in &seeded.errors {
            eprintln!("wallflux: {error}");
        }
        return Err(EXIT_ENGINE);
    }
    Ok((
        "template.init",
        json!({
            "templates_dir": catalog.user_dir(),
            "copied": seeded.copied,
            "skipped": seeded.skipped,
        }),
    ))
}

fn template_restore(config_override: Option<&Path>, args: &RestoreArgs) -> Outcome {
    let (config, _path) = load_config(config_override)?;
    let catalog = app::catalog(&config);
    match catalog.restore(&args.name) {
        Ok(path) => Ok(("template.restore", json!({"restored": path}))),
        Err(e) => {
            eprintln!("wallflux: {e}");
            Err(EXIT_ENGINE)
        }
    }
}

fn config_get(config_override: Option<&Path>, args: &ConfigGetArgs) -> Outcome {
    let (config, path) = load_config(config_override)?;
    let view = config.effective_view(&path);
    match &args.key {
        Some(key) => match view.get(key) {
            Some((value, origin)) => Ok((
                "config.get",
                json!({"key": key, "value": value, "origin": origin}),
            )),
            None => {
                eprintln!("wallflux: unknown config key '{key}'");
                Err(EXIT_USAGE)
            }
        },
        None => Ok(("config.get", json!({"config": view}))),
    }
}

/// Render one JSON-RPC reply whose shape the CLI knows.
fn render_human(method: &str, value: &Value) -> String {
    match method {
        crate::ipc::methods::STATUS => {
            let up = value.get("uptime_s").and_then(Value::as_u64).unwrap_or(0);
            let engines = value.get("engines");
            format!(
                "wallflux {} · daemon up {}s · degraded: {}\nwallpaper: {}\ncolor: {}\ntheme: {}\nlast pipeline seq: {}",
                value.get("version").and_then(Value::as_str).unwrap_or("?"),
                up,
                value.get("degraded").and_then(Value::as_bool).unwrap_or(false),
                engines.and_then(|e| e.get("wallpaper")).and_then(Value::as_str).unwrap_or("?"),
                engines.and_then(|e| e.get("color")).and_then(Value::as_str).unwrap_or("?"),
                engines.and_then(|e| e.get("theme")).and_then(Value::as_str).unwrap_or("?"),
                value.pointer("/last_pipeline/seq").and_then(Value::as_u64).unwrap_or(0),
            )
        }
        crate::ipc::methods::WALLPAPER_SET => pretty_set(value),
        crate::ipc::methods::WALLPAPER_GET => pretty_entries(value),
        crate::ipc::methods::WALLPAPER_LIST => pretty_monitors(value),
        crate::ipc::methods::THEME_GET => {
            let variant = value.get("variant").and_then(Value::as_str).unwrap_or("?");
            match value.get("override").and_then(Value::as_str) {
                Some(explicit) => format!("variant={variant} (explicit override: {explicit})"),
                None => format!(
                    "variant={variant} (mode: {})",
                    value
                        .get("variant_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                ),
            }
        }
        crate::ipc::methods::THEME_SET => format!(
            "variant={} resolved={} override={}",
            value.get("variant").and_then(Value::as_str).unwrap_or("?"),
            value.get("resolved").and_then(Value::as_str).unwrap_or("?"),
            value
                .get("override")
                .and_then(Value::as_str)
                .unwrap_or("(config)"),
        ),
        "config.get" => pretty_config(value),
        "config.path" => value.as_str().unwrap_or("?").to_string(),
        "palette.generate" => pretty_palette(value),
        "palette.show" => pretty_colors(value),
        "palette.render" => value
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "template.list" => pretty_templates(value),
        "template.render" => pretty_applied(value),
        "template.init" => pretty_seeded(value),
        "template.restore" => format!(
            "restored {}",
            value.get("restored").and_then(Value::as_str).unwrap_or("?")
        ),
        crate::ipc::methods::CACHE_INFO => format!(
            "palette cache: {} entries ({} bytes) · posters: {} ({} bytes) · palette.json: {} bytes · state: {} bytes",
            value.pointer("/palette/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/palette/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/entries").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/posters/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.pointer("/palette_json/bytes").and_then(Value::as_u64).unwrap_or(0),
            value.get("state_bytes").and_then(Value::as_u64).unwrap_or(0),
        ),
        _ => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
    }
}

/// `wallflux set`: which outputs changed, and whether the chain followed.
fn pretty_set(value: &Value) -> String {
    let applied = value
        .get("applied")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    Some(format!(
                        "{} ws {}",
                        e.get("monitor")?.as_str()?,
                        e.get("workspace")?.as_str()?
                    ))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let skipped = value
        .get("skipped")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("reason").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if !skipped.is_empty() {
        return format!("skipped: {skipped}");
    }
    if value
        .get("wallpaper_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return format!("applied {applied} (wallpaper only)");
    }
    format!(
        "applied {applied} · palette: {} · theme: {}",
        match value.get("palette").and_then(Value::as_bool) {
            Some(true) => "ok",
            _ => "failed",
        },
        match value.get("theme").and_then(Value::as_bool) {
            Some(true) => "ok",
            _ => "failed",
        }
    )
}

fn pretty_palette(value: &Value) -> String {
    let mut out = pretty_colors(value);
    out.push_str(&format!(
        "\njson: {}",
        value
            .get("palette_json")
            .and_then(Value::as_str)
            .unwrap_or("?")
    ));
    if let Some(templates) = value.get("templates") {
        out.push('\n');
        out.push_str(&pretty_applied(templates));
    }
    out
}

fn pretty_colors(value: &Value) -> String {
    format!(
        "mode={} scheme={} source={} image={}{}",
        value.get("mode").and_then(Value::as_str).unwrap_or("?"),
        value.get("scheme").and_then(Value::as_str).unwrap_or("?"),
        value
            .get("source_color")
            .and_then(Value::as_str)
            .unwrap_or("?"),
        value.get("image").and_then(Value::as_str).unwrap_or("?"),
        match value.get("from_cache").and_then(Value::as_bool) {
            Some(true) => " (cached)",
            _ => "",
        }
    )
}

fn pretty_applied(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(components) = value.get("components").and_then(Value::as_array) {
        for c in components {
            lines.push(format!(
                "{}: {}",
                c.get("name").and_then(Value::as_str).unwrap_or("?"),
                c.get("detail").and_then(Value::as_str).unwrap_or("")
            ));
        }
    }
    if let Some(written) = value.get("written").and_then(Value::as_array) {
        for path in written {
            if let Some(path) = path.as_str() {
                lines.push(format!("  wrote {path}"));
            }
        }
    }
    if lines.is_empty() {
        "(nothing to do)".into()
    } else {
        lines.join("\n")
    }
}

fn pretty_templates(value: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(dir) = value.get("templates_dir").and_then(Value::as_str) {
        lines.push(format!("user templates: {dir}"));
    }
    if let Some(templates) = value.get("templates").and_then(Value::as_array) {
        for t in templates {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("?");
            let input = t
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or("(unresolved)");
            let origin = t.get("origin").and_then(Value::as_str).unwrap_or("-");
            match t.get("error").and_then(Value::as_str) {
                Some(error) => lines.push(format!("{name}: {error}")),
                None => lines.push(format!(
                    "{name}: {input} [{origin}] → {}",
                    t.get("output")
                        .and_then(Value::as_str)
                        .unwrap_or("(include only)")
                )),
            }
            for hook in ["pre_hook", "post_hook"] {
                if let Some(cmd) = t.get(hook).and_then(Value::as_str) {
                    lines.push(format!("    {hook}: {cmd}"));
                }
            }
        }
    }
    if lines.len() <= 1 {
        lines.push(
            "(no templates configured: add a [templates.<name>] entry to config.toml)".into(),
        );
    }
    if let Some(defaults) = value.get("defaults").and_then(Value::as_array) {
        let names: Vec<&str> = defaults.iter().filter_map(Value::as_str).collect();
        if names.is_empty() {
            lines.push(
                "available defaults: none (no system template directory found; see \
                 docs/templates.md)"
                    .into(),
            );
        } else {
            lines.push(format!("available defaults: {}", names.join(", ")));
        }
    }
    lines.join("\n")
}

fn pretty_seeded(value: &Value) -> String {
    let copied = value
        .get("copied")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let skipped = value
        .get("skipped")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    format!(
        "seeded {copied} templates into {} ({skipped} already present)",
        value
            .get("templates_dir")
            .and_then(Value::as_str)
            .unwrap_or("?")
    )
}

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

fn events(socket: &Path, args: &EventsArgs) -> Outcome {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket).map_err(|_| {
        eprintln!("wallflux: daemon unreachable at {}", socket.display());
        EXIT_UNREACHABLE
    })?;
    let req = json!({"jsonrpc": "2.0", "id": 1,
        "method": crate::ipc::methods::EVENTS_SUBSCRIBE,
        "params": {"events": args.event}});
    writeln!(stream, "{}", req).map_err(|e| {
        eprintln!("wallflux: {e}");
        EXIT_ENGINE
    })?;
    let reader = std::io::BufReader::new(stream);
    for line in std::io::BufRead::lines(reader) {
        match line {
            // The subscribe ack is a response, not an event: printing it as the
            // first line breaks scripts that parse every line as a notification.
            Ok(l) => match serde_json::from_str::<Value>(&l) {
                Ok(v) if v.get("result").is_some() || v.get("error").is_some() => {}
                _ => println!("{l}"),
            },
            Err(_) => break,
        }
    }
    Ok(("events", json!({})))
}

/// Stop the daemon if it is running, then start it again. The stop is
/// best-effort: a restart must also work when nothing was running.
fn daemon_restart(args: &DaemonRunArgs, socket: Option<PathBuf>) -> i32 {
    let sock = socket.clone().unwrap_or_else(crate::ipc::socket_path);
    let _ = call(&sock, crate::ipc::methods::DAEMON_QUIT, json!({}));
    // Give the old process a moment to release the socket (it stops its
    // players before replying, so this is not just the reply latency).
    for _ in 0..50 {
        if !crate::ipc::is_live(&sock) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    daemon_run(args, socket)
}

fn daemon_run(args: &DaemonRunArgs, socket: Option<PathBuf>) -> i32 {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("wallfluxd"));
    // The daemon is a separate process and lives next to this binary; the
    // package installs both, so a packaged CLI always starts a packaged daemon.
    let daemon = exe.with_file_name("wallfluxd");
    if !daemon.is_file() {
        eprintln!(
            "wallflux: the wallfluxd binary is missing next to {} (build the whole package)",
            exe.display()
        );
        return EXIT_ENGINE;
    }
    let mut cmd = std::process::Command::new(daemon);
    if args.foreground {
        cmd.arg("--foreground");
    }
    if let Some(s) = socket {
        cmd.arg("--socket").arg(s);
    }
    // The daemon's background path only exits once the child reported readiness
    // (or a startup error), so its status is the real outcome.
    match cmd.status() {
        Ok(st) if st.success() => 0,
        Ok(st) => st.code().unwrap_or(EXIT_ENGINE),
        Err(e) => {
            eprintln!("wallflux: cannot start the daemon: {e}");
            EXIT_ENGINE
        }
    }
}

pub fn main() {
    let cli = Cli::parse();
    std::process::exit(run(cli));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["wallflux", "--socket", "/nonexistent-wallflux-test.sock"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).unwrap()
    }

    /// The CLI is the daemon's whole command surface.
    #[test]
    fn daemon_lifecycle_verbs_parse() {
        for (argv, expect) in [
            (vec!["daemon", "run"], "run"),
            (vec!["daemon", "restart"], "restart"),
            (vec!["daemon", "status"], "status"),
            (vec!["daemon", "stop"], "stop"),
        ] {
            let Command::Daemon(d) = parse(&argv).cmd else {
                panic!("{argv:?} is not a daemon command");
            };
            let got = match d.cmd {
                DaemonSub::Run(_) => "run",
                DaemonSub::Restart(_) => "restart",
                DaemonSub::Status => "status",
                DaemonSub::Stop => "stop",
            };
            assert_eq!(got, expect);
        }
        let Command::Daemon(d) = parse(&["daemon", "run", "--foreground"]).cmd else {
            panic!("daemon run is not a daemon command");
        };
        let DaemonSub::Run(args) = d.cmd else {
            panic!("daemon run parsed as another verb");
        };
        assert!(args.foreground);
    }

    #[test]
    fn set_params_shape() {
        let value = set_params(&SetArgs {
            path: PathBuf::from("/a.jpg"),
            monitor: Some("DP-1".into()),
            workspace: None,
            wallpaper_only: false,
            only_if_missing: false,
        });
        assert_eq!(value["only_if_missing"], serde_json::json!(false));
        assert_eq!(value["path"], json!("/a.jpg"));
        assert_eq!(value["monitor"], json!("DP-1"));
    }

    #[test]
    fn daemon_commands_need_a_socket() {
        let cli = parse(&["status"]);
        assert_eq!(
            dispatch(&cli).unwrap_err(),
            EXIT_UNREACHABLE,
            "status must be reported as unreachable, not as an engine error"
        );
        let cli = parse(&["theme", "set", "blue"]);
        assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
        let cli = parse(&["cache", "clear", "bogus"]);
        assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
        let cli = parse(&["wallpaper", "transition"]);
        assert_eq!(dispatch(&cli).unwrap_err(), EXIT_UNREACHABLE);
    }

    #[test]
    fn config_path_is_answered_locally() {
        let cli = parse(&["config", "path"]);
        let (_, value) = dispatch(&cli).unwrap();
        assert!(
            value
                .as_str()
                .is_some_and(|p| p.ends_with("wallflux/config.toml")),
            "{value}"
        );
    }

    #[test]
    fn palette_generate_requires_a_source() {
        let cli = parse(&["palette", "generate"]);
        assert_eq!(dispatch(&cli).unwrap_err(), EXIT_USAGE);
        assert!(
            Cli::try_parse_from(["wallflux", "palette", "generate", "/w/a.jpg", "--color", "#000"])
                .is_err(),
            "--color conflicts with a wallpaper path"
        );
    }

    /// Human output for `config get` shows value and origin, not raw JSON.
    #[test]
    fn config_get_human_output_shows_origins() {
        let value = json!({"config": {
            "theme.variant_mode": ["true", "default"],
            "palette.scheme": ["vibrant", "env"],
        }});
        let out = render_human("config.get", &value);
        assert!(out.contains("palette.scheme = vibrant (env)"), "{out}");
        assert!(out.contains("theme.variant_mode = true (default)"), "{out}");

        let single = json!({"key": "palette.scheme", "value": "vibrant", "origin": "env"});
        assert_eq!(
            render_human("config.get", &single),
            "palette.scheme = vibrant (env)"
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
    fn template_list_renders_name_origin_and_destination() {
        let value = json!({
            "templates_dir": "/home/u/.config/wallflux/templates",
            "templates": [
                {"name": "gtk3", "input": "/usr/share/wallflux/templates/gtk3.css",
                 "origin": "system", "output": "/home/u/.config/gtk-3.0/gtk.css", "error": null},
                {"name": "waybar", "input": "/t/waybar.css", "origin": "user",
                 "output": "/home/u/.config/waybar/colors.css",
                 "post_hook": "pkill -USR2 waybar", "error": null},
                {"name": "broken", "input": null, "origin": null, "output": null,
                 "error": "template 'broken' not found (looked in /a/broken)"}
            ],
            "defaults": ["gtk3.css", "waybar.css"]
        });
        let out = pretty_templates(&value);
        assert!(
            out.contains("gtk3: /usr/share/wallflux/templates/gtk3.css [system]"),
            "{out}"
        );
        assert!(out.contains("post_hook: pkill -USR2 waybar"), "{out}");
        assert!(out.contains("not found"), "{out}");
        assert!(
            out.contains("available defaults: gtk3.css, waybar.css"),
            "{out}"
        );
        assert!(pretty_templates(&json!({"templates": []})).contains("no templates configured"));
    }

    #[test]
    fn palette_output_mentions_the_json_and_templates() {
        let value = json!({
            "mode": "dark",
            "scheme": "default",
            "source_color": "#4a7ebb",
            "image": "/w/a.jpg",
            "from_cache": true,
            "palette_json": "/home/u/.cache/wallflux/palette.json",
            "templates": {
                "components": [{"name": "render", "ok": true, "detail": "2 templates, 1 written"}],
                "outputs": ["/home/u/.config/gtk-3.0/gtk.css"],
                "written": ["/home/u/.config/gtk-3.0/gtk.css"]
            }
        });
        let out = pretty_palette(&value);
        assert!(out.contains("mode=dark"), "{out}");
        assert!(out.contains("(cached)"), "{out}");
        assert!(
            out.contains("json: /home/u/.cache/wallflux/palette.json"),
            "{out}"
        );
        assert!(out.contains("render: 2 templates, 1 written"), "{out}");
        assert!(
            out.contains("wrote /home/u/.config/gtk-3.0/gtk.css"),
            "{out}"
        );

        // An unchanged render must not claim a write.
        let mut unchanged = value.clone();
        unchanged["templates"]["written"] = json!([]);
        unchanged["templates"]["outputs"] = json!([]);
        let out = pretty_palette(&unchanged);
        assert!(
            !out.contains("wrote"),
            "an unchanged render claimed a write: {out}"
        );
    }
}
