//! [`SourceHandler`] implementation for the `radio` internet-stream source.
//!
//! One source, many stations: see the "catalogue versus source list" note in
//! `docs/ARCHITECTURE.md`. `Load` picks which configured station plays;
//! `Activate`/`Deactivate` claim and release the audio path; `Play`/`Stop`
//! pause and resume without tearing the PipeWire node down. The actual
//! decode-and-play machinery lives in [`crate::session`].

use std::sync::OnceLock;

use async_trait::async_trait;
use batahola_core::{ActivationCause, Error, Result, SourceId, TrackId, TrackMetadata};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::{PluginContext, SourceHandler};
use tokio::sync::Mutex;

use crate::{catalogue, descriptor, session::Session, settings::Settings};

#[derive(Debug)]
pub struct RadioHandler {
    settings: Settings,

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

    /// The last station this source played, so re-activating without an
    /// explicit `Load` (a hardware "select this input" button, or last-wins
    /// routing bringing it back) resumes what was on rather than always
    /// restarting the first configured station.
    last_station: Mutex<Option<String>>,
}

impl RadioHandler {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            ctx: OnceLock::new(),
            session: Mutex::new(None),
            last_station: Mutex::new(None),
        }
    }

    fn context(&self, source: &SourceId) -> Result<&PluginContext> {
        self.ctx.get().ok_or_else(|| Error::Unsupported {
            source_id: source.clone(),
            capability: "activate (not yet registered)",
        })
    }

    /// The station to (re)start with when nothing named one explicitly:
    /// whatever last played, falling back to the first configured station.
    async fn default_station(&self) -> Option<crate::settings::StationConfig> {
        if let Some(id) = self.last_station.lock().await.clone()
            && let Some(station) = self.settings.station(&id)
        {
            return Some(station.clone());
        }
        self.settings.stations.first().cloned()
    }
}

#[async_trait]
impl SourceHandler for RadioHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        vec![descriptor::descriptor(&self.settings.display_name)]
    }

    async fn started(&self, context: PluginContext) {
        // `OnceLock::set` only fails if `started` runs twice; the SDK calls
        // it once, so a hypothetical later call is silently ignored rather
        // than panicking the plugin — same as `plugins/aux`.
        let _ = self.ctx.set(context);
    }

    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> Result<()> {
        let context = self.context(source)?;
        let mut session = self.session.lock().await;
        if session.is_some() {
            // Already holding the path: `Load` (not a bare re-activation) is
            // how a different station gets chosen — see the module docs.
            return Ok(());
        }

        let Some(station) = self.default_station().await else {
            return Err(Error::Audio(format!(
                "{source}: no stations configured; add one to http_stream.toml"
            )));
        };

        tracing::info!(%source, station = %station.id, ?cause, "activating");
        let started = Session::start(
            context,
            source,
            &self.settings.display_name,
            station.clone(),
            &self.settings,
        )
        .await?;
        *self.last_station.lock().await = Some(station.id);
        *session = Some(started);
        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> Result<()> {
        tracing::info!(%source, "deactivating");
        // Dropping the session stops its decode thread and, via
        // `PlaybackNode`'s own `Drop`, tears the PipeWire node down.
        *self.session.lock().await = None;
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> Result<()> {
        let mut session = self.session.lock().await;
        if let Some(session) = session.as_mut() {
            session.resume();
            Ok(())
        } else {
            // Nothing was activated yet; behave like activation followed by
            // play rather than refusing a call a control surface has every
            // reason to expect will work.
            drop(session);
            self.activate(source, ActivationCause::UserSelected).await
        }
    }

    async fn stop(&self, source: &SourceId) -> Result<()> {
        let session = self.session.lock().await;
        let Some(session) = session.as_ref() else {
            return Err(unsupported(source, "stop"));
        };
        session.stop_decode();
        Ok(())
    }

    async fn load(&self, source: &SourceId, track: &TrackId) -> Result<()> {
        // Checked before `context`: an unknown station is a request error
        // that has nothing to do with whether registration has completed,
        // and should be reported as such rather than masked by it.
        let Some(station) = self.settings.station(track.as_str()).cloned() else {
            return Err(Error::Audio(format!("{source}: no such station `{track}`")));
        };
        let context = self.context(source)?;

        tracing::info!(%source, station = %station.id, "loading");
        // Held across `Session::start` (real network I/O), same as
        // `activate` — otherwise a concurrent `Load`/`Activate` could both
        // start a session and race on which one this source ends up with.
        let mut session = self.session.lock().await;
        let started = Session::start(
            context,
            source,
            &self.settings.display_name,
            station.clone(),
            &self.settings,
        )
        .await?;
        *self.last_station.lock().await = Some(station.id);
        // The old session, if any, drops here — after the new one has
        // already announced its node, so the source is never left without
        // one mid-switch.
        *session = Some(started);
        Ok(())
    }

    async fn browse(&self, source: &SourceId, path: &str) -> Result<Vec<TrackMetadata>> {
        Ok(catalogue::browse(source, &self.settings.stations, path))
    }

    async fn search(
        &self,
        source: &SourceId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<TrackMetadata>> {
        Ok(catalogue::search(
            source,
            &self.settings.stations,
            query,
            limit,
        ))
    }
}

fn unsupported(source: &SourceId, capability: &'static str) -> Error {
    Error::Unsupported {
        source_id: source.clone(),
        capability,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn context_is_absent_until_started_runs() {
        let handler = RadioHandler::new(Settings::default());
        assert!(
            handler
                .context(&SourceId::new(descriptor::RADIO_SOURCE))
                .is_err()
        );
    }

    #[tokio::test]
    async fn activate_before_started_reports_unsupported_not_a_crash() {
        let handler = RadioHandler::new(Settings::default());
        let err = handler
            .activate(
                &SourceId::new(descriptor::RADIO_SOURCE),
                ActivationCause::UserSelected,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Unsupported { .. }));
    }

    #[tokio::test]
    async fn stop_without_an_active_session_reports_unsupported() {
        let handler = RadioHandler::new(Settings::default());
        let err = handler
            .stop(&SourceId::new(descriptor::RADIO_SOURCE))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Unsupported { .. }));
    }

    #[tokio::test]
    async fn deactivate_without_a_session_is_a_no_op_success() {
        let handler = RadioHandler::new(Settings::default());
        assert!(
            handler
                .deactivate(&SourceId::new(descriptor::RADIO_SOURCE))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn sources_reports_one_descriptor() {
        let handler = RadioHandler::new(Settings::default());
        let sources = handler.sources().await;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, descriptor::RADIO_SOURCE);
    }

    #[tokio::test]
    async fn browse_and_search_work_without_any_session_at_all() {
        let mut settings = Settings::default();
        settings.stations.push(crate::settings::StationConfig {
            id: "a".into(),
            name: "Station A".into(),
            url: "http://example.invalid/a".into(),
            genre: None,
        });
        let handler = RadioHandler::new(settings);
        let source = SourceId::new(descriptor::RADIO_SOURCE);

        let listed = handler.browse(&source, "").await.unwrap();
        assert_eq!(listed.len(), 1);

        let found = handler.search(&source, "station", 10).await.unwrap();
        assert_eq!(found.len(), 1);
    }

    #[tokio::test]
    async fn load_of_an_unknown_station_is_rejected_before_touching_the_bus() {
        let handler = RadioHandler::new(Settings::default());
        let err = handler
            .load(
                &SourceId::new(descriptor::RADIO_SOURCE),
                &TrackId::new("nope"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Audio(_)));
    }
}
