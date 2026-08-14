# Batahola

Batahola is a Rust music-playback daemon for smart speakers.  It coordinates
out-of-process D-Bus plugins and PipeWire audio graphs; it never processes
audio samples itself.

## Versioning and stability

Currently this project is considered to be experimental, Version 0.1.
No backwards compatibility of any kind shall be implemented for now.
However versioning of public APIs is required for the time after a first
official release is made.

## Layout

- `crates/batahola-core`: domain types and routing model.
- `crates/batahola-ipc`: D-Bus protocol (the plugin ABI).
- `crates/batahola-audio`: graph and resampling policy.
- `crates/batahola-daemon`: daemon; `crates/batahola-cli`: CLI.
- `crates/batahola-plugin`: plugin SDK; `plugins/*`: bundled plugins.
- `config/`: example configuration; `packaging/`: systemd and D-Bus assets.

## Conventions

- Keep plugin ABI changes deliberate and update both IPC and SDK consumers.
- Preserve the routing and clock-class semantics: clock class determines fixed
  versus adaptive resampling; exclusive sources compete, parallel sources mix.
- Follow workspace lints: no `unsafe`; Clippy runs at `pedantic` level.

## Validate

Run the narrowest relevant checks before finishing:

```sh
cargo fmt --check
cargo test -p <affected-crate>
cargo clippy -p <affected-crate> --all-targets
```

For workspace-wide changes, also run `cargo test --workspace`.

Building anything that links PipeWire needs its headers and a working
libclang. Where bindgen cannot find the clang builtin headers, pointing it at
gcc's works:

```sh
BINDGEN_EXTRA_CLANG_ARGS="-I/usr/lib/gcc/x86_64-linux-gnu/15/include"
```

## Testing against a real graph, without hardware

`tools/test-graph.sh up` starts a private PipeWire whose only sink is a
null-audio-sink, a WirePlumber with every device monitor disabled, a session
D-Bus, the daemon, and the mock source plugin — all under their own runtime
directory, so a developer's own audio and session bus are untouched.

The graph is real: real nodes, real ports, real links, the real resampling
plan. Only the speaker is missing. It is the right place to test routing,
arbitration, crossfades and volume, and the wrong place to judge how anything
sounds.

Three things about that rig are load-bearing and easy to lose:

- WirePlumber is not optional. Nothing sets `PortConfig` without it, so the
  nodes never get ports, and the daemon retries an attach forever against a
  node with nothing to link.
- `libpipewire-module-access` and `-metadata` are not optional either.
  Without them the instance runs perfectly and every client — `pw-dump`,
  the daemon — hangs after connecting.
- Use `pw-dump`, not `pw-cli`, in scripts. `pw-cli` does not reliably exit
  after a one-shot command.

`plugins/mock` is a full source plugin the daemon cannot tell from a real
one. It records every call the daemon makes into it and exposes that over
`org.batahola.MockControl1`, so a test drives one side and asserts on the
other:

```sh
eval "$(tools/test-graph.sh env)"
M="org.batahola.Plugin.mock.mock /org/batahola/Plugin/mock/Control"
busctl --address="$BATAHOLA_BUS_ADDRESS" call $M org.batahola.MockControl1 StartStreaming
busctl --address="$BATAHOLA_BUS_ADDRESS" call $M org.batahola.MockControl1 Calls
```

`StartStreaming` is a phone pressing play, `ReportStatus`/`ReportVolume` are
AVRCP reporting back, and `ExpectSequence` asserts a contiguous run of daemon
calls. Everything it can do is phrased as something a *source* does; to drive
the daemon, use `Control1` instead.

`tools/test-graph.sh record [seconds]` captures the sink's monitor to a wav,
and `tools/check-recording.py` checks it for the faults you would otherwise
have to listen for: runs of digital silence, sample-to-sample jumps far larger
than the waveform's own slope, and RMS per window. Against the mock's steady
sine every one of those is a defect, which is what makes the check meaningful
— it exits non-zero if it finds any.

`MOCK_PROFILE=bluetooth` gives the mock `OWN_VOLUME`/`REMOTE_DRIVEN`, and
`MOCK_VOLUME_DELAY_MS` makes its `set_volume` as slow as a real Bluetooth
write. Together those answer "does changing volume interrupt playback?"
without a phone: as of 2026-08-14, 41 volume steps with a 200 ms delay on
every one produced zero dropouts and zero clicks, because the audio path is
PipeWire and shares nothing with the D-Bus volume path.

A plugin must never hold a lock across a call into the daemon. Activation is
a round trip — the plugin asks, the daemon calls `Source1.Activate` straight
back — so a guard held across `request_activation` deadlocks until the
daemon's call times out, and presents as the activation simply not happening.
