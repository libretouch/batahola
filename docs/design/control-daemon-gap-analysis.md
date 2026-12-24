# libretouch-ctrl against the Batahola plugin API

An assessment of whether the libretouch-ctrl design can be built on Batahola's
current plugin API, and what to add where it cannot.

libretouch-ctrl is a device control daemon: state management, display, buttons,
IR, Wi-Fi setup, presets, firmware. It registers with Batahola as a control
plugin and forwards user intent to it.

**Verdict:** roughly two thirds worked already. Six things did not, and one of
them (standby) was not merely a missing API — it conflicted with how the daemon
holds the audio path.

**Status:** G1, G4, G5 and G7 are implemented. G2, G3 and G6 are specified
below but not built.

---

## What works with the API as it stands

| libretouch-ctrl requirement | Mechanism |
|---|---|
| Play / pause / forward / reverse buttons | `Control1.Play/Pause/Next/Previous` |
| Volume up / down | `Control1.Volume` property (client computes the step) |
| aux / bluetooth button | `Control1.ListSources` + `ActivateSource` |
| Display shows the current track | `Control1.Metadata` + `PropertiesChanged` |
| "On activation of a source, enter active mode" | `Status` / `ActiveSource` property changes |
| "After a time with no playback, enter standby" | `Status` property |
| Pause on entering standby | `Control1.Pause` |
| Resume on leaving standby | `Control1.Play` |
| Wi-Fi, WPS, AP config, settings menu, firmware, REST API | Entirely libretouch-ctrl's own; Batahola is not involved |

Nothing about the *shape* of the integration is wrong. A control surface that
speaks `Control1` and subscribes to its signals is exactly the model both
designs assume.

---

## Gaps

### G1 — Standby cannot release the audio path *(implemented)*

**Requirement:** in standby the amplifier is off and "CPU cores or other
peripherals may be in standby or sleep modes".

**Problem:** `Control1.Stop` forwards a stop to the plugin and leaves the source
selected and its node linked to the sink. The sink stays open, so the ALSA
device never suspends and the codec cannot power down. On the reference board
that also keeps the DAC clock running, which is the thing standby exists to
stop.

This is not just a missing verb — `Registry::deactivate`/`deactivate_all` exist
and are tested but nothing calls them, precisely because no verb means "release
everything".

**Proposal:**

```
Control1.Suspend()   -> ()
Control1.Resume()    -> ()
Control1.Suspended   -> bool   (property)
```

`Suspend` fades out over the configured crossfade, deactivates the active
source, tears down every link, and lets the sink close. `Resume` re-acquires
the sink and — if `resume_playback` is configured — reactivates whatever was
active, with `ActivationCause::UserSelected` so the source's backend is told to
start.

This is the single most valuable addition on the list. Without it a "standby"
device is one with its amplifier muted and its clocks still running.

### G2 — No way to express thumbs up / down *(not built)*

**Requirement:** thumbs up and thumbs down buttons, forwarded to Batahola.

**Problem:** no verb exists, and none should be added specifically — "thumbs"
is one instance of a general class. One service has like/unlike, another has
thumbs, a radio plugin might have "add to favourites", none of which the daemon
should know about individually.

**Proposal:** a generic action channel.

```
SourceCapabilities::ACTIONS               (new bit)

Source1.ListActions(source_id)            -> Vec<ActionDescriptor>
Source1.InvokeAction(source_id, action)   -> ()

Control1.ListActions()                    -> Vec<ActionDescriptor>   (active source)
Control1.InvokeAction(action_id)          -> ()
Control1.ActionsChanged                   (signal)

ActionDescriptor { id, label, icon_name, state: u8 }
```

`state` carries toggled/untoggled so a "liked" track can light the button up.
Actions are declared by the plugin and opaque to the daemon, which only routes
them.

This is worth doing generically rather than as two verbs, because it also
solves G3.

### G3 — Bluetooth pairing cannot be triggered or reported *(not built)*

**Requirement:** a key combination makes the device discoverable and pairable
for a configurable time; devices with a display show the pairing PIN.

**Two separate problems.**

*Triggering* is solved by G2: the Bluetooth plugin exposes a `pair` action. The
alternative — libretouch-ctrl talking to BlueZ directly — means two processes
registering BlueZ agents and racing each other, which is worse.

*Reporting the PIN* has no mechanism at all. A PIN originates in the Bluetooth
plugin's BlueZ agent and must reach a display owned by a different process.
Nothing flows plugin → control surface today except metadata and status.

**Proposal:**

```
Daemon1.EmitEvent(plugin_id, event_id, payload a{sv})   -> ()
Control1.PluginEvent(plugin_id, event_id, payload)      (signal)
```

Opaque pass-through. The daemon routes and does not interpret. This is the
right shape for pairing PINs, and also for the error toasts, "device
connected" notices, and firmware progress that any real appliance grows.

### G4 — Presets cannot carry their data *(implemented)*

**Requirement:** six presets; "on selection of a preset, the batahola
source-plugin will be activated with the preset data".

**Problem:** `Control1.ActivateSource(id)` takes no payload. `Source1.Load` can
load a specific item but is not reachable from a control surface — only the
daemon calls it, and only during grant execution.

Preset *storage* is libretouch-ctrl's business (it is device configuration).
Preset *invocation* needs a verb.

**Proposal:**

```
Control1.ActivateSourceItem(source_id, item_id) -> ()
```

Activates the source and then calls `Source1.Load(source_id, item_id)`.
`item_id` stays opaque to the daemon, as track ids already are — a URL for a
radio preset, a service URI, a UPnP object id.

### G5 — The "redundant play" rule requires guessing *(implemented)*

**Requirement:** the power button resumes playback on wake — *unless* the wake
was itself caused by the player starting, "in this case an additional play
command is redundant".

**Problem:** libretouch-ctrl can only infer this. If it observes `Status →
Playing` around the same moment, it assumes the source woke the device. That is
a race: a power press and a phone connecting can coincide, and the control
daemon has to resolve it from two unordered property changes.

The daemon already knows the answer exactly — `Grant.cause` carries it — and
throws it away at the `Control1` boundary. This is the same distinction already
plumbed to plugins via `Source1.Activate(source, cause)`, missing on the
control side.

**Proposal:**

```
Control1.SourceActivated(source_id, cause u8)   (signal)
```

Cheap, and it removes the inference entirely.

### G6 — A control-only plugin cannot register *(not built)*

**Requirement:** "the control daemon registers as a plugin with batahola".

**Problem:** `batahola_plugin::run` requires a `SourceHandler`, and a
control-only plugin has no sources. The bundled HTTP control surface sidesteps
this by not registering at all.

Worth being honest about: registering as `PluginRole::CONTROL` currently buys
nothing, because the daemon never calls into control plugins — `Control1`
signals are broadcast to any bus client. So this is partly a documentation
problem.

**Proposal:** add `batahola_plugin::run_control(config)` so the model in the
document is expressible, and state plainly in the SDK docs that a control
surface may equally be an unregistered `Control1` client. Registration buys
diagnostics — the daemon can list what is attached — not capability.

### G7 — A control surface could not see any catalogue *(implemented)*

**Requirement:** not from libretouch-ctrl directly, but from the same question
its presets raise — a preset names an item, and something has to let a user
find that item in the first place.

**Problem:** `Source1.Browse` and `Source1.Search` existed and the plugin SDK
exposed both, but nothing called them. `PluginLink` had no `browse`, and
`Control1` had no verb. A plugin could describe a full catalogue that no
control surface could ever reach — the tree stopped at the daemon boundary.

A second, quieter problem: `Browse` takes a path, but nothing in the returned
`a{sv}` said which entries *had* one, so even with a verb the tree could not be
walked past its root.

**Implemented:**

```
Control1.Browse(source_id, path)          -> Vec<MetadataMap>
Control1.Search(source_id, query, limit)  -> Vec<MetadataMap>
batahola:containerPath                     (metadata key, on containers only)
```

Both name the source explicitly, unlike every other `Control1` verb, because
browsing is how a source gets chosen — see the note in
[`ARCHITECTURE.md`](../ARCHITECTURE.md). The daemon proxies and interprets
nothing.

This also makes presets usable end to end: browse to find an item, then
`ActivateSourceItem` to play it, and store the same id as a preset.

### Minor

- **`PositionChanged`** — done. The daemon asks the active source when
  something changes and every five seconds while it plays.
- **Volume curve and maximum.** An appliance usually wants a perceptual curve
  and a safety ceiling. `Volume::adjust` exists in core but is not exposed;
  libretouch-ctrl can compute steps itself, so this is a convenience, not a
  blocker.

---

## Suggested order

1. **G1 Suspend/Resume** — blocks the device's core state model.
2. **G5 activation cause signal** — tiny, removes a race.
3. **G4 ActivateSourceItem** — presets.
4. **G2 actions** — thumbs, and unblocks G3's trigger half.
5. **G3 plugin events** — pairing PIN to the display.
6. **G6 control-only SDK path** — independent, any time.

Items 1–5 are additive to `Control1` and `Source1`. Per AGENTS.md the project
is 0.1 with no compatibility guarantees, so they can land as a single protocol
minor bump to 1.2 rather than being staged.
