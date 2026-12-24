# MVP implementation plans

> **Historical.** All five workstreams are done, and the protocol has moved on
> since. See [../ARCHITECTURE.md](../ARCHITECTURE.md) for the current design.

**Goal:** exercise Bluetooth playback, aux input, and switching between them,
driven from a minimal HTTP control surface.

## Workstreams

| # | Plan | Crate | Depends on |
|---|---|---|---|
| 1 | [Daemon bus service](01-daemon-bus-service.md) | `batahola-daemon` | — |
| 2 | [PipeWire backend](02-pipewire-backend.md) | `batahola-audio` | — |
| 3 | [Bluetooth plugin](03-bluetooth-plugin.md) | `plugins/bluetooth` | — |
| 4 | [Aux plugin](04-aux-plugin.md) | `plugins/aux` | — |
| 5 | [HTTP control](05-http-control-plugin.md) | `plugins/control-http` | — |

All five are written against interfaces that already exist and are **frozen**
for this round, so they can proceed in parallel. Nothing here needs a change to
`batahola-core`, `batahola-ipc`, or the `AudioBackend` trait. If a workstream
believes it does, that is a design gap — it must stop and report rather than
change a shared file, because four other workstreams are compiling against it.

At runtime 3, 4, and 5 need 1; 3 and 4 need 2 for audio to be audible. That
does not block writing or unit-testing them.

## Frozen interfaces

- `batahola_core` — all types.
- `batahola_ipc` — protocol **1.1**, `proxy::{DaemonProxy, ControlProxy, SourceProxy}`,
  `metadata::{encode, decode}`, `wire::*`, `names::*`.
- `batahola_plugin` — `SourceHandler`, `PluginContext`, `PluginConfig`,
  `SignalGate`, `run()`.

  **`SourceHandler::started(&self, ctx: PluginContext)`** is how a plugin gets
  its handle back into the daemon. It is called once after registration
  succeeds; the other trait methods deliberately take no context, because
  almost everything a plugin pushes — announcing a node, refreshing sources as
  devices appear, reporting metadata — happens on the plugin's own schedule
  from a background task. Store it in a `OnceLock` and spawn your watching
  from there. Do **not** open a second bus connection for outbound calls.
- `batahola_audio::AudioBackend` and the types it names.

Protocol 1.1 added `Daemon1.AnnounceNodeMatch(plugin, source, a{ss})`: a plugin
names its PipeWire node by property match instead of by id, for audio it does
not itself create. Bluetooth and aux both rely on this — BlueZ and the session
manager create those nodes, so the plugin never learns an id.

## Rules for every workstream

1. **Only touch files inside your own crate.** The one exception is adding a
   dependency to your own `Cargo.toml`, preferring `{ workspace = true }`.
2. `unsafe_code = "deny"` workspace-wide. If a C binding genuinely requires
   `unsafe`, scope an `#[allow(unsafe_code)]` as narrowly as possible, justify
   it in a comment, and say so in your report.
3. Clippy must be clean at pedantic level:
   `cargo clippy -p <crate> --all-targets`.
4. **Tests must not need hardware, a bus, or a sound card.** Test the pure
   logic — state machines, parsing, mapping, routing — and keep I/O in thin
   layers you can leave untested. Existing crates show the expected style:
   behavioural test names, and a comment on any test whose point is not
   obvious.
5. Never weaken a test or delete an assertion to make something pass.
6. If you finish and something in your plan turned out to be wrong or
   impossible, say so plainly in your report. A partial workstream with an
   honest account is worth more than one that claims completion.

## Bus layout

Development uses the **session bus** — the SDK and CLI already fall back to it
when `BATAHOLA_BUS_ADDRESS` is unset. Production uses the system bus via the
policy in `packaging/dbus/`.

BlueZ always lives on the **system bus**, so the Bluetooth plugin holds two
connections: one to the system bus for BlueZ, one to the Batahola bus.

## Bringing it up

```sh
cargo build --workspace --features pipewire-backend

# terminal 1
cargo run -p batahola-daemon --features pipewire-backend -- \
    --config ./config/batahola.toml --config-dir /nonexistent --log debug

# terminals 2-4
cargo run -p batahola-plugin-bluetooth
cargo run -p batahola-plugin-aux
cargo run -p batahola-plugin-control-http

# terminal 5
cargo run -p batahola-cli -- sources
cargo run -p batahola-cli -- status
```

Then open `http://localhost:8080/`.

## Acceptance

1. `batahola sources` lists an aux source, and a Bluetooth source once a phone
   is paired and connected.
2. Playing from the phone over A2DP is audible; the daemon logs the resolved
   node and the resampling plan for it.
3. Selecting aux from the web UI crossfades away from Bluetooth over 500 ms,
   and aux audio is audible.
4. Selecting Bluetooth again crossfades back, and — because activation is
   `UserSelected` — the phone resumes playing without anyone touching it.
5. Connecting a phone while aux is active takes the path automatically
   (`last-wins`), with a crossfade.
6. Killing a plugin process leaves the daemon running; restarting the plugin
   re-registers it.
