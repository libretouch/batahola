//! Typed client proxies for each interface.
//!
//! The server side of these interfaces lives in `batahola-plugin` (for
//! `Source1`) and `batahola-daemon` (for `Daemon1` and `Control1`).

use zbus::proxy;

use crate::{
    metadata::MetadataMap,
    names::{
        CONTROL_INTERFACE, DAEMON_BUS_NAME, DAEMON_INTERFACE, DAEMON_OBJECT_PATH,
        PLUGIN_OBJECT_PATH, SOURCE_INTERFACE,
    },
    wire::{ProtocolVersion, RegistrationReply, SourceDescriptor},
};

/// Plugin lifecycle, exported by the daemon and called by plugins.
#[proxy(
    interface = "org.batahola.Daemon1",
    default_service = "org.batahola.Daemon",
    default_path = "/org/batahola/Daemon"
)]
pub trait Daemon {
    /// Announce this plugin and its sources.
    ///
    /// The daemon replies with the negotiated sink rate; a plugin that can
    /// produce that rate natively should reconfigure and avoid resampling
    /// twice. Fails if the protocol major version does not match.
    fn register(
        &self,
        plugin_id: &str,
        version: ProtocolVersion,
        role: u8,
        sources: &[SourceDescriptor],
    ) -> zbus::Result<RegistrationReply>;

    /// Withdraw the plugin and all its sources.
    ///
    /// Not strictly required — the daemon also watches `NameOwnerChanged` and
    /// reaps plugins that exit — but a clean unregister avoids the timeout.
    fn unregister(&self, plugin_id: &str) -> zbus::Result<()>;

    /// Replace the plugin's advertised source list.
    ///
    /// Used by discovery-driven plugins: UPnP servers appearing on the LAN,
    /// Bluetooth devices pairing and unpairing.
    fn update_sources(&self, plugin_id: &str, sources: &[SourceDescriptor]) -> zbus::Result<()>;

    /// Report the PipeWire node the plugin has created for a source.
    ///
    /// This is the audio handshake: no PCM crosses D-Bus, only the node id the
    /// daemon needs in order to link the plugin's output into the graph.
    fn announce_node(&self, plugin_id: &str, source_id: &str, node_id: u32) -> zbus::Result<()>;

    /// Report the node for a source by *property match* rather than by id.
    ///
    /// Some sources are carried by a node the plugin did not create and whose
    /// id it therefore cannot know: BlueZ produces the A2DP node through
    /// PipeWire's bluez5 module, and an ALSA capture device is exposed by the
    /// session manager. The plugin names the node by properties it does know —
    /// `{"api.bluez5.address": "AA:BB:CC:DD:EE:FF"}` — and the daemon, which
    /// already holds the only PipeWire connection, resolves it.
    ///
    /// All supplied properties must match. The daemon keeps the match
    /// registered, so a node that appears later, or reappears after a
    /// reconnect, is picked up without the plugin re-announcing.
    ///
    /// Since protocol 1.1.
    fn announce_node_match(
        &self,
        plugin_id: &str,
        source_id: &str,
        properties: std::collections::HashMap<String, String>,
    ) -> zbus::Result<()>;

    /// Push new metadata for a source, whether or not it is active.
    fn report_metadata(
        &self,
        plugin_id: &str,
        source_id: &str,
        metadata: MetadataMap,
    ) -> zbus::Result<()>;

    /// Report a transport state change the daemon did not initiate.
    ///
    /// Only meaningful for `REMOTE_DRIVEN` sources, where a phone may start
    /// playback without asking us first.
    fn report_status(&self, plugin_id: &str, source_id: &str, status: u8) -> zbus::Result<()>;

    /// Report a source-owned volume change initiated outside the daemon.
    ///
    /// Only meaningful for an active source advertising `OWN_VOLUME`, such
    /// as a phone changing Bluetooth absolute volume.
    ///
    /// Since protocol 1.3.
    fn report_volume(&self, plugin_id: &str, source_id: &str, volume: f64) -> zbus::Result<()>;

    /// Request that this source be made active, e.g. a phone connecting over
    /// Bluetooth. The daemon applies its own arbitration policy and may refuse.
    ///
    /// A granted request also clears [`Suspended`], since the source now holds
    /// the audio path. This is how a device in standby wakes on playback
    /// starting somewhere it was not asked for: pair it with the
    /// `SourceActivated` cause to tell that wake apart from one a person
    /// asked for.
    ///
    /// [`Suspended`]: ControlProxy::suspended
    fn request_activation(&self, plugin_id: &str, source_id: &str) -> zbus::Result<bool>;
}

/// Transport control, exported by the daemon and called by control surfaces.
#[proxy(
    interface = "org.batahola.Control1",
    default_service = "org.batahola.Daemon",
    default_path = "/org/batahola/Daemon"
)]
pub trait Control {
    fn play(&self) -> zbus::Result<()>;
    fn pause(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;

    /// Seek to an absolute offset in microseconds.
    fn seek(&self, position_us: u64) -> zbus::Result<()>;

    /// Make a source active, tearing down whatever held the graph before.
    fn activate_source(&self, source_id: &str) -> zbus::Result<()>;

    /// Make a source active and load a specific item within it.
    ///
    /// What a preset is built from: `item_id` is opaque to the daemon and is
    /// passed through to `Source1.Load` — a stream URL, a service URI, a UPnP
    /// object id. Fails if the source does not support loading.
    ///
    /// Since protocol 1.2.
    fn activate_source_item(&self, source_id: &str, item_id: &str) -> zbus::Result<()>;

    /// Release the audio path entirely: fade out, deactivate the active
    /// source, and drop every link so the sink can close.
    ///
    /// Distinct from `Stop`, which halts playback but keeps the source
    /// selected and its node linked. Suspend exists for device standby, where
    /// the amplifier is powered down and the codec must be allowed to
    /// suspend — leaving the sink open keeps the DAC clock running and
    /// defeats the point.
    ///
    /// Since protocol 1.4 the active source is paused once it has faded to
    /// silence, before it is deactivated, and the call replies only when
    /// that is done (bounded by a timeout): the amplifier can be powered
    /// down on the reply without cutting off a fade still in progress. The
    /// daemon does the same when it is stopped.
    ///
    /// Since protocol 1.2.
    fn suspend(&self) -> zbus::Result<()>;

    /// Re-acquire the audio path after [`Self::suspend`].
    ///
    /// Reactivates whatever was active when suspended, with
    /// `ActivationCause::UserSelected`, so a source whose backend can be told
    /// to start playing is told to. Does nothing if not suspended.
    ///
    /// Since protocol 1.2.
    fn resume(&self) -> zbus::Result<()>;

    /// Whether the audio path is currently released.
    ///
    /// Set by `Suspend` and cleared by `Resume`, but also cleared by any
    /// activation — a source claiming the path is by definition holding it.
    /// The property change is emitted either way, so this can be mirrored
    /// rather than polled.
    ///
    /// Since protocol 1.2.
    #[zbus(property)]
    fn suspended(&self) -> zbus::Result<bool>;

    /// All sources currently offered, across every registered plugin.
    fn list_sources(&self) -> zbus::Result<Vec<SourceDescriptor>>;

    /// List the children of a container within a source; empty `path` means
    /// the root.
    ///
    /// Unlike the transport verbs, this names the source explicitly rather
    /// than acting on the active one. Choosing a station while something else
    /// is still playing is the normal case — a browser that could only see the
    /// active source would force the user to interrupt playback in order to
    /// look at a list.
    ///
    /// Proxied straight to `Source1.Browse`; the daemon does not cache or
    /// interpret the result. Fails with `UnknownObject` for an unknown source,
    /// and passes the plugin's own error through otherwise — notably
    /// `NotSupported` for a source that never declared
    /// `SourceCapabilities::BROWSE`.
    ///
    /// Since protocol 1.2.
    fn browse(&self, source_id: &str, path: &str) -> zbus::Result<Vec<MetadataMap>>;

    /// Search within a source, capped at `limit` results.
    ///
    /// Names the source explicitly, for the same reason as [`Self::browse`].
    ///
    /// Since protocol 1.2.
    fn search(&self, source_id: &str, query: &str, limit: u32) -> zbus::Result<Vec<MetadataMap>>;

    /// Add an item to a container that `Browse` marked `batahola:writable`,
    /// and return its id.
    ///
    /// `item` uses the vocabulary `Browse` returns. An `mpris:trackid` of the
    /// same source copies that item, which is how a station found in a
    /// directory is saved; without one, `xesam:title` and `xesam:url`
    /// describe a new one.
    ///
    /// Since protocol 1.5.
    fn add_item(&self, source_id: &str, path: &str, item: MetadataMap) -> zbus::Result<String>;

    /// Change the given fields of an item; absent ones stay as they are.
    ///
    /// Since protocol 1.5.
    fn update_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
        changes: MetadataMap,
    ) -> zbus::Result<()>;

    /// Remove an item from a container.
    ///
    /// Since protocol 1.5.
    fn remove_item(&self, source_id: &str, path: &str, item_id: &str) -> zbus::Result<()>;

    /// Linear volume in `0.0..=1.0`.
    #[zbus(property)]
    fn volume(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn set_volume(&self, volume: f64) -> zbus::Result<()>;

    #[zbus(property)]
    fn muted(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn set_muted(&self, muted: bool) -> zbus::Result<()>;

    /// Bass cut in whole steps, `0` (flat) down to `-9`; out-of-range values
    /// are clamped.
    #[zbus(property)]
    fn bass(&self) -> zbus::Result<i32>;
    #[zbus(property)]
    fn set_bass(&self, bass: i32) -> zbus::Result<()>;

    /// What full volume stands for, `0.0` to `1.0`. Every volume is reduced
    /// in proportion and keeps its number, for a quieter speaker at night.
    /// Not kept across restarts of the daemon.
    #[zbus(property)]
    fn max_volume(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn set_max_volume(&self, max: f64) -> zbus::Result<()>;

    /// Current transport status; see `batahola_core::PlaybackStatus`.
    #[zbus(property)]
    fn status(&self) -> zbus::Result<u8>;

    #[zbus(property)]
    fn active_source(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<MetadataMap>;

    /// Emitted whenever the set of available sources changes.
    #[zbus(signal)]
    fn sources_changed(&self, sources: Vec<SourceDescriptor>) -> zbus::Result<()>;

    /// Emitted when a source takes the audio path, carrying *why*.
    ///
    /// `cause` is [`ActivationCause::as_u8`]. A control surface that wakes the
    /// device on playback needs this: waking because a person pressed a button
    /// should resume playback, waking because a source started on its own
    /// should not, since it is already playing. The daemon knows which it was;
    /// inferring it from a `Status` change is a race.
    ///
    /// [`ActivationCause::as_u8`]: batahola_core::ActivationCause::as_u8
    ///
    /// Since protocol 1.2.
    #[zbus(signal)]
    fn source_activated(&self, source_id: &str, cause: u8) -> zbus::Result<()>;

    /// Where playback is, for an item that has a length: when it starts,
    /// stops or moves, and every few seconds while playing.
    ///
    /// Position is deliberately *not* a property: it changes continuously, and
    /// `PropertiesChanged` traffic at that rate is wasteful. Control surfaces
    /// should interpolate between these and treat them as resynchronisation
    /// points, exactly as MPRIS clients do.
    #[zbus(signal)]
    fn position_changed(&self, position_us: u64) -> zbus::Result<()>;
}

/// Playback control, exported by source plugins and called by the daemon.
#[proxy(
    interface = "org.batahola.Source1",
    default_path = "/org/batahola/Plugin"
)]
pub trait Source {
    /// Take ownership of the audio path and start producing samples.
    ///
    /// The plugin creates its PipeWire node here and reports it via
    /// [`DaemonProxy::announce_node`].
    ///
    /// `cause` is [`ActivationCause::as_u8`]. When it is `UserSelected`, a
    /// person asked for this source and the plugin should tell its backend to
    /// start playing if it can — press play over AVRCP, resume the Connect
    /// session. When it is `PluginInitiated`, the plugin is already playing
    /// and must not be sent a redundant play command.
    ///
    /// [`ActivationCause::as_u8`]: batahola_core::ActivationCause::as_u8
    fn activate(&self, source_id: &str, cause: u8) -> zbus::Result<()>;

    /// Release the audio path. The plugin must tear down its PipeWire node.
    fn deactivate(&self, source_id: &str) -> zbus::Result<()>;

    fn play(&self, source_id: &str) -> zbus::Result<()>;
    fn pause(&self, source_id: &str) -> zbus::Result<()>;
    fn stop(&self, source_id: &str) -> zbus::Result<()>;
    fn next(&self, source_id: &str) -> zbus::Result<()>;
    fn previous(&self, source_id: &str) -> zbus::Result<()>;
    fn seek(&self, source_id: &str, position_us: u64) -> zbus::Result<()>;

    /// Load a specific item, addressed by an id from `browse` or `search`.
    fn load(&self, source_id: &str, track_id: &str) -> zbus::Result<()>;

    /// List the children of a container; empty `path` means the root.
    fn browse(&self, source_id: &str, path: &str) -> zbus::Result<Vec<MetadataMap>>;

    fn search(&self, source_id: &str, query: &str, limit: u32) -> zbus::Result<Vec<MetadataMap>>;

    /// Add an item to a container that `Browse` marked `batahola:writable`,
    /// and return its id.
    ///
    /// `item` uses the vocabulary `Browse` returns. An `mpris:trackid` of the
    /// same source copies that item, which is how a station found in a
    /// directory is saved; without one, `xesam:title` and `xesam:url`
    /// describe a new one.
    ///
    /// Since protocol 1.5.
    fn add_item(&self, source_id: &str, path: &str, item: MetadataMap) -> zbus::Result<String>;

    /// Change the given fields of an item; absent ones stay as they are.
    ///
    /// Since protocol 1.5.
    fn update_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
        changes: MetadataMap,
    ) -> zbus::Result<()>;

    /// Remove an item from a container.
    ///
    /// Since protocol 1.5.
    fn remove_item(&self, source_id: &str, path: &str, item_id: &str) -> zbus::Result<()>;

    /// Apply volume at the source. Only called when the source advertised
    /// `OWN_VOLUME`, so that the graph does not attenuate a second time.
    fn set_volume(&self, source_id: &str, volume: f64) -> zbus::Result<()>;

    /// Current position in microseconds.
    fn position(&self, source_id: &str) -> zbus::Result<u64>;
}

/// Compile-time assertion that the proxy attributes and the name constants
/// have not drifted apart. The `proxy` macro needs string literals, so the
/// constants cannot be used directly in the attributes above.
const _: () = {
    assert!(matches!(DAEMON_BUS_NAME.as_bytes(), b"org.batahola.Daemon"));
    assert!(matches!(
        DAEMON_OBJECT_PATH.as_bytes(),
        b"/org/batahola/Daemon"
    ));
    assert!(matches!(
        PLUGIN_OBJECT_PATH.as_bytes(),
        b"/org/batahola/Plugin"
    ));
    assert!(matches!(
        DAEMON_INTERFACE.as_bytes(),
        b"org.batahola.Daemon1"
    ));
    assert!(matches!(
        CONTROL_INTERFACE.as_bytes(),
        b"org.batahola.Control1"
    ));
    assert!(matches!(
        SOURCE_INTERFACE.as_bytes(),
        b"org.batahola.Source1"
    ));
};
