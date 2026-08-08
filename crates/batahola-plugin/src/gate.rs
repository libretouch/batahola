//! Detecting that an analogue input has started or stopped carrying signal.
//!
//! An aux-in jack has no connection event: something is plugged in
//! permanently, and the only evidence that a person wants to hear it is that
//! audio has appeared. This gate turns a stream of level measurements into
//! activate and release events, which the plugin forwards to the daemon as
//! [`request_activation`] and a stop.
//!
//! It lives in the SDK rather than in a plugin because the same problem
//! appears for any always-connected capture input, and because the details
//! that make it work — hysteresis and two independent hold times — are easy to
//! get wrong and worth testing once.
//!
//! [`request_activation`]: crate::PluginContext::request_activation
//!
//! # Why two thresholds
//!
//! A single threshold chatters: material sitting near it flips the gate open
//! and shut, and each flip is a source switch. The release threshold is set
//! *below* the activate threshold, so once open the gate tolerates quieter
//! passages than it needed to open.
//!
//! # Why two hold times
//!
//! Opening should be fast — a person pressed play and expects sound. Closing
//! should be slow: a quiet passage, a gap between tracks, or someone pausing
//! for a moment must not hand the speaker back to another source. The release
//! hold is the configurable timeout.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Level below which a signal is treated as digital silence.
pub const SILENCE_FLOOR_DBFS: f32 = -120.0;

/// Signal-detection settings.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SignalGateConfig {
    /// Whether to detect activation by level at all.
    ///
    /// Off by default: a source that grabs the speaker whenever a cable hums
    /// is worse than one that must be selected deliberately.
    pub enabled: bool,

    /// Peak level, in dBFS, above which signal is considered present.
    pub activate_dbfs: f32,

    /// Peak level, in dBFS, below which the input is considered silent.
    ///
    /// Must be at or below [`Self::activate_dbfs`]; the gap is the hysteresis
    /// that stops the gate chattering.
    pub release_dbfs: f32,

    /// How long signal must persist before activating.
    pub activate_after_ms: u64,

    /// How long silence must persist before releasing — the timeout.
    ///
    /// Long enough to sit through a gap between tracks or a brief pause.
    pub release_after_ms: u64,
}

impl Default for SignalGateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            activate_dbfs: -50.0,
            release_dbfs: -60.0,
            activate_after_ms: 200,
            release_after_ms: 30_000,
        }
    }
}

impl SignalGateConfig {
    #[must_use]
    pub const fn activate_after(&self) -> Duration {
        Duration::from_millis(self.activate_after_ms)
    }

    #[must_use]
    pub const fn release_after(&self) -> Duration {
        Duration::from_millis(self.release_after_ms)
    }

    /// Check the thresholds are ordered.
    ///
    /// A release threshold above the activate threshold has no stable state:
    /// a level between the two would both open and close the gate.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.release_dbfs <= self.activate_dbfs
    }

    /// Clamp the thresholds into a usable order, keeping `activate_dbfs`.
    #[must_use]
    pub fn sanitised(mut self) -> Self {
        if !self.is_valid() {
            self.release_dbfs = self.activate_dbfs;
        }
        self
    }
}

/// What the gate decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateEvent {
    /// Signal has been present long enough; claim the audio path.
    Activated,
    /// Silence has persisted past the timeout; release the path.
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No signal, not holding the path.
    Idle,
    /// Signal seen, waiting out `activate_after`.
    Arming,
    /// Holding the path.
    Open,
    /// Silence seen while open, waiting out `release_after`.
    Releasing,
}

/// Turns level measurements into activate and release events.
#[derive(Debug)]
pub struct SignalGate {
    config: SignalGateConfig,
    state: State,
    /// When the current pending transition began.
    since: Option<Instant>,
}

impl SignalGate {
    #[must_use]
    pub fn new(config: SignalGateConfig) -> Self {
        Self {
            config: config.sanitised(),
            state: State::Idle,
            since: None,
        }
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self.state, State::Open | State::Releasing)
    }

    #[must_use]
    pub const fn config(&self) -> &SignalGateConfig {
        &self.config
    }

    /// Forget any pending transition and close the gate.
    ///
    /// Called when the daemon takes the path away, so the plugin does not
    /// later "release" something it no longer holds.
    pub fn reset(&mut self) {
        self.state = State::Idle;
        self.since = None;
    }

    /// Feed one level measurement.
    ///
    /// Returns an event only at the moment the gate changes state. Safe to
    /// call at any rate; timing comes from `now`, not from the call count.
    pub fn observe(&mut self, level_dbfs: f32, now: Instant) -> Option<GateEvent> {
        if !self.config.enabled {
            return None;
        }

        let loud = level_dbfs >= self.config.activate_dbfs;
        let quiet = level_dbfs < self.config.release_dbfs;

        match self.state {
            State::Idle => {
                if loud {
                    self.state = State::Arming;
                    self.since = Some(now);
                    // A zero hold must activate on this very measurement.
                    return self.check_arming(now);
                }
                None
            }
            State::Arming => {
                if loud {
                    self.check_arming(now)
                } else {
                    // Signal went away before the hold elapsed.
                    self.state = State::Idle;
                    self.since = None;
                    None
                }
            }
            State::Open => {
                if quiet {
                    self.state = State::Releasing;
                    self.since = Some(now);
                    return self.check_releasing(now);
                }
                None
            }
            State::Releasing => {
                if quiet {
                    self.check_releasing(now)
                } else {
                    // Came back before the timeout: stay open, and do not
                    // re-emit Activated — the path was never given up.
                    self.state = State::Open;
                    self.since = None;
                    None
                }
            }
        }
    }

    fn check_arming(&mut self, now: Instant) -> Option<GateEvent> {
        let elapsed = self.elapsed(now);
        if elapsed >= self.config.activate_after() {
            self.state = State::Open;
            self.since = None;
            Some(GateEvent::Activated)
        } else {
            None
        }
    }

    fn check_releasing(&mut self, now: Instant) -> Option<GateEvent> {
        let elapsed = self.elapsed(now);
        if elapsed >= self.config.release_after() {
            self.state = State::Idle;
            self.since = None;
            Some(GateEvent::Released)
        } else {
            None
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.since
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start))
    }
}

/// Peak level of a buffer, in dBFS.
///
/// Returns [`SILENCE_FLOOR_DBFS`] for digital silence rather than negative
/// infinity, so the value stays usable in comparisons and logs.
#[must_use]
pub fn peak_dbfs(samples: &[f32]) -> f32 {
    let peak = samples.iter().fold(0.0f32, |max, s| max.max(s.abs()));
    if peak <= 0.0 {
        return SILENCE_FLOOR_DBFS;
    }
    (20.0 * peak.log10()).max(SILENCE_FLOOR_DBFS)
}

#[cfg(test)]
// Comparisons are against SILENCE_FLOOR_DBFS and configured thresholds, all
// of which are exactly representable.
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    fn config() -> SignalGateConfig {
        SignalGateConfig {
            enabled: true,
            activate_dbfs: -50.0,
            release_dbfs: -60.0,
            activate_after_ms: 200,
            release_after_ms: 30_000,
        }
    }

    #[test]
    fn a_disabled_gate_never_fires() {
        let mut gate = SignalGate::new(SignalGateConfig::default());
        let now = Instant::now();
        assert_eq!(gate.observe(0.0, now), None);
        assert_eq!(gate.observe(0.0, now + Duration::from_secs(60)), None);
        assert!(!gate.is_open());
    }

    #[test]
    fn detection_is_off_by_default() {
        // A source that grabs the speaker on cable hum is worse than one that
        // must be chosen.
        assert!(!SignalGateConfig::default().enabled);
    }

    #[test]
    fn signal_must_persist_before_the_gate_opens() {
        let mut gate = SignalGate::new(config());
        let t0 = Instant::now();

        assert_eq!(gate.observe(-20.0, t0), None, "not yet held long enough");
        assert_eq!(gate.observe(-20.0, t0 + Duration::from_millis(199)), None);
        assert_eq!(
            gate.observe(-20.0, t0 + Duration::from_millis(200)),
            Some(GateEvent::Activated)
        );
        assert!(gate.is_open());
    }

    #[test]
    fn a_transient_does_not_open_the_gate() {
        let mut gate = SignalGate::new(config());
        let t0 = Instant::now();

        gate.observe(-20.0, t0);
        assert_eq!(gate.observe(-90.0, t0 + Duration::from_millis(50)), None);
        // The hold restarts; the original deadline must not still apply.
        assert_eq!(gate.observe(-20.0, t0 + Duration::from_millis(300)), None);
        assert!(!gate.is_open());
    }

    #[test]
    fn the_gate_opens_only_once_while_signal_continues() {
        let mut gate = SignalGate::new(config());
        let t0 = Instant::now();
        gate.observe(-20.0, t0);
        assert_eq!(
            gate.observe(-20.0, t0 + Duration::from_millis(200)),
            Some(GateEvent::Activated)
        );
        assert_eq!(
            gate.observe(-20.0, t0 + Duration::from_secs(10)),
            None,
            "already open; re-activating would restart the source"
        );
    }

    fn opened() -> (SignalGate, Instant) {
        let mut gate = SignalGate::new(config());
        let t0 = Instant::now();
        gate.observe(-20.0, t0);
        gate.observe(-20.0, t0 + Duration::from_millis(200));
        assert!(gate.is_open());
        (gate, t0 + Duration::from_millis(200))
    }

    #[test]
    fn silence_must_outlast_the_timeout_before_releasing() {
        let (mut gate, t) = opened();

        assert_eq!(gate.observe(-90.0, t), None);
        assert_eq!(gate.observe(-90.0, t + Duration::from_secs(29)), None);
        assert_eq!(
            gate.observe(-90.0, t + Duration::from_secs(30)),
            Some(GateEvent::Released)
        );
        assert!(!gate.is_open());
    }

    #[test]
    fn a_gap_between_tracks_does_not_release_the_path() {
        // The case the long timeout exists for.
        let (mut gate, t) = opened();

        gate.observe(-90.0, t);
        assert_eq!(gate.observe(-90.0, t + Duration::from_secs(3)), None);
        assert_eq!(gate.observe(-20.0, t + Duration::from_secs(4)), None);
        assert!(gate.is_open(), "the source kept the path throughout");

        // And the timeout restarts from the new silence, not the old one.
        gate.observe(-90.0, t + Duration::from_secs(5));
        assert_eq!(gate.observe(-90.0, t + Duration::from_secs(30)), None);
        assert_eq!(
            gate.observe(-90.0, t + Duration::from_secs(35)),
            Some(GateEvent::Released)
        );
    }

    #[test]
    fn hysteresis_keeps_the_gate_open_between_the_thresholds() {
        // -55 dBFS is below the activate threshold but above release: while
        // open it must neither release nor start a release countdown.
        let (mut gate, t) = opened();

        assert_eq!(gate.observe(-55.0, t + Duration::from_secs(1)), None);
        assert_eq!(gate.observe(-55.0, t + Duration::from_secs(120)), None);
        assert!(gate.is_open(), "a single threshold here would chatter");
    }

    #[test]
    fn a_reset_gate_does_not_later_release_a_path_it_lost() {
        let (mut gate, t) = opened();
        gate.reset();
        assert!(!gate.is_open());
        assert_eq!(
            gate.observe(-90.0, t + Duration::from_secs(60)),
            None,
            "the daemon already took the path away"
        );
    }

    #[test]
    fn zero_hold_times_act_immediately() {
        let mut gate = SignalGate::new(SignalGateConfig {
            activate_after_ms: 0,
            release_after_ms: 0,
            ..config()
        });
        let t0 = Instant::now();

        assert_eq!(gate.observe(-20.0, t0), Some(GateEvent::Activated));
        assert_eq!(gate.observe(-90.0, t0), Some(GateEvent::Released));
    }

    #[test]
    fn inverted_thresholds_are_repaired_rather_than_left_unstable() {
        let gate = SignalGate::new(SignalGateConfig {
            activate_dbfs: -60.0,
            release_dbfs: -40.0,
            ..config()
        });
        assert!(gate.config().is_valid());
        assert_eq!(gate.config().release_dbfs, -60.0);
    }

    #[test]
    fn peak_level_matches_known_amplitudes() {
        assert!((peak_dbfs(&[1.0, -0.5]) - 0.0).abs() < 1e-4);
        assert!((peak_dbfs(&[0.5]) + 6.0206).abs() < 1e-3);
        assert!((peak_dbfs(&[-0.25, 0.1]) + 12.0412).abs() < 1e-3);
    }

    #[test]
    fn digital_silence_reports_the_floor_not_negative_infinity() {
        assert_eq!(peak_dbfs(&[0.0; 64]), SILENCE_FLOOR_DBFS);
        assert_eq!(peak_dbfs(&[]), SILENCE_FLOOR_DBFS);
        assert!(peak_dbfs(&[1e-30]).is_finite());
    }

    #[test]
    fn config_parses_from_toml() {
        let text = r"
            enabled = true
            activate_dbfs = -45.0
            release_dbfs = -65.0
            activate_after_ms = 100
            release_after_ms = 60000
        ";
        let config: SignalGateConfig = toml::from_str(text).unwrap();
        assert!(config.enabled);
        assert_eq!(config.release_after(), Duration::from_secs(60));
        assert!(config.is_valid());
    }
}
