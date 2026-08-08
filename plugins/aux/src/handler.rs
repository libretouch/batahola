//! [`SourceHandler`] implementation for the `aux` line-in source.
//!
//! This plugin carries no audio of its own: the ALSA capture device is
//! already a PipeWire node published by the session manager, and the daemon
//! links it once it knows which node that is. `activate` therefore does
//! nothing but (re)announce the match; there is no backend to press play on.

use std::sync::OnceLock;

use async_trait::async_trait;
use batahola_core::{ActivationCause, Result, SourceId};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};

use crate::{descriptor, settings::Settings};

#[cfg(feature = "signal-gate")]
use std::sync::Arc;

#[cfg(feature = "signal-gate")]
use batahola_plugin::SignalGate;
#[cfg(feature = "signal-gate")]
use tokio::sync::Mutex as AsyncMutex;

/// Behaviour of the single `aux` source.
#[derive(Debug)]
pub struct AuxHandler {
    settings: Settings,

    /// Set once in [`SourceHandler::started`]. Everything this plugin
    /// volunteers on its own schedule — the startup announcement, and (with
    /// `signal-gate`) the level-metering task — reads it from here rather
    /// than the SDK opening a second bus connection; see
    /// `docs/plans/README.md`'s note on `SourceHandler::started`.
    ctx: OnceLock<PluginContext>,

    /// Turns capture-level measurements into activate/release events.
    /// `Arc`-wrapped so the metering task spawned from `started` can share it
    /// with `deactivate` without needing a clone of the whole handler.
    /// Absent without `signal-gate`: there is nothing to gate if nothing
    /// meters the input.
    #[cfg(feature = "signal-gate")]
    gate: Arc<AsyncMutex<SignalGate>>,
}

impl AuxHandler {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        #[cfg(feature = "signal-gate")]
        let gate = Arc::new(AsyncMutex::new(SignalGate::new(settings.signal_gate)));

        Self {
            settings,
            ctx: OnceLock::new(),
            #[cfg(feature = "signal-gate")]
            gate,
        }
    }

    /// The context handed back after registration, if [`SourceHandler::started`]
    /// has run yet. `None` briefly at process start, and permanently in any
    /// test that never calls it.
    #[must_use]
    pub fn context(&self) -> Option<&PluginContext> {
        self.ctx.get()
    }

    /// Start metering the capture node and feeding [`SignalGate`] from it, if
    /// `settings.signal_gate.enabled`. Spawns onto the current Tokio runtime;
    /// must be called from within one (it is, from
    /// [`SourceHandler::started`]).
    #[cfg(feature = "signal-gate")]
    fn start_signal_gate(&self, context: &PluginContext) {
        if !self.settings.signal_gate.enabled {
            return;
        }

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // The dedicated OS thread pipewire-rs needs — see `capture`'s
        // module docs for why it cannot run on the async runtime.
        crate::capture::spawn(self.settings.node_match_value.clone(), tx);

        tokio::spawn(crate::gate_task::run(
            context.clone(),
            Arc::clone(&self.gate),
            descriptor::source_id(),
            rx,
        ));
    }
}

#[async_trait]
impl SourceHandler for AuxHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        vec![descriptor::descriptor(&self.settings)]
    }

    async fn started(&self, context: PluginContext) {
        // Announce the node match once at startup too, not only on
        // activate, so the daemon can resolve it early.
        let pairs = descriptor::node_match(&self.settings);
        if let Err(err) = context
            .announce_node_match(&descriptor::source_id(), &pairs)
            .await
        {
            tracing::warn!(%err, "announce_node_match at startup failed");
        }

        #[cfg(feature = "signal-gate")]
        self.start_signal_gate(&context);

        // `OnceLock::set` only fails if `started` is somehow called twice;
        // the SDK calls it once, so a failure here just means a hypothetical
        // later call is silently ignored rather than panicking the plugin.
        let _ = self.ctx.set(context);
    }

    async fn activate(&self, source: &SourceId, _cause: ActivationCause) -> Result<()> {
        // There is no backend to tell to start — the ALSA capture device is
        // always running, whether or not anything is plugged into the jack.
        // `cause` therefore never changes what happens here, unlike
        // Bluetooth (which presses AVRCP play for `UserSelected`): both
        // `UserSelected` and `PluginInitiated` just mean "make sure the
        // daemon knows which node this is".
        if let Some(ctx) = self.context() {
            let pairs = descriptor::node_match(&self.settings);
            if let Err(err) = ctx.announce_node_match(source, &pairs).await {
                tracing::warn!(%err, %source, "announce_node_match on activate failed");
            }
        } else {
            // Registration has not completed yet, which should not happen —
            // the daemon cannot call activate on a source it has not seen —
            // but if it somehow does, there is nothing to announce with.
            tracing::warn!(%source, "activate called before this plugin finished registering");
        }
        Ok(())
    }

    async fn deactivate(&self, _source: &SourceId) -> Result<()> {
        // Nothing to tear down: the capture node stays up regardless of
        // whether this source is active. If the gate is running, reset it so
        // it does not later try to release a path the daemon already took
        // away from this plugin.
        #[cfg(feature = "signal-gate")]
        self.gate.lock().await.reset();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sources_reports_one_descriptor_from_settings() {
        let handler = AuxHandler::new(Settings {
            display_name: "Line In".to_owned(),
            ..Settings::default()
        });
        let sources = handler.sources().await;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].display_name, "Line In");
    }

    #[tokio::test]
    async fn context_is_absent_until_started_runs() {
        let handler = AuxHandler::new(Settings::default());
        assert!(handler.context().is_none());
    }

    #[tokio::test]
    async fn activate_before_started_does_not_panic_or_error() {
        // Registration has not completed, so there is no context to announce
        // through; the handler must degrade to a warning, not a crash.
        let handler = AuxHandler::new(Settings::default());
        assert!(
            handler
                .activate(&descriptor::source_id(), ActivationCause::UserSelected)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn deactivate_is_always_a_no_op_success() {
        let handler = AuxHandler::new(Settings::default());
        assert!(handler.deactivate(&descriptor::source_id()).await.is_ok());
    }

    #[cfg(feature = "signal-gate")]
    #[tokio::test]
    async fn deactivate_resets_the_gate_without_a_capture_stream() {
        // Exercises the reset path with the gate enabled but no metering
        // task running (started() was never called) — deactivate must still
        // be safe to call.
        let settings = Settings {
            signal_gate: batahola_plugin::SignalGateConfig {
                enabled: true,
                ..Default::default()
            },
            ..Settings::default()
        };
        let handler = AuxHandler::new(settings);
        assert!(handler.deactivate(&descriptor::source_id()).await.is_ok());
        assert!(!handler.gate.lock().await.is_open());
    }
}
