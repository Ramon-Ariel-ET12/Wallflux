# Palette mapping

The color engine produces two assignments (dark and light) from one source color,
plus a 16-slot base16 companion. This page documents how each value is derived,
so a template author knows what to expect.

## Source color

The source color comes from the wallpaper (or from `--color`):

1. The first frame is decoded (a still image, a GIF's first frame, or a video's
   first frame via `ffmpeg`) and downscaled to 160 px.
2. Opaque pixels are bucketed by 5-bit RGB.
3. Each bucket is scored by `population × (0.25 + average saturation +
   mid-lightness bonus)`.
4. While any bucket is saturated (≥ 0.2), near-gray buckets are ignored, so a
   colorful minority still wins over a flat background. A fully gray image falls
   back to its mean color.

The sampled mean also decides `variant_mode = "auto"`: a mean relative luminance
above 0.55 selects the light assignment.

## Variants

`[palette] scheme` picks the accent chroma and the hue offsets:

| Scheme | Chroma | Secondary hue | Tertiary hue |
|---|---|---|---|
| `default` | 1.00 | +30° | +60° |
| `vibrant` | 1.35 | +40° | +80° |
| `expressive` | 1.20 | +60° | +120° |
| `neutral` | 0.35 | +20° | +40° |
| `monochrome` | 0.05 | 0° | 0° |

Readability floors scale with the variant's chroma, so `vibrant` stays more
saturated than `default`, `default` more than `neutral`, and `neutral` more than
`monochrome`, for every source color.

`[palette] contrast` (-1.0 … 1.0) widens (positive) or narrows (negative) the
tonal spread: it scales the background lightness and every surface lift.

## Roles

| Role | Derivation |
|---|---|
| `primary` | The accent: source hue, variant-scaled saturation, lightness clamped to 0.62–0.85 (dark) or 0.20–0.42 (light). |
| `on_primary` | Best WCAG contrast text over `primary`. |
| `primary_container` | `primary` mixed into the background (72 % dark / 82 % light). |
| `on_primary_container` | Best text over the container. |
| `secondary`, `tertiary` | Source hue + the variant's offsets, slightly less saturated. |
| `error` | Hue 4°, 72 % saturation: a red that reads on both assignments. |
| `background` / `surface` | Source hue at 10 % saturation, lightness 0.055 × spread (dark) or 0.965 ÷ spread (light). |
| `surface_container*` | The background lifted in steps (0.03, 0.055, 0.085, 0.12); the light assignment lowers instead. |
| `on_background` / `on_surface` | Best text over the background. |
| `surface_variant` | The background lifted by 0.09; `on_surface_variant` is the best text over it. |
| `outline` / `outline_variant` | The text color mixed 55 % / 75 % into the background (dark) or 45 % / 68 % (light). |
| `inverse_surface`, `inverse_on_surface`, `inverse_primary` | The opposite assignment's tone, so an inverted card reads correctly. |
| `shadow`, `scrim` | Black. |

## Base16 companion

| Slot | Derivation |
|---|---|
| `base00` | `background` |
| `base01`, `base02` | Background→text ramp at 10 % / 22 % (dark) or 6 % / 12 % (light) |
| `base03` | `outline` |
| `base04`, `base05`, `base06` | Ramp at 55 %, 72 %, 85 % |
| `base07` | `on_background` |
| `base08` | `error` |
| `base09` | `error` mixed 45 % with `tertiary` |
| `base0A` | `tertiary` mixed 35 % with `error`, lifted 6 % |
| `base0B` | `tertiary` |
| `base0C` | `tertiary` mixed 50 % with `primary` |
| `base0D` | `primary` |
| `base0E` | `primary` mixed 45 % with `error` |
| `base0F` | `error` mixed 50 % with `secondary`, nudged 3 % |

`base04` … `base07` is a monotonic background→foreground ramp; `base05` is a grey,
never the foreground itself.
