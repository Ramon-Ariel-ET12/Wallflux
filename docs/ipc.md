# IPC — JSON-RPC 2.0 over a Unix socket

Only the commands that need the running daemon are served over IPC. Palette
generation, JSON export, template rendering and configuration reads are local
CLI work and have no RPC method.

Socket path: `$XDG_RUNTIME_DIR/wallflux/wallflux.sock`, mode `0600`. Without
`XDG_RUNTIME_DIR` it falls back to `$HOME/.cache/wallflux/wallflux.sock`, then
to `$TMPDIR/wallflux.sock`. A stale socket file is replaced only when no live
daemon answers `ping`.

Transport: UTF-8, **one JSON object per line**, both directions.

- Request: `{"jsonrpc":"2.0","id":1,"method":"status","params":{}}`
  (`params` may be omitted; `id` is echoed).
- Response: `{"jsonrpc":"2.0","id":1,"result":{…}}` or
  `{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"…",
  "data":{"stage":"palette"}}}`.
- Notification (server→client): `{"jsonrpc":"2.0","method":"palette.changed",
  "params":{…}}`. Chain events carry a monotonic `seq`;
  `engine.status_changed` does not.

Error codes: `-32700` parse, `-32601` unknown method, `-32602` bad params,
`-32000` engine failure (`data.stage` is `wallpaper` or `theme`; a failed color
stage is reported through the `pipeline.failed` event with `stage:"color"`).

## Methods

| Method | Params | Result |
|---|---|---|
| `wallpaper.set` | `{path, monitor?, workspace?="1", wallpaper_only?, only_if_missing?}` | `{applied:[{monitor,workspace}], skipped?:[{monitor,workspace,reason}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.get` | `{monitor?, workspace?}` | `{entries:[{monitor,workspace,path}]}` |
| `wallpaper.list` | — | `{monitors:[{name,workspaces:{ws:path}}], known_monitors:[…]}` |
| `wallpaper.transition` | `{name?}` | `{transition}`; an unknown name is `-32602` |
| `wallpaper.preview` | `{monitor?, path}` | `{ok}` (not persisted) |
| `wallpaper.preview_clear` | `{monitor?}` | `{ok}` (restores the assignment) |
| `theme.get` | — | `{variant, override, variant_mode}` |
| `theme.set` | `{variant: "dark"\|"light"\|"auto"}` | `{variant, applied, resolved, override}` |
| `status` | — | `{version, state, uptime_s, degraded, animated_supported, player, engines{…}, last_pipeline{…}}` |
| `cache.info` | — | `{palette{entries,bytes}, posters{…}, palette_json{path,bytes}, state_bytes}` |
| `cache.clear` | `{scope: "palette"\|"posters"\|"all"}` | `{removed}` |
| `daemon.reload` | — | `{ok}` |
| `daemon.quit` | — | `{ok}` (reply first, then shutdown) |
| `events.subscribe` | `{events?:[…]}` (empty = all) | `{subscribed:true}`, then notifications |
| `ping` | — | `{pong:true}` |

`wallpaper.set` with `wallpaper_only` paints and assigns without generating a
palette or rendering templates, and publishes no `palette.changed` /
`theme.changed`. With `only_if_missing` it is a no-op for a workspace that
already has an assignment (and says so in `skipped`).

## Events

| Event | Params |
|---|---|
| `wallpaper.changed` | `{monitor,workspace,path,seq}` |
| `palette.changed` | `{mode,from_cache,seq}` |
| `theme.changed` | `{variant,partial,seq}` |
| `engine.status_changed` | `{engine,status}` |
| `pipeline.failed` | `{stage,detail,seq}` |

A full chain emits `wallpaper.changed`, then `palette.changed`, then
`theme.changed` (`partial:true` when a template failed). `engine.status_changed`
reports real transitions: `{daemon, ready}` after the socket is bound,
`{daemon, reloaded}` after a successful reload, `{daemon, stopping}` once before
exit, and `{wallpaper, ready|degraded}` when compositor availability changes.

## Example

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"status","params":{}}' \
  | socat - "UNIX-CONNECT:$XDG_RUNTIME_DIR/wallflux/wallflux.sock"
```
