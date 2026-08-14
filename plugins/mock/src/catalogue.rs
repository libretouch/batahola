//! A fixed, fake catalogue for exercising browse and search.
//!
//! Deterministic rather than random: a test that asserts on the third result
//! has to get the same third result every run. Two levels deep, because one
//! level cannot distinguish "descended into a container" from "listed the
//! root", which is the bug this is most useful for catching.

use batahola_core::{TrackId, TrackMetadata};

/// Containers at the root, and what each holds.
const CONTAINERS: &[(&str, &[&str])] = &[
    ("albums", &["First Album", "Second Album"]),
    ("stations", &["Test Station A", "Test Station B"]),
];

fn container(path: &str) -> TrackMetadata {
    TrackMetadata {
        title: Some(path.to_owned()),
        container_path: Some(path.to_owned()),
        ..TrackMetadata::default()
    }
}

fn item(parent: &str, title: &str) -> TrackMetadata {
    TrackMetadata {
        title: Some(title.to_owned()),
        artist: Some("Batahola Mock".to_owned()),
        id: Some(TrackId::new(format!("{parent}/{title}"))),
        ..TrackMetadata::default()
    }
}

/// Children of `path`; an empty path is the root.
#[must_use]
pub fn listing(path: &str) -> Vec<TrackMetadata> {
    let path = path.trim().trim_matches('/');
    if path.is_empty() {
        return CONTAINERS.iter().map(|(name, _)| container(name)).collect();
    }
    CONTAINERS
        .iter()
        .find(|(name, _)| *name == path)
        .map(|(name, items)| items.iter().map(|title| item(name, title)).collect())
        .unwrap_or_default()
}

/// Every item whose title contains `query`, case-insensitively, capped at
/// `limit`.
#[must_use]
pub fn matches(query: &str, limit: u32) -> Vec<TrackMetadata> {
    let needle = query.trim().to_ascii_lowercase();
    let limit = limit as usize;
    CONTAINERS
        .iter()
        .flat_map(|(name, items)| items.iter().map(move |title| item(name, title)))
        .filter(|entry| {
            needle.is_empty()
                || entry
                    .title
                    .as_ref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_lists_containers_that_can_be_descended_into() {
        let root = listing("");
        assert_eq!(root.len(), 2);
        assert!(
            root.iter().all(|e| e.container_path.is_some()),
            "without container_path a control surface cannot walk deeper"
        );
    }

    #[test]
    fn a_container_lists_playable_items() {
        let albums = listing("albums");
        assert_eq!(albums.len(), 2);
        assert!(albums.iter().all(|e| e.id.is_some()));
    }

    #[test]
    fn leading_and_trailing_slashes_are_tolerated() {
        assert_eq!(listing("/albums/").len(), 2);
    }

    #[test]
    fn an_unknown_container_is_empty_not_the_root() {
        // Falling back to the root would make a broken path look like it
        // worked.
        assert!(listing("nowhere").is_empty());
    }

    #[test]
    fn search_is_case_insensitive_and_capped() {
        assert_eq!(matches("station", 10).len(), 2);
        assert_eq!(matches("STATION", 10).len(), 2);
        assert_eq!(matches("station", 1).len(), 1);
    }

    #[test]
    fn an_empty_query_returns_everything_up_to_the_limit() {
        assert_eq!(matches("", 100).len(), 4);
    }

    #[test]
    fn a_zero_limit_returns_nothing() {
        assert!(matches("station", 0).is_empty());
    }
}
