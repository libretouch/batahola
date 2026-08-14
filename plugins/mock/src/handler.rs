//! The `SourceHandler` the daemon drives, and the shared state a test reads.

use std::sync::Arc;

use async_trait::async_trait;
use batahola_core::{
    ActivationCause, Error as CoreError, Result as CoreResult, SourceCapabilities, SourceId,
    TrackId, TrackMetadata, Volume,
};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};
use tokio::sync::Mutex;

use crate::{
    descriptor,
    journal::Journal,
    node::{ToneNode, ToneSpec},
    settings::Settings,
};

/// Everything the control interface and the handler both touch.
#[derive(Debug)]
pub struct Shared {
    pub settings: Settings,
    pub journal: Mutex<Journal>,
    pub node: Mutex<Option<ToneNode>>,
    pub context: Mutex<Option<PluginContext>>,
    /// Whether the daemon currently has this source activated.
    pub activated: Mutex<bool>,
}

impl Shared {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        let journal = Journal::new(settings.journal_capacity);
        Self {
            settings,
            journal: Mutex::new(journal),
            node: Mutex::new(None),
            context: Mutex::new(None),
            activated: Mutex::new(false),
        }
    }

    pub async fn record(&self, call: impl Into<String>) {
        let call = call.into();
        tracing::info!(%call, "daemon call");
        self.journal.lock().await.record(call);
    }

    #[must_use]
    pub fn source(&self) -> SourceId {
        descriptor::source_id(&self.settings)
    }

    /// A clone of the context, with the lock released.
    ///
    /// Never hold the guard across a call into the daemon. Activation is a
    /// round trip — the plugin asks, the daemon calls `Source1.Activate`
    /// straight back — and the callback needs this same lock. Holding it
    /// deadlocks until the daemon's call times out, which presents as the
    /// activation silently not happening.
    pub async fn context(&self) -> Option<PluginContext> {
        self.context.lock().await.clone()
    }

    async fn sink_rate_hz(&self) -> u32 {
        self.context()
            .await
            .map_or(48_000, |context| context.sink_rate().get())
    }

    /// Create the node, if this mock is configured to make sound, and tell
    /// the daemon about it.
    ///
    /// A failure to reach PipeWire is logged and swallowed rather than failing
    /// the activation: a test exercising routing against `--audio null` still
    /// wants the activation to succeed, it just gets no audio.
    pub async fn start_node(&self) {
        if !self.settings.produce_audio {
            return;
        }

        // Every lock is taken and released one at a time. Creating the node
        // blocks on a PipeWire thread handshake and announcing it is another
        // D-Bus round trip, so holding either lock across them would stall
        // whatever else the daemon is asking of this plugin.
        let sink_rate = self.sink_rate_hz().await;
        if self.node.lock().await.is_some() {
            return;
        }

        let spec = ToneSpec {
            rate: self.settings.effective_rate(sink_rate),
            channels: self.settings.channels,
            frequency: self.settings.tone_hz,
            amplitude: self.settings.amplitude,
        };
        let name = format!("batahola.mock.{}", self.settings.source_id);

        // `ToneNode::spawn` blocks until the PipeWire thread reports the node,
        // so it must not run on the async worker.
        let spawned = tokio::task::spawn_blocking(move || ToneNode::spawn(name, spec)).await;

        let (node, node_id) = match spawned {
            Ok(Ok(created)) => created,
            Ok(Err(err)) => {
                tracing::warn!(%err, "cannot create the PipeWire node; staying silent");
                return;
            }
            Err(err) => {
                tracing::warn!(%err, "the PipeWire thread panicked");
                return;
            }
        };
        tracing::info!(node_id, rate = spec.rate, "mock node created");
        *self.node.lock().await = Some(node);

        if let Some(context) = self.context().await
            && let Err(err) = context.announce_node(&self.source(), node_id).await
        {
            tracing::warn!(%err, "announce_node failed");
        }
    }

    pub async fn stop_node(&self) {
        // Dropping joins the PipeWire thread, so the node is gone before the
        // daemon is told the source is inactive.
        let node = self.node.lock().await.take();
        drop(node);
    }

    pub async fn set_playing(&self, playing: bool) {
        if let Some(node) = self.node.lock().await.as_ref() {
            node.set_playing(playing);
        }
    }
}

#[derive(Debug)]
pub struct MockHandler {
    shared: Arc<Shared>,
}

impl MockHandler {
    #[must_use]
    pub const fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }
}

fn unsupported(source: &SourceId, capability: &'static str) -> CoreError {
    CoreError::Unsupported {
        source_id: source.clone(),
        capability,
    }
}

/// Refuse a call the configured capabilities do not claim.
///
/// A mock that answered everything would let a test pass against a daemon
/// that called something the real source could not do.
macro_rules! guarded {
    ($self:ident, $source:ident, $flag:ident, $name:literal, $body:block) => {{
        $self.shared.record(format!("{}:{}", $name, $source)).await;
        let flags = $self
            .shared
            .settings
            .capability_flags()
            .unwrap_or_else(|_| SourceCapabilities::empty());
        if !flags.contains(SourceCapabilities::$flag) {
            return Err(unsupported($source, $name));
        }
        $body
    }};
}

#[async_trait]
impl SourceHandler for MockHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        let sink_rate = self.shared.sink_rate_hz().await;
        match descriptor::descriptor(&self.shared.settings, sink_rate) {
            Ok(source) => vec![source],
            Err(err) => {
                tracing::error!(%err, "cannot build the mock descriptor");
                Vec::new()
            }
        }
    }

    async fn started(&self, context: PluginContext) {
        *self.shared.context.lock().await = Some(context);
        self.shared.record("started").await;

        if self.shared.settings.auto_activate
            && let Some(context) = self.shared.context().await
        {
            match context.request_activation(&self.shared.source()).await {
                Ok(granted) => tracing::info!(granted, "auto activation"),
                Err(err) => tracing::warn!(%err, "auto activation failed"),
            }
        }
    }

    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> CoreResult<()> {
        let cause = match cause {
            ActivationCause::UserSelected => "user",
            ActivationCause::PluginInitiated => "plugin",
        };
        self.shared
            .record(format!("activate:{source}:{cause}"))
            .await;
        *self.shared.activated.lock().await = true;
        self.shared.start_node().await;
        self.shared.set_playing(true).await;
        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> CoreResult<()> {
        self.shared.record(format!("deactivate:{source}")).await;
        *self.shared.activated.lock().await = false;
        self.shared.stop_node().await;
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> CoreResult<()> {
        guarded!(self, source, PLAY, "play", {
            self.shared.set_playing(true).await;
            Ok(())
        })
    }

    async fn pause(&self, source: &SourceId) -> CoreResult<()> {
        guarded!(self, source, PAUSE, "pause", {
            self.shared.set_playing(false).await;
            Ok(())
        })
    }

    async fn stop(&self, source: &SourceId) -> CoreResult<()> {
        guarded!(self, source, STOP, "stop", {
            self.shared.set_playing(false).await;
            Ok(())
        })
    }

    async fn next(&self, source: &SourceId) -> CoreResult<()> {
        guarded!(self, source, NEXT, "next", { Ok(()) })
    }

    async fn previous(&self, source: &SourceId) -> CoreResult<()> {
        guarded!(self, source, PREVIOUS, "previous", { Ok(()) })
    }

    async fn seek(&self, source: &SourceId, position: std::time::Duration) -> CoreResult<()> {
        self.shared
            .record(format!("seek:{source}:{}", position.as_millis()))
            .await;
        let flags = self
            .shared
            .settings
            .capability_flags()
            .unwrap_or_else(|_| SourceCapabilities::empty());
        if !flags.contains(SourceCapabilities::SEEK) {
            return Err(unsupported(source, "seek"));
        }
        Ok(())
    }

    async fn set_volume(&self, source: &SourceId, volume: Volume) -> CoreResult<()> {
        // Recorded with the raw value: the whole reason OWN_VOLUME exists is
        // that the level reaches the source instead of the graph, and a test
        // needs to see exactly what arrived.
        self.shared
            .record(format!("set_volume:{source}:{:.4}", volume.get()))
            .await;
        let delay = self.shared.settings.set_volume_delay_ms;
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        let flags = self
            .shared
            .settings
            .capability_flags()
            .unwrap_or_else(|_| SourceCapabilities::empty());
        if !flags.owns_volume() {
            return Err(unsupported(source, "set_volume"));
        }
        Ok(())
    }

    async fn load(&self, source: &SourceId, item: &TrackId) -> CoreResult<()> {
        // Deliberately not capability-guarded: `load` is how a preset
        // resolves, and the daemon calls it right after activating. A test
        // asserting that ordering needs it recorded, not refused.
        self.shared.record(format!("load:{source}:{item}")).await;
        Ok(())
    }

    async fn browse(&self, source: &SourceId, path: &str) -> CoreResult<Vec<TrackMetadata>> {
        self.shared.record(format!("browse:{source}:{path}")).await;
        let flags = self
            .shared
            .settings
            .capability_flags()
            .unwrap_or_else(|_| SourceCapabilities::empty());
        if !flags.contains(SourceCapabilities::BROWSE) {
            return Err(unsupported(source, "browse"));
        }
        Ok(crate::catalogue::listing(path))
    }

    async fn search(
        &self,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> CoreResult<Vec<TrackMetadata>> {
        self.shared
            .record(format!("search:{source}:{query}:{limit}"))
            .await;
        let flags = self
            .shared
            .settings
            .capability_flags()
            .unwrap_or_else(|_| SourceCapabilities::empty());
        if !flags.contains(SourceCapabilities::SEARCH) {
            return Err(unsupported(source, "search"));
        }
        Ok(crate::catalogue::matches(query, limit))
    }

    async fn position(&self, source: &SourceId) -> CoreResult<std::time::Duration> {
        let _ = source;
        Ok(std::time::Duration::ZERO)
    }
}
