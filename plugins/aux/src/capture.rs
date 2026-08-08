//! Metering-only PipeWire capture stream for level-based activation.
//!
//! `pipewire-rs` is callback-driven around its own main loop and is not
//! `Send` — the same constraint described for the audio backend in
//! `docs/plans/02-pipewire-backend.md`. This runs on a dedicated OS thread
//! that owns the loop and forwards peak levels to the async side over a
//! channel; nothing here is unit tested, because it cannot be without a
//! running PipeWire server. The decisions that matter — the gate's state
//! machine and the event-to-action mapping — live in
//! [`batahola_plugin::gate`] and [`crate::gate_action`], both tested without
//! one. Keep this file a thin shell: every `if`/`match` added here for
//! anything beyond wiring is a decision that escaped its test.

use std::thread;

use pipewire::{
    context::ContextRc,
    keys,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{Object, Pod, Value, serialize::PodSerializer},
        utils::{Direction, SpaTypes},
    },
    stream::{StreamFlags, StreamRc},
};
use tokio::sync::mpsc;

/// One peak-level measurement, forwarded from the capture thread to the
/// async task that owns the [`SignalGate`](batahola_plugin::SignalGate).
#[derive(Debug, Clone, Copy)]
pub struct Level {
    pub peak_dbfs: f32,
}

/// Spawn the metering thread for the capture node matching `target`.
///
/// `target` is the plugin's configured `node_match_value`. PipeWire's
/// `TARGET_OBJECT` stream property accepts a node name or an object serial,
/// which is exactly what a `node_match_key = "node.name"` configuration
/// provides — the documented default (see `settings.rs`). A deployment that
/// matches on a different property will still connect (PipeWire falls back
/// to autoconnecting the default capture device rather than failing), but
/// may not be metering the node the daemon actually linked; this is a
/// documented limitation of targeting by name rather than by resolved id, not
/// something this thread can detect on its own.
///
/// The returned `JoinHandle` is not currently joined anywhere but process
/// exit — the thread runs for the plugin's lifetime, same as the daemon
/// connection `batahola_plugin::run` holds.
pub fn spawn(target: String, tx: mpsc::UnboundedSender<Level>) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("aux-meter".into())
        .spawn(move || {
            if let Err(err) = run(&target, &tx) {
                tracing::warn!(%err, "aux metering thread ended");
            }
        })
        .expect("failed to spawn the aux metering thread")
}

fn run(target: &str, tx: &mpsc::UnboundedSender<Level>) -> Result<(), pipewire::Error> {
    pipewire::init();

    let main_loop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;

    let props = properties! {
        *keys::MEDIA_TYPE => "Audio",
        *keys::MEDIA_CATEGORY => "Capture",
        *keys::MEDIA_ROLE => "Music",
        *keys::TARGET_OBJECT => target,
        // Metering only. The daemon links the same capture node to the sink
        // separately (a PipeWire source supports several consumers), so this
        // stream never competes for or claims playback.
    };

    let stream = StreamRc::new(core, "aux-meter", props)?;
    let tx = tx.clone();

    let _listener = stream
        .add_local_listener::<()>()
        .process(move |stream, ()| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let Some(bytes) = data.data() else { return };

            let samples: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let peak_dbfs = batahola_plugin::gate::peak_dbfs(&samples);
            let _ = tx.send(Level { peak_dbfs });
        })
        .register()?;

    // Request native (F32) samples at whatever rate/channel count the graph
    // is already running, mirroring pipewire-rs's own audio-capture example.
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    let format_request = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let bytes = PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(format_request),
    )
    .map_err(|_| pipewire::Error::CreationFailed)?
    .0
    .into_inner();
    let pod = Pod::from_bytes(&bytes).ok_or(pipewire::Error::CreationFailed)?;
    let mut params = [pod];

    stream.connect(
        Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    main_loop.run();
    Ok(())
}
