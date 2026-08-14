//! `org.batahola.MockControl1` — the handle a test drives the mock with.
//!
//! Served on the SDK's own connection under a second well-known name, which
//! the shipped bus policy permits because it keeps the `org.batahola.Plugin`
//! prefix. One connection means a test that has reached the plugin has by
//! definition also reached the bus the daemon is on, so there is no second
//! address to configure.
//!
//! Everything here is phrased as something a *source* does, not something the
//! daemon does: `StartStreaming` is a phone pressing play, `ReportStatus` is
//! AVRCP saying it did. Driving the daemon directly is `Control1`'s job and a
//! test should use that instead.

use std::sync::Arc;

use batahola_core::{PlaybackStatus, TrackMetadata};
use zbus::interface;

use crate::handler::Shared;

pub const CONTROL_PATH: &str = "/org/batahola/Plugin/mock/Control";

/// Well-known name for the control interface of the mock with this id.
///
/// Suffixed with the source id so several mocks can run at once — which is
/// the only way to test arbitration between two sources.
#[must_use]
pub fn control_bus_name(source_id: &str) -> String {
    let sanitised: String = source_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("org.batahola.Plugin.mock.{sanitised}")
}

pub struct MockControl {
    shared: Arc<Shared>,
}

impl MockControl {
    #[must_use]
    pub const fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }
}

#[interface(name = "org.batahola.MockControl1")]
impl MockControl {
    /// Claim the audio path, as a phone starting to stream does.
    ///
    /// Returns whether the daemon granted it, so a test can assert on the
    /// arbitration policy refusing.
    async fn start_streaming(&self) -> bool {
        let source = self.shared.source();
        let Some(context) = self.shared.context().await else {
            tracing::warn!("not registered with the daemon yet");
            return false;
        };
        match context.request_activation(&source).await {
            Ok(granted) => granted,
            Err(err) => {
                tracing::warn!(%err, "request_activation failed");
                false
            }
        }
    }

    /// Go quiet without giving up the path, as a paused phone does.
    ///
    /// Deliberately not a deactivation: the daemon owns arbitration, and a
    /// source that unilaterally dropped the path would be testing something
    /// no real source does.
    async fn stop_streaming(&self) {
        self.shared.set_playing(false).await;
    }

    async fn resume_streaming(&self) {
        self.shared.set_playing(true).await;
    }

    /// Push a transport state, as a `REMOTE_DRIVEN` source does.
    ///
    /// `status`: 0 stopped, 1 playing, 2 paused, 3 buffering.
    async fn report_status(&self, status: u8) -> bool {
        let source = self.shared.source();
        let status = match status {
            1 => PlaybackStatus::Playing,
            2 => PlaybackStatus::Paused,
            3 => PlaybackStatus::Buffering,
            _ => PlaybackStatus::Stopped,
        };
        let Some(context) = self.shared.context().await else {
            return false;
        };
        context.report_status(&source, status).await.is_ok()
    }

    async fn report_metadata(&self, title: &str, artist: &str) -> bool {
        let source = self.shared.source();
        let metadata = TrackMetadata {
            title: (!title.is_empty()).then(|| title.to_owned()),
            artist: (!artist.is_empty()).then(|| artist.to_owned()),
            ..TrackMetadata::default()
        };
        let Some(context) = self.shared.context().await else {
            return false;
        };
        context.report_metadata(&source, &metadata).await.is_ok()
    }

    /// Report a level the source changed itself, as Bluetooth absolute
    /// volume does. Only meaningful with `own_volume` configured.
    async fn report_volume(&self, volume: f64) -> bool {
        let source = self.shared.source();
        let Some(context) = self.shared.context().await else {
            return false;
        };
        context.report_volume(&source, volume).await.is_ok()
    }

    /// Every call the daemon has made into this plugin, oldest first.
    async fn calls(&self) -> Vec<String> {
        self.shared.journal.lock().await.calls()
    }

    /// Drop the recorded calls, so a test can assert on one phase only.
    async fn clear_calls(&self) {
        self.shared.journal.lock().await.clear();
    }

    /// Whether `expected` appears as a contiguous run in the journal.
    async fn expect_sequence(&self, expected: Vec<String>) -> bool {
        self.shared
            .journal
            .lock()
            .await
            .contains_sequence(&expected)
    }

    /// Whether the daemon currently has this source activated.
    #[zbus(property)]
    async fn activated(&self) -> bool {
        *self.shared.activated.lock().await
    }

    /// Whether the node is emitting the tone rather than silence.
    #[zbus(property)]
    async fn streaming(&self) -> bool {
        let node = self.shared.node.lock().await;
        node.as_ref().is_some_and(crate::node::ToneNode::is_playing)
    }

    #[zbus(property)]
    async fn source_id(&self) -> String {
        self.shared.settings.source_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_control_name_keeps_the_policy_permitted_prefix() {
        // The shipped bus policy allows a plugin to own `org.batahola.Plugin`
        // and below, and nothing else.
        assert!(control_bus_name("mock").starts_with("org.batahola.Plugin."));
    }

    #[test]
    fn ids_that_are_not_valid_name_elements_are_sanitised() {
        // Source ids are opaque strings and may hold characters D-Bus does
        // not accept in a name element; owning the name must not fail because
        // a test named its mock after a phone.
        assert_eq!(
            control_bus_name("Bernhard's Phone"),
            "org.batahola.Plugin.mock.Bernhard_s_Phone"
        );
    }

    #[test]
    fn distinct_ids_get_distinct_names() {
        assert_ne!(control_bus_name("a"), control_bus_name("b"));
    }
}
