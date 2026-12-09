# IPC — JSON-RPC 2.0 over a Unix socket

Socket: `$XDG_RUNTIME_DIR/wallflux/wallflux.sock` (mode `0600`; stale file is
replaced only when no live daemon answers `ping`).

Transport: UTF-8, **one JSON object per line**, both directions.

- Request: `{"jsonrpc":"2.0","id":1,"method":"status","params":{}}`
  (`params` may be omitted; `id` must be echoed).
- Response: `{"jsonrpc":"2.0","id":1,"result":{...}}` or
  `{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"…",
  "data":{"stage":"color"}}}`.
- Notification (server→client): `{"jsonrpc":"2.0","method":"wallpaper.changed",
  "params":{…}}` with a monotonic `seq` in `params`.

Error codes: `-32700` parse, `-32601` unknown method, `-32602` bad params,
`-32000` engine failure (with `data.stage` ∈ wallpaper|color|theme).

## Methods

| Method | Params | Result |
|---|---|---|
| `wallpaper.set` | `{path, monitor?, workspace?="1", wallpaper_only?, only_if_missing?}` | `{applied:[{monitor,workspace}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.get` | `{monitor?, workspace?}` | `{entries:[{monitor,workspace,path}]}` |
| `wallpaper.list` | — | `{monitors:[{name,workspaces:{ws:path}}], known_monitors:[…]}` |
| `wallpaper.transition` | `{name?}` | `{transition}` (an unknown name is `-32602`, not a result) |
| `wallpaper.preview` | `{monitor, path}` | `{ok}` (not persisted) |
| `wallpaper.preview_clear` | `{monitor?}` | `{ok}` (restores the mapping) |
| `palette.get` | `{mode?}` (`dark`\|`light`, default active) | `{mode, scheme, source_color, colors{role:hex}, base16{slot:hex}, from_cache}` |
| `palette.render` | `{template}` (MiniJinja source) | `{output}` |
| `theme.get` | — | `{variant, override, variant_mode, autostart_theme}` |
| `theme.set` | `{variant: dark\|light\|auto}` | `{variant, applied: bool, resolved, override}` |
| `theme.apply` | — | `{components:[{name,ok,detail}], outputs:[path]}` |
| `template.list` | — | `{templates:[{name,input,destination,pre_hook,post_hook,error}]}` |
| `status` | — | `{version, state, uptime_s, degraded, engines{…}, last_pipeline{…}}` |
| `cache.info` | — | `{palette{entries,bytes}, posters{…}, theme{bytes}, state_bytes}` |
| `cache.clear` | `{scope: palette\|posters\|theme\|all}` | `{removed}` |
| `config.get` | `{key?}` | `{config: {dotted: [value, origin]}}` or `{key,value,origin}`; an unknown key is `-32602` |
| `daemon.reload` | — | `{ok}` |
| `daemon.quit` | — | `{ok}` (reply is written first; then players stop, the socket is unlinked and the process exits 0) |
| `events.subscribe` | `{events?:[…]}` (empty = every event) | `{subscribed:true}`, then notifications on the same connection |
| `ping` | — | `{pong:true}` |

## Events

`wallpaper.changed{monitor,workspace,path,seq}`,
`palette.changed{mode,from_cache,seq}`,
`theme.changed{variant,partial,seq}`,
`engine.status_changed{engine,status}`,
`pipeline.failed{stage,detail,seq}`.

`engine.status_changed` reports real transitions, not only shutdown:

- `{engine:"daemon", status:"ready"}` after the socket is bound (a client that
  subscribes later misses it; `status` is the authoritative snapshot),
- `{engine:"daemon", status:"reloaded"}` after a successful `daemon.reload`,
- `{engine:"daemon", status:"stopping"}` once, before the process exits,
- `{engine:"wallpaper", status:"ready"|"degraded"}` when compositor availability
  changes (reload or a paint that discovers the backend is gone).

## Status fields the shell can rely on

`status` (and `wallflux status --json`) reports:

- `state` — `"running"` or `"stopping"`.
- `degraded` — true when no compositor accepted a layer surface (no pixels).
- `animated_supported` — true only when an external player (`mpvpaper`) is
  installed. Video wallpapers (gif/mp4/webm/mkv/mov) fail with "player missing"
  otherwise, so a grid can hide those entries instead of offering a broken item.
- `player` — the player's name, or null.
- `last_pipeline.*` — per-stage ok/detail/elapsed for the last chain.
- `engines.{wallpaper,color,theme}` — `"ready"`, `"failed"` (the last chain
  finished with an error), or `"degraded (no compositor)"` for wallpaper. They
  are derived from the last chain and the backend, never hard-coded.

`palette get`, `theme get` and a variant flip work after a daemon restart: the
daemon regenerates the palette for the currently assigned wallpaper at startup
(cache-backed, a few milliseconds) instead of answering "no palette generated
yet".

### Variant ownership

`theme.set` with `dark` or `light` is an **explicit, persistent** choice: it is
stored as `variant_override` in the state file and takes precedence over
`[palette] mode` on every later wallpaper change, reload and daemon restart.
`theme.set` with `auto` clears the override and returns to the configured mode
(and to the shell/config owner of `gsettings color-scheme`). `theme.get` reports
`override: null` while automatic.

### `wallpaper.set`

```json
{"path": "/wall.jpg", "monitor": "HDMI-A-1", "workspace": "3",
 "wallpaper_only": false, "only_if_missing": false}
```

- `wallpaper_only: true` assigns and paints but **skips the palette and theme**.
  Seeding uses it: filling ten workspaces must not rewrite the theme ten times.
  The result then reports `palette: false, theme: false` (nothing was applied).
- `only_if_missing: true` makes the call a no-op for a workspace that already has
  an assignment (`{"applied": [], "skipped": [...]}`). Seeding must pass it. The
  `wallpaper.changed` notification still carries the existing `path` and a `seq`.

### Workspace switches

The daemon watches the compositor and repaints the active workspace's wallpaper
with the configured transition; it then applies that wallpaper's palette and
theme itself (cache-backed, a few milliseconds). Two later re-asserts (250 ms
apart) repaint with `Effect::Cut` if the compositor replaced the frame during its
own workspace animation. A client reacting to the same
switch by calling `wallpaper.set` for the visible wallpaper is memoised as
already done, so it neither repaints (a second transition) nor rewrites the
theme.
