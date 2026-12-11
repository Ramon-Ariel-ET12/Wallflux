# CLI

`wallflux` has two kinds of commands: **local** ones that run in your process and
need no daemon (palette generation, JSON export, template rendering and the
template catalog, configuration reads), and **daemon** ones that speak JSON-RPC
to the daemon (painting, previews, the light/dark override, status, cache and
events).

`wallflux` is the interface, including the daemon's lifecycle. `wallfluxd` is the
process behind it — it has no commands of its own, and you never need to call it
directly: `wallflux daemon run` starts it, `wallflux daemon restart` replaces it,
`wallflux daemon stop` ends it.

Exit codes: `0` success, `1` engine error, `2` usage error, `3` daemon
unreachable. `--json` prints the raw reply of every command.

## Wallpapers (daemon)

```bash
wallflux set ~/walls/hero.jpg                # paint + palette + JSON + templates
wallflux set ~/walls/hero.jpg -m DP-1 -w 3   # a specific output and workspace
wallflux set ~/walls/hero.jpg --wallpaper-only   # paint only, no palette
wallflux wallpaper set …                     # the same, explicit form
wallflux wallpaper get [-m DP-1] [-w 3]
wallflux wallpaper list
wallflux wallpaper preview ~/walls/other.jpg [-m DP-1]
wallflux wallpaper preview-clear [-m DP-1]
wallflux wallpaper transition [slide|fade|none]   # without a name: print it
```

`--only-if-missing` makes `set` a no-op for a workspace that already has an
assignment, which is what a seeding sweep needs.

## Palette (local)

```bash
wallflux palette generate ~/walls/hero.jpg    # extract, export JSON, render
wallflux palette generate --color '#4a7ebb'   # from a color, no image
wallflux palette generate ~/walls/hero.jpg --mode light --no-cache --no-templates
wallflux palette show                          # the exported palette
wallflux palette show --mode light             # the other assignment
wallflux palette show --path /tmp/palette.json
wallflux palette render 'bg={{ colors.background.hex }}'
```

`palette generate` writes `~/.cache/wallflux/palette.json` and then renders every
configured template. `--no-templates` stops after the export.

## Templates (local)

```bash
wallflux template list                  # what renders where, and from which file
wallflux template list --defaults       # + the available system examples
wallflux template render                # re-render from palette.json
wallflux template render gtk3 waybar    # only those entries
wallflux template render --palette /tmp/palette.json
wallflux template init                  # copy the defaults (never overwrites)
wallflux template init --force
wallflux template restore gtk3          # put one default back
```

## Theme (daemon)

```bash
wallflux theme get            # variant, override, variant_mode
wallflux theme set dark       # explicit, persisted across restarts
wallflux theme set light
wallflux theme set auto       # back to [theme] variant_mode
```

## Daemon

```bash
wallflux daemon run            # start detached; exits once the socket is bound
wallflux daemon run --foreground   # stay attached (the user unit, debugging)
wallflux daemon restart        # stop if running, then start
wallflux daemon status
wallflux daemon stop
wallflux status                # engines, degraded state, last chain
wallflux reload                # re-read config.toml and repaint
wallflux events [--event palette.changed]
```

Why a separate process at all: the wallpaper has to outlive the command that set
it, animate its transitions, own one layer-shell surface per output on the thread
that created them, and keep `mpvpaper` children. Everything else runs in your
process. `wallfluxd` exists as its own binary so the process is identifiable —
`pgrep -x wallfluxd`, `killall wallfluxd`, `systemctl --user status wallflux` —
and it takes options only (`--foreground`, `--socket`, `--config`, `--state`):
the CLI is the command surface.

## Cache and configuration (daemon / local)

```bash
wallflux cache info
wallflux cache clear palette|posters|all
wallflux config get            # every key with its origin
wallflux config get palette.scheme
wallflux config path           # the configuration file in use
```

## Global flags

```bash
wallflux --json …              # raw JSON replies
wallflux --config /path/config.toml …
wallflux --socket /path/wallflux.sock …
```
