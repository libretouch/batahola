# Plan 5 — Minimal HTTP control surface

**Crate:** `plugins/control-http` (yours alone; do not edit other crates)

A small web backend for driving the daemon from a phone on the LAN. This is how
the MVP's source switching gets exercised by hand.

## It is a pure Control1 client

Unlike the source plugins, this does **not** register with the daemon and does
not implement `SourceHandler` — it publishes no sources, so there is nothing to
register. It is a `batahola_ipc::proxy::ControlProxy` client with an HTTP server
in front. Do not depend on `batahola-plugin`; it would buy you nothing here.

It still runs as `batahola-plugin@control_http.service`, hence the binary name
`batahola-plugin-control_http` already set in `Cargo.toml`.

## Connecting

`$BATAHOLA_BUS_ADDRESS` if set, else the session bus — mirror what
`crates/batahola-cli/src/main.rs` already does.

The daemon may not be up yet, and may restart under you. Do not exit: retry the
connection with backoff, and serve `503` from the API while disconnected rather
than crashing or hanging. A control surface that dies because the daemon
restarted is worse than useless on an appliance.

## API

JSON throughout. `axum` 0.8 is already a dependency.

| Method | Path | Behaviour |
|---|---|---|
| `GET` | `/api/status` | status, active source, track, volume, muted |
| `GET` | `/api/sources` | array of `{id, display_name, active}` |
| `POST` | `/api/sources/{id}/activate` | `ControlProxy::activate_source` |
| `POST` | `/api/play` \| `/pause` \| `/stop` \| `/next` \| `/previous` | transport |
| `PUT` | `/api/volume` | body `{"percent": 0-100}` |
| `PUT` | `/api/muted` | body `{"muted": true}` |
| `GET` | `/` | the web UI |

Added after this plan was executed, when `Control1` gained catalogue verbs —
`/api/sources` entries also carry `browsable` and `searchable`:

| Method | Path | Behaviour |
|---|---|---|
| `GET` | `/api/sources/{id}/browse?path=` | `ControlProxy::browse`; empty path is the root |
| `GET` | `/api/sources/{id}/search?q=&limit=` | `ControlProxy::search`; `limit` defaults to 50, capped at 500 |
| `POST` | `/api/sources/{id}/play` | body `{"item": "…"}` → `activate_source_item` |

Browse and search name the source in the path rather than acting on the active
one, and never activate it: choosing a station while something else plays is
the normal case. Only `/play` switches sources.

`/api/status` shape — decode metadata with `batahola_ipc::metadata::decode`:

```json
{
  "status": "playing",
  "active_source": "bt_AA_BB_CC_DD_EE_FF",
  "track": { "title": "...", "artist": "...", "album": "...",
             "duration_ms": 218500, "live": false },
  "volume_percent": 55,
  "muted": false
}
```

Map the `Status` u8 the same way `batahola-cli` does (0 stopped, 1 playing,
2 paused, 3 buffering). `active_source` is `null` when the daemon reports an
empty string. `duration_ms` is `null` for a live stream, and `live` is then
`true` — the UI needs that to hide a meaningless seek bar.

**Error mapping:** a `zbus` error from the daemon becomes `502`, a genuinely
unknown source `404`, a malformed body `400`, no daemon connection `503`.
Do not return `200` with an error in the body.

Reject a volume outside `0..=100` with `400` rather than clamping — a client
sending 150 has a bug, and silently accepting it hides it.

## Web UI

One self-contained `GET /` returning HTML with inline CSS and JS. No CDN, no
build step, no `tower-http` static serving. Embed with `include_str!` so it is
editable as a real file.

It needs to show, and be usable one-handed on a phone:

- current status and track
- a list of sources with the active one marked, each tappable to activate —
  **this is the control the MVP exists to exercise**, so make it the most
  prominent thing on the page
- play / pause / next / previous
- a volume slider
- poll `/api/status` every second; do not add WebSockets for the MVP

Keep it plain and legible. It is a diagnostic tool for a device with no screen,
not a product surface.

## Settings

Command-line flags via `clap`, with env fallbacks, rather than a settings file
— this plugin has two knobs and no need for TOML:

```
--listen <ADDR>   default 0.0.0.0:8080   (env BATAHOLA_HTTP_LISTEN)
--bus <ADDR>      default $BATAHOLA_BUS_ADDRESS, else session bus
--log <FILTER>    default info           (env BATAHOLA_LOG)
```

`clap` is a workspace dependency; add it to your `Cargo.toml` with
`{ workspace = true }`.

Binding `0.0.0.0` is deliberate — the point is reaching it from a phone — but
note in your report that there is no authentication, so it belongs on a trusted
network only.

## Testing

No bus, no network. Structure the code so the D-Bus calls sit behind a small
trait or function set, and test the pure parts:

- the `Status` u8 → string mapping, including an unknown value.
- `TrackMetadata` → the JSON shape: full track; empty metadata; a live stream
  producing `duration_ms: null` and `live: true`.
- volume conversion both ways, and that 0 and 100 are accepted while -1 and 101
  are rejected.
- `active_source: ""` → `null`.
- error → HTTP status mapping.

Handler tests against an in-memory fake of the control interface are welcome if
they do not require a real bus, but do not contort the design to get them.

## Done when

`cargo test -p batahola-plugin-control-http` passes, clippy is clean, the
binary starts and serves `/` with no daemon running (API returning `503`), and
serves live data once the daemon is up.
