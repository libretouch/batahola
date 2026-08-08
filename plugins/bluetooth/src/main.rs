//! Bluetooth A2DP source plugin.
//!
//! A phone connects over A2DP and becomes a playable, AVRCP-controllable
//! Batahola source. This process carries no audio itself — PipeWire's
//! bluez5 module creates the node, and this plugin only names it (via
//! [`batahola_plugin::PluginContext::announce_node_match`]/[`push::DaemonPush::announce_node_match`])
//! and tracks BlueZ device/AVRCP state. See `docs/plans/03-bluetooth-plugin.md`.

mod bluez;
mod handler;
mod model;
mod push;
mod settings;

use batahola_core::capability::PluginRole;
use batahola_plugin::PluginConfig;
use handler::BluetoothHandler;
use push::DaemonPush;
use settings::Settings;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let config = PluginConfig::new("bluetooth").with_role(PluginRole::SOURCE | PluginRole::CONTROL);
    let settings: Settings = config.load_settings()?;

    // BlueZ is always on the system bus, independent of wherever the
    // Batahola daemon lives — see docs/plans/README.md.
    let system_bus = zbus::Connection::system().await?;

    let push = connect_push(&config).await?;
    let handler = BluetoothHandler::new(system_bus, push, settings);

    // The watch task pushes updates through its own clone of `handler`
    // (cheap — see its docs) while `run` below keeps serving the daemon's
    // inbound calls on the original.
    tokio::spawn(handler::watch(handler.clone()));

    batahola_plugin::run(config, handler).await?;
    Ok(())
}

/// Open [`DaemonPush`]'s connection and register, retrying with the same
/// backoff schedule `batahola_plugin::run` uses for its own registration —
/// the daemon may not be up yet, which is normal on an appliance, not an
/// error.
async fn connect_push(config: &PluginConfig) -> anyhow::Result<DaemonPush> {
    let mut attempt = 0u32;
    loop {
        let outcome = async {
            let push = DaemonPush::connect(config.id.clone(), config.bus_address.clone()).await?;
            push.register(&[]).await?;
            Ok::<_, zbus::Error>(push)
        }
        .await;

        match outcome {
            Ok(push) => return Ok(push),
            Err(err) => {
                tracing::warn!(%err, attempt, "push connection to the daemon failed, retrying");
                if attempt >= 20 {
                    anyhow::bail!(
                        "could not reach the Batahola bus after {attempt} attempts: {err}"
                    );
                }
            }
        }

        tokio::time::sleep(config.backoff(attempt)).await;
        attempt = attempt.saturating_add(1);
    }
}
