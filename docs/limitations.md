# Limitations

What Wallflux does not claim, and where the verification stopped. Nothing here is
a plan; it is the current boundary.

## Compositor and playback

- **Live pixels need Hyprland (or a wlroots compositor with
  `zwlr_layer_shell_v1`).** The `live` feature is enabled by the packaged build.
  Without it (or without a compositor) the daemon runs degraded: assignments,
  palettes, the JSON export and templates all work, but nothing reaches the
  screen. `wallflux status` reports `degraded` and the wallpaper backend.
- **Workspace-following is Hyprland-specific.** The watcher reads
  `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` and parses
  `focusedmon`/`workspace`/`moveworkspace`/`monitor*`/`createworkspace` events.
  On another compositor, assign per monitor/workspace explicitly (`wallflux set`)
  and they stay applied; only automatic switching on workspace changes is lost.
- **Animated wallpapers need `mpvpaper`.** Wallflux does not decode video itself:
  it hands the file to the player, one instance per monitor, and bridges the
  switch with a poster frame. Without `mpvpaper`, an animated assignment is an
  error reported by the wallpaper engine (still wallpapers are unaffected).
- **A video's first frame needs `ffmpeg`.** For the palette only. Without it, a
  video's colors cannot be extracted (the error names `ffmpeg`); GIFs are decoded
  internally and need nothing.

## Color and themes

- **The palette is Wallflux's own Material-style construction**, not a
  byte-for-byte reproduction of Material You or of any other tool. Roles,
  ranges and the base16 mapping are documented in
  [palette-mapping.md](palette-mapping.md).
- **Wallflux writes files; it does not reload applications.** A `post_hook` is
  how a bar, terminal or compositor is told to re-read its colors. Which file a
  program reads, and whether it needs a reload signal, is up to the entry you
  write.
- **Icon and cursor themes are not generated.** A cursor or icon theme is
  artwork, not a palette; the shipped `cursor.theme`/`index.theme` examples only
  record the palette colors as metadata.
- **The light/dark system preference is not written.** Wallflux used to call
  `gsettings`; that integration is gone with the other desktop-specific code.
  Write the preference yourself with a template, or let the session's own
  tooling do it (the `theme set` override only governs which assignment Wallflux
  publishes).

## Concurrency and multiple writers

- **One palette is published at a time inside the daemon.** The worker, the
  startup pass and `theme set` serialise on a publish lock, so `palette.json`,
  the rendered files and the daemon's in-memory palette cannot describe
  different wallpapers.
- **The CLI can write while the daemon runs.** `wallflux palette generate` and
  `wallflux template render` write `palette.json` and the template outputs from
  the caller's process; the daemon's lock cannot cover a second process. The two
  would overwrite each other with the last writer's palette (and may run a hook
  twice). Use one or the other when a chain is in flight.
- **A slow hook delays the next chain.** Publishing is serialised, so a
  `post_hook` that runs to its 10 s timeout also delays a concurrent
  `wallpaper.set`/`theme.set`; the CLI's 60 s reply timeout is the point where it
  reports a transport error even though the daemon is still working.
- **Shutdown stops the paint thread first.** A `daemon.quit`/SIGTERM sets a stop
  flag, waits up to 1.5 s for a running paint, then stops external players; a
  paint that was blocked in a hook is skipped, so no player is orphaned. The
  startup chain runs after the socket is live, so a slow first decode or hook
  never turns into a failed `wallflux daemon run`.

## Verified

- The full test suite (`cargo test --workspace --all-features`) is hermetic: temp
  HOME/XDG roots, a stub `PATH`, a fake compositor socket. It covers extraction,
  palettes, the JSON round-trip, template rendering and errors, hooks and
  timeouts, the lookup precedence (`explicit` → `user` → `system`), seeding,
  restore, the daemon chain, restarts, the variant override, workspace
  attribution and the CLI's local commands.
- Every shipped template is rendered in CI against a real palette
  (`crates/wallflux-colors/tests/shipped_templates.rs`), so a typo in the default
  set cannot ship.
- Live behaviour of the layer-shell backend (actual pixels) cannot be covered by
  the test suite: it needs a running compositor. It was verified manually on
  Hyprland (painting, transitions, per-workspace switching, video playback
  through `mpvpaper`).
