# Wallflux — wallpaper, palette and template engine

[![CI](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/ci.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Wallflux)

Wallflux paints wallpapers, derives a color palette from them, exports it as
JSON, and renders your text templates with it. It is two engines and a thin
application layer:

```text
wallpaper engine  →  a color palette  →  palette.json  →  your templates
```

There are no built-in theme targets. A file is written only because you declared
a `[templates.<name>]` entry for it, and the template it renders is ordinary text
you can edit, delete or restore.

## Status

Working end to end: per-monitor and per-workspace wallpapers with animated
playback, palette extraction (image, GIF and video first frames), the JSON palette
export, content-addressed caching, the template engine with hooks, the template
catalog (system defaults, user copies, seeding, restore, fallback), the daemon
with its IPC and events, and the CLI.

Known boundaries are documented in [docs/limitations.md](docs/limitations.md):
live pixels need Hyprland with the `live` feature, animated wallpapers need
`mpvpaper`, and a video's first frame needs `ffmpeg`.

## Layout

```text
crates/
  wallflux-core        configuration, XDG paths, media classification
  wallflux-wallpaper   assignments, decode/cover-fit, transitions, player,
                       workspace watcher, layer-shell backend
  wallflux-colors      extraction, palettes, JSON export, cache,
                       template engine + template catalog
  wallflux             application layer: workflow, daemon, IPC, state, CLI
assets/templates/      the default template examples (installed system-wide)
docs/                  architecture, configuration, templates, cli, ipc,
                       palette-mapping, installation, limitations
```

## Install on Arch Linux

Two AUR packages build from this repository:

```bash
paru -S wallflux-bin     # prebuilt binaries from the release
paru -S wallflux-git     # builds the latest master with cargo
```

The package builds both binaries with the live layer-shell backend and installs
the default templates to `/usr/share/wallflux/templates/`. Optional dependencies
(`mpvpaper`, `ffmpeg`, `hyprland`) enable animated wallpapers, video palettes and
workspace-following; a missing one is reported, never fatal.

See [docs/installation.md](docs/installation.md) for building from source and the
systemd user unit.

## Quick start

```bash
wallflux template init                       # copy the default templates
$EDITOR ~/.config/wallflux/config.toml       # declare the files you want
wallflux daemon run                          # start the daemon
wallflux set ~/walls/hero.jpg                # paint + palette + JSON + templates
wallflux status
```

`wallflux palette generate` works without the daemon:

```bash
wallflux palette generate ~/walls/hero.jpg   # ~/.cache/wallflux/palette.json + templates
wallflux palette show
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux template render                     # re-render from palette.json, no image read
```

## Configuration

`$XDG_CONFIG_HOME/wallflux/config.toml` (default `~/.config/wallflux/config.toml`;
`$WALLFLUX_CONFIG` overrides the path). Every key is optional:

```toml
[wallpaper]
transition = "slide"   # slide | fade | none
duration_ms = 200

[palette]
scheme = ""            # "" | vibrant | expressive | neutral | monochrome
contrast = 0.0
cache = true

[theme]
variant_mode = "auto"  # auto (follow the image) | dark | light

# Every rendered file is an entry. Nothing about GTK/kitty/waybar is built in.
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"

[templates.hyprland]
output_path = "~/.config/hypr/generated/colors.conf"
post_hook = "hyprctl reload"
```

Full reference: [docs/configuration.md](docs/configuration.md). Examples for GTK,
Qt, KDE, Hyprland, Waybar, kitty, foot, alacritty, zellij, tmux, a shell palette
and a JSON palette ship in `assets/templates/`.

## Templates

A template is a text file with `{{ … }}` keywords; the extension is irrelevant:

```text
@define-color background {{ colors.background.hex }};
@define-color primary    {{ colors.primary.hex }};
@define-color accent_fg  {{ colors.primary.hex | text_on }};
```

Every color offers `hex`, `hex_stripped`, `rgb`, `rgba`, `hsl` and the raw
`red`/`green`/`blue`, plus `.default`/`.dark`/`.light` to pick an assignment
explicitly. `base16.base00` … `base16.base0F` use the same shape; `source` has
the same formats without the `.default`/`.dark`/`.light` nesting.
An undefined variable is an error, so a typo cannot produce a broken theme file.

Lookup order for a template with no `input_path`:

```text
~/.config/wallflux/templates/<name>       your copy
/usr/share/wallflux/templates/<name>      the installed default
                                          ↓ else a clear error
```

Your copies are never overwritten; deleting one falls back to the default;
`wallflux template init` seeds the defaults and `wallflux template restore <file>`
puts one back. See [docs/templates.md](docs/templates.md).

## Palette JSON

Every chain writes `~/.cache/wallflux/palette.json` — the same document templates
render against, containing `mode`, `is_dark_mode`, `scheme`, `image`, every
`colors.<role>` in all representations (both assignments) and `base16`. Read it,
copy it, edit it; `wallflux palette render` and `wallflux template render` can use
any of it without touching the wallpaper again.

## Build and test

```bash
cargo build --workspace                     # both binaries
cargo build -p wallflux --features live     # + live layer-shell backend
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Requirements: Rust 1.88+. No system Wayland library is linked (pure-Rust
`wayland-client`).

## Daemon

`wallflux daemon run` starts the daemon detached and returns once the socket is
bound; `--foreground` stays attached for systemd. `wallflux` is the whole
interface — `daemon run|restart|status|stop`, `status`, `reload` — and
`wallfluxd` is only the process behind it. The daemon owns the layer-shell surfaces, drives animated
wallpapers and follows workspace switches, so the visible workspace's colors are
the ones published. Everything else (palette generation, JSON, templates,
configuration reads) runs in your process.

IPC: JSON-RPC 2.0 over `$XDG_RUNTIME_DIR/wallflux/wallflux.sock` — see
[docs/ipc.md](docs/ipc.md).

## Inspiration and acknowledgments

The project draws inspiration from WallEclipse, ColorEclipse and Matugen: one
application for wallpapers, dynamic colors and desktop color application. The
implementation is independently developed and is not a fork or a redistribution
of their source code. No endorsement, affiliation or code contribution by those
projects is claimed.

## License

MIT — see `LICENSE-MIT`. Third-party crates are checked by `cargo deny check`
(`deny.toml`).
