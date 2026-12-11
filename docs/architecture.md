# Architecture

Wallflux is four crates: a small shared foundation, two domain engines, and a
thin application layer. The engines do not depend on each other.

```text
wallflux-core        configuration, XDG paths, media classification
    ▲         ▲
    │         │
wallflux-    wallflux-
wallpaper    colors        (no edge between the two)
    ▲         ▲
    └────┬────┘
      wallflux          application layer: CLI, color pipeline glue, daemon

binaries: wallflux (CLI)  wallfluxd (daemon)
```

| Crate | Responsibility |
|---|---|
| `wallflux-core` | The `config.toml` structures, XDG locations (config, cache, the user template directory, the system template directories, the palette JSON), the palette cache/state paths, and `MediaKind` (image / GIF / video). No engine logic. |
| `wallflux-wallpaper` | Per-monitor and per-workspace assignments, still-image decoding and cover-fit, transition blending, animated playback through an external player, the Hyprland workspace watcher, and presentation behind `SurfaceBackend` (live layer-shell, or `NullBackend` when there is no compositor). |
| `wallflux-colors` | Color extraction from an image/GIF/video first frame, palette generation (dark + light assignments, 16-slot base16 companion), the JSON palette document, the content-addressed palette cache, and the template engine: compile, render, write, hooks, plus the user/system template catalog (`seed`, `restore`, fallback). |
| `wallflux` | The application layer. It owns the workflow (wallpaper → palette → JSON → templates), the JSON-RPC daemon, the durable state file and the CLI. It is the only crate that links both engines. |

## The two engines

**Wallpaper engine.** It answers one question: *which image is on screen on this
output, and what does it look like*. Assignments live in one TOML file per
monitor under the wallpapers directory. Painting happens on the thread that
created the Wayland surfaces (paints from other threads never reach the screen),
so the application layer queues every paint to that thread. Two post-switch
re-asserts, spaced by a settle period, correct a frame the compositor's own
workspace animation replaced with its pre-switch snapshot; they repaint with a
cut and only when the monitor is not already showing the target.

**Color engine.** It answers two questions with no desktop knowledge at all:
*what colors does this image imply*, and *what text files should be written for
those colors*. Extraction samples a downscaled first frame, buckets pixels by
5-bit RGB and scores each bucket by population × saturation × mid-lightness
preference. Palette generation derives both assignments and the base16
companion. Template rendering compiles every configured template into one
MiniJinja environment (so `{% include %}` works between entries), renders it
against the palette context, writes the destination only when the bytes changed,
and runs the entry's hooks when they did.

A `Palette` is a plain value. It is serialized to
`~/.cache/wallflux/palette.json` — the same document templates render against —
and can be read back with `Palette::from_json`, so templates can be regenerated
without reading the image again.

## The application layer

The workflow is three straight-line steps:

```text
wallpaper engine: paint the image, report the path to sample
color engine:     generate a palette, export palette.json, render templates
daemon:           publish events, persist the outcome
```

Palette generation, JSON export, template rendering and configuration reads do
not need the daemon: `wallflux palette generate`, `wallflux palette render`,
`wallflux template render|list|init|restore` and `wallflux config get` run in the
caller's process. The daemon exists for what a one-shot process cannot do:
own the layer-shell surfaces, drive animated wallpapers, and follow workspace
switches so the visible workspace's colors are the ones published.

Inside the daemon, one worker thread owns the wallpaper→palette→templates chain
and the paint thread. Concurrent `wallpaper.set` calls coalesce: the worker
drains the queue, applies the newest request and answers every waiter, so a slow
palette render never blocks the IPC accept loop.

## Daemon lifecycle

`wallflux daemon run` starts it in the background: the CLI spawns `wallfluxd`
with `--foreground` and a one-line readiness pipe, then exits with the child's
real startup outcome. Invalid configuration, an unreadable state file and a
socket owned by another daemon all reach the caller's exit code and stderr, so
`wallflux daemon run && wallflux status` cannot race. `--foreground` stays
attached for systemd. The daemon has no commands of its own; the CLI is the
interface.

Shutdown is ordered: `daemon.quit` is answered first, then the daemon publishes
`engine.status_changed{daemon,stopping}`, stops external players (children of
the daemon), unlinks the socket and returns from the accept loop.
SIGTERM/SIGINT take the same path; no worker thread calls `process::exit`.

## Failure model

- A wallpaper failure aborts the chain: nothing is written.
- A palette failure keeps the wallpaper: `pipeline.failed{stage:"color"}`.
- A template failure keeps the palette JSON and the other templates: the render
  component reports which entries failed
  (`pipeline.failed{stage:"theme"}`).
- A failing or timed-out hook is reported, never fatal: it is a user side effect
  (reload a bar), not part of producing the theme.
- Every chain gets a monotonic `seq`, persisted with the last summary and carried
  by every event, so clients can order notifications across a restart.
