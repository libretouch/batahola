//! The browse tree and search results.
//!
//! ```text
//! /my               the user's stations, writable, after configured ones
//! /popular          the directory's most played stations
//! /countries/<code> its stations by country
//! /genres/<tag>     ... and by genre
//! ```
//!
//! Paths are opaque to everyone but this module.

use batahola_core::{Error, Result, SourceId, TrackId, TrackMetadata};

use crate::{
    artwork,
    directory::{Directory, Group},
    library::{Library, Station},
    settings::StationConfig,
};

pub const MY_STATIONS: &str = "/my";
const POPULAR: &str = "/popular";
const COUNTRIES: &str = "/countries";
const GENRES: &str = "/genres";

/// The metadata for one station, whether as a browse/search entry or as
/// what is currently playing (see [`crate::session`], which reports this
/// same shape through [`batahola_plugin::PluginContext::report_metadata`]).
#[must_use]
pub fn metadata_for(source: &SourceId, station: &Station) -> TrackMetadata {
    TrackMetadata {
        source: Some(source.clone()),
        id: Some(TrackId::new(station.id.clone())),
        title: Some(station.name.clone()),
        genre: station.genre.clone(),
        comment: station.comment.clone(),
        artwork_uri: artwork::address(station.logo.clone()),
        // Unbounded: `TrackMetadata::is_live` and `is_container` both read
        // this pair (duration absent, container_path absent) to mean "a
        // playable, lengthless item" — exactly a station.
        duration: None,
        ..TrackMetadata::default()
    }
}

fn container(source: &SourceId, title: &str, path: String) -> TrackMetadata {
    TrackMetadata {
        source: Some(source.clone()),
        title: Some(title.to_owned()),
        container_path: Some(path),
        ..TrackMetadata::default()
    }
}

fn root(source: &SourceId, directory: bool) -> Vec<TrackMetadata> {
    let mut entries = vec![TrackMetadata {
        writable: true,
        ..container(source, "My stations", MY_STATIONS.to_owned())
    }];
    if directory {
        entries.extend([
            container(source, "Popular", POPULAR.to_owned()),
            container(source, "Countries", COUNTRIES.to_owned()),
            container(source, "Genres", GENRES.to_owned()),
        ]);
    }
    entries
}

/// Configured stations, which the user cannot change here, then the user's.
fn my_stations(
    source: &SourceId,
    configured: &[StationConfig],
    library: &Library,
) -> Vec<TrackMetadata> {
    configured
        .iter()
        .map(|station| metadata_for(source, &station.into()))
        .chain(library.stations().iter().map(|station| TrackMetadata {
            url: Some(station.url.clone()),
            writable: true,
            ..metadata_for(source, station)
        }))
        .collect()
}

fn groups(source: &SourceId, parent: &str, groups: &[Group]) -> Vec<TrackMetadata> {
    groups
        .iter()
        .map(|group| TrackMetadata {
            comment: Some(format!("{} stations", group.stations)),
            ..container(source, &group.name, format!("{parent}/{}", group.key))
        })
        .collect()
}

pub async fn browse(
    source: &SourceId,
    configured: &[StationConfig],
    library: &Library,
    directory: Option<&Directory>,
    path: &str,
) -> Result<Vec<TrackMetadata>> {
    if path.is_empty() {
        return Ok(root(source, directory.is_some()));
    }
    if path == MY_STATIONS {
        return Ok(my_stations(source, configured, library));
    }
    let unknown = || Error::UnknownItem(path.to_owned());
    let directory = directory.ok_or_else(unknown)?;
    let stations = match path {
        POPULAR => directory.popular().await?,
        COUNTRIES => return Ok(groups(source, COUNTRIES, &directory.countries().await?)),
        GENRES => return Ok(groups(source, GENRES, &directory.genres().await?)),
        _ => {
            let below = |parent: &str| {
                path.strip_prefix(parent)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .filter(|key| !key.is_empty())
            };
            if let Some(code) = below(COUNTRIES) {
                directory.by_country(code).await?
            } else if let Some(tag) = below(GENRES) {
                directory.by_genre(tag).await?
            } else {
                return Err(unknown());
            }
        }
    };
    Ok(stations
        .iter()
        .map(|station| metadata_for(source, station))
        .collect())
}

/// Stations whose name or genre contains `query`: the ones known here first,
/// then the directory's by popularity, at most `limit`.
pub async fn search(
    source: &SourceId,
    configured: &[StationConfig],
    library: &Library,
    directory: Option<&Directory>,
    query: &str,
    limit: u32,
) -> Result<Vec<TrackMetadata>> {
    let needle = query.trim().to_lowercase();
    let mut found: Vec<Station> = configured
        .iter()
        .map(Station::from)
        .chain(library.stations())
        .filter(|station| {
            station.name.to_lowercase().contains(&needle)
                || station
                    .genre
                    .as_deref()
                    .is_some_and(|genre| genre.to_lowercase().contains(&needle))
        })
        .collect();
    if let Some(directory) = directory
        && !needle.is_empty()
    {
        match directory.search(query.trim(), limit).await {
            Ok(stations) => {
                for station in stations {
                    if !found.iter().any(|known| known.id == station.id) {
                        found.push(station);
                    }
                }
            }
            // The stations known here are still an answer.
            Err(err) if !found.is_empty() => tracing::warn!(%err, "searched only known stations"),
            Err(err) => return Err(err),
        }
    }
    found.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(found
        .iter()
        .map(|station| metadata_for(source, station))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{scratch, station};

    fn configured() -> Vec<StationConfig> {
        vec![StationConfig {
            id: "jazzradio".into(),
            name: "Example Jazz Radio".into(),
            url: "https://stream.example/jazzradio".into(),
            genre: Some("Swing".into()),
        }]
    }

    fn source() -> SourceId {
        SourceId::new("radio")
    }

    fn titles(items: &[TrackMetadata]) -> Vec<&str> {
        items.iter().filter_map(|i| i.title.as_deref()).collect()
    }

    #[tokio::test]
    async fn the_root_offers_the_users_list_and_the_directory_if_there_is_one() {
        let with = root(&source(), true);
        assert_eq!(
            titles(&with),
            ["My stations", "Popular", "Countries", "Genres"]
        );
        assert!(with.iter().all(TrackMetadata::is_container));
        assert_eq!(with.iter().filter(|entry| entry.writable).count(), 1);
        assert_eq!(root(&source(), false).len(), 1);
    }

    #[tokio::test]
    async fn only_the_users_own_stations_are_writable() {
        let library = Library::open(scratch("cat-writable"));
        library.add(station("rb:1", "Mine")).unwrap();
        let items = browse(&source(), &configured(), &library, None, MY_STATIONS)
            .await
            .unwrap();
        assert_eq!(titles(&items), ["Example Jazz Radio", "Mine"]);
        assert!(!items[0].writable);
        assert!(items[1].writable && items[1].url.is_some());
        assert!(items[1].is_live() && !items[1].is_container());
    }

    #[tokio::test]
    async fn an_unknown_path_is_an_error() {
        let library = Library::open(scratch("cat-path"));
        for path in ["/nope", "/popular", "my"] {
            assert!(matches!(
                browse(&source(), &[], &library, None, path).await,
                Err(Error::UnknownItem(_))
            ));
        }
    }

    #[tokio::test]
    async fn search_matches_name_and_genre_and_respects_the_limit() {
        let library = Library::open(scratch("cat-search"));
        library.add(station("rb:1", "Jazz One")).unwrap();
        let find = async |query: &str, limit| {
            search(&source(), &configured(), &library, None, query, limit)
                .await
                .unwrap()
                .len()
        };
        assert_eq!(find("JAZZ", 10).await, 2);
        assert_eq!(find("swing", 10).await, 1);
        assert_eq!(find("jazz", 1).await, 1);
        assert_eq!(find("polka", 10).await, 0);
    }
}
