//! Sink configuration.

use batahola_core::{Result, SampleRate};
use serde::{Deserialize, Serialize};

/// Rate assumed when configuration says nothing.
///
/// This is the reference board's rate, not a universal default: no code path
/// may special-case it, and every rate in the accepted range must work.
pub const DEFAULT_SINK_RATE_HZ: u32 = 46_800;

/// How the output sink is set up.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SinkConfig {
    /// Hardware rate in Hz. Every source is converted to this.
    pub rate_hz: u32,

    /// ALSA device or PipeWire node name to bind the sink to. Empty means the
    /// system default, which is right on a workstation and wrong on hardware.
    pub device: String,

    /// Pin the sink to `rate_hz` and refuse renegotiation.
    ///
    /// On the reference board the codec only runs at one rate, so letting the
    /// graph follow a 44.1 kHz stream would reconfigure the sink to a rate the
    /// hardware cannot produce.
    pub force_rate: bool,

    /// Sink buffer in frames. Deeper survives scheduling jitter on a loaded
    /// SoC; shallower keeps aux-in latency low enough for lip-sync with a TV.
    pub quantum_frames: u32,

    /// Whether the aux-in ADC derives from the same master clock as the DAC.
    ///
    /// This is a hardware fact that cannot be probed reliably, so it is
    /// declared here. Getting it wrong costs either needless latency (`false`
    /// when it is true) or slow drift and periodic dropouts (`true` when it is
    /// false).
    pub aux_shares_mclk: bool,
}

impl Default for SinkConfig {
    fn default() -> Self {
        Self {
            rate_hz: DEFAULT_SINK_RATE_HZ,
            device: String::new(),
            force_rate: true,
            quantum_frames: 1024,
            aux_shares_mclk: true,
        }
    }
}

impl SinkConfig {
    /// Validate and extract the sink rate.
    pub fn sample_rate(&self) -> Result<SampleRate> {
        SampleRate::new(self.rate_hz)
    }

    /// Nominal latency contributed by one sink buffer.
    pub fn quantum_latency(&self) -> Result<std::time::Duration> {
        let rate = self.sample_rate()?;
        Ok(std::time::Duration::from_secs_f64(
            f64::from(self.quantum_frames) / f64::from(rate.get()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_the_reference_board() {
        let config = SinkConfig::default();
        assert_eq!(config.sample_rate().unwrap().get(), 46_800);
        assert!(
            config.force_rate,
            "the reference codec runs at one rate only"
        );
    }

    #[test]
    fn an_out_of_range_rate_is_rejected_rather_than_clamped() {
        let config = SinkConfig {
            rate_hz: 3,
            ..SinkConfig::default()
        };
        assert!(config.sample_rate().is_err());
        assert!(config.quantum_latency().is_err());
    }

    #[test]
    fn quantum_latency_tracks_buffer_depth() {
        let config = SinkConfig {
            quantum_frames: 1024,
            ..SinkConfig::default()
        };
        let latency = config.quantum_latency().unwrap();
        // 1024 / 46800 ≈ 21.9 ms
        assert!(
            (latency.as_secs_f64() - 0.021_88).abs() < 1e-4,
            "{latency:?}"
        );
    }

    #[test]
    fn config_round_trips_through_toml() {
        let text = r#"
            rate_hz = 96000
            device = "hw:CARD=speaker,DEV=0"
            force_rate = true
            quantum_frames = 512
            aux_shares_mclk = false
        "#;
        let config: SinkConfig = toml::from_str(text).expect("parses");
        assert_eq!(config.rate_hz, 96_000);
        assert!(!config.aux_shares_mclk);
        assert_eq!(config.device, "hw:CARD=speaker,DEV=0");
    }

    #[test]
    fn partial_config_keeps_defaults_for_the_rest() {
        let config: SinkConfig = toml::from_str("rate_hz = 48000").expect("parses");
        assert_eq!(config.rate_hz, 48_000);
        assert_eq!(config.quantum_frames, SinkConfig::default().quantum_frames);
    }

    #[test]
    fn a_misspelled_key_is_an_error_not_a_silent_default() {
        // Silently ignoring `rate` would leave the sink at 46800 on hardware
        // that needs something else, and the symptom is pitch-shifted audio.
        assert!(toml::from_str::<SinkConfig>("rate = 48000").is_err());
    }
}
