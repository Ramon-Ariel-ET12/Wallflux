# Known limitations (honest list)

- **Pixel presentation needs the `live` feature.** Default builds run
  degraded: every engine works except photons. With `--features live` the
  daemon paints via layer-shell. Painting, per-workspace switching, preview,
  palette generation/caching, theme apply and light/dark switching were verified
  on a live Hyprland session; the remaining environmental gaps are listed under
  "Live-session findings" below.
- **Workspace attribution on multiple outputs costs one `hyprctl` call.** A
  bare `workspace>>N` event carries no monitor, so with more than one output the
  daemon asks the compositor which workspace each monitor shows; with a single
  output the event can only belong to it and no subprocess is spawned. A
  workspace create/destroy is treated the same way (another monitor's active
  workspace can change without its own event). Attribution is never guessed from
  "the last focused monitor" (that repainted the wrong output).
- **Special/scratchpad workspaces are not mapped.** Their ids are not integers,
  so wallflux ignores `activespecial*` and cannot assign a wallpaper to them.
- **No Wayland reconnect after the compositor restarts.** The watcher reconnects
  to the event socket, but the layer-shell connection is not re-established;
  paints become no-ops, `status` reports the wallpaper engine as degraded, and a
  daemon restart is required. The systemd unit restarts the daemon with
  `Restart=on-failure`, but a dead compositor connection is not a process exit.
- **Packaging removal does not undo runtime state.** `pacman -R wallflux` leaves
  the files wallflux wrote (GTK/Qt/KDE themes, shell palette, zellij/Hyprland
  snippets, config/assignments/state under XDG dirs); there is no
  `theme reset/--purge` command yet.
- **Workspace following is event-driven and best-effort.** The daemon reads
  Hyprland `socket2` workspace lines and signals the paint thread immediately
  (no debounce). A switch animates with the configured transition, then the
  paint thread re-asserts the mapping twice (250 ms apart) with `Effect::Cut` to
  correct a frame that lost a race with the compositor's own animation. Rapid
  scripted switches coalesce; explicit `wallpaper.set` always applies.
- **Video/GIF needs `mpvpaper`.** Stills are native; animated items play
  through the external player and bridge via a poster frame. Not installed in
  this environment ⇒ that path is covered by fixtures + the `NullPlayer`, not
  by a live playback test.
- **Qt/KDE mappings are best-effort.** The file shapes are real (qt6ct slot
  lists, KConfig groups, `kdeglobals` merge), but they have not been verified
  against a live Plasma/Qt session. GTK CSS, shell/terminal JSON and CSS vars
  are syntax-exact.
- **No remote images.** `file://` and local paths only; the optional
  fetch-over-network capability was deliberately cut.
- **The legacy per-monitor directory is no longer auto-detected.** Point
  `[wallpaper] dir` (or `$WALLFLUX_WALLPAPER_DIR`) at an existing layout; the
  default is `$XDG_CONFIG_HOME/wallflux/wallpapers`.
- **No prompts on the daemon path.** Source-color selection is deterministic;
  interactive choice does not exist (nothing reads stdin in `wallfluxd`).
- **Single daemon per socket.** A second daemon refuses to bind while the
  first answers `ping`.
- **Stills are PNG and JPEG only.** `image` is built with `default-features =
  false, features = ["png", "jpeg"]`, so webp/bmp/svg fail with "unsupported or
  corrupt image" rather than being silently mis-decoded.
- **`wallflux config import` is not implemented yet** (planned read-only
  translation of foreign per-monitor layouts).
- **Wallflux ships no templates.** Every output is a `[templates.<name>]` entry
  you write, pointing at a file you write; with no entries the palette engine
  still works but nothing on disk changes (`render` reports "no [templates.<name>]
  entries"). A missing or broken template disables only its own output; the
  failure names the file it could not read.
- **Hooks are trusted user commands.** `pre_hook`/`post_hook` run through
  `sh -c` with template keywords expanded, no sandbox, killed after 10 s. There
  is no global hook that runs after every template.

## Live-session findings (verified on Hyprland, one monitor)

Measured on a real session, not just in tests:

- **A workspace repaint can lose a race with the compositor.** Painting during
  the compositor's own `workspacesIn`/`layers` animation (~0.5–1 s on a tuned
  config) can be replaced by its pre-switch snapshot, so the screen can end up
  one switch behind. The daemon therefore re-asserts the mapping twice after the
  switch with `Effect::Cut` (a correction, not a second animation). Verified by
  pixel-averaging screenshots across repeated switches, then re-verified after
  the switch animation was added.
- **An interrupted transition is completed, not left half-blended.** A newer
  paint request cuts a running animation short; the monitor is then marked
  incomplete and the next repaint (the queued event or a re-assert) draws a full
  frame. Without that, a redundant compositor event could leave the screen on a
  partially slid frame while the daemon believed it had finished.
- **All compositor work happens on one thread.** The Wayland event queue is
  driven from the thread that created the surfaces; paints issued from the
  watcher thread never reached the screen. The watcher now only signals the
  paint thread through the pipeline queue.
- **The workspace event socket is `.socket2.sock`** (leading dot), not
  `socket2.sock`; Wallflux tries both.

Two verification gaps remain, both environmental: the screen locked
(hyprlock) partway through the soak, so the last ~15 switches ran against a
lock overlay, and `mpvpaper` is not installed, so animated wallpapers are
covered only by fixtures and the `NullPlayer`.

## Performance (measured)

- Full `wallflux set` (paint + palette + theme): **~250 ms** steady state
  (release build), was ~2.9 s. The slide animation defaults to **200 ms**
  (`[wallpaper] duration_ms`, 50–2000) and now completes on schedule: 12 frames
  at 60 Hz in 192 ms. Causes of the old latency, all fixed:
  1. Every animation frame created a fresh SHM pool/buffer and destroyed the
     previous one *before* the compositor presented it, so no frame callback
     ever arrived and each frame waited its full 120 ms timeout. The backend now
     keeps two persistent buffers in one pool and paces on `wl_surface.frame`
     callbacks.
  2. The palette cache was consulted *after* decoding and sampling the image.
     The cache key only needs the file bytes, so a hit now skips decoding
     entirely (~270 ms → ~15 ms).
  3. Animation frames were paced by waiting on `wl_surface.frame` callbacks, so
     every frame serialized "render + upload" behind the next vblank. The engine
     now paces on wall-clock deadlines and the backend only waits (3 ms, with
     fallback) for a slot the compositor has released.
  4. `WallpaperSection` derived `Default`, which yields `duration_ms: 0` and the
     engine clamps that to the 50 ms floor — a config file without the key
     animated at the floor instead of the documented 200 ms. Fixed with a manual
     `Default` impl.
  5. Producing animation frames faster than the compositor presents them is
     counter-productive: at 120 fps a 200 ms slide took ~370 ms because every
     frame blocked ~8 ms for a free slot. The cadence matches the display (60 fps)
     and the frame count is derived from the configured duration.

## Repeated and reloaded applies

- **An identical `set` is free.** Shells repeat themselves (apply a wallpaper,
  then a debounce timer asks for the palette again ~1 s later). The daemon
  memoises the last completed chain for 2.5 s keyed by
  monitor + workspace + path + config fingerprint, so the repeat returns the
  previous report without touching a single file: measured 268 ms → 2 ms.
  A different target, an expired window or a reload all bypass the memo.
- **`wallflux reload` now applies `[theme]` and `[templates]` changes.** Theme
  settings are baked into the applier, so a reload rebuilds it; before, a new
  template entry (or an edited path) kept its startup values until the daemon
  restarted.
- **`reload` no longer reverts a runtime transition.** `wallflux wallpaper
  transition fade` used to be undone by any reload (the file's `[wallpaper]`
  values were re-applied unconditionally). Reload now only re-applies them when
  the file's `transition`/`duration_ms` actually changed.
- **The palette survives a restart.** `prime_palette` regenerates from the
  currently assigned wallpaper at startup (cache-backed), and skips assignments
  whose file is gone so a stale path cannot become the palette.

## Transition cost

`Effect::Fade` used to run four `f64` conversions and a `round()` per pixel —
8M of them per 1080p frame — which pushed a 200 ms fade to ~350 ms (the deadline
pacing skips sleeps, but it cannot skip work). It is now an integer blend, two
packed bytes at a time, and `Effect::Slide` is two slice copies per row instead
of a per-pixel branch. Both run 12 frames in 190–194 ms against a 200 ms target.

## Fast repeated switching

A workspace switch that lands while an animation is still running cancels it
(the engine compares a request counter on every frame) and starts the new
transition from the frame currently on screen. Before this, the second switch
waited for the first animation to finish (~200 ms of visible lag) because jobs
queue behind the paint thread.

The watcher thread also no longer sleeps: it used to wait 250 ms, repaint, wait
500 ms, repaint inside the socket read loop, which delayed reading *later*
events. Post-settle re-asserts are now scheduled by the pipeline worker
(`recv_timeout`), so the reader stays free.

## Workspace switches

Workspace switches animate with the configured effect and slide forward or
backward by workspace order (previous workspace id vs new). A repaint is skipped
when the monitor already shows the target image, so the compositor's burst of
workspace events cannot restart an animation mid-flight; the watcher paints
immediately and the paint thread re-asserts the mapping twice (250 ms apart)
while the compositor finishes its own switch.
- A hand-written byte-swap fast path (RGBA → ARGB8888, 8 bytes at a time)
  shipped with the channel masks transposed and dropped green, painting the
  desktop magenta. Two unit tests now pin the exact byte order.
- Wallpaper upscaling uses **Lanczos3** (downscaling stays bilinear). A
  regression here was real: the resize call ignored the selected filter and
  always used bilinear, which softened a 1199×608 source on a 1920×1080 output
  (measured on-screen gradient energy 8.50 vs 11.10 for a Lanczos reference;
  13.26 after the fix).
- Frame cache is keyed by decoded-image identity, not dimensions, so two
  different wallpapers of the same size can never collide (caught by a test).
