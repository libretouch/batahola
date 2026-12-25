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

use batahola_core::{Error, Result, SourceId};
use batahola_plugin::PluginContext;

use crate::{
    decode::{self, DecodeSettings},
    descriptor,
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
) -> Result<(decode::Format, Decoding)> {
    let decoding = Decoding(Arc::default());
    let (format_tx, format_rx) = tokio::sync::oneshot::channel();
    decode::spawn(
        station.url.clone(),
        decode_settings(settings),
        Arc::clone(ring),
        Arc::clone(&decoding.0),
        format_tx,
    );
    let format = format_rx
        .await
        .map_err(|_| Error::Audio(format!("{}: decode thread ended unexpectedly", station.id)))??;
    Ok((format, decoding))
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

async fn report_metadata(context: &PluginContext, source: &SourceId, station: &Station) {
    let meta = crate::catalogue::metadata_for(source, station);
    if let Err(err) = context.report_metadata(source, &meta).await {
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
    format: decode::Format,
    station: Station,
}

impl Prepared {
    /// Connect to `station`, begin decoding, and create the PipeWire node for
    /// its actual format.
    pub async fn new(station: Station, settings: &Settings) -> Result<Self> {
        let ring = ring::new_ring();
        let (format, decoding) = probe(&station, settings, &ring).await?;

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

        report_metadata(context, source, &prepared.station).await;

        Ok(Self {
            playback: prepared.playback,
            ring: prepared.ring,
            decode_settings: decode_settings(settings),
            decoding: prepared.decoding,
            format: prepared.format,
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
        decode::spawn(
            self.station.url.clone(),
            self.decode_settings.clone(),
            Arc::clone(&self.ring),
            Arc::clone(&decoding.0),
            format_tx,
        );
        self.decoding = decoding;
    }

    fn clear(&self) {
        ring::lock(&self.ring).clear();
    }
}
