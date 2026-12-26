//! Decodes one track onto a ring, on a thread of its own.
//!
//! Opening a track and playing it are separate steps: the next one is opened
//! while the current one still plays, and then follows it without a gap.

use std::{
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use batahola_core::{Error, Result};
use symphonia::core::io::MediaSource;

use super::file::HttpFile;
use crate::{
    decode::{self, DecodeSettings, Format},
    ring::{self, Samples},
};

/// Most samples held ready, whatever the format: memory is scarce.
const MAX_BUFFER: usize = 200_000;

/// What a track has to say while it is played.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Everything is on the ring.
    Decoded,
    /// It plays on from `position`, which is at `base` on the ring.
    Sought { position: Duration, base: u64 },
    /// It plays on from where it was.
    NotSought,
}

enum Command {
    Feed(Samples),
    Seek(Duration),
}

/// What is known about a track once it has been opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub format: Format,
    pub duration: Option<Duration>,
    pub seekable: bool,
}

/// An open track. Its thread ends when this is dropped.
#[derive(Debug)]
pub struct Track {
    pub info: Info,
    commands: mpsc::Sender<Command>,
    flags: Arc<Flags>,
}

#[derive(Debug, Default)]
struct Flags {
    /// Set for good.
    stop: AtomicBool,
    /// Set whenever there is a command, or it is to stop: ends waiting for
    /// room on the ring.
    interrupted: AtomicBool,
}

impl Drop for Track {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Relaxed);
        self.flags.interrupted.store(true, Ordering::Relaxed);
    }
}

impl Track {
    /// Open what is at `url`. `events` is called from the track's thread.
    pub async fn open(
        url: String,
        settings: DecodeSettings,
        events: impl Fn(Event) + Send + 'static,
    ) -> Result<Self> {
        let (commands, inbox) = mpsc::channel();
        let (opened, info) = tokio::sync::oneshot::channel();
        let flags = Arc::<Flags>::default();
        let thread_flags = Arc::clone(&flags);
        thread::Builder::new()
            .name("renderer-decode".into())
            .spawn(move || match open(&url, &settings, &thread_flags) {
                Ok((session, info)) => {
                    if opened.send(Ok(info)).is_ok() {
                        run(session, info, &settings, &inbox, &thread_flags, &events);
                    }
                }
                Err(err) => drop(opened.send(Err(err))),
            })
            .map_err(|err| Error::Audio(format!("starting a thread: {err}")))?;
        let info = info
            .await
            .map_err(|_| Error::Audio("the decode thread ended unexpectedly".into()))??;
        Ok(Self {
            info,
            commands,
            flags,
        })
    }

    /// Begin to fill `ring`.
    pub fn feed(&self, ring: Samples) {
        let _ = self.commands.send(Command::Feed(ring));
    }

    /// Go on at `position`. What is on the ring is dropped, so it should be
    /// paused. [`Event::Sought`] follows.
    pub fn seek(&self, position: Duration) {
        let _ = self.commands.send(Command::Seek(position));
        self.flags.interrupted.store(true, Ordering::Relaxed);
    }
}

/// Ends reading, wherever that is, once the track is no longer wanted.
struct Stoppable {
    file: HttpFile,
    flags: Arc<Flags>,
}

impl Read for Stoppable {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.flags.stop.load(Ordering::Relaxed) {
            return Ok(0);
        }
        self.file.read(buffer)
    }
}

impl Seek for Stoppable {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(to)
    }
}

impl MediaSource for Stoppable {
    fn is_seekable(&self) -> bool {
        self.file.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}

fn open(
    url: &str,
    settings: &DecodeSettings,
    flags: &Arc<Flags>,
) -> Result<(decode::Session, Info)> {
    let file = HttpFile::open(decode::client(settings)?, url)?;
    let seekable = file.is_seekable();
    let file = Stoppable {
        file,
        flags: Arc::clone(flags),
    };
    let session = decode::Session::open(Box::new(file), url)?;
    let info = Info {
        format: session.format,
        duration: session.duration,
        seekable: seekable && session.duration.is_some(),
    };
    Ok((session, info))
}

fn run(
    mut session: decode::Session,
    info: Info,
    settings: &DecodeSettings,
    inbox: &mpsc::Receiver<Command>,
    flags: &Flags,
    events: &impl Fn(Event),
) {
    let Format { rate, channels } = info.format;
    let capacity = ring::capacity(settings.buffer_ms, rate, channels).min(MAX_BUFFER);
    let mut ring: Option<Samples> = None;
    let mut pending = std::mem::take(&mut session.first_samples);
    let mut decoded = false;

    loop {
        // Without a ring, or at the end, there is nothing else to do.
        let command = if ring.is_none() || decoded {
            match inbox.recv() {
                Ok(command) => Some(command),
                Err(_) => return,
            }
        } else {
            flags.interrupted.store(false, Ordering::Relaxed);
            match inbox.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        };
        match (command, &ring) {
            (Some(Command::Feed(new)), _) => ring = Some(new),
            (Some(Command::Seek(to)), Some(ring)) => {
                match session.seek(to) {
                    Ok(position) => {
                        pending.clear();
                        decoded = false;
                        let base = {
                            let mut ring = ring::lock(ring);
                            ring.clear();
                            ring.played()
                        };
                        events(Event::Sought { position, base });
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cannot go to another position");
                        events(Event::NotSought);
                        if decoded {
                            events(Event::Decoded);
                        }
                    }
                }
                continue;
            }
            (Some(Command::Seek(_)), None) | (None, _) => {}
        }
        let Some(ring) = &ring else { continue };
        if flags.stop.load(Ordering::Relaxed) {
            return;
        }

        let pushed = ring::push_blocking(ring, &pending, capacity, &flags.interrupted);
        if pushed < pending.len() {
            pending.drain(..pushed);
            continue;
        }
        match session.next_samples() {
            Ok(Some(samples)) => pending = samples,
            end => {
                if let Err(err) = end {
                    tracing::warn!(%err, "track ended early");
                }
                pending.clear();
                decoded = true;
                events(Event::Decoded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        net::TcpListener,
    };

    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;

    const RATE: u32 = 8_000;

    /// A mono WAV file whose samples count up, one step per frame.
    fn wav(seconds: u32) -> Vec<u8> {
        let frames = seconds * RATE;
        let mut file = Vec::new();
        file.extend(b"RIFF");
        file.extend((36 + frames * 2).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16u32.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.extend(RATE.to_le_bytes());
        file.extend((RATE * 2).to_le_bytes());
        file.extend(2u16.to_le_bytes());
        file.extend(16u16.to_le_bytes());
        file.extend(b"data");
        file.extend((frames * 2).to_le_bytes());
        for frame in 0..frames {
            file.extend(i16::try_from(frame % 30_000).unwrap().to_le_bytes());
        }
        file
    }

    /// Serve `file`, hanging up after `limit` bytes of each answer.
    fn serve(file: Vec<u8>, ranges: bool, limit: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.wav", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let start = BufReader::new(&stream)
                    .lines()
                    .map_while(std::result::Result::ok)
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        let line = line.to_ascii_lowercase();
                        line.strip_prefix("range: bytes=")?
                            .strip_suffix('-')?
                            .parse::<usize>()
                            .ok()
                    });
                let body = &file[start.unwrap_or(0)..];
                let _ = write!(
                    stream,
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
                    if start.is_some() {
                        "206 Partial Content"
                    } else {
                        "200 OK"
                    },
                    body.len(),
                    if ranges {
                        "Accept-Ranges: bytes\r\n"
                    } else {
                        ""
                    }
                );
                let _ = stream.write_all(&body[..body.len().min(limit)]);
            }
        });
        url
    }

    async fn open(url: String) -> (Track, UnboundedReceiver<Event>) {
        let settings = DecodeSettings {
            connect_timeout: Duration::from_secs(5),
            reconnect_delay: Duration::ZERO,
            max_reconnect_delay: Duration::ZERO,
            user_agent: "test".into(),
            buffer_ms: 500,
        };
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let track = Track::open(url, settings, move |event| drop(sender.send(event)))
            .await
            .unwrap();
        (track, events)
    }

    /// Play until `frames` have been, or the track is decoded and over.
    async fn play(
        ring: &Samples,
        events: &mut UnboundedReceiver<Event>,
        frames: usize,
    ) -> Vec<f32> {
        let mut heard = Vec::new();
        let mut decoded = false;
        while heard.len() < frames {
            let count = ring::lock(ring).play(frames - heard.len(), |_, sample| {
                heard.push(sample * 32_768.0);
            });
            if count == 0 {
                if decoded {
                    break;
                }
                decoded = matches!(events.try_recv(), Ok(Event::Decoded));
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        heard
    }

    #[allow(clippy::cast_precision_loss, clippy::float_cmp)]
    fn assert_counts_up(heard: &[f32], from: usize) {
        for (at, sample) in heard.iter().enumerate() {
            assert_eq!(*sample, ((from + at) % 30_000) as f32, "frame {at}");
        }
    }

    #[tokio::test]
    async fn a_track_is_played_whole_even_if_the_server_hangs_up() {
        let (track, mut events) = open(serve(wav(10), true, 60_000)).await;
        assert_eq!(track.info.duration, Some(Duration::from_secs(10)));
        assert_eq!(
            (track.info.format.rate, track.info.format.channels),
            (RATE, 1)
        );
        assert!(track.info.seekable);
        let ring = ring::new_ring();
        track.feed(Arc::clone(&ring));
        let heard = play(&ring, &mut events, usize::MAX).await;
        assert_eq!(heard.len(), 80_000);
        assert_counts_up(&heard, 0);
    }

    #[tokio::test]
    async fn a_track_plays_on_from_where_it_is_sent() {
        let (track, mut events) = open(serve(wav(60), true, usize::MAX)).await;
        let ring = ring::new_ring();
        track.feed(Arc::clone(&ring));
        assert_counts_up(&play(&ring, &mut events, 8_000).await, 0);

        for seconds in [50, 2] {
            track.seek(Duration::from_secs(seconds));
            let Some(Event::Sought { position, base }) = events.recv().await else {
                panic!("not sought");
            };
            assert_eq!(base, ring::lock(&ring).played());
            let from = usize::try_from(position.as_millis() * 8).unwrap();
            assert!(position.as_secs().abs_diff(seconds) <= 1, "{position:?}");
            assert_counts_up(&play(&ring, &mut events, 8_000).await, from);
        }

        // Also once everything has been decoded.
        track.seek(Duration::from_secs(59));
        assert!(matches!(events.recv().await, Some(Event::Sought { .. })));
        assert!(play(&ring, &mut events, usize::MAX).await.len() >= 8_000);
        track.seek(Duration::from_secs(59));
        assert!(matches!(events.recv().await, Some(Event::Sought { .. })));
        assert!(play(&ring, &mut events, usize::MAX).await.len() >= 8_000);
    }

    #[tokio::test]
    async fn without_ranges_a_track_plays_but_cannot_be_sought() {
        let (track, mut events) = open(serve(wav(2), false, usize::MAX)).await;
        assert!(!track.info.seekable);
        let ring = ring::new_ring();
        track.feed(Arc::clone(&ring));
        assert_eq!(play(&ring, &mut events, usize::MAX).await.len(), 16_000);
    }

    #[tokio::test]
    async fn what_is_not_there_is_an_error() {
        let settings = DecodeSettings {
            connect_timeout: Duration::from_secs(1),
            reconnect_delay: Duration::ZERO,
            max_reconnect_delay: Duration::ZERO,
            user_agent: "test".into(),
            buffer_ms: 500,
        };
        let url = serve(b"not audio".to_vec(), true, usize::MAX);
        assert!(Track::open(url, settings, |_| ()).await.is_err());
    }
}
