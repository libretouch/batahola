# Batahola — requirements and design choices

A music playback daemon for smart speakers and similar appliances.

This document records *what the system must do* and *why it was built the way
it was*. Where a decision could reasonably have gone another way, the
alternative and the reason for rejecting it are stated. Implementation detail
lives in [ARCHITECTURE.md](ARCHITECTURE.md).

---

## 1. Scope

Batahola runs on an embedded Linux appliance with speakers attached. It plays
audio from many kinds of source, is controlled through many kinds of surface,
and is expected to run unattended for months.

**Reference hardware:** stereo output at **46800 Hz**, with an aux-in ADC
deriving from the same master clock as the DAC.

**Out of scope here:** the Bitbake recipe that packages this for the target,
and the target BSP itself.

---

## 2. Functional requirements

### R1 — Audio sources

The system shall play audio from an open-ended set of sources. Known kinds:

| Source | Notes |
|---|---|
| Local files | On-device, USB, SD. Needs library index and metadata. |
| Internet radio / HTTP streams | Icecast, HLS. Unbounded; no seeking. |
| Network shares, UPnP/DLNA | Discovered on the LAN; count varies at runtime. |
| Streaming services | Network casting and similar; each with its own auth. |
| Aux input | Always physically connected; no connection event. |
| Bluetooth (A2DP) | Devices pair and unpair at runtime. |

**R1.1** — The set of source kinds shall be open-ended. Adding one shall not
require modifying the daemon.

**R1.2** — A single source kind may present a varying number of sources: one
per discovered UPnP server, one per paired Bluetooth device.

### R2 — Control surfaces

**R2.1** — The system shall be controllable through HTTP REST + WebSocket, a
bundled web UI, MQTT / Home Assistant, and hardware controls (buttons, rotary
encoder, display).

**R2.2** — The set of control surfaces shall be open-ended, as for sources.

**R2.3** — Some sources carry their own controls. Bluetooth AVRCP and network
casting both deliver audio *and* transport commands from the user's phone. A
plugin shall therefore be able to be a source, a control surface, or both.

### R3 — Routing

**R3.1 (default)** — When a source becomes active — a cast starts playing,
Bluetooth connects, aux detects signal — that source shall become the active
source and other sources shall be stopped.

**R3.2** — Each plugin shall be configurable to play **in parallel** instead,
so its audio is always mixed with the rest. A parallel source neither stops
another source nor is stopped by one.

**R3.3** — Selecting a source from a control surface shall switch to it *and*
notify the plugin, so the plugin can issue a "start playing" command to its
backend where the backend supports one.

**R3.4** — Routing shall be user-configurable.

### R4 — Transitions

**R4.1** — Switching sources shall always be smooth, using a crossfade of
**500 ms** by default.

**R4.2** — The crossfade duration shall be configurable globally and per
plugin.

### R5 — Aux input

**R5.1** — The aux plugin shall optionally detect activation by sound level.

**R5.2** — The silence timeout before releasing the audio path shall be
configurable.

### R6 — Sample rate

**R6.1** — The output rate shall be configurable and shall not be assumed at
compile time. The reference value is 46800 Hz.

**R6.2** — Sources arriving at standard rates (44.1 kHz, 48 kHz) shall be
converted to the output rate without audible artefacts.

### R7 — Deployment

**R7.1** — Each plugin shall run as its own systemd service, ordered after the
daemon's service.

**R7.2** — **Third-party plugins shall be supported without any code change**
to Batahola.

### R8 — Multi-room

**R8.1** — Synchronised multi-room playback is not required now, but the
design shall not preclude it.

---

## 3. Non-functional requirements

- **N1 — Robustness.** A misbehaving source must not silence the speaker. A
  plugin crash shall be contained and recovered from automatically.
- **N2 — Unattended operation.** The device has no screen and often no
  keyboard. Failures must be diagnosable from logs alone, and misconfiguration
  must fail loudly at startup rather than producing subtly wrong audio.
- **N3 — Latency.** Aux-in must stay tight enough for lip-sync with a TV.
- **N4 — Modest hardware.** An embedded SoC; CPU spent on resampling is CPU
  not available for decoding.

---

## 4. Design choices

### D1 — Plugins are separate processes speaking D-Bus

**Chosen over:** a compile-time registry of crates; runtime-loaded `cdylib`s.

The integrations that matter are already separate processes. BlueZ owns A2DP;
a UPnP renderer owns DLNA. No amount of in-process design changes that.

A compile-time registry is the safest option in pure Rust terms, but it fails
**R7.2** outright: a third party could not ship a plugin without rebuilding the
daemon. Runtime `cdylib` loading satisfies R7.2 on paper, but Rust has no
stable ABI, so it would mean a hand-written `extern "C"` vtable, version
checks, `unsafe` at every boundary, and a plugin panic taking the daemon with
it — violating **N1**.

Separate processes give crash isolation (**N1**), language independence, and a
plugin story that is just "install a binary and enable a unit" (**R7.2**).

**Cost:** PCM cannot be passed by pointer. Addressed by D2.

### D2 — The daemon never touches PCM; PipeWire is the mixer

**Chosen over:** a daemon-owned mixer with a shared-memory PCM transport; each
plugin routing itself independently.

Given D1, a daemon-owned mixer would need shared-memory ring buffers with clock
feedback to every plugin — a reimplementation of PipeWire. Letting each plugin
route itself is the opposite extreme: near-zero work, but volume and EQ scatter
across plugins, there is no shared clock, and **R8.1** becomes unreachable.

So the PipeWire graph *is* the mixer. The sink is pinned to the hardware rate
and, being the only device node, is the graph driver — the DAC's clock is
master. Plugins are ordinary PipeWire clients, which is what UPnP renderers and
BlueZ already are. The daemon decides which node links to what and never sees a
sample.

Volume, EQ, and the limiter live in a single filter-chain node ahead of the
sink, so one attenuation applies regardless of the active source. Sources that
apply their own volume (Bluetooth absolute volume, network casting) declare
`OWN_VOLUME` and are sent the level directly, so the signal is not attenuated
twice.

**Cost:** a hard PipeWire dependency. Mitigated by putting it behind an
`AudioBackend` trait, so an ALSA-direct backend stays possible and the daemon
remains testable with a null backend on a machine with no sound card.

### D3 — Clock class, not sample rate, drives resampling

Satisfies **R6**.

Converting to 46800 Hz is the easy part: 48000 → 46800 reduces to **39/40**,
and 44100 → 46800 to **52/49**. Both fit a small fixed polyphase bank, so
**R6.2** costs little CPU (**N4**). Nothing special-cases 46800; the rate is
configuration, accepted from 8 kHz to 768 kHz (**R6.1**).

The hard part is that sources are clocked differently, and the class decides
the strategy:

| Clock class | Examples | Strategy |
|---|---|---|
| Clockless | files, UPnP, buffered radio | fixed ratio — nothing to drift against |
| Remote-clocked | Bluetooth A2DP, network casting | **adaptive** — ratio steered by buffer fill |
| Hardware-clocked, shared MCLK | aux-in on the reference board | bypass at the sink rate; exact and stable |
| Hardware-clocked, separate clock | aux-in elsewhere | adaptive, plus buffering latency |

**The trap this exists to avoid:** a remote-clocked source whose nominal rate
already equals the sink's looks like a bypass, then drifts silently until the
buffer runs dry — minutes of correct playback followed by a dropout, which is
about the worst failure mode to diagnose on a screenless device (**N2**).
Resampling policy therefore keys off the clock class first and the rate second.

Whether aux-in shares MCLK cannot be probed reliably, so it is declared in
configuration. Declaring it wrong costs needless latency in one direction
(**N3**) and slow drift in the other.

### D4 — Last activation wins, with parallel as a per-plugin option

Satisfies **R3.1**, **R3.2**, **R3.4**.

Starting a cast from your phone means you want the cast. Connecting over
Bluetooth means you want Bluetooth. Nobody expects to be told their speaker is
busy, so the default policy is simply that the most recent activation takes the
path and the previous exclusive source is stopped.

The model is **at most one exclusive source, plus any number of parallel
ones**. Parallel is for sources that are not "the music": doorbell chimes,
announcements, text-to-speech. A parallel source joins the mix and survives
every subsequent source switch.

A plugin *requests* a default mix mode in its source descriptor — a chime
plugin asks for parallel so it behaves correctly out of the box — but
**configuration always wins**, so an operator can make any plugin parallel, or
refuse a plugin's request to be, without the plugin's cooperation.

An optional `policy = "priority"` mode is available for installations that want
a source to be hard to displace, such as a shop playing a fixed stream that a
customer's phone must not hijack. It carries per-plugin and per-source
priorities, a `user_choice_bonus` that protects a human's selection, and an
outright `allow_preemption` switch.

Two rules are **not** configurable, because they are invariants rather than
preferences:

- An explicit activation from a control surface is never refused. A person
  pressing a button is the highest authority in the system.
- Ties go to the incumbent, so a flapping device cannot bounce the path back
  and forth.

### D5 — Activation carries a cause

Satisfies **R3.3**.

There are two ways a source becomes active, and a plugin must tell them apart:

- **`UserSelected`** — a person chose it. The plugin should tell its backend to
  start: press play over AVRCP, resume the Connect session, unpause the queue.
- **`PluginInitiated`** — the plugin claimed the path because it *already*
  started producing audio. It is playing; a play command here is redundant and
  for some backends actively wrong.

The cause is part of the `Activate` call rather than being inferred, because
the plugin cannot otherwise distinguish "the daemon noticed me" from "someone
asked for me". An unrecognised cause decodes as `PluginInitiated`, the
conservative direction: it withholds a command rather than issuing an
unsolicited one.

### D6 — Every transition is an equal-power gain ramp

Satisfies **R4**.

Cutting between sources clicks at the discontinuity, and on a speaker in a room
that sounds like a fault. Every change of source is therefore a pair of gain
ramps: 500 ms by default, configurable globally and per plugin (`0` switches
instantly, which is what a short chime usually wants).

The default curve is **equal-power** (`cos`/`sin`, so `out² + in² = 1`) rather
than linear. Two different sources are uncorrelated, so their *powers* add, not
their amplitudes; a linear crossfade between them dips about 3 dB in the middle
and is audible as a dropout. Linear remains selectable, because it is the
correct choice for correlated material — the same signal on both sides, as when
re-linking one source after a graph change.

A crossfade is applied as node gain ramps in the graph, which keeps D2 intact:
the daemon still never touches PCM. Node gain is kept separate from master
volume so a transition does not disturb the level the user set.

### D7 — Aux activation is a hysteretic gate with two hold times

Satisfies **R5**.

An aux jack has no connection event — something is plugged in permanently, and
the only evidence that a person wants to hear it is that audio appeared.

Two thresholds, not one: a single threshold chatters, and every flip is a
source switch. The release threshold sits *below* the activate threshold, so
once open the gate tolerates quieter passages than it needed to open.

Two hold times, not one:

- **Activate** is short (200 ms default) — someone pressed play and expects
  sound.
- **Release** is long (30 s default, **R5.2**) — a quiet passage, a gap between
  tracks, or a brief pause must not hand the speaker to another source.

Detection is **off by default**: a source that grabs the speaker whenever a
cable hums is worse than one that must be selected deliberately.

The state machine lives in the plugin SDK rather than in the aux plugin,
because the same problem appears for any always-connected capture input, and
because these details are easy to get wrong and worth testing once.

### D8 — Third-party plugins need no Batahola change

Satisfies **R7**.

Four mechanisms, none of which involve a list of known plugins anywhere:

1. **A systemd template unit.** `batahola-plugin@.service` is instantiated by
   plugin id: `systemctl enable --now batahola-plugin@acme_radio`. It
   `BindsTo=batahola.service`, so plugins start after the daemon and stop with
   it. No new unit file per plugin.
2. **A D-Bus name pattern.** The bus policy grants `own_prefix=
   "org.batahola.Plugin"` rather than listing names, so a new plugin claims
   `org.batahola.Plugin.acme_radio` without the policy file changing.
3. **Config drop-ins.** `/etc/batahola/config.d/*.toml` are deep-merged over
   the main config in filename order, so a plugin package ships its routing
   settings without editing a file another package owns. The daemon accepts
   plugin ids it has never heard of and applies defaults.
4. **Plugin-owned settings.** A plugin's own settings live in
   `/etc/batahola/plugins.d/<id>.toml` and are parsed by the plugin, not the
   daemon. This is deliberate: the daemon's schema stays strict
   (`deny_unknown_fields`, so a typo is an error rather than a silent default,
   per **N2**) while a third-party plugin defines whatever settings it likes.

The daemon's protocol is versioned. A plugin sends its protocol version at
registration and a major mismatch is refused outright rather than guessed at,
because a plugin that misunderstands the audio-node handshake produces silence
— much harder to diagnose than a refusal to start (**N2**).

### D9 — Multi-room is designed for, not built

Satisfies **R8.1**.

The sink being the graph driver already gives a single local master clock, and
every source already runs through a per-link resampler whose ratio can be
steered. Adding grouping means adding a network clock layer that steers those
ratios against a remote reference — not restructuring the audio path.

Building it now would be speculative work against an unspecified requirement.
Making it impossible later would be a mistake. Keeping the clock abstraction is
the cheap middle.

---

## 5. Requirements traceability

| Req | Where it lives | Verified by |
|---|---|---|
| R1.1, R1.2 | `batahola-ipc`, `Registry::set_sources` | registry lifecycle tests |
| R2.3 | `PluginRole` bitflags | `capability` tests |
| R3.1 | `Registry::activate`, `RoutingPolicy::LastWins` | `registry` routing tests |
| R3.2 | `MixMode`, `PluginConfig::mix` | parallel-source tests |
| R3.3 | `ActivationCause` | activation-cause tests |
| R3.4 | `RoutingConfig` | config tests |
| R4.1, R4.2 | `Crossfade`, `crossfade_ms` | `crossfade` tests |
| R5.1, R5.2 | `SignalGate` | `gate` tests |
| R6.1, R6.2 | `SampleRate`, `plan_resampling` | `resample` tests |
| R7.1 | `packaging/systemd/` | `systemd-analyze verify` |
| R7.2 | template unit, bus policy, config.d, plugins.d | drop-in merge tests |
| R8.1 | `AudioBackend`, per-link resampler | — (design only) |

---

## 6. Open questions

- **PipeWire on the target.** Whether the reference board's codec accepts a
  46800 Hz ALSA sink without complaint is unverified. The sink is pinned with
  both `audio.allowed-rates` and `node.force-rate`; this needs confirming on
  hardware.
- **Aux-in latency.** The 1024-frame default quantum is ~21.9 ms at 46800 Hz.
  Whether that meets **N3** for TV lip-sync is untested.
- **Control-surface authorisation.** The bus policy currently distinguishes
  only "may control" from "may not". Whether an appliance needs finer
  permissions than that is undecided.
