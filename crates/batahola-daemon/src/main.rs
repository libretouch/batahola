//! The Batahola playback daemon.

mod bass;
mod config;
mod fade;
mod registry;
mod service;
mod state;
mod volume_store;

use std::path::PathBuf;

use anyhow::Context as _;
use batahola_audio::{AudioBackend, SinkConfig};
use clap::{Parser, ValueEnum};

use crate::{config::DaemonConfig, registry::Registry};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackendChoice {
    /// Wire plugin nodes into a PipeWire graph. Requires the
    /// `pipewire-backend` feature.
    Pipewire,
    /// Run the real policy but produce no sound. For development.
    Null,
}

#[derive(Debug, Parser)]
#[command(name = "batahola-daemon", version, about)]
struct Args {
    /// Configuration file. Missing is fine; malformed is not.
    #[arg(short, long, default_value = config::DEFAULT_CONFIG_PATH, env = "BATAHOLA_CONFIG")]
    config: PathBuf,

    /// Directory of drop-in fragments merged over the config file, in
    /// filename order. This is where third-party plugin packages install
    /// their settings.
    #[arg(long, default_value = config::DEFAULT_CONFIG_DIR, env = "BATAHOLA_CONFIG_DIR")]
    config_dir: PathBuf,

    /// Audio backend.
    #[arg(long, value_enum, default_value_t = BackendChoice::Pipewire)]
    audio: BackendChoice,

    /// Override the sink rate in Hz.
    #[arg(long)]
    sink_rate: Option<u32>,

    /// Print the resolved configuration and the resampling plan, then exit.
    #[arg(long)]
    check: bool,

    #[arg(long, default_value = "info", env = "BATAHOLA_LOG")]
    log: String,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&args.log))
        .init();

    let mut config = DaemonConfig::load_with_dropins(&args.config, Some(&args.config_dir))
        .with_context(|| format!("loading {}", args.config.display()))?;

    if let Some(rate) = args.sink_rate {
        config.sink.rate_hz = rate;
    }

    // Validate before touching hardware, so a bad rate is a startup error
    // rather than a stream that plays at the wrong pitch.
    let sink_rate = config.sink.sample_rate().context("invalid sink rate")?;

    if args.check {
        return report(&config, sink_rate);
    }

    let backend = open_backend(args.audio, &config.sink)?;
    let registry = Registry::new(config.clone());

    tracing::info!(
        %sink_rate,
        backend = ?args.audio,
        latency = ?config.sink.quantum_latency()?,
        "starting"
    );

    run(backend, registry, config)
}

fn open_backend(choice: BackendChoice, sink: &SinkConfig) -> anyhow::Result<Box<dyn AudioBackend>> {
    match choice {
        BackendChoice::Null => {
            #[cfg(feature = "null")]
            {
                Ok(Box::new(batahola_audio::NullBackend::new(sink)?))
            }
            #[cfg(not(feature = "null"))]
            {
                let _ = sink;
                anyhow::bail!("built without the `null` feature")
            }
        }
        BackendChoice::Pipewire => {
            #[cfg(feature = "pipewire-backend")]
            {
                Ok(Box::new(
                    batahola_audio::pipewire_backend::PipewireBackend::new(sink)?,
                ))
            }
            #[cfg(not(feature = "pipewire-backend"))]
            {
                let _ = sink;
                anyhow::bail!(
                    "built without the `pipewire-backend` feature; \
                     rebuild with --features pipewire-backend, or run with --audio null"
                )
            }
        }
    }
}

/// `--check`: show what the daemon would do without doing it.
fn report(config: &DaemonConfig, sink_rate: batahola_core::SampleRate) -> anyhow::Result<()> {
    use batahola_core::{
        ClockClass, SampleRate, StreamFormat,
        audio::{ChannelLayout, SampleFormat},
    };

    println!("sink rate:  {sink_rate}");
    println!(
        "device:     {}",
        if config.sink.device.is_empty() {
            "(default)"
        } else {
            &config.sink.device
        }
    );
    println!("forced:     {}", config.sink.force_rate);
    println!(
        "quantum:    {} frames ({:?})",
        config.sink.quantum_frames,
        config.sink.quantum_latency()?
    );
    println!(
        "aux MCLK:   {}",
        if config.sink.aux_shares_mclk {
            "shared with DAC"
        } else {
            "separate"
        }
    );
    println!();

    println!("resampling plan:");
    let cases = [
        ("file 44.1k", 44_100, ClockClass::Clockless),
        ("file 48k", 48_000, ClockClass::Clockless),
        ("bluetooth 44.1k", 44_100, ClockClass::RemoteClocked),
        (
            "aux in",
            config.sink.rate_hz,
            ClockClass::HardwareClocked {
                shares_mclk: config.sink.aux_shares_mclk,
            },
        ),
    ];
    for (label, rate, clock) in cases {
        let Ok(rate) = SampleRate::new(rate) else {
            continue;
        };
        let format = StreamFormat {
            rate,
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::F32,
            clock,
        };
        println!(
            "  {label:<16} {}",
            batahola_audio::resample::explain(&format, sink_rate)
        );
    }
    println!();

    let routing = &config.routing;
    println!("routing:");
    println!("  policy      {:?}", routing.policy);
    println!(
        "  crossfade   {} ms, {:?}{}",
        routing.crossfade.duration_ms,
        routing.crossfade.curve,
        if routing.overlap {
            ""
        } else {
            ", one after the other"
        }
    );
    if routing.policy == config::RoutingPolicy::Priority {
        println!("  default priority   {}", routing.default_priority);
        println!("  user choice bonus  {}", routing.user_choice_bonus);
        println!("  preemption         {}", routing.allow_preemption);
        for (source, priority) in &routing.source_priority {
            println!("  source {source:<14} {priority}");
        }
    }
    println!();

    if config.plugins.is_empty() {
        println!("plugins:    (no overrides configured)");
    } else {
        println!("plugins:");
        for (plugin, settings) in &config.plugins {
            let id = batahola_core::PluginId::new(plugin.clone());
            println!(
                "  {plugin:<14} mix={:<9} crossfade={} ms{}",
                format!(
                    "{:?}",
                    config.mix_for(&id, batahola_core::MixMode::Exclusive)
                )
                .to_lowercase(),
                config.crossfade_duration_for(&id).as_millis(),
                settings
                    .priority
                    .map_or_else(String::new, |p| format!("  priority={p}"))
            );
        }
    }

    Ok(())
}

/// Serve the bus interfaces until shutdown.
///
/// Exports `Daemon1` and `Control1` (see [`service`]) and wires them to
/// [`Registry`] and the backend via [`state::DaemonState`]. The policy those
/// interfaces enforce is complete and tested independently — see
/// [`registry`] and [`batahola_audio::resample`].
fn run(
    backend: Box<dyn AudioBackend>,
    registry: Registry,
    config: DaemonConfig,
) -> anyhow::Result<()> {
    tokio::runtime::Runtime::new()
        .context("building the async runtime")?
        .block_on(service::serve(backend, registry, config))
}
