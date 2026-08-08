//! Stable identifiers used across the IPC boundary.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }
    };
}

string_id! {
    /// Identifies a plugin process, e.g. `bluetooth` or `cast`.
    ///
    /// This is the reverse-DNS leaf used to derive the plugin's D-Bus bus name
    /// (`org.batahola.Plugin.<id>`), so it must be a valid D-Bus name element:
    /// ASCII alphanumerics and underscores, not starting with a digit.
    PluginId
}

string_id! {
    /// Identifies one playable endpoint offered by a plugin.
    ///
    /// A plugin may expose several: the UPnP plugin publishes one source per
    /// discovered media server, and the Bluetooth plugin one per paired device.
    SourceId
}

string_id! {
    /// Identifies a track *within the namespace of its owning source*.
    ///
    /// Opaque to the daemon — a file path, a service URI, or a UPnP object ID.
    TrackId
}

impl PluginId {
    /// Returns `true` if this id is usable as a D-Bus name element.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let mut chars = self.0.chars();
        match chars.next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }

    /// The well-known D-Bus bus name this plugin is expected to own.
    #[must_use]
    pub fn bus_name(&self) -> String {
        format!("org.batahola.Plugin.{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_id_validation() {
        assert!(PluginId::new("bluetooth").is_valid());
        assert!(PluginId::new("source_file").is_valid());
        assert!(!PluginId::new("source-file").is_valid());
        assert!(!PluginId::new("2cast").is_valid());
        assert!(!PluginId::new("").is_valid());
    }

    #[test]
    fn plugin_id_bus_name() {
        assert_eq!(
            PluginId::new("cast").bus_name(),
            "org.batahola.Plugin.cast"
        );
    }
}
