//! Plugin startup configuration.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use batahola_core::{PluginId, capability::PluginRole};
use serde::de::DeserializeOwned;

/// Where a plugin's own settings live: `<dir>/<plugin-id>.toml`.
///
/// Kept separate from the daemon's config so a plugin can define whatever
/// settings it likes without the daemon needing to know their schema. This is
/// what lets a third-party plugin be configurable without any change to
/// Batahola itself.
pub const DEFAULT_PLUGIN_CONFIG_DIR: &str = "/etc/batahola/plugins.d";

/// How a plugin identifies itself and behaves on the bus.
#[derive(Debug, Clone)]
pub struct PluginConfig {
    pub id: PluginId,
    pub role: PluginRole,

    /// Bus address, or `None` to read [`batahola_ipc::DEFAULT_BUS_ADDRESS_ENV`]
    /// and fall back to the session bus.
    pub bus_address: Option<String>,

    /// Delay before the first reconnection attempt after losing the daemon.
    ///
    /// Backs off exponentially up to [`Self::max_reconnect_delay`]. A plugin
    /// outliving a daemon restart is the normal case on an appliance, so this
    /// is a supported path rather than an error.
    pub reconnect_delay: Duration,
    pub max_reconnect_delay: Duration,

    /// Directory holding this plugin's settings file. `None` uses
    /// [`DEFAULT_PLUGIN_CONFIG_DIR`].
    pub settings_dir: Option<PathBuf>,
}

/// Failure to load a plugin's own settings.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("reading {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("parsing {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

impl PluginConfig {
    /// A source-only plugin with default reconnection behaviour.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: PluginId::new(id),
            role: PluginRole::SOURCE,
            bus_address: None,
            reconnect_delay: Duration::from_millis(500),
            max_reconnect_delay: Duration::from_secs(30),
            settings_dir: None,
        }
    }

    #[must_use]
    pub fn with_role(mut self, role: PluginRole) -> Self {
        self.role = role;
        self
    }

    #[must_use]
    pub fn with_bus_address(mut self, address: impl Into<String>) -> Self {
        self.bus_address = Some(address.into());
        self
    }

    /// Validate the id before it is used to claim a bus name.
    pub fn validate(&self) -> batahola_core::Result<()> {
        if self.id.is_valid() {
            Ok(())
        } else {
            Err(batahola_core::Error::InvalidPluginId(self.id.clone()))
        }
    }

    /// Path to this plugin's own settings file.
    #[must_use]
    pub fn settings_path(&self) -> PathBuf {
        self.settings_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PLUGIN_CONFIG_DIR))
            .join(format!("{}.toml", self.id))
    }

    /// Override where settings are read from. Mostly for tests.
    #[must_use]
    pub fn with_settings_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.settings_dir = Some(dir.into());
        self
    }

    /// Load this plugin's settings, or `T::default()` if the file is absent.
    ///
    /// A missing file is normal — a plugin should work out of the box. A
    /// malformed one is an error, because starting with silently-defaulted
    /// settings is how a device ends up not doing what its config says.
    pub fn load_settings<T>(&self) -> Result<T, SettingsError>
    where
        T: DeserializeOwned + Default,
    {
        Self::load_settings_from(&self.settings_path())
    }

    /// Load settings from an explicit path.
    pub fn load_settings_from<T>(path: &Path) -> Result<T, SettingsError>
    where
        T: DeserializeOwned + Default,
    {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|source| SettingsError::Parse {
                path: path.to_path_buf(),
                source,
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(source) => Err(SettingsError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Backoff delay for attempt `attempt`, counting from zero.
    #[must_use]
    pub fn backoff(&self, attempt: u32) -> Duration {
        let scaled = self
            .reconnect_delay
            .saturating_mul(1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX));
        scaled.min(self.max_reconnect_delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_role_is_source_only() {
        let config = PluginConfig::new("files");
        assert_eq!(config.role, PluginRole::SOURCE);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn a_hyphenated_id_is_rejected_before_it_reaches_the_bus() {
        // `org.batahola.Plugin.source-file` is not a legal D-Bus name.
        assert!(PluginConfig::new("source-file").validate().is_err());
    }

    #[test]
    fn backoff_doubles_then_saturates() {
        let config = PluginConfig::new("files");
        assert_eq!(config.backoff(0), Duration::from_millis(500));
        assert_eq!(config.backoff(1), Duration::from_secs(1));
        assert_eq!(config.backoff(2), Duration::from_secs(2));
        assert_eq!(config.backoff(60), config.max_reconnect_delay);
    }

    #[test]
    fn a_dual_role_plugin_declares_both() {
        let config =
            PluginConfig::new("bluetooth").with_role(PluginRole::SOURCE | PluginRole::CONTROL);
        assert!(config.role.contains(PluginRole::CONTROL));
    }

    // --- plugin-owned settings ---

    #[derive(Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Settings {
        threshold: i32,
        name: String,
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "batahola-plugin-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_live_beside_the_plugin_id() {
        let config = PluginConfig::new("acme_radio").with_settings_dir("/etc/batahola/plugins.d");
        assert_eq!(
            config.settings_path(),
            Path::new("/etc/batahola/plugins.d/acme_radio.toml")
        );
    }

    #[test]
    fn a_third_party_plugin_defines_settings_the_daemon_never_sees() {
        let dir = TempDir::new("settings");
        std::fs::write(
            dir.0.join("acme_radio.toml"),
            "threshold = -42\nname = \"kitchen\"\n",
        )
        .unwrap();

        let config = PluginConfig::new("acme_radio").with_settings_dir(&dir.0);
        let settings: Settings = config.load_settings().unwrap();

        assert_eq!(
            settings,
            Settings {
                threshold: -42,
                name: "kitchen".into()
            }
        );
    }

    #[test]
    fn a_missing_settings_file_yields_defaults() {
        let dir = TempDir::new("nosettings");
        let config = PluginConfig::new("acme_radio").with_settings_dir(&dir.0);
        assert_eq!(
            config.load_settings::<Settings>().unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn a_malformed_settings_file_names_itself_in_the_error() {
        let dir = TempDir::new("badsettings");
        std::fs::write(dir.0.join("acme_radio.toml"), "threshold = [[[").unwrap();

        let config = PluginConfig::new("acme_radio").with_settings_dir(&dir.0);
        let err = config.load_settings::<Settings>().unwrap_err();

        assert!(
            err.to_string().contains("acme_radio.toml"),
            "the operator must be told which file: {err}"
        );
    }
}
