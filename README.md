# Wallflux — unified Linux wallpaper and desktop theming engine

[![CI](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/ci.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/ci.yml)

Wallflux is an independently developed Rust application that manages wallpapers,
generates Material-style color palettes from them, and applies system themes —
through one daemon, one CLI, and one JSON-RPC interface.

It is **inspired by** the capabilities of WallEclipse, Matugen and ColorEclipse,
but it is not a fork or a redistribution of their source code.

## Status

Working end to end: daemon lifecycle, IPC, wallpaper assignments + animated
playback driver, palette generation + cache, theme rendering + application,
events, CLI. Known boundaries and verification notes (see
`docs/limitations.md`):

- Pixel presentation uses the live layer-shell backend (`--features live`).
  The default build runs **degraded** (everything except pixels).
- Verified on a live Hyprland session: painting, per-workspace switching,
  preview, palette generation/caching, theme apply + light/dark switch, CLI and
  IPC. See `docs/limitations.md` for what remained untestable (animated
  wallpapers without `mpvpaper`, a session that locked mid-run).

## Layout

```text
crates/
  wf_config      unified TOML config + env overrides + effective view
  wf_state       durable applied-state file (atomic JSON)
  wf_ipc         JSON-RPC 2.0 framing, socket server/client, event hub
  wf_wallpaper   assignments, decode/preload, transitions, mpvplayer driver,
                 SurfaceBackend trait, NullBackend, live layer-shell backend
  wf_color       source sampling, schemes, base16, MiniJinja templates, cache
  wf_theme       template renderer (input_path → output_path + hooks), Runner trait
  wf_daemon      wallfluxd: pipeline worker, coalescing, signals, IPC handlers
  wf_cli         wallflux: user command tree over IPC
docs/            architecture, ipc, configuration, integrations,
                 palette-mapping, limitations
```

## Install on Arch Linux

The package builds both binaries with the `live` layer-shell backend and needs
no extra feature flags:

```bash
cd packaging/aur
makepkg -Ccf
sudo pacman -U ./wallflux-*.pkg.tar.zst
```

Upgrade by rebuilding the package (once it is published on the AUR, your AUR
helper does the same thing); remove it with `sudo pacman -R wallflux`. Removing
the package leaves everything Wallflux wrote into your home directory in place
(theme outputs, `~/.config/wallflux/`, `~/.cache/wallflux/`) — delete those
yourself if you want them gone.

What the package installs:

| Path | Content |
|---|---|
| `/usr/bin/wallflux`, `/usr/bin/wallfluxd` | CLI and daemon |
| `/usr/lib/systemd/user/wallflux.service` | user unit (installed, **not** enabled) |
| `/usr/share/doc/wallflux/config.toml.example` | commented reference, never copied over your config |
| `/usr/share/doc/wallflux/`, `/usr/share/licenses/wallflux/` | docs and MIT license |

The optional integrations (`glib2`/gsettings, `mpvpaper`, `ffmpeg`,
`hyprland`, `libnotify`) are `optdepends`: install the ones your desktop uses.

### Run the daemon as a user service

```bash
systemctl --user enable --now wallflux.service   # start now, and at session start
systemctl --user status wallflux.service
journalctl --user -u wallflux.service -f
systemctl --user stop wallflux.service
systemctl --user disable wallflux.service
```

The unit is `PartOf=graphical-session.target` and started by it. A compositor
launched from a TTY does not put its environment into the user manager, so
either import it once per session
(`systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE`)
or start the daemon from the compositor's own autostart instead
(`exec-once = wallfluxd run`), where those variables are already set.
`wallfluxd run` backgrounds itself once the socket is bound; the unit uses
`wallfluxd run --foreground` so systemd can supervise it.

## Build from source

Requirements: Rust **1.88+**. No system Wayland library is linked: `wayland-client`
uses its pure-Rust backend, so the `live` feature needs only libc/libgcc at runtime.
The AUR build takes the crates from the vendored `vendor-<version>.tar.xz` release
asset and compiles with `--offline`.

```bash
cargo build --workspace            # default: degraded-capable everywhere
cargo build -p wf_daemon --features live   # + live layer-shell backend
cargo test --workspace --all-features     # --all-features compiles the live backend
cargo clippy --workspace --all-targets --all-features -- -D warnings   # must be silent
cargo fmt --all --check
```

## Run

```bash
# Start the daemon (backgrounds itself once startup succeeds; --foreground to stay attached).
wallfluxd run
# Or with explicit paths:
wallfluxd run --foreground \
  --socket "$XDG_RUNTIME_DIR/wallflux/wallflux.sock" \
  --config ~/.config/wallflux/config.toml \
  --state ~/.cache/wallflux/state.json

wallflux status
wallflux set ~/walls/hero.jpg -m DP-1 -w 1
wallflux wallpaper list
wallflux palette get
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux theme get
wallflux theme set light           # persistent until `theme set auto`
wallflux template list             # template file → destination, per config entry
wallflux cache info
wallflux events                 # stream state-change notifications
wallflux config get             # effective config + origins
wallfluxd run --help            # daemon flags
```

Config file (`$XDG_CONFIG_HOME/wallflux/config.toml`, default
`~/.config/wallflux/config.toml`; `$WALLFLUX_CONFIG` overrides the path;
`WALLFLUX_{TRANSITION,PALETTE_MODE,WALLPAPER_DIR}` override file keys — see
`docs/configuration.md`):

```toml
[daemon]
autostart_theme = true

[wallpaper]
transition = "slide"   # slide|fade|none

[palette]
mode = "dark"          # dark|light|auto (auto follows the image brightness)
cache = true

[theme]
variant_mode = "auto"  # auto|daemon|none: who owns light/dark

# Every theme file is a template entry: nothing about GTK/kitty/waybar is
# built into wallflux. See packaging/config.toml.example for commented examples.
# [templates.waybar]
# input_path = "~/.config/wallflux/templates/waybar.css"
# output_path = "~/.config/waybar/colors.css"
# post_hook = "pkill -USR2 waybar"
```

## IPC

JSON-RPC 2.0, one object per line, over
`$XDG_RUNTIME_DIR/wallflux/wallflux.sock`. Full method table, params, results,
error codes and events in `docs/ipc.md`. Examples:

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"status","params":{}}' \
  | socat - "UNIX-CONNECT:$XDG_RUNTIME_DIR/wallflux/wallflux.sock"
```

## Pipeline

```text
wallpaper.set → apply → wallpaper.changed
              → palette (cache or generate) → palette.changed
              → theme render + install → theme.changed (partial:true on component failure)
```

No rollbacks: a palette failure keeps the wallpaper; a theme failure keeps the
palette and reports per-component results. Every failure also emits
`pipeline.failed` with `data.stage`.

## Inspiration and Acknowledgments

This project draws inspiration from WallEclipse, ColorEclipse, and Matugen. Its
goal is to bring wallpaper management, dynamic color palette generation, and
desktop color application into one unified application, with a more integrated
architecture and IPC communication.

The implementation is independently developed and is not intended to be a fork
or a redistribution of their source code. No endorsement, affiliation, or code
contribution by those projects is claimed.

## License

MIT — see `LICENSE-MIT`. Third-party crates are checked by `cargo deny check`
(`deny.toml`).
