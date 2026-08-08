//! JSON shapes served by the API, and the pure conversions into them.
//!
//! Kept separate from the handlers so the mapping — the part the plan asks to
//! be tested — has no `axum` state, no `zbus`, nothing async, to get in the
//! way of a unit test.

use batahola_core::{SourceCapabilities, TrackMetadata};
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
    /// Whether the source has a catalogue to list. The UI shows a "browse"
    /// affordance only for these, so it never issues a query that the daemon
    /// would forward to a plugin certain to refuse it.
    pub browsable: bool,
    pub searchable: bool,
}

impl SourceDto {
    #[must_use]
    pub fn from_descriptor(descriptor: SourceDescriptor, active_source: &str) -> Self {
        let capabilities = SourceCapabilities::from_bits_truncate(descriptor.capabilities);
        Self {
            active: descriptor.id == active_source,
            browsable: capabilities.contains(SourceCapabilities::BROWSE),
            searchable: capabilities.contains(SourceCapabilities::SEARCH),
            id: descriptor.id,
            display_name: descriptor.display_name,
        }
    }
}

/// One entry of `GET /api/sources/{id}/browse`.
///
/// Deliberately not [`TrackDto`]: a browse entry answers "what can I do with
/// this", which a now-playing readout has no notion of. `container_path` and
/// `id` are the two actions available — descend, or play — and an entry may
/// carry either, both, or (for a decorative heading) neither.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BrowseItemDto {
    /// Item id to pass to `POST /api/sources/{id}/play`. Absent for a
    /// container that cannot itself be played.
    pub id: Option<String>,
    /// Path to pass back to `browse` to descend. Absent for a leaf.
    pub container_path: Option<String>,
    pub title: String,
    pub artist: Option<String>,
    pub duration_ms: Option<u64>,
}

impl From<&TrackMetadata> for BrowseItemDto {
    fn from(meta: &TrackMetadata) -> Self {
        Self {
            id: meta.id.as_ref().map(ToString::to_string),
            container_path: meta.container_path.clone(),
            // A row with no label is unclickable in practice, so fall back the
            // same way the CLI does rather than serving an empty string.
            title: meta.display_label(),
            artist: meta.artist.clone(),
            duration_ms: meta
                .duration
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

/// `GET /api/sources/{id}/browse`, with the path echoed back so a client that
/// issued several queries can tell which one this answers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BrowseDto {
    pub source_id: String,
    pub path: String,
    pub items: Vec<BrowseItemDto>,
}

/// Query string of `GET /api/sources/{id}/browse`.
#[derive(Debug, Default, Deserialize)]
pub struct BrowseQuery {
    /// Empty (or absent) means the root of the source's catalogue.
    #[serde(default)]
    pub path: String,
}

/// Query string of `GET /api/sources/{id}/search`.
#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    #[serde(default = "default_search_limit")]
    pub limit: u32,
}

/// Enough to fill a phone screen several times over without asking a plugin
/// to serialise a whole station directory into one D-Bus reply.
const fn default_search_limit() -> u32 {
    50
}

/// Ceiling on `limit`, so a client cannot ask a plugin for an unbounded
/// result set across the bus.
const MAX_SEARCH_LIMIT: u32 = 500;

/// Validate a client-supplied search, rejecting an empty query rather than
/// forwarding it — "match everything" is what `browse` is for, and plugins
/// differ on what an empty query means.
pub fn parse_search(query: &SearchQuery) -> Result<(&str, u32), ApiError> {
    let text = query.q.trim();
    if text.is_empty() {
        return Err(ApiError::BadRequest("q must not be empty".to_owned()));
    }
    if query.limit == 0 || query.limit > MAX_SEARCH_LIMIT {
        return Err(ApiError::BadRequest(format!(
            "limit must be within 1..={MAX_SEARCH_LIMIT}, got {}",
            query.limit
        )));
    }
    Ok((text, query.limit))
}

/// Body of `POST /api/sources/{id}/play`.
#[derive(Debug, Deserialize)]
pub struct PlayItemRequest {
    /// Item id from a browse or search result.
    pub item: String,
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

    fn descriptor_with(capabilities: SourceCapabilities) -> SourceDescriptor {
        SourceDescriptor {
            id: "radio".into(),
            display_name: "Internet Radio".into(),
            capabilities: capabilities.bits(),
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
        }
    }

    #[test]
    fn a_source_advertises_browsing_only_when_it_declared_the_capability() {
        // The UI keys its browse affordance off this, so that it never issues
        // a query a plugin is certain to refuse.
        let radio = SourceDto::from_descriptor(
            descriptor_with(SourceCapabilities::LIVE_STREAM | SourceCapabilities::BROWSE),
            "",
        );
        assert!(radio.browsable);
        assert!(!radio.searchable, "BROWSE alone does not imply SEARCH");

        let aux = SourceDto::from_descriptor(descriptor_with(SourceCapabilities::LIVE_STREAM), "");
        assert!(!aux.browsable);
    }

    #[test]
    fn unknown_capability_bits_do_not_discard_the_ones_we_understand() {
        // A newer plugin may set bits this build has never heard of; truncating
        // rather than failing keeps it usable instead of rendering it inert.
        let descriptor = SourceDescriptor {
            capabilities: SourceCapabilities::BROWSE.bits() | 1 << 30,
            ..descriptor_with(SourceCapabilities::empty())
        };
        assert!(SourceDto::from_descriptor(descriptor, "").browsable);
    }

    #[test]
    fn a_container_and_a_station_expose_the_two_different_actions() {
        let container = BrowseItemDto::from(&TrackMetadata {
            title: Some("Rock".into()),
            container_path: Some("/genres/rock".into()),
            ..TrackMetadata::default()
        });
        assert_eq!(container.container_path.as_deref(), Some("/genres/rock"));
        assert_eq!(container.id, None, "a genre is not itself playable");

        let station = BrowseItemDto::from(&TrackMetadata {
            title: Some("Example Radio Six".into()),
            id: Some(batahola_core::TrackId::new("http://stream.example/6")),
            ..TrackMetadata::default()
        });
        assert_eq!(station.id.as_deref(), Some("http://stream.example/6"));
        assert_eq!(station.container_path, None);
        assert_eq!(station.duration_ms, None, "a stream has no length");
    }

    #[test]
    fn a_browse_entry_without_a_title_still_gets_a_label() {
        // An unlabelled row is unclickable in practice, so fall back the same
        // way the CLI does rather than serving an empty string.
        let item = BrowseItemDto::from(&TrackMetadata {
            id: Some(batahola_core::TrackId::new("http://stream.example/9")),
            ..TrackMetadata::default()
        });
        assert_eq!(item.title, "http://stream.example/9");
    }

    #[test]
    fn search_rejects_an_empty_query_rather_than_forwarding_it() {
        // "Match everything" is what browse is for, and plugins disagree about
        // what an empty query means.
        let err = parse_search(&SearchQuery {
            q: "   ".into(),
            limit: 50,
        })
        .unwrap_err();
        assert_eq!(err, ApiError::BadRequest("q must not be empty".into()));
    }

    #[test]
    fn search_trims_the_query_and_bounds_the_limit() {
        assert_eq!(
            parse_search(&SearchQuery {
                q: "  jazz ".into(),
                limit: 25,
            }),
            Ok(("jazz", 25))
        );

        for limit in [0, MAX_SEARCH_LIMIT + 1] {
            assert!(
                parse_search(&SearchQuery {
                    q: "jazz".into(),
                    limit,
                })
                .is_err(),
                "limit {limit} must be refused before reaching the bus"
            );
        }
        assert!(
            parse_search(&SearchQuery {
                q: "jazz".into(),
                limit: MAX_SEARCH_LIMIT,
            })
            .is_ok()
        );
    }

    // The two `#[serde(default)]` attributes below are what let a client omit
    // `path` and `limit`; exercised through JSON rather than a query string
    // because the defaulting is serde's, not axum's.

    #[test]
    fn an_absent_browse_path_means_the_root() {
        let query: BrowseQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(query.path, "");

        let query: BrowseQuery = serde_json::from_str(r#"{"path":"/genres/rock"}"#).unwrap();
        assert_eq!(query.path, "/genres/rock");
    }

    #[test]
    fn an_absent_search_limit_falls_back_to_the_default() {
        let query: SearchQuery = serde_json::from_str(r#"{"q":"jazz"}"#).unwrap();
        assert_eq!(query.limit, default_search_limit());
    }
}
