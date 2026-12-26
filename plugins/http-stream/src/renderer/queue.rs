//! Lets an album play on: what follows a track that was chosen from a media
//! server is whatever follows it there, and one can go back as well.

use std::{collections::VecDeque, sync::Arc};

use batahola_core::Result;

use super::{
    player::{Action, Media, Player},
    servers::Servers,
    xml::Object,
};

/// How far one can go back.
const HISTORY: usize = 100;

/// The tracks of a container around a certain one. Of a long list, only one
/// part of what follows is held at a time, and the last of what came before.
struct Rest {
    servers: Arc<Servers>,
    server: String,
    container: String,
    /// The track that all others come after, until it has been seen.
    after: Option<String>,
    ready: VecDeque<Media>,
    next: Option<usize>,
    before: VecDeque<Media>,
}

impl Rest {
    fn passed(&mut self, media: Media) {
        if self.before.len() == HISTORY {
            self.before.pop_front();
        }
        self.before.push_back(media);
    }

    async fn next(&mut self) -> Result<Option<Media>> {
        loop {
            if let Some(media) = self.ready.pop_front() {
                return Ok(Some(media));
            }
            let Some(start) = self.next else {
                return Ok(None);
            };
            let page = self
                .servers
                .children(&self.server, &self.container, start)
                .await?;
            self.next = page.next;
            for object in page.objects {
                let Object::Track { id, media, .. } = object else {
                    continue;
                };
                match &self.after {
                    None => self.ready.push_back(*media),
                    Some(after) if *after == id => self.after = None,
                    Some(_) => self.passed(*media),
                }
            }
        }
    }
}

/// Keep `player` supplied with what is around `current`, the object `track` in
/// `container`, until something else is sent to it.
pub async fn follow(
    servers: Arc<Servers>,
    player: Player,
    mut current: Media,
    (server, container, track): (String, String, String),
) {
    let mut rest = Rest {
        servers,
        server,
        container,
        after: Some(track),
        ready: VecDeque::new(),
        next: Some(0),
        before: VecDeque::new(),
    };
    let mut state = player.state.clone();
    loop {
        let next = match rest.next().await {
            Ok(next) => next,
            Err(err) => {
                tracing::warn!(%err, "cannot find out what comes next");
                None
            }
        };
        let previous = rest.before.back().cloned();
        let is = |media: &Media, uri: &str| media.uri == uri;
        if !matches!(&state.borrow().media, Some(media) if is(media, &current.uri)) {
            return;
        }
        let _ = player
            .act(Action::SetAround {
                previous: previous.clone().map(Box::new),
                next: next.clone(),
            })
            .await;
        let changed = state
            .wait_for(|state| !matches!(&state.media, Some(media) if is(media, &current.uri)))
            .await;
        match changed.map(|state| state.media.clone()) {
            Ok(Some(media)) if next.as_ref().is_some_and(|next| is(next, &media.uri)) => {
                rest.passed(std::mem::replace(&mut current, media));
            }
            Ok(Some(media)) if previous.is_some_and(|previous| is(&previous, &media.uri)) => {
                rest.before.pop_back();
                if let Some(next) = next {
                    rest.ready.push_front(next);
                }
                rest.ready
                    .push_front(std::mem::replace(&mut current, media));
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::servers::{PAGE, tests::servers};

    #[tokio::test]
    async fn everything_after_a_track_follows() {
        let tracks = PAGE + 3;
        for (chosen, left) in [(0, tracks - 1), (PAGE + 1, 1), (tracks - 1, 0)] {
            let mut rest = Rest {
                servers: Arc::new(servers(tracks).await),
                server: "s".into(),
                container: "album".into(),
                after: Some(format!("album/{chosen}")),
                ready: VecDeque::new(),
                next: Some(0),
                before: VecDeque::new(),
            };
            let mut count = 0;
            while let Some(media) = rest.next().await.unwrap() {
                count += 1;
                let expected = format!("http://127.0.0.1:1/{}.flac", chosen + count);
                assert_eq!(media.uri, expected);
            }
            assert_eq!(count, left);
            assert_eq!(rest.before.len(), chosen.min(HISTORY));
        }
    }

    /// Nothing listens at the tracks' addresses, so none of them plays: only
    /// the way through the list matters.
    #[tokio::test]
    async fn one_can_go_back_and_forth_in_a_list() {
        let settings = crate::settings::Settings::default();
        let player = Player::spawn(
            crate::session::decode_settings(&settings),
            "Speaker".to_owned(),
            Arc::new(crate::sources::Sources::new(
                crate::renderer::player::idle_source("Radio"),
            )),
            Arc::default(),
        );
        let servers = Arc::new(servers(4).await);
        let (media, container) = servers.track("s/album/1").await.unwrap();
        player
            .act(Action::SetMedia(Some(media.clone())))
            .await
            .unwrap();
        let place = ("s".to_owned(), container, "album/1".to_owned());
        tokio::spawn(follow(servers, player.clone(), media, place));

        let mut state = player.state.clone();
        let mut at = async |number: usize| {
            let uri = |number: usize| format!("http://127.0.0.1:1/{number}.flac");
            let around = state.wait_for(|state| {
                let is = |media: &Option<Media>, number: Option<usize>| {
                    media.as_ref().map(|media| media.uri.clone()) == number.map(uri)
                };
                is(&state.media, Some(number))
                    && is(&state.previous, number.checked_sub(1))
                    && is(&state.next, Some(number + 1).filter(|next| *next < 4))
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), around)
                .await
                .unwrap_or_else(|_| panic!("not at track {number}"))
                .unwrap();
        };
        at(1).await;
        for (action, number) in [
            (Action::Previous, 0),
            (Action::Next, 1),
            (Action::Next, 2),
            (Action::Next, 3),
            (Action::Previous, 2),
            (Action::Previous, 1),
            (Action::Next, 2),
        ] {
            player.act(action).await.unwrap();
            at(number).await;
        }

        // Another device brings its own list.
        player.act(Action::SetNext(None)).await.unwrap();
        assert!(player.state.borrow().previous.is_none());
        assert!(player.act(Action::Previous).await.is_err());
    }
}
