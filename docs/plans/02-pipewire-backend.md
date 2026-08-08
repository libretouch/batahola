# Plan 2 — PipeWire backend

**Crate:** `crates/batahola-audio` (yours alone; do not edit other crates)

Make `PipewireBackend` actually wire audio. Everything else in the crate —
`resample`, `crossfade`, `config`, `null` — is done and tested; **do not
change the `AudioBackend` trait**, four other workstreams compile against it.

## What exists

`src/pipewire_backend.rs` has the intended graph, the sink properties
(`sink_properties`, tested), and stub methods returning
`Error::Audio("not implemented")`. `src/backend.rs` defines the trait:

```rust
fn sink_rate(&self) -> SampleRate;
fn attach(&mut self, node: NodeId, format: StreamFormat) -> Result<StreamHandle>;
fn detach(&mut self, handle: StreamHandle) -> Result<()>;
fn set_master_volume(&mut self, volume: Volume) -> Result<()>;
fn set_node_gain(&mut self, node: NodeId, gain: f32) -> Result<()>;
fn attached(&self) -> Vec<StreamHandle>;
```

## The threading problem, first

`pipewire-rs` is callback-driven around its own `MainLoop` and is **not
`Send`**. `AudioBackend` is `Send` and synchronous. So:

- Spawn a dedicated OS thread owning the `MainLoop`, `Context`, `Core`, and
  `Registry`.
- `PipewireBackend` is a *handle*: each trait method sends a command down a
  channel and blocks on a reply channel.
- Use `pipewire::channel::channel()` for the command path — it integrates with
  the main loop and wakes it. A plain `std::sync::mpsc` will not wake a
  blocked loop.
- Give every blocking call a timeout (2 s is generous) and return
  `Error::Audio` rather than hanging the daemon forever. A wedged audio thread
  must not wedge the whole device.

Do not try to hold PipeWire objects inside the async runtime.

## Priorities

Land these in order. Stopping after step 3 with an honest report is a good
outcome; a half-working step 4 that breaks steps 1–3 is not.

### 1. Connect and find the sink

Connect to PipeWire. Resolve the target sink: `config.device` if set,
otherwise the default sink. Return the real sink rate from `sink_rate()` —
if the sink is not running at `config.rate_hz` and `force_rate` is set, log a
loud warning naming both rates. A silent mismatch is a pitch error nobody will
attribute to the right cause.

### 2. Track the registry

Keep a map of node id → properties, maintained from the registry's
global-added and global-removed events. Log every node's props at `debug` on
first sight — the Bluetooth and aux workstreams need to know the real property
keys on this hardware, and that log is how they will find out.

### 3. Link and unlink

`attach(node, format)`:
- Compute the mode with the existing `plan_resampling(&format, self.sink_rate)`
  and log `resample::explain(...)`. PipeWire does the actual conversion; you
  are recording the decision and letting the adapter negotiate.
- Enumerate the source node's output ports and the sink's input ports, and
  create one `PipeWire link` per channel, matched on the `audio.channel`
  property (`FL`→`FL`, `FR`→`FR`). Fall back to positional pairing if the
  property is absent, and log that you did.
- Return a `StreamHandle { node, mode }`; keep the created link ids so you can
  destroy them.

`detach` destroys the links. It **must be idempotent** — the daemon calls it
during cleanup for nodes whose plugin already died, and an error there would
turn a plugin crash into a daemon problem. `NullBackend` does this correctly;
match its behaviour.

### 4. Gain

`set_node_gain(node, gain)` sets `channelVolumes` on that node via
`set_param(ParamType::Props, ...)` with a POD built through
`pipewire::spa::pod`. `set_master_volume` does the same on the sink.

This is the fiddliest part of the API. If POD construction defeats you, say so
— the daemon degrades to instant switching, which is worse but works. Do not
fake it by leaving the method returning `Ok(())` while doing nothing: a silent
no-op here looks exactly like a crossfade bug in someone else's code.

Note that node gain and master volume are deliberately separate, so a
transition does not disturb the user's level.

### 5. Match resolution (needed by Bluetooth and aux)

Both plugins name their node by property match rather than id, because BlueZ
and the session manager create those nodes.

Add an **inherent method** on `PipewireBackend` — not on the trait:

```rust
pub fn resolve_node(&self, properties: &BTreeMap<String, String>) -> Option<NodeId>
```

All supplied properties must match. Also expose a way for the daemon to learn
about a node appearing *later* (a phone connecting after the match was
registered): either keep registered matches and expose
`take_newly_matched()` for polling, or accept a callback. Polling is simpler
and fine at a 100 ms cadence.

Coordinate nothing with plan 1 about this — it has been told to degrade
gracefully if the method is absent, and to log announced matches meanwhile.

## Feature gating

Everything stays behind `pipewire-backend`. `cargo build -p batahola-audio`
with default features must keep working and must not pull in `pipewire`.

## Testing

The hard constraint: **tests must not require a running PipeWire.** Keep the
pure parts separable and test those —

- channel pairing: given port property sets, which links get made, including
  the positional fallback and a mono-into-stereo mismatch.
- match resolution against a synthetic node→props map: all-properties-match
  semantics, no match, multiple candidates.
- the existing `sink_properties` tests must keep passing.
- command/reply timeout behaviour, if you can express it without a loop.

Put logic in free functions over plain data so it is testable without a
`Core`; keep the thread and callbacks as a thin shell around them.

## Done when

`cargo test -p batahola-audio` and
`cargo test -p batahola-audio --features pipewire-backend` both pass, clippy is
clean, and `cargo build --features pipewire-backend` links. Report exactly
which of the five steps landed.
