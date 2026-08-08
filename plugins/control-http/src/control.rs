//! The seam between the HTTP handlers and the daemon.
//!
//! Handlers depend only on this trait, never on `zbus` or `batahola_ipc`
//! directly, so they can be exercised in tests against an in-memory fake
//! without a bus. [`crate::link::DaemonLink`] is the real implementation.

use batahola_core::TrackMetadata;
use batahola_ipc::SourceDescriptor;

use crate::error::ApiError;

/// Everything an HTTP handler needs from the daemon's `Control1` interface.
///
/// Every method already returns [`ApiError`] rather than `zbus::Error`:
/// [`ApiError::NoConnection`] when the link is down, [`ApiError::Bus`] when a
/// call reached the bus but failed. That reduction happens once, in the real
/// implementation, so handlers never see a raw bus error.
#[async_trait::async_trait]
pub trait Control: Send + Sync {
    async fn status(&self) -> Result<u8, ApiError>;
    async fn active_source(&self) -> Result<String, ApiError>;
    async fn metadata(&self) -> Result<TrackMetadata, ApiError>;
    async fn volume(&self) -> Result<f64, ApiError>;
    async fn muted(&self) -> Result<bool, ApiError>;
    async fn list_sources(&self) -> Result<Vec<SourceDescriptor>, ApiError>;

    /// The caller (an HTTP handler) is responsible for turning an unknown id
    /// into [`ApiError::UnknownSource`] *before* calling this — see
    /// `handlers::activate_handler` — because this trait has no way to tell
    /// "the daemon rejected it" apart from any other bus failure.
    async fn activate_source(&self, id: &str) -> Result<(), ApiError>;

    /// Activate a source and load a specific item within it — how a browsed
    /// station or a preset is played.
    async fn activate_source_item(&self, id: &str, item_id: &str) -> Result<(), ApiError>;

    /// List a container within a source's catalogue; empty `path` is the root.
    ///
    /// Names the source rather than acting on the active one, so a station can
    /// be chosen without interrupting whatever is currently playing.
    async fn browse(&self, id: &str, path: &str) -> Result<Vec<TrackMetadata>, ApiError>;

    async fn search(
        &self,
        id: &str,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>, ApiError>;

    async fn play(&self) -> Result<(), ApiError>;
    async fn pause(&self) -> Result<(), ApiError>;
    async fn stop(&self) -> Result<(), ApiError>;
    async fn next(&self) -> Result<(), ApiError>;
    async fn previous(&self) -> Result<(), ApiError>;

    async fn set_volume(&self, volume: f64) -> Result<(), ApiError>;
    async fn set_muted(&self, muted: bool) -> Result<(), ApiError>;
}
