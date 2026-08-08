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

/// Playback volume as a linear scalar in `0.0..=1.0`.
///
/// Stored linear and converted to dB at the graph edge; control surfaces that
/// want a perceptual curve apply it themselves.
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
