//! Well-known D-Bus names, paths, and interfaces.

/// Bus name owned by the daemon.
pub const DAEMON_BUS_NAME: &str = "org.batahola.Daemon";

/// Object the daemon exports both its interfaces on.
pub const DAEMON_OBJECT_PATH: &str = "/org/batahola/Daemon";

/// Object every plugin exports its interfaces on.
///
/// Plugins differ by bus name (`org.batahola.Plugin.<id>`, see
/// [`batahola_core::PluginId::bus_name`]), not by path, so the daemon can
/// address any plugin knowing only its id.
pub const PLUGIN_OBJECT_PATH: &str = "/org/batahola/Plugin";

/// Registration and lifecycle, called by plugins.
pub const DAEMON_INTERFACE: &str = "org.batahola.Daemon1";

/// Transport control, called by control surfaces.
pub const CONTROL_INTERFACE: &str = "org.batahola.Control1";

/// Playback control, exported by source plugins and called by the daemon.
pub const SOURCE_INTERFACE: &str = "org.batahola.Source1";

/// Environment variable naming the bus to connect to.
///
/// Set this to a private `unix:path=` address to isolate Batahola from the
/// user session bus, which is the intended deployment on an appliance where
/// there is no login session at all.
pub const DEFAULT_BUS_ADDRESS_ENV: &str = "BATAHOLA_BUS_ADDRESS";
