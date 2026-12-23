//! Stations this device knows: the user's own list, and what was played.
//!
//! One JSON file in the plugin's state directory. Everything needed to play a
//! station is in it, so the list, and presets pointing at a directory station
//! that was played once, work while the directory cannot be reached.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use batahola_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::settings::StationConfig;

/// Ids of stations from the directory: this and the directory's uuid.
pub const DIRECTORY_PREFIX: &str = "rb:";
/// Ids of stations entered by hand.
const CUSTOM_PREFIX: &str = "my:";

const MAX_STATIONS: usize = 500;
/// How many played stations are remembered beyond the user's list.
const MAX_RECENT: usize = 50;
const MAX_NAME: usize = 200;
const MAX_URL: usize = 2048;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Station {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    /// Country and codec, for telling stations of one name apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
}

impl From<&StationConfig> for Station {
    fn from(config: &StationConfig) -> Self {
        Self {
            id: config.id.clone(),
            name: config.name.clone(),
            url: config.url.clone(),
            genre: config.genre.clone(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    stations: Vec<Station>,
    /// Most recent first.
    recent: Vec<Station>,
    /// What a bare activation resumes.
    last: Option<String>,
}

#[derive(Debug)]
pub struct Library {
    path: PathBuf,
    stored: Mutex<Stored>,
}

/// systemd names the unit's `StateDirectory=` in the environment.
#[must_use]
pub fn state_file() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY")
        .map_or_else(
            || PathBuf::from("/var/lib/batahola/http_stream"),
            PathBuf::from,
        )
        .join("stations.json")
}

/// A name as it is stored, or why it cannot be.
pub fn check_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(Error::InvalidItem(format!(
            "a station's name must be 1 to {MAX_NAME} bytes without control characters"
        )));
    }
    Ok(name.to_owned())
}

/// A stream address as it is stored, or why it cannot be.
pub fn check_url(url: &str) -> Result<String> {
    let url = url.trim();
    let valid = url.len() <= MAX_URL
        && reqwest::Url::parse(url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
    if !valid {
        return Err(Error::InvalidItem(
            "a station's address must be an http:// or https:// URL".to_owned(),
        ));
    }
    Ok(url.to_owned())
}

impl Library {
    /// Read the stored lists. An unreadable file is set aside rather than
    /// keeping the radio from starting.
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        let stored = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                let aside = path.with_extension("json.unreadable");
                tracing::error!(%err, aside = %aside.display(), "station list unreadable, set aside");
                let _ = fs::rename(&path, &aside);
                Stored::default()
            }),
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    tracing::error!(%err, path = %path.display(), "cannot read the station list");
                }
                Stored::default()
            }
        };
        Self {
            path,
            stored: Mutex::new(stored),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Stored> {
        self.stored.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the lists, on disk first: what is reported as saved is saved.
    fn change<T>(&self, change: impl FnOnce(&mut Stored) -> Result<T>) -> Result<T> {
        let mut stored = self.lock();
        let mut next = stored.clone();
        let result = change(&mut next)?;
        if next != *stored {
            write(&self.path, &next).map_err(|err| {
                tracing::error!(%err, path = %self.path.display(), "cannot save the station list");
                Error::Unavailable(format!("the station list could not be saved: {err}"))
            })?;
            *stored = next;
        }
        Ok(result)
    }

    #[must_use]
    pub fn stations(&self) -> Vec<Station> {
        self.lock().stations.clone()
    }

    /// A station by id, from the user's list or among those played.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<Station> {
        let stored = self.lock();
        stored
            .stations
            .iter()
            .chain(&stored.recent)
            .find(|station| station.id == id)
            .cloned()
    }

    #[must_use]
    pub fn last(&self) -> Option<String> {
        self.lock().last.clone()
    }

    /// Put a known station on the user's list. Adding it twice is one entry.
    pub fn add(&self, station: Station) -> Result<String> {
        self.change(|stored| {
            let id = station.id.clone();
            if !stored.stations.iter().any(|known| known.id == id) {
                if stored.stations.len() >= MAX_STATIONS {
                    return Err(Error::InvalidItem(format!(
                        "the list is full ({MAX_STATIONS} stations)"
                    )));
                }
                stored.stations.push(station);
            }
            Ok(id)
        })
    }

    /// Put a station entered by hand on the user's list.
    pub fn add_custom(&self, name: &str, url: &str) -> Result<String> {
        let (name, url) = (check_name(name)?, check_url(url)?);
        let mut stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_micros());
        while self.find(&format!("{CUSTOM_PREFIX}{stamp:x}")).is_some() {
            stamp += 1;
        }
        self.add(Station {
            id: format!("{CUSTOM_PREFIX}{stamp:x}"),
            name,
            url,
            ..Station::default()
        })
    }

    pub fn update(&self, id: &str, name: Option<&str>, url: Option<&str>) -> Result<()> {
        let name = name.map(check_name).transpose()?;
        let url = url.map(check_url).transpose()?;
        self.change(|stored| {
            let station = stored
                .stations
                .iter_mut()
                .find(|station| station.id == id)
                .ok_or_else(|| Error::UnknownItem(id.to_owned()))?;
            if let Some(name) = name {
                station.name = name;
            }
            if let Some(url) = url {
                station.url = url;
            }
            Ok(())
        })
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.change(|stored| {
            let before = stored.stations.len();
            stored.stations.retain(|station| station.id != id);
            if stored.stations.len() == before {
                return Err(Error::UnknownItem(id.to_owned()));
            }
            Ok(())
        })
    }

    /// Remember that `station` played. Its address replaces an outdated one
    /// everywhere. Failing to save this must not stop the music.
    pub fn played(&self, station: &Station) {
        let _ = self.change(|stored| {
            stored.last = Some(station.id.clone());
            if let Some(saved) = stored.stations.iter_mut().find(|s| s.id == station.id) {
                saved.url.clone_from(&station.url);
            } else if station.id.starts_with(DIRECTORY_PREFIX)
                && !stored.recent.iter().any(|known| known == station)
            {
                // Not reordered when it is already there, which would write
                // to flash on every change of station.
                stored.recent.retain(|known| known.id != station.id);
                stored.recent.insert(0, station.clone());
                stored.recent.truncate(MAX_RECENT);
            }
            Ok(())
        });
    }
}

/// Replace the file in one step, so that a power cut leaves the old or the
/// new list and never half of one.
fn write(path: &Path, stored: &Stored) -> io::Result<()> {
    use io::Write as _;

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.new");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(stored)?)?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A path for a test's station list, with nothing there yet.
    pub fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("batahola-radio-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("stations.json")
    }

    pub fn station(id: &str, name: &str) -> Station {
        Station {
            id: id.into(),
            name: name.into(),
            url: format!("http://example.invalid/{id}"),
            ..Station::default()
        }
    }

    #[test]
    fn the_list_survives_a_restart() {
        let path = scratch("restart");
        let library = Library::open(path.clone());
        library.add(station("rb:1", "One")).unwrap();
        let custom = library
            .add_custom(" Two ", "https://example.invalid/two")
            .unwrap();

        let reopened = Library::open(path);
        assert_eq!(reopened.stations().len(), 2);
        assert_eq!(reopened.find(&custom).unwrap().name, "Two");
    }

    #[test]
    fn adding_twice_is_one_entry_and_custom_ids_differ() {
        let library = Library::open(scratch("twice"));
        library.add(station("rb:1", "One")).unwrap();
        library.add(station("rb:1", "One")).unwrap();
        assert_eq!(library.stations().len(), 1);
        let a = library.add_custom("A", "http://example.invalid/a").unwrap();
        let b = library.add_custom("A", "http://example.invalid/a").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn bad_names_and_addresses_are_refused() {
        let library = Library::open(scratch("bad"));
        for (name, url) in [
            ("", "http://example.invalid/"),
            ("A\nB", "http://example.invalid/"),
            ("A", "file:///etc/passwd"),
            ("A", "example.invalid"),
            ("A", ""),
        ] {
            assert!(matches!(
                library.add_custom(name, url),
                Err(Error::InvalidItem(_))
            ));
        }
        assert!(library.stations().is_empty());
    }

    #[test]
    fn stations_can_be_renamed_and_removed_but_not_invented() {
        let library = Library::open(scratch("edit"));
        library.add(station("rb:1", "One")).unwrap();
        library.update("rb:1", Some("Uno"), None).unwrap();
        let changed = library.find("rb:1").unwrap();
        assert_eq!(changed.name, "Uno");
        assert_eq!(changed.url, "http://example.invalid/rb:1");
        library.remove("rb:1").unwrap();
        assert!(matches!(library.remove("rb:1"), Err(Error::UnknownItem(_))));
        assert!(matches!(
            library.update("rb:1", None, None),
            Err(Error::UnknownItem(_))
        ));
    }

    #[test]
    fn a_played_directory_station_is_remembered_without_joining_the_list() {
        let path = scratch("played");
        let library = Library::open(path.clone());
        library.played(&station("rb:1", "One"));

        let reopened = Library::open(path);
        assert!(reopened.stations().is_empty());
        assert_eq!(reopened.last().as_deref(), Some("rb:1"));
        assert_eq!(reopened.find("rb:1").unwrap().name, "One");
    }

    #[test]
    fn playing_refreshes_an_outdated_address_but_keeps_the_users_name() {
        let library = Library::open(scratch("moved"));
        library.add(station("rb:1", "Mine")).unwrap();
        library.played(&Station {
            url: "http://example.invalid/moved".into(),
            ..station("rb:1", "Directory name")
        });
        let saved = library.find("rb:1").unwrap();
        assert_eq!(saved.url, "http://example.invalid/moved");
        assert_eq!(saved.name, "Mine");
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let path = scratch("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{ nope").unwrap();
        let library = Library::open(path.clone());
        assert!(library.stations().is_empty());
        library.add(station("rb:1", "One")).unwrap();
        assert!(path.with_extension("json.unreadable").exists());
        assert_eq!(Library::open(path).stations().len(), 1);
    }
}
