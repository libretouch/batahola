# Plan 3 — Bluetooth A2DP source plugin

**Crate:** `plugins/bluetooth` (yours alone; do not edit other crates)

A phone connects over A2DP and its audio becomes playable and controllable.
The plugin carries **no audio** — PipeWire's bluez5 module creates the node.
This plugin is a BlueZ watcher that tells the daemon what exists.

## Two buses

BlueZ is always on the **system bus**. The daemon is on the Batahola bus —
`$BATAHOLA_BUS_ADDRESS`, else the session bus in development. You need two
`zbus::Connection`s. Getting this wrong is the most likely way to waste an
hour: the SDK handles the Batahola side for you, and you open the system bus
yourself.

## Shape

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // tracing_subscriber init
    let handler = Arc::new(BluetoothHandler::new(system_bus).await?);
    // spawn the BlueZ watch task
    batahola_plugin::run(PluginConfig::new("bluetooth")
        .with_role(PluginRole::SOURCE | PluginRole::CONTROL), handler).await?;
}
```

`PluginRole::CONTROL` too: AVRCP means the phone drives transport, so this
plugin is a control surface as much as a source.

## BlueZ

Objects live under `org.bluez` and are enumerated via
`org.freedesktop.DBus.ObjectManager` at `/`.

- **`org.bluez.Device1`** — one per paired device. Watch `Connected`,
  `Alias`/`Name`, `Address`. A device is playable when `Connected` is true and
  its `UUIDs` include the A2DP Source UUID `0000110a-0000-1000-8000-00805f9b34fb`
  (the *phone* is the source; this speaker is the sink).
- **`org.bluez.MediaPlayer1`** — AVRCP, at a path under the device. Methods
  `Play`, `Pause`, `Next`, `Previous`. Properties `Status` (`"playing"`,
  `"paused"`, `"stopped"`), `Track` (`a{sv}` with `Title`, `Artist`, `Album`,
  `Duration` in **milliseconds**), `Position` (ms).
- Track both `InterfacesAdded`/`InterfacesRemoved` and `PropertiesChanged`.
  A device can connect before its MediaPlayer1 appears, so handle them
  arriving in either order.

Write your own `#[zbus::proxy]` traits for the BlueZ interfaces you use; do not
add a dependency on a BlueZ crate.

## Mapping to Batahola

**Source id:** BlueZ's `Device1.Name`, with the Bluetooth address as a fallback
when a device does not publish a name.

**Descriptor:**
- `display_name`: the device `Alias`, else `Name`, else the address.
- `capabilities`: `PLAY | PAUSE | OWN_VOLUME | REMOTE_DRIVEN`, and `NEXT | PREVIOUS`
  while the device has a `MediaPlayer1`.
  Bluetooth now sets `OWN_VOLUME`: AVRCP absolute volume is synchronized in
  both directions and the graph stays at unity to avoid double attenuation.
- `format`: 44100 Hz, stereo, F32, **`ClockClass::RemoteClocked`**. This is the
  most important field you set: the phone's crystal drifts against the DAC, and
  declaring anything else produces audio that plays correctly for minutes and
  then glitches.
- `default_mix`: `MixMode::Exclusive`.

**Lifecycle:**
1. On connect → `ctx.update_sources(...)` with the new list.
2. → `ctx.announce_node_match(&source, &[("api.bluez5.address", addr)])`.
   The real property key is not certain across PipeWire versions. Make it
   configurable (see settings below) and log the daemon's node dump at debug
   to confirm on hardware. `node.name` matching `bluez_input.AA_BB_..a2dp-source`
   is the fallback.
3. → `ctx.request_activation(&source)`. Under the default `last-wins` policy
   the daemon grants it, so connecting a phone takes the speaker.
4. On AVRCP `Status` change → `ctx.report_status(...)`.
5. On `Track` change → `ctx.report_metadata(...)`, building `TrackMetadata`
   (note: BlueZ gives duration in ms; `TrackMetadata::duration` is a
   `std::time::Duration`).
6. On disconnect → `ctx.update_sources(...)` without it. The daemon drops the
   audio path automatically when an active source disappears.

**`SourceHandler`:**
- `activate(source, cause)` — if `cause.should_request_playback()`, call
  `MediaPlayer1.Play` so a button press in the web UI starts the phone. If
  `PluginInitiated`, do nothing: it is already playing, and a redundant play
  command confuses some phones. Re-announce the node match either way.
- `deactivate(source)` — call `MediaPlayer1.Pause`. Do not disconnect the
  device; the user did not ask for that.
- `play`/`pause`/`next`/`previous` — forward to `MediaPlayer1`.
- `position` — from the `Position` property.
- Leave `seek`, `browse`, `search`, `load` unimplemented; the defaults report
  them unsupported, which is correct.

## Settings

`/etc/batahola/plugins.d/bluetooth.toml`, loaded via
`PluginConfig::load_settings::<Settings>()` — a missing file must yield
working defaults.

```toml
# Property key the daemon matches the PipeWire node on.
node_match_key = "api.bluez5.address"
# Claim the audio path automatically when a device connects.
auto_activate = true
```

## Testing

No hardware, no bus. Extract and test the pure parts:

- address → source id, including a lowercase address and a malformed one.
- BlueZ `Track` `a{sv}` → `TrackMetadata`: full track, empty map, ms→Duration,
  a `Duration` of 0 treated as live, a wrongly typed field ignored rather than
  failing the whole conversion.
- AVRCP `Status` string → `PlaybackStatus`, including an unknown string.
- device state → descriptor: capability bits, and `RemoteClocked` asserted
  explicitly with a comment saying why.
- the connected/disconnected set diff that drives `update_sources`, including
  MediaPlayer1 arriving before and after Device1.

Keep D-Bus calls in a thin layer over these.

## Done when

`cargo test -p batahola-plugin-bluetooth` passes, clippy is clean, and the
binary starts, connects to both buses, and logs discovered devices. It will
fail to register if no daemon is running — that is expected and the SDK retries
with backoff.

## LE Audio

LE Audio needs a controller with isochronous channels (Bluetooth 5.2) and
BlueZ's experimental interfaces. To this plugin it is another kind of
`MediaTransport1`, told by its `UUID`; the node has the same
`api.bluez5.address`. What differs:

- The transport only exists while there is something to hear. A phone that has
  used LE Audio stays a source until it disconnects.
- `Volume` goes up to 255, and is the volume control service of *this* end. A
  transport that appears is given the volume; only later changes are the
  phone's.
- Transport control and metadata come from the media control service
  (`mcp_gmcs/playerN`). An AVRCP player of the same phone is ignored then.
- The position can be set, if `BlueZ` offers `Position` as writable. BlueZ 5.86
  does not without a patch; AVRCP has nothing of the kind.
- There are no covers.

Tried with an Android phone and a USB stick: playback, volume, transport
control and seeking work. The phone sends both channels in one stream at 48 kHz.
Another phone might send left and right as two streams, which would be two
nodes.

It is experimental: data from the stick can stop arriving, which ends the
connection. The cause is not known. Nothing reached BlueZ during that time, so
it is not in the plugin.

To be found and connected to, this end has to announce the Audio Stream Control
Service over LE. That is not up to this plugin.
