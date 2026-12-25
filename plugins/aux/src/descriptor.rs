//! Pure construction of the `aux` source's descriptor and node-match pair.
//!
//! Split out from `handler.rs` so the capability bits, clock class, and
//! node-match properties can be asserted without a bus — see
//! `docs/plans/04-aux-plugin.md`'s testing section.

use batahola_core::{
    ClockClass, MixMode, SampleRate, SourceCapabilities, SourceId, StreamFormat,
    audio::{ChannelLayout, SampleFormat},
};
use batahola_ipc::SourceDescriptor;

use crate::settings::Settings;

/// The plugin's single source id. Line-in has exactly one jack, so unlike
/// Bluetooth or UPnP there is no discovery and no per-device id to mint.
pub const AUX_SOURCE: &str = "aux";

#[must_use]
pub fn source_id() -> SourceId {
    SourceId::new(AUX_SOURCE)
}

/// `ClockClass` for the line-in stream, derived from
/// `settings.aux_shares_mclk`.
///
/// This flag is the single most important thing this plugin declares. With
/// `shares_mclk: true` at the sink rate, `batahola_audio` (see
/// `StreamFormat::is_bit_perfect_into` in `batahola-core`) bypasses
/// conversion entirely — the fast path this board is built around. Getting
/// it backwards in either direction is a real hardware bug: `false` when the
/// clocks are actually shared burns latency on an unneeded adaptive
/// resampler; `true` when they are not shared lets error accumulate until the
/// stream glitches, typically every few minutes. It is a hardware wiring
/// fact, not something observable at runtime, so it can only come from
/// configuration.
#[must_use]
pub const fn clock_class(settings: &Settings) -> ClockClass {
    ClockClass::HardwareClocked {
        shares_mclk: settings.aux_shares_mclk,
    }
}

/// The `SourceDescriptor` this plugin advertises at registration.
///
/// # Panics
///
/// If `settings.rate_hz` is outside [`SampleRate`]'s valid range. Settings
/// are operator-controlled configuration read once at startup, not runtime
/// input; failing loudly here is preferable to silently registering a source
/// whose declared rate does not match what the hardware actually produces.
#[must_use]
pub fn descriptor(settings: &Settings) -> SourceDescriptor {
    let rate = SampleRate::new(settings.rate_hz)
        .unwrap_or_else(|_| panic!("aux.toml: rate_hz {} is out of range", settings.rate_hz));

    let format = StreamFormat {
        rate,
        channels: ChannelLayout::Stereo,
        sample_format: SampleFormat::S32,
        clock: clock_class(settings),
    };

    SourceDescriptor {
        id: AUX_SOURCE.to_owned(),
        display_name: settings.display_name.clone(),
        // Line-in has no next, no seek, and no metadata — every other bit
        // defaults to unsupported on `SourceHandler`, which is correct and
        // is left alone (see docs/plans/04-aux-plugin.md).
        capabilities: (SourceCapabilities::PLAY | SourceCapabilities::STOP).bits(),
        format: format.into(),
        icon_name: "audio-input-line".to_owned(),
        default_mix: MixMode::Exclusive.as_u8(),
    }
}

/// The property pair the daemon should match the capture node on, built from
/// settings so it never drifts from what `descriptor` and `activate` agree
/// on.
#[must_use]
pub fn node_match(settings: &Settings) -> [(&str, &str); 1] {
    [(
        settings.node_match_key.as_str(),
        settings.node_match_value.as_str(),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_exactly_play_and_stop() {
        let source = descriptor(&Settings::default());
        let caps = SourceCapabilities::from_bits_truncate(source.capabilities);
        assert_eq!(caps, SourceCapabilities::PLAY | SourceCapabilities::STOP);
        assert!(!caps.contains(SourceCapabilities::SEEK));
        assert!(!caps.contains(SourceCapabilities::NEXT));
        assert!(!caps.contains(SourceCapabilities::BROWSE));
    }

    #[test]
    fn clock_class_follows_shares_mclk_true() {
        let settings = Settings {
            aux_shares_mclk: true,
            ..Settings::default()
        };
        assert_eq!(
            clock_class(&settings),
            ClockClass::HardwareClocked { shares_mclk: true }
        );

        // This is the whole point of the flag: at the sink rate, a stream
        // declaring it must bypass conversion entirely rather than run the
        // adaptive resampler. Getting this wrong in the `false` direction
        // (below) costs needless latency here; getting it wrong in this
        // direction causes drift and periodic dropouts.
        assert!(clock_class(&settings).can_bypass_at_matching_rate());
        assert!(!clock_class(&settings).needs_drift_compensation());
    }

    #[test]
    fn clock_class_follows_shares_mclk_false() {
        let settings = Settings {
            aux_shares_mclk: false,
            ..Settings::default()
        };
        assert_eq!(
            clock_class(&settings),
            ClockClass::HardwareClocked { shares_mclk: false }
        );

        // The other branch: without a shared master clock the ADC will drift
        // against the DAC, so the adaptive resampler must run even though
        // the nominal rate matches the sink.
        assert!(!clock_class(&settings).can_bypass_at_matching_rate());
        assert!(clock_class(&settings).needs_drift_compensation());
    }

    #[test]
    fn descriptor_carries_the_configured_rate_and_name() {
        let settings = Settings {
            display_name: "Line In".to_owned(),
            rate_hz: 48_000,
            ..Settings::default()
        };
        let source = descriptor(&settings);
        assert_eq!(source.id, AUX_SOURCE);
        assert_eq!(source.display_name, "Line In");
        assert_eq!(source.format.rate, 48_000);
        assert_eq!(source.format.channels, 2);
        assert_eq!(source.default_mix, MixMode::Exclusive.as_u8());
    }

    #[test]
    #[should_panic(expected = "rate_hz")]
    fn an_out_of_range_configured_rate_panics_loudly_at_startup() {
        let settings = Settings {
            rate_hz: 0,
            ..Settings::default()
        };
        let _ = descriptor(&settings);
    }

    #[test]
    fn node_match_pairs_the_configured_key_and_value() {
        let settings = Settings {
            node_match_key: "node.name".to_owned(),
            node_match_value: "alsa_input.platform-codec.analog-stereo".to_owned(),
            ..Settings::default()
        };
        assert_eq!(
            node_match(&settings),
            [("node.name", "alsa_input.platform-codec.analog-stereo")]
        );
    }
}
