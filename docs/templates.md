# Templates

A template is a UTF-8 text file with `{{ … }}` keywords. Wallflux resolves them
against the generated palette and writes the result to the destination declared
in `config.toml`. There is no list of known targets: a GTK stylesheet, a bar
stylesheet, a terminal palette, a compositor config or a JSON file are all just
templates.

The file extension is not interpreted — `.css`, `.conf`, `.ini`, `.lua`, `.kdl`,
`.toml`, `.json` or no extension are equivalent. What makes a file a template is
the keywords inside it.

## Syntax

The template language is [MiniJinja](https://docs.rs/minijinja) with the strict
undefined behavior and four extra color filters. In practice a template only
needs variable substitution:

```text
@define-color background {{ colors.background.hex }};
@define-color primary    {{ colors.primary.hex }};
```

Control flow is available when a format needs it:

```text
{% if is_dark_mode %}
set -g status-style "fg={{ colors.on_primary.hex }}"
{% else %}
set -g status-style "fg={{ colors.primary.hex }}"
{% endif %}
```

An **undefined variable is an error** (`template '<name>': undefined value`), so
a typo like `{{ colors.primry.hex }}` fails loudly instead of writing an empty
string into your theme. Text that merely contains `{{` is fine: write it as
`{{ "{{" }}` when the target format needs a literal.

## Context

```json
{
  "mode": "dark",              // the active assignment
  "is_dark_mode": true,
  "scheme": "default",         // palette variant
  "variant": "default",
  "image": "/path/wall.jpg",   // the source (a color, for --color)
  "colors": { "<role>": { … } },
  "base16": { "base00": { … }, … },
  "source": { … }              // the color the palette was built from
}
```

### Color values

Every color is available in several representations:

| Keyword | Example |
|---|---|
| `{{ colors.primary.hex }}` | `#4a7ebb` |
| `{{ colors.primary.hex_stripped }}` | `4a7ebb` |
| `{{ colors.primary.rgb }}` | `74,126,187` |
| `{{ colors.primary.rgba }}` | `74,126,187,1` |
| `{{ colors.primary.hsl }}` | `212,45%,51%` |
| `{{ colors.primary.red }}` / `.green` / `.blue` | `74`, `126`, `187` |

`base16.base00` … `base16.base0F` use the same shape. `source` has the same
representations but no `.default`/`.dark`/`.light` nesting (it is the color the
palette was built from, not a role).

### Light and dark

`{{ colors.primary.hex }}` is the **active** assignment (the one `mode` names).
Both assignments are always available:

```text
{{ colors.primary.default.hex }}   /* the active one */
{{ colors.primary.dark.hex }}      /* the dark assignment */
{{ colors.primary.light.hex }}     /* the light assignment */
```

That lets one template write both sides, or a fixed one regardless of
`variant_mode`.

### Roles

`colors` carries the full Material-style set:

```text
primary on_primary primary_container on_primary_container
secondary on_secondary secondary_container on_secondary_container
tertiary on_tertiary tertiary_container on_tertiary_container
error on_error error_container on_error_container
surface_dim surface surface_bright
surface_container_lowest surface_container_low surface_container
surface_container_high surface_container_highest
on_surface surface_variant on_surface_variant
background on_background outline outline_variant
inverse_surface inverse_on_surface inverse_primary shadow scrim
```

`base16` carries the classic 16 slots (`base00` … `base0F`) derived from those
roles; see [palette-mapping.md](palette-mapping.md).

### Filters

```text
{{ colors.primary.hex | lighten(0.15) }}
{{ colors.primary.hex | darken(0.10) }}
{{ colors.surface.hex | mix(colors.primary.hex, 0.25) }}
{{ colors.primary.hex | text_on }}        /* readable text over that color */
```

`lighten`/`darken` default to `0.1`, `mix` to `0.5`. Filter inputs may be any
hex value or one of the basic names (`black`, `white`, `red`, `green`, `lime`,
`blue`, `yellow`, `cyan`, `magenta`, `orange`, `purple`, `gray`/`grey`), not
only context values.

## Entries

```toml
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"
```

With no `input_path`, the source is looked up by the entry name: first
`<templates_dir>/gtk3` (or `<templates_dir>/gtk3.<any>`), then the system
directories. `index` orders the renders, `in_place` keeps the inode for file
watchers, and `pre_hook`/`post_hook` are `sh -c` commands run around the write
**only when the rendered bytes changed**:

```toml
[templates.hyprland]
output_path = "~/.config/hypr/generated/colors.conf"
post_hook = "hyprctl reload"
```

Hooks may use the template context too:
`post_hook = "hyprctl keyword general:col.active_border 'rgba({{ colors.primary.hex_stripped }}ee)'"`.
A failing hook is reported (`hooks` component) but never fails the render.
Hooks time out after 10 seconds and take their whole process group with them.

An entry with no `output_path` is an **include-only partial**: it is compiled and
renderable from another entry, but never written:

```toml
[templates.css_vars]

[templates.panel]
output_path = "~/.cache/wallflux/panel.scss"
```

```text
{% include "css_vars" %}
```

## Lookup, seeding and restore

```text
configured input_path
    ↓ if the file is gone / not set
~/.config/wallflux/templates/<name>[.<ext>]         (your copy)
    ↓ if missing
/usr/local/share/wallflux/templates/<name>[.<ext>]  ($XDG_DATA_DIRS)
    ↓ if missing
/usr/share/wallflux/templates/<name>[.<ext>]
    ↓ if missing
a clear error naming every directory that was tried
```

- The package installs the default examples in
  `/usr/share/wallflux/templates/`. They are ordinary files: read, copy, edit.
- `wallflux template init` copies the system examples into your template
  directory. Existing files are **never** overwritten (`--force` does). The
  daemon does the same once, when the user template directory does not exist
  yet, so a fresh install has something to customize.
- Deleting your copy is safe: the next render falls back to the system default.
- `wallflux template restore <file>` puts one default back over your copy.
- A missing file fails only its own entry; the other templates still render.

`wallflux template list` shows every configured entry, the file it resolved to,
where that file came from (`explicit`, `user`, `system`) and why an entry cannot
render (`--defaults` also lists the available system examples).

## Rendering from an existing palette

The palette is exported to `~/.cache/wallflux/palette.json` on every chain. That
document is exactly the template context, so it can be edited or copied and used
without the wallpaper:

```bash
wallflux palette generate ~/walls/hero.jpg     # extract, export, render
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux template render                       # re-render from palette.json
wallflux template render gtk3 --palette /tmp/palette.json
```

`wallflux palette generate` has the complementary switches: `--color '#rrggbb'`
instead of an image, `--mode auto|dark|light`, `--no-cache`, and `--no-templates`
to stop after the JSON export.
