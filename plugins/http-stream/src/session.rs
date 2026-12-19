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

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use batahola_core::{Error, Result, SourceId};
use batahola_plugin::PluginContext;

use crate::{
    decode::{self, DecodeSettings},
    descriptor, playback,
    ring::{self, Samples},
    settings::{Settings, StationConfig},
};

fn decode_settings(settings: &Settings) -> DecodeSettings {
    DecodeSettings {
        connect_timeout: std::time::Duration::from_millis(settings.connect_timeout_ms),
        reconnect_delay: std::time::Duration::from_millis(settings.reconnect_delay_ms),
        max_reconnect_delay: std::time::Duration::from_millis(settings.max_reconnect_delay_ms),
        user_agent: settings.user_agent.clone(),
        buffer_ms: settings.buffer_ms,
    }
}

/// Probe `station` by connecting and decoding until its format is known,
/// pushing whatever decodes onto `ring` as it goes. Returns once the format
/// is known; decoding continues in the background regardless.
async fn probe(
    station: &StationConfig,
    settings: &Settings,
    ring: &Samples,
) -> Result<(decode::Format, Arc<AtomicBool>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let (format_tx, format_rx) = tokio::sync::oneshot::channel();
    decode::spawn(
        station.url.clone(),
        decode_settings(settings),
        Arc::clone(ring),
        Arc::clone(&stop),
        format_tx,
    );
    let format = format_rx
        .await
        .map_err(|_| Error::Audio(format!("{}: decode thread ended unexpectedly", station.id)))??;
    Ok((format, stop))
}

async fn apply_format(
    context: &PluginContext,
    display_name: &str,
    format: decode::Format,
) -> Result<()> {
    let updated =
        descriptor::descriptor_with_format(display_name, descriptor::stream_format(format));
    context
        .update_sources(&[updated])
        .await
        .map_err(|err| Error::Audio(format!("updating the declared stream format: {err}")))
}

async fn report_metadata(context: &PluginContext, source: &SourceId, station: &StationConfig) {
    let meta = crate::catalogue::metadata_for(source, station);
    if let Err(err) = context.report_metadata(source, &meta).await {
        tracing::warn!(%err, station = %station.id, "report_metadata failed");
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
    stop_current: Arc<AtomicBool>,
    pub station: StationConfig,
}

impl Session {
    /// Claim the audio path: create the PipeWire node for `station`'s actual
    /// format, announce it, and begin decoding.
    pub async fn start(
        context: &PluginContext,
        source: &SourceId,
        display_name: &str,
        station: StationConfig,
        settings: &Settings,
    ) -> Result<Self> {
        let ring = ring::new_ring();
        let (format, stop) = probe(&station, settings, &ring).await?;

        // Must happen before `announce_node`: the daemon reads the
        // descriptor's format at that point to decide how to resample this
        // node into the graph — see `attach_and_fade_in` in
        // `batahola-daemon`.
        apply_format(context, display_name, format).await?;

        let node_name = format!("batahola-http-stream-{}", station.id);
        let ring_for_thread = Arc::clone(&ring);
        let (playback_node, node_id) = tokio::task::spawn_blocking(move || {
            playback::PlaybackNode::spawn(node_name, format, ring_for_thread)
        })
        .await
        .map_err(|err| Error::Audio(format!("playback thread panicked: {err}")))?
        .map_err(|err| Error::Audio(format!("starting playback: {err}")))?;

        context
            .announce_node(source, node_id)
            .await
            .map_err(|err| Error::Audio(format!("announcing the node: {err}")))?;

        report_metadata(context, source, &station).await;

        Ok(Self {
            playback: playback_node,
            ring,
            decode_settings: decode_settings(settings),
            stop_current: stop,
            station,
        })
    }

    /// Stop feeding the node without tearing it down, so a following
    /// [`Self::resume`] does not need to recreate the PipeWire node —
    /// `Control1.Stop`'s contract, see the module docs.
    pub fn stop_decode(&self) {
        self.stop_current.store(true, Ordering::Relaxed);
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
        {
            let mut queue = self
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.clear();
        }
        let stop = Arc::new(AtomicBool::new(false));
        // The format is already fixed by the running node; nothing reads
        // this station's format again, so the reply is not worth waiting on.
        let (format_tx, _format_rx) = tokio::sync::oneshot::channel();
        decode::spawn(
            self.station.url.clone(),
            self.decode_settings.clone(),
            Arc::clone(&self.ring),
            Arc::clone(&stop),
            format_tx,
        );
        self.stop_current = stop;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop_decode();
    }
}
