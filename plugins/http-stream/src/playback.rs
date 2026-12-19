//! The PipeWire output node this plugin owns.
//!
//! Unlike aux or Bluetooth, there is no existing node to name by property
//! match: the audio is produced by this process, so this plugin must create
//! the node itself and report its id via
//! [`batahola_plugin::PluginContext::announce_node`]. Runs on its own OS
//! thread for the same reason `plugins/aux/src/capture.rs` does: `pipewire-rs`
//! is callback-driven around its own main loop and is not `Send`.

use std::{mem::size_of, thread};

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

use crate::{decode::Format, ring::Samples};

enum Msg {
    Quit,
}

/// A running PipeWire output node. Dropping this asks its thread to tear the
/// node down and joins it, so the node is gone by the time drop returns.
pub struct PlaybackNode {
    quit: pw_channel::Sender<Msg>,
    handle: Option<thread::JoinHandle<()>>,
}

// `pipewire::channel::Sender` does not implement `Debug`.
impl std::fmt::Debug for PlaybackNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackNode").finish_non_exhaustive()
    }
}

impl PlaybackNode {
    /// Spawn the PipeWire thread and block until the node exists (or setup
    /// fails), returning its global id for
    /// [`batahola_plugin::PluginContext::announce_node`].
    ///
    /// `samples` is drained by the realtime `process` callback as PipeWire
    /// pulls audio; it must already be producing data close to the returned
    /// format by the time playback should be audible, or the node simply
    /// plays silence — there is no separate "not ready yet" signal.
    pub fn spawn(
        node_name: String,
        format: Format,
        samples: Samples,
    ) -> Result<(Self, u32), pipewire::Error> {
        let (quit_tx, quit_rx) = pw_channel::channel::<Msg>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, pipewire::Error>>();

        let handle = thread::Builder::new()
            .name("http-stream-pw".into())
            .spawn(move || {
                if let Err(err) = run(&node_name, format, &samples, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(err));
                }
            })
            .expect("failed to spawn the PipeWire playback thread");

        let node_id = match ready_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(pipewire::Error::CreationFailed),
        }?;

        Ok((
            Self {
                quit: quit_tx,
                handle: Some(handle),
            },
            node_id,
        ))
    }
}

impl Drop for PlaybackNode {
    fn drop(&mut self) {
        // `pw_main_loop_quit` is the one call in this API meant to be made
        // from outside the loop's own thread — see `pipewire::channel`,
        // which exists specifically to deliver it there.
        let _ = self.quit.send(Msg::Quit);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run(
    node_name: &str,
    format: Format,
    samples: &Samples,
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
        // Not left to autoconnect: the daemon links this node explicitly
        // once it has a node id, and must not race a PipeWire-policy link to
        // whatever the current default sink is — see `docs/ARCHITECTURE.md`
        // on the daemon deciding what links to what.
    };

    let stream = StreamRc::new(core, node_name, props)?;
    let stride = usize::from(format.channels) * size_of::<f32>();
    let channels = format.channels;
    let samples = std::sync::Arc::clone(samples);

    // `connect` is asynchronous: the global id does not exist until the
    // server has answered, and reading it straight after `connect` yields
    // SPA_ID_INVALID. Announced to the daemon, that left it retrying an
    // attach against a node it could never find, and the station never
    // played. The id is reported once the stream has left Connecting.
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
                    tracing::warn!(%err, "http stream node failed");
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

                let want_frames = slice.len() / stride.max(1);
                let want_samples = want_frames * usize::from(channels);
                let written_samples = {
                    let mut queue = samples
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let take = want_samples.min(queue.len());
                    for (i, sample) in queue.drain(..take).enumerate() {
                        let at = i * size_of::<f32>();
                        slice[at..at + size_of::<f32>()].copy_from_slice(&sample.to_le_bytes());
                    }
                    take
                };
                let written_bytes = written_samples * size_of::<f32>();
                // Underrun: pad with silence rather than replaying stale
                // bytes or leaving the tail uninitialised.
                slice[written_bytes..].fill(0);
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
    audio_info.set_rate(format.rate);
    audio_info.set_channels(u32::from(format.channels));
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

    let main_loop_for_quit = main_loop.clone();
    let _receiver = quit_rx.attach(main_loop.loop_(), move |Msg::Quit| {
        main_loop_for_quit.quit();
    });

    main_loop.run();
    Ok(())
}
