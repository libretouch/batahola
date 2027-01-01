//! Bluetooth audio source plugin.
//!
//! A phone connects over A2DP or LE Audio and becomes a playable, controllable
//! Batahola source. This process carries no audio itself — PipeWire's
//! bluez5 module creates the node, and this plugin only names it (via
//! [`batahola_plugin::PluginContext::announce_node_match`]/[`push::DaemonPush::announce_node_match`])
//! and tracks BlueZ device/AVRCP state. See `docs/plans/03-bluetooth-plugin.md`.

mod bluez;
mod covers;
mod handler;
mod model;
mod push;
mod recent;
mod settings;

use batahola_core::capability::PluginRole;
use batahola_plugin::PluginConfig;
use handler::BluetoothHandler;
use push::DaemonPush;
use settings::Settings;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = PluginConfig::new("bluetooth").with_role(PluginRole::SOURCE | PluginRole::CONTROL);
    let settings: Settings = config.load_settings()?;

    // BlueZ is always on the system bus, independent of wherever the
    // Batahola daemon lives — see docs/plans/README.md.
    let system_bus = zbus::Connection::system().await?;

    let push = DaemonPush::connect(config.id.clone(), config.bus_address.clone()).await?;
    let handler = BluetoothHandler::new(system_bus, push, settings);

    // The watch task pushes updates through its own clone of `handler`
    // (cheap — see its docs) while `run` below keeps serving the daemon's
    // inbound calls on the original.
    tokio::spawn(handler::watch(handler.clone()));

    batahola_plugin::run(config, handler).await?;
    Ok(())
}
