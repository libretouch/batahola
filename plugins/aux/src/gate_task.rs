//! Wires the capture thread's peak levels into [`SignalGate`], and dispatches
//! whatever it decides back to the daemon.
//!
//! This is the untestable glue: everything with an actual decision in it —
//! `SignalGate`'s state machine, and [`crate::gate_action::action_for`]'s mapping —
//! lives elsewhere and is tested without a bus or PipeWire. This module only
//! drives them from a channel loop and turns an event into a
//! [`PluginContext`] call.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use batahola_core::{PlaybackStatus, SourceId};
use batahola_plugin::{PluginContext, SignalGate, gate::SILENCE_FLOOR_DBFS};
use tokio::sync::{Mutex, mpsc};

use crate::{
    capture::Level,
    gate_action::{GateAction, action_for},
};

/// How often to re-feed the gate with the last known level even if no buffer
/// arrived, so a capture stream that stops producing callbacks under
/// sustained digital silence still reaches the release timeout — see
/// `docs/plans/04-aux-plugin.md`. Comfortably below any sane
/// `release_after_ms`/`activate_after_ms`.
const TICK: Duration = Duration::from_millis(200);

/// Run until the capture thread's sender is dropped (the metering thread
/// ended). Feeds `gate` from `rx`, and from a timer when `rx` is quiet, so
/// the gate's hold timers always advance.
pub async fn run(
    ctx: PluginContext,
    gate: Arc<Mutex<SignalGate>>,
    source: SourceId,
    mut rx: mpsc::UnboundedReceiver<Level>,
) {
    let mut last_dbfs = SILENCE_FLOOR_DBFS;
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            level = rx.recv() => {
                if let Some(level) = level {
                    last_dbfs = level.peak_dbfs;
                    dispatch(&gate, &ctx, &source, last_dbfs).await;
                } else {
                    tracing::warn!("aux metering thread ended; signal-gate activation stopped");
                    break;
                }
            }
            _ = ticker.tick() => {
                dispatch(&gate, &ctx, &source, last_dbfs).await;
            }
        }
    }
}

async fn dispatch(
    gate: &Mutex<SignalGate>,
    ctx: &PluginContext,
    source: &SourceId,
    level_dbfs: f32,
) {
    let event = gate.lock().await.observe(level_dbfs, Instant::now());
    let Some(event) = event else { return };

    match action_for(event) {
        GateAction::RequestActivation => match ctx.request_activation(source).await {
            Ok(true) => tracing::info!(%source, "aux activation granted"),
            Ok(false) => tracing::debug!(%source, "aux activation refused"),
            Err(err) => tracing::warn!(%err, %source, "request_activation failed"),
        },
        GateAction::ReportStopped => {
            if let Err(err) = ctx.report_status(source, PlaybackStatus::Stopped).await {
                tracing::warn!(%err, %source, "report_status(Stopped) failed");
            }
        }
    }
}
