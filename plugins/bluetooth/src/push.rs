//! A second, thin connection to the Batahola bus for the asynchronous half
//! of the plugin protocol.
//!
//! `batahola_plugin::run` owns the connection that serves the daemon's
//! inbound `Source1` calls (`activate`, `play`, ...) and registers the plugin.
//! This one carries only what the plugin volunteers. It does not register:
//! the watch task waits for [`SourceHandler::started`] before its first call,
//! and announces everything again each time that is called.
//!
//! [`SourceHandler::started`]: batahola_plugin::SourceHandler::started

use batahola_core::{PlaybackStatus, PluginId, SourceId, TrackMetadata};
use batahola_ipc::{
    DEFAULT_BUS_ADDRESS_ENV, SourceDescriptor,
    proxy::{ControlProxy, DaemonProxy},
};
use zbus::{Connection, connection, proxy::CacheProperties};

/// The watch loop makes these calls one after the other; an answer that never
/// comes must not stop it for good.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Outbound calls into the daemon's `Daemon1` interface, independent of the
/// connection `batahola_plugin::run` manages for inbound calls.
#[derive(Debug, Clone)]
pub struct DaemonPush {
    plugin_id: PluginId,
    daemon: DaemonProxy<'static>,
    control: ControlProxy<'static>,
}

impl DaemonPush {
    /// Open the connection and register. Mirrors
    /// `batahola_plugin::service`'s bus resolution: an explicit address, else
    /// [`DEFAULT_BUS_ADDRESS_ENV`], else the session bus.
    pub async fn connect(plugin_id: PluginId, bus_address: Option<String>) -> zbus::Result<Self> {
        let address = bus_address.or_else(|| std::env::var(DEFAULT_BUS_ADDRESS_ENV).ok());
        let connection: Connection = match address {
            Some(address) => {
                connection::Builder::address(address.as_str())
                    .method_timeout(CALL_TIMEOUT)
                    .build()
                    .await?
            }
            None => {
                connection::Builder::session()
                    .method_timeout(CALL_TIMEOUT)
                    .build()
                    .await?
            }
        };
        let daemon = DaemonProxy::new(&connection).await?;
        let control = ControlProxy::builder(&connection)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        Ok(Self {
            plugin_id,
            daemon,
            control,
        })
    }

    /// Whether `source` holds the audio path.
    pub async fn is_active(&self, source: &SourceId) -> bool {
        self.control
            .active_source()
            .await
            .is_ok_and(|active| active == source.as_str())
    }

    pub async fn update_sources(&self, sources: &[SourceDescriptor]) -> zbus::Result<()> {
        self.daemon
            .update_sources(self.plugin_id.as_str(), sources)
            .await
    }

    pub async fn announce_node_match(
        &self,
        source: &SourceId,
        properties: &[(&str, &str)],
    ) -> zbus::Result<()> {
        let map = properties
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.daemon
            .announce_node_match(self.plugin_id.as_str(), source.as_str(), map)
            .await
    }

    pub async fn report_metadata(
        &self,
        source: &SourceId,
        meta: &TrackMetadata,
    ) -> zbus::Result<()> {
        self.daemon
            .report_metadata(
                self.plugin_id.as_str(),
                source.as_str(),
                batahola_ipc::metadata::encode(meta),
            )
            .await
    }

    pub async fn report_status(
        &self,
        source: &SourceId,
        status: PlaybackStatus,
    ) -> zbus::Result<()> {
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

    pub async fn report_volume(&self, source: &SourceId, volume: f64) -> zbus::Result<()> {
        self.daemon
            .report_volume(self.plugin_id.as_str(), source.as_str(), volume)
            .await
    }

    /// Returns whether the daemon granted activation; a plugin must not
    /// assume it now owns the audio path just because it asked.
    pub async fn request_activation(&self, source: &SourceId) -> zbus::Result<bool> {
        self.daemon
            .request_activation(self.plugin_id.as_str(), source.as_str())
            .await
    }
}
