//! The real [`Control`] implementation: a `ControlProxy` that comes and goes
//! as the daemon does.
//!
//! The daemon may not be up when this process starts, and may restart under
//! it later — this is a control surface for an appliance, and dying because
//! the thing it controls blinked is worse than useless. So there is no
//! "connect or fail" step in startup: [`DaemonLink::spawn`] starts a
//! background task that holds the only opinion about whether the daemon is
//! reachable, and every request just reads that opinion.

use std::{sync::Arc, time::Duration};

use batahola_core::TrackMetadata;
use batahola_ipc::{DEFAULT_BUS_ADDRESS_ENV, SourceDescriptor, metadata, proxy::ControlProxy};
use tokio::sync::RwLock;
use zbus::Connection;

use crate::{control::Control, error::ApiError};

/// How often a connected link re-checks that the daemon is still there.
///
/// This doubles as the mechanism for *noticing* a daemon restart — there is
/// no `NameOwnerChanged` watcher, just a cheap property read on a timer.
const PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// First retry delay after a failed connection attempt.
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);

/// Ceiling on the retry delay, so a long outage still retries every 30s
/// rather than trailing off to nothing.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Exponential backoff for connection attempt `attempt`, counting from zero.
fn backoff(attempt: u32) -> Duration {
    INITIAL_BACKOFF
        .saturating_mul(1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX))
        .min(MAX_BACKOFF)
}

/// A `ControlProxy` that reconnects itself in the background.
#[derive(Debug, Clone)]
pub struct DaemonLink {
    current: Arc<RwLock<Option<ControlProxy<'static>>>>,
}

impl DaemonLink {
    /// Start the background connection loop and return a handle to it.
    ///
    /// `bus_address` mirrors `batahola-cli`: an explicit address if given,
    /// else `$BATAHOLA_BUS_ADDRESS`, else the session bus.
    #[must_use]
    pub fn spawn(bus_address: Option<String>) -> Self {
        let current = Arc::new(RwLock::new(None));
        tokio::spawn(reconnect_loop(Arc::clone(&current), bus_address));
        Self { current }
    }

    async fn proxy(&self) -> Result<ControlProxy<'static>, ApiError> {
        self.current
            .read()
            .await
            .clone()
            .ok_or(ApiError::NoConnection)
    }
}

// Takes `err` by value even though it only borrows to format it, because
// every call site below uses it as `.map_err(bus_err)`, which needs a
// `FnOnce(zbus::Error) -> ApiError`.
#[allow(clippy::needless_pass_by_value)]
fn bus_err(err: zbus::Error) -> ApiError {
    ApiError::Bus(err.to_string())
}

/// Open the configured bus and confirm the daemon actually answers.
///
/// Reaching the bus is not the same as reaching the daemon: the bus daemon
/// itself (`dbus-broker`/`dbus-daemon`) is normally up well before and after
/// `org.batahola.Daemon`'s owner is. A probe call is what tells the two
/// apart.
async fn connect(bus_address: Option<&str>) -> zbus::Result<ControlProxy<'static>> {
    let address = bus_address
        .map(str::to_owned)
        .or_else(|| std::env::var(DEFAULT_BUS_ADDRESS_ENV).ok());

    let connection = match address {
        Some(address) => {
            zbus::connection::Builder::address(address.as_str())?
                .build()
                .await?
        }
        None => Connection::session().await?,
    };

    let proxy = ControlProxy::new(&connection).await?;
    proxy.status().await?; // probe: fails with NameHasNoOwner if the daemon isn't up
    Ok(proxy)
}

/// Own the shared `current` slot for the lifetime of the process: connect,
/// serve while reachable, notice loss, reconnect.
async fn reconnect_loop(
    current: Arc<RwLock<Option<ControlProxy<'static>>>>,
    bus_address: Option<String>,
) {
    let mut attempt = 0u32;
    loop {
        match connect(bus_address.as_deref()).await {
            Ok(proxy) => {
                tracing::info!("connected to daemon control interface");
                attempt = 0;
                *current.write().await = Some(proxy.clone());
                hold_while_reachable(&proxy).await;
                *current.write().await = None;
                tracing::warn!("lost the daemon connection; will retry");
            }
            Err(err) => {
                let delay = backoff(attempt);
                tracing::warn!(%err, ?delay, attempt, "cannot reach the daemon, retrying");
                tokio::time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// Poll the daemon until it stops answering.
async fn hold_while_reachable(proxy: &ControlProxy<'static>) {
    loop {
        tokio::time::sleep(PROBE_INTERVAL).await;
        if proxy.status().await.is_err() {
            return;
        }
    }
}

#[async_trait::async_trait]
impl Control for DaemonLink {
    async fn status(&self) -> Result<u8, ApiError> {
        self.proxy().await?.status().await.map_err(bus_err)
    }

    async fn active_source(&self) -> Result<String, ApiError> {
        self.proxy().await?.active_source().await.map_err(bus_err)
    }

    async fn metadata(&self) -> Result<TrackMetadata, ApiError> {
        let map = self.proxy().await?.metadata().await.map_err(bus_err)?;
        Ok(metadata::decode(&map))
    }

    async fn volume(&self) -> Result<f64, ApiError> {
        self.proxy().await?.volume().await.map_err(bus_err)
    }

    async fn muted(&self) -> Result<bool, ApiError> {
        self.proxy().await?.muted().await.map_err(bus_err)
    }

    async fn list_sources(&self) -> Result<Vec<SourceDescriptor>, ApiError> {
        self.proxy().await?.list_sources().await.map_err(bus_err)
    }

    async fn activate_source(&self, id: &str) -> Result<(), ApiError> {
        self.proxy()
            .await?
            .activate_source(id)
            .await
            .map_err(bus_err)
    }

    async fn activate_source_item(&self, id: &str, item_id: &str) -> Result<(), ApiError> {
        self.proxy()
            .await?
            .activate_source_item(id, item_id)
            .await
            .map_err(bus_err)
    }

    async fn browse(&self, id: &str, path: &str) -> Result<Vec<TrackMetadata>, ApiError> {
        let items = self
            .proxy()
            .await?
            .browse(id, path)
            .await
            .map_err(bus_err)?;
        Ok(items.iter().map(metadata::decode).collect())
    }

    async fn search(
        &self,
        id: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, ApiError> {
        let items = self
            .proxy()
            .await?
            .search(id, query, limit)
            .await
            .map_err(bus_err)?;
        Ok(items.iter().map(metadata::decode).collect())
    }

    async fn play(&self) -> Result<(), ApiError> {
        self.proxy().await?.play().await.map_err(bus_err)
    }

    async fn pause(&self) -> Result<(), ApiError> {
        self.proxy().await?.pause().await.map_err(bus_err)
    }

    async fn stop(&self) -> Result<(), ApiError> {
        self.proxy().await?.stop().await.map_err(bus_err)
    }

    async fn next(&self) -> Result<(), ApiError> {
        self.proxy().await?.next().await.map_err(bus_err)
    }

    async fn previous(&self) -> Result<(), ApiError> {
        self.proxy().await?.previous().await.map_err(bus_err)
    }

    async fn set_volume(&self, volume: f64) -> Result<(), ApiError> {
        self.proxy()
            .await?
            .set_volume(volume)
            .await
            .map_err(bus_err)
    }

    async fn set_muted(&self, muted: bool) -> Result<(), ApiError> {
        self.proxy().await?.set_muted(muted).await.map_err(bus_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_then_saturates_at_the_ceiling() {
        assert_eq!(backoff(0), INITIAL_BACKOFF);
        assert_eq!(backoff(1), Duration::from_millis(500));
        assert_eq!(backoff(2), Duration::from_secs(1));
        assert_eq!(backoff(60), MAX_BACKOFF);
    }

    #[tokio::test]
    async fn a_link_with_nothing_connected_yet_reports_no_connection() {
        // Exercises the shared-state path without spawning the reconnect
        // loop or touching a bus.
        let link = DaemonLink {
            current: Arc::new(RwLock::new(None)),
        };
        assert_eq!(link.status().await, Err(ApiError::NoConnection));
    }
}
