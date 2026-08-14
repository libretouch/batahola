//! This plugin's own settings: `/etc/batahola/plugins.d/mock.toml`.
//!
//! Everything a test might want to vary about a source is configuration, so
//! one binary can stand in for a phone, a radio, or a doorbell without a
//! rebuild. That is the whole reason the capability set and clock class are
//! settings here and constants in every real plugin.

use batahola_core::{ClockClass, MixMode, SourceCapabilities};
use serde::Deserialize;

/// Loaded via [`batahola_plugin::PluginConfig::load_settings`]. A missing
/// file must yield a working single-source mock — see [`Default`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Source id the daemon and any test refer to.
    pub source_id: String,

    /// Name a display would show.
    pub display_name: String,

    /// Capability names, as spelled in `SourceCapabilities` but lowercase:
    /// `play`, `pause`, `stop`, `next`, `previous`, `seek`, `own_volume`,
    /// `remote_driven`, and the `local_library` / `live_stream` groups.
    ///
    /// Unknown names are rejected at load rather than ignored, so a typo in a
    /// test fixture fails the test instead of quietly changing what is being
    /// tested.
    pub capabilities: Vec<String>,

    /// `exclusive` (competes for the path) or `parallel` (joins the mix).
    pub mix: String,

    /// Sample rate the mock claims and generates at. Left at 0 it follows
    /// the daemon's sink rate, which is what avoids a resampler in the way of
    /// whatever the test is actually measuring.
    pub rate_hz: u32,

    pub channels: u16,

    /// Sine frequency in Hz.
    pub tone_hz: f32,

    /// Linear amplitude, clamped to `[0, 1]`.
    pub amplitude: f32,

    /// Create a real PipeWire node on activation.
    ///
    /// `false` keeps the plugin usable against `batahola-daemon --audio
    /// null`, where there is no graph to join and node creation would fail.
    pub produce_audio: bool,

    /// Claim the audio path as soon as the plugin registers, the way a
    /// connected phone that is already playing would.
    pub auto_activate: bool,

    /// How many daemon calls the journal keeps.
    pub journal_capacity: usize,

    /// `clockless` (the truth), `remote` (impersonate Bluetooth/Connect), or
    /// `hardware` (impersonate line-in). Decides the resampling plan.
    pub clock: String,

    /// Only read for `clock = "hardware"`: whether the pretended capture
    /// device shares the DAC's master clock, which is the aux fast path.
    pub shares_mclk: bool,

    /// Delay every `set_volume` by this long before answering.
    ///
    /// Fault injection, for the question "does a slow volume sink interrupt
    /// playback?". A Bluetooth volume write is a D-Bus round trip into
    /// bluetoothd and then an AVRCP frame to the phone, so it is orders of
    /// magnitude slower than a graph gain change; this makes that
    /// reproducible without a phone.
    pub set_volume_delay_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            source_id: "mock".to_owned(),
            display_name: "Mock Source".to_owned(),
            capabilities: vec!["play".into(), "pause".into(), "stop".into()],
            mix: "exclusive".to_owned(),
            rate_hz: 0,
            channels: 2,
            tone_hz: 440.0,
            amplitude: 0.25,
            produce_audio: true,
            auto_activate: false,
            journal_capacity: 256,
            clock: "clockless".to_owned(),
            shares_mclk: false,
            set_volume_delay_ms: 0,
        }
    }
}

/// A capability name that is not one of the accepted spellings.
#[derive(Debug, thiserror::Error)]
#[error("unknown capability {0:?}")]
pub struct UnknownCapability(pub String);

impl Settings {
    /// Resolve the configured capability names to flags.
    pub fn capability_flags(&self) -> Result<SourceCapabilities, UnknownCapability> {
        let mut flags = SourceCapabilities::empty();
        for name in &self.capabilities {
            flags |= match name.trim().to_ascii_lowercase().as_str() {
                "play" => SourceCapabilities::PLAY,
                "pause" => SourceCapabilities::PAUSE,
                "stop" => SourceCapabilities::STOP,
                "next" => SourceCapabilities::NEXT,
                "previous" => SourceCapabilities::PREVIOUS,
                "seek" => SourceCapabilities::SEEK,
                "browse" => SourceCapabilities::BROWSE,
                "search" => SourceCapabilities::SEARCH,
                "queue" => SourceCapabilities::QUEUE,
                "shuffle" => SourceCapabilities::SHUFFLE,
                "repeat" => SourceCapabilities::REPEAT,
                "own_volume" => SourceCapabilities::OWN_VOLUME,
                "remote_driven" => SourceCapabilities::REMOTE_DRIVEN,
                "actions" => SourceCapabilities::ACTIONS,
                "protected_content" => SourceCapabilities::PROTECTED_CONTENT,
                "local_library" => SourceCapabilities::LOCAL_LIBRARY,
                "live_stream" => SourceCapabilities::LIVE_STREAM,
                other => return Err(UnknownCapability(other.to_owned())),
            };
        }
        Ok(flags)
    }

    #[must_use]
    pub fn mix_mode(&self) -> MixMode {
        if self.mix.trim().eq_ignore_ascii_case("parallel") {
            MixMode::Parallel
        } else {
            MixMode::Exclusive
        }
    }

    /// Resolve the configured clock class.
    ///
    /// Truthfully the mock is `clockless` — it generates on demand inside
    /// PipeWire's callback, with no crystal of its own — and that is the
    /// default. It is configurable anyway because clock class is what
    /// [`batahola_audio::plan_resampling`] keys off, so impersonating a
    /// Bluetooth clock is the only way to get a test through the adaptive
    /// path without a phone in the room.
    ///
    /// [`batahola_audio::plan_resampling`]: https://docs.rs/batahola-audio
    #[must_use]
    pub fn clock_class(&self) -> ClockClass {
        match self.clock.trim().to_ascii_lowercase().as_str() {
            "remote" | "remote_clocked" => ClockClass::RemoteClocked,
            "hardware" | "hardware_clocked" => ClockClass::HardwareClocked {
                shares_mclk: self.shares_mclk,
            },
            _ => ClockClass::Clockless,
        }
    }

    /// Rate to generate at: the configured one, or the daemon's sink rate.
    #[must_use]
    pub const fn effective_rate(&self, sink_rate_hz: u32) -> u32 {
        if self.rate_hz == 0 {
            sink_rate_hz
        } else {
            self.rate_hz
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_a_usable_single_source_mock() {
        let settings = Settings::default();
        assert_eq!(settings.source_id, "mock");
        assert_eq!(
            settings.capability_flags().unwrap(),
            SourceCapabilities::PLAY | SourceCapabilities::PAUSE | SourceCapabilities::STOP
        );
        assert_eq!(settings.mix_mode(), MixMode::Exclusive);
        assert!(!settings.auto_activate);
    }

    #[test]
    fn capability_groups_expand() {
        let settings = Settings {
            capabilities: vec!["local_library".into()],
            ..Settings::default()
        };
        let flags = settings.capability_flags().unwrap();
        assert!(flags.contains(SourceCapabilities::BROWSE));
        assert!(flags.contains(SourceCapabilities::SEEK));
    }

    #[test]
    fn a_phone_like_source_can_be_described() {
        // The combination the Bluetooth plugin advertises, which is the one
        // most daemon behaviour keys off.
        let settings = Settings {
            capabilities: vec!["play".into(), "own_volume".into(), "remote_driven".into()],
            ..Settings::default()
        };
        let flags = settings.capability_flags().unwrap();
        assert!(flags.owns_volume());
        assert!(flags.is_remote_driven());
    }

    #[test]
    fn a_misspelled_capability_is_rejected() {
        // Silently dropping it would leave a test asserting against a source
        // that lacks the capability it is supposed to be exercising.
        let settings = Settings {
            capabilities: vec!["remote-driven".into()],
            ..Settings::default()
        };
        assert!(settings.capability_flags().is_err());
    }

    #[test]
    fn capability_names_are_case_and_space_insensitive() {
        let settings = Settings {
            capabilities: vec![" Play ".into(), "REMOTE_DRIVEN".into()],
            ..Settings::default()
        };
        assert!(settings.capability_flags().is_ok());
    }

    #[test]
    fn rate_zero_follows_the_sink() {
        assert_eq!(Settings::default().effective_rate(46_800), 46_800);
        let pinned = Settings {
            rate_hz: 44_100,
            ..Settings::default()
        };
        assert_eq!(pinned.effective_rate(46_800), 44_100);
    }

    #[test]
    fn mix_mode_falls_back_to_exclusive() {
        let settings = Settings {
            mix: "nonsense".into(),
            ..Settings::default()
        };
        assert_eq!(settings.mix_mode(), MixMode::Exclusive);

        let parallel = Settings {
            mix: "Parallel".into(),
            ..Settings::default()
        };
        assert_eq!(parallel.mix_mode(), MixMode::Parallel);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Settings>("sorce_id = \"mock\"").is_err());
    }

    #[test]
    fn empty_file_yields_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn the_shipped_example_config_still_parses() {
        // Keep the operator-facing example aligned with the strict schema:
        // an unknown key there would make the plugin fail at startup.
        let example = include_str!("../../../packaging/examples/mock.toml");
        let settings: Settings = toml::from_str(example).expect("shipped example must parse");
        assert_eq!(settings, Settings::default());
    }
}
