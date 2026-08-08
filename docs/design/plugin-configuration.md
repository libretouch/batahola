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
rather than configured. Batahola already has the interface for it:

```
Source1.Browse(source_id, path) -> Vec<MetadataMap>
Source1.Load(source_id, track_id)
```

A streaming plugin exposes its stations as a browsable tree — by genre, by
country, whatever suits — and a control surface renders it with the same code
it uses for a UPnP server or a file library. `Load` plays one.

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

## User collections: the actual gap

Adding a station from the web UI, saving a preset, marking a favourite — none
of these are expressible today.

### Preferred: writable browse paths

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

1. **Nothing.** First check how much of the streaming plugin's requirement is
   catalogue and can be served by `Browse` today.
2. **Config layering + `ReloadSettings`** — small, and needed by every plugin
   on a read-only-`/usr` device regardless of what else lands.
3. **Systemd credentials for secrets** — packaging only, no protocol change.
4. **Writable browse paths** — once there is a concrete second consumer
   (presets, favourites) rather than only the streaming plugin, so the shape is
   validated against more than one case.
