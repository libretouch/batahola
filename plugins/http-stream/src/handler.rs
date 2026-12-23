//! [`SourceHandler`] implementation for the `radio` internet-stream source.
//!
//! One source, many stations: see the "catalogue versus source list" note in
//! `docs/ARCHITECTURE.md`. `Load` picks which station plays;
//! `Activate`/`Deactivate` claim and release the audio path; `Play`/`Stop`
//! pause and resume without tearing the PipeWire node down. The actual
//! decode-and-play machinery lives in [`crate::session`].

use std::{
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, OnceLock, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use batahola_core::{
    ActivationCause, Error, PlaybackStatus, Result, SourceId, TrackId, TrackMetadata,
};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};
use tokio::{sync::Mutex, task::AbortHandle};

use crate::{
    catalogue, descriptor,
    directory::Directory,
    library::{Library, Station},
    session::Session,
    settings::Settings,
};

/// How long a bare activation waits before it connects. Playing a chosen
/// station arrives as an activation followed by a `Load`; without the wait the
/// previous station would be heard first.
const RESUME_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug)]
struct Radio {
    settings: Settings,
    library: Library,
    directory: Option<Directory>,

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
}

#[derive(Debug)]
pub struct RadioHandler {
    radio: Arc<Radio>,
    /// A resume under way in the background; whatever is asked for next
    /// replaces it.
    resuming: StdMutex<Option<AbortHandle>>,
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

    async fn connect(&self, source: &SourceId, station: &Station) -> Result<Session> {
        Session::start(
            self.context(source)?,
            source,
            &self.settings.display_name,
            station.clone(),
            &self.settings,
        )
        .await
    }

    /// Start `station`. If a directory station does not answer at the address
    /// known here, it may have moved: ask for the current one and try that.
    async fn start(&self, source: &SourceId, station: Station) -> Result<Session> {
        let error = match self.connect(source, &station).await {
            Ok(session) => return Ok(session),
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
                self.connect(source, &moved).await
            }
            _ => Err(error),
        }
    }

    /// Replace whatever plays with `station`. The old session goes only once
    /// the new one has announced its node, so a station that cannot be
    /// reached leaves the current one playing.
    async fn play(
        &self,
        source: &SourceId,
        station: Station,
        session: &mut Option<Session>,
    ) -> Result<()> {
        if session.is_none() {
            self.report(source, PlaybackStatus::Buffering).await;
        }
        let name = station.name.clone();
        match self.start(source, station).await {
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
                if session.is_none() {
                    self.report(source, PlaybackStatus::Stopped).await;
                }
                Err(err)
            }
        }
    }
}

impl RadioHandler {
    #[must_use]
    pub fn new(settings: Settings, state_file: PathBuf) -> Self {
        Self {
            radio: Arc::new(Radio {
                directory: Directory::new(&settings),
                library: Library::open(state_file),
                settings,
                ctx: OnceLock::new(),
                session: Mutex::new(None),
            }),
            resuming: StdMutex::new(None),
        }
    }

    fn set_resuming(&self, next: Option<AbortHandle>) {
        let previous = std::mem::replace(
            &mut *self.resuming.lock().unwrap_or_else(PoisonError::into_inner),
            next,
        );
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    fn is_resuming(&self) -> bool {
        self.resuming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|resuming| !resuming.is_finished())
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
        vec![descriptor::descriptor(&self.radio.settings.display_name)]
    }

    async fn started(&self, context: PluginContext) {
        // `OnceLock::set` only fails if `started` runs twice; the SDK calls
        // it once, so a hypothetical later call is silently ignored rather
        // than panicking the plugin — same as `plugins/aux`.
        let _ = self.radio.ctx.set(context);
    }

    /// Resume the last station, in the background: connecting takes seconds,
    /// and a `Load` for another station may be right behind.
    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> Result<()> {
        self.radio.context(source)?;
        if self.is_resuming() || self.radio.session.lock().await.is_some() {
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
        let task = tokio::spawn(async move {
            tokio::time::sleep(RESUME_DELAY).await;
            let mut session = radio.session.lock().await;
            if session.is_none() {
                let _ = radio.play(&source, station, &mut session).await;
            }
        });
        self.set_resuming(Some(task.abort_handle()));
        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> Result<()> {
        tracing::info!(%source, "deactivating");
        self.set_resuming(None);
        // Dropping the session stops its decode thread and, via
        // `PlaybackNode`'s own `Drop`, tears the PipeWire node down.
        *self.radio.session.lock().await = None;
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> Result<()> {
        if self.is_resuming() {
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
        self.stop(source).await
    }

    async fn stop(&self, source: &SourceId) -> Result<()> {
        self.set_resuming(None);
        if let Some(session) = self.radio.session.lock().await.as_ref() {
            session.stop_decode();
        }
        self.radio.report(source, PlaybackStatus::Stopped).await;
        Ok(())
    }

    async fn load(&self, source: &SourceId, track: &TrackId) -> Result<()> {
        self.set_resuming(None);
        // Found before `context`: an unknown station is a request error that
        // has nothing to do with whether registration has completed, and
        // should be reported as such rather than masked by it.
        let station = match self.radio.station(track.as_str()).await {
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
        let mut session = self.radio.session.lock().await;
        self.radio.play(source, station, &mut session).await
    }

    async fn browse(&self, source: &SourceId, path: &str) -> Result<Vec<TrackMetadata>> {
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

    /// A radio without a directory, so that no test asks a real one.
    fn radio(name: &str) -> RadioHandler {
        let settings = Settings {
            directory_servers: Vec::new(),
            ..Settings::default()
        };
        RadioHandler::new(settings, scratch(&format!("handler-{name}")))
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
