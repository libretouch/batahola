//! Internet radio / HTTP streaming source plugin.
//!
//! Fetches and decodes stations the user saved (`library.rs`), found in an
//! online directory (`directory.rs`) or listed in this plugin's own settings
//! (`settings.rs`), and presents them as one source's catalogue — see
//! `docs/ARCHITECTURE.md`'s "catalogue versus source list" note for why a
//! station list is not a list of sources. Unlike aux or Bluetooth, there is
//! no PipeWire node to name by property match: this process decodes the
//! stream itself and creates the node, in `playback.rs`.

mod artwork;
mod catalogue;
mod decode;
mod descriptor;
mod directory;
mod handler;
mod library;
mod playback;
mod ring;
mod session;
mod settings;

use batahola_plugin::PluginConfig;
use handler::RadioHandler;
use settings::Settings;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = PluginConfig::new("http_stream");
    let settings: Settings = config.load_settings()?;

    batahola_plugin::run(config, RadioHandler::new(settings, library::state_file())).await?;
    Ok(())
}
