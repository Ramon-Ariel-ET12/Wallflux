# Optional desktop integrations

Wallflux has no required runtime dependencies beyond libc and libgcc_s
(Rust's unwind runtime; `libgcc` on Arch). Every integration
below is optional and **best-effort**: when the tool is missing, the daemon logs
or reports the affected stage and keeps everything else working. They are
listed in the package's `optdepends` so the choice is visible in
`pacman -Qi wallflux`, but the daemon never requires any of them.

| Integration | Needed for | Without it |
|---|---|---|
| a wlroots compositor with `wlr-layer-shell` | painting the wallpaper | daemon runs degraded (`wallflux status` → `degraded: true`); assignments, palette and theme still work |
| Hyprland | workspace-aware repaints, `hyprctl` cursor/reload | works on any wlroots compositor; repaints only on explicit `set` |
| `zellij` | theme output (`~/.config/zellij/themes/wallflux.kdl`) | the component is skipped when there is no zellij config directory |
| `glib2` (`gsettings`) | flipping light/dark for GTK apps | theme files are still written; the variant stage reports not-ok |
| `libnotify` (`notify-send`) | one critical toast listing the components that failed (nothing on success) | silently skipped |
| `mpvpaper` | animated wallpapers (gif/mp4/webm/mkv/mov) | still images only; `wallflux status --json` reports `animated_supported: false`, which a shell can use to hide video entries |
| a bar that watches a palette file (quickshell, ...) | bar colours following the wallpaper | the file is still written wherever its `[templates.<name>]` entry points |

## Install on Arch

`packaging/aur/PKGBUILD` builds both binaries (`wallflux`, `wallfluxd`) with the
`live` feature enabled and from the vendored crates (`--offline`), so no extra
steps and no network are needed during the build:

```bash
cd packaging/aur
makepkg -Ccf
sudo pacman -U ./wallflux-*.pkg.tar.zst
```

The optional integrations are `optdepends`, not `depends`: install the ones your
desktop uses and the daemon picks them up at the next apply.

### Run it as a user service

The package installs the unit but does not enable or start it.

```bash
systemctl --user enable --now wallflux.service   # start now and at session start
systemctl --user status wallflux.service
journalctl --user -u wallflux.service -f
systemctl --user stop wallflux.service
systemctl --user disable wallflux.service
```

The unit passes `WAYLAND_DISPLAY`, `HYPRLAND_INSTANCE_SIGNATURE` and
`XDG_RUNTIME_DIR` from the user manager (`PassEnvironment`). A compositor
started from a TTY does not put them there, so either import them once per
session:

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

or start the daemon from the compositor's own autostart instead
(`exec-once = wallfluxd run`), where those variables are already set.
