//! Typed client proxy for `org.bluez.MediaPlayer1`.
//!
//! Everything else this plugin reads from BlueZ (`Device1`'s `Address`,
//! `Alias`, `Connected`, ...; `MediaPlayer1`'s `Status` and `Track`) arrives
//! as property maps via `org.freedesktop.DBus.ObjectManager` and
//! `org.freedesktop.DBus.Properties`, both already provided by `zbus::fdo` —
//! see [`crate::handler`]. `MediaPlayer1` is the one interface we actually
//! *call methods on* (`Play`, `Pause`, `Next`, `Previous`), which is what a
//! generic property proxy cannot do, so it gets its own `#[zbus::proxy]`
//! trait. No BlueZ crate is used anywhere in this plugin.
//!
//! There is no `default_path`: a player's path is per-device
//! (`/org/bluez/hci0/dev_AA_.../player0`), discovered at runtime, so every
//! caller builds the proxy explicitly with `MediaPlayer1Proxy::builder`.

use std::collections::HashMap;

use zbus::{OwnedObjectPath, OwnedVariant, Variant};

#[zbus::proxy(interface = "org.bluez.MediaPlayer1", default_service = "org.bluez")]
pub trait MediaPlayer1 {
    fn play(&self) -> zbus::Result<()>;
    fn pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;

    /// Position within the current track, in milliseconds.
    #[zbus(property)]
    fn position(&self) -> zbus::Result<u32>;

    /// Only for a player of LE Audio, and only where `BlueZ` lets one.
    #[zbus(property)]
    fn set_position(&self, position: u32) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
pub trait Device1 {
    /// Returns once connected, or fails after BlueZ has given up.
    fn connect(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
}

/// The A2DP transport whose `Volume` property carries AVRCP absolute volume
/// on BlueZ's human-facing 0..=127 scale.
#[zbus::proxy(interface = "org.bluez.MediaTransport1", default_service = "org.bluez")]
pub trait MediaTransport1 {
    #[zbus(property)]
    fn volume(&self) -> zbus::Result<u16>;

    #[zbus(property)]
    fn set_volume(&self, volume: u16) -> zbus::Result<()>;
}

/// `obexd`'s side, which only knows covers here; see [`crate::covers`].
#[zbus::proxy(
    interface = "org.bluez.obex.Client1",
    default_service = "org.bluez.obex",
    default_path = "/org/bluez/obex"
)]
pub trait ObexClient1 {
    /// The session ends with the connection that asked for it.
    fn create_session(
        &self,
        destination: &str,
        args: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.bluez.obex.Image1",
    default_service = "org.bluez.obex"
)]
pub trait ObexImage1 {
    /// In which sizes and encodings the phone has the picture.
    fn properties(&self, handle: &str) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    fn get(
        &self,
        file: &str,
        handle: &str,
        description: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<(OwnedObjectPath, HashMap<String, OwnedVariant>)>;
    fn get_thumbnail(
        &self,
        file: &str,
        handle: &str,
    ) -> zbus::Result<(OwnedObjectPath, HashMap<String, OwnedVariant>)>;
}

#[zbus::proxy(
    interface = "org.bluez.obex.Transfer1",
    default_service = "org.bluez.obex"
)]
pub trait ObexTransfer1 {
    fn cancel(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn status(&self) -> zbus::Result<String>;
}
