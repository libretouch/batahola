//! [`SourceHandler`] implementation and the BlueZ watch task.
//!
//! This is the thin, unavoidably-untestable layer over [`crate::model`]: it
//! turns real `org.freedesktop.DBus.ObjectManager` and
//! `org.freedesktop.DBus.Properties` traffic into the pure types `model`
//! already knows how to fold into a [`DeviceRegistry`], and turns registry
//! changes into calls on [`DaemonPush`] and [`MediaPlayer1Proxy`]. Nothing
//! here has its own logic worth unit-testing in isolation; the decisions
//! (capability bits, clock class, status mapping, the playable-set diff) all
//! live in `model` where they can be exercised without a bus.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use batahola_core::{ActivationCause, Error as CoreError, Result as CoreResult, SourceId, Volume};
use batahola_ipc::SourceDescriptor;
use batahola_plugin::SourceHandler;
use futures_util::StreamExt;
use tokio::sync::{Mutex, mpsc};
use zbus::{Connection, proxy::CacheProperties};

use crate::{
    bluez::{MediaPlayer1Proxy, MediaTransport1Proxy},
    model::{
        DEVICE_INTERFACE, DeviceRegistry, DeviceState, PropMap, TransportState,
        affects_source_list, diff_playable, status_from_avrcp, track_from_bluez,
    },
    push::DaemonPush,
    settings::Settings,
};

const PLAYER_INTERFACE: &str = "org.bluez.MediaPlayer1";
const TRANSPORT_INTERFACE: &str = "org.bluez.MediaTransport1";
const BLUEZ_SERVICE: &str = "org.bluez";
const ABSOLUTE_VOLUME_MAX: u16 = 127;

fn unsupported(source: &SourceId, capability: &'static str) -> CoreError {
    CoreError::Unsupported {
        source_id: source.clone(),
        capability,
    }
}

/// Watches BlueZ, keeps a [`DeviceRegistry`] up to date, and answers the
/// daemon's `Source1` calls against it.
///
/// Cheap to clone: the registry is shared, the connections are shared handles,
/// and settings are small. This is deliberate — the watch task and the
/// [`SourceHandler`] impl need independent ownership of the same state (see
/// [`crate::push`] for why they cannot simply share one [`PluginContext`]).
///
/// [`PluginContext`]: batahola_plugin::PluginContext
#[derive(Debug, Clone)]
pub struct BluetoothHandler {
    system_bus: Connection,
    push: DaemonPush,
    settings: Settings,
    registry: Arc<Mutex<DeviceRegistry>>,
    /// Transport proxies by object path; see [`Self::transport_proxy`].
    transports: Arc<Mutex<HashMap<String, MediaTransport1Proxy<'static>>>>,
}

impl BluetoothHandler {
    #[must_use]
    pub fn new(system_bus: Connection, push: DaemonPush, settings: Settings) -> Self {
        Self {
            system_bus,
            push,
            settings,
            registry: Arc::new(Mutex::new(DeviceRegistry::default())),
            transports: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn device_for_source(&self, source: &SourceId) -> Option<DeviceState> {
        let registry = self.registry.lock().await;
        let path = registry.device_path_for_source(source)?;
        registry.device(path).cloned()
    }

    async fn player_path_for_source(&self, source: &SourceId) -> Option<String> {
        let registry = self.registry.lock().await;
        let path = registry.device_path_for_source(source)?;
        registry.player_for_device(path).map(str::to_owned)
    }

    async fn player_proxy(&self, path: &str) -> zbus::Result<MediaPlayer1Proxy<'static>> {
        MediaPlayer1Proxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)?
            .path(path.to_owned())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    async fn transport_path_for_source(&self, source: &SourceId) -> Option<String> {
        let registry = self.registry.lock().await;
        let device = registry.device_path_for_source(source)?;
        registry.transport_for_device(device).map(str::to_owned)
    }

    /// The transport proxy for `path`, built once and kept.
    ///
    /// Volume is written through this on every step of a held volume key.
    /// Building a fresh proxy each time adds a `GetAll` and a match rule to
    /// bluetoothd per step, and bluetoothd is the single-threaded process
    /// also servicing the A2DP stream. Property caching is off for the same
    /// reason and costs nothing: the watch task already subscribes to this
    /// path's `PropertiesChanged`, so the cache would only duplicate it.
    async fn transport_proxy(&self, path: &str) -> zbus::Result<MediaTransport1Proxy<'static>> {
        if let Some(proxy) = self.transports.lock().await.get(path) {
            return Ok(proxy.clone());
        }
        let proxy = MediaTransport1Proxy::builder(&self.system_bus)
            .destination(BLUEZ_SERVICE)?
            .path(path.to_owned())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        self.transports
            .lock()
            .await
            .insert(path.to_owned(), proxy.clone());
        Ok(proxy)
    }

    /// Ask the daemon to give this source the audio path. The daemon owns the
    /// arbitration policy, so a refusal is normal and not an error.
    async fn claim_path(&self, source_id: &SourceId) {
        match self.push.request_activation(source_id).await {
            Ok(true) => tracing::info!(%source_id, "activation granted"),
            Ok(false) => tracing::debug!(%source_id, "activation refused"),
            Err(err) => tracing::warn!(%err, %source_id, "request_activation failed"),
        }
    }

    /// Push the current source list, and announce/request-activate anything
    /// newly playable since `previously_playable`.
    async fn reconcile(&self, previously_playable: &mut HashSet<String>) {
        let registry = self.registry.lock().await.clone();

        if let Err(err) = self.push.update_sources(&registry.sources()).await {
            tracing::warn!(%err, "update_sources failed");
        }

        let (newly, gone) = diff_playable(previously_playable, &registry);
        for path in &gone {
            tracing::info!(%path, "bluetooth device no longer playable");
        }
        for path in &newly {
            let Some(device) = registry.device(path) else {
                continue;
            };
            let source_id = device.source_id();
            tracing::info!(%source_id, address = %device.address, "bluetooth device playable");

            if let Err(err) = self
                .push
                .announce_node_match(
                    &source_id,
                    &[(
                        self.settings.node_match_key.as_str(),
                        device.address.as_str(),
                    )],
                )
                .await
            {
                tracing::warn!(%err, %source_id, "announce_node_match failed");
            }

            if self.settings.auto_activate {
                self.claim_path(&source_id).await;
            }
        }

        *previously_playable = registry.playable_paths();
    }

    /// Fold one delta in, returning whether the source list may have moved
    /// and so a reconcile is due. See [`affects_source_list`].
    async fn handle_prop_change(&self, change: PropChange) -> bool {
        match change.interface.as_str() {
            DEVICE_INTERFACE => {
                self.registry
                    .lock()
                    .await
                    .apply_device_properties(&change.path, &change.changed);
            }
            PLAYER_INTERFACE => {
                self.handle_player_change(&change.path, &change.changed)
                    .await;
            }
            TRANSPORT_INTERFACE => {
                self.handle_transport_change(&change.path, &change.changed)
                    .await;
            }
            _ => {}
        }
        affects_source_list(&change.interface, &change.changed)
    }

    /// Report AVRCP `Status`/`Track` changes for the player at `player_path`,
    /// resolving it back to the source id of the device it is nested under.
    async fn handle_player_change(&self, player_path: &str, changed: &PropMap) {
        let Some(source_id) = self
            .registry
            .lock()
            .await
            .device_for_player(player_path)
            .map(|(_, device)| device.source_id())
        else {
            return;
        };

        if let Some(status) = changed
            .get("Status")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
            && let Err(err) = self
                .push
                .report_status(&source_id, status_from_avrcp(&status))
                .await
        {
            tracing::warn!(%err, %source_id, "report_status failed");
        }

        if let Some(track) = changed
            .get("Track")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| PropMap::try_from(v).ok())
            && let Err(err) = self
                .push
                .report_metadata(&source_id, &track_from_bluez(&track))
                .await
        {
            tracing::warn!(%err, %source_id, "report_metadata failed");
        }
    }

    async fn handle_transport_change(&self, transport_path: &str, changed: &PropMap) {
        let source = {
            self.registry
                .lock()
                .await
                .device_for_transport(transport_path)
                .map(|(_, device)| device.source_id())
        };
        let Some(source) = source else { return };

        self.handle_transport_state(transport_path, &source, changed)
            .await;

        if let Some(volume) = changed
            .get("Volume")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| u16::try_from(value).ok())
        {
            let volume =
                f64::from(volume.min(ABSOLUTE_VOLUME_MAX)) / f64::from(ABSOLUTE_VOLUME_MAX);
            if let Err(err) = self.push.report_volume(&source, volume).await {
                tracing::warn!(%err, %source, "report_volume failed");
            }
        }
    }

    /// Track `MediaTransport1.State` and claim the audio path on the edge
    /// where the phone starts streaming.
    ///
    /// A phone that stays connected while the speaker is in standby produces
    /// no device or transport arrival for [`Self::reconcile`] to notice, so
    /// this is the only signal that someone pressed play over there. AVRCP
    /// `Status` cannot stand in for it: the daemon ignores status reports
    /// from a source that is not currently active, which in standby is all
    /// of them.
    ///
    /// See [`TransportState::is_streaming`] for why `Pending` has to count.
    async fn handle_transport_state(
        &self,
        transport_path: &str,
        source: &SourceId,
        changed: &PropMap,
    ) {
        let Some(state) = changed
            .get("State")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| String::try_from(value).ok())
            .map(|state| TransportState::from_bluez(&state))
        else {
            return;
        };

        let began_streaming = self
            .registry
            .lock()
            .await
            .apply_transport_state(transport_path, state);

        if began_streaming && self.settings.auto_activate {
            tracing::info!(%source, "bluetooth transport started streaming");
            self.claim_path(source).await;
        }
    }
}

#[async_trait]
impl SourceHandler for BluetoothHandler {
    async fn sources(&self) -> Vec<SourceDescriptor> {
        self.registry.lock().await.sources()
    }

    async fn activate(&self, source: &SourceId, cause: ActivationCause) -> CoreResult<()> {
        let device = self
            .device_for_source(source)
            .await
            .ok_or_else(|| CoreError::UnknownSource(source.clone()))?;

        if cause.should_request_playback() {
            if let Some(path) = self.player_path_for_source(source).await {
                match self.player_proxy(&path).await {
                    Ok(proxy) => {
                        if let Err(err) = proxy.play().await {
                            tracing::warn!(%err, %source, "AVRCP play failed");
                        }
                    }
                    Err(err) => tracing::warn!(%err, %source, "cannot reach AVRCP player"),
                }
            } else {
                tracing::debug!(%source, "no AVRCP player yet; nothing to press play on");
            }
        }
        // `PluginInitiated` means the phone is already producing audio;
        // sending it Play here would be redundant and, on some phones,
        // restarts the current track from the beginning.

        if let Err(err) = self
            .push
            .announce_node_match(
                source,
                &[(
                    self.settings.node_match_key.as_str(),
                    device.address.as_str(),
                )],
            )
            .await
        {
            tracing::warn!(%err, %source, "announce_node_match failed");
        }

        Ok(())
    }

    async fn deactivate(&self, source: &SourceId) -> CoreResult<()> {
        if let Some(path) = self.player_path_for_source(source).await {
            match self.player_proxy(&path).await {
                Ok(proxy) => {
                    if let Err(err) = proxy.pause().await {
                        tracing::warn!(%err, %source, "AVRCP pause failed");
                    }
                }
                Err(err) => tracing::warn!(%err, %source, "cannot reach AVRCP player"),
            }
        }
        // The device stays connected — deactivation is not disconnection;
        // the user did not ask to unpair or drop the link.
        Ok(())
    }

    async fn play(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "play"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "play"))?;
        proxy.play().await.map_err(|_| unsupported(source, "play"))
    }

    async fn pause(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "pause"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "pause"))?;
        proxy
            .pause()
            .await
            .map_err(|_| unsupported(source, "pause"))
    }

    async fn next(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "next"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "next"))?;
        proxy.next().await.map_err(|_| unsupported(source, "next"))
    }

    async fn previous(&self, source: &SourceId) -> CoreResult<()> {
        let path = self
            .player_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "previous"))?;
        let proxy = self
            .player_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "previous"))?;
        proxy
            .previous()
            .await
            .map_err(|_| unsupported(source, "previous"))
    }

    async fn set_volume(&self, source: &SourceId, volume: Volume) -> CoreResult<()> {
        let path = self
            .transport_path_for_source(source)
            .await
            .ok_or_else(|| unsupported(source, "set_volume"))?;
        let proxy = self
            .transport_proxy(&path)
            .await
            .map_err(|_| unsupported(source, "set_volume"))?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let absolute = (volume.get() * f32::from(ABSOLUTE_VOLUME_MAX)).round() as u16;
        proxy
            .set_volume(absolute)
            .await
            .map_err(|_| unsupported(source, "set_volume"))
    }

    async fn position(&self, source: &SourceId) -> CoreResult<Duration> {
        let Some(path) = self.player_path_for_source(source).await else {
            return Ok(Duration::ZERO);
        };
        let Ok(proxy) = self.player_proxy(&path).await else {
            return Ok(Duration::ZERO);
        };
        let ms = proxy.position().await.unwrap_or(0);
        Ok(Duration::from_millis(u64::from(ms)))
    }
}

/// One `PropertiesChanged` delta, forwarded from a per-object watcher task to
/// the central watch loop that owns the registry.
struct PropChange {
    path: String,
    interface: String,
    changed: PropMap,
}

fn to_owned_props(props: &HashMap<&str, zbus::zvariant::Value<'_>>) -> PropMap {
    props
        .iter()
        .filter_map(|(key, value)| {
            let owned = zbus::zvariant::OwnedValue::try_from(value.try_clone().ok()?).ok()?;
            Some(((*key).to_owned(), owned))
        })
        .collect()
}

/// Subscribe to `PropertiesChanged` on one object path, forwarding every
/// delta to `tx`. Runs until the underlying stream ends or `tx`'s receiver is
/// dropped (plugin shutdown); a subscription failure is logged, not fatal to
/// the rest of the plugin.
fn spawn_property_watcher(
    connection: &Connection,
    path: String,
    tx: mpsc::UnboundedSender<PropChange>,
) {
    let connection = connection.clone();
    tokio::spawn(async move {
        if let Err(err) = run_property_watcher(&connection, &path, &tx).await {
            tracing::warn!(%err, %path, "property watcher ended");
        }
    });
}

async fn run_property_watcher(
    connection: &Connection,
    path: &str,
    tx: &mpsc::UnboundedSender<PropChange>,
) -> zbus::Result<()> {
    let proxy = zbus::fdo::PropertiesProxy::builder(connection)
        .destination(BLUEZ_SERVICE)?
        .path(path.to_owned())?
        .build()
        .await?;
    let mut stream = proxy.receive_properties_changed().await?;

    while let Some(signal) = stream.next().await {
        let Ok(args) = signal.args() else { continue };
        let interface = args.interface_name().as_str().to_owned();
        let changed = to_owned_props(args.changed_properties());
        if tx
            .send(PropChange {
                path: path.to_owned(),
                interface,
                changed,
            })
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

async fn spawn_known_property_watchers(
    handler: &BluetoothHandler,
    spawned: &mut HashSet<String>,
    tx: &mpsc::UnboundedSender<PropChange>,
) {
    let registry = handler.registry.lock().await;
    let paths = registry
        .device_paths()
        .into_iter()
        .chain(registry.player_paths())
        .chain(registry.transport_paths());
    for path in paths {
        if spawned.insert(path.clone()) {
            spawn_property_watcher(&handler.system_bus, path, tx.clone());
        }
    }
}

/// Run until the BlueZ connection is lost. `batahola_plugin::run` (driven
/// separately, see `main`) keeps the process alive regardless — this task
/// losing its connection means no more device updates, not process exit.
pub async fn watch(handler: BluetoothHandler) {
    if let Err(err) = watch_inner(&handler).await {
        tracing::error!(%err, "bluetooth watch task ended");
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one subscribe-then-dispatch loop; the arms read best side by side"
)]
async fn watch_inner(handler: &BluetoothHandler) -> anyhow::Result<()> {
    let om = zbus::fdo::ObjectManagerProxy::builder(&handler.system_bus)
        .destination(BLUEZ_SERVICE)?
        .path("/")?
        .build()
        .await?;

    let (tx, mut rx) = mpsc::unbounded_channel::<PropChange>();
    let mut spawned: HashSet<String> = HashSet::new();

    // Subscribe before taking the snapshot. BlueZ commonly restores paired
    // devices while this plugin is starting; subscribing afterwards leaves a
    // gap in which a device is absent from GetManagedObjects and its
    // InterfacesAdded signal is also lost. The registry upserts below are
    // idempotent, so an object present in both the snapshot and the queued
    // signal is harmless.
    let mut added = om.receive_interfaces_added().await?;
    let mut removed = om.receive_interfaces_removed().await?;

    // Initial sweep. Devices first, so the child-object pass below can resolve
    // each player and transport back to its owning device regardless of the order
    // `GetManagedObjects` happens to enumerate them in.
    let objects = om.get_managed_objects().await?;
    for (path, interfaces) in &objects {
        let path = path.to_string();
        for (interface, props) in interfaces {
            if interface.as_str() == DEVICE_INTERFACE {
                handler
                    .registry
                    .lock()
                    .await
                    .upsert_device(path.clone(), DeviceState::from_properties(props));
            }
        }
    }

    let mut previously_playable = HashSet::new();
    handler.reconcile(&mut previously_playable).await;

    for (path, interfaces) in &objects {
        let path = path.to_string();
        for (interface, props) in interfaces {
            if interface.as_str() == PLAYER_INTERFACE {
                handler.registry.lock().await.upsert_player(path.clone());
                // Push whatever Status/Track BlueZ already had at startup —
                // a phone that was already playing before this plugin
                // launched should not have to change state again before its
                // metadata shows up.
                handler.handle_player_change(&path, props).await;
            } else if interface.as_str() == TRANSPORT_INTERFACE {
                handler.registry.lock().await.upsert_transport(path.clone());
                handler.handle_transport_change(&path, props).await;
            }
        }
    }

    // A device only counts as playable once its transport is known, and the
    // sweep above is where those arrive — so the first pass necessarily saw
    // none of them. Without this second reconcile a phone that was already
    // connected when the plugin started would stay unadvertised until some
    // unrelated BlueZ signal happened along.
    handler.reconcile(&mut previously_playable).await;

    spawn_known_property_watchers(handler, &mut spawned, &tx).await;

    loop {
        tokio::select! {
            signal = added.next() => {
                let Some(signal) = signal else { break };
                let args = signal.args()?;
                let path = args.object_path().to_string();

                for (interface, props) in args.interfaces_and_properties() {
                    let owned = to_owned_props(props);
                    match interface.as_str() {
                        DEVICE_INTERFACE => {
                            handler.registry.lock().await.apply_device_properties(&path, &owned);
                        }
                        PLAYER_INTERFACE => {
                            handler.registry.lock().await.upsert_player(path.clone());
                            handler.handle_player_change(&path, &owned).await;
                        }
                        TRANSPORT_INTERFACE => {
                            handler.registry.lock().await.upsert_transport(path.clone());
                            handler.handle_transport_change(&path, &owned).await;
                        }
                        _ => {}
                    }
                }
                if spawned.insert(path.clone()) {
                    spawn_property_watcher(&handler.system_bus, path, tx.clone());
                }
                handler.reconcile(&mut previously_playable).await;
            }
            signal = removed.next() => {
                let Some(signal) = signal else { break };
                let args = signal.args()?;
                let path = args.object_path().to_string();

                let mut is_device = false;
                let mut is_player = false;
                let mut is_transport = false;
                for interface in args.interfaces().iter() {
                    match interface.as_str() {
                        DEVICE_INTERFACE => is_device = true,
                        PLAYER_INTERFACE => is_player = true,
                        TRANSPORT_INTERFACE => is_transport = true,
                        _ => {}
                    }
                }
                // A gone-for-good device also drops any player nested under
                // it, even if BlueZ never sends a separate removal for that
                // nested path — `remove_device` already accounts for that.
                if is_device {
                    handler.registry.lock().await.remove_device(&path);
                    // BlueZ recycles transport paths (fd0, fd1, ...), so a
                    // proxy kept for a departed device must not be handed to
                    // whatever takes that path next.
                    let prefix = format!("{path}/");
                    handler
                        .transports
                        .lock()
                        .await
                        .retain(|held, _| !held.starts_with(&prefix));
                } else if is_player {
                    handler.registry.lock().await.remove_player(&path);
                } else if is_transport {
                    handler.registry.lock().await.remove_transport(&path);
                    handler.transports.lock().await.remove(&path);
                }
                handler.reconcile(&mut previously_playable).await;
            }
            change = rx.recv() => {
                let Some(change) = change else { continue };
                if handler.handle_prop_change(change).await {
                    handler.reconcile(&mut previously_playable).await;
                }
            }
        }
    }

    Ok(())
}
