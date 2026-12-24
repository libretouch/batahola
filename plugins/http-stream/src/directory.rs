//! The online station directory: a client of the Radio Browser API.
//!
//! Asked only on behalf of a person who browses, searches or plays; nothing
//! here runs on its own. Listings are kept for a few minutes, so going back
//! and forth does not ask again.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use batahola_core::{Error, Result};
use reqwest::Url;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{
    library::{DIRECTORY_PREFIX, Station},
    settings::Settings,
};

const TIMEOUT: Duration = Duration::from_secs(8);
const KEEP: Duration = Duration::from_mins(10);
/// Stations per listing, by popularity; search finds the rest.
const LISTING: u32 = 150;
const GENRES: u32 = 150;
/// Listings kept, and stations remembered from them.
const MAX_LISTINGS: usize = 40;
const MAX_SEEN: usize = 3000;
/// Longest answer accepted.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// A country or genre and how many stations it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// What [`Directory::by_country`] or [`Directory::by_genre`] takes.
    pub key: String,
    pub name: String,
    pub stations: u32,
}

#[derive(Debug, Deserialize)]
struct WireGroup {
    name: String,
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    stationcount: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WireStation {
    stationuuid: String,
    name: String,
    url: String,
    url_resolved: String,
    favicon: String,
    tags: String,
    countrycode: String,
    codec: String,
    bitrate: u32,
    hls: u8,
}

fn present(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl WireStation {
    /// The station, if this plugin can play it: no HLS, no video, and none of
    /// the codecs the decoder lacks (Opus is listed as OGG).
    fn into_station(self) -> Option<Station> {
        let url = present(&self.url_resolved).or_else(|| present(&self.url))?;
        let playable = self.hls == 0
            && matches!(self.codec.as_str(), "MP3" | "AAC" | "AAC+" | "OGG" | "FLAC")
            && !url.to_ascii_lowercase().contains("opus")
            && crate::library::check_url(&url).is_ok();
        if !playable || self.stationuuid.is_empty() {
            return None;
        }
        let name: String = self.name.chars().filter(|c| !c.is_control()).collect();
        let genres: Vec<&str> = self
            .tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .take(3)
            .collect();
        let quality = if self.bitrate > 0 {
            format!("{} {} kbit/s", self.codec, self.bitrate)
        } else {
            self.codec.clone()
        };
        let comment: Vec<String> = [present(&self.countrycode), Some(quality)]
            .into_iter()
            .flatten()
            .collect();
        Some(Station {
            id: format!("{DIRECTORY_PREFIX}{}", self.stationuuid),
            name: present(&name)?,
            url,
            genre: present(&genres.join(", ")),
            comment: Some(comment.join(" · ")),
            // Shown by a page served over https, which loads nothing else.
            logo: present(&self.favicon).filter(|logo| logo.starts_with("https://")),
        })
    }
}

fn stations(wire: Vec<WireStation>) -> Vec<Station> {
    wire.into_iter()
        .filter_map(WireStation::into_station)
        .collect()
}

#[derive(Debug, Default)]
struct Cache {
    listings: HashMap<String, (Instant, Vec<Station>)>,
    groups: HashMap<&'static str, (Instant, Vec<Group>)>,
    /// Every station listed lately, by id, so that playing or saving one
    /// does not ask for it again.
    seen: HashMap<String, Station>,
}

#[derive(Debug)]
pub struct Directory {
    servers: Vec<Url>,
    client: reqwest::Client,
    cache: Mutex<Cache>,
}

impl Directory {
    /// `None` if the settings turn the directory off.
    #[must_use]
    pub fn new(settings: &Settings) -> Option<Self> {
        let servers: Vec<Url> = settings
            .directory_servers
            .iter()
            .filter_map(|server| {
                Url::parse(server)
                    .inspect_err(|err| tracing::error!(%server, %err, "not a directory server"))
                    .ok()
            })
            .collect();
        if servers.is_empty() {
            return None;
        }
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent(settings.user_agent.clone())
            .build()
            .inspect_err(|err| tracing::error!(%err, "no station directory: no HTTP client"))
            .ok()?;
        Some(Self {
            servers,
            client,
            cache: Mutex::default(),
        })
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn fetch(
        &self,
        mut url: Url,
        path: &str,
        query: &[(&str, &str)],
    ) -> reqwest::Result<Vec<u8>> {
        url.set_path(path);
        url.query_pairs_mut().extend_pairs(query);
        let mut response = self.client.get(url).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BODY {
                // Cut off, so it fails to parse below.
                break;
            }
        }
        Ok(body)
    }

    /// Ask the servers in order until one answers sensibly.
    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        for server in &self.servers {
            match self.fetch(server.clone(), path, query).await {
                Ok(body) => match serde_json::from_slice(&body) {
                    Ok(value) => return Ok(value),
                    Err(err) => tracing::warn!(%server, %err, "unexpected directory answer"),
                },
                Err(err) => tracing::warn!(%server, %err, "directory server failed"),
            }
        }
        Err(Error::Unavailable(
            "the station directory cannot be reached".to_owned(),
        ))
    }

    async fn list(&self, filter: &[(&str, &str)], limit: u32) -> Result<Vec<Station>> {
        let limit = limit.to_string();
        let mut query = vec![
            ("hidebroken", "true"),
            ("order", "clickcount"),
            ("reverse", "true"),
            ("limit", limit.as_str()),
        ];
        query.extend_from_slice(filter);
        let key = format!("{query:?}");
        if let Some((at, found)) = self.cache().listings.get(&key)
            && at.elapsed() < KEEP
        {
            return Ok(found.clone());
        }

        let found = stations(self.get("/json/stations/search", &query).await?);
        let mut cache = self.cache();
        if cache.listings.len() >= MAX_LISTINGS {
            cache.listings.clear();
        }
        if cache.seen.len() >= MAX_SEEN {
            cache.seen.clear();
        }
        for station in &found {
            cache.seen.insert(station.id.clone(), station.clone());
        }
        cache.listings.insert(key, (Instant::now(), found.clone()));
        Ok(found)
    }

    pub async fn popular(&self) -> Result<Vec<Station>> {
        self.list(&[], LISTING).await
    }

    pub async fn by_country(&self, code: &str) -> Result<Vec<Station>> {
        self.list(&[("countrycode", code)], LISTING).await
    }

    pub async fn by_genre(&self, tag: &str) -> Result<Vec<Station>> {
        self.list(&[("tag", tag), ("tagExact", "true")], LISTING)
            .await
    }

    pub async fn search(&self, name: &str, limit: u32) -> Result<Vec<Station>> {
        self.list(&[("name", name)], limit).await
    }

    async fn group(&self, path: &'static str, limit: Option<u32>) -> Result<Vec<Group>> {
        if let Some((at, found)) = self.cache().groups.get(path)
            && at.elapsed() < KEEP
        {
            return Ok(found.clone());
        }
        let limit = limit.map(|limit| limit.to_string());
        let mut query = vec![
            ("hidebroken", "true"),
            ("order", "stationcount"),
            ("reverse", "true"),
        ];
        if let Some(limit) = &limit {
            query.push(("limit", limit));
        }
        let wire: Vec<WireGroup> = self.get(path, &query).await?;
        let found: Vec<Group> = wire
            .into_iter()
            .filter(|group| !group.name.trim().is_empty())
            .map(|group| Group {
                key: if group.iso_3166_1.is_empty() {
                    group.name.clone()
                } else {
                    group.iso_3166_1
                },
                name: group.name.trim().to_owned(),
                stations: group.stationcount,
            })
            .collect();
        self.cache()
            .groups
            .insert(path, (Instant::now(), found.clone()));
        Ok(found)
    }

    /// Every country, by name.
    pub async fn countries(&self) -> Result<Vec<Group>> {
        let mut countries = self.group("/json/countries", None).await?;
        let key = |group: &Group| {
            group
                .name
                .strip_prefix("The ")
                .unwrap_or(&group.name)
                .to_lowercase()
        };
        countries.sort_by_key(key);
        Ok(countries)
    }

    /// The most common genres, most common first.
    pub async fn genres(&self) -> Result<Vec<Group>> {
        self.group("/json/tags", Some(GENRES)).await
    }

    /// A station that was listed lately, without asking.
    #[must_use]
    pub fn seen(&self, id: &str) -> Option<Station> {
        self.cache().seen.get(id).cloned()
    }

    /// Ask for a station's current entry.
    pub async fn lookup(&self, id: &str) -> Result<Option<Station>> {
        let Some(uuid) = id.strip_prefix(DIRECTORY_PREFIX) else {
            return Ok(None);
        };
        let found: Vec<WireStation> = self
            .get("/json/stations/byuuid", &[("uuids", uuid)])
            .await?;
        Ok(stations(found).into_iter().next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(json: &str) -> Option<Station> {
        serde_json::from_str::<WireStation>(json)
            .unwrap()
            .into_station()
    }

    #[test]
    fn an_entry_becomes_a_station() {
        let station = wire(
            r#"{"stationuuid":"u1","name":" Radio Jazz\t","url":"http://a.example/x.m3u",
                "url_resolved":"https://a.example/live","favicon":"https://a.example/i.png",
                "tags":"jazz, smooth jazz,,srg,more","countrycode":"CH","codec":"AAC",
                "bitrate":192,"hls":0,"lastcheckok":1}"#,
        )
        .unwrap();
        assert_eq!(station.id, "rb:u1");
        assert_eq!(station.name, "Radio Jazz");
        assert_eq!(station.url, "https://a.example/live");
        assert_eq!(station.genre.as_deref(), Some("jazz, smooth jazz, srg"));
        assert_eq!(station.comment.as_deref(), Some("CH · AAC 192 kbit/s"));
        assert_eq!(station.logo.as_deref(), Some("https://a.example/i.png"));
    }

    #[test]
    fn what_cannot_be_played_is_left_out() {
        for (codec, hls, url) in [
            ("MP3", 1, "http://a.example/a"),
            ("UNKNOWN", 0, "http://a.example/a"),
            ("AAC,H.264", 0, "http://a.example/a"),
            ("OGG", 0, "http://a.example/a.opus"),
            ("MP3", 0, "mms://a.example/a"),
            ("MP3", 0, ""),
        ] {
            let json = format!(
                r#"{{"stationuuid":"u","name":"N","url_resolved":"{url}","codec":"{codec}","hls":{hls}}}"#
            );
            assert_eq!(wire(&json), None, "{codec} {hls} {url}");
        }
    }

    #[test]
    fn a_logo_the_page_could_not_load_is_dropped() {
        let station = wire(
            r#"{"stationuuid":"u","name":"N","url":"http://a.example/a","codec":"MP3",
                "favicon":"http://a.example/i.png"}"#,
        )
        .unwrap();
        assert_eq!(station.logo, None);
        assert_eq!(station.comment.as_deref(), Some("MP3"));
    }

    #[test]
    fn no_servers_means_no_directory() {
        let settings = Settings {
            directory_servers: Vec::new(),
            ..Settings::default()
        };
        assert!(Directory::new(&settings).is_none());
    }
}
