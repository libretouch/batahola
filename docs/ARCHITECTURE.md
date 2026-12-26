# Batahola architecture

A music playback daemon for smart speakers and similar appliances.

## Decisions

### Plugins are separate processes, talking D-Bus

Sources and control surfaces are both plugins, and a plugin may be both at
once — Bluetooth and network casting deliver audio *and* carry transport
commands from the user's phone, so "source" and "control" are roles rather
than kinds.

Separate processes were chosen over a compile-time registry or `dlopen`ed
cdylibs because the integrations that matter already work this way: BlueZ owns
A2DP, a UPnP renderer owns DLNA. Both are separate processes whether we
like it or not. This also buys crash isolation — a misbehaving UPnP server
cannot take the daemon down — and lets plugins be written in any language.

The cost is that PCM cannot simply be passed by pointer. See below.

### The daemon never touches PCM

Because plugins are separate processes, a daemon-owned mixer would need a
shared-memory PCM transport with clock feedback to every plugin. That is what
PipeWire already is, so the graph *is* the mixer:

```
  plugin node ─┐
  plugin node ─┼─> [resampler per link] ─> filter-chain ─> ALSA sink
  aux capture ─┘      (mode chosen by       (volume/EQ)     (graph driver)
                       plan_resampling)
```

The sink is pinned to the hardware rate and, being the only device node, is
the graph driver — so the DAC's clock is master. The daemon's role is graph
*policy*: it decides which node links to what, and never sees a sample.

Volume and EQ live in a single filter-chain node ahead of the sink, so one
attenuation applies no matter which source is active. Sources that do their own
volume (Bluetooth absolute volume, network casting) advertise `OWN_VOLUME` and
are sent the level directly instead, so the signal is not attenuated twice.

This is abstracted behind [`AudioBackend`](../crates/batahola-audio/src/backend.rs)
so an ALSA-direct backend stays possible, and so the daemon is testable with
the null backend on a machine with no sound card.

### Sample rate: the clock matters more than the ratio

The reference hardware runs at **46800 Hz**, and the aux-in ADC shares the
DAC's master clock. Converting to an odd rate is not the hard part — 48000 →
46800 reduces to 39/40 and 44100 → 46800 to 52/49, both small enough for a
cheap fixed polyphase bank. Nothing in the code assumes 46800; the rate is
configuration and the accepted range is 8 kHz – 768 kHz.

The hard part is that sources fall into three clock classes, and the class
decides the resampling strategy:

| Class | Examples | Strategy |
|---|---|---|
| `Clockless` | files, UPnP, buffered HTTP radio | fixed ratio — nothing to drift against |
| `RemoteClocked` | Bluetooth A2DP, network casting | **adaptive** — ratio nudged from buffer fill |
| `HardwareClocked { shares_mclk: true }` | aux-in on the shared MCLK | bypass at the sink rate; exact and stable |
| `HardwareClocked { shares_mclk: false }` | aux-in on a separate clock | adaptive, plus buffering latency |

The trap this exists to avoid: a remote-clocked source whose nominal rate
already equals the sink's looks like a bypass, then drifts silently until the
buffer runs dry. `plan_resampling` returns `Adaptive` for it regardless of
rate. Whether aux-in shares MCLK cannot be probed reliably, so it is declared
in configuration.

See [`crates/batahola-audio/src/resample.rs`](../crates/batahola-audio/src/resample.rs).

### Routing: last activation wins, plus parallel sources

The model is **at most one exclusive source, plus any number of parallel
ones**. Activating an exclusive source stops the previous exclusive source and
leaves parallel ones alone.

By default the most recent activation takes the path: starting a cast means
you want the cast, and connecting over Bluetooth means you want Bluetooth. A
plugin can be configured `mix = "parallel"` instead, so its audio is always in
the mix and no source switch disturbs it — for chimes, announcements, and TTS.
A plugin *requests* a default mix mode in its descriptor; configuration
overrides it either way.

An optional `policy = "priority"` mode ranks sources for installations where
one must be hard to displace. Two rules stay non-configurable: an explicit
activation from a control surface is never refused, and ties go to the
incumbent so a flapping device cannot bounce the path back and forth.

Activation carries a **cause**. `UserSelected` tells the plugin to ask its
backend to start playing — press play over AVRCP, resume the Connect session.
`PluginInitiated` means the plugin is already playing and must not be sent a
redundant command.

See [`crates/batahola-daemon/src/registry.rs`](../crates/batahola-daemon/src/registry.rs).

### Every transition is an equal-power gain ramp

500 ms by default, configurable globally and per plugin. The curve is
equal-power (`out^2 + in^2 = 1`) because uncorrelated sources add in power; a
linear crossfade between different sources dips ~3 dB in the middle and is
audible as a dropout. Linear stays available for correlated material.

Crossfades are node gain ramps applied in the graph, so the daemon still never
touches PCM. Node gain is separate from master volume, so a transition does not
disturb the level the user set.

See [`crates/batahola-audio/src/crossfade.rs`](../crates/batahola-audio/src/crossfade.rs).

### Third-party plugins need no code change

Four mechanisms, none involving a list of known plugins:

- **`batahola-plugin@.service`**, a systemd template instantiated by plugin id,
  `BindsTo` the daemon.
- **`own_prefix="org.batahola.Plugin"`** in the bus policy, so a new plugin
  claims its name without the policy changing.
- **`/etc/batahola/config.d/*.toml`**, deep-merged over the main config in
  filename order, so a package ships routing settings without editing a file it
  does not own.
- **`/etc/batahola/plugins.d/<id>.toml`**, parsed by the plugin rather than the
  daemon, so a plugin defines whatever settings it likes while the daemon's own
  schema stays strict.

### Either side may restart at any time

The daemon, a plugin, or a service behind a plugin such as bluetoothd can
crash or restart in any order. The daemon takes its bus name only after its
interfaces exist, so a plugin that sees the name can register. A plugin whose
daemon went away registers again and reports its sources, nodes, status and
metadata anew. No start order is required for this.

### Settings are kept by whoever applies them

The daemon keeps the master volume and the bass setting in files in its state
directory; a plugin keeps its own, such as the saved radio stations. Control
surfaces keep nothing.

Bass is a cut in whole steps from 0 to -9. A filter-chain in front of the sink
(`sink.filter`) mixes the signal with a copy that went through a low shelf, and
the daemon sets the weights. Without such a filter the setting has no effect.
See [`crates/batahola-daemon/src/bass.rs`](../crates/batahola-daemon/src/bass.rs).

`MaxVolume` is the exception: it sets what full volume stands for, so that a
control surface can make the speaker quieter for a while without changing the
volume anyone sees. It belongs to whoever set it and starts at 1 again with the
daemon.

### Multi-room is designed for, not built

The sink being the graph driver gives a single local master clock, and every
source already runs through a per-link resampler whose ratio can be steered.
Adding grouping means adding a network clock layer that steers those ratios
against a remote reference, rather than restructuring the audio path.

## Crate layout

| Crate | Role |
|---|---|
| `batahola-core` | Domain types. No I/O, no dependencies of consequence. Shared by daemon, plugins, and tests. |
| `batahola-ipc` | The D-Bus protocol: names, wire types, metadata encoding, client proxies. The plugin ABI. |
| `batahola-audio` | Graph policy, the `AudioBackend` trait, resampling decisions, PipeWire and null backends. |
| `batahola-plugin` | SDK for plugin authors: implement `SourceHandler`, call `run`. |
| `batahola-daemon` | The daemon binary: config, registry, arbitration, graph wiring. |
| `batahola-cli` | `batahola` — a control surface over the same public interface as any other. |

Plugins live under `plugins/*` and are added to the workspace members as they
are written. Deployment artefacts — systemd units, D-Bus policy, sysusers, and
example drop-ins — are in [`packaging/`](../packaging).

## Protocol sketch

```
  plugin  --Register/AnnounceNode/ReportMetadata-->  daemon   (org.batahola.Daemon1)
  daemon  --Activate(cause)/Play/Seek/Browse---->    plugin   (org.batahola.Source1)
  control --Play/ActivateSource/SetVolume------->    daemon   (org.batahola.Control1)
  control --Browse/Search/ActivateSourceItem---->    daemon   (proxied to Source1)
  control --AddItem/UpdateItem/RemoveItem------->    daemon   (proxied to Source1)
  daemon  --PropertiesChanged / signals-------->     control  (broadcast)
```

`AnnounceNode` is the audio handshake: the plugin creates its own PipeWire node
and reports the id, and the daemon links it in. No PCM crosses D-Bus.

### The DLNA renderer is part of the HTTP streaming plugin

Its source is separate, but not its process: it plays the same things in the
same way as the radio, only on somebody else's request, and a second process
would hold the decoders and the HTTP client in memory once more.

The source also has a catalogue: the media servers on the network and their
folders. They are found by their announcements and by a search at the start and
whenever someone looks at the list. A track chosen there is followed by the
ones after it in its folder. Its id names the server and the object, not the
address of the file, so it can be a preset. The source is offered once there is
a media server, or something has been sent to it.

UPnP knows no passwords. The renderer therefore answers local addresses only,
sends events to no others, asks no others for
their contents, and refuses requests that a web page could make from
a visitor's browser. `enabled = false` in the plugin's settings turns it off.

### What a station plays

Many stations send the current track along with the audio, as a line of text at
regular intervals. The plugin asks for it, takes it out of the stream, and
reports it once the audio that it came with is played rather than when it
arrives. The line is split at its first ` - ` into artist and title, which is a
convention and no more. `batahola:station` then has the station's name, so that
a player can show it as well, and name a preset after it.

### Covers are addresses, and can be left out

Batahola passes on where a cover or station logo is (`mpris:artUrl`) and never
fetches one: only the player knows whether it has anything to show it on. The
address is whatever the source named, often plain HTTP on the local network, so
a player with a web page should fetch it itself rather than hand it to a
browser.

A phone's cover has no address: it comes over Bluetooth (AVRCP 1.6), and the
plugin names the file it keeps it in (`file:///run/batahola/bluetooth/...`).
That file is there while the track is on, and each has a name of its own. This
needs BlueZ's `obexd`, which the plugin runs only while a phone that offers
covers is connected, and the player's `ObexPort` property, which BlueZ has only
in experimental mode. Without either there are just no covers.

A player that shows no pictures leaves out the `artwork` feature, which is on by
default. It sits in `batahola-ipc`, where the metadata of every source passes: a
daemon built without it drops covers from any plugin, also from one that is
built elsewhere. The HTTP streaming and Bluetooth plugins built without it do
not ask media servers and phones for them in the first place.

### Catalogue versus source list

A source is a thing arbitration switches between; a catalogue is what one
source contains. Internet radio is one source with a thousand stations, not a
thousand sources — the source list is what a hardware "next input" button
cycles and what routing policy is configured per entry, and neither survives
being filled with content.

So `Control1.Browse`/`Search` name their source explicitly rather than acting
on the active one, because browsing is *how* a source gets chosen: requiring
activation first would mean interrupting playback to look at a list. They take
no audio path, hold no locks across the outbound call, and the daemon neither
caches nor interprets the result — it decodes the `a{sv}` and passes it on, so
a third-party source needs no daemon change.

Descent is carried by `batahola:containerPath` on an entry. `Browse` takes a
path, but nothing else in the MPRIS/xesam vocabulary says which returned
entries *have* one; without it a tree cannot be walked. An entry may carry both
a container path and a track id.

A list that the user may change, such as their own stations, is marked with
`batahola:writable`, and its source with the capability `EDITABLE`. `AddItem`,
`UpdateItem` and `RemoveItem` (protocol 1.5) then change it. As with browsing,
the daemon only passes them on; the plugin validates and stores.

The radio plugin's catalogue has three parts: the user's own stations, an
online directory (Radio Browser by default) that is searched and browsed on
demand, and stations from the plugin's settings.

### Sources that are not connected

A source with the capability `DISCONNECTED` (protocol 1.6) can be chosen but is
not there yet. The Bluetooth plugin lists the last few paired devices this way
(`recent_devices`, three by default), and choosing one connects to it. Its id
stays the same once it is connected.

Plugins send `PROTOCOL_VERSION` (now 1.6) at registration. A major mismatch is refused
outright rather than guessed at, because a plugin that misunderstands the node
handshake produces silence — much harder to diagnose than a refusal to start.

## Status

The daemon and the Bluetooth, radio and aux plugins run on a real speaker with
the PipeWire backend. What is missing or untested is listed under known gaps in
[../README.md](../README.md).
