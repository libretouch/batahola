//! SDK for writing Batahola plugins.
//!
//! A plugin is an ordinary binary. It implements [`SourceHandler`], hands it to
//! [`run`], and the SDK takes care of connecting to the bus, exporting
//! `org.batahola.Source1`, registering with the daemon, and reconnecting when
//! the daemon restarts.
//!
//! ```no_run
//! use batahola_plugin::{PluginConfig, SourceHandler, run};
//! # use batahola_core::{ActivationCause, Result, SourceId};
//! # use async_trait::async_trait;
//!
//! #[derive(Debug)]
//! struct MyPlugin;
//!
//! #[async_trait]
//! impl SourceHandler for MyPlugin {
//!     async fn sources(&self) -> Vec<batahola_ipc::SourceDescriptor> { vec![] }
//!     async fn activate(&self, _s: &SourceId, _c: ActivationCause) -> Result<()> { Ok(()) }
//!     async fn deactivate(&self, _source: &SourceId) -> Result<()> { Ok(()) }
//! }
//!
//! # async fn example() -> Result<(), batahola_plugin::Error> {
//! run(PluginConfig::new("myplugin"), MyPlugin).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Audio
//!
//! The SDK carries no PCM. A plugin creates its own PipeWire node in
//! [`SourceHandler::activate`] and reports the node id through
//! [`PluginContext::announce_node`]; the daemon links it into the graph from
//! there. Whatever the plugin produces will be resampled to the sink rate
//! returned by [`PluginContext::sink_rate`] — a plugin that can produce that
//! rate natively should, since one conversion always beats two.

pub mod config;
pub mod context;
pub mod gate;
pub mod handler;
pub mod service;

pub use config::{PluginConfig, SettingsError};
pub use context::PluginContext;
pub use gate::{GateEvent, SignalGate, SignalGateConfig};
pub use handler::SourceHandler;

use std::sync::Arc;

/// Connect, register, and serve until shutdown.
///
/// Returns when the process receives SIGINT or SIGTERM, after unregistering
/// cleanly so the daemon does not have to wait for the name-owner timeout.
///
/// # Errors
///
/// Fails if the bus is unreachable, if the plugin id is not a valid D-Bus name
/// element, or if the daemon rejects the protocol version.
pub async fn run<H>(config: PluginConfig, handler: H) -> Result<(), Error>
where
    H: SourceHandler + 'static,
{
    service::serve(config, Arc::new(handler)).await
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("bus: {0}")]
    Bus(#[from] zbus::Error),

    #[error(transparent)]
    Core(#[from] batahola_core::Error),

    #[error("daemon rejected registration: {0}")]
    Rejected(String),
}
