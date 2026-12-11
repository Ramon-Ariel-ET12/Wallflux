# Installation

## Arch Linux

Two AUR packages build from this repository; pick one:

| Package | What it installs |
|---|---|
| `wallflux-bin` | prebuilt binaries from the release (no Rust needed) |
| `wallflux-git` | builds the latest `master` with cargo |

Both provide and conflict with `wallflux`. Either one installs:

| Path | Content |
|---|---|
| `/usr/bin/wallflux`, `/usr/bin/wallfluxd` | CLI and daemon |
| `/usr/lib/systemd/user/wallflux.service` | user unit (installed, **not** enabled) |
| `/usr/share/wallflux/templates/` | the default template examples |
| `/usr/share/doc/wallflux/config.toml.example` | commented reference, never copied over your config |
| `/usr/share/doc/wallflux/`, `/usr/share/licenses/wallflux/` | docs and MIT license |

Optional dependencies: `mpvpaper` (animated wallpapers), `ffmpeg` (a video's
first frame for the palette), `hyprland` (workspace-aware repaints). A missing
tool only disables that step; it is reported, never fatal.

The package owns `/usr/bin`. If you previously symlinked a development build into
`~/.local/bin` (`ln -s ~/Projects/Wallflux/target/release/wallflux{,d} …`),
remove those links: `~/.local/bin` comes first in `PATH`, so they silently shadow
the package and pin your session to whatever is in `target/release`.

Removing the package leaves everything Wallflux wrote into your home directory in
place (`palette.json`, the assignment files, the rendered templates and your
template copies) — delete `~/.config/wallflux/` and `~/.cache/wallflux/`
yourself if you want them gone.

### Building the package locally

`packaging/release.sh` produces the prebuilt tarball that `wallflux-bin` consumes
and refreshes both checksums files; the tag must exist first. CI runs `makepkg`
for both packages on every push.

## From source

Requirements: Rust **1.88+**. No system Wayland library is linked: `wayland-client`
uses its pure-Rust backend, so the `live` feature needs only libc/libgcc at
runtime.

```bash
cargo build --workspace                     # both binaries, degraded-capable
cargo build -p wallflux --features live     # + live layer-shell backend
cargo test --workspace --all-features       # also compiles the live backend
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Run the development build from the checkout rather than putting it on `PATH`:

```bash
./target/release/wallflux daemon run
./target/release/wallflux set ~/walls/hero.jpg
```

`wallflux daemon run` starts the daemon binary that sits next to the CLI, so the
two always come from the same build. For an unpackaged install of the template
data, `WALLFLUX_SYSTEM_TEMPLATES_DIR` points the catalog at any directory;
`/usr/local/share` is already in the default `$XDG_DATA_DIRS`.

## First run

```bash
wallflux template init                     # copy the default templates
$EDITOR ~/.config/wallflux/config.toml     # declare the files you want written
wallflux palette generate ~/walls/hero.jpg # palette + palette.json + templates
wallflux daemon run                        # start the daemon
wallflux status
```

`config.toml` starts empty; `packaging/config.toml.example` is a commented
reference with one `[templates.<name>]` block per desktop technology. Wallflux
does not add entries on its own — a file is written only if you declare it.

## Run the daemon as a user service

```bash
systemctl --user enable --now wallflux.service
systemctl --user status wallflux.service
journalctl --user -u wallflux.service -f
systemctl --user stop wallflux.service
systemctl --user disable wallflux.service
```

The unit is `PartOf=graphical-session.target` and started by it. A compositor
launched from a TTY does not put its environment into the user manager, so either
import it once per session

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

or start the daemon from the compositor's own autostart
(`exec-once = wallflux daemon run`), where those variables are already set.
`wallflux daemon run` returns once the socket is bound; the unit uses
`/usr/bin/wallfluxd --foreground` so systemd can supervise it directly. Run one
or the other, not both: the second instance exits with "another daemon owns …".

A compositor that is not Hyprland still works: assignments, palettes, templates
and the JSON export are unaffected. Workspace-following and the live pixel
backend are Hyprland/wlroots specific.
