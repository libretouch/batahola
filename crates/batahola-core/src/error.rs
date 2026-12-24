//! Errors shared across the workspace.

use crate::id::{PluginId, SourceId};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("sample rate {0} Hz is outside the supported range")]
    InvalidSampleRate(u32),

    #[error("volume {0} is outside the range 0.0..=1.0")]
    InvalidVolume(f32),

    #[error("invalid volume curve: {0}")]
    InvalidVolumeCurve(String),

    #[error("plugin id `{0}` is not a valid D-Bus name element")]
    InvalidPluginId(PluginId),

    #[error("no plugin registered for source `{0}`")]
    UnknownSource(SourceId),

    // The field is `source_id` rather than `source` because `thiserror` reads
    // a field named `source` as the underlying cause and requires it to
    // implement `Error`.
    #[error("source `{source_id}` does not support {capability}")]
    Unsupported {
        source_id: SourceId,
        capability: &'static str,
    },

    #[error("plugin `{plugin}` speaks protocol version {theirs}, daemon requires {ours}")]
    ProtocolMismatch {
        plugin: PluginId,
        theirs: u32,
        ours: u32,
    },

    /// An item to add or change is not acceptable as given.
    #[error("{0}")]
    InvalidItem(String),

    #[error("no such item: {0}")]
    UnknownItem(String),

    /// Something the source depends on, such as an online catalogue, does not
    /// answer.
    #[error("{0}")]
    Unavailable(String),

    #[error("audio backend: {0}")]
    Audio(String),
}
