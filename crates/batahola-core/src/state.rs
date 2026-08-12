//! Playback state as observed by control surfaces.

use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    id::SourceId,
    track::{TrackMetadata, TrackPosition},
};

/// Coarse transport status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Playing,
    Paused,
    /// Rebuffering after an underrun — distinct from `Paused` so control
    /// surfaces can show a spinner rather than a play button.
    Buffering,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    Track,
    Queue,
}

/// Playback volume on the perceptual scale, `0.0..=1.0`.
///
/// This is the number a person sets and reads: the same scale `alsamixer`,
/// `wpctl` and `pactl` show, so 0.5 here is 50% in all of them. It is *not*
/// an amplitude — [`Volume::amplitude`] is the one place the two scales meet.
///
/// This type used to hold amplitude and leave the curve to "control surfaces
/// that want a perceptual one". None of them ever applied it, so the entire
/// range lived in the top 26 dB of the codec's 87 dB and the quietest setting
/// short of mute was still loud.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Volume(f32);

impl Volume {
    pub const MUTED: Self = Self(0.0);
    pub const FULL: Self = Self(1.0);

    pub fn new(value: f32) -> Result<Self> {
        if value.is_finite() && (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err(Error::InvalidVolume(value))
        }
    }

    /// Clamps instead of failing — for control surfaces where a rotary encoder
    /// can legitimately run past either end.
    #[must_use]
    pub fn saturating(value: f32) -> Self {
        if value.is_nan() {
            Self::MUTED
        } else {
            Self(value.clamp(0.0, 1.0))
        }
    }

    #[must_use]
    pub const fn get(self) -> f32 {
        self.0
    }

    /// The linear amplitude this volume means, for the edge of the graph.
    ///
    /// `amplitude = volume³`. That exponent is not a taste: PipeWire's
    /// `channelVolumes` is amplitude, and alsa-utils' `volume_mapping.c`
    /// displays `10^(dB/60)`, which is the cube root of amplitude. Cubing
    /// here is exactly what makes batahola's number and the alsamixer bar
    /// the same number.
    ///
    /// Deliberately not a `From<Volume> for f32` impl: the conversion is
    /// lossy in *meaning*, not just in value, so every call site should have
    /// to name which of the two scales it wants.
    #[must_use]
    pub fn amplitude(self) -> f32 {
        self.0.powi(3)
    }

    #[must_use]
    pub fn adjust(self, delta: f32) -> Self {
        Self::saturating(self.0 + delta)
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self(0.5)
    }
}

/// The complete snapshot the daemon broadcasts to every control surface.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaybackState {
    pub status: PlaybackStatus,
    /// The source currently holding the audio graph, if any.
    pub active_source: Option<SourceId>,
    pub track: Option<TrackMetadata>,
    pub position: Option<TrackPosition>,
    pub volume: Volume,
    pub muted: bool,
    pub repeat: RepeatMode,
    pub shuffle: bool,
}

impl PlaybackState {
    /// The volume actually applied to the graph, accounting for mute.
    #[must_use]
    pub fn effective_volume(&self) -> Volume {
        if self.muted {
            Volume::MUTED
        } else {
            self.volume
        }
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(
            self.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_rejects_out_of_range_and_nan() {
        assert!(Volume::new(-0.1).is_err());
        assert!(Volume::new(1.1).is_err());
        assert!(Volume::new(f32::NAN).is_err());
        assert!(Volume::new(0.5).is_ok());
    }

    // Exactness is the assertion: silence must be silence and unity must be
    // unity, or the curve introduces attenuation at full scale.
    #[allow(clippy::float_cmp)]
    #[test]
    fn mute_and_full_are_fixed_points_of_the_curve() {
        assert_eq!(Volume::MUTED.amplitude(), 0.0);
        assert_eq!(Volume::FULL.amplitude(), 1.0);
    }

    #[test]
    fn amplitude_round_trips_through_the_alsamixer_mapping() {
        // alsa-utils volume_mapping.c displays 10^(dB/60) for any control
        // whose dB range exceeds 24 dB, which this speaker's does by a wide
        // margin. Running a volume out to amplitude, into dB, and back
        // through that formula has to return the volume we started with --
        // otherwise batahola's number and the alsamixer bar disagree, which
        // is the whole defect this curve exists to fix.
        for level in [0.05f32, 0.10, 0.25, 0.50, 0.75, 1.00] {
            let volume = Volume::new(level).expect("in range");
            let db = 20.0 * volume.amplitude().log10();
            let displayed = 10f32.powf(db / 60.0);
            assert!(
                (displayed - level).abs() < 1e-5,
                "{level}: alsamixer would show {displayed}"
            );
        }
    }

    #[test]
    fn half_volume_lands_where_the_hardware_can_be_quiet() {
        // The regression this guards: linear amplitude put 0.5 at -6 dB and
        // the lowest non-mute step at -26 dB, so the bottom half of the
        // codec's 87 dB was unreachable and nothing could be set quiet.
        let db = |v: f32| 20.0 * Volume::new(v).expect("in range").amplitude().log10();
        assert!((db(0.5) - -18.06).abs() < 0.01, "{}", db(0.5));
        assert!(db(0.05) < -70.0, "{}", db(0.05));
    }

    #[test]
    fn saturating_volume_clamps_at_both_ends() {
        assert_eq!(Volume::saturating(-5.0), Volume::MUTED);
        assert_eq!(Volume::saturating(5.0), Volume::FULL);
        assert_eq!(Volume::saturating(f32::NAN), Volume::MUTED);
    }

    #[test]
    fn adjust_walks_without_escaping_the_range() {
        let v = Volume::new(0.9).unwrap();
        assert_eq!(v.adjust(0.5), Volume::FULL);
        assert_eq!(v.adjust(-2.0), Volume::MUTED);
    }

    #[test]
    fn mute_overrides_volume_without_losing_it() {
        let state = PlaybackState {
            volume: Volume::new(0.8).unwrap(),
            muted: true,
            ..PlaybackState::default()
        };
        assert_eq!(state.effective_volume(), Volume::MUTED);
        assert_eq!(
            state.volume,
            Volume::new(0.8).unwrap(),
            "unmuting must restore the previous level"
        );
    }

    #[test]
    fn buffering_counts_as_active() {
        let state = PlaybackState {
            status: PlaybackStatus::Buffering,
            ..PlaybackState::default()
        };
        assert!(state.is_active());
    }
}
