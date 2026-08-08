//! How a source occupies the audio path.

use serde::{Deserialize, Serialize};

/// Whether a source takes the audio path for itself or joins the mix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixMode {
    /// Takes the path. Activating an exclusive source stops every other
    /// exclusive source. This is what music sources want: two albums playing
    /// over each other is never the intent.
    #[default]
    Exclusive,

    /// Always mixed with whatever else is playing, and never stopped by
    /// another source activating.
    ///
    /// For sources that are not "the music": doorbell and announcement
    /// chimes, text-to-speech, notification tones.
    Parallel,
}

impl MixMode {
    #[must_use]
    pub const fn is_exclusive(self) -> bool {
        matches!(self, Self::Exclusive)
    }

    /// Wire discriminant.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Exclusive => 0,
            Self::Parallel => 1,
        }
    }

    /// Decode a wire discriminant.
    ///
    /// Unknown values decode as [`Self::Exclusive`]: a source we do not
    /// understand should take the path normally rather than silently layer
    /// itself over the music forever.
    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Parallel,
            _ => Self::Exclusive,
        }
    }
}

/// Why a source is being activated.
///
/// Carried to the plugin so it can tell the difference between "you already
/// started, the daemon noticed" and "a person asked for you, start playing".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivationCause {
    /// A person chose this source from a control surface.
    ///
    /// The plugin should start playback if its backend supports being told to
    /// — press play on the paired phone over AVRCP, resume the cast
    /// session, unpause the queue. A source that cannot be told to
    /// start simply becomes audible.
    UserSelected,

    /// The plugin claimed the path because it started producing audio on its
    /// own: a phone connected over Bluetooth, a cast session was
    /// handed over, aux-in detected signal.
    ///
    /// The plugin is already playing; sending it a play command would be
    /// redundant and, for some backends, wrong.
    PluginInitiated,
}

impl ActivationCause {
    /// Whether the daemon should ask the plugin's backend to start playing.
    #[must_use]
    pub const fn should_request_playback(self) -> bool {
        matches!(self, Self::UserSelected)
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::UserSelected => 0,
            Self::PluginInitiated => 1,
        }
    }

    /// Decode a wire discriminant.
    ///
    /// Unknown values decode as [`Self::PluginInitiated`], the conservative
    /// direction: it withholds a play command rather than issuing one to a
    /// backend that never asked for it.
    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::UserSelected,
            _ => Self::PluginInitiated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_is_the_default_mix() {
        assert_eq!(MixMode::default(), MixMode::Exclusive);
        assert!(MixMode::default().is_exclusive());
    }

    #[test]
    fn mix_mode_round_trips_and_fails_safe() {
        for mode in [MixMode::Exclusive, MixMode::Parallel] {
            assert_eq!(MixMode::from_u8(mode.as_u8()), mode);
        }
        assert_eq!(
            MixMode::from_u8(200),
            MixMode::Exclusive,
            "an unrecognised mode must not become a permanent overlay"
        );
    }

    #[test]
    fn only_a_user_selection_asks_the_backend_to_start() {
        assert!(ActivationCause::UserSelected.should_request_playback());
        assert!(!ActivationCause::PluginInitiated.should_request_playback());
    }

    #[test]
    fn activation_cause_round_trips_and_fails_safe() {
        for cause in [
            ActivationCause::UserSelected,
            ActivationCause::PluginInitiated,
        ] {
            assert_eq!(ActivationCause::from_u8(cause.as_u8()), cause);
        }
        assert!(
            !ActivationCause::from_u8(9).should_request_playback(),
            "an unrecognised cause must not trigger an unsolicited play command"
        );
    }

    #[test]
    fn mix_mode_parses_from_config_spelling() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            mix: MixMode,
        }
        let parsed: Wrapper = toml::from_str(r#"mix = "parallel""#).unwrap();
        assert_eq!(parsed.mix, MixMode::Parallel);
    }
}
