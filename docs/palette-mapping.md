# Palette → theme mapping

How a `wf_color::GeneratedPalette` becomes a theme file. There is no second
palette model any more: templates render against the same JSON context as
`palette.render` (`colors.<role>.<format>`, `colors.<role>.{dark,light}`, the
same `base16` shape, same filters). The role table below is fixed and asserted by
tests (`schemes_have_all_roles_and_readable_text`).

## Roles

The 36-role assignment is generated per mode by `wf_color`:

- Neutrals: `background`, `surface*` (dim/bright/lowest/low/`container`/high/
  highest), `surface_variant`, `outline`, `outline_variant`, `inverse_*`,
  `shadow`, `scrim`, with `on_*` partners chosen by WCAG contrast.
- Accents: `primary` (+`container`), `secondary` (+`container`), `tertiary`
  (+`container`), `error` (+`container`), each with `on_*` partners.
- Dark mode: background ≈ L 5%, primary luminous (L ≥ 0.62).
  Light mode: background ≈ L 96%, primary deep (L ≤ 0.42).

Invariants: background/on_background ≥ 7:1; primary/background ≥ 3:1 in the
mode the theme is rendered for. `contrast` (−1…1) widens/narrows the neutral
ramp; variants scale accent chroma and rotate secondary/tertiary hues
(`vibrant` > `expressive` > default > `neutral` > `monochrome`).

## Base16 (16 slots)

| Slot(s) | Source |
|---|---|
| `base00`–`base02`, `base04`–`base07` | background→foreground ramp (`base03` = outline) |
| `base08` | error (red) |
| `base09` | error↔tertiary blend (orange) |
| `base0A` | tertiary↔error blend, lifted (yellow) |
| `base0B` | tertiary (green) |
| `base0C` | tertiary↔primary blend (cyan) |
| `base0D` | primary (blue) |
| `base0E` | primary↔error blend (magenta) |
| `base0F` | error↔secondary blend (brown) |

This is a documented best-effort mapping from a Material-style assignment to
the base16 idiom (dark `base00` = background, `base05` = foreground, accents
in the conventional slots). Terminal and editor templates consume it; see
`docs/limitations.md` for verification status on real terminals.

## Theme files

`wf_theme` renders whatever `[templates.<name>]` entries `config.toml` declares,
each straight to its own `output_path`. Wallflux ships no active templates:
`packaging/config.toml.example` contains commented examples for GTK3/GTK4 CSS,
qt6ct, KDE `.colors`, a shell JSON/SCSS palette, a terminal palette, CSS
variables, a zellij theme and a Hyprland palette. Nothing is installed until the
user enables an entry.

The optional actions belong to the entry, not to a built-in component:
`in_place` keeps a watched file's inode, `kdeglobals` points KDE at a generated
scheme, `zellij_select` selects a generated zellij theme, and `pre_hook`/
`post_hook` run user commands only when the rendered bytes change. Icon and
cursor selection plus `gsettings color-scheme` are the only desktop-wide
operations in the applier; they are controlled by `[theme] icons`, `[theme]
cursor` and `[theme] variant_mode`.

| example entry | typical destination |
| --- | --- |
| `gtk3` | `~/.config/gtk-3.0/gtk.css` |
| `gtk4` | `~/.config/gtk-4.0/gtk.css` |
| `qt6ct` | `~/.config/qt6ct/colors/wallflux.conf` |
| `kde` | `~/.local/share/color-schemes/wallflux.colors` + `kdeglobals` |
| `panel_scss` | `~/.cache/wallflux/colors.scss` (`in_place = true`) |
| `zellij` | `~/.config/zellij/themes/wallflux.kdl` + `config.kdl` selection |
| `hypr_lua` | `~/.config/hypr/generated/color.lua` (`post_hook = "hyprctl reload"`) |
| `shell_json`, `terminal`, `css_vars` | any path the user chooses |

Those destinations are examples, not built-ins. They come from the user's
`config.toml`; `wallflux template list` prints the effective table for the
running configuration, including any entry the user added.
