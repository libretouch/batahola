//! This plugin's own settings: `/etc/batahola/plugins.d/bluetooth.toml`.

use std::path::PathBuf;

use serde::Deserialize;

/// Loaded via [`batahola_plugin::PluginConfig::load_settings`]. A missing
/// file must yield working defaults — see [`Default`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Property key the daemon matches the PipeWire node on.
    ///
    /// The real key PipeWire's bluez5 module sets is not certain across
    /// versions; `api.bluez5.address` is the documented one, but keeping it
    /// configurable means a mismatch on a given system is a config change,
    /// not a rebuild. Confirm on hardware from the daemon's debug-level node
    /// dump (see the PipeWire backend), and fall back to matching
    /// `node.name` against `bluez_input.AA_BB_..a2dp-source` if it never
    /// resolves.
    pub node_match_key: String,

    /// Claim the audio path automatically when a device connects.
    pub auto_activate: bool,

    /// How many paired devices to offer while they are not connected, the
    /// most recently used first. Selecting one connects to it.
    pub recent_devices: usize,

    /// BlueZ's `obexd`, which fetches covers from the phone. Without it there
    /// are none.
    pub obexd: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            node_match_key: "api.bluez5.address".to_owned(),
            auto_activate: true,
            recent_devices: 3,
            obexd: "/usr/libexec/bluetooth/obexd".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_documented_shape() {
        let settings = Settings::default();
        assert_eq!(settings.node_match_key, "api.bluez5.address");
        assert!(settings.auto_activate);
    }

    #[test]
    fn full_file_overrides_every_field() {
        let settings: Settings = toml::from_str(
            r#"
            node_match_key = "node.name"
            auto_activate = false
            recent_devices = 0
            obexd = "/usr/lib/bluetooth/obexd"
            "#,
        )
        .unwrap();
        assert_eq!(settings.node_match_key, "node.name");
        assert!(!settings.auto_activate);
        assert_eq!(settings.recent_devices, 0);
    }

    #[test]
    fn empty_file_yields_defaults() {
        let settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn unknown_key_is_rejected() {
        // Silently ignoring a typo'd key is how an operator ends up not
        // getting the behaviour their config says.
        assert!(toml::from_str::<Settings>("nod_match_key = \"x\"").is_err());
    }

    #[test]
    fn the_shipped_example_config_still_parses() {
        // Keep the operator-facing example aligned with the strict schema:
        // an unknown key would otherwise make the plugin fail at startup.
        let example = include_str!("../../../packaging/examples/bluetooth.toml");
        let settings: Settings = toml::from_str(example).expect("shipped example must parse");

        assert_eq!(settings.node_match_key, "api.bluez5.address");
        assert!(settings.auto_activate);
    }
}
