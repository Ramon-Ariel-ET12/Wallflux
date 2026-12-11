# Configuration

One file: `$XDG_CONFIG_HOME/wallflux/config.toml` (default
`~/.config/wallflux/config.toml`). `$WALLFLUX_CONFIG` overrides the path. A
missing file means the documented defaults, so a two-line configuration is
valid.

Paths: a leading `~` is expanded against `$HOME`, an absolute path is kept, and a
relative path is resolved against the directory holding `config.toml`.

`wallflux config get [key]` prints every effective value with its origin
(`file:…`, `env`, `default`); an unknown key is an error (exit 2).

## Reference

```toml
[wallpaper]
# dir = "~/.config/wallflux/wallpapers"   # assignment files, one per monitor
preload_threads = 0                       # 0 = one per CPU
transition = "slide"                      # slide | fade | none (alias: cut)
switch_transition = "fade"                # animation when the workspace changes
duration_ms = 200                         # 50..2000 ms

[palette]
scheme = ""                               # "" = default; vibrant | expressive
                                          # | neutral | monochrome
contrast = 0.0                            # -1.0 .. 1.0
cache = true                              # content-addressed palette cache

[theme]
variant_mode = "auto"                     # auto | dark | light
# templates_dir = "~/.config/wallflux/templates"

[templates.<name>]
input_path = "…"   # optional; by default the name is looked up in the catalog
output_path = "…"  # optional; omitted = include-only partial
index = 0          # render order, lower first, ties by name
in_place = false   # keep the inode so a file watcher keeps its watch
pre_hook = "…"     # sh -c, before the write, when the bytes changed
post_hook = "…"    # sh -c, after the write, when the bytes changed
```

`variant_mode` decides which assignment the palette uses:

- `auto` follows the image: a bright image yields the light assignment, a dark
  one the dark assignment.
- `dark` / `light` force one assignment regardless of the image.

An explicit `wallflux theme set dark|light` (served by the daemon) overrides
`variant_mode` until `wallflux theme set auto`; it is persisted in
`~/.cache/wallflux/state.json`.

## Environment overrides

| Variable | Effect |
|---|---|
| `WALLFLUX_CONFIG` | Configuration file path. |
| `WALLFLUX_TRANSITION` | `slide` \| `fade` \| `none` (alias `cut`). |
| `WALLFLUX_SWITCH_TRANSITION` | transition for a workspace change (default `fade`). |
| `WALLFLUX_VARIANT_MODE` | `auto` \| `dark` \| `light`. |
| `WALLFLUX_WALLPAPER_DIR` | Wallpapers directory. |
| `WALLFLUX_TEMPLATES_DIR` | User template directory. |
| `WALLFLUX_SYSTEM_TEMPLATES_DIR` | Colon-separated list that replaces the system template directories (for unpackaged installs). |
| `WALLFLUX_DEBUG` | Trace engine decisions on stderr. |

`transition` animates an explicit change (`wallflux set`, a preview); a
workspace switch uses `switch_transition`. They are separate because the
compositor animates the switch: replaying the wallpaper-change animation there
shows the same switch twice (a slide after the workspace has already changed),
while a cross-fade reads as the background following the switch. Set
`switch_transition = "none"` to snap, or `"slide"` if your compositor switches
without an animation of its own.

`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_DIRS` and `XDG_RUNTIME_DIR` are
honoured as usual (the system template directories come from `XDG_DATA_DIRS`,
default `/usr/local/share:/usr/share`).

Wallpaper dir, per-monitor assignment files, the palette cache, the palette JSON,
the state file and the template directories can all be overridden through these
variables or the keys above; nothing is hard-coded to `/usr/share`.

## Files Wallflux writes

| Path | Content |
|---|---|
| `$XDG_CONFIG_HOME/wallflux/wallpapers/<monitor>.toml` | Workspace → wallpaper path. |
| `$XDG_CACHE_HOME/wallflux/palette.json` | The exported palette document. |
| `$XDG_CACHE_HOME/wallflux/palette/<digest>.json` | Palette cache entries. |
| `$XDG_CACHE_HOME/wallflux/posters/` | First frames of animated wallpapers. |
| `$XDG_CACHE_HOME/wallflux/state.json` | Variant, explicit override, event sequence, last chain. |
| Paths of your `[templates.<name>]` entries | The rendered files. |

Nothing is written outside the user's own XDG directories, except the
`output_path`s in the configuration.
