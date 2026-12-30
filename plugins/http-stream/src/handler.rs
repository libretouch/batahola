//! [`SourceHandler`] implementation for the `radio` internet-stream source.
//!
//! One source, many stations: see the "catalogue versus source list" note in
//! `docs/ARCHITECTURE.md`. `Load` picks which station plays;
//! `Activate`/`Deactivate` claim and release the audio path; `Play`/`Stop`
//! pause and resume without tearing the PipeWire node down. The actual
//! decode-and-play machinery lives in [`crate::session`].

use std::{
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use batahola_core::{
    ActivationCause, Error, PlaybackStatus, Result, SourceId, TrackId, TrackMetadata,
};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};
use tokio::{
    sync::{Mutex, watch},
    time::Instant,
};

use crate::{
    catalogue, descriptor,
    directory::Directory,
    library::{Library, Station},
    renderer::{self, Renderer},
    session::{self, Prepared, Session},
    settings::Settings,
    sources::Sources,
};

/// How long a bare activation waits before it connects. Playing a chosen
/// station arrives as an activation followed by a `Load`; without the wait the
/// previous station would be heard first.
const RESUME_DELAY: Duration = Duration::from_millis(300);

/// How long a choice must stand before it is connected to, if the one before
/// it was not even playing yet.
const SETTLE_DELAY: Duration = Duration::from_millis(400);

/// How long to keep trying the first station. After a start the network may
/// take longer than someone who presses a button.
const NETWORK_WAIT: Duration = Duration::from_secs(20);
const NETWORK_RETRY: Duration = Duration::from_millis(500);
/// How long to wait for an address. While the network comes up, a question can
/// get lost, and its answer is then waited for much longer than it takes to
/// ask again.
const LOOKUP_TIME: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Radio {
    settings: Settings,
    sources: Arc<Sources>,
    library: Library,
    directory: Option<Directory>,
    /// Whether a station has answered yet, so that the network is there.
    online: AtomicBool,

    /// Set once in [`SourceHandler::started`] — see the note on that method
    /// in `batahola_plugin::handler` for why the other methods do not take
    /// one directly.
    ctx: OnceLock<PluginContext>,

    /// The currently active session, if this source has claimed the audio
    /// path. Locking spans real setup work (connecting, probing, creating
    /// the PipeWire node), which is why this is a `tokio::sync::Mutex`
    /// rather than `std`'s — holding it across an `.await` is exactly what
    /// it is for.
    session: Mutex<Option<Session>>,

    /// The number of the last [`Turn`] or interruption.
    turns: watch::Sender<u64>,
    /// The number of the last turn that is not finished, or 0.
    starting: Arc<AtomicU64>,
}

/// The right to connect to a station, until something else is asked for.
///
/// Connecting takes seconds, and someone looking for something to listen to
/// does not wait for each station. Only the last choice may play.
#[derive(Debug)]
struct Turn {
    number: u64,
    turns: watch::Receiver<u64>,
    starting: Arc<AtomicU64>,
}

impl Turn {
    /// `work`, or `None` as soon as something else is asked for.
    async fn unless_over<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut turns = self.turns.clone();
        tokio::select! {
            biased;
            _ = turns.wait_for(|last| *last != self.number) => None,
            result = work => Some(result),
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let _ =
            self.starting
                .compare_exchange(self.number, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Wait until the address of the server in `url` can be looked up, or until
/// `deadline`.
async fn wait_for_address(url: &str, deadline: Instant) {
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    else {
        return;
    };
    let start = Instant::now();
    while Instant::now() < deadline {
        let lookup = tokio::net::lookup_host((host.as_str(), 0));
        if let Ok(Ok(_)) = tokio::time::timeout(LOOKUP_TIME, lookup).await {
            tracing::info!(%host, waited = ?start.elapsed(), "the network is there");
            return;
        }
        tracing::debug!(%host, "no address yet");
        tokio::time::sleep(NETWORK_RETRY).await;
    }
}

#[derive(Debug)]
pub struct RadioHandler {
    radio: Arc<Radio>,
    renderer: Option<Arc<Renderer>>,
}

impl Radio {
    fn context(&self, source: &SourceId) -> Result<&PluginContext> {
        self.ctx.get().ok_or_else(|| Error::Unsupported {
            source_id: source.clone(),
            capability: "activate (not yet registered)",
        })
    }

    fn configured(&self, id: &str) -> Option<Station> {
        self.settings
            .stations
            .iter()
            .find(|station| station.id == id)
            .map(Station::from)
    }

    /// A station known here, without asking the directory.
    fn known(&self, id: &str) -> Option<Station> {
        self.configured(id)
            .or_else(|| self.library.find(id))
            .or_else(|| self.directory.as_ref()?.seen(id))
    }

    async fn station(&self, id: &str) -> Result<Station> {
        if let Some(station) = self.known(id) {
            return Ok(station);
        }
        let found = match &self.directory {
            Some(directory) => directory.lookup(id).await?,
            None => None,
        };
        found.ok_or_else(|| Error::UnknownItem(id.to_owned()))
    }

    /// The station to (re)start with when nothing named one explicitly:
    /// whatever last played, falling back to the first there is.
    fn default_station(&self) -> Option<Station> {
        self.library
            .last()
            .and_then(|id| self.known(&id))
            .or_else(|| self.settings.stations.first().map(Station::from))
            .or_else(|| self.library.stations().into_iter().next())
    }

    async fn report(&self, source: &SourceId, status: PlaybackStatus) {
        if let Some(context) = self.ctx.get()
            && let Err(err) = context.report_status(source, status).await
        {
            tracing::warn!(%err, ?status, "report_status failed");
        }
    }

    /// Get `station` ready. If a directory station does not answer at the
    /// address known here, it may have moved: ask for the current one and try
    /// that.
    async fn prepare(&self, station: Station) -> Result<Prepared> {
        let error = match Prepared::new(station.clone(), &self.settings).await {
            Ok(prepared) => return Ok(prepared),
            Err(error) => error,
        };
        let Some(directory) = &self.directory else {
            return Err(error);
        };
        match directory.lookup(&station.id).await {
            Ok(Some(current)) if current.url != station.url => {
                tracing::info!(station = %station.id, "station moved, trying its new address");
                let moved = Station {
                    url: current.url,
                    ..station
                };
                Prepared::new(moved, &self.settings).await
            }
            _ => Err(error),
        }
    }

    /// Like [`Self::prepare`], but until the first station has answered, wait
    /// for the network for up to `patience`.
    async fn prepare_patiently(&self, station: Station, patience: Duration) -> Result<Prepared> {
        let deadline = Instant::now() + patience;
        loop {
            if !self.online.load(Ordering::Relaxed) {
                wait_for_address(&station.url, deadline).await;
            }
            match self.prepare(station.clone()).await {
                Ok(prepared) => {
                    self.online.store(true, Ordering::Relaxed);
                    return Ok(prepared);
                }
                Err(error) if self.online.load(Ordering::Relaxed) || Instant::now() >= deadline => {
                    return Err(error);
                }
                Err(error) => {
                    tracing::info!(%error, "the network may not be up yet; trying again");
                }
            }
            tokio::time::sleep(NETWORK_RETRY).await;
        }
    }

    /// End the turn under way, if any.
    fn interrupt(&self) {
        self.turns.send_modify(|last| *last += 1);
    }

    /// End the turn under way, if any, and begin another.
    fn turn(&self) -> Turn {
        let mut number = 0;
        self.turns.send_modify(|last| {
            *last += 1;
            number = *last;
            self.starting.store(number, Ordering::Relaxed);
        });
        Turn {
            number,
            turns: self.turns.subscribe(),
            starting: Arc::clone(&self.starting),
        }
    }

    /// Whether a station is about to play.
    fn is_starting(&self) -> bool {
        self.starting.load(Ordering::Relaxed) == *self.turns.borrow()
    }

    /// Replace whatever plays with `station`. The old session fades out only
    /// once the new one is ready to play, so a station that cannot be reached
    /// leaves the current one playing.
    ///
    /// Does nothing, successfully, once `turn` is over.
    async fn play(&self, source: &SourceId, station: Station, turn: &Turn) -> Result<()> {
        let context = self.context(source)?;
        let Some(mut session) = turn.unless_over(self.session.lock()).await else {
            return Ok(());
        };
        if session.is_none() {
            self.report(source, PlaybackStatus::Buffering).await;
        }
        let name = station.name.clone();
        let playing = session
            .as_ref()
            .is_some_and(|session| !session.is_stopped());
        let Some(prepared) = turn
            .unless_over(self.prepare_patiently(station, NETWORK_WAIT))
            .await
        else {
            tracing::info!(station = %name, "something else was chosen meanwhile");
            return Ok(());
        };
        // Not to be interrupted from here on: it is short, and leaves the
        // daemon with a node that exists.
        let started = match prepared {
            Ok(prepared) => {
                let previous = session.as_ref();
                Session::start(
                    context,
                    source,
                    &self.sources,
                    &self.settings,
                    prepared,
                    previous,
                )
                .await
            }
            Err(err) => Err(err),
        };
        match started {
            Ok(started) => {
                self.library.played(&started.station);
                *session = Some(started);
                self.report(source, PlaybackStatus::Playing).await;
                Ok(())
            }
            Err(err) => {
                tracing::warn!(%err, "station did not start");
                // Read by a person who picked this station, not by someone
                // debugging an audio backend.
                let err = Error::Unavailable(match err {
                    Error::Audio(cause) => format!("{name} does not play: {cause}"),
                    other => format!("{name} does not play: {other}"),
                });
                match session.as_mut() {
                    None => self.report(source, PlaybackStatus::Stopped).await,
                    // It failed after the current one had faded out already.
                    Some(session) if playing && session.is_stopped() => session.resume(),
                    Some(_) => {}
                }
                Err(err)
            }
        }
    }
}

impl RadioHandler {
    /// Must be called on a Tokio runtime. `state` is the directory to keep
    /// things in.
    #[must_use]
    pub fn new(settings: Settings, state: &Path) -> Self {
        let sources = Arc::new(Sources::new(descriptor::descriptor(&settings.display_name)));
        let renderer = settings.renderer.enabled.then(|| {
            Arc::new(Renderer::new(
                settings.renderer.clone(),
                session::decode_settings(&settings),
                Arc::clone(&sources),
                state.to_owned(),
            ))
        });
        Self {
            radio: Arc::new(Radio {
                directory: Directory::new(&settings),
                library: Library::open(state.join("stations.json")),
                online: AtomicBool::new(false),
                settings,
                sources,
                ctx: OnceLock::new(),
                session: Mutex::new(None),
                // Not 0, which would be a turn that is starting.
                turns: watch::Sender::new(1),
                starting: Arc::default(),
            }),
            renderer,
        }
    }

    /// The renderer, if there is one, so that it can say goodbye at the end.
    #[must_use]
    pub fn network_renderer(&self) -> Option<Arc<Renderer>> {
        self.renderer.clone()
    }

    /// The renderer, if `source` is what it plays.
    fn renderer(&self, source: &SourceId) -> Option<&Renderer> {
        self.renderer
            .as_deref()
            .filter(|_| source.as_str() == renderer::SOURCE)
    }
}

fn writable(path: &str) -> Result<()> {
    if path == catalogue::MY_STATIONS {
        Ok(())
    } else {
        Err(Error::InvalidItem(format!("{path} cannot be changed")))
    }
}

#[async_trait]
impl SourceHandler for RadioHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        self.radio.sources.all().await
    }

    async fn started(&self, context: PluginContext) {
        if let Some(renderer) = &self.renderer {
            renderer.started(&context).await;
        }
        // Fails on a re-registration; the first context stays valid.
        let _ = self.radio.ctx.set(context);
    }

    /// Resume the last station, in the background: connecting takes seconds,
    /// and a `Load` for another station may be right behind.
    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            return renderer.activate(cause);
        }
        self.radio.context(source)?;
        if self.radio.is_starting() || self.radio.session.lock().await.is_some() {
            // Already holding the path: `Load` (not a bare re-activation) is
            // how a different station gets chosen — see the module docs.
            return Ok(());
        }
        let Some(station) = self.radio.default_station() else {
            return Err(Error::InvalidItem(
                "no station has been chosen yet".to_owned(),
            ));
        };

        tracing::info!(%source, station = %station.id, ?cause, "activating");
        let (radio, source) = (Arc::clone(&self.radio), source.clone());
        let turn = radio.turn();
        tokio::spawn(async move {
            let wait = tokio::time::sleep(RESUME_DELAY);
            if turn.unless_over(wait).await.is_some() {
                let _ = radio.play(&source, station, &turn).await;
            }
        });
        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            renderer.deactivate();
            return Ok(());
        }
        tracing::info!(%source, "deactivating");
        self.radio.interrupt();
        // Dropping the session stops its decode thread and, via
        // `PlaybackNode`'s own `Drop`, tears the PipeWire node down.
        *self.radio.session.lock().await = None;
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            renderer.play();
            return Ok(());
        }
        if self.radio.is_starting() {
            return Ok(());
        }
        let mut session = self.radio.session.lock().await;
        if let Some(session) = session.as_mut() {
            if session.is_stopped() {
                session.resume();
            }
            self.radio.report(source, PlaybackStatus::Playing).await;
            Ok(())
        } else {
            // Nothing was activated yet; behave like activation followed by
            // play rather than refusing a call a control surface has every
            // reason to expect will work.
            drop(session);
            self.activate(source, ActivationCause::UserSelected).await
        }
    }

    /// A live stream has no pause; the nearest thing is to stop, and `play`
    /// joins it again where it is by then.
    async fn pause(&self, source: &SourceId) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            renderer.pause();
            return Ok(());
        }
        self.stop(source).await
    }

    async fn stop(&self, source: &SourceId) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            renderer.stop();
            return Ok(());
        }
        self.radio.interrupt();
        if let Some(session) = self.radio.session.lock().await.as_ref() {
            session.stop_decode();
        }
        self.radio.report(source, PlaybackStatus::Stopped).await;
        Ok(())
    }

    async fn next(&self, source: &SourceId) -> Result<()> {
        let renderer = self.renderer(source).ok_or_else(|| Error::Unsupported {
            source_id: source.clone(),
            capability: "next",
        })?;
        renderer.next();
        Ok(())
    }

    async fn previous(&self, source: &SourceId) -> Result<()> {
        let renderer = self.renderer(source).ok_or_else(|| Error::Unsupported {
            source_id: source.clone(),
            capability: "previous",
        })?;
        renderer.previous();
        Ok(())
    }

    async fn seek(&self, source: &SourceId, position: Duration) -> Result<()> {
        let renderer = self.renderer(source).ok_or_else(|| Error::Unsupported {
            source_id: source.clone(),
            capability: "seek",
        })?;
        renderer.seek(source, position)
    }

    async fn position(&self, source: &SourceId) -> Result<Duration> {
        Ok(self
            .renderer(source)
            .map(Renderer::position)
            .unwrap_or_default())
    }

    async fn load(&self, source: &SourceId, track: &TrackId) -> Result<()> {
        if let Some(renderer) = self.renderer(source) {
            return renderer.load(track.as_str()).await;
        }
        // Connecting is hard work for a small processor. Someone who has
        // chosen again already may do so once more.
        let hurried = self.radio.is_starting();
        let turn = self.radio.turn();
        // Found before `context`: an unknown station is a request error that
        // has nothing to do with whether registration has completed, and
        // should be reported as such rather than masked by it.
        let found = turn.unless_over(self.radio.station(track.as_str())).await;
        let Some(found) = found else {
            return Ok(());
        };
        let station = match found {
            Ok(station) => station,
            Err(err) => {
                if self.radio.session.lock().await.is_none() {
                    self.radio.report(source, PlaybackStatus::Stopped).await;
                }
                return Err(err);
            }
        };
        self.radio.context(source)?;

        tracing::info!(%source, station = %station.id, "loading");
        if hurried {
            let settled = turn.unless_over(tokio::time::sleep(SETTLE_DELAY)).await;
            if settled.is_none() {
                return Ok(());
            }
        }
        self.radio.play(source, station, &turn).await
    }

    async fn browse(&self, source: &SourceId, path: &str) -> Result<Vec<TrackMetadata>> {
        if let Some(renderer) = self.renderer(source) {
            return renderer.browse(source, path).await;
        }
        catalogue::browse(
            source,
            &self.radio.settings.stations,
            &self.radio.library,
            self.radio.directory.as_ref(),
            path,
        )
        .await
    }

    async fn search(
        &self,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>> {
        catalogue::search(
            source,
            &self.radio.settings.stations,
            &self.radio.library,
            self.radio.directory.as_ref(),
            query,
            limit,
        )
        .await
    }

    async fn add_item(
        &self,
        _source: &SourceId,
        path: &str,
        item: &TrackMetadata,
    ) -> Result<TrackId> {
        writable(path)?;
        let id = if let Some(id) = &item.id {
            let station = self.radio.station(id.as_str()).await?;
            self.radio.library.add(station)?
        } else {
            self.radio.library.add_custom(
                item.title.as_deref().unwrap_or_default(),
                item.url.as_deref().unwrap_or_default(),
            )?
        };
        Ok(TrackId::new(id))
    }

    async fn update_item(
        &self,
        _source: &SourceId,
        path: &str,
        item: &TrackId,
        changes: &TrackMetadata,
    ) -> Result<()> {
        writable(path)?;
        self.radio.library.update(
            item.as_str(),
            changes.title.as_deref(),
            changes.url.as_deref(),
        )
    }

    async fn remove_item(&self, _source: &SourceId, path: &str, item: &TrackId) -> Result<()> {
        writable(path)?;
        self.radio.library.remove(item.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{scratch, station};
    use crate::settings::RendererSettings;

    /// A radio without a directory, so that no test asks a real one.
    fn radio(name: &str) -> RadioHandler {
        let settings = Settings {
            directory_servers: Vec::new(),
            renderer: RendererSettings {
                enabled: false,
                ..RendererSettings::default()
            },
            ..Settings::default()
        };
        RadioHandler::new(
            settings,
            scratch(&format!("handler-{name}")).parent().unwrap(),
        )
    }

    fn source() -> SourceId {
        SourceId::new(descriptor::RADIO_SOURCE)
    }

    #[tokio::test]
    async fn activate_before_started_reports_unsupported_not_a_crash() {
        let err = radio("early")
            .activate(&source(), ActivationCause::UserSelected)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Unsupported { .. }));
    }

    #[tokio::test]
    async fn stop_and_deactivate_without_a_session_are_no_op_successes() {
        let handler = radio("idle");
        assert!(handler.stop(&source()).await.is_ok());
        assert!(handler.deactivate(&source()).await.is_ok());
    }

    #[tokio::test]
    async fn only_the_first_station_is_tried_again() {
        let radio = radio("network").radio;
        // Nothing listens there any more.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let station = Station {
            url: format!("http://{}/", gone.local_addr().unwrap()),
            ..crate::library::tests::station("gone", "Gone")
        };
        drop(gone);
        let took = async |patience| {
            let start = Instant::now();
            let result = radio.prepare_patiently(station.clone(), patience).await;
            assert!(result.is_err());
            start.elapsed()
        };
        assert!(took(Duration::from_millis(600)).await >= Duration::from_millis(600));
        radio.online.store(true, Ordering::Relaxed);
        assert!(took(Duration::from_secs(20)).await < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn only_the_last_choice_counts() {
        let handler = radio("turns");
        assert!(!handler.radio.is_starting());

        // Accepts connections and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let station = Station {
            url: format!("http://{}/", silent.local_addr().unwrap()),
            ..crate::library::tests::station("silent", "Silent")
        };
        let first = handler.radio.turn();
        let connecting = first.unless_over(handler.radio.prepare(station));
        let chosen_again = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            handler.radio.turn()
        };
        let both = async { tokio::join!(connecting, chosen_again) };
        let (prepared, second) = tokio::time::timeout(Duration::from_secs(1), both)
            .await
            .expect("the first choice is still connecting");
        assert!(prepared.is_none());

        drop(first);
        assert!(handler.radio.is_starting(), "the second is");
        assert_eq!(second.unless_over(async { 1 }).await, Some(1));

        handler.stop(&source()).await.unwrap();
        assert!(!handler.radio.is_starting());
        assert_eq!(second.unless_over(async { 1 }).await, None);
    }

    #[tokio::test]
    async fn sources_reports_one_descriptor() {
        let sources = radio("sources").sources().await;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, descriptor::RADIO_SOURCE);
    }

    #[tokio::test]
    async fn load_of_an_unknown_station_is_rejected_before_touching_the_bus() {
        let err = radio("unknown")
            .load(&source(), &TrackId::new("nope"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::UnknownItem(_)));
    }

    #[tokio::test]
    async fn a_station_can_be_entered_renamed_and_removed() {
        let handler = radio("edit");
        let my = catalogue::MY_STATIONS;
        let item = TrackMetadata {
            title: Some("Mine".into()),
            url: Some("http://example.invalid/a".into()),
            ..TrackMetadata::default()
        };
        let id = handler.add_item(&source(), my, &item).await.unwrap();

        let changes = TrackMetadata {
            title: Some("Ours".into()),
            ..TrackMetadata::default()
        };
        handler
            .update_item(&source(), my, &id, &changes)
            .await
            .unwrap();
        let listed = handler.browse(&source(), my).await.unwrap();
        assert_eq!(listed[0].title.as_deref(), Some("Ours"));
        assert_eq!(listed[0].url, item.url);

        handler.remove_item(&source(), my, &id).await.unwrap();
        assert!(handler.browse(&source(), my).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_users_list_can_be_changed() {
        let handler = radio("readonly");
        let err = handler
            .add_item(&source(), "/popular", &TrackMetadata::default())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidItem(_)));
    }

    #[tokio::test]
    async fn the_last_station_is_the_default_then_the_first() {
        let handler = radio("default");
        assert!(handler.radio.default_station().is_none());
        let library = &handler.radio.library;
        library.add(station("rb:1", "One")).unwrap();
        library.add(station("rb:2", "Two")).unwrap();
        assert_eq!(handler.radio.default_station().unwrap().id, "rb:1");
        library.played(&station("rb:2", "Two"));
        assert_eq!(handler.radio.default_station().unwrap().id, "rb:2");
    }
}
