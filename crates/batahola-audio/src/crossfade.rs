//! Smooth transitions between sources.
//!
//! Switching sources abruptly produces a click at the discontinuity and, on a
//! speaker in a room, sounds like a fault. Every transition is therefore a
//! gain ramp: the outgoing source fades down while the incoming one fades up.
//!
//! This stays consistent with the daemon never touching PCM — a crossfade is a
//! pair of node gain ramps applied in the graph, not a mix computed here. This
//! module decides the shape of the ramp; the backend applies it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default transition length.
pub const DEFAULT_CROSSFADE_MS: u64 = 500;

/// The shape of the gain ramp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrossfadeCurve {
    /// `cos`/`sin` ramps, so the two gains satisfy `out² + in² = 1`.
    ///
    /// The right default. Two different sources are uncorrelated, so their
    /// powers add rather than their amplitudes; holding total *power* constant
    /// is what keeps perceived loudness steady through the transition.
    #[default]
    EqualPower,

    /// Straight lines, with `out + in = 1`.
    ///
    /// Correct only for correlated material — the same signal on both sides,
    /// as when re-linking one source after a graph change. Between different
    /// sources it dips about 3 dB in the middle, which is audible as a dropout.
    Linear,
}

impl CrossfadeCurve {
    /// Gains for the outgoing and incoming source at `progress` in `0.0..=1.0`.
    #[must_use]
    pub fn gains(self, progress: f32) -> (f32, f32) {
        let t = progress.clamp(0.0, 1.0);
        match self {
            Self::EqualPower => {
                let angle = t * std::f32::consts::FRAC_PI_2;
                (angle.cos(), angle.sin())
            }
            Self::Linear => (1.0 - t, t),
        }
    }
}

/// How transitions are performed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrossfadeConfig {
    /// Transition length in milliseconds. `0` switches instantly.
    pub duration_ms: u64,
    pub curve: CrossfadeCurve,
}

impl Default for CrossfadeConfig {
    fn default() -> Self {
        Self {
            duration_ms: DEFAULT_CROSSFADE_MS,
            curve: CrossfadeCurve::default(),
        }
    }
}

impl CrossfadeConfig {
    #[must_use]
    pub const fn duration(&self) -> Duration {
        Duration::from_millis(self.duration_ms)
    }

    /// Whether this configuration means "switch immediately".
    #[must_use]
    pub const fn is_instant(&self) -> bool {
        self.duration_ms == 0
    }
}

/// A transition in progress.
///
/// Driven by elapsed time rather than by a sample counter, because the daemon
/// applies gains to graph nodes and is not sample-synchronous with them.
#[derive(Debug, Clone, Copy)]
pub struct Crossfade {
    config: CrossfadeConfig,
}

impl Crossfade {
    #[must_use]
    pub const fn new(config: CrossfadeConfig) -> Self {
        Self { config }
    }

    /// Progress in `0.0..=1.0` after `elapsed`.
    ///
    /// An instant crossfade is complete at once, rather than dividing by zero.
    #[must_use]
    pub fn progress(&self, elapsed: Duration) -> f32 {
        if self.config.is_instant() {
            return 1.0;
        }
        let total = self.config.duration().as_secs_f32();
        (elapsed.as_secs_f32() / total).clamp(0.0, 1.0)
    }

    /// Gains for the outgoing and incoming source after `elapsed`.
    #[must_use]
    pub fn gains(&self, elapsed: Duration) -> (f32, f32) {
        self.config.curve.gains(self.progress(elapsed))
    }

    /// Gain for a source fading in on its own, with nothing being replaced.
    ///
    /// Used when a parallel source joins the mix, and when the first source
    /// starts from silence.
    #[must_use]
    pub fn fade_in(&self, elapsed: Duration) -> f32 {
        self.gains(elapsed).1
    }

    /// Gain for a source fading out on its own, with nothing replacing it.
    #[must_use]
    pub fn fade_out(&self, elapsed: Duration) -> f32 {
        self.gains(elapsed).0
    }

    #[must_use]
    pub fn is_complete(&self, elapsed: Duration) -> bool {
        elapsed >= self.config.duration()
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.config.duration()
    }
}

#[cfg(test)]
// The float comparisons below are against values that are exactly
// representable (0.0, 1.0) or produced by the same arithmetic being asserted;
// anything approximate uses TOLERANCE explicitly.
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    const TOLERANCE: f32 = 1e-5;

    #[test]
    fn a_ramp_starts_and_ends_at_the_extremes() {
        for curve in [CrossfadeCurve::EqualPower, CrossfadeCurve::Linear] {
            let (out, incoming) = curve.gains(0.0);
            assert!((out - 1.0).abs() < TOLERANCE, "{curve:?}");
            assert!(incoming.abs() < TOLERANCE, "{curve:?}");

            let (out, incoming) = curve.gains(1.0);
            assert!(out.abs() < TOLERANCE, "{curve:?}");
            assert!((incoming - 1.0).abs() < TOLERANCE, "{curve:?}");
        }
    }

    #[test]
    fn equal_power_holds_total_power_constant() {
        // The reason this is the default: uncorrelated sources add in power,
        // so constant power is constant perceived loudness.
        for step in 0u8..=20 {
            let t = f32::from(step) / 20.0;
            let (out, incoming) = CrossfadeCurve::EqualPower.gains(t);
            let power = out.mul_add(out, incoming * incoming);
            assert!((power - 1.0).abs() < TOLERANCE, "power {power} at t={t}");
        }
    }

    #[test]
    fn linear_dips_three_decibels_at_the_midpoint() {
        // Documents why linear is not the default.
        let (out, incoming) = CrossfadeCurve::Linear.gains(0.5);
        let power = out.mul_add(out, incoming * incoming);
        assert!((power - 0.5).abs() < TOLERANCE, "power {power}");

        let db = 10.0 * power.log10();
        assert!((db + 3.0103).abs() < 1e-3, "{db} dB");
    }

    #[test]
    fn progress_is_clamped_at_both_ends() {
        let fade = Crossfade::new(CrossfadeConfig::default());
        assert_eq!(fade.progress(Duration::ZERO), 0.0);
        assert_eq!(fade.progress(Duration::from_secs(10)), 1.0);
        assert!((fade.progress(Duration::from_millis(250)) - 0.5).abs() < TOLERANCE);
    }

    #[test]
    fn an_instant_crossfade_completes_immediately_without_dividing_by_zero() {
        let fade = Crossfade::new(CrossfadeConfig {
            duration_ms: 0,
            ..Default::default()
        });
        assert_eq!(fade.progress(Duration::ZERO), 1.0);
        assert!(fade.is_complete(Duration::ZERO));

        let (out, incoming) = fade.gains(Duration::ZERO);
        assert!(out.abs() < TOLERANCE);
        assert!((incoming - 1.0).abs() < TOLERANCE);
    }

    #[test]
    fn the_default_is_five_hundred_milliseconds_of_equal_power() {
        let config = CrossfadeConfig::default();
        assert_eq!(config.duration(), Duration::from_millis(500));
        assert_eq!(config.curve, CrossfadeCurve::EqualPower);
        assert!(!config.is_instant());
    }

    #[test]
    fn a_lone_fade_in_rises_from_silence() {
        let fade = Crossfade::new(CrossfadeConfig::default());
        assert!(fade.fade_in(Duration::ZERO).abs() < TOLERANCE);
        assert!((fade.fade_in(Duration::from_millis(500)) - 1.0).abs() < TOLERANCE);
        assert!((fade.fade_out(Duration::ZERO) - 1.0).abs() < TOLERANCE);
    }

    #[test]
    fn completion_is_reported_at_the_boundary() {
        let fade = Crossfade::new(CrossfadeConfig::default());
        assert!(!fade.is_complete(Duration::from_millis(499)));
        assert!(fade.is_complete(Duration::from_millis(500)));
    }

    #[test]
    fn config_parses_from_toml() {
        let config: CrossfadeConfig =
            toml::from_str("duration_ms = 250\ncurve = \"linear\"").unwrap();
        assert_eq!(config.duration(), Duration::from_millis(250));
        assert_eq!(config.curve, CrossfadeCurve::Linear);
    }
}
