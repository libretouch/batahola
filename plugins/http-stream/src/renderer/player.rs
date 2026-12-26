//! What the renderer plays: the transport of UPnP's `AVTransport` service.
//!
//! One task owns everything and takes one message at a time; opening a track,
//! which takes a while, happens elsewhere and is reported back to it.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use batahola_core::{
    ClockClass, Error, MixMode, PlaybackStatus, Result, SourceCapabilities, SourceId, StreamFormat,
    TrackMetadata,
};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::PluginContext;
use tokio::sync::{mpsc, oneshot, watch};

use super::track::{Event, Info, Track};
use crate::{
    decode::{DecodeSettings, Format},
    descriptor,
    playback::PlaybackNode,
    ring::{self, Samples},
    sources::Sources,
};

pub const SOURCE: &str = "dlna";

/// How long a paused ring takes to fall silent, including what PipeWire has
/// already taken.
const SILENCE: Duration = Duration::from_millis(60);
/// Silence at the beginning of a node: the daemon fades it in, which would
/// swallow the first word of a spoken announcement.
const LEAD_IN_MS: u32 = 500;
/// Up to here into a track, going back means the track before it, and later
/// the beginning of this one.
const RESTART: Duration = Duration::from_secs(3);
/// How often to look whether a track has ended.
const TICK: Duration = Duration::from_millis(200);

/// Something to play, as another device described it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Media {
    pub uri: String,
    /// The DIDL-Lite document that came with it, to be given back as it was.
    pub description: String,
    pub metadata: TrackMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    #[default]
    NoMedia,
    Stopped,
    Transitioning,
    Playing,
    Paused,
}

/// What other devices can see.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub transport: Transport,
    /// Whether the last thing to play could not be played.
    pub failed: bool,
    pub media: Option<Media>,
    pub next: Option<Media>,
    /// Only known for what was chosen on this device; other devices keep
    /// their lists to themselves.
    pub previous: Option<Media>,
    pub info: Option<Info>,
    pub timeline: Option<Timeline>,
}

/// Relates what has left the ring to a position in the track.
#[derive(Debug, Clone)]
pub struct Timeline {
    ring: Samples,
    base: u64,
    start: Duration,
    format: Format,
}

impl Timeline {
    fn position(&self) -> Duration {
        let samples = ring::lock(&self.ring).played().saturating_sub(self.base);
        let frames = samples / u64::from(self.format.channels.max(1));
        let rate = u64::from(self.format.rate.max(1));
        self.start + Duration::from_millis(frames * 1000 / rate)
    }
}

impl State {
    pub fn duration(&self) -> Option<Duration> {
        self.info.and_then(|info| info.duration).or_else(|| {
            // Not every container says.
            let media = self.media.as_ref()?;
            media.metadata.duration
        })
    }

    pub fn position(&self) -> Duration {
        let position = self
            .timeline
            .as_ref()
            .map_or(Duration::ZERO, Timeline::position);
        self.duration()
            .map_or(position, |duration| position.min(duration))
    }

    pub fn can_seek(&self) -> bool {
        self.info.is_some_and(|info| info.seekable)
    }
}

/// Why something was not done, as UPnP numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    TransitionNotAvailable,
    SeekModeNotSupported,
    IllegalSeekTarget,
}

#[derive(Debug)]
pub enum Action {
    SetMedia(Option<Media>),
    SetNext(Option<Media>),
    /// What is before and after the current media in a list on this device.
    /// Has to come again whenever the player has moved to one of them.
    SetAround {
        previous: Option<Box<Media>>,
        next: Option<Media>,
    },
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    Seek(Duration),
    /// Other media is about to be set, so do not begin with these.
    Hold,
    /// The daemon has given the audio path to this source.
    Activated,
    /// The daemon has given it to another.
    Deactivated,
}

type Reply = oneshot::Sender<std::result::Result<(), Refusal>>;

enum Message {
    Act(Box<Action>, Option<Reply>),
    Opened(u64, Result<Track>),
    Track(u64, Event),
}

/// The way to the player's task.
#[derive(Debug, Clone)]
pub struct Player {
    inbox: mpsc::UnboundedSender<Message>,
    pub state: watch::Receiver<State>,
}

impl Player {
    /// Must be called on a Tokio runtime.
    pub fn spawn(
        settings: DecodeSettings,
        display_name: String,
        sources: Arc<Sources>,
        context: Arc<OnceLock<PluginContext>>,
    ) -> Self {
        let (inbox, messages) = mpsc::unbounded_channel();
        let (state, seen) = watch::channel(State::default());
        let task = Task {
            settings,
            display_name,
            sources,
            context,
            source: SourceId::new(SOURCE),
            inbox: inbox.downgrade(),
            state,
            tickets: 0,
            starting: None,
            following: Following::None,
            current: None,
            output: None,
            active: false,
            sought_from: None,
            listed: false,
            moved: false,
            told: Skips::default(),
        };
        tokio::spawn(task.run(messages));
        Self { inbox, state: seen }
    }

    /// Do something and wait until it has been done, or at least begun.
    pub async fn act(&self, action: Action) -> std::result::Result<(), Refusal> {
        let (reply, done) = oneshot::channel();
        let _ = self.inbox.send(Message::Act(Box::new(action), Some(reply)));
        done.await.unwrap_or(Err(Refusal::TransitionNotAvailable))
    }

    /// Do something without waiting. For the daemon, which the player may be
    /// waiting for at this moment.
    pub fn tell(&self, action: Action) {
        let _ = self.inbox.send(Message::Act(Box::new(action), None));
    }
}

/// The track that is heard.
struct Current {
    ticket: u64,
    track: Track,
    /// Whether all of it is on the ring.
    decoded: bool,
}

/// What comes after it.
enum Following {
    None,
    /// Being opened.
    Opening(u64),
    /// Of another format, so it needs another node.
    Waiting(Current),
    /// Already on the ring, from this point on.
    Queued(Current, u64),
}

/// Which ways the daemon can skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Skips {
    previous: bool,
    next: bool,
}

struct Output {
    ring: Samples,
    format: Format,
    node: u32,
    /// Keeps the node alive.
    _playback: PlaybackNode,
}

struct Task {
    settings: DecodeSettings,
    display_name: String,
    sources: Arc<Sources>,
    context: Arc<OnceLock<PluginContext>>,
    source: SourceId,
    inbox: mpsc::WeakUnboundedSender<Message>,
    state: watch::Sender<State>,

    /// The last number given to a track.
    tickets: u64,
    /// The track being opened to replace the current one.
    starting: Option<u64>,
    following: Following,
    current: Option<Current>,
    output: Option<Output>,
    active: bool,
    /// Start and base of the timeline before a seek that is not done yet.
    sought_from: Option<(Duration, u64)>,

    /// Whether [`Action::SetAround`] supplies what is around the media.
    listed: bool,
    /// Whether it has yet to do so for the current media.
    moved: bool,
    /// What the daemon knows.
    told: Skips,
}

impl Task {
    async fn run(mut self, mut messages: mpsc::UnboundedReceiver<Message>) {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let playing = self.current.is_some() && self.transport() == Transport::Playing;
            tokio::select! {
                message = messages.recv() => match message {
                    None => return,
                    Some(Message::Act(action, reply)) => {
                        let result = self.act(*action).await;
                        if let Some(reply) = reply {
                            let _ = reply.send(result);
                        }
                    }
                    Some(Message::Opened(ticket, track)) => self.opened(ticket, track).await,
                    Some(Message::Track(ticket, event)) => self.track_event(ticket, &event),
                },
                _ = tick.tick(), if playing => self.look().await,
            }
        }
    }

    fn transport(&self) -> Transport {
        self.state.borrow().transport
    }

    fn set_transport(&self, transport: Transport) {
        self.state.send_modify(|state| state.transport = transport);
    }

    async fn act(&mut self, action: Action) -> std::result::Result<(), Refusal> {
        let transport = self.transport();
        match action {
            Action::SetMedia(None) => {
                self.stop().await;
                self.unlist();
                self.state.send_modify(|state| *state = State::default());
            }
            Action::SetMedia(media) => {
                if transport == Transport::Paused {
                    self.stop().await;
                }
                self.following = Following::None;
                self.unlist();
                self.state.send_modify(|state| {
                    state.media = media;
                    state.next = None;
                });
                // What plays is replaced at once, as other renderers do.
                if matches!(transport, Transport::Playing | Transport::Transitioning) {
                    self.start().await;
                } else {
                    self.state.send_modify(|state| {
                        state.transport = Transport::Stopped;
                        state.failed = false;
                        state.info = None;
                        state.timeline = None;
                    });
                }
            }
            Action::SetNext(next) => {
                self.unlist();
                self.set_next(next).await;
            }
            Action::SetAround { previous, next } => {
                self.listed = true;
                self.moved = false;
                self.state
                    .send_modify(|state| state.previous = previous.map(|media| *media));
                self.set_next(next).await;
            }
            Action::Play => match transport {
                Transport::NoMedia => return Err(Refusal::TransitionNotAvailable),
                Transport::Playing | Transport::Transitioning => {}
                Transport::Stopped => self.start().await,
                Transport::Paused => {
                    self.pause_ring(false);
                    self.set_transport(Transport::Playing);
                    self.report(PlaybackStatus::Playing).await;
                }
            },
            Action::Pause => match transport {
                Transport::Paused => {}
                Transport::Playing => {
                    self.pause_ring(true);
                    self.set_transport(Transport::Paused);
                    self.report(PlaybackStatus::Paused).await;
                }
                _ => return Err(Refusal::TransitionNotAvailable),
            },
            Action::Stop => self.stop().await,
            Action::Next => {
                let Some(next) = self.state.borrow().next.clone() else {
                    return Err(Refusal::TransitionNotAvailable);
                };
                self.following = Following::None;
                self.move_to(next);
                self.start().await;
            }
            Action::Previous => {
                let (previous, position, seekable) = {
                    let state = self.state.borrow();
                    (state.previous.clone(), state.position(), state.can_seek())
                };
                let restarts = seekable
                    && matches!(transport, Transport::Playing | Transport::Paused)
                    && position > RESTART;
                match previous {
                    Some(previous) if !restarts => {
                        self.following = Following::None;
                        self.move_to(previous);
                        self.start().await;
                    }
                    _ => return self.seek(Duration::ZERO).await,
                }
            }
            Action::Seek(position) => return self.seek(position).await,
            Action::Hold => self.starting = None,
            Action::Activated => self.active = true,
            Action::Deactivated => {
                self.active = false;
                self.starting = None;
                self.following = Following::None;
                self.current = None;
                self.output = None;
                self.stopped();
            }
        }
        Ok(())
    }

    async fn set_next(&mut self, next: Option<Media>) {
        if !matches!(self.following, Following::Queued(..)) {
            self.following = Following::None;
        }
        self.state.send_modify(|state| state.next = next);
        self.open_next();
        let info = self.state.borrow().info;
        if let Some(info) = info.filter(|info| self.skips(*info) != self.told)
            && let Err(err) = self.describe(info).await
        {
            tracing::warn!(%err, "cannot describe the track");
        }
    }

    /// Make `media`, which was before or after the current one, the current
    /// one. What is around it is not known until the list tells.
    fn move_to(&mut self, media: Media) {
        self.moved = self.listed;
        self.state.send_modify(|state| {
            state.media = Some(media);
            state.next = None;
            state.previous = None;
        });
    }

    /// The current media is in no list of this device any more.
    fn unlist(&mut self) {
        self.listed = false;
        self.moved = false;
        self.state.send_modify(|state| state.previous = None);
    }

    fn skips(&self, info: Info) -> Skips {
        let state = self.state.borrow();
        // The list is about to tell: until then nothing changes, or buttons
        // would vanish for a moment with every track.
        Skips {
            previous: info.seekable
                || state.previous.is_some()
                || (self.moved && self.told.previous),
            next: state.next.is_some() || (self.moved && self.told.next),
        }
    }

    fn pause_ring(&self, paused: bool) {
        if let Some(output) = &self.output {
            ring::lock(&output.ring).pause(paused);
        }
    }

    /// Open `media` in the background. [`Message::Opened`] follows.
    fn open(&mut self, media: &Media) -> u64 {
        self.tickets += 1;
        let ticket = self.tickets;
        let Some(inbox) = self.inbox.upgrade() else {
            return ticket;
        };
        let (url, settings) = (media.uri.clone(), self.settings.clone());
        tokio::spawn(async move {
            let events = inbox.clone();
            let track = Track::open(url, settings, move |event| {
                let _ = events.send(Message::Track(ticket, event));
            })
            .await;
            let _ = inbox.send(Message::Opened(ticket, track));
        });
        ticket
    }

    /// Play the current media from its beginning.
    async fn start(&mut self) {
        let Some(media) = self.state.borrow().media.clone() else {
            return;
        };
        self.starting = Some(self.open(&media));
        self.state.send_modify(|state| {
            state.transport = Transport::Transitioning;
            state.failed = false;
        });
        self.report(PlaybackStatus::Buffering).await;
    }

    async fn opened(&mut self, ticket: u64, track: Result<Track>) {
        let replaces = self.starting == Some(ticket);
        let follows =
            matches!(self.following, Following::Opening(following) if following == ticket);
        if !replaces && !follows {
            return;
        }
        let track = match track {
            Ok(track) => Current {
                ticket,
                track,
                decoded: false,
            },
            Err(err) => {
                tracing::warn!(%err, "track did not start");
                if replaces {
                    self.stop().await;
                } else {
                    self.following = Following::None;
                }
                self.state.send_modify(|state| state.failed = true);
                return;
            }
        };
        if replaces {
            self.starting = None;
            self.following = Following::None;
            self.halt().await;
            self.play(track).await;
        } else if let Some(output) = &self.output
            && output.format == track.track.info.format
        {
            let base = ring::lock(&output.ring).end();
            track.track.feed(Arc::clone(&output.ring));
            self.following = Following::Queued(track, base);
        } else {
            self.following = Following::Waiting(track);
        }
    }

    /// Fall silent and forget the current track, but keep the node.
    async fn halt(&mut self) {
        if self.current.is_none() {
            return;
        }
        if self.transport() != Transport::Paused {
            self.pause_ring(true);
            tokio::time::sleep(SILENCE).await;
        }
        self.current = None;
        if let Some(output) = &self.output {
            ring::lock(&output.ring).clear();
        }
    }

    async fn stop(&mut self) {
        self.starting = None;
        self.following = Following::None;
        self.halt().await;
        self.stopped();
        self.report(PlaybackStatus::Stopped).await;
    }

    fn stopped(&self) {
        self.state.send_modify(|state| {
            if state.transport != Transport::NoMedia {
                state.transport = Transport::Stopped;
            }
            state.info = None;
            state.timeline = None;
        });
    }

    /// Let `track` be heard. Nothing else is by now.
    async fn play(&mut self, track: Current) {
        match self.begin(track).await {
            Ok(()) => self.report(PlaybackStatus::Playing).await,
            Err(err) => {
                tracing::warn!(%err, "cannot play");
                self.stop().await;
                self.state.send_modify(|state| state.failed = true);
            }
        }
    }

    async fn begin(&mut self, track: Current) -> Result<()> {
        let info = track.track.info;
        let reusable = self.active
            && self
                .output
                .as_ref()
                .is_some_and(|output| output.format == info.format);
        // The old node stays until the daemon knows of the new one.
        let mut old = None;
        if !reusable {
            old = self.output.replace(output(info.format).await?);
        }
        let Some(output) = &self.output else {
            return Err(Error::Audio("no output".to_owned()));
        };
        let base = {
            let mut ring = ring::lock(&output.ring);
            ring.pause(false);
            ring.end()
        };
        track.track.feed(Arc::clone(&output.ring));
        let node = output.node;
        let timeline = Timeline {
            ring: Arc::clone(&output.ring),
            base,
            start: Duration::ZERO,
            format: info.format,
        };
        self.current = Some(track);
        self.sought_from = None;

        self.describe(info).await?;
        if !self.active {
            let context = self.context()?;
            self.active = context
                .request_activation(&self.source)
                .await
                .map_err(|err| Error::Audio(format!("asking for the audio path: {err}")))?;
            if !self.active {
                return Err(Error::Audio("something else is playing".to_owned()));
            }
        }
        if !reusable {
            self.context()?
                .announce_node(&self.source, node)
                .await
                .map_err(|err| Error::Audio(format!("announcing the node: {err}")))?;
        }
        drop(old);
        self.state.send_modify(|state| {
            state.transport = Transport::Playing;
            state.info = Some(info);
            state.timeline = Some(timeline);
        });
        Ok(())
    }

    fn context(&self) -> Result<&PluginContext> {
        self.context
            .get()
            .ok_or_else(|| Error::Audio("not registered with the daemon yet".to_owned()))
    }

    /// Tell the daemon what the current track is and what can be done with it.
    async fn describe(&mut self, info: Info) -> Result<()> {
        let skips = self.skips(info);
        self.told = skips;
        let context = self.context()?;
        let metadata = {
            let state = self.state.borrow();
            let mut metadata = state
                .media
                .as_ref()
                .map(|media| media.metadata.clone())
                .unwrap_or_default();
            metadata.source = Some(self.source.clone());
            metadata.duration = info.duration.or(metadata.duration);
            metadata
        };
        self.sources
            .set_renderer(
                context,
                describe_source(
                    &self.display_name,
                    descriptor::stream_format(info.format),
                    info.seekable,
                    skips,
                ),
            )
            .await
            .map_err(|err| Error::Audio(format!("updating the sources: {err}")))?;
        if let Err(err) = context.report_metadata(&self.source, &metadata).await {
            tracing::warn!(%err, "report_metadata failed");
        }
        Ok(())
    }

    async fn report(&self, status: PlaybackStatus) {
        if self.active
            && let Ok(context) = self.context()
            && let Err(err) = context.report_status(&self.source, status).await
        {
            tracing::warn!(%err, ?status, "report_status failed");
        }
    }

    fn track_event(&mut self, ticket: u64, event: &Event) {
        if let Following::Queued(track, _) = &mut self.following
            && track.ticket == ticket
        {
            track.decoded |= *event == Event::Decoded;
            return;
        }
        let Some(current) = self
            .current
            .as_mut()
            .filter(|current| current.ticket == ticket)
        else {
            return;
        };
        match event {
            Event::Decoded => {
                current.decoded = true;
                self.open_next();
            }
            Event::Sought { position, base } => {
                self.sought_from = None;
                self.state.send_modify(|state| {
                    if let Some(timeline) = &mut state.timeline {
                        timeline.start = *position;
                        timeline.base = *base;
                    }
                });
                self.pause_ring(self.transport() == Transport::Paused);
            }
            Event::NotSought => {
                if let Some((start, base)) = self.sought_from.take() {
                    self.state.send_modify(|state| {
                        if let Some(timeline) = &mut state.timeline {
                            timeline.start = start;
                            timeline.base = base;
                        }
                    });
                }
                self.pause_ring(self.transport() == Transport::Paused);
            }
        }
    }

    /// Open the next track once the current one needs its connection no more.
    fn open_next(&mut self) {
        let decoded = self.current.as_ref().is_some_and(|current| current.decoded);
        if !decoded || !matches!(self.following, Following::None) {
            return;
        }
        let next = self.state.borrow().next.clone();
        if let Some(next) = next {
            self.following = Following::Opening(self.open(&next));
        }
    }

    /// See whether the current track has ended.
    async fn look(&mut self) {
        let Some(output) = &self.output else { return };
        let (played, end) = {
            let ring = ring::lock(&output.ring);
            (ring.played(), ring.end())
        };
        match std::mem::replace(&mut self.following, Following::None) {
            Following::Queued(track, base) if played >= base => self.go_on(track, base).await,
            Following::Waiting(track) if played >= end => {
                self.advance();
                self.play(track).await;
            }
            Following::None
                if played >= end && self.current.as_ref().is_some_and(|c| c.decoded) =>
            {
                self.stop().await;
            }
            following => self.following = following,
        }
    }

    /// The next media is the current one from here on.
    fn advance(&mut self) {
        let next = self.state.borrow().next.clone();
        if let Some(next) = next {
            self.move_to(next);
        }
    }

    /// The queued track is being heard already.
    async fn go_on(&mut self, track: Current, base: u64) {
        let info = track.track.info;
        self.current = Some(track);
        self.sought_from = None;
        self.advance();
        self.state.send_modify(|state| {
            state.info = Some(info);
            if let Some(timeline) = &mut state.timeline {
                timeline.start = Duration::ZERO;
                timeline.base = base;
            }
        });
        if let Err(err) = self.describe(info).await {
            tracing::warn!(%err, "cannot describe the track");
        }
        self.open_next();
    }

    async fn seek(&mut self, position: Duration) -> std::result::Result<(), Refusal> {
        let (transport, info) = {
            let state = self.state.borrow();
            (state.transport, state.info)
        };
        if !matches!(transport, Transport::Playing | Transport::Paused) || self.current.is_none() {
            return Err(Refusal::TransitionNotAvailable);
        }
        let Some(duration) = info
            .filter(|info| info.seekable)
            .and_then(|info| info.duration)
        else {
            return Err(Refusal::SeekModeNotSupported);
        };
        if position > duration {
            return Err(Refusal::IllegalSeekTarget);
        }
        // Opened again once the end comes near again.
        self.following = Following::None;
        // Already there for everyone who asks, while the track is still on
        // its way.
        let mut from = None;
        self.state.send_modify(|state| {
            if let Some(timeline) = &mut state.timeline {
                from = Some((timeline.start, timeline.base));
                timeline.start = position;
                timeline.base = u64::MAX;
            }
        });
        self.sought_from = self.sought_from.or(from);
        if transport == Transport::Playing {
            self.pause_ring(true);
            tokio::time::sleep(SILENCE).await;
        }
        if let Some(current) = &mut self.current {
            current.decoded = false;
            current.track.seek(position);
        }
        Ok(())
    }
}

async fn output(format: Format) -> Result<Output> {
    let ring = ring::new_ring();
    ring::lock(&ring).push_silence(ring::capacity(LEAD_IN_MS, format.rate, format.channels));
    let samples = Arc::clone(&ring);
    let (playback, node) = tokio::task::spawn_blocking(move || {
        PlaybackNode::spawn("batahola-renderer".to_owned(), format, samples)
    })
    .await
    .map_err(|err| Error::Audio(format!("playback thread panicked: {err}")))?
    .map_err(|err| Error::Audio(format!("starting playback: {err}")))?;
    Ok(Output {
        ring,
        format,
        node,
        _playback: playback,
    })
}

/// The source before anything has been sent to it.
pub fn idle_source(display_name: &str) -> SourceDescriptor {
    describe_source(
        display_name,
        descriptor::placeholder_format(),
        false,
        Skips::default(),
    )
}

fn describe_source(
    display_name: &str,
    format: StreamFormat,
    seekable: bool,
    skips: Skips,
) -> SourceDescriptor {
    let mut capabilities = SourceCapabilities::PLAY
        | SourceCapabilities::PAUSE
        | SourceCapabilities::STOP
        | SourceCapabilities::BROWSE
        | SourceCapabilities::REMOTE_DRIVEN;
    capabilities.set(SourceCapabilities::SEEK, seekable);
    capabilities.set(SourceCapabilities::NEXT, skips.next);
    capabilities.set(SourceCapabilities::PREVIOUS, skips.previous);
    debug_assert_eq!(format.clock, ClockClass::Clockless);
    SourceDescriptor {
        id: SOURCE.to_owned(),
        display_name: display_name.to_owned(),
        capabilities: capabilities.bits(),
        format: format.into(),
        icon_name: "network-server".to_owned(),
        default_mix: MixMode::Exclusive.as_u8(),
    }
}
