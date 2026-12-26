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
    /// The radio station that plays this, when title and artist are those of
    /// what is on. `None` while the title is the station's name itself.
    pub station: Option<String>,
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
    /// For a browse result: the path to pass back to `Browse` to descend into
    /// this entry, if it is a container rather than something playable.
    ///
    /// Without this a browse tree cannot be walked — `Browse` accepts a path,
    /// but nothing in a returned item would say which entries *have* one. A
    /// genre, a UPnP container and a playlist are all containers; a station
    /// and a track are not.
    ///
    /// Only meaningful in browse and search results. It is always `None` on
    /// the metadata of a playing item, which is why it does not appear in
    /// [`Self::display_label`]'s fallbacks.
    pub container_path: Option<String>,
    /// A line of further description, such as a station's country and codec.
    pub comment: Option<String>,
    /// Where the item's media is, for items a user may enter or edit by
    /// address, such as a radio station.
    pub url: Option<String>,
    /// For a browse result: whether the user may change it.
    ///
    /// On a container, items can be added to it; on anything else, the entry
    /// itself can be updated and removed. Only sources advertising
    /// [`SourceCapabilities::EDITABLE`] set this.
    ///
    /// [`SourceCapabilities::EDITABLE`]: crate::SourceCapabilities::EDITABLE
    pub writable: bool,
}

impl TrackMetadata {
    /// Whether this browse entry is a container to descend into rather than
    /// something that can be played.
    ///
    /// The two are not exclusive in principle — a plugin may offer an album
    /// that is both browsable and playable whole — so a control surface should
    /// treat this as "offers descent", not as "is not playable".
    #[must_use]
    pub const fn is_container(&self) -> bool {
        self.container_path.is_some()
    }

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
    fn a_container_is_distinguishable_from_a_playable_entry() {
        // What makes a browse tree walkable: the path to descend to lives on
        // the entry, so a control surface never has to guess or build paths.
        let genre = TrackMetadata {
            title: Some("Rock".into()),
            container_path: Some("/genres/rock".into()),
            ..TrackMetadata::default()
        };
        assert!(genre.is_container());
        assert_eq!(genre.container_path.as_deref(), Some("/genres/rock"));

        let station = TrackMetadata {
            title: Some("Example Radio Six".into()),
            id: Some(TrackId::new("http://stream.example/6")),
            ..TrackMetadata::default()
        };
        assert!(!station.is_container());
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
            duration: Some(Duration::from_mins(2)),
        };
        assert_eq!(pos.fraction(), Some(0.25));
        assert_eq!(pos.remaining(), Some(Duration::from_secs(90)));

        let overrun = TrackPosition {
            elapsed: Duration::from_secs(200),
            duration: Some(Duration::from_mins(2)),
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
