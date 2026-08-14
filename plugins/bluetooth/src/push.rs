//! A second, thin connection to the Batahola bus for the asynchronous half
//! of the plugin protocol.
//!
//! `batahola_plugin::run` owns the connection that serves the daemon's
//! inbound `Source1` calls (`activate`, `play`, ...) and performs the SDK's
//! own registration — but it never hands the resulting `PluginContext` back
//! to the [`SourceHandler`](batahola_plugin::SourceHandler) impl, and that
//! impl's methods do not receive one either. There is currently no way for a
//! discovery-driven plugin to call `update_sources`/`announce_node_match`/
//! `report_status`/`report_metadata`/`request_activation` from a background
//! task, or even from inside `activate`/`deactivate` themselves — exactly
//! what this plugin needs to do when a phone connects on its own schedule.
//!
//! `batahola-plugin` is frozen for this round (see `docs/plans/README.md`),
//! so rather than change it, this plugin opens its own lightweight
//! connection purely for outbound `Daemon1` calls, alongside the SDK's
//! connection which keeps handling everything inbound. It registers on this
//! connection too (harmless — `register` is documented as safe to call again
//! as a refresh) so that outbound calls are never in a race with the SDK's
//! own registration completing.
//!
//! This is a workaround for what looks like a genuine gap in
//! `batahola-plugin`, not the intended design — see the report for this
//! workstream.

use batahola_core::{PlaybackStatus, PluginId, SourceId, TrackMetadata, capability::PluginRole};
use batahola_ipc::{
    DEFAULT_BUS_ADDRESS_ENV, PROTOCOL_VERSION, SourceDescriptor, proxy::DaemonProxy,
};
use zbus::{Connection, connection};

/// Outbound calls into the daemon's `Daemon1` interface, independent of the
/// connection `batahola_plugin::run` manages for inbound calls.
#[derive(Debug, Clone)]
pub struct DaemonPush {
    plugin_id: PluginId,
    daemon: DaemonProxy<'static>,
}

impl DaemonPush {
    /// Open the connection and register. Mirrors
    /// `batahola_plugin::service`'s bus resolution: an explicit address, else
    /// [`DEFAULT_BUS_ADDRESS_ENV`], else the session bus.
    pub async fn connect(plugin_id: PluginId, bus_address: Option<String>) -> zbus::Result<Self> {
        let address = bus_address.or_else(|| std::env::var(DEFAULT_BUS_ADDRESS_ENV).ok());
        let connection: Connection = match address {
            Some(address) => {
                connection::Builder::address(address.as_str())?
                    .build()
                    .await?
            }
            None => connection::Builder::session()?.build().await?,
        };
        let daemon = DaemonProxy::new(&connection).await?;
        Ok(Self { plugin_id, daemon })
    }

    /// Register (or re-register) this plugin with its current sources.
    pub async fn register(&self, sources: &[SourceDescriptor]) -> zbus::Result<()> {
        let role = (PluginRole::SOURCE | PluginRole::CONTROL).bits();
        self.daemon
            .register(self.plugin_id.as_str(), PROTOCOL_VERSION, role, sources)
            .await?;
        Ok(())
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
