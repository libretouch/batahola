//! Mapping [`GateEvent`] to what the plugin should do about it.
//!
//! Kept as a pure, side-effect-free function so the mapping — the one
//! decision this plugin makes about signal-gate events — is testable without
//! a bus. Everything downstream of it (calling
//! [`PluginContext::request_activation`] or [`PluginContext::report_status`])
//! is a thin, untestable dispatch in `handler.rs`.
//!
//! [`PluginContext::request_activation`]: batahola_plugin::PluginContext::request_activation
//! [`PluginContext::report_status`]: batahola_plugin::PluginContext::report_status

use batahola_plugin::GateEvent;

/// What the plugin should tell the daemon in response to a [`GateEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    /// Signal has been present long enough — ask to become the active
    /// source.
    RequestActivation,
    /// Silence outlasted the timeout — report stopped, so the daemon can
    /// free the path.
    ReportStopped,
}

#[must_use]
pub const fn action_for(event: GateEvent) -> GateAction {
    match event {
        GateEvent::Activated => GateAction::RequestActivation,
        GateEvent::Released => GateAction::ReportStopped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activated_asks_to_become_the_active_source() {
        assert_eq!(
            action_for(GateEvent::Activated),
            GateAction::RequestActivation
        );
    }

    #[test]
    fn released_reports_stopped_so_the_daemon_frees_the_path() {
        assert_eq!(action_for(GateEvent::Released), GateAction::ReportStopped);
    }
}
