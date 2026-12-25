//! Pure construction of this plugin's single source descriptor.
//!
//! Split out from `handler.rs` so the capability bits and clock class can be
//! asserted without a bus, following the precedent in `plugins/aux`.

use batahola_core::{
    ClockClass, MixMode, SampleRate, SourceCapabilities, StreamFormat,
    audio::{ChannelLayout, SampleFormat},
};
use batahola_ipc::SourceDescriptor;

use crate::decode::Format as DecodedFormat;

/// The plugin's single source id. Every configured station is one item in
/// this source's catalogue, not a source of its own — see the "catalogue
/// versus source list" note in `docs/ARCHITECTURE.md`: a thousand stations
/// would make the source list, and a hardware "next input" button that
/// cycles it, unusable.
pub const RADIO_SOURCE: &str = "radio";

/// Buffered HTTP audio has no clock to drift against — see
/// [`ClockClass::Clockless`]'s own doc, which names this exact case.
pub const CLOCK: ClockClass = ClockClass::Clockless;

/// The format declared at registration, before any station has ever played.
///
/// This is a placeholder, not a promise: the real rate and channel count are
/// whatever the station's encoder used, known only once its stream is probed.
/// [`crate::handler`] corrects it with [`batahola_plugin::PluginContext::update_sources`]
/// before announcing the node for a given activation, which is what the
/// daemon actually resamples against — see `attach_and_fade_in` in
/// `batahola-daemon`, which reads the descriptor fresh at that point rather
/// than at registration. 44.1 kHz stereo is the most common encoding for
/// Icecast/Shoutcast MP3 stations, so it is a reasonable placeholder if
/// something ever reads the descriptor before the first activation.
#[must_use]
pub fn placeholder_format() -> StreamFormat {
    StreamFormat {
        rate: SampleRate::new(44_100).expect("44100 Hz is within SampleRate's valid range"),
        channels: ChannelLayout::Stereo,
        sample_format: SampleFormat::F32,
        clock: CLOCK,
    }
}

/// The real format of a station, once [`crate::decode`] has learned it from
/// the stream itself. [`crate::session`] sends this through
/// [`batahola_plugin::PluginContext::update_sources`] before announcing the
/// node for that station's activation — see [`placeholder_format`].
///
/// An out-of-range decoded rate (malformed stream metadata, not something a
/// well-behaved station should ever send) falls back to the placeholder's
/// rate rather than propagating an error onto a path that must stay
/// resilient to whatever a remote server sends.
#[must_use]
pub fn stream_format(decoded: DecodedFormat) -> StreamFormat {
    StreamFormat {
        rate: SampleRate::new(decoded.rate).unwrap_or_else(|_| placeholder_format().rate),
        channels: if decoded.channels <= 1 {
            ChannelLayout::Mono
        } else {
            ChannelLayout::Stereo
        },
        sample_format: SampleFormat::F32,
        clock: CLOCK,
    }
}

/// The `SourceDescriptor` this plugin advertises at registration.
#[must_use]
pub fn descriptor(display_name: &str) -> SourceDescriptor {
    SourceDescriptor {
        id: RADIO_SOURCE.to_owned(),
        display_name: display_name.to_owned(),
        capabilities: (SourceCapabilities::LIVE_STREAM
            | SourceCapabilities::BROWSE
            | SourceCapabilities::SEARCH
            | SourceCapabilities::EDITABLE
            // Connecting takes seconds and can fail, and a stop has to show:
            // only the plugin knows which of these it is in.
            | SourceCapabilities::REMOTE_DRIVEN)
            .bits(),
        format: placeholder_format().into(),
        icon_name: "radio".to_owned(),
        default_mix: MixMode::Exclusive.as_u8(),
    }
}

/// [`descriptor`] with its format replaced by `format` — what
/// [`crate::session`] sends through `update_sources` once a station's real
/// format is known.
#[must_use]
pub fn descriptor_with_format(display_name: &str, format: StreamFormat) -> SourceDescriptor {
    SourceDescriptor {
        format: format.into(),
        ..descriptor(display_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_a_live_stream_with_a_catalogue() {
        let source = descriptor("Internet Radio");
        let caps = SourceCapabilities::from_bits_truncate(source.capabilities);
        assert!(caps.contains(SourceCapabilities::PLAY));
        assert!(caps.contains(SourceCapabilities::STOP));
        assert!(caps.contains(SourceCapabilities::BROWSE));
        assert!(caps.contains(SourceCapabilities::SEARCH));
        assert!(
            !caps.contains(SourceCapabilities::SEEK),
            "radio cannot seek"
        );
        assert!(!caps.contains(SourceCapabilities::PAUSE));
        assert!(!caps.contains(SourceCapabilities::NEXT));
    }

    #[test]
    fn clock_class_is_clockless() {
        assert_eq!(CLOCK, ClockClass::Clockless);
        assert!(!CLOCK.needs_drift_compensation());
    }

    #[test]
    fn stream_format_maps_channel_count_to_layout() {
        let mono = stream_format(DecodedFormat {
            rate: 22_050,
            channels: 1,
        });
        assert_eq!(mono.channels, ChannelLayout::Mono);
        assert_eq!(mono.rate.get(), 22_050);

        let stereo = stream_format(DecodedFormat {
            rate: 48_000,
            channels: 2,
        });
        assert_eq!(stereo.channels, ChannelLayout::Stereo);
        assert_eq!(stereo.rate.get(), 48_000);
    }

    #[test]
    fn stream_format_falls_back_to_the_placeholder_rate_when_out_of_range() {
        let format = stream_format(DecodedFormat {
            rate: 0,
            channels: 2,
        });
        assert_eq!(format.rate, placeholder_format().rate);
    }

    #[test]
    fn descriptor_with_format_overrides_only_the_format() {
        let format = stream_format(DecodedFormat {
            rate: 48_000,
            channels: 2,
        });
        let source = descriptor_with_format("Radio", format);
        assert_eq!(source.id, RADIO_SOURCE);
        assert_eq!(source.format.rate, 48_000);
    }

    #[test]
    fn descriptor_carries_the_configured_name_and_id() {
        let source = descriptor("Radio");
        assert_eq!(source.id, RADIO_SOURCE);
        assert_eq!(source.display_name, "Radio");
        assert_eq!(source.default_mix, MixMode::Exclusive.as_u8());
    }
}
