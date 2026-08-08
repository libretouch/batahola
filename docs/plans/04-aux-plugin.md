# Plan 4 — Aux / line-in source plugin

**Crate:** `plugins/aux` (yours alone; do not edit other crates)

Expose the line-in jack as a selectable source, and optionally claim the audio
path when signal appears.

Like the Bluetooth plugin, this carries **no audio**: the ALSA capture device
is already a PipeWire node published by the session manager, and the daemon
links it. Your job is to name that node and decide when it should be playing.

## Priorities

**Step 1 (required): aux as a manually selectable source.** This is what the
MVP needs to demonstrate switching. Get it working first and completely.

**Step 2 (if step 1 is solid): level-based activation** behind the
`signal-gate` cargo feature, which is already declared in `Cargo.toml` and
gates an optional `pipewire` dependency.

Do not start step 2 until step 1 passes its tests.

## Step 1 — the source

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let settings: Settings = PluginConfig::new("aux").load_settings()?;
    batahola_plugin::run(PluginConfig::new("aux"), AuxHandler::new(settings)).await?;
}
```

**Descriptor:**
- id `aux`, `display_name` from settings (default `"Aux In"`).
- `capabilities`: `PLAY | STOP` only. Line-in has no next, no seek, and no
  metadata — the defaults on `SourceHandler` already report those unsupported,
  which is correct and should be left alone.
- `format`: rate from settings (default 46800 — the reference board's rate,
  since the ADC runs on the same clock as the DAC), stereo, S32,
  `ClockClass::HardwareClocked { shares_mclk }` from settings, default `true`.

  That flag matters: with `shares_mclk: true` at the sink rate the daemon
  bypasses conversion entirely, which is the whole reason aux is cheap on this
  board. Declaring `false` when it is true costs needless latency; declaring
  `true` when it is false causes slow drift and dropouts every few minutes.
  It is a hardware fact and cannot be probed, hence configuration.

- `default_mix`: `MixMode::Exclusive`.

**`SourceHandler`:**
- `activate(source, cause)` → `ctx.announce_node_match(&source, &[(key, value)])`
  from settings. There is no backend to "press play" on, so `cause` changes
  nothing here — say so in a comment rather than leaving a reader wondering.
- `deactivate` → nothing to tear down; if the gate is running, `SignalGate::reset()`
  so it does not later try to release a path it no longer holds.
- `position` → leave the default.

Announce the node match once at startup too, not only on activate, so the
daemon can resolve it early.

## Step 2 — level-based activation (`--features signal-gate`)

`batahola_plugin::SignalGate` is written and tested — hysteresis, two hold
times, the `peak_dbfs` helper. **Do not reimplement it or change its
semantics.** You are giving it samples and acting on its events.

- Open a PipeWire capture stream on the aux node **for metering only**. A
  PipeWire source supports several consumers, so the daemon can link the same
  node to the sink while you read it.
- `pipewire-rs` is not `Send` and owns its main loop: run it on a dedicated
  thread and forward peak levels to the async side over a channel. See
  `docs/plans/02-pipewire-backend.md` for the same constraint described in
  more detail.
- Per buffer: `peak_dbfs(samples)` → `gate.observe(level, Instant::now())`.
- `GateEvent::Activated` → `ctx.request_activation(&source)`.
- `GateEvent::Released` → report `PlaybackStatus::Stopped` via
  `ctx.report_status`, so the daemon can free the path.
- Feed the gate on a timer even when no buffer arrives, or silence that stops
  producing callbacks will never time out.

## Settings

`/etc/batahola/plugins.d/aux.toml`. There is a worked example at
`packaging/examples/aux.toml` — match its shape.

```toml
display_name = "Aux In"
rate_hz = 46800
aux_shares_mclk = true

# How the daemon finds the capture node.
node_match_key = "node.name"
node_match_value = "alsa_input.platform-codec.analog-stereo"

[signal_gate]          # deserialises into batahola_plugin::SignalGateConfig
enabled = false
activate_dbfs = -50.0
release_dbfs = -60.0
activate_after_ms = 200
release_after_ms = 30000
```

A missing settings file must yield working defaults —
`SignalGateConfig::default()` already has `enabled = false`, which is the right
default: a source that grabs the speaker whenever a cable hums is worse than
one that must be selected.

## Testing

No hardware, no bus, no PipeWire.

- settings parsing: full file, empty file → defaults, unknown key rejected,
  inverted gate thresholds repaired (`SignalGateConfig::sanitised`).
- descriptor construction: capability bits are exactly `PLAY | STOP`; the
  clock class follows `aux_shares_mclk` — assert both branches, and assert
  that with `shares_mclk: true` at the sink rate
  `batahola_audio` would bypass. (You cannot depend on `batahola-audio`; just
  assert the `ClockClass` you emit and comment why it matters.)
- the node match property pair built from settings.
- if you reach step 2: that `GateEvent::Activated` maps to a request-activation
  action and `Released` to a stop, via a small enum you can test without a bus.

## Done when

`cargo test -p batahola-plugin-aux` passes, clippy is clean for both
`--features signal-gate` and without, and the binary starts and registers an
`aux` source. Report whether step 2 landed.
