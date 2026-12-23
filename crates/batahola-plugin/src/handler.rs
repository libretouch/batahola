//! The trait a plugin author implements.

use async_trait::async_trait;
use batahola_core::{ActivationCause, Result, SourceId, TrackId, TrackMetadata, Volume};
use batahola_ipc::SourceDescriptor;

use crate::PluginContext;

/// Behaviour of one plugin's sources.
///
/// Only [`sources`](Self::sources), [`activate`](Self::activate), and
/// [`deactivate`](Self::deactivate) are required. Every other method defaults
/// to reporting the operation unsupported, which matches what the plugin
/// should be advertising in its [`SourceCapabilities`]: an aux-in plugin has no
/// meaningful `next`, and internal radio cannot seek.
///
/// [`SourceCapabilities`]: batahola_core::SourceCapabilities
#[async_trait]
pub trait SourceHandler: std::fmt::Debug + Send + Sync {
    /// Sources this plugin currently offers.
    ///
    /// Called at registration and whenever the SDK is asked to refresh. A
    /// discovery-driven plugin should also push changes via
    /// [`PluginContext::update_sources`](crate::PluginContext::update_sources).
    async fn sources(&self) -> Vec<SourceDescriptor>;

    /// Called after every successful registration, with the handle for calling
    /// back into the daemon.
    ///
    /// The first call is at startup; another follows whenever the daemon was
    /// restarted. A new daemon knows only what registration told it, so
    /// anything announced since has to be announced again, while background
    /// tasks from the first call are still running and must not be doubled.
    /// An earlier context stays valid.
    ///
    /// This is how a plugin obtains a [`PluginContext`]. The other methods
    /// deliberately do not take one: almost everything a plugin needs to push
    /// — announcing a node, refreshing its source list as devices appear,
    /// reporting metadata — happens on the plugin's own schedule from a
    /// background task, not inside a call the daemon initiated.
    ///
    /// Store the context (a `OnceLock`, or a `Mutex<Option<_>>` if you need
    /// to replace it) and spawn whatever watching the plugin does. The
    /// default ignores it, which is right for a plugin that only ever
    /// responds to the daemon and never volunteers anything.
    async fn started(&self, context: PluginContext) {
        let _ = context;
    }

    /// Take the audio path: create the PipeWire node and start producing.
    ///
    /// The plugin must report the node through
    /// [`PluginContext::announce_node`](crate::PluginContext::announce_node),
    /// or the daemon will have nothing to link and playback will be silent.
    ///
    /// `cause` distinguishes the two ways this happens:
    ///
    /// * [`ActivationCause::UserSelected`] — a person picked this source. If
    ///   the backend can be told to start, tell it: press play over AVRCP,
    ///   resume the Connect session, unpause the queue.
    /// * [`ActivationCause::PluginInitiated`] — this plugin claimed the path
    ///   because it started producing audio. It is already playing, and a
    ///   redundant play command may confuse the backend.
    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> Result<()>;

    /// Release the audio path and tear the PipeWire node down.
    async fn deactivate(&self, source: &SourceId) -> Result<()>;

    async fn play(&self, source: &SourceId) -> Result<()> {
        Err(unsupported(source, "play"))
    }

    async fn pause(&self, source: &SourceId) -> Result<()> {
        Err(unsupported(source, "pause"))
    }

    async fn stop(&self, source: &SourceId) -> Result<()> {
        Err(unsupported(source, "stop"))
    }

    async fn next(&self, source: &SourceId) -> Result<()> {
        Err(unsupported(source, "next"))
    }

    async fn previous(&self, source: &SourceId) -> Result<()> {
        Err(unsupported(source, "previous"))
    }

    async fn seek(&self, source: &SourceId, _position: std::time::Duration) -> Result<()> {
        Err(unsupported(source, "seek"))
    }

    async fn load(&self, source: &SourceId, _track: &TrackId) -> Result<()> {
        Err(unsupported(source, "load"))
    }

    /// List the children of a container; empty `path` means the root.
    ///
    /// This is how a source with many playable items — internet radio, a UPnP
    /// server, a file library — offers them without registering each as its
    /// own source. The source list is what arbitration switches between, and
    /// putting two hundred stations in it would make it unusable.
    ///
    /// Set `container_path` on any entry the caller can descend into, and
    /// `id` on anything playable; an entry may carry both. Without a
    /// `container_path` a control surface has no way to walk deeper, because
    /// nothing else in the returned metadata names a path.
    ///
    /// Declare `SourceCapabilities::BROWSE` if this is implemented — control
    /// surfaces hide the affordance without it, so an undeclared
    /// implementation is unreachable in practice.
    ///
    /// Called for a source whether or not it is active: browsing is how a
    /// source gets chosen, so it must not assume it owns the audio path, and
    /// must not start playback.
    async fn browse(&self, source: &SourceId, _path: &str) -> Result<Vec<TrackMetadata>> {
        Err(unsupported(source, "browse"))
    }

    /// Search the source's catalogue, returning at most `limit` items.
    ///
    /// Results follow the same rules as [`Self::browse`], and may mix
    /// containers with playable items. Requires `SourceCapabilities::SEARCH`.
    async fn search(
        &self,
        source: &SourceId,
        _query: &str,
        _limit: u32,
    ) -> Result<Vec<TrackMetadata>> {
        Err(unsupported(source, "search"))
    }

    /// Add an item to a writable container and return its id.
    ///
    /// Requires `SourceCapabilities::EDITABLE`. An `item` with an id copies
    /// that item of this source; one without is described by its title and
    /// url. The plugin validates and persists; the daemon only routes.
    async fn add_item(
        &self,
        source: &SourceId,
        _path: &str,
        _item: &TrackMetadata,
    ) -> Result<TrackId> {
        Err(unsupported(source, "add_item"))
    }

    /// Change an item in a writable container; fields absent from `changes`
    /// stay as they are.
    async fn update_item(
        &self,
        source: &SourceId,
        _path: &str,
        _item: &TrackId,
        _changes: &TrackMetadata,
    ) -> Result<()> {
        Err(unsupported(source, "update_item"))
    }

    /// Remove an item from a writable container.
    async fn remove_item(&self, source: &SourceId, _path: &str, _item: &TrackId) -> Result<()> {
        Err(unsupported(source, "remove_item"))
    }

    /// Apply volume at the source. Only called for sources advertising
    /// `OWN_VOLUME`; everything else is attenuated in the graph instead.
    async fn set_volume(&self, source: &SourceId, _volume: Volume) -> Result<()> {
        Err(unsupported(source, "set_volume"))
    }

    /// Current position within the loaded item.
    async fn position(&self, _source: &SourceId) -> Result<std::time::Duration> {
        Ok(std::time::Duration::ZERO)
    }
}

fn unsupported(source: &SourceId, capability: &'static str) -> batahola_core::Error {
    batahola_core::Error::Unsupported {
        source_id: source.clone(),
        capability,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Minimal;

    #[async_trait]
    impl SourceHandler for Minimal {
        async fn sources(&self) -> Vec<SourceDescriptor> {
            Vec::new()
        }
        async fn activate(&self, _source: &SourceId, _cause: ActivationCause) -> Result<()> {
            Ok(())
        }
        async fn deactivate(&self, _source: &SourceId) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn unimplemented_operations_report_unsupported_not_success() {
        let handler = Minimal;
        let source = SourceId::new("aux");

        let err = handler
            .seek(&source, std::time::Duration::ZERO)
            .await
            .unwrap_err();
        match err {
            batahola_core::Error::Unsupported { capability, .. } => assert_eq!(capability, "seek"),
            other => panic!("expected Unsupported, got {other}"),
        }
        assert!(handler.next(&source).await.is_err());
        assert!(handler.browse(&source, "").await.is_err());
    }

    #[tokio::test]
    async fn position_defaults_to_zero_so_live_sources_need_no_override() {
        let handler = Minimal;
        assert_eq!(
            handler.position(&SourceId::new("radio")).await.unwrap(),
            std::time::Duration::ZERO
        );
    }

    #[tokio::test]
    async fn the_handler_is_usable_behind_a_trait_object() {
        let handler: std::sync::Arc<dyn SourceHandler> = std::sync::Arc::new(Minimal);
        assert!(
            handler
                .activate(&SourceId::new("aux"), ActivationCause::UserSelected)
                .await
                .is_ok()
        );
    }
}
