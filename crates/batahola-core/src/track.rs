//! Track metadata and playback position.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::{SourceId, TrackId};

/// Metadata for the item currently loaded.
///
/// Every field beyond the identifiers is optional: an internet radio stream
/// may only ever supply a station name, and a Bluetooth device may supply
/// nothing at all until AVRCP metadata arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub source: Option<SourceId>,
    pub id: Option<TrackId>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    /// Total length. `None` for live streams, which are unbounded.
    pub duration: Option<Duration>,
    /// URI the control surface can fetch cover art from. Plugins should serve
    /// this over the daemon's HTTP surface rather than inlining image bytes
    /// across D-Bus.
    pub artwork_uri: Option<String>,
}

impl TrackMetadata {
    /// Whether this is an unbounded stream rather than a finite track.
    ///
    /// Control surfaces use this to hide the seek bar and the remaining-time
    /// readout, both of which are meaningless for live radio.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        self.duration.is_none()
    }

    /// A single-line label, falling back through the fields most likely to be
    /// populated so a control surface always has something to render.
    #[must_use]
    pub fn display_label(&self) -> String {
        match (&self.title, &self.artist) {
            (Some(title), Some(artist)) => format!("{artist} — {title}"),
            (Some(title), None) => title.clone(),
            (None, Some(artist)) => artist.clone(),
            (None, None) => self
                .album
                .clone()
                .or_else(|| self.id.as_ref().map(ToString::to_string))
                .unwrap_or_else(|| "Unknown".to_owned()),
        }
    }
}

/// Where playback currently sits within the loaded item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackPosition {
    pub elapsed: Duration,
    /// `None` for live streams.
    pub duration: Option<Duration>,
}

impl TrackPosition {
    /// Progress in `0.0..=1.0`, or `None` when the item has no known length.
    #[must_use]
    pub fn fraction(&self) -> Option<f64> {
        let total = self.duration?.as_secs_f64();
        if total <= 0.0 {
            return None;
        }
        Some((self.elapsed.as_secs_f64() / total).clamp(0.0, 1.0))
    }

    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.duration.map(|d| d.saturating_sub(self.elapsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_falls_back_through_available_fields() {
        let mut meta = TrackMetadata {
            title: Some("Suzanne".into()),
            artist: Some("Leonard Cohen".into()),
            ..TrackMetadata::default()
        };
        assert_eq!(meta.display_label(), "Leonard Cohen — Suzanne");

        meta.artist = None;
        assert_eq!(meta.display_label(), "Suzanne");

        meta.title = None;
        assert_eq!(meta.display_label(), "Unknown");
    }

    #[test]
    fn live_streams_have_no_progress() {
        let meta = TrackMetadata::default();
        assert!(meta.is_live());

        let pos = TrackPosition {
            elapsed: Duration::from_secs(90),
            duration: None,
        };
        assert!(pos.fraction().is_none());
        assert!(pos.remaining().is_none());
    }

    #[test]
    fn progress_is_clamped_and_zero_length_is_rejected() {
        let pos = TrackPosition {
            elapsed: Duration::from_secs(30),
            duration: Some(Duration::from_secs(120)),
        };
        assert_eq!(pos.fraction(), Some(0.25));
        assert_eq!(pos.remaining(), Some(Duration::from_secs(90)));

        let overrun = TrackPosition {
            elapsed: Duration::from_secs(200),
            duration: Some(Duration::from_secs(120)),
        };
        assert_eq!(overrun.fraction(), Some(1.0));
        assert_eq!(overrun.remaining(), Some(Duration::ZERO));

        let zero = TrackPosition {
            elapsed: Duration::ZERO,
            duration: Some(Duration::ZERO),
        };
        assert_eq!(zero.fraction(), None);
    }
}
