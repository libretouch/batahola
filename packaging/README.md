# Packaging

Deployment artefacts for the target device. The Bitbake recipe that installs
them is out of scope here; these are the files it installs.

## Install map

| File | Destination |
|---|---|
| `systemd/batahola.service` | `/usr/lib/systemd/system/` |
| `systemd/batahola-plugin@.service` | `/usr/lib/systemd/system/` |
| `dbus/org.batahola.Daemon.conf` | `/usr/share/dbus-1/system.d/` |
| `sysusers/batahola.conf` | `/usr/lib/sysusers.d/` |
| `../config/batahola.toml` | `/etc/batahola/config.toml` |
| `batahola-daemon` | `/usr/bin/` |
| `batahola` (CLI) | `/usr/bin/` |
| `batahola-plugin-<id>` | `/usr/libexec/batahola/` |

Directories the daemon expects to exist (created by `ConfigurationDirectory=`
and `StateDirectory=`, or by the recipe):

```
/etc/batahola/config.toml      main config
/etc/batahola/config.d/        drop-in fragments, deep-merged in filename order
/etc/batahola/plugins.d/       per-plugin settings, parsed by the plugins
/var/lib/batahola/             state
```

## Service model

One service for the daemon, one instance of a template unit per plugin:

```
batahola.service                      Type=dbus, BusName=org.batahola.Daemon
└── batahola-plugin@bluetooth.service BindsTo, After
    batahola-plugin@cast.service
    batahola-plugin@aux.service
```

`Type=dbus` means systemd considers the daemon started once it owns its bus
name — exactly when plugins can register — so ordering needs no `sd_notify`
support in the daemon.

Plugins `BindsTo=batahola.service` rather than `Requires=`, so a daemon crash
takes its plugins down with it instead of leaving them registered against
nothing. Both restart automatically: a plugin crash must not silence the
speaker, which is why plugins are separate processes in the first place.

Enabling a plugin adds it to the daemon's `Wants`, so `systemctl start
batahola` brings up everything enabled.

## Adding a third-party plugin

No change to Batahola is required. A plugin package installs:

1. **A binary** at `/usr/libexec/batahola/batahola-plugin-<id>`.
   A different path or arguments? Ship a systemd drop-in at
   `/etc/systemd/system/batahola-plugin@<id>.service.d/10-exec.conf`
   overriding `ExecStart`.

2. **Optionally, routing settings** at `/etc/batahola/config.d/50-<id>.toml`
   containing only its own `[plugins.<id>]` table. See
   [`examples/50-acme-radio.toml`](examples/50-acme-radio.toml). The daemon
   accepts plugin ids it has never heard of and applies defaults to the rest.

3. **Optionally, its own settings** at `/etc/batahola/plugins.d/<id>.toml`.
   The daemon never parses this — the plugin reads it via
   `PluginConfig::load_settings`, so a plugin may define whatever schema it
   likes. See [`examples/acme_radio.toml`](examples/acme_radio.toml),
   [`examples/aux.toml`](examples/aux.toml), and
   [`examples/bluetooth.toml`](examples/bluetooth.toml).

4. **Optionally, environment** at `/etc/batahola/plugins.d/<id>.env`, sourced
   by the template unit. The HTTP control plugin uses this form; see
   [`examples/control_http.env`](examples/control_http.env).

Then:

```sh
systemctl enable --now batahola-plugin@acme_radio.service
```

The plugin id must be a valid D-Bus name element — ASCII alphanumerics and
underscores, not starting with a digit — because the plugin claims
`org.batahola.Plugin.<id>`. Hyphens are not allowed; the SDK rejects an invalid
id before it reaches the bus. The bus policy grants
`own_prefix="org.batahola.Plugin"`, so no policy change is needed either.

## Sandboxing

Both units run as the `batahola` system user with a restrictive default:
`ProtectSystem=strict`, no capabilities, a `@system-service` syscall filter.
Realtime scheduling is deliberately *not* restricted, and `LimitRTPRIO` /
`LimitMEMLOCK` are raised, because PipeWire clients need an RT thread and
locked buffers — an underrun is audible.

A plugin needing more (BlueZ on the system bus, a media directory, network
access) relaxes its own instance through a drop-in rather than this template
being widened for every plugin.

## Verifying

```sh
systemd-analyze verify packaging/systemd/batahola.service \
                       packaging/systemd/batahola-plugin@.service
```

Complaints that `/usr/bin/batahola-daemon` does not exist are expected on a
build host.
