//! The PipeWire backend.
//!
//! # Intended graph
//!
//! ```text
//!   plugin node ─┐
//!   plugin node ─┼─> [adapter/resampler per link] ─> filter-chain ─> ALSA sink
//!   aux capture ─┘        (mode from plan_resampling)   (vol/EQ)      (driver)
//! ```
//!
//! # Status
//!
//! `pipewire-rs` is callback-driven around its own main loop and is not
//! `Send`, so it runs on a dedicated OS thread that owns the `MainLoop`,
//! `Context`, `Core`, and `Registry`. [`PipewireBackend`] is a handle: every
//! [`AudioBackend`] method sends a command down a [`pipewire::channel`] (which
//! wakes the loop, unlike a plain `std::sync::mpsc`) and blocks on a reply
//! with a two-second timeout, so a wedged audio thread cannot wedge the whole
//! daemon.
//!
//! What is implemented, in the priority order from the plan:
//!
//! 1. **Connect and resolve the sink** — done, with a known simplification:
//!    this backend *finds* an existing `Audio/Sink` node rather than creating
//!    one. When `config.device` is empty it takes the first `Audio/Sink` it
//!    sees, because reading the session manager's `default.audio.sink`
//!    metadata is not implemented. [`PipewireBackend::sink_properties`]
//!    (frozen, tested) describes properties for a sink *created* by this
//!    process; nothing here calls `create_object` with them, so on a system
//!    with no session-managed ALSA sink already up, connecting waits
//!    [`SINK_WAIT`] for one to appear and then fails with "no PipeWire sink
//!    found". Getting an ALSA sink node created via the `adapter` factory
//!    correctly is real, untested work this pass did not attempt — see the
//!    workstream report.
//! 2. **Track the registry** — done. Every node's properties are logged at
//!    `debug` on first sight (see [`on_global`]) and kept in
//!    [`registry::NodeRegistry`].
//! 3. **Link and unlink** — done. Ports are paired by `audio.channel` with a
//!    positional fallback (see [`ports::pair_ports`]); `detach` is idempotent.
//! 4. **Gain** — done. `channelVolumes` is built as a POD in [`gain`] and
//!    applied with `Node::set_param`.
//! 5. **Match resolution** — done, as an inherent method (see
//!    [`AudioBackend::resolve_node`]).
//!
//! Everything that touches PipeWire objects lives in this thread-only shell
//! and is not unit tested — it cannot be without a running server. The parts
//! that matter (port pairing, match resolution, the gain POD, the
//! reply-timeout) are pulled out into plain-data free functions in the
//! sibling modules and tested there.

mod gain;
mod ports;
mod registry;
mod route;
mod sink;

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use pipewire::{
    context::ContextRc,
    core::{CoreRc, PW_ID_CORE},
    device::{Device, DeviceListener},
    link::Link,
    main_loop::MainLoopRc,
    node::{Node, NodeListener},
    registry::{GlobalObject, Listener as RegistryListener, RegistryRc},
    spa::{param::ParamType, pod::Pod, utils::dict::DictRef},
    types::ObjectType,
};

use batahola_core::{Error, Result, SampleRate, StreamFormat, Volume};

use crate::{
    backend::{AudioBackend, NodeId, StreamHandle},
    config::{SinkConfig, VolumeLaw},
    resample::{explain, plan_resampling},
};
use ports::{PairingStrategy, PortInfo, pair_ports};
use registry::{NodeRegistry, PropertyMap};
use route::RouteTarget;
use sink::is_target_sink;

/// How long a trait method waits for the audio thread to reply before giving
/// up. Generous enough for a graph edit, short enough that a wedged thread
/// cannot wedge the daemon.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

/// How long [`connect`] waits for the session manager to publish an
/// `Audio/Sink` before it gives up.
///
/// This process finds the sink, it does not create it, so on a cold boot --
/// and after every PipeWire restart, since systemd brings this daemon back
/// within seconds of one -- WirePlumber still has to probe ALSA and build the
/// node. Measured on the target that takes around four seconds; the margin is
/// for a busy boot.
const SINK_WAIT: Duration = Duration::from_secs(30);

/// How long to wait between roundtrips while waiting for the sink.
const SINK_POLL: Duration = Duration::from_millis(250);

/// A command sent from a [`PipewireBackend`] handle to its audio thread.
enum Command {
    Attach {
        node: NodeId,
        format: StreamFormat,
        reply: mpsc::Sender<Result<StreamHandle>>,
    },
    Detach {
        handle: StreamHandle,
        reply: mpsc::Sender<Result<()>>,
    },
    SetMasterVolume {
        volume: Volume,
        reply: mpsc::Sender<Result<()>>,
    },
    SetNodeGain {
        node: NodeId,
        gain: f32,
        reply: mpsc::Sender<Result<()>>,
    },
    SetFilterControls {
        controls: Vec<(String, f32)>,
        reply: mpsc::Sender<Result<()>>,
    },
    Shutdown,
}

/// Wait for a reply, converting a timeout into [`Error::Audio`] instead of
/// hanging the caller forever.
fn wait_for_reply<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T> {
    rx.recv_timeout(timeout)
        .map_err(|_| Error::Audio("pipewire backend did not respond in time".into()))
}

/// Lock a registry mutex, recovering from poisoning rather than propagating
/// a panic from the audio thread into every subsequent call.
fn lock_registry(registry: &Mutex<NodeRegistry>) -> MutexGuard<'_, NodeRegistry> {
    registry.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A live handle to a PipeWire graph, driven from a dedicated thread.
///
/// Cloning is deliberately not supported: the thread and its command channel
/// are owned by exactly one handle, dropped together.
pub struct PipewireBackend {
    rate: SampleRate,
    node_registry: Arc<Mutex<NodeRegistry>>,
    attached: Mutex<Vec<StreamHandle>>,
    commands: pipewire::channel::Sender<Command>,
    thread: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for PipewireBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipewireBackend")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

impl PipewireBackend {
    /// Connect to PipeWire and resolve the sink, blocking until the audio
    /// thread reports success or gives up waiting for the sink
    /// ([`SINK_WAIT`]).
    pub fn new(config: &SinkConfig) -> Result<Self> {
        let node_registry = Arc::new(Mutex::new(NodeRegistry::new()));
        let (commands, cmd_rx) = pipewire::channel::channel::<Command>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<SampleRate>>();

        let thread_registry = Arc::clone(&node_registry);
        let device = config.device.clone();
        let filter = config.filter.clone();
        let rate_hz = config.rate_hz;
        let force_rate = config.force_rate;
        let volume_law = config.volume_law()?;

        let thread = thread::Builder::new()
            .name("pipewire-backend".into())
            .spawn(move || {
                run(
                    &Targets {
                        device: &device,
                        filter: &filter,
                    },
                    rate_hz,
                    force_rate,
                    volume_law,
                    &thread_registry,
                    cmd_rx,
                    &ready_tx,
                );
            })
            .map_err(|err| Error::Audio(format!("failed to spawn the PipeWire thread: {err}")))?;

        // The audio thread may legitimately spend up to `SINK_WAIT` waiting
        // for the session manager, so this has to outlast that; a plain
        // `COMMAND_TIMEOUT` here would defeat the wait entirely.
        let rate = wait_for_reply(&ready_rx, SINK_WAIT + COMMAND_TIMEOUT)?;
        let rate = match rate {
            Ok(rate) => rate,
            Err(err) => {
                let _ = thread.join();
                return Err(err);
            }
        };

        Ok(Self {
            rate,
            node_registry,
            attached: Mutex::new(Vec::new()),
            commands,
            thread: Some(thread),
        })
    }

    fn send(&self, command: Command) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| Error::Audio("the pipewire backend thread is gone".into()))
    }

    /// Properties for the ALSA sink node.
    ///
    /// Split out because it is pure and testable without a running PipeWire.
    #[must_use]
    pub fn sink_properties(config: &SinkConfig) -> Vec<(String, String)> {
        let mut props = vec![
            ("media.class".to_owned(), "Audio/Sink".to_owned()),
            ("node.name".to_owned(), "batahola.sink".to_owned()),
            ("node.description".to_owned(), "Batahola Output".to_owned()),
            ("audio.rate".to_owned(), config.rate_hz.to_string()),
            (
                "node.latency".to_owned(),
                format!("{}/{}", config.quantum_frames, config.rate_hz),
            ),
        ];

        if config.force_rate {
            // Both are needed: `allowed-rates` stops the graph offering
            // anything else, `force-rate` stops it switching away.
            props.push(("audio.allowed-rates".to_owned(), config.rate_hz.to_string()));
            props.push(("node.force-rate".to_owned(), config.rate_hz.to_string()));
        }

        if !config.device.is_empty() {
            props.push(("api.alsa.path".to_owned(), config.device.clone()));
        }

        props
    }
}

impl Drop for PipewireBackend {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl AudioBackend for PipewireBackend {
    fn sink_rate(&self) -> SampleRate {
        self.rate
    }

    /// Resolve against nodes seen so far. A query that matches nothing yet is
    /// remembered, so a node appearing later — a phone connecting — surfaces
    /// through [`AudioBackend::take_newly_matched`] instead of being missed.
    fn resolve_node(&self, properties: &BTreeMap<String, String>) -> Option<NodeId> {
        lock_registry(&self.node_registry)
            .resolve(properties)
            .map(NodeId)
    }

    fn take_newly_matched(&self) -> Vec<(BTreeMap<String, String>, NodeId)> {
        lock_registry(&self.node_registry)
            .take_newly_matched()
            .into_iter()
            .map(|(query, id)| (query, NodeId(id)))
            .collect()
    }

    fn take_vanished(&self) -> Vec<(NodeId, bool)> {
        lock_registry(&self.node_registry)
            .take_vanished()
            .into_iter()
            .map(|(id, reused)| (NodeId(id), reused))
            .collect()
    }

    fn attach(&mut self, node: NodeId, format: StreamFormat) -> Result<StreamHandle> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::Attach {
            node,
            format,
            reply,
        })?;
        let handle = wait_for_reply(&rx, COMMAND_TIMEOUT)??;

        let mut attached = self.attached.lock().unwrap_or_else(PoisonError::into_inner);
        attached.retain(|h| h.node != node);
        attached.push(handle);
        Ok(handle)
    }

    fn detach(&mut self, handle: StreamHandle) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::Detach { handle, reply })?;
        wait_for_reply(&rx, COMMAND_TIMEOUT)??;

        self.attached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|h| h.node != handle.node);
        Ok(())
    }

    fn set_master_volume(&mut self, volume: Volume) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::SetMasterVolume { volume, reply })?;
        wait_for_reply(&rx, COMMAND_TIMEOUT)?
    }

    fn set_node_gain(&mut self, node: NodeId, gain: f32) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::SetNodeGain { node, gain, reply })?;
        wait_for_reply(&rx, COMMAND_TIMEOUT)?
    }

    fn set_filter_controls(&mut self, controls: &[(String, f32)]) -> Result<()> {
        let (reply, rx) = mpsc::channel();
        self.send(Command::SetFilterControls {
            controls: controls.to_vec(),
            reply,
        })?;
        wait_for_reply(&rx, COMMAND_TIMEOUT)?
    }

    fn attached(&self) -> Vec<StreamHandle> {
        self.attached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// ---------------------------------------------------------------------------
// The audio thread. Not unit tested — it cannot be without a running
// PipeWire server. Kept thin: every decision it makes calls into a pure
// function above that *is* tested.
// ---------------------------------------------------------------------------

/// A port as tracked locally by the audio thread.
struct PortRecord {
    id: u32,
    node_id: u32,
    direction: Option<String>,
    channel: Option<String>,
}

/// State touched only from the audio thread — never shared, so plain
/// `Rc`/`RefCell` is enough.
#[derive(Default)]
struct ThreadLocalState {
    sink_node_id: Option<u32>,
    /// `[sink] filter`: the node sources link into instead of the sink.
    /// Empty when none is configured.
    filter_name: String,
    filter_node_id: Option<u32>,
    /// The filter controls last asked for, put back when the filter node
    /// (re)appears -- it starts at its configured defaults.
    filter_controls: BTreeMap<String, f32>,
    /// The card behind the sink, taken from the sink node's `device.id`.
    /// Master volume is a property of the card's route, not of the node --
    /// see route.rs.
    sink_device_id: Option<u32>,
    /// The output route to write volume to, learned from the device's own
    /// `enum_params(Route)`. `None` until that reply arrives, which is why
    /// the node-Props path stays as a fallback.
    output_route: Option<RouteTarget>,
    /// The master gain last asked for, ceiling included. Kept so it can be
    /// put back when the route appears anew or the session manager
    /// overwrites it -- without this, a restarted session manager or a
    /// re-created route plays at whatever default it brings.
    master_gain: Option<f32>,
    /// `[sink] volume_curve_db` and `volume_trim_db`: how a volume becomes
    /// output amplitude. The cube law until set at startup.
    volume_law: VolumeLaw,
    device_proxies: BTreeMap<u32, Device>,
    /// Held only to keep the param callbacks alive; dropping a listener
    /// unsubscribes it.
    device_listeners: Vec<DeviceListener>,
    link_factory: Option<String>,
    /// Held with each bound node proxy so late node-info property updates are
    /// observed for as long as the node exists.
    node_listeners: BTreeMap<u32, NodeListener>,
    node_proxies: BTreeMap<u32, Node>,
    ports: BTreeMap<u32, PortRecord>,
    links: BTreeMap<u32, Vec<Link>>,
    channel_counts: BTreeMap<u32, usize>,
}

fn dict_to_map(props: Option<&DictRef>) -> PropertyMap {
    props
        .map(|dict| {
            dict.iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn on_global(
    global: &GlobalObject<&DictRef>,
    registry_rc: &RegistryRc,
    state: &Rc<RefCell<ThreadLocalState>>,
    node_registry: &Arc<Mutex<NodeRegistry>>,
    device: &str,
) {
    match global.type_ {
        ObjectType::Node => {
            let props = dict_to_map(global.props);
            tracing::debug!(node = global.id, ?props, "pipewire node discovered");
            lock_registry(node_registry).add_node(global.id, props.clone());

            let node_proxy = registry_rc.bind::<Node, _>(global).ok();

            let mut state = state.borrow_mut();
            if state.sink_node_id.is_none() && is_target_sink(&props, device) {
                tracing::info!(node = global.id, ?props, "resolved sink node");
                state.sink_node_id = Some(global.id);
                // The card this sink belongs to. Master volume is set on its
                // route, so without this there is nothing to write to.
                state.sink_device_id = props.get("device.id").and_then(|v| v.parse().ok());
                if state.sink_device_id.is_none() {
                    tracing::warn!(
                        node = global.id,
                        "sink node has no device.id; master volume will fall back to \
                         software gain on the node, which a session manager may overwrite"
                    );
                }
                ask_for_sink_routes(&state);
            }
            let is_filter = !state.filter_name.is_empty()
                && state.filter_node_id.is_none()
                && props.get("node.name") == Some(&state.filter_name)
                && props.get("media.class").map(String::as_str) == Some("Audio/Sink");
            if is_filter {
                tracing::info!(node = global.id, name = %state.filter_name, "resolved filter node");
                state.filter_node_id = Some(global.id);
            }
            if let Some(node_proxy) = node_proxy {
                let info_registry = Arc::clone(node_registry);
                let listener = node_proxy
                    .add_listener_local()
                    .info(move |info| {
                        let props = dict_to_map(info.props());
                        tracing::debug!(
                            node = info.id(),
                            ?props,
                            "pipewire node properties updated"
                        );
                        lock_registry(&info_registry).update_node(info.id(), props);
                    })
                    .register();
                state.node_listeners.insert(global.id, listener);
                state.node_proxies.insert(global.id, node_proxy);
                if is_filter && !state.filter_controls.is_empty() {
                    apply_filter_controls(&state, global.id);
                }
            }
        }
        ObjectType::Device => {
            let props = dict_to_map(global.props);
            tracing::debug!(device = global.id, ?props, "pipewire device discovered");
            let Ok(proxy) = registry_rc.bind::<Device, _>(global) else {
                return;
            };
            // Routes are not in the global's properties; they have to be
            // asked for, and the answer arrives on this callback.
            let route_state = Rc::clone(state);
            let device_id = global.id;
            let listener = proxy
                .add_listener_local()
                .param(move |_seq, param_type, _index, _next, pod| {
                    if param_type != ParamType::Route {
                        return;
                    }
                    let Some(pod) = pod else { return };
                    on_route_param(&route_state, device_id, pod.as_bytes());
                })
                .register();
            proxy.enum_params(0, Some(ParamType::Route), 0, u32::MAX);
            // And every later change, so an overwrite is noticed.
            proxy.subscribe_params(&[ParamType::Route]);
            let mut state = state.borrow_mut();
            state.device_proxies.insert(global.id, proxy);
            state.device_listeners.push(listener);
        }
        ObjectType::Port => {
            let props = dict_to_map(global.props);
            let record = PortRecord {
                id: global.id,
                node_id: props
                    .get("node.id")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(u32::MAX),
                direction: props.get("port.direction").cloned(),
                channel: props.get("audio.channel").cloned(),
            };
            state.borrow_mut().ports.insert(global.id, record);
        }
        ObjectType::Factory => {
            let props = dict_to_map(global.props);
            if props.get("factory.type.name").map(String::as_str) == Some(ObjectType::Link.to_str())
                && let Some(name) = props.get("factory.name")
            {
                tracing::debug!(factory = %name, "found the PipeWire link factory");
                state.borrow_mut().link_factory = Some(name.clone());
            }
        }
        _ => {}
    }
}

/// How often to ask a card for its routes until it has answered.
const ROUTE_RETRY: Duration = Duration::from_millis(500);

/// Ask the sink's card for its routes, now that it is known which card that is.
///
/// The card is usually announced before its sink, and what it said about its
/// routes was dropped, as it could have been any card. Without a route the
/// volume is applied in software, on top of whatever the hardware control
/// happens to be at.
fn ask_for_sink_routes(state: &ThreadLocalState) {
    if let Some(proxy) = state
        .sink_device_id
        .and_then(|id| state.device_proxies.get(&id))
    {
        proxy.enum_params(0, Some(ParamType::Route), 0, u32::MAX);
    }
}

/// A `Route` param of a device, from the initial enumeration or a later
/// change: learn the output route, and put the daemon's master level back
/// when the route appeared anew or someone else overwrote it.
fn on_route_param(route_state: &Rc<RefCell<ThreadLocalState>>, device_id: u32, bytes: &[u8]) {
    let Some(target) = route::parse_output_route(bytes) else {
        return;
    };
    let current = route::parse_route_volume(bytes);
    let wanted = {
        let mut state = route_state.borrow_mut();
        if state.sink_device_id != Some(device_id) {
            return;
        }
        let appeared = state.output_route != Some(target);
        if appeared {
            tracing::info!(
                device = device_id,
                route.index = target.index,
                route.device = target.device,
                "resolved the output route for master volume"
            );
            state.output_route = Some(target);
        }
        let drifted = state
            .master_gain
            .zip(current)
            .is_some_and(|(wanted, current)| route::route_volume_drifted(wanted, current));
        state.master_gain.filter(|_| appeared || drifted)
    };
    // Put the daemon's level back: on a route that appeared anew, and over a
    // level someone else wrote, typically the session manager's default after
    // a restart.
    if let Some(gain) = wanted {
        tracing::info!(
            device = device_id,
            gain,
            reported = ?current,
            "reasserting the master volume on the output route"
        );
        if let Err(err) = set_master_volume_on(route_state, gain) {
            tracing::warn!(%err, "failed to reassert the master volume");
        }
    }
}

fn on_global_remove(
    id: u32,
    state: &Rc<RefCell<ThreadLocalState>>,
    node_registry: &Arc<Mutex<NodeRegistry>>,
) {
    lock_registry(node_registry).remove_node(id);

    let mut state = state.borrow_mut();
    state.node_listeners.remove(&id);
    state.node_proxies.remove(&id);
    state.ports.remove(&id);
    state.links.remove(&id);
    state.channel_counts.remove(&id);
    if state.sink_node_id == Some(id) {
        tracing::warn!(node = id, "the resolved sink node disappeared");
        state.sink_node_id = None;
    }
    if state.filter_node_id == Some(id) {
        tracing::warn!(node = id, "the filter node disappeared");
        state.filter_node_id = None;
    }
}

/// Block until the initial burst of registry events (everything that existed
/// before we connected) has been delivered.
fn do_roundtrip(main_loop: &MainLoopRc, core: &CoreRc) {
    let Ok(pending) = core.sync(0) else { return };

    let done = Rc::new(Cell::new(false));
    let done_for_listener = Rc::clone(&done);
    let main_loop_for_listener = main_loop.clone();
    let _listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == PW_ID_CORE && seq == pending {
                done_for_listener.set(true);
                main_loop_for_listener.quit();
            }
        })
        .register();

    while !done.get() {
        main_loop.run();
    }
}

fn create_link(
    core: &CoreRc,
    factory: &str,
    source_node: u32,
    sink_node: u32,
    pair: ports::PortPairing,
) -> Option<Link> {
    let props = pipewire::properties::properties! {
        "link.output.node" => source_node.to_string(),
        "link.output.port" => pair.source.to_string(),
        "link.input.node" => sink_node.to_string(),
        "link.input.port" => pair.sink.to_string(),
        "object.linger" => "1"
    };
    match core.create_object::<Link>(factory, &props) {
        Ok(link) => Some(link),
        Err(err) => {
            tracing::warn!(
                %err,
                source = pair.source,
                sink = pair.sink,
                "failed to create a link"
            );
            None
        }
    }
}

fn destroy_links(core: &CoreRc, state: &Rc<RefCell<ThreadLocalState>>, node_id: u32) {
    let links = state.borrow_mut().links.remove(&node_id);
    if let Some(links) = links {
        for link in links {
            let _ = core.destroy_object(link);
        }
    }
    state.borrow_mut().channel_counts.remove(&node_id);
}

fn attach_node(
    core: &CoreRc,
    state: &Rc<RefCell<ThreadLocalState>>,
    node: NodeId,
    format: StreamFormat,
    sink_rate: SampleRate,
) -> Result<StreamHandle> {
    let mode = plan_resampling(&format, sink_rate);
    tracing::info!(node = node.0, plan = %explain(&format, sink_rate), "attaching node");

    // Reattaching a node replaces whatever it was previously linked to.
    destroy_links(core, state, node.0);

    let (source_ports, sink_ports, factory, sink_id) = {
        let state = state.borrow();
        let Some(sink_id) = state.sink_node_id else {
            return Err(Error::Audio("no sink resolved yet".into()));
        };
        // With a filter configured, sources go through it; its own output
        // reaches the sink.
        let sink_id = if state.filter_name.is_empty() {
            sink_id
        } else {
            state.filter_node_id.ok_or_else(|| {
                Error::Audio(format!("filter `{}` not resolved yet", state.filter_name))
            })?
        };
        let source_ports: Vec<PortInfo> = state
            .ports
            .values()
            .filter(|p| p.node_id == node.0 && p.direction.as_deref() == Some("out"))
            .map(|p| PortInfo::new(p.id, p.channel.clone()))
            .collect();
        let sink_ports: Vec<PortInfo> = state
            .ports
            .values()
            .filter(|p| p.node_id == sink_id && p.direction.as_deref() == Some("in"))
            .map(|p| PortInfo::new(p.id, p.channel.clone()))
            .collect();
        (
            source_ports,
            sink_ports,
            state.link_factory.clone(),
            sink_id,
        )
    };

    if source_ports.is_empty() || sink_ports.is_empty() {
        return Err(Error::Audio(format!(
            "node {} or the sink currently has no ports to link (source has {}, sink has {})",
            node.0,
            source_ports.len(),
            sink_ports.len()
        )));
    }

    let Some(factory) = factory else {
        return Err(Error::Audio(
            "no PipeWire link factory found on this session".into(),
        ));
    };

    let (pairs, strategy) = pair_ports(&source_ports, &sink_ports);
    if strategy == PairingStrategy::Positional {
        tracing::warn!(
            node = node.0,
            "ports did not report audio.channel; fell back to positional pairing"
        );
    }
    if pairs.is_empty() {
        return Err(Error::Audio(format!(
            "node {} has no ports that pair with the sink",
            node.0
        )));
    }

    let links: Vec<Link> = pairs
        .iter()
        .filter_map(|pair| create_link(core, &factory, node.0, sink_id, *pair))
        .collect();
    if links.len() != pairs.len() {
        tracing::warn!(
            node = node.0,
            requested = pairs.len(),
            created = links.len(),
            "not every planned link could be created"
        );
    }

    let mut state = state.borrow_mut();
    state.links.insert(node.0, links);
    state
        .channel_counts
        .insert(node.0, usize::from(format.channels.count()));

    Ok(StreamHandle { node, mode })
}

// Idempotent: a node whose plugin already crashed just has no links left to
// destroy, which is not an error the daemon should hear about — so this
// never fails and the caller always replies `Ok(())`.
fn detach_node(core: &CoreRc, state: &Rc<RefCell<ThreadLocalState>>, handle: StreamHandle) {
    destroy_links(core, state, handle.node.0);
}

fn set_gain_on(
    state: &Rc<RefCell<ThreadLocalState>>,
    node_id: u32,
    gain: f32,
    channels: usize,
) -> Result<()> {
    let state = state.borrow();
    let proxy = state
        .node_proxies
        .get(&node_id)
        .ok_or_else(|| Error::Audio(format!("node {node_id} is not known to the backend")))?;

    let bytes = gain::channel_volumes_pod(gain, channels);
    let pod = Pod::from_bytes(&bytes)
        .ok_or_else(|| Error::Audio("failed to build the gain pod".into()))?;
    proxy.set_param(ParamType::Props, 0, pod);
    Ok(())
}

/// Send the stored filter controls to the filter node. The caller holds the
/// state borrow; a missing proxy is logged, not fatal -- the controls are
/// applied again when the node appears.
fn apply_filter_controls(state: &ThreadLocalState, node_id: u32) {
    let Some(proxy) = state.node_proxies.get(&node_id) else {
        tracing::debug!(node = node_id, "filter node has no proxy yet");
        return;
    };
    let controls: Vec<(String, f32)> = state
        .filter_controls
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let bytes = gain::params_pod(&controls);
    if let Some(pod) = Pod::from_bytes(&bytes) {
        proxy.set_param(ParamType::Props, 0, pod);
        tracing::debug!(node = node_id, ?controls, "filter controls set");
    }
}

fn set_filter_controls_on(state: &Rc<RefCell<ThreadLocalState>>, controls: Vec<(String, f32)>) {
    let mut state = state.borrow_mut();
    if state.filter_name.is_empty() {
        return;
    }
    state.filter_controls.extend(controls);
    if let Some(node_id) = state.filter_node_id {
        apply_filter_controls(&state, node_id);
    }
}

/// Set the speaker's volume, preferring the card's hardware route.
///
/// The route is the real control: it lands in the codec's mixer, so nothing
/// else in the graph can overwrite it and the attenuation costs no bits. The
/// node-Props fallback exists only for the window before the device has
/// answered `enum_params(Route)`, and for a hypothetical sink with no card
/// behind it at all -- it is software gain, and a session manager that
/// manages that node may undo it.
fn set_master_volume_on(state: &Rc<RefCell<ThreadLocalState>>, gain: f32) -> Result<()> {
    let (device_id, route, sink_id) = {
        let mut state = state.borrow_mut();
        state.master_gain = Some(gain);
        (state.sink_device_id, state.output_route, state.sink_node_id)
    };

    if let (Some(device_id), Some(route)) = (device_id, route) {
        let state_ref = state.borrow();
        let proxy = state_ref.device_proxies.get(&device_id).ok_or_else(|| {
            Error::Audio(format!("device {device_id} is not known to the backend"))
        })?;
        let bytes = route::route_volume_pod(route, gain, 2);
        let pod = Pod::from_bytes(&bytes)
            .ok_or_else(|| Error::Audio("failed to build the route volume pod".into()))?;
        proxy.set_param(ParamType::Route, 0, pod);
        tracing::debug!(
            device = device_id,
            route.index = route.index,
            gain,
            "master volume set on the hardware route"
        );
        return Ok(());
    }

    let sink_id = sink_id.ok_or_else(|| Error::Audio("no sink resolved yet".into()))?;
    tracing::debug!(
        node = sink_id,
        gain,
        "no output route yet; falling back to software gain on the sink node"
    );
    set_gain_on(state, sink_id, gain, 2)
}

fn handle_command(
    cmd: Command,
    main_loop: &MainLoopRc,
    core: &CoreRc,
    state: &Rc<RefCell<ThreadLocalState>>,
    sink_rate: SampleRate,
) {
    match cmd {
        Command::Attach {
            node,
            format,
            reply,
        } => {
            let _ = reply.send(attach_node(core, state, node, format, sink_rate));
        }
        Command::Detach { handle, reply } => {
            detach_node(core, state, handle);
            let _ = reply.send(Ok(()));
        }
        Command::SetMasterVolume { volume, reply } => {
            // Volume -> amplitude, here and nowhere else, through the
            // configured law (the cube law unless the device sets a curve).
            // Everything past this line is linear, which is what
            // channelVolumes means, and everything before it is the scale
            // the user sees.
            let gain = state.borrow().volume_law.amplitude(volume);
            let _ = reply.send(set_master_volume_on(state, gain));
        }
        Command::SetNodeGain { node, gain, reply } => {
            let channels = state
                .borrow()
                .channel_counts
                .get(&node.0)
                .copied()
                .unwrap_or(2);
            let _ = reply.send(set_gain_on(state, node.0, gain, channels));
        }
        Command::SetFilterControls { controls, reply } => {
            set_filter_controls_on(state, controls);
            let _ = reply.send(Ok(()));
        }
        Command::Shutdown => main_loop.quit(),
    }
}

/// Everything [`connect`] hands back to the loop thread, in the order it is
/// destructured there.
type Connected = (
    MainLoopRc,
    CoreRc,
    Rc<RefCell<ThreadLocalState>>,
    SampleRate,
    RegistryRc,
    RegistryListener,
);

#[allow(
    clippy::too_many_lines,
    reason = "one linear setup sequence; splitting it would only thread the same handles through helpers"
)]
fn connect(
    device: &str,
    filter: &str,
    rate_hz: u32,
    force_rate: bool,
    node_registry: &Arc<Mutex<NodeRegistry>>,
) -> Result<Connected> {
    pipewire::init();

    let main_loop = MainLoopRc::new(None)
        .map_err(|err| Error::Audio(format!("failed to create the PipeWire main loop: {err}")))?;
    let context = ContextRc::new(&main_loop, None)
        .map_err(|err| Error::Audio(format!("failed to create the PipeWire context: {err}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|err| Error::Audio(format!("failed to connect to PipeWire: {err}")))?;
    let registry_rc = core
        .get_registry_rc()
        .map_err(|err| Error::Audio(format!("failed to get the PipeWire registry: {err}")))?;

    let state = Rc::new(RefCell::new(ThreadLocalState {
        filter_name: filter.to_owned(),
        ..ThreadLocalState::default()
    }));

    let listener_state = Rc::clone(&state);
    let listener_registry_rc = registry_rc.clone();
    let listener_node_registry = Arc::clone(node_registry);
    let listener_device = device.to_owned();
    let remove_state = Rc::clone(&state);
    let remove_node_registry = Arc::clone(node_registry);
    let registry_listener = registry_rc
        .add_listener_local()
        .global(move |global| {
            on_global(
                global,
                &listener_registry_rc,
                &listener_state,
                &listener_node_registry,
                &listener_device,
            );
        })
        .global_remove(move |id| {
            on_global_remove(id, &remove_state, &remove_node_registry);
        })
        .register();

    let deadline = Instant::now() + SINK_WAIT;
    let mut waited = false;
    let mut candidate = None;
    let sink_id = loop {
        do_roundtrip(&main_loop, &core);
        let seen = state.borrow().sink_node_id;
        // Take a sink only once the same node has survived a second
        // roundtrip. While WirePlumber applies a card profile it publishes an
        // `Audio/Sink` for the profile it is leaving -- on the target, the Pro
        // Audio node, for about 300ms -- and with no configured `device` the
        // first sink seen is the one taken. Latching that one is not fatal to
        // linking, because a vanished sink is re-resolved, but `sink_rate` is
        // read once here and fixed for the process lifetime, so the daemon
        // would run at the transient node's rate forever.
        match (seen, candidate) {
            (Some(id), Some(previous)) if id == previous => {
                if waited {
                    tracing::info!(node = id, "the sink appeared");
                }
                break id;
            }
            (Some(id), previous) => {
                if let Some(previous) = previous {
                    tracing::info!(
                        was = previous,
                        now = id,
                        "the sink changed while the graph settled; waiting for it to hold"
                    );
                }
                candidate = Some(id);
            }
            (None, _) => candidate = None,
        }
        if Instant::now() >= deadline {
            // A candidate that never settled is still better than nothing.
            if let Some(id) = candidate {
                tracing::warn!(node = id, "the sink never settled; taking it anyway");
                break id;
            }
            return Err(Error::Audio(format!(
                "no PipeWire sink found{} after waiting {} seconds",
                if device.is_empty() {
                    String::new()
                } else {
                    format!(" matching device `{device}`")
                },
                SINK_WAIT.as_secs()
            )));
        }
        // Only an empty graph is worth announcing. One extra poll to let a
        // sink that is already there prove it is stable is the normal path,
        // not something to report as waiting.
        if !waited && candidate.is_none() {
            waited = true;
            tracing::info!(
                seconds = SINK_WAIT.as_secs(),
                "connected to PipeWire but no sink exists yet; waiting for the session manager"
            );
        }
        thread::sleep(SINK_POLL);
    };

    let configured_rate = SampleRate::new(rate_hz)?;
    let actual_rate = lock_registry(node_registry)
        .props(sink_id)
        .and_then(|props| props.get("audio.rate"))
        .and_then(|value| value.parse::<u32>().ok())
        .and_then(|hz| SampleRate::new(hz).ok());

    let sink_rate = actual_rate.unwrap_or_else(|| {
        tracing::warn!(
            configured_hz = rate_hz,
            "could not read the sink's actual rate from its properties; assuming the configured rate"
        );
        configured_rate
    });

    if force_rate && sink_rate != configured_rate {
        // A silent mismatch here is a pitch error nobody would attribute to
        // the right cause, so this is loud on purpose.
        tracing::warn!(
            configured_hz = configured_rate.get(),
            actual_hz = sink_rate.get(),
            "the sink is not running at the configured rate even though force_rate is set"
        );
    }

    Ok((
        main_loop,
        core,
        state,
        sink_rate,
        registry_rc,
        registry_listener,
    ))
}

/// The nodes the backend works with: the sink (`[sink] device`) and the
/// filter in front of it (`[sink] filter`, empty for none).
struct Targets<'a> {
    device: &'a str,
    filter: &'a str,
}

fn run(
    targets: &Targets<'_>,
    rate_hz: u32,
    force_rate: bool,
    volume_law: VolumeLaw,
    node_registry: &Arc<Mutex<NodeRegistry>>,
    cmd_rx: pipewire::channel::Receiver<Command>,
    ready: &mpsc::Sender<Result<SampleRate>>,
) {
    match connect(
        targets.device,
        targets.filter,
        rate_hz,
        force_rate,
        node_registry,
    ) {
        Ok((main_loop, core, state, sink_rate, registry, registry_listener)) => {
            // A listener borrows its registry proxy rather than owning it,
            // and unregisters itself when dropped. Keep both in this scope for
            // as long as the main loop so late sources (notably A2DP) appear.
            let registry_keepalive = (registry, registry_listener);
            state.borrow_mut().volume_law = volume_law;
            if ready.send(Ok(sink_rate)).is_err() {
                // The caller gave up waiting; nothing left to serve.
                return;
            }

            let main_loop_for_cmds = main_loop.clone();
            let core_for_cmds = core.clone();
            let cmd_state = Rc::clone(&state);
            let _cmd_listener = cmd_rx.attach(main_loop.loop_(), move |cmd| {
                handle_command(
                    cmd,
                    &main_loop_for_cmds,
                    &core_for_cmds,
                    &cmd_state,
                    sink_rate,
                );
            });

            // While the system starts, the card can have no route yet when its
            // sink appears, so ask until it has one. A thread keeps the time,
            // as the loop's own timers fail on 32-bit systems with 64-bit time.
            let (tick, ticks) = pipewire::channel::channel::<()>();
            let route_state = Rc::clone(&state);
            let found = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&found);
            let _ticks = ticks.attach(main_loop.loop_(), move |()| {
                let state = route_state.borrow();
                if state.output_route.is_some() {
                    found.store(true, Ordering::Relaxed);
                } else {
                    ask_for_sink_routes(&state);
                }
            });
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) && tick.send(()).is_ok() {
                    thread::sleep(ROUTE_RETRY);
                }
            });

            main_loop.run();
            drop(registry_keepalive);
        }
        Err(err) => {
            let _ = ready.send(Err(err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop<'a>(props: &'a [(String, String)], key: &str) -> Option<&'a str> {
        props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn forced_rate_pins_the_sink_from_both_directions() {
        let props = PipewireBackend::sink_properties(&SinkConfig::default());
        assert_eq!(prop(&props, "audio.rate"), Some("46800"));
        assert_eq!(prop(&props, "audio.allowed-rates"), Some("46800"));
        assert_eq!(prop(&props, "node.force-rate"), Some("46800"));
    }

    #[test]
    fn unforced_rate_leaves_the_graph_free_to_renegotiate() {
        let config = SinkConfig {
            force_rate: false,
            ..SinkConfig::default()
        };
        let props = PipewireBackend::sink_properties(&config);
        assert_eq!(prop(&props, "audio.rate"), Some("46800"));
        assert!(prop(&props, "node.force-rate").is_none());
    }

    #[test]
    fn latency_is_expressed_against_the_configured_rate() {
        let config = SinkConfig {
            rate_hz: 96_000,
            quantum_frames: 512,
            ..SinkConfig::default()
        };
        let props = PipewireBackend::sink_properties(&config);
        assert_eq!(prop(&props, "node.latency"), Some("512/96000"));
    }

    #[test]
    fn an_empty_device_does_not_pin_an_alsa_path() {
        let props = PipewireBackend::sink_properties(&SinkConfig::default());
        assert!(prop(&props, "api.alsa.path").is_none());
    }

    #[test]
    fn a_reply_that_never_arrives_times_out_rather_than_hanging() {
        let (_tx, rx) = mpsc::channel::<()>();
        let result = wait_for_reply(&rx, Duration::from_millis(20));
        assert!(result.is_err());
    }

    #[test]
    fn a_prompt_reply_is_returned() {
        let (tx, rx) = mpsc::channel();
        tx.send(42).unwrap();
        assert_eq!(wait_for_reply(&rx, Duration::from_secs(1)).unwrap(), 42);
    }

    #[test]
    fn resolve_node_and_take_newly_matched_are_reachable_on_a_fresh_backend_state() {
        // Exercises the handle-side wiring (Arc<Mutex<NodeRegistry>>) without
        // a running PipeWire: the registry starts empty, so resolution
        // simply registers the query as pending.
        let node_registry = Arc::new(Mutex::new(NodeRegistry::new()));
        let query = BTreeMap::from([("api.bluez5.address".to_owned(), "AA:BB".to_owned())]);

        assert_eq!(lock_registry(&node_registry).resolve(&query), None);
        lock_registry(&node_registry).add_node(
            5,
            BTreeMap::from([("api.bluez5.address".to_owned(), "AA:BB".to_owned())]),
        );
        assert_eq!(
            lock_registry(&node_registry).take_newly_matched(),
            vec![(query, 5)]
        );
    }
}
