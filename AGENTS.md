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

For workspace-wide changes, also run `cargo test --workspace`. PipeWire and
device-facing code can compile without hardware but may not be runnable locally.
