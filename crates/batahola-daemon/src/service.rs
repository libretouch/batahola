//! Bus plumbing: export `Daemon1` and `Control1`, watch plugin liveness,
//! drive the crossfade ticker.
//!
//! Thin by design — the interface impls below do nothing but translate
//! between wire types and [`DaemonState`], which is where every decision
//! actually gets made and where the tests live. See `state.rs` for why.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use batahola_audio::AudioBackend;
use batahola_core::{ActivationCause, PlaybackStatus, PluginId, SourceId, TrackMetadata, Volume};
use batahola_ipc::{
    DAEMON_BUS_NAME, DAEMON_OBJECT_PATH, DEFAULT_BUS_ADDRESS_ENV, SourceDescriptor,
    metadata::{self, MetadataMap},
    proxy::SourceProxy,
    wire::{ProtocolVersion, RegistrationReply},
};
use futures_util::StreamExt as _;
use tokio::sync::Notify;
use zbus::{Connection, connection, object_server::SignalEmitter};

use crate::bass::BassStore;
use crate::volume_store::VolumeStore;
use crate::{
    config::DaemonConfig,
    fade,
    registry::{Denial, Registry},
    state::{
        CatalogueError, DaemonState, LinkError, LinkErrorKind, PluginLink, Published, RegisterError,
    },
};

/// The production [`PluginLink`]: one `Source1` proxy per call, built fresh
/// against the plugin's well-known bus name since a plugin may restart and
/// change unique name underneath us.
#[derive(Debug, Clone)]
pub struct BusPluginLink {
    connection: Connection,
}

impl BusPluginLink {
    const fn new(connection: Connection) -> Self {
        Self { connection }
    }

    async fn proxy(&self, plugin: &PluginId) -> Result<SourceProxy<'_>, LinkError> {
        SourceProxy::new(&self.connection, plugin.bus_name())
            .await
            .map_err(to_link_error)
    }
}

// Takes `zbus::Error` by value, not by reference, so it can be used directly
// as a `map_err` function pointer at every call site below.
#[allow(clippy::needless_pass_by_value)]
fn to_link_error(err: zbus::Error) -> LinkError {
    use zbus::fdo::Error as Fdo;

    let message = err.to_string();
    let (kind, message) = match Fdo::from(err) {
        Fdo::InvalidArgs(detail) => (LinkErrorKind::Invalid, detail),
        Fdo::UnknownObject(detail) => (LinkErrorKind::NotFound, detail),
        Fdo::Failed(detail) | Fdo::NotSupported(detail) => (LinkErrorKind::Failed, detail),
        _ => (LinkErrorKind::Failed, message),
    };
    LinkError { kind, message }
}

#[async_trait]
impl PluginLink for BusPluginLink {
    async fn activate(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        cause: ActivationCause,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .activate(source.as_str(), cause.as_u8())
            .await
            .map_err(to_link_error)
    }

    async fn deactivate(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .deactivate(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn play(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .play(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn pause(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .pause(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn stop(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .stop(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn next(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .next(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn previous(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .previous(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn seek(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        position_us: u64,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .seek(source.as_str(), position_us)
            .await
            .map_err(to_link_error)
    }

    async fn position(&self, plugin: &PluginId, source: &SourceId) -> Result<u64, LinkError> {
        self.proxy(plugin)
            .await?
            .position(source.as_str())
            .await
            .map_err(to_link_error)
    }

    async fn load(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        item_id: &str,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .load(source.as_str(), item_id)
            .await
            .map_err(to_link_error)
    }

    async fn browse(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
    ) -> Result<Vec<TrackMetadata>, LinkError> {
        let items = self
            .proxy(plugin)
            .await?
            .browse(source.as_str(), path)
            .await
            .map_err(to_link_error)?;
        Ok(items.iter().map(metadata::decode).collect())
    }

    async fn search(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, LinkError> {
        let items = self
            .proxy(plugin)
            .await?
            .search(source.as_str(), query, limit)
            .await
            .map_err(to_link_error)?;
        Ok(items.iter().map(metadata::decode).collect())
    }

    async fn add_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item: &TrackMetadata,
    ) -> Result<String, LinkError> {
        self.proxy(plugin)
            .await?
            .add_item(source.as_str(), path, metadata::encode(item))
            .await
            .map_err(to_link_error)
    }

    async fn update_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
        changes: &TrackMetadata,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .update_item(source.as_str(), path, item_id, metadata::encode(changes))
            .await
            .map_err(to_link_error)
    }

    async fn remove_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .remove_item(source.as_str(), path, item_id)
            .await
            .map_err(to_link_error)
    }

    async fn set_volume(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        volume: Volume,
    ) -> Result<(), LinkError> {
        self.proxy(plugin)
            .await?
            .set_volume(source.as_str(), f64::from(volume.get()))
            .await
            .map_err(to_link_error)
    }
}

type Daemon = DaemonState<BusPluginLink>;

/// Everything the two interface objects need: the state, and where to emit
/// signals from. Cloning is cheap — both fields are handles.
#[derive(Debug, Clone)]
struct AppState {
    daemon: Arc<Daemon>,
    emitter: SignalEmitter<'static>,
    /// Playback may have moved other than by going on.
    moved: Arc<Notify>,
}

#[derive(Debug)]
struct DaemonService(AppState);

#[derive(Debug)]
struct ControlService(AppState);

fn decode_status(code: u8) -> PlaybackStatus {
    match code {
        1 => PlaybackStatus::Playing,
        2 => PlaybackStatus::Paused,
        3 => PlaybackStatus::Buffering,
        _ => PlaybackStatus::Stopped,
    }
}

fn encode_status(status: PlaybackStatus) -> u8 {
    match status {
        PlaybackStatus::Stopped => 0,
        PlaybackStatus::Playing => 1,
        PlaybackStatus::Paused => 2,
        PlaybackStatus::Buffering => 3,
    }
}

fn register_to_fdo(err: RegisterError) -> zbus::fdo::Error {
    let message = match err {
        RegisterError::InvalidPluginId => "invalid plugin id",
        RegisterError::ProtocolMismatch => "protocol major version mismatch",
    };
    zbus::fdo::Error::NotSupported(message.to_owned())
}

fn catalogue_to_fdo(err: CatalogueError) -> zbus::fdo::Error {
    match err {
        CatalogueError::UnknownSource => {
            zbus::fdo::Error::UnknownObject("no such source".to_owned())
        }
        // Passed through rather than flattened: the plugin's own message is
        // the only signal a control surface gets about *why* — unsupported,
        // offline, or a bad path.
        CatalogueError::Link(err) => match err.kind {
            LinkErrorKind::Invalid => zbus::fdo::Error::InvalidArgs(err.message),
            LinkErrorKind::NotFound => zbus::fdo::Error::UnknownObject(err.message),
            LinkErrorKind::Failed => zbus::fdo::Error::Failed(err.message),
        },
    }
}

fn denial_to_fdo(denial: Denial) -> zbus::fdo::Error {
    match denial {
        Denial::UnknownSource => zbus::fdo::Error::UnknownObject("no such source".to_owned()),
        // A person is never refused by policy; these exist for completeness
        // in case that ever changes.
        Denial::Outranked | Denial::UserChoiceProtected | Denial::PreemptionDisabled => {
            zbus::fdo::Error::Failed(format!("{denial:?}"))
        }
    }
}

/// Emit `Control1.PropertiesChanged` for whatever actually changed between
/// `before` and the state now. `Muted` only changes through its property
/// setter, which the `zbus` interface macro emits for on its own. Volume can
/// also arrive from an `OWN_VOLUME` source, so it is diffed here.
async fn publish_changes(app: &AppState, before: Published) {
    let after = app.daemon.snapshot().await;
    let control = ControlService(app.clone());

    if before.volume != after.volume
        && let Err(err) = control.volume_changed(&app.emitter).await
    {
        tracing::debug!(%err, "failed to emit Volume change");
    }
    if before.status != after.status
        && let Err(err) = control.status_changed(&app.emitter).await
    {
        tracing::debug!(%err, "failed to emit Status change");
    }
    if before.active_source != after.active_source
        && let Err(err) = control.active_source_changed(&app.emitter).await
    {
        tracing::debug!(%err, "failed to emit ActiveSource change");
    }
    if before.metadata != after.metadata
        && let Err(err) = control.metadata_changed(&app.emitter).await
    {
        tracing::debug!(%err, "failed to emit Metadata change");
    }
    if before.status != after.status
        || before.active_source != after.active_source
        || before.metadata != after.metadata
    {
        app.moved.notify_one();
    }
}

/// Emit `Control1.Suspended` if the flag moved.
///
/// Not only `Suspend`/`Resume` business: any activation claims the audio path
/// and so clears it. A control daemon that mirrors the property to decide
/// whether the device finished waking would otherwise never see it drop.
async fn publish_suspended(app: &AppState, before: bool) {
    if before == app.daemon.suspended().await {
        return;
    }
    let control = ControlService(app.clone());
    if let Err(err) = control.suspended_changed(&app.emitter).await {
        tracing::debug!(%err, "failed to emit Suspended change");
    }
}

/// Emit `Control1.SourceActivated`, telling control surfaces *why* a source
/// took the path.
///
/// A control daemon that wakes the device on playback needs the distinction:
/// waking because a person pressed a button should resume playback, waking
/// because a source started on its own should not, since it is already
/// playing. Inferring that from a `Status` change is a race.
async fn announce_activation(app: &AppState, source_id: &str, cause: ActivationCause) {
    if let Err(err) = app.emitter.source_activated(source_id, cause.as_u8()).await {
        tracing::debug!(%err, "failed to emit SourceActivated");
    }
}

/// Emit `Control1.SourcesChanged` if the list actually differs from `before`.
///
/// It carries the full list and goes to every control surface, so a plugin
/// that refreshes on a timer or after an unrelated device property — which is
/// the normal shape of a discovery-driven plugin — would otherwise wake every
/// client and re-serialise every descriptor for no change at all.
async fn emit_sources_changed(app: &AppState, before: &[SourceDescriptor]) {
    let sources = app.daemon.list_sources().await;
    if sources == before {
        return;
    }
    if let Err(err) = app.emitter.sources_changed(sources).await {
        tracing::debug!(%err, "failed to emit SourcesChanged");
    }
}

#[zbus::interface(name = "org.batahola.Daemon1")]
impl DaemonService {
    async fn register(
        &self,
        plugin_id: &str,
        version: ProtocolVersion,
        role: u8,
        sources: Vec<SourceDescriptor>,
    ) -> zbus::fdo::Result<RegistrationReply> {
        let before = self.0.daemon.snapshot().await;
        let sources_before = self.0.daemon.list_sources().await;
        let reply = self
            .0
            .daemon
            .register(plugin_id, version, role, sources)
            .await
            .map_err(register_to_fdo)?;
        publish_changes(&self.0, before).await;
        emit_sources_changed(&self.0, &sources_before).await;
        Ok(reply)
    }

    async fn unregister(&self, plugin_id: &str) {
        let before = self.0.daemon.snapshot().await;
        let sources_before = self.0.daemon.list_sources().await;
        self.0.daemon.unregister(plugin_id).await;
        publish_changes(&self.0, before).await;
        emit_sources_changed(&self.0, &sources_before).await;
    }

    async fn update_sources(&self, plugin_id: &str, sources: Vec<SourceDescriptor>) {
        let before = self.0.daemon.snapshot().await;
        let sources_before = self.0.daemon.list_sources().await;
        self.0.daemon.update_sources(plugin_id, sources).await;
        publish_changes(&self.0, before).await;
        emit_sources_changed(&self.0, &sources_before).await;
    }

    async fn announce_node(&self, plugin_id: &str, source_id: &str, node_id: u32) {
        let before = self.0.daemon.snapshot().await;
        self.0
            .daemon
            .announce_node(plugin_id, source_id, node_id)
            .await;
        publish_changes(&self.0, before).await;
    }

    async fn announce_node_match(
        &self,
        plugin_id: &str,
        source_id: &str,
        properties: HashMap<String, String>,
    ) {
        self.0
            .daemon
            .announce_node_match(plugin_id, source_id, properties.into_iter().collect())
            .await;
    }

    async fn report_metadata(&self, plugin_id: &str, source_id: &str, metadata_map: MetadataMap) {
        let _ = plugin_id;
        let before = self.0.daemon.snapshot().await;
        let changed = self
            .0
            .daemon
            .report_metadata(source_id, metadata::decode(&metadata_map))
            .await;
        if changed {
            publish_changes(&self.0, before).await;
        }
    }

    async fn report_status(&self, plugin_id: &str, source_id: &str, status: u8) {
        let _ = plugin_id;
        let before = self.0.daemon.snapshot().await;
        let changed = self
            .0
            .daemon
            .report_status(source_id, decode_status(status))
            .await;
        if changed {
            publish_changes(&self.0, before).await;
        }
    }

    async fn report_volume(&self, plugin_id: &str, source_id: &str, volume: f64) {
        let _ = plugin_id;
        let before = self.0.daemon.snapshot().await;
        let changed = self.0.daemon.report_volume(source_id, volume).await;
        if changed {
            publish_changes(&self.0, before).await;
        }
    }

    async fn request_activation(&self, plugin_id: &str, source_id: &str) -> bool {
        let _ = plugin_id;
        let before = self.0.daemon.snapshot().await;
        let was_suspended = self.0.daemon.suspended().await;
        let granted = self.0.daemon.request_activation(source_id).await;
        publish_changes(&self.0, before).await;
        publish_suspended(&self.0, was_suspended).await;
        if granted {
            announce_activation(&self.0, source_id, ActivationCause::PluginInitiated).await;
        }
        granted
    }
}

#[zbus::interface(name = "org.batahola.Control1")]
impl ControlService {
    async fn play(&self) {
        self.0.daemon.control_play().await;
    }

    async fn pause(&self) {
        self.0.daemon.control_pause().await;
    }

    async fn stop(&self) {
        self.0.daemon.control_stop().await;
    }

    async fn next(&self) {
        self.0.daemon.control_next().await;
    }

    async fn previous(&self) {
        self.0.daemon.control_previous().await;
        // Perhaps to the beginning of the same track.
        self.0.moved.notify_one();
    }

    async fn seek(&self, position_us: u64) {
        self.0.daemon.control_seek(position_us).await;
        self.0.moved.notify_one();
    }

    /// Activate a source and load an item within it — how a preset resolves.
    async fn activate_source_item(&self, source_id: &str, item_id: &str) -> zbus::fdo::Result<()> {
        // Published before the load, which may take seconds to connect to
        // something: whoever wakes the device on an activation can do so
        // meanwhile, and the activation stands even if the load fails.
        self.activate_source(source_id).await?;

        let before = self.0.daemon.snapshot().await;
        let loaded = self.0.daemon.load_item(source_id, item_id).await;
        publish_changes(&self.0, before).await;
        loaded.map_err(catalogue_to_fdo)
    }

    /// Release the audio path so the sink can close and the codec suspend.
    ///
    /// The device's power state belongs to whatever control daemon owns the
    /// amplifier and display; this is only the audio half of it.
    ///
    /// Replies once the active source has faded out and been paused and
    /// released, so a caller can power the amplifier down on the reply
    /// without cutting off audio that is still ramping down.
    async fn suspend(&self) {
        let before = self.0.daemon.snapshot().await;
        let was_suspended = self.0.daemon.suspended().await;
        self.0.daemon.suspend().await;
        settle(&self.0, "suspend").await;
        publish_changes(&self.0, before).await;
        publish_suspended(&self.0, was_suspended).await;
    }

    async fn resume(&self) {
        let before = self.0.daemon.snapshot().await;
        let was_suspended = self.0.daemon.suspended().await;
        self.0.daemon.resume().await;
        publish_changes(&self.0, before).await;
        publish_suspended(&self.0, was_suspended).await;
        if let Some(active) = self.0.daemon.active_source().await {
            announce_activation(&self.0, active.as_str(), ActivationCause::UserSelected).await;
        }
    }

    #[zbus(property)]
    async fn suspended(&self) -> bool {
        self.0.daemon.suspended().await
    }

    async fn activate_source(&self, source_id: &str) -> zbus::fdo::Result<()> {
        let before = self.0.daemon.snapshot().await;
        let was_suspended = self.0.daemon.suspended().await;
        self.0
            .daemon
            .activate_source(source_id)
            .await
            .map_err(denial_to_fdo)?;
        publish_changes(&self.0, before).await;
        publish_suspended(&self.0, was_suspended).await;
        announce_activation(&self.0, source_id, ActivationCause::UserSelected).await;
        Ok(())
    }

    async fn list_sources(&self) -> Vec<SourceDescriptor> {
        self.0.daemon.list_sources().await
    }

    // Catalogue queries. No `publish_changes` and no activation announcement:
    // unlike every verb above, these change nothing and take no audio path.
    async fn browse(&self, source_id: &str, path: &str) -> zbus::fdo::Result<Vec<MetadataMap>> {
        let items = self
            .0
            .daemon
            .browse(source_id, path)
            .await
            .map_err(catalogue_to_fdo)?;
        Ok(items.iter().map(metadata::encode).collect())
    }

    async fn search(
        &self,
        source_id: &str,
        query: &str,
        limit: u32,
    ) -> zbus::fdo::Result<Vec<MetadataMap>> {
        let items = self
            .0
            .daemon
            .search(source_id, query, limit)
            .await
            .map_err(catalogue_to_fdo)?;
        Ok(items.iter().map(metadata::encode).collect())
    }

    async fn add_item(
        &self,
        source_id: &str,
        path: &str,
        item: MetadataMap,
    ) -> zbus::fdo::Result<String> {
        self.0
            .daemon
            .add_item(source_id, path, &metadata::decode(&item))
            .await
            .map_err(catalogue_to_fdo)
    }

    async fn update_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
        changes: MetadataMap,
    ) -> zbus::fdo::Result<()> {
        self.0
            .daemon
            .update_item(source_id, path, item_id, &metadata::decode(&changes))
            .await
            .map_err(catalogue_to_fdo)
    }

    async fn remove_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
    ) -> zbus::fdo::Result<()> {
        self.0
            .daemon
            .remove_item(source_id, path, item_id)
            .await
            .map_err(catalogue_to_fdo)
    }

    #[zbus(property)]
    async fn volume(&self) -> f64 {
        self.0.daemon.volume().await
    }

    #[zbus(property)]
    async fn set_volume(&self, volume: f64) {
        self.0.daemon.set_volume(volume).await;
    }

    /// Bass cut in whole steps, `0` (flat) down to `-9`; out-of-range
    /// values are clamped.
    #[zbus(property)]
    async fn bass(&self) -> i32 {
        self.0.daemon.bass().await
    }

    #[zbus(property)]
    async fn set_bass(&self, bass: i32) {
        self.0.daemon.set_bass(bass).await;
    }

    /// What full volume stands for, `0.0` to `1.0`. Every volume is reduced
    /// in proportion and keeps its number. Not kept across restarts.
    #[zbus(property)]
    async fn max_volume(&self) -> f64 {
        self.0.daemon.max_volume().await
    }

    #[zbus(property)]
    async fn set_max_volume(&self, max: f64) {
        if self.0.daemon.set_max_volume(max).await {
            let app = self.0.clone();
            tokio::spawn(async move { app.daemon.glide_to_max_volume().await });
        }
    }

    #[zbus(property)]
    async fn muted(&self) -> bool {
        self.0.daemon.muted().await
    }

    #[zbus(property)]
    async fn set_muted(&self, muted: bool) {
        self.0.daemon.set_muted(muted).await;
    }

    #[zbus(property)]
    async fn status(&self) -> u8 {
        encode_status(self.0.daemon.status().await)
    }

    #[zbus(property)]
    async fn active_source(&self) -> String {
        self.0
            .daemon
            .active_source()
            .await
            .map(|s| s.to_string())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn metadata(&self) -> MetadataMap {
        metadata::encode(&self.0.daemon.metadata().await)
    }

    /// Emitted whenever the set of available sources changes.
    #[zbus(signal)]
    async fn sources_changed(
        signal_emitter: &SignalEmitter<'_>,
        sources: Vec<SourceDescriptor>,
    ) -> zbus::Result<()>;

    /// Emitted when a source takes the audio path, carrying why.
    ///
    /// See [`announce_activation`] for what a control surface does with it.
    #[zbus(signal)]
    async fn source_activated(
        signal_emitter: &SignalEmitter<'_>,
        source_id: &str,
        cause: u8,
    ) -> zbus::Result<()>;

    /// Where playback is, for an item that has a length. Emitted by
    /// [`report_position`]; in between it goes on by itself while playing.
    #[zbus(signal)]
    async fn position_changed(
        signal_emitter: &SignalEmitter<'_>,
        position_us: u64,
    ) -> zbus::Result<()>;
}

/// The plugin bus name prefix, from [`batahola_core::PluginId::bus_name`].
/// Deriving the id from the name avoids needing a bus-name-to-plugin lookup
/// in [`Registry`], which does not otherwise need to support one.
const PLUGIN_BUS_NAME_PREFIX: &str = "org.batahola.Plugin.";

/// Upper bound on waiting for fades to finish and their sources to be paused
/// and released. Well above any sensible crossfade; it only matters when a
/// plugin stops answering, and then the caller should not wait forever.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Wait for in-flight fades and their completions, bounded by
/// [`SETTLE_TIMEOUT`].
async fn settle(app: &AppState, why: &str) {
    if tokio::time::timeout(SETTLE_TIMEOUT, app.daemon.settle())
        .await
        .is_err()
    {
        tracing::warn!(why, timeout = ?SETTLE_TIMEOUT, "fades did not settle in time");
    }
}

fn plugin_id_from_bus_name(name: &str) -> Option<PluginId> {
    name.strip_prefix(PLUGIN_BUS_NAME_PREFIX).map(PluginId::new)
}

/// Treat a plugin's bus name losing its owner as an unregister: a crashed
/// plugin cannot tell the daemon it is gone, and its source must not keep
/// holding the audio path.
async fn watch_liveness(connection: Connection, app: AppState) {
    let dbus = match zbus::fdo::DBusProxy::new(&connection).await {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::error!(%err, "cannot watch plugin liveness: no DBus proxy");
            return;
        }
    };
    let mut changes = match dbus.receive_name_owner_changed().await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::error!(%err, "cannot subscribe to NameOwnerChanged");
            return;
        }
    };

    while let Some(signal) = changes.next().await {
        let Ok(args) = signal.args() else { continue };
        if args.new_owner.is_some() {
            continue; // gained or renamed, not a loss
        }
        let Some(plugin_id) = plugin_id_from_bus_name(args.name.as_str()) else {
            continue;
        };

        tracing::info!(plugin = %plugin_id, "plugin bus name lost owner; unregistering");
        let before = app.daemon.snapshot().await;
        let sources_before = app.daemon.list_sources().await;
        app.daemon.unregister(plugin_id.as_str()).await;
        publish_changes(&app, before).await;
        emit_sources_changed(&app, &sources_before).await;
    }
}

/// Advance the crossfade driver on a fixed tick while ramps are in flight,
/// independent of every other activity on the bus.
///
/// Between transitions the task sleeps until a ramp is started rather than
/// ticking idly: on a single slow core 100 empty wakeups a second, each
/// taking the backend lock, cost several percent of the CPU around the clock.
async fn tick_fades(app: AppState) {
    loop {
        app.daemon.wait_for_fades().await;
        let mut interval = tokio::time::interval(fade::TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if app.daemon.tick_fades_at(Instant::now()).await {
                break;
            }
        }
    }
}

/// How often to look for announced node matches that have found their node.
///
/// Slower than the fade tick on purpose: this is a device appearing in the
/// graph, which happens on human timescales, and each poll takes two locks.
const NODE_MATCH_POLL: Duration = Duration::from_millis(100);

/// Attach sources whose node appeared after it was announced.
///
/// A plugin that names its node by property match — Bluetooth, aux — usually
/// announces before the node exists, because BlueZ creates it as the device
/// connects. Without this the source would register, be granted the audio
/// path, and stay silent forever.
async fn tick_node_matches(app: AppState) {
    let mut interval = tokio::time::interval(NODE_MATCH_POLL);
    loop {
        interval.tick().await;
        app.daemon.poll_node_matches().await;
    }
}

/// How often to say where playback is while it just goes on. It corrects what
/// control surfaces make of the time, and is how they learn that someone
/// moved on a phone, which sends no word of it.
const POSITION_INTERVAL: Duration = Duration::from_secs(5);

/// How long after a change to look again: a phone announces the next track
/// before it says where in it it is.
const POSITION_SETTLED: Duration = Duration::from_secs(1);

/// Emit `PositionChanged` when playback starts, stops or moves, and now and
/// then while it goes on.
async fn report_position(app: AppState) {
    let mut again = None;
    loop {
        let changed = tokio::select! {
            () = app.moved.notified() => true,
            () = async {
                match again {
                    Some(wait) => tokio::time::sleep(wait).await,
                    None => std::future::pending().await,
                }
            } => false,
        };
        let position = app.daemon.position().await;
        if let Some(position_us) = position
            && let Err(err) = ControlService::position_changed(&app.emitter, position_us).await
        {
            tracing::debug!(%err, "failed to emit PositionChanged");
        }
        again = if changed {
            Some(POSITION_SETTLED)
        } else {
            (position.is_some() && app.daemon.status().await == PlaybackStatus::Playing)
                .then_some(POSITION_INTERVAL)
        };
    }
}

/// Open the bus named by [`DEFAULT_BUS_ADDRESS_ENV`], or the session bus.
async fn connect() -> anyhow::Result<Connection> {
    let address = std::env::var(DEFAULT_BUS_ADDRESS_ENV).ok();
    let builder = match address {
        Some(address) => connection::Builder::address(address.as_str()),
        None => connection::Builder::session(),
    };
    Ok(builder.build().await?)
}

async fn shutdown_signal() {
    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(err) => {
                tracing::warn!(%err, "cannot listen for SIGTERM; SIGINT only");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// Connect, export both interfaces, and serve until shutdown.
pub(crate) async fn serve(
    backend: Box<dyn AudioBackend>,
    registry: Registry,
    config: DaemonConfig,
) -> anyhow::Result<()> {
    let connection = connect().await?;
    let link = BusPluginLink::new(connection.clone());
    let store = VolumeStore::from_environment();
    if store.is_none() {
        tracing::info!("no state directory; the master volume is not kept across restarts");
    }
    let startup = config
        .volume
        .startup_volume(store.as_ref().and_then(VolumeStore::load))?;
    tracing::info!(volume = startup.get(), "starting volume");
    let mut daemon = DaemonState::new(registry, backend, link, config.routing.crossfade.curve)
        .with_startup_volume(startup)
        .with_source_volume_rendered(config.volume.render_source_volume)
        .with_overlap(config.routing.overlap);
    if let Some(store) = store {
        daemon = daemon.with_volume_store(store);
    }
    if let Some(store) = BassStore::from_environment() {
        daemon = daemon.with_bass_store(store);
    }
    let daemon = Arc::new(daemon);
    daemon.apply_master_volume().await;
    daemon.apply_bass().await;
    let emitter = SignalEmitter::new(&connection, DAEMON_OBJECT_PATH)?.into_owned();
    let app = AppState {
        daemon,
        emitter,
        moved: Arc::default(),
    };

    connection
        .object_server()
        .at(DAEMON_OBJECT_PATH, DaemonService(app.clone()))
        .await?;
    connection
        .object_server()
        .at(DAEMON_OBJECT_PATH, ControlService(app.clone()))
        .await?;
    // Only now: a call that arrives under the name before the interfaces are
    // there is never answered, and a plugin starting along with the daemon
    // would wait for its registration forever.
    connection.request_name(DAEMON_BUS_NAME).await?;

    tokio::spawn(watch_liveness(connection.clone(), app.clone()));
    tokio::spawn(tick_fades(app.clone()));
    tokio::spawn(tick_node_matches(app.clone()));
    tokio::spawn(report_position(app.clone()));

    tracing::info!(bus = DAEMON_BUS_NAME, "daemon ready");
    shutdown_signal().await;

    // Fade whatever is playing into pause before exiting. The links are
    // created to linger, so a daemon that just exited would leave the source
    // playing on, unmanaged, until its plugin or PipeWire went away and cut
    // it off. The fade task keeps running until this returns.
    tracing::info!("shutting down; fading out");
    let before = app.daemon.snapshot().await;
    app.daemon.suspend().await;
    settle(&app, "shutdown").await;
    publish_changes(&app, before).await;
    tracing::info!("audio released; exiting");
    Ok(())
}
