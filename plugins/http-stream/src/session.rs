//! One active playback session for this plugin's single source: the
//! PipeWire node it owns, and whichever decode thread is currently feeding
//! it.
//!
//! A session outlives `Control1.Stop` (see [`Session::stop_decode`] /
//! [`Session::resume`]) but not a station switch or `deactivate` — the node's
//! PipeWire stream is connected at a fixed sample rate and channel count
//! once, at [`Session::start`], so a different station (which may be encoded
//! differently) gets a fresh node rather than an attempt to renegotiate a
//! connected stream.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use batahola_core::{Error, Result, SourceId, TrackMetadata};
use batahola_plugin::PluginContext;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::{
    decode::{self, Announcement, DecodeSettings},
    descriptor,
    icy::OnAir,
    library::Station,
    playback,
    ring::{self, Samples},
    settings::Settings,
    sources::Sources,
};

/// How long a station takes to fade out when it is stopped or replaced.
const FADE_OUT: Duration = Duration::from_millis(300);

/// How long what left the ring may still be on its way to the speaker.
const PLAYED: Duration = Duration::from_millis(50);

/// How often to look whether something can be heard yet.
const HEARD: Duration = Duration::from_millis(250);

pub fn decode_settings(settings: &Settings) -> DecodeSettings {
    DecodeSettings {
        connect_timeout: std::time::Duration::from_millis(settings.connect_timeout_ms),
        reconnect_delay: std::time::Duration::from_millis(settings.reconnect_delay_ms),
        max_reconnect_delay: std::time::Duration::from_millis(settings.max_reconnect_delay_ms),
        user_agent: settings.user_agent.clone(),
        buffer_ms: settings.buffer_ms,
    }
}

/// Ends the decode thread it belongs to when dropped, so that no path out of a
/// session -- an error half way, a start that was cancelled -- leaves one
/// running.
#[derive(Debug)]
struct Decoding(Arc<AtomicBool>);

impl Decoding {
    fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Drop for Decoding {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Probe `station` by connecting and decoding until its format is known,
/// pushing whatever decodes onto `ring` as it goes. Returns once the format
/// is known; decoding continues in the background regardless.
async fn probe(
    station: &Station,
    settings: &Settings,
    ring: &Samples,
) -> Result<(decode::Format, Decoding, UnboundedReceiver<Announcement>)> {
    let decoding = Decoding(Arc::default());
    let (format_tx, format_rx) = tokio::sync::oneshot::channel();
    let (on_air_tx, on_air) = mpsc::unbounded_channel();
    decode::spawn(
        station.url.clone(),
        decode_settings(settings),
        Arc::clone(ring),
        Arc::clone(&decoding.0),
        format_tx,
        on_air_tx,
    );
    let format = format_rx
        .await
        .map_err(|_| Error::Audio(format!("{}: decode thread ended unexpectedly", station.id)))??;
    Ok((format, decoding, on_air))
}

async fn apply_format(
    context: &PluginContext,
    sources: &Sources,
    display_name: &str,
    format: decode::Format,
) -> Result<()> {
    let updated =
        descriptor::descriptor_with_format(display_name, descriptor::stream_format(format));
    sources
        .set_radio(context, updated)
        .await
        .map_err(|err| Error::Audio(format!("updating the declared stream format: {err}")))
}

/// What a station plays: the track, if the station says which, and otherwise the
/// station itself.
fn describe(source: &SourceId, station: &Station, on_air: &OnAir) -> TrackMetadata {
    let mut meta = crate::catalogue::metadata_for(source, station);
    let plain = |text: &str| -> String {
        text.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    // Many send their own name between two songs, alone or before a slogan.
    let is_station = |text: &str| plain(text) == plain(&station.name);
    let text = on_air.text.as_deref().filter(|text| !is_station(text));
    let Some(text) = text else {
        return meta;
    };
    let (artist, title) = match text.split_once(" - ") {
        Some((artist, title)) if !artist.trim().is_empty() && !title.trim().is_empty() => {
            (Some(artist.trim()), title.trim())
        }
        _ => (None, text),
    };
    meta.station = meta.title.replace(title.to_owned());
    meta.artist = artist
        .filter(|artist| !is_station(artist))
        .map(str::to_owned);
    if on_air.artwork.is_some() {
        meta.artwork_uri.clone_from(&on_air.artwork);
    }
    meta
}

/// Reports what is on, each time once it can be heard.
#[derive(Debug, Clone)]
struct Reporter {
    context: PluginContext,
    source: SourceId,
    station: Station,
}

impl Reporter {
    async fn report(&self, on_air: &OnAir) {
        let meta = describe(&self.source, &self.station, on_air);
        report_metadata(&self.context, &self.source, &self.station, &meta).await;
    }

    /// Go on until the decode thread that sends to `announcements` ends.
    fn follow(&self, ring: &Samples, mut announcements: UnboundedReceiver<Announcement>) {
        let (this, ring) = (self.clone(), Arc::clone(ring));
        tokio::spawn(async move {
            let mut last = OnAir::default();
            while let Some((at, on_air)) = announcements.recv().await {
                while ring::lock(&ring).played() < at {
                    // The thread ends when it is stopped, and with it what it
                    // had queued.
                    if announcements.is_closed() {
                        return;
                    }
                    tokio::time::sleep(HEARD).await;
                }
                if on_air != last {
                    this.report(&on_air).await;
                    last = on_air;
                }
            }
        });
    }
}

async fn report_metadata(
    context: &PluginContext,
    source: &SourceId,
    station: &Station,
    meta: &TrackMetadata,
) {
    if let Err(err) = context.report_metadata(source, meta).await {
        tracing::warn!(%err, station = %station.id, "report_metadata failed");
    }
}

/// A station that is ready to play and that nobody hears yet. Dropping it
/// leaves nothing behind.
#[derive(Debug)]
pub struct Prepared {
    playback: playback::PlaybackNode,
    node_id: u32,
    ring: Samples,
    decoding: Decoding,
    on_air: UnboundedReceiver<Announcement>,
    format: decode::Format,
    station: Station,
}

impl Prepared {
    /// Connect to `station`, begin decoding, and create the PipeWire node for
    /// its actual format.
    pub async fn new(station: Station, settings: &Settings) -> Result<Self> {
        let ring = ring::new_ring();
        let (format, decoding, on_air) = probe(&station, settings, &ring).await?;

        let node_name = format!("batahola-http-stream-{}", station.id.replace(':', "-"));
        let ring_for_thread = Arc::clone(&ring);
        let (playback, node_id) = tokio::task::spawn_blocking(move || {
            playback::PlaybackNode::spawn(node_name, format, ring_for_thread)
        })
        .await
        .map_err(|err| Error::Audio(format!("playback thread panicked: {err}")))?
        .map_err(|err| Error::Audio(format!("starting playback: {err}")))?;

        Ok(Self {
            playback,
            node_id,
            ring,
            decoding,
            on_air,
            format,
            station,
        })
    }
}

#[derive(Debug)]
pub struct Session {
    /// Never read directly: kept alive so the PipeWire node stays up for
    /// this session's lifetime, and torn down by its `Drop` impl when the
    /// session ends.
    #[allow(dead_code)]
    playback: playback::PlaybackNode,
    ring: Samples,
    decode_settings: DecodeSettings,
    decoding: Decoding,
    format: decode::Format,
    reporter: Reporter,
    pub station: Station,
}

impl Session {
    /// Claim the audio path for the station in `prepared`.
    ///
    /// `previous` plays until now and fades out first: the daemon replaces a
    /// node of the same source at once, which clicks.
    pub async fn start(
        context: &PluginContext,
        source: &SourceId,
        sources: &Sources,
        settings: &Settings,
        prepared: Prepared,
        previous: Option<&Self>,
    ) -> Result<Self> {
        if let Some(previous) = previous {
            tokio::time::sleep(previous.stop_decode() + PLAYED).await;
        }

        // Must happen before `announce_node`: the daemon reads the
        // descriptor's format at that point to decide how to resample this
        // node into the graph — see `attach_and_fade_in` in
        // `batahola-daemon`.
        apply_format(context, sources, &settings.display_name, prepared.format).await?;
        context
            .announce_node(source, prepared.node_id)
            .await
            .map_err(|err| Error::Audio(format!("announcing the node: {err}")))?;

        let reporter = Reporter {
            context: context.clone(),
            source: source.clone(),
            station: prepared.station.clone(),
        };
        reporter.report(&OnAir::default()).await;
        reporter.follow(&prepared.ring, prepared.on_air);

        Ok(Self {
            playback: prepared.playback,
            ring: prepared.ring,
            decode_settings: decode_settings(settings),
            decoding: prepared.decoding,
            format: prepared.format,
            reporter,
            station: prepared.station,
        })
    }

    /// Stop feeding the node without tearing it down, so a following
    /// [`Self::resume`] does not need to recreate the PipeWire node —
    /// `Control1.Stop`'s contract, see the module docs.
    ///
    /// What is buffered would play on for seconds, so it is faded out. Returns
    /// how long that takes.
    pub fn stop_decode(&self) -> Duration {
        self.decoding.stop();
        ring::fade_out(&self.ring, FADE_OUT, self.format.rate, self.format.channels)
    }

    /// Whether [`Self::stop_decode`] was the last thing asked of it.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.decoding.0.load(Ordering::Relaxed)
    }

    /// Resume decoding the same station into the same node — the `play()`
    /// fast path after [`Self::stop_decode`].
    ///
    /// Clears whatever is left in the ring first: the previous decode
    /// thread was only just told to stop and may still land a few more
    /// samples before it notices, but starting from empty means the worst
    /// case is a few stray milliseconds at the seam rather than stale audio
    /// blocking the new stream.
    pub fn resume(&mut self) {
        self.decoding.stop();
        self.clear();
        let decoding = Decoding(Arc::default());
        // The format is already fixed by the running node; nothing reads
        // this station's format again. With nobody waiting for it, the thread
        // also keeps trying if the station does not answer at first.
        let (format_tx, _) = tokio::sync::oneshot::channel();
        let (on_air_tx, on_air) = mpsc::unbounded_channel();
        decode::spawn(
            self.station.url.clone(),
            self.decode_settings.clone(),
            Arc::clone(&self.ring),
            Arc::clone(&decoding.0),
            format_tx,
            on_air_tx,
        );
        self.reporter.follow(&self.ring, on_air);
        self.decoding = decoding;
    }

    fn clear(&self) {
        ring::lock(&self.ring).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_station_says_what_it_plays_or_is_shown_itself() {
        let source = SourceId::new("radio");
        let station = Station {
            name: "Rock Antenne Perlen".into(),
            logo: Some("http://a/logo.png".into()),
            ..Station::default()
        };
        let describe = |text: Option<&str>, cover: Option<&str>| {
            let on_air = OnAir {
                text: text.map(str::to_owned),
                artwork: cover.map(str::to_owned),
            };
            describe(&source, &station, &on_air)
        };
        let name = Some("Rock Antenne Perlen");
        let logo = crate::artwork::address(station.logo.clone());
        for (text, artist, title) in [
            ("A - B - C", Some("A"), "B - C"),
            ("The late news", None, "The late news"),
            ("A - ", None, "A - "),
            ("*** ROCK ANTENNE Perlen - Nonstop!", None, "Nonstop!"),
        ] {
            let track = describe(Some(text), None);
            assert_eq!(track.artist.as_deref(), artist);
            assert_eq!(track.title.as_deref(), Some(title));
            assert_eq!(track.station.as_deref(), name);
            assert_eq!(track.artwork_uri, logo);
            assert!(track.is_live());
        }
        for text in [None, Some("ROCK ANTENNE - Perlen")] {
            let none = describe(text, Some("http://a/cover.jpg"));
            assert_eq!(none.title.as_deref(), name);
            assert_eq!((none.artist, none.station), (None, None));
            assert_eq!(none.artwork_uri, logo);
        }
        let cover = Some("http://a/cover.jpg");
        assert_eq!(describe(Some("A - B"), cover).artwork_uri.as_deref(), cover);
    }
}
