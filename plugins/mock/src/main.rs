//! A source plugin that exists to be driven by tests.
//!
//! It registers as an ordinary source, optionally produces a real sine into
//! the graph, records every call the daemon makes into it, and exposes both
//! over `org.batahola.MockControl1` so a test can drive one side and assert
//! on the other. Nothing here is a stub: the daemon cannot tell it apart from
//! a real plugin, which is the point — anything it proves is a fact about the
//! daemon, not about a fake.
//!
//! Run it against a graph with no hardware; see `tools/test-sink.sh`.

mod catalogue;
mod control;
mod descriptor;
mod handler;
mod journal;
mod node;
mod settings;
mod tone;

use std::sync::Arc;

use batahola_plugin::PluginConfig;

use crate::{
    control::{CONTROL_PATH, MockControl, control_bus_name},
    handler::{MockHandler, Shared},
    settings::Settings,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // The plugin id may be overridden so several mocks can run side by side,
    // each as its own plugin with its own sources.
    let plugin_id = std::env::var("BATAHOLA_PLUGIN_ID").unwrap_or_else(|_| "mock".to_owned());
    let mut config = PluginConfig::new(&plugin_id);
    // A test rig has no business writing to /etc, and the SDK offers no
    // environment override of its own — so the mock takes one. Real plugins
    // deliberately do not: an appliance's configuration should not be
    // relocatable by whoever can set an environment variable.
    if let Ok(dir) = std::env::var("BATAHOLA_PLUGIN_SETTINGS_DIR") {
        config = config.with_settings_dir(dir);
    }
    let settings: Settings = config.load_settings()?;

    // Fail here rather than registering a source whose descriptor cannot be
    // built: a test deserves the error at startup, not silence later.
    settings
        .capability_flags()
        .map_err(|err| anyhow::anyhow!("{plugin_id}.toml: {err}"))?;

    tracing::info!(
        plugin = %plugin_id,
        source = %settings.source_id,
        audio = settings.produce_audio,
        "starting mock source"
    );

    let shared = Arc::new(Shared::new(settings));
    let control = Arc::clone(&shared);

    // Serving the control interface needs the connection the SDK owns, and
    // that only exists once registration has happened — so it is set up from
    // a task that waits for the context to appear rather than before `run`.
    tokio::spawn(async move {
        if let Err(err) = serve_control(control).await {
            tracing::error!(%err, "mock control interface unavailable");
        }
    });

    batahola_plugin::run(config, MockHandler::new(shared)).await?;
    Ok(())
}

/// Wait for the SDK to register, then export the control interface on its
/// connection under a second name.
async fn serve_control(shared: Arc<Shared>) -> anyhow::Result<()> {
    let connection = loop {
        if let Some(context) = shared.context.lock().await.as_ref() {
            break context.connection().clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };

    let name = control_bus_name(&shared.settings.source_id);
    connection
        .object_server()
        .at(CONTROL_PATH, MockControl::new(Arc::clone(&shared)))
        .await?;
    connection.request_name(name.as_str()).await?;

    tracing::info!(bus = %name, path = CONTROL_PATH, "mock control interface ready");
    Ok(())
}
