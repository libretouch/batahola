//! `batahola` — a control surface for the daemon, over the same `Control1`
//! interface every other control surface uses.
//!
//! Useful on a device with no screen, and a check that the public interface is
//! actually usable rather than only usable from the code that defines it.

use batahola_ipc::{DEFAULT_BUS_ADDRESS_ENV, metadata, proxy::ControlProxy};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "batahola", version, about)]
struct Args {
    /// Bus address; defaults to $BATAHOLA_BUS_ADDRESS, then the session bus,
    /// then the system bus.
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
    /// Get or set the bass cut: 0 (flat) down to -9.
    Bass {
        #[arg(allow_hyphen_values = true, value_parser = clap::value_parser!(i32).range(-9..=0))]
        level: Option<i32>,
    },
    /// Mute, unmute, or toggle.
    Mute {
        #[arg(value_parser = ["on", "off", "toggle"], default_value = "toggle")]
        state: String,
    },
}

/// `println!`, except that a closed output pipe (`batahola status | head -1`)
/// ends the program quietly, as it would for any Unix tool, instead of
/// panicking -- which, built with `panic = "abort"`, aborted with a core dump.
/// Any other write error is returned like the rest.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(err) = writeln!(std::io::stdout(), $($arg)*) {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                std::process::exit(0);
            }
            return Err(err.into());
        }
    }};
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let connection = batahola_ipc::connect(args.bus.as_deref()).await?;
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
        Command::Bass { level: Some(level) } => control.set_bass(level).await?,
        Command::Bass { level: None } => out!("{}", control.bass().await?),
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
            out!("status:  unknown ({other})");
            "unknown"
        }
    };
    out!("status:  {status}");

    let active = control.active_source().await?;
    out!(
        "source:  {}",
        if active.is_empty() { "(none)" } else { &active }
    );

    let track = metadata::decode(&control.metadata().await?);
    out!("track:   {}", track.display_label());
    if let Some(album) = &track.album {
        out!("album:   {album}");
    }
    if track.is_live() {
        out!("length:  live");
    } else if let Some(duration) = track.duration {
        out!("length:  {}", format_duration(duration));
    }

    out!("bass:    {}", control.bass().await?);
    out!(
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
        out!("no sources registered");
        return Ok(());
    }

    let active = control.active_source().await?;
    for source in sources {
        let marker = if source.id == active { "*" } else { " " };
        out!("{marker} {:<24} {}", source.id, source.display_name);
    }
    Ok(())
}

async fn volume(control: &ControlProxy<'_>, percent: Option<f64>) -> anyhow::Result<()> {
    if let Some(percent) = percent {
        anyhow::ensure!(
            (0.0..=100.0).contains(&percent),
            "volume must be between 0 and 100"
        );
        control.set_volume(percent / 100.0).await?;
    } else {
        out!("{:.0}%", control.volume().await? * 100.0);
    }
    Ok(())
}

fn format_duration(duration: std::time::Duration) -> String {
    let total = duration.as_secs();
    let (minutes, seconds) = (total / 60, total % 60);
    format!("{minutes}:{seconds:02}")
}
