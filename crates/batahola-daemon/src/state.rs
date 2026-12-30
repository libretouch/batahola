//! Shared state and the operations both bus interfaces call into.
//!
//! Deliberately free of D-Bus. Calls into a plugin's `Source1` interface go
//! through [`PluginLink`] instead of a concrete `zbus` proxy, so grant
//! execution — the part with genuinely tricky behaviour — is testable
//! against a recording fake, exactly as [`crate::registry`] is testable
//! without a bus.
//!
//! # The deadlock this exists to avoid
//!
//! The daemon calls into a plugin (`Source1.Activate`) while that plugin may
//! call back into the daemon (`Daemon1.AnnounceNode`) with the call still
//! outstanding. Every method here follows the same shape: lock what is
//! needed, copy out a decision, drop the lock, *then* make any outbound call
//! through [`PluginLink`]. No lock is ever held across an `.await` on
//! [`PluginLink`].

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use batahola_audio::{
    AudioBackend, CrossfadeConfig, CrossfadeCurve, NodeId, StreamHandle, plan_resampling,
};
use batahola_core::{
    ActivationCause, MixMode, PlaybackStatus, PluginId, SourceId, StreamFormat, TrackMetadata,
    Volume, capability::PluginRole,
};
use batahola_ipc::{
    PROTOCOL_VERSION, SourceDescriptor,
    wire::{ProtocolVersion, RegistrationReply},
};
use tokio::sync::{Mutex, Notify};

use crate::bass::{self, BassStore};
use crate::volume_store::VolumeStore;
use crate::{
    fade::{FadeDriver, FadeOutCompletion},
    registry::{Denial, RegisteredPlugin, Registry, Routing},
};

/// A call the daemon makes into a plugin's `Source1` interface, abstracted so
/// grant execution is testable without a bus. [`crate::service::BusPluginLink`]
/// is the production implementation.
#[async_trait]
pub trait PluginLink: std::fmt::Debug + Send + Sync {
    async fn activate(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        cause: ActivationCause,
    ) -> Result<(), LinkError>;
    async fn deactivate(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn play(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn pause(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn stop(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn next(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn previous(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError>;
    async fn seek(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        position_us: u64,
    ) -> Result<(), LinkError>;
    /// Where playback is within the loaded item, in microseconds.
    async fn position(&self, plugin: &PluginId, source: &SourceId) -> Result<u64, LinkError>;
    /// Load a specific item within a source. Used by presets, where a control
    /// surface names both the source and what to play from it.
    async fn load(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        item_id: &str,
    ) -> Result<(), LinkError>;
    /// List a container within a source's catalogue.
    ///
    /// Unlike every method above, the result is returned to the caller rather
    /// than logged and dropped: a control surface must be able to tell an
    /// empty container apart from a failed listing.
    async fn browse(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
    ) -> Result<Vec<TrackMetadata>, LinkError>;
    async fn search(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, LinkError>;
    async fn add_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item: &TrackMetadata,
    ) -> Result<String, LinkError>;
    async fn update_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
        changes: &TrackMetadata,
    ) -> Result<(), LinkError>;
    async fn remove_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
    ) -> Result<(), LinkError>;
    async fn set_volume(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        volume: Volume,
    ) -> Result<(), LinkError>;
}

#[async_trait]
impl<T: PluginLink + ?Sized> PluginLink for std::sync::Arc<T> {
    async fn activate(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        cause: ActivationCause,
    ) -> Result<(), LinkError> {
        (**self).activate(plugin, source, cause).await
    }

    async fn deactivate(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).deactivate(plugin, source).await
    }

    async fn play(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).play(plugin, source).await
    }

    async fn pause(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).pause(plugin, source).await
    }

    async fn stop(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).stop(plugin, source).await
    }

    async fn next(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).next(plugin, source).await
    }

    async fn previous(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
        (**self).previous(plugin, source).await
    }

    async fn seek(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        position_us: u64,
    ) -> Result<(), LinkError> {
        (**self).seek(plugin, source, position_us).await
    }

    async fn position(&self, plugin: &PluginId, source: &SourceId) -> Result<u64, LinkError> {
        (**self).position(plugin, source).await
    }

    async fn load(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        item_id: &str,
    ) -> Result<(), LinkError> {
        (**self).load(plugin, source, item_id).await
    }

    async fn browse(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
    ) -> Result<Vec<TrackMetadata>, LinkError> {
        (**self).browse(plugin, source, path).await
    }

    async fn search(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, LinkError> {
        (**self).search(plugin, source, query, limit).await
    }

    async fn add_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item: &TrackMetadata,
    ) -> Result<String, LinkError> {
        (**self).add_item(plugin, source, path, item).await
    }

    async fn update_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
        changes: &TrackMetadata,
    ) -> Result<(), LinkError> {
        (**self)
            .update_item(plugin, source, path, item_id, changes)
            .await
    }

    async fn remove_item(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        path: &str,
        item_id: &str,
    ) -> Result<(), LinkError> {
        (**self).remove_item(plugin, source, path, item_id).await
    }

    async fn set_volume(
        &self,
        plugin: &PluginId,
        source: &SourceId,
        volume: Volume,
    ) -> Result<(), LinkError> {
        (**self).set_volume(plugin, source, volume).await
    }
}

/// A failed call into a plugin. Always logged and swallowed — a plugin that
/// does not answer must not wedge the daemon.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct LinkError {
    pub kind: LinkErrorKind,
    pub message: String,
}

/// What a control surface can act on; everything else is only a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkErrorKind {
    /// The plugin rejected the request's content.
    Invalid,
    /// The plugin knows no such item or path.
    NotFound,
    Failed,
}

#[cfg(test)]
impl LinkError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            kind: LinkErrorKind::Failed,
            message: message.into(),
        }
    }
}

/// Why a catalogue query failed.
///
/// Distinct from [`Denial`], which is about arbitration: browsing takes no
/// audio path and is never refused by routing policy. The two cases are
/// separated because they mean different things to a control surface — one is
/// a stale source list, the other a plugin that could not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogueError {
    #[error("no such source")]
    UnknownSource,
    /// The plugin was reached but refused or failed. Carries its message,
    /// which is the only place a `NotSupported` from a source that never
    /// declared `BROWSE` survives.
    #[error("{0}")]
    Link(LinkError),
}

/// Why `Register` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterError {
    InvalidPluginId,
    ProtocolMismatch,
}

/// How long a source may take to say where it is.
const POSITION_TIMEOUT: Duration = Duration::from_secs(2);

/// State published on `Control1`, kept separately from [`Registry`] because it
/// mixes things the registry does not track (volume, mute, metadata) with a
/// copy of things it does (the active source), refreshed whenever the
/// registry's own view can change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Published {
    pub status: PlaybackStatus,
    pub active_source: Option<SourceId>,
    pub metadata: TrackMetadata,
    pub volume: Volume,
    pub muted: bool,
}

impl Published {
    /// The volume actually sent to the graph, accounting for mute.
    fn effective_volume(&self) -> Volume {
        if self.muted {
            Volume::MUTED
        } else {
            self.volume
        }
    }
}

/// What the speaker is set to.
#[derive(Debug)]
struct Output {
    /// The volume asked for, once there is one.
    volume: Option<Volume>,
    /// The part of it that is heard, on its way to `target`.
    scale: f32,
    /// What full volume stands for; see [`DaemonState::set_max_volume`].
    target: f32,
    gliding: bool,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            volume: None,
            scale: 1.0,
            target: 1.0,
            gliding: false,
        }
    }
}

/// How a new [`Output::target`] is approached: the whole range takes 2 s.
const GLIDE_STEP: f32 = 0.025;
const GLIDE_INTERVAL: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 50 });

/// Everything the two bus interfaces need, guarded by its own lock so a
/// handler only ever holds the one mutex its current step requires.
#[derive(Debug)]
pub struct DaemonState<L: PluginLink> {
    registry: Mutex<Registry>,
    backend: Mutex<Box<dyn AudioBackend>>,
    fade: Mutex<FadeDriver>,
    /// Woken whenever a ramp is started, so the fade task can sleep while
    /// nothing is ramping instead of ticking (and taking the backend lock)
    /// every [`crate::fade::TICK`] around the clock.
    fade_wake: Notify,
    /// Fade-out completions taken from the driver whose pause, deactivate and
    /// detach have not finished yet. The driver is idle as soon as a ramp
    /// ends, but the source is only released once its completion has run;
    /// [`Self::settle`] waits for both.
    completions_in_flight: AtomicUsize,
    /// Woken when the driver goes idle or a completion finishes.
    settled: Notify,
    /// The stream currently attached for a source, if its node has been
    /// announced and linked. Absent while a source is active but its plugin
    /// has not yet announced a node.
    streams: Mutex<BTreeMap<SourceId, StreamHandle>>,
    /// Property-match announcements, by the source that made them.
    ///
    /// Kept so a match the backend resolves *later* — a phone whose node BlueZ
    /// creates a moment after the plugin announced it — can be mapped back to
    /// the source that asked for it. See [`Self::poll_node_matches`].
    node_matches: Mutex<BTreeMap<SourceId, BTreeMap<String, String>>>,
    published: Mutex<Published>,
    /// The last metadata of every source, active or not.
    reported_metadata: Mutex<BTreeMap<SourceId, TrackMetadata>>,
    /// Whether the audio path has been released for device standby.
    ///
    /// A control daemon owns the device's power state; this is only the audio
    /// half of it, so the sink can close and the codec can suspend.
    suspended: Mutex<bool>,
    /// What was active when suspended, so resume can restore it.
    resume_source: Mutex<Option<SourceId>>,
    /// The speaker's own volume: what an ordinary source plays at. Kept
    /// apart from `published.volume`, which follows a source that owns its
    /// volume (a phone's slider) while that source is active, so switching
    /// back to an ordinary source restores this level instead of inheriting
    /// the phone's.
    master: Mutex<Volume>,
    /// Where `master` survives restarts; `None` keeps it in memory only.
    volume_store: Option<VolumeStore>,
    /// The bass setting (see [`bass`]). Held across a whole change, so two
    /// changes glide one after the other instead of interleaving.
    bass: Mutex<i32>,
    /// Where `bass` survives restarts; `None` keeps it in memory only.
    bass_store: Option<BassStore>,
    /// See [`Output`].
    output: Mutex<Output>,
    /// See `VolumeConfig::render_source_volume`.
    render_source_volume: bool,
    /// See `RoutingConfig::overlap`.
    overlap: bool,
    link: L,
    /// Ramp shape for every transition. Configurable per plugin only in
    /// duration, never in curve — see `DaemonConfig::crossfade_for`.
    curve: CrossfadeCurve,
}

impl<L: PluginLink> DaemonState<L> {
    #[must_use]
    pub fn new(
        registry: Registry,
        backend: Box<dyn AudioBackend>,
        link: L,
        curve: CrossfadeCurve,
    ) -> Self {
        Self {
            registry: Mutex::new(registry),
            backend: Mutex::new(backend),
            fade: Mutex::new(FadeDriver::new()),
            fade_wake: Notify::new(),
            completions_in_flight: AtomicUsize::new(0),
            settled: Notify::new(),
            streams: Mutex::new(BTreeMap::new()),
            node_matches: Mutex::new(BTreeMap::new()),
            reported_metadata: Mutex::new(BTreeMap::new()),
            published: Mutex::new(Published::default()),
            suspended: Mutex::new(false),
            resume_source: Mutex::new(None),
            master: Mutex::new(Volume::default()),
            volume_store: None,
            bass: Mutex::new(bass::BASS_MAX),
            bass_store: None,
            output: Mutex::new(Output::default()),
            render_source_volume: false,
            overlap: true,
            link,
            curve,
        }
    }

    /// Keep the master volume in `store` from now on. The level to start
    /// at is set with [`Self::with_startup_volume`].
    #[must_use]
    pub fn with_volume_store(mut self, store: VolumeStore) -> Self {
        self.volume_store = Some(store);
        self
    }

    /// Keep the bass setting in `store`, starting from what it holds.
    #[must_use]
    pub fn with_bass_store(mut self, store: BassStore) -> Self {
        if let Some(level) = store.load() {
            *self.bass.get_mut() = level;
        }
        self.bass_store = Some(store);
        self
    }

    /// Start at `volume`, before anything is applied.
    #[must_use]
    pub fn with_startup_volume(mut self, volume: Volume) -> Self {
        *self.master.get_mut() = volume;
        self.published.get_mut().volume = volume;
        self
    }

    /// See `VolumeConfig::render_source_volume`.
    #[must_use]
    pub fn with_source_volume_rendered(mut self, render: bool) -> Self {
        self.render_source_volume = render;
        self
    }

    /// See `RoutingConfig::overlap`.
    #[must_use]
    pub fn with_overlap(mut self, overlap: bool) -> Self {
        self.overlap = overlap;
        self
    }

    /// Apply the master volume once at startup, before any source plays, so
    /// the speaker never runs at whatever level the session manager brings.
    pub async fn apply_master_volume(&self) {
        let effective = self.published.lock().await.effective_volume();
        self.set_backend_master(effective).await;
    }

    /// Apply the bass setting once at startup.
    pub async fn apply_bass(&self) {
        let level = *self.bass.lock().await;
        self.set_backend_bass(bass::weight(level)).await;
    }

    #[must_use]
    pub async fn bass(&self) -> i32 {
        *self.bass.lock().await
    }

    /// Change the bass setting (clamped into range), gliding there in a few
    /// short steps, and keep it.
    pub async fn set_bass(&self, level: i32) {
        let level = bass::clamp(level);
        let mut current = self.bass.lock().await;
        if *current == level {
            return;
        }
        let from = bass::weight(*current);
        *current = level;
        if let Some(store) = &self.bass_store
            && let Err(err) = store.save(level)
        {
            tracing::warn!(%err, "failed to save the bass setting");
        }
        let steps = bass::ramp(from, bass::weight(level));
        let last = steps.len() - 1;
        for (i, weight) in steps.into_iter().enumerate() {
            self.set_backend_bass(weight).await;
            if i < last {
                tokio::time::sleep(bass::RAMP_STEP).await;
            }
        }
    }

    async fn set_backend_bass(&self, weight: f32) {
        let mut backend = self.backend.lock().await;
        if let Err(err) = backend.set_filter_controls(&bass::controls(weight)) {
            tracing::warn!(%err, "failed to set the bass filter");
        }
    }

    /// The sink rate quoted to a newly registering plugin.
    pub async fn sink_rate_hz(&self) -> u32 {
        self.backend.lock().await.sink_rate().get()
    }

    // --- Daemon1 -----------------------------------------------------

    pub async fn register(
        &self,
        plugin_id: &str,
        version: ProtocolVersion,
        role: u8,
        sources: Vec<SourceDescriptor>,
    ) -> Result<RegistrationReply, RegisterError> {
        let id = PluginId::new(plugin_id);
        if !id.is_valid() {
            return Err(RegisterError::InvalidPluginId);
        }
        if version.major != PROTOCOL_VERSION.major {
            return Err(RegisterError::ProtocolMismatch);
        }

        let sink_rate = self.sink_rate_hz().await;
        {
            let mut registry = self.registry.lock().await;
            registry.add_plugin(RegisteredPlugin {
                id: id.clone(),
                role: PluginRole::from_bits_truncate(role),
                bus_name: id.bus_name(),
            });
            registry.set_sources(&id, sources);
        }
        self.resync_active().await;

        Ok(RegistrationReply {
            daemon_version: PROTOCOL_VERSION,
            sink_rate,
            target_node: String::new(),
        })
    }

    pub async fn unregister(&self, plugin_id: &str) {
        let id = PluginId::new(plugin_id);
        let owned = self.sources_owned_by(&id).await;

        {
            self.registry.lock().await.remove_plugin(&id);
        }
        for source in &owned {
            self.detach_now(source).await;
        }
        self.resync_active().await;
    }

    pub async fn update_sources(&self, plugin_id: &str, sources: Vec<SourceDescriptor>) {
        let id = PluginId::new(plugin_id);
        let before = self.sources_owned_by(&id).await;
        {
            self.registry.lock().await.set_sources(&id, sources);
        }
        let after = self.sources_owned_by(&id).await;
        // A source that disappeared from this refresh releases whatever it
        // held, same as an outright unregister of just that one source.
        for source in before.iter().filter(|s| !after.contains(s)) {
            self.detach_now(source).await;
        }
        self.resync_active().await;
    }

    /// Record the node a plugin created for `source_id`. If that source is
    /// currently audible, attach it and start the fade-in.
    pub async fn announce_node(&self, plugin_id: &str, source_id: &str, node_id: u32) {
        let _ = plugin_id; // the source id alone identifies the entry to update
        let source = SourceId::new(source_id);
        let audible = {
            let mut registry = self.registry.lock().await;
            if !registry.set_node(&source, node_id) {
                return;
            }
            registry.audible().contains(&source)
        };
        if audible {
            self.attach_and_fade_in(&source, NodeId(node_id)).await;
        }
    }

    /// Record a property-match announcement and try to resolve it now.
    ///
    /// Used by sources whose node someone else created — BlueZ's A2DP node,
    /// an ALSA capture device — so the plugin never learns an id. If the node
    /// is not in the graph yet, the query stays registered with the backend
    /// and [`Self::poll_node_matches`] picks it up when it appears.
    pub async fn announce_node_match(
        &self,
        plugin_id: &str,
        source_id: &str,
        properties: BTreeMap<String, String>,
    ) {
        let source = SourceId::new(source_id);
        self.node_matches
            .lock()
            .await
            .insert(source.clone(), properties.clone());

        // Resolving registers the query with the backend as a side effect when
        // it does not match, which is what makes the polling path work.
        let resolved = { self.backend.lock().await.resolve_node(&properties) };

        if let Some(node) = resolved {
            tracing::info!(
                plugin = plugin_id,
                source = source_id,
                node = node.0,
                ?properties,
                "node match resolved"
            );
            self.announce_node(plugin_id, source_id, node.0).await;
        } else {
            tracing::info!(
                plugin = plugin_id,
                source = source_id,
                ?properties,
                "node match registered; no node in the graph matches it yet"
            );
        }
    }

    /// Let go of nodes that have left the graph, and look for the ones that
    /// took their place.
    ///
    /// A phone's node goes when it pauses and comes back when it plays, often
    /// with the same id. Held on to, the new one would pass for attached and
    /// stay silent.
    async fn forget_vanished_nodes(&self) {
        let vanished = { self.backend.lock().await.take_vanished() };
        for (node, reused) in vanished {
            let attached = {
                let streams = self.streams.lock().await;
                streams
                    .iter()
                    .find(|(_, handle)| handle.node == node)
                    .map(|(source, _)| source.clone())
            };
            if let Some(source) = attached {
                tracing::debug!(%source, node = node.0, "the attached node is gone");
                self.detach_now(&source).await;
            }

            let Some(source) = ({ self.registry.lock().await.clear_node(node.0) }) else {
                continue;
            };
            let query = { self.node_matches.lock().await.get(&source).cloned() };
            let next = match query {
                // Finding nothing leaves the query with the backend, for
                // `take_newly_matched`.
                Some(query) => self.backend.lock().await.resolve_node(&query),
                // Its plugin has announced the node that has the id now.
                None => reused.then_some(node),
            };
            if let Some(next) = next {
                self.announce_node("", source.as_str(), next.0).await;
            }
        }
    }

    /// Attach any registered match that has since found its node.
    ///
    /// Polled by the service tick. This is the path a phone connecting after
    /// its source was announced takes, and the reason `announce_node_match`
    /// finding nothing is not a failure.
    pub async fn poll_node_matches(&self) {
        self.forget_vanished_nodes().await;

        let newly = { self.backend.lock().await.take_newly_matched() };
        for (query, node) in newly {
            // Map the query back to whichever source registered it.
            let source = {
                let matches = self.node_matches.lock().await;
                matches
                    .iter()
                    .find(|(_, props)| **props == query)
                    .map(|(source, _)| source.clone())
            };

            let Some(source) = source else {
                tracing::debug!(
                    ?query,
                    node = node.0,
                    "matched node has no source; ignoring"
                );
                continue;
            };

            tracing::info!(%source, node = node.0, "node match resolved late");
            let plugin = {
                let registry = self.registry.lock().await;
                registry
                    .source(&source)
                    .map(|entry| entry.plugin.to_string())
            };
            let plugin = plugin.unwrap_or_default();
            self.announce_node(&plugin, source.as_str(), node.0).await;
        }

        // A node's registry properties can arrive before its ports.  In that
        // ordering announce_node records the id, but attach cannot create any
        // links yet.  Port arrivals do not produce another node match, so
        // retry every audible node that is still missing its stream.  Once
        // attach succeeds the streams entry makes subsequent polls no-ops.
        let attached: Vec<SourceId> = self.streams.lock().await.keys().cloned().collect();
        let retry = {
            let registry = self.registry.lock().await;
            registry
                .audible()
                .into_iter()
                .filter(|source| !attached.contains(source))
                .filter_map(|source| {
                    registry
                        .source(&source)
                        .and_then(|entry| entry.node_id)
                        .map(|node| (source, NodeId(node)))
                })
                .collect::<Vec<_>>()
        };
        for (source, node) in retry {
            self.attach_and_fade_in(&source, node).await;
        }
    }

    /// Store metadata, and report whether it belongs to the currently active
    /// source (in which case `Control1.Metadata` changed).
    pub async fn report_metadata(&self, source_id: &str, metadata: TrackMetadata) -> bool {
        let source = SourceId::new(source_id);
        // Kept first, then checked: a source that starts by itself describes
        // its track before it asks for the path, and gets it published once
        // it holds it.
        self.reported_metadata
            .lock()
            .await
            .insert(source.clone(), metadata.clone());
        let is_active = { self.registry.lock().await.active() == Some(&source) };
        if is_active {
            self.published.lock().await.metadata = metadata;
        }
        is_active
    }

    /// Apply a status report from a `REMOTE_DRIVEN` source, if it is the
    /// active one. Reports from anything else are not authoritative and are
    /// ignored, per the interface contract.
    pub async fn report_status(&self, source_id: &str, status: PlaybackStatus) -> bool {
        let source = SourceId::new(source_id);
        if status == PlaybackStatus::Stopped {
            self.reported_metadata.lock().await.remove(&source);
        }
        let applies = {
            let registry = self.registry.lock().await;
            registry.active() == Some(&source)
                && registry
                    .source(&source)
                    .is_some_and(|entry| entry.capabilities().is_remote_driven())
        };
        if applies {
            self.published.lock().await.status = status;
        }
        applies
    }

    /// Apply a volume report from the active source when that source owns
    /// volume. This updates control surfaces without echoing the value back to
    /// the plugin that originated it.
    pub async fn report_volume(&self, source_id: &str, volume: f64) -> bool {
        let source = SourceId::new(source_id);
        let applies = {
            let registry = self.registry.lock().await;
            registry.active() == Some(&source)
                && registry
                    .source(&source)
                    .is_some_and(|entry| entry.capabilities().owns_volume())
        };
        if applies && volume.is_finite() {
            #[allow(clippy::cast_possible_truncation)]
            let volume = Volume::saturating(volume as f32);
            let mut published = self.published.lock().await;
            // Muting an OWN_VOLUME source sends zero to it. Ignore that
            // reflected transport value so unmute can restore the remembered
            // level instead of permanently replacing it with zero.
            if published.muted {
                return false;
            }
            published.volume = volume;
            drop(published);
            if self.render_source_volume {
                // The source's volume is the system volume: render and keep it.
                self.remember_master(volume).await;
                self.set_backend_master(volume).await;
            }
            return true;
        }
        false
    }

    /// A plugin claiming the path. Returns whether it was granted.
    pub async fn request_activation(&self, source_id: &str) -> bool {
        let source = SourceId::new(source_id);
        let routing = { self.registry.lock().await.activate_by_plugin(&source) };
        let granted = self.carry_out(routing).await.is_ok();
        if granted {
            // A source that started on its own has taken the path, so the
            // path is no longer released. Staying "suspended" here would
            // describe a device that is audibly playing as one whose audio is
            // shut down, and would leave the control daemon waiting for a
            // wake that already happened.
            self.wake().await;
        }
        granted
    }

    // --- Control1 ------------------------------------------------------

    pub async fn activate_source(&self, source_id: &str) -> Result<(), Denial> {
        let source = SourceId::new(source_id);
        // A person selecting a source implicitly wakes the device: staying
        // suspended would activate the source and then hold nothing.
        self.wake().await;
        let routing = { self.registry.lock().await.activate_by_user(&source) };
        self.carry_out(routing).await
    }

    /// Clear the suspended flag because something has claimed the audio path.
    ///
    /// The source being activated right now is the one to restore, so the
    /// remembered pre-suspend source is dropped with it. Returns whether the
    /// daemon had in fact been suspended, so the caller can decide whether
    /// `Control1.Suspended` needs an emission.
    async fn wake(&self) -> bool {
        let was_suspended = { std::mem::replace(&mut *self.suspended.lock().await, false) };
        if was_suspended {
            *self.resume_source.lock().await = None;
        }
        was_suspended
    }

    /// Load a specific item of a source: the second half of
    /// `Control1.ActivateSourceItem`, after [`Self::activate_source`].
    ///
    /// Its failure is reported, unlike a transport command's: whoever picked
    /// the item is waiting for it, and only the plugin knows why it cannot
    /// play.
    pub async fn load_item(&self, source_id: &str, item_id: &str) -> Result<(), CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        let result = self.link.load(&plugin, &source, item_id).await;
        log_link_error(result.clone(), "load", &source);
        result.map_err(CatalogueError::Link)
    }

    /// Whether the audio path is currently released.
    pub async fn suspended(&self) -> bool {
        *self.suspended.lock().await
    }

    /// Release the audio path entirely, for device standby.
    ///
    /// Fades everything out, pauses it once silent, deactivates it, and drops
    /// every link so the sink can close and the codec can suspend. Returns
    /// when the fades have *started*; [`Self::settle`] waits for them to
    /// finish. Distinct from `Stop`, which leaves
    /// the source selected and linked — on a device whose amplifier powers
    /// down in standby, an open sink keeps the DAC clock running and defeats
    /// the point.
    ///
    /// Remembers what was active so [`Self::resume`] can put it back.
    pub async fn suspend(&self) {
        if *self.suspended.lock().await {
            return;
        }

        let stopping = { self.registry.lock().await.deactivate_all() };
        let previous = stopping.first().map(|(source, _)| source.clone());

        let now = Instant::now();
        for (source, _) in &stopping {
            self.begin_stop(source, now, true).await;
        }

        *self.resume_source.lock().await = previous;
        *self.suspended.lock().await = true;

        {
            let mut published = self.published.lock().await;
            published.active_source = None;
            published.status = PlaybackStatus::Stopped;
            published.metadata = TrackMetadata::default();
        }

        tracing::info!(sources = stopping.len(), "suspended; audio path released");
    }

    /// Re-acquire the audio path, reactivating whatever was active when
    /// suspended.
    ///
    /// The reactivation is `UserSelected`, because resuming is something a
    /// person asked for — a source whose backend can be told to start should
    /// be told to.
    pub async fn resume(&self) {
        if !*self.suspended.lock().await {
            return;
        }
        *self.suspended.lock().await = false;

        let previous = { self.resume_source.lock().await.take() };
        let Some(source) = previous else {
            tracing::info!("resumed; nothing was active to restore");
            return;
        };

        // The source may have vanished while suspended — a phone that
        // disconnected, a plugin that was restarted.
        let known = { self.registry.lock().await.source(&source).is_some() };
        if !known {
            tracing::info!(%source, "resumed; the previously active source is gone");
            return;
        }

        tracing::info!(%source, "resumed; restoring the previously active source");
        let routing = { self.registry.lock().await.activate_by_user(&source) };
        let _ = self.carry_out(routing).await;
    }

    pub async fn list_sources(&self) -> Vec<SourceDescriptor> {
        self.registry.lock().await.descriptors()
    }

    /// List a container within a source's catalogue.
    ///
    /// Takes an explicit source rather than acting on the active one, because
    /// browsing is how a source gets chosen: requiring it to be active first
    /// would mean interrupting playback to look at a list. It also touches no
    /// routing state at all — no grant, no fade, no node.
    pub async fn browse(
        &self,
        source_id: &str,
        path: &str,
    ) -> Result<Vec<TrackMetadata>, CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        self.link
            .browse(&plugin, &source, path)
            .await
            .map_err(CatalogueError::Link)
    }

    /// Search within a source, capped at `limit` results.
    pub async fn search(
        &self,
        source_id: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        self.link
            .search(&plugin, &source, query, limit)
            .await
            .map_err(CatalogueError::Link)
    }

    /// Add an item to one of a source's writable containers.
    ///
    /// Like browsing, the edits name their source, touch no routing state and
    /// are not interpreted here: the plugin owns its lists.
    pub async fn add_item(
        &self,
        source_id: &str,
        path: &str,
        item: &TrackMetadata,
    ) -> Result<String, CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        self.link
            .add_item(&plugin, &source, path, item)
            .await
            .map_err(CatalogueError::Link)
    }

    pub async fn update_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
        changes: &TrackMetadata,
    ) -> Result<(), CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        self.link
            .update_item(&plugin, &source, path, item_id, changes)
            .await
            .map_err(CatalogueError::Link)
    }

    pub async fn remove_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
    ) -> Result<(), CatalogueError> {
        let (plugin, source) = self.owner_of(source_id).await?;
        self.link
            .remove_item(&plugin, &source, path, item_id)
            .await
            .map_err(CatalogueError::Link)
    }

    /// Resolve a source id to the plugin that owns it, releasing the registry
    /// lock before the caller makes its outbound call — see the module note on
    /// why no lock may be held across a [`PluginLink`] await.
    async fn owner_of(&self, source_id: &str) -> Result<(PluginId, SourceId), CatalogueError> {
        let source = SourceId::new(source_id);
        let plugin = {
            self.registry
                .lock()
                .await
                .source(&source)
                .map(|entry| entry.plugin.clone())
        };
        plugin
            .map(|plugin| (plugin, source))
            .ok_or(CatalogueError::UnknownSource)
    }

    pub async fn control_play(&self) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            log_link_error(self.link.play(&plugin, &source).await, "play", &source);
        }
    }

    pub async fn control_pause(&self) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            log_link_error(self.link.pause(&plugin, &source).await, "pause", &source);
        }
    }

    pub async fn control_stop(&self) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            log_link_error(self.link.stop(&plugin, &source).await, "stop", &source);
        }
    }

    pub async fn control_next(&self) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            log_link_error(self.link.next(&plugin, &source).await, "next", &source);
        }
    }

    pub async fn control_previous(&self) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            log_link_error(
                self.link.previous(&plugin, &source).await,
                "previous",
                &source,
            );
        }
    }

    pub async fn control_seek(&self, position_us: u64) {
        if let Some((plugin, source)) = self.active_plugin_and_source().await {
            let result = self.link.seek(&plugin, &source, position_us).await;
            log_link_error(result, "seek", &source);
        }
    }

    /// Where the active source is within what it plays, in microseconds.
    /// `None` if there is nothing with a length, or the plugin does not say.
    pub async fn position(&self) -> Option<u64> {
        self.published.lock().await.metadata.duration?;
        let (plugin, source) = self.active_plugin_and_source().await?;
        let asked = self.link.position(&plugin, &source);
        match tokio::time::timeout(POSITION_TIMEOUT, asked).await {
            Ok(Ok(position_us)) => Some(position_us),
            Ok(Err(err)) => {
                tracing::debug!(%err, %source, "the source does not say its position");
                None
            }
            Err(_) => {
                tracing::debug!(%source, "no answer about the position");
                None
            }
        }
    }

    #[must_use]
    pub async fn volume(&self) -> f64 {
        f64::from(self.published.lock().await.volume.get())
    }

    /// Apply volume via the graph, unless the active source owns its own
    /// volume, in which case it is forwarded instead so the signal is not
    /// attenuated twice.
    pub async fn set_volume(&self, volume: f64) {
        #[allow(clippy::cast_possible_truncation)]
        let volume = Volume::saturating(volume as f32);
        {
            self.published.lock().await.volume = volume;
        }
        if self.render_source_volume || self.volume_owning_source().await.is_none() {
            self.remember_master(volume).await;
        }
        self.apply_volume().await;
    }

    #[must_use]
    pub async fn muted(&self) -> bool {
        self.published.lock().await.muted
    }

    pub async fn set_muted(&self, muted: bool) {
        {
            self.published.lock().await.muted = muted;
        }
        self.apply_volume().await;
    }

    /// Send the published volume where it takes effect: to the active source
    /// if it owns its volume, otherwise to the speaker.
    ///
    /// A source that owns its volume may still refuse it -- a phone without
    /// absolute volume, a transport that went away. The change is then
    /// applied at the speaker rather than dropped, so a volume key always
    /// does something.
    async fn apply_volume(&self) {
        let effective = self.published.lock().await.effective_volume();
        if let Some((plugin, source)) = self.volume_owning_source().await {
            if self.render_source_volume {
                // Rendered here; the source is only told, so its slider
                // follows. A source that cannot be told changes nothing.
                self.set_backend_master(effective).await;
                if let Err(err) = self.link.set_volume(&plugin, &source, effective).await {
                    tracing::debug!(%err, %source, "source did not take the volume");
                }
                return;
            }
            if let Err(err) = self.link.set_volume(&plugin, &source, effective).await {
                tracing::info!(
                    %err,
                    %source,
                    "source refused the volume; applying it at the speaker"
                );
                self.set_backend_master(effective).await;
            }
        } else {
            self.set_backend_master(effective).await;
        }
    }

    /// The active source, if it owns its volume.
    async fn volume_owning_source(&self) -> Option<(PluginId, SourceId)> {
        let source = self.published.lock().await.active_source.clone()?;
        let registry = self.registry.lock().await;
        let entry = registry.source(&source)?;
        entry
            .capabilities()
            .owns_volume()
            .then(|| (entry.plugin.clone(), source))
    }

    /// Record the speaker's own volume, and keep it across restarts.
    async fn remember_master(&self, volume: Volume) {
        *self.master.lock().await = volume;
        if let Some(store) = &self.volume_store
            && let Err(err) = store.save(volume)
        {
            tracing::warn!(%err, "failed to save the master volume");
        }
    }

    #[must_use]
    pub async fn max_volume(&self) -> f64 {
        f64::from(self.output.lock().await.target)
    }

    /// Set what full volume stands for, from 0 to 1 on the same scale; every
    /// volume is reduced in proportion, and keeps the number it is shown
    /// with. This is not kept across restarts.
    ///
    /// Returns whether the caller has to run [`Self::glide_to_max_volume`].
    pub async fn set_max_volume(&self, max: f64) -> bool {
        #[allow(clippy::cast_possible_truncation)]
        let max = Volume::saturating(max as f32).get();
        let mut output = self.output.lock().await;
        output.target = max;
        !std::mem::replace(&mut output.gliding, true)
    }

    /// Approach the volume that [`Self::set_max_volume`] asked for, so that a
    /// change during playback does not jump.
    pub async fn glide_to_max_volume(&self) {
        loop {
            {
                let mut output = self.output.lock().await;
                let left = output.target - output.scale;
                if left == 0.0 {
                    output.gliding = false;
                    return;
                }
                output.scale = if left.abs() <= GLIDE_STEP {
                    output.target
                } else {
                    output.scale + GLIDE_STEP.copysign(left)
                };
                self.send_output(&output).await;
            }
            tokio::time::sleep(GLIDE_INTERVAL).await;
        }
    }

    async fn set_backend_master(&self, volume: Volume) {
        let mut output = self.output.lock().await;
        output.volume = Some(volume);
        self.send_output(&output).await;
    }

    async fn send_output(&self, output: &Output) {
        let Some(volume) = output.volume else { return };
        let volume = Volume::saturating(volume.get() * output.scale);
        let mut backend = self.backend.lock().await;
        if let Err(err) = backend.set_master_volume(volume) {
            tracing::warn!(%err, "failed to set master volume");
        }
    }

    #[must_use]
    pub async fn status(&self) -> PlaybackStatus {
        self.published.lock().await.status
    }

    #[must_use]
    pub async fn active_source(&self) -> Option<SourceId> {
        self.published.lock().await.active_source.clone()
    }

    #[must_use]
    pub async fn metadata(&self) -> TrackMetadata {
        self.published.lock().await.metadata.clone()
    }

    /// A copy of everything published, for diffing before and after an
    /// operation to decide which `PropertiesChanged` signals to emit.
    #[must_use]
    pub async fn snapshot(&self) -> Published {
        self.published.lock().await.clone()
    }

    // --- Fade ticking, called by the background driver task ------------

    /// Advance every in-flight ramp to `now`, applying gains and running the
    /// completion of anything that finished.
    ///
    /// Returns whether the driver is idle afterwards, so the fade task knows
    /// it can go back to [`Self::wait_for_fades`].
    pub async fn tick_fades_at(&self, now: Instant) -> bool {
        let (completions, idle) = {
            let mut fade = self.fade.lock().await;
            if fade.is_idle() {
                return true;
            }
            let mut backend = self.backend.lock().await;
            let completions = fade.tick(now, &mut **backend);
            self.completions_in_flight
                .fetch_add(completions.len(), Ordering::SeqCst);
            (completions, fade.is_idle())
        };
        for completion in completions {
            self.run_completion(completion).await;
        }
        if idle {
            self.settled.notify_waiters();
        }
        idle
    }

    /// Return once no fade is in flight and every finished fade-out has been
    /// carried out: the source paused (where asked), deactivated, unlinked.
    ///
    /// The fades themselves are advanced by the fade task, not here.
    pub async fn settle(&self) {
        loop {
            let notified = self.settled.notified();
            tokio::pin!(notified);
            // Registered before the check, so a wake between the check and
            // the wait is not lost.
            notified.as_mut().enable();
            let idle = self.fade.lock().await.is_idle();
            if idle && self.completions_in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Return once a ramp is in flight.
    ///
    /// `Notify` keeps a permit for a wake that arrives while nobody waits, so
    /// a ramp started between the idle check and the wait is not missed.
    pub async fn wait_for_fades(&self) {
        loop {
            let notified = self.fade_wake.notified();
            if !self.fade.lock().await.is_idle() {
                return;
            }
            notified.await;
        }
    }

    // --- Internals -------------------------------------------------------

    /// Carry out a [`Routing`] decision: fade out what is displaced, activate
    /// and fade in what changed, and ask for playback when the grant calls
    /// for it. See the module doc for why no lock survives the `.await`s
    /// this performs.
    async fn carry_out(&self, routing: Routing) -> Result<(), Denial> {
        let grant = match routing {
            Routing::Grant(grant) => grant,
            Routing::Deny(denial) => return Err(denial),
        };

        let now = Instant::now();
        for source in &grant.stop {
            self.begin_stop(source, now, false).await;
        }

        let plugin = {
            self.registry
                .lock()
                .await
                .source(&grant.source)
                .map(|e| e.plugin.clone())
        };
        let mut activated = true;
        if let Some(plugin) = plugin {
            if grant.changed {
                let result = self
                    .link
                    .activate(&plugin, &grant.source, grant.cause)
                    .await;
                activated = result.is_ok();
                log_link_error(result, "activate", &grant.source);
            }
            if activated && grant.should_request_playback() {
                let result = self.link.play(&plugin, &grant.source).await;
                log_link_error(result, "play", &grant.source);
            }
        }

        if grant.mix == MixMode::Exclusive {
            {
                let mut published = self.published.lock().await;
                published.active_source = Some(grant.source.clone());
                // A source that could not start -- a radio without a station --
                // is selected, but not playing.
                published.status = if activated {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::Stopped
                };
                if grant.changed {
                    // What this source last said about itself, if anything:
                    // metadata of whatever it replaced must not linger.
                    published.metadata = self
                        .reported_metadata
                        .lock()
                        .await
                        .get(&grant.source)
                        .cloned()
                        .unwrap_or_default();
                }
            }
            if grant.changed {
                self.apply_volume_after_source_change().await;
            }
        }

        Ok(())
    }

    /// Begin fading `source` out. One that was never attached — its node is
    /// not there yet, or it is still connecting — has nothing to fade, but its
    /// plugin still has to hear that it lost the path: it would otherwise go
    /// on as if it held it, and never ask for it again.
    async fn begin_stop(&self, source: &SourceId, now: Instant, pause: bool) {
        let entry = {
            let registry = self.registry.lock().await;
            registry
                .source(source)
                .map(|entry| (entry.plugin.clone(), registry.crossfade(source)))
        };
        // The driver stays locked from here until the ramp is in it, so
        // `is_handing_over` never finds the source in neither place.
        let mut fade = self.fade.lock().await;
        let handle = { self.streams.lock().await.remove(source) };
        let Some((plugin, duration)) = entry else {
            return;
        };
        let Some(handle) = handle else {
            drop(fade);
            self.release_plugin(&plugin, source, pause).await;
            return;
        };

        let config = CrossfadeConfig {
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            curve: self.curve,
        };
        let completion = FadeOutCompletion {
            plugin,
            source: source.clone(),
            handle,
            pause,
        };

        let immediate = {
            let mut backend = self.backend.lock().await;
            let immediate = fade.fade_out(handle.node, config, now, completion, &mut **backend);
            if immediate.is_some() {
                // Counted while the driver is still locked, so `settle` can
                // never see an idle driver with this completion unaccounted.
                self.completions_in_flight.fetch_add(1, Ordering::SeqCst);
            }
            self.fade_wake.notify_one();
            immediate
        };
        drop(fade);
        if let Some(completion) = immediate {
            self.run_completion(completion).await;
        }
    }

    /// Whether a source other than `source`, at `node`, still holds the path
    /// it has lost.
    async fn is_handing_over(&self, source: &SourceId, node: NodeId) -> bool {
        let audible = { self.registry.lock().await.audible() };
        let fade = self.fade.lock().await;
        fade.is_another_fading_out(node)
            || self.completions_in_flight.load(Ordering::SeqCst) > 0
            || self
                .streams
                .lock()
                .await
                .keys()
                .any(|other| other != source && !audible.contains(other))
    }

    /// Attach a newly-announced node and start its fade-in.
    async fn attach_and_fade_in(&self, source: &SourceId, node: NodeId) {
        let (format, duration) = {
            let registry = self.registry.lock().await;
            let Some(entry) = registry.source(source) else {
                return;
            };
            (
                StreamFormat::try_from(entry.descriptor.format),
                registry.crossfade(source),
            )
        };
        let Ok(format) = format else {
            tracing::warn!(%source, "announced node with an invalid stream format");
            return;
        };

        // Re-announcing an already attached node is routine, not an error:
        // `announce_node_match` resolves a query *and* leaves it registered,
        // so the following `poll_node_matches` hands the same node over a
        // second time. Attaching again is not a no-op -- the backend destroys
        // and recreates every link on the node -- and rebuilding the graph
        // around a node the sink is already reading from makes PipeWire
        // reconfigure and restart the ALSA devices under its own RT thread.
        // Only a genuine change is worth that.
        let planned = plan_resampling(&format, self.backend.lock().await.sink_rate());
        let existing = { self.streams.lock().await.get(source).copied() };
        match existing {
            Some(handle) if handle.node == node && handle.mode == planned => {
                tracing::debug!(%source, node = node.0, "node is already attached; nothing to do");
                return;
            }
            // The old node has to be given up explicitly. Overwriting the
            // `streams` entry would drop its handle and leave those links in
            // the graph with nothing tracking them.
            Some(_) => self.detach_now(source).await,
            None => {}
        }

        if !self.overlap && self.is_handing_over(source, node).await {
            // Not attached yet, so `poll_node_matches` comes back to it.
            tracing::debug!(%source, "waiting for the source before it to fade out");
            return;
        }

        let handle = {
            let mut backend = self.backend.lock().await;
            match backend.attach(node, format) {
                Ok(handle) => handle,
                Err(err) => {
                    tracing::warn!(%err, %source, "failed to attach node");
                    return;
                }
            }
        };
        self.streams.lock().await.insert(source.clone(), handle);

        let config = CrossfadeConfig {
            duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            curve: self.curve,
        };
        let now = Instant::now();
        let mut fade = self.fade.lock().await;
        let mut backend = self.backend.lock().await;
        fade.fade_in(node, config, now, &mut **backend);
        self.fade_wake.notify_one();
    }

    /// Release a source's stream immediately, with no fade and no attempt to
    /// tell its plugin — used when the plugin is already gone.
    async fn detach_now(&self, source: &SourceId) {
        let Some(handle) = ({ self.streams.lock().await.remove(source) }) else {
            return;
        };
        self.fade.lock().await.cancel(handle.node);
        let mut backend = self.backend.lock().await;
        if let Err(err) = backend.detach(handle) {
            tracing::warn!(%err, %source, "failed to detach node");
        }
    }

    /// Tell the plugin to release the path, then unlink the node. Called once
    /// a fade-out finishes, with no lock held across the plugin call.
    async fn run_completion(&self, completion: FadeOutCompletion) {
        self.release_plugin(&completion.plugin, &completion.source, completion.pause)
            .await;

        {
            let mut backend = self.backend.lock().await;
            if let Err(err) = backend.detach(completion.handle) {
                tracing::warn!(%err, source = %completion.source, "failed to detach node");
            }
        }

        self.completions_in_flight.fetch_sub(1, Ordering::SeqCst);
        self.settled.notify_waiters();
    }

    async fn release_plugin(&self, plugin: &PluginId, source: &SourceId, pause: bool) {
        if pause {
            let result = self.link.pause(plugin, source).await;
            log_link_error(result, "pause", source);
        }
        let result = self.link.deactivate(plugin, source).await;
        log_link_error(result, "deactivate", source);
    }

    /// Refresh `published.active_source` from the registry, since routing
    /// operations that drop a source (a plugin vanishing, a refreshed source
    /// list) update `Registry` directly rather than going through a grant.
    async fn resync_active(&self) {
        let now_active = {
            let registry = self.registry.lock().await;
            self.reported_metadata
                .lock()
                .await
                .retain(|source, _| registry.source(source).is_some());
            registry.active().cloned()
        };
        let mut published = self.published.lock().await;
        if published.active_source != now_active {
            let is_none = now_active.is_none();
            published.active_source.clone_from(&now_active);
            if is_none {
                published.status = PlaybackStatus::Stopped;
                published.metadata = TrackMetadata::default();
            }
        }
    }

    async fn active_plugin_and_source(&self) -> Option<(PluginId, SourceId)> {
        let registry = self.registry.lock().await;
        let source = registry.active()?.clone();
        let plugin = registry.source(&source)?.plugin.clone();
        Some((plugin, source))
    }

    /// Re-route the remembered volume when source ownership changes. An
    /// `OWN_VOLUME` source already attenuates its samples, so its graph edge
    /// must be unity; an ordinary source receives the remembered level on the
    /// speaker route.
    async fn apply_volume_after_source_change(&self) {
        let (effective, owner) = {
            let published = self.published.lock().await;
            (
                published.effective_volume(),
                published.active_source.clone(),
            )
        };
        let Some(source) = owner else { return };
        let source_owner = {
            self.registry
                .lock()
                .await
                .source(&source)
                .map(|entry| (entry.plugin.clone(), entry.capabilities().owns_volume()))
        };
        let Some((plugin, owns_volume)) = source_owner else {
            return;
        };

        if owns_volume && self.render_source_volume {
            // The system volume stays as it is and is rendered here; the
            // source is told, so its slider starts where the speaker is.
            self.set_backend_master(effective).await;
            let result = self.link.set_volume(&plugin, &source, effective).await;
            log_link_error(result, "set_volume", &source);
        } else if owns_volume {
            self.set_backend_master(Volume::FULL).await;
            let result = self.link.set_volume(&plugin, &source, effective).await;
            log_link_error(result, "set_volume", &source);
        } else {
            // Back to the speaker's own level, not the last value a phone
            // reported while it held the path.
            let master = *self.master.lock().await;
            let effective = {
                let mut published = self.published.lock().await;
                published.volume = master;
                published.effective_volume()
            };
            self.set_backend_master(effective).await;
        }
    }

    async fn sources_owned_by(&self, plugin: &PluginId) -> Vec<SourceId> {
        let registry = self.registry.lock().await;
        registry
            .descriptors()
            .into_iter()
            .map(|d| d.source_id())
            .filter(|id| {
                registry
                    .source(id)
                    .is_some_and(|entry| &entry.plugin == plugin)
            })
            .collect()
    }
}

fn log_link_error(result: Result<(), LinkError>, op: &'static str, source: &SourceId) {
    if let Err(err) = result {
        tracing::warn!(%err, %source, op, "plugin call failed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use batahola_audio::{NullBackend, ResamplerMode, SinkConfig};
    use batahola_core::{Error, SourceCapabilities};
    use batahola_ipc::wire::{ClockWire, StreamFormatWire};

    use super::*;
    use crate::config::DaemonConfig;

    #[derive(Debug, Clone, PartialEq)]
    enum Event {
        Activate(PluginId, SourceId, ActivationCause),
        Deactivate(PluginId, SourceId),
        Play(PluginId, SourceId),
        Pause(PluginId, SourceId),
        Stop(PluginId, SourceId),
        Next(PluginId, SourceId),
        Previous(PluginId, SourceId),
        Seek(PluginId, SourceId, u64),
        Load(PluginId, SourceId, String),
        Browse(PluginId, SourceId, String),
        Edit(SourceId, String),
        Search(PluginId, SourceId, String, u32),
        SetVolume(PluginId, SourceId, f32),
    }

    #[derive(Debug, Default)]
    struct FakeLink {
        events: StdMutex<Vec<Event>>,
        /// What `browse`/`search` return. `None` makes them fail, standing in
        /// for a plugin that does not support browsing or could not reach its
        /// backend.
        catalogue: Option<Vec<TrackMetadata>>,
        /// Make `set_volume` fail, standing in for a phone without absolute
        /// volume or a transport that went away.
        refuse_volume: std::sync::atomic::AtomicBool,
        /// Make `activate` fail, standing in for a radio without a station.
        refuse_activation: std::sync::atomic::AtomicBool,
        /// What every source answers when asked for its position.
        position: StdMutex<Option<u64>>,
    }

    impl FakeLink {
        fn events(&self) -> Vec<Event> {
            self.events.lock().unwrap().clone()
        }

        fn push(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[async_trait]
    impl PluginLink for FakeLink {
        async fn activate(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            cause: ActivationCause,
        ) -> Result<(), LinkError> {
            self.push(Event::Activate(plugin.clone(), source.clone(), cause));
            if self
                .refuse_activation
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(LinkError::failed("nothing to play"));
            }
            Ok(())
        }

        async fn deactivate(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Deactivate(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn play(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Play(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn pause(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Pause(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn stop(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Stop(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn next(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Next(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn previous(&self, plugin: &PluginId, source: &SourceId) -> Result<(), LinkError> {
            self.push(Event::Previous(plugin.clone(), source.clone()));
            Ok(())
        }

        async fn seek(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            position_us: u64,
        ) -> Result<(), LinkError> {
            self.push(Event::Seek(plugin.clone(), source.clone(), position_us));
            Ok(())
        }

        async fn position(&self, _: &PluginId, _: &SourceId) -> Result<u64, LinkError> {
            let position = *self.position.lock().unwrap();
            position.ok_or_else(|| LinkError::failed("no position"))
        }

        async fn load(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            item_id: &str,
        ) -> Result<(), LinkError> {
            self.push(Event::Load(
                plugin.clone(),
                source.clone(),
                item_id.to_owned(),
            ));
            Ok(())
        }

        async fn browse(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            path: &str,
        ) -> Result<Vec<TrackMetadata>, LinkError> {
            self.push(Event::Browse(
                plugin.clone(),
                source.clone(),
                path.to_owned(),
            ));
            self.catalogue
                .clone()
                .ok_or_else(|| LinkError::failed("browse is not supported"))
        }

        async fn search(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            query: &str,
            limit: u32,
        ) -> Result<Vec<TrackMetadata>, LinkError> {
            self.push(Event::Search(
                plugin.clone(),
                source.clone(),
                query.to_owned(),
                limit,
            ));
            self.catalogue
                .clone()
                .ok_or_else(|| LinkError::failed("search is not supported"))
        }

        async fn add_item(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            path: &str,
            item: &TrackMetadata,
        ) -> Result<String, LinkError> {
            self.push(Event::Edit(
                source.clone(),
                format!("{plugin} add {path} {:?}", item.title),
            ));
            Ok("new".to_owned())
        }

        async fn update_item(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            path: &str,
            item_id: &str,
            changes: &TrackMetadata,
        ) -> Result<(), LinkError> {
            self.push(Event::Edit(
                source.clone(),
                format!("{plugin} update {path} {item_id} {:?}", changes.title),
            ));
            Ok(())
        }

        async fn remove_item(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            path: &str,
            item_id: &str,
        ) -> Result<(), LinkError> {
            self.push(Event::Edit(
                source.clone(),
                format!("{plugin} remove {path} {item_id}"),
            ));
            Err(LinkError {
                kind: LinkErrorKind::NotFound,
                message: "gone".to_owned(),
            })
        }

        async fn set_volume(
            &self,
            plugin: &PluginId,
            source: &SourceId,
            volume: Volume,
        ) -> Result<(), LinkError> {
            self.push(Event::SetVolume(
                plugin.clone(),
                source.clone(),
                volume.get(),
            ));
            if self
                .refuse_volume
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(LinkError::failed("source does not support set_volume"));
            }
            Ok(())
        }
    }

    /// Wraps [`NullBackend`] to make the master volume it was told to apply
    /// observable from outside the `Box<dyn AudioBackend>` the state holds.
    /// A fake PipeWire graph: node ids by the properties that name them.
    type FakeGraph = Arc<StdMutex<Vec<(BTreeMap<String, String>, u32)>>>;
    /// Every set of filter controls sent, in order.
    type FilterLog = Arc<StdMutex<Vec<Vec<(String, f32)>>>>;

    #[derive(Debug)]
    struct SpyBackend {
        inner: NullBackend,
        master_volume: Arc<StdMutex<Volume>>,
        /// Node ids this fake graph "contains", by the properties that name
        /// them — stands in for the PipeWire registry.
        graph: FakeGraph,
        /// Nodes taken out of the graph and not reported yet.
        vanished: Arc<StdMutex<Vec<u32>>>,
        /// Queries that found nothing, awaiting a node appearing later.
        pending: Arc<StdMutex<Vec<BTreeMap<String, String>>>>,
        /// Number of upcoming attach calls that should fail, modelling a
        /// PipeWire node whose ports have not reached the registry yet.
        attach_failures: Arc<StdMutex<usize>>,
        /// Every node the daemon asked to attach, in order. The real backend
        /// tears down and rebuilds a node's links on each call, so a repeat
        /// here is a live graph reconfiguration, not a no-op.
        attaches: Arc<StdMutex<Vec<NodeId>>>,
        /// Every set of filter controls the daemon sent, in order.
        filter_controls: FilterLog,
    }

    impl AudioBackend for SpyBackend {
        fn take_vanished(&self) -> Vec<(NodeId, bool)> {
            let graph = self.graph.lock().unwrap();
            std::mem::take(&mut *self.vanished.lock().unwrap())
                .into_iter()
                .map(|id| (NodeId(id), graph.iter().any(|(_, other)| *other == id)))
                .collect()
        }

        fn sink_rate(&self) -> batahola_core::SampleRate {
            self.inner.sink_rate()
        }

        fn resolve_node(&self, properties: &BTreeMap<String, String>) -> Option<NodeId> {
            let found = self
                .graph
                .lock()
                .unwrap()
                .iter()
                .find(|(props, _)| properties.iter().all(|(k, v)| props.get(k) == Some(v)))
                .map(|(_, id)| NodeId(*id));

            // Mirrors the real backend: a query that matches nothing is
            // remembered, which is what makes the polling path work.
            if found.is_none() {
                self.pending.lock().unwrap().push(properties.clone());
            }
            found
        }

        fn take_newly_matched(&self) -> Vec<(BTreeMap<String, String>, NodeId)> {
            let graph = self.graph.lock().unwrap();
            let mut pending = self.pending.lock().unwrap();
            let mut matched = Vec::new();

            pending.retain(|query| {
                if let Some((_, id)) = graph
                    .iter()
                    .find(|(props, _)| query.iter().all(|(k, v)| props.get(k) == Some(v)))
                {
                    matched.push((query.clone(), NodeId(*id)));
                    false
                } else {
                    true
                }
            });
            matched
        }

        fn attach(
            &mut self,
            node: NodeId,
            format: StreamFormat,
        ) -> batahola_core::Result<StreamHandle> {
            let mut failures = self.attach_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::Audio("node ports are not ready".to_owned()));
            }
            drop(failures);
            self.attaches.lock().unwrap().push(node);
            self.inner.attach(node, format)
        }

        fn detach(&mut self, handle: StreamHandle) -> batahola_core::Result<()> {
            self.inner.detach(handle)
        }

        fn set_master_volume(&mut self, volume: Volume) -> batahola_core::Result<()> {
            *self.master_volume.lock().unwrap() = volume;
            self.inner.set_master_volume(volume)
        }

        fn set_node_gain(&mut self, node: NodeId, gain: f32) -> batahola_core::Result<()> {
            self.inner.set_node_gain(node, gain)
        }

        fn set_filter_controls(&mut self, controls: &[(String, f32)]) -> batahola_core::Result<()> {
            self.filter_controls.lock().unwrap().push(controls.to_vec());
            self.inner.set_filter_controls(controls)
        }

        fn attached(&self) -> Vec<StreamHandle> {
            self.inner.attached()
        }
    }

    fn format() -> StreamFormatWire {
        StreamFormatWire {
            rate: 44_100,
            channels: 2,
            sample_format: 3,
            clock: ClockWire {
                kind: 0,
                shares_mclk: false,
            },
        }
    }

    fn descriptor(id: &str, mix: MixMode, capabilities: SourceCapabilities) -> SourceDescriptor {
        SourceDescriptor {
            id: id.to_owned(),
            display_name: id.to_owned(),
            capabilities: capabilities.bits(),
            format: format(),
            icon_name: String::new(),
            default_mix: mix.as_u8(),
        }
    }

    /// A daemon with `cast0` (plugin `cast`) and `bt0` (plugin
    /// `bluetooth`, `OWN_VOLUME` and `REMOTE_DRIVEN`) registered, sharing one
    /// `FakeLink` and one `SpyBackend` for assertions.
    struct Harness {
        state: DaemonState<Arc<FakeLink>>,
        link: Arc<FakeLink>,
        master_volume: Arc<StdMutex<Volume>>,
        /// The fake PipeWire graph, so a test can make a node appear.
        graph: FakeGraph,
        /// Nodes taken out of the graph and not reported yet.
        vanished: Arc<StdMutex<Vec<u32>>>,
        attach_failures: Arc<StdMutex<usize>>,
        /// Nodes the backend was asked to attach, in order.
        attaches: Arc<StdMutex<Vec<NodeId>>>,
        /// Filter controls the backend was sent, in order.
        filter_controls: FilterLog,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_catalogue(None)
        }

        /// A harness whose plugins answer `browse`/`search` with `catalogue`,
        /// or fail when it is `None`.
        fn with_catalogue(catalogue: Option<Vec<TrackMetadata>>) -> Self {
            let mut registry = Registry::new(DaemonConfig::default());
            registry.add_plugin(RegisteredPlugin {
                id: PluginId::new("cast"),
                role: PluginRole::SOURCE,
                bus_name: PluginId::new("cast").bus_name(),
            });
            registry.set_sources(
                &PluginId::new("cast"),
                vec![descriptor(
                    "cast0",
                    MixMode::Exclusive,
                    SourceCapabilities::LIVE_STREAM,
                )],
            );
            registry.add_plugin(RegisteredPlugin {
                id: PluginId::new("bluetooth"),
                role: PluginRole::SOURCE,
                bus_name: PluginId::new("bluetooth").bus_name(),
            });
            registry.set_sources(
                &PluginId::new("bluetooth"),
                vec![descriptor(
                    "bt0",
                    MixMode::Exclusive,
                    SourceCapabilities::LIVE_STREAM
                        | SourceCapabilities::OWN_VOLUME
                        | SourceCapabilities::REMOTE_DRIVEN,
                )],
            );
            registry.add_plugin(RegisteredPlugin {
                id: PluginId::new("chime"),
                role: PluginRole::SOURCE,
                bus_name: PluginId::new("chime").bus_name(),
            });
            registry.set_sources(
                &PluginId::new("chime"),
                vec![descriptor(
                    "doorbell",
                    MixMode::Parallel,
                    SourceCapabilities::LIVE_STREAM,
                )],
            );

            let master_volume = Arc::new(StdMutex::new(Volume::default()));
            let graph = Arc::new(StdMutex::new(Vec::new()));
            let attach_failures = Arc::new(StdMutex::new(0));
            let attaches = Arc::new(StdMutex::new(Vec::new()));
            let filter_controls = Arc::new(StdMutex::new(Vec::new()));
            let vanished: Arc<StdMutex<Vec<u32>>> = Arc::default();
            let backend: Box<dyn AudioBackend> = Box::new(SpyBackend {
                inner: NullBackend::new(&SinkConfig::default()).unwrap(),
                master_volume: master_volume.clone(),
                graph: graph.clone(),
                vanished: vanished.clone(),
                pending: Arc::new(StdMutex::new(Vec::new())),
                attach_failures: attach_failures.clone(),
                attaches: attaches.clone(),
                filter_controls: filter_controls.clone(),
            });
            let link = Arc::new(FakeLink {
                catalogue,
                ..FakeLink::default()
            });
            let state = DaemonState::new(registry, backend, link.clone(), CrossfadeCurve::Linear);
            Self {
                state,
                link,
                master_volume,
                graph,
                vanished,
                attach_failures,
                attaches,
                filter_controls,
            }
        }

        /// Nodes the backend still holds a live link for.
        async fn attached_nodes(&self) -> Vec<u32> {
            let mut nodes: Vec<u32> = self
                .state
                .backend
                .lock()
                .await
                .attached()
                .iter()
                .map(|handle| handle.node.0)
                .collect();
            nodes.sort_unstable();
            nodes
        }

        /// Nodes the backend was asked to attach, in order.
        fn attaches(&self) -> Vec<u32> {
            self.attaches
                .lock()
                .unwrap()
                .iter()
                .map(|node| node.0)
                .collect()
        }

        /// The node currently recorded for `source`, if any.
        async fn node_of(&self, source: &str) -> Option<u32> {
            self.state
                .registry
                .lock()
                .await
                .source(&SourceId::new(source))
                .and_then(|entry| entry.node_id)
        }

        /// Put a node into the fake graph, as BlueZ does on connect.
        fn add_node(&self, properties: &[(&str, &str)], node_id: u32) {
            let props: BTreeMap<String, String> = properties
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            self.graph.lock().unwrap().push((props, node_id));
        }

        /// Take a node out of the fake graph, as BlueZ does on pause.
        fn remove_node(&self, node_id: u32) {
            self.graph.lock().unwrap().retain(|(_, id)| *id != node_id);
            self.vanished.lock().unwrap().push(node_id);
        }

        fn fail_next_attach(&self) {
            *self.attach_failures.lock().unwrap() = 1;
        }

        async fn is_attached(&self, source: &str) -> bool {
            self.state
                .streams
                .lock()
                .await
                .contains_key(&SourceId::new(source))
        }

        /// Attach a node for `source`, as if its plugin had just announced it.
        async fn announce(&self, plugin: &str, source: &str, node: u32) {
            self.state.announce_node(plugin, source, node).await;
        }
    }

    // --- suspend / resume --------------------------------------------------
    //
    // Device standby. The power state itself belongs to whatever control
    // daemon owns the amplifier and display; this is only the audio half, and
    // it exists because `Stop` deliberately leaves the source selected and its
    // node linked, which keeps the sink open and the DAC clock running.

    #[tokio::test]
    async fn suspend_releases_the_path_where_stop_does_not() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.announce("cast", "cast0", 1).await;

        harness.state.control_stop().await;
        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("cast0")),
            "stop halts playback but keeps the source selected and linked"
        );

        harness.state.suspend().await;
        assert!(harness.state.suspended().await);
        assert_eq!(
            harness.state.active_source().await,
            None,
            "suspend must release the path so the sink can close"
        );
    }

    #[tokio::test]
    async fn resume_restores_what_was_active_and_asks_it_to_play() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.announce("cast", "cast0", 1).await;
        harness.state.suspend().await;

        harness.state.resume().await;

        assert!(!harness.state.suspended().await);
        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("cast0"))
        );
        // Resuming is something a person asked for, so a backend that can be
        // told to start is told to.
        let activations: Vec<_> = harness
            .link
            .events()
            .into_iter()
            .filter(|e| matches!(e, Event::Activate(_, _, ActivationCause::UserSelected)))
            .collect();
        assert_eq!(activations.len(), 2, "once on select, once on resume");
    }

    fn pauses_and_releases(events: &[Event]) -> Vec<Event> {
        events
            .iter()
            .filter(|event| matches!(event, Event::Pause(..) | Event::Deactivate(..)))
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn suspend_fades_out_then_pauses_then_releases() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.announce("cast", "cast0", 1).await;

        harness.state.suspend().await;
        assert!(
            pauses_and_releases(&harness.link.events()).is_empty(),
            "nothing is paused or released while the fade-out is still audible"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), harness.state.settle())
                .await
                .is_err(),
            "settle must wait for the ramp"
        );

        harness
            .state
            .tick_fades_at(Instant::now() + Duration::from_mins(1))
            .await;
        harness.state.settle().await;

        let (plugin, source) = (PluginId::new("cast"), SourceId::new("cast0"));
        assert_eq!(
            pauses_and_releases(&harness.link.events()),
            vec![
                Event::Pause(plugin.clone(), source.clone()),
                Event::Deactivate(plugin, source),
            ],
            "paused once silent, and only then released"
        );
        assert!(!harness.is_attached("cast0").await);
    }

    #[tokio::test]
    async fn a_displaced_source_is_released_without_a_pause() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.announce("cast", "cast0", 1).await;

        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .tick_fades_at(Instant::now() + Duration::from_mins(1))
            .await;
        harness.state.settle().await;

        let events = pauses_and_releases(&harness.link.events());
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, Event::Pause(..))),
            "switching sources must not pause the one being replaced: {events:?}"
        );
        assert!(events.contains(&Event::Deactivate(
            PluginId::new("cast"),
            SourceId::new("cast0")
        )));
    }

    #[tokio::test]
    async fn a_displaced_source_without_a_node_is_released_too() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.state.activate_source("bt0").await.unwrap();

        assert!(harness.link.events().contains(&Event::Deactivate(
            PluginId::new("cast"),
            SourceId::new("cast0")
        )));
    }

    #[tokio::test]
    async fn settle_returns_at_once_when_nothing_is_fading() {
        let harness = Harness::new();
        tokio::time::timeout(Duration::from_millis(50), harness.state.settle())
            .await
            .expect("an idle daemon is already settled");
    }

    #[tokio::test]
    async fn resume_without_a_prior_suspend_does_nothing() {
        let harness = Harness::new();
        harness.state.resume().await;
        assert!(!harness.state.suspended().await);
        assert!(harness.link.events().is_empty());
    }

    #[tokio::test]
    async fn suspending_twice_is_idempotent() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.state.suspend().await;
        let after_first = harness.link.events().len();

        harness.state.suspend().await;
        assert_eq!(harness.link.events().len(), after_first);
    }

    #[tokio::test]
    async fn resume_tolerates_the_source_having_vanished() {
        // A phone that disconnected while the device was in standby.
        let harness = Harness::new();
        harness.state.activate_source("bt0").await.unwrap();
        harness.state.suspend().await;
        harness.state.unregister("bluetooth").await;

        harness.state.resume().await;

        assert!(!harness.state.suspended().await);
        assert_eq!(harness.state.active_source().await, None);
    }

    #[tokio::test]
    async fn selecting_a_source_while_suspended_wakes_the_audio_path() {
        // Otherwise the source would activate and then hold nothing.
        let harness = Harness::new();
        harness.state.suspend().await;

        harness.state.activate_source("cast0").await.unwrap();

        assert!(!harness.state.suspended().await);
        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("cast0"))
        );
    }

    #[tokio::test]
    async fn a_plugin_claiming_the_path_while_suspended_wakes_it() {
        // A phone pressing play while the speaker is in standby. The path is
        // linked and audible either way, so reporting it as still suspended
        // would strand a control daemon waiting for a wake to complete.
        let harness = Harness::new();
        harness.state.suspend().await;

        assert!(harness.state.request_activation("bt0").await);

        assert!(!harness.state.suspended().await);
        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("bt0"))
        );
    }

    #[tokio::test]
    async fn a_refused_plugin_activation_leaves_the_path_suspended() {
        // Only a source that actually took the path has woken anything.
        let harness = Harness::new();
        harness.state.suspend().await;

        assert!(!harness.state.request_activation("nonexistent").await);

        assert!(harness.state.suspended().await);
    }

    #[tokio::test]
    async fn waking_through_an_activation_forgets_the_pre_suspend_source() {
        // The source that just claimed the path is the one to restore; a later
        // Resume must not drag the old one back over it.
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.state.suspend().await;

        assert!(harness.state.request_activation("bt0").await);
        harness.state.resume().await;

        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("bt0")),
            "resume is a no-op once something else already holds the path"
        );
    }

    // --- presets -----------------------------------------------------------

    #[tokio::test]
    async fn activating_a_source_item_loads_after_it_owns_the_path() {
        // How a preset resolves: the source must own the path before being
        // told what to play, or the load lands on an inactive source.
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness
            .state
            .load_item("cast0", "cast:playlist:42")
            .await
            .unwrap();

        let events = harness.link.events();
        let activate = events
            .iter()
            .position(|e| matches!(e, Event::Activate(_, _, _)))
            .expect("source must be activated");
        let load = events
            .iter()
            .position(|e| matches!(e, Event::Load(_, _, _)))
            .expect("item must be loaded");
        assert!(
            activate < load,
            "load must follow activation, not precede it"
        );

        assert!(matches!(
            &events[load],
            Event::Load(_, source, item)
                if source == &SourceId::new("cast0") && item == "cast:playlist:42"
        ));
    }

    #[tokio::test]
    async fn a_source_that_cannot_start_is_selected_but_not_playing() {
        let harness = Harness::new();
        harness
            .link
            .refuse_activation
            .store(true, std::sync::atomic::Ordering::Relaxed);
        harness.state.activate_source("bt0").await.unwrap();

        assert_eq!(
            harness.state.active_source().await,
            Some(SourceId::new("bt0"))
        );
        assert_eq!(harness.state.status().await, PlaybackStatus::Stopped);

        // An item of it can still be played, and the source says so.
        harness.state.load_item("bt0", "x").await.unwrap();
        harness
            .state
            .report_status("bt0", PlaybackStatus::Playing)
            .await;
        assert_eq!(harness.state.status().await, PlaybackStatus::Playing);
    }

    #[tokio::test]
    async fn an_unknown_source_item_is_refused_without_loading() {
        let harness = Harness::new();
        assert_eq!(
            harness.state.load_item("nope", "anything").await,
            Err(CatalogueError::UnknownSource)
        );
        assert!(harness.link.events().is_empty());
    }

    // --- node matching -----------------------------------------------------
    //
    // Bluetooth and aux never learn a node id: BlueZ and the session manager
    // create those nodes. They name the node by property match instead, and
    // these tests cover the two orderings that produce audio or silence.

    #[tokio::test]
    async fn a_match_announced_after_its_node_exists_attaches_immediately() {
        let harness = Harness::new();
        harness.add_node(&[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")], 42);

        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match(
                "bluetooth",
                "bt0",
                [(
                    "api.bluez5.address".to_owned(),
                    "AA:BB:CC:DD:EE:FF".to_owned(),
                )]
                .into_iter()
                .collect(),
            )
            .await;

        assert_eq!(
            harness.node_of("bt0").await,
            Some(42),
            "the node was already in the graph, so no polling should be needed"
        );
    }

    #[tokio::test]
    async fn a_match_announced_before_its_node_exists_attaches_when_it_appears() {
        // The normal Bluetooth ordering: the plugin announces as the device
        // connects, and BlueZ creates the node a moment later. Before the
        // match path was wired up this case produced permanent silence.
        let harness = Harness::new();

        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match(
                "bluetooth",
                "bt0",
                [(
                    "api.bluez5.address".to_owned(),
                    "AA:BB:CC:DD:EE:FF".to_owned(),
                )]
                .into_iter()
                .collect(),
            )
            .await;

        assert_eq!(
            harness.node_of("bt0").await,
            None,
            "nothing in the graph matches yet"
        );

        harness.add_node(&[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")], 7);
        harness.state.poll_node_matches().await;

        assert_eq!(harness.node_of("bt0").await, Some(7));
    }

    #[tokio::test]
    async fn polling_is_idempotent_once_a_match_has_been_claimed() {
        let harness = Harness::new();
        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match(
                "bluetooth",
                "bt0",
                [(
                    "api.bluez5.address".to_owned(),
                    "AA:BB:CC:DD:EE:FF".to_owned(),
                )]
                .into_iter()
                .collect(),
            )
            .await;
        harness.add_node(&[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")], 7);

        harness.state.poll_node_matches().await;
        harness.state.poll_node_matches().await;

        assert_eq!(harness.node_of("bt0").await, Some(7));
    }

    #[tokio::test]
    async fn only_something_with_a_length_has_a_position() {
        let h = Harness::new();
        *h.link.position.lock().unwrap() = Some(42_000_000);
        assert_eq!(h.state.position().await, None, "nothing is active");

        h.state.activate_source("bt0").await.unwrap();
        let live = TrackMetadata::default();
        h.state.report_metadata("bt0", live.clone()).await;
        assert_eq!(h.state.position().await, None, "a stream");

        let track = TrackMetadata {
            duration: Some(Duration::from_mins(3)),
            ..live
        };
        h.state.report_metadata("bt0", track).await;
        assert_eq!(h.state.position().await, Some(42_000_000));

        *h.link.position.lock().unwrap() = None;
        assert_eq!(h.state.position().await, None, "the plugin does not know");
    }

    #[tokio::test]
    async fn a_node_that_comes_back_with_the_same_id_is_attached_again() {
        const PHONE: &[(&str, &str)] = &[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")];
        let harness = Harness::new();
        let query: BTreeMap<String, String> = PHONE
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        harness.add_node(PHONE, 7);
        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match("bluetooth", "bt0", query)
            .await;
        assert_eq!(harness.attaches(), vec![7]);

        // Paused for a while.
        harness.remove_node(7);
        harness.state.poll_node_matches().await;
        assert!(!harness.is_attached("bt0").await);
        assert_eq!(harness.node_of("bt0").await, None);
        harness.add_node(PHONE, 7);
        harness.state.poll_node_matches().await;
        assert!(harness.is_attached("bt0").await);
        assert_eq!(harness.attaches(), vec![7, 7]);

        // Back before anyone looked.
        harness.remove_node(7);
        harness.add_node(PHONE, 7);
        harness.state.poll_node_matches().await;
        harness.state.poll_node_matches().await;
        assert!(harness.is_attached("bt0").await);
        assert_eq!(harness.attaches(), vec![7, 7, 7]);
    }

    #[tokio::test]
    async fn a_node_comes_back_after_its_plugin_refreshed_the_sources() {
        // A phone that turns out to have covers while it plays: the plugin
        // sends its sources again, then the phone pauses and plays on.
        const PHONE: &[(&str, &str)] = &[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")];
        let harness = Harness::new();
        let query: BTreeMap<String, String> = PHONE
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        harness.add_node(PHONE, 7);
        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match("bluetooth", "bt0", query)
            .await;

        let sources = harness
            .state
            .list_sources()
            .await
            .into_iter()
            .filter(|source| source.id == "bt0")
            .collect();
        harness.state.update_sources("bluetooth", sources).await;
        assert!(harness.is_attached("bt0").await, "it plays on");

        harness.remove_node(7);
        harness.state.poll_node_matches().await;
        assert!(!harness.is_attached("bt0").await);
        harness.add_node(PHONE, 8);
        harness.state.poll_node_matches().await;
        assert!(harness.is_attached("bt0").await);
        assert_eq!(harness.attaches(), vec![7, 8]);
    }

    #[tokio::test]
    async fn an_announced_node_is_forgotten_only_if_its_id_is_free() {
        let harness = Harness::new();
        harness.state.activate_source("cast0").await.unwrap();
        harness.add_node(&[("node.name", "cast")], 3);
        harness.announce("cast", "cast0", 3).await;

        harness.remove_node(3);
        harness.add_node(&[("node.name", "cast")], 3);
        harness.state.poll_node_matches().await;
        assert!(harness.is_attached("cast0").await);

        harness.remove_node(3);
        harness.state.poll_node_matches().await;
        assert!(!harness.is_attached("cast0").await);
        assert_eq!(harness.node_of("cast0").await, None);
    }

    #[tokio::test]
    async fn a_match_resolved_twice_attaches_its_node_only_once() {
        // The ordering a connecting phone actually produces. The plugin
        // announces before BlueZ has created the node, which leaves the query
        // pending; the node appears; the plugin announces again and that
        // resolves directly, while the pending copy is still queued for the
        // next poll. Both paths then attach the same node.
        //
        // Attaching twice is not a no-op: the backend destroys and recreates
        // every link on a node the sink is already reading from, and on the
        // target that live reconfiguration is what walks PipeWire into
        // restarting the ALSA devices under its own RT thread.
        let harness = Harness::new();
        let query: BTreeMap<String, String> = [(
            "api.bluez5.address".to_owned(),
            "AA:BB:CC:DD:EE:FF".to_owned(),
        )]
        .into_iter()
        .collect();

        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match("bluetooth", "bt0", query.clone())
            .await;
        harness.add_node(&[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")], 7);
        harness
            .state
            .announce_node_match("bluetooth", "bt0", query)
            .await;
        harness.state.poll_node_matches().await;

        assert!(harness.is_attached("bt0").await);
        assert_eq!(
            harness.attaches(),
            vec![7],
            "the second resolution of the same node must not touch the graph"
        );
    }

    #[tokio::test]
    async fn a_source_that_moves_to_another_node_releases_the_old_one() {
        // A phone that reconnects gets a new BlueZ node. The new one has to be
        // attached, and the old one detached rather than left linked with its
        // handle dropped on the floor.
        let harness = Harness::new();
        harness.state.activate_source("bt0").await.unwrap();
        harness.announce("bluetooth", "bt0", 7).await;
        harness.announce("bluetooth", "bt0", 8).await;

        assert_eq!(harness.attaches(), vec![7, 8]);
        assert_eq!(
            harness.attached_nodes().await,
            vec![8],
            "the node the source moved off must not stay linked to the sink"
        );
    }

    #[tokio::test]
    async fn polling_retries_a_matched_node_until_its_ports_are_ready() {
        let harness = Harness::new();
        harness.add_node(&[("api.bluez5.address", "AA:BB:CC:DD:EE:FF")], 7);
        harness.fail_next_attach();
        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match(
                "bluetooth",
                "bt0",
                [(
                    "api.bluez5.address".to_owned(),
                    "AA:BB:CC:DD:EE:FF".to_owned(),
                )]
                .into_iter()
                .collect(),
            )
            .await;

        assert_eq!(harness.node_of("bt0").await, Some(7));
        assert!(!harness.is_attached("bt0").await);

        harness.state.poll_node_matches().await;

        assert!(harness.is_attached("bt0").await);
    }

    #[tokio::test]
    async fn a_node_matching_no_announced_source_is_ignored() {
        // Every other node in the graph — the sink, other applications —
        // shows up here and must not be mistaken for somebody's source.
        let harness = Harness::new();
        harness.add_node(&[("node.name", "some.other.app")], 99);

        harness.state.poll_node_matches().await;

        assert_eq!(harness.node_of("bt0").await, None);
        assert_eq!(harness.node_of("cast0").await, None);
    }

    #[tokio::test]
    async fn a_match_requires_every_property_to_agree() {
        let harness = Harness::new();
        harness.add_node(
            &[
                ("api.bluez5.address", "AA:BB:CC:DD:EE:FF"),
                ("media.class", "Audio/Source"),
            ],
            5,
        );

        harness.state.activate_source("bt0").await.unwrap();
        harness
            .state
            .announce_node_match(
                "bluetooth",
                "bt0",
                [
                    (
                        "api.bluez5.address".to_owned(),
                        "AA:BB:CC:DD:EE:FF".to_owned(),
                    ),
                    ("media.class".to_owned(), "Audio/Sink".to_owned()),
                ]
                .into_iter()
                .collect(),
            )
            .await;

        assert_eq!(
            harness.node_of("bt0").await,
            None,
            "the address agrees but the class does not; a partial match is not a match"
        );
    }

    // --- grant execution -------------------------------------------------

    #[tokio::test]
    async fn a_user_selecting_a_source_activates_it_and_asks_it_to_play() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();

        assert_eq!(
            h.link.events(),
            vec![
                Event::Activate(
                    PluginId::new("cast"),
                    SourceId::new("cast0"),
                    ActivationCause::UserSelected
                ),
                Event::Play(PluginId::new("cast"), SourceId::new("cast0")),
            ]
        );
        assert_eq!(h.state.active_source().await, Some(SourceId::new("cast0")));
        assert_eq!(h.state.status().await, PlaybackStatus::Playing);
    }

    #[tokio::test]
    async fn a_plugin_claiming_the_path_is_activated_without_a_play_command() {
        let h = Harness::new();
        assert!(h.state.request_activation("bt0").await);

        assert_eq!(
            h.link.events(),
            vec![
                Event::Activate(
                    PluginId::new("bluetooth"),
                    SourceId::new("bt0"),
                    ActivationCause::PluginInitiated
                ),
                Event::SetVolume(PluginId::new("bluetooth"), SourceId::new("bt0"), 0.5),
            ],
            "already playing; a redundant play command must not be sent"
        );
    }

    #[tokio::test]
    async fn switching_the_active_source_deactivates_the_one_it_displaced() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.announce("cast", "cast0", 1).await;
        h.link.events.lock().unwrap().clear();

        h.state.activate_source("bt0").await.unwrap();
        h.announce("bluetooth", "bt0", 2).await;

        let events = h.link.events();
        assert!(
            events.contains(&Event::Activate(
                PluginId::new("bluetooth"),
                SourceId::new("bt0"),
                ActivationCause::UserSelected
            )),
            "{events:?}"
        );
        // The fade-out is 500ms by default, so the outgoing plugin has not
        // been deactivated yet — only once the ramp completes.
        assert!(
            !events.contains(&Event::Deactivate(
                PluginId::new("cast"),
                SourceId::new("cast0")
            )),
            "deactivate must wait for the fade-out to finish: {events:?}"
        );
    }

    #[tokio::test]
    async fn without_overlap_a_source_waits_until_the_one_before_it_is_gone() {
        let mut h = Harness::new();
        h.state = h.state.with_overlap(false);
        h.state.activate_source("cast0").await.unwrap();
        h.announce("cast", "cast0", 1).await;
        let attached = |h: &Harness| h.attaches.lock().unwrap().clone();
        assert_eq!(attached(&h), [NodeId(1)]);

        h.state.activate_source("bt0").await.unwrap();
        h.announce("bluetooth", "bt0", 2).await;
        h.state.poll_node_matches().await;
        assert_eq!(attached(&h), [NodeId(1)], "cast0 is still fading out");

        h.state
            .tick_fades_at(Instant::now() + Duration::from_mins(1))
            .await;
        h.state.poll_node_matches().await;
        assert_eq!(attached(&h), [NodeId(1), NodeId(2)]);
    }

    #[tokio::test]
    async fn without_overlap_a_source_chosen_again_does_not_wait_for_itself() {
        let mut h = Harness::new();
        h.state = h.state.with_overlap(false);
        h.state.activate_source("cast0").await.unwrap();
        h.announce("cast", "cast0", 1).await;
        h.state.activate_source("bt0").await.unwrap();
        h.announce("bluetooth", "bt0", 2).await;

        h.state.activate_source("cast0").await.unwrap();
        h.state.poll_node_matches().await;
        h.link.events.lock().unwrap().clear();
        h.state
            .tick_fades_at(Instant::now() + Duration::from_mins(1))
            .await;

        assert_eq!(*h.attaches.lock().unwrap(), [NodeId(1), NodeId(1)]);
        assert!(
            h.link.events().is_empty(),
            "the fade-out must not take the path from it: {:?}",
            h.link.events()
        );
    }

    #[tokio::test]
    async fn an_instant_crossfade_deactivates_the_displaced_source_right_away() {
        let mut config = DaemonConfig::default();
        config.routing.crossfade.duration_ms = 0;
        let mut registry = Registry::new(config);
        registry.add_plugin(RegisteredPlugin {
            id: PluginId::new("cast"),
            role: PluginRole::SOURCE,
            bus_name: PluginId::new("cast").bus_name(),
        });
        registry.set_sources(
            &PluginId::new("cast"),
            vec![descriptor(
                "cast0",
                MixMode::Exclusive,
                SourceCapabilities::LIVE_STREAM,
            )],
        );
        registry.add_plugin(RegisteredPlugin {
            id: PluginId::new("bluetooth"),
            role: PluginRole::SOURCE,
            bus_name: PluginId::new("bluetooth").bus_name(),
        });
        registry.set_sources(
            &PluginId::new("bluetooth"),
            vec![descriptor(
                "bt0",
                MixMode::Exclusive,
                SourceCapabilities::LIVE_STREAM,
            )],
        );
        let backend: Box<dyn AudioBackend> =
            Box::new(NullBackend::new(&SinkConfig::default()).unwrap());
        let link = Arc::new(FakeLink::default());
        let state = DaemonState::new(registry, backend, link.clone(), CrossfadeCurve::Linear);

        state.activate_source("cast0").await.unwrap();
        state.announce_node("cast", "cast0", 1).await;
        link.events.lock().unwrap().clear();

        state.activate_source("bt0").await.unwrap();

        assert!(
            link.events().contains(&Event::Deactivate(
                PluginId::new("cast"),
                SourceId::new("cast0")
            )),
            "a zero-length crossfade must deactivate the displaced source immediately: {:?}",
            link.events()
        );
    }

    #[tokio::test]
    async fn reselecting_the_active_source_replays_without_a_redundant_activate() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.link.events.lock().unwrap().clear();

        h.state.activate_source("cast0").await.unwrap();

        assert_eq!(
            h.link.events(),
            vec![Event::Play(PluginId::new("cast"), SourceId::new("cast0"))],
            "the graph is already correct; only a fresh play command is needed"
        );
    }

    #[tokio::test]
    async fn activating_an_unknown_source_is_reported_as_denied() {
        let h = Harness::new();
        let err = h.state.activate_source("nope").await.unwrap_err();
        assert_eq!(err, Denial::UnknownSource);
        assert!(h.link.events().is_empty());
    }

    // --- node announcement ------------------------------------------------

    #[tokio::test]
    async fn a_node_announced_for_the_active_source_is_attached() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();

        h.announce("cast", "cast0", 42).await;

        let attached = { h.state.backend.lock().await.attached() };
        // 44.1 kHz into the 46.8 kHz default sink is not bit-perfect; the
        // point of the assertion is that the real resampling policy ran, per
        // `NullBackend`'s doc comment, not that this particular ratio is
        // meaningful here.
        assert_eq!(
            attached,
            vec![StreamHandle {
                node: NodeId(42),
                mode: ResamplerMode::FixedRatio {
                    numerator: 52,
                    denominator: 49
                }
            }]
        );
    }

    #[tokio::test]
    async fn a_node_announced_for_an_inactive_source_is_recorded_but_not_attached() {
        let h = Harness::new();
        // cast0 is never activated.
        h.announce("cast", "cast0", 42).await;

        let attached = { h.state.backend.lock().await.attached() };
        assert!(
            attached.is_empty(),
            "nothing should be linked until the source is audible"
        );
    }

    #[tokio::test]
    async fn a_parallel_source_is_attached_once_its_node_is_announced() {
        let h = Harness::new();
        h.state.activate_source("doorbell").await.unwrap();

        h.announce("chime", "doorbell", 9).await;

        let attached = { h.state.backend.lock().await.attached() };
        assert_eq!(attached.len(), 1);
    }

    // --- volume routing ----------------------------------------------------

    #[tokio::test]
    async fn volume_for_an_ordinary_source_goes_to_the_graph() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();

        h.state.set_volume(0.25).await;

        assert!(((*h.master_volume.lock().unwrap()).get() - 0.25).abs() < f32::EPSILON);
        assert!(
            !h.link
                .events()
                .iter()
                .any(|e| matches!(e, Event::SetVolume(..))),
            "an ordinary source must not receive a direct volume call"
        );
    }

    #[tokio::test]
    async fn volume_for_an_own_volume_source_is_forwarded_instead_of_applied_in_the_graph() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();
        assert_eq!(
            *h.master_volume.lock().unwrap(),
            Volume::FULL,
            "the graph edge must be unity for a source that attenuates itself"
        );
        let before = *h.master_volume.lock().unwrap();

        h.state.set_volume(0.6).await;

        assert_eq!(
            *h.master_volume.lock().unwrap(),
            before,
            "the graph must not attenuate a source that applies its own volume"
        );
        assert!(h.link.events().contains(&Event::SetVolume(
            PluginId::new("bluetooth"),
            SourceId::new("bt0"),
            0.6
        )));
    }

    #[tokio::test]
    async fn active_own_volume_source_can_report_a_remote_change_without_echo() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();
        let events_before = h.link.events().len();

        assert!(h.state.report_volume("bt0", 0.25).await);

        assert!((h.state.volume().await - 0.25).abs() < 1e-6);
        assert_eq!(h.link.events().len(), events_before);
        assert_eq!(*h.master_volume.lock().unwrap(), Volume::FULL);
    }

    #[tokio::test]
    async fn remote_volume_from_an_inactive_or_graph_owned_source_is_ignored() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        let before = h.state.volume().await;

        assert!(!h.state.report_volume("bt0", 0.1).await);
        assert!(!h.state.report_volume("cast0", 0.1).await);
        assert!(!h.state.report_volume("cast0", f64::NAN).await);

        assert!((h.state.volume().await - before).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn reflected_zero_while_muted_does_not_erase_the_remembered_volume() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();
        h.state.set_volume(0.25).await;
        h.state.set_muted(true).await;

        assert!(!h.state.report_volume("bt0", 0.0).await);
        assert!((h.state.volume().await - 0.25).abs() < 1e-6);

        h.state.set_muted(false).await;
        assert!(h.link.events().contains(&Event::SetVolume(
            PluginId::new("bluetooth"),
            SourceId::new("bt0"),
            0.25
        )));
    }

    #[tokio::test]
    async fn muting_zeroes_the_graph_volume_without_forgetting_the_level() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.state.set_volume(0.8).await;

        h.state.set_muted(true).await;
        assert!((*h.master_volume.lock().unwrap()).get().abs() < f32::EPSILON);

        h.state.set_muted(false).await;
        assert!((h.state.volume().await - 0.8).abs() < 1e-6);
    }

    #[tokio::test]
    async fn a_volume_the_source_refuses_is_applied_at_the_speaker() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();
        h.link
            .refuse_volume
            .store(true, std::sync::atomic::Ordering::Relaxed);

        h.state.set_volume(0.3).await;

        assert!(
            ((*h.master_volume.lock().unwrap()).get() - 0.3).abs() < 1e-6,
            "a refused change must still change what the speaker plays"
        );
    }

    #[tokio::test]
    async fn an_ordinary_source_gets_the_speaker_level_back_not_the_phones() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.state.set_volume(0.3).await;

        // A phone takes over and reports its own slider.
        h.state.activate_source("bt0").await.unwrap();
        assert!(h.state.report_volume("bt0", 0.9).await);
        assert_eq!(*h.master_volume.lock().unwrap(), Volume::FULL);

        h.state.activate_source("cast0").await.unwrap();
        assert!((h.state.volume().await - 0.3).abs() < 1e-6);
        assert!(((*h.master_volume.lock().unwrap()).get() - 0.3).abs() < 1e-6);
    }

    #[tokio::test]
    async fn a_rendered_source_volume_is_the_system_volume() {
        let Harness {
            state,
            link,
            master_volume,
            ..
        } = Harness::new();
        let state = state
            .with_startup_volume(Volume::new(0.3).unwrap())
            .with_source_volume_rendered(true);

        // The phone takes over: the speaker stays at the system volume
        // instead of going to full level, and the phone is told it.
        state.activate_source("bt0").await.unwrap();
        assert!(((*master_volume.lock().unwrap()).get() - 0.3).abs() < 1e-6);
        assert!(link.events().contains(&Event::SetVolume(
            PluginId::new("bluetooth"),
            SourceId::new("bt0"),
            0.3
        )));

        // The phone's slider moves: rendered here, and kept.
        assert!(state.report_volume("bt0", 0.6).await);
        assert!(((*master_volume.lock().unwrap()).get() - 0.6).abs() < 1e-6);

        // A refused speaker-side change still changes the speaker.
        link.refuse_volume
            .store(true, std::sync::atomic::Ordering::Relaxed);
        state.set_volume(0.2).await;
        assert!(((*master_volume.lock().unwrap()).get() - 0.2).abs() < 1e-6);

        // The next ordinary source inherits it: one shared volume.
        state.activate_source("cast0").await.unwrap();
        assert!((state.volume().await - 0.2).abs() < 1e-6);
        assert!(((*master_volume.lock().unwrap()).get() - 0.2).abs() < 1e-6);
    }

    #[tokio::test]
    async fn the_master_volume_is_kept_across_restarts() {
        let dir = std::env::temp_dir().join(format!("batahola-master-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let Harness { state, .. } = Harness::new();
        let state = state.with_volume_store(VolumeStore::in_dir(&dir));
        state.activate_source("cast0").await.unwrap();
        state.set_volume(0.3).await;

        let store = VolumeStore::in_dir(&dir);
        let saved = store.load().expect("the level was saved");
        let Harness { state: fresh, .. } = Harness::new();
        let fresh = fresh.with_volume_store(store).with_startup_volume(saved);
        assert!((fresh.volume().await - 0.3).abs() < 1e-6);

        std::fs::remove_dir_all(dir).unwrap();
    }

    // --- registration ------------------------------------------------------

    #[tokio::test]
    async fn an_invalid_plugin_id_is_rejected() {
        let h = Harness::new();
        let err = h
            .state
            .register(
                "2bad",
                ProtocolVersion { major: 1, minor: 1 },
                PluginRole::SOURCE.bits(),
                vec![],
            )
            .await
            .unwrap_err();
        assert_eq!(err, RegisterError::InvalidPluginId);
    }

    #[tokio::test]
    async fn a_protocol_major_mismatch_is_rejected() {
        let h = Harness::new();
        let err = h
            .state
            .register(
                "newplugin",
                ProtocolVersion { major: 2, minor: 0 },
                PluginRole::SOURCE.bits(),
                vec![],
            )
            .await
            .unwrap_err();
        assert_eq!(err, RegisterError::ProtocolMismatch);
    }

    #[tokio::test]
    async fn a_compatible_minor_mismatch_is_accepted() {
        let h = Harness::new();
        let reply = h
            .state
            .register(
                "newplugin",
                ProtocolVersion { major: 1, minor: 0 },
                PluginRole::SOURCE.bits(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(reply.daemon_version, PROTOCOL_VERSION);
        assert!(reply.target_node.is_empty());
    }

    // --- lifecycle -----------------------------------------------------

    #[tokio::test]
    async fn unregistering_the_active_plugin_stops_and_detaches_it() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.announce("cast", "cast0", 1).await;

        h.state.unregister("cast").await;

        assert_eq!(h.state.active_source().await, None);
        assert_eq!(h.state.status().await, PlaybackStatus::Stopped);
        let attached = { h.state.backend.lock().await.attached() };
        assert!(
            attached.is_empty(),
            "a crashed plugin's node must not linger in the graph"
        );
    }

    #[tokio::test]
    async fn a_refreshed_source_list_that_drops_the_active_source_releases_the_path() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();
        h.announce("bluetooth", "bt0", 7).await;

        h.state.update_sources("bluetooth", vec![]).await;

        assert_eq!(h.state.active_source().await, None);
        let attached = { h.state.backend.lock().await.attached() };
        assert!(attached.is_empty());
    }

    // --- transport forwarding ------------------------------------------

    #[tokio::test]
    async fn play_with_no_active_source_is_a_no_op() {
        let h = Harness::new();
        h.state.control_play().await;
        assert!(h.link.events().is_empty());
    }

    #[tokio::test]
    async fn transport_commands_forward_to_the_active_source() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        h.link.events.lock().unwrap().clear();

        h.state.control_pause().await;
        h.state.control_next().await;
        h.state.control_seek(5_000_000).await;

        assert_eq!(
            h.link.events(),
            vec![
                Event::Pause(PluginId::new("cast"), SourceId::new("cast0")),
                Event::Next(PluginId::new("cast"), SourceId::new("cast0")),
                Event::Seek(PluginId::new("cast"), SourceId::new("cast0"), 5_000_000),
            ]
        );
    }

    // --- metadata and status --------------------------------------------

    #[tokio::test]
    async fn metadata_reported_before_the_path_is_granted_is_published_with_it() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        let track = TrackMetadata {
            title: Some("Next".into()),
            ..TrackMetadata::default()
        };
        assert!(!h.state.report_metadata("bt0", track.clone()).await);
        assert!(h.state.request_activation("bt0").await);
        assert_eq!(h.state.metadata().await, track);

        // Not once it stopped.
        h.state.activate_source("cast0").await.unwrap();
        assert_eq!(h.state.metadata().await, TrackMetadata::default());
        h.state.report_status("bt0", PlaybackStatus::Stopped).await;
        assert!(h.state.request_activation("bt0").await);
        assert_eq!(h.state.metadata().await, TrackMetadata::default());
    }

    #[tokio::test]
    async fn metadata_for_an_inactive_source_is_ignored() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();

        let changed = h
            .state
            .report_metadata(
                "cast0",
                TrackMetadata {
                    title: Some("Suzanne".into()),
                    ..Default::default()
                },
            )
            .await;

        assert!(!changed);
        assert_eq!(h.state.metadata().await, TrackMetadata::default());
    }

    #[tokio::test]
    async fn status_from_a_non_remote_driven_source_is_ignored() {
        let h = Harness::new();
        h.state.activate_source("cast0").await.unwrap();
        let before = h.state.status().await;

        let changed = h.state.report_status("cast0", PlaybackStatus::Paused).await;

        assert!(!changed, "cast0 does not advertise REMOTE_DRIVEN");
        assert_eq!(h.state.status().await, before);
    }

    #[tokio::test]
    async fn status_from_a_remote_driven_active_source_is_applied() {
        let h = Harness::new();
        h.state.activate_source("bt0").await.unwrap();

        let changed = h.state.report_status("bt0", PlaybackStatus::Paused).await;

        assert!(changed);
        assert_eq!(h.state.status().await, PlaybackStatus::Paused);
    }

    // --- browse / search ---------------------------------------------------
    //
    // Catalogue queries, which are how a source with many playable items —
    // internet radio, a UPnP server — becomes usable without putting every
    // item in the source list that arbitration switches between.

    fn station(id: &str, title: &str) -> TrackMetadata {
        TrackMetadata {
            id: Some(batahola_core::TrackId::new(id)),
            title: Some(title.to_owned()),
            ..TrackMetadata::default()
        }
    }

    #[tokio::test]
    async fn browse_reaches_the_owning_plugin_and_returns_its_items() {
        let h = Harness::with_catalogue(Some(vec![station("http://a", "Radio A")]));

        let items = h.state.browse("cast0", "/genres/rock").await.unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("Radio A"));
        assert!(h.link.events().contains(&Event::Browse(
            PluginId::new("cast"),
            SourceId::new("cast0"),
            "/genres/rock".to_owned()
        )));
    }

    #[tokio::test]
    async fn browsing_does_not_require_the_source_to_be_active_or_disturb_what_is() {
        // The whole point of naming the source explicitly: picking a station
        // while Bluetooth still plays must not interrupt Bluetooth.
        let h = Harness::with_catalogue(Some(vec![station("http://a", "Radio A")]));
        h.state.activate_source("bt0").await.unwrap();

        h.state.browse("cast0", "").await.unwrap();

        assert_eq!(
            h.state.active_source().await,
            Some(SourceId::new("bt0")),
            "a catalogue query must take no audio path"
        );
        assert!(
            !h.link
                .events()
                .iter()
                .any(|e| matches!(e, Event::Activate(_, s, _) if s == &SourceId::new("cast0"))),
            "browsing must not activate the source being browsed"
        );
    }

    #[tokio::test]
    async fn an_empty_container_is_not_reported_as_a_failure() {
        // The distinction the return value exists for: a genre with no
        // stations must not look like a plugin that could not answer.
        let h = Harness::with_catalogue(Some(Vec::new()));
        assert_eq!(h.state.browse("cast0", "/empty").await, Ok(Vec::new()));
    }

    #[tokio::test]
    async fn browsing_an_unknown_source_is_distinguishable_from_a_plugin_failure() {
        let h = Harness::with_catalogue(Some(Vec::new()));
        assert_eq!(
            h.state.browse("nope", "").await,
            Err(CatalogueError::UnknownSource)
        );
    }

    #[tokio::test]
    async fn a_plugin_that_cannot_browse_surfaces_its_own_message() {
        // `None` stands in for a source that never declared BROWSE. The daemon
        // does not gate on the capability itself — it forwards and lets the
        // plugin answer, so a third-party source needs no daemon change.
        let h = Harness::with_catalogue(None);
        assert_eq!(
            h.state.browse("cast0", "").await,
            Err(CatalogueError::Link(LinkError::failed(
                "browse is not supported"
            )))
        );
    }

    #[tokio::test]
    async fn edits_reach_the_owning_plugin_and_keep_its_kind_of_error() {
        let h = Harness::new();
        let item = station("rb:1", "Radio One");

        assert_eq!(
            h.state.add_item("cast0", "/my", &item).await.unwrap(),
            "new"
        );
        h.state
            .update_item("cast0", "/my", "new", &item)
            .await
            .unwrap();
        let error = h.state.remove_item("cast0", "/my", "x").await.unwrap_err();

        assert!(matches!(
            error,
            CatalogueError::Link(LinkError {
                kind: LinkErrorKind::NotFound,
                ..
            })
        ));
        assert!(matches!(
            h.state.add_item("nope", "/my", &item).await,
            Err(CatalogueError::UnknownSource)
        ));
        let edits = h
            .link
            .events()
            .into_iter()
            .filter(|event| matches!(event, Event::Edit(..)))
            .count();
        assert_eq!(edits, 3);
        assert_eq!(
            h.state.active_source().await,
            None,
            "editing activates nothing"
        );
    }

    #[tokio::test]
    async fn search_forwards_the_query_and_its_limit_verbatim() {
        let h = Harness::with_catalogue(Some(vec![station("http://b", "Radio B")]));

        let items = h.state.search("cast0", "jazz", 25).await.unwrap();

        assert_eq!(items.len(), 1);
        assert!(h.link.events().contains(&Event::Search(
            PluginId::new("cast"),
            SourceId::new("cast0"),
            "jazz".to_owned(),
            25
        )));
    }

    #[tokio::test]
    async fn a_maximum_reduces_every_volume_and_leaves_its_number() {
        let h = Harness::new();
        let heard = || h.master_volume.lock().unwrap().get();
        h.state.set_volume(0.5).await;
        assert!((heard() - 0.5).abs() < 1e-6);

        assert!(h.state.set_max_volume(0.6).await);
        // A change on the way is left to the glide that is running.
        assert!(!h.state.set_max_volume(0.4).await);
        h.state.glide_to_max_volume().await;
        assert!((heard() - 0.2).abs() < 1e-6, "{}", heard());
        assert!((h.state.volume().await - 0.5).abs() < 1e-6);
        assert!((h.state.max_volume().await - 0.4).abs() < 1e-6);

        h.state.set_volume(1.0).await;
        assert!((heard() - 0.4).abs() < 1e-6);
        h.state.set_muted(true).await;
        assert!(heard() < 1e-6);
        h.state.set_muted(false).await;

        assert!(h.state.set_max_volume(7.0).await);
        h.state.glide_to_max_volume().await;
        assert!((heard() - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn a_bass_change_glides_to_its_weight_and_is_clamped() {
        let h = Harness::new();
        assert_eq!(h.state.bass().await, 0);

        h.state.set_bass(-20).await;
        assert_eq!(h.state.bass().await, crate::bass::BASS_MIN);
        let sent = h.filter_controls.lock().unwrap().clone();
        assert_eq!(sent.len(), crate::bass::RAMP_STEPS as usize);
        let last = &sent[sent.len() - 1];
        assert_eq!(last[0].0, "bass:Gain 1");
        assert!((last[0].1 - 0.05).abs() < 1e-6, "{last:?}");
        assert!((last[1].1 - 0.95).abs() < 1e-6, "{last:?}");

        // The same setting again changes nothing.
        h.state.set_bass(-9).await;
        assert_eq!(h.filter_controls.lock().unwrap().len(), sent.len());
    }
}
