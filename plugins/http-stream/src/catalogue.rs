//! Turning configured stations into browse/search results.
//!
//! Flat by design: a station list is not a tree, so every entry lives at the
//! catalogue root and nothing sets `container_path` — see the "catalogue
//! versus source list" note in `docs/ARCHITECTURE.md`.

use batahola_core::{SourceId, TrackId, TrackMetadata};

use crate::settings::StationConfig;

/// The metadata for one station, whether as a browse/search entry or as
/// what is currently playing (see [`crate::session`], which reports this
/// same shape through [`batahola_plugin::PluginContext::report_metadata`]).
#[must_use]
pub fn metadata_for(source: &SourceId, station: &StationConfig) -> TrackMetadata {
    TrackMetadata {
        source: Some(source.clone()),
        id: Some(TrackId::new(station.id.clone())),
        title: Some(station.name.clone()),
        genre: station.genre.clone(),
        // Unbounded: `TrackMetadata::is_live` and `is_container` both read
        // this pair (duration absent, container_path absent) to mean "a
        // playable, lengthless item" — exactly a station.
        duration: None,
        ..TrackMetadata::default()
    }
}

/// The catalogue root: every configured station, in configured order.
///
/// Every other path is empty rather than an error — there is nothing to
/// descend into, so treating an unknown path as "no children" is simpler
/// than a plugin-specific "not found" and behaves the same from a caller's
/// perspective (an empty listing).
#[must_use]
pub fn browse(source: &SourceId, stations: &[StationConfig], path: &str) -> Vec<TrackMetadata> {
    if path.is_empty() {
        stations.iter().map(|s| metadata_for(source, s)).collect()
    } else {
        Vec::new()
    }
}

/// Case-insensitive substring match against name and genre, capped at
/// `limit`.
#[must_use]
pub fn search(
    source: &SourceId,
    stations: &[StationConfig],
    query: &str,
    limit: u32,
) -> Vec<TrackMetadata> {
    let needle = query.to_lowercase();
    stations
        .iter()
        .filter(|s| {
            s.name.to_lowercase().contains(&needle)
                || s.genre
                    .as_deref()
                    .is_some_and(|g| g.to_lowercase().contains(&needle))
        })
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|s| metadata_for(source, s))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stations() -> Vec<StationConfig> {
        vec![
            StationConfig {
                id: "radio6".into(),
                name: "Example Radio Six".into(),
                url: "https://stream.example/radio6".into(),
                genre: Some("Alternative".into()),
            },
            StationConfig {
                id: "jazzradio".into(),
                name: "Example Jazz Radio".into(),
                url: "https://stream.example/jazzradio".into(),
                genre: Some("Jazz".into()),
            },
        ]
    }

    #[test]
    fn browsing_the_root_lists_every_station_as_a_leaf() {
        let source = SourceId::new("radio");
        let items = browse(&source, &stations(), "");
        assert_eq!(items.len(), 2);
        assert!(!items[0].is_container(), "a station has no container_path");
        assert_eq!(items[0].id.as_ref().map(TrackId::as_str), Some("radio6"));
        assert_eq!(items[0].title.as_deref(), Some("Example Radio Six"));
        assert!(items[0].is_live(), "a station has no duration");
    }

    #[test]
    fn browsing_below_the_root_finds_nothing_to_descend_into() {
        let source = SourceId::new("radio");
        assert!(browse(&source, &stations(), "/anything").is_empty());
    }

    #[test]
    fn search_matches_name_case_insensitively() {
        let source = SourceId::new("radio");
        let hits = search(&source, &stations(), "jazz", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.as_ref().map(TrackId::as_str), Some("jazzradio"));
    }

    #[test]
    fn search_matches_genre_too() {
        let source = SourceId::new("radio");
        let hits = search(&source, &stations(), "alternative", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.as_ref().map(TrackId::as_str), Some("radio6"));
    }

    #[test]
    fn search_respects_the_limit() {
        let source = SourceId::new("radio");
        let hits = search(&source, &stations(), "", 1);
        assert_eq!(hits.len(), 1, "an empty query matches everything");
    }

    #[test]
    fn search_with_no_match_is_an_empty_list_not_an_error() {
        let source = SourceId::new("radio");
        assert!(search(&source, &stations(), "polka", 10).is_empty());
    }
}
