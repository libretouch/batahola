//! The audio graph: policy, backends, and resampling decisions.
//!
//! # Why the daemon never touches PCM
//!
//! Plugins are separate processes, so a daemon-owned mixer would need a
//! shared-memory PCM transport with clock feedback to every plugin — which is
//! what PipeWire already is. Instead the sink node is pinned to the hardware
//! rate and becomes the graph driver, plugins connect as ordinary PipeWire
//! clients, and this crate only decides *what to wire to what*.
//!
//! That also means the integrations that already exist — BlueZ for A2DP,
//! a UPnP renderer for DLNA — plug in without being forced to hand their
//! samples back to us.
//!
//! # What this crate owns
//!
//! * [`plan_resampling`] — the conversion strategy for one source.
//! * [`AudioBackend`] — node wiring, abstracted so the daemon is testable and
//!   so an ALSA-direct backend remains possible if PipeWire ever becomes a
//!   liability.

pub mod backend;
pub mod config;
pub mod crossfade;
pub mod resample;

#[cfg(feature = "null")]
pub mod null;

#[cfg(feature = "pipewire-backend")]
pub mod pipewire_backend;

pub use backend::{AudioBackend, NodeId, StreamHandle};
pub use config::{SinkConfig, VolumeLaw};
pub use crossfade::{Crossfade, CrossfadeConfig, CrossfadeCurve};
pub use resample::{ResamplerMode, plan_resampling};

#[cfg(feature = "null")]
pub use null::NullBackend;
