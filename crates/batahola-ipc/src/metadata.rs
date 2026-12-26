//! Track metadata as a D-Bus `a{sv}` map.
//!
//! Optional fields are expressed by presence rather than by a sum type, which
//! is what D-Bus can actually carry. Key names follow the MPRIS/xesam
//! vocabulary so that exposing an `org.mpris.MediaPlayer2` interface later is
//! a rename-free adaptation.
//!
//! Decoding is deliberately lenient: an unknown key is ignored and a key with
//! the wrong type is dropped rather than failing the whole message. A plugin
//! that mislabels its album art should not prevent the title from displaying.

use std::collections::HashMap;

use batahola_core::{SourceId, TrackId, TrackMetadata};
use zbus::{OwnedVariant, Variant};

pub const KEY_TRACK_ID: &str = "mpris:trackid";
pub const KEY_LENGTH: &str = "mpris:length";
pub const KEY_ART_URL: &str = "mpris:artUrl";
pub const KEY_TITLE: &str = "xesam:title";
pub const KEY_ARTIST: &str = "xesam:artist";
pub const KEY_ALBUM: &str = "xesam:album";
pub const KEY_ALBUM_ARTIST: &str = "xesam:albumArtist";
pub const KEY_TRACK_NUMBER: &str = "xesam:trackNumber";
pub const KEY_DISC_NUMBER: &str = "xesam:discNumber";
pub const KEY_GENRE: &str = "xesam:genre";
pub const KEY_YEAR: &str = "xesam:contentCreated";
/// Batahola extension: which source produced this item.
pub const KEY_SOURCE_ID: &str = "batahola:sourceId";
/// Batahola extension: the path to pass back to `Browse` to descend into this
/// entry. Present only on containers, and only in browse or search results.
pub const KEY_CONTAINER_PATH: &str = "batahola:containerPath";

/// Batahola extension: the radio station; see `TrackMetadata::station`.
pub const KEY_STATION: &str = "batahola:station";
pub const KEY_COMMENT: &str = "xesam:comment";
pub const KEY_URL: &str = "xesam:url";
/// Batahola extension: present and true on browse entries the user may
/// change; see `TrackMetadata::writable`.
pub const KEY_WRITABLE: &str = "batahola:writable";

/// A decoded metadata map.
pub type MetadataMap = HashMap<String, OwnedVariant>;

fn put(map: &mut MetadataMap, key: &str, value: Variant<'_>) {
    if let Ok(owned) = OwnedVariant::try_from(value) {
        map.insert(key.to_owned(), owned);
    }
}

/// Whether this build passes on the addresses of covers and station logos.
pub const ARTWORK: bool = cfg!(feature = "artwork");

fn put_str(map: &mut MetadataMap, key: &str, value: Option<&String>) {
    if let Some(text) = value.filter(|s| !s.is_empty()) {
        put(map, key, Variant::from(text.as_str()));
    }
}

fn put_u32(map: &mut MetadataMap, key: &str, value: Option<u32>) {
    if let Some(number) = value {
        put(map, key, Variant::from(number));
    }
}

/// Encode metadata for transmission.
#[must_use]
pub fn encode(meta: &TrackMetadata) -> MetadataMap {
    let mut map = MetadataMap::new();

    put_str(&mut map, KEY_TITLE, meta.title.as_ref());
    put_str(&mut map, KEY_ARTIST, meta.artist.as_ref());
    put_str(&mut map, KEY_ALBUM, meta.album.as_ref());
    put_str(&mut map, KEY_ALBUM_ARTIST, meta.album_artist.as_ref());
    put_str(&mut map, KEY_GENRE, meta.genre.as_ref());
    put_str(
        &mut map,
        KEY_ART_URL,
        meta.artwork_uri.as_ref().filter(|_| ARTWORK),
    );
    put_str(&mut map, KEY_CONTAINER_PATH, meta.container_path.as_ref());
    put_str(&mut map, KEY_STATION, meta.station.as_ref());
    put_str(&mut map, KEY_COMMENT, meta.comment.as_ref());
    put_str(&mut map, KEY_URL, meta.url.as_ref());
    if meta.writable {
        put(&mut map, KEY_WRITABLE, Variant::from(true));
    }
    put_u32(&mut map, KEY_TRACK_NUMBER, meta.track_number);
    put_u32(&mut map, KEY_DISC_NUMBER, meta.disc_number);
    put_u32(&mut map, KEY_YEAR, meta.year);

    if let Some(id) = &meta.id {
        put(&mut map, KEY_TRACK_ID, Variant::from(id.as_str()));
    }
    if let Some(source) = &meta.source {
        put(&mut map, KEY_SOURCE_ID, Variant::from(source.as_str()));
    }
    if let Some(duration) = meta.duration {
        // MPRIS expresses length in microseconds.
        let micros = i64::try_from(duration.as_micros()).unwrap_or(i64::MAX);
        put(&mut map, KEY_LENGTH, Variant::from(micros));
    }

    map
}

fn get_string(map: &MetadataMap, key: &str) -> Option<String> {
    let value = map.get(key)?;
    String::try_from(value.try_clone().ok()?)
        .ok()
        .filter(|s| !s.is_empty())
}

fn get_u32(map: &MetadataMap, key: &str) -> Option<u32> {
    let value = map.get(key)?.try_clone().ok()?;
    u32::try_from(value).ok()
}

/// Decode metadata received over the bus.
///
/// Never fails; malformed entries are skipped.
#[must_use]
pub fn decode(map: &MetadataMap) -> TrackMetadata {
    let duration = map
        .get(KEY_LENGTH)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| i64::try_from(v).ok())
        .filter(|micros| *micros > 0)
        .map(|micros| std::time::Duration::from_micros(micros.unsigned_abs()));

    TrackMetadata {
        source: get_string(map, KEY_SOURCE_ID).map(SourceId::new),
        id: get_string(map, KEY_TRACK_ID).map(TrackId::new),
        title: get_string(map, KEY_TITLE),
        artist: get_string(map, KEY_ARTIST),
        album: get_string(map, KEY_ALBUM),
        album_artist: get_string(map, KEY_ALBUM_ARTIST),
        track_number: get_u32(map, KEY_TRACK_NUMBER),
        disc_number: get_u32(map, KEY_DISC_NUMBER),
        year: get_u32(map, KEY_YEAR),
        genre: get_string(map, KEY_GENRE),
        duration,
        artwork_uri: get_string(map, KEY_ART_URL).filter(|_| ARTWORK),
        container_path: get_string(map, KEY_CONTAINER_PATH),
        station: get_string(map, KEY_STATION),
        comment: get_string(map, KEY_COMMENT),
        url: get_string(map, KEY_URL),
        writable: map
            .get(KEY_WRITABLE)
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| bool::try_from(value).ok())
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn full_metadata_survives_a_round_trip() {
        let original = TrackMetadata {
            source: Some(SourceId::new("files")),
            id: Some(TrackId::new("/music/cohen/suzanne.flac")),
            title: Some("Suzanne".into()),
            artist: Some("Leonard Cohen".into()),
            album: Some("Songs of Leonard Cohen".into()),
            album_artist: Some("Leonard Cohen".into()),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(1967),
            genre: Some("Folk".into()),
            duration: Some(Duration::from_millis(218_500)),
            artwork_uri: ARTWORK.then(|| "http://localhost:8080/art/1".into()),
            container_path: None,
            station: Some("Radio".into()),
            comment: Some("Remastered".into()),
            url: Some("file:///music/cohen/suzanne.flac".into()),
            writable: true,
        };

        assert_eq!(decode(&encode(&original)), original);
    }

    #[test]
    fn a_container_survives_a_round_trip_and_a_plain_item_carries_no_path() {
        let container = TrackMetadata {
            title: Some("Rock".into()),
            container_path: Some("/genres/rock".into()),
            ..TrackMetadata::default()
        };
        let map = encode(&container);
        assert!(map.contains_key(KEY_CONTAINER_PATH));
        assert_eq!(decode(&map), container);
        assert!(decode(&map).is_container());

        let station = TrackMetadata {
            title: Some("Example Radio Six".into()),
            id: Some(TrackId::new("http://stream.example/6")),
            ..TrackMetadata::default()
        };
        let map = encode(&station);
        assert!(!map.contains_key(KEY_CONTAINER_PATH));
        assert!(!decode(&map).is_container());
    }

    #[test]
    fn covers_pass_only_with_the_feature() {
        let track = TrackMetadata {
            artwork_uri: Some("http://a/cover.jpg".into()),
            ..TrackMetadata::default()
        };
        assert_eq!(encode(&track).contains_key(KEY_ART_URL), ARTWORK);

        // A plugin that was built with it, and a daemon without.
        let mut map = MetadataMap::new();
        put(&mut map, KEY_ART_URL, Variant::from("http://a/cover.jpg"));
        assert_eq!(decode(&map).artwork_uri.is_some(), ARTWORK);
    }

    #[test]
    fn empty_metadata_encodes_to_an_empty_map() {
        let map = encode(&TrackMetadata::default());
        assert!(map.is_empty());
        assert_eq!(decode(&map), TrackMetadata::default());
    }

    #[test]
    fn empty_strings_are_omitted_rather_than_sent_blank() {
        let meta = TrackMetadata {
            title: Some(String::new()),
            artist: Some("Someone".into()),
            ..TrackMetadata::default()
        };
        let map = encode(&meta);
        assert!(!map.contains_key(KEY_TITLE));
        assert_eq!(decode(&map).title, None);
        assert_eq!(decode(&map).artist.as_deref(), Some("Someone"));
    }

    #[test]
    fn live_stream_has_no_length_key() {
        let radio = TrackMetadata {
            title: Some("Example Radio Six".into()),
            duration: None,
            ..TrackMetadata::default()
        };
        let map = encode(&radio);
        assert!(!map.contains_key(KEY_LENGTH));
        assert!(decode(&map).is_live());
    }

    #[test]
    fn wrongly_typed_and_unknown_entries_are_skipped() {
        let mut map = encode(&TrackMetadata {
            artist: Some("Leonard Cohen".into()),
            ..TrackMetadata::default()
        });
        // Title as an integer, and a key this build has never heard of.
        map.insert(
            KEY_TITLE.into(),
            OwnedVariant::try_from(Variant::from(42u32)).unwrap(),
        );
        map.insert(
            "xesam:futureField".into(),
            OwnedVariant::try_from(Variant::from(true)).unwrap(),
        );

        let decoded = decode(&map);
        assert_eq!(
            decoded.title, None,
            "a mistyped title must not kill the message"
        );
        assert_eq!(decoded.artist.as_deref(), Some("Leonard Cohen"));
    }

    #[test]
    fn nonpositive_length_is_treated_as_absent() {
        let mut map = MetadataMap::new();
        map.insert(
            KEY_LENGTH.into(),
            OwnedVariant::try_from(Variant::from(0i64)).unwrap(),
        );
        assert_eq!(decode(&map).duration, None);
    }
}
