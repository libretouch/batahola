# Batahola

A music playback daemon for smart speakers and similar appliances.

Audio sources and control surfaces are out-of-process plugins speaking D-Bus.
Audio itself moves through a PipeWire graph whose sink is pinned to the
hardware's rate, so the daemon decides *what links to what* and never touches a
sample.

## Building

```sh
cargo build --workspace                          # daemon + CLI, null backend
cargo build --workspace --features pipewire-backend
cargo test --workspace
```

## Trying it

The daemon can resolve and explain its configuration without any hardware:

```sh
cargo run -p batahola-daemon -- --check
```

```
sink rate:  46800 Hz
quantum:    1024 frames (21.880342ms)
aux MCLK:   shared with DAC

resampling plan:
  file 44.1k       44100 Hz -> 46800 Hz: fixed 52/49 (no inherent clock)
  file 48k         48000 Hz -> 46800 Hz: fixed 39/40 (no inherent clock)
  bluetooth 44.1k  44100 Hz -> 46800 Hz: adaptive from 1.061224 (remote clock, will drift)
  aux in           46800 Hz -> 46800 Hz: bypass (local ADC on the shared MCLK)
```

Configuration lives at `/etc/batahola/config.toml`; a commented example is in
[`config/batahola.toml`](config/batahola.toml). A missing file is fine, a
malformed one is a startup error.

## Layout

| Crate | Role |
|---|---|
| [`batahola-core`](crates/batahola-core) | Domain types, shared by everything |
| [`batahola-ipc`](crates/batahola-ipc) | The D-Bus protocol — the plugin ABI |
| [`batahola-audio`](crates/batahola-audio) | Graph policy, resampling, backends |
| [`batahola-plugin`](crates/batahola-plugin) | SDK for plugin authors |
| [`batahola-daemon`](crates/batahola-daemon) | The daemon |
| [`batahola-cli`](crates/batahola-cli) | `batahola`, a command-line control surface |

## Writing a plugin

Implement `SourceHandler` and hand it to `run`. The SDK claims the bus name,
exports `org.batahola.Source1`, registers with the daemon, and reconnects when
the daemon restarts.

```rust
#[async_trait]
impl SourceHandler for MyPlugin {
    async fn sources(&self) -> Vec<SourceDescriptor> { /* ... */ }

    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> Result<()> {
        // Create a PipeWire node, then:
        //   ctx.announce_node(source, node_id).await?;
        // The daemon links it into the graph from there.
    }

    async fn deactivate(&self, source: &SourceId) -> Result<()> { /* ... */ }
}
```

Every other method defaults to reporting the operation unsupported, matching
what the plugin should advertise in its `SourceCapabilities` — internet radio
cannot seek, aux-in has no meaningful "next".

`activate` carries a **cause**: `UserSelected` means a person chose this
source, so tell the backend to start playing if it can. `PluginInitiated`
means the plugin claimed the path because it is already playing, and a
redundant play command may confuse the backend.

A plugin declares its **clock class**, which is the single most important thing
it says about itself: it decides whether the graph gives it a fixed-ratio
resampler or the adaptive one that tracks drift. Getting it wrong produces
audio that plays correctly for minutes and then glitches.

## Routing

At most one **exclusive** source holds the audio path, plus any number of
**parallel** ones. By default the most recent activation wins: starting
a cast means you want the cast, connecting over Bluetooth means you want
Bluetooth. A plugin configured `mix = "parallel"` is always in the mix
instead — for chimes, announcements, and TTS.

Every transition is a 500 ms equal-power crossfade, configurable globally and
per plugin.

```toml
[routing]
policy = "last-wins"        # or "priority", to make a source hard to displace

[routing.crossfade]
duration_ms = 500
curve = "equal-power"

[plugins.chime]
mix = "parallel"
crossfade_ms = 50
```

## Deployment

One systemd service for the daemon, one instance of a template unit per
plugin. See [`packaging/`](packaging).

```sh
systemctl enable --now batahola-plugin@bluetooth.service
```

Third-party plugins need **no change to Batahola**: a template unit
instantiated by plugin id, a bus policy granting `own_prefix=
"org.batahola.Plugin"`, config drop-ins in `/etc/batahola/config.d/`, and
plugin-owned settings in `/etc/batahola/plugins.d/` that the daemon never
parses.

## Design notes

- [`docs/REQUIREMENTS.md`](docs/REQUIREMENTS.md) — what the system must do,
  and why each design decision went the way it did, including the alternatives
  rejected.
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — how it is put together.

## Status

313 tests, clippy clean at pedantic level across every feature combination.

**Working, unit-tested, not yet run on hardware:**

| Component | State |
|---|---|
| Domain model, wire protocol, resampling policy | complete |
| Routing: last-wins, parallel sources, activation cause, priority mode | complete |
| Crossfades, aux signal gate, configuration + drop-in merging | complete |
| Daemon bus service (`Daemon1`/`Control1`) | complete; verified against a live session bus |
| PipeWire backend | node registry, per-channel linking, gain, match resolution |
| Bluetooth A2DP plugin | discovery, AVRCP transport, metadata |
| Aux plugin | selectable source + level-based activation |
| HTTP streaming plugin | internet radio catalogue, HTTP fetch + decode, own PipeWire node |
| HTTP control surface | REST + embedded web UI; verified with the daemon down |

**Known gaps** — see [docs/plans/README.md](docs/plans/README.md) for the
acceptance checklist that closes them:

- The PipeWire backend *finds* an existing sink rather than *creating* one
  from `sink_properties()`, so the 46800 Hz pinning
  (`audio.allowed-rates` + `node.force-rate`) is not actually in force. It
  warns on a rate mismatch instead. Set `sink.device` explicitly until this
  lands, or the first `Audio/Sink` in the graph wins.
- No BlueZ, no phone, and no line-in ADC exist in the build environment, so
  every device-facing path is compiled and linted but unexercised. The
  PipeWire property key BlueZ uses (`api.bluez5.address`) is unconfirmed and
  configurable for that reason.
- `Control1.Stop` forwards to the plugin but leaves the source selected and
  its node linked. That is deliberate — `Control1.Suspend` is the verb that
  releases the audio path so the sink can close for standby.
- The HTTP streaming plugin's stations are the one shipped catalogue; it has
  not been run against a real Icecast/Shoutcast stream, so the symphonia
  probe-and-decode path is compiled and linted but unexercised, same caveat
  as the device-facing plugins above.
- The Bluetooth plugin predates `SourceHandler::started` and still uses a
  second bus connection for outbound calls. It works; collapsing it onto the
  hook is worthwhile cleanup.
