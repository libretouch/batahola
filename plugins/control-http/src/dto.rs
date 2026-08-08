//! JSON shapes served by the API, and the pure conversions into them.
//!
//! Kept separate from the handlers so the mapping — the part the plan asks to
//! be tested — has no `axum` state, no `zbus`, nothing async, to get in the
//! way of a unit test.

use batahola_core::TrackMetadata;
use batahola_ipc::SourceDescriptor;
use serde::{Deserialize, Serialize};

use crate::error::ApiError;

/// `Status` as `batahola-cli` prints it; see `batahola_core::PlaybackStatus`.
///
/// An unknown code is reported rather than hidden — a control surface that
/// silently prints "stopped" for a status it doesn't understand would mislead
/// whoever is looking at the phone.
#[must_use]
pub const fn status_label(status: u8) -> &'static str {
    match status {
        0 => "stopped",
        1 => "playing",
        2 => "paused",
        3 => "buffering",
        _ => "unknown",
    }
}

/// `active_source` as reported over `Control1` is `""` when nothing is
/// active; the API represents that as JSON `null` rather than an empty
/// string, which is easier for a client to branch on.
#[must_use]
pub fn active_source_or_none(active: &str) -> Option<String> {
    (!active.is_empty()).then(|| active.to_owned())
}

/// Convert a linear volume in `0.0..=1.0` (the wire representation) to a
/// whole percentage for display.
///
/// Clamped rather than panicking: the daemon is trusted to send values in
/// range, but a display conversion is the wrong place to newly introduce a
/// panic if it somehow doesn't.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn volume_to_percent(volume: f64) -> u8 {
    (volume.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Convert a client-supplied percentage into the daemon's `0.0..=1.0`,
/// rejecting anything outside `0..=100`.
///
/// Deliberately a rejection, not a clamp: a client sending `150` has a bug,
/// and silently accepting it would hide that bug instead of surfacing it.
pub fn parse_volume_percent(percent: i64) -> Result<f64, ApiError> {
    if (0..=100).contains(&percent) {
        #[allow(clippy::cast_precision_loss)] // exact for every value in 0..=100
        Ok(percent as f64 / 100.0)
    } else {
        Err(ApiError::BadRequest(format!(
            "percent must be within 0..=100, got {percent}"
        )))
    }
}

/// `GET /api/status` and the `track` field within it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackDto {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// `None` for a live stream, which has no fixed length.
    pub duration_ms: Option<u64>,
    /// `true` for a live stream; tells the UI to hide the seek bar.
    pub live: bool,
}

impl From<&TrackMetadata> for TrackDto {
    fn from(meta: &TrackMetadata) -> Self {
        Self {
            title: meta.title.clone(),
            artist: meta.artist.clone(),
            album: meta.album.clone(),
            duration_ms: meta
                .duration
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            live: meta.is_live(),
        }
    }
}

/// `GET /api/status`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusDto {
    pub status: &'static str,
    pub active_source: Option<String>,
    pub track: TrackDto,
    pub volume_percent: u8,
    pub muted: bool,
}

/// One entry of `GET /api/sources`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceDto {
    pub id: String,
    pub display_name: String,
    pub active: bool,
}

impl SourceDto {
    #[must_use]
    pub fn from_descriptor(descriptor: SourceDescriptor, active_source: &str) -> Self {
        Self {
            active: descriptor.id == active_source,
            id: descriptor.id,
            display_name: descriptor.display_name,
        }
    }
}

/// Body of `PUT /api/volume`.
#[derive(Debug, Deserialize)]
pub struct VolumeRequest {
    pub percent: i64,
}

/// Body of `PUT /api/muted`.
#[derive(Debug, Deserialize)]
pub struct MutedRequest {
    pub muted: bool,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn status_codes_map_to_the_same_words_as_the_cli() {
        assert_eq!(status_label(0), "stopped");
        assert_eq!(status_label(1), "playing");
        assert_eq!(status_label(2), "paused");
        assert_eq!(status_label(3), "buffering");
    }

    #[test]
    fn an_unrecognised_status_code_is_reported_rather_than_hidden() {
        assert_eq!(status_label(255), "unknown");
    }

    #[test]
    fn empty_active_source_becomes_json_null() {
        assert_eq!(active_source_or_none(""), None);
        assert_eq!(
            active_source_or_none("bt_AA_BB_CC_DD_EE_FF"),
            Some("bt_AA_BB_CC_DD_EE_FF".into())
        );
    }

    #[test]
    // 0/100 divide exactly in f64, so this isn't the usual "floats drifted"
    // trap `float_cmp` warns about — 0 and 100 are the two values the
    // conversion is defined to hit exactly.
    #[allow(clippy::float_cmp)]
    fn volume_conversion_round_trips() {
        assert_eq!(volume_to_percent(0.0), 0);
        assert_eq!(volume_to_percent(1.0), 100);
        assert_eq!(parse_volume_percent(0).unwrap(), 0.0);
        assert_eq!(parse_volume_percent(100).unwrap(), 1.0);

        let percent = 55;
        let volume = parse_volume_percent(percent).unwrap();
        assert_eq!(volume_to_percent(volume), 55);
    }

    #[test]
    fn boundary_percentages_are_accepted() {
        assert!(parse_volume_percent(0).is_ok());
        assert!(parse_volume_percent(100).is_ok());
    }

    #[test]
    fn out_of_range_percentages_are_rejected_rather_than_clamped() {
        // A client sending 150 has a bug; silently clamping would hide it.
        assert_eq!(
            parse_volume_percent(-1),
            Err(ApiError::BadRequest(
                "percent must be within 0..=100, got -1".into()
            ))
        );
        assert!(parse_volume_percent(101).is_err());
    }

    #[test]
    fn a_full_track_produces_the_documented_shape() {
        let meta = TrackMetadata {
            title: Some("Suzanne".into()),
            artist: Some("Leonard Cohen".into()),
            album: Some("Songs of Leonard Cohen".into()),
            duration: Some(Duration::from_millis(218_500)),
            ..TrackMetadata::default()
        };
        let dto = TrackDto::from(&meta);
        assert_eq!(dto.title.as_deref(), Some("Suzanne"));
        assert_eq!(dto.artist.as_deref(), Some("Leonard Cohen"));
        assert_eq!(dto.album.as_deref(), Some("Songs of Leonard Cohen"));
        assert_eq!(dto.duration_ms, Some(218_500));
        assert!(!dto.live);
    }

    #[test]
    fn empty_metadata_produces_all_null_fields() {
        let dto = TrackDto::from(&TrackMetadata::default());
        assert_eq!(
            dto,
            TrackDto {
                title: None,
                artist: None,
                album: None,
                duration_ms: None,
                live: true,
            }
        );
    }

    #[test]
    fn a_live_stream_has_no_duration_and_is_marked_live() {
        let meta = TrackMetadata {
            title: Some("Example Radio Six".into()),
            duration: None,
            ..TrackMetadata::default()
        };
        let dto = TrackDto::from(&meta);
        assert_eq!(dto.duration_ms, None);
        assert!(dto.live, "the UI hides the seek bar on this flag");
    }

    #[test]
    fn a_source_is_marked_active_by_id_match() {
        let descriptor = SourceDescriptor {
            id: "aux0".into(),
            display_name: "Aux In".into(),
            capabilities: 0,
            format: batahola_ipc::wire::StreamFormatWire {
                rate: 48_000,
                channels: 2,
                sample_format: 3,
                clock: batahola_ipc::wire::ClockWire {
                    kind: 0,
                    shares_mclk: false,
                },
            },
            icon_name: String::new(),
            default_mix: 0,
        };
        assert!(SourceDto::from_descriptor(descriptor.clone(), "aux0").active);
        assert!(!SourceDto::from_descriptor(descriptor, "bt_0").active);
    }
}
