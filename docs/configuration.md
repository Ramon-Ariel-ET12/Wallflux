# Configuration

Single file: `$XDG_CONFIG_HOME/wallflux/config.toml` (default
`~/.config/wallflux/config.toml`). `$WALLFLUX_CONFIG` overrides the path;
`$WALLFLUX_*` env vars override keys (`WALLFLUX_TRANSITION`,
`WALLFLUX_PALETTE_MODE`, `WALLFLUX_WALLPAPER_DIR`). Missing file ⇒ documented
defaults. Leading `~`/`~/` in configured paths is expanded against `$HOME`.
`wallflux config get [key]` prints the effective value plus its origin
(`file:…`, `env`, `default`); an unknown key is an error (exit 1), not a
successful result carrying an `error` field.

```toml
[daemon]
autostart_theme = true  # chain palette+theme after wallpaper.set

[wallpaper]
# dir = "~/.config/wallflux/wallpapers"   # ~ is expanded; default is $XDG_CONFIG_HOME/wallflux/wallpapers
preload_threads = 0     # 0 = CPU count
transition = "slide"    # slide|fade|none ("cut" accepted as alias)
duration_ms = 200       # switch animation length, 50..2000 ms (60 fps cadence)

[palette]
mode = "dark"           # dark|light|auto (which assignment applies; default dark)
scheme = ""             # variant name, e.g. vibrant|expressive|neutral|monochrome; "" = default
contrast = 0.0          # -1.0..1.0 tonal spread adjustment
cache = true            # content-addressed palette cache

[theme]
variant_mode = "auto"   # auto|daemon|none: who owns light/dark (see below)
icons = true            # needs WALLFLUX_ICON_THEME to name a set
cursor = true           # needs WALLFLUX_CURSOR_THEME to name a set
```

Which theme *files* are written is not a switch: see `[templates.<name>]` below.

## Wallpaper dir resolution

Explicit `[wallpaper].dir` (or `$WALLFLUX_WALLPAPER_DIR`) wins; otherwise
`$XDG_CONFIG_HOME/wallflux/wallpapers` is used. A configured dir is expanded
(`~`) but never invented: if it does not exist it is created on first assign.
Inside, one TOML file per monitor (one unreadable file is skipped with a
warning instead of refusing to start):

```toml
# DP-1.toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/vids/loop.mp4"
```

## Legacy import

`wallflux config import --from <dir>` is planned (read-only translation of
older per-monitor layouts into this schema). Until it lands, copy paths by hand
or point `wallpaper.dir` at the existing layout.

## `[theme]` — desktop integration

The keys here are the few things a theme file cannot express. Every *file* is a
`[templates.<name>]` entry (next section) — there are no `gtk`/`kde`/`qt`/
`zellij`/`hypr` switches, because Wallflux does not know which applications you
run.

```toml
[theme]
variant_mode = "auto"   # auto | daemon | none: who owns light/dark
icons = true            # gsettings icon-theme (needs $WALLFLUX_ICON_THEME)
cursor = true           # gsettings + hyprctl cursor (needs $WALLFLUX_CURSOR_THEME)
kdeglobals = ""         # for entries with kdeglobals = "<scheme>"
                        # default: $XDG_CONFIG_HOME/kdeglobals
zellij_config = ""      # for entries with zellij_select = "<theme>"
                        # default: $XDG_CONFIG_HOME/zellij/config.kdl
```

Notes:

- A palette file written for a bar (for example the `panel_scss` entry in
  `packaging/config.toml.example`) sets `in_place = true`: the rewrite keeps the
  inode, so an inotify watcher in the shell keeps firing and colours change
  without restarting it.
- `kdeglobals` is only touched when an entry asks for it, and only the
  `ColorScheme`/`Name` keys are rewritten; the rest of the file is preserved.
- zellij selection only rewrites the `theme` line of `config.kdl`; a session
  started before the theme file existed keeps its theme until restarted.
- A file written for Hyprland is not reloaded: put `post_hook = "hyprctl reload"`
  on that entry.

## Templates

**Wallflux ships no templates.** It knows nothing about GTK, KDE, kitty,
quickshell, ags, noctalia, waybar or zellij: every file it writes is a
`[templates.<name>]` entry you declare, and you decide which ones exist. With no
entries the palette engine still works (`wallflux palette get`,
`wallflux palette render '…'`) and nothing on disk changes.

```toml
# Hyprland reads this one; reload it after the write.
[templates.hypr_lua]
input_path = "~/.config/wallflux/templates/hypr_lua.lua"
output_path = "~/.config/hypr/generated/color.lua"
post_hook = "hyprctl reload"

# A bar palette, written in place so the bar's watcher reloads it live.
[templates.panel_scss]
input_path = "~/.config/wallflux/templates/shell.scss"
output_path = "~/.cache/wallflux/colors.scss"
in_place = true

# Anything else is just another entry.
[templates.kitty]
input_path = "~/.config/wallflux/templates/kitty.conf"
output_path = "~/.config/kitty/wallflux.conf"
post_hook = "pkill -USR1 kitty"
```

| key | meaning |
| --- | --- |
| `input_path` | Template source. Empty = `$WALLFLUX_TEMPLATES` (if set), else `~/.config/wallflux/templates/<name>` or `<name>.<any>`. A relative path resolves against the directory holding `config.toml`. |
| `output_path` | Destination. Omitted = include-only partial (never written, usable from another template with `{% include "name" %}`). |
| `index` | Render order, lower first (default 0, ties by name). |
| `in_place` | Rewrite keeping the inode, so a file watcher keeps its watch. |
| `kdeglobals` | After writing, set `ColorScheme=<value>` (and `Name`) in `[theme] kdeglobals`. |
| `zellij_select` | After writing, select `theme "<value>"` in `[theme] zellij_config`. |
| `pre_hook` / `post_hook` | `sh -c` command run **when the rendered bytes change**, before / after the write. Keywords are expanded. A non-zero exit or a 10 s timeout is logged and reported, never fatal. |

A template is any UTF-8 text file — `.css`, `.json`, `.lua`, `.kdl`, `.scss`, or
no extension. The extension is never interpreted; what makes a file a template
is the `{{ … }}` keywords inside. `packaging/config.toml.example` shows a
commented entry for each common consumer; none of them are active.

`[theme] kdeglobals` and `[theme] zellij_config` default to
`$XDG_CONFIG_HOME/kdeglobals` and `$XDG_CONFIG_HOME/zellij/config.kdl`. An entry
that asks for one of those actions while the key is missing reports
"path not configured" instead of guessing.

### Template context

The same context as `wallflux palette render`:

```
{{ mode }}  {{ is_dark_mode }}  {{ scheme }}  {{ image }}  {{ source.hex }}
{{ colors.<role>.hex }}          active mode: hex, hex_stripped, rgb, rgba, hsl, red, green, blue
{{ colors.<role>.default.hex }}  alias of the active mode (mode-explicit style)
{{ colors.<role>.dark.hex }}     {{ colors.<role>.light.hex }}
{{ base16.base00.hex }} … {{ base16.base0F.hex }}   (same shape)
lighten(color, amount)  darken(color, amount)  mix(a, b, t)  text_on(bg)
```

An **undefined** variable (`{{ colors.primry.hex }}`) is an error — it does not
render as an empty string — while text that merely contains `{{` passes through.

Hooks are your commands, executed with your privileges (no sandbox), from the
directory holding `config.toml`.

### Inspecting

```
wallflux template list          # name: input → destination, plus hooks, per entry
wallflux template list --json   # same, for a shell to consume
```

## Animated wallpapers and seeding

`wallflux set <video>` hands the file to `mpvpaper`. The player is
**workspace-scoped**: leaving the workspace stops it, returning restarts it, and
a repaint for the same video never paints a still poster over the running
player. `wallflux status --json` reports `animated_supported` / `player` so a
shell can hide video entries when the player is missing.

Automation that fills *gaps* (a shell seeding empty workspaces with a default
wallpaper) must pass `--only-if-missing`:

```
wallflux wallpaper set <default> -m HDMI-A-1 -w 3 --wallpaper-only --only-if-missing
```

Without it, a seed sweep silently replaces whatever the workspace already had —
including a video the user chose. The flag returns
`{"applied": [], "skipped": [{"reason": "already assigned"}]}` and changes
nothing. Pair it with `--wallpaper-only`, which assigns and paints without
running the palette/theme chain (ten seeded workspaces used to mean ten chains).

## Who owns light/dark

The shell owns the desktop's light/dark preference when one is running. quickshell
(and ags, and anything else that themes the session) already reads the palette and
decides the variant; a daemon writing `gsettings color-scheme` behind its back is
what made a white wallpaper "disable" a deliberately dark desktop.

`[theme] variant_mode` decides:

| value | behaviour |
| --- | --- |
| `auto` (default) | a running theming shell (`qs`/`quickshell`, `ags`/`agsv`) owns it; wallflux writes `color-scheme` only when none is running |
| `daemon` | wallflux always owns it (headless/other-WM setups) |
| `none` | wallflux never writes it |

An **explicit** `wallflux theme set light|dark` always writes, whatever the mode —
that is a direct request, not an automatic reaction to a wallpaper. The choice is
persisted in the state file (`variant_override`) and stays in effect across
wallpaper changes, `daemon.reload` and daemon restarts. `wallflux theme set auto`
clears it and returns to `[palette] mode` / the variant owner above. This is the
one place where a runtime command outranks the config file; the config key still
decides what `auto` means.

## Why a white wallpaper no longer turns the desktop light

Two defaults used to combine badly: `[palette] mode = "auto"` picked the *light*
scheme for bright images, and the variant stage rewrote
`gsettings color-scheme` unconditionally. (The old `[theme] autovariant` flag
that pretended to control this was removed; `variant_mode` is the only switch.)

Now:

- `[palette] mode` defaults to `dark`, so a white wallpaper still gets a dark
  Material scheme tuned to that image's hue (the accent follows the wallpaper,
  the surface stays dark).
- `[theme] variant_mode = "auto"` hands the light/dark preference to the running
  shell. The apply reports `variant -> left to quickshell` and no longer runs
  `gsettings set … color-scheme` behind it. Verified on a `#fff7e8` wallpaper:
  palette `mode = dark`, `color-scheme` unchanged (`prefer-dark`), while
  `wallflux theme set light` / `dark` still work as explicit requests.
- Opt in per key: `mode = "auto"` for brightness-following palettes, and
  `variant_mode = "daemon"` to keep the daemon in charge even with a shell
  running.
