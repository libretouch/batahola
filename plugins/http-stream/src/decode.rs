//! Fetches a station's HTTP stream and decodes it onto the shared PCM ring
//! a [`crate::playback::PlaybackNode`] drains from.
//!
//! Runs on its own OS thread, not async: symphonia's `MediaSource` is a
//! synchronous `Read + Seek`-shaped trait, and bridging that onto an async
//! HTTP body would need a runtime bridge no simpler than just blocking. See
//! `plugins/aux/src/capture.rs` for the same call made about PipeWire.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use batahola_core::Error;
use symphonia::core::{
    codecs::{
        CodecParameters,
        audio::{AudioDecoder, AudioDecoderOptions},
    },
    errors::{Error as SymphoniaError, SeekErrorKind},
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource},
    meta::MetadataOptions,
    units::{Time, TimeBase},
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    icy::{self, OnAir},
    ring::{self, Samples},
};

/// The station's actual encoding, learned from its first decoded packet —
/// see `descriptor.rs` for why the registered format is only a placeholder
/// until this is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    /// Always 1 or 2: [`batahola_core::audio::ChannelLayout`] has no richer
    /// layout, so anything wider is downmixed — see [`downmix`].
    pub channels: u16,
}

#[derive(Debug, Clone)]
pub struct DecodeSettings {
    pub connect_timeout: Duration,
    pub reconnect_delay: Duration,
    pub max_reconnect_delay: Duration,
    pub user_agent: String,
    pub buffer_ms: u32,
}

/// What is on from the moment that this many samples have been played.
pub type Announcement = (u64, OnAir);

/// Spawn the fetch-and-decode thread for `url`.
///
/// `format_tx` receives exactly one message: the station's format once the
/// first packet decodes, or the error from the *first* connection attempt.
/// A drop mid-playback is not reported this way — see the module-level
/// reconnect behaviour below — because by then the caller has already moved
/// on to serving audio and has nothing sensible to do with a second error on
/// the same channel.
///
/// `on_air` receives what the station says is on, whenever that changes.
pub fn spawn(
    url: String,
    settings: DecodeSettings,
    ring: Samples,
    stop: Arc<AtomicBool>,
    format_tx: tokio::sync::oneshot::Sender<Result<Format, Error>>,
    on_air: UnboundedSender<Announcement>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("http-stream-decode".into())
        .spawn(move || run(&url, &settings, &ring, &stop, format_tx, &on_air))
        .expect("failed to spawn the decode thread")
}

fn run(
    url: &str,
    settings: &DecodeSettings,
    ring: &Samples,
    stop: &Arc<AtomicBool>,
    format_tx: tokio::sync::oneshot::Sender<Result<Format, Error>>,
    on_air: &UnboundedSender<Announcement>,
) {
    let mut format_tx = Some(format_tx);
    let mut attempt = 0u32;

    while !stop.load(Ordering::Relaxed) {
        match connect_and_probe(url, settings, ring, stop, on_air) {
            Ok(mut session) => {
                attempt = 0;
                let capacity = ring::capacity(
                    settings.buffer_ms,
                    session.format.rate,
                    session.format.channels,
                );

                ring::push_blocking(ring, &session.first_samples, capacity, stop);
                if let Some(tx) = format_tx.take() {
                    let _ = tx.send(Ok(session.format));
                }

                decode_loop(&mut session, ring, capacity, stop);
            }
            Err(_) if stop.load(Ordering::Relaxed) => return,
            Err(err) => {
                if let Some(tx) = format_tx.take_if(|tx| !tx.is_closed()) {
                    // The station never played at all; the caller is still
                    // waiting on this and can surface the failure instead of
                    // this thread retrying silently forever against a URL
                    // that may simply be wrong.
                    let _ = tx.send(Err(err));
                    return;
                }
                tracing::warn!(%url, %err, ?attempt, "http-stream reconnect failed");
            }
        }

        if stop.load(Ordering::Relaxed) {
            return;
        }
        let delay = backoff(
            attempt,
            settings.reconnect_delay,
            settings.max_reconnect_delay,
        );
        attempt = attempt.saturating_add(1);
        sleep_cancellable(delay, stop);
    }
}

/// Delay before reconnect attempt `attempt`, counting from zero. Mirrors
/// [`batahola_plugin::PluginConfig::backoff`], which this cannot reuse
/// directly: that backs off daemon registration, this backs off a station's
/// HTTP connection, and the two have no reason to share a call site.
#[must_use]
fn backoff(attempt: u32, base: Duration, max: Duration) -> Duration {
    let scaled = base.saturating_mul(1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX));
    scaled.min(max)
}

fn sleep_cancellable(delay: Duration, stop: &AtomicBool) {
    let poll_interval = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    while waited < delay && !stop.load(Ordering::Relaxed) {
        let remaining = delay.saturating_sub(waited);
        let this_step = poll_interval.min(remaining);
        thread::sleep(this_step);
        waited += this_step;
    }
}

/// Something that is being decoded.
pub struct Session {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    pub format: Format,
    /// `None` for a live stream, or if the container does not say.
    pub duration: Option<Duration>,
    /// The samples decoded while probing for `format`, not yet delivered.
    pub first_samples: Vec<f32>,
}

/// Request `url`, following one playlist if that is what it turns out to be:
/// the address a station publishes is often a `.m3u` or `.pls` file naming the
/// stream.
pub fn open(
    client: &reqwest::blocking::Client,
    url: &str,
    ask_what_is_on: bool,
) -> Result<reqwest::blocking::Response, Error> {
    let get = |url: &str| {
        let mut request = client.get(url);
        if ask_what_is_on {
            request = request.header(icy::REQUEST.0, icy::REQUEST.1);
        }
        request
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|err| Error::Audio(format!("connecting to {url}: {err}")))
    };
    let response = get(url)?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !is_playlist(content_type) {
        return Ok(response);
    }
    let mut text = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(response, 64 * 1024), &mut text)
        .map_err(|err| Error::Audio(format!("reading {url}: {err}")))?;
    let stream = playlist_entry(&String::from_utf8_lossy(&text))
        .ok_or_else(|| Error::Audio(format!("{url}: no stream in this playlist")))?;
    tracing::debug!(%url, %stream, "following a playlist");
    get(&stream)
}

fn is_playlist(content_type: &str) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    content_type.contains("mpegurl") || content_type.contains("scpls")
}

/// The first stream of an M3U or PLS playlist. HLS uses the M3U format for
/// something else, lists of short segments, which this plugin cannot play.
fn playlist_entry(text: &str) -> Option<String> {
    if text.contains("#EXT-X-") {
        return None;
    }
    text.lines()
        .map(str::trim)
        .map(|line| match line.split_once('=') {
            Some((key, value)) if key.to_ascii_lowercase().starts_with("file") => value.trim(),
            _ => line,
        })
        .find(|line| line.starts_with("http://") || line.starts_with("https://"))
        .map(str::to_owned)
}

/// A stream that ends once `stop` is set, wherever it is being read.
struct Stoppable<R> {
    stream: R,
    stop: Arc<AtomicBool>,
}

impl<R: std::io::Read> std::io::Read for Stoppable<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Ok(0);
        }
        self.stream.read(buffer)
    }
}

pub fn client(settings: &DecodeSettings) -> Result<reqwest::blocking::Client, Error> {
    reqwest::blocking::Client::builder()
        .connect_timeout(settings.connect_timeout)
        .user_agent(settings.user_agent.clone())
        .build()
        .map_err(|err| Error::Audio(format!("building the HTTP client: {err}")))
}

fn connect_and_probe(
    url: &str,
    settings: &DecodeSettings,
    ring: &Samples,
    stop: &Arc<AtomicBool>,
    on_air: &UnboundedSender<Announcement>,
) -> Result<Session, Error> {
    let client = client(settings)?;
    let response = open(&client, url, true)?;
    let interval = icy::interval(response.headers());

    // Reading what is no longer wanted takes the processor from what plays.
    let stream = Stoppable {
        stream: response,
        stop: Arc::clone(stop),
    };
    let (ring, on_air) = (Arc::clone(ring), on_air.clone());
    let audio = icy::Audio::new(stream, interval, move |what| {
        // It belongs to audio that has yet to be decoded and queued.
        let _ = on_air.send((ring::lock(&ring).end(), what));
    });

    Session::open(Box::new(ReadOnlySource::new(audio)), url)
}

impl Session {
    /// Find out what `source`, which is at `url`, contains.
    pub fn open(source: Box<dyn MediaSource>, url: &str) -> Result<Self, Error> {
        let mut reader = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                MediaSourceStream::new(source, MediaSourceStreamOptions::default()),
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|err| Error::Audio(format!("probing {url}: {err}")))?;

        let track = reader
            .first_track_known_codec(TrackType::Audio)
            .ok_or_else(|| Error::Audio(format!("{url}: no decodable audio track")))?;
        let track_id = track.id;
        let time_base = track.time_base;
        let duration = track
            .duration
            .zip(time_base)
            .and_then(|(duration, base)| to_std(base.calc_duration(duration)?));
        let Some(CodecParameters::Audio(audio_params)) = track.codec_params.clone() else {
            return Err(Error::Audio(format!(
                "{url}: track has no audio codec parameters"
            )));
        };
        let mut decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
            .map_err(|err| Error::Audio(format!("no decoder for {url}: {err}")))?;

        // Some containers (MP3 chief among them) do not reliably report the
        // sample rate in-band ahead of the data, so the format is learned from
        // the first successfully decoded packet rather than from codec_params.
        loop {
            let packet = reader
                .next_packet()
                .map_err(|err| Error::Audio(format!("reading {url}: {err}")))?
                .ok_or_else(|| {
                    Error::Audio(format!("{url}: stream ended before any audio decoded"))
                })?;
            if packet.track_id != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(audio_buf) => {
                    let spec = audio_buf.spec().clone();
                    let format = Format {
                        rate: spec.rate(),
                        channels: output_channels(spec.channels().count()),
                    };
                    let mut interleaved = Vec::new();
                    audio_buf.copy_to_vec_interleaved(&mut interleaved);
                    let first_samples =
                        downmix(&interleaved, spec.channels().count(), format.channels);
                    return Ok(Self {
                        reader,
                        decoder,
                        track_id,
                        time_base,
                        format,
                        duration,
                        first_samples,
                    });
                }
                // A single corrupt packet is not fatal for a live stream; try
                // the next one rather than aborting the whole connection.
                Err(SymphoniaError::DecodeError(_)) => {}
                Err(err) => return Err(Error::Audio(format!("decoding {url}: {err}"))),
            }
        }
    }

    /// The next samples, none for a corrupt packet. `Ok(None)` at the end.
    pub fn next_samples(&mut self) -> Result<Option<Vec<f32>>, SymphoniaError> {
        let Some(packet) = self.reader.next_packet()? else {
            return Ok(None);
        };
        if packet.track_id != self.track_id {
            return Ok(Some(Vec::new()));
        }
        match self.decoder.decode(&packet) {
            Ok(audio_buf) => {
                let channels = audio_buf.spec().channels().count();
                let mut interleaved = Vec::new();
                audio_buf.copy_to_vec_interleaved(&mut interleaved);
                Ok(Some(downmix(&interleaved, channels, self.format.channels)))
            }
            // A single corrupt packet is not fatal for a live stream.
            Err(SymphoniaError::DecodeError(_)) => Ok(Some(Vec::new())),
            Err(err) => Err(err),
        }
    }

    /// Go on at `position`, or close to it. Returns where that is.
    pub fn seek(&mut self, position: Duration) -> Result<Duration, SymphoniaError> {
        let to = SeekTo::Time {
            time: Time::try_from_secs_f64(position.as_secs_f64())
                .ok_or(SymphoniaError::SeekError(SeekErrorKind::OutOfRange))?,
            track_id: Some(self.track_id),
        };
        let seeked = self.reader.seek(SeekMode::Accurate, to)?;
        self.decoder.reset();
        Ok(self
            .time_base
            .and_then(|base| to_std(base.calc_time(seeked.actual_ts)?))
            .unwrap_or(position))
    }
}

fn to_std(time: Time) -> Option<Duration> {
    Duration::try_from_secs_f64(time.as_secs_f64()).ok()
}

/// Decode packets until the stream ends, errors, or `stop` is set, pushing
/// each onto `ring`.
fn decode_loop(session: &mut Session, ring: &Samples, capacity: usize, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        // EOF or a transport error ends this attempt; the caller reconnects.
        let Ok(Some(samples)) = session.next_samples() else {
            return;
        };
        ring::push_blocking(ring, &samples, capacity, stop);
    }
}

/// [`batahola_core::audio::ChannelLayout`] only has room for mono and
/// stereo, so anything wider must be downmixed before it ever reaches the
/// ring — internet radio essentially never streams more than stereo, but
/// this keeps a malformed or unusual station from producing an interleaving
/// mismatch instead of just sounding wrong.
#[must_use]
fn output_channels(input_channels: usize) -> u16 {
    if input_channels <= 1 { 1 } else { 2 }
}

/// Reinterleave `samples` (which has `input_channels` per frame) down to
/// `output_channels` per frame.
#[must_use]
fn downmix(samples: &[f32], input_channels: usize, output_channels: u16) -> Vec<f32> {
    if input_channels == usize::from(output_channels) || input_channels == 0 {
        return samples.to_vec();
    }
    match output_channels {
        // A frame is at most a handful of channels, so `len` fits an f32
        // exactly; this is an average, not a value ever read back as a count.
        1 => samples
            .chunks(input_channels)
            .map(|frame| {
                let count = f32::from(u16::try_from(frame.len()).unwrap_or(u16::MAX));
                frame.iter().sum::<f32>() / count
            })
            .collect(),
        _ => samples
            .chunks(input_channels)
            .flat_map(|frame| {
                let left = frame.first().copied().unwrap_or(0.0);
                let right = frame.get(1).copied().unwrap_or(left);
                [left, right]
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_ends_once_it_is_stopped() {
        use std::io::Read as _;
        let stop = Arc::new(AtomicBool::new(false));
        let mut stream = Stoppable {
            stream: std::io::repeat(1),
            stop: Arc::clone(&stop),
        };
        let mut buffer = [0; 8];
        assert_eq!(stream.read(&mut buffer).unwrap(), 8);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(stream.read(&mut buffer).unwrap(), 0);
    }

    #[test]
    fn a_playlist_names_its_first_stream() {
        assert_eq!(
            playlist_entry("#EXTM3U\r\n#EXTINF:-1,Radio\r\nhttp://a.example/live?x=1\r\n"),
            Some("http://a.example/live?x=1".to_owned())
        );
        assert_eq!(
            playlist_entry("[playlist]\nNumberOfEntries=1\nFile1=https://a.example/live\n"),
            Some("https://a.example/live".to_owned())
        );
        assert_eq!(
            playlist_entry("#EXTM3U\n#EXT-X-VERSION:3\nhttp://a/1.ts"),
            None
        );
        assert_eq!(playlist_entry("not a playlist"), None);
    }

    #[test]
    fn playlists_are_told_by_their_type() {
        assert!(is_playlist("audio/x-mpegurl"));
        assert!(is_playlist("application/vnd.apple.mpegurl; charset=utf-8"));
        assert!(is_playlist("audio/x-scpls"));
        assert!(!is_playlist("audio/mpeg"));
    }

    #[test]
    fn output_channels_clamps_to_mono_or_stereo() {
        assert_eq!(output_channels(1), 1);
        assert_eq!(output_channels(2), 2);
        assert_eq!(output_channels(6), 2);
    }

    #[test]
    fn downmix_is_a_passthrough_when_channels_already_match() {
        assert_eq!(
            downmix(&[1.0, 2.0, 3.0, 4.0], 2, 2),
            vec![1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn downmix_stereo_to_mono_averages_each_frame() {
        assert_eq!(downmix(&[1.0, 3.0, 2.0, 2.0], 2, 1), vec![2.0, 2.0]);
    }

    #[test]
    fn downmix_mono_to_stereo_duplicates_the_channel() {
        assert_eq!(downmix(&[1.0, 2.0], 1, 2), vec![1.0, 1.0, 2.0, 2.0]);
    }

    #[test]
    fn downmix_surround_to_stereo_keeps_the_first_two_channels() {
        // 4-channel frames [L, R, Ls, Rs]; only L/R survive.
        assert_eq!(
            downmix(&[1.0, 2.0, 9.0, 9.0, 3.0, 4.0, 9.0, 9.0], 4, 2),
            vec![1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn backoff_doubles_then_saturates() {
        let base = Duration::from_millis(500);
        let max = Duration::from_secs(30);
        assert_eq!(backoff(0, base, max), base);
        assert_eq!(backoff(1, base, max), Duration::from_secs(1));
        assert_eq!(backoff(2, base, max), Duration::from_secs(2));
        assert_eq!(backoff(60, base, max), max);
    }
}
