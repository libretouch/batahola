//! The Batahola plugin protocol.
//!
//! Plugins are separate processes. They talk to the daemon over D-Bus on
//! whichever bus [`bus::connect`] settles on — a private one named by
//! [`DEFAULT_BUS_ADDRESS_ENV`] on an appliance, the session bus on a
//! developer's machine — and they
//! carry **no PCM** — audio moves through the PipeWire graph, and this
//! protocol only names the graph nodes so the daemon can wire them up.
//!
//! # Direction of calls
//!
//! ```text
//!   plugin  --Register/ReportState/EmitEvent-->  daemon   (org.batahola.Daemon1)
//!   daemon  --Play/Pause/Seek/Activate------->   plugin   (org.batahola.Source1)
//!   control --Transport commands------------->   daemon   (org.batahola.Control1)
//!   daemon  --StateChanged signal----------->    control  (broadcast)
//! ```
//!
//! # Versioning
//!
//! A plugin sends [`PROTOCOL_VERSION`] at registration. The daemon rejects a
//! mismatched major version outright rather than guessing, because a plugin
//! that misunderstands the audio-node handshake produces silence, which is
//! much harder to diagnose than a refusal at startup.

pub mod bus;
pub mod metadata;
pub mod names;
pub mod proxy;
pub mod wire;

pub use bus::connect;
pub use names::{
    CONTROL_INTERFACE, DAEMON_BUS_NAME, DAEMON_INTERFACE, DAEMON_OBJECT_PATH,
    DEFAULT_BUS_ADDRESS_ENV, PLUGIN_OBJECT_PATH, SOURCE_INTERFACE,
};
pub use wire::{ProtocolVersion, RegistrationReply, SourceDescriptor, StreamFormatWire};

/// The protocol version this build speaks.
///
/// Bump the major on any breaking change to method signatures or to the
/// meaning of the audio-node handshake; bump the minor for additive changes.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 2 };
