//! Lets an album play on: what follows a track that was chosen from a media
//! server is whatever follows it there.

use std::{collections::VecDeque, sync::Arc};

use batahola_core::Result;

use super::{
    player::{Action, Media, Player},
    servers::Servers,
    xml::Object,
};

/// The tracks of a container that come after a certain one. Only one part of
/// a long list is held at a time.
struct Rest {
    servers: Arc<Servers>,
    server: String,
    container: String,
    /// The track that all others come after, until it has been seen.
    after: Option<String>,
    ready: VecDeque<Media>,
    next: Option<usize>,
}

impl Rest {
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
                    Some(_) => {}
                }
            }
        }
    }
}

/// Keep `player` supplied with what follows `current`, the object `track` in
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
    };
    let mut state = player.state.clone();
    loop {
        let next = match rest.next().await {
            Ok(Some(next)) => next,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(%err, "cannot find out what comes next");
                return;
            }
        };
        let is = |media: &Media, uri: &str| media.uri == uri;
        if !matches!(&state.borrow().media, Some(media) if is(media, &current.uri)) {
            return;
        }
        let _ = player.act(Action::SetNext(Some(next.clone()))).await;
        let changed = state
            .wait_for(|state| !matches!(&state.media, Some(media) if is(media, &current.uri)))
            .await;
        match changed.map(|state| state.media.clone()) {
            Ok(Some(media)) if media.uri == next.uri => current = next,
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
            };
            let mut count = 0;
            while let Some(media) = rest.next().await.unwrap() {
                count += 1;
                let expected = format!("http://127.0.0.1:1/{}.flac", chosen + count);
                assert_eq!(media.uri, expected);
            }
            assert_eq!(count, left);
        }
    }
}
