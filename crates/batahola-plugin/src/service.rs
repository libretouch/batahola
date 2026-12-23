//! Bus plumbing: export `Source1`, register, stay registered.

use std::{sync::Arc, time::Duration};

use batahola_core::{ActivationCause, SampleRate, SourceId, TrackId, Volume};
use batahola_ipc::{
    DEFAULT_BUS_ADDRESS_ENV, PLUGIN_OBJECT_PATH, PROTOCOL_VERSION, metadata::MetadataMap,
    proxy::DaemonProxy,
};
use zbus::{Connection, connection};

use crate::{Error, PluginConfig, PluginContext, handler::SourceHandler};

/// Adapts the daemon's `Source1` calls onto a [`SourceHandler`].
///
/// Domain errors become D-Bus errors, so an unsupported operation surfaces as
/// a failed method call rather than a silent no-op.
#[derive(Debug)]
struct SourceService {
    handler: Arc<dyn SourceHandler>,
}

fn to_fdo(err: batahola_core::Error) -> zbus::fdo::Error {
    match err {
        batahola_core::Error::Unsupported { .. } => zbus::fdo::Error::NotSupported(err.to_string()),
        batahola_core::Error::UnknownSource(_) | batahola_core::Error::UnknownItem(_) => {
            zbus::fdo::Error::UnknownObject(err.to_string())
        }
        batahola_core::Error::InvalidItem(_) => zbus::fdo::Error::InvalidArgs(err.to_string()),
        other => zbus::fdo::Error::Failed(other.to_string()),
    }
}

#[zbus::interface(name = "org.batahola.Source1")]
impl SourceService {
    async fn activate(&self, source_id: &str, cause: u8) -> zbus::fdo::Result<()> {
        self.handler
            .activate(&SourceId::new(source_id), ActivationCause::from_u8(cause))
            .await
            .map_err(to_fdo)
    }

    async fn deactivate(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .deactivate(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn play(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .play(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn pause(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .pause(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn stop(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .stop(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn next(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .next(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn previous(&self, source_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .previous(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)
    }

    async fn seek(&self, source_id: &str, position_us: u64) -> zbus::fdo::Result<()> {
        self.handler
            .seek(
                &SourceId::new(source_id),
                Duration::from_micros(position_us),
            )
            .await
            .map_err(to_fdo)
    }

    async fn load(&self, source_id: &str, track_id: &str) -> zbus::fdo::Result<()> {
        self.handler
            .load(&SourceId::new(source_id), &TrackId::new(track_id))
            .await
            .map_err(to_fdo)
    }

    async fn browse(&self, source_id: &str, path: &str) -> zbus::fdo::Result<Vec<MetadataMap>> {
        let items = self
            .handler
            .browse(&SourceId::new(source_id), path)
            .await
            .map_err(to_fdo)?;
        Ok(items.iter().map(batahola_ipc::metadata::encode).collect())
    }

    async fn search(
        &self,
        source_id: &str,
        query: &str,
        limit: u32,
    ) -> zbus::fdo::Result<Vec<MetadataMap>> {
        let items = self
            .handler
            .search(&SourceId::new(source_id), query, limit)
            .await
            .map_err(to_fdo)?;
        Ok(items.iter().map(batahola_ipc::metadata::encode).collect())
    }

    async fn add_item(
        &self,
        source_id: &str,
        path: &str,
        item: MetadataMap,
    ) -> zbus::fdo::Result<String> {
        self.handler
            .add_item(
                &SourceId::new(source_id),
                path,
                &batahola_ipc::metadata::decode(&item),
            )
            .await
            .map(|id| id.as_str().to_owned())
            .map_err(to_fdo)
    }

    async fn update_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
        changes: MetadataMap,
    ) -> zbus::fdo::Result<()> {
        self.handler
            .update_item(
                &SourceId::new(source_id),
                path,
                &TrackId::new(item_id),
                &batahola_ipc::metadata::decode(&changes),
            )
            .await
            .map_err(to_fdo)
    }

    async fn remove_item(
        &self,
        source_id: &str,
        path: &str,
        item_id: &str,
    ) -> zbus::fdo::Result<()> {
        self.handler
            .remove_item(&SourceId::new(source_id), path, &TrackId::new(item_id))
            .await
            .map_err(to_fdo)
    }

    #[allow(clippy::cast_possible_truncation)]
    async fn set_volume(&self, source_id: &str, volume: f64) -> zbus::fdo::Result<()> {
        self.handler
            .set_volume(&SourceId::new(source_id), Volume::saturating(volume as f32))
            .await
            .map_err(to_fdo)
    }

    async fn position(&self, source_id: &str) -> zbus::fdo::Result<u64> {
        let position = self
            .handler
            .position(&SourceId::new(source_id))
            .await
            .map_err(to_fdo)?;
        Ok(u64::try_from(position.as_micros()).unwrap_or(u64::MAX))
    }
}

/// Open the bus named by [`DEFAULT_BUS_ADDRESS_ENV`], or the session bus.
async fn connect(config: &PluginConfig) -> Result<Connection, Error> {
    let address = config
        .bus_address
        .clone()
        .or_else(|| std::env::var(DEFAULT_BUS_ADDRESS_ENV).ok());

    let builder = match address {
        Some(address) => connection::Builder::address(address.as_str()),
        None => connection::Builder::session(),
    };

    Ok(builder.name(config.id.bus_name()).build().await?)
}

/// Register with the daemon, refusing an incompatible protocol version.
async fn register(
    config: &PluginConfig,
    connection: &Connection,
    handler: &Arc<dyn SourceHandler>,
) -> Result<PluginContext, Error> {
    let daemon = DaemonProxy::new(connection).await?;
    let sources = handler.sources().await;

    let reply = daemon
        .register(
            config.id.as_str(),
            PROTOCOL_VERSION,
            config.role.bits(),
            &sources,
        )
        .await?;

    if !PROTOCOL_VERSION.is_compatible_with(reply.daemon_version) {
        return Err(Error::Core(batahola_core::Error::ProtocolMismatch {
            plugin: config.id.clone(),
            theirs: PROTOCOL_VERSION.major,
            ours: reply.daemon_version.major,
        }));
    }

    let sink_rate = SampleRate::new(reply.sink_rate)?;
    tracing::info!(
        plugin = %config.id,
        sources = sources.len(),
        %sink_rate,
        "registered with daemon"
    );

    Ok(PluginContext::new(config.id.clone(), sink_rate, daemon))
}

/// Serve until shutdown.
pub(crate) async fn serve(
    config: PluginConfig,
    handler: Arc<dyn SourceHandler>,
) -> Result<(), Error> {
    config.validate()?;

    let connection = connect(&config).await?;
    connection
        .object_server()
        .at(
            PLUGIN_OBJECT_PATH,
            SourceService {
                handler: Arc::clone(&handler),
            },
        )
        .await?;

    let mut shutdown = Box::pin(shutdown_signal());

    loop {
        // The daemon may not be up yet, and on an appliance it may restart under
        // us. Retrying is the normal path, not an error path.
        let mut attempt = 0u32;
        let context = loop {
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                result = register(&config, &connection, &handler) => {
                    match result {
                        Ok(context) => break context,
                        Err(err) => {
                            let delay = config.backoff(attempt);
                            tracing::warn!(%err, ?delay, attempt, "registration failed, retrying");
                            tokio::time::sleep(delay).await;
                            attempt = attempt.saturating_add(1);
                        }
                    }
                }
            }
        };

        // Hand the handler its way back into the daemon before serving. Anything
        // the plugin volunteers — a device appearing, metadata arriving — is
        // pushed from a task it spawns here, not from a daemon-initiated call.
        handler.started(context.clone()).await;

        // Wait for either shutdown or daemon disappearance.
        tokio::select! {
            () = &mut shutdown => {
                tracing::info!(plugin = %config.id, "shutting down");

                // Best-effort: the daemon also reaps plugins that vanish, so a failure
                // here costs a timeout rather than correctness.
                if let Err(err) = DaemonProxy::new(&connection)
                    .await?
                    .unregister(context.plugin_id().as_str())
                    .await
                {
                    tracing::debug!(%err, "clean unregister failed");
                }

                return Ok(());
            }
            () = wait_for_daemon_exit(&connection) => {
                tracing::info!(plugin = %config.id, "daemon disappeared, will re-register");
            }
        }
    }
}

/// Wait for the daemon service to disappear from the bus by polling.
async fn wait_for_daemon_exit(connection: &Connection) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;

        // While the daemon still exists, check again later.
        if DaemonProxy::new(connection).await.is_err() {
            tracing::debug!("daemon disappeared or became unreachable");
            return;
        }
    }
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
