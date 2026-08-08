//! Audio format description and clock classification.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A sample rate in Hz.
///
/// Batahola makes no compile-time assumption about the rate. The output sink
/// runs at whatever the hardware dictates (46800 Hz on the current reference
/// board) and every source is converted to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SampleRate(u32);

impl SampleRate {
    /// Lowest rate we accept; below this the device is almost certainly
    /// misconfigured rather than deliberately exotic.
    pub const MIN: u32 = 8_000;
    /// Highest rate we accept.
    pub const MAX: u32 = 768_000;

    pub fn new(hz: u32) -> Result<Self> {
        if (Self::MIN..=Self::MAX).contains(&hz) {
            Ok(Self(hz))
        } else {
            Err(Error::InvalidSampleRate(hz))
        }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The exact conversion ratio from `self` to `target`, reduced to lowest
    /// terms as `(numerator, denominator)`.
    ///
    /// A small denominator means a fixed-ratio polyphase resampler is cheap.
    /// For the 46800 Hz reference sink this is `39/40` from 48 kHz and `52/49`
    /// from 44.1 kHz — both comfortably small.
    #[must_use]
    pub const fn ratio_to(self, target: Self) -> (u32, u32) {
        let divisor = gcd(target.0, self.0);
        (target.0 / divisor, self.0 / divisor)
    }

    /// Whether converting to `target` needs an arbitrary-ratio resampler
    /// rather than a fixed polyphase bank of practical size.
    ///
    /// `max_phases` bounds the filter bank; ratios needing more than that are
    /// better served by sinc interpolation.
    #[must_use]
    pub const fn needs_arbitrary_resampler(self, target: Self, max_phases: u32) -> bool {
        let (num, den) = self.ratio_to(target);
        num > max_phases || den > max_phases
    }
}

const fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl fmt::Display for SampleRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} Hz", self.0)
    }
}

/// How a source's sample clock relates to the output DAC's clock.
///
/// This drives resampling policy: it decides whether a source can use a fixed
/// ratio or needs the adaptive loop that tracks drift, and it is the single
/// most important property a source declares about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockClass {
    /// No inherent clock — samples are produced on demand from a local or
    /// fully buffered origin (files, UPnP, buffered HTTP radio).
    ///
    /// A fixed-ratio resampler suffices; there is nothing to drift against.
    Clockless,

    /// Driven by a remote crystal that will drift against the local DAC
    /// (Bluetooth A2DP, network casting).
    ///
    /// Requires adaptive resampling: the ratio is nudged continuously from
    /// buffer fill, or the stream glitches once the error accumulates.
    RemoteClocked,

    /// Driven by a local ADC. Whether this drifts depends on `shares_mclk`.
    HardwareClocked {
        /// `true` when the capture device derives from the same master clock
        /// as the DAC, which makes the ratio exact and permanently stable —
        /// the aux-in fast path. `false` means adaptive resampling and the
        /// buffering latency that comes with it.
        shares_mclk: bool,
    },
}

impl ClockClass {
    /// Whether this source needs the adaptive (drift-tracking) resampler.
    #[must_use]
    pub const fn needs_drift_compensation(self) -> bool {
        match self {
            Self::Clockless => false,
            Self::RemoteClocked => true,
            Self::HardwareClocked { shares_mclk } => !shares_mclk,
        }
    }

    /// Whether the stream can bypass conversion entirely when its rate already
    /// matches the sink.
    #[must_use]
    pub const fn can_bypass_at_matching_rate(self) -> bool {
        !self.needs_drift_compensation()
    }
}

/// Channel layout of a stream. Deliberately minimal — the reference hardware
/// is stereo, and anything richer is downmixed by the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelLayout {
    Mono,
    Stereo,
}

impl ChannelLayout {
    #[must_use]
    pub const fn count(self) -> u16 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }
}

/// Sample encoding as presented to the audio graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleFormat {
    S16,
    S24,
    S32,
    F32,
}

/// The full description of a PCM stream entering the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamFormat {
    pub rate: SampleRate,
    pub channels: ChannelLayout,
    pub sample_format: SampleFormat,
    pub clock: ClockClass,
}

impl StreamFormat {
    /// Whether this stream can be linked straight to a sink running at
    /// `sink_rate` with no conversion node in between.
    #[must_use]
    pub const fn is_bit_perfect_into(&self, sink_rate: SampleRate) -> bool {
        self.rate.get() == sink_rate.get() && self.clock.can_bypass_at_matching_rate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(hz: u32) -> SampleRate {
        SampleRate::new(hz).expect("valid rate")
    }

    #[test]
    fn rejects_out_of_range_rates() {
        assert!(SampleRate::new(0).is_err());
        assert!(SampleRate::new(1_000_000).is_err());
        assert!(SampleRate::new(46_800).is_ok());
    }

    #[test]
    fn reference_hardware_ratios_are_small() {
        let sink = rate(46_800);
        assert_eq!(rate(48_000).ratio_to(sink), (39, 40));
        assert_eq!(rate(44_100).ratio_to(sink), (52, 49));
        assert!(!rate(48_000).needs_arbitrary_resampler(sink, 512));
        assert!(!rate(44_100).needs_arbitrary_resampler(sink, 512));
    }

    #[test]
    fn identity_ratio_is_one_to_one() {
        let sink = rate(46_800);
        assert_eq!(sink.ratio_to(sink), (1, 1));
    }

    #[test]
    fn awkward_ratio_wants_an_arbitrary_resampler() {
        // A prime-ish source rate against the sink blows past any sane bank.
        assert!(rate(44_101).needs_arbitrary_resampler(rate(46_800), 512));
    }

    #[test]
    fn drift_policy_follows_clock_class() {
        assert!(!ClockClass::Clockless.needs_drift_compensation());
        assert!(ClockClass::RemoteClocked.needs_drift_compensation());
        assert!(
            !ClockClass::HardwareClocked { shares_mclk: true }.needs_drift_compensation(),
            "aux-in on the shared MCLK is the zero-drift fast path"
        );
        assert!(ClockClass::HardwareClocked { shares_mclk: false }.needs_drift_compensation());
    }

    #[test]
    fn bit_perfect_requires_matching_rate_and_stable_clock() {
        let sink = rate(46_800);
        let aux = StreamFormat {
            rate: sink,
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::S32,
            clock: ClockClass::HardwareClocked { shares_mclk: true },
        };
        assert!(aux.is_bit_perfect_into(sink));

        let bluetooth = StreamFormat {
            rate: sink,
            clock: ClockClass::RemoteClocked,
            ..aux
        };
        assert!(
            !bluetooth.is_bit_perfect_into(sink),
            "a remote clock always needs the adaptive path, even at the sink rate"
        );
    }
}
