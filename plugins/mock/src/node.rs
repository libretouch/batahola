//! The PipeWire output node the mock owns.
//!
//! Same shape as `plugins/http-stream/src/playback.rs` — `pipewire-rs` is
//! callback-driven around a main loop that is not `Send`, so the node lives
//! on its own OS thread — but with no ring buffer behind it. The generator is
//! cheap enough to run inside the realtime callback, which also removes the
//! producer thread as a source of underruns a test might otherwise have to
//! explain.

use std::{
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use pipewire::{
    channel::{self as pw_channel},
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
    stream::{StreamFlags, StreamRc, StreamState},
};

use crate::tone::Tone;

enum Msg {
    Quit,
}

/// Whether the node currently emits the tone or silence.
///
/// Separate from the node's existence so a test can pause and resume without
/// tearing the graph down and back up: a rebuilt node changes ids and forces
/// the daemon to re-link, which is not what "pause" means anywhere else.
pub type Playing = Arc<AtomicBool>;

/// A live PipeWire node. Dropping it asks the thread to quit and joins, so
/// the node is gone by the time drop returns.
pub struct ToneNode {
    quit: pw_channel::Sender<Msg>,
    handle: Option<thread::JoinHandle<()>>,
    playing: Playing,
}

impl std::fmt::Debug for ToneNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToneNode")
            .field("playing", &self.playing.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// What the node should generate.
#[derive(Debug, Clone, Copy)]
pub struct ToneSpec {
    pub rate: u32,
    pub channels: u16,
    pub frequency: f32,
    pub amplitude: f32,
}

impl ToneNode {
    /// Spawn the thread and block until the node exists, returning its global
    /// id for `PluginContext::announce_node`.
    pub fn spawn(node_name: String, spec: ToneSpec) -> Result<(Self, u32), pipewire::Error> {
        let (quit_tx, quit_rx) = pw_channel::channel::<Msg>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, pipewire::Error>>();
        let playing: Playing = Arc::new(AtomicBool::new(true));
        let playing_for_thread = Arc::clone(&playing);

        let handle = thread::Builder::new()
            .name("mock-pw".into())
            .spawn(move || {
                if let Err(err) = run(&node_name, spec, &playing_for_thread, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(err));
                }
            })
            .expect("failed to spawn the PipeWire thread");

        let node_id = match ready_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(pipewire::Error::CreationFailed),
        }?;

        Ok((
            Self {
                quit: quit_tx,
                handle: Some(handle),
                playing,
            },
            node_id,
        ))
    }

    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }
}

impl Drop for ToneNode {
    fn drop(&mut self) {
        let _ = self.quit.send(Msg::Quit);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run(
    node_name: &str,
    spec: ToneSpec,
    playing: &Playing,
    quit_rx: pw_channel::Receiver<Msg>,
    ready: &std::sync::mpsc::Sender<Result<u32, pipewire::Error>>,
) -> Result<(), pipewire::Error> {
    pipewire::init();

    let main_loop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;

    let props = properties! {
        *keys::MEDIA_TYPE => "Audio",
        *keys::MEDIA_CATEGORY => "Playback",
        *keys::MEDIA_ROLE => "Music",
        *keys::MEDIA_CLASS => "Stream/Output/Audio",
        *keys::NODE_NAME => node_name,
        // No autoconnect, for the same reason http-stream gives: the daemon
        // decides what links to what, and a policy link to the default sink
        // would race it.
    };

    let stream = StreamRc::new(core, node_name, props)?;
    let channels = spec.channels.max(1);
    let stride = usize::from(channels) * size_of::<f32>();
    let mut tone = Tone::new(spec.frequency, spec.rate, spec.amplitude);
    let playing = Arc::clone(playing);

    // `connect` is asynchronous: the global id does not exist until the
    // server has answered, and reading it before then yields SPA_ID_INVALID.
    // Announcing that to the daemon leaves it retrying an attach against a
    // node that can never be found, so the id is only reported once the
    // stream has left Connecting.
    let ready_for_state = ready.clone();
    let mut reported = false;

    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |stream, (), _old, new| {
            if reported {
                return;
            }
            match new {
                StreamState::Paused | StreamState::Streaming => {
                    reported = true;
                    let _ = ready_for_state.send(Ok(stream.node_id()));
                }
                StreamState::Error(err) => {
                    reported = true;
                    tracing::warn!(%err, "mock stream failed");
                    let _ = ready_for_state.send(Err(pipewire::Error::CreationFailed));
                }
                StreamState::Unconnected | StreamState::Connecting => {}
            }
        })
        .process(move |stream, ()| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let total_bytes = {
                let Some(slice) = data.data() else { return };
                let frames = slice.len() / stride.max(1);
                let samples = frames * usize::from(channels);

                let mut scratch = vec![0.0_f32; samples];
                if playing.load(Ordering::Relaxed) {
                    tone.fill(&mut scratch, channels);
                } else {
                    // Silence rather than a torn-down node: see `Playing`.
                    Tone::fill_silence(&mut scratch);
                }

                for (i, sample) in scratch.iter().enumerate() {
                    let at = i * size_of::<f32>();
                    slice[at..at + size_of::<f32>()].copy_from_slice(&sample.to_le_bytes());
                }
                let written = samples * size_of::<f32>();
                slice[written..].fill(0);
                slice.len()
            };

            let chunk = data.chunk_mut();
            *chunk.size_mut() = u32::try_from(total_bytes).unwrap_or(u32::MAX);
            *chunk.stride_mut() = i32::try_from(stride).unwrap_or(i32::MAX);
            *chunk.offset_mut() = 0;
        })
        .register()?;

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(spec.rate);
    audio_info.set_channels(u32::from(channels));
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
        Direction::Output,
        None,
        StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    // The id is sent from the state-changed callback once the server has
    // assigned one, which cannot happen until this loop is running.
    let main_loop_for_quit = main_loop.clone();
    let _receiver = quit_rx.attach(main_loop.loop_(), move |Msg::Quit| {
        main_loop_for_quit.quit();
    });

    main_loop.run();
    Ok(())
}
