# Plugin configuration — proposed architecture

**Status: proposal. Nothing here is implemented.**

The question: an HTTP streaming plugin needs somewhere to keep its available
streams, and other plugins will need other configuration. What should that
mechanism be?

## Three things get called "configuration"

Conflating them produces a bad design, and the streaming plugin's "available
streams" is mostly not the one people reach for first.

| | Example | Who changes it | How often |
|---|---|---|---|
| **Provisioning** | capture device, buffer size, credentials, detection thresholds | installer, image build | once |
| **Catalogue** | the list of radio stations a plugin can play | the plugin, or a remote directory | continuously |
| **User collections** | favourites, saved stations, presets | the end user, at runtime | often |

Only the third genuinely needs new machinery.

## Catalogue is not configuration — it is content

"The available streams" is browsable, potentially large, and often fetched
rather than configured. Batahola has the interface for it:

```
Source1.Browse(source_id, path) -> Vec<MetadataMap>
Source1.Load(source_id, track_id)

Control1.Browse(source_id, path)              (since 1.2)
Control1.Search(source_id, query, limit)      (since 1.2)
Control1.ActivateSourceItem(source_id, item)  (since 1.2)
```

> **Correction.** An earlier version of this document claimed catalogue needed
> *no new protocol*. That was true of the plugin half only. `Source1.Browse`
> existed, but nothing called it: the daemon had no `browse` on its plugin
> link and `Control1` had no verb, so a plugin could describe a catalogue that
> no control surface could ever see. The `Control1` verbs above, and
> `container_path` below, close that; the reframing itself stands.

A streaming plugin exposes its stations as a browsable tree — by genre, by
country, whatever suits — and a control surface renders it with the same code
it uses for a UPnP server or a file library. `ActivateSourceItem` plays one,
switching sources and loading in one call so the load cannot land on a source
that does not yet hold the audio path.

Two properties of the browse verbs are worth stating, because they are not
obvious from the signatures:

- **They name the source explicitly**, unlike every transport verb, which acts
  on the active one. Choosing a station while Bluetooth still plays is the
  normal case; a browser that could only see the active source would force the
  user to interrupt playback in order to look at a list.
- **Entries carry `batahola:containerPath`** when they can be descended into.
  `Browse` takes a path, but nothing else in the MPRIS/xesam vocabulary says
  which returned entries *have* one, so without it a tree is un-walkable. An
  entry may carry both a container path and a track id — an album that is
  browsable and playable whole.

Where that list *comes from* is entirely the plugin's business: a TOML shipped
in the image, a fetch from a station directory, a scrape, a hardcoded array.
That is the point of plugins owning their own configuration, and it needs no
protocol at all.

**This reframing removes most of the problem.** Before building a configuration
system, check how much of the requirement is really catalogue.

## Provisioning: keep files, add layering and reload

Today a plugin reads `/etc/batahola/plugins.d/<id>.toml` via
`PluginConfig::load_settings`. The daemon never parses it, which is what lets a
third-party plugin define any schema it likes without a daemon change. Keep
that. Two additions:

**Layer the lookup**, the way systemd does:

```
/usr/lib/batahola/plugins.d/<id>.toml      vendor defaults, shipped in the image
/etc/batahola/plugins.d/<id>.toml          local override
/etc/batahola/plugins.d/<id>.toml.d/*.toml drop-in fragments
```

Merged in that order. This matters concretely for a Bitbake-built device: `/usr`
is read-only and replaced wholesale by an OTA update, so vendor defaults must
not live where a user edit would be clobbered — and "factory reset" becomes
"delete the `/etc` layer". The daemon's own config already merges `config.d`
this way; the same merge logic applies.

**Add a reload path** so an out-of-band edit takes effect without a restart:

```
Source1.ReloadSettings()                (plugin re-reads its files)
Control1.ReloadPlugin(plugin_id)        (a control surface asks for it)
```

SIGHUP would also work and needs no protocol change, but a bus verb is
introspectable and lets a UI report failure.

**Secrets do not belong in TOML.** Streaming credentials in a world-readable
file under `/etc` is the wrong default. Use systemd credentials
(`LoadCredential=` / `ImportCredential=` in the plugin's unit), which keeps
them out of the config tree and works cleanly with an image-based deployment.

## User collections: writable browse paths

> **Implemented** since protocol 1.5, with two changes from the proposal
> below. There is no `PathInfo`: `Browse` marks what can be changed with
> `batahola:writable`, on a container for adding to it and on an item for
> changing it, so a control surface needs no second call. The edits name their
> source like `Browse` does, instead of acting on the active one. The source
> capability is `EDITABLE`. The http-stream plugin is the first user: its
> `/my` container holds saved stations, next to a read-only directory.

### The proposal

Rather than a parallel "settings" concept, extend the namespace that already
exists. Browse paths name places; add verbs that write to the ones that allow
it:

```
Source1.PathInfo(source_id, path)            -> PathInfo { mutable, item_schema_hint }
Source1.AddItem(source_id, path, a{sv})      -> item_id
Source1.UpdateItem(source_id, path, item_id, a{sv})
Source1.RemoveItem(source_id, path, item_id)

Control1.*                                    the same four, proxied to the active source
SourceCapabilities::MUTABLE_CONTENT           declares that some path is writable
```

Why this shape:

- **One namespace.** `/directory/rock` is read-only, `/my-stations` is not.
  A fetched directory and a user list coexist without two concepts.
- **One item vocabulary.** Items are `a{sv}` in the same MPRIS/xesam keys
  `Browse` already returns, so a control surface renders and edits them with
  code it already has.
- **The daemon stays dumb.** It routes and never interprets, so a third-party
  plugin needs no daemon change — the property that the whole plugin model
  rests on.

### Rejected: schema-described settings forms

The obvious alternative is `GetSchema` / `GetValues` / `SetValues`, with a
generic form rendered from a schema.

It is worse for this problem. Schema languages are a tar pit; a form is a poor
editor for a list; and the appliance's own settings menu is hand-built per
device anyway (libretouch-ctrl has its own display menu). It solves the case
that barely exists — a user tweaking a buffer size — while handling the common
list-shaped case badly.

If a generic form editor is ever genuinely needed, it can be added later
without disturbing the above.

## Who persists

**The plugin, not the daemon.**

- The plugin owns the schema and can validate. A daemon storing opaque blobs
  cannot reject a bad value or migrate data it does not understand.
- Third-party plugins define arbitrary state; making the daemon a database for
  it means versioning someone else's data forever.

The cost is that backup and factory reset are no longer one place. Mitigate by
convention rather than by centralising: plugins persist under
`/var/lib/batahola/<plugin-id>/`, already provisioned per instance by the
systemd template's `StateDirectory=`. That is one directory to archive or wipe.

Two rules worth stating in the SDK:

- **Single writer.** Only the plugin writes its own state. A UI that edits the
  file directly while the plugin also writes it will lose data.
- **Atomic replace.** Write a temporary file and rename. A power cut during a
  station-list save must not leave an unparseable file, because
  `deny_unknown_fields` turns that into a plugin that refuses to start.

## What this asks of the daemon

Very little, deliberately:

- proxy the four write verbs for the active source, as it already proxies
  transport;
- `ReloadPlugin`;
- nothing else. It parses no plugin settings and stores no plugin state.

## Suggested order

1. ~~**Nothing.**~~ **Done:** `Control1.Browse`/`Search` and `container_path`
   landed, so a read-only catalogue is now servable end to end — plugin,
   daemon, HTTP API, web UI. Check how much of the streaming plugin's
   requirement this already covers before building anything below.
2. **Config layering + `ReloadSettings`** — small, and needed by every plugin
   on a read-only-`/usr` device regardless of what else lands.
3. **Systemd credentials for secrets** — packaging only, no protocol change.
4. ~~**Writable browse paths**~~ — **Done**, see above. Originally: once there is a concrete second consumer
   (presets, favourites) rather than only the streaming plugin, so the shape is
   validated against more than one case. Now cheaper than when this was
   written: the namespace, the item vocabulary and the proxying pattern all
   exist, so this is four verbs on top rather than a new concept.
