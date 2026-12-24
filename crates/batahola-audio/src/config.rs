//! Sink configuration.

use batahola_core::{Error, Result, SampleRate, Volume};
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

    /// PipeWire node name of a filter that sources link into instead of the
    /// sink -- a filter-chain in front of the speaker, for tone controls.
    /// Its output must reach the sink on its own (the filter-chain's
    /// `target.object`). Empty links sources straight to the sink. Master
    /// volume stays on the sink's hardware route either way.
    pub filter: String,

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

    /// How volume maps to output gain: breakpoints `[volume, dB]`, volume in
    /// `0.0..=1.0`, gain linear in dB between them.
    ///
    /// Empty (the default) keeps the perceptual cube law, which matches
    /// alsamixer. A device whose amplifier and speaker want a steeper law --
    /// most of the range spent well below full scale, as a speaker's own
    /// firmware typically does -- lists it here. Volume 0 is always silence;
    /// below the first breakpoint the first breakpoint's gain applies, above
    /// the last the last one's.
    pub volume_curve_db: Vec<[f32; 2]>,

    /// Fixed gain added to every volume, in dB (at most 0): headroom or
    /// calibration of the whole output chain.
    pub volume_trim_db: f32,
}

/// Quietest accepted gain anywhere in the volume curve or trim. Below this a
/// volume is inaudible on any hardware; lower values are a mistake.
pub const MIN_VOLUME_DB: f32 = -120.0;

/// A validated volume law: how a [`Volume`] becomes output amplitude.
#[derive(Debug, Clone, PartialEq)]
pub struct VolumeLaw {
    /// Breakpoints, ascending in volume and in gain. Empty: cube law.
    points: Vec<(f32, f32)>,
    trim: f32,
}

impl VolumeLaw {
    /// The output amplitude for `volume`, trim included.
    #[must_use]
    pub fn amplitude(&self, volume: Volume) -> f32 {
        let v = volume.get();
        if v <= 0.0 {
            return 0.0;
        }
        let gain = if self.points.is_empty() {
            volume.amplitude()
        } else {
            db_to_amplitude(self.gain_db(v))
        };
        gain * self.trim
    }

    fn gain_db(&self, v: f32) -> f32 {
        let (first_v, first_db) = self.points[0];
        if v <= first_v {
            return first_db;
        }
        for pair in self.points.windows(2) {
            let ((v0, db0), (v1, db1)) = (pair[0], pair[1]);
            if v <= v1 {
                return db0 + (db1 - db0) * (v - v0) / (v1 - v0);
            }
        }
        self.points[self.points.len() - 1].1
    }
}

impl Default for VolumeLaw {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            trim: 1.0,
        }
    }
}

fn db_to_amplitude(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

impl Default for SinkConfig {
    fn default() -> Self {
        Self {
            rate_hz: DEFAULT_SINK_RATE_HZ,
            device: String::new(),
            filter: String::new(),
            force_rate: true,
            quantum_frames: 1024,
            aux_shares_mclk: true,
            volume_curve_db: Vec::new(),
            volume_trim_db: 0.0,
        }
    }
}

impl SinkConfig {
    /// Validate and extract the sink rate.
    pub fn sample_rate(&self) -> Result<SampleRate> {
        SampleRate::new(self.rate_hz)
    }

    /// Validate `volume_curve_db` and `volume_trim_db` into a [`VolumeLaw`].
    ///
    /// Breakpoints must ascend in volume within `0.0..=1.0` and never get
    /// quieter as volume rises; gains and trim must lie between
    /// [`MIN_VOLUME_DB`] and 0 dB.
    pub fn volume_law(&self) -> Result<VolumeLaw> {
        let reject = |why: &str| Err(Error::InvalidVolumeCurve(why.to_owned()));
        let db_ok = |db: f32| db.is_finite() && (MIN_VOLUME_DB..=0.0).contains(&db);
        if !db_ok(self.volume_trim_db) {
            return reject("volume_trim_db must be between -120 and 0 dB");
        }
        let mut points = Vec::with_capacity(self.volume_curve_db.len());
        for &[v, db] in &self.volume_curve_db {
            if !(v.is_finite() && v > 0.0 && v <= 1.0) {
                return reject("volume_curve_db volumes must lie in (0, 1]");
            }
            if !db_ok(db) {
                return reject("volume_curve_db gains must be between -120 and 0 dB");
            }
            if let Some(&(last_v, last_db)) = points.last()
                && (v <= last_v || db < last_db)
            {
                return reject(
                    "volume_curve_db must ascend in volume and never get quieter as volume rises",
                );
            }
            points.push((v, db));
        }
        Ok(VolumeLaw {
            points,
            trim: db_to_amplitude(self.volume_trim_db),
        })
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

    fn law(curve: &[[f32; 2]], trim: f32) -> VolumeLaw {
        SinkConfig {
            volume_curve_db: curve.to_vec(),
            volume_trim_db: trim,
            ..SinkConfig::default()
        }
        .volume_law()
        .unwrap()
    }

    fn db(amplitude: f32) -> f32 {
        20.0 * amplitude.log10()
    }

    fn vol(v: f32) -> Volume {
        Volume::new(v).unwrap()
    }

    #[test]
    fn the_default_law_is_the_cube_law() {
        let law = SinkConfig::default().volume_law().unwrap();
        assert!((law.amplitude(vol(0.5)) - 0.125).abs() < 1e-6);
        assert!((law.amplitude(vol(1.0)) - 1.0).abs() < 1e-6);
        assert!(law.amplitude(vol(0.0)).abs() < f32::EPSILON);
    }

    #[test]
    fn a_curve_interpolates_linearly_in_decibels() {
        let law = law(&[[0.1, -66.0], [0.5, -31.0], [1.0, 0.0]], 0.0);
        assert!((db(law.amplitude(vol(0.1))) + 66.0).abs() < 0.01);
        assert!((db(law.amplitude(vol(0.3))) + 48.5).abs() < 0.01);
        assert!((db(law.amplitude(vol(0.75))) + 15.5).abs() < 0.01);
        assert!(db(law.amplitude(vol(1.0))).abs() < 0.01);
        // Below the first breakpoint: its gain; zero is silence.
        assert!((db(law.amplitude(vol(0.05))) + 66.0).abs() < 0.01);
        assert!(law.amplitude(vol(0.0)).abs() < f32::EPSILON);
    }

    #[test]
    fn the_trim_offsets_every_volume() {
        let law = law(&[[0.5, -30.0], [1.0, 0.0]], -10.0);
        assert!((db(law.amplitude(vol(1.0))) + 10.0).abs() < 0.01);
        assert!((db(law.amplitude(vol(0.5))) + 40.0).abs() < 0.01);
    }

    #[test]
    fn a_malformed_curve_or_trim_is_rejected() {
        let bad: &[(&[[f32; 2]], f32)] = &[
            (&[[0.5, -30.0], [0.4, -20.0]], 0.0), // volume descends
            (&[[0.4, -20.0], [0.5, -30.0]], 0.0), // gets quieter
            (&[[1.5, 0.0]], 0.0),                 // volume out of range
            (&[[0.0, -60.0]], 0.0),               // volume zero
            (&[[1.0, 3.0]], 0.0),                 // gain above unity
            (&[[1.0, f32::NAN]], 0.0),
            (&[], 1.0), // trim above unity
            (&[], -130.0),
        ];
        for (curve, trim) in bad {
            let config = SinkConfig {
                volume_curve_db: curve.to_vec(),
                volume_trim_db: *trim,
                ..SinkConfig::default()
            };
            assert!(
                config.volume_law().is_err(),
                "{curve:?} trim {trim} should be rejected"
            );
        }
    }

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
