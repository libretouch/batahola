# Plan 1 — Daemon bus service

**Crate:** `crates/batahola-daemon` (yours alone; do not edit other crates)

Export `org.batahola.Daemon1` and `org.batahola.Control1`, wire them to the
existing `Registry` and `AudioBackend`, and drive crossfades. The routing
policy is already written and tested in `src/registry.rs` — you are giving it a
bus and hands, not re-deciding anything.

## What exists

- `src/registry.rs` — `Registry`, `Routing::{Grant, Deny}`, `Grant { source,
  cause, mix, stop, crossfade, changed }`. Fully tested; treat as correct.
  Remove the `#[allow(dead_code)]` on the module in `main.rs` once it is used.
- `src/config.rs` — `DaemonConfig::load_with_dropins`, already wired in `main`.
- `batahola_audio::{AudioBackend, NodeId, StreamHandle, Crossfade, CrossfadeConfig}`.
- `batahola_ipc::proxy::SourceProxy` for calling into plugins.
- `main.rs::run(backend, registry)` — currently returns an error. This is where
  you start.

## Files to create

- `src/service.rs` — the two zbus interfaces.
- `src/state.rs` — shared state and the operations both interfaces call.
- `src/fade.rs` — the crossfade driver.

## `Daemon1` (called by plugins)

Match `batahola_ipc::proxy::DaemonProxy` exactly:

| Method | Behaviour |
|---|---|
| `Register(plugin_id, version, role, sources) -> RegistrationReply` | Reject an invalid `PluginId` and a protocol **major** mismatch (`fdo::Error::NotSupported`). Add the plugin, set its sources. Reply with `PROTOCOL_VERSION`, `backend.sink_rate()`, and an empty `target_node`. |
| `Unregister(plugin_id)` | Remove plugin; stop and unlink anything it owned. |
| `UpdateSources(plugin_id, sources)` | `Registry::set_sources`. Emit `SourcesChanged`. |
| `AnnounceNode(plugin_id, source_id, node_id)` | Record the node. If that source is currently active, attach and fade it in. |
| `AnnounceNodeMatch(plugin_id, source_id, props)` | Hand the match to the backend to resolve (plan 2 provides this — see "If the backend cannot resolve matches" below). Then as `AnnounceNode`. |
| `ReportMetadata(plugin_id, source_id, metadata)` | Store; if active, emit `PropertiesChanged` for `Metadata`. |
| `ReportStatus(plugin_id, source_id, status)` | Update status for a `REMOTE_DRIVEN` source; emit `PropertiesChanged`. |
| `RequestActivation(plugin_id, source_id) -> bool` | `Registry::activate_by_plugin`, then carry out the grant. Return whether it was granted. |

## `Control1` (called by control surfaces)

Match `ControlProxy`: `Play`, `Pause`, `Stop`, `Next`, `Previous`,
`Seek(position_us)`, `ActivateSource(source_id)`, `ListSources()`; properties
`Volume` (f64, r/w), `Muted` (bool, r/w), `Status` (u8), `ActiveSource`
(String), `Metadata` (a{sv}); signals `SourcesChanged`, `PositionChanged`.

- Transport methods forward to the active source's `SourceProxy`. With no
  active source, `Play` is a no-op rather than an error.
- `ActivateSource` → `Registry::activate_by_user` → carry out the grant.
- `Volume` applies via `backend.set_master_volume`, *unless* the active source
  advertises `OWN_VOLUME`, in which case forward to `SourceProxy::set_volume`.
- Emit `PropertiesChanged` whenever these change. Position is a signal, not a
  property, deliberately — do not make it one.

## Carrying out a grant

This is the core of the work. Given `Grant { source, cause, stop, crossfade, changed }`:

1. For each id in `stop`: begin a fade-out over `crossfade`; when it completes,
   call `SourceProxy::deactivate`, then `backend.detach`.
2. If `changed`: call `SourceProxy::activate(source_id, cause.as_u8())`. The
   plugin will call back with `AnnounceNode`/`AnnounceNodeMatch`; attach and
   fade in when it does.
3. If `grant.should_request_playback()`: call `SourceProxy::play` **after**
   activate. This is what makes a button press resume the phone.
4. Update the published state and emit `PropertiesChanged`.

Fade-out and fade-in overlap — that is the point of a crossfade. Do not
serialise them.

### The deadlock you must avoid

The daemon calls into a plugin (`Source1.Activate`) and the plugin calls back
into the daemon (`Daemon1.AnnounceNode`) while that call is outstanding.

**Never hold the registry or backend lock across an outbound D-Bus call.** Take
the lock, compute the decision, drop it, then make the call. Use
`tokio::sync::Mutex` and keep guards in the tightest possible scope — bind them
in a block rather than letting them live to the end of a function. If you
deadlock during integration, this is why.

## Crossfade driver (`src/fade.rs`)

A tokio task ticking every 10 ms. For each in-flight ramp, compute elapsed,
call `Crossfade::gains` / `fade_in` / `fade_out`, and push the value through
`backend.set_node_gain`. Drop the ramp when `is_complete`, running any
completion action (deactivate + detach).

An instant crossfade (`duration_ms = 0`) must apply its endpoint immediately
rather than waiting a tick.

## Plugin liveness

Subscribe to `NameOwnerChanged` on the bus. When a plugin's well-known name
loses its owner, treat it as `Unregister`: a plugin that crashed cannot tell
you it is gone, and its source must not keep holding the audio path. The
registry already drops the active source when its entry disappears.

## If the backend cannot resolve matches

Plan 2 owns the PipeWire side and may not land a match-resolution API in time.
Do not add a method to the `AudioBackend` trait — that would break plan 2's
compile. Instead: keep the announced property maps in your own state, log them,
and treat the source as having no node yet. Note it in your report.

## Testing

Unit-test what does not need a bus:

- grant execution: what gets stopped, activated, attached, and whether a play
  command is issued — against a fake backend implementing `AudioBackend`.
- the fade driver's gain sequence over simulated time, including the instant
  case and the overlap of two ramps.
- protocol-version rejection and invalid plugin ids.
- volume routing: graph vs `OWN_VOLUME` forwarding.

`batahola_audio::NullBackend` is available and already applies the real
resampling policy.

## Done when

`cargo test -p batahola-daemon` passes, clippy is clean, and the daemon starts
against a session bus, accepts a registration, and answers
`cargo run -p batahola-cli -- status`.
