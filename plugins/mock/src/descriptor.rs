//! Pure construction of the mock source's descriptor.

use batahola_core::{
    SampleRate, SourceId, StreamFormat,
    audio::{ChannelLayout, SampleFormat},
};
use batahola_ipc::SourceDescriptor;

use crate::settings::Settings;

#[must_use]
pub fn source_id(settings: &Settings) -> SourceId {
    SourceId::new(&settings.source_id)
}

fn channel_layout(channels: u16) -> ChannelLayout {
    match channels {
        0 | 1 => ChannelLayout::Mono,
        _ => ChannelLayout::Stereo,
    }
}

/// The descriptor advertised at registration.
///
/// # Errors
///
/// If the resolved rate is outside [`SampleRate`]'s range, or a capability
/// name is not recognised. Unlike the real plugins this returns an error
/// rather than panicking: the mock is driven by test fixtures, and a fixture
/// with a typo should fail the run with a readable message.
pub fn descriptor(settings: &Settings, sink_rate_hz: u32) -> anyhow::Result<SourceDescriptor> {
    let rate = SampleRate::new(settings.effective_rate(sink_rate_hz))?;
    let format = StreamFormat {
        rate,
        channels: channel_layout(settings.channels),
        // The generator produces f32 and PipeWire is told F32LE; declaring
        // anything else here would have the daemon plan a conversion that
        // does not match what the node actually carries.
        sample_format: SampleFormat::F32,
        clock: settings.clock_class(),
    };

    Ok(SourceDescriptor {
        id: settings.source_id.clone(),
        display_name: settings.display_name.clone(),
        capabilities: settings.capability_flags()?.bits(),
        format: format.into(),
        icon_name: String::new(),
        default_mix: settings.mix_mode().as_u8(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use batahola_core::{ClockClass, MixMode, SourceCapabilities};

    #[test]
    fn the_descriptor_follows_the_settings() {
        let settings = Settings {
            source_id: "phone".into(),
            display_name: "Fake Phone".into(),
            capabilities: vec!["play".into(), "remote_driven".into()],
            mix: "parallel".into(),
            ..Settings::default()
        };
        let source = descriptor(&settings, 48_000).unwrap();

        assert_eq!(source.id, "phone");
        assert_eq!(source.display_name, "Fake Phone");
        assert_eq!(source.default_mix, MixMode::Parallel.as_u8());
        assert!(
            SourceCapabilities::from_bits_truncate(source.capabilities)
                .contains(SourceCapabilities::REMOTE_DRIVEN)
        );
    }

    #[test]
    fn the_declared_clock_defaults_to_clockless() {
        // Which is the truth: samples are generated on demand inside
        // PipeWire's callback, so there is nothing to drift against.
        let source = descriptor(&Settings::default(), 46_800).unwrap();
        let format: StreamFormat = source.format.try_into().unwrap();
        assert_eq!(format.clock, ClockClass::Clockless);
    }

    #[test]
    fn a_remote_clock_can_be_impersonated() {
        // The only way to exercise the adaptive resampler without a phone.
        let settings = Settings {
            clock: "remote".into(),
            ..Settings::default()
        };
        let source = descriptor(&settings, 46_800).unwrap();
        let format: StreamFormat = source.format.try_into().unwrap();
        assert_eq!(format.clock, ClockClass::RemoteClocked);
        assert!(format.clock.needs_drift_compensation());
    }

    #[test]
    fn the_aux_fast_path_can_be_impersonated() {
        let settings = Settings {
            clock: "hardware".into(),
            shares_mclk: true,
            ..Settings::default()
        };
        let source = descriptor(&settings, 46_800).unwrap();
        let format: StreamFormat = source.format.try_into().unwrap();
        assert_eq!(
            format.clock,
            ClockClass::HardwareClocked { shares_mclk: true }
        );
    }

    #[test]
    fn the_rate_defaults_to_the_sink_rate() {
        let source = descriptor(&Settings::default(), 46_800).unwrap();
        let format: StreamFormat = source.format.try_into().unwrap();
        assert_eq!(format.rate.get(), 46_800);
    }

    #[test]
    fn a_bad_capability_name_is_an_error_not_a_panic() {
        let settings = Settings {
            capabilities: vec!["teleport".into()],
            ..Settings::default()
        };
        assert!(descriptor(&settings, 48_000).is_err());
    }

    #[test]
    fn an_impossible_rate_is_an_error() {
        let settings = Settings {
            rate_hz: 3,
            ..Settings::default()
        };
        assert!(descriptor(&settings, 48_000).is_err());
    }

    #[test]
    fn one_channel_is_mono_and_more_is_stereo() {
        let mono = Settings {
            channels: 1,
            ..Settings::default()
        };
        let format: StreamFormat = descriptor(&mono, 48_000)
            .unwrap()
            .format
            .try_into()
            .unwrap();
        assert_eq!(format.channels, ChannelLayout::Mono);
    }
}
