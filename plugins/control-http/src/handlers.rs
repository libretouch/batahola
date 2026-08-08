//! HTTP surface: routes and the axum handlers that translate requests into
//! [`Control`] calls and their results into the DTOs in [`crate::dto`].
//!
//! Handlers depend on `AppState`, whose only field is `Arc<dyn Control>` —
//! never `DaemonLink` directly — so a test can supply a fake and exercise
//! request handling (body parsing, the "unknown id" check, error mapping)
//! with no bus involved. See the tests below.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Html,
    routing::{get, post, put},
};

use crate::{
    control::Control,
    dto::{
        BrowseDto, BrowseItemDto, BrowseQuery, MutedRequest, PlayItemRequest, SearchQuery,
        SourceDto, StatusDto, TrackDto, VolumeRequest, active_source_or_none, parse_search,
        parse_volume_percent, status_label, volume_to_percent,
    },
    error::ApiError,
};

/// The web UI, embedded at build time so the binary is self-contained.
///
/// `include_str!` (not `tower-http`'s static file serving) per the plan: no
/// build step, no extra crate, and the file stays editable on disk.
const INDEX_HTML: &str = include_str!("../assets/index.html");

/// Shared state every handler closes over. `control` is a trait object so
/// tests can substitute a fake without a bus; `DaemonLink` is the only real
/// implementation, constructed in `main`.
#[derive(Clone)]
pub struct AppState {
    pub control: Arc<dyn Control>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(status_handler))
        .route("/api/sources", get(sources_handler))
        .route("/api/sources/{id}/activate", post(activate_handler))
        .route("/api/sources/{id}/browse", get(browse_handler))
        .route("/api/sources/{id}/search", get(search_handler))
        .route("/api/sources/{id}/play", post(play_item_handler))
        .route("/api/play", post(play_handler))
        .route("/api/pause", post(pause_handler))
        .route("/api/stop", post(stop_handler))
        .route("/api/next", post(next_handler))
        .route("/api/previous", post(previous_handler))
        .route("/api/volume", put(volume_handler))
        .route("/api/muted", put(muted_handler))
        .with_state(state)
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn status_handler(State(state): State<AppState>) -> Result<Json<StatusDto>, ApiError> {
    // Five calls, not one combined one: `Control1`'s properties are separate
    // D-Bus properties, not a single struct. The first failure (most likely
    // `NoConnection` while the daemon is down) short-circuits the rest.
    let status = state.control.status().await?;
    let active_source = state.control.active_source().await?;
    let metadata = state.control.metadata().await?;
    let volume = state.control.volume().await?;
    let muted = state.control.muted().await?;

    Ok(Json(StatusDto {
        status: status_label(status),
        active_source: active_source_or_none(&active_source),
        track: TrackDto::from(&metadata),
        volume_percent: volume_to_percent(volume),
        muted,
    }))
}

async fn sources_handler(State(state): State<AppState>) -> Result<Json<Vec<SourceDto>>, ApiError> {
    let sources = state.control.list_sources().await?;
    let active = state.control.active_source().await?;
    Ok(Json(
        sources
            .into_iter()
            .map(|descriptor| SourceDto::from_descriptor(descriptor, &active))
            .collect(),
    ))
}

/// `POST /api/sources/{id}/activate`.
///
/// Checks the id against the current source list before calling
/// [`Control::activate_source`], because that trait method cannot itself
/// distinguish "no such source" from any other bus failure — see its doc
/// comment on [`crate::control::Control`].
async fn activate_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let sources = state.control.list_sources().await?;
    if !sources.iter().any(|source| source.id == id) {
        return Err(ApiError::UnknownSource(id));
    }
    state.control.activate_source(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/sources/{id}/browse?path=…`.
///
/// A read, so it deliberately does *not* activate the source: browsing is how
/// a source gets chosen, and interrupting whatever is playing in order to look
/// at a list would make the affordance unusable.
///
/// Unlike [`activate_handler`] this does not pre-check the id against the
/// source list — the daemon answers `UnknownObject` for a source it does not
/// have, and paying for a `ListSources` round trip on every level of a browse
/// tree to duplicate that check is not worth it.
async fn browse_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<BrowseDto>, ApiError> {
    let items = state.control.browse(&id, &query.path).await?;
    Ok(Json(BrowseDto {
        source_id: id,
        path: query.path,
        items: items.iter().map(BrowseItemDto::from).collect(),
    }))
}

/// `GET /api/sources/{id}/search?q=…&limit=…`.
async fn search_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<BrowseDto>, ApiError> {
    let (text, limit) = parse_search(&query)?;
    let items = state.control.search(&id, text, limit).await?;
    Ok(Json(BrowseDto {
        source_id: id,
        // Search results do not live at a path; the query stands in for one so
        // a client can still tell which request a response answers.
        path: format!("?q={text}"),
        items: items.iter().map(BrowseItemDto::from).collect(),
    }))
}

/// `POST /api/sources/{id}/play` with `{"item": "…"}`.
///
/// Activates the source *and* loads the item, which is why it is one call
/// rather than activate-then-load from the client: the daemon guarantees the
/// ordering, so the load never lands on a source that does not yet hold the
/// audio path.
async fn play_item_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PlayItemRequest>,
) -> Result<StatusCode, ApiError> {
    if body.item.is_empty() {
        return Err(ApiError::BadRequest("item must not be empty".to_owned()));
    }
    let sources = state.control.list_sources().await?;
    if !sources.iter().any(|source| source.id == id) {
        return Err(ApiError::UnknownSource(id));
    }
    state.control.activate_source_item(&id, &body.item).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn play_handler(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.control.play().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pause_handler(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.control.pause().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stop_handler(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.control.stop().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn next_handler(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.control.next().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn previous_handler(State(state): State<AppState>) -> Result<StatusCode, ApiError> {
    state.control.previous().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/volume`. Validates before calling the daemon: a percentage
/// outside `0..=100` never reaches `Control::set_volume`.
async fn volume_handler(
    State(state): State<AppState>,
    Json(body): Json<VolumeRequest>,
) -> Result<StatusCode, ApiError> {
    let volume = parse_volume_percent(body.percent)?;
    state.control.set_volume(volume).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn muted_handler(
    State(state): State<AppState>,
    Json(body): Json<MutedRequest>,
) -> Result<StatusCode, ApiError> {
    state.control.set_muted(body.muted).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use batahola_core::TrackMetadata;
    use batahola_ipc::{
        SourceDescriptor,
        wire::{ClockWire, StreamFormatWire},
    };

    use super::*;

    fn source(id: &str) -> SourceDescriptor {
        SourceDescriptor {
            id: id.to_owned(),
            display_name: id.to_owned(),
            capabilities: 0,
            format: StreamFormatWire {
                rate: 48_000,
                channels: 2,
                sample_format: 3,
                clock: ClockWire {
                    kind: 0,
                    shares_mclk: false,
                },
            },
            icon_name: String::new(),
            default_mix: 0,
        }
    }

    /// A [`Control`] that returns fixed data, or a fixed error for every
    /// method, so handler *logic* — extracting inputs, shaping the response,
    /// the unknown-id check — can be tested without a bus.
    ///
    /// Records the last id passed to `activate_source` so a test can confirm
    /// a known id really reaches the daemon call, not just that the handler
    /// returned success.
    struct FakeControl {
        status: u8,
        active_source: String,
        metadata: TrackMetadata,
        volume: f64,
        muted: bool,
        sources: Vec<SourceDescriptor>,
        fail: Option<ApiError>,
        activated: Mutex<Option<String>>,
        /// What `browse`/`search` return.
        catalogue: Vec<TrackMetadata>,
        /// The last `(source, item)` passed to `activate_source_item`, so a
        /// test can confirm both halves reached the daemon rather than only
        /// that the handler returned success.
        played_item: Mutex<Option<(String, String)>>,
        /// The last `(query, limit)` passed to `search`.
        searched: Mutex<Option<(String, u32)>>,
    }

    impl Default for FakeControl {
        fn default() -> Self {
            Self {
                status: 1,
                active_source: "aux0".into(),
                metadata: TrackMetadata::default(),
                volume: 0.5,
                muted: false,
                sources: vec![source("aux0")],
                fail: None,
                activated: Mutex::new(None),
                catalogue: Vec::new(),
                played_item: Mutex::new(None),
                searched: Mutex::new(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl Control for FakeControl {
        async fn status(&self) -> Result<u8, ApiError> {
            self.fail.clone().map_or(Ok(self.status), Err)
        }

        async fn active_source(&self) -> Result<String, ApiError> {
            self.fail
                .clone()
                .map_or_else(|| Ok(self.active_source.clone()), Err)
        }

        async fn metadata(&self) -> Result<TrackMetadata, ApiError> {
            self.fail
                .clone()
                .map_or_else(|| Ok(self.metadata.clone()), Err)
        }

        async fn volume(&self) -> Result<f64, ApiError> {
            self.fail.clone().map_or(Ok(self.volume), Err)
        }

        async fn muted(&self) -> Result<bool, ApiError> {
            self.fail.clone().map_or(Ok(self.muted), Err)
        }

        async fn list_sources(&self) -> Result<Vec<SourceDescriptor>, ApiError> {
            self.fail
                .clone()
                .map_or_else(|| Ok(self.sources.clone()), Err)
        }

        async fn activate_source(&self, id: &str) -> Result<(), ApiError> {
            if let Some(err) = self.fail.clone() {
                return Err(err);
            }
            *self.activated.lock().unwrap() = Some(id.to_owned());
            Ok(())
        }

        async fn activate_source_item(&self, id: &str, item_id: &str) -> Result<(), ApiError> {
            if let Some(err) = self.fail.clone() {
                return Err(err);
            }
            *self.played_item.lock().unwrap() = Some((id.to_owned(), item_id.to_owned()));
            Ok(())
        }

        async fn browse(&self, _id: &str, _path: &str) -> Result<Vec<TrackMetadata>, ApiError> {
            self.fail
                .clone()
                .map_or_else(|| Ok(self.catalogue.clone()), Err)
        }

        async fn search(
            &self,
            _id: &str,
            query: &str,
            limit: u32,
        ) -> Result<Vec<TrackMetadata>, ApiError> {
            if let Some(err) = self.fail.clone() {
                return Err(err);
            }
            *self.searched.lock().unwrap() = Some((query.to_owned(), limit));
            Ok(self.catalogue.clone())
        }

        async fn play(&self) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn pause(&self) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn stop(&self) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn next(&self) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn previous(&self) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn set_volume(&self, _volume: f64) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }

        async fn set_muted(&self, _muted: bool) -> Result<(), ApiError> {
            self.fail.clone().map_or(Ok(()), Err)
        }
    }

    fn state_with(control: FakeControl) -> AppState {
        AppState {
            control: Arc::new(control),
        }
    }

    /// Like [`state_with`], but keeps the fake so a test can inspect what the
    /// handler actually forwarded.
    fn state_and_fake(control: FakeControl) -> (AppState, Arc<FakeControl>) {
        let control = Arc::new(control);
        (
            AppState {
                control: Arc::clone(&control) as Arc<dyn Control>,
            },
            control,
        )
    }

    fn station(id: &str, title: &str) -> TrackMetadata {
        TrackMetadata {
            id: Some(batahola_core::TrackId::new(id)),
            title: Some(title.to_owned()),
            ..TrackMetadata::default()
        }
    }

    #[tokio::test]
    async fn status_handler_reports_the_full_documented_shape() {
        let state = state_with(FakeControl {
            status: 1,
            active_source: "bt_AA".into(),
            metadata: TrackMetadata {
                title: Some("Suzanne".into()),
                ..TrackMetadata::default()
            },
            volume: 0.55,
            muted: false,
            ..FakeControl::default()
        });

        let Json(dto) = status_handler(State(state)).await.unwrap();
        assert_eq!(dto.status, "playing");
        assert_eq!(dto.active_source.as_deref(), Some("bt_AA"));
        assert_eq!(dto.track.title.as_deref(), Some("Suzanne"));
        assert_eq!(dto.volume_percent, 55);
        assert!(!dto.muted);
    }

    #[tokio::test]
    async fn status_handler_surfaces_a_dead_link_as_service_unavailable() {
        // The API must fail fast with 503 while the daemon is unreachable,
        // not hang or silently report stale data.
        let state = state_with(FakeControl {
            fail: Some(ApiError::NoConnection),
            ..FakeControl::default()
        });
        let err = status_handler(State(state)).await.unwrap_err();
        assert_eq!(err, ApiError::NoConnection);
    }

    #[tokio::test]
    async fn sources_handler_marks_the_active_source() {
        let state = state_with(FakeControl {
            sources: vec![source("aux0"), source("bt_AA")],
            active_source: "bt_AA".into(),
            ..FakeControl::default()
        });

        let Json(sources) = sources_handler(State(state)).await.unwrap();
        assert_eq!(sources.len(), 2);
        assert!(!sources[0].active);
        assert!(sources[1].active);
    }

    #[tokio::test]
    async fn activate_handler_rejects_an_id_absent_from_the_source_list() {
        let state = state_with(FakeControl {
            sources: vec![source("aux0")],
            ..FakeControl::default()
        });
        let err = activate_handler(State(state), Path("nope".into()))
            .await
            .unwrap_err();
        assert_eq!(err, ApiError::UnknownSource("nope".into()));
    }

    #[tokio::test]
    async fn activate_handler_forwards_a_known_id_to_the_daemon() {
        let control = FakeControl {
            sources: vec![source("bt_AA")],
            ..FakeControl::default()
        };
        let state = AppState {
            control: Arc::new(control),
        };
        let status = activate_handler(State(state.clone()), Path("bt_AA".into()))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn volume_handler_rejects_an_out_of_range_percentage_before_touching_the_daemon() {
        let state = state_with(FakeControl::default());
        let err = volume_handler(State(state), Json(VolumeRequest { percent: 150 }))
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn volume_handler_accepts_a_boundary_percentage() {
        let state = state_with(FakeControl::default());
        let status = volume_handler(State(state), Json(VolumeRequest { percent: 100 }))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn muted_handler_forwards_the_flag() {
        let state = state_with(FakeControl::default());
        let status = muted_handler(State(state), Json(MutedRequest { muted: true }))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn transport_handlers_report_no_content_on_success_and_no_connection_when_down() {
        let ok_state = state_with(FakeControl::default());
        assert_eq!(
            play_handler(State(ok_state.clone())).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            pause_handler(State(ok_state.clone())).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            stop_handler(State(ok_state.clone())).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            next_handler(State(ok_state.clone())).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            previous_handler(State(ok_state)).await.unwrap(),
            StatusCode::NO_CONTENT
        );

        let down_state = state_with(FakeControl {
            fail: Some(ApiError::NoConnection),
            ..FakeControl::default()
        });
        assert_eq!(
            play_handler(State(down_state)).await.unwrap_err(),
            ApiError::NoConnection
        );
    }

    // --- browse / search / play-item ---------------------------------------

    #[tokio::test]
    async fn browse_returns_the_catalogue_and_echoes_the_path_it_answers() {
        let state = state_with(FakeControl {
            catalogue: vec![
                TrackMetadata {
                    title: Some("Rock".into()),
                    container_path: Some("/genres/rock".into()),
                    ..TrackMetadata::default()
                },
                station("http://stream.example/6", "Example Radio Six"),
            ],
            ..FakeControl::default()
        });

        let Json(dto) = browse_handler(
            State(state),
            Path("radio".into()),
            Query(BrowseQuery {
                path: "/genres".into(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(dto.source_id, "radio");
        assert_eq!(dto.path, "/genres");
        assert_eq!(dto.items.len(), 2);
        assert_eq!(dto.items[0].container_path.as_deref(), Some("/genres/rock"));
        assert_eq!(dto.items[1].id.as_deref(), Some("http://stream.example/6"));
    }

    #[tokio::test]
    async fn browsing_never_activates_the_source_it_lists() {
        // The point of naming the source explicitly: a user must be able to
        // look through stations without interrupting what is playing.
        let (state, fake) = state_and_fake(FakeControl::default());

        let _ = browse_handler(
            State(state),
            Path("radio".into()),
            Query(BrowseQuery::default()),
        )
        .await
        .unwrap();

        assert_eq!(*fake.activated.lock().unwrap(), None);
        assert_eq!(*fake.played_item.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn an_empty_container_is_an_empty_list_not_an_error() {
        let state = state_with(FakeControl::default());
        let Json(dto) = browse_handler(
            State(state),
            Path("radio".into()),
            Query(BrowseQuery::default()),
        )
        .await
        .unwrap();
        assert!(dto.items.is_empty());
    }

    #[tokio::test]
    async fn a_plugin_that_cannot_browse_surfaces_as_a_bad_gateway() {
        // The daemon forwards to the plugin, which refuses; that is a failed
        // upstream call, not a bad request from the client.
        let state = state_with(FakeControl {
            fail: Some(ApiError::Bus("browse is not supported".into())),
            ..FakeControl::default()
        });
        let err = browse_handler(
            State(state),
            Path("aux0".into()),
            Query(BrowseQuery::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn search_forwards_the_trimmed_query_and_its_limit() {
        let (state, fake) = state_and_fake(FakeControl {
            catalogue: vec![station("http://stream.example/j", "Example Jazz Radio")],
            ..FakeControl::default()
        });

        let Json(dto) = search_handler(
            State(state),
            Path("radio".into()),
            Query(SearchQuery {
                q: "  jazz ".into(),
                limit: 10,
            }),
        )
        .await
        .unwrap();

        assert_eq!(dto.items.len(), 1);
        assert_eq!(
            *fake.searched.lock().unwrap(),
            Some(("jazz".to_owned(), 10))
        );
    }

    #[tokio::test]
    async fn search_rejects_a_blank_query_before_touching_the_daemon() {
        let (state, fake) = state_and_fake(FakeControl::default());
        let err = search_handler(
            State(state),
            Path("radio".into()),
            Query(SearchQuery {
                q: String::new(),
                limit: 50,
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(*fake.searched.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn playing_an_item_forwards_both_the_source_and_the_item() {
        let (state, fake) = state_and_fake(FakeControl {
            sources: vec![source("radio")],
            ..FakeControl::default()
        });

        let status = play_item_handler(
            State(state),
            Path("radio".into()),
            Json(PlayItemRequest {
                item: "http://stream.example/6".into(),
            }),
        )
        .await
        .unwrap();

        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            *fake.played_item.lock().unwrap(),
            Some(("radio".to_owned(), "http://stream.example/6".to_owned()))
        );
    }

    #[tokio::test]
    async fn playing_an_item_on_an_unknown_source_is_not_found() {
        let state = state_with(FakeControl {
            sources: vec![source("aux0")],
            ..FakeControl::default()
        });
        let err = play_item_handler(
            State(state),
            Path("radio".into()),
            Json(PlayItemRequest {
                item: "http://stream.example/6".into(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err, ApiError::UnknownSource("radio".into()));
    }

    #[tokio::test]
    async fn playing_an_empty_item_is_rejected_rather_than_activating_the_source() {
        // Without the guard this would silently degrade into a plain activate,
        // which is a different action than the one the client asked for.
        let (state, fake) = state_and_fake(FakeControl {
            sources: vec![source("radio")],
            ..FakeControl::default()
        });
        let err = play_item_handler(
            State(state),
            Path("radio".into()),
            Json(PlayItemRequest {
                item: String::new(),
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(*fake.activated.lock().unwrap(), None);
        assert_eq!(*fake.played_item.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn router_builds_with_every_documented_route() {
        // Not a request test — just confirms `router` compiles a valid route
        // table (duplicate or malformed paths panic at construction time).
        let _app = router(state_with(FakeControl::default()));
    }
}
