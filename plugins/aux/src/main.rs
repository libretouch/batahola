//! Aux/line-in source plugin.
//!
//! Exposes the ALSA line-in jack — already published as a PipeWire node by
//! the session manager — as a selectable Batahola source. This process
//! carries no audio itself: the daemon links that node once this plugin has
//! named it, via [`batahola_plugin::PluginContext::announce_node_match`].
//! See `docs/plans/04-aux-plugin.md`.
//!
//! With `--features signal-gate`, it additionally opens a metering-only
//! PipeWire capture stream on that node and requests activation when
//! [`batahola_plugin::SignalGate`] decides signal has appeared.

mod descriptor;
mod handler;
mod settings;

#[cfg(feature = "signal-gate")]
mod capture;
#[cfg(feature = "signal-gate")]
mod gate_action;
#[cfg(feature = "signal-gate")]
mod gate_task;

use batahola_plugin::PluginConfig;
use handler::AuxHandler;
use settings::Settings;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = PluginConfig::new("aux");
    let settings: Settings = config.load_settings()?;

    batahola_plugin::run(config, AuxHandler::new(settings)).await?;
    Ok(())
}
