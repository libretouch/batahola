//! Choosing which bus to talk on.
//!
//! Every Batahola process needs the same answer to "which bus?", but they do
//! not all arrive at it the same way. The daemon and the plugins are started
//! by systemd units that set [`DEFAULT_BUS_ADDRESS_ENV`] explicitly, so they
//! are told. The CLI is typed at a shell, inherits nothing, and has to work
//! it out.
//!
//! It used to answer "the session bus", unconditionally. On an appliance
//! there is no login session, so every invocation failed with
//!
//! ```text
//! Error: I/O error: No such file or directory (os error 2)
//! ```
//!
//! which names neither a bus nor a socket and reads like a missing binary or
//! a dead daemon. The daemon was on the system bus the whole time.

use zbus::{Connection, connection};

use crate::names::DEFAULT_BUS_ADDRESS_ENV;

/// Connect to the bus the daemon is on.
///
/// `address` is an explicit override — the `--bus` flag, or
/// [`DEFAULT_BUS_ADDRESS_ENV`]. With none given this tries the session bus
/// and falls back to the system bus, in that order: a developer running a
/// daemon in their own session keeps getting their session bus, and an
/// appliance with no session at all reaches the system bus instead of
/// failing.
///
/// The fallback is on the *connection*, not on the address lookup. A session
/// address usually resolves fine on a headless box — `$XDG_RUNTIME_DIR/bus`
/// is a perfectly good path — and only fails when something tries to open
/// it, so deciding any earlier would decide on the wrong evidence.
///
/// # Errors
///
/// Returns the explicit address's error if one was given. Otherwise fails
/// only when *both* buses are unreachable, and reports both reasons —
/// either one alone is misleading, which is the bug this exists to fix.
pub async fn connect(address: Option<&str>) -> zbus::Result<Connection> {
    if let Some(address) = address {
        return connection::Builder::address(address)?.build().await;
    }

    let session = match Connection::session().await {
        Ok(connection) => return Ok(connection),
        Err(error) => error,
    };

    Connection::system().await.map_err(|system| {
        zbus::Error::Failure(format!(
            "no session bus ({session}) and no system bus ({system}); \
             set ${DEFAULT_BUS_ADDRESS_ENV} or pass --bus"
        ))
    })
}
