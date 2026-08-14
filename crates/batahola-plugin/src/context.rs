//! The plugin's handle back to the daemon.

use batahola_core::{PlaybackStatus, PluginId, SampleRate, SourceId, TrackMetadata};
use batahola_ipc::{SourceDescriptor, metadata, proxy::DaemonProxy};

/// Calls a plugin makes *into* the daemon.
///
/// Handed to the plugin once registration succeeds. Cloning is cheap — the
/// underlying D-Bus connection is shared.
#[derive(Debug, Clone)]
pub struct PluginContext {
    plugin_id: PluginId,
    sink_rate: SampleRate,
    daemon: DaemonProxy<'static>,
}

impl PluginContext {
    pub(crate) const fn new(
        plugin_id: PluginId,
        sink_rate: SampleRate,
        daemon: DaemonProxy<'static>,
    ) -> Self {
        Self {
            plugin_id,
            sink_rate,
            daemon,
        }
    }

    #[must_use]
    pub const fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// The rate the graph's sink runs at.
    ///
    /// A plugin that can decode or capture directly at this rate should do so;
    /// resampling twice is both wasteful and worse-sounding than resampling
    /// once.
    #[must_use]
    pub const fn sink_rate(&self) -> SampleRate {
        self.sink_rate
    }

    /// The bus connection the SDK opened.
    ///
    /// Exposed so a plugin can serve interfaces of its own alongside
    /// `Source1` — a test-control hook, a vendor extension — instead of
    /// opening a second connection to the same bus. It already owns the
    /// plugin's well-known name; any further name has to keep the
    /// `org.batahola.Plugin` prefix, which is the only prefix the shipped bus
    /// policy lets a plugin own.
    pub fn connection(&self) -> &zbus::Connection {
        self.daemon.inner().connection()
    }

    /// Tell the daemon which PipeWire node carries this source's audio.
    ///
    /// Must be called after creating the node in
    /// [`SourceHandler::activate`](crate::SourceHandler::activate); until it
    /// is, the daemon has nothing to link and the output is silent.
    pub async fn announce_node(&self, source: &SourceId, node_id: u32) -> Result<(), zbus::Error> {
        self.daemon
            .announce_node(self.plugin_id.as_str(), source.as_str(), node_id)
            .await
    }

    /// Name this source's PipeWire node by property match, for audio the
    /// plugin does not itself produce.
    ///
    /// Use this when the node is created by something else — BlueZ's A2DP
    /// node, or an ALSA capture device exposed by the session manager — so the
    /// plugin never learns its id. The daemon resolves the match against its
    /// own PipeWire connection and re-resolves it whenever the graph changes,
    /// so a device that reconnects is picked up without another announcement.
    pub async fn announce_node_match(
        &self,
        source: &SourceId,
        properties: &[(&str, &str)],
    ) -> Result<(), zbus::Error> {
        let map = properties
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.daemon
            .announce_node_match(self.plugin_id.as_str(), source.as_str(), map)
            .await
    }

    /// Replace this plugin's advertised source list.
    pub async fn update_sources(&self, sources: &[SourceDescriptor]) -> Result<(), zbus::Error> {
        self.daemon
            .update_sources(self.plugin_id.as_str(), sources)
            .await
    }

    /// Push new metadata for a source.
    pub async fn report_metadata(
        &self,
        source: &SourceId,
        meta: &TrackMetadata,
    ) -> Result<(), zbus::Error> {
        self.daemon
            .report_metadata(
                self.plugin_id.as_str(),
                source.as_str(),
                metadata::encode(meta),
            )
            .await
    }

    /// Report a transport change the daemon did not initiate — a phone
    /// pressing play over AVRCP, or a stream ending on its own.
    pub async fn report_status(
        &self,
        source: &SourceId,
        status: PlaybackStatus,
    ) -> Result<(), zbus::Error> {
        let code = match status {
            PlaybackStatus::Stopped => 0,
            PlaybackStatus::Playing => 1,
            PlaybackStatus::Paused => 2,
            PlaybackStatus::Buffering => 3,
        };
        self.daemon
            .report_status(self.plugin_id.as_str(), source.as_str(), code)
            .await
    }

    /// Report a source-owned volume change initiated outside the daemon.
    pub async fn report_volume(&self, source: &SourceId, volume: f64) -> Result<(), zbus::Error> {
        self.daemon
            .report_volume(self.plugin_id.as_str(), source.as_str(), volume)
            .await
    }

    /// Ask to be made the active source.
    ///
    /// Returns whether the daemon agreed; it applies its own arbitration and
    /// may refuse, so a plugin must not assume it now owns the audio path.
    pub async fn request_activation(&self, source: &SourceId) -> Result<bool, zbus::Error> {
        self.daemon
            .request_activation(self.plugin_id.as_str(), source.as_str())
            .await
    }
}
