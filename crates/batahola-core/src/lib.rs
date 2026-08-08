//! Domain types shared across the Batahola workspace.
//!
//! This crate is deliberately dependency-light and contains no I/O. Everything
//! here is safe to link into the daemon, into out-of-process plugins, and into
//! test harnesses alike.

pub mod audio;
pub mod capability;
pub mod error;
pub mod id;
pub mod routing;
pub mod state;
pub mod track;

pub use audio::{ClockClass, SampleRate, StreamFormat};
pub use capability::SourceCapabilities;
pub use error::{Error, Result};
pub use id::{PluginId, SourceId, TrackId};
pub use routing::{ActivationCause, MixMode};
pub use state::{PlaybackState, PlaybackStatus, RepeatMode, Volume};
pub use track::{TrackMetadata, TrackPosition};
