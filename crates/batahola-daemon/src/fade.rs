//! The crossfade driver.
//!
//! A switch between sources is never a cut: the outgoing node's gain ramps
//! down while the incoming node's ramps up, overlapping over the configured
//! transition. [`FadeDriver`] tracks the ramps currently in flight and knows
//! nothing about D-Bus, the registry, or plugins — it only pushes gain values
//! through [`AudioBackend::set_node_gain`] and reports when a fade-out has
//! finished, so the caller can tear the node down.
//!
//! Driven by an externally supplied `now` rather than by sleeping itself, so
//! tests exercise real elapsed-time behaviour — including two ramps
//! overlapping — without waiting on a wall clock.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use batahola_audio::{AudioBackend, Crossfade, CrossfadeConfig, NodeId, StreamHandle};
use batahola_core::{PluginId, SourceId};

/// How often the production driver advances in-flight ramps.
pub const TICK: Duration = Duration::from_millis(10);

/// What to do once a fade-out finishes: optionally pause the source, then
/// tell the plugin to release the path, then unlink the node from the graph.
#[derive(Debug, Clone)]
pub struct FadeOutCompletion {
    pub plugin: PluginId,
    pub source: SourceId,
    pub handle: StreamHandle,
    /// Pause the source once it is silent, before deactivating it, so its
    /// backend stops instead of playing on unheard: a phone is paused over
    /// AVRCP, a stream stops downloading. Set for standby and shutdown; a
    /// source displaced by another is deactivated without pausing.
    pub pause: bool,
}

#[derive(Debug)]
enum Ramp {
    In {
        crossfade: Crossfade,
        started: Instant,
    },
    Out {
        crossfade: Crossfade,
        started: Instant,
        completion: FadeOutCompletion,
    },
}

/// In-flight gain ramps, keyed by node.
///
/// At most one ramp per node: a node fading out is not simultaneously fading
/// in, and a second call for the same node replaces whatever was running.
#[derive(Debug, Default)]
pub struct FadeDriver {
    ramps: BTreeMap<u32, Ramp>,
}

fn apply(backend: &mut dyn AudioBackend, node: NodeId, gain: f32) {
    if let Err(err) = backend.set_node_gain(node, gain) {
        tracing::warn!(%err, node = node.0, "failed to set node gain");
    }
}

impl FadeDriver {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether anything is currently ramping.
    ///
    /// The fade task sleeps while this holds; tests also use it to confirm a
    /// finished or cancelled ramp does not linger.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.ramps.is_empty()
    }

    /// Whether a node other than `node` is still fading out.
    #[must_use]
    pub fn is_another_fading_out(&self, node: NodeId) -> bool {
        self.ramps
            .iter()
            .any(|(id, ramp)| *id != node.0 && matches!(ramp, Ramp::Out { .. }))
    }

    /// Start `node` fading in from silence.
    ///
    /// An instant crossfade applies the endpoint gain immediately rather than
    /// waiting for the next tick.
    pub fn fade_in(
        &mut self,
        node: NodeId,
        config: CrossfadeConfig,
        now: Instant,
        backend: &mut dyn AudioBackend,
    ) {
        let crossfade = Crossfade::new(config);
        apply(backend, node, crossfade.fade_in(Duration::ZERO));
        if !crossfade.is_complete(Duration::ZERO) {
            self.ramps.insert(
                node.0,
                Ramp::In {
                    crossfade,
                    started: now,
                },
            );
        }
    }

    /// Start `node` fading out, running `completion` once it finishes.
    ///
    /// An instant crossfade completes immediately: the endpoint gain is
    /// applied here and `completion` is returned rather than scheduled, so
    /// the caller can run it right away instead of waiting for a tick.
    #[must_use]
    pub fn fade_out(
        &mut self,
        node: NodeId,
        config: CrossfadeConfig,
        now: Instant,
        completion: FadeOutCompletion,
        backend: &mut dyn AudioBackend,
    ) -> Option<FadeOutCompletion> {
        let crossfade = Crossfade::new(config);
        apply(backend, node, crossfade.fade_out(Duration::ZERO));
        if crossfade.is_complete(Duration::ZERO) {
            Some(completion)
        } else {
            self.ramps.insert(
                node.0,
                Ramp::Out {
                    crossfade,
                    started: now,
                    completion,
                },
            );
            None
        }
    }

    /// Drop any ramp for `node` without running its completion.
    ///
    /// Used when a node is being torn down out of band — a plugin crashed —
    /// so there is nothing left to gracefully deactivate.
    pub fn cancel(&mut self, node: NodeId) {
        self.ramps.remove(&node.0);
    }

    /// Advance every ramp to `now`, pushing gains through `backend`.
    ///
    /// Returns the completions of any fade-outs that finished on this tick,
    /// in no particular order.
    pub fn tick(&mut self, now: Instant, backend: &mut dyn AudioBackend) -> Vec<FadeOutCompletion> {
        let mut finished = Vec::new();
        self.ramps.retain(|&node_id, ramp| {
            let node = NodeId(node_id);
            match ramp {
                Ramp::In { crossfade, started } => {
                    let elapsed = now.saturating_duration_since(*started);
                    apply(backend, node, crossfade.fade_in(elapsed));
                    !crossfade.is_complete(elapsed)
                }
                Ramp::Out {
                    crossfade,
                    started,
                    completion,
                } => {
                    let elapsed = now.saturating_duration_since(*started);
                    apply(backend, node, crossfade.fade_out(elapsed));
                    if crossfade.is_complete(elapsed) {
                        finished.push(completion.clone());
                        false
                    } else {
                        true
                    }
                }
            }
        });
        finished
    }
}

#[cfg(test)]
mod tests {
    use batahola_audio::{NullBackend, SinkConfig};

    use super::*;

    fn backend() -> NullBackend {
        NullBackend::new(&SinkConfig::default()).unwrap()
    }

    fn config(duration_ms: u64) -> CrossfadeConfig {
        CrossfadeConfig {
            duration_ms,
            curve: batahola_audio::CrossfadeCurve::Linear,
        }
    }

    fn completion(node: NodeId) -> FadeOutCompletion {
        // The handle's contents do not matter to the driver; only its
        // identity travels through to the caller.
        FadeOutCompletion {
            plugin: PluginId::new("cast"),
            source: SourceId::new("cast0"),
            handle: StreamHandle {
                node,
                mode: batahola_audio::ResamplerMode::Bypass,
            },
            pause: false,
        }
    }

    // Linear curve is used throughout so gains are exact fractions rather
    // than trigonometric values, keeping the assertions simple.

    #[test]
    fn a_fade_in_starts_silent_and_rises_to_full_gain() {
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();

        driver.fade_in(NodeId(1), config(100), t0, &mut backend);
        assert_eq!(backend.node_gain(NodeId(1)), Some(0.0));
        assert!(!driver.is_idle());

        driver.tick(t0 + Duration::from_millis(50), &mut backend);
        assert_eq!(backend.node_gain(NodeId(1)), Some(0.5));

        let done = driver.tick(t0 + Duration::from_millis(100), &mut backend);
        assert_eq!(backend.node_gain(NodeId(1)), Some(1.0));
        assert!(done.is_empty(), "a fade-in has nothing to complete");
        assert!(driver.is_idle(), "the finished ramp must not linger");
    }

    #[test]
    fn a_fade_out_starts_full_and_reports_completion_once_silent() {
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();
        let node = NodeId(7);

        let immediate = driver.fade_out(node, config(100), t0, completion(node), &mut backend);
        assert!(
            immediate.is_none(),
            "a non-zero fade must not complete on the spot"
        );
        assert_eq!(backend.node_gain(node), Some(1.0));

        let done = driver.tick(t0 + Duration::from_millis(100), &mut backend);
        assert_eq!(backend.node_gain(node), Some(0.0));
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].source, SourceId::new("cast0"));
        assert!(driver.is_idle());
    }

    #[test]
    fn an_instant_crossfade_applies_its_endpoint_without_waiting_for_a_tick() {
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();

        driver.fade_in(NodeId(1), config(0), t0, &mut backend);
        assert_eq!(backend.node_gain(NodeId(1)), Some(1.0));
        assert!(driver.is_idle(), "instant fades are never scheduled");

        let node = NodeId(2);
        let immediate = driver.fade_out(node, config(0), t0, completion(node), &mut backend);
        assert_eq!(backend.node_gain(node), Some(0.0));
        assert!(
            immediate.is_some(),
            "the completion must be handed back immediately, not queued for a tick"
        );
    }

    #[test]
    fn two_overlapping_ramps_advance_independently() {
        // The crossfade itself: the outgoing node fades out on one node while
        // the incoming node fades in on another, driven by the same ticks.
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();
        let outgoing = NodeId(1);
        let incoming = NodeId(2);

        assert!(
            driver
                .fade_out(
                    outgoing,
                    config(200),
                    t0,
                    completion(outgoing),
                    &mut backend
                )
                .is_none()
        );
        driver.fade_in(incoming, config(200), t0, &mut backend);

        driver.tick(t0 + Duration::from_millis(100), &mut backend);
        assert_eq!(backend.node_gain(outgoing), Some(0.5));
        assert_eq!(backend.node_gain(incoming), Some(0.5));

        let done = driver.tick(t0 + Duration::from_millis(200), &mut backend);
        assert_eq!(backend.node_gain(outgoing), Some(0.0));
        assert_eq!(backend.node_gain(incoming), Some(1.0));
        assert_eq!(done.len(), 1, "only the fade-out produces a completion");
        assert!(driver.is_idle());
    }

    #[test]
    fn cancelling_a_ramp_drops_it_without_running_its_completion() {
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();
        let node = NodeId(3);

        assert!(
            driver
                .fade_out(node, config(500), t0, completion(node), &mut backend)
                .is_none()
        );
        driver.cancel(node);

        let done = driver.tick(t0 + Duration::from_secs(10), &mut backend);
        assert!(
            done.is_empty(),
            "a cancelled ramp must not later fire its completion"
        );
        assert!(driver.is_idle());
    }

    #[test]
    fn a_second_fade_on_the_same_node_replaces_the_first() {
        // A source re-selected mid-transition should not run two ramps on one
        // node; the later call is what the daemon actually wants.
        let mut backend = backend();
        let mut driver = FadeDriver::new();
        let t0 = Instant::now();
        let node = NodeId(1);

        assert!(
            driver
                .fade_out(node, config(500), t0, completion(node), &mut backend)
                .is_none()
        );
        driver.fade_in(node, config(100), t0, &mut backend);

        let done = driver.tick(t0 + Duration::from_millis(100), &mut backend);
        assert_eq!(backend.node_gain(node), Some(1.0));
        assert!(done.is_empty(), "the fade-out was replaced, not completed");
    }
}
