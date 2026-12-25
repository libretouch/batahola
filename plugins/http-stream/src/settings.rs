//! This plugin's own settings: `/etc/batahola/plugins.d/http_stream.toml`.

use serde::Deserialize;

/// One internet radio station.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationConfig {
    /// Stable id, unique among `stations`. This is what `Source1.Load`
    /// receives as a track id and what `Browse`/`Search` entries carry, so
    /// renaming a station's `id` is a breaking change for anyone who saved
    /// a preset.
    pub id: String,
    /// Shown to the user.
    pub name: String,
    /// The stream to fetch. Any container/codec symphonia can demux and
    /// decode; MP3 and AAC (ADTS or in an MP4/HLS container) cover most
    /// Icecast/Shoutcast stations, which is why this plugin enables those
    /// symphonia features specifically.
    pub url: String,
    /// Free-text genre, shown alongside the name and matched by `Search`.
    #[serde(default)]
    pub genre: Option<String>,
}

/// The network renderer: other devices send what is to be played, over
/// UPnP AV, also known as DLNA. It also plays from media servers.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RendererSettings {
    /// UPnP knows no passwords: whoever is on the local network can play
    /// something and change the volume.
    pub enabled: bool,

    /// What other devices call this one. Empty for the name the system has.
    pub name: String,

    /// Shown to the user in place of the source id.
    pub display_name: String,

    /// TCP port of the device description and control. Fixed because other
    /// devices remember it.
    pub port: u16,
}

impl Default for RendererSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            name: String::new(),
            display_name: "DLNA".to_owned(),
            port: 49494,
        }
    }
}

/// Loaded via [`batahola_plugin::PluginConfig::load_settings`]. A missing
/// file must yield working defaults — see [`Default`]. An empty station list
/// is a valid (if useless) default: this plugin does nothing until an
/// operator lists stations, same as aux needs a jack and Bluetooth needs a
/// phone.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Shown to the user in place of the source id.
    pub display_name: String,

    pub stations: Vec<StationConfig>,

    /// Target latency between the decode thread and the PipeWire callback
    /// pulling from it, in milliseconds. Sizes the bounded channel between
    /// them — see [`crate::ring::capacity`] — so a slow or jittery
    /// network connection has room to catch up before the callback runs dry.
    pub buffer_ms: u32,

    /// Timeout for the initial HTTP connection to a station.
    pub connect_timeout_ms: u64,

    /// Delay before the first reconnect attempt after a station's stream
    /// drops mid-playback, doubling up to `max_reconnect_delay_ms`. Mirrors
    /// `batahola_plugin::PluginConfig::backoff`, which this plugin cannot
    /// reuse directly because it backs off HTTP reconnects rather than
    /// daemon registration.
    pub reconnect_delay_ms: u64,
    pub max_reconnect_delay_ms: u64,

    /// Servers of the station directory, tried in order: the [Radio Browser]
    /// API or anything compatible. The first name resolves to every live
    /// server. An empty list turns the directory off.
    ///
    /// The directory is asked only when someone browses or searches it, or
    /// plays a station of it that is not known here yet.
    ///
    /// [Radio Browser]: https://www.radio-browser.info
    pub directory_servers: Vec<String>,

    /// Sent as the `User-Agent` header. Some Icecast/Shoutcast servers block
    /// or deprioritise requests carrying a generic library default.
    pub user_agent: String,

    pub renderer: RendererSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            display_name: "Internet Radio".to_owned(),
            stations: Vec::new(),
            buffer_ms: 2_000,
            connect_timeout_ms: 5_000,
            reconnect_delay_ms: 500,
            max_reconnect_delay_ms: 30_000,
            directory_servers: vec![
                "https://all.api.radio-browser.info".to_owned(),
                "https://de1.api.radio-browser.info".to_owned(),
            ],
            user_agent: "Batahola/0.1".to_owned(),
            renderer: RendererSettings::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_an_empty_station_list_with_working_timings() {
        let settings = Settings::default();
        assert_eq!(settings.display_name, "Internet Radio");
        assert!(settings.stations.is_empty());
        assert_eq!(settings.buffer_ms, 2_000);
        assert_eq!(settings.reconnect_delay_ms, 500);
        assert_eq!(settings.max_reconnect_delay_ms, 30_000);
    }

    #[test]
    fn empty_file_yields_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn full_file_overrides_every_field() {
        let settings: Settings = toml::from_str(
            r#"
            display_name = "Kitchen Radio"
            buffer_ms = 4000
            connect_timeout_ms = 8000
            reconnect_delay_ms = 250
            max_reconnect_delay_ms = 10000
            user_agent = "MyAppliance/1.0"

            [renderer]
            enabled = false
            name = "Kitchen"
            display_name = "Network"
            port = 50000

            [[stations]]
            id = "radio6"
            name = "Example Radio Six"
            url = "https://stream.example/radio6.mp3"
            genre = "Alternative"

            [[stations]]
            id = "jazzradio"
            name = "Example Jazz Radio"
            url = "https://stream.example/jazzradio.aac"
            "#,
        )
        .unwrap();

        assert_eq!(settings.display_name, "Kitchen Radio");
        assert_eq!(settings.buffer_ms, 4_000);
        assert_eq!(settings.connect_timeout_ms, 8_000);
        assert_eq!(settings.reconnect_delay_ms, 250);
        assert_eq!(settings.max_reconnect_delay_ms, 10_000);
        assert_eq!(settings.user_agent, "MyAppliance/1.0");
        assert!(!settings.renderer.enabled);
        assert_eq!(settings.renderer.name, "Kitchen");
        assert_eq!(settings.renderer.display_name, "Network");
        assert_eq!(settings.renderer.port, 50_000);
        assert_eq!(settings.stations.len(), 2);
        assert_eq!(settings.stations[0].id, "radio6");
        assert_eq!(settings.stations[0].genre.as_deref(), Some("Alternative"));
        assert_eq!(settings.stations[1].genre, None);
    }

    #[test]
    fn unknown_key_is_rejected() {
        assert!(toml::from_str::<Settings>("buffr_ms = 1").is_err());
    }

    #[test]
    fn unknown_key_inside_a_station_is_also_rejected() {
        assert!(
            toml::from_str::<Settings>(
                "[[stations]]\nid = \"x\"\nname = \"X\"\nurl = \"http://x\"\ngenr = \"y\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn the_shipped_example_config_still_parses() {
        let example = include_str!("../../../packaging/examples/http_stream.toml");
        let settings: Settings = toml::from_str(example).expect("shipped example must parse");
        assert!(!settings.stations.is_empty());
    }
}
