//! Wire representations of the core domain types.
//!
//! The D-Bus type system has no sum types with payloads and no optionals, so
//! the richer types in [`batahola_core`] are flattened here rather than
//! leaking `zvariant` derives into the core crate. Anything genuinely optional
//! travels in the `a{sv}` metadata map instead (see [`crate::metadata`]).

use batahola_core::{
    ClockClass, MixMode, SampleRate, SourceCapabilities, SourceId, StreamFormat,
    audio::{ChannelLayout, SampleFormat},
};
use serde::{Deserialize, Serialize};
use zbus::zvariant::Type;

/// Semantic version of the plugin protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ProtocolVersion {
    pub major: u32,
    pub minor: u32,
}

impl ProtocolVersion {
    /// Whether a plugin speaking `self` can talk to a daemon speaking `daemon`.
    ///
    /// Same major, and the daemon must be at least as new in minor — a plugin
    /// using an additive feature the daemon lacks would fail at the point of
    /// use rather than at registration.
    #[must_use]
    pub const fn is_compatible_with(self, daemon: Self) -> bool {
        self.major == daemon.major && self.minor <= daemon.minor
    }
}

impl std::fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// [`ClockClass`] flattened for the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ClockWire {
    /// `0` clockless, `1` remote-clocked, `2` hardware-clocked.
    pub kind: u8,
    /// Only meaningful when `kind == 2`.
    pub shares_mclk: bool,
}

impl From<ClockClass> for ClockWire {
    fn from(value: ClockClass) -> Self {
        match value {
            ClockClass::Clockless => Self {
                kind: 0,
                shares_mclk: false,
            },
            ClockClass::RemoteClocked => Self {
                kind: 1,
                shares_mclk: false,
            },
            ClockClass::HardwareClocked { shares_mclk } => Self {
                kind: 2,
                shares_mclk,
            },
        }
    }
}

impl ClockWire {
    /// Unknown discriminants decode as [`ClockClass::RemoteClocked`].
    ///
    /// That is the conservative direction: it enables drift compensation for a
    /// source we do not understand. Guessing `Clockless` instead would produce
    /// a stream that plays correctly for minutes and then glitches.
    #[must_use]
    pub const fn to_clock_class(self) -> ClockClass {
        match self.kind {
            0 => ClockClass::Clockless,
            2 => ClockClass::HardwareClocked {
                shares_mclk: self.shares_mclk,
            },
            _ => ClockClass::RemoteClocked,
        }
    }
}

/// [`StreamFormat`] flattened for the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct StreamFormatWire {
    pub rate: u32,
    pub channels: u16,
    /// `0` s16, `1` s24, `2` s32, `3` f32.
    pub sample_format: u8,
    pub clock: ClockWire,
}

impl From<StreamFormat> for StreamFormatWire {
    fn from(value: StreamFormat) -> Self {
        Self {
            rate: value.rate.get(),
            channels: value.channels.count(),
            sample_format: match value.sample_format {
                SampleFormat::S16 => 0,
                SampleFormat::S24 => 1,
                SampleFormat::S32 => 2,
                SampleFormat::F32 => 3,
            },
            clock: value.clock.into(),
        }
    }
}

impl TryFrom<StreamFormatWire> for StreamFormat {
    type Error = batahola_core::Error;

    fn try_from(value: StreamFormatWire) -> Result<Self, Self::Error> {
        Ok(Self {
            rate: SampleRate::new(value.rate)?,
            channels: if value.channels == 1 {
                ChannelLayout::Mono
            } else {
                ChannelLayout::Stereo
            },
            sample_format: match value.sample_format {
                0 => SampleFormat::S16,
                1 => SampleFormat::S24,
                2 => SampleFormat::S32,
                _ => SampleFormat::F32,
            },
            clock: value.clock.to_clock_class(),
        })
    }
}

/// One playable endpoint advertised by a plugin at registration, or later via
/// the daemon's `SourcesChanged` signal when discovery finds a new device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SourceDescriptor {
    /// Unique within the owning plugin.
    pub id: String,
    /// Shown to the user, e.g. "Kitchen Speaker (Bluetooth)".
    pub display_name: String,
    /// Bits of [`SourceCapabilities`].
    pub capabilities: u32,
    /// The format this source will present to the graph.
    pub format: StreamFormatWire,
    /// Freedesktop icon name, or empty for the default.
    pub icon_name: String,
    /// The mix mode this source would like, as [`MixMode::as_u8`].
    ///
    /// A *preference*, not a decision — configuration overrides it. A chime or
    /// announcement plugin asks for parallel here so it behaves sensibly out
    /// of the box; music sources leave it exclusive.
    pub default_mix: u8,
}

impl SourceDescriptor {
    #[must_use]
    pub fn source_id(&self) -> SourceId {
        SourceId::new(self.id.clone())
    }

    /// Capability bits, with unknown bits discarded.
    ///
    /// A newer plugin may set bits this daemon has no meaning for; dropping
    /// them is correct, since the daemon will never invoke what it cannot name.
    #[must_use]
    pub const fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::from_bits_truncate(self.capabilities)
    }

    /// The mix mode this source asks for, before configuration is applied.
    #[must_use]
    pub const fn default_mix(&self) -> MixMode {
        MixMode::from_u8(self.default_mix)
    }
}

/// The daemon's answer to `Register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct RegistrationReply {
    /// Protocol version the daemon speaks.
    pub daemon_version: ProtocolVersion,
    /// The sink rate every source is converted to, in Hz.
    ///
    /// Plugins that can natively produce this rate should do so and skip their
    /// own resampling — one conversion is always better than two.
    pub sink_rate: u32,
    /// PipeWire node name the plugin should connect its output to. Empty means
    /// "connect to the default sink and let the daemon find you by node id".
    pub target_node: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compatibility_is_major_exact_minor_forward() {
        let daemon = ProtocolVersion { major: 1, minor: 3 };
        assert!(ProtocolVersion { major: 1, minor: 0 }.is_compatible_with(daemon));
        assert!(ProtocolVersion { major: 1, minor: 3 }.is_compatible_with(daemon));
        assert!(
            !ProtocolVersion { major: 1, minor: 4 }.is_compatible_with(daemon),
            "a plugin newer than the daemon may use methods it does not have"
        );
        assert!(!ProtocolVersion { major: 2, minor: 0 }.is_compatible_with(daemon));
    }

    #[test]
    fn clock_class_survives_a_round_trip() {
        for clock in [
            ClockClass::Clockless,
            ClockClass::RemoteClocked,
            ClockClass::HardwareClocked { shares_mclk: true },
            ClockClass::HardwareClocked { shares_mclk: false },
        ] {
            assert_eq!(ClockWire::from(clock).to_clock_class(), clock);
        }
    }

    #[test]
    fn unknown_clock_kind_fails_safe_to_drift_compensated() {
        let unknown = ClockWire {
            kind: 99,
            shares_mclk: false,
        };
        assert!(unknown.to_clock_class().needs_drift_compensation());
    }

    #[test]
    fn stream_format_survives_a_round_trip() {
        let format = StreamFormat {
            rate: SampleRate::new(46_800).unwrap(),
            channels: ChannelLayout::Stereo,
            sample_format: SampleFormat::S32,
            clock: ClockClass::HardwareClocked { shares_mclk: true },
        };
        let decoded = StreamFormat::try_from(StreamFormatWire::from(format)).unwrap();
        assert_eq!(decoded, format);
    }

    #[test]
    fn nonsense_rate_from_the_wire_is_rejected() {
        let bad = StreamFormatWire {
            rate: 0,
            channels: 2,
            sample_format: 3,
            clock: ClockWire {
                kind: 0,
                shares_mclk: false,
            },
        };
        assert!(StreamFormat::try_from(bad).is_err());
    }

    #[test]
    fn unknown_capability_bits_are_dropped() {
        let descriptor = SourceDescriptor {
            id: "radio".into(),
            display_name: "Internet Radio".into(),
            capabilities: SourceCapabilities::LIVE_STREAM.bits() | 1 << 31,
            format: StreamFormatWire {
                rate: 44_100,
                channels: 2,
                sample_format: 3,
                clock: ClockWire {
                    kind: 0,
                    shares_mclk: false,
                },
            },
            icon_name: String::new(),
            default_mix: MixMode::Exclusive.as_u8(),
        };
        assert_eq!(descriptor.capabilities(), SourceCapabilities::LIVE_STREAM);
    }

    #[test]
    fn a_plugin_can_ask_for_parallel_mixing() {
        let chime = SourceDescriptor {
            id: "doorbell".into(),
            display_name: "Doorbell".into(),
            capabilities: SourceCapabilities::PLAY.bits(),
            format: StreamFormatWire {
                rate: 48_000,
                channels: 2,
                sample_format: 3,
                clock: ClockWire {
                    kind: 0,
                    shares_mclk: false,
                },
            },
            icon_name: String::new(),
            default_mix: MixMode::Parallel.as_u8(),
        };
        assert_eq!(chime.default_mix(), MixMode::Parallel);
    }
}
