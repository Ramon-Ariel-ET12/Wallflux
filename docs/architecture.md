# Architecture

Original design. Eight crates; dependencies point one way (nothing depends on
the binaries). The actual workspace edges are:

```text
wallflux (wf_cli) ──▶ wf_ipc, wf_config
wallfluxd (wf_daemon) ──▶ wf_config, wf_state, wf_ipc,
                          wf_wallpaper, wf_color, wf_theme
wf_theme ──▶ wf_color          (the only lib-to-lib edge)
wf_config, wf_state, wf_ipc, wf_wallpaper, wf_color ──▶ (no workspace deps)
```

## Crate responsibilities

- **wf_config** — `WallfluxConfig`: unified TOML plus `$WALLFLUX_*` env
  overrides. Engine-native configs (if any) stay authoritative for keys
  Wallflux does not set; `effective_view()` reports value + origin per key.
- **wf_state** — `AppliedState`: what is applied *now* (wallpapers per
  monitor, variant, last pipeline summary). Atomic JSON. The worker persists
  every chain; readers load from disk (no stale in-memory copies).
- **wf_ipc** — transport only: newline-delimited JSON-RPC 2.0, typed method
  names, `EventHub` fan-out, `Server`/`Client`. Knows nothing about engines.
- **wf_wallpaper** — assignments (`<dir>/<monitor>.toml`), still decode +
  cover-fit, preloading, slide/fade/cut blending, `mpvpaper` player driver with
  a `Player` trait, poster cache keyed by path+size+mtime, `SurfaceBackend`
  trait with `NullBackend` (records frames; `available()==false`) and the
  `live` layer-shell backend (SHM, one background surface per output).
  `Engine` owns assignments + caches + presentation; `apply_current()`
  repaints the active workspace mapping.
- **wf_color** — `generate()`: acquire source (image sample or explicit
  color) → `build_schemes` (36 roles × dark/light) → `build_base16` (16
  slots × dark/light) → content-addressed cache → `GeneratedPalette`.
  `template` renders MiniJinja templates with a JSON context
  (`colors.<role>.{light,dark,default}.<format>`, same for `base16`) plus
  color filters (`lighten/darken/mix/text_on`). `wf_theme` reuses that context
  and those filters, so a theme template and `palette.render` see one vocabulary.
- **wf_theme** — renders the `[templates.<name>]` entries of the configuration
  and nothing else: there is no built-in template, destination or tool name in
  the crate (users declare every output). An entry is `input_path` →
  `output_path` plus optional actions
  (`in_place`, `kdeglobals`, `zellij_select`); `render::prepare()` resolves them,
  `render_named()` audits placeholders, writes are content-compared (a repeat
  apply touches nothing), `pre_hook`/`post_hook` run through the `Runner` trait
  (`RealRunner` with a 10 s timeout / `RecordingRunner`), and `Applier` installs
  into toolkit locations with a per-component `ApplyReport`.
- **wf_daemon** — `Pipeline` (single worker thread + coalescing queue),
  `Daemon` (IPC `Handler`), `watch` (Hyprland socket2 follower: it parses the
  event line into monitor+workspace so a switch needs no `hyprctl` call),
  signals (TERM/INT graceful, HUP reload). Degraded by design: no compositor
  ⇒ presentation unavailable, everything else works.
- **wf_cli** — clap tree, human + `--json` output, exit codes
  0 ok / 1 engine error / 2 usage / 3 unreachable.

## Daemon lifecycle

`wallfluxd run` starts in the background: the parent spawns the daemon with
`--foreground` and a one-line readiness pipe, then exits with the child's real
startup outcome. Errors (invalid config, unreadable state, socket already owned,
bind failure) reach the caller's exit code and stderr, and
`wallfluxd run && wallflux status` cannot race. `--foreground` stays attached for
systemd and debugging. Startup failures use exit 1, usage errors exit 2, a
signal/`daemon.quit` shutdown exits 0.

Shutdown is ordered: `daemon.quit` is answered first, then the daemon publishes
`engine.status_changed{daemon,stopping}`, stops external players (children of the
daemon), unlinks the socket and returns from the accept loop. SIGTERM/SIGINT take
the same path; no worker thread calls `process::exit`.

## Threading and failure model

- IPC: one thread per connection; requests answered in order per connection.
- Pipeline: one worker; concurrent `wallpaper.set` calls queue and the worker
  applies only the newest, replying to every waiter with that outcome.
- Stage budgets (15 s palette, 30 s theme) are checked between stages; the
  worker never blocks the accept loop.
- Failures: wallpaper failure aborts the chain; palette failure keeps the
  wallpaper (`pipeline.failed{stage:color}`); theme failure keeps the palette
  and reports `partial:true` plus per-component results. No rollbacks.
- Every chain gets a monotonic `seq`, persisted with the summary; events carry
  it so clients can order notifications (also across a restart).
- Compositor events: an event that names its monitor (`focusedmon`,
  `moveworkspace`) is attributed directly; a bare `workspace>>N` (or a
  create/destroy on a multi-output setup) is resolved by one `hyprctl monitors`
  query. A batch can describe several outputs and is applied per monitor.

