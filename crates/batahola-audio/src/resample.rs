//! Choosing a conversion strategy for one source.
//!
//! Everything entering the graph must end up at the sink rate, which on the
//! reference hardware is 46800 Hz. The interesting question is not the ratio
//! but the *clock*: a source whose samples originate from a crystal other than
//! the DAC's will drift, and no fixed ratio can hold it forever.

use batahola_core::{ClockClass, SampleRate, StreamFormat};

/// How large a fixed polyphase filter bank we are willing to build.
///
/// 48 kHz and 44.1 kHz into 46800 Hz reduce to 39/40 and 52/49, so the common
/// cases sit far below this. Anything past it is cheaper to serve with sinc
/// interpolation than with an enormous bank.
pub const MAX_POLYPHASE_PHASES: u32 = 512;

/// The conversion applied between a source and the sink.
// No `Eq`/`Hash`: the ratio variants carry an `f64`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResamplerMode {
    /// No conversion. The source is already at the sink rate and its clock
    /// cannot drift against the DAC.
    Bypass,

    /// A fixed rational ratio, `sink_rate / source_rate` in lowest terms.
    ///
    /// Cheap and exact: the filter bank is built once at link time.
    FixedRatio { numerator: u32, denominator: u32 },

    /// Arbitrary-ratio interpolation at a fixed nominal rate.
    ///
    /// The clock is stable but the ratio does not reduce to a practical bank.
    ArbitraryRatio { nominal: f64 },

    /// Continuously corrected conversion.
    ///
    /// The ratio starts at `nominal` and is nudged by a control loop reading
    /// buffer fill, absorbing the drift between the source's clock and the
    /// DAC's. Costs latency — the buffer must be deep enough to absorb the
    /// error the loop is still correcting.
    Adaptive { nominal: f64 },
}

impl ResamplerMode {
    /// Whether this mode needs a control loop reading buffer fill.
    #[must_use]
    pub const fn is_adaptive(self) -> bool {
        matches!(self, Self::Adaptive { .. })
    }

    /// Whether samples reach the sink untouched.
    #[must_use]
    pub const fn is_bypass(self) -> bool {
        matches!(self, Self::Bypass)
    }
}

/// Decide how `source` should be converted to reach `sink_rate`.
///
/// The clock class dominates: a drifting source gets [`ResamplerMode::Adaptive`]
/// even when its nominal rate already equals the sink's, because matching
/// rates on paper says nothing about matching crystals.
#[must_use]
pub fn plan_resampling(source: &StreamFormat, sink_rate: SampleRate) -> ResamplerMode {
    let nominal = f64::from(sink_rate.get()) / f64::from(source.rate.get());

    if source.clock.needs_drift_compensation() {
        return ResamplerMode::Adaptive { nominal };
    }

    if source.rate == sink_rate {
        return ResamplerMode::Bypass;
    }

    let (numerator, denominator) = source.rate.ratio_to(sink_rate);
    if numerator <= MAX_POLYPHASE_PHASES && denominator <= MAX_POLYPHASE_PHASES {
        ResamplerMode::FixedRatio {
            numerator,
            denominator,
        }
    } else {
        ResamplerMode::ArbitraryRatio { nominal }
    }
}

/// A short human-readable justification, for `--explain` output and logs.
///
/// Silence and glitches are the two failure modes here and both are miserable
/// to diagnose from a device with no screen, so the daemon logs the reasoning
/// for every link it makes.
#[must_use]
pub fn explain(source: &StreamFormat, sink_rate: SampleRate) -> String {
    let mode = plan_resampling(source, sink_rate);
    let clock = match source.clock {
        ClockClass::Clockless => "no inherent clock",
        ClockClass::RemoteClocked => "remote clock, will drift",
        ClockClass::HardwareClocked { shares_mclk: true } => "local ADC on the shared MCLK",
        ClockClass::HardwareClocked { shares_mclk: false } => "local ADC on a separate clock",
    };

    match mode {
        ResamplerMode::Bypass => {
            format!("{} -> {sink_rate}: bypass ({clock})", source.rate)
        }
        ResamplerMode::FixedRatio {
            numerator,
            denominator,
        } => format!(
            "{} -> {sink_rate}: fixed {numerator}/{denominator} ({clock})",
            source.rate
        ),
        ResamplerMode::ArbitraryRatio { nominal } => format!(
            "{} -> {sink_rate}: arbitrary ratio {nominal:.6} ({clock})",
            source.rate
        ),
        ResamplerMode::Adaptive { nominal } => format!(
            "{} -> {sink_rate}: adaptive from {nominal:.6} ({clock})",
            source.rate
        ),
    }
}

#[cfg(test)]
mod tests {
    use batahola_core::audio::{ChannelLayout, SampleFormat};

    use super::*;

    fn sink() -> SampleRate {
        SampleRate::new(46_800).unwrap()
    }

    fn format(rate: u32, clock: ClockClass) -> StreamFormat {
        StreamFormat {
            rate: SampleRate::new(rate).unwrap(),
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::F32,
            clock,
        }
    }

    #[test]
    fn local_files_get_a_small_fixed_ratio() {
        assert_eq!(
            plan_resampling(&format(48_000, ClockClass::Clockless), sink()),
            ResamplerMode::FixedRatio {
                numerator: 39,
                denominator: 40
            }
        );
        assert_eq!(
            plan_resampling(&format(44_100, ClockClass::Clockless), sink()),
            ResamplerMode::FixedRatio {
                numerator: 52,
                denominator: 49
            }
        );
    }

    #[test]
    fn aux_in_on_the_shared_mclk_bypasses_entirely() {
        let aux = format(46_800, ClockClass::HardwareClocked { shares_mclk: true });
        assert_eq!(plan_resampling(&aux, sink()), ResamplerMode::Bypass);
    }

    #[test]
    fn aux_in_on_a_separate_clock_must_adapt_despite_matching_rates() {
        let aux = format(46_800, ClockClass::HardwareClocked { shares_mclk: false });
        let mode = plan_resampling(&aux, sink());
        assert!(mode.is_adaptive());
        assert!(!mode.is_bypass());
    }

    #[test]
    fn a_remote_clock_always_adapts_even_at_the_sink_rate() {
        // The trap this whole design exists to avoid: identical nominal rates
        // look like a bypass, then drift silently until the buffer runs dry.
        let cast = format(46_800, ClockClass::RemoteClocked);
        assert_eq!(
            plan_resampling(&cast, sink()),
            ResamplerMode::Adaptive { nominal: 1.0 }
        );
    }

    #[test]
    fn bluetooth_at_a_standard_rate_adapts_rather_than_using_a_fixed_ratio() {
        let bt = format(44_100, ClockClass::RemoteClocked);
        assert!(plan_resampling(&bt, sink()).is_adaptive());
    }

    #[test]
    fn an_awkward_stable_rate_falls_back_to_interpolation() {
        let odd = format(44_101, ClockClass::Clockless);
        match plan_resampling(&odd, sink()) {
            ResamplerMode::ArbitraryRatio { nominal } => {
                assert!((nominal - 46_800.0 / 44_101.0).abs() < 1e-12);
            }
            other => panic!("expected arbitrary-ratio interpolation, got {other:?}"),
        }
    }

    #[test]
    fn policy_holds_for_a_sink_rate_that_is_not_the_reference_board() {
        // Nothing may be special-cased for 46800.
        let sink_48k = SampleRate::new(48_000).unwrap();
        assert_eq!(
            plan_resampling(&format(48_000, ClockClass::Clockless), sink_48k),
            ResamplerMode::Bypass
        );
        assert_eq!(
            plan_resampling(&format(44_100, ClockClass::Clockless), sink_48k),
            ResamplerMode::FixedRatio {
                numerator: 160,
                denominator: 147
            }
        );
    }

    #[test]
    fn explanations_name_the_clock() {
        let text = explain(&format(44_100, ClockClass::RemoteClocked), sink());
        assert!(text.contains("adaptive"), "{text}");
        assert!(text.contains("drift"), "{text}");
    }
}
