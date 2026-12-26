//! The network renderer: other devices on the local network send what is to
//! be played, and control it. This is a MediaRenderer of UPnP AV, which is
//! what DLNA calls a DMR.
//!
//! It can also be told on this device what to play: whatever the media servers
//! on the network have.
//!
//! It lives in this plugin because it plays the same things in the same way,
//! only on somebody else's request, and a second process would need the
//! decoders and the HTTP client in memory once more.

mod device;
mod discovery;
mod events;
mod file;
mod player;
mod queue;
mod server;
mod servers;
mod service;
mod track;
mod volume;
mod xml;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context as _;
use batahola_core::{ActivationCause, Error, Result, SourceId, TrackMetadata};
use batahola_plugin::PluginContext;
pub use player::SOURCE;
use player::{Action, Player, Transport};
use servers::Servers;
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
    task::JoinHandle,
};

use crate::{decode::DecodeSettings, settings::RendererSettings, sources::Sources};

const RETRY: Duration = Duration::from_secs(10);
/// How long whoever chose a track is kept waiting to hear whether it plays.
const START: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct Renderer {
    settings: RendererSettings,
    state: PathBuf,
    context: Arc<OnceLock<PluginContext>>,
    player: Player,
    network: Mutex<Option<Network>>,
    sources: Arc<Sources>,
    servers: Arc<Servers>,
    /// How many tracks have been chosen from the servers.
    chosen: AtomicU64,
    /// Supplies what follows the last one.
    queue: StdMutex<Option<JoinHandle<()>>>,
}

/// What faces the network, once it has been started.
#[derive(Debug)]
struct Network {
    leave: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Renderer {
    /// Must be called on a Tokio runtime. `state` is where its id is kept.
    pub fn new(
        settings: RendererSettings,
        decode: DecodeSettings,
        sources: Arc<Sources>,
        state: PathBuf,
    ) -> Self {
        let context = Arc::<OnceLock<PluginContext>>::default();
        let player = Player::spawn(
            decode,
            settings.display_name.clone(),
            Arc::clone(&sources),
            Arc::clone(&context),
        );
        Self {
            settings,
            state,
            context,
            player,
            network: Mutex::default(),
            sources,
            servers: Arc::default(),
            chosen: AtomicU64::default(),
            queue: StdMutex::default(),
        }
    }

    /// The daemon is there, for the first time or again.
    pub async fn started(&self, context: &PluginContext) {
        if self.context.set(context.clone()).is_err() {
            // A new daemon knows nothing of what was playing.
            self.player.tell(Action::Deactivated);
            return;
        }
        let mut network = self.network.lock().await;
        let (leave, left) = oneshot::channel();
        let task = tokio::spawn(serve(
            self.settings.clone(),
            self.state.clone(),
            self.player.clone(),
            context.connection().clone(),
            Arc::clone(&self.servers),
            left,
        ));
        tokio::spawn(offer(
            context.clone(),
            Arc::clone(&self.sources),
            self.servers.any.subscribe(),
            self.settings.display_name.clone(),
        ));
        *network = Some(Network { leave, task });
    }

    /// Tell the network that this device is leaving.
    pub async fn leave(&self) {
        if let Some(network) = self.network.lock().await.take() {
            let _ = network.leave.send(());
            let _ = tokio::time::timeout(Duration::from_secs(1), network.task).await;
        }
    }

    pub fn activate(&self, cause: ActivationCause) -> Result<()> {
        // Otherwise the player has asked for it and waits for the outcome.
        if cause == ActivationCause::UserSelected {
            if self.player.state.borrow().transport == Transport::NoMedia {
                return Err(Error::InvalidItem(
                    "nothing has been chosen to play yet".to_owned(),
                ));
            }
            self.player.tell(Action::Activated);
        }
        Ok(())
    }

    pub fn deactivate(&self) {
        self.player.tell(Action::Deactivated);
    }

    pub fn play(&self) {
        self.player.tell(Action::Play);
    }

    pub fn pause(&self) {
        self.player.tell(Action::Pause);
    }

    pub fn stop(&self) {
        self.player.tell(Action::Stop);
    }

    pub fn next(&self) {
        self.player.tell(Action::Next);
    }

    pub fn previous(&self) {
        self.player.tell(Action::Previous);
    }

    pub fn seek(&self, source: &SourceId, position: Duration) -> Result<()> {
        if !self.player.state.borrow().can_seek() {
            return Err(Error::Unsupported {
                source_id: source.clone(),
                capability: "seek",
            });
        }
        self.player.tell(Action::Seek(position));
        Ok(())
    }

    /// What the media servers have at `path`.
    pub async fn browse(&self, source: &SourceId, path: &str) -> Result<Vec<TrackMetadata>> {
        self.servers.browse(source, path).await
    }

    /// Play the track `id` of a media server, and then what follows it there.
    /// The daemon has activated this source before.
    pub async fn load(&self, id: &str) -> Result<()> {
        let number = self.chosen.fetch_add(1, Ordering::Relaxed) + 1;
        let is_last = || self.chosen.load(Ordering::Relaxed) == number;
        // Being activated, it may be about to resume the last track.
        let _ = self.player.act(Action::Activated).await;
        let _ = self.player.act(Action::Hold).await;
        let found = self.servers.track(id).await;
        if !is_last() {
            return Ok(());
        }
        let (media, container) = match found {
            Ok(found) => found,
            Err(err) => {
                if self.player.state.borrow().transport == Transport::Transitioning {
                    self.player.tell(Action::Stop);
                }
                return Err(err);
            }
        };
        tracing::info!(track = id, "playing from a media server");
        self.follow(None);
        let _ = self.player.act(Action::SetMedia(Some(media.clone()))).await;
        let _ = self.player.act(Action::Play).await;
        if let Some((server, track)) = servers::parse_track(id) {
            let place = (server.to_owned(), container, track.to_owned());
            self.follow(Some(tokio::spawn(queue::follow(
                Arc::clone(&self.servers),
                self.player.clone(),
                media.clone(),
                place,
            ))));
        }

        let mut state = self.player.state.clone();
        let outcome = state.wait_for(|state| {
            let replaced = state.media.as_ref().is_none_or(|now| now.uri != media.uri);
            replaced || state.transport != Transport::Transitioning
        });
        let failed = match tokio::time::timeout(START, outcome).await {
            Ok(Ok(state)) => {
                state.failed && state.media.as_ref().is_some_and(|now| now.uri == media.uri)
            }
            _ => true,
        };
        if failed && is_last() {
            let title = media.metadata.title.unwrap_or_default();
            return Err(Error::Unavailable(format!("{title} does not play")));
        }
        Ok(())
    }

    /// Replace the task that supplies what comes next.
    fn follow(&self, task: Option<JoinHandle<()>>) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = std::mem::replace(&mut *queue, task) {
            old.abort();
        }
    }

    pub fn position(&self) -> Duration {
        self.player.state.borrow().position()
    }
}

/// Offer the source as soon as there is a media server to choose from.
async fn offer(
    context: PluginContext,
    sources: Arc<Sources>,
    mut any: tokio::sync::watch::Receiver<bool>,
    display_name: String,
) {
    if any.wait_for(|any| *any).await.is_ok()
        && let Err(err) = sources
            .offer_renderer(&context, player::idle_source(&display_name))
            .await
    {
        tracing::warn!(%err, "cannot offer the renderer");
    }
}

async fn serve(
    settings: RendererSettings,
    state: PathBuf,
    player: Player,
    connection: zbus::Connection,
    servers: Arc<Servers>,
    mut left: oneshot::Receiver<()>,
) {
    let (server, listener, discovery) = loop {
        match start(&settings, &state, &player, &connection, &servers).await {
            Ok(started) => break started,
            Err(err) => tracing::warn!("cannot start the renderer: {err:#}"),
        }
        tokio::select! {
            _ = &mut left => return,
            () = tokio::time::sleep(RETRY) => {}
        }
    };
    tracing::info!(port = settings.port, "the renderer can be found");
    let serving = tokio::spawn(server.serve(listener));
    discovery
        .run(async {
            let _ = left.await;
        })
        .await;
    serving.abort();
}

async fn start(
    settings: &RendererSettings,
    state: &std::path::Path,
    player: &Player,
    connection: &zbus::Connection,
    servers: &Arc<Servers>,
) -> anyhow::Result<(Arc<server::Server>, TcpListener, discovery::Discovery)> {
    let id = device::id(state);
    let listener = TcpListener::bind(("0.0.0.0", settings.port))
        .await
        .with_context(|| format!("listening on port {}", settings.port))?;
    let discovery = discovery::Discovery::new(&id, settings.port, Arc::clone(servers))
        .context("listening for searches")?;
    let volume = volume::VolumeControl::new(connection)
        .await
        .context("watching the volume")?;
    let server = Arc::new(server::Server {
        name: settings.name.clone(),
        id,
        player: player.clone(),
        volume,
        subscriptions: events::Subscriptions::default(),
    });
    Ok((server, listener, discovery))
}
