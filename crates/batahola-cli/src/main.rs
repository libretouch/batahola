//! `batahola` — a control surface for the daemon, over the same `Control1`
//! interface every other control surface uses.
//!
//! Useful on a device with no screen, and a check that the public interface is
//! actually usable rather than only usable from the code that defines it.

use batahola_ipc::{DEFAULT_BUS_ADDRESS_ENV, metadata, proxy::ControlProxy};
use clap::{Parser, Subcommand};
use zbus::Connection;

#[derive(Debug, Parser)]
#[command(name = "batahola", version, about)]
struct Args {
    /// Bus address; defaults to $BATAHOLA_BUS_ADDRESS, then the session bus.
    #[arg(long, env = DEFAULT_BUS_ADDRESS_ENV)]
    bus: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show transport state and the current track.
    Status,
    /// List every source across all registered plugins.
    Sources,
    /// Make a source active.
    Use {
        source: String,
    },
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    /// Seek to an absolute position in seconds.
    Seek {
        seconds: f64,
    },
    /// Get or set the volume, as a percentage.
    Volume {
        percent: Option<f64>,
    },
    /// Mute, unmute, or toggle.
    Mute {
        #[arg(value_parser = ["on", "off", "toggle"], default_value = "toggle")]
        state: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let connection = match &args.bus {
        Some(address) => {
            zbus::connection::Builder::address(address.as_str())?
                .build()
                .await?
        }
        None => Connection::session().await?,
    };
    let control = ControlProxy::new(&connection).await?;

    match args.command {
        Command::Status => status(&control).await?,
        Command::Sources => sources(&control).await?,
        Command::Use { source } => control.activate_source(&source).await?,
        Command::Play => control.play().await?,
        Command::Pause => control.pause().await?,
        Command::Stop => control.stop().await?,
        Command::Next => control.next().await?,
        Command::Previous => control.previous().await?,
        Command::Seek { seconds } => {
            anyhow::ensure!(seconds >= 0.0, "position must not be negative");
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            control.seek((seconds * 1_000_000.0) as u64).await?;
        }
        Command::Volume { percent } => volume(&control, percent).await?,
        Command::Mute { state } => {
            let muted = match state.as_str() {
                "on" => true,
                "off" => false,
                _ => !control.muted().await?,
            };
            control.set_muted(muted).await?;
        }
    }

    Ok(())
}

async fn status(control: &ControlProxy<'_>) -> anyhow::Result<()> {
    let status = match control.status().await? {
        0 => "stopped",
        1 => "playing",
        2 => "paused",
        3 => "buffering",
        other => {
            println!("status:  unknown ({other})");
            "unknown"
        }
    };
    println!("status:  {status}");

    let active = control.active_source().await?;
    println!(
        "source:  {}",
        if active.is_empty() { "(none)" } else { &active }
    );

    let track = metadata::decode(&control.metadata().await?);
    println!("track:   {}", track.display_label());
    if let Some(album) = &track.album {
        println!("album:   {album}");
    }
    if track.is_live() {
        println!("length:  live");
    } else if let Some(duration) = track.duration {
        println!("length:  {}", format_duration(duration));
    }

    println!(
        "volume:  {:.0}%{}",
        control.volume().await? * 100.0,
        if control.muted().await? {
            " (muted)"
        } else {
            ""
        }
    );

    Ok(())
}

async fn sources(control: &ControlProxy<'_>) -> anyhow::Result<()> {
    let sources = control.list_sources().await?;
    if sources.is_empty() {
        println!("no sources registered");
        return Ok(());
    }

    let active = control.active_source().await?;
    for source in sources {
        let marker = if source.id == active { "*" } else { " " };
        println!("{marker} {:<24} {}", source.id, source.display_name);
    }
    Ok(())
}

async fn volume(control: &ControlProxy<'_>, percent: Option<f64>) -> anyhow::Result<()> {
    match percent {
        Some(percent) => {
            anyhow::ensure!(
                (0.0..=100.0).contains(&percent),
                "volume must be between 0 and 100"
            );
            control.set_volume(percent / 100.0).await?;
        }
        None => println!("{:.0}%", control.volume().await? * 100.0),
    }
    Ok(())
}

fn format_duration(duration: std::time::Duration) -> String {
    let total = duration.as_secs();
    let (minutes, seconds) = (total / 60, total % 60);
    format!("{minutes}:{seconds:02}")
}
