//! Minimal HTTP control surface for Batahola.
//!
//! A pure `Control1` client: unlike the source plugins, this process does not
//! register with the daemon and publishes no sources — it exists so a phone
//! on the LAN can drive playback and source switching, which is how the
//! MVP's aux/Bluetooth switching gets exercised by hand. See
//! `docs/plans/05-http-control-plugin.md`.
//!
//! Binding `0.0.0.0` (the default) is deliberate — the point is reaching this
//! from a phone on the LAN — but there is no authentication of any kind, so
//! this belongs on a trusted network only.

mod control;
mod dto;
mod error;
mod handlers;
mod link;

use std::{net::SocketAddr, sync::Arc};

use clap::Parser;

use crate::{control::Control, handlers::AppState, link::DaemonLink};

#[derive(Debug, Parser)]
#[command(name = "batahola-plugin-control-http", version, about)]
struct Args {
    /// Address to bind the HTTP server to.
    #[arg(long, env = "BATAHOLA_HTTP_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,

    /// Bus address; defaults to $BATAHOLA_BUS_ADDRESS, then the session bus.
    #[arg(long, env = batahola_ipc::DEFAULT_BUS_ADDRESS_ENV)]
    bus: Option<String>,

    /// Log filter, e.g. "debug" or "info,batahola_plugin_control_http=debug".
    #[arg(long, env = "BATAHOLA_LOG", default_value = "info")]
    log: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&args.log))
        .init();

    // `DaemonLink::spawn` never fails and never blocks: it starts a
    // background reconnect loop and hands back a handle immediately. The
    // daemon may not be up yet — that is normal at boot on an appliance, not
    // a startup error — so the server below binds and starts answering with
    // 503s right away rather than waiting on the bus.
    let control: Arc<dyn Control> = Arc::new(DaemonLink::spawn(args.bus.clone()));
    let app = handlers::router(AppState { control });

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, "serving the control UI and API");
    axum::serve(listener, app).await?;

    Ok(())
}
